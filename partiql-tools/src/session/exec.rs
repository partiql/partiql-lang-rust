//! Parse + lower + compile + execute one statement.
//!
//! Non-query statements are executed to completion and returned as a
//! `StatementOutcome`. Queries return `RunOutcome::Query` carrying a handle
//! the caller drives via `QueryHandle::drain(render_fn)`. Session never writes
//! to stdout/stderr.

use std::sync::Arc;
use std::time::{Duration, Instant};

use partiql_ast::ast;
use partiql_ast_passes::error::{AstTransformError, AstTransformationError};
use partiql_common::quote::quoted_name;
use partiql_logical::{BindingsOp, LogicalPlan, LogicalStatement, PropertyGraphDef};
use partiql_vm::value::{RegisterReader, Shape};
use partiql_vm::EngineError;

use crate::common;
use crate::interrupt;
use crate::session::debug::DebugFlags;
use crate::session::engine_error::engine_error;
use crate::session::naming::{canonical_table_key, normalize_query};
use crate::session::outcome::{DebugCapture, StatementOutcome, StatementTiming};
use crate::session::planner::{self, BagSource};
use crate::session::property_graph;
use crate::session::suggest;
use crate::session::syntax_error::syntax_errors;
use crate::session::GraphSettings;
use crate::storage::{self, HeedDB, StorageError, TableWriter};

/// Result of dispatching a statement. Queries hand back a `QueryHandle` so the
/// caller can drain rows on its own terms; non-query statements are already
/// complete.
pub enum RunOutcome {
    Query(QueryHandle),
    Statement(StatementOutcome),
}

/// A compiled query the caller must drive to completion via `drain`. Owns the
/// VM so rows stay valid for the drain call's lifetime; the exec-time clock
/// starts inside `drain` (NOT at handle construction) so caller-side stalls
/// between `run` and `drain` don't count as execution.
pub struct QueryHandle {
    vm: Box<partiql_vm::PartiQLVM>,
    shape: Shape,
    debug: DebugCapture,
    parse_time: Duration,
    lower_time: Duration,
    compile_time: Duration,
}

impl QueryHandle {
    pub fn shape(&self) -> &Shape {
        &self.shape
    }

    /// Take the debug capture out of the handle. Call this BEFORE `drain` if
    /// the caller wants `--debug` output on stderr to precede rows on stdout.
    pub fn take_debug(&mut self) -> DebugCapture {
        std::mem::take(&mut self.debug)
    }

    /// Drive the query to completion. The renderer receives the counted
    /// rows plus the shape; whatever it returns comes back paired with a
    /// finalized `QueryFooter`. Session owns the exec-time clock. After the
    /// renderer returns `Ok`, any rows it did NOT consume are drained here so
    /// `row_count` is authoritative — a lazy renderer cannot silently under-
    /// count. A row error surfaced during that post-drain becomes the return
    /// value's error.
    ///
    /// Consumes `self`: a handle cannot be executed twice.
    pub fn drain<F, R>(mut self, render: F) -> Result<(R, QueryFooter), Box<dyn std::error::Error>>
    where
        F: FnOnce(&mut CountingRows<'_>, &Shape) -> Result<R, Box<dyn std::error::Error>>,
    {
        let exec_start = Instant::now();
        let iter = match self.vm.execute() {
            Ok(partiql_vm::ExecutionResult::Query(it)) => it,
            Err(e) => return Err(format!("Execution setup error: {}", engine_error(&e)).into()),
        };
        let mut counter = CountingRows {
            inner: iter,
            count: 0,
        };
        let user_result = render(&mut counter, &self.shape)?;
        // Post-drain: if the renderer stopped early, finish consuming the
        // iterator so row_count is complete and any late row error surfaces.
        while let Some(row) = counter.next() {
            row.map_err(|e| format!("Execution error: {}", engine_error(&e)))?;
        }
        let row_count = counter.count;
        Ok((
            user_result,
            QueryFooter {
                row_count,
                timing: StatementTiming {
                    parse: self.parse_time,
                    lower: self.lower_time,
                    compile: self.compile_time,
                    exec: exec_start.elapsed(),
                },
            },
        ))
    }
}

/// Row-count + timing for a completed Query, ready to render.
pub struct QueryFooter {
    pub row_count: u64,
    pub timing: StatementTiming,
}

/// The rows of a query, counted: session owns the counter, renderer just pulls rows.
pub struct CountingRows<'vm> {
    inner: partiql_vm::QueryIterator<'vm>,
    count: u64,
}

