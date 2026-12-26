//! Library-callable PartiQL session for pqlite.
//!
//! `session.run` returns a `RunOutcome` — either a `QueryHandle` for a live
//! query, or a completed non-query `StatementOutcome`. Session does not write
//! to stdout/stderr; callers render via the `render` module.

mod bootstrap;
mod debug;
mod describe;
mod engine_error;
mod exec;
mod export;
mod graph_edits;
mod graph_errors;
mod graph_queries;
pub(crate) mod graph_rows;
mod ion_output;
mod json_text;
mod matches;
mod naming;
mod outcome;
mod planner;
mod property_graph;
mod render;
mod script;
mod suggest;
mod syntax_error;
pub(crate) mod value;

use std::marker::PhantomData;
use std::path::Path;
use std::sync::Arc;
use std::thread;

use partiql_ast::ast::{AstNode, Statement};
use partiql_graph::DEFAULT_MAX_GRAPH_BINDINGS;

pub use crate::session::debug::DebugFlags;
pub use crate::session::exec::{QueryFooter, QueryHandle, RunOutcome};
pub use crate::session::export::{render_query_csv, render_query_json};
pub use crate::session::matches::{Matches, NoMatches, QueryAgain};
pub use crate::session::naming::normalize_query;
pub use crate::session::outcome::{DebugCapture, OutputFormat, StatementOutcome, StatementTiming};
pub use crate::session::property_graph::{GraphNow, HeldGraph};
pub use crate::session::render::{
    flush_debug, render_outcome_ion, render_outcome_text, render_query_ion, render_query_text,
    render_statement_timing, render_total_timing,
};
pub use crate::session::script::{parse_script, script_entries, Script};
pub use crate::session::suggest::closest;

/// The unit of work `PqliteSession::run` dispatches on. Rendering choices
/// (output format, timing footer, etc.) are the caller's — session only cares
/// about the SQL.
#[derive(Debug)]
pub enum Commands {
    Exec {
        /// The mandatory PartiQL query string to run.
        query: String,
    },
}

use crate::graph_cache::{GraphCache, DEFAULT_GRAPH_CACHE_BYTES};
use crate::row_codec::{GraphLimits, DEFAULT_MAX_QUERY_BUDGET, DEFAULT_STORED_GRAPH_BINDINGS};
use crate::session::property_graph::Names;
use crate::storage::{HeedDB, DEFAULT_MAX_DB_BYTES};

/// The stack of a thread that runs queries, as large as a main thread's. The default of a spawned
/// thread is too small for a deeply nested query.
pub(crate) const QUERY_STACK: usize = 8 << 20;

/// The default of `--max-match-work`: the engine's own.
pub const DEFAULT_MAX_MATCH_WORK: usize = DEFAULT_MAX_GRAPH_BINDINGS;

/// A session's stored-graph settings: the caps a graph must fit when it is stored, the graph
/// work budget, and the cache of graphs that the session's statements share.
///
/// The budget follows the rule for graph stores: pqlite declares a default budget and a hard
/// cap, and a statement's budget may be lowered, or raised up to the cap.
#[derive(Debug, Clone)]
pub struct GraphSettings {
    /// The caps a graph must fit when it is stored.
    pub limits: GraphLimits,
    /// The graph work budget (`--max-graph-bindings`), at most `max_query_budget`. Decoding a
    /// stored graph charges one unit per node, edge and payload value, and must fit it.
    max_graph_bindings: usize,
    /// The most work the graph matches of one statement may do together (`--max-match-work`).
    max_match_work: usize,
    /// The most the budget may be raised to (`--max-query-budget`).
    max_query_budget: usize,
    /// Decoded stored graphs and built property graphs, kept between statements
    /// (`--graph-cache-bytes`).
    cache: Arc<GraphCache>,
    /// The most threads that build one property graph (`--graph-build-threads`). It is 1 unless
    /// the caller asks for more, so a library starts no threads that its user did not ask for.
    build_threads: usize,
}

/// The most threads that may build one property graph.
pub const MAX_GRAPH_BUILD_THREADS: usize = 64;

/// The most threads that [`default_build_threads`] gives.
const MOST_DEFAULT_BUILD_THREADS: usize = 8;

