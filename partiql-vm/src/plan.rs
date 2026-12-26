use std::collections::HashMap;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use crate::aggregate;
use crate::arena::{Arena, ArenaMark};
use crate::builtins::BuiltinFunctions;
use crate::catalog::ExecutionContext;
use crate::compare::eqg_key;
use crate::error::{EngineError, Result};
use crate::expr::{Coercion, Inst, Program, TopRows};
use crate::groups::Stepping;
use crate::hash_join::{HashJoin, RowBatch, Use};
use crate::hash_table::{HashTable, KeyForm};
use crate::json::SiteScratch;
use crate::row_join::RowJoin;
use crate::sorter::Sorter;
use crate::source::RegisterWriter;
use crate::source::{BorrowedSource, DataSourceImpl, InlineDataSource, ScanLayout};
use crate::value::{value_ref_to_owned, variant, RegisterReader, Shape, ValueOwned, ValueRef};
use graph_run::{as_static, GraphFrame};
use join_run::KeyGuard;
use partiql_graph::GraphWork;
use std::rc::Rc;

#[cfg(test)]
mod absent_fields;
mod graph_run;
mod join_run;
mod row_join_run;

/// Where a run of the dispatch loop stopped.
pub(super) enum Exit {
    /// At `EmitRow`, with a result row in the output registers.
    Row,
    /// At the `GraphYield` or `BatchYield` that ends a routine another instruction runs.
    Yield,
    /// At the `BatchEnd` after the last row of a batch's input.
    BatchEnd,
}
use partiql_json::ops::{ClockDate, OpCx, UNUSED_DATE};
use partiql_json::path::PathLimits;
use partiql_json::JsonError;
use partiql_json_item::{JsonDate, JsonView};

/// Unique identifier for a scan operation within a compiled plan.
///
/// Each table scan gets a unique ScanId, even when scanning the same table
/// multiple times (e.g., self-joins). This enables external data sources to
/// provide different implementations for different scans of the same table.
#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
pub struct ScanId(u64);

impl ScanId {
    pub(crate) fn new(id: u64) -> Self {
        ScanId(id)
    }

    pub fn as_u64(&self) -> u64 {
        self.0
    }
}

// Re-export ObjectId from partiql_common for convenience
pub use partiql_common::catalog::ObjectId;

/// Controls runtime error handling: coerce-to-MISSING (`Permissive`) vs. error (`Strict`).
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum EvaluationMode {
    Strict,
    Permissive,
}

/// Metadata for a scan operation, known at compile time.
///
/// Associates a scan with its layout and the table being scanned.
#[derive(Clone, Debug)]
pub struct ScanMetadata {
    pub layout: ScanLayout,
    pub object_id: ObjectId,
}

/// Metadata for a table function scan, known at compile time.
///
/// Associates a table function scan with its function name, output layout,
/// and the register slots where each argument has been evaluated.
#[derive(Clone, Debug)]
pub struct TableFnScanMetadata {
    pub func_name: String,
    pub layout: ScanLayout,
    pub arg_slots: Vec<crate::arena::SlotId>,
}

/// Index of cursor 0's row bank; cursor `n` uses bank `CURSOR_BANK_BASE + n`.
const CURSOR_BANK_BASE: usize = 2;

/// Metadata for a cursor in bytecode mode.
///
/// Each cursor corresponds to a data source that can be opened/closed/iterated.
/// The cursor_id in bytecode instructions indexes into the VM's cursor array,
/// and this maps it to the scan_id for data source resolution.
#[derive(Clone, Debug)]
pub struct CursorInfo {
    pub scan_id: ScanId,
    /// First register of this cursor's window. A data source writes its row into
    /// `ScanLayout` slots relative to this base, so several cursors (one per side of a
    /// join) can each fill their own registers.
    pub slot_base: u16,
    /// The source's rows are in an order known when the query compiles (a list), so each
    /// has a position (`AT`). A cursor bound to a value when it opens learns it then.
    pub ordered: bool,
    /// The register for whether the row is not NULL, if the plan asks (see `Inst::RowField`). It is up to
    /// date for a row that lacks a field, as it is read for no other.
    pub(crate) row_present: Option<u16>,
    /// The registers in this cursor's window: one per projection of the scan's layout, or one for
    /// a scan that reads whole values. The source can write no others.
    pub(crate) width: u16,
}

/// Compiled query execution plan — pure bytecode.
///
/// Contains a single flat `Program` (instruction stream) that encodes the entire
/// query: scan, filter, project, limit — all as bytecode instructions. The VM
/// dispatches these instructions directly in a tight loop.
///
/// # Execution Model
/// - `OpenCursor` / `NextRow` / `CloseCursor` manage data source iteration
/// - Scalar instructions (Add, Eq, GetField, MakeTuple, etc.) compute expressions
/// - `JumpIfNotTrue` implements WHERE clause filtering
/// - `EmitRow` yields a result row (coroutine-style pause)
/// - `DecrOrJump` implements LIMIT, `SkipRow` OFFSET
/// - `Halt` terminates execution
///
/// # Thread Safety
/// CompiledPlan is Send + Sync. Multiple VMs can be created from the same plan
/// for concurrent execution — each VM has its own registers, arena, and cursors.
pub struct CompiledPlan {
    /// The bytecode program encoding the full query.
    pub(crate) program: Program,
    /// Cursor metadata. Index = cursor_id used in OpenCursor/NextRow/CloseCursor.
    pub(crate) cursors: Vec<CursorInfo>,
    /// Shape describing the structure of query results.
    pub(crate) shape: Shape,
    /// Number of output slots (first N registers are the result row).
    pub(crate) slot_count: usize,
    /// Scan metadata keyed by ScanId for catalog resolution.
    pub(crate) scan_metadata: HashMap<ScanId, ScanMetadata>,
    /// Inline data for scans backed by literal expressions (not catalog tables).
    pub(crate) inline_scans: HashMap<ScanId, Vec<ValueOwned>>,
    /// Scan IDs that are expression-based (materialized at runtime via MaterializeCursor).
    pub(crate) expr_scan_ids: Vec<ScanId>,
    /// Table function scans keyed by ScanId. These are bound at runtime by
    /// the `CreateTableFnCursor` instruction.
    pub(crate) table_fn_scans: HashMap<ScanId, TableFnScanMetadata>,
    /// Sorter metadata for GROUP BY and ORDER BY. Index = sorter_id. Each entry describes
    /// how the key fields order the records.
    pub(crate) sorter_metadata: Vec<SorterMetadata>,
    /// The keys of each hash table the program uses, for DISTINCT and the set operators. Index =
    /// the `table` of the hash table instructions.
    pub(crate) hash_tables: Vec<KeyForm>,
    /// Strict mode: a value an operation can't take is an error, rather than MISSING.
    pub(crate) mode: EvaluationMode,
}

/// Compile-time metadata for a sorter used by GROUP BY or ORDER BY.
#[derive(Debug, Clone)]
pub struct SorterMetadata {
    pub keys: SortKeys,
}

/// How a sorter orders its records by their leading fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SortKeys {
    /// GROUP BY: the first `n` fields, in any order that brings equal keys together.
    Group(usize),
    /// ORDER BY: one field per sort key, in order.
    Order(Vec<SortOrder>),
}

/// One ORDER BY sort key's direction and placement of NULL and MISSING.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortOrder {
    pub desc: bool,
    pub nulls_first: bool,
}

const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<CompiledPlan>();
};

impl Clone for CompiledPlan {
    fn clone(&self) -> Self {
        Self {
            program: self.program.clone(),
            cursors: self.cursors.clone(),
            shape: self.shape.clone(),
            slot_count: self.slot_count,
            scan_metadata: self.scan_metadata.clone(),
            inline_scans: self.inline_scans.clone(),
            expr_scan_ids: self.expr_scan_ids.clone(),
            table_fn_scans: self.table_fn_scans.clone(),
            sorter_metadata: self.sorter_metadata.clone(),
            hash_tables: self.hash_tables.clone(),
            mode: self.mode,
        }
    }
}

/// Where a cursor's slots start in the registers.
fn cursor_window(cursor: &CursorInfo) -> String {
    format!("  (base {})", cursor.slot_base)
}

