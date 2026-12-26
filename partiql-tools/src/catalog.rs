//! Heed-backed CompilationCatalog, ExecutionCatalog, and DataSource for pqlite.

use std::collections::HashMap;
use std::ops::Bound;
use std::sync::Arc;

use partiql_catalog::catalog::{
    FunctionEntry, PartiqlSharedCatalog, ReadOnlyCatalog, SharedCatalog, TypeEntry,
};
use partiql_common::catalog::{CatalogId, EntryId, ObjectId};
use partiql_types::PartiqlShapeBuilder;
use partiql_value::BindingsName;
use partiql_vm::source::{
    BufferStability, CatalogScans, DataSource, DataSourceHandle, DataSourceMetadata,
    RegisterWriter, ScanId, ScanSource,
};
use partiql_vm::value::VmGraph;
use partiql_vm::{CompilationCatalog, EngineError, ExecutionCatalog};
use smallvec::SmallVec;

use crate::interrupt;
use crate::row_codec::{deserialize_row_into, DeserializeError, GraphRead, RowOrigin};
use crate::snapshot::{Snapshot, SnapshotTable};
use crate::storage::{is_system_table, HeedDB, StorageError};

type EvalResult<T> = std::result::Result<T, EngineError>;

/// Rows copied from the database at a time.
const CHUNK_ROWS: usize = 64;

/// Table identifiers are hashed to a `u64` EntryId at `get_table` time; the
/// execution-side catalog rebuilds the reverse map by re-hashing every name
/// in `_tables`. Hash collision on a `u64` is structurally possible but
/// astronomically unlikely at realistic table counts. On collision,
/// `HeedExecutionCatalog::prepare` returns `StorageError::HashCollision` and
/// the per-query `prepare_error` stash surfaces it through `create()` — the
/// colliding table is NOT silently hidden.
pub struct HeedCompilationCatalog {
    snapshot: Arc<Snapshot>,
}

impl HeedCompilationCatalog {
    pub fn new(snapshot: Arc<Snapshot>) -> Self {
        Self { snapshot }
    }
}

impl CompilationCatalog for HeedCompilationCatalog {
    fn get_table(&self, path: &[BindingsName<'_>]) -> Option<DataSourceHandle> {
        // pqlite has no schemas or databases — only bare table names.
        if path.len() != 1 {
            return None;
        }
        let canonical = canonical_name(&path[0])?;
        let metadata: Arc<dyn DataSourceMetadata> = if table_exists(&self.snapshot, &canonical) {
            Arc::new(HeedTableMetadata)
        } else if property_graph_exists(&self.snapshot, &canonical) {
            Arc::new(PropertyGraphMetadata)
        } else {
            return None;
        };
        let entry_id = hash_to_entry_id(&canonical);
        Some(DataSourceHandle::new(entry_id, metadata))
    }
}

/// `resolve` returns `None` for every field, forcing the compiler down the
/// `WholeValue` branch — the row is decoded as a tuple by `deserialize_row_into`.
struct HeedTableMetadata;

impl DataSourceMetadata for HeedTableMetadata {
    fn buffer_stability(&self) -> BufferStability {
        BufferStability::UntilNext
    }

    fn resolve(&self, _field: &BindingsName<'_>) -> Option<ScanSource> {
        None
    }
}

/// A property graph is one graph value, not a collection of rows.
pub(crate) struct PropertyGraphMetadata;

impl DataSourceMetadata for PropertyGraphMetadata {
    fn buffer_stability(&self) -> BufferStability {
        BufferStability::UntilNext
    }

    fn resolve(&self, _field: &BindingsName<'_>) -> Option<ScanSource> {
        None
    }

    fn is_collection(&self) -> bool {
        false
    }
}

/// The property graphs a statement reads, built from their tables, by entry id.
pub(crate) type PropertyGraphs = HashMap<EntryId, Arc<VmGraph>>;

/// Reads one property graph: a single row that is the graph.
pub(crate) struct PropertyGraphSource {
    graph: Arc<VmGraph>,
    /// Keeps the statement's [`GraphRead`] until the query ends, since that is when the indexes
    /// the query added to the graph are counted.
    _graphs: Arc<GraphRead>,
    done: bool,
}

impl PropertyGraphSource {
    pub(crate) fn new(graph: Arc<VmGraph>, graphs: Arc<GraphRead>) -> Self {
        PropertyGraphSource {
            graph,
            _graphs: graphs,
            done: false,
        }
    }
}

impl DataSource for PropertyGraphSource {
    fn open(&mut self) -> EvalResult<()> {
        self.done = false;
        Ok(())
    }

    fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> EvalResult<bool> {
        if std::mem::replace(&mut self.done, true) {
            return Ok(false);
        }
        writer.write_graph(0, Arc::clone(&self.graph))?;
        Ok(true)
    }

