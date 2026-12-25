//! Ingestion: the `read(path)`, `stdin()`, `exec(command)` and `curl(url)` table functions. For
//! JSON and Ion, the four differ only in where their bytes come from; one streaming decoder
//! turns those bytes into rows. `read()` also reads CSV (see [`csv`]).
//!
//! Ion text is a superset of JSON, so one decoder reads both: a stream of objects
//! (`{...} {...}`, as in JSON Lines) or a top-level array of them (`[{...}, {...}]`), each
//! object a row. Values may nest objects and lists.

mod csv;

use crate::interrupt;
use crate::row_codec::MAX_RECURSION_DEPTH;
use ion_rs::types::IntAccess;
use ion_rs::{IonData, IonReader, IonType, ReaderBuilder, StreamItem};
use partiql_extension_ion::decode::{
    decode_graph, decode_json, ion_decimal_exponent, is_graph, is_json, IonDecodeError,
};
use partiql_json_item::JsonItem;
use partiql_value::BindingsName;
use partiql_vm::source::{
    field_matches, DataSource, RegisterWriter, ScanLayout, ScanSourceType, TableFunction,
    ValueWriter,
};
use partiql_vm::value::{Date, Offset, RegisterReader, Timestamp, VmGraph, MAX_PRECISION};
use partiql_vm::{EngineError, Result};
use rust_decimal::Decimal;
use rustc_hash::FxHashMap;
use std::fs::File;
use std::io::{BufReader, Cursor, IsTerminal, Read};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;
use unicase::UniCase;

/// The replays of a table function's sources, by argument.
type Replays = Arc<Mutex<FxHashMap<String, Arc<Replay>>>>;

/// A source's bytes.
pub type ByteSource = Box<dyn Read + Send>;

/// Opens a fresh [`ByteSource`] each time it is called.
pub type Opener = Box<dyn Fn() -> Result<ByteSource> + Send + Sync>;

/// `curl()`'s timeout for the whole request, body included.
const CURL_TIMEOUT: Duration = Duration::from_secs(30);

/// The most bytes `curl()` reads from a response body.
const CURL_BODY_LIMIT: u64 = 1024 * 1024 * 1024;

/// The most bytes of a failed command's stderr that `exec()` reports.
const EXEC_STDERR_CAP: usize = 4096;

/// How long `exec()` waits, once its command has exited, for the rest of its stderr. A
/// process the command left running in the background may hold stderr open for longer.
const EXEC_STDERR_GRACE: Duration = Duration::from_millis(500);

/// The most bytes of a single-use source (`stdin()`, `exec()`, `curl()`) kept to replay.
const REPLAY_CAP: usize = 64 * 1024 * 1024;

fn reader_error(message: impl Into<String>) -> EngineError {
    EngineError::ReaderError(message.into())
}

// =============================================================================
// Table functions
// =============================================================================

#[derive(Clone, Copy)]
enum Kind {
    Read,
    Stdin,
    Exec,
    Curl,
}

/// `read(path)`, `stdin()`, `exec(command)` or `curl(url)`.
///
/// The VM creates a table function's source again whenever it re-reads it, once per outer
/// row for a join's inner side. A file is simply read again. `stdin()`, `exec()` and
/// `curl()` can't be: stdin would be empty, and a command or request would run again,
/// side effects and all. So their bytes are kept, by argument, as they are first read
/// (see [`Replay`]), and a later read replays them: for the statement, for `exec()` and
/// `curl()` (a registration lasts one statement), and for the process, for `stdin()`.
pub struct IngestTableFunction {
    kind: Kind,
    replays: Replays,
    csv_schemas: csv::Schemas,
}

impl IngestTableFunction {
    pub fn read() -> Self {
        Self::new(Kind::Read)
    }

    pub fn stdin() -> Self {
        // Stdin can be read only once per process, however many statements read it
        static STDIN: OnceLock<Replays> = OnceLock::new();
        IngestTableFunction {
            kind: Kind::Stdin,
            replays: Arc::clone(STDIN.get_or_init(Default::default)),
            csv_schemas: Default::default(),
        }
    }

    pub fn exec() -> Self {
        Self::new(Kind::Exec)
    }

    pub fn curl() -> Self {
        Self::new(Kind::Curl)
    }

    fn new(kind: Kind) -> Self {
        IngestTableFunction {
            kind,
            replays: Default::default(),
            csv_schemas: Default::default(),
        }
    }

    /// An opener that replays the source read by `open`, kept by `arg`: the replay made by
    /// the first call with `arg`. `call` is the call as a user would write it (`exec('ls')`).
    fn replayed(&self, arg: String, call: String, open: Opener) -> Opener {
        let scope = match self.kind {
            Kind::Stdin => ReplayScope::Process,
            _ => ReplayScope::Statement,
        };
        let mut replays = self.replays.lock().expect("replays lock");
        let replay = Arc::clone(
            replays
                .entry(arg)
                .or_insert_with(|| Arc::new(Replay::new(call, scope, open))),
        );
        Box::new(move || replay.open())
    }
}

impl TableFunction for IngestTableFunction {
    fn create(
        &self,
        reader: &RegisterReader<'_>,
        arg_slots: &[u16],
        layout: &ScanLayout,
    ) -> Result<Box<dyn DataSource>> {
        let opener: Opener = match self.kind {
            Kind::Read => {
                let path = str_arg(reader, arg_slots, "read", "path")?;
                if let csv::Format::Csv(options) = csv::format(&path, reader, arg_slots.get(1))? {
                    let source = csv::CsvDataSource::new(options, &self.csv_schemas, layout)?;
                    return Ok(Box::new(source));
                }
                Box::new(move || open_file(&path))
            }
            Kind::Stdin => {
                self.replayed(String::new(), "stdin()".to_string(), Box::new(open_stdin))
            }
            Kind::Exec => {
                let command = str_arg(reader, arg_slots, "exec", "command")?;
                let call = format!("exec({})", string_literal(&command));
                let arg = command.clone();
                self.replayed(arg, call, Box::new(move || open_exec(&command)))
            }
            Kind::Curl => {
                let url = str_arg(reader, arg_slots, "curl", "URL")?;
                let call = format!("curl({})", string_literal(&url));
                let arg = url.clone();
                self.replayed(arg, call, Box::new(move || open_curl(&url)))
            }
        };
        Ok(Box::new(IonDataSource::new(opener, layout)))
    }
}

