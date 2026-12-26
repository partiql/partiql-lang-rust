use crate::compare::contains_json;
use crate::plan::SortOrder;
use crate::sorter::compare_keys;
use crate::value::ValueRef;
use std::mem::replace;

/// The most distinct sort keys of dropped records to note, or as many as the records held if those are more. Past it,
/// every later record is kept. Only the keys that were sorted count, so about twice as many can be noted.
const MAX_DROPPED: usize = 1 << 14;
/// How many keys to add before they are sorted and each kept once.
const MAX_UNSORTED: usize = 1 << 12;
/// The fewest records to hold before the worst are dropped, and how many times those that are kept. Each time sorts all
/// of them, so with fewer an ORDER BY of not many more rows than LIMIT takes would be slower than one whole sort.
const FEWEST_HELD: usize = 8192;
const TIMES_KEPT: usize = 16;

/// ORDER BY with a LIMIT: the sorter drops a record when at least as many as LIMIT and OFFSET take come before it.
///
/// A sort of every record refuses to compare a sort key of type JSON. A later record may have one and tie with a
/// dropped record on the keys before it, so the keys of the dropped records are noted. When the keys before the last
/// are mostly unique, those are too many, and every record is kept. After a record with a sort key of type JSON every
/// record is kept too, so that a comparison with it is refused as in the sort of every record.
///
/// This limits the records, not the strings and collections in them: those stay in the sorter's bank until it is reset,
/// also when their record is dropped. A row that is dropped before it is inserted copies nothing there.
pub(crate) struct TopN {
    /// How many records LIMIT and OFFSET take.
    pub keep: usize,
    /// Whether to compare a row with the worst record before it is inserted. The first `keep` records are then the best
    /// so far, in order.
    pub compares: bool,
    /// How many records to hold before the worst are dropped. None are once it is `usize::MAX`.
    full: usize,
    /// The sort keys of the dropped records, one after another. The last of each is `true` for any value and NULL for
    /// none.
    dropped: Vec<ValueRef<'static>>,
    /// Where the keys that were sorted start in `dropped`, in order. The keys after them may be there twice.
    sorted: Vec<usize>,
    /// How many keys were added after those.
    unsorted: usize,
    /// For one sort key: whether a record without and with a value for it was dropped.
    noted: [bool; 2],
}

impl TopN {
    pub fn new(keep: usize) -> Self {
        TopN {
            keep,
            compares: false,
            full: keep.saturating_mul(TIMES_KEPT).max(FEWEST_HELD),
            dropped: Vec::new(),
            sorted: Vec::new(),
            unsorted: 0,
            noted: [false; 2],
        }
    }

    /// Keep every record from now on.
    pub fn stop(&mut self) {
        self.compares = false;
        self.full = usize::MAX;
    }

    /// Whether to drop the worst of `len` records.
    pub fn is_full(&self, len: usize) -> bool {
        len >= self.full
    }

    /// Note that a record with these sort keys is dropped, and give whether it may be. If not, none is from then on.
    pub fn drop_record<'k>(
        &mut self,
        orders: &[SortOrder],
        keys: &[ValueRef<'k>],
        copy: impl Fn(ValueRef<'k>) -> ValueRef<'static>,
    ) -> bool {
        if keys.iter().any(contains_json) || self.has_noted_most() {
            self.stop();
            return false;
        }
        self.note(orders, keys, copy);
        true
    }

    /// Whether to note no more keys.
    pub fn has_noted_most(&self) -> bool {
        self.sorted.len() >= self.full.max(MAX_DROPPED)
    }

    /// Note that a record with these sort keys is dropped. None is a value of type JSON.
    pub fn note<'k>(
        &mut self,
        orders: &[SortOrder],
        keys: &[ValueRef<'k>],
        copy: impl Fn(ValueRef<'k>) -> ValueRef<'static>,
    ) {
        let Some((last, earlier)) = keys.split_last() else {
            return;
        };
        let has_last = present(last);
        if earlier.is_empty() && replace(&mut self.noted[usize::from(has_last)], true) {
            return;
        }
        let last = [match has_last {
            true => ValueRef::Bool(true),
            false => ValueRef::Null,
        }];
        let (before, after) = orders.split_at(earlier.len());
        let find = |&start: &usize| {
            let (key, key_last) = self.dropped[start..][..keys.len()].split_at(earlier.len());
            compare_keys(before, key, earlier).then_with(|| compare_keys(after, key_last, &last))
        };
        if self.sorted.is_empty() || self.sorted.binary_search_by(find).is_err() {
            for value in earlier {
                self.dropped.push(copy(*value));
            }
            self.dropped.extend(last);
            self.unsorted += 1;
            if self.unsorted >= MAX_UNSORTED.max(self.sorted.len()) {
                self.sort(orders);
            }
        }
    }

    /// Sort the keys of the dropped records, and keep each once.
    fn sort(&mut self, orders: &[SortOrder]) {
        let key = |start: usize| &self.dropped[start..][..orders.len()];
        let mut starts: Vec<usize> = (0..self.dropped.len()).step_by(orders.len()).collect();
        starts.sort_by(|&a, &b| compare_keys(orders, key(a), key(b)));
        starts.dedup_by(|a, b| compare_keys(orders, key(*a), key(*b)).is_eq());
        self.dropped = starts
            .iter()
            .flat_map(|&start| key(start))
            .copied()
            .collect();
        self.sorted = (0..self.dropped.len()).step_by(orders.len()).collect();
        self.unsorted = 0;
    }

    /// The sort keys of the dropped records, of `keys` each, with some value or NULL as the last.
    pub fn dropped(&self, keys: usize) -> impl Iterator<Item = &[ValueRef<'static>]> {
        self.dropped.chunks_exact(keys)
    }
}

/// Whether a sort key is a value, not NULL or MISSING, which ORDER BY compares.
pub(crate) fn present(value: &ValueRef<'_>) -> bool {
    !matches!(value, ValueRef::Missing | ValueRef::Null)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each key is kept once, also past the most that are unsorted, and at the most distinct keys no more are taken.
    #[test]
    fn notes_each_key_once() {
        let ascending = SortOrder {
            desc: false,
            nulls_first: false,
        };
        let orders = vec![ascending; 2];
        let mut top = TopN::new(1);
        let mut drop = |a: i64, b| {
            top.drop_record(&orders, &[ValueRef::I64(a), b], |value| {
                assert!(matches!(value, ValueRef::I64(_)));
                ValueRef::I64(a)
            })
        };
        for n in 0..3 * MAX_UNSORTED as i64 {
            assert!(drop(n * 7 % 1_000, ValueRef::I64(n)));
            assert!(drop(n % 10, ValueRef::Missing));
        }
        top.sort(&orders);
        assert_eq!(top.dropped(2).count(), 1_010);
        let first: Vec<_> = top
            .dropped(2)
            .take(3)
            .map(|key| format!("{key:?}"))
            .collect();
        assert_eq!(
            first,
            [
                "[I64(0), Bool(true)]",
                "[I64(0), Null]",
                "[I64(1), Bool(true)]"
            ]
        );

        let mut top = TopN::new(1);
        let taken = (0..10 * MAX_DROPPED as i64)
            .take_while(|&n| {
                let keys = [ValueRef::I64(n), ValueRef::Null];
                top.drop_record(&orders, &keys, |_| ValueRef::I64(n))
            })
            .count();
        assert_eq!(taken, MAX_DROPPED);
        assert!(!top.is_full(usize::MAX - 1));
    }
}