impl fmt::Display for CompiledPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "CompiledPlan {{")?;
        writeln!(f, "  slot_count: {}", self.slot_count)?;
        writeln!(f, "  registers: {}", self.program.reg_count)?;
        writeln!(f, "  cursors: {}", self.cursors.len())?;
        for (i, cursor) in self.cursors.iter().enumerate() {
            if let Some(tf_meta) = self.table_fn_scans.get(&cursor.scan_id) {
                write!(
                    f,
                    "    {:4}: table_fn \"{}\" args={:?} → ",
                    i, tf_meta.func_name, tf_meta.arg_slots
                )?;
                for (j, proj) in tf_meta.layout.projections.iter().enumerate() {
                    if j > 0 {
                        write!(f, ", ")?;
                    }
                    match &proj.source.source_type {
                        crate::source::ScanSourceType::WholeValue => {
                            write!(f, "slot {} ← WholeValue", proj.target_slot)?;
                        }
                        crate::source::ScanSourceType::FieldPath(name) => {
                            write!(
                                f,
                                "slot {} ← Field({})",
                                proj.target_slot,
                                crate::expr::bindings_name_to_string(name)
                            )?;
                        }
                        crate::source::ScanSourceType::ColumnIndex(idx) => {
                            write!(f, "slot {} ← Column({})", proj.target_slot, idx)?;
                        }
                    }
                }
                writeln!(f, "{}", cursor_window(cursor))?;
            } else if let Some(meta) = self.scan_metadata.get(&cursor.scan_id) {
                write!(f, "    {:4}: ", i)?;
                for (j, proj) in meta.layout.projections.iter().enumerate() {
                    if j > 0 {
                        write!(f, ", ")?;
                    }
                    match &proj.source.source_type {
                        crate::source::ScanSourceType::WholeValue => {
                            write!(f, "slot {} ← WholeValue", proj.target_slot)?;
                        }
                        crate::source::ScanSourceType::FieldPath(name) => {
                            write!(
                                f,
                                "slot {} ← Field({})",
                                proj.target_slot,
                                crate::expr::bindings_name_to_string(name)
                            )?;
                        }
                        crate::source::ScanSourceType::ColumnIndex(idx) => {
                            write!(f, "slot {} ← Column({})", proj.target_slot, idx)?;
                        }
                    }
                }
                writeln!(f, "{}", cursor_window(cursor))?;
            } else {
                writeln!(f, "    {:4}: scan_id={:?}", i, cursor.scan_id)?;
            }
        }
        write!(f, "  output: ")?;
        match &self.shape {
            crate::value::Shape::Bag(row) => {
                write!(f, "Bag(")?;
                fmt_row_shape(f, row)?;
                writeln!(f, ")")?;
            }
            crate::value::Shape::List(row) => {
                write!(f, "List(")?;
                fmt_row_shape(f, row)?;
                writeln!(f, ")")?;
            }
            crate::value::Shape::Single(row) => {
                write!(f, "Single(")?;
                fmt_row_shape(f, row)?;
                writeln!(f, ")")?;
            }
        }
        writeln!(f, "  constants: {}", self.program.consts.len())?;
        for (i, c) in self.program.consts.iter().enumerate() {
            writeln!(f, "    {:4}: {}", i, c)?;
        }
        writeln!(f, "  keys: {}", self.program.keys.len())?;
        for (i, k) in self.program.keys.iter().enumerate() {
            writeln!(f, "    {:4}: \"{}\"", i, k)?;
        }
        for (i, site) in self.program.graph.sites.iter().enumerate() {
            if site.group.is_some() {
                writeln!(f, "  graph match {i}: a row per element")?;
            }
        }
        writeln!(f, "  instructions: {}", self.program.insts.len())?;
        for (i, inst) in self.program.insts.iter().enumerate() {
            writeln!(f, "    {:4}: {:?}", i, inst)?;
        }
        write!(f, "}}")
    }
}

fn fmt_row_shape(f: &mut fmt::Formatter<'_>, row: &crate::value::RowShape) -> fmt::Result {
    use crate::value::{FieldName, RowShape};
    match row {
        RowShape::Register(idx, _) => write!(f, "slot {idx}"),
        RowShape::Struct(fields) => {
            write!(f, "{{ ")?;
            for (i, field) in fields.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                match &field.name {
                    FieldName::Static(name) => write!(f, "'{name}'")?,
                    FieldName::Register(reg) => write!(f, "slot {reg}")?,
                }
                write!(f, ": ")?;
                match &field.value {
                    RowShape::Register(idx, _) => write!(f, "slot {idx}")?,
                    RowShape::Struct(_) => write!(f, "{{...}}")?,
                }
            }
            write!(f, " }}")
        }
    }
}

impl Default for CompiledPlan {
    fn default() -> Self {
        CompiledPlan {
            program: Program::empty(),
            cursors: Vec::new(),
            shape: Shape::default(),
            slot_count: 0,
            scan_metadata: HashMap::new(),
            inline_scans: HashMap::new(),
            expr_scan_ids: Vec::new(),
            table_fn_scans: HashMap::new(),
            sorter_metadata: Vec::new(),
            hash_tables: vec![],
            mode: EvaluationMode::Permissive,
        }
    }
}

impl CompiledPlan {
    /// Get the shape describing the structure of query results.
    pub fn result_shape(&self) -> &Shape {
        &self.shape
    }

    /// Get metadata for a specific scan operation.
    ///
    /// Returns `None` if the scan_id is not found in this plan.
    pub fn get_scan(&self, scan_id: ScanId) -> Option<&ScanMetadata> {
        self.scan_metadata.get(&scan_id)
    }

    /// Iterate over all scans in this plan.
    ///
    /// This allows external catalogs to inspect the plan and prepare
    /// their internal mappings during setup.
    pub fn scans(&self) -> impl Iterator<Item = (ScanId, &ScanMetadata)> + '_ {
        self.scan_metadata.iter().map(|(id, meta)| (*id, meta))
    }

    /// Whether a result can depend on today's date, which only `JSON_VALUE ... RETURNING TIMESTAMP`
    /// reads, for a TIME (EXPERIMENTAL). The date in a `DEFAULT` counts too, though the planner has
    /// read it.
    pub fn reads_today(&self) -> bool {
        self.program.json_sites.iter().any(|op| op.reads_today())
    }

    /// Extract scans for a specific catalog.
    ///
    /// Returns a `CatalogScans` containing only the scans that belong to the
    /// specified catalog, ready to pass to `ExecutionCatalog::prepare()`.
    pub fn scans_for_catalog(
        &self,
        catalog_id: partiql_common::catalog::CatalogId,
    ) -> crate::catalog::CatalogScans {
        let mut scans = crate::catalog::CatalogScans::new();
        for (scan_id, scan_meta) in self.scan_metadata.iter() {
            if scan_meta.object_id.catalog_id() == catalog_id {
                scans.add(
                    *scan_id,
                    scan_meta.object_id.entry_id(),
                    scan_meta.layout.clone(),
                );
            }
        }
        scans
    }
}

/// Single-threaded bytecode virtual machine for executing a compiled PartiQL plan.
///
/// The VM owns all execution state:
/// - Instruction pointer (IP) for the bytecode dispatch loop
/// - Data source cursors (one per `cursor_id` in the program)
/// - Memory arena for per-row computed values
/// - Unified register array (slots + temporaries)
///
/// # Execution Model
/// The VM implements a coroutine-style iterator:
/// - `execute()` returns a `QueryIterator`
/// - Each call to `next()` runs the bytecode dispatch loop until `EmitRow` or `Halt`
/// - `EmitRow` yields a row and saves IP; next call resumes from IP
/// - `Halt` terminates the iteration
///
/// The VM is fully reusable — call `set_context()` to rebind data sources.
/// Multiple VMs can be created from the same `CompiledPlan` for concurrent execution.
pub struct PartiQLVM {
    compiled: Arc<CompiledPlan>,
    /// Data source cursors. Index = cursor_id.
    cursors: Vec<Option<DataSourceImpl>>,
    /// Memory banks. Bank 0 = query-level (persistent across rows).
    /// Bank 1 = scratch bank for expression temporaries, reset at each NextRow (inside a
    /// subquery, only down to where it stood when the subquery started).
    /// Banks 2..2+cursors = one row bank per cursor, reset at that cursor's NextRow, so an
    /// outer join row stays valid while the inner cursor advances.
    /// Banks after those = sorter banks (persistent until sorter closes), then hash table
    /// banks (persistent until the table is reset).
    banks: Vec<Arena>,
    /// Unified register array: [0..slot_count] are output slots, rest are temporaries.
    registers: Vec<ValueRef<'static>>,
    /// Instruction pointer — saved across `EmitRow` yield points.
    ip: usize,
    /// Whether execution has completed (Halt reached).
    halted: bool,
    /// Number of output slots.
    slot_count: usize,
    /// Built-in function registry.
    builtins: BuiltinFunctions,
    /// Registered table functions, keyed by name.
    table_functions: HashMap<String, Arc<dyn crate::source::TableFunction>>,
    /// Sorters for GROUP BY (indexed by sorter_id from bytecode).
    sorters: Vec<Option<Sorter>>,
    /// Hash tables for DISTINCT and the set operators (indexed by table id from bytecode).
    hash_tables: Vec<HashTable>,
    /// The hash joins, and the batches of outer rows they read (indexed by id from bytecode).
    joins: Vec<HashJoin>,
    batches: Vec<RowBatch>,
    row_joins: Vec<RowJoin>,
    /// Set while a loop that fills a table evaluates a key. A key runs no other loop, so one is enough.
    key_guard: Option<KeyGuard>,
    /// Whether a pass over a source raised no error, once it has run.
    source_checks: Vec<Option<bool>>,
    /// The most bytes one join's table or one batch may keep.
    join_share: usize,
    /// Whether each cursor's data source is open, so closing is idempotent.
    source_open: Vec<bool>,
    /// Each cursor's current row's position, if its rows are ordered.
    positions: Vec<Position>,
    /// The scratch bank's floor in each running subquery, innermost last: `NextRow` rewinds
    /// the bank to the innermost, not past it.
    scratch_floors: Vec<ArenaMark>,
    /// The variables of each graph match being run, innermost last.
    graph_frames: Vec<GraphFrame>,
    /// The work of every graph match of one run, against one limit, as in `partiql-eval`.
    graph_work: Rc<GraphWork>,
    max_graph_bindings: usize,
    /// [`ExecutionContext::with_match_elements`].
    match_elements: bool,
    /// The first of the banks of graph matches (one each, for its rows), then of group
    /// aggregates (one each, for its lists).
    graph_banks: usize,
    /// The buffers of each JSON operator call, by its site.
    json_scratch: Vec<SiteScratch>,
    /// The query clock from the execution context, or `None` for the system clock.
    json_clock: Option<partiql_value::DateTime>,
    /// Today's date in UTC for this execution, read once, if a JSON operator call needs it.
    json_today: Option<std::result::Result<JsonDate, JsonError>>,
    /// The path limits of one SQL/JSON path call, with its work budget, fixed for an execution context.
    json_limits: PathLimits,
}

