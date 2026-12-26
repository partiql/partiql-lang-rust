//! A cache of graphs, kept across the statements of one session: decoded stored graphs, and
//! property graphs built from tables.
//!
//! # Stored graphs
//!
//! Decoding a stored graph parses its whole row and builds its index again, which takes most of a
//! second at a million edges. The cache keeps each decoded graph by where it is stored: its open
//! database, table and row, where it starts in the row, and how many times the table had been
//! written to in the snapshot the row was read from ([`crate::storage::HeedDB::table_writes`]). So
//! a write to a table, made in this process or another one, drops the entries of that table. A
//! session also drops every entry itself when it commits a write.
//!
//! # Property graphs
//!
//! A property graph is kept by its database and name, with what it was built from
//! ([`GraphSource`]): its stored definition, and the version of each table it reads. The next
//! statement reads those again in its own snapshot, and uses the graph only if they are equal. So
//! a commit that changes neither leaves the graph in use, whichever process made it.
//!
//! # Memory and budget
//!
//! Entries of both kinds count against one memory cap (`--graph-cache-bytes`), and the least
//! recently used go first. Queries add indexes to a graph after it is kept, so when a statement ends
//! it counts the graphs it used again ([`GraphCache::count_indexes`]).
//!
//! A hit charges the units its decode or build did, once per statement, so the graph work counted
//! (`used()`) is the same with and without the cache; see [`crate::row_codec::GraphRead`] and
//! [`BuildCost`].

use crate::change_log::{Followed, WriteLog};
use crate::session::graph_rows::Elements;
use crate::storage::{HeedDB, TableVersion};
use partiql_json_item::ClockDate;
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

/// A stored graph as read in one snapshot: its place, and the write count of its table there. A
/// write to the table makes every key with the older count unreachable.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GraphKey {
    place: GraphPlace,
    writes: u64,
}

impl GraphKey {
    /// The graph at `place`, as read in a snapshot with `writes` writes to its table.
    pub fn new(place: GraphPlace, writes: u64) -> Self {
        GraphKey { place, writes }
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

/// What a property graph was built from, all read in one snapshot. Equal sources give equal
/// graphs, as [`TableVersion`] says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphSource {
    /// The graph's row of `_property_graphs`, which holds its definition.
    pub definition: Vec<u8>,
    /// Every table the definition reads, those of its subqueries included.
    pub tables: Vec<(String, TableVersion)>,
}

/// What building a property graph charged and needed, so that a statement that reuses the graph
/// charges the same and fails at the same budget.
#[derive(Debug, Clone)]
pub struct BuildCost {
    /// The units to copy each table of [`GraphSource::tables`], in that order. A statement
    /// charges a table once, whichever of its graphs read it.
    pub copies: Vec<usize>,
    /// The estimate of the largest row that the definition's expressions could build, in bytes.
    pub largest_built_row: usize,
    /// The units charged after the copies.
    pub units: usize,
    /// The units that had to be left after the copies. Reading a row needs room for all of it,
    /// so this can be more than `units`.
    pub needed: usize,
}

/// The sizes of a table's rows, in bytes.
#[derive(Debug, Clone)]
pub(crate) struct RowSizes {
    bytes: usize,
    /// How many rows have each small size.
    small: Vec<u32>,
    /// How many have each other size. The rows of `n` different sizes take `n * n / 2` bytes or
    /// more, so there are few.
    large: BTreeMap<usize, u32>,
}

impl RowSizes {
    /// The sizes in [`Self::small`] are lower.
    const LARGE: usize = 1024;

    pub(crate) fn add(&mut self, size: usize) {
        self.bytes += size;
        if size >= Self::LARGE {
            *self.large.entry(size).or_default() += 1;
            return;
        }
        self.small[size] += 1;
    }