impl CountingRows<'_> {
    /// The next row, which borrows the rows, so read or copy it before the next one.
    // Not `Iterator::next`: the row borrows `self`
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<partiql_vm::Result<RegisterReader<'_>>> {
        if let Err(stop) = interrupt::check() {
            return Some(Err(stop));
        }
        let item = self.inner.next()?;
        if item.is_ok() {
            self.count += 1;
        }
        Some(item)
    }
}

struct StatementCtx<'a> {
    /// The statement, as parsed.
    stmt: &'a ast::AstNode<ast::Statement>,
    debug: &'a DebugFlags,
    graphs: &'a GraphSettings,
    db: Option<&'a Arc<HeedDB>>,
    parse_time: Duration,
    lower_time: Duration,
    capture: &'a mut DebugCapture,
}

impl StatementCtx<'_> {
    fn timing(&self, compile: Duration, exec: Duration) -> StatementTiming {
        StatementTiming {
            parse: self.parse_time,
            lower: self.lower_time,
            compile,
            exec,
        }
    }
}

/// Parse + lower + dispatch. On error, the compile-time debug capture is
/// returned in the second position so the caller can flush it.
pub(super) fn run(
    db: Option<&Arc<HeedDB>>,
    debug: &DebugFlags,
    graphs: &GraphSettings,
    sql: &str,
) -> (Result<RunOutcome, Box<dyn std::error::Error>>, DebugCapture) {
    let sql = normalize_query(sql);
    if sql.is_empty() {
        return (Err("empty query".into()), DebugCapture::default());
    }

    let parse_start = Instant::now();
    let parsed = match common::parse(sql) {
        Ok(p) => p,
        Err(e) => {
            return (Err(syntax_errors(&e).into()), DebugCapture::default());
        }
    };
    let parse_time = parse_start.elapsed();

    let mut capture = DebugCapture::default();
    if debug.ast {
        capture.ast = Some(format!("[AST] {parsed:?}"));
    }

    let stmt = match parsed.statements.first() {
        Some(s) => s,
        None => return (Err("no statements after parse".into()), capture),
    };

    match dispatch(stmt, debug, graphs, db, parse_time, &mut capture) {
        Ok(out) => (Ok(out), DebugCapture::default()),
        Err(e) => (Err(e), capture),
    }
}

/// Lower + dispatch an already-parsed statement (from a `Script`). Parse
/// time is accounted at the script level, so it is zero here.
pub(super) fn run_parsed(
    db: Option<&Arc<HeedDB>>,
    debug: &DebugFlags,
    graphs: &GraphSettings,
    stmt: &ast::AstNode<ast::Statement>,
) -> (Result<RunOutcome, Box<dyn std::error::Error>>, DebugCapture) {
    let mut capture = DebugCapture::default();
    match dispatch(stmt, debug, graphs, db, Duration::ZERO, &mut capture) {
        Ok(out) => (Ok(out), DebugCapture::default()),
        Err(e) => (Err(e), capture),
    }
}

/// Bootstrap entry: no debug capture, no rendering, default graph settings. Query statements
/// drain their rows internally so their side effects run without needing a renderer.
pub(super) fn execute_statement_silent(
    stmt: &ast::AstNode<ast::Statement>,
    debug: &DebugFlags,
    db: Arc<HeedDB>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut capture = DebugCapture::default();
    let catalog = common::create_planner_catalog(Some(Arc::clone(&db)));
    let statement = common::lower_statement(&*catalog, stmt).map_err(|e| lower_error(&e))?;

    let graphs = GraphSettings::default();
    let mut ctx = StatementCtx {
        stmt,
        debug,
        graphs: &graphs,
        db: Some(&db),
        parse_time: Duration::ZERO,
        lower_time: Duration::ZERO,
        capture: &mut capture,
    };

    match statement {
        LogicalStatement::Query(plan) => {
            let handle = compile_query(plan, &mut ctx)?;
            handle.drain(|rows, _shape| {
                while let Some(row) = rows.next() {
                    row.map_err(|e| format!("Execution error: {:?}", e))?;
                }
                Ok(())
            })?;
            Ok(())
        }
        other => dispatch_write(other, &mut ctx).map(|_| ()),
    }
}

