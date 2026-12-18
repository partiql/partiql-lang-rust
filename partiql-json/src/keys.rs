//! The key sets of `WITH UNIQUE KEYS`.
//!
//! Each open object has a set of its keys. An entry is 16 bytes: the key's hash and where its bytes are, in the
//! text or, for a key with an escape, in the parser's key buffer. Nothing is copied for a key without an escape.
//! The hash is std's keyed SipHash, because keys come from untrusted text.
//!
//! Sets are pooled across objects, so a text of many small objects allocates a few sets, not one each. Clearing a
//! set costs its capacity, not its length, so a set that grew past [`POOLED_CAPACITY`] is dropped when its object
//! closes. Without that, one wide object followed by many small ones would cost quadratic time.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;

/// The largest capacity, in slots, of a set that goes back to the pool.
pub(crate) const POOLED_CAPACITY: usize = 1024;

/// The most sets the pool keeps. Objects nest at most 255 deep, so more are never open at once.
const POOL_SIZE: usize = 256;

const EMPTY: u32 = u32::MAX;

/// Set in [`Slot::start`] when the key's bytes are in the key buffer, not the text.
pub(crate) const IN_KEY_BUFFER: u32 = 1 << 31;

#[derive(Clone, Copy)]
struct Slot {
    hash: u64,
    /// Where the key starts, with [`IN_KEY_BUFFER`] set for the key buffer.
    start: u32,
    /// The key's length in bytes, or [`EMPTY`].
    len: u32,
}

const EMPTY_SLOT: Slot = Slot {
    hash: 0,
    start: 0,
    len: EMPTY,
};

/// An open-addressing set of keys, with linear probing and a power-of-two capacity.
pub(crate) struct KeySet {
    slots: Vec<Slot>,
    len: usize,
}

impl KeySet {
    fn new() -> Self {
        KeySet {
            slots: vec![EMPTY_SLOT; 8],
            len: 0,
        }
    }

    pub(crate) fn capacity(&self) -> usize {
        self.slots.len()
    }

    fn clear(&mut self) {
        self.slots.fill(EMPTY_SLOT);
        self.len = 0;
    }

    /// Adds a key, and says whether it was new. `bytes` reads a key's bytes from its start and length.
    pub(crate) fn insert<'a>(
        &mut self,
        hash: u64,
        start: u32,
        key: &[u8],
        bytes: impl Fn(u32, u32) -> &'a [u8],
    ) -> bool {
        // Keep the load at most 3/4.
        if (self.len + 1) * 4 > self.slots.len() * 3 {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let mut i = (hash as usize) & mask;
        loop {
            let s = self.slots[i];
            if s.len == EMPTY {
                // A key is at most 150,000 bytes, so its length is never EMPTY.
                self.slots[i] = Slot {
                    hash,
                    start,
                    len: key.len() as u32,
                };
                self.len += 1;
                return true;
            }
            if s.hash == hash && s.len as usize == key.len() && bytes(s.start, s.len) == key {
                return false;
            }
            i = (i + 1) & mask;
        }
    }

    fn grow(&mut self) {
        let doubled = vec![EMPTY_SLOT; self.slots.len() * 2];
        let old = std::mem::replace(&mut self.slots, doubled);
        let mask = self.slots.len() - 1;
        for s in old.into_iter().filter(|s| s.len != EMPTY) {
            let mut i = (s.hash as usize) & mask;
            while self.slots[i].len != EMPTY {
                i = (i + 1) & mask;
            }
            self.slots[i] = s;
        }
    }
}

/// The hasher and the pool of empty sets.
pub(crate) struct KeySets {
    hasher: RandomState,
    pool: Vec<KeySet>,
}

impl KeySets {
    pub(crate) fn new() -> Self {
        KeySets {
            hasher: RandomState::new(),
            pool: Vec::new(),
        }
    }

    pub(crate) fn hash(&self, key: &[u8]) -> u64 {
        self.hasher.hash_one(key)
    }

    /// An empty set, from the pool if it has one.
    pub(crate) fn take(&mut self) -> KeySet {
        self.pool.pop().unwrap_or_else(KeySet::new)
    }

    /// Returns a set to the pool, unless it grew too large to clear cheaply.
    pub(crate) fn give_back(&mut self, mut set: KeySet) {
        if set.capacity() <= POOLED_CAPACITY && self.pool.len() < POOL_SIZE {
            set.clear();
            self.pool.push(set);
        }
    }

    #[cfg(test)]
    pub(crate) fn pooled(&self) -> usize {
        self.pool.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_repeats_by_bytes() {
        let sets = KeySets::new();
        let text = b"abcabd";
        let mut set = KeySet::new();
        let bytes = |s: u32, l: u32| &text[s as usize..(s + l) as usize];
        assert!(set.insert(sets.hash(b"abc"), 0, b"abc", bytes));
        assert!(set.insert(sets.hash(b"abd"), 3, b"abd", bytes));
        assert!(!set.insert(sets.hash(b"abc"), 0, b"abc", bytes));
        for i in 0..1000u32 {
            let k = i.to_string();
            // Each key is new: its bytes are compared, not its start.
            assert!(set.insert(sets.hash(k.as_bytes()), 0, k.as_bytes(), |_, _| b"#"));
        }
        assert!(set.capacity() >= 1336);
    }

    #[test]
    fn a_large_set_is_not_pooled() {
        let mut sets = KeySets::new();
        let mut big = sets.take();
        for i in 0..2000u32 {
            let k = i.to_string();
            big.insert(sets.hash(k.as_bytes()), 0, k.as_bytes(), |_, _| b"#");
        }
        assert!(big.capacity() > POOLED_CAPACITY);
        sets.give_back(big);
        assert_eq!(sets.pooled(), 0);
        let small = sets.take();
        sets.give_back(small);
        assert_eq!(sets.pooled(), 1);
    }
}