    /// Takes a row off. `None` if there is none of that size.
    pub(crate) fn remove(&mut self, size: usize) -> Option<()> {
        let rows = match size < Self::LARGE {
            true => self.small.get_mut(size)?,
            false => self.large.get_mut(&size)?,
        };
        *rows = rows.checked_sub(1)?;
        if size >= Self::LARGE && *rows == 0 {
            self.large.remove(&size);
        }
        self.bytes -= size;
        Some(())
    }

    /// The bytes of all rows.
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }

    /// The bytes of the largest row, 0 if there is none.
    pub(crate) fn largest(&self) -> usize {
        let large = self.large.last_key_value().map(|(size, _)| *size);
        let small = || self.small.iter().rposition(|rows| *rows > 0);
        large.or_else(small).unwrap_or(0)
    }

    fn heap_bytes(&self) -> usize {
        // A map's nodes are half full or more
        let large = 2 * self.large.len() * size_of::<(usize, u32)>();
        large + size_of_val(&*self.small)
    }
}

impl FromIterator<usize> for RowSizes {
    fn from_iter<T: IntoIterator<Item = usize>>(sizes: T) -> Self {
        let mut all = RowSizes {
            bytes: 0,
            small: vec![0; Self::LARGE],
            large: BTreeMap::new(),
        };
        sizes.into_iter().for_each(|size| all.add(size));
        all
    }
}

/// What it takes to update a property graph after changes to the rows of its tables.
#[derive(Debug)]
pub(crate) struct Parts {
    /// For each table of [`GraphSource::tables`].
    pub(crate) sizes: Vec<RowSizes>,
    /// The elements of each vertex table and then of each edge table.
    pub(crate) elements: Vec<Elements>,
}

impl Parts {
    /// The memory it takes.
    pub(crate) fn heap_bytes(&self) -> usize {
        let sizes: usize = self.sizes.iter().map(RowSizes::heap_bytes).sum();
        sizes
            + self
                .elements
                .iter()
                .map(Elements::heap_bytes)
                .sum::<usize>()
    }
}

/// A property graph built from its tables.
#[derive(Debug)]
pub struct BuiltGraph {
    pub graph: Arc<VmGraph>,
    pub source: GraphSource,
    pub cost: BuildCost,
    /// The memory the graph is counted at, without the indexes that queries add to it.
    pub bytes: usize,
    /// The date before it was built, if it can depend on that.
    pub today: Option<ClockDate>,
    /// `None` for a graph that is only ever built from all rows.
    pub(crate) parts: Option<Parts>,
    /// Why there is no graph of the tables as they were later, if a statement found that out.
    pub(crate) failed: Option<Failed>,
}

/// Why the tables of a kept graph make no graph after changes to them. The kept one stays, for when
/// they do again.
#[derive(Debug)]
pub(crate) struct Failed {
    pub(crate) source: GraphSource,
    pub(crate) error: String,
    /// What a statement with this many units left after the copies gets the error for. One with
    /// fewer can get another error first.
    pub(crate) most: usize,
    /// As in [`BuildCost`].
    pub(crate) copies: Vec<usize>,
    /// As in [`BuildCost`].
    pub(crate) largest_built_row: usize,
}

impl BuiltGraph {
    /// Whether it is still the graph on the date `today`.
    pub(crate) fn is_of_day(&self, today: ClockDate) -> bool {
        self.today.is_none_or(|of| of == today)
    }

    /// Forgets the ids that the next update would use, which can be made again from the graph.
    pub(crate) fn forget_ids(&mut self) {
        if let Some(parts) = &mut self.parts {
            self.bytes -= parts.heap_bytes();
            parts.elements.iter_mut().for_each(Elements::forget_ids);
            self.bytes += parts.heap_bytes();
        }
    }
}

/// Where an entry is found.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Stored(GraphKey),
    /// The property graph `name` of database `db`. There is one entry for each, so a graph built
    /// again replaces the one before.
    Built {
        db: u64,
        name: Arc<str>,
    },
}