/// The table function's string argument.
fn str_arg(
    reader: &RegisterReader<'_>,
    arg_slots: &[u16],
    name: &str,
    what: &str,
) -> Result<String> {
    arg_slots
        .first()
        .and_then(|slot| reader.get_str(*slot as usize))
        .map(str::to_string)
        .ok_or_else(|| reader_error(format!("{name}: expected a string {what}")))
}

/// `text` as a PartiQL string literal.
fn string_literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

// =============================================================================
// Byte sources
// =============================================================================

/// Stdin, when input is piped to it: in the REPL, or run at a terminal, stdin is the
/// terminal, and reading it would wait for the user to type rows.
fn open_stdin() -> Result<ByteSource> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(reader_error(
            "stdin(): stdin is a terminal; pipe JSON or Ion into pqlite instead \
             (`cat rows.json | pqlite exec \"SELECT * FROM stdin()\"`)",
        ));
    }
    Ok(Box::new(stdin))
}

fn open_file(path: &str) -> Result<ByteSource> {
    Ok(Box::new(open_path(path)?))
}

fn open_path(path: &str) -> Result<File> {
    let file =
        File::open(path).map_err(|e| reader_error(format!("read `{path}`: cannot open: {e}")))?;
    if file.metadata().is_ok_and(|m| m.is_dir()) {
        return Err(reader_error(format!(
            "read `{path}`: it is a directory; read one file at a time"
        )));
    }
    Ok(file)
}

fn open_curl(url: &str) -> Result<ByteSource> {
    let https = is_https(url);
    let roots = match os_root_certs() {
        Ok(roots) => roots,
        Err(e) if https => return Err(e),
        // A plain HTTP URL needs no certificates, unless it redirects to HTTPS, which then
        // fails to verify
        Err(_) => ureq::tls::RootCerts::Specific(Arc::new(Vec::new())),
    };
    open_curl_with(url, roots)
}

/// Whether `url` is an HTTPS URL.
fn is_https(url: &str) -> bool {
    url.get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

/// GET `url`, trusting `roots`. An HTTPS URL may redirect only to HTTPS URLs, so that a
/// redirect can't downgrade the request to plaintext.
fn open_curl_with(url: &str, roots: ureq::tls::RootCerts) -> Result<ByteSource> {
    let tls = ureq::tls::TlsConfig::builder()
        .root_certs(roots)
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .build();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(CURL_TIMEOUT))
        .https_only(is_https(url))
        .tls_config(tls)
        .build()
        .into();
    let response = agent
        .get(url)
        .call()
        .map_err(|e| reader_error(format!("curl `{url}` failed: {e}")))?;
    let body = response
        .into_body()
        .into_with_config()
        .limit(CURL_BODY_LIMIT)
        .reader();
    Ok(Box::new(body))
}

/// The OS's root certificates (`SSL_CERT_FILE` and `SSL_CERT_DIR` override where they are
/// read from). A certificate that fails to load is skipped; no certificate at all is an
/// error. They are loaded once per process, and so is the error: fixing the store takes a
/// new process.
fn os_root_certs() -> Result<ureq::tls::RootCerts> {
    static ROOTS: OnceLock<std::result::Result<ureq::tls::RootCerts, String>> = OnceLock::new();
    ROOTS
        .get_or_init(|| {
            let loaded = rustls_native_certs::load_native_certs();
            if loaded.certs.is_empty() {
                let mut message = "curl: no root certificates found in the OS's store; \
                                   install a CA bundle or set SSL_CERT_FILE"
                    .to_string();
                if !loaded.errors.is_empty() {
                    let errors: Vec<String> = loaded.errors.iter().map(|e| e.to_string()).collect();
                    message.push_str(&format!(" ({})", errors.join("; ")));
                }
                return Err(message);
            }
            Ok(loaded
                .certs
                .iter()
                .map(|der| ureq::tls::Certificate::from_der(der.as_ref()).to_owned())
                .into())
        })
        .clone()
        .map_err(reader_error)
}

/// Runs `sh -c <command>` and streams its stdout, so that decoding starts before the
/// command exits.
fn open_exec(command: &str) -> Result<ByteSource> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| reader_error(format!("exec `{command}`: cannot start: {e}")))?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let mut stderr = child.stderr.take().expect("stderr is piped");

    // Drain stderr so that a command writing a lot to it never blocks on a full pipe,
    // keeping only what an error message shows. The thread is detached: it ends when the
    // last process holding stderr closes it, which may be after the command exits
    let tail = Arc::new(Mutex::new(StderrTail::default()));
    let (done_tx, done_rx) = mpsc::channel();
    let thread_tail = Arc::clone(&tail);
    std::thread::spawn(move || {
        let mut chunk = [0u8; 1024];
        while let Ok(n @ 1..) = stderr.read(&mut chunk) {
            thread_tail
                .lock()
                .expect("stderr tail lock")
                .push(&chunk[..n]);
        }
        let _ = done_tx.send(());
    });

    Ok(Box::new(ExecReader {
        stdout: Some(stdout),
        child: Some(child),
        stderr_tail: tail,
        stderr_done: done_rx,
        command: command.to_string(),
    }))
}

/// The start of a command's stderr.
#[derive(Default)]
struct StderrTail {
    bytes: Vec<u8>,
    truncated: bool,
}

impl StderrTail {
    fn push(&mut self, chunk: &[u8]) {
        let take = chunk.len().min(EXEC_STDERR_CAP - self.bytes.len());
        self.bytes.extend_from_slice(&chunk[..take]);
        self.truncated |= take < chunk.len();
    }
}

/// A command's stdout. The command's exit status is checked at the end of its stdout: a
/// failure is an error from the read that would return EOF.
struct ExecReader {
    /// `None` once read to its end.
    stdout: Option<ChildStdout>,
    /// `None` once waited for.
    child: Option<Child>,
    stderr_tail: Arc<Mutex<StderrTail>>,
    stderr_done: mpsc::Receiver<()>,
    command: String,
}

