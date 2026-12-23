//! A cache of decoded stored graphs, kept across the statements of one session.
//!
//! Decoding a stored graph parses its whole row and builds its index again, which takes most of a
//! second at a million edges. The cache keeps each decoded graph by where it is stored: its open
//! database, table and row, where it starts in the row, and the LMDB transaction whose snapshot
//! the row was read from. Any commit to a database gives it a new transaction id, so a commit
//! drops every entry of that database, made in this process or another one. A session also drops
//! them itself when it commits a write.
//!
//! Entries count against a memory cap (`--graph-cache-bytes`), and the least recently used go
//! first. A hit charges the units its decode did, once per statement, so the graph work counted
//! (`used()`) is the same with and without the cache; see [`crate::row_codec::GraphRead`].

use partiql_vm::value::VmGraph;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

/// The default of `--graph-cache-bytes`, 1 GiB, the size of the database's map: enough for a
/// 1M-edge graph of small tuple payloads (about 490 MB by [`estimated_bytes`]).
pub const DEFAULT_GRAPH_CACHE_BYTES: usize = 1 << 30;

/// A decoded graph keeps about 406 bytes per element for small tuple payloads, which take about 48
/// bytes per element in their row (PQLITE.md), so about 9 bytes per stored byte.
const KEPT_BYTES_PER_STORED_BYTE: usize = 9;
/// A decoded value takes at least 48 bytes (`ValueOwned`), however few bytes it is stored in, such
/// as a NULL in a payload list.
const KEPT_BYTES_PER_UNIT: usize = 48;

/// The memory a decoded graph is counted at: whichever is larger of 9 bytes per byte stored and
/// 48 bytes per decode unit (node, edge or payload value). An estimate from the measured decode,
/// at or above it for small tuple payloads and for lists of NULLs.
pub fn estimated_bytes(stored_bytes: usize, units: usize) -> usize {
    stored_bytes
        .saturating_mul(KEPT_BYTES_PER_STORED_BYTE)
        .max(units.saturating_mul(KEPT_BYTES_PER_UNIT))
}

/// How many leading bytes of a stored graph an entry keeps, to check a hit: the graph's header.
const HEAD_BYTES: usize = crate::graph_codec::GRAPH_HEADER_BYTES;

/// Where a stored graph is: an open database (by [`crate::storage::HeedDB::id`]), a row of one
/// of its tables, and where the graph starts in the row's bytes. A statement charges each place
/// once.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GraphPlace {
    db: u64,
    table: Arc<str>,
    row: u64,
    offset: usize,
}

impl GraphPlace {
    /// The graph that starts at byte `offset` of row `row` of `table` in database `db`.
    pub fn new(db: u64, table: Arc<str>, row: u64, offset: usize) -> Self {
        GraphPlace {
            db,
            table,
            row,
            offset,
        }
    }
}

/// A stored graph as read in one snapshot: its place and the commit id the snapshot holds. A
/// commit gives a new id, so it makes every key of the older snapshot unreachable.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GraphKey {
    place: GraphPlace,
    txn: u64,
}

impl GraphKey {
    /// The graph at `place`, as read in the snapshot of commit `txn`.
    pub fn new(place: GraphPlace, txn: u64) -> Self {
        GraphKey { place, txn }
    }
}

/// A cached graph: the decoded graph, the units its decode charged, and how many bytes it took
/// in its row.
#[derive(Debug, Clone)]
pub struct CachedGraph {
    pub graph: Arc<VmGraph>,
    pub units: usize,
    pub stored_bytes: usize,
}

struct Entry {
    cached: CachedGraph,
    head: [u8; HEAD_BYTES],
    size: usize,
    tick: u64,
}

#[derive(Default)]
struct Inner {
    /// Per database, the transaction every entry of it was read in; entries of older ones are
    /// gone. Each database counts its transactions on its own. One 16-byte entry stays per
    /// database the cache has seen: a pqlite session opens one, so this does not grow with use.
    txns: HashMap<u64, u64>,
    entries: HashMap<GraphKey, Entry>,
    /// Entries by last use, oldest first.
    by_use: BTreeMap<u64, GraphKey>,
    tick: u64,
    bytes: usize,
    hits: u64,
    misses: u64,
}