/// The default of `--graph-build-threads` in the pqlite command: one thread for each core, and at
/// most 8.
pub fn default_build_threads() -> usize {
    thread::available_parallelism().map_or(1, |cores| cores.get().min(MOST_DEFAULT_BUILD_THREADS))
}

impl GraphSettings {
    /// Settings with `limits`, a budget of `max_graph_bindings` and a cap of
    /// `max_query_budget`, or an error if the budget is above the cap.
    pub fn new(
        limits: GraphLimits,
        max_graph_bindings: usize,
        max_query_budget: usize,
    ) -> Result<Self, String> {
        let mut settings = GraphSettings {
            limits,
            max_graph_bindings: 0,
            max_query_budget,
            max_match_work: DEFAULT_MAX_MATCH_WORK,
            cache: Arc::new(GraphCache::new(DEFAULT_GRAPH_CACHE_BYTES)),
            build_threads: 1,
        };
        settings.set_max_graph_bindings(max_graph_bindings)?;
        Ok(settings)
    }

    /// The graph work budget.
    pub fn max_graph_bindings(&self) -> usize {
        self.max_graph_bindings
    }

    /// The most work the graph matches of one statement may do together.
    pub fn max_match_work(&self) -> usize {
        self.max_match_work
    }

    /// The most the budget may be raised to.
    pub fn max_query_budget(&self) -> usize {
        self.max_query_budget
    }

    /// The settings with a cache of graphs that keeps at most `bytes` (0 keeps none).
    pub fn with_graph_cache_bytes(mut self, bytes: usize) -> Self {
        self.cache = Arc::new(GraphCache::new(bytes));
        self
    }

    /// The settings with at most `threads` threads for the build of one property graph, up to
    /// [`MAX_GRAPH_BUILD_THREADS`]. 1 builds on the caller's thread, and starts no other.
    pub fn with_build_threads(mut self, threads: usize) -> Self {
        self.build_threads = threads.clamp(1, MAX_GRAPH_BUILD_THREADS);
        self
    }

    /// The most threads that build one property graph.
    pub fn build_threads(&self) -> usize {
        self.build_threads
    }

    /// The cache of decoded stored graphs and built property graphs.
    pub fn graph_cache(&self) -> &Arc<GraphCache> {
        &self.cache
    }

    /// Lowers the budget, or raises it up to the cap. A budget above the cap is refused and
    /// leaves the settings as they were.
    pub fn set_max_graph_bindings(&mut self, budget: usize) -> Result<(), String> {
        if budget > self.max_query_budget {
            return Err(format!(
                "a graph work budget of {budget} units is above the cap of {} \
                 (--max-query-budget)",
                self.max_query_budget
            ));
        }
        self.max_graph_bindings = budget;
        Ok(())
    }

    /// The most the graph match limit may be raised to: the budget's cap, but at least the
    /// default, so that a session with a low cap still matches graphs.
    pub fn match_work_cap(&self) -> usize {
        self.max_query_budget.max(DEFAULT_MAX_MATCH_WORK)
    }

    /// Sets the graph match limit. One above [`GraphSettings::match_work_cap`] is refused and
    /// leaves the settings as they were.
    pub fn set_max_match_work(&mut self, limit: usize) -> Result<(), String> {
        let cap = self.match_work_cap();
        if limit > cap {
            return Err(format!(
                "a graph match limit of {limit} units is above the cap of {cap} \
                 (--max-query-budget, but at least {DEFAULT_MAX_MATCH_WORK})"
            ));
        }
        self.max_match_work = limit;
        Ok(())
    }
}

impl Default for GraphSettings {
    fn default() -> Self {
        GraphSettings {
            limits: GraphLimits::default(),
            max_graph_bindings: DEFAULT_STORED_GRAPH_BINDINGS,
            max_query_budget: DEFAULT_MAX_QUERY_BUDGET,
            max_match_work: DEFAULT_MAX_MATCH_WORK,
            cache: Arc::new(GraphCache::new(DEFAULT_GRAPH_CACHE_BYTES)),
            build_threads: 1,
        }
    }
}

