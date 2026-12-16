//! JSON/Ion ingestion: the `read(path)`, `stdin()`, `exec(command)` and `curl(url)` table
//! functions. The four differ only in where their bytes come from; one streaming decoder
//! turns those bytes into rows.
//!
//! Ion text is a superset of JSON, so one decoder reads both: a stream of objects
//! (`{...} {...}`, as in JSON Lines) or a top-level array of them (`[{...}, {...}]`), each
//! object a row. Values may nest objects and lists.

use crate::row_codec::MAX_RECURSION_DEPTH;
use ion_rs::types::IntAccess;
use ion_rs::{IonReader, IonType, ReaderBuilder, StreamItem};
use partiql_vm::source::{
    DataSource, RegisterWriter, ScanLayout, ScanSourceType, TableFunction, ValueWriter,
};
use partiql_vm::value::{Date, Offset, RegisterReader, Timestamp, MAX_PRECISION};
use partiql_vm::{EngineError, Result};
use rust_decimal::Decimal;
use rustc_hash::FxHashMap;
use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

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
pub struct JsonIonTableFunction {
    kind: Kind,
    replays: Replays,
}

impl JsonIonTableFunction {
    pub fn read() -> Self {
        Self::new(Kind::Read)
    }

    pub fn stdin() -> Self {
        // Stdin can be read only once per process, however many statements read it
        static STDIN: OnceLock<Replays> = OnceLock::new();
        JsonIonTableFunction {
            kind: Kind::Stdin,
            replays: Arc::clone(STDIN.get_or_init(Default::default)),
        }
    }

    pub fn exec() -> Self {
        Self::new(Kind::Exec)
    }

    pub fn curl() -> Self {
        Self::new(Kind::Curl)
    }

    fn new(kind: Kind) -> Self {
        JsonIonTableFunction {
            kind,
            replays: Default::default(),
        }
    }

    /// The replay of `stdin()`, or of `exec()` or `curl()` with argument `arg`.
    fn replay(&self, arg: String) -> Arc<Replay> {
        let mut replays = self.replays.lock().expect("replays lock");
        let replay = replays.entry(arg).or_insert_with_key(|arg| {
            let arg = arg.clone();
            let (what, open): (String, Opener) = match self.kind {
                Kind::Stdin => (
                    "stdin()".to_string(),
                    Box::new(|| Ok(Box::new(std::io::stdin()) as ByteSource)),
                ),
                Kind::Exec => (format!("exec(`{arg}`)"), Box::new(move || open_exec(&arg))),
                Kind::Curl => (format!("curl(`{arg}`)"), Box::new(move || open_curl(&arg))),
                Kind::Read => unreachable!("a file is read again, not replayed"),
            };
            Arc::new(Replay::new(what, open))
        });
        Arc::clone(replay)
    }
}