impl Read for ExecReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Some(stdout) = self.stdout.as_mut() else {
            return Ok(0);
        };
        let n = stdout.read(buf)?;
        if n > 0 {
            return Ok(n);
        }
        self.stdout = None;
        let Some(mut child) = self.child.take() else {
            return Ok(0);
        };
        let status = child.wait().map_err(|e| {
            std::io::Error::other(format!("exec `{}`: cannot wait: {e}", self.command))
        })?;
        if status.success() {
            return Ok(0);
        }
        let _ = self.stderr_done.recv_timeout(EXEC_STDERR_GRACE);
        let tail = self.stderr_tail.lock().expect("stderr tail lock");
        // Lossy: the cap may split a UTF-8 character
        let mut stderr = String::from_utf8_lossy(&tail.bytes).into_owned();
        if tail.truncated {
            stderr.push_str("...(truncated)");
        }
        Err(std::io::Error::other(format!(
            "exec `{}` failed ({status}): {stderr}",
            self.command
        )))
    }
}

impl Drop for ExecReader {
    fn drop(&mut self) {
        // Torn down before the end of its stdout (by LIMIT, or a decoding error). Close
        // stdout first, so that a process still writing to it, perhaps one of a pipeline
        // the shell started, gets EPIPE and exits, instead of blocking on a full pipe;
        // then stop and reap the shell. The stderr thread is left to end on its own.
        self.stdout = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

// =============================================================================
// Replay of single-use sources
// =============================================================================

/// The bytes of a source that can be read only once, kept as it is first read so that a
/// later read replays them. They are kept up to [`REPLAY_CAP`] bytes; past that, or when
/// the first read stopped before the end of the source, a later read is an error rather
/// than a read of different (or no) rows.
struct Replay {
    /// The call that reads the source, as a user would write it (`exec('ls')`).
    call: String,
    scope: ReplayScope,
    open: Opener,
    /// The most bytes kept.
    cap: usize,
    state: Mutex<ReplayState>,
}

/// How long a [`Replay`] is kept.
#[derive(Clone, Copy)]
enum ReplayScope {
    Statement,
    Process,
}

enum ReplayState {
    Unread,
    /// The first read is under way, with the bytes read so far.
    Reading(Vec<u8>),
    Read(Arc<[u8]>),
    /// Why the source can't be replayed.
    Lost(&'static str),
}

impl Replay {
    fn new(call: String, scope: ReplayScope, open: Opener) -> Self {
        Replay {
            call,
            scope,
            open,
            cap: REPLAY_CAP,
            state: Mutex::new(ReplayState::Unread),
        }
    }

    fn open(self: &Arc<Self>) -> Result<ByteSource> {
        let mut state = self.state.lock().expect("replay lock");
        match &*state {
            ReplayState::Unread => {
                let source = (self.open)()?;
                *state = ReplayState::Reading(Vec::new());
                Ok(Box::new(RecordingReader {
                    source,
                    replay: Arc::clone(self),
                }))
            }
            ReplayState::Read(bytes) => Ok(Box::new(Cursor::new(ArcBytes(Arc::clone(bytes))))),
            ReplayState::Reading(_) => Err(self.cannot_replay("its first read is not finished")),
            ReplayState::Lost(why) => Err(self.cannot_replay(why)),
        }
    }

    fn cannot_replay(&self, why: &str) -> EngineError {
        let call = &self.call;
        reader_error(match self.scope {
            ReplayScope::Statement => format!(
                "{call} is read more than once in this statement, and {why}; load it into a \
                 table first (CREATE TABLE t AS SELECT * FROM {call}), then read the table"
            ),
            ReplayScope::Process => format!(
                "{call} was read before, and {why}, so it can't be read again; load it into a \
                 table in the first statement that reads it \
                 (CREATE TABLE t AS SELECT * FROM {call}), then read the table"
            ),
        })
    }
}

/// The first read of a [`Replay`]'s source, keeping what it reads.
struct RecordingReader {
    source: ByteSource,
    replay: Arc<Replay>,
}

impl Read for RecordingReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let result = self.source.read(buf);
        let mut state = self.replay.state.lock().expect("replay lock");
        if let ReplayState::Reading(bytes) = &mut *state {
            *state = match &result {
                Ok(0) => ReplayState::Read(std::mem::take(bytes).into()),
                Ok(n) if bytes.len() + n > self.replay.cap => {
                    ReplayState::Lost("it is too large to keep (over 64 MiB)")
                }
                Ok(n) => {
                    bytes.extend_from_slice(&buf[..*n]);
                    return result;
                }
                // Retried by the caller
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return result,
                Err(_) => ReplayState::Lost("its first read failed"),
            };
        }
        result
    }
}

impl Drop for RecordingReader {
    fn drop(&mut self) {
        let mut state = self.replay.state.lock().expect("replay lock");
        if matches!(*state, ReplayState::Reading(_)) {
            *state = ReplayState::Lost("its first read stopped before its end");
        }
    }
}

/// Shared bytes, as `AsRef<[u8]>` for a [`Cursor`].
struct ArcBytes(Arc<[u8]>);

impl AsRef<[u8]> for ArcBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

// =============================================================================
// Decoder
// =============================================================================

/// A streaming JSON/Ion data source. Columns are read straight into their registers,
/// skipping the fields no column reads; a whole-row read (`SELECT *`) builds the row's
/// tuple.
pub struct IonDataSource {
    opener: Opener,
    reader: Option<Box<ion_rs::Reader<'static>>>,
    /// The fields to load, each with its register, from the scan layout. Kept across close, as the VM
    /// may open the source again.
    fields: Vec<(BindingsName<'static>, u16)>,
    /// The index in `fields` of each name, by its [`fold`]ed text. The VM reads the whole row when two names differ
    /// only in case, so no two fold to the same.
    by_name: FxHashMap<String, usize>,
    /// For each of `fields`, whether the current row has given it yet.
    found: Vec<bool>,
    whole_value_slot: Option<u16>,
    scratch: Scratch,
    in_top_level_array: bool,
}

impl IonDataSource {
    pub fn new(opener: Opener, layout: &ScanLayout) -> Self {
        let mut fields = vec![];
        let mut whole_value_slot = None;
        for proj in &layout.projections {
            match &proj.source.source_type {
                ScanSourceType::FieldPath(name) => fields.push((name.clone(), proj.target_slot)),
                ScanSourceType::WholeValue => whole_value_slot = Some(proj.target_slot),
                _ => {}
            }
        }
        let by_name = fields
            .iter()
            .enumerate()
            .filter_map(|(i, (name, _))| match name {
                BindingsName::CaseSensitive(name) | BindingsName::CaseInsensitive(name) => {
                    Some((fold(name, String::new()), i))
                }
                _ => None,
            })
            .collect();
        IonDataSource {
            opener,
            reader: None,
            found: vec![false; fields.len()],
            by_name,
            fields,
            whole_value_slot,
            scratch: Scratch::default(),
            in_top_level_array: false,
        }
    }
}

impl DataSource for IonDataSource {
    fn open(&mut self) -> Result<()> {
        self.in_top_level_array = false;
        self.scratch.clear();
        let source = (self.opener)()?;
        let reader = ReaderBuilder::new()
            .build(BufReader::new(source))
            .map_err(|e| reader_error(format!("cannot start decoding: {e}")))?;
        self.reader = Some(Box::new(reader));
        Ok(())
    }

    fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> Result<bool> {
        interrupt::check()?;
        let Some(reader) = self.reader.as_deref_mut() else {
            return Ok(false);
        };
        self.scratch.clear();
        loop {
            let item = reader.next().map_err(decode_error)?;
            if item != StreamItem::Nothing && json_annotated(reader)? {
                return Err(reader_error(
                    "a top-level value of type JSON is not a row; put it in a field, as \
                     {j: $json::{...}}",
                ));
            }
            match item {
                StreamItem::Value(IonType::Struct) if is_graph(reader) => {
                    return Err(reader_error(
                        "a top-level graph is not a row; put it in a field, as {g: $graph::{...}}",
                    ));
                }
                StreamItem::Value(IonType::Struct) => {
                    self.found.fill(false);
                    let row = RowTarget {
                        fields: &self.fields,
                        by_name: &self.by_name,
                        found: &mut self.found,
                        whole_value_slot: self.whole_value_slot,
                    };
                    read_row(reader, &mut self.scratch, row, writer)?;
                    return Ok(true);
                }
                StreamItem::Value(IonType::List) if !self.in_top_level_array => {
                    reader.step_in().map_err(decode_error)?;
                    self.in_top_level_array = true;
                }
                StreamItem::Value(other) => {
                    let what = match self.in_top_level_array {
                        true => "a top-level array's element must be an object",
                        false => "a top-level value must be an object or an array of objects",
                    };
                    return Err(reader_error(format!("{what}; got {}", type_name(other))));
                }
                // A null holds no row, at the top level (`null`) or in a top-level array
                // (`[null]`) alike
                StreamItem::Null(_) => {}
                StreamItem::Nothing if self.in_top_level_array => {
                    reader.step_out().map_err(decode_error)?;
                    self.in_top_level_array = false;
                }
                StreamItem::Nothing => return Ok(false),
            }
        }
    }

    fn close(&mut self) -> Result<()> {
        self.reader = None;
        self.scratch.clear();
        self.in_top_level_array = false;
        Ok(())
    }
}

fn decode_error(e: ion_rs::IonError) -> EngineError {
    reader_error(format!("cannot decode JSON/Ion: {e}"))
}

fn type_name(ion_type: IonType) -> String {
    format!("{ion_type:?}").to_lowercase()
}

/// `name` in lower case, in the memory of `reused`. For a name that is not ASCII, Unicode's case folding.
fn fold(name: &str, mut reused: String) -> String {
    if !name.is_ascii() {
        return UniCase::unicode(name).to_folded_case();
    }
    reused.clear();
    reused.push_str(name);
    reused.make_ascii_lowercase();
    reused
}

/// Where a row's fields go.
struct RowTarget<'l> {
    fields: &'l [(BindingsName<'static>, u16)],
    by_name: &'l FxHashMap<String, usize>,
    found: &'l mut [bool],
    whole_value_slot: Option<u16>,
}

/// Read the row the reader is on (an object) into its registers.
fn read_row(
    reader: &mut ion_rs::Reader<'static>,
    scratch: &mut Scratch,
    row: RowTarget<'_>,
    writer: &mut RegisterWriter<'_, '_>,
) -> Result<()> {
    if let Some(slot) = row.whole_value_slot {
        let mut vw = writer.value_writer(slot)?;
        // The row is at depth 0, as for the row encoder
        read_container(reader, scratch, &mut vw, IonType::Struct, 0)?;
        return vw.finish();
    }
    reader.step_in().map_err(decode_error)?;
    let mut key = String::new();
    while let Some(ion_type) = next_value(reader)? {
        let field = reader.field_name().map_err(decode_error)?;
        // A field with no name text (an unknown symbol, in Ion binary) can't be named by a
        // query; it is skipped here and in a whole-row read alike
        // A field that comes again is skipped, as a step on a tuple reads the first
        let Some(name) = field.text() else { continue };
        key = fold(name, key);
        let Some(&i) = row.by_name.get(&key) else {
            continue;
        };
        if !field_matches(&row.fields[i].0, name) {
            continue;
        }
        if std::mem::replace(&mut row.found[i], true) {
            continue;
        }
        let slot = row.fields[i].1;
        if json_annotated(reader)? {
            writer.write_json(slot, &read_json(reader)?)?;
            continue;
        }
        if ion_type == IonType::Struct && is_graph(reader) {
            writer.write_graph(slot, read_graph(reader, 1)?)?;
            continue;
        }
        match read_scalar(reader, scratch, ion_type)? {
            Some(scalar) => scalar.write(writer, slot)?,
            None => {
                let mut vw = writer.value_writer(slot)?;
                read_container(reader, scratch, &mut vw, ion_type, 1)?;
                vw.finish()?;
            }
        }
    }
    reader.step_out().map_err(decode_error)
}

/// The `$graph` struct the reader is on, at `depth`, as a VM graph. Its payloads are
/// PartiQL-encoded Ion. Every value in it, the graph's own lists and structs included, is at
/// most `MAX_RECURSION_DEPTH` deep, as other values are.
fn read_graph(reader: &mut ion_rs::Reader<'static>, depth: u32) -> Result<Arc<VmGraph>> {
    let room = MAX_RECURSION_DEPTH.checked_sub(depth).ok_or_else(|| {
        reader_error(format!(
            "values nest more than {MAX_RECURSION_DEPTH} levels deep"
        ))
    })?;
    let graph = decode_graph(reader, Some(room as usize)).map_err(|e| match e {
        // The same text as for any other value, whose depth counts from the row
        IonDecodeError::TooDeep(_) => reader_error(format!(
            "values nest more than {MAX_RECURSION_DEPTH} levels deep"
        )),
        // The rule as PQLITE.md states it: pqlite always reads with a limit
        IonDecodeError::BoxedUnderDepthLimit => {
            reader_error("invalid graph: a payload cannot hold an `$ion::` value")
        }
        e => reader_error(e.to_string()),
    })?;
    VmGraph::try_from_simple(&graph)
}