/// A stateful pqlite session: an optionally-open database plus debug and graph settings.
///
/// A database file is used from one thread: a session and its queries stay on the thread that opened
/// it, and while it is open no other thread of the process can open the same file. To use a database
/// from several threads, keep it on one and send that one the work. Another process can use it too.
pub struct PqliteSession {
    /// Neither `Send` nor `Sync`: see [`HeedDB`].
    _one_thread: PhantomData<*const ()>,
    db: Option<Arc<HeedDB>>,
    debug: DebugFlags,
    graphs: GraphSettings,
}

/// The graphs kept from the database go with the last session that has it open.
impl Drop for PqliteSession {
    fn drop(&mut self) {
        if let Some(db) = &self.db {
            if Arc::strong_count(db) == 1 {
                self.graphs.graph_cache().drop_db(db.id());
            }
        }
    }
}

impl PqliteSession {
    /// Open the database at `db_path`, bootstrapping it to the current schema.
    pub fn open(db_path: &Path, debug: DebugFlags) -> Result<Self, Box<dyn std::error::Error>> {
        Self::open_sized(db_path, DEFAULT_MAX_DB_BYTES, debug)
    }

    /// Like [`PqliteSession::open`], with `max_db_bytes` as the most the file may grow to.
    pub fn open_sized(
        db_path: &Path,
        max_db_bytes: usize,
        debug: DebugFlags,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let db = bootstrap::open_and_bootstrap(db_path, max_db_bytes)?;
        Ok(PqliteSession {
            _one_thread: PhantomData,
            db: Some(db),
            debug,
            graphs: GraphSettings::default(),
        })
    }

    /// A session with no database (lazy-open): only db-free queries succeed.
    pub fn open_without_db(debug: DebugFlags) -> Self {
        PqliteSession {
            _one_thread: PhantomData,
            db: None,
            debug,
            graphs: GraphSettings::default(),
        }
    }

    /// The session with stored-graph settings `graphs` in place of the defaults.
    pub fn with_graph_settings(mut self, graphs: GraphSettings) -> Self {
        self.graphs = graphs;
        self
    }

    /// Parse + lower + compile the statement and return a `RunOutcome`. For a
    /// query, the caller drives the returned `QueryHandle`; for a write
    /// statement, the outcome is already final.
    ///
    /// On error, the compile-time debug capture is returned alongside so the
    /// caller can flush it (see `DebugCapture` doc).
    pub fn run(
        &self,
        command: &Commands,
    ) -> (Result<RunOutcome, Box<dyn std::error::Error>>, DebugCapture) {
        match command {
            Commands::Exec { query } => {
                exec::run(self.db.as_ref(), &self.debug, &self.graphs, query)
            }
        }
    }

    /// Lower + compile + run one statement of a `Script` (see `parse_script`). Like `run`,
    /// but the statement is already parsed, so its timing has a zero `parse`
    /// (the script's `parse_time` covers it).
    pub fn run_statement(
        &self,
        stmt: &AstNode<Statement>,
    ) -> (Result<RunOutcome, Box<dyn std::error::Error>>, DebugCapture) {
        exec::run_parsed(self.db.as_ref(), &self.debug, &self.graphs, stmt)
    }

