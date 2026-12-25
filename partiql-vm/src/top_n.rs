use crate::compare::{contains_json, is_key_scalar};
use crate::hash_table::HashTable;
use crate::value::ValueRef;

/// The most distinct keys of dropped records that are kept. Past it, every later record is kept.
const MAX_DROPPED: usize = 1 << 14;
/// The fewest records to add before the worst are dropped again.
const FEWEST_MORE: usize = 16;

/// ORDER BY with a LIMIT: the sorter drops a record when at least as many as LIMIT and OFFSET take come before it.
///
/// A sort of every record refuses to compare a sort key of type JSON. A later record may have one and tie with a
/// dropped record on the keys before it, so the keys of the dropped records are kept, each once. For one sort key they
/// are at most two.
pub(crate) struct TopN {
    /// How many records LIMIT and OFFSET take.
    pub keep: usize,
    /// Whether the first `keep` records are the best so far, in order.
    pub trimmed: bool,
    /// Whether records may still be dropped.
    drops: bool,
    /// The sort keys of each dropped record, with only whether the last is a value.
    dropped: HashTable,
    /// How many keys that has.
    distinct: usize,
}

impl TopN {
    pub fn new(keep: usize) -> Self {
        TopN {
            keep,
            trimmed: false,
            drops: true,
            dropped: HashTable::new(0),
            distinct: 0,
        }
    }

    pub fn drops(&self) -> bool {
        self.drops
    }

    pub fn stop(&mut self) {
        self.drops = false;
    }

    /// Whether to drop the worst of `len` records.
    pub fn is_full(&self, len: usize) -> bool {
        self.drops && len >= self.keep.saturating_add(self.keep.max(FEWEST_MORE))
    }

    /// Note that a record with these sort keys is dropped, and give whether it may be. If not, none is from then on.
    pub fn drop_record<'k>(
        &mut self,
        keys: &[ValueRef<'k>],
        copy: impl Fn(ValueRef<'k>) -> ValueRef<'static>,
    ) -> bool {
        let Some((last, earlier)) = keys.split_last() else {
            return false;
        };
        // Equal scalars under `eqg` are equal as ORDER BY compares them too, which is not so for every collection
        self.drops = self.drops
            && self.distinct < MAX_DROPPED
            && earlier.iter().all(is_key_scalar)
            && !contains_json(last);
        if self.drops {
            let mut key = earlier.to_vec();
            key.push(ValueRef::Bool(present(last)));
            let copied = || key.iter().map(|value| copy(*value)).collect();
            self.distinct += usize::from(self.dropped.insert(&key, copied));
        }
        self.drops
    }

    /// The distinct sort keys of the dropped records. The last is some value or NULL, as it was one or was not.
    pub fn dropped(&self) -> impl Iterator<Item = Vec<ValueRef<'static>>> + '_ {
        self.dropped.keys().map(|key| {
            let mut key = key.to_vec();
            if let Some(last @ ValueRef::Bool(false)) = key.last_mut() {
                *last = ValueRef::Null;
            }
            key
        })
    }
}

/// Whether a sort key is a value, not NULL or MISSING, which ORDER BY compares.
pub(crate) fn present(value: &ValueRef<'_>) -> bool {
    !matches!(value, ValueRef::Missing | ValueRef::Null)
}