/// The context's query clock, checked: a clock with no date, such as a TIME, is refused here, since the only
/// reader, `JSON_VALUE ... RETURNING TIMESTAMP` of a TIME, needs today's date.
fn query_clock(exec_context: &ExecutionContext) -> Result<Option<partiql_value::DateTime>> {
    match exec_context.now() {
        Some(now) if ClockDate::from(now) == ClockDate::NoDate => Err(EngineError::TypeError(
            "the query clock must be a DATE, TIMESTAMP or TIMESTAMP WITH TIME ZONE".to_string(),
        )),
        now => Ok(now.cloned()),
    }
}

/// The memory limit of a query's hash joins, split evenly between their tables and batches.
fn join_share(compiled: &CompiledPlan, exec_context: &ExecutionContext) -> usize {
    let code = &compiled.program.joins;
    let parts = code.joins.len() + code.batches.len() + code.row_joins.len();
    exec_context.max_join_memory() / parts.max(1)
}

impl PartiQLVM {
    /// Create a new VM instance from a compiled plan.
    ///
    /// # Arguments
    /// * `compiled` - The compiled query plan (bytecode) to execute
    /// * `exec_context` - ExecutionContext for resolving catalog-based data sources
    pub fn new(compiled: CompiledPlan, exec_context: &ExecutionContext) -> Result<Self> {
        let strict = compiled.mode == EvaluationMode::Strict;
        let compiled = Arc::new(compiled);
        let slot_count = compiled.slot_count;

        // Allocate cursor slots (None until OpenCursor is executed)
        let mut cursors: Vec<Option<DataSourceImpl>> = Vec::with_capacity(compiled.cursors.len());
        for _ in 0..compiled.cursors.len() {
            cursors.push(None);
        }

        // Allocate unified register array
        let total_regs = compiled.program.reg_count as usize;
        let registers = vec![ValueRef::Missing; total_regs];

        // Pre-allocate banks: bank[0]=query, bank[1]=scratch, then one per cursor, then sorters
        let mut banks = vec![Arena::new(4096), Arena::new(16384)];
        for _ in 0..compiled.cursors.len() {
            banks.push(Arena::new(16384));
        }
        let mut sorters: Vec<Option<Sorter>> = Vec::new();
        for meta in compiled.sorter_metadata.iter() {
            let bank_id = banks.len();
            banks.push(Arena::new(16384));
            sorters.push(Some(Sorter::new(bank_id, meta.keys.clone())));
        }
        let mut hash_tables = Vec::with_capacity(compiled.hash_tables.len());
        for &form in &compiled.hash_tables {
            hash_tables.push(HashTable::new(banks.len(), form));
            banks.push(Arena::new(16384));
        }
        let graph_banks = banks.len();
        let graph = &compiled.program.graph;
        for _ in 0..graph.sites.len() + graph.groups.len() {
            banks.push(Arena::new(4096));
        }
        let max_graph_bindings = exec_context.max_graph_bindings();
        let join_share = join_share(&compiled, exec_context);

        let mut vm = PartiQLVM {
            compiled,
            cursors,
            banks,
            registers,
            ip: 0,
            halted: false,
            slot_count,
            builtins: BuiltinFunctions::new(strict),
            table_functions: exec_context.table_functions().clone(),
            sorters,
            hash_tables,
            joins: Vec::new(),
            batches: Vec::new(),
            row_joins: Vec::new(),
            key_guard: None,
            source_checks: Vec::new(),
            join_share,
            source_open: Vec::new(),
            positions: Vec::new(),
            scratch_floors: Vec::new(),
            graph_frames: Vec::new(),
            graph_work: Rc::new(GraphWork::new(max_graph_bindings)),
            max_graph_bindings,
            match_elements: exec_context.match_elements(),
            graph_banks,
            json_scratch: Vec::new(),
            json_clock: query_clock(exec_context)?,
            json_today: None,
            json_limits: PathLimits::default().with_max_steps(exec_context.max_json_steps()),
        };
        vm.json_scratch = vm
            .compiled
            .program
            .json_sites
            .iter()
            .map(SiteScratch::new)
            .collect();
        vm.reset_cursor_state();
        vm.reset_joins();

        // Pre-create data sources from catalog
        vm.bind_cursors(exec_context)?;

        Ok(vm)
    }

    /// Bind all cursors to data sources from the execution context.
    fn bind_cursors(&mut self, exec_context: &ExecutionContext) -> Result<()> {
        for (cursor_id, cursor_info) in self.compiled.cursors.iter().enumerate() {
            // Check for inline scans first (literal collections in FROM)
            if let Some(values) = self.compiled.inline_scans.get(&cursor_info.scan_id) {
                self.cursors[cursor_id] = Some(DataSourceImpl::Inline(InlineDataSource::new(
                    values.clone(),
                )));
                continue;
            }

            // Skip expression scans — they are bound at runtime by MaterializeCursor
            if self.compiled.expr_scan_ids.contains(&cursor_info.scan_id) {
                continue;
            }

            // Skip table function scans — they are bound at runtime by CreateTableFnCursor
            if self
                .compiled
                .table_fn_scans
                .contains_key(&cursor_info.scan_id)
            {
                continue;
            }

            let scan_meta = self.compiled.get_scan(cursor_info.scan_id).ok_or_else(|| {
                EngineError::IllegalState(format!("Unknown scan_id: {:?}", cursor_info.scan_id))
            })?;
            let catalog = exec_context
                .get_catalog(scan_meta.object_id.catalog_id())
                .ok_or_else(|| {
                    EngineError::IllegalState(format!(
                        "Catalog {:?} not found",
                        scan_meta.object_id.catalog_id()
                    ))
                })?;
            let data_source = catalog.create(cursor_info.scan_id)?;
            self.cursors[cursor_id] = Some(DataSourceImpl::Catalog(data_source));
        }
        Ok(())
    }

    /// Free every bank, with the sorter records and hash table keys that point into them.
    fn free_memory(&mut self) {
        for bank in &self.banks {
            bank.reset();
        }
        for sorter in self.sorters.iter_mut().flatten() {
            sorter.reset();
        }
        for table in &mut self.hash_tables {
            table.free();
        }
        self.reset_joins();
    }

    /// Give each hash join and batch a new state, which keeps nothing.
    fn reset_joins(&mut self) {
        let code = &self.compiled.program.joins;
        self.joins.clear();
        self.joins.resize_with(code.joins.len(), HashJoin::default);
        self.batches.clear();
        self.batches
            .resize_with(code.batches.len(), RowBatch::default);
        self.row_joins.clear();
        self.row_joins
            .resize_with(code.row_joins.len(), RowJoin::default);
        self.source_checks = vec![None; code.source_checks.len()];
    }

    /// Forget which sources are open.
    fn reset_cursor_state(&mut self) {
        self.source_open = vec![false; self.compiled.cursors.len()];
        self.positions = self
            .compiled
            .cursors
            .iter()
            .map(|cursor| Position {
                ordered: cursor.ordered,
                row: -1,
                after_checks: 0,
            })
            .collect();
        self.scratch_floors.clear();
        self.key_guard = None;
        self.json_today = None;
    }

    /// Get the result shape for this VM's query.
    pub fn shape(&self) -> &Shape {
        self.compiled.result_shape()
    }

    /// Execute the plan and return streaming results.
    ///
    /// Returns a `QueryIterator` that yields rows one at a time via the
    /// bytecode dispatch loop. Each call to `next()` runs until `EmitRow`
    /// or `Halt`.
    ///
    /// # Example
    /// ```ignore
    /// let mut vm = PartiQLVM::new(compiled, &exec_context)?;
    /// match vm.execute()? {
    ///     ExecutionResult::Query(mut rows) => {
    ///         while let Some(row) = rows.next() {
    ///             let row = row?;
    ///             // Read the row, or copy it with `to_value`, before the next one
    ///         }
    ///     }
    /// }
    /// ```
    pub fn execute(&mut self) -> Result<ExecutionResult<'_>> {
        // Reset VM state for a new execution
        self.ip = 0;
        self.halted = false;
        self.free_memory();
        // Reset registers
        for reg in self.registers.iter_mut() {
            *reg = ValueRef::Missing;
        }
        self.reset_cursor_state();
        self.graph_frames.clear();
        self.graph_work = Rc::new(GraphWork::new(self.max_graph_bindings));
        Ok(ExecutionResult::Query(QueryIterator::new(self)))
    }

    /// The work the graph matches of the last run have done, as `partiql-eval` counts it
    /// (`max_graph_bindings`).
    pub fn graph_work_used(&self) -> usize {
        self.graph_work.used()
    }

    /// Update the ExecutionContext for this VM.
    ///
    /// Rebinds all cursors to new data sources. The VM must not have active iterators.
    pub fn set_context(&mut self, exec_context: &ExecutionContext) -> Result<()> {
        // Close any open cursors
        for cursor in self.cursors.iter_mut() {
            if let Some(ds) = cursor.as_mut() {
                let _ = ds.close();
            }
            *cursor = None;
        }
        self.table_functions = exec_context.table_functions().clone();
        self.max_graph_bindings = exec_context.max_graph_bindings();
        self.join_share = join_share(&self.compiled, exec_context);
        self.match_elements = exec_context.match_elements();
        self.json_clock = query_clock(exec_context)?;
        self.json_limits = PathLimits::default().with_max_steps(exec_context.max_json_steps());
        self.bind_cursors(exec_context)?;
        self.reset_cursor_state();
        self.ip = 0;
        self.halted = false;
        self.free_memory();
        Ok(())
    }
}