    fn close(&mut self) -> EvalResult<()> {
        Ok(())
    }
}

pub struct HeedExecutionCatalog {
    snapshot: Arc<Snapshot>,
    /// The statement's stored-graph budget, the graphs it has charged and the session's cache of
    /// decoded graphs, which every scan shares.
    graphs: Arc<GraphRead>,
    property_graphs: PropertyGraphs,
    scans: HashMap<ScanId, EntryId>,
    /// The tables that the scans read, by entry id.
    tables: HashMap<EntryId, (String, SnapshotTable)>,
    /// `prepare` returns `()`, so storage errors during index rebuild must be
    /// stashed and surfaced from the next `create()` call.
    prepare_error: Option<String>,
}

impl HeedExecutionCatalog {
    /// A catalog whose scans read stored graphs through `graphs`.
    pub fn new(snapshot: Arc<Snapshot>, graphs: Arc<GraphRead>) -> Self {
        Self {
            snapshot,
            graphs,
            property_graphs: PropertyGraphs::new(),
            scans: HashMap::new(),
            tables: HashMap::new(),
            prepare_error: None,
        }
    }

    /// The same, with the property graphs the statement reads.
    pub(crate) fn with_property_graphs(mut self, property_graphs: PropertyGraphs) -> Self {
        self.property_graphs = property_graphs;
        self
    }

    /// Opens every table that `scans` read. No table is opened later.
    fn open_tables(&mut self, scans: &CatalogScans) -> Result<(), StorageError> {
        self.tables.clear();
        let mut names: HashMap<EntryId, String> = HashMap::new();
        let listed = self.snapshot.db().list_table_names(&self.snapshot.txn())?;
        for name in listed {
            if let Some(existing) = names.insert(hash_to_entry_id(&name), name.clone()) {
                return Err(StorageError::HashCollision {
                    existing,
                    new: name,
                });
            }
        }
        for (_, entry_id, _) in scans.iter() {
            if let Some(name) = names.remove(&entry_id) {
                let table = self.snapshot.table(&name)?;
                self.tables.insert(entry_id, (name, table));
            }
        }
        Ok(())
    }
}

impl ExecutionCatalog for HeedExecutionCatalog {
    fn prepare(&mut self, scans: &CatalogScans) {
        self.scans.clear();
        self.prepare_error = None;
        if let Err(e) = self.open_tables(scans) {
            self.prepare_error = Some(format!("the tables could not be opened: {e}"));
            return;
        }
        for (scan_id, entry_id, _layout) in scans.iter() {
            if self.tables.contains_key(&entry_id) || self.property_graphs.contains_key(&entry_id) {
                self.scans.insert(scan_id, entry_id);
            }
        }
    }

    fn create(&self, scan_id: ScanId) -> EvalResult<Box<dyn DataSource>> {
        if let Some(msg) = &self.prepare_error {
            return Err(EngineError::ReaderError(msg.clone()));
        }
        let entry_id = *self.scans.get(&scan_id).ok_or_else(|| {
            EngineError::IllegalState(format!(
                "scan_id {:?} not registered; prepare() must run first",
                scan_id
            ))
        })?;
        if let Some(graph) = self.property_graphs.get(&entry_id) {
            return Ok(Box::new(PropertyGraphSource::new(
                Arc::clone(graph),
                Arc::clone(&self.graphs),
            )));
        }
        let (name, table) = self.tables.get(&entry_id).ok_or_else(|| {
            EngineError::IllegalState(format!(
                "entry_id {:?} missing from index; prepare() must run first",
                entry_id
            ))
        })?;

        let rows = Rows::Chunk(RowBlock::default(), table.clone());
        Ok(Box::new(HeedTableSource::new(
            self.snapshot.db(),
            &self.graphs,
            name,
            rows,
        )))
    }
}

/// The name a table `name` names is stored under. Bare identifiers (case-insensitive) fold
/// to lowercase; quoted identifiers (case-sensitive) are taken verbatim. This is the standard
/// SQL identifier canonicalization rule.
pub(crate) fn canonical_name(name: &BindingsName<'_>) -> Option<String> {
    match name {
        BindingsName::CaseInsensitive(s) => Some(s.to_lowercase()),
        BindingsName::CaseSensitive(s) => Some(s.to_string()),
        _ => None,
    }
}

/// Whether `snapshot` has a table named `canonical`.
fn table_exists(snapshot: &Snapshot, canonical: &str) -> bool {
    let db = snapshot.db();
    db.open_table(&snapshot.txn(), canonical).is_ok()
}

/// Whether `snapshot` has a property graph named `canonical`.
fn property_graph_exists(snapshot: &Snapshot, canonical: &str) -> bool {
    let db = snapshot.db();
    db.property_graph_row(&snapshot.txn(), canonical)
        .is_ok_and(|row| row.is_some())
}

/// The planner's catalog: the table functions of `functions`, and the tables and property
/// graphs of a snapshot, looked up when the planner resolves a name, so that it plans a table's
/// name as the table (`COLL_COUNT(t)` in a query with FROM) rather than as an attribute of a FROM
/// binding.
#[derive(Debug)]
pub struct HeedPlannerCatalog {
    functions: PartiqlSharedCatalog,
    /// The catalog `functions` has, which the tables share.
    catalog_id: CatalogId,
    snapshot: Option<Arc<Snapshot>>,
}

impl HeedPlannerCatalog {
    pub fn new(
        functions: PartiqlSharedCatalog,
        catalog_id: CatalogId,
        snapshot: Option<Arc<Snapshot>>,
    ) -> Self {
        Self {
            functions,
            catalog_id,
            snapshot,
        }
    }
}

impl ReadOnlyCatalog for HeedPlannerCatalog {
    fn name(&self) -> &str {
        self.functions.name()
    }