impl Inner {
    /// Drops every entry of `key`'s database if `key`'s transaction is newer than theirs.
    /// Returns whether entries of that transaction may be kept: not for one older than the
    /// database's entries.
    fn at_txn(&mut self, key: &GraphKey) -> bool {
        let (db, txn) = (key.place.db, key.txn);
        let seen = self.txns.get(&db).copied().unwrap_or(0);
        if txn > seen {
            if seen > 0 {
                self.drop_db(db);
            }
            self.txns.insert(db, txn);
        }
        txn >= seen
    }

    /// Drops every entry of database `db`.
    fn drop_db(&mut self, db: u64) {
        let gone: Vec<GraphKey> = self
            .entries
            .keys()
            .filter(|k| k.place.db == db)
            .cloned()
            .collect();
        for key in gone {
            if let Some(e) = self.entries.remove(&key) {
                self.by_use.remove(&e.tick);
                self.bytes -= e.size;
            }
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.by_use.clear();
        self.bytes = 0;
    }

    fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }
}

/// Decoded stored graphs within a memory cap, least recently used first out.
pub struct GraphCache {
    cap: usize,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for GraphCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.lock();
        f.debug_struct("GraphCache")
            .field("cap", &self.cap)
            .field("entries", &inner.entries.len())
            .field("bytes", &inner.bytes)
            .finish()
    }
}

