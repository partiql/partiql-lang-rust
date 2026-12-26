//! A hash index of the elements of a list, for `x IN [1, 2, 3]`.

/// The positions of the elements of a list that no row changes, by hash, to find the ones that may `=` a value.
/// It holds eight bytes per element: the list of a query is bounded by its text, so no limit counts the index.
#[derive(Debug)]
pub struct ListIndex {
    /// The low half of an element's hash, then its position, sorted.
    entries: Vec<u64>,
    has_absent: bool,
}

impl ListIndex {
    /// The fewest elements of a list that is indexed: for fewer, comparing each one is as fast.
    const MIN_ELEMENTS: usize = 4;

    /// The index of a list from the hash of each element, which is `Some(None)` for NULL and MISSING. Values that
    /// are `=` must have one hash. `None` if an element has none, or if the list is short.
    pub fn new(hashes: impl Iterator<Item = Option<Option<u64>>>) -> Option<Self> {
        let (len, _) = hashes.size_hint();
        if len < Self::MIN_ELEMENTS {
            return None;
        }
        let mut index = ListIndex {
            entries: Vec::with_capacity(len),
            has_absent: false,
        };
        for (position, hash) in hashes.enumerate() {
            match hash? {
                Some(hash) => {
                    let position = u32::try_from(position).ok()?;
                    index.entries.push(hash << 32 | u64::from(position));
                }
                None => index.has_absent = true,
            }
        }
        index.entries.sort_unstable();
        Some(index)
    }

    /// Whether an element is NULL or MISSING.
    pub fn has_absent(&self) -> bool {
        self.has_absent
    }

    /// The positions of the elements that may `=` a value with this hash: no other element does.
    pub fn candidates(&self, hash: u64) -> impl Iterator<Item = usize> + '_ {
        let first = hash << 32;
        let start = self.entries.partition_point(|entry| *entry < first);
        self.entries[start..]
            .iter()
            .take_while(move |entry| (*entry ^ first) >> 32 == 0)
            .map(|entry| *entry as u32 as usize)
    }
}
