use crate::compare::{comparison_refused, contains_json, eqg_rows, eqg_rows_cmp};
use crate::error::{EngineError, Result};
use crate::groups::{sampled, Groups, Inputs, Stepping, FIRST_ROWS};
use crate::plan::{SortKeys, SortOrder};
use crate::top_n::{present, TopN};
use crate::value::ValueRef;
use std::cmp::Ordering;

/// How many records a sorter keeps in one allocation.
const BLOCK: usize = 1024;
/// How many records to look at for sort keys that repeat.
const SAMPLE: usize = 256;
/// The fewest of those that repeat the sort keys before the last, for records to be dropped.
const FEWEST_TIES: usize = 16;
/// The rows come in the reverse order if the best records are all in this last part, one in so many, of those held.
const NEWEST: usize = 4;

/// The records of a GROUP BY's sorter by insertion, while its groups change.
pub(crate) struct Records<'s> {
    pub blocks: &'s [Vec<ValueRef<'static>>],
    pub width: usize,
    /// How many keys a record has.
    pub keys: usize,
    pub weights: &'s [i64],
}

impl Records<'_> {
    /// The `eqg` keys of a record.
    pub fn key(&self, index: usize) -> &[ValueRef<'static>] {
        &record(self.blocks, self.width, index)[..self.keys]
    }

    /// The aggregate inputs of a record, which follow its keys as written, and its weight.
    pub fn inputs(&self, index: usize) -> Inputs<'_, 'static> {
        let fields = &record(self.blocks, self.width, index)[2 * self.keys..];
        (fields, self.weights.get(index).copied().unwrap_or(1))
    }
}

/// Whether two dropped records with these sort keys have the same keys noted (see [`TopN::note`]).
fn same_note(earlier: &[SortOrder], a: &[ValueRef<'_>], b: &[ValueRef<'_>]) -> bool {
    let last = earlier.len();
    present(&a[last]) == present(&b[last]) && compare_keys(earlier, a, b).is_eq()
}

/// The values of the record inserted at `index`, each with `width` values.
#[inline]
fn record<'s>(
    blocks: &'s [Vec<ValueRef<'static>>],
    width: usize,
    index: usize,
) -> &'s [ValueRef<'static>] {
    &blocks[index / BLOCK][index % BLOCK * width..][..width]
}

/// Sort-based grouping and ordering structure. Accumulates records during the insert
/// phase, sorts them by their key fields, then iterates in sorted order.
pub(crate) struct Sorter {
    /// Which bank in the VM this sorter's data lives in.
    pub bank_id: usize,
    /// The values of every record, one record after another in blocks of [`BLOCK`] records, so that a record needs
    /// no allocation of its own and adding one copies no earlier block. A record is its GROUP BY keys' `eqg` keys,
    /// which the records are sorted and grouped by, and then its fields, which keep the values as written. They
    /// point into the sorter's bank.
    blocks: Vec<Vec<ValueRef<'static>>>,
    /// How many values a record has.
    width: usize,
    /// How many records there are; a record may have no values.
    len: usize,
    /// Which record is at each position, once sorted. Empty while the records are in insertion order.
    order: Vec<usize>,
    /// How the leading fields order the records.
    keys: SortKeys,
    /// Current position during iteration (after sort).
    position: usize,
    /// GROUP BY: where each group starts among the sorted records, ascending.
    group_starts: Vec<usize>,
    /// GROUP BY: how many groups start at or before `position`.
    started: usize,
    /// GROUP BY: the groups whose rows are aggregated as they are read.
    pub groups: Groups,
    /// GROUP BY: how many rows each record stands for, by insertion. It ends after the last record that stands for more
    /// than one, so it is empty when none does, and the records are no wider for it.
    weights: Vec<i64>,
    /// ORDER BY with a LIMIT: which records may be dropped.
    top: Option<TopN>,
    /// ORDER BY: whether any record has a key that holds a value of type JSON.
    json_keys: bool,
    /// Aggregation without the sorter's records: the first error of an aggregate, raised after the last row, as an
    /// error in reading any row comes first.
    pub agg_error: Option<EngineError>,
}