    fn get_function(&self, name: &str) -> Option<FunctionEntry<'_>> {
        self.functions.get_function(name)
    }

    fn get_function_by_id(&self, id: ObjectId) -> Option<FunctionEntry<'_>> {
        self.functions.get_function_by_id(id)
    }

    /// A table of the name ignoring case, for a caller that does not say how the name was
    /// written: a bare name is folded to lowercase, as the VM's catalog folds one.
    fn resolve_type(&self, name: &str) -> Option<TypeEntry> {
        self.resolve_binding_type(&BindingsName::CaseInsensitive(name.into()))
    }

    /// The table `name` names, as the VM's catalog resolves it: a quoted name as written, a
    /// bare name folded to lowercase.
    fn resolve_binding_type(&self, name: &BindingsName<'_>) -> Option<TypeEntry> {
        let snapshot = self.snapshot.as_ref()?;
        let canonical = canonical_name(name)?;
        if !table_exists(snapshot, &canonical) {
            return None;
        }
        let id = ObjectId::new(self.catalog_id, hash_to_entry_id(&canonical));
        Some(table_type(id))
    }

    fn is_property_graph(&self, name: &BindingsName<'_>) -> bool {
        match (&self.snapshot, canonical_name(name)) {
            (Some(snapshot), Some(canonical)) => property_graph_exists(snapshot, &canonical),
            _ => false,
        }
    }
}

/// The type of a table: a bag of rows of any type.
pub(crate) fn table_type(id: ObjectId) -> TypeEntry {
    TypeEntry::new(id, PartiqlShapeBuilder::default().new_bag_of_dyn())
}

impl SharedCatalog for HeedPlannerCatalog {}

#[inline]
pub(crate) fn hash_to_entry_id(name: &str) -> EntryId {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    std::hash::Hash::hash(name, &mut hasher);
    EntryId::from(std::hash::Hasher::finish(&hasher))
}

/// Encoded rows of one table, packed.
#[derive(Default)]
pub(crate) struct RowBlock {
    bytes: Vec<u8>,
    /// Per-row slices into `bytes`.
    offsets: Vec<std::ops::Range<u32>>,
    /// Per-row ids, for user tables; empty for system tables.
    row_ids: Vec<u64>,
    /// The table's write count in the snapshot the rows were read from.
    writes: u64,
}

impl RowBlock {
    fn clear(&mut self) {
        self.bytes.clear();
        self.offsets.clear();
        self.row_ids.clear();
    }

    /// Adds the row that `table` stores as `value` under `key`.
    fn push(&mut self, table: &str, key: &[u8], value: &[u8]) -> Result<(), StorageError> {
        // User tables have 8-byte BE-u64 keys. System tables are string-keyed.
        if !is_system_table(table) {
            let id = <[u8; 8]>::try_from(key).map_err(|_| {
                StorageError::Codec(format!(
                    "table {table}: row key is {} bytes, expected 8 (BE u64)",
                    key.len()
                ))
            })?;
            self.row_ids.push(u64::from_be_bytes(id));
        }
        let start = self.offsets.last().map_or(0, |last| last.end);
        self.bytes.extend_from_slice(value);
        let end = u32::try_from(self.bytes.len()).map_err(|_| StorageError::ScanTooLarge {
            table: table.to_string(),
            observed_bytes: self.bytes.len(),
        })?;
        self.offsets.push(start..end);
        Ok(())
    }

    /// The number of its rows.
    pub(crate) fn len(&self) -> usize {
        self.offsets.len()
    }

    /// The encoded rows at the positions `rows`.
    pub(crate) fn rows(&self, rows: std::ops::Range<usize>) -> impl Iterator<Item = &[u8]> {
        let offsets = self.offsets.get(rows).unwrap_or_default();
        offsets
            .iter()
            .map(|row| &self.bytes[row.start as usize..row.end as usize])
    }

