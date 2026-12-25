use std::borrow::Cow;
use std::io::{IsTerminal, Read, Write};
use std::str::SplitWhitespace;
use std::sync::atomic::{AtomicBool, Ordering};

use partiql_common::quote::quoted_name;
use partiql_tools::graph_cache::DEFAULT_GRAPH_CACHE_BYTES;
use partiql_tools::highlight::{color_enabled, PqliteHighlighter};
use partiql_tools::interrupt;
use partiql_tools::row_codec::{
    GraphLimits, DEFAULT_MAX_GRAPH_BYTES, DEFAULT_MAX_GRAPH_EDGES, DEFAULT_MAX_GRAPH_NODES,
    DEFAULT_MAX_QUERY_BUDGET, DEFAULT_STORED_GRAPH_BINDINGS,
};
use partiql_tools::session::{
    closest, default_build_threads, flush_debug, normalize_query, parse_script, render_outcome_ion,
    render_outcome_text, render_query_csv, render_query_ion, render_query_json, render_query_text,
    render_statement_timing, render_total_timing, script_entries, DebugFlags, GraphSettings,
    OutputFormat, PqliteSession, RunOutcome, Script, StatementTiming, DEFAULT_MAX_MATCH_WORK,
    MAX_GRAPH_BUILD_THREADS,
};
use partiql_tools::storage::DEFAULT_MAX_DB_BYTES;
use partiql_tools::viewer::{Ran, Viewer};

use clap::builder::{PossibleValue, PossibleValuesParser};
use clap::{CommandFactory, Parser, Subcommand, ValueHint};
use reedline::{
    FileBackedHistory, History, Prompt, PromptEditMode, PromptHistorySearch, Reedline, Signal,
    ValidationResult, Validator,
};

const HISTORY_CAPACITY: usize = 1000;

/// Crate version joined with the git commit SHA captured in build.rs.
const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "@", env!("PQLITE_GIT_SHA"));

/// Pqlite: An interactive PartiQL database engine and REPL.
///
/// Start with `pqlite open my.pqlite`, which makes the file if it is new, or run one query on a file
/// of JSON lines: pqlite exec "SELECT t.name FROM read('data.json') AS t"
///
/// Shell completions: `pqlite completions <bash|zsh|fish|powershell|elvish>`.
/// See PQLITE.md for install instructions.
#[derive(Parser)]
#[command(name = "pqlite", version = VERSION)]
struct Cli {
    /// Print debug info for pipeline stages. Accepts: ast, plan, program, or all (alias '*').
    #[arg(long, global = true, value_delimiter = ',', value_parser = debug_values())]
    debug: Vec<String>,

    /// The most nodes a graph may have when it is stored (at most 4294967295). Reading takes any
    /// stored graph.
    #[arg(long, global = true, value_name = "N", default_value_t = DEFAULT_MAX_GRAPH_NODES)]
    max_graph_nodes: u32,

    /// The most edges a graph may have when it is stored (at most 4294967295). Reading takes any
    /// stored graph.
    #[arg(long, global = true, value_name = "N", default_value_t = DEFAULT_MAX_GRAPH_EDGES)]
    max_graph_edges: u32,

    /// The most bytes a graph may take in its row when it is stored (at most 4294967295). Reading
    /// takes any stored graph.
    #[arg(long, global = true, value_name = "N", default_value_t = DEFAULT_MAX_GRAPH_BYTES)]
    max_graph_bytes: u32,

    /// The graph work budget, at most --max-query-budget. Reading a stored graph charges one unit
    /// per node, edge and payload value, and a statement's reads must fit it together, each stored
    /// graph charged once. Writing refuses a graph that needs more than the budget. Raise it when
    /// a query fails reading stored graphs. In the REPL, `.budget N` changes it.
    #[arg(long, global = true, value_name = "N", default_value_t = DEFAULT_STORED_GRAPH_BINDINGS)]
    max_graph_bindings: usize,

    /// The most work the graph matches of one statement may do together. Its cap is
    /// --max-query-budget, but at least 1000000. Raise it when a query's graph matching reaches its
    /// work limit. The memory a query may use grows with the limit, to about 190 bytes per unit;
    /// see PQLITE.md. In the REPL, `.match-work N` changes it.
    #[arg(long, global = true, value_name = "N", default_value_t = DEFAULT_MAX_MATCH_WORK)]
    max_match_work: usize,

    /// The most the graph work budget may be raised to, by `--max-graph-bindings` or by `.budget N`
    /// in the REPL, and the graph match limit, by `--max-match-work` or by `.match-work N`.
    #[arg(long, global = true, value_name = "N", default_value_t = DEFAULT_MAX_QUERY_BUDGET)]
    max_query_budget: usize,

    /// The most memory, in bytes, that decoded stored graphs and property graphs may keep between
    /// statements, so a graph read again is not decoded or built again. 0 keeps none. A commit
    /// drops the stored graphs. A property graph is built again when its tables change.
    #[arg(long, global = true, value_name = "BYTES", default_value_t = DEFAULT_GRAPH_CACHE_BYTES)]
    graph_cache_bytes: usize,

    /// The most bytes the database file may grow to, or a number with K, M, G or T. On 64-bit
    /// Unix, the file only takes the space it uses. Lower it where a process may reserve little memory address space.
    #[arg(long, global = true, value_name = "SIZE", default_value = DEFAULT_MAX_DB_SIZE,
          value_parser = parse_size)]
    max_db_size: usize,

    /// The most threads that build a property graph from its tables: 1 to 64, by default one for
    /// each core and at most 8. 1 starts no other thread. It changes no result.
    #[arg(long, global = true, value_name = "N", hide_default_value = true,
        default_value_t = default_build_threads() as u8,
        value_parser = clap::value_parser!(u8).range(1..=MAX_GRAPH_BUILD_THREADS as i64))]
    graph_build_threads: u8,

    #[command(subcommand)]
    command: CliCommand,
}

/// [`DEFAULT_MAX_DB_BYTES`] as a user writes it.
const DEFAULT_MAX_DB_SIZE: &str = match DEFAULT_MAX_DB_BYTES >> 30 {
    64 => "64G",
    _ => "1G",
};

/// A number of bytes, or of K, M, G or T: 1024 bytes, and 1024 times each before it. `64GB` and
/// `64GiB` are `64G`.
fn parse_size(text: &str) -> Result<usize, String> {
    let digits = text.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let shift = match text[digits.len()..].to_ascii_uppercase().as_str() {
        "" | "B" => 0,
        "K" | "KB" | "KIB" => 10,
        "M" | "MB" | "MIB" => 20,
        "G" | "GB" | "GIB" => 30,
        "T" | "TB" | "TIB" => 40,
        _ => return Err("write a number of bytes, or a number with K, M, G or T".to_string()),
    };
    let size = digits.parse::<usize>().map_err(|e| e.to_string())?;
    if size == 0 {
        return Err("the size must be more than 0".to_string());
    }
    1usize
        .checked_shl(shift)
        .and_then(|unit| size.checked_mul(unit))
        .ok_or_else(|| "the size is too large".to_string())
}