enum Kept {
    Stored {
        cached: CachedGraph,
        head: [u8; HEAD_BYTES],
    },
    Built(Arc<BuiltGraph>),
}

impl Kept {
    fn graph(&self) -> &VmGraph {
        match self {
            Kept::Stored { cached, .. } => &cached.graph,
            Kept::Built(built) => &built.graph,
        }
    }
}

struct Entry {
    kept: Kept,
    /// What the graph alone counts at.
    graph_size: usize,
    /// That, and the indexes that queries have added to the graph, as last counted.
    size: usize,
    tick: u64,
}

#[derive(Default)]
struct Inner {
    /// The write count that every stored graph of a table was read at, by database and table.
    /// Those of a lower count are gone. An entry stays for each table that a stored graph was
    /// read from, until the database closes.
    writes: HashMap<(u64, Arc<str>), u64>,
    entries: HashMap<Key, Entry>,
    /// Entries by last use, oldest first.
    by_use: BTreeMap<u64, Key>,
    tick: u64,
    bytes: usize,
    hits: u64,
    misses: u64,
    /// The property graphs that were too large for the cap, by database and name: the size to tell,
    /// and whether it is still to be told.
    too_large: HashMap<(u64, Arc<str>), (usize, bool)>,
    /// The noted changes of each open database, and what they count at beside `bytes`, see
    /// [`GraphCache::keep_changes`].
    changes: HashMap<u64, (Arc<Mutex<WriteLog>>, usize)>,
}

impl Inner {
    /// Notes that the graph at `key` takes `size`, which is over the cap. It is told again once it
    /// has grown by more than a quarter, the room that the caller leaves.
    fn note_too_large(&mut self, key: &Key, size: usize) {
        if let Key::Built { db, name } = key {
            let place = (*db, Arc::clone(name));
            let last = self.too_large.entry(place).or_default();
            if size > last.0.saturating_add(last.0 / 4) {
                *last = (size, true);
            }
        }
    }

    /// Drops every stored graph of `key`'s table if `key` was read after a later write than they
    /// were. Returns whether `key`'s graph may be kept: not if it is older than they are.
    fn at_writes(&mut self, key: &GraphKey) -> bool {
        let GraphPlace { db, table, .. } = &key.place;
        let seen = self
            .writes
            .entry((*db, Arc::clone(table)))
            .or_insert(key.writes);
        if *seen < key.writes {
            *seen = key.writes;
            self.drop_where(
                |k| matches!(k, Key::Stored(k) if k.place.db == *db && k.place.table == *table),
            );
            return true;
        }
        *seen == key.writes
    }

    fn drop_where(&mut self, gone: impl Fn(&Key) -> bool) {
        let gone: Vec<Key> = self.entries.keys().filter(|k| gone(k)).cloned().collect();
        for key in gone {
            self.remove(&key);
        }
    }

    fn remove(&mut self, key: &Key) -> Option<Kept> {
        let e = self.entries.remove(key)?;
        self.by_use.remove(&e.tick);
        self.bytes -= e.size;
        Some(e.kept)
    }

    /// Marks the entry at `key` as the last used. It may have gone in the meantime.
    fn touch(&mut self, key: &Key) {
        let tick = self.next_tick();
        if let Some(e) = self.entries.get_mut(key) {
            let old = std::mem::replace(&mut e.tick, tick);
            self.by_use.remove(&old);
            self.by_use.insert(tick, key.clone());
        }
    }

    /// Keeps `kept` at `key`, dropping the least recently used entries until its `size`, which
    /// is at most `cap`, fits.
    fn keep(&mut self, cap: usize, key: Key, kept: Kept, size: usize) {
        self.remove(&key);
        self.drop_oldest(cap - size);
        let tick = self.next_tick();
        self.by_use.insert(tick, key.clone());
        self.bytes += size;
        let entry = Entry {
            kept,
            graph_size: size,
            size,
            tick,
        };
        self.entries.insert(key, entry);
    }