fn dispatch(
    stmt: &ast::AstNode<ast::Statement>,
    debug: &DebugFlags,
    graphs: &GraphSettings,
    db: Option<&Arc<HeedDB>>,
    parse_time: Duration,
    capture: &mut DebugCapture,
) -> Result<RunOutcome, Box<dyn std::error::Error>> {
    let catalog = common::create_planner_catalog(db.cloned());

    let lower_start = Instant::now();
    let statement = common::lower_statement(&*catalog, stmt).map_err(|e| lower_error(&e))?;
    let lower_time = lower_start.elapsed();

    let mut ctx = StatementCtx {
        stmt,
        debug,
        graphs,
        db,
        parse_time,
        lower_time,
        capture,
    };

    match statement {
        LogicalStatement::Query(plan) => {
            let handle = compile_query(plan, &mut ctx)?;
            Ok(RunOutcome::Query(handle))
        }
        other => dispatch_write(other, &mut ctx).map(RunOutcome::Statement),
    }
}

/// Non-query dispatch. Callers must have handled `Query` first.
fn dispatch_write(
    statement: LogicalStatement,
    ctx: &mut StatementCtx<'_>,
) -> Result<StatementOutcome, Box<dyn std::error::Error>> {
    match statement {
        LogicalStatement::Query(_) => Err("dispatch_write called with a Query statement".into()),
        LogicalStatement::CreateTableAs { table_name, query } => exec_ctas(table_name, query, ctx),
        LogicalStatement::InsertInto { table_name, query } => exec_insert(table_name, query, ctx),
        LogicalStatement::CreateTable { table_name } => exec_create_table(table_name, ctx),
        LogicalStatement::CreatePropertyGraph(def) => exec_create_property_graph(&def, ctx),
        LogicalStatement::DropPropertyGraph { name } => exec_drop_property_graph(name, ctx),
        other => Err(format!("unsupported statement: {other:?}").into()),
    }
}

/// Compile a query plan into a handle ready to execute. VM setup
/// (build_exec_context + PartiQLVM::new) is folded into `compile_time` so the
/// footer accounts for all pre-execution work.
fn compile_query(
    plan: LogicalPlan<BindingsOp>,
    ctx: &mut StatementCtx<'_>,
) -> Result<QueryHandle, Box<dyn std::error::Error>> {
    let compile_start = Instant::now();
    let (compiled, catalog_id) = planner::build_compiled(
        &plan,
        &ctx.stmt.node,
        ctx.debug,
        ctx.db.cloned(),
        ctx.capture,
    )?;
    let exec_context =
        planner::build_exec_context(ctx.db.cloned(), catalog_id, &compiled, ctx.graphs)?;
    let vm = partiql_vm::PartiQLVM::new(compiled, &exec_context)
        .map_err(|e| format!("Execution setup error: {}", engine_error(&e)))?;
    let compile_time = compile_start.elapsed();

    let shape = vm.shape().clone();

    Ok(QueryHandle {
        vm: Box::new(vm),
        shape,
        debug: std::mem::take(ctx.capture),
        parse_time: ctx.parse_time,
        lower_time: ctx.lower_time,
        compile_time,
    })
}

