use crate::aggregate::{self, SUM_REGS};
use crate::compare::{eqg_rows, eqg_rows_cmp, EqgHasher};
use crate::error::EngineError;
use crate::expr::GroupSteps;
use crate::sorter::Records;
use crate::value::ValueRef;
use rustc_hash::FxHashMap;

/// A GROUP BY keeps its first rows as records, then looks at how many of them share a key.
pub(crate) const FIRST_ROWS: usize = 8192;
/// It hashes the keys of about one in this many of them.
const SAMPLED: u64 = 4;
/// It aggregates rows as they are read when at least this many rows of the sample repeat a key. That is about the
/// number for 130,000 keys that are equally frequent. With fewer repeats, finding each row's group costs more than
/// the records it saves.
const REPEATS: usize = 16;
/// When the first rows are in the order of their keys, the sort is nearly free, so a group needs this many rows instead.
const SORTED_ROWS: usize = 4;
/// It stops when the number of groups doubles and fewer than one row for this many groups repeated a key.
const GROUPS_PER_REPEAT: usize = 16;
/// The most groups it finds rows for. An entry is about 34 bytes at the least load, so this is about 18 MiB.
const MAX_GROUPS: usize = 1 << 19;
/// The most values it reserves for accumulators, of 40 bytes each on a 64-bit target: 40 MiB.
const MAX_VALUES: usize = 1 << 20;
/// How many groups have their accumulators in one allocation.
const BLOCK: usize = 256;

/// The state of a record that is the only row of its group so far.
const ALONE: u32 = u32::MAX;
/// The state of a record that was aggregated into its group's first one.
const AGGREGATED: u32 = u32::MAX - 1;

#[derive(PartialEq, Clone, Copy)]
enum Phase {
    /// The first rows are being kept.
    Waiting,
    /// A row joins its group.
    Open,
    /// Every later row is a record.
    Closed,
}

/// GROUP BY: the groups whose rows are aggregated as they are read. The first row of a group is a record of the
/// sorter. A later one only steps the group's accumulators, which start at the second row. Once this is closed, each
/// row is a record, which the stable sort puts after its group's first.
pub(crate) struct Groups {
    phase: Phase,
    hasher: EqgHasher,
    /// The first record of the group with each hash of its key. When two keys have one hash, the later group has the
    /// next free one.
    by_hash: FxHashMap<u64, u32>,
    /// The first record of the group of the row before, when the first rows were in the order of their keys.
    before: Option<usize>,
    /// The accumulators of each record's group, or `ALONE` or `AGGREGATED`, for the records until this closed.
    states: Vec<u32>,
    /// The accumulators, in blocks of [`BLOCK`] groups. They point into the sorter's bank.
    accums: Vec<Vec<ValueRef<'static>>>,
    /// How many accumulators a group has.
    width: usize,
    /// How many groups have accumulators.
    len: usize,
    /// How many values the accumulators have room for.
    reserved: usize,
    /// The first error of an aggregate in each group that has one.
    errors: FxHashMap<u32, EngineError>,
}

/// A row's aggregate inputs, and how many rows it stands for.
pub(crate) type Inputs<'r, 'a> = (&'r [ValueRef<'a>], i64);

/// What stepping a group needs besides the row.
pub(crate) struct Stepping<'s, C> {
    pub steps: &'s GroupSteps,
    pub strict: bool,
    /// Copies a value into the sorter's bank.
    pub copy: C,
}

impl Groups {
    pub fn new() -> Self {
        Groups {
            phase: Phase::Waiting,
            hasher: EqgHasher::new(),
            by_hash: FxHashMap::default(),
            before: None,
            states: Vec::new(),
            accums: Vec::new(),
            width: 0,
            len: 0,
            reserved: 0,
            errors: FxHashMap::default(),
        }
    }

