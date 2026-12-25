//! Compilation-catalog assembly, plan compilation, execution-context setup,
//! and source draining for the write paths.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use partiql_ast::ast;
use partiql_common::catalog::CatalogId;
use partiql_common::quote::quoted_name;
use partiql_vm::value::{RowShape, Shape};
use partiql_vm::{CompilationContext, ExecutionCatalog, ExecutionContext, PlanCompiler};
use partiql_vm::{EngineError, EvaluationMode};

use crate::catalog::{HeedCompilationCatalog, HeedExecutionCatalog};
use crate::common;
use crate::interrupt;
use crate::row_codec::{serialize_bag_elements, GraphRead, GraphWrite};
use crate::session::debug::DebugFlags;
use crate::session::engine_error::engine_error;
use crate::session::outcome::DebugCapture;
use crate::session::property_graph::{self, AllRows};
use crate::session::suggest;
use crate::session::GraphSettings;
use crate::snapshot::Snapshot;
use crate::storage::StorageError;

/// Bundles `HeedCompilationCatalog` with the existing `TableFnCompilationCatalog`
/// under `PlanCompiler`'s single `"default"` catalog name. Also records the
/// first unresolved bare table name so `build_compiled` can fail fast with
/// "Table not found" instead of letting Permissive mode yield a MISSING row.
struct CombinedCatalog {
    table_fns: common::TableFnCompilationCatalog,
    heed: Option<HeedCompilationCatalog>,
    unresolved_table_name: Arc<Mutex<Option<String>>>,
}