impl Sorter {
    pub fn new(bank_id: usize, keys: SortKeys) -> Self {
        Sorter {
            bank_id,
            blocks: vec![Vec::new()],
            width: 0,
            len: 0,
            order: Vec::new(),
            keys,
            position: 0,
            group_starts: Vec::new(),
            started: 0,
            groups: Groups::new(),
            weights: Vec::new(),
            top: None,
            json_keys: false,
            agg_error: None,
        }
    }

    /// Drop the records of a previous run, so that an operator can run again. The caller
    /// resets the sorter's bank with it.
    pub fn reset(&mut self) {
        self.blocks.truncate(1);
        self.blocks[0].clear();
        self.len = 0;
        self.order.clear();
        self.position = 0;
        self.group_starts.clear();
        self.started = 0;
        self.groups.reset();
        self.weights.clear();
        self.top = None;
        self.json_keys = false;
        self.agg_error = None;
    }

    /// How many of a record's leading fields are GROUP BY keys, compared by their `eqg` keys.
    pub fn group_key_fields(&self) -> usize {
        match &self.keys {
            SortKeys::Group(keys) => *keys,
            SortKeys::Order(_) => 0,
        }
    }

    /// How many of a record's leading fields are ORDER BY keys, compared as the values they
    /// hold however nested, so that their Ion variants are decoded all the way down.
    pub fn order_key_fields(&self) -> usize {
        match &self.keys {
            SortKeys::Group(_) => 0,
            SortKeys::Order(orders) => orders.len(),
        }
    }

    /// How many of a record's leading fields are read as values (keys, aggregate inputs),
    /// so that an Ion variant in them is decoded on insert: all of GROUP BY's, ORDER BY's
    /// keys but not its payload, which is copied back to the rows unchanged.
    pub fn decoded_fields(&self) -> usize {
        match &self.keys {
            SortKeys::Group(_) => usize::MAX,
            SortKeys::Order(orders) => orders.len(),
        }
    }

    /// Add a value to the record being inserted: the `eqg` keys of its GROUP BY keys come first, then its fields.
    /// The value must already point into this sorter's bank. After an error in the middle of a record, call
    /// [`Self::reset`] before adding another: the values already added would shift every record after them.
    pub fn push(&mut self, value: ValueRef<'static>) {
        let last = self.blocks.len() - 1;
        self.blocks[last].push(value);
    }

    /// End the record whose keys and `fields` fields were added. Every record has the same number of fields.
    pub fn end_record(&mut self, fields: usize) {
        self.width = self.group_key_fields() + fields;
        if let SortKeys::Order(orders) = &self.keys {
            // One tag check per scalar key, while the record is still in cache
            self.json_keys = self.json_keys
                || self.record(self.len)[..orders.len()]
                    .iter()
                    .any(contains_json);
        }
        self.len += 1;
        debug_assert_eq!(
            self.blocks[self.blocks.len() - 1].len(),
            ((self.len - 1) % BLOCK + 1) * self.width
        );
        if self.len.is_multiple_of(BLOCK) {
            self.blocks.push(Vec::with_capacity(BLOCK * self.width));
        }
        if !self.json_keys && self.top.as_ref().is_some_and(|top| top.is_full(self.len)) {
            self.trim();
        }
    }

    /// ORDER BY: only the first `rows` of the sorted records are read.
    pub fn keep_top(&mut self, rows: usize) {
        self.top = Some(TopN::new(rows));
    }

    /// Whether to try [`Self::drop_row`] for the row to insert.
    pub fn drops_rows(&self) -> bool {
        self.top.as_ref().is_some_and(|top| top.compares)
    }