/// Result of query execution.
pub enum ExecutionResult<'vm> {
    /// Query results — streaming iterator over rows.
    Query(QueryIterator<'vm>),
}

/// The rows of a query result, driven by the bytecode dispatch loop.
///
/// Each call to [`next`](QueryIterator::next) runs the VM from the current IP until:
/// - `EmitRow` → yields a row, saves IP for next resumption
/// - `Halt` → returns None (query complete)
/// - Error → returns Some(Err(...))
///
/// Implements RAII: cursors are closed on drop.
///
/// A row borrows this iterator, so read it or copy it before the next one. It is not an
/// [`Iterator`], whose items may outlive the call that gives them.
///
/// ```
/// use partiql_value::Value;
/// use partiql_vm::{value::Shape, QueryIterator, Result};
///
/// fn copy_rows(rows: &mut QueryIterator<'_>, shape: &Shape) -> Result<Vec<Value>> {
///     let mut copies = vec![];
///     while let Some(row) = rows.next() {
///         copies.push(row?.to_value(shape.row_shape())?);
///     }
///     Ok(copies)
/// }
/// ```
///
/// A row with an Ion variant in it cannot be copied this way. Read it with
/// [`RegisterReader::get_value_view`].
///
/// Keeping a row past the next call does not compile:
///
/// ```compile_fail,E0499
/// use partiql_vm::QueryIterator;
///
/// fn keep_a_row(rows: &mut QueryIterator<'_>) {
///     let first = rows.next();
///     let second = rows.next();
///     drop(first);
/// }
/// ```
pub struct QueryIterator<'vm> {
    vm: &'vm mut PartiQLVM,
}