fn exec_ctas(
    table_name: partiql_value::BindingsName<'static>,
    query: LogicalPlan<BindingsOp>,
    ctx: &mut StatementCtx<'_>,
) -> Result<StatementOutcome, Box<dyn std::error::Error>> {
    let key = canonical_table_key(&table_name);

    // Resolve --db before compile + VM setup so a missing flag fails
    // cleanly before any expensive work.
    let db = ctx
        .db
        .ok_or("Error: The `--db <PATH>` option is required for CREATE TABLE AS.")?;

    // Encode the catalog value before draining so a deterministic encode error
    // fails fast, ahead of any query execution.
    let mut tables_value = Vec::new();
    crate::row_codec::serialize_name_row(&[&key], &mut tables_value)
        .map_err(|e| format!("Error: {}", e))?;

    let (rows, compile_time, exec_start, schema) = planner::drain_source_rows(
        &query,
        &ctx.stmt.node,
        BagSource::Value,
        ctx.debug,
        ctx.graphs,
        db,
        ctx.capture,
    )?;
    if schema > 0 {
        crate::session::bootstrap::require_schema(db, schema)?;
    }

    let n = {
        let mut writer = db
            .create_table(&key, &tables_value)
            .map_err(|e| format!("Error: {}", e))?;
        push_rows(&mut writer, &rows, interrupt::check)?;
        writer.commit().map_err(|e| format!("Error: {}", e))?
    };
    // The write is counted, so the table's decoded stored graphs are already unreachable; clearing
    // frees their memory now rather than at the next read
    ctx.graphs.graph_cache().clear_stored();
    let exec_time = exec_start.elapsed();

    Ok(StatementOutcome::CreateTableAs {
        table_name,
        canonical_key: key,
        rows: n,
        timing: ctx.timing(compile_time, exec_time),
        debug: std::mem::take(ctx.capture),
    })
}

fn lower_error(e: &AstTransformationError) -> String {
    let text = |e: &AstTransformError| match e {
        AstTransformError::NotYetImplemented(what) if what == "QuerySet::Values" => {
            suggest::VALUES.to_string()
        }
        AstTransformError::UnsupportedFunction(name) => format!("{e}{}", suggest::function(name)),
        _ => e.to_string(),
    };
    let errors: Vec<_> = e.errors.iter().map(text).collect();
    format!("Lower error: {}", errors.join("; "))
}

/// Writes `rows`, unless `check` fails before one of them. The caller then drops the writer, which
/// undoes the rows before it.
fn push_rows(
    writer: &mut TableWriter<'_>,
    rows: &[Vec<u8>],
    mut check: impl FnMut() -> Result<(), EngineError>,
) -> Result<(), Box<dyn std::error::Error>> {
    for encoded in rows {
        check().map_err(|e| engine_error(&e))?;
        writer
            .push_row(encoded)
            .map_err(|e| format!("Error: {e}"))?;
    }
    Ok(())
}

fn exec_insert(
    table_name: partiql_value::BindingsName<'static>,
    query: LogicalPlan<BindingsOp>,
    ctx: &mut StatementCtx<'_>,
) -> Result<StatementOutcome, Box<dyn std::error::Error>> {
    let key = canonical_table_key(&table_name);

    if storage::is_system_table(&key) {
        return Err(format!(
            "Error: cannot INSERT into system table {}",
            quoted_name(&key)
        )
        .into());
    }

    // Resolve --db before compile + VM setup so a missing flag fails
    // cleanly before any expensive work.
    let db = ctx
        .db
        .ok_or("Error: The `--db <PATH>` option is required for INSERT.")?;

    let (rows, compile_time, exec_start, schema) = planner::drain_source_rows(
        &query,
        &ctx.stmt.node,
        BagSource::Rows,
        ctx.debug,
        ctx.graphs,
        db,
        ctx.capture,
    )?;
    if schema > 0 {
        crate::session::bootstrap::require_schema(db, schema)?;
    }

    // Row count is tallied here, not from commit(): open_table_for_append seeds
    // row_id at the high-water mark, so commit() returns the absolute counter
    // (existing + inserted), not this statement's insert count.
    let inserted = rows.len() as u64;
    {
        let mut writer = db.open_table_for_append(&key).map_err(|e| {
            let hint = match &e {
                StorageError::TableMissing(name) => suggest::table(db, name),
                _ => String::new(),
            };
            format!("Error: {e}{hint}")
        })?;
        push_rows(&mut writer, &rows, interrupt::check)?;
        writer.commit().map_err(|e| format!("Error: {}", e))?;
    }
    // The write is counted, so the table's decoded stored graphs are already unreachable; clearing
    // frees their memory now rather than at the next read
    ctx.graphs.graph_cache().clear_stored();
    let exec_time = exec_start.elapsed();

    Ok(StatementOutcome::InsertInto {
        table_name,
        rows: inserted,
        timing: ctx.timing(compile_time, exec_time),
        debug: std::mem::take(ctx.capture),
    })
}