impl TableFunction for JsonIonTableFunction {
    fn create(
        &self,
        reader: &RegisterReader<'_>,
        arg_slots: &[u16],
        layout: &ScanLayout,
    ) -> Result<Box<dyn DataSource>> {
        let opener: Opener = match self.kind {
            Kind::Read => {
                let path = str_arg(reader, arg_slots, "read", "path")?;
                Box::new(move || open_file(&path))
            }
            Kind::Stdin => {
                let replay = self.replay(String::new());
                Box::new(move || replay.open())
            }
            Kind::Exec | Kind::Curl => {
                let (name, what) = match self.kind {
                    Kind::Exec => ("exec", "command"),
                    _ => ("curl", "URL"),
                };
                let replay = self.replay(str_arg(reader, arg_slots, name, what)?);
                Box::new(move || replay.open())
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

// =============================================================================
// Byte sources
// =============================================================================

fn open_file(path: &str) -> Result<ByteSource> {
    let file =
        File::open(path).map_err(|e| reader_error(format!("read `{path}`: cannot open: {e}")))?;
    Ok(Box::new(file))
}

fn open_curl(url: &str) -> Result<ByteSource> {
    let tls = ureq::tls::TlsConfig::builder()
        .root_certs(os_root_certs()?)
        .build();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(CURL_TIMEOUT))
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

/// The OS's root certificates, loaded once (`SSL_CERT_FILE` and `SSL_CERT_DIR` override
/// where they are read from). A certificate that fails to load is skipped; no certificate
/// at all is an error.
fn os_root_certs() -> Result<ureq::tls::RootCerts> {
    static ROOTS: OnceLock<std::result::Result<ureq::tls::RootCerts, String>> = OnceLock::new();
    ROOTS
        .get_or_init(|| {
            let loaded = rustls_native_certs::load_native_certs();
            if loaded.certs.is_empty() {
                let errors: Vec<String> = loaded.errors.iter().map(|e| e.to_string()).collect();
                return Err(format!(
                    "curl: no root certificates found in the OS's store ({})",
                    errors.join("; ")
                ));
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
    /// The source, as a user wrote it (`exec(`ls`)`).
    what: String,
    open: Opener,
    state: Mutex<ReplayState>,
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
    fn new(what: String, open: Opener) -> Self {
        Replay {
            what,
            open,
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
        reader_error(format!(
            "{} is read more than once in this statement, and {why}; load it into a table \
             first (CREATE TABLE t AS SELECT * FROM {})",
            self.what, self.what
        ))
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
                Ok(n) if bytes.len() + n > REPLAY_CAP => {
                    ReplayState::Lost("it is too large to keep (over 64 MiB)")
                }
                Ok(n) => {
                    bytes.extend_from_slice(&buf[..*n]);
                    return result;
                }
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
    /// From the scan layout; kept across close, as the VM may open the source again.
    field_to_slot: FxHashMap<String, u16>,
    whole_value_slot: Option<u16>,
    scratch: Scratch,
    in_top_level_array: bool,
}

impl IonDataSource {
    pub fn new(opener: Opener, layout: &ScanLayout) -> Self {
        let mut field_to_slot = FxHashMap::default();
        let mut whole_value_slot = None;
        for proj in &layout.projections {
            match &proj.source.source_type {
                ScanSourceType::FieldPath(field_name) => {
                    field_to_slot.insert(field_name.clone(), proj.target_slot);
                }
                ScanSourceType::WholeValue => whole_value_slot = Some(proj.target_slot),
                _ => {}
            }
        }
        IonDataSource {
            opener,
            reader: None,
            field_to_slot,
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
        let Some(reader) = self.reader.as_deref_mut() else {
            return Ok(false);
        };
        self.scratch.clear();
        loop {
            match reader.next().map_err(decode_error)? {
                StreamItem::Value(IonType::Struct) => {
                    let row = RowTarget {
                        field_to_slot: &self.field_to_slot,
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

/// Where a row's fields go.
#[derive(Clone, Copy)]
struct RowTarget<'l> {
    field_to_slot: &'l FxHashMap<String, u16>,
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
    while let Some(ion_type) = next_value(reader)? {
        let field = reader.field_name().map_err(decode_error)?;
        let Some(&slot) = field.text().and_then(|name| row.field_to_slot.get(name)) else {
            continue;
        };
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
            let name = field
                .text()
                .ok_or_else(|| reader_error("a field name has no text"))?;
            vw.put_field_name(scratch.str(name))?;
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

/// An Ion decimal, when it fits a `Decimal` (28 digits of scale). Its scale is kept
/// (`1.50`), and so is the sign of a negative zero.
fn decimal(d: &ion_rs::Decimal) -> Result<Decimal> {
    // Ion writes a decimal as digits with an optional `.` and `d` exponent: `1.5`, `150.`,
    // `15d1`, `1.234567d-12`
    let text = d.to_string();
    let digits = text.strip_suffix('.').unwrap_or(&text);
    let mut value = match digits.contains('d') {
        true => Decimal::from_scientific(&digits.replace('d', "e")),
        false => Decimal::from_str_exact(digits),
    }
    .map_err(|_| reader_error(format!("decimal {text} is out of range")))?;
    // Parsing drops a negative zero's sign
    value.set_sign_negative(text.starts_with('-'));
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
                source: ScanSource::field(name, PhysicalType::Dynamic),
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
            assert_eq!(source.field_to_slot.get("a"), Some(&0));
        }
    }

    fn ion_reader(text: &str) -> ion_rs::Reader<'_> {
        let mut reader = ReaderBuilder::new().build(text.as_bytes()).unwrap();
        reader.next().unwrap();
        reader
    }

    fn ion_decimal(text: &str) -> ion_rs::Decimal {
        ion_reader(text).read_decimal().unwrap()
    }

    fn ion_int(text: &str) -> ion_rs::Int {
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
    fn replay_opens_its_source_once() {
        let opened = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&opened);
        let replay = Arc::new(Replay::new(
            "test()".to_string(),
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
        let replay = Arc::new(Replay::new(
            "test()".to_string(),
            Box::new(|| Ok(Box::new(Cursor::new(b"{a: 1}".to_vec())) as ByteSource)),
        ));
        let mut first = replay.open().unwrap();
        let mut byte = [0u8; 1];
        first.read_exact(&mut byte).unwrap();
        let err = replay.open().err().expect("first read in progress");
        assert!(err.to_string().contains("not finished"), "{err}");
        drop(first);
        let err = replay.open().err().expect("first read stopped early");
        assert!(err.to_string().contains("stopped before its end"), "{err}");
    }
}