/// Whether the value the reader is on is annotated `$json`, a value of type JSON (EXPERIMENTAL).
/// `$json` after another annotation, as in `$date::$json::1`, is an error.
fn json_annotated(reader: &ion_rs::Reader<'static>) -> Result<bool> {
    is_json(reader).map_err(|e| reader_error(e.to_string()))
}

/// The `$json` value the reader is on, as an SQL/JSON item (EXPERIMENTAL). It is read by the
/// rules of PartiQL-encoded Ion, as `partiql-extension-ion` reads it. Its own arrays and objects
/// nest at most 255 levels, the item's cap, wherever it is in the row; they don't count toward
/// the row's `MAX_RECURSION_DEPTH`. A table stores an item of at most 128 levels.
fn read_json(reader: &mut ion_rs::Reader<'static>) -> Result<JsonItem> {
    decode_json(reader).map_err(|e| reader_error(e.to_string()))
}

/// The type of the reader's next value in its container, `IonType::Null` for any null,
/// or `None` at the container's end.
fn next_value(reader: &mut ion_rs::Reader<'static>) -> Result<Option<IonType>> {
    Ok(match reader.next().map_err(decode_error)? {
        StreamItem::Value(ion_type) => Some(ion_type),
        StreamItem::Null(_) => Some(IonType::Null),
        StreamItem::Nothing => None,
    })
}

/// Read the container the reader is on, at `depth`, into `vw`.
fn read_container(
    reader: &mut ion_rs::Reader<'static>,
    scratch: &mut Scratch,
    vw: &mut ValueWriter<'_, '_>,
    ion_type: IonType,
    depth: u32,
) -> Result<()> {
    if depth > MAX_RECURSION_DEPTH {
        return Err(reader_error(format!(
            "values nest more than {MAX_RECURSION_DEPTH} levels deep"
        )));
    }
    reader.step_in().map_err(decode_error)?;
    match ion_type {
        IonType::Struct => vw.step_in_tuple()?,
        _ => vw.step_in_list()?,
    }
    while let Some(child_type) = next_value(reader)? {
        if ion_type == IonType::Struct {
            let field = reader.field_name().map_err(decode_error)?;
            // Skipped, as in a column read (see `read_row`)
            let Some(name) = field.text() else {
                continue;
            };
            vw.put_field_name(scratch.str(name))?;
        }
        if json_annotated(reader)? {
            vw.put_json(&read_json(reader)?)?;
            continue;
        }
        if child_type == IonType::Struct && is_graph(reader) {
            vw.put_graph(read_graph(reader, depth + 1)?)?;
            continue;
        }
        match read_scalar(reader, scratch, child_type)? {
            Some(scalar) => scalar.put(vw)?,
            None => read_container(reader, scratch, vw, child_type, depth + 1)?,
        }
    }
    vw.step_out()?;
    reader.step_out().map_err(decode_error)
}

/// A scalar value read, its text and bytes in [`Scratch`].
#[derive(Debug)]
enum Scalar<'s> {
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    Decimal(Decimal),
    Str(&'s str),
    Bytes(&'s [u8]),
    Timestamp(Timestamp),
}

impl<'s> Scalar<'s> {
    fn put(self, vw: &mut ValueWriter<'_, 's>) -> Result<()> {
        match self {
            Scalar::Null => vw.put_null(),
            Scalar::Bool(v) => vw.put_bool(v),
            Scalar::I64(v) => vw.put_i64(v),
            Scalar::F64(v) => vw.put_f64(v),
            Scalar::Decimal(v) => vw.put_decimal(v),
            Scalar::Str(v) => vw.put_str(v),
            Scalar::Bytes(v) => vw.put_bytes(v),
            Scalar::Timestamp(v) => vw.put_timestamp(v),
        }
    }

    fn write(self, writer: &mut RegisterWriter<'_, 's>, slot: u16) -> Result<()> {
        match self {
            Scalar::Null => writer.write_null(slot),
            Scalar::Bool(v) => writer.write_bool(slot, v),
            Scalar::I64(v) => writer.write_i64(slot, v),
            Scalar::F64(v) => writer.write_f64(slot, v),
            Scalar::Decimal(v) => writer.write_decimal(slot, v),
            Scalar::Str(v) => writer.write_str(slot, v),
            Scalar::Bytes(v) => writer.write_bytes(slot, v),
            Scalar::Timestamp(v) => writer.write_timestamp(slot, v),
        }
    }
}

/// The scalar the reader is on, or `None` for a container. Annotations are dropped.
fn read_scalar<'s>(
    reader: &mut ion_rs::Reader<'static>,
    scratch: &mut Scratch,
    ion_type: IonType,
) -> Result<Option<Scalar<'s>>> {
    Ok(Some(match ion_type {
        IonType::Null => Scalar::Null,
        IonType::Bool => Scalar::Bool(reader.read_bool().map_err(decode_error)?),
        IonType::Int => {
            let int = reader.read_int().map_err(decode_error)?;
            match int.as_i64() {
                Some(v) => Scalar::I64(v),
                None => Scalar::Decimal(big_int(&int)?),
            }
        }
        IonType::Float => Scalar::F64(reader.read_f64().map_err(decode_error)?),
        IonType::Decimal => {
            Scalar::Decimal(decimal(&reader.read_decimal().map_err(decode_error)?)?)
        }
        IonType::String => Scalar::Str(scratch.str(reader.read_str().map_err(decode_error)?)),
        IonType::Symbol => {
            let symbol = reader.read_symbol().map_err(decode_error)?;
            let text = symbol
                .text()
                .ok_or_else(|| reader_error("a symbol has no text"))?;
            Scalar::Str(scratch.str(text))
        }
        IonType::Blob => {
            Scalar::Bytes(scratch.bytes(reader.read_blob().map_err(decode_error)?.as_slice()))
        }
        IonType::Clob => {
            Scalar::Bytes(scratch.bytes(reader.read_clob().map_err(decode_error)?.as_slice()))
        }
        IonType::Timestamp => {
            Scalar::Timestamp(timestamp(&reader.read_timestamp().map_err(decode_error)?)?)
        }
        IonType::Struct | IonType::List | IonType::SExp => return Ok(None),
    }))
}