fn exec_create_table(
    table_name: partiql_value::BindingsName<'static>,
    ctx: &mut StatementCtx<'_>,
) -> Result<StatementOutcome, Box<dyn std::error::Error>> {
    let key = canonical_table_key(&table_name);
    let db = ctx
        .db
        .ok_or("Error: The `--db <PATH>` option is required for CREATE TABLE.")?;

    // Bare `?` (not `.map_err(format!)`) so the typed StorageError /
    // SerializeError boxes intact — the startup bootstrap downcasts to
    // StorageError::TableExists to reconcile a crash-recovery re-run.
    let mut tables_value = Vec::new();
    crate::row_codec::serialize_name_row(&[&key], &mut tables_value)?;
    let exec_start = Instant::now();
    db.create_table(&key, &tables_value)?.commit()?;
    let exec_time = exec_start.elapsed();

    Ok(StatementOutcome::CreateTable {
        table_name,
        canonical_key: key,
        timing: ctx.timing(Duration::ZERO, exec_time),
        debug: std::mem::take(ctx.capture),
    })
}

fn exec_create_property_graph(
    def: &PropertyGraphDef,
    ctx: &mut StatementCtx<'_>,
) -> Result<StatementOutcome, Box<dyn std::error::Error>> {
    let ast::Statement::Ddl(ast::DdlOp::CreatePropertyGraph(create)) = &ctx.stmt.node else {
        return Err("a property graph from another statement".into());
    };
    let db = ctx
        .db
        .ok_or("Error: The `--db <PATH>` option is required for CREATE PROPERTY GRAPH.")?;
    let exec_start = Instant::now();
    property_graph::create(db, create, def).map_err(|e| format!("Error: {e}"))?;
    let exec_time = exec_start.elapsed();

    Ok(StatementOutcome::CreatePropertyGraph {
        canonical_key: canonical_table_key(&def.name),
        name: def.name.clone(),
        timing: ctx.timing(Duration::ZERO, exec_time),
        debug: std::mem::take(ctx.capture),
    })
}

fn exec_drop_property_graph(
    name: partiql_value::BindingsName<'static>,
    ctx: &mut StatementCtx<'_>,
) -> Result<StatementOutcome, Box<dyn std::error::Error>> {
    let key = canonical_table_key(&name);
    let db = ctx
        .db
        .ok_or("Error: The `--db <PATH>` option is required for DROP PROPERTY GRAPH.")?;
    let exec_start = Instant::now();
    db.drop_property_graph(&key)
        .map_err(|e| format!("Error: {e}"))?;
    ctx.graphs.graph_cache().drop_built(db.id(), &key);
    let exec_time = exec_start.elapsed();

    Ok(StatementOutcome::DropPropertyGraph {
        name,
        canonical_key: key,
        timing: ctx.timing(Duration::ZERO, exec_time),
        debug: std::mem::take(ctx.capture),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ctrl-C while a statement writes undoes the rows it wrote, and the next write can start.
    #[test]
    fn a_stop_between_two_rows_undoes_the_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.pqlite");
        let db = crate::session::bootstrap::open_and_bootstrap(&path, 1 << 30).unwrap();
        db.inject_table_for_tests("t");
        let rows = vec![vec![0; 8]; 3];
        for stop_before in [0, 2] {
            let mut writer = db.open_table_for_append("t").unwrap();
            let mut left = stop_before;
            let stopped = push_rows(&mut writer, &rows, || {
                if left == 0 {
                    return Err(EngineError::ReaderError("interrupted".to_string()));
                }
                left -= 1;
                Ok(())
            });
            assert_eq!(stopped.unwrap_err().to_string(), "interrupted");
            drop(writer);
            let txn = db.read_txn().unwrap();
            let rows = db.open_table(&txn, "t").unwrap().len(&txn).unwrap();
            assert_eq!(rows, 0, "after {stop_before} rows");
        }
    }
}