    /// The bytes of each row.
    pub(crate) fn row_sizes(&self) -> impl Iterator<Item = usize> + '_ {
        self.offsets.iter().map(ExactSizeIterator::len)
    }

    /// Every row of the user table `table`, as `rtxn` sees it.
    /// `admit` gets the bytes of each row before it is copied, and stops the copy with an error.
    /// The whole table stays in memory as long as the block does.
    pub(crate) fn copy_table<E: From<StorageError>>(
        db: &HeedDB,
        rtxn: &heed::RoTxn<'_>,
        table: &str,
        admit: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<RowBlock, E> {
        let (block, _) = Self::copy_changes(db, rtxn, table, [], None, admit)?;
        Ok(block)
    }

    /// As [`Self::copy_table`], but only the rows with the keys `changed`, which are in order, and
    /// then those whose keys come after `last`. Also returns whether each of `changed` is there.
    pub(crate) fn copy_changes<E: From<StorageError>>(
        db: &HeedDB,
        rtxn: &heed::RoTxn<'_>,
        table: &str,
        changed: impl IntoIterator<Item = u64>,
        last: Option<u64>,
        mut admit: impl FnMut(usize) -> Result<(), E>,
    ) -> Result<(RowBlock, Vec<bool>), E> {
        let mut block = RowBlock {
            writes: db.table_writes(rtxn, table)?,
            ..RowBlock::default()
        };
        let rows = db.open_table(rtxn, table)?;
        let mut there = Vec::new();
        for key in changed {
            let key = key.to_be_bytes();
            let row = rows.get(rtxn, &key).map_err(StorageError::Heed)?;
            if let Some(value) = row {
                admit(value.len())?;
                block.push(table, &key, value)?;
            }
            there.push(row.is_some());
        }
        let last = last.map(u64::to_be_bytes);
        let mut add = |row: heed::Result<(&[u8], &[u8])>| {
            let (key, value) = row.map_err(StorageError::Heed)?;
            admit(value.len())?;
            block.push(table, key, value).map_err(E::from)
        };
        match last {
            // A range takes more work for each row
            None => rows
                .iter(rtxn)
                .map_err(StorageError::Heed)?
                .try_for_each(&mut add)?,
            Some(last) => rows
                .range(rtxn, &(Bound::Excluded(&last[..]), Bound::Unbounded))
                .map_err(StorageError::Heed)?
                .try_for_each(&mut add)?,
        }
        Ok((block, there))
    }
}

/// The bytes of a table snapshot's row that cost one more unit of graph work each time an element
/// table's query reads it.
const READ_BYTES_PER_UNIT: usize = 4096;

/// The units of graph work that each read of the snapshot row `row` costs.
pub(crate) fn read_units(row: &[u8]) -> usize {
    1 + row.len() / READ_BYTES_PER_UNIT
}

/// The text of the error for a snapshot row past the statement's graph work budget.
pub(crate) const OVER_BUDGET: &str = "the graph work limit was reached";

/// The rows a [`HeedTableSource`] has at hand.
enum Rows {
    /// Its own buffer, refilled a chunk at a time from the statement's snapshot.
    Chunk(RowBlock, SnapshotTable),
    /// A copy of the whole table, made from the statement's snapshot. It is never refilled.
    Whole(Arc<RowBlock>),
    /// Some rows of such a copy. Reading them charges nothing.
    Part(Arc<RowBlock>, std::ops::Range<usize>),
}

impl Rows {
    fn block(&self) -> &RowBlock {
        match self {
            Rows::Chunk(block, _) => block,
            Rows::Whole(block) | Rows::Part(block, _) => block,
        }
    }

    /// Where the rows at hand end in the block.
    fn end(&self) -> usize {
        match self {
            Rows::Part(block, rows) => rows.end.min(block.len()),
            Rows::Chunk(..) | Rows::Whole(_) => self.block().len(),
        }
    }
}

/// Streams a table one CHUNK_ROWS-sized buffer at a time, or a copy of all of it. `resume_after` is
/// a keyset cursor (the real last key, not a counter) so chunk boundaries stay
/// correct across the gaps that a DELETE leaves.
pub(crate) struct HeedTableSource {
    /// The database's number, if the statement can keep the stored graphs of the rows.
    db_id: Option<u64>,
    graphs: Arc<GraphRead>,
    table: String,
    /// The table's name as the key of its stored graphs.
    table_key: Arc<str>,
    rows: Rows,
    pos: usize,                              // next row within the block
    resume_after: Option<SmallVec<[u8; 8]>>, // opaque keyset cursor; heap-free for u64 keys
    exhausted: bool,                         // last chunk was short: no more rows
    rows_emitted: u64,                       // total so far, for decode-error messages
}