    /// Drop the groups of a previous run.
    pub fn reset(&mut self) {
        if self.phase != Phase::Waiting {
            let hasher = std::mem::replace(&mut self.hasher, EqgHasher::new());
            *self = Groups {
                hasher,
                ..Groups::new()
            };
        }
    }

    pub fn is_waiting(&self) -> bool {
        self.phase == Phase::Waiting
    }

    pub fn is_open(&self) -> bool {
        self.phase == Phase::Open
    }

    /// Start to aggregate rows, or decide not to, given the `len` records so far.
    pub fn start<C: Fn(ValueRef<'_>) -> ValueRef<'static>>(
        &mut self,
        len: usize,
        records: &Records<'_>,
        stepping: &Stepping<'_, C>,
    ) {
        let sorted = rows_per_group_if_sorted(len, records);
        let opens = len == 0
            || match sorted {
                Some(rows) => rows >= SORTED_ROWS,
                None => self.repeats_in_sample(len, records) >= REPEATS,
            };
        self.phase = match opens {
            true => Phase::Open,
            false => Phase::Closed,
        };
        self.before = sorted.map(|_| 0);
        for i in 0..len {
            if self.is_open() && self.join(records.key(i), records.inputs(i), i, records, stepping)
            {
                self.states.push(AGGREGATED);
            }
        }
    }

    /// How many of a sample of the records repeat a key.
    fn repeats_in_sample(&self, len: usize, records: &Records<'_>) -> usize {
        let mut hashes: Vec<u64> = (0..len)
            .filter(|&i| sampled(i, SAMPLED))
            .map(|i| self.hasher.hash_row(records.key(i)))
            .collect();
        hashes.sort_unstable();
        hashes.windows(2).filter(|pair| pair[0] == pair[1]).count()
    }

    /// Aggregate a row into its group if that has a record, and give whether it did. If not, the row is to be record
    /// `next`, the group's first unless this closed.
    pub fn join<C: Fn(ValueRef<'_>) -> ValueRef<'static>>(
        &mut self,
        key: &[ValueRef<'_>],
        row: Inputs<'_, '_>,
        next: usize,
        records: &Records<'_>,
        stepping: &Stepping<'_, C>,
    ) -> bool {
        let same = |&first: &usize| first < next && eqg_rows(records.key(first), key);
        let found = (self.before.filter(same))
            .or_else(|| self.find(self.hasher.hash_row(key), key, next, records));
        self.before = self.before.map(|_| found.unwrap_or(next));
        let Some(first) = found else {
            return false;
        };
        if self.states[first] == ALONE {
            self.width = stepping.steps.width as usize;
            let Some(state) = self.add_accums() else {
                self.close();
                return false;
            };
            self.states[first] = state;
            self.step(self.states[first], records.inputs(first), stepping);
        }
        self.step(self.states[first], row, stepping);
        true
    }

    /// The first record of the group of `key`, which has the hash `hash`. When there is none, the row is to be record
    /// `next`, the group's first, unless this closed.
    fn find(
        &mut self,
        mut hash: u64,
        key: &[ValueRef<'_>],
        next: usize,
        records: &Records<'_>,
    ) -> Option<usize> {
        while let Some(&first) = self.by_hash.get(&hash) {
            if eqg_rows(records.key(first as usize), key) {
                return Some(first as usize);
            }
            hash = hash.wrapping_add(1);
        }
        let groups = self.by_hash.len();
        let few_repeats = groups > FIRST_ROWS
            && groups.is_power_of_two()
            && self.len < groups / GROUPS_PER_REPEAT;
        if groups == MAX_GROUPS || few_repeats {
            self.close();
        } else {
            self.by_hash.insert(hash, next as u32);
            self.states.push(ALONE);
        }
        None
    }

    /// Make every later row a record.
    fn close(&mut self) {
        self.phase = Phase::Closed;
        self.by_hash = FxHashMap::default();
    }

    /// Give one more group its accumulators, unless they would pass [`MAX_VALUES`]. All accumulators are reserved here.
    fn add_accums(&mut self) -> Option<u32> {
        let (state, at) = (self.len as u32, self.len / BLOCK);
        if at == self.accums.len() {
            self.accums.push(Vec::new());
        }
        let block = &mut self.accums[at];
        let (len, room) = (block.len(), block.capacity());
        if len + self.width > room {
            let full = BLOCK * self.width;
            // The first block doubles, since a query with many aggregates may have few groups
            let more = match at {
                0 => room.max(self.width).min(full - room),
                _ => full,
            };
            let more = more.min(MAX_VALUES - self.reserved);
            if len + self.width > room + more {
                return None;
            }
            block.reserve_exact(room + more - len);
            self.reserved += more;
        }
        block.resize(len + self.width, ValueRef::Missing);
        self.len += 1;
        Some(state)
    }

    fn step<C: Fn(ValueRef<'_>) -> ValueRef<'static>>(
        &mut self,
        state: u32,
        (inputs, weight): Inputs<'_, '_>,
        stepping: &Stepping<'_, C>,
    ) {
        let accums =
            &mut self.accums[state as usize / BLOCK][state as usize % BLOCK * self.width..];
        for &(func, accum, input) in &stepping.steps.steps {
            let width = aggregate::accums(func);
            let kept = &mut accums[accum as usize..][..width];
            let mut stepped = [ValueRef::Missing; SUM_REGS];
            stepped[..width].copy_from_slice(kept);
            let input = inputs[input as usize];
            match aggregate::step_times(func, &mut stepped, input, weight, stepping.strict) {
                Ok(()) => {
                    for (kept, value) in kept.iter_mut().zip(stepped) {
                        // MIN and MAX may keep a value that lives only as long as its row. Its copy stays until the
                        // query ends, also when a later value replaces it.
                        if !same_storage(kept, &value) {
                            *kept = (stepping.copy)(value);
                        }
                    }
                }
                // Raised when the group's turn comes
                Err(e) => {
                    self.errors.entry(state).or_insert(e);
                }
            }
        }
    }

    pub fn is_aggregated(&self, record: usize) -> bool {
        self.states.get(record) == Some(&AGGREGATED)
    }

    /// The accumulators of the group whose first record is `record`, or their first error. None when the record is the
    /// only row that was read into its group, or not the first.
    pub fn accums(&mut self, record: usize) -> Option<Result<&[ValueRef<'static>], EngineError>> {
        let state = *self.states.get(record)?;
        if state == ALONE {
            return None;
        }
        if let Some(e) = self.errors.remove(&state) {
            return Some(Err(e));
        }
        let block = &self.accums[state as usize / BLOCK];
        Some(Ok(
            &block[state as usize % BLOCK * self.width..][..self.width]
        ))
    }
}

/// Whether a record is in a sample of about one in `one_in`.
pub(crate) fn sampled(index: usize, one_in: u64) -> bool {
    // A bit mixer: a sample at a fixed distance could miss every repeat of keys that come in turns
    let x = (index as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    ((x ^ (x >> 32)).wrapping_mul(0xD6E8_FEB8_6659_FD93) >> 32).is_multiple_of(one_in)
}

/// How many rows each group of the records has on average, if the records are in the order of their keys.
fn rows_per_group_if_sorted(len: usize, records: &Records<'_>) -> Option<usize> {
    let mut groups = 1;
    let sorted = (1..len).all(|i| {
        let cmp = eqg_rows_cmp(records.key(i - 1), records.key(i));
        groups += usize::from(cmp.is_lt());
        cmp.is_le()
    });
    sorted.then_some(len / groups)
}

/// Whether two values are one: the same bytes or elements in the same place, not only equal ones. It is false for a
/// value that is held in a register.
fn same_storage(a: &ValueRef<'_>, b: &ValueRef<'_>) -> bool {
    match (a, b) {
        (ValueRef::Str(a), ValueRef::Str(b)) => std::ptr::eq(*a, *b),
        (ValueRef::Bytes(a), ValueRef::Bytes(b)) | (ValueRef::Json(a), ValueRef::Json(b)) => {
            std::ptr::eq(*a, *b)
        }
        (ValueRef::List(a), ValueRef::List(b)) | (ValueRef::Bag(a), ValueRef::Bag(b)) => {
            std::ptr::eq(*a, *b)
        }
        (ValueRef::Tuple(a), ValueRef::Tuple(b)) => std::ptr::eq(*a, *b),
        (ValueRef::Variant(a, a_type), ValueRef::Variant(b, b_type)) => {
            std::ptr::eq(*a, *b) && a_type == b_type
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expr::AggFunc;
    use crate::plan::SortKeys;
    use crate::sorter::Sorter;
    use std::collections::BTreeMap;

    const FIRST: i64 = FIRST_ROWS as i64;

    /// Groups a row of each key, with `width` accumulators of which SUM of the row's number takes two. Checks the total
    /// of each group, and gives how many of the rows were made records.
    fn records_with(width: u16, keys: impl Iterator<Item = i64>) -> i64 {
        let steps = GroupSteps {
            width,
            steps: vec![(AggFunc::Sum, 0, 0)],
        };
        let stepping = Stepping {
            steps: &steps,
            strict: false,
            copy: |value: ValueRef<'_>| match value {
                ValueRef::I64(n) => ValueRef::I64(n),
                _ => ValueRef::Missing,
            },
        };
        let int = |value: &ValueRef<'_>| match value {
            ValueRef::I64(n) => *n,
            other => panic!("{other:?}"),
        };
        let mut sorter = Sorter::new(0, SortKeys::Group(1));
        let (mut records, mut expected) = (0, BTreeMap::new());
        for (key, row) in keys.zip(0..) {
            *expected.entry(key).or_insert(0) += row;
            let (key, row) = (ValueRef::I64(key), ValueRef::I64(row));
            let next = sorter.aggregates_next();
            if !next || !sorter.aggregate(&[key], (&[row], 1), &stepping) {
                for value in [key, key, row] {
                    sorter.push(value);
                }
                sorter.end_record(2);
                records += 1;
            }
        }
        let reserved: usize = sorter.groups.accums.iter().map(Vec::capacity).sum();
        assert_eq!(reserved, sorter.groups.reserved);
        assert!(reserved <= MAX_VALUES, "{reserved} values");
        assert!(sorter.sort().unwrap());
        let mut totals: Vec<(i64, i64)> = vec![];
        loop {
            let (key, row) = sorter.current().map(|r| (int(&r[0]), int(&r[1]))).unwrap();
            if sorter.new_group() {
                totals.push((key, 0));
            }
            let read = sorter.group_accums().map(|accums| int(&accums.unwrap()[0]));
            totals.last_mut().unwrap().1 += read.unwrap_or(row);
            if !sorter.advance() {
                break;
            }
        }
        // Not `assert_eq`, which would print every group
        assert!(totals.into_iter().eq(expected));
        records
    }

    fn records(keys: impl Iterator<Item = i64>) -> i64 {
        records_with(2, keys)
    }

    #[test]
    fn rows_are_aggregated_when_enough_keys_repeat() {
        let rows = 3 * FIRST;
        // The first rows are records, and later ones with the same keys are not
        assert_eq!(records((0..rows).map(|i| i % 10)), FIRST);
        assert_eq!(records((0..rows).map(|i| i % (FIRST / 2))), FIRST);
        assert_eq!(records(0..FIRST), FIRST);
        // Too few of the first rows repeat a key
        assert_eq!(records((0..rows).map(|i| i % FIRST)), rows);
        assert_eq!(records(0..rows), rows);
        // Sorted keys need more rows in a group
        assert_eq!(records((0..rows).map(|i| i / 2)), rows);
        assert!(records((0..rows).map(|i| i / 5)) < rows / 2);
        // Then keys may come in any order, and none of these is new
        let any_order = (0..FIRST).map(|i| i * 7_919 % (FIRST / 5));
        let sorted = |rows| (0..rows).map(|i| i / 5);
        assert_eq!(records(sorted(FIRST).chain(any_order)), FIRST);
    }

    /// The accumulators reach their limit while the keys are still in order: among the first rows, or later.
    #[test]
    fn sorted_keys_may_reach_the_most_values() {
        for width in [1_000, 100] {
            let groups = (MAX_VALUES / width) as i64;
            let rows = 5 * (groups + 3_000);
            let made = records_with(width as u16, (0..rows).map(|i| i / 5));
            // Four rows of each group are aggregated, but those of the first rows are records too
            let aggregated = 4 * groups - (FIRST - FIRST / 5).min(4 * groups);
            assert!((made - (rows - aggregated)).abs() <= 1, "{made}");
        }
    }

    /// Each of these stops part of the way. Then even a row of a group that has a record is one, and is still of that
    /// group.
    #[test]
    fn a_group_has_the_rows_before_and_after_the_groups_close() {
        let ten = || (0..FIRST).map(|i| i % 10);
        let again = || (0..100).map(|i| i % 10);
        // Few later rows repeat a key
        let unique = 10..5 * FIRST;
        let rows = ten().chain(unique.clone()).chain(again());
        assert_eq!(records(rows), FIRST + unique.end - 10 + 100);
        // The most groups, each with two rows
        let most = MAX_GROUPS as i64;
        let twice = (10..most + 1_000).flat_map(|i| [i, i]);
        let made = FIRST + (most - 10) + 2 * 1_000 + 100;
        assert_eq!(records(ten().chain(twice).chain(again())), made);
        // The most values, with 1,000 for each group. The first row of a group has none.
        let width = 1_000;
        let groups = (MAX_VALUES / width) as i64;
        let twice = (10..groups + 500).flat_map(|i| [i, i]);
        let made = FIRST + (groups - 10) + 2 * 500 + 100;
        assert_eq!(
            records_with(width as u16, ten().chain(twice).chain(again())),
            made
        );
        // The same when every group has its first row before any has its second
        let once = || 10..groups + 500;
        let rows = ten().chain(once()).chain(once()).chain(again());
        assert_eq!(records_with(width as u16, rows), made);
    }

    #[test]
    fn accumulators_are_reserved_as_groups_need_them() {
        let reserved = |width, groups| {
            let mut all = Groups::new();
            all.width = width;
            let added = (0..groups).filter(|_| all.add_accums().is_some()).count();
            (added, all.reserved)
        };
        assert_eq!(reserved(60_000, 1), (1, 60_000));
        assert_eq!(reserved(60_000, 3), (3, 240_000));
        assert_eq!(reserved(60_000, 100), (17, MAX_VALUES));
        assert_eq!(reserved(4, BLOCK + 1), (BLOCK + 1, 2 * 4 * BLOCK));
        assert_eq!(reserved(0, 1_000), (1_000, 0));
        assert_eq!(reserved(2 * MAX_VALUES, 1), (0, 0));
    }

    #[test]
    fn keys_with_one_hash_are_two_groups() {
        let mut groups = Groups::new();
        let records = Records {
            blocks: &[(0..3).map(ValueRef::I64).collect()],
            width: 1,
            keys: 1,
            weights: &[],
        };
        let mut find = |key: i64, next| groups.find(7, &[ValueRef::I64(key)], next, &records);
        assert_eq!(
            (0..3).map(|i| find(i, i as usize)).collect::<Vec<_>>(),
            [None; 3]
        );
        assert_eq!(
            (0..3).map(|i| find(i, 3)).collect::<Vec<_>>(),
            [Some(0), Some(1), Some(2)]
        );
    }
}