/// An integer wider than 64 bits, as a decimal, as for an Ion literal.
fn big_int(int: &ion_rs::Int) -> Result<Decimal> {
    let text = int.to_string();
    text.parse::<i128>()
        .ok()
        .and_then(|v| Decimal::try_from_i128_with_scale(v, 0).ok())
        .ok_or_else(|| reader_error(format!("integer {text} is out of range")))
}

/// An Ion decimal, when it fits a `Decimal` (96 bits of coefficient, 28 digits of scale):
/// exactly, never rounded. Its scale is kept (`1.50`), and so is the sign of a negative
/// zero. A zero with a positive exponent, such as `0d40`, is zero.
fn decimal(d: &ion_rs::Decimal) -> Result<Decimal> {
    let max_exponent = i64::from(Decimal::MAX_SCALE);
    // ion-rs 0.18 keeps a decimal's exponent private, and only `i64::MIN` can't be read
    let exponent = ion_decimal_exponent(d).unwrap_or(i64::MIN);
    if exponent > 0 && d.is_zero() {
        let negative = IonData::eq(d, &ion_rs::Decimal::negative_zero_with_exponent(exponent));
        let mut zero = Decimal::ZERO;
        zero.set_sign_negative(negative);
        return Ok(zero);
    }
    // Past 28 either way, the scale or the value is too large. Check before making the text:
    // ion-rs' `Display` overflows for an exponent near `i64::MAX`.
    if !(-max_exponent..=max_exponent).contains(&exponent) {
        return Err(reader_error(format!(
            "decimal with exponent {exponent} is out of range: \
             the exponent must be from -{max_exponent} to {max_exponent}"
        )));
    }
    // The coefficient is private too, so read it from the text: its digits, with an
    // optional `.` and `d` exponent (`1.5`, `150.`, `15d1`, `1.234567d-12`)
    let text = d.to_string();
    let out_of_range = || reader_error(format!("decimal {text} is out of range"));
    let mantissa = text.split_once('d').map_or(text.as_str(), |(m, _)| m);
    let (negative, mantissa) = match mantissa.strip_prefix('-') {
        Some(mantissa) => (true, mantissa),
        None => (false, mantissa),
    };
    let coefficient: i128 = mantissa
        .replace('.', "")
        .parse()
        .map_err(|_| out_of_range())?;
    let mut value = match u32::try_from(-exponent) {
        Ok(scale) => Decimal::try_from_i128_with_scale(coefficient, scale).ok(),
        // A positive exponent: scale the coefficient up
        Err(_) => 10i128
            .checked_pow(exponent.unsigned_abs().try_into().unwrap_or(u32::MAX))
            .and_then(|factor| coefficient.checked_mul(factor))
            .and_then(|scaled| Decimal::try_from_i128_with_scale(scaled, 0).ok()),
    }
    .ok_or_else(out_of_range)?;
    value.set_sign_negative(negative);
    Ok(value)
}

/// An Ion timestamp: with a time zone when it has an offset (`Z` or `+01:00`), else
/// (`-00:00`, or no time) without; its fraction of a second rounded to microseconds, but
/// never past year 9999, Ion's last. As for an Ion literal.
fn timestamp(ts: &ion_rs::Timestamp) -> Result<Timestamp> {
    let out_of_range = || reader_error(format!("timestamp {ts} is out of range"));
    let date =
        Date::from_ymd(ts.year(), ts.month() as u8, ts.day() as u8).ok_or_else(out_of_range)?;
    let offset = match ts.offset() {
        Some(minutes) => Offset::minutes(minutes).ok_or_else(out_of_range)?,
        None => Offset::NONE,
    };
    let precision = ts
        .fractional_seconds_scale()
        .unwrap_or(0)
        .clamp(0, i64::from(MAX_PRECISION)) as u8;
    let hms = (ts.hour() as u8, ts.minute() as u8, ts.second() as u8);
    let nanos = ts.nanoseconds();
    let rounded =
        Timestamp::from_local_nano(date, hms, nanos, offset, precision).ok_or_else(out_of_range)?;
    if rounded.local().0.ymd().0 <= 9999 {
        return Ok(rounded);
    }
    Timestamp::from_local_nano(date, hms, nanos / 1_000 * 1_000, offset, precision)
        .ok_or_else(out_of_range)
}

/// The text and bytes of the current row's values, which its registers borrow until the
/// next row.
#[derive(Default)]
struct Scratch(Vec<Box<[u8]>>);

impl Scratch {
    fn clear(&mut self) {
        self.0.clear();
    }

    fn bytes<'s>(&mut self, bytes: &[u8]) -> &'s [u8] {
        self.0.push(bytes.into());
        let stored: &[u8] = self.0.last().expect("just pushed");
        // SAFETY: the boxed bytes don't move when the `Vec` grows, and live until
        // `clear()`, which runs only once the registers no longer borrow them: at the next
        // row (the source's buffers are stable until the next row) or at close.
        unsafe { std::mem::transmute::<&[u8], &'s [u8]>(stored) }
    }

    fn str<'s>(&mut self, text: &str) -> &'s str {
        let bytes = self.bytes(text.as_bytes());
        // SAFETY: copied from a `str`
        unsafe { std::str::from_utf8_unchecked(bytes) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_vm::source::{PhysicalType, ScanProjection, ScanSource};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn field_layout(name: &str) -> ScanLayout {
        ScanLayout {
            projections: vec![ScanProjection {
                source: ScanSource::field(
                    &BindingsName::CaseInsensitive(name.into()),
                    PhysicalType::Dynamic,
                ),
                target_slot: 0,
            }],
        }
    }

    #[test]
    fn ion_data_source_keeps_layout_across_close() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "{a: 1}").unwrap();
        let path = file.path().display().to_string();
        let mut source = IonDataSource::new(Box::new(move || open_file(&path)), &field_layout("a"));

        // Re-opening after close must still project `a` into slot 0
        for _ in 0..2 {
            source.open().unwrap();
            source.close().unwrap();
            assert_eq!(
                source.fields,
                [(BindingsName::CaseInsensitive("a".into()), 0)]
            );
        }
    }

    fn ion_reader(text: &str) -> ion_rs::Reader<'static> {
        let mut reader = ReaderBuilder::new()
            .build(text.as_bytes().to_vec())
            .unwrap();
        reader.next().unwrap();
        reader
    }