impl Cli {
    fn graph_settings(&self) -> Result<GraphSettings, String> {
        let limits = GraphLimits {
            nodes: self.max_graph_nodes,
            edges: self.max_graph_edges,
            bytes: self.max_graph_bytes,
        };
        let mut settings =
            GraphSettings::new(limits, self.max_graph_bindings, self.max_query_budget)
                .map_err(|e| format!("Error: --max-graph-bindings: {e}"))?;
        settings
            .set_max_match_work(self.max_match_work)
            .map_err(|e| format!("Error: --max-match-work: {e}"))?;
        Ok(settings
            .with_graph_cache_bytes(self.graph_cache_bytes)
            .with_build_threads(self.graph_build_threads.into()))
    }
}

/// Values accepted by `--debug`. `*` is a hidden alias of `all`: completion
/// generators emit possible values unquoted, so a visible `*` would be
/// glob-expanded into the current directory's file names.
fn debug_values() -> PossibleValuesParser {
    PossibleValuesParser::new([
        PossibleValue::new("ast"),
        PossibleValue::new("plan"),
        PossibleValue::new("program"),
        PossibleValue::new("all").alias("*"),
    ])
}

#[derive(Subcommand)]
enum CliCommand {
    /// Open a database file and start the interactive REPL. If stdin is not a terminal, run what it
    /// gives instead, and exit with 1 at the first failure.
    Open {
        /// Path to the database file, made if it is new. The parent directory must already exist.
        #[arg(value_hint = ValueHint::FilePath)]
        db: std::path::PathBuf,
        /// Disable syntax highlighting. Also off when `NO_COLOR` is set or
        /// stdout isn't a terminal.
        #[arg(long)]
        no_color: bool,
    },
    /// Open a database file in the REPL, with a page in the browser that shows a property graph
    /// and lights up what each query on it matched. The page is only for this computer.
    Graph {
        /// Path to the database file. The parent directory must already exist.
        #[arg(value_hint = ValueHint::FilePath)]
        db: std::path::PathBuf,
        /// The property graph. Needed only when the database has several.
        #[arg(value_hint = ValueHint::Other)]
        name: Option<String>,
        /// Print the page's address and open no browser.
        #[arg(long)]
        no_open: bool,
        /// Disable syntax highlighting, as in `open`.
        #[arg(long)]
        no_color: bool,
    },
    /// Execute one or more `;`-separated statements immediately, optionally
    /// against a database file. Statements run in order; the first failure
    /// stops the run and exits non-zero.
    Exec {
        /// The PartiQL statement(s) to run, e.g. "SELECT * FROM t; SELECT COUNT(*) FROM t".
        #[arg(value_hint = ValueHint::Other, required_unless_present = "file")]
        query: Option<String>,
        /// Run the statements in this file instead. For a script with REPL commands such as
        /// `.match-work`, use `pqlite open <DB> < FILE`.
        #[arg(short, long, value_hint = ValueHint::FilePath, conflicts_with = "query")]
        file: Option<std::path::PathBuf>,
        /// Path to the database file. Omit for db-free queries.
        #[arg(long, value_hint = ValueHint::FilePath)]
        db: Option<std::path::PathBuf>,
        /// Output format: `text` (default), `ion`, `json` (JSON Lines), `csv`, or `none` (run to
        /// completion, print nothing to stdout).
        #[arg(long, default_value_t = OutputFormat::Text, value_enum)]
        format: OutputFormat,
    },
    /// Print a shell completion script to stdout. See PQLITE.md for install steps.
    Completions {
        /// The shell to generate completions for.
        shell: clap_complete::Shell,
    },
}

fn main() {
    let cli = Cli::parse();
    let debug = DebugFlags::from_args(&cli.debug);
    let graphs = match cli.graph_settings() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };

    match cli.command {
        CliCommand::Exec {
            query,
            file,
            db,
            format,
        } => {
            let query = match file {
                Some(path) => std::fs::read_to_string(&path).unwrap_or_else(|e| {
                    let _ = writeln!(outputs().1, "Error: could not read {}: {e}", path.display());
                    std::process::exit(1);
                }),
                None => query.unwrap_or_default(),
            };
            // Reject empty or unparseable input before opening the database so
            // a `--db <path>` invocation that cannot run does not create the
            // file on disk.
            if normalize_query(&query).is_empty() {
                eprintln!("Error: empty query");
                std::process::exit(1);
            }
            let script = match parse_script(&query, &debug) {
                Ok(s) if s.statements().is_empty() => {
                    eprintln!("Error: empty query");
                    std::process::exit(1);
                }
                Ok(s) => s,
                Err(e) => {
                    eprintln!("{}", e);
                    std::process::exit(1);
                }
            };
            let session = match db.as_deref() {
                Some(p) => open_or_exit(p, cli.max_db_size, debug, graphs),
                None => PqliteSession::open_without_db(debug).with_graph_settings(graphs),
            };
            let (mut stdout, mut stderr) = outputs();
            if let Err(e) = run_script(
                &session,
                &script,
                format,
                &mut stdout,
                &mut stderr,
                &mut |_, _| {},
            ) {
                print_error(&e, &mut stderr);
                fail(session);
            }
        }
        CliCommand::Open { db, no_color } => {
            let mut session = open_or_exit(&db, cli.max_db_size, debug, graphs);
            if std::io::stdin().is_terminal() {
                run_repl(&mut session, &db, color_enabled(no_color), None);
            } else if !run_stdin(&mut session) {
                fail(session);
            }
        }
        CliCommand::Graph {
            db,
            name,
            no_open,
            no_color,
        } => {
            let page = GraphPage {
                name,
                open: !no_open,
            };
            let mut session = open_or_exit(&db, cli.max_db_size, debug, graphs);
            run_repl(&mut session, &db, color_enabled(no_color), Some(page));
        }
        CliCommand::Completions { shell } => {
            let mut command = Cli::command();
            let bin_name = command.get_name().to_string();
            clap_complete::generate(shell, &mut command, bin_name, &mut std::io::stdout());
        }
    }
    // The REPL can stop on a closed pipe without failing. Each arm has dropped its session by now, so
    // the database is closed
    if nothing_reads() {
        std::process::exit(SIGPIPE_STATUS);
    }
}

/// Ends pqlite after an error. An exit drops nothing, and it is the drop that closes the database.
fn fail(session: PqliteSession) -> ! {
    drop(session);
    std::process::exit(if nothing_reads() { SIGPIPE_STATUS } else { 1 })
}

