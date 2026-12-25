use crate::compare::{eqg_rows, EqgHasher};
use crate::error::EngineError;
use crate::value::ValueRef;
use rustc_hash::FxHashMap;
use std::collections::hash_map::Entry;

/// The most values the accumulators of a GROUP BY may take, counting a group as at least one. A value is 40 bytes on
/// a 64-bit target, so this is about 40 MiB.
const MAX_VALUES: usize = 1 << 20;

/// After this many groups, a GROUP BY whose rows are nearly all their own group stops looking for repeats: fewer than
/// one row in [`FEW_REPEATS`] joined a group that was there.
const SAMPLE: usize = 1 << 14;
const FEW_REPEATS: usize = 64;

/// How many entries keep their memory from one run to the next.
const KEPT: usize = 1024;

/// GROUP BY: the groups whose rows are aggregated as they are read. The first row of a group is a record of the
/// sorter, at the same index as the group here, and a later row only steps the group's accumulators. Once this is
/// full, it takes no more rows: each one is a record, which the stable sort puts after its group's first.
pub(crate) struct Groups {
    hasher: EqgHasher,
    /// The group with each hash of its key. When two keys have one hash, the later group has the next free one.
    by_hash: FxHashMap<u64, usize>,
    /// The accumulators of each group, one group after another, in the sorter's bank.
    accums: Vec<ValueRef<'static>>,
    /// How many accumulators a group has.
    width: usize,
    len: usize,
    /// How many rows joined a group that was there.
    repeats: usize,
    full: bool,
    /// The first error of an aggregate in each group that has one.
    errors: FxHashMap<usize, EngineError>,
}

impl Groups {
    pub fn new() -> Self {
        Groups {
            hasher: EqgHasher::new(),
            by_hash: FxHashMap::default(),
            accums: Vec::new(),
            width: 0,
            len: 0,
            repeats: 0,
            full: false,
            errors: FxHashMap::default(),
        }
    }

    /// Drop the groups of a previous run, and the memory of many groups.
    pub fn reset(&mut self) {
        self.by_hash.clear();
        self.by_hash.shrink_to(KEPT);
        self.accums.clear();
        self.accums.shrink_to(KEPT);
        self.len = 0;
        self.repeats = 0;
        self.full = false;
        self.errors.clear();
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether another row may join a group.
    pub fn has_room(&self) -> bool {
        !self.full
    }

    /// The group of a row whose `eqg` keys are `key`, with `width` accumulators, and whether it is new. None when
    /// there is no room for a new one, and then for no later row either. `key_of` reads the key of a group.
    pub fn join<'k>(
        &mut self,
        key: &[ValueRef<'_>],
        width: usize,
        key_of: impl Fn(usize) -> &'k [ValueRef<'static>],
    ) -> Option<(usize, bool)> {
        let mut hash = self.hasher.hash_row(key);
        let slot = loop {
            match self.by_hash.entry(hash) {
                Entry::Vacant(slot) => break slot,
                Entry::Occupied(slot) if eqg_rows(key_of(*slot.get()), key) => {
                    self.repeats += 1;
                    return Some((*slot.get(), false));
                }
                Entry::Occupied(_) => hash = hash.wrapping_add(1),
            }
        };
        if (self.len + 1) * width.max(1) > MAX_VALUES
            || (self.len == SAMPLE && self.repeats < SAMPLE / FEW_REPEATS)
        {
            self.full = true;
            self.by_hash = FxHashMap::default();
            return None;
        }
        slot.insert(self.len);
        self.width = width;
        self.accums
            .resize(self.accums.len() + width, ValueRef::Missing);
        self.len += 1;
        Some((self.len - 1, true))
    }

    pub fn accums(&self, group: usize) -> &[ValueRef<'static>] {
        &self.accums[group * self.width..][..self.width]
    }

    pub fn accums_mut(&mut self, group: usize) -> &mut [ValueRef<'static>] {
        &mut self.accums[group * self.width..][..self.width]
    }

    /// Keep an aggregate's error until the group's turn to be read, unless the group has one.
    pub fn fail(&mut self, group: usize, error: EngineError) {
        self.errors.entry(group).or_insert(error);
    }

    pub fn take_error(&mut self, group: usize) -> Option<EngineError> {
        self.errors.remove(&group)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Adds a row of each key, and gives how many groups there were when one had no room.
    fn fill(groups: &mut Groups, width: usize, keys: impl Iterator<Item = i64>) -> Option<usize> {
        let mut seen: Vec<[ValueRef<'static>; 1]> = vec![];
        for key in keys {
            let key = [ValueRef::I64(key)];
            match groups.join(&key, width, |group| &seen[group]) {
                Some((group, true)) => {
                    assert_eq!(group, seen.len());
                    seen.push(key);
                }
                Some((group, false)) => assert!(eqg_rows(&seen[group], &key)),
                None => {
                    assert!(!groups.has_room());
                    return Some(seen.len());
                }
            }
        }
        None
    }

    #[test]
    fn groups_stop_when_few_rows_repeat() {
        let mut groups = Groups::new();
        let many = 0..2 * SAMPLE as i64;
        assert_eq!(fill(&mut groups, 2, many.clone()), Some(SAMPLE));
        groups.reset();
        // Each key twice
        assert_eq!(fill(&mut groups, 2, many.clone().map(|i| i / 2)), None);
        groups.reset();
        assert_eq!(fill(&mut groups, 2, many.map(|i| i % 10)), None);
        assert_eq!(groups.len(), 10);
    }

    #[test]
    fn groups_stop_at_the_most_values() {
        let mut groups = Groups::new();
        let width = MAX_VALUES / 100;
        assert_eq!(fill(&mut groups, width, 0..200), Some(100));
        groups.reset();
        assert!(groups.accums.capacity() <= KEPT);
    }
}