    fn ion_decimal(text: &str) -> ion_rs::Decimal {
        ion_reader(text).read_decimal().unwrap()
    }

    fn ion_int(text: &'static str) -> ion_rs::Int {
        ion_reader(text).read_int().unwrap()
    }

    #[test]
    fn decimals_keep_scale_and_sign() {
        let cases = [
            ("1.5", "1.5"),
            ("1.50", "1.50"),
            ("150.", "150"),
            ("15d1", "150"),
            ("1234567d0", "1234567"),
            ("1.25d-12", "0.00000000000125"),
            ("-0.0", "-0.0"),
        ];
        for (ion, expected) in cases {
            let d = decimal(&ion_decimal(ion)).unwrap();
            assert_eq!(format!("{d:?}"), expected, "{ion}");
        }
        assert!(decimal(&ion_decimal("1d-40")).is_err());
    }

    #[test]
    fn wide_integers_are_decimals() {
        let int = ion_int("9223372036854775808");
        assert_eq!(big_int(&int).unwrap().to_string(), "9223372036854775808");
        // Past a decimal's 96 bits
        assert!(big_int(&ion_int("79228162514264337593543950336")).is_err());
    }

    #[test]
    fn decimals_are_never_rounded() {
        // 29 digits fit a decimal's 96-bit coefficient; 32 don't, with an exponent or without
        let d = decimal(&ion_decimal("1.2345678901234567890123456789")).unwrap();
        assert_eq!(format!("{d:?}"), "1.2345678901234567890123456789");
        assert!(decimal(&ion_decimal("1.2345678901234567890123456789012")).is_err());
        assert!(decimal(&ion_decimal("1.2345678901234567890123456789012d0")).is_err());
        assert!(decimal(&ion_decimal("12345678901234567890123456789012d-31")).is_err());
        // A positive exponent past the fraction scales the coefficient up, exactly
        let d = decimal(&ion_decimal("1.5d20")).unwrap();
        assert_eq!(format!("{d:?}"), "150000000000000000000");
        assert!(decimal(&ion_decimal("1d40")).is_err());
        // The largest exponent a decimal takes
        let d = decimal(&ion_decimal("7d28")).unwrap();
        assert_eq!(format!("{d:?}"), "70000000000000000000000000000");
    }

    #[test]
    fn bad_decimals_are_errors_not_panics() {
        let digits_39 = "123456789012345678901234567890123456789";
        let exponent_range = "the exponent must be from -28 to 28";
        let cases = [
            ("1d9223372036854775807".to_string(), exponent_range),
            ("1d-9223372036854775808".to_string(), exponent_range),
            ("-1d-9223372036854775808".to_string(), exponent_range),
            ("0d-9223372036854775808".to_string(), exponent_range),
            ("1d-9223372036854775807".to_string(), exponent_range),
            ("1d100000".to_string(), exponent_range),
            ("1d29".to_string(), exponent_range),
            ("1d-29".to_string(), exponent_range),
            // Past an i128 coefficient
            (
                format!("{digits_39}."),
                "decimal 1.23456789012345678901234567890123456789d38 is out of range",
            ),
            (format!("-{digits_39}d-10"), "is out of range"),
            // Past a decimal's 96-bit coefficient
            ("8d28".to_string(), "decimal 8d28 is out of range"),
        ];
        for (text, message) in cases {
            let err = decimal(&ion_decimal(&text)).expect_err(&text).to_string();
            assert!(err.contains(message), "{text}: {err}");
            let mut reader = ion_reader(&text);
            let mut scratch = Scratch::default();
            assert!(
                read_scalar(&mut reader, &mut scratch, IonType::Decimal).is_err(),
                "{text}"
            );
        }
    }

    #[test]
    fn zeros_with_any_positive_exponent_are_zero() {
        for (ion, expected) in [
            ("0d29", "0"),
            ("0d39", "0"),
            ("0d9223372036854775807", "0"),
            ("-0d9223372036854775807", "-0"),
            ("-0d5", "-0"),
        ] {
            let d = decimal(&ion_decimal(ion)).unwrap();
            assert_eq!(format!("{d:?}"), expected, "{ion}");
        }
    }

    fn scalar(text: &'static str) -> String {
        let mut reader = ion_reader(text);
        let ion_type = reader.ion_type().unwrap();
        let mut scratch = Scratch::default();
        let scalar = read_scalar(&mut reader, &mut scratch, ion_type).unwrap();
        format!("{scalar:?}")
    }