/// Opens the database file, or ends the process: a session that silently keeps nothing would be worse.
fn open_or_exit(
    db: &std::path::Path,
    max_db_bytes: usize,
    debug: DebugFlags,
    graphs: GraphSettings,
) -> PqliteSession {
    match PqliteSession::open_sized(db, max_db_bytes, debug) {
        Ok(session) => session.with_graph_settings(graphs),
        Err(e) => {
            let _ = writeln!(
                outputs().1,
                "Error: could not open database at {}: {e}",
                db.display()
            );
            std::process::exit(1);
        }
    }
}

/// A statement's rows (as [`dispatch`] gives them) and timing, or its error.
type StatementResult = Result<(Option<u64>, StatementTiming), String>;

/// Run a parsed script's statements in order. Stops at the first failure and
/// returns its error, labeled with the 1-based statement number if there are
/// several; output of the statements before it has already been written.
///
/// Outside Ion mode, timing goes to stderr: with several statements, one
/// `Statement N:` line after each, then a `Total Timing:` line (which adds the
/// script's parse time); with one statement, just the `Total Timing:` line.
///
/// `ended` gets each statement's number, from 0, and how it ended.
fn run_script(
    session: &PqliteSession,
    script: &Script<'_>,
    format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    ended: &mut dyn FnMut(usize, StatementResult),
) -> Result<(), String> {
    let io_err = |e: std::io::Error| e.to_string();
    flush_debug(&script.debug, stderr).map_err(io_err)?;
    // The formats for programs are silent on stderr for successful statements; the caller
    // pipes stdout to a parser and expects no interleaved lines.
    let show_timing = matches!(format, OutputFormat::Text | OutputFormat::None);
    let statements = script.statements();
    let mut total = StatementTiming {
        parse: script.parse_time,
        ..Default::default()
    };
    let mut total_rows: Option<u64> = None;
    for (i, stmt) in statements.iter().enumerate() {
        let n = i + 1;
        let result = dispatch(session, stmt, format, stdout, stderr).map_err(|e| e.to_string());
        ended(i, result.clone());
        let (rows, timing) = result.map_err(|e| match statements.len() {
            1 => e,
            _ => format!("Statement {n}: {e}"),
        })?;
        total += timing;
        if let Some(r) = rows {
            *total_rows.get_or_insert(0) += r;
        }
        if show_timing && statements.len() > 1 {
            render_statement_timing(n, rows, &timing, stderr).map_err(io_err)?;
        }
    }
    if show_timing {
        render_total_timing(total_rows, &total, stderr).map_err(io_err)?;
    }
    Ok(())
}

/// Run one statement and render its result to `stdout`/`stderr`, returning
/// its row count (rows returned or written; `None` for CREATE TABLE) and
/// timing. Debug capture flushes to stderr BEFORE any query rows land on
/// stdout so the ordering matches every `--debug` test expectation.
fn dispatch(
    session: &PqliteSession,
    stmt: &partiql_ast::ast::AstNode<partiql_ast::ast::Statement>,
    format: OutputFormat,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> Result<(Option<u64>, StatementTiming), Box<dyn std::error::Error>> {
    let (result, on_error_capture) = session.run_statement(stmt);
    let outcome = match result {
        Ok(o) => o,
        Err(e) => {
            flush_debug(&on_error_capture, stderr)?;
            return Err(e);
        }
    };

    match outcome {
        RunOutcome::Query(mut handle) => {
            flush_debug(&handle.take_debug(), stderr)?;
            let ((), footer) = handle
                .drain(|rows, shape| match format {
                    OutputFormat::Text => render_query_text(rows, shape, stdout),
                    OutputFormat::Ion => render_query_ion(rows, shape, stdout),
                    OutputFormat::Json => render_query_json(rows, shape, stdout),
                    OutputFormat::Csv => render_query_csv(rows, shape, stdout),
                    // `drain` consumes any rows the renderer leaves, so the query
                    // still runs to completion and the timing is real.
                    OutputFormat::None => Ok(()),
                    format => Err(format!("no way to write rows as {format}").into()),
                })
                .inspect_err(|e| note_if_nothing_reads(e.as_ref()))?;
            Ok((Some(footer.row_count), footer.timing))
        }
        RunOutcome::Statement(outcome) => {
            flush_debug(outcome.debug(), stderr)?;
            match format {
                OutputFormat::Ion => render_outcome_ion(&outcome, stdout)?,
                OutputFormat::Text | OutputFormat::None => render_outcome_text(&outcome, stderr)?,
                // They hold rows, and there are none
                _ => {}
            }
            Ok((outcome.rows(), *outcome.timing()))
        }
    }
}

/// Where results or errors go. A terminal gets no control character but a line break or a tab, and
/// no mark that turns the direction of text: names
/// and values come from files, and an escape sequence in one could clear the screen or fake a prompt.
/// A file or a pipe gets the text as it is.
struct Output<W> {
    to: W,
    terminal: bool,
    /// The first bytes of a character whose other bytes are not written yet, for a terminal.
    partial: Vec<u8>,
}

/// stdout and stderr.
fn outputs() -> (Output<std::io::Stdout>, Output<std::io::Stderr>) {
    let (out, err) = (std::io::stdout(), std::io::stderr());
    (
        Output {
            terminal: out.is_terminal(),
            to: out,
            partial: vec![],
        },
        Output {
            terminal: err.is_terminal(),
            to: err,
            partial: vec![],
        },
    )
}

impl<W: Write> Write for Output<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if !self.terminal {
            return self.to.write(buf);
        }
        let safe = |c: char| match c {
            '\n' | '\t' => c,
            // The last two ranges change the direction of the text after them, unseen
            c if c.is_control()
                || ('\u{202a}'..='\u{202e}').contains(&c)
                || ('\u{2066}'..='\u{2069}').contains(&c) =>
            {
                char::REPLACEMENT_CHARACTER
            }
            c => c,
        };
        self.partial.extend_from_slice(buf);
        let end = self
            .partial
            .utf8_chunks()
            .last()
            .map_or(&[][..], |c| c.invalid());
        let cut = std::str::from_utf8(end).is_err_and(|e| e.error_len().is_none());
        let rest = self
            .partial
            .split_off(self.partial.len() - if cut { end.len() } else { 0 });
        let whole = std::mem::replace(&mut self.partial, rest);
        let text: String = String::from_utf8_lossy(&whole).chars().map(safe).collect();
        self.to.write_all(text.as_bytes())?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !std::mem::take(&mut self.partial).is_empty() {
            write!(self.to, "{}", char::REPLACEMENT_CHARACTER)?;
        }
        self.to.flush()
    }
}

/// The status of a process that SIGPIPE ends.
const SIGPIPE_STATUS: i32 = 128 + 13;