impl partiql_vm::CompilationCatalog for CombinedCatalog {
    fn get_table(
        &self,
        path: &[partiql_value::BindingsName<'_>],
    ) -> Option<partiql_vm::source::DataSourceHandle> {
        if let Some(handle) = self.heed.as_ref().and_then(|h| h.get_table(path)) {
            return Some(handle);
        }
        // Only record bare single-element bindings — schema-qualified paths
        // never match anything here and aren't useful to surface as table names.
        // The compiler may probe a name multiple times; keep the first.
        if path.len() == 1 {
            if let Ok(mut guard) = self.unresolved_table_name.lock() {
                if guard.is_none() {
                    let name = match &path[0] {
                        partiql_value::BindingsName::CaseSensitive(s) => s.to_string(),
                        partiql_value::BindingsName::CaseInsensitive(s) => s.to_string(),
                        _ => return None,
                    };
                    *guard = Some(name);
                }
            }
        }
        None
    }

    fn get_table_function(&self, name: &str) -> Option<partiql_vm::source::TableFunctionHandle> {
        self.table_fns.get_table_function(name)
    }
}

/// CatalogId is reused by the matching ExecutionCatalog.
pub(super) fn build_compiled(
    logical: &partiql_logical::LogicalPlan<partiql_logical::BindingsOp>,
    statement: &ast::Statement,
    debug: &DebugFlags,
    snapshot: Option<Arc<Snapshot>>,
    capture: &mut DebugCapture,
) -> Result<(partiql_vm::CompiledPlan, CatalogId), Box<dyn std::error::Error>> {
    if debug.plan {
        capture.plan = Some(format!("[Plan] {:?}", logical));
    }

    let mut context = CompilationContext::new();

    let column_names = vec!["a".to_string(), "b".to_string()];
    let unresolved_table_name: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let combined = CombinedCatalog {
        table_fns: common::TableFnCompilationCatalog::new(column_names),
        heed: snapshot.clone().map(HeedCompilationCatalog::new),
        unresolved_table_name: Arc::clone(&unresolved_table_name),
    };
    let catalog: Arc<dyn partiql_vm::CompilationCatalog> = Arc::new(combined);
    let catalog_id = context.add_catalog("default", catalog);

    let mut compiler = PlanCompiler::new(&context, EvaluationMode::Permissive);
    let compiled = compiler.compile(logical);

    // Recover from a poisoned lock so a panic in one probe doesn't downgrade a
    // hard "Table not found" error into a Permissive-mode MISSING row.
    let first_unresolved = unresolved_table_name
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(name) = first_unresolved {
        let hint = suggest::table_or_graph(snapshot.as_deref(), &name);
        // Such a name fails to compile where it could be a graph or a variable too
        let unknown = format!("'{name}' is not a table, property graph or variable here{hint}");
        return Err(match &compiled {
            Ok(_) => format!("Error: Table '{name}' not found{hint}"),
            Err(e) if is_about(e, &name) => format!("Error: {unknown}"),
            Err(e) => format!("Error: {unknown}\n{}", suggest::compile_error(e, statement)),
        }
        .into());
    }
    let compiled = compiled.map_err(|e| suggest::compile_error(&e, statement))?;

    if debug.program {
        capture.program = Some(format!("[Program]\n{}", compiled));
    }

    Ok((compiled, catalog_id))
}

/// Whether `error` only says that the compiler does not know `name`.
fn is_about(error: &EngineError, name: &str) -> bool {
    match error {
        EngineError::UnsupportedExpr(e) => e
            .strip_prefix("unresolved variable ")
            .is_some_and(|unknown| unknown == name || unknown == quoted_name(name)),
        _ => false,
    }
}

/// The Heed catalog is `prepare()`-d from `compiled` before being boxed so
/// `ScanId → table-name` mappings are populated before the VM calls `create()`. Its scans
/// read stored graphs within the statement's budget, each graph charged once, through the
/// session's cache of decoded graphs. The property graphs it reads are built here, once each
/// whatever rows the statement reaches, within the same budget.
pub(super) fn build_exec_context(
    snapshot: Option<Arc<Snapshot>>,
    catalog_id: CatalogId,
    compiled: &partiql_vm::CompiledPlan,
    graphs: &GraphSettings,
) -> Result<ExecutionContext, Box<dyn std::error::Error>> {
    let mut exec_context = ExecutionContext::new().with_max_graph_bindings(graphs.max_match_work());
    exec_context.register_table_function("mem", Arc::new(common::MemTableFunction));
    exec_context
        .register_table_function("read", Arc::new(crate::ingest::IngestTableFunction::read()));
    exec_context.register_table_function(
        "stdin",
        Arc::new(crate::ingest::IngestTableFunction::stdin()),
    );
    exec_context
        .register_table_function("exec", Arc::new(crate::ingest::IngestTableFunction::exec()));
    exec_context
        .register_table_function("curl", Arc::new(crate::ingest::IngestTableFunction::curl()));

    if let Some(snapshot) = snapshot {
        let read = GraphRead::new(graphs.max_graph_bindings())
            .with_cache(Arc::clone(graphs.graph_cache()))
            .with_build_threads(graphs.build_threads());
        let read = Arc::new(read);
        let scans = compiled.scans_for_catalog(catalog_id);
        let entries = scans.iter().map(|(_, entry, _)| entry).collect();
        let property_graphs = property_graph::build(&snapshot, &entries, &read, AllRows::Read)?;
        let mut heed_exec =
            HeedExecutionCatalog::new(snapshot, read).with_property_graphs(property_graphs);
        heed_exec.prepare(&scans);
        exec_context.add_catalog(catalog_id, Box::new(heed_exec));
    }

    Ok(exec_context)
}

/// The compile time, execution start, and the schema version the rows' graphs and values of type
/// JSON need (0 for none).
pub(super) type Drained = (std::time::Duration, Instant, u32);

/// The encoded rows, and the rest of [`Drained`].
pub(super) type DrainedSource = (Vec<Vec<u8>>, std::time::Duration, Instant, u32);

/// What a write stores for a source that is one bag, such as `<< 1, 2 >>` or a table's name. The
/// rows of a SELECT are not affected.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BagSource {
    /// One row per element, as INSERT takes a bag of rows
    Rows,
    /// One row, the bag itself, as CREATE TABLE AS stores the query's one result
    Value,
}

