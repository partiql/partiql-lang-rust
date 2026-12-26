//! A hash index of the elements of a list, for `x IN [1, 2, 3]`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

/// The index of a list that no row changes. It is made once `IN` has compared as many elements as the list has, so a
/// query over one row doesn't pay for it.
#[derive(Debug)]
pub struct ListIndex {
    len: usize,
    compared: AtomicUsize,
    /// `None` if the list can't be indexed.
    hashes: OnceLock<Option<ListHashes>>,
}

impl ListIndex {
    /// The fewest elements of a list that is indexed: for fewer, comparing each one is as fast.
    const MIN_LEN: usize = 4;

    /// The index, not made yet, of a list of `len` elements. `None` if the list is short.
    pub fn new(len: usize) -> Option<Self> {
        (len >= Self::MIN_LEN).then(|| ListIndex {
            len,
            compared: AtomicUsize::new(0),
            hashes: OnceLock::new(),
        })
    }

    /// Counts elements that were compared one by one.
    #[inline]
    pub fn add_compared(&self, elements: usize) {
        self.compared.fetch_add(elements, Ordering::Relaxed);
    }

    /// The hashes of the elements, made from `hashes` if it is time to. An element's is `Some(None)` for NULL and
    /// MISSING, and values that are `=` must have one. If an element has none, the list can't be indexed.
    #[inline]
    pub fn get<I>(&self, hashes: impl FnOnce() -> I) -> Option<&ListHashes>
    where
        I: Iterator<Item = Option<Option<u64>>>,
    {
        if self.compared.load(Ordering::Relaxed) < self.len {
            return None;
        }
        self.hashes
            .get_or_init(|| ListHashes::new(self.len, hashes()))
            .as_ref()
    }
}

/// The positions of the elements of a list by hash. It has eight bytes per element: the list is bounded by the text of
/// the query, so no limit counts them.
#[derive(Debug)]
pub struct ListHashes {
    /// The low half of an element's hash, then its position, sorted.
    entries: Vec<u64>,
    has_absent: bool,
}

impl ListHashes {
    fn new(len: usize, hashes: impl Iterator<Item = Option<Option<u64>>>) -> Option<Self> {
        let mut entries = Vec::with_capacity(len);
        let mut has_absent = false;
        for (position, hash) in hashes.enumerate() {
            match hash? {
                Some(hash) => {
                    let position = u32::try_from(position).ok()?;
                    entries.push(hash << 32 | u64::from(position));
                }
                None => has_absent = true,
            }
        }
        entries.sort_unstable();
        Some(ListHashes {
            entries,
            has_absent,
        })
    }

    /// Whether an element is NULL or MISSING.
    pub fn has_absent(&self) -> bool {
        self.has_absent
    }

    /// The positions of the elements that may `=` a value with this hash, in order: no other element does.
    pub fn candidates(&self, hash: u64) -> impl Iterator<Item = usize> + '_ {
        let first = hash << 32;
        let start = self.entries.partition_point(|entry| *entry < first);
        self.entries[start..]
            .iter()
            .take_while(move |entry| (*entry ^ first) >> 32 == 0)
            .map(|entry| *entry as u32 as usize)
    }
}