/// Whether nothing reads the output any more, as in `pqlite exec "..." | head`. pqlite then ends
/// without a message, with [`SIGPIPE_STATUS`].
static NOTHING_READS: AtomicBool = AtomicBool::new(false);

fn nothing_reads() -> bool {
    NOTHING_READS.load(Ordering::Relaxed)
}

fn note_if_nothing_reads(e: &(dyn std::error::Error + 'static)) {
    let io_error = e.downcast_ref::<std::io::Error>();
    if io_error.is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe) {
        NOTHING_READS.store(true, Ordering::Relaxed);
    }
}

/// Writes a statement's error, but not that nothing reads the output.
fn print_error(e: &str, stderr: &mut dyn Write) {
    if !nothing_reads() {
        let _ = writeln!(stderr, "{e}");
    }
}

struct PqlitePrompt;

impl Prompt for PqlitePrompt {
    fn render_prompt_left(&self) -> Cow<'_, str> {
        Cow::Borrowed("pqlite")
    }

    fn render_prompt_right(&self) -> Cow<'_, str> {
        Cow::Borrowed("")
    }

    fn render_prompt_indicator(&self, _prompt_mode: PromptEditMode) -> Cow<'_, str> {
        Cow::Borrowed("> ")
    }

    fn render_prompt_multiline_indicator(&self) -> Cow<'_, str> {
        Cow::Borrowed("... ")
    }

    fn render_prompt_history_search_indicator(
        &self,
        _history_search: PromptHistorySearch,
    ) -> Cow<'_, str> {
        Cow::Borrowed("(search) ")
    }
}

/// The meta-command that `entry` is without its dot, as a new user types `help`. With a `;` the word
/// is a query, which reads the table of that name.
fn undotted_command(entry: &str) -> Option<&'static str> {
    let word = entry.trim();
    [".help", ".exit", ".quit"]
        .into_iter()
        .find(|command| command[1..].eq_ignore_ascii_case(word))
}

/// Whether a whole line of a script is a meta-command, with or without its dot.
fn is_command_line(line: &str) -> bool {
    line.trim_start().starts_with('.') || undotted_command(line).is_some()
}

/// Marks a REPL entry as complete when it ends with `;` or is a meta-command; anything
/// else keeps reading on the next line.
struct PqliteValidator;

impl Validator for PqliteValidator {
    fn validate(&self, line: &str) -> ValidationResult {
        let trimmed = line.trim_end();
        if is_command_line(trimmed) || trimmed.ends_with(';') {
            ValidationResult::Complete
        } else {
            ValidationResult::Incomplete
        }
    }
}

/// File-backed history at `~/.pqlite_history`; falls back to in-memory on
/// resolution or open failure.
fn build_history() -> Box<dyn History> {
    let history_path = home_dir().map(|mut p| {
        p.push(".pqlite_history");
        p
    });

    if let Some(path) = history_path {
        match FileBackedHistory::with_file(HISTORY_CAPACITY, path.clone()) {
            Ok(history) => return Box::new(history),
            Err(e) => {
                eprintln!(
                    "Warning: could not open history file {}: {} (using in-memory history)",
                    path.display(),
                    e
                );
            }
        }
    } else {
        eprintln!("Warning: could not resolve home directory (using in-memory history)");
    }

    match FileBackedHistory::new(HISTORY_CAPACITY) {
        Ok(history) => Box::new(history),
        Err(_) => Box::new(FileBackedHistory::default()),
    }
}

fn home_dir() -> Option<std::path::PathBuf> {
    // `std::env::home_dir` was un-deprecated in Rust 1.85.
    #[allow(deprecated)]
    std::env::home_dir()
}

fn print_help(stdout: &mut dyn Write) -> std::io::Result<()> {
    write!(
        stdout,
        r#"PartiQL REPL: available commands
  .help         Show this help message
  .tables       List the tables
  .schema       Show the columns of every table; `.schema t` shows those of t
  .graphs       Show the definition of every property graph
  .budget       Show the graph work budget per statement; `.budget N` sets it,
                up to the cap (--max-query-budget)
  .match-work   Show the graph match limit per statement; `.match-work N` sets it,
                up to its cap (--max-query-budget, but at least {DEFAULT_MAX_MATCH_WORK})
  .graph        Show a property graph in the browser and light up what each query
                matches; `.graph NAME` picks one, `.graph off` stops the page,
                and `--no-open` only prints its address. A graph named off is "off"
  .quit         Exit the REPL (alias: .exit)
  .exit         Exit the REPL (alias: .quit)
help, exit and quit work without the dot too, on a line of their own.

To run a query, type any PartiQL statement ending in ';' and press Enter.
Statements that write need a database file: CREATE TABLE t [AS (query)], INSERT INTO t,
UPDATE t SET a = 1 [WHERE ...], DELETE FROM t [WHERE ...], DROP TABLE t, and CREATE
and DROP PROPERTY GRAPH. UPDATE and DELETE without WHERE change every row.
Several ';'-separated statements in one entry run in order; the first
failing statement stops the rest of that entry. Ctrl-C stops the statement that
runs, and what it wrote is undone.
Available table functions:
  mem(rows, cols)       — sequential integer data
  read(path)            — read JSON, Ion, CSV or TSV from a file
  read(path, options)   — the same, as in read('a.txt', {{'type': 'csv', 'delimiter': ';'}})
  stdin()               — read Ion or JSON from stdin
  exec(command)         — run `sh -c <command>`, read its stdout
  curl(url)             — HTTP GET, read the response body

Example: SELECT t.a, t.b FROM mem(100, 2) t LIMIT 5;
"#
    )
}

enum MetaOutcome {
    Handled,
    /// The command did nothing, and its error is written.
    Failed,
    Quit,
}

/// Reads the argument of `command`, a number of units, and passes it to `set`. With no argument,
/// there is nothing to set.
fn set_units(
    command: &str,
    mut words: SplitWhitespace<'_>,
    set: impl FnOnce(usize) -> Result<(), String>,
) -> Result<(), String> {
    match (words.next(), words.next()) {
        (None, _) => Ok(()),
        (Some(n), None) => {
            let units = n
                .parse()
                .map_err(|_| format!("Error: {command} takes a number of units, not '{n}'"))?;
            set(units).map_err(|e| format!("Error: {e}"))
        }
        _ => Err(format!("Error: {command} takes one number")),
    }
}

/// What `.graph` and `pqlite graph` ask for.
struct GraphPage {
    /// The name as written: bare, or in double quotes.
    name: Option<String>,
    open: bool,
}