/// Compile the source plan, run it, and buffer every result row into owned
/// bytes. The source is fully drained and `snapshot` closed here, before any
/// caller opens a write txn, because LMDB fails a write whose table handles a
/// read txn that ends meanwhile had too (MDB_BAD_DBI). Returns the buffered
/// rows, the compile time, and the exec start instant so the caller can finish
/// timing after its own write + commit.
pub(super) fn drain_source_rows(
    query: &partiql_logical::LogicalPlan<partiql_logical::BindingsOp>,
    statement: &ast::Statement,
    bag: BagSource,
    debug: &DebugFlags,
    graphs: &GraphSettings,
    snapshot: Arc<Snapshot>,
    capture: &mut DebugCapture,
) -> Result<DrainedSource, Box<dyn std::error::Error>> {
    let mut rows: Vec<Vec<u8>> = Vec::new();
    // Each retained row is a tight clone (cap == len), so no per-row 4 KiB is held
    let push = |encoded: &[u8]| {
        rows.push(encoded.to_vec());
        Ok(())
    };
    let (compile, start, schema) = drain_source(
        query, statement, bag, debug, graphs, snapshot, capture, push,
    )?;
    Ok((rows, compile, start, schema))
}

/// [`drain_source_rows`] that hands each encoded row to `push` and keeps none.
#[allow(clippy::too_many_arguments)]
pub(super) fn drain_source(
    query: &partiql_logical::LogicalPlan<partiql_logical::BindingsOp>,
    statement: &ast::Statement,
    bag: BagSource,
    debug: &DebugFlags,
    graphs: &GraphSettings,
    snapshot: Arc<Snapshot>,
    capture: &mut DebugCapture,
    mut push: impl FnMut(&[u8]) -> Result<(), Box<dyn std::error::Error>>,
) -> Result<Drained, Box<dyn std::error::Error>> {
    let compile_start = Instant::now();
    let (compiled, catalog_id) = build_compiled(
        query,
        statement,
        debug,
        Some(Arc::clone(&snapshot)),
        capture,
    )?;
    let compile_time = compile_start.elapsed();

    let exec_start = Instant::now();
    let exec_context = build_exec_context(Some(snapshot), catalog_id, &compiled, graphs)?;
    let mut vm = partiql_vm::PartiQLVM::new(compiled, &exec_context)
        .map_err(|e| format!("Execution setup error: {}", engine_error(&e)))?;

    // Snapshot RowShape before vm.execute() borrows the VM mutably.
    let row_shape = vm.shape().row_shape().clone();
    let bag_slot = match vm.shape() {
        Shape::Single(RowShape::Register(slot, _)) if bag == BagSource::Rows => Some(*slot),
        _ => None,
    };

    // Reused warm across rows (serialize_row clears on entry)
    let mut scratch: Vec<u8> = Vec::with_capacity(4096);
    let write = GraphWrite {
        limits: graphs.limits,
        budget: graphs.max_graph_bindings(),
    };
    crate::row_codec::take_schema();
    match vm.execute() {
        Ok(partiql_vm::ExecutionResult::Query(mut source)) => {
            while let Some(r) = source.next() {
                interrupt::check().map_err(|e| format!("Error: {}", engine_error(&e)))?;
                let row =
                    r.map_err(|e| format!("Error: {}", StorageError::Execution(engine_error(&e))))?;
                let codec_error = |e| format!("Error: {}", StorageError::Codec(format!("{e}")));
                if let Some(slot) = bag_slot {
                    let mut pushed = Ok(());
                    let push = |encoded: &[u8]| {
                        if pushed.is_ok() {
                            pushed = push(encoded);
                        }
                    };
                    let is_bag = serialize_bag_elements(&row, slot, &write, &mut scratch, push)
                        .map_err(codec_error)?;
                    pushed?;
                    if is_bag {
                        continue;
                    }
                }
                crate::row_codec::serialize_row(&row, &row_shape, &write, &mut scratch)
                    .map_err(codec_error)?;
                push(&scratch)?;
            }
        }
        Err(e) => return Err(format!("Execution setup error: {}", engine_error(&e)).into()),
    }
    let schema = crate::row_codec::take_schema();
    Ok((compile_time, exec_start, schema))
}