impl DataSource for HeedTableSource {
    fn open(&mut self) -> EvalResult<()> {
        // Reset for a fresh scan (VM lifecycle: open once, next_row until false, close once).
        (self.exhausted, self.pos) = match &mut self.rows {
            Rows::Chunk(block, _) => {
                block.clear();
                (false, 0)
            }
            // Its one block is all there is
            Rows::Whole(_) => (true, 0),
            Rows::Part(_, rows) => (true, rows.start),
        };
        self.resume_after = None;
        self.rows_emitted = 0;
        Ok(())
    }

    fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> EvalResult<bool> {
        interrupt::check()?;
        if self.pos >= self.rows.end() {
            if self.exhausted {
                return Ok(false);
            }
            self.load_next_chunk()
                .map_err(|e| EngineError::ReaderError(format!("chunk scan failed: {e}")))?;
            if self.rows.block().offsets.is_empty() {
                return Ok(false);
            }
        }
        let block = self.rows.block();
        let r = block.offsets[self.pos].clone();
        let row = &block.bytes[r.start as usize..r.end as usize];
        // Each read of a copied row charges the statement, a join's repeated reads included,
        // so a stored definition's queries cannot run for long on a small budget
        if matches!(self.rows, Rows::Whole(_)) && !self.graphs.charge_hit(read_units(row)) {
            return Err(EngineError::ReaderError(OVER_BUDGET.to_string()));
        }
        // Safety: `row`'s string/bytes leaves are laundered into the arena, so
        // they must outlive the engine's use of this row. `BufferStability::
        // UntilNext` guarantees the engine won't hold a row past the next
        // `next_row` call (later consumers deep-copy), and a chunk is only
        // refilled in load_next_chunk on a subsequent `next_row` — so no live
        // borrow aliases the buffer at refill. A copy's block is never
        // refilled, and `self` keeps it alive as it keeps a chunk. See
        // deserialize_row_into's # Safety block.
        let row_id = self.db_id.zip(block.row_ids.get(self.pos));
        let origin = row_id.map(|(db, &row)| RowOrigin {
            db,
            table: &self.table_key,
            row,
            writes: block.writes,
        });
        unsafe { deserialize_row_into(row, writer, 0, &self.graphs, origin) }.map_err(
            |e: DeserializeError| {
                EngineError::ReaderError(format!("row {} decode failed: {e}", self.rows_emitted))
            },
        )?;
        self.pos += 1;
        self.rows_emitted += 1;
        Ok(true)
    }

    fn close(&mut self) -> EvalResult<()> {
        Ok(())
    }
}

impl HeedTableSource {
    fn new(db: &Arc<HeedDB>, graphs: &Arc<GraphRead>, table: &str, rows: Rows) -> Self {
        HeedTableSource {
            db_id: Some(db.id()),
            graphs: Arc::clone(graphs),
            table: table.to_string(),
            table_key: Arc::from(table),
            rows,
            pos: 0,
            resume_after: None,
            exhausted: false,
            rows_emitted: 0,
        }
    }

    /// Copies the next CHUNK_ROWS rows after the last key read into the reused buffer, so no row
    /// borrows from the database.
    fn load_next_chunk(&mut self) -> Result<(), StorageError> {
        let Rows::Chunk(block, table) = &mut self.rows else {
            self.exhausted = true;
            return Ok(());
        };
        block.clear();
        block.writes = table.writes();
        self.pos = 0;

        let name = &self.table;
        let mut last_key: SmallVec<[u8; 8]> = SmallVec::new(); // inline for u64 keys
        let count = table.read_after(self.resume_after.as_deref(), CHUNK_ROWS, |key, value| {
            last_key.clear();
            last_key.extend_from_slice(key);
            block.push(name, key, value)
        })?;
        if count > 0 {
            self.resume_after = Some(last_key);
        }
        // A short chunk means that no rows are left
        self.exhausted = count < CHUNK_ROWS;
        Ok(())
    }
}

/// Tables as one snapshot had them, by canonical name: all that the row queries of a property
/// graph can read. A name it does not have is not found, and there are no table functions, so a
/// stored definition cannot read a file or run a command whatever its text says.
#[derive(Clone)]
pub(crate) struct SnapshotCatalog {
    db: Arc<HeedDB>,
    graphs: Arc<GraphRead>,
    tables: Arc<HashMap<EntryId, (String, Arc<RowBlock>)>>,
    scans: HashMap<ScanId, EntryId>,
}