/// A field of a NULL row is NULL.
///
/// Not inlined, as few rows are NULL, and the instruction loop is slower the bigger its body is.
#[cold]
#[inline(never)]
fn null_fields(window: &mut [ValueRef<'_>]) {
    window.fill(ValueRef::Null);
}

impl<'vm> QueryIterator<'vm> {
    fn new(vm: &'vm mut PartiQLVM) -> Self {
        QueryIterator { vm }
    }

    /// The next row, an error, or `None` after the last row or an error. The row borrows the
    /// iterator. Copy it with [`RegisterReader::to_value`] to keep it.
    ///
    /// Runs the bytecode dispatch loop until EmitRow or Halt.
    ///
    /// This is the hot path — a tight loop dispatching relational and scalar
    /// instructions. Relational instructions (OpenCursor, NextRow, etc.) are
    /// handled inline. Scalar instructions delegate to `Program::eval_inst()`.
    // Not `Iterator::next`: the row borrows `self`
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<Result<RegisterReader<'_>>> {
        if self.vm.halted {
            return None;
        }
        // The registers are a buffer of their own, which nothing but the dispatch loop reaches
        // while it runs, so a pointer to them stays valid while it borrows the rest of the VM.
        let registers: *mut [ValueRef<'static>] = self.vm.registers.as_mut_slice();
        // A graph store or a table function may panic. A caller that catches it must not read on:
        // a register may still refer to memory that the panic left freed.
        self.vm.halted = true;
        // SAFETY: as above; the loop and the graph routines it runs reborrow this one slice.
        let error = loop {
            match self.dispatch(unsafe { &mut *registers }, false)? {
                Ok(Exit::Row) => {
                    self.vm.halted = false;
                    let slots = &self.vm.registers[..self.vm.slot_count];
                    return Some(Ok(RegisterReader::new(slots)));
                }
                Ok(Exit::Yield | Exit::BatchEnd) => {
                    break EngineError::IllegalState(
                        "a routine's end outside the routine".to_string(),
                    )
                }
                Err(_) if self.recover() => {}
                Err(e) => break e,
            }
        };
        // An error stops the query, which is still halted: the instruction that failed wrote no result, so reading on
        // would use the previous row's, and could give a row that a refused comparison should have blocked
        Some(Err(error))
    }

    /// `SorterInsert`: put a row in a sorter, or aggregate it into its group.
    // Keep this out of line. Inlined, it takes registers from the dispatch loop, which slows every query.
    #[inline(never)]
    fn sorter_insert<'a>(
        &mut self,
        inst: &Inst,
        regs: &mut [ValueRef<'a>],
        banks: &'a [Arena],
    ) -> Result<()> {
        let Inst::SorterInsert {
            sorter_id,
            src_reg,
            reg_count,
            key_reg,
            weight,
            group,
        } = inst
        else {
            return Err(EngineError::IllegalState("not a SorterInsert".to_string()));
        };
        let sorter = match self.vm.sorters.get_mut(*sorter_id as usize) {
            Some(Some(s)) => s,
            _ => {
                return Err(EngineError::IllegalState(format!(
                    "sorter {} not bound",
                    sorter_id
                )))
            }
        };
        let bank = &banks[sorter.bank_id];
        let start = *src_reg as usize;
        let count = *reg_count as usize;
        let (group_keys, order_keys, decoded) = (
            sorter.group_key_fields(),
            sorter.order_key_fields(),
            sorter.decoded_fields(),
        );
        // Safety: sorter bank outlives the sorter records.
        // Same contract as the VM's register/arena relationship.
        let copy = |value: ValueRef<'_>| unsafe {
            std::mem::transmute::<ValueRef<'_>, ValueRef<'static>>(copy_value_ref_to_bank(
                value, bank,
            ))
        };
        let weight = match weight.map(|reg| regs[reg as usize]) {
            Some(ValueRef::I64(weight)) => weight,
            _ => 1,
        };
        let steps = group.as_ref().filter(|_| sorter.aggregates_next());
        let has_keys = steps.is_some();
        if sorter.drops_rows() {
            let keys = &mut regs[start..start + order_keys];
            // The keys of a row that is kept are decoded again below, which does nothing to a decoded value
            for key in &mut *keys {
                *key = variant::lower_deep(*key, &banks[1])?;
            }
            if sorter.drop_row(keys, copy) {
                return Ok(());
            }
        }
        if let Some(steps) = steps {
            let stepping = Stepping {
                steps,
                strict: self.vm.compiled.mode == EvaluationMode::Strict,
                copy,
            };
            let row = start..start + count;
            if aggregate_row(sorter, &stepping, weight, regs, row, *key_reg, banks)? {
                return Ok(());
            }
        }
        sorter.set_weight(weight);
        let row = &regs[start..start + count];
        // A GROUP BY key is grouped by its `eqg` key (made in scratch, then copied)
        for (i, reg) in row[..group_keys].iter().enumerate() {
            let key = match has_keys {
                true => regs[*key_reg as usize + i],
                false => eqg_key(*reg, &banks[1])?,
            };
            sorter.push(copy(key));
        }
        for (i, reg) in row.iter().enumerate() {
            // An ORDER BY key has its variants decoded however nested, and another
            // value read as one its own; the VM has no type for some
            let value = match (i < order_keys, i < decoded) {
                (true, _) => variant::lower_deep(*reg, &banks[1])?,
                (false, true) => variant::lower(*reg, &banks[1])?,
                (false, false) => *reg,
            };
            sorter.push(copy(value));
        }
        sorter.end_record(count);
        Ok(())
    }

    /// Run a routine from the current IP until its `GraphYield`, `BatchYield` or `BatchEnd`.
    pub(super) fn dispatch_nested(
        &mut self,
        regs: &mut [ValueRef<'static>],
    ) -> Option<Result<Exit>> {
        loop {
            let exit = self.dispatch(regs, true);
            if !matches!(exit, Some(Err(_))) || !self.recover() {
                return exit;
            }
        }
    }

    /// Run the bytecode from the current IP until `EmitRow` or `Halt`, or, in a `nested` run
    /// of a routine, until its end. A nested run must not emit a row. After an error, [`Self::recover`] says whether to
    /// call it again.
    fn dispatch(
        &mut self,
        registers: &mut [ValueRef<'static>],
        nested: bool,
    ) -> Option<Result<Exit>> {
        // Transmute register lifetimes to match arena lifetime.
        // Safety: VM owns both arena and registers; arena is reset per-row,
        // and a row borrows the iterator, so none is held across next() calls.
        let regs = unsafe {
            std::mem::transmute::<&mut [ValueRef<'static>], &mut [ValueRef<'_>]>(registers)
        };

        // The program outlives this run however graph routines nest
        let compiled = Arc::clone(&self.vm.compiled);
        let program = &compiled.program;
        let insts = &program.insts;
        // The banks are made with the VM and never added to while it runs, so values of
        // theirs do not borrow the VM, and a graph instruction may borrow all of it.
        // SAFETY: as above; the banks are reached only by shared references.
        let banks: &[Arena] = unsafe { &*std::ptr::from_ref(self.vm.banks.as_slice()) };

        loop {
            if self.vm.ip >= insts.len() {
                self.vm.halted = true;
                return None;
            }

            let inst = &insts[self.vm.ip];
            self.vm.ip += 1;

            match inst {
                Inst::OpenCursor { cursor_id } => {
                    let c = *cursor_id as usize;
                    let cursor = match self.vm.cursors.get_mut(c) {
                        Some(Some(c)) => c,
                        _ => {
                            return Some(Err(EngineError::IllegalState(format!(
                                "cursor {} not bound",
                                cursor_id
                            ))))
                        }
                    };
                    if let Err(e) = cursor.open() {
                        return Some(Err(e));
                    }
                    self.vm.source_open[c] = true;
                    self.vm.positions[c].row = -1;
                }

                Inst::NextRow {
                    cursor_id,
                    eof_target,
                } => {
                    // Reset the scratch bank (down to the running subquery's floor) and this
                    // cursor's row bank for the new row
                    let c = *cursor_id as usize;
                    let bank_id = CURSOR_BANK_BASE + c;
                    let floor = self.vm.scratch_floors.last().copied().unwrap_or_default();
                    banks[1].rewind(floor);
                    banks[bank_id].reset();
                    let info = &compiled.cursors[c];
                    let base = info.slot_base as usize;
                    let Some(window) = regs.get_mut(base..base + info.width as usize) else {
                        return Some(Err(EngineError::IllegalState(format!(
                            "the registers of cursor {cursor_id} are out of range"
                        ))));
                    };
                    // A source may write only the fields the row has. The rest must not keep the
                    // last row's values, whose memory was just reset
                    window.fill(ValueRef::Missing);

                    let cursor = match self.vm.cursors.get_mut(c) {
                        Some(Some(c)) => c,
                        _ => {
                            return Some(Err(EngineError::IllegalState(format!(
                                "cursor {} not bound",
                                cursor_id
                            ))))
                        }
                    };

                    // Write next row into registers via RegisterWriter (row bank)
                    let (has_row, null_row) = {
                        let mut writer = RegisterWriter::new(window, &banks[bank_id]);
                        match cursor.next_row(&mut writer) {
                            Ok(has) => (has, writer.null_row),
                            Err(e) => return Some(Err(e)),
                        }
                    };

                    if !has_row {
                        self.vm.ip = *eof_target as usize;
                        continue;
                    }
                    if null_row {
                        null_fields(window);
                    }
                    let position = &mut self.vm.positions[c];
                    position.row += 1;
                    // Only a strict query asks if the row is there, for the checks after this. They read
                    // fields of this row and of the rows it is joined to. Those rows stay the same until
                    // the cursor opens again, so its first row checks them for all
                    if let Some(present) = info.row_present {
                        let all_fields = !window.iter().any(|v| matches!(v, ValueRef::Missing));
                        if all_fields && position.row > 0 {
                            self.vm.ip = position.after_checks;
                        } else {
                            regs[present as usize] = ValueRef::Bool(!null_row);
                            match program.check_row_fields(self.vm.ip, regs) {
                                Ok(next) => {
                                    self.vm.ip = next;
                                    position.after_checks = next;
                                }
                                Err(key) => return Some(Err(program.absent_field(key))),
                            }
                        }
                    }
                }

                Inst::RowField { .. } => match program.check_row_fields(self.vm.ip - 1, regs) {
                    Ok(next) => self.vm.ip = next,
                    Err(key) => return Some(Err(program.absent_field(key))),
                },

                Inst::Position { cursor_id, dst } => {
                    let position = self.vm.positions[*cursor_id as usize];
                    // A bag's elements, and a value read as a bag of one, have no position
                    regs[*dst as usize] = match position.ordered {
                        true => ValueRef::I64(position.row),
                        false => ValueRef::Missing,
                    };
                }

                Inst::AssertOrdered { cursor_id } => {
                    if !self.vm.positions[*cursor_id as usize].ordered {
                        return Some(Err(EngineError::StrictModeViolation(
                            "AT requires a list; the FROM source is a bag or a single value"
                                .to_string(),
                        )));
                    }
                }

                Inst::CloseCursor { cursor_id } => {
                    let c = *cursor_id as usize;
                    if !self.vm.source_open[c] {
                        continue;
                    }
                    let cursor = match self.vm.cursors.get_mut(c) {
                        Some(Some(c)) => c,
                        _ => {
                            return Some(Err(EngineError::IllegalState(format!(
                                "cursor {} not bound",
                                cursor_id
                            ))))
                        }
                    };
                    self.vm.source_open[c] = false;
                    if let Err(e) = cursor.close() {
                        return Some(Err(e));
                    }
                }

                Inst::Jump { target } => {
                    self.vm.ip = *target as usize;
                }

                Inst::JumpIfNotTrue { src, target } => {
                    let val = match variant::lower(regs[*src as usize], &banks[1]) {
                        Ok(val) => val,
                        Err(e) => return Some(Err(e)),
                    };
                    if !matches!(val, ValueRef::Bool(true)) {
                        self.vm.ip = *target as usize;
                        continue;
                    }
                    // What a filter lets through often reads more fields first
                    match program.check_row_fields(self.vm.ip, regs) {
                        Ok(next) => self.vm.ip = next,
                        Err(key) => return Some(Err(program.absent_field(key))),
                    }
                }

                // The two comparisons read Ion variants as the values they hold, in `Comparison::of`
                Inst::CompareDynamic {
                    dst,
                    a,
                    b,
                    op,
                    strict,
                } => {
                    let (a, b) = (regs[*a as usize], regs[*b as usize]);
                    regs[*dst as usize] = match op.of(a, b, *strict, &banks[1]) {
                        Ok(value) => value,
                        Err(e) => return Some(Err(e)),
                    };
                }

                Inst::FilterCompare {
                    a,
                    b,
                    all,
                    op,
                    strict,
                    first,
                    last,
                    target,
                } => {
                    let (a, b) = (regs[*a as usize], regs[*b as usize]);
                    let value = match op.of(a, b, *strict, &banks[1]) {
                        Ok(value) => value,
                        Err(e) => return Some(Err(e)),
                    };
                    let holds = match value {
                        ValueRef::Bool(true) => {
                            *first || matches!(regs[*all as usize], ValueRef::Bool(true))
                        }
                        ValueRef::Bool(false) => {
                            self.vm.ip = *target as usize;
                            continue;
                        }
                        _ => false,
                    };
                    if !*last {
                        regs[*all as usize] = ValueRef::Bool(holds);
                        continue;
                    }
                    if !holds {
                        self.vm.ip = *target as usize;
                        continue;
                    }
                    // As for `JumpIfNotTrue`. Only a strict query has such checks
                    if *strict {
                        match program.check_row_fields(self.vm.ip, regs) {
                            Ok(next) => self.vm.ip = next,
                            Err(key) => return Some(Err(program.absent_field(key))),
                        }
                    }
                }

                Inst::EmitRow if nested => {
                    return Some(Err(EngineError::IllegalState(
                        "a row inside a graph routine".to_string(),
                    )))
                }

                Inst::EmitRow => {
                    // Yield the current register state as a result row.
                    // IP is already advanced past EmitRow, so next call resumes correctly.
                    return Some(Ok(Exit::Row));
                }

                Inst::Halt => {
                    self.vm.halted = true;
                    return None;
                }

                Inst::GraphYield if nested => return Some(Ok(Exit::Yield)),

                // === Hash Join Instructions ===
                Inst::RowJoinKey { join, target } => {
                    let (join, target) = (*join, *target);
                    match self.vm.row_joins[join as usize].running {
                        Use::Rows => self.vm.ip = target as usize,
                        Use::Fill => self.vm.key_guard = Some(KeyGuard { join, target }),
                        Use::Build | Use::Mark => {}
                    }
                }
                Inst::RowJoinPass { join, target } => {
                    if let Some(exit) = self.row_join_pass(as_static(regs), *join, *target) {
                        return Some(exit);
                    }
                }

                // Not inline, as `sorter_insert` is not: they take registers from this loop
                Inst::JoinProbe { .. }
                | Inst::JumpIfJoining { .. }
                | Inst::RowJoinEnd { .. }
                | Inst::RowJoinFill { .. }
                | Inst::BatchNext { .. }
                | Inst::BatchYield { .. }
                    if self.pass_row(inst, as_static(regs)) => {}

                Inst::JoinProbe { .. }
                | Inst::JoinKey { .. }
                | Inst::JoinRow { .. }
                | Inst::RowJoinStart { .. }
                | Inst::RowJoinNext { .. }
                | Inst::RowJoinClean { .. }
                | Inst::BatchReset { .. }
                | Inst::BatchNext { .. }
                | Inst::BatchYield { .. }
                | Inst::BatchEnd { .. } => {
                    if let Some(exit) = self.join_inst(inst, as_static(regs)) {
                        return Some(exit);
                    }
                }

                Inst::GraphMatch { site, src, dst } => {
                    if let Err(e) = self.graph_match(as_static(regs), *site, *src, *dst) {
                        self.vm.halted = true;
                        return Some(Err(e));
                    }
                }

                Inst::GraphGroup { site, dst } => {
                    if let Err(e) = self.graph_group(as_static(regs), *site, *dst) {
                        self.vm.halted = true;
                        return Some(Err(e));
                    }
                }

                Inst::GraphCall { call, dst } => {
                    if let Err(e) = self.graph_call(as_static(regs), *call, *dst) {
                        self.vm.halted = true;
                        return Some(Err(e));
                    }
                }

                Inst::DecrOrJump {
                    counter_reg,
                    target,
                } => {
                    let counter = &mut regs[*counter_reg as usize];
                    match counter {
                        ValueRef::I64(n) if *n > 0 => {
                            *n -= 1;
                        }
                        _ => {
                            // Counter is 0 or not an integer — jump (limit reached)
                            self.vm.ip = *target as usize;
                        }
                    }
                }

                Inst::Coalesce { dst, src, skip } => {
                    // An Ion typed null is NULL; a present value is passed on as written
                    let value = match variant::lower(regs[*src as usize], &banks[1]) {
                        Ok(value) => value,
                        Err(e) => return Some(Err(e)),
                    };
                    if !matches!(value, ValueRef::Null | ValueRef::Missing) {
                        regs[*dst as usize] = regs[*src as usize];
                        self.vm.ip += *skip as usize;
                    }
                }

                Inst::Skip { skip } => self.vm.ip += *skip as usize,

                Inst::SkipIfNotTrue { src, skip } => {
                    let val = match variant::lower(regs[*src as usize], &banks[1]) {
                        Ok(val) => val,
                        Err(e) => return Some(Err(e)),
                    };
                    if !matches!(val, ValueRef::Bool(true)) {
                        self.vm.ip += *skip as usize;
                    }
                }

                Inst::ShortCircuit { dst, src, on, skip } => {
                    let decides = match regs[*src as usize] {
                        ValueRef::Bool(b) => b == *on,
                        value => match variant::lower(value, &banks[1]) {
                            Ok(value) => matches!(value, ValueRef::Bool(b) if b == *on),
                            Err(e) => return Some(Err(e)),
                        },
                    };
                    if decides {
                        regs[*dst as usize] = ValueRef::Bool(*on);
                        self.vm.ip += *skip as usize;
                    }
                }

                Inst::SkipRow {
                    counter_reg,
                    target,
                } => {
                    if let ValueRef::I64(n) = &mut regs[*counter_reg as usize] {
                        if *n > 0 {
                            *n -= 1;
                            self.vm.ip = *target as usize;
                        }
                    }
                }

                Inst::AssertCollection { src, coercion } => {
                    let value = match variant::lower(regs[*src as usize], &banks[1]) {
                        Ok(value) => value,
                        Err(e) => return Some(Err(e)),
                    };
                    // An SQL/JSON array is a collection here, since `FROM` and a set operation iterate it. Any
                    // other value of type JSON is TYPE_UNEXPECTED, PLK's code, not a strict mode violation.
                    if let ValueRef::Json(node) = value {
                        if !JsonView::from_trusted(node).is_array() {
                            return Some(Err(EngineError::Json(JsonError::type_unexpected(
                                "JSON",
                                &["BAG", "ARRAY"],
                            ))));
                        }
                    } else if !matches!(value, ValueRef::Bag(_) | ValueRef::List(_)) {
                        let message = match coercion {
                            Coercion::From => "FROM clause requires collection value",
                            Coercion::SetOp => {
                                "OUTER UNION, INTERSECT and EXCEPT require collection operands"
                            }
                        };
                        return Some(Err(EngineError::StrictModeViolation(message.to_string())));
                    }
                }

                Inst::MaterializeCursor {
                    src,
                    cursor_id,
                    coercion,
                    borrow,
                } => {
                    // An Ion list literal is scanned element by element
                    let collection = match variant::lower(regs[*src as usize], &banks[1]) {
                        Ok(collection) => collection,
                        Err(e) => return Some(Err(e)),
                    };
                    // An SQL/JSON array gives one row per element, with `AT` from 0, as in PLK. The VM copies the
                    // array once, and each row is a sub-slice of that copy.
                    if let ValueRef::Json(node) = collection {
                        if JsonView::from_trusted(node).is_array() {
                            self.vm.positions[*cursor_id as usize].ordered = true;
                            self.vm.cursors[*cursor_id as usize] = Some(DataSourceImpl::Inline(
                                InlineDataSource::json_array(node.into()),
                            ));
                            continue;
                        }
                    }
                    self.vm.positions[*cursor_id as usize].ordered =
                        matches!(collection, ValueRef::List(_));
                    if let (true, ValueRef::Bag(items) | ValueRef::List(items)) =
                        (*borrow, collection)
                    {
                        // SAFETY: a graph match's rows live in its own bank, which is reset
                        // only when the match runs again, after this cursor is done with them
                        let items = unsafe {
                            std::mem::transmute::<&[ValueRef<'_>], &'static [ValueRef<'static>]>(
                                items,
                            )
                        };
                        self.vm.cursors[*cursor_id as usize] =
                            Some(DataSourceImpl::Borrowed(BorrowedSource::new(items)));
                        continue;
                    }
                    let values = match (collection, coercion) {
                        (ValueRef::Bag(items) | ValueRef::List(items), _) => {
                            items.iter().map(|item| value_ref_to_owned(*item)).collect()
                        }
                        (ValueRef::Null | ValueRef::Missing, Coercion::SetOp) => vec![],
                        (other, _) => vec![value_ref_to_owned(other)],
                    };
                    self.vm.cursors[*cursor_id as usize] =
                        Some(DataSourceImpl::Inline(InlineDataSource::new(values)));
                }

                Inst::CreateTableFnCursor {
                    cursor_id,
                    func_name_idx,
                } => {
                    let func_name = &program.keys[*func_name_idx as usize];
                    let table_fn = match self.vm.table_functions.get(func_name) {
                        Some(f) => f.clone(),
                        None => {
                            return Some(Err(EngineError::IllegalState(format!(
                                "table function '{}' not registered",
                                func_name
                            ))))
                        }
                    };

                    let scan_id = self.vm.compiled.cursors[*cursor_id as usize].scan_id;
                    let tf_meta = &self.vm.compiled.table_fn_scans[&scan_id];

                    let reader = RegisterReader::new(regs);
                    let data_source =
                        match table_fn.create(&reader, &tf_meta.arg_slots, &tf_meta.layout) {
                            Ok(ds) => ds,
                            Err(e) => return Some(Err(e)),
                        };

                    self.vm.cursors[*cursor_id as usize] =
                        Some(DataSourceImpl::Catalog(data_source));
                }

                // === Sorter Instructions ===
                Inst::SorterInsert { .. } => {
                    if let Err(e) = self.sorter_insert(inst, regs, banks) {
                        return Some(Err(e));
                    }
                }

                Inst::SorterGroupAccums {
                    sorter_id,
                    accums,
                    target,
                } => {
                    let sorter = self.vm.sorters.get_mut(*sorter_id as usize);
                    let sorter = sorter.and_then(Option::as_mut);
                    match sorter.and_then(Sorter::group_accums) {
                        Some(Ok(kept)) => {
                            regs[*accums as usize..][..kept.len()].copy_from_slice(kept);
                            self.vm.ip = *target as usize;
                        }
                        Some(Err(e)) => return Some(Err(e)),
                        None => {}
                    }
                }

                Inst::SorterWeight { sorter_id, dst } => {
                    let sorter = self.vm.sorters.get(*sorter_id as usize);
                    let weight = sorter.and_then(Option::as_ref).map_or(1, |s| s.weight());
                    regs[*dst as usize] = ValueRef::I64(weight);
                }

                Inst::SorterReset { sorter_id, top } => {
                    match self.vm.sorters.get_mut(*sorter_id as usize) {
                        Some(Some(s)) => {
                            s.reset();
                            if let Some(top) = top {
                                s.keep_top(rows_read(top, regs));
                            }
                            banks[s.bank_id].reset();
                        }
                        _ => {
                            return Some(Err(EngineError::IllegalState(format!(
                                "sorter {} not bound",
                                sorter_id
                            ))))
                        }
                    }
                }

                Inst::SorterSort {
                    sorter_id,
                    eof_target,
                } => {
                    let sorter = match self.vm.sorters.get_mut(*sorter_id as usize) {
                        Some(Some(s)) => s,
                        _ => {
                            return Some(Err(EngineError::IllegalState(format!(
                                "sorter {} not bound",
                                sorter_id
                            ))))
                        }
                    };
                    match sorter.sort() {
                        Ok(true) => {}
                        Ok(false) => self.vm.ip = *eof_target as usize,
                        Err(e) => return Some(Err(e)),
                    }
                }

                Inst::SorterData { sorter_id, dst_reg } => {
                    let sorter = match self.vm.sorters.get(*sorter_id as usize) {
                        Some(Some(s)) => s,
                        _ => {
                            return Some(Err(EngineError::IllegalState(format!(
                                "sorter {} not bound",
                                sorter_id
                            ))))
                        }
                    };
                    let fields = match sorter.current() {
                        Some(f) => f,
                        None => {
                            return Some(Err(EngineError::IllegalState(
                                "sorter positioned past end".to_string(),
                            )))
                        }
                    };
                    let dst = *dst_reg as usize;
                    for (i, field) in fields.iter().enumerate() {
                        regs[dst + i] = *field;
                    }
                }

                Inst::SorterNext { sorter_id, target } => {
                    let sorter = match self.vm.sorters.get_mut(*sorter_id as usize) {
                        Some(Some(s)) => s,
                        _ => {
                            return Some(Err(EngineError::IllegalState(format!(
                                "sorter {} not bound",
                                sorter_id
                            ))))
                        }
                    };
                    if sorter.advance() {
                        self.vm.ip = *target as usize;
                    }
                }

                Inst::SorterCollect {
                    sorter_id,
                    dst,
                    fields,
                    list,
                } => {
                    let sorter = match self.vm.sorters.get(*sorter_id as usize) {
                        Some(Some(s)) => s,
                        _ => {
                            return Some(Err(EngineError::IllegalState(format!(
                                "sorter {} not bound",
                                sorter_id
                            ))))
                        }
                    };
                    let bank = &banks[sorter.bank_id];
                    let elements: Vec<ValueRef<'_>> = match fields {
                        None => sorter.records().map(|record| record[0]).collect(),
                        Some(fields) => sorter
                            .records()
                            .map(|record| {
                                use crate::value::{TupleField, TupleRef};
                                let fields: Vec<TupleField<'_>> = fields
                                    .iter()
                                    .zip(record)
                                    .filter(|(_, value)| !matches!(value, ValueRef::Missing))
                                    .map(|(&key, &value)| TupleField {
                                        name: {
                                            let name = &program.keys[key as usize];
                                            let bytes = bank.alloc_slice(name.as_bytes());
                                            unsafe { std::str::from_utf8_unchecked(bytes) }
                                        },
                                        value,
                                    })
                                    .collect();
                                let fields = bank.alloc_slice(&fields);
                                ValueRef::Tuple(bank.alloc_tuple_ref(TupleRef { fields }))
                            })
                            .collect(),
                    };
                    let elements = bank.alloc_slice(&elements);
                    let collection = match list {
                        true => ValueRef::List(elements),
                        false => ValueRef::Bag(elements),
                    };
                    // Safety: the sorter bank outlives the value until the sorter's next
                    // reset, the same contract as `SorterData`.
                    regs[*dst as usize] = unsafe {
                        std::mem::transmute::<ValueRef<'_>, ValueRef<'static>>(collection)
                    };
                }

                // === Hash Table Instructions ===
                Inst::HashReset { table } => match self.vm.hash_tables.get_mut(*table as usize) {
                    Some(t) => {
                        t.reset();
                        banks[t.bank_id].reset();
                    }
                    None => return Some(Err(unbound_table(*table))),
                },

                Inst::HashInsert { table, key, new } => {
                    let Some(t) = self.vm.hash_tables.get_mut(*table as usize) else {
                        return Some(Err(unbound_table(*table)));
                    };
                    let key = match lower_key(regs, key, &banks[1]) {
                        Ok(key) => key,
                        Err(e) => return Some(Err(e)),
                    };
                    let bank = &banks[t.bank_id];
                    let inserted = t.insert(&key, || copy_key(&key, bank));
                    regs[*new as usize] = ValueRef::Bool(inserted);
                }

                Inst::HashAdd { table, key } => {
                    let Some(t) = self.vm.hash_tables.get_mut(*table as usize) else {
                        return Some(Err(unbound_table(*table)));
                    };
                    let key = match lower_key(regs, key, &banks[1]) {
                        Ok(key) => key,
                        Err(e) => return Some(Err(e)),
                    };
                    let bank = &banks[t.bank_id];
                    t.add(&key, || copy_key(&key, bank));
                }

                Inst::HashTake { table, key, found } => {
                    let Some(t) = self.vm.hash_tables.get_mut(*table as usize) else {
                        return Some(Err(unbound_table(*table)));
                    };
                    let key = match lower_key(regs, key, &banks[1]) {
                        Ok(key) => key,
                        Err(e) => return Some(Err(e)),
                    };
                    regs[*found as usize] = ValueRef::Bool(t.take(&key));
                }

                Inst::ScratchEnter => {
                    let floor = banks[1].mark();
                    self.vm.scratch_floors.push(floor);
                }

                Inst::ScratchLeave => match self.vm.scratch_floors.pop() {
                    Some(floor) => banks[1].rewind(floor),
                    None => {
                        return Some(Err(EngineError::IllegalState(
                            "ScratchLeave without ScratchEnter".to_string(),
                        )))
                    }
                },

                // === Aggregation Instructions ===
                Inst::AggStep {
                    func,
                    accum_reg,
                    input_reg,
                    weight_reg,
                    sorter_id,
                } => {
                    let mut input = regs[*input_reg as usize];
                    if sorter_id.is_some() {
                        input = match variant::lower(input, &banks[1]) {
                            Ok(value) => value,
                            Err(e) => return Some(Err(e)),
                        };
                        // The next aggregate step of the same input, AVG's count, doesn't decode it again
                        regs[*input_reg as usize] = input;
                    }
                    let strict = self.vm.compiled.mode == EvaluationMode::Strict;
                    let weight = weight_reg.map(|reg| regs[reg as usize]);
                    let accum = &mut regs[*accum_reg as usize..];
                    let times = match weight {
                        Some(ValueRef::I64(times)) => times,
                        _ => 1,
                    };
                    let stepped = aggregate::step_times(*func, accum, input, times, strict);
                    match (stepped, sorter_id) {
                        (Ok(()), _) => {}
                        (Err(e), None) => return Some(Err(e)),
                        (Err(e), Some(sorter_id)) => {
                            match self.vm.sorters.get_mut(*sorter_id as usize) {
                                Some(Some(s)) => {
                                    s.agg_error.get_or_insert(e);
                                }
                                _ => {
                                    return Some(Err(EngineError::IllegalState(format!(
                                        "sorter {sorter_id} not bound"
                                    ))))
                                }
                            }
                        }
                    }
                }

                Inst::AggCheck { sorter_id } => {
                    match self.vm.sorters.get_mut(*sorter_id as usize) {
                        Some(Some(s)) => {
                            if let Some(e) = s.agg_error.take() {
                                return Some(Err(e));
                            }
                        }
                        _ => {
                            return Some(Err(EngineError::IllegalState(format!(
                                "sorter {sorter_id} not bound"
                            ))))
                        }
                    }
                }

                Inst::AggFinal {
                    func,
                    accum_reg,
                    dst_reg,
                } => {
                    let accum = &regs[*accum_reg as usize..];
                    regs[*dst_reg as usize] = match aggregate::finish(*func, accum) {
                        Ok(value) => value,
                        Err(e) => return Some(Err(e)),
                    };
                }

                Inst::AggReset { accum_start, count } => {
                    let start = *accum_start as usize;
                    let cnt = *count as usize;
                    for reg in &mut regs[start..start + cnt] {
                        *reg = ValueRef::Missing;
                    }
                }

                // === Subroutine Instructions ===
                Inst::Gosub { ret_reg, target } => {
                    regs[*ret_reg as usize] = ValueRef::I64(self.vm.ip as i64);
                    self.vm.ip = *target as usize;
                }

                Inst::Return { ret_reg } => match regs[*ret_reg as usize] {
                    ValueRef::I64(addr) => {
                        self.vm.ip = addr as usize;
                    }
                    _ => {
                        return Some(Err(EngineError::IllegalState(
                            "Return: ret_reg does not contain a valid address".to_string(),
                        )))
                    }
                },

                Inst::Copy { dst, src } => {
                    regs[*dst as usize] = regs[*src as usize];
                }

                Inst::LoadConst { dst, const_idx } => {
                    let Some(value) = program.constant(*const_idx) else {
                        return Some(Err(EngineError::IllegalState(
                            "invalid const index".to_string(),
                        )));
                    };
                    regs[*dst as usize] = value;
                }

                Inst::Json {
                    site,
                    input,
                    passing,
                    n,
                    dst,
                } => {
                    let s = *site as usize;
                    let (Some(op), Some(scratch)) =
                        (program.json_sites.get(s), self.vm.json_scratch.get_mut(s))
                    else {
                        return Some(Err(EngineError::IllegalState(format!(
                            "JSON operator site {site} not bound"
                        ))));
                    };
                    let today = match op.reads_today() {
                        true => {
                            let clock = &self.vm.json_clock;
                            match self.vm.json_today.get_or_insert_with(|| match clock {
                                Some(now) => crate::json::today(now),
                                None => {
                                    #[allow(
                                        clippy::disallowed_methods,
                                        reason = "only for an operator whose `reads_today` is true"
                                    )]
                                    let now = partiql_value::DateTime::from_system_now_utc();
                                    crate::json::today(&now)
                                }
                            }) {
                                Ok(today) => Ok(*today),
                                Err(e) => Err(e.clone()),
                            }
                        }
                        false => Ok(UNUSED_DATE),
                    };
                    let first = *passing as usize;
                    let Some(args) = regs.get(first..first + *n as usize) else {
                        return Some(Err(EngineError::IllegalState(format!(
                            "JSON operator site {site} reads registers past the frame"
                        ))));
                    };
                    let cx = self.vm.json_limits;
                    let result = today.and_then(|today| {
                        crate::json::run(
                            op,
                            scratch,
                            regs[*input as usize],
                            args,
                            &banks[1],
                            &OpCx::new(cx, today),
                        )
                    });
                    regs[*dst as usize] = match result {
                        Ok(value) => value,
                        Err(e)
                            if e.is_fatal() || self.vm.compiled.mode == EvaluationMode::Strict =>
                        {
                            return Some(Err(EngineError::Json(e)))
                        }
                        Err(_) => ValueRef::Missing,
                    };
                }

                Inst::SorterGroupBag {
                    sorter_id,
                    field,
                    dst,
                } => {
                    let sorter = match self.vm.sorters.get(*sorter_id as usize) {
                        Some(Some(s)) => s,
                        _ => {
                            return Some(Err(EngineError::IllegalState(format!(
                                "sorter {} not bound",
                                sorter_id
                            ))))
                        }
                    };
                    let values = sorter.group_field(*field as usize);
                    let bank = &banks[sorter.bank_id];
                    // Safety: the values and the bag live in the sorter bank until its next
                    // reset, the same contract as `SorterData`.
                    regs[*dst as usize] = unsafe {
                        std::mem::transmute::<ValueRef<'_>, ValueRef<'static>>(ValueRef::Bag(
                            bank.alloc_slice(&values),
                        ))
                    };
                }

                Inst::SorterNewGroup { sorter_id, dst } => {
                    let sorter = match self.vm.sorters.get(*sorter_id as usize) {
                        Some(Some(s)) => s,
                        _ => {
                            return Some(Err(EngineError::IllegalState(format!(
                                "sorter {} not bound",
                                sorter_id
                            ))))
                        }
                    };
                    regs[*dst as usize] = ValueRef::Bool(sorter.new_group());
                }

                // All scalar instructions delegate to eval_inst
                other => {
                    if let Err(e) =
                        program.eval_inst(other, &banks[1], regs, Some(&self.vm.builtins))
                    {
                        return Some(Err(e));
                    }
                }
            }
        }
    }
}