    /// The names of the database's property graphs, in order. Empty for a session with none.
    pub fn property_graph_names(&self) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let Some(db) = &self.db else {
            return Ok(Vec::new());
        };
        let rtxn = db.read_txn()?;
        Ok(db.list_property_graph_names(&rtxn)?)
    }

    /// The property graph `name`, built here only if its tables have at most `max_rows` rows
    /// together and neither the session nor the caller, as `held`, has it.
    pub fn property_graph(
        &self,
        name: &str,
        max_rows: u64,
        held: Option<&HeldGraph>,
    ) -> Result<GraphNow, Box<dyn std::error::Error>> {
        match &self.db {
            Some(db) => property_graph::now(db, name, &self.graphs, max_rows, held),
            None => Ok(GraphNow::Gone),
        }
    }

    /// A second run of `stmt`, for the elements of the property graph `graph` that it matched.
    pub fn query_again(
        &self,
        stmt: &AstNode<Statement>,
        graph: &str,
    ) -> Result<QueryAgain, NoMatches> {
        let names = self.db.as_ref().and_then(|db| {
            let rtxn = db.read_txn().ok()?;
            Names::read(db, &rtxn).ok()
        });
        let names = names.ok_or(NoMatches::Failed)?;
        QueryAgain::new(stmt, graph, names, self.graphs.max_match_work())
    }

    pub fn debug_flags(&self) -> &DebugFlags {
        &self.debug
    }

    /// The session's stored-graph settings.
    pub fn graph_settings(&self) -> &GraphSettings {
        &self.graphs
    }

    /// Lowers the graph work budget for the statements that follow, or raises it up to the cap.
    pub fn set_max_graph_bindings(&mut self, budget: usize) -> Result<(), String> {
        self.graphs.set_max_graph_bindings(budget)
    }

    /// Sets the graph match limit for the statements that follow, up to the cap.
    pub fn set_max_match_work(&mut self, limit: usize) -> Result<(), String> {
        self.graphs.set_max_match_work(limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Nothing that a user gets and that holds a transaction can go to another thread. If one of these types could, the
    /// compiler would find two `HERE`s for it.
    #[test]
    fn what_holds_a_transaction_stays_on_its_thread() {
        trait OneThread<A> {
            const HERE: () = ();
        }
        impl<T> OneThread<()> for T {}
        impl<T: Send> OneThread<u8> for T {}
        let () = <PqliteSession as OneThread<_>>::HERE;
        let () = <QueryHandle as OneThread<_>>::HERE;
        let () = <RunOutcome as OneThread<_>>::HERE;
        let () = <crate::storage::TableWriter<'_> as OneThread<_>>::HERE;
    }

    /// A budget may be lowered, or raised up to the cap, and one above the cap is refused.
    #[test]
    fn graph_budget_is_capped() {
        let defaults = GraphSettings::default();
        assert_eq!(defaults.max_graph_bindings(), 134_217_728);
        assert_eq!(defaults.max_query_budget(), 4 * 134_217_728);
        let mut s = defaults;
        s.set_max_graph_bindings(10).expect("lower");
        assert_eq!(s.max_graph_bindings(), 10);
        s.set_max_graph_bindings(s.max_query_budget())
            .expect("raise to the cap");
        assert_eq!(s.max_graph_bindings(), 4 * 134_217_728);
        let err = s
            .set_max_graph_bindings(s.max_query_budget() + 1)
            .expect_err("above the cap");
        assert_eq!(
            err,
            "a graph work budget of 536870913 units is above the cap of 536870912 \
             (--max-query-budget)"
        );
        assert_eq!(s.max_graph_bindings(), 4 * 134_217_728, "unchanged");
        assert!(GraphSettings::new(GraphLimits::default(), 11, 10).is_err());
        assert!(GraphSettings::new(GraphLimits::default(), 10, 10).is_ok());
    }

    /// Runs `query` in `session` and reads every row.
    fn run_all(session: &PqliteSession, query: &str) {
        let cmd = Commands::Exec {
            query: query.to_string(),
        };
        match session.run(&cmd).0.expect(query) {
            RunOutcome::Query(handle) => {
                handle
                    .drain(|rows, _shape| {
                        while let Some(row) = rows.next() {
                            row.map_err(|e| format!("{e:?}"))?;
                        }
                        Ok(())
                    })
                    .expect(query);
            }
            RunOutcome::Statement(_) => {}
        }
    }

    /// Decoded stored graphs are kept between statements, and a commit drops them.
    #[test]
    fn stored_graphs_are_cached_between_statements() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("g.ion");
        std::fs::write(
            &input,
            "{g: $graph::{nodes: [{id: a, payload: {w: 1}}, {id: b}], \
             edges: [{id: e, ends: (a -> b)}]}}",
        )
        .unwrap();
        let session =
            PqliteSession::open(&dir.path().join("t.pqlite"), DebugFlags::default()).unwrap();
        let cache = Arc::clone(session.graph_settings().graph_cache());
        run_all(&session, "CREATE TABLE t");
        let insert = format!(
            "INSERT INTO t SELECT x.g FROM read('{}') x",
            input.display()
        );
        run_all(&session, &insert);
        assert!(cache.is_empty());

        run_all(&session, "SELECT t.g FROM t");
        assert_eq!((cache.len(), cache.hits_and_misses()), (1, (0, 1)));
        run_all(&session, "SELECT t.g FROM t");
        assert_eq!(cache.hits_and_misses(), (1, 1), "the next statement hits");
        // A join's inner side reads the row again for each outer row, and hits
        run_all(&session, &insert);
        assert!(cache.is_empty(), "the commit dropped it");
        run_all(&session, "SELECT a.g FROM t a, t b");
        assert_eq!(cache.len(), 2);
        assert_eq!(
            cache.hits_and_misses(),
            (1 + 4, 1 + 2),
            "2 decodes, then hits"
        );

        // A cache of 0 bytes keeps nothing
        let session = PqliteSession::open(&dir.path().join("u.pqlite"), DebugFlags::default())
            .unwrap()
            .with_graph_settings(GraphSettings::default().with_graph_cache_bytes(0));
        run_all(&session, "CREATE TABLE t");
        run_all(&session, &insert);
        run_all(&session, "SELECT t.g FROM t");
        assert!(session.graph_settings().graph_cache().is_empty());
    }

    /// End-to-end: a lower error must still flush its captured AST.
    #[test]
    fn ast_capture_flushed_on_lower_error() {
        let session = PqliteSession::open_without_db(DebugFlags {
            ast: true,
            plan: false,
            program: false,
        });
        let cmd = Commands::Exec {
            query: "SELECT * FROM does_not_exist_table".to_string(),
        };
        let (result, on_error_capture) = session.run(&cmd);
        assert!(result.is_err(), "lower/exec must fail");
        let mut stderr = Vec::new();
        flush_debug(&on_error_capture, &mut stderr).unwrap();
        let text = String::from_utf8_lossy(&stderr);
        assert!(
            text.contains("[AST]"),
            "captured AST must be present on error; stderr was: {text}"
        );
    }

    /// Streaming Ion query: envelope on stdout, debug on stderr (before rows),
    /// and many writes rather than one (streaming, not buffered).
    #[test]
    fn streaming_ion_query_end_to_end() {
        struct CountingWriter {
            calls: usize,
            buf: Vec<u8>,
        }
        impl std::io::Write for CountingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.calls += 1;
                self.buf.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let session = PqliteSession::open_without_db(DebugFlags {
            ast: true,
            plan: false,
            program: false,
        });
        let elems: Vec<String> = (0..50).map(|i| format!("{{'n':{}}}", i)).collect();
        let sql = format!("SELECT VALUE t.n FROM << {} >> t", elems.join(", "));
        let cmd = Commands::Exec { query: sql };

        let (result, _err_capture) = session.run(&cmd);
        let outcome = result.expect("run must succeed");
        match outcome {
            RunOutcome::Query(mut handle) => {
                let mut stderr = Vec::new();
                flush_debug(&handle.take_debug(), &mut stderr).unwrap();
                let mut out = CountingWriter {
                    calls: 0,
                    buf: Vec::new(),
                };
                let ((), footer) = handle
                    .drain(|rows, shape| render_query_ion(rows, shape, &mut out))
                    .expect("render must succeed");
                assert_eq!(footer.row_count, 50, "row count should equal source rows");
                let body = String::from_utf8_lossy(&out.buf);
                assert!(
                    body.contains("$partiql_bag") || body.contains("$bag"),
                    "expected an Ion envelope on stdout, got: {body}"
                );
                let stderr = String::from_utf8_lossy(&stderr);
                assert!(
                    stderr.contains("[AST]"),
                    "AST must flush before rows; stderr was: {stderr}"
                );
                assert!(
                    out.calls > 5,
                    "streaming should issue many write() calls, got {} (bytes: {})",
                    out.calls,
                    out.buf.len()
                );
            }
            RunOutcome::Statement(_) => panic!("expected Query"),
        }
    }

    /// Parse-error path returns no capture: parsing happens before the AST
    /// capture step, so on parse failure we have nothing to flush.
    #[test]
    fn no_debug_capture_on_parse_error() {
        let session = PqliteSession::open_without_db(DebugFlags {
            ast: true,
            plan: true,
            program: true,
        });
        let cmd = Commands::Exec {
            query: "SELECT * FROM x WHERE".to_string(),
        };
        let (result, capture) = session.run(&cmd);
        assert!(result.is_err());
        assert!(
            capture.ast.is_none() && capture.plan.is_none() && capture.program.is_none(),
            "no capture should be built on parse error"
        );
    }
}