impl SnapshotCatalog {
    /// Two names with one entry id are an error, since one would hide the other.
    pub(crate) fn new(
        db: &Arc<HeedDB>,
        graphs: &Arc<GraphRead>,
        blocks: impl IntoIterator<Item = (String, Arc<RowBlock>)>,
    ) -> Result<Self, StorageError> {
        let mut tables: HashMap<_, (String, _)> = HashMap::new();
        for (name, block) in blocks {
            let id = hash_to_entry_id(&name);
            if let Some((existing, _)) = tables.insert(id, (name.clone(), block)) {
                return Err(StorageError::HashCollision {
                    existing,
                    new: name,
                });
            }
        }
        Ok(SnapshotCatalog {
            db: Arc::clone(db),
            graphs: Arc::clone(graphs),
            tables: Arc::new(tables),
            scans: HashMap::new(),
        })
    }

    /// The rows of the table with the canonical name `table`.
    pub(crate) fn rows(&self, table: &str) -> Option<&Arc<RowBlock>> {
        let (name, rows) = self.tables.get(&hash_to_entry_id(table))?;
        (name == table).then_some(rows)
    }
}

/// Some rows of one table, for a query on any thread. It has nothing but the copied rows, not the
/// database, and charges nothing. A row with a stored graph is an error.
#[derive(Clone)]
pub(crate) struct RowsCatalog {
    table: Arc<str>,
    rows: Arc<RowBlock>,
    range: std::ops::Range<usize>,
}

impl RowsCatalog {
    pub(crate) fn new(table: &str, rows: &Arc<RowBlock>, range: std::ops::Range<usize>) -> Self {
        RowsCatalog {
            table: table.into(),
            rows: Arc::clone(rows),
            range,
        }
    }
}

impl CompilationCatalog for RowsCatalog {
    fn get_table(&self, path: &[BindingsName<'_>]) -> Option<DataSourceHandle> {
        let [name] = path else {
            return None;
        };
        let canonical = canonical_name(name).filter(|name| **name == *self.table)?;
        let id = hash_to_entry_id(&canonical);
        Some(DataSourceHandle::new(id, Arc::new(HeedTableMetadata)))
    }
}

impl ExecutionCatalog for RowsCatalog {
    fn prepare(&mut self, _: &CatalogScans) {}

    fn create(&self, _: ScanId) -> EvalResult<Box<dyn DataSource>> {
        // The one table is all that a scan can be of
        Ok(Box::new(HeedTableSource {
            db_id: None,
            graphs: Arc::new(GraphRead::new(0)),
            table: self.table.to_string(),
            table_key: Arc::clone(&self.table),
            rows: Rows::Part(Arc::clone(&self.rows), self.range.clone()),
            pos: 0,
            resume_after: None,
            exhausted: true,
            rows_emitted: 0,
        }))
    }
}

impl CompilationCatalog for SnapshotCatalog {
    fn get_table(&self, path: &[BindingsName<'_>]) -> Option<DataSourceHandle> {
        let [name] = path else {
            return None;
        };
        let canonical = canonical_name(name)?;
        let id = hash_to_entry_id(&canonical);
        let (table, _) = self.tables.get(&id)?;
        (*table == canonical).then(|| DataSourceHandle::new(id, Arc::new(HeedTableMetadata)))
    }
}

impl ExecutionCatalog for SnapshotCatalog {
    fn prepare(&mut self, scans: &CatalogScans) {
        self.scans = scans.iter().map(|(scan, entry, _)| (scan, entry)).collect();
    }