impl Drop for QueryIterator<'_> {
    fn drop(&mut self) {
        // Best-effort close all open cursors
        for (cursor, open) in self.vm.cursors.iter_mut().zip(&mut self.vm.source_open) {
            if let Some(ds) = cursor.as_mut().filter(|_| *open) {
                let _ = ds.close();
            }
            *open = false;
        }
        self.vm.free_memory();
        self.vm.halted = true;
    }
}

fn unbound_table(table: u16) -> EngineError {
    EngineError::IllegalState(format!("hash table {table} not bound"))
}

/// The `eqg` keys of the values in registers `regs`, made in `scratch`.
fn lower_key<'a>(
    registers: &[ValueRef<'a>],
    regs: &[u16],
    scratch: &'a Arena,
) -> Result<Vec<ValueRef<'a>>> {
    regs.iter()
        .map(|&reg| eqg_key(registers[reg as usize], scratch))
        .collect()
}

/// A hash table key copied into the table's `bank`.
fn copy_key(key: &[ValueRef<'_>], bank: &Arena) -> Vec<ValueRef<'static>> {
    key.iter().map(|&value| copy_static(value, bank)).collect()
}

/// `value` copied into `bank`, for what keeps it beside its bank.
pub(crate) fn copy_static(value: ValueRef<'_>, bank: &Arena) -> ValueRef<'static> {
    let copied = copy_value_ref_to_bank(value, bank);
    // Safety: the bank outlives the values its owner keeps, which are dropped when it is
    // reset; the same contract as the sorter's records.
    unsafe { std::mem::transmute::<ValueRef<'_>, ValueRef<'static>>(copied) }
}

/// How many rows are read out of a sorter at the most, from the registers of LIMIT and OFFSET.
// Keep this out of line, for the reason at `sorter_insert`.
#[inline(never)]
fn rows_read(top: &TopRows, regs: &[ValueRef<'_>]) -> usize {
    let count = |reg: u16| match regs[usize::from(reg)] {
        ValueRef::I64(n) => usize::try_from(n).unwrap_or(usize::MAX),
        _ => usize::MAX,
    };
    let rows = count(top.counter_reg).saturating_add(1);
    rows.saturating_add(top.skip_reg.map_or(0, count))
}

/// GROUP BY: make the `eqg` keys of the row in registers `row` in those from `key_reg`, and aggregate the row into its
/// group if that has a record. Gives whether it did.
#[inline]
fn aggregate_row<'a, C: Fn(ValueRef<'_>) -> ValueRef<'static>>(
    sorter: &mut Sorter,
    stepping: &Stepping<'_, C>,
    weight: i64,
    regs: &mut [ValueRef<'a>],
    row: Range<usize>,
    key_reg: u16,
    banks: &'a [Arena],
) -> Result<bool> {
    let (keys, scratch) = (sorter.group_key_fields(), &banks[1]);
    let inputs = row.start + keys..row.end;
    let key = usize::from(key_reg)..usize::from(key_reg) + keys;
    for (reg, key) in row.zip(key.clone()) {
        regs[key] = eqg_key(regs[reg], scratch)?;
    }
    for reg in &mut regs[inputs.clone()] {
        *reg = variant::lower(*reg, scratch)?;
    }
    Ok(sorter.aggregate(&regs[key], (&regs[inputs], weight), stepping))
}

/// Copy a ValueRef's data into the given arena bank, returning a new ValueRef
/// that borrows from that bank. For inline types (I64, F64, Bool, etc.) this is
/// a no-op copy. For heap types (Str, Bytes), it allocates into the bank.
pub(crate) fn copy_value_ref_to_bank<'a>(value: ValueRef<'_>, bank: &'a Arena) -> ValueRef<'a> {
    match value {
        ValueRef::Missing => ValueRef::Missing,
        ValueRef::Null => ValueRef::Null,
        ValueRef::Bool(b) => ValueRef::Bool(b),
        ValueRef::I64(n) => ValueRef::I64(n),
        ValueRef::F64(f) => ValueRef::F64(f),
        ValueRef::Decimal(d) => ValueRef::Decimal(d),
        ValueRef::Str(s) => {
            let bytes = bank.alloc_slice(s.as_bytes());
            let copied = unsafe { std::str::from_utf8_unchecked(bytes) };
            ValueRef::Str(copied)
        }
        ValueRef::Bytes(b) => {
            let copied = bank.alloc_slice(b);
            ValueRef::Bytes(copied)
        }
        // Tuple/List/Bag: deep copy into bank
        ValueRef::Tuple(t) => {
            use crate::value::{TupleField, TupleRef};
            let fields: Vec<TupleField<'a>> = t
                .fields
                .iter()
                .map(|f| TupleField {
                    name: {
                        let bytes = bank.alloc_slice(f.name.as_bytes());
                        unsafe { std::str::from_utf8_unchecked(bytes) }
                    },
                    value: copy_value_ref_to_bank(f.value, bank),
                })
                .collect();
            let fields_slice = bank.alloc_slice(&fields);
            let tuple_ref = bank.alloc_tuple_ref(TupleRef {
                fields: fields_slice,
            });
            ValueRef::Tuple(tuple_ref)
        }
        ValueRef::List(items) => {
            let refs: Vec<ValueRef<'a>> = items
                .iter()
                .map(|v| copy_value_ref_to_bank(*v, bank))
                .collect();
            let refs_slice = bank.alloc_slice(&refs);
            ValueRef::List(refs_slice)
        }
        ValueRef::Bag(items) => {
            let refs: Vec<ValueRef<'a>> = items
                .iter()
                .map(|v| copy_value_ref_to_bank(*v, bank))
                .collect();
            let refs_slice = bank.alloc_slice(&refs);
            ValueRef::Bag(refs_slice)
        }
        ValueRef::Date(d) => ValueRef::Date(d),
        ValueRef::Time(t) => ValueRef::Time(t),
        ValueRef::Timestamp(t) => ValueRef::Timestamp(t),
        ValueRef::Interval(i) => ValueRef::Interval(i),
        ValueRef::Variant(bytes, type_name) => {
            let copied_bytes = bank.alloc_slice(bytes);
            let name_bytes = bank.alloc_slice(type_name.as_bytes());
            let copied_name = unsafe { std::str::from_utf8_unchecked(name_bytes) };
            ValueRef::Variant(copied_bytes, copied_name)
        }
        // The bank keeps its own `Arc`, so the copy outlives the arena it came from
        ValueRef::Graph(g) => ValueRef::Graph(bank.alloc_graph(g.to_handle())),
        // A node's offsets are relative to it, so its byte range alone is a valid item
        ValueRef::Json(node) => ValueRef::Json(bank.alloc_slice(node)),
    }
}

/// Where a cursor is: its current row's position (from 0), which `AT` reads if the rows are
/// ordered.
#[derive(Clone, Copy)]
struct Position {
    ordered: bool,
    row: i64,
    /// The instruction after the [`Inst::RowField`] checks that follow the cursor's `NextRow`.
    after_checks: usize,
}