    /// Drops the least recently used entries until the others fit `cap`. The noted changes get what
    /// is left, and are dropped if they do not fit there.
    fn drop_oldest(&mut self, cap: usize) {
        while self.bytes > cap {
            let Some((_, oldest)) = self.by_use.pop_first() else {
                break;
            };
            if let Some(gone) = self.entries.remove(&oldest) {
                self.bytes -= gone.size;
            }
        }
        let mut room = cap.saturating_sub(self.bytes);
        for (log, bytes) in self.changes.values_mut() {
            *bytes = lock_log(log).limit(room);
            room -= *bytes;
        }
    }

    fn change_bytes(&self) -> usize {
        self.changes.values().map(|(_, bytes)| bytes).sum()
    }

    fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }
}

pub(crate) fn lock_log(log: &Mutex<WriteLog>) -> MutexGuard<'_, WriteLog> {
    // A panic while the lock was held leaves whole writes behind, or too few
    log.lock().unwrap_or_else(|e| e.into_inner())
}

/// Graphs within a memory cap, least recently used first out.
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
    /// A cache that keeps at most `cap` bytes of graphs, by [`estimated_bytes`] and
    /// [`BuiltGraph::bytes`]. A cap of 0 keeps nothing.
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
        let entry_key = Key::Stored(key.clone());
        let found = {
            let mut inner = self.lock();
            match inner.at_writes(key) {
                true => inner.entries.get(&entry_key).and_then(|e| match &e.kept {
                    Kept::Stored { cached, head } => {
                        let same = stored.len() >= cached.stored_bytes
                            && stored.starts_with(&head[..HEAD_BYTES.min(cached.stored_bytes)]);
                        same.then(|| cached.clone())
                    }
                    Kept::Built(_) => None,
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
                inner.touch(&entry_key);
            }
            None => inner.misses += 1,
        }
        hit
    }

    /// Keeps `cached`, decoded from `stored` (its bytes in the row), at `key`, dropping the least
    /// recently used entries to fit the cap. A graph larger than the cap is not kept, and neither
    /// is one read before a write to its table that the entries were read after.
    pub fn insert(&self, key: GraphKey, stored: &[u8], cached: CachedGraph) {
        let size = estimated_bytes(cached.stored_bytes, cached.units);
        if size > self.cap {
            return;
        }
        let mut inner = self.lock();
        if !inner.at_writes(&key) {
            return;
        }
        let mut head = [0u8; HEAD_BYTES];
        let n = HEAD_BYTES.min(stored.len());
        head[..n].copy_from_slice(&stored[..n]);
        let kept = Kept::Stored { cached, head };
        inner.keep(self.cap, Key::Stored(key), kept, size);
    }

    /// The property graph `name` of database `db`, if it was built from `source`, and on the date
    /// `today` if it depends on that. A graph built from anything else leaves the cache. It is the error, if nothing else holds it.
    pub fn get_built(
        &self,
        db: u64,
        name: &str,
        source: &GraphSource,
        today: ClockDate,
    ) -> Result<Arc<BuiltGraph>, Option<Box<BuiltGraph>>> {
        let key = Key::Built {
            db,
            name: Arc::from(name),
        };
        let mut inner = self.lock();
        let found = match inner.entries.get(&key).map(|e| &e.kept) {
            Some(Kept::Built(built)) if built.source == *source && built.is_of_day(today) => {
                Some(Arc::clone(built))
            }
            _ => None,
        };
        match &found {
            Some(_) => {
                inner.hits += 1;
                inner.touch(&key);
            }
            None => {
                inner.misses += 1;
                if let Some(Kept::Built(older)) = inner.remove(&key) {
                    return Err(Arc::into_inner(older).map(Box::new));
                }
            }
        }
        found.ok_or(None)
    }

    /// Whether it keeps a property graph `name` of database `db` that `is` accepts. It changes and
    /// counts nothing.
    pub fn has_built(&self, db: u64, name: &str, is: impl FnOnce(&BuiltGraph) -> bool) -> bool {
        let name = Arc::from(name);
        let inner = self.lock();
        let entry = inner.entries.get(&Key::Built { db, name });
        entry.is_some_and(|e| matches!(&e.kept, Kept::Built(b) if is(b)))
    }

    /// Keeps `built` as the property graph `name` of database `db`, dropping the least recently
    /// used entries to fit the cap. A graph larger than the cap is not kept.
    pub fn insert_built(&self, db: u64, name: &str, built: Arc<BuiltGraph>) {
        let size = built.bytes;
        let name = Arc::from(name);
        let key = Key::Built { db, name };
        let mut inner = self.lock();
        if size > self.cap {
            inner.note_too_large(&key, size);
            return;
        }
        inner.keep(self.cap, key, Kept::Built(built), size);
    }

    /// Drops the property graph `name` of database `db`, as after its DROP.
    pub fn drop_built(&self, db: u64, name: &str) {
        let name: Arc<str> = Arc::from(name);
        let mut inner = self.lock();
        inner.too_large.remove(&(db, Arc::clone(&name)));
        inner.remove(&Key::Built { db, name });
    }

    /// Drops every stored graph, as after a commit. A property graph stays: the next statement
    /// that names it compares what it was built from.
    pub fn clear_stored(&self) {
        self.lock().drop_where(|key| matches!(key, Key::Stored(_)));
    }

    /// Has `db` note the changes that the graphs here need for their next update, and no others, and
    /// counts their memory, which is part of the cap. They are all forgotten if they do not fit
    /// beside the graphs. A session calls this after each statement that writes or builds a graph.
    pub(crate) fn keep_changes(&self, db: &HeedDB) {
        // The writes and the rows of the oldest version that a graph has
        let mut tables: HashMap<String, (u64, u64)> = HashMap::new();
        let mut inner = self.lock();
        for (key, entry) in &inner.entries {
            let (Key::Built { db: of, .. }, Kept::Built(built)) = (key, &entry.kept) else {
                continue;
            };
            if *of != db.id() || built.parts.is_none() {
                continue;
            }
            for (table, version) in &built.source.tables {
                let version = (version.writes(), version.rows());
                let oldest = tables.entry(table.clone()).or_insert(version);
                *oldest = version.min(*oldest);
            }
        }
        inner.changes.remove(&db.id());
        let rows = tables.values().map(|(_, rows)| *rows);
        let rows = rows.fold(0, u64::saturating_add);
        let used = inner.bytes + inner.change_bytes();
        let log = db.change_log();
        let bytes = lock_log(log).follow(Followed {
            tables: tables.into_iter().map(|(t, (n, _))| (t, n)).collect(),
            rows: usize::try_from(rows).unwrap_or(usize::MAX),
            bytes: self.cap.saturating_sub(used),
        });
        inner.changes.insert(db.id(), (Arc::clone(log), bytes));
    }

    /// Drops every graph of database `db`, as when it closes.
    pub fn drop_db(&self, db: u64) {
        let mut inner = self.lock();
        inner.changes.remove(&db);
        inner.writes.retain(|(of, _), _| *of != db);
        inner.too_large.retain(|(of, _), _| *of != db);
        inner.drop_where(|key| match key {
            Key::Stored(k) => k.place.db == db,
            Key::Built { db: of, .. } => *of == db,
        });
    }

    /// A time for [`Self::count_indexes`]: every use of a graph after this call is later.
    pub fn now(&self) -> u64 {
        self.lock().tick
    }

    /// Counts again each graph used since `start`, with the indexes that queries have added to it.
    /// Drops the graphs that do not fit the cap with their own indexes, and then the least
    /// recently used until the others fit. A statement calls this when it ends, so its indexes can
    /// take the cache past the cap only while it runs. A graph that fits only without its indexes
    /// is built and dropped again and again by queries that add them; a larger cap avoids that.
    pub fn count_indexes(&self, start: u64) {
        let mut inner = self.lock();
        let inner = &mut *inner;
        let mut too_large = Vec::new();
        for (_, key) in inner.by_use.range(start.saturating_add(1)..) {
            if let Some(e) = inner.entries.get_mut(key) {
                let size = e.graph_size.saturating_add(e.kept.graph().index_bytes());
                inner.bytes = inner.bytes - e.size + size;
                e.size = size;
                if size > self.cap {
                    too_large.push((key.clone(), size));
                }
            }
        }
        for (key, size) in too_large {
            inner.remove(&key);
            inner.note_too_large(&key, size);
        }
        inner.drop_oldest(self.cap);
    }

    /// The property graphs that this could not keep because one alone is larger than the cap, with
    /// the memory it takes. It gives each graph once, however often a statement builds it, and again
    /// after a DROP or once it is much larger.
    pub fn take_too_large(&self) -> Vec<(Arc<str>, usize)> {
        let mut inner = self.lock();
        let graphs = inner.too_large.iter_mut();
        let new = graphs.filter_map(|((_, name), (size, untold))| {
            std::mem::take(untold).then(|| (Arc::clone(name), *size))
        });
        let mut new: Vec<_> = new.collect();
        new.sort_unstable();
        new
    }

    /// How many graphs are cached.
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Whether no graph is cached.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The memory the cached graphs and the noted changes are counted at.
    pub fn bytes(&self) -> usize {
        let inner = self.lock();
        inner.bytes + inner.change_bytes()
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
    use crate::storage::{HeedDB, TABLES_DB};
    use partiql_graph::seed::{SeedIndexes, SeedKey, SeedRead, SeedValue};
    use partiql_value::{GraphBuilder, Value};

    fn graph(nodes: u32) -> Arc<VmGraph> {
        let b = (0..nodes).fold(GraphBuilder::<Value>::new(), |b, i| {
            b.node(format!("n{i}"), ["N"], None)
        });
        VmGraph::try_from_simple(&b.build().expect("graph")).expect("vm graph")
    }

    fn key(row: u64, writes: u64) -> GraphKey {
        GraphKey::new(GraphPlace::new(1, Arc::from("t"), row, 1), writes)
    }

    fn cached(units: usize, stored_bytes: usize) -> CachedGraph {
        CachedGraph {
            graph: graph(1),
            units,
            stored_bytes,
        }
    }

    const TODAY: ClockDate = ClockDate::NoDate;
    const STORED: &[u8] = &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9, 9];

    #[test]
    fn row_sizes_follow_the_rows() {
        let mut sizes: RowSizes = [3, 5000, 5000, 1023, 1024].into_iter().collect();
        assert_eq!((sizes.bytes(), sizes.largest()), (12050, 5000));
        for (size, largest) in [(5000, 5000), (5000, 1024), (1024, 1023), (1023, 3), (3, 0)] {
            assert!(sizes.remove(size).is_some());
            assert_eq!(sizes.largest(), largest);
            assert!(sizes.remove(4999).is_none() && sizes.remove(4).is_none());
        }
        assert!(sizes.bytes() == 0 && sizes.remove(3).is_none());
    }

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
            "another database, with the same table, row and write count"
        );
        assert_eq!(cache.hits_and_misses(), (1, 5));
        assert_eq!(cache.bytes(), estimated_bytes(STORED.len(), 3));
    }

    /// A later write drops the table's entries; an older snapshot neither finds nor keeps any. A
    /// table that a pqlite without write counts made has 0.
    #[test]
    fn a_later_write_drops_entries() {
        let cache = GraphCache::new(1 << 20);
        cache.insert(key(0, 0), STORED, cached(3, STORED.len()));
        assert!(cache.get(&key(0, 0), STORED, |_| true).is_some());
        assert!(cache.get(&key(0, 5), STORED, |_| true).is_none());
        assert!(cache.is_empty());
        cache.insert(key(0, 5), STORED, cached(3, STORED.len()));
        cache.insert(key(1, 5), STORED, cached(3, STORED.len()));
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&key(0, 6), STORED, |_| true).is_none());
        assert!(cache.is_empty());
        cache.insert(key(0, 5), STORED, cached(3, STORED.len()));
        assert!(cache.is_empty(), "an older snapshot is not kept");
        assert!(cache.get(&key(0, 5), STORED, |_| true).is_none());
        cache.insert(key(0, 6), STORED, cached(3, STORED.len()));
        cache.clear_stored();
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

    /// Each table's write count is its own: a write to one drops only its entries, and a table of
    /// another database with a lower count is still kept.
    #[test]
    fn write_counts_are_per_table() {
        let cache = GraphCache::new(1 << 20);
        let in_db =
            |db: u64, writes: u64| GraphKey::new(GraphPlace::new(db, Arc::from("t"), 0, 1), writes);
        let other_table = GraphKey::new(GraphPlace::new(2, Arc::from("u"), 0, 1), 1);
        cache.insert(other_table.clone(), STORED, cached(3, STORED.len()));
        cache.insert(in_db(1, 50), STORED, cached(3, STORED.len()));
        cache.insert(in_db(2, 5), STORED, cached(3, STORED.len()));
        assert_eq!(cache.len(), 3, "database 2's lower count is kept");
        assert!(cache.get(&in_db(2, 6), STORED, |_| true).is_none());
        assert!(
            cache.get(&in_db(1, 50), STORED, |_| true).is_some(),
            "database 1 keeps its entry"
        );
        assert!(cache.get(&other_table, STORED, |_| true).is_some());
        assert_eq!(cache.len(), 2);
        cache.insert(in_db(2, 4), STORED, cached(3, STORED.len()));
        assert_eq!(
            cache.len(),
            2,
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

    fn built(rows: Option<u8>, bytes: usize) -> Arc<BuiltGraph> {
        let dir = tempfile::tempdir().unwrap();
        let db = HeedDB::open(&dir.path().join("t.pqlite")).unwrap();
        for name in [TABLES_DB, "t"] {
            db.create_table(name, &[0]).unwrap().commit().unwrap();
        }
        if let Some(row) = rows {
            let mut writer = db.open_table_for_append("t").unwrap();
            writer.push_row(&[row]).unwrap();
            writer.commit().unwrap();
        }
        let version = db.table_version(&db.read_txn().unwrap(), "t").unwrap();
        Arc::new(BuiltGraph {
            graph: graph(1),
            source: GraphSource {
                definition: vec![1],
                tables: vec![("t".to_string(), version)],
            },
            cost: BuildCost {
                copies: vec![1],
                largest_built_row: 0,
                units: 1,
                needed: 1,
            },
            bytes,
            today: None,
            parts: None,
            failed: None,
        })
    }

    /// A built graph is found by its database, name and source, and one built from another source
    /// is dropped by the lookup.
    #[test]
    fn a_built_graph_is_found_by_its_source() {
        let cache = GraphCache::new(100);
        let (old, new) = (built(None, 10), built(Some(1), 10));
        assert_ne!(old.source, new.source);
        cache.insert_built(1, "g", old.clone());
        assert!(cache.get_built(2, "g", &old.source, TODAY).is_err());
        assert!(cache.get_built(1, "h", &old.source, TODAY).is_err());
        assert!(cache.get_built(1, "g", &old.source, TODAY).is_ok());
        assert_eq!((cache.len(), cache.hits_and_misses()), (1, (1, 2)));
        let older = cache.get_built(1, "g", &new.source, TODAY).unwrap_err();
        assert!(older.is_none(), "this test holds it too");
        assert_eq!((cache.len(), cache.bytes()), (0, 0));

        cache.insert_built(1, "g", old.clone());
        let mut other = old.source.clone();
        other.definition = vec![2];
        drop(old);
        let older = cache.get_built(1, "g", &other, TODAY).unwrap_err();
        assert_eq!(older.unwrap().source.definition, [1]);
        cache.insert_built(1, "g", new);
        cache.drop_built(1, "g");
        assert!(cache.is_empty());
    }

    /// Both kinds of graph share the cap, and only a stored graph goes with a commit.
    #[test]
    fn built_and_stored_graphs_share_the_cap() {
        let one = estimated_bytes(STORED.len(), 3);
        let cache = GraphCache::new(2 * one);
        let graph = built(None, one);
        cache.insert_built(1, "g", graph.clone());
        cache.insert(key(0, 5), STORED, cached(3, STORED.len()));
        cache.insert(key(0, 6), STORED, cached(3, STORED.len()));
        assert_eq!(cache.len(), 2, "the commit dropped the stored graph only");
        assert!(cache.get_built(1, "g", &graph.source, TODAY).is_ok());
        cache.insert_built(1, "h", graph.clone());
        assert!(cache.get(&key(0, 6), STORED, |_| true).is_none(), "evicted");
        assert_eq!((cache.len(), cache.bytes()), (2, 2 * one));
        cache.insert_built(1, "big", built(None, 2 * one + 1));
        assert_eq!(cache.len(), 2);
        cache.clear_stored();
        assert_eq!(cache.len(), 2);
    }

    /// The indexes that queries add to a graph count for the graphs used since the statement began,
    /// and then the least recently used graphs go.
    #[test]
    fn added_indexes_count_and_the_cap_holds() {
        let one = estimated_bytes(STORED.len(), 3);
        let (old, new) = (cached(3, STORED.len()), cached(3, STORED.len()));
        for _ in 0..2 {
            SeedIndexes::answer(&*new.graph, &SeedRead::ElementId, false, |_| {
                SeedValue::Key(SeedKey::Str("x".repeat(64)))
            });
        }
        let with_index = one + new.graph.index_bytes();
        // The cap, and which of the two graphs stay: the older one goes first, but a graph that
        // does not fit with its own index goes before it
        for (cap, old_stays, new_stays) in [
            (one + with_index, true, true),
            (one + with_index - 1, false, true),
            (with_index - 1, true, false),
        ] {
            let cache = GraphCache::new(cap);
            cache.insert(key(0, 5), STORED, old.clone());
            let start = cache.now();
            cache.insert(key(1, 5), STORED, new.clone());
            assert_eq!(cache.len(), 2);
            cache.count_indexes(start);
            assert!(cache.bytes() <= cap, "{}", cache.bytes());
            let stays = |g| cache.get(&key(g, 5), STORED, |_| true).is_some();
            assert_eq!((stays(0), stays(1)), (old_stays, new_stays), "{cap}");
        }

        // only the graphs used since `start`
        let cache = GraphCache::new(usize::MAX);
        cache.insert(key(1, 5), STORED, new.clone());
        cache.count_indexes(cache.now());
        assert_eq!(cache.bytes(), one);

        // counted again, not twice
        let cache = GraphCache::new(usize::MAX);
        cache.insert(key(0, 5), STORED, new.clone());
        cache.count_indexes(0);
        cache.count_indexes(0);
        assert_eq!(cache.bytes(), one + new.graph.index_bytes());
        cache.drop_db(1);
        assert_eq!((cache.len(), cache.bytes()), (0, 0));
    }

    /// The estimate is the larger of 9 bytes per byte stored and 48 per unit, without overflow.
    #[test]
    fn estimate() {
        assert_eq!(estimated_bytes(48, 3), 432);
        assert_eq!(estimated_bytes(1, 1), 48);
        assert_eq!(estimated_bytes(usize::MAX, 1), usize::MAX);
    }
}