    fn create(&self, scan_id: ScanId) -> EvalResult<Box<dyn DataSource>> {
        let entry = self.scans.get(&scan_id);
        let (name, block) = entry.and_then(|id| self.tables.get(id)).ok_or_else(|| {
            EngineError::IllegalState("a scan of a table that is not in the snapshot".to_string())
        })?;
        let rows = Rows::Whole(Arc::clone(block));
        Ok(Box::new(HeedTableSource::new(
            &self.db,
            &self.graphs,
            name,
            rows,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables_value(name: &str) -> Vec<u8> {
        let mut v = Vec::new();
        crate::row_codec::serialize_name_row(&[name], &mut v).unwrap();
        v
    }

    /// Open a DB and bootstrap `_tables` so user-table creates can proceed
    /// (`create_table` now requires the catalog to exist first).
    fn open_bootstrapped(path: &std::path::Path) -> Arc<HeedDB> {
        let db = Arc::new(HeedDB::open(path).unwrap());
        db.create_table("_tables", &tables_value("_tables"))
            .unwrap()
            .commit()
            .unwrap();
        db
    }

    #[test]
    fn metadata_resolve_returns_none() {
        let m = HeedTableMetadata;
        assert!(m
            .resolve(&BindingsName::CaseInsensitive("anything".into()))
            .is_none());
        assert!(matches!(m.buffer_stability(), BufferStability::UntilNext));
    }

    #[test]
    fn compilation_catalog_returns_none_for_missing_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cat.pqlite");
        let db = Arc::new(HeedDB::open(&path).unwrap());
        let cat = HeedCompilationCatalog::new(Snapshot::new(&db).unwrap());
        let bindings = [BindingsName::CaseInsensitive(std::borrow::Cow::Borrowed(
            "nope",
        ))];
        assert!(cat.get_table(&bindings).is_none());
    }

    /// Build a `HeedTableSource` bound to `db`/`table` in the pre-scan state
    /// (as `create()` produces it), so tests can drive `load_next_chunk`
    /// directly without a `RegisterWriter`.
    fn source_for(db: &Arc<HeedDB>, table: &str) -> HeedTableSource {
        HeedTableSource {
            db_id: Some(db.id()),
            graphs: Arc::default(),
            table: table.to_string(),
            table_key: Arc::from(table),
            rows: Rows::Chunk(
                RowBlock::default(),
                Snapshot::new(db).unwrap().table(table).unwrap(),
            ),
            pos: 0,
            resume_after: None,
            exhausted: false,
            rows_emitted: 0,
        }
    }

    #[test]
    fn streaming_single_chunk_reads_all_rows_when_under_chunk_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("single.pqlite");
        let db = open_bootstrapped(&path);

        let mut w = db.create_table("t", &tables_value("t")).unwrap();
        w.push_row(&[0xAA, 0xBB]).unwrap();
        w.push_row(&[0xCC]).unwrap();
        w.push_row(&[0xDD, 0xEE, 0xFF]).unwrap();
        w.commit().unwrap();

        let mut src = source_for(&db, "t");
        src.load_next_chunk().unwrap();

        assert_eq!(src.rows.block().offsets.len(), 3);
        assert!(src.exhausted);
        assert_eq!(src.rows.block().offsets, vec![0u32..2, 2..3, 3..6]);
        assert_eq!(
            src.rows.block().bytes,
            vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]
        );
    }

    #[test]
    fn streaming_spans_multiple_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("multi.pqlite");
        let db = open_bootstrapped(&path);

        // Distinct byte per row so the asserts can catch any overlap or gap.
        let total = CHUNK_ROWS + 5;
        let mut w = db.create_table("t", &tables_value("t")).unwrap();
        for i in 0..total {
            w.push_row(&[i as u8]).unwrap();
        }
        w.commit().unwrap();

        let mut src = source_for(&db, "t");

        src.load_next_chunk().unwrap();
        assert_eq!(src.rows.block().offsets.len(), CHUNK_ROWS);
        assert!(!src.exhausted);
        assert_eq!(
            src.resume_after.as_deref(),
            Some(&(CHUNK_ROWS as u64 - 1).to_be_bytes()[..])
        );
        let chunk1: Vec<u8> = src.rows.block().bytes.clone();
        assert_eq!(chunk1, (0..CHUNK_ROWS as u8).collect::<Vec<u8>>());

        src.load_next_chunk().unwrap();
        assert_eq!(src.rows.block().offsets.len(), 5);
        assert!(src.exhausted);
        let chunk2: Vec<u8> = src.rows.block().bytes.clone();
        assert_eq!(
            chunk2[0], CHUNK_ROWS as u8,
            "chunk 2 resumes at row 64, no re-read"
        );
        assert_eq!(chunk2, (CHUNK_ROWS as u8..total as u8).collect::<Vec<u8>>());

        let mut all = chunk1;
        all.extend_from_slice(&chunk2);
        assert_eq!(all, (0..total as u8).collect::<Vec<u8>>());
    }

    #[test]
    fn streaming_empty_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.pqlite");
        let db = open_bootstrapped(&path);
        db.create_table("t", &tables_value("t"))
            .unwrap()
            .commit()
            .unwrap();

        let mut src = source_for(&db, "t");
        src.load_next_chunk().unwrap();

        assert!(src.rows.block().offsets.is_empty());
        assert!(src.rows.block().bytes.is_empty());
        assert!(src.exhausted);
    }

    #[test]
    fn streaming_reads_sparse_keys_within_one_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sparse.pqlite");
        let db = open_bootstrapped(&path);
        db.create_table("t", &tables_value("t"))
            .unwrap()
            .commit()
            .unwrap();

        // inject bypasses the encoder to make the gapped keys a DELETE would leave.
        let keys = [0u64, 1, 2, 100, 101, 200];
        for (i, &k) in keys.iter().enumerate() {
            db.inject_row_for_tests("t", k, &[i as u8]);
        }

        let mut src = source_for(&db, "t");
        src.load_next_chunk().unwrap();

        assert_eq!(src.rows.block().offsets.len(), 6);
        assert!(src.exhausted);
        assert_eq!(src.rows.block().bytes, (0u8..6).collect::<Vec<u8>>());
        assert_eq!(src.resume_after.as_deref(), Some(&200u64.to_be_bytes()[..]));
    }

    #[test]
    fn streaming_keyset_resume_survives_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gaps.pqlite");
        let db = open_bootstrapped(&path);
        db.create_table("t", &tables_value("t"))
            .unwrap()
            .commit()
            .unwrap();