/// The name of the property graph that `text` names: a bare one is in lowercase, and one in
/// double quotes is as written.
fn graph_name(text: &str) -> Result<String, String> {
    let quoted = text.strip_prefix('"').and_then(|t| t.strip_suffix('"'));
    match quoted {
        Some("") => Err("a property graph's name is not empty".to_string()),
        Some(name) if !name.replace("\"\"", "").contains('"') => Ok(name.replace("\"\"", "\"")),
        Some(_) => Err(format!(
            "{text} is not one name. Write a double quote in a name twice"
        )),
        None if text.contains([' ', '\t', '\n', '"']) => Err(format!(
            "'{text}' is not one name. Put a name with spaces in double quotes"
        )),
        None => Ok(text.to_lowercase()),
    }
}

/// Starts the graph page, or shows another graph in it, and prints its address.
fn show_graph(
    session: &PqliteSession,
    viewer: &mut Option<Viewer>,
    page: &GraphPage,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> MetaOutcome {
    let shown = page.name.as_deref().map(graph_name).transpose();
    let shown = shown.and_then(|name| match viewer {
        Some(viewer) => viewer.switch(session, name),
        None => Viewer::start(session, name).map(|started| *viewer = Some(started)),
    });
    if let Err(e) = shown {
        let _ = writeln!(stderr, "Error: .graph: {e}");
        return MetaOutcome::Failed;
    }
    let Some(viewer) = viewer else {
        return MetaOutcome::Handled;
    };
    let _ = writeln!(stdout, "graph page: {}", viewer.url());
    if viewer.name().is_none() {
        let _ = writeln!(stdout, "It waits for the first CREATE PROPERTY GRAPH.");
    }
    if page.open && !viewer.is_open() {
        if let Err(e) = viewer.open() {
            let _ = writeln!(stderr, "Warning: {e}. Open the address above.");
        }
    }
    MetaOutcome::Handled
}

/// `.graph [NAME] [--no-open]` and `.graph off`. `rest` is what follows `.graph`, where the option
/// can come first or last.
fn graph_command(
    session: &PqliteSession,
    viewer: &mut Option<Viewer>,
    rest: &str,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> MetaOutcome {
    const NO_OPEN: &str = "--no-open";
    let rest = rest.trim();
    let first = rest.strip_prefix(NO_OPEN);
    let first = first.filter(|name| name.is_empty() || name.starts_with(char::is_whitespace));
    let last = rest.strip_suffix(NO_OPEN);
    let last = last.filter(|name| name.ends_with(char::is_whitespace));
    let without = first.or(last);
    let name = without.unwrap_or(rest).trim();
    if name.eq_ignore_ascii_case("off") {
        let was = match viewer.take() {
            Some(_) => "The graph page is off.",
            None => "The graph page was not on.",
        };
        let _ = writeln!(stdout, "{was}");
        return MetaOutcome::Handled;
    }
    let page = GraphPage {
        name: (!name.is_empty()).then(|| name.to_string()),
        open: without.is_none(),
    };
    show_graph(session, viewer, &page, stdout, stderr)
}

fn handle_meta_command(
    session: &mut PqliteSession,
    viewer: &mut Option<Viewer>,
    input: &str,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> MetaOutcome {
    let mut words = input.split_whitespace();
    let first = words.next().unwrap_or_default();
    // Only `.budget`, `.match-work` and `.graph` take an argument; the others with one are
    // unrecognized, as before
    let bare = words.clone().next().is_none();
    match first {
        ".quit" | ".exit" if bare => MetaOutcome::Quit,
        ".help" if bare => report(print_help(stdout).map_err(Into::into), stderr),
        ".graph" => {
            let rest = input.strip_prefix(first).unwrap_or_default();
            graph_command(session, viewer, rest, stdout, stderr)
        }
        ".tables" if bare => report(session.show_tables(stdout), stderr),
        ".graphs" if bare => report(session.show_graphs(stdout), stderr),
        ".schema" => {
            let name = input[first.len()..].trim();
            let name = Some(name).filter(|name| !name.is_empty());
            report(session.show_schema(name, stdout), stderr)
        }
        ".budget" => {
            match set_units(first, words, |n| session.set_max_graph_bindings(n)) {
                Ok(()) => {
                    let g = session.graph_settings();
                    let _ = writeln!(
                        stdout,
                        "graph work budget: {} units per statement (cap {})",
                        g.max_graph_bindings(),
                        g.max_query_budget()
                    );
                }
                Err(e) => {
                    let _ = writeln!(stderr, "{e}");
                    return MetaOutcome::Failed;
                }
            }
            MetaOutcome::Handled
        }
        ".match-work" => {
            match set_units(first, words, |n| session.set_max_match_work(n)) {
                Ok(()) => {
                    let g = session.graph_settings();
                    let _ = writeln!(
                        stdout,
                        "graph match limit: {} units per statement (cap {})",
                        g.max_match_work(),
                        g.match_work_cap()
                    );
                }
                Err(e) => {
                    let _ = writeln!(stderr, "{e}");
                    return MetaOutcome::Failed;
                }
            }
            MetaOutcome::Handled
        }
        _ => {
            let hint = match closest(first, META_COMMANDS) {
                Some(command) if command != first => format!(" Did you mean {command}?"),
                _ => String::new(),
            };
            let _ = writeln!(
                stderr,
                "Unrecognized command '{input}'.{hint} Type .help for a list of commands."
            );
            MetaOutcome::Failed
        }
    }
}

const META_COMMANDS: [&str; 9] = [
    ".budget",
    ".exit",
    ".graph",
    ".graphs",
    ".help",
    ".match-work",
    ".quit",
    ".schema",
    ".tables",
];

fn report(result: Result<(), Box<dyn std::error::Error>>, stderr: &mut dyn Write) -> MetaOutcome {
    match result {
        Ok(()) => MetaOutcome::Handled,
        Err(e) => {
            note_if_nothing_reads(e.as_ref());
            print_error(&format!("Error: {e}"), stderr);
            MetaOutcome::Failed
        }
    }
}

/// Written to stderr to keep stdout reserved for query output.
fn print_startup_banner(db_path: &std::path::Path) {
    let _ = writeln!(
        outputs().1,
        "pqlite version {VERSION}\ndatabase: {}\nFor usage information, enter \".help\".",
        db_path.display()
    );
}

/// What the REPL loop does after an entry.
enum EntryOutcome {
    Continue,
    /// The entry failed, and its error is written. The REPL goes on; a script stops.
    Failed,
    Quit,
}

/// Handle one completed REPL entry (a meta-command, or one or more
/// `;`-separated statements, possibly spanning several lines). Errors are
/// written to `stderr` and stop the rest of the entry, never the session.
/// `viewer`, if there is one, then gets the last statement that ran.
fn handle_entry(
    session: &mut PqliteSession,
    viewer: &mut Option<Viewer>,
    buffer: &str,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> EntryOutcome {
    handle_entry_at(0, session, viewer, buffer, stdout, stderr)
}

/// [`handle_entry`] for an entry with `lines` lines of a script before it, which a syntax error
/// counts.
fn handle_entry_at(
    lines: usize,
    session: &mut PqliteSession,
    viewer: &mut Option<Viewer>,
    buffer: &str,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> EntryOutcome {
    let trimmed = buffer.trim();
    let trimmed = undotted_command(trimmed).unwrap_or(trimmed);
    if trimmed.starts_with('.') {
        return match handle_meta_command(session, viewer, trimmed, stdout, stderr) {
            MetaOutcome::Handled => EntryOutcome::Continue,
            MetaOutcome::Failed => EntryOutcome::Failed,
            MetaOutcome::Quit => EntryOutcome::Quit,
        };
    }

    // Blank input or a lone `;` normalizes to empty — skip rather than parse.
    if normalize_query(trimmed).is_empty() {
        return EntryOutcome::Continue;
    }

    // With what comes before it, so that an error counts its line from the start
    let script = match parse_script(buffer.trim_end(), session.debug_flags()) {
        Ok(script) => script,
        Err(e) => {
            // Only the entry that fails is parsed at its place, since the script stops there
            let placed = "\n".repeat(lines) + buffer.trim_end();
            let e = parse_script(&placed, &DebugFlags::default())
                .err()
                .unwrap_or(e);
            let _ = writeln!(stderr, "{e}");
            return EntryOutcome::Failed;
        }
    };
    let counts = || session.graph_settings().graph_cache().hits_and_misses();
    let mut before = counts();
    let mut last = None;
    let result = run_script(
        session,
        &script,
        OutputFormat::Text,
        stdout,
        stderr,
        &mut |index, result| {
            let now = counts();
            last = Some((index, result, (now.0 - before.0, now.1 - before.1)));
            before = now;
        },
    );
    let outcome = match result {
        Ok(()) => EntryOutcome::Continue,
        Err(e) => {
            print_error(&e, stderr);
            EntryOutcome::Failed
        }
    };
    if let (Some(viewer), Some((index, result, graphs))) = (viewer, last) {
        let result = result.map(|(rows, mut timing)| {
            timing.parse = script.parse_time;
            (rows, timing)
        });
        let ran = Ran {
            statement: &script.statements()[index],
            text: script.text(index),
            result,
            graphs,
        };
        // The Ctrl-C that stopped the statement must not stop the page's reads too
        interrupt::reset();
        viewer.after(session, ran);
    }
    note_large_graphs(session, stderr);
    outcome
}

/// Says once for each property graph that is too large for the cache that every query builds it.
fn note_large_graphs(session: &PqliteSession, stderr: &mut dyn Write) {
    /// The value to use is a multiple of this.
    const STEP: usize = 100_000_000;
    let cache = session.graph_settings().graph_cache();
    if cache.cap() == 0 {
        return;
    }
    for (name, size) in cache.take_too_large() {
        // Room for the indexes that later queries add, and for new rows
        let enough = size.saturating_add(size / 4).div_ceil(STEP);
        let memory = match size / 1_000_000 {
            0 => "less than 1 MB".to_string(),
            mb => format!("about {mb} MB"),
        };
        let _ = writeln!(
            stderr,
            "Note: property graph {} takes {}, more than the graph cache keeps, so each \
             query builds it again. To keep it, start pqlite with --graph-cache-bytes {}",
            quoted_name(&name),
            memory,
            enough.saturating_mul(STEP)
        );
    }
}

/// Run stdin as a script: its statements, and its meta-commands, each on a line of its own where a
/// statement could start. Returns whether all of it ran.
fn run_stdin(session: &mut PqliteSession) -> bool {
    let mut script = String::new();
    if let Err(e) = std::io::stdin().read_to_string(&mut script) {
        eprintln!("Error: could not read stdin: {e}");
        return false;
    }
    let (mut stdout, mut stderr) = outputs();
    let mut lines = 0;
    for entry in script_entries(&script, is_command_line) {
        if entry.split_whitespace().next() == Some(".graph") {
            eprintln!("Error: .graph works only in the REPL, not in a script");
            return false;
        }
        let outcome = handle_entry_at(lines, session, &mut None, entry, &mut stdout, &mut stderr);
        lines += entry.matches('\n').count();
        match outcome {
            EntryOutcome::Continue => {}
            EntryOutcome::Failed => return false,
            EntryOutcome::Quit => break,
        }
    }
    true
}

/// Per-statement errors are reported but never terminate the session.
fn run_repl(
    session: &mut PqliteSession,
    db_path: &std::path::Path,
    color: bool,
    page: Option<GraphPage>,
) {
    if let Err(e) = interrupt::listen() {
        eprintln!("Warning: Ctrl-C will end pqlite, not only the statement: {e}");
    }
    print_startup_banner(db_path);
    let mut viewer = None;
    if let Some(page) = page {
        let (mut stdout, mut stderr) = outputs();
        show_graph(session, &mut viewer, &page, &mut stdout, &mut stderr);
    }

    let mut line_editor = Reedline::create()
        .with_history(build_history())
        .with_validator(Box::new(PqliteValidator))
        .with_ansi_colors(color);
    if color {
        line_editor = line_editor.with_highlighter(Box::new(PqliteHighlighter::default()));
    }
    let prompt = PqlitePrompt;

    loop {
        match line_editor.read_line(&prompt) {
            Ok(Signal::Success(buffer)) => {
                let (mut stdout, mut stderr) = outputs();
                // Saved now, so that a session that ends in a crash keeps its entries. An entry
                // that cannot be saved still runs
                let _ = line_editor.sync_history();
                interrupt::reset();
                match handle_entry(session, &mut viewer, &buffer, &mut stdout, &mut stderr) {
                    EntryOutcome::Quit => break,
                    EntryOutcome::Failed if nothing_reads() => break,
                    EntryOutcome::Continue | EntryOutcome::Failed => {}
                }
            }
            Ok(Signal::CtrlC) => {
                println!("^C");
            }
            Ok(Signal::CtrlD) => {
                println!("Exiting...");
                break;
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("REPL error: {}", e);
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reedline::Highlighter;

    /// Drive one REPL entry without a tty (reedline needs a real terminal).
    fn entry(buffer: &str) -> (String, String) {
        let mut session = PqliteSession::open_without_db(DebugFlags::default());
        entry_in(&mut session, buffer)
    }

    fn entry_in(session: &mut PqliteSession, buffer: &str) -> (String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        handle_entry(session, &mut None, buffer, &mut out, &mut err);
        (
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    /// `.quit`, `.exit` and `.help` take no argument: with one, they are unrecognized.
    #[test]
    fn meta_commands_with_an_argument_are_unrecognized() {
        let mut session = PqliteSession::open_without_db(DebugFlags::default());
        for entry in [".quit now", ".exit 1", ".help foo"] {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let outcome = handle_entry(&mut session, &mut None, entry, &mut out, &mut err);
            assert!(matches!(outcome, EntryOutcome::Failed), "{entry}");
            assert!(err.starts_with(b"Unrecognized command"), "{entry}");
        }
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let outcome = handle_entry(&mut session, &mut None, ".quit", &mut out, &mut err);
        assert!(matches!(outcome, EntryOutcome::Quit));
    }

    /// A graph over the cache's limit is named once, with a limit that keeps it.
    #[test]
    fn a_graph_too_large_for_the_cache_is_said_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.pqlite");
        let with_cache = |bytes| {
            let session = PqliteSession::open(&path, DebugFlags::default()).unwrap();
            session.with_graph_settings(GraphSettings::default().with_graph_cache_bytes(bytes))
        };
        let mut small = with_cache(100);
        let create = "CREATE TABLE t; INSERT INTO t << {'id': 1} >>; \
                      CREATE PROPERTY GRAPH g VERTEX TABLES (t KEY (id));";
        assert_eq!(entry_in(&mut small, create).1.matches("Note").count(), 0);
        let query = "SELECT * FROM (g MATCH (a)) AS m;";
        let twice = entry_in(&mut small, &format!("{query} {query}")).1;
        let note =
            "Note: property graph \"g\" takes less than 1 MB, more than the graph cache keeps, so \
                    each query builds it again. To keep it, start pqlite with --graph-cache-bytes \
                    100000000\n";
        assert!(twice.ends_with(note), "{twice}");
        assert_eq!(twice.matches("Note").count(), 1, "{twice}");
        assert!(!entry_in(&mut small, query).1.contains("Note"));
        // Again once it has grown a lot, and for another graph of the name
        let rows: Vec<String> = (2..20).map(|id| format!("{{'id': {id}}}")).collect();
        let grow = format!("INSERT INTO t << {} >>; {query}", rows.join(", "));
        let again = format!(
            "DROP PROPERTY GRAPH g RESTRICT; {} {query}",
            &create[create.rfind("CREATE").unwrap()..]
        );
        for script in [grow, again] {
            assert_eq!(entry_in(&mut small, &script).1.matches("Note").count(), 1);
            assert!(!entry_in(&mut small, query).1.contains("Note"));
        }
        // A limit of 0 asks for this
        for bytes in [0, 100_000_000] {
            let mut session = with_cache(bytes);
            assert!(!entry_in(&mut session, query).1.contains("Note"));
        }
    }

    /// `.budget` shows the budget; `.budget N` lowers it, or raises it up to the cap, and
    /// refuses a number above the cap or no number, leaving it as it was.
    #[test]
    fn budget_meta_command_lowers_and_raises_up_to_the_cap() {
        let mut session = PqliteSession::open_without_db(DebugFlags::default());
        let shown =
            |n: usize| format!("graph work budget: {n} units per statement (cap 536870912)\n");
        assert_eq!(entry_in(&mut session, ".budget").0, shown(134_217_728));
        assert_eq!(entry_in(&mut session, ".budget 10").0, shown(10));
        assert_eq!(
            entry_in(&mut session, ".budget 536870912").0,
            shown(536_870_912)
        );
        let (out, err) = entry_in(&mut session, ".budget 536870913");
        assert_eq!(out, "");
        assert!(
            err.contains("above the cap of 536870912 (--max-query-budget)"),
            "{err}"
        );
        for bad in [".budget x", ".budget 1 2"] {
            let (out, err) = entry_in(&mut session, bad);
            assert!(
                out.is_empty() && err.starts_with("Error: .budget takes"),
                "{bad}: {err}"
            );
        }
        assert_eq!(entry_in(&mut session, ".budget").0, shown(536_870_912));
    }

    /// `.match-work` shows the graph match limit; `.match-work N` sets it for the entries that
    /// follow, up to the cap. A number above it, a word that is no number and two numbers are errors.
    #[test]
    fn match_work_meta_command_sets_the_limit_up_to_the_cap() {
        let mut session = PqliteSession::open_without_db(DebugFlags::default());
        let shown =
            |n: usize| format!("graph match limit: {n} units per statement (cap 536870912)\n");
        let query =
            "SELECT r.id FROM exec('echo \"{g: \\$graph::{nodes: [{id: a}], edges: []}}\"') AS t, \
                     GRAPH_TABLE (t.g MATCH (x) COLUMNS (ELEMENT_ID(x) AS id)) AS r;";
        assert_eq!(entry_in(&mut session, ".match-work").0, shown(1_000_000));
        assert_eq!(entry_in(&mut session, ".match-work 1").0, shown(1));
        let (_, err) = entry_in(&mut session, query);
        assert!(
            err.contains(
                "graph matching reached its work limit (--max-match-work 1) at path pattern 1 of 1. \
                 Raise it with --max-match-work N"
            ),
            "{err}"
        );
        assert_eq!(
            entry_in(&mut session, ".match-work 536870912").0,
            shown(536_870_912)
        );
        assert!(entry_in(&mut session, query).0.contains("'a'"));
        let (out, err) = entry_in(&mut session, ".match-work 536870913");
        assert_eq!(out, "");
        assert!(
            err.contains("above the cap of 536870912 (--max-query-budget, but at least 1000000)"),
            "{err}"
        );
        for bad in [".match-work x", ".match-work 1 2"] {
            let (out, err) = entry_in(&mut session, bad);
            assert!(
                out.is_empty() && err.starts_with("Error: .match-work takes"),
                "{bad}: {err}"
            );
        }
        assert_eq!(entry_in(&mut session, ".match-work").0, shown(536_870_912));
        assert_eq!(session.graph_settings().max_graph_bindings(), 134_217_728);

        // A cap below the default is not the cap of this limit: the default is
        let low = GraphSettings::new(GraphLimits::default(), 100, 100).unwrap();
        let mut session = session.with_graph_settings(low);
        let shown =
            |n: usize| format!("graph match limit: {n} units per statement (cap 1000000)\n");
        assert_eq!(entry_in(&mut session, ".match-work").0, shown(1_000_000));
        assert_eq!(entry_in(&mut session, ".match-work 500").0, shown(500));
        let (_, err) = entry_in(&mut session, ".match-work 1000001");
        assert!(err.contains("above the cap of 1000000"), "{err}");
    }

    #[test]
    fn help_and_exit_work_without_a_dot() {
        let mut session = PqliteSession::open_without_db(DebugFlags::default());
        for word in ["exit", "QUIT", " quit "] {
            assert!(complete(word), "{word}");
            let outcome = handle_entry(
                &mut session,
                &mut None,
                word,
                &mut Vec::new(),
                &mut Vec::new(),
            );
            assert!(matches!(outcome, EntryOutcome::Quit), "{word}");
        }
        assert!(complete("help") && !complete("SELECT help") && !complete("SELECT 1 AS\nexit"));
        // A query that reads a table named exit
        let mut err = Vec::new();
        let outcome = handle_entry(&mut session, &mut None, "EXIT;", &mut Vec::new(), &mut err);
        assert!(matches!(outcome, EntryOutcome::Failed));
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains("The command is .exit"), "{err}");
    }

    #[test]
    fn sizes_take_a_unit() {
        for (text, bytes) in [
            ("5", 5),
            ("2k", 2048),
            ("64G", 64 << 30),
            ("1T", 1 << 40),
            ("3GB", 3 << 30),
            ("3GiB", 3 << 30),
            (DEFAULT_MAX_DB_SIZE, DEFAULT_MAX_DB_BYTES),
        ] {
            assert_eq!(parse_size(text), Ok(bytes), "{text}");
        }
        for text in ["", "0", "0G", "G", "1X", "1.5G", "-1", "99999999999999T"] {
            assert!(parse_size(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_terminal_gets_no_control_characters() {
        let written = |terminal: bool| {
            let mut out = Output {
                to: vec![],
                terminal,
                partial: vec![],
            };
            writeln!(
                out,
                "{{ '{}': '{}' }},",
                "a\x1b[2J", "\u{e9}\t\r\u{9b}\u{202e}\u{2066}"
            )
            .unwrap();
            String::from_utf8(out.to).unwrap()
        };
        assert_eq!(
            written(true),
            "{ 'a\u{fffd}[2J': '\u{e9}\t\u{fffd}\u{fffd}\u{fffd}\u{fffd}' },\n"
        );
        assert_eq!(
            written(false),
            "{ 'a\x1b[2J': '\u{e9}\t\r\u{9b}\u{202e}\u{2066}' },\n"
        );
        // A character may come in two writes. One that has no end shows on a flush
        let mut out = Output {
            to: vec![],
            terminal: true,
            partial: vec![],
        };
        for part in [&b"\xffa\xe2\x82"[..], b"\xac", b"\xc3"] {
            out.write_all(part).unwrap();
        }
        assert_eq!(String::from_utf8_lossy(&out.to), "\u{fffd}a\u{20ac}");
        out.flush().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.to),
            "\u{fffd}a\u{20ac}\u{fffd}"
        );
    }

    /// `.graph` starts one page, prints its address and stops with `.graph off`.
    #[test]
    fn graph_meta_command_starts_and_stops_a_page() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("g.pqlite");
        let mut session = PqliteSession::open(&path, DebugFlags::default()).unwrap();
        let mut viewer = None;
        let mut run = |entry: &str| {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            handle_entry(&mut session, &mut viewer, entry, &mut out, &mut err);
            let text = [out, err].map(|t| String::from_utf8(t).unwrap());
            (text, viewer.as_ref().map(Viewer::url))
        };
        assert_eq!(run(".graph OFF").0[0], "The graph page was not on.\n");
        let ([out, err], url) = run(".graph --no-open");
        let url = url.unwrap();
        assert_eq!(
            out,
            format!("graph page: {url}\nIt waits for the first CREATE PROPERTY GRAPH.\n")
        );
        assert_eq!(err, "");
        run("CREATE TABLE t; CREATE PROPERTY GRAPH \"My G\" VERTEX TABLES (t KEY (id));");
        let ([out, _], same) = run(".graph --no-open \"My G\"");
        assert_eq!(
            (out, same),
            (format!("graph page: {url}\n"), Some(url.clone()))
        );
        for (entry, expected) in [
            (
                ".graph g --no-open",
                "there is no property graph \"g\". There is \"My G\"",
            ),
            (".graph a b --no-open", "'a b' is not one name"),
            (
                ".graph a--no-open",
                "there is no property graph \"a--no-open\"",
            ),
        ] {
            let ([out, err], same) = run(entry);
            assert_eq!((out.as_str(), same), ("", Some(url.clone())));
            assert!(
                err.starts_with("Error: .graph: ") && err.contains(expected),
                "{err}"
            );
        }
        assert_eq!(
            run(".graph off"),
            (["The graph page is off.\n".into(), String::new()], None)
        );
        assert_eq!(graph_name("Lineage").unwrap(), "lineage");
        assert_eq!(graph_name("\"a\"\"b\"").unwrap(), "a\"b");
        assert!(graph_name("\"a\"b\"").is_err());
        assert!(graph_name("\"\"").is_err());
    }

    fn complete(line: &str) -> bool {
        matches!(PqliteValidator.validate(line), ValidationResult::Complete)
    }

    #[test]
    fn validator_waits_for_terminating_semicolon_across_lines() {
        assert!(!complete("SELECT 1;\nSELECT 2"));
        assert!(complete("SELECT 1;\nSELECT 2;"));
        assert!(complete(".help"));
    }

    #[test]
    fn multi_line_multi_statement_entry_runs_each_statement() {
        let (out, err) = entry("SELECT VALUE 'a;b' FROM << 1 >>;\nSELECT VALUE 2\n  FROM << 1 >>;");
        assert!(out.contains("'a;b'") && out.contains('2'), "stdout: {out}");
        assert!(
            err.contains("Statement 1: (1 row in")
                && err.contains("Statement 2: (1 row in")
                && err.contains("Total Timing: (2 rows in"),
            "stderr: {err}"
        );
        assert!(!err.contains("Statement 3"), "stderr: {err}");
    }

    #[test]
    fn error_stops_the_rest_of_the_entry() {
        let (out, err) =
            entry("SELECT VALUE 1 FROM << 1 >>; SELECT * FROM ghost; SELECT VALUE 3 FROM << 1 >>;");
        assert!(out.contains('1') && !out.contains('3'), "stdout: {out}");
        assert!(err.contains("Statement 2: "), "stderr: {err}");
        assert!(!err.contains("Statement 3"), "stderr: {err}");
    }

    /// A syntax error shows its line and column in the entry, and the spot underlined.
    #[test]
    fn syntax_error_shows_where_it_is() {
        let (out, err) = entry("SELECT 1;\nCREATE TABLE tables;");
        assert_eq!(out, "");
        assert_eq!(
            err,
            "Parse error: line 2, column 14: unexpected `tables`\n  \
             CREATE TABLE tables;\n               \
             ^^^^^^\n  \
             `tables` is a keyword. To use it as a name, put it in double quotes: \"tables\"\n"
        );
    }

    #[test]
    fn highlighter_covers_a_multi_statement_entry() {
        let buffer = "SELECT VALUE 'a;b' FROM << 1 >>;\nSELECT VALUE 2\n  FROM << 1 >>;";
        let styled = PqliteHighlighter::default().highlight(buffer, buffer.len());
        assert_eq!(styled.raw_string(), buffer);
        assert!(styled.buffer.iter().any(|(_, s)| s == "'a;b'"));
    }

    #[test]
    fn lone_semicolon_is_skipped() {
        assert_eq!(entry(" ; "), (String::new(), String::new()));
    }
}
