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

    /// Adds a key of `len` bytes, and says whether it was new. `bytes` reads a stored key's bytes from its start and
    /// length.
    ///
    /// Returns `None` if the probe finds no empty slot. The load factor makes that unreachable, but a uniqueness
    /// check on untrusted text must fail closed, so the caller turns `None` into an internal error instead of
    /// accepting the key.
    pub(crate) fn insert<'a>(
        &mut self,
        hash: u64,
        start: u32,
        len: u32,
        key: &[u8],
        bytes: impl Fn(u32, u32) -> &'a [u8],
    ) -> Option<bool> {
        // Keep the load at most 3/4.
        if self.len.saturating_add(1).saturating_mul(4) > self.slots.len().saturating_mul(3) {
            self.grow();
        }
        let mask = self.slots.len().saturating_sub(1);
        let mut i = slot_index(hash, mask);
        // The load is at most 3/4, so an empty slot comes within the capacity.
        for _ in 0..self.slots.len() {
            let Some(s) = self.slots.get_mut(i) else {
                break;
            };
            if s.len == EMPTY {
                // A key is at most 150,000 bytes, so its length is never EMPTY.
                *s = Slot { hash, start, len };
                self.len = self.len.saturating_add(1);
                return Some(true);
            }
            if s.hash == hash && s.len == len && bytes(s.start, s.len) == key {
                return Some(false);
            }
            i = i.wrapping_add(1) & mask;
        }
        None
    }

    fn grow(&mut self) {
        let doubled = vec![EMPTY_SLOT; self.slots.len().saturating_mul(2)];
        let old = std::mem::replace(&mut self.slots, doubled);
        let mask = self.slots.len().saturating_sub(1);
        for s in old.into_iter().filter(|s| s.len != EMPTY) {
            let mut i = slot_index(s.hash, mask);
            while let Some(slot) = self.slots.get_mut(i) {
                if slot.len == EMPTY {
                    *slot = s;
                    break;
                }
                i = i.wrapping_add(1) & mask;
            }
        }
    }
}

/// The slot where a probe for `hash` starts: its low bits.
fn slot_index(hash: u64, mask: usize) -> usize {
    let mask = u64::try_from(mask).unwrap_or(u64::MAX);
    usize::try_from(hash & mask).unwrap_or(0)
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
        assert_eq!(
            set.insert(sets.hash(b"abc"), 0, 3, b"abc", bytes),
            Some(true)
        );
        assert_eq!(
            set.insert(sets.hash(b"abd"), 3, 3, b"abd", bytes),
            Some(true)
        );
        assert_eq!(
            set.insert(sets.hash(b"abc"), 0, 3, b"abc", bytes),
            Some(false)
        );
        for i in 0..1000u32 {
            let k = i.to_string();
            // Each key is new: its bytes are compared, not its start.
            assert_eq!(
                set.insert(
                    sets.hash(k.as_bytes()),
                    0,
                    k.len() as u32,
                    k.as_bytes(),
                    |_, _| b"#"
                ),
                Some(true)
            );
        }
        assert!(set.capacity() >= 1336);
    }

    #[test]
    fn a_full_table_fails_closed() {
        // A table with no empty slot, which `insert` never makes: a new key is neither new nor a repeat.
        let sets = KeySets::new();
        let mut set = KeySet {
            slots: vec![
                Slot {
                    hash: 0,
                    start: 0,
                    len: 1,
                };
                8
            ],
            len: 0,
        };
        assert_eq!(set.insert(sets.hash(b"ab"), 0, 2, b"ab", |_, _| b"#"), None);
    }

    #[test]
    fn a_large_set_is_not_pooled() {
        let mut sets = KeySets::new();
        let mut big = sets.take();
        for i in 0..2000u32 {
            let k = i.to_string();
            big.insert(
                sets.hash(k.as_bytes()),
                0,
                k.len() as u32,
                k.as_bytes(),
                |_, _| b"#",
            );
        }
        assert!(big.capacity() > POOLED_CAPACITY);
        sets.give_back(big);
        assert_eq!(sets.pooled(), 0);
        let small = sets.take();
        sets.give_back(small);
        assert_eq!(sets.pooled(), 1);
    }
}