        // Dense keys 0..64 (payload = low byte, so key 63 = 0x3F), a gap, then
        // keys 1000.. (payload 0xF0..) — distinct so chunk 2's first row is identifiable.
        for k in 0..CHUNK_ROWS as u64 {
            db.inject_row_for_tests("t", k, &[k as u8]);
        }
        for (i, k) in (1000u64..1006).enumerate() {
            db.inject_row_for_tests("t", k, &[0xF0 | i as u8]);
        }

        let mut src = source_for(&db, "t");

        src.load_next_chunk().unwrap();
        assert_eq!(src.rows.block().offsets.len(), CHUNK_ROWS);
        assert!(!src.exhausted);
        assert_eq!(
            src.resume_after.as_deref(),
            Some(&(CHUNK_ROWS as u64 - 1).to_be_bytes()[..])
        );

        src.load_next_chunk().unwrap();
        assert_eq!(src.rows.block().offsets.len(), 6);
        assert!(src.exhausted);
        let first = &src.rows.block().bytes
            [src.rows.block().offsets[0].start as usize..src.rows.block().offsets[0].end as usize];
        assert_eq!(
            first,
            &[0xF0],
            "chunk 2 resumes at key 1000, not a re-read of 63"
        );
        assert_eq!(
            src.resume_after.as_deref(),
            Some(&1005u64.to_be_bytes()[..])
        );
    }

    #[test]
    fn streaming_tolerates_string_keys_for_system_table() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(HeedDB::open(&dir.path().join("systbl.pqlite")).unwrap());
        db.create_table("_tables", &tables_value("_tables"))
            .unwrap()
            .commit()
            .unwrap();
        let mut src = source_for(&db, "_tables");
        src.load_next_chunk().unwrap(); // must NOT fire the 8-byte canary
        assert_eq!(src.rows.block().offsets.len(), 1);
        assert_eq!(src.resume_after.as_deref(), Some(&b"_tables"[..]));
        assert!(src.exhausted);
    }

    #[test]
    fn streaming_string_keys_resume_across_chunk_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(HeedDB::open(&dir.path().join("bigcat.pqlite")).unwrap());
        db.create_table("_tables", &tables_value("_tables"))
            .unwrap()
            .commit()
            .unwrap();
        for i in 0..70u32 {
            let name = format!("tbl_{i:03}");
            db.create_table(&name, &tables_value(&name))
                .unwrap()
                .commit()
                .unwrap();
        }
        let mut src = source_for(&db, "_tables");
        src.load_next_chunk().unwrap();
        assert_eq!(
            src.rows.block().offsets.len(),
            CHUNK_ROWS,
            "first chunk full"
        );
        assert!(!src.exhausted);
        let first_resume = src.resume_after.clone();
        src.load_next_chunk().unwrap();
        assert!(src.exhausted, "second chunk drains the rest");
        assert_ne!(
            src.resume_after, first_resume,
            "cursor advanced past chunk 1"
        );
        assert_eq!(src.rows.block().offsets.len(), 7); // 71 total (_tables + tbl_000..069) = 64 + 7
    }

    #[test]
    fn streaming_still_rejects_non_8_byte_keys_for_user_tables() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("baduser.pqlite"));
        db.create_table("t", &tables_value("t"))
            .unwrap()
            .commit()
            .unwrap();
        {
            let mut wtxn = db.env().write_txn().unwrap();
            let tbl: heed::Database<heed::types::Bytes, heed::types::Bytes> =
                db.env().open_database(&wtxn, Some("t")).unwrap().unwrap();
            tbl.put(&mut wtxn, b"abc", &[0x00]).unwrap(); // 3-byte key in a USER table
            wtxn.commit().unwrap();
        }
        let mut src = source_for(&db, "t");
        let err = src.load_next_chunk().unwrap_err();
        assert!(
            matches!(err, StorageError::Codec(ref m) if m.contains("expected 8")),
            "user-table non-8-byte key must fail the canary; got {err:?}"
        );
    }

    #[test]
    fn compilation_catalog_returns_handle_for_existing_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cat.pqlite");
        let db = open_bootstrapped(&path);
        let mut w = db
            .create_table("widgets", &tables_value("widgets"))
            .unwrap();
        // TAG_NULL: a complete single-byte NULL row (NULL has no payload);
        // only used to confirm catalog plumbing.
        w.push_row(&[crate::row_codec::TAG_NULL]).unwrap();
        w.commit().unwrap();

        let cat = HeedCompilationCatalog::new(Snapshot::new(&db).unwrap());
        let bindings = [BindingsName::CaseInsensitive(std::borrow::Cow::Borrowed(
            "widgets",
        ))];
        assert!(
            cat.get_table(&bindings).is_some(),
            "expected a handle for 'widgets'"
        );
    }
}