    #[test]
    fn lobs_are_bytes() {
        assert_eq!(
            scalar("{{aGVsbG8=}}"),
            format!("Some(Bytes({:?}))", b"hello")
        );
        assert_eq!(scalar(r#"{{"hi"}}"#), format!("Some(Bytes({:?}))", b"hi"));
    }

    fn ion_timestamp(text: &'static str) -> Timestamp {
        timestamp(&ion_reader(text).read_timestamp().unwrap()).unwrap()
    }

    #[test]
    fn timestamps_without_a_known_offset_have_no_time_zone() {
        for text in ["2024-01-02T03:04:05-00:00", "2024-01-02T"] {
            assert_eq!(ion_timestamp(text).offset(), Offset::NONE, "{text}");
        }
        let ts = ion_timestamp("2024-01-02T03:04:05+01:00");
        assert_eq!(ts.offset(), Offset::minutes(60).unwrap());
        let (date, time) = ion_timestamp("2024-01-02T").local();
        assert_eq!(date.ymd(), (2024, 1, 2));
        assert_eq!(time.hms_micro(), (0, 0, 0, 0));
    }

    #[test]
    fn timestamps_round_to_microseconds_but_not_past_year_9999() {
        let (_, time) = ion_timestamp("2024-01-02T03:04:05.1234567Z").local();
        assert_eq!(time.hms_micro(), (3, 4, 5, 123457));
        // Rounding up would carry into year 10000: truncate instead
        let (date, time) = ion_timestamp("9999-12-31T23:59:59.9999999Z").local();
        assert_eq!(date.ymd(), (9999, 12, 31));
        assert_eq!(time.hms_micro(), (23, 59, 59, 999999));
    }

    fn test_replay(bytes: &'static [u8], scope: ReplayScope) -> Arc<Replay> {
        Arc::new(Replay::new(
            "exec('ls')".to_string(),
            scope,
            Box::new(move || Ok(Box::new(Cursor::new(bytes)) as ByteSource)),
        ))
    }

    fn replay_error(replay: &Arc<Replay>) -> String {
        replay.open().err().expect("a replay error").to_string()
    }

    #[test]
    fn replay_opens_its_source_once() {
        let opened = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&opened);
        let replay = Arc::new(Replay::new(
            "test()".to_string(),
            ReplayScope::Statement,
            Box::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(Box::new(Cursor::new(b"{a: 1}".to_vec())) as ByteSource)
            }),
        ));
        for _ in 0..3 {
            let mut bytes = Vec::new();
            replay.open().unwrap().read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"{a: 1}");
        }
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn replay_after_an_unfinished_read_is_an_error() {
        let replay = test_replay(b"{a: 1}", ReplayScope::Statement);
        let mut first = replay.open().unwrap();
        let mut byte = [0u8; 1];
        first.read_exact(&mut byte).unwrap();
        let err = replay_error(&replay);
        assert!(err.contains("its first read is not finished"), "{err}");
        drop(first);
        let err = replay_error(&replay);
        assert!(
            err.contains(
                "exec('ls') is read more than once in this statement, and its first read \
                 stopped before its end; load it into a table first (CREATE TABLE t AS \
                 SELECT * FROM exec('ls')), then read the table"
            ),
            "{err}"
        );
    }

    #[test]
    fn replay_past_its_cap_is_an_error() {
        let mut replay = Replay::new(
            "exec('ls')".to_string(),
            ReplayScope::Statement,
            Box::new(|| Ok(Box::new(Cursor::new(vec![b' '; 64])) as ByteSource)),
        );
        replay.cap = 16;
        let replay = Arc::new(replay);
        let mut bytes = Vec::new();
        replay.open().unwrap().read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 64, "the first read is whole");
        let err = replay_error(&replay);
        assert!(err.contains("it is too large to keep"), "{err}");
    }

    #[test]
    fn stdin_replay_errors_name_the_earlier_read() {
        let replay = test_replay(b"{a: 1}", ReplayScope::Process);
        drop(replay.open().unwrap());
        let err = replay_error(&replay);
        assert!(
            err.contains("was read before, and its first read stopped"),
            "{err}"
        );
        assert!(
            err.contains("in the first statement that reads it"),
            "{err}"
        );
    }

    /// A source whose first read is interrupted.
    struct InterruptedOnce(Option<Cursor<&'static [u8]>>);

    impl Read for InterruptedOnce {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match &mut self.0 {
                Some(cursor) => cursor.read(buf),
                None => {
                    self.0 = Some(Cursor::new(b"{a: 1}"));
                    Err(std::io::ErrorKind::Interrupted.into())
                }
            }
        }
    }

    #[test]
    fn an_interrupted_read_keeps_the_replay() {
        let replay = Arc::new(Replay::new(
            "exec('ls')".to_string(),
            ReplayScope::Statement,
            Box::new(|| Ok(Box::new(InterruptedOnce(None)) as ByteSource)),
        ));
        let mut bytes = Vec::new();
        // `read_to_end` retries an interrupted read
        replay.open().unwrap().read_to_end(&mut bytes).unwrap();
        let mut replayed = Vec::new();
        replay.open().unwrap().read_to_end(&mut replayed).unwrap();
        assert_eq!(replayed, b"{a: 1}");
    }

    #[test]
    fn string_literals_double_quotes() {
        assert_eq!(string_literal("echo 'hi'"), "'echo ''hi'''");
    }

    /// A loopback HTTPS server with a certificate for 127.0.0.1, signed by a new CA. It
    /// answers one request with `response`; returns its port and the CA.
    fn serve_https_once(response: String) -> (u16, ureq::tls::RootCerts) {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, SanType};
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let leaf_key = KeyPair::generate().unwrap();
        let mut leaf_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        leaf_params.subject_alt_names = vec![SanType::IpAddress([127, 0, 0, 1].into())];
        let leaf = leaf_params.signed_by(&leaf_key, &ca, &ca_key).unwrap();

        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into()),
            )
            .unwrap();
        // Loopback only
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let conn = rustls::ServerConnection::new(Arc::new(config)).unwrap();
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            let mut request = [0u8; 4096];
            let _ = tls.read(&mut request);
            let _ = std::io::Write::write_all(&mut tls, response.as_bytes());
            tls.conn.send_close_notify();
            let _ = std::io::Write::flush(&mut tls);
        });
        let ca_cert = ureq::tls::Certificate::from_der(ca.der().as_ref()).to_owned();
        (port, ureq::tls::RootCerts::new_with_certs(&[ca_cert]))
    }

    fn http_response(status: &str, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn curl_reads_over_https() {
        let (port, roots) = serve_https_once(http_response("200 OK", "", r#"{"a": 1}"#));
        let mut body = String::new();
        open_curl_with(&format!("https://127.0.0.1:{port}/rows"), roots)
            .unwrap()
            .read_to_string(&mut body)
            .unwrap();
        assert_eq!(body, r#"{"a": 1}"#);
    }

    #[test]
    fn curl_rejects_an_untrusted_certificate() {
        let (port, _) = serve_https_once(http_response("200 OK", "", "{}"));
        let roots = ureq::tls::RootCerts::Specific(Arc::new(Vec::new()));
        let err = open_curl_with(&format!("https://127.0.0.1:{port}/"), roots)
            .err()
            .expect("an untrusted certificate");
        assert!(err.to_string().contains("certificate"), "{err}");
    }

    #[test]
    fn curl_does_not_follow_https_to_http() {
        let redirect = "Location: http://127.0.0.1:1/rows\r\n";
        let (port, roots) = serve_https_once(http_response("302 Found", redirect, ""));
        let err = open_curl_with(&format!("https://127.0.0.1:{port}/"), roots)
            .err()
            .expect("a refused downgrade");
        assert!(err.to_string().contains("https only"), "{err}");
    }
}