    /// Drop the row to insert, with these sort keys, if enough records sort before it. A row sorts after the records
    /// that it ties with, since the sort is stable. Gives whether it did.
    pub fn drop_row(
        &mut self,
        keys: &[ValueRef<'_>],
        copy: impl Fn(ValueRef<'_>) -> ValueRef<'static>,
    ) -> bool {
        let (SortKeys::Order(orders), Some(top)) = (&self.keys, &mut self.top) else {
            return false;
        };
        let worst = record(&self.blocks, self.width, top.keep - 1);
        compare_keys(orders, keys, worst).is_ge() && top.drop_record(orders, keys, copy)
    }

    /// Keep the best records only.
    #[inline(never)]
    fn trim(&mut self) {
        debug_assert!(self.weights.is_empty(), "only GROUP BY has weights");
        let (SortKeys::Order(orders), Some(mut top)) = (&self.keys, self.top.take()) else {
            return;
        };
        let record = |index: usize| self.record(index);
        let earlier = &orders[..orders.len() - 1];
        if !earlier.is_empty() {
            // If few of a sample of records tie on all keys but the last, there are too many keys to note
            let one_in = (self.len / SAMPLE).max(1) as u64;
            let mut sample: Vec<_> = (0..self.len).filter(|&i| sampled(i, one_in)).collect();
            self.order_records(earlier, &mut sample);
            let tie =
                |pair: &[usize]| compare_keys(earlier, record(pair[0]), record(pair[1])).is_eq();
            let ties = sample.windows(2).filter(|pair| tie(pair)).count();
            if top.has_noted_most() || ties < FEWEST_TIES {
                top.stop();
                self.top = Some(top);
                return;
            }
        }
        let mut order: Vec<usize> = (0..self.len).collect();
        self.order_records(orders, &mut order);
        let (best, dropped) = order.split_at_mut(top.keep);
        let step = match earlier.len() {
            // NULL and MISSING are at an end, so the first and last record have every kind of key there is
            0 => (dropped.len() - 1).max(1),
            _ => 1,
        };
        let mut before = None;
        for &index in dropped.iter().step_by(step) {
            let keys = &record(index)[..orders.len()];
            // The records are in order, so most that would be noted again are next to each other
            if !before.is_some_and(|before| same_note(earlier, before, keys)) {
                top.note(orders, keys, |value| value);
            }
            before = Some(keys);
        }
        // When the best records are all among the newest, the rows may come in the reverse order. Comparing each with
        // the worst record would drop none, and in insertion order the records and those after them are one run to
        // sort. Ties are in insertion order either way.
        let oldest = best.iter().min().copied().unwrap_or(0);
        top.compares = oldest < self.len - self.len / NEWEST;
        if !top.compares {
            best.sort_unstable();
        }
        let best: Vec<_> = best.iter().flat_map(|&i| record(i)).copied().collect();
        self.len = top.keep;
        self.blocks.truncate(self.len / BLOCK + 1);
        for (block, best) in self.blocks.iter_mut().zip(best.chunks(BLOCK * self.width)) {
            block.clear();
            block.extend_from_slice(best);
        }
        self.blocks[self.len / BLOCK].truncate(self.len % BLOCK * self.width);
        self.top = Some(top);
    }

    /// Sorts these records by the sort keys. Those that tie keep their order.
    fn order_records(&self, orders: &[SortOrder], records: &mut [usize]) {
        // A closure for one key alone would run fewer instructions, but without a branch, which costs more cycles when
        // the rows come in many sorted runs
        records.sort_by(|&a, &b| compare_keys(orders, self.record(a), self.record(b)));
    }

    /// Sets how many rows the record that is inserted next stands for. It is one unless set.
    pub fn set_weight(&mut self, weight: i64) {
        if weight != 1 {
            self.weights.resize(self.len, 1);
            self.weights.push(weight);
        }
    }

    /// How many rows the current record stands for.
    pub fn weight(&self) -> i64 {
        let record = self.inserted(self.position);
        self.weights.get(record).copied().unwrap_or(1)
    }

    /// GROUP BY: whether to try [`Self::aggregate`] for the row to insert.
    pub fn aggregates_next(&self) -> bool {
        // Without keys every row is of one group
        let first = self.len == FIRST_ROWS || self.group_key_fields() == 0;
        self.groups.is_open() || (first && self.groups.is_waiting())
    }

    /// GROUP BY: aggregate the row to insert, with the `eqg` keys `key`, into its group if that has a record. Gives
    /// whether it did: if not, the row needs a record.
    pub fn aggregate<C: Fn(ValueRef<'_>) -> ValueRef<'static>>(
        &mut self,
        key: &[ValueRef<'_>],
        row: Inputs<'_, '_>,
        stepping: &Stepping<'_, C>,
    ) -> bool {
        let records = Records {
            blocks: &self.blocks,
            width: self.width,
            keys: key.len(),
            weights: &self.weights,
        };
        let groups = &mut self.groups;
        if groups.is_waiting() {
            groups.start(self.len, &records, stepping);
        }
        groups.is_open() && groups.join(key, row, self.len, &records, stepping)
    }

    /// The accumulators of the group that the current record starts, or their first error, if its rows were aggregated
    /// as they were read.
    pub fn group_accums(&mut self) -> Option<Result<&[ValueRef<'static>]>> {
        self.groups.accums(self.inserted(self.position))
    }

    /// How many records there are to read: a row that was aggregated into a record before it is none.
    fn read_len(&self) -> usize {
        match self.order.len() {
            0 => self.len,
            len => len,
        }
    }

    /// Which record is at `position`, in sorted order once sorted.
    fn inserted(&self, position: usize) -> usize {
        // `order` is empty before a sort, and after one without keys
        self.order.get(position).copied().unwrap_or(position)
    }

    /// The fields of the record at `position`, in sorted order once sorted.
    fn fields(&self, position: usize) -> &[ValueRef<'static>] {
        &self.record(self.inserted(position))[self.group_key_fields()..]
    }

    /// The values of the record inserted at `index`: its `eqg` keys, then its fields.
    fn record(&self, index: usize) -> &[ValueRef<'static>] {
        record(&self.blocks, self.width, index)
    }

    /// Sort all records by their key fields. The sort is stable: records with equal keys
    /// keep their insertion order. Returns false if the sorter is empty.
    ///
    /// ORDER BY refuses to compare two keys that are not NULL or MISSING when either holds a value of type JSON,
    /// which RFC 0107 doesn't specify. The records are sorted by the existing total order first, since `sort_by` may
    /// panic on one that isn't total, and then, if any key holds JSON, each adjacent pair is checked. That finds
    /// every refusal: a later key is compared only between records tied on the earlier ones, such records are
    /// adjacent with NULL and MISSING at an end, and any comparison sort compares each pair that ends up adjacent.
    /// GROUP BY's keys are `eqg` keys, which already refuse JSON.
    pub fn sort(&mut self) -> Result<bool> {
        if self.len == 0 {
            return Ok(false);
        }
        let mut order: Vec<usize> = match &self.keys {
            SortKeys::Group(0) => Vec::new(),
            _ => (0..self.len).collect(),
        };
        if !self.groups.is_waiting() {
            order.retain(|&record| !self.groups.is_aggregated(record));
        }
        match &self.keys {
            // One group, in insertion order
            SortKeys::Group(0) => self.group_starts = vec![0],
            SortKeys::Group(keys) => {
                let key = |record: usize| &self.record(record)[..*keys];
                order.sort_by(|&a, &b| eqg_rows_cmp(key(a), key(b)));
                // Equal keys are now adjacent: a group starts wherever they change, which is at every record when
                // each is the first of its group
                let distinct = self.groups.is_open();
                let same = |pair: &[usize]| eqg_rows(key(pair[0]), key(pair[1]));
                debug_assert!(!distinct || !order.windows(2).any(same));
                self.group_starts = (0..order.len())
                    .filter(|&i| i == 0 || distinct || !same(&order[i - 1..=i]))
                    .collect();
            }
            SortKeys::Order(orders) => {
                self.order_records(orders, &mut order);
                if self.json_keys {
                    let mut keys: Vec<_> = order.iter().map(|&i| self.record(i)).collect();
                    keys.extend(self.top.iter().flat_map(|top| top.dropped(orders.len())));
                    if keys.len() > order.len() {
                        keys.sort_by(|a, b| compare_keys(orders, a, b));
                    }
                    if keys.windows(2).any(|w| compares_json(orders, w[0], w[1])) {
                        return Err(comparison_refused());
                    }
                }
            }
        }
        self.order = order;
        self.position = 0;
        self.started = 1;
        Ok(true)
    }

    /// Every record's fields, in insertion order unless sorted since.
    pub fn records(&self) -> impl Iterator<Item = &[ValueRef<'static>]> {
        (0..self.read_len()).map(|position| self.fields(position))
    }

    /// Get the current record's fields. Returns None if positioned past end.
    pub fn current(&self) -> Option<&[ValueRef<'static>]> {
        (self.position < self.read_len()).then(|| self.fields(self.position))
    }

    /// Whether the current record starts a group: it is the first, or its GROUP BY keys are
    /// not `eqg` to the previous record's.
    pub fn new_group(&self) -> bool {
        self.started > 0 && self.group_starts.get(self.started - 1) == Some(&self.position)
    }

    /// Field `field` of each record of the group that just ended, in input order: the group
    /// that ends before the current record (or at the end, once the sorter is exhausted).
    pub fn group_field(&self, field: usize) -> Vec<ValueRef<'static>> {
        let end = self.position.min(self.read_len());
        // The last group to start before `end`
        let start = match self.group_starts.partition_point(|&start| start < end) {
            0 => return vec![],
            n => self.group_starts[n - 1],
        };
        (start..end)
            .map(|position| self.fields(position)[field])
            .collect()
    }

    /// Advance to the next record. Returns true if there is a next record.
    pub fn advance(&mut self) -> bool {
        self.position += 1;
        if self.group_starts.get(self.started) == Some(&self.position) {
            self.started += 1;
        }
        self.position < self.read_len()
    }
}

/// Compares two records by their leading fields, the sort keys.
#[inline]
pub(crate) fn compare_keys(
    orders: &[SortOrder],
    a: &[ValueRef<'_>],
    b: &[ValueRef<'_>],
) -> Ordering {
    orders
        .iter()
        .zip(a.iter().zip(b))
        .map(|(order, (x, y))| order.compare(x, y))
        .find(|cmp| cmp.is_ne())
        .unwrap_or(Ordering::Equal)
}

/// Whether ordering a pair of adjacent records compares two keys that are not NULL or MISSING, one holding JSON.
fn compares_json(orders: &[SortOrder], a: &[ValueRef<'_>], b: &[ValueRef<'_>]) -> bool {
    for (order, (x, y)) in orders.iter().zip(a.iter().zip(b)) {
        if present(x) && present(y) && (contains_json(x) || contains_json(y)) {
            return true;
        }
        if order.compare(x, y).is_ne() {
            return false;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two keys and two more fields per record: a group keeps its records' fields as written, in insertion order.
    #[test]
    fn groups_read_each_field_of_their_records() {
        let mut sorter = Sorter::new(0, SortKeys::Group(2));
        for run in 0..2 {
            for (i, (x, y)) in [(2, 1), (1, 1), (2, 1), (1, 0), (1, 1)]
                .into_iter()
                .enumerate()
            {
                // The keys as compared, then the fields: the keys as written, and the record's number
                for value in [x, y, x * 10, y * 10, i as i64] {
                    sorter.push(ValueRef::I64(value));
                }
                sorter.end_record(3);
            }
            assert!(sorter.sort().unwrap(), "run {run}");
            let mut groups = vec![];
            loop {
                let new_group = sorter.new_group();
                let keys = sorter.current().map(|fields| format!("{:?}", &fields[..2]));
                let more = sorter.advance();
                if new_group {
                    groups.push((keys.unwrap(), vec![]));
                }
                let next_is_new = !more || sorter.new_group();
                if next_is_new {
                    groups.last_mut().unwrap().1 = sorter.group_field(2);
                }
                if !more {
                    break;
                }
            }
            assert_eq!(
                format!("{groups:?}"),
                r#"[("[I64(10), I64(0)]", [I64(3)]), ("[I64(10), I64(10)]", [I64(1), I64(4)]), ("[I64(20), I64(10)]", [I64(0), I64(2)])]"#,
                "run {run}"
            );
            assert!(sorter.current().is_none());
            sorter.reset();
        }
    }

    /// Records on both sides of a block's end keep their values, and a second run starts at the first block.
    #[test]
    fn records_in_many_blocks() {
        let mut sorter = Sorter::new(0, SortKeys::Group(1));
        let records = 2 * BLOCK as i64 + 1;
        for run in 0..2 {
            for i in 0..records {
                for value in [-i, i, i + 1] {
                    sorter.push(ValueRef::I64(value));
                }
                sorter.end_record(2);
            }
            assert!(sorter.sort().unwrap(), "run {run}");
            for i in (0..records).rev() {
                let fields = sorter.current().unwrap();
                assert!(
                    matches!(fields, [ValueRef::I64(a), ValueRef::I64(b)] if *a == i && *b == i + 1),
                    "run {run}, record {i}: {fields:?}"
                );
                assert_eq!(sorter.advance(), i > 0);
            }
            sorter.reset();
        }
    }

    /// ORDER BY one key down and one up over several blocks: ties keep their insertion order, and a JSON key in a
    /// later block is refused.
    #[test]
    fn orders_records_in_many_blocks() {
        let order = |desc| SortOrder {
            desc,
            nulls_first: false,
        };
        let mut sorter = Sorter::new(0, SortKeys::Order(vec![order(true), order(false)]));
        let records = 2 * BLOCK as i64 + 1;
        // Seven values of the first key and three of the second, so that many records tie on both
        let keys = |i: i64| (i % 7, i % 3);
        let insert = |sorter: &mut Sorter, i: i64| {
            let (a, b) = keys(i);
            for value in [a, b, i] {
                sorter.push(ValueRef::I64(value));
            }
            sorter.end_record(3);
        };
        (0..records).for_each(|i| insert(&mut sorter, i));
        assert!(sorter.sort().unwrap());
        let mut expected: Vec<i64> = (0..records).collect();
        expected.sort_by_key(|&i| (-keys(i).0, keys(i).1, i));
        for (i, fields) in expected.into_iter().zip(sorter.records()) {
            let (a, b) = keys(i);
            assert!(
                matches!(fields, [ValueRef::I64(x), ValueRef::I64(y), ValueRef::I64(z)]
                    if (*x, *y, *z) == (a, b, i)),
                "record {i}: {fields:?}"
            );
        }

        sorter.reset();
        (0..records).for_each(|i| insert(&mut sorter, i));
        for value in [ValueRef::Json(&[1]), ValueRef::I64(0), ValueRef::I64(0)] {
            sorter.push(value);
        }
        sorter.end_record(3);
        assert!(sorter.sort().is_err());
    }

    /// With a limit, a sorter holds few records however many it is given, and drops a row that sorts after them.
    #[test]
    fn holds_few_records_with_a_limit() {
        let ascending = SortOrder {
            desc: false,
            nulls_first: false,
        };
        let mut sorter = Sorter::new(0, SortKeys::Order(vec![ascending]));
        sorter.keep_top(10);
        for i in 0..100_000 {
            sorter.push(ValueRef::I64(i * 7 % 1_000));
            sorter.end_record(1);
            assert!(sorter.len <= 8_192);
        }
        assert!(sorter.drops_rows());
        let copy = |_: ValueRef<'_>| ValueRef::Null;
        assert!(sorter.drop_row(&[ValueRef::I64(0)], copy), "a tie");
        assert!(!sorter.drop_row(&[ValueRef::I64(-1)], copy));
        assert!(sorter.sort().unwrap());
        let mut first = sorter.records().take(10);
        assert!(first.all(|fields| matches!(fields, [ValueRef::I64(0)])));
    }

    /// A record with no fields still counts.
    #[test]
    fn records_without_fields() {
        let mut sorter = Sorter::new(0, SortKeys::Group(0));
        assert!(!sorter.sort().unwrap());
        sorter.end_record(0);
        sorter.end_record(0);
        assert!(sorter.sort().unwrap());
        assert_eq!(sorter.records().count(), 2);
        assert!(sorter.current().is_some_and(<[_]>::is_empty));
        assert!(sorter.advance() && !sorter.advance());
    }
}