impl GraphCache {
    /// A cache that keeps at most `cap` bytes of decoded graphs, by [`estimated_bytes`]. A cap of
    /// 0 keeps nothing.
    pub fn new(cap: usize) -> Self {
        GraphCache {
            cap,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// The memory cap.
    pub fn cap(&self) -> usize {
        self.cap
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic while the lock was held leaves whole entries behind, never half of one
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The graph at `key`, whose stored bytes start with `stored`, if `fits` takes its units, and
    /// marks it used. `None`, counted as a miss, if it is not cached, if `stored` does not start
    /// with the bytes it was decoded from, or if `fits` refuses it.
    ///
    /// `fits` runs with the cache's lock released, so it may take other locks (a statement's
    /// budget) without setting a lock order between them and the cache.
    pub fn get(
        &self,
        key: &GraphKey,
        stored: &[u8],
        fits: impl FnOnce(usize) -> bool,
    ) -> Option<CachedGraph> {
        let found = {
            let mut inner = self.lock();
            match inner.at_txn(key) {
                true => inner.entries.get(key).and_then(|e| {
                    let same = stored.len() >= e.cached.stored_bytes
                        && stored.starts_with(&e.head[..HEAD_BYTES.min(e.cached.stored_bytes)]);
                    same.then(|| e.cached.clone())
                }),
                false => None,
            }
        };
        let hit = found.filter(|cached| fits(cached.units));
        let mut inner = self.lock();
        match &hit {
            Some(_) => {
                inner.hits += 1;
                // The entry may have gone while the lock was released; the hit stands
                let tick = inner.next_tick();
                if let Some(old) = inner
                    .entries
                    .get_mut(key)
                    .map(|e| std::mem::replace(&mut e.tick, tick))
                {
                    inner.by_use.remove(&old);
                    inner.by_use.insert(tick, key.clone());
                }
            }
            None => inner.misses += 1,
        }
        hit
    }

    /// Keeps `cached`, decoded from `stored` (its bytes in the row), at `key`, dropping the least
    /// recently used entries to fit the cap. A graph larger than the cap is not kept, and neither
    /// is one read in a transaction older than the entries'.
    pub fn insert(&self, key: GraphKey, stored: &[u8], cached: CachedGraph) {
        let size = estimated_bytes(cached.stored_bytes, cached.units);
        if size > self.cap {
            return;
        }
        let mut inner = self.lock();
        if !inner.at_txn(&key) {
            return;
        }
        if let Some(old) = inner.entries.remove(&key) {
            inner.by_use.remove(&old.tick);
            inner.bytes -= old.size;
        }
        while inner.bytes + size > self.cap {
            let Some((_, oldest)) = inner.by_use.pop_first() else {
                break;
            };
            if let Some(gone) = inner.entries.remove(&oldest) {
                inner.bytes -= gone.size;
            }
        }
        let mut head = [0u8; HEAD_BYTES];
        let n = HEAD_BYTES.min(stored.len());
        head[..n].copy_from_slice(&stored[..n]);
        let tick = inner.next_tick();
        inner.by_use.insert(tick, key.clone());
        inner.bytes += size;
        inner.entries.insert(
            key,
            Entry {
                cached,
                head,
                size,
                tick,
            },
        );
    }

    /// Drops every entry, as after a commit.
    pub fn clear(&self) {
        self.lock().clear();
    }

    /// How many graphs are cached.
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Whether no graph is cached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The memory the cached graphs are counted at, by [`estimated_bytes`].
    pub fn bytes(&self) -> usize {
        self.lock().bytes
    }

    /// Lookups that found their graph, and lookups that did not, since the cache was made.
    pub fn hits_and_misses(&self) -> (u64, u64) {
        let inner = self.lock();
        (inner.hits, inner.misses)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_value::{GraphBuilder, Value};

    fn graph(nodes: u32) -> Arc<VmGraph> {
        let b = (0..nodes).fold(GraphBuilder::<Value>::new(), |b, i| {
            b.node(format!("n{i}"), ["N"], None)
        });
        VmGraph::try_from_simple(&b.build().expect("graph")).expect("vm graph")
    }

    fn key(row: u64, txn: u64) -> GraphKey {
        GraphKey::new(GraphPlace::new(1, Arc::from("t"), row, 1), txn)
    }

    fn cached(units: usize, stored_bytes: usize) -> CachedGraph {
        CachedGraph {
            graph: graph(1),
            units,
            stored_bytes,
        }
    }

    const STORED: &[u8] = &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9, 9];

    /// A miss, then a hit that returns the units its decode charged.
    #[test]
    fn hits_and_misses() {
        let cache = GraphCache::new(1 << 20);
        assert!(cache.get(&key(0, 5), STORED, |_| true).is_none());
        cache.insert(key(0, 5), STORED, cached(3, STORED.len()));
        let hit = cache.get(&key(0, 5), STORED, |_| true).expect("hit");
        assert_eq!((hit.units, hit.stored_bytes), (3, STORED.len()));
        assert!(
            cache.get(&key(1, 5), STORED, |_| true).is_none(),
            "another row"
        );
        let at = |db: u64, table: &str, offset: usize| {
            GraphKey::new(GraphPlace::new(db, Arc::from(table), 0, offset), 5)
        };
        assert!(
            cache.get(&at(1, "u", 1), STORED, |_| true).is_none(),
            "another table"
        );
        assert!(
            cache.get(&at(1, "t", 2), STORED, |_| true).is_none(),
            "another offset"
        );
        assert!(
            cache.get(&at(2, "t", 1), STORED, |_| true).is_none(),
            "another database, with the same table, row and commit id"
        );
        assert_eq!(cache.hits_and_misses(), (1, 5));
        assert_eq!(cache.bytes(), estimated_bytes(STORED.len(), 3));
    }

    /// A newer transaction drops every entry; an older one neither finds nor keeps any.
    #[test]
    fn a_newer_transaction_drops_entries() {
        let cache = GraphCache::new(1 << 20);
        cache.insert(key(0, 5), STORED, cached(3, STORED.len()));
        cache.insert(key(1, 5), STORED, cached(3, STORED.len()));
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&key(0, 6), STORED, |_| true).is_none());
        assert!(cache.is_empty());
        cache.insert(key(0, 5), STORED, cached(3, STORED.len()));
        assert!(cache.is_empty(), "an older snapshot is not kept");
        assert!(cache.get(&key(0, 5), STORED, |_| true).is_none());
        cache.insert(key(0, 6), STORED, cached(3, STORED.len()));
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.bytes(), 0);
    }

    /// Bytes that do not start as the decoded graph's did are a miss.
    #[test]
    fn other_bytes_are_a_miss() {
        let cache = GraphCache::new(1 << 20);
        cache.insert(key(0, 5), STORED, cached(3, STORED.len()));
        let mut other = STORED.to_vec();
        other[0] = 2;
        assert!(cache.get(&key(0, 5), &other, |_| true).is_none());
        assert!(
            cache.get(&key(0, 5), &STORED[..4], |_| true).is_none(),
            "too short"
        );
        assert!(cache.get(&key(0, 5), STORED, |_| true).is_some());
    }

    /// The least recently used entries go first, and a graph larger than the cap is not kept.
    #[test]
    fn evicts_least_recently_used() {
        let one = estimated_bytes(STORED.len(), 3);
        let cache = GraphCache::new(2 * one);
        cache.insert(key(0, 5), STORED, cached(3, STORED.len()));
        cache.insert(key(1, 5), STORED, cached(3, STORED.len()));
        assert!(
            cache.get(&key(0, 5), STORED, |_| true).is_some(),
            "0 is now newer than 1"
        );
        cache.insert(key(2, 5), STORED, cached(3, STORED.len()));
        assert_eq!(cache.len(), 2);
        assert!(
            cache.get(&key(1, 5), STORED, |_| true).is_none(),
            "1 was evicted"
        );
        assert!(cache.get(&key(0, 5), STORED, |_| true).is_some());
        assert!(cache.get(&key(2, 5), STORED, |_| true).is_some());
        assert_eq!(cache.bytes(), 2 * one);

        // Too large for the cap, and the entries stay
        cache.insert(key(3, 5), STORED, cached(3, 2 * one));
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&key(3, 5), STORED, |_| true).is_none());
        // A cap of 0 keeps nothing
        let off = GraphCache::new(0);
        off.insert(key(0, 5), STORED, cached(3, STORED.len()));
        assert!(off.is_empty());
    }

    /// Each database's commit ids are its own: a newer commit in one drops only its entries, and
    /// a database at lower ids is still kept.
    #[test]
    fn commit_ids_are_per_database() {
        let cache = GraphCache::new(1 << 20);
        let in_db =
            |db: u64, txn: u64| GraphKey::new(GraphPlace::new(db, Arc::from("t"), 0, 1), txn);
        cache.insert(in_db(1, 50), STORED, cached(3, STORED.len()));
        cache.insert(in_db(2, 5), STORED, cached(3, STORED.len()));
        assert_eq!(cache.len(), 2, "database 2's lower id is kept");
        assert!(cache.get(&in_db(2, 6), STORED, |_| true).is_none());
        assert!(
            cache.get(&in_db(1, 50), STORED, |_| true).is_some(),
            "database 1 keeps its entry"
        );
        assert_eq!(cache.len(), 1);
        cache.insert(in_db(2, 4), STORED, cached(3, STORED.len()));
        assert_eq!(
            cache.len(),
            1,
            "an older snapshot of database 2 is not kept"
        );
    }

    /// A hit that `fits` refuses is a miss, and is counted as one.
    #[test]
    fn a_refused_hit_is_a_miss() {
        let cache = GraphCache::new(1 << 20);
        cache.insert(key(0, 5), STORED, cached(3, STORED.len()));
        assert!(cache.get(&key(0, 5), STORED, |units| units < 3).is_none());
        assert_eq!(cache.hits_and_misses(), (0, 1));
        assert!(cache.get(&key(0, 5), STORED, |units| units == 3).is_some());
        assert_eq!(cache.hits_and_misses(), (1, 1));
    }

    /// The estimate is the larger of 9 bytes per byte stored and 48 per unit, without overflow.
    #[test]
    fn estimate() {
        assert_eq!(estimated_bytes(48, 3), 432);
        assert_eq!(estimated_bytes(1, 1), 48);
        assert_eq!(estimated_bytes(usize::MAX, 1), usize::MAX);
    }
}
