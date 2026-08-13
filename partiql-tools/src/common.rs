use crate::catalog::HeedPlannerCatalog;
use crate::storage::HeedDB;
use partiql_ast_passes::error::AstTransformationError;
use partiql_catalog::call_defs::{CallDef, CallSpec};
use partiql_catalog::catalog::{MutableCatalog, PartiqlCatalog, SharedCatalog};
use partiql_catalog::context::SessionContext;
use partiql_catalog::table_fn::{
    BaseTableExpr, BaseTableExprResult, BaseTableFunctionInfo, TableFunction,
};
use partiql_common::catalog::CatalogId;
use partiql_logical_planner::{LogicalPlanner, VarRefResolution};
use partiql_parser::{Parsed, Parser, ParserError};
use partiql_value::{BindingsName, Value};
use partiql_vm::source::DataSourceHandle;
use partiql_vm::source::{
    TableFunction as VmTableFunction, TableFunctionHandle as VmTableFunctionHandle,
};
use partiql_vm::CompilationCatalog;
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::fs::File;
use std::io::{BufReader, Read};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

/// Parse PartiQL query
pub fn parse(statement: &str) -> Result<Parsed<'_>, ParserError<'_>> {
    Parser::default().parse(statement)
}

/// Parse a `;`-separated PartiQL script into its individual statements.
pub fn parse_statements(script: &str) -> Result<Parsed<'_>, ParserError<'_>> {
    Parser::default().parse_statements(script)
}

/// Lower a single statement to a top-level logical statement (query or DDL).
///
/// This preserves the statement category, so callers can distinguish a
/// `Query` plan from a `CreateTableAs` / `CreateTable` DDL node.
pub fn lower_statement(
    catalog: &dyn SharedCatalog,
    stmt: &partiql_ast::ast::AstNode<partiql_ast::ast::Statement>,
) -> Result<partiql_logical::LogicalStatement, AstTransformationError> {
    let planner = LogicalPlanner::with_var_resolution(catalog, VarRefResolution::Static);
    planner.lower_statement(stmt)
}

/// Create the planner's catalog: the table function stubs, and the tables of `db`.
pub fn create_planner_catalog(db: Option<Arc<HeedDB>>) -> Box<dyn SharedCatalog> {
    let mut catalog = PartiqlCatalog::default();
    let catalog_id = register_table_fn_stubs(&mut catalog);
    Box::new(HeedPlannerCatalog::new(
        catalog.to_shared_catalog(),
        catalog_id,
        db,
    ))
}

/// Register the table function stubs; returns the catalog's id.
fn register_table_fn_stubs(catalog: &mut PartiqlCatalog) -> CatalogId {
    use partiql_catalog::call_defs::CallSpecArg::Positional;
    let stubs: &[(&'static str, usize)] = &[
        ("mem", 2),
        ("read", 1),
        ("stdin", 0),
        ("exec", 1),
        ("curl", 1),
    ];
    let mut catalog_id = None;
    for (name, arity) in stubs {
        let id = catalog
            .add_table_function(TableFunction::new(Box::new(StubTableFn::new(
                name,
                vec![Positional; *arity],
            ))))
            .unwrap_or_else(|_| panic!("Failed to add {name} table function"));
        catalog_id.get_or_insert(id.catalog_id());
    }
    catalog_id.expect("at least one table function stub is registered")
}

/// Stub table function for the frontend planner. Only provides `call_def()` so
/// the planner can validate the call and produce a `CallExpr` in the logical plan.
/// The actual execution is handled by the VM's `TableFunction` implementations.
#[derive(Debug)]
struct StubTableFn {
    call_def: CallDef,
}

impl StubTableFn {
    fn new(name: &'static str, input: Vec<partiql_catalog::call_defs::CallSpecArg>) -> Self {
        StubTableFn {
            call_def: CallDef {
                names: vec![name],
                overloads: vec![CallSpec {
                    input,
                    output: Box::new(move |args| {
                        partiql_logical::ValueExpr::Call(partiql_logical::CallExpr {
                            name: partiql_logical::CallName::ByName(name.to_string()),
                            arguments: args,
                        })
                    }),
                }],
            },
        }
    }
}

impl BaseTableFunctionInfo for StubTableFn {
    fn call_def(&self) -> &CallDef {
        &self.call_def
    }

    fn plan_eval(&self) -> Box<dyn BaseTableExpr> {
        Box::new(StubTableExpr)
    }
}

#[derive(Debug)]
struct StubTableExpr;

impl BaseTableExpr for StubTableExpr {
    fn evaluate<'c>(
        &self,
        _args: &[Cow<'_, Value>],
        _ctx: &'c dyn SessionContext,
    ) -> BaseTableExprResult<'c> {
        unreachable!("StubTableExpr should never be evaluated — VM handles execution")
    }
}

// =============================================================================
// Shared data source imports
// =============================================================================

use partiql_vm::source::{
    BufferStability, DataSource, DataSourceMetadata, PhysicalType, RegisterWriter, ScanLayout,
    ScanSource, ScanSourceType,
};
use partiql_vm::value::RegisterReader;
use partiql_vm::Result as EvalResult;

type SlotId = u16;

// =============================================================================
// In-Memory Generated Data Source
// =============================================================================
//
// Generates sequential integer data on-the-fly. Demonstrates a simple DataSource
// implementation that doesn't require external data.

/// In-memory row reader that generates rows on-the-fly
///
/// Generates sequential integer data. All columns start at 0 and increment
/// by 1 for each row.
struct InMemGeneratedReader {
    current_row: i64,
    total_rows: usize,
    layout: ScanLayout,
    num_columns: usize,
}

impl InMemGeneratedReader {
    fn new(total_rows: usize, num_columns: usize, layout: ScanLayout) -> Self {
        InMemGeneratedReader {
            current_row: 0,
            total_rows,
            layout,
            num_columns,
        }
    }
}

impl DataSource for InMemGeneratedReader {
    fn open(&mut self) -> EvalResult<()> {
        self.current_row = 0;
        Ok(())
    }

    fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> EvalResult<bool> {
        if self.current_row >= self.total_rows as i64 {
            return Ok(false);
        }

        let row_value = self.current_row;

        for proj in &self.layout.projections {
            let target = proj.target_slot;

            match &proj.source.source_type {
                ScanSourceType::ColumnIndex(index) => {
                    if *index < self.num_columns {
                        writer.write_i64(target, row_value)?;
                    } else {
                        return Err(partiql_vm::EngineError::ReaderError(format!(
                            "Column index {} out of bounds (max: {})",
                            index,
                            self.num_columns - 1
                        )));
                    }
                }
                ScanSourceType::WholeValue => {
                    // Build a tuple with all columns
                    let target = proj.target_slot;
                    let mut vw = writer.value_writer(target)?;
                    vw.step_in_tuple()?;
                    for col_idx in 0..self.num_columns {
                        let col_name = match col_idx {
                            0 => "a",
                            1 => "b",
                            _ => "unknown",
                        };
                        vw.put_field_name(col_name)?;
                        vw.put_i64(row_value + col_idx as i64)?;
                    }
                    vw.step_out()?;
                    vw.finish()?;
                }
                ScanSourceType::FieldPath(_) => {
                    return Err(partiql_vm::EngineError::UnsupportedExpr(
                        "InMem reader only supports ColumnIndex and WholeValue projections"
                            .to_string(),
                    ));
                }
            };
        }

        self.current_row += 1;
        Ok(true)
    }

    fn close(&mut self) -> EvalResult<()> {
        Ok(())
    }
}

// =============================================================================
// Ion Streaming Data Source
// =============================================================================
//
// High-performance streaming Ion reader with projection pushdown.
// Reads Ion data directly into row slots, avoiding materialization to Value objects.

use ion_rs::{IonReader, IonType, ReaderBuilder as IonReaderBuilder};

pub type IonReaderFactory =
    Box<dyn Fn() -> EvalResult<Box<dyn Read + Send>> + Send + Sync + 'static>;

fn open_file_reader(path: &str) -> EvalResult<Box<dyn Read + Send>> {
    let file = File::open(path)
        .map_err(|e| partiql_vm::EngineError::ReaderError(format!("ion open failed: {e}")))?;
    Ok(Box::new(file))
}

fn open_stdin_reader() -> EvalResult<Box<dyn Read + Send>> {
    Ok(Box::new(std::io::stdin()))
}

/// Streams the child's stdout so the Ion decoder can start reading before the
/// subprocess exits. Non-zero exit surfaces on the final read (the one that
/// would return EOF). A background thread drains stderr to keep a large
/// stderr from filling its pipe and deadlocking the child.
struct ExecReader {
    stdout: std::process::ChildStdout,
    stderr_handle: Option<std::thread::JoinHandle<Vec<u8>>>,
    child: Option<std::process::Child>,
    cmd: String,
    finished: bool,
}

impl Read for ExecReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.finished {
            return Ok(0);
        }
        let n = self.stdout.read(buf)?;
        if n == 0 {
            self.finished = true;
            let stderr_bytes = self
                .stderr_handle
                .take()
                .map(|h| h.join().unwrap_or_default())
                .unwrap_or_default();
            if let Some(mut child) = self.child.take() {
                match child.wait() {
                    Ok(status) if !status.success() => {
                        // Truncate at the byte level: `String::truncate` panics
                        // on a non-char boundary; `from_utf8_lossy` substitutes
                        // U+FFFD instead.
                        let truncated = stderr_bytes.len() > 4096;
                        let bytes = &stderr_bytes[..stderr_bytes.len().min(4096)];
                        let mut stderr = String::from_utf8_lossy(bytes).into_owned();
                        if truncated {
                            stderr.push_str("...(truncated)");
                        }
                        return Err(std::io::Error::other(format!(
                            "exec `{}` failed ({status}): {stderr}",
                            self.cmd
                        )));
                    }
                    Err(e) => {
                        return Err(std::io::Error::other(format!(
                            "exec `{}` wait failed: {e}",
                            self.cmd
                        )));
                    }
                    _ => {}
                }
            }
        }
        Ok(n)
    }
}

impl Drop for ExecReader {
    fn drop(&mut self) {
        // Reap on early teardown (parse error, LIMIT); otherwise the child
        // lingers until SIGPIPE and the drain thread stays alive on the pipe.
        if !self.finished {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if let Some(handle) = self.stderr_handle.take() {
                let _ = handle.join();
            }
            self.finished = true;
        }
    }
}

fn open_exec_reader(cmd: &str) -> EvalResult<Box<dyn Read + Send>> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| partiql_vm::EngineError::ReaderError(format!("exec spawn failed: {e}")))?;
    let stdout = child.stdout.take().ok_or_else(|| {
        partiql_vm::EngineError::ReaderError("exec: failed to capture stdout".to_string())
    })?;
    let mut stderr_pipe = child.stderr.take().ok_or_else(|| {
        partiql_vm::EngineError::ReaderError("exec: failed to capture stderr".to_string())
    })?;
    // Keep draining the pipe (so the child never blocks on a full stderr
    // buffer) but cap retained bytes to what the error message can surface.
    let stderr_handle = std::thread::spawn(move || {
        const CAP: usize = 4096;
        let mut buf = Vec::with_capacity(CAP);
        let mut scratch = [0u8; 1024];
        while let Ok(n) = stderr_pipe.read(&mut scratch) {
            if n == 0 {
                break;
            }
            if buf.len() < CAP {
                let take = (CAP - buf.len()).min(n);
                buf.extend_from_slice(&scratch[..take]);
            }
        }
        buf
    });
    Ok(Box::new(ExecReader {
        stdout,
        stderr_handle: Some(stderr_handle),
        child: Some(child),
        cmd: cmd.to_string(),
        finished: false,
    }))
}

fn open_curl_reader(url: &str) -> EvalResult<Box<dyn Read + Send>> {
    const ONE_GIB: u64 = 1024 * 1024 * 1024;
    // Trust the OS root store via rustls-platform-verifier rather than the
    // compiled-in Mozilla bundle.
    let tls = ureq::tls::TlsConfig::builder()
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .tls_config(tls)
        .build()
        .into();
    let response = agent
        .get(url)
        .call()
        .map_err(|e| partiql_vm::EngineError::ReaderError(format!("curl `{url}` failed: {e}")))?;
    let reader = response
        .into_body()
        .into_with_config()
        .limit(ONE_GIB)
        .reader();
    Ok(Box::new(reader))
}

/// Streaming Ion / JSON reader with projection pushdown. Ion text is a JSON
/// superset — `{...}{...}` streams and single `[...]` wrappers are both
/// accepted; row values may include nested objects and lists.
pub struct IonDataSource {
    factory: IonReaderFactory,
    reader: Option<Box<ion_rs::Reader<'static>>>,
    /// Derived from `ScanLayout` at construction; must survive close/open.
    field_to_slot: FxHashMap<String, u16>,
    whole_value_slot: Option<u16>,
    string_storage: Vec<String>,
    in_top_level_array: bool,
}

impl IonDataSource {
    fn new(factory: IonReaderFactory, layout: ScanLayout) -> Self {
        let mut field_to_slot = FxHashMap::default();
        let mut whole_value_slot = None;
        for proj in &layout.projections {
            match &proj.source.source_type {
                ScanSourceType::FieldPath(field_name) => {
                    field_to_slot.insert(field_name.clone(), proj.target_slot);
                }
                ScanSourceType::WholeValue => {
                    whole_value_slot = Some(proj.target_slot);
                }
                _ => {}
            }
        }

        IonDataSource {
            factory,
            reader: None,
            field_to_slot,
            whole_value_slot,
            string_storage: Vec::new(),
            in_top_level_array: false,
        }
    }
}

impl DataSource for IonDataSource {
    fn open(&mut self) -> EvalResult<()> {
        self.in_top_level_array = false;
        self.string_storage.clear();
        // Wrap once here — ion-rs's builder needs a `ToIonDataSource` type
        // and sub-readers deliberately return raw readers to avoid stacking
        // 8 KiB buffers.
        let byte_source: Box<dyn Read + Send + 'static> = (self.factory)()?;
        let ion_reader: ion_rs::Reader<'static> = IonReaderBuilder::new()
            .build(BufReader::new(byte_source))
            .map_err(|e| {
                partiql_vm::EngineError::ReaderError(format!("ion reader creation failed: {e}"))
            })?;
        self.reader = Some(Box::new(ion_reader));
        Ok(())
    }

    fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> EvalResult<bool> {
        loop {
            self.string_storage.clear();
            if self.reader.is_none() {
                return Ok(false);
            }

            let stream_item = {
                let reader = self.reader.as_mut().unwrap();
                reader.next().map_err(|e| {
                    partiql_vm::EngineError::ReaderError(format!("ion read failed: {e}"))
                })?
            };

            if self.in_top_level_array {
                match stream_item {
                    ion_rs::StreamItem::Value(inner_ty) => {
                        if inner_ty != IonType::Struct {
                            return Err(partiql_vm::EngineError::ReaderError(format!(
                                "top-level array element must be an object; got {inner_ty:?}"
                            )));
                        }
                        return self.read_row_struct(writer).map(|()| true);
                    }
                    ion_rs::StreamItem::Nothing => {
                        self.in_top_level_array = false;
                        self.reader.as_mut().unwrap().step_out().map_err(|e| {
                            partiql_vm::EngineError::ReaderError(format!(
                                "failed to step out of top-level array: {e}"
                            ))
                        })?;
                        continue;
                    }
                    ion_rs::StreamItem::Null(_) => {
                        return Err(partiql_vm::EngineError::ReaderError(
                            "top-level array element must be an object; got null".to_string(),
                        ));
                    }
                }
            }

            match stream_item {
                ion_rs::StreamItem::Value(top_ty) => match top_ty {
                    IonType::List => {
                        self.reader.as_mut().unwrap().step_in().map_err(|e| {
                            partiql_vm::EngineError::ReaderError(format!(
                                "failed to step into top-level array: {e}"
                            ))
                        })?;
                        self.in_top_level_array = true;
                        continue;
                    }
                    IonType::Struct => {
                        return self.read_row_struct(writer).map(|()| true);
                    }
                    other => {
                        return Err(partiql_vm::EngineError::ReaderError(format!(
                            "top-level value must be an object or an array; got {other:?}"
                        )));
                    }
                },
                ion_rs::StreamItem::Nothing => return Ok(false),
                ion_rs::StreamItem::Null(_) => continue,
            }
        }
    }

    fn close(&mut self) -> EvalResult<()> {
        // `field_to_slot` / `whole_value_slot` are layout-derived — do not
        // clear them; the VM may re-open this cursor.
        self.reader = None;
        self.string_storage.clear();
        self.in_top_level_array = false;
        Ok(())
    }
}

impl IonDataSource {
    /// Precondition: reader is positioned on `StreamItem::Value(IonType::Struct)`.
    fn read_row_struct(&mut self, writer: &mut RegisterWriter<'_, '_>) -> EvalResult<()> {
        let reader = self.reader.as_mut().unwrap();
        reader.step_in().map_err(|e| {
            partiql_vm::EngineError::ReaderError(format!("failed to step into struct: {e}"))
        })?;

        if let Some(target_slot) = self.whole_value_slot {
            let mut vw = writer.value_writer(target_slot)?;
            vw.step_in_tuple()?;
            loop {
                let item = reader.next().map_err(|e| {
                    partiql_vm::EngineError::ReaderError(format!(
                        "error reading struct field: {e}"
                    ))
                })?;
                match item {
                    ion_rs::StreamItem::Value(ion_type) => {
                        let name = read_field_name(reader, &mut self.string_storage)?;
                        vw.put_field_name(name)?;
                        decode_ion_value(reader, &mut self.string_storage, &mut vw, ion_type)?;
                    }
                    ion_rs::StreamItem::Null(_) => {
                        let name = read_field_name(reader, &mut self.string_storage)?;
                        vw.put_field_name(name)?;
                        vw.put_null()?;
                    }
                    ion_rs::StreamItem::Nothing => break,
                }
            }
            vw.step_out()?;
            vw.finish()?;
        } else {
            loop {
                let item = reader.next().map_err(|e| {
                    partiql_vm::EngineError::ReaderError(format!(
                        "error reading struct field: {e}"
                    ))
                })?;
                let ion_type = match item {
                    ion_rs::StreamItem::Value(t) => t,
                    // The field name is present; the value is null.
                    ion_rs::StreamItem::Null(_) => IonType::Null,
                    ion_rs::StreamItem::Nothing => break,
                };
                let field_name_sym = reader.field_name().map_err(|e| {
                    partiql_vm::EngineError::ReaderError(format!("failed to get field name: {e}"))
                })?;
                let field_text = field_name_sym.text().ok_or_else(|| {
                    partiql_vm::EngineError::ReaderError("field name has no text".to_string())
                })?;
                let Some(&target_slot) = self.field_to_slot.get(field_text) else {
                    continue;
                };
                match ion_type {
                    IonType::Int => {
                        let v = reader.read_i64().map_err(|e| {
                            partiql_vm::EngineError::ReaderError(format!(
                                "failed to read i64: {e}"
                            ))
                        })?;
                        writer.write_i64(target_slot, v)?;
                    }
                    IonType::Float => {
                        let v = reader.read_f64().map_err(|e| {
                            partiql_vm::EngineError::ReaderError(format!(
                                "failed to read f64: {e}"
                            ))
                        })?;
                        writer.write_f64(target_slot, v)?;
                    }
                    IonType::Bool => {
                        let v = reader.read_bool().map_err(|e| {
                            partiql_vm::EngineError::ReaderError(format!(
                                "failed to read bool: {e}"
                            ))
                        })?;
                        writer.write_bool(target_slot, v)?;
                    }
                    IonType::String => {
                        let v = reader.read_str().map_err(|e| {
                            partiql_vm::EngineError::ReaderError(format!(
                                "failed to read string: {e}"
                            ))
                        })?;
                        let s = store_str(&mut self.string_storage, v);
                        writer.write_str(target_slot, s)?;
                    }
                    IonType::Null => writer.write_null(target_slot)?,
                    IonType::Struct | IonType::List => {
                        let mut vw = writer.value_writer(target_slot)?;
                        decode_ion_value(reader, &mut self.string_storage, &mut vw, ion_type)?;
                        vw.finish()?;
                    }
                    other => {
                        return Err(partiql_vm::EngineError::ReaderError(format!(
                            "unsupported ion type for projection: {other:?}"
                        )));
                    }
                }
            }
        }

        self.reader.as_mut().unwrap().step_out().map_err(|e| {
            partiql_vm::EngineError::ReaderError(format!("failed to step out of struct: {e}"))
        })?;
        Ok(())
    }
}

/// Copy `text` into `storage`; returned `&str` lives until the next
/// `storage.clear()` (called once per row). Vec spine may realloc; inner
/// `String` buffers are stable across pushes.
fn store_str<'s>(storage: &mut Vec<String>, text: &str) -> &'s str {
    storage.push(text.to_string());
    let idx = storage.len() - 1;
    unsafe { std::mem::transmute::<&str, &str>(storage[idx].as_str()) }
}

fn read_field_name<'s>(
    reader: &ion_rs::Reader<'static>,
    storage: &mut Vec<String>,
) -> EvalResult<&'s str> {
    let field_name = reader.field_name().map_err(|e| {
        partiql_vm::EngineError::ReaderError(format!("failed to get field name: {e}"))
    })?;
    let text = field_name.text().ok_or_else(|| {
        partiql_vm::EngineError::ReaderError("field name has no text".to_string())
    })?;
    Ok(store_str(storage, text))
}

/// Caller positions `vw` (for a tuple field, calls `put_field_name`) before
/// invoking. Handles scalars plus nested Struct / List.
fn decode_ion_value(
    reader: &mut ion_rs::Reader<'static>,
    string_storage: &mut Vec<String>,
    vw: &mut partiql_vm::source::ValueWriter<'_, '_>,
    ion_type: IonType,
) -> EvalResult<()> {
    match ion_type {
        IonType::Int => {
            let v = reader.read_i64().map_err(|e| {
                partiql_vm::EngineError::ReaderError(format!("failed to read i64: {e}"))
            })?;
            vw.put_i64(v)?;
        }
        IonType::Float => {
            let v = reader.read_f64().map_err(|e| {
                partiql_vm::EngineError::ReaderError(format!("failed to read f64: {e}"))
            })?;
            vw.put_f64(v)?;
        }
        IonType::Bool => {
            let v = reader.read_bool().map_err(|e| {
                partiql_vm::EngineError::ReaderError(format!("failed to read bool: {e}"))
            })?;
            vw.put_bool(v)?;
        }
        IonType::String => {
            let v = reader.read_str().map_err(|e| {
                partiql_vm::EngineError::ReaderError(format!("failed to read string: {e}"))
            })?;
            let s = store_str(string_storage, v);
            vw.put_str(s)?;
        }
        IonType::Null => vw.put_null()?,
        IonType::Struct => {
            vw.step_in_tuple()?;
            reader.step_in().map_err(|e| {
                partiql_vm::EngineError::ReaderError(format!(
                    "failed to step into nested struct: {e}"
                ))
            })?;
            loop {
                let item = reader.next().map_err(|e| {
                    partiql_vm::EngineError::ReaderError(format!(
                        "error reading nested struct field: {e}"
                    ))
                })?;
                match item {
                    ion_rs::StreamItem::Value(inner_ty) => {
                        let name = read_field_name(reader, string_storage)?;
                        vw.put_field_name(name)?;
                        decode_ion_value(reader, string_storage, vw, inner_ty)?;
                    }
                    ion_rs::StreamItem::Null(_) => {
                        let name = read_field_name(reader, string_storage)?;
                        vw.put_field_name(name)?;
                        vw.put_null()?;
                    }
                    ion_rs::StreamItem::Nothing => break,
                }
            }
            reader.step_out().map_err(|e| {
                partiql_vm::EngineError::ReaderError(format!(
                    "failed to step out of nested struct: {e}"
                ))
            })?;
            vw.step_out()?;
        }
        IonType::List => {
            vw.step_in_list()?;
            reader.step_in().map_err(|e| {
                partiql_vm::EngineError::ReaderError(format!("failed to step into list: {e}"))
            })?;
            loop {
                let item = reader.next().map_err(|e| {
                    partiql_vm::EngineError::ReaderError(format!(
                        "error reading list element: {e}"
                    ))
                })?;
                match item {
                    ion_rs::StreamItem::Value(inner_ty) => {
                        decode_ion_value(reader, string_storage, vw, inner_ty)?;
                    }
                    ion_rs::StreamItem::Null(_) => vw.put_null()?,
                    ion_rs::StreamItem::Nothing => break,
                }
            }
            reader.step_out().map_err(|e| {
                partiql_vm::EngineError::ReaderError(format!("failed to step out of list: {e}"))
            })?;
            vw.step_out()?;
        }
        other => {
            return Err(partiql_vm::EngineError::ReaderError(format!(
                "unsupported ion type in JSON/Ion decoder: {other:?}"
            )));
        }
    }
    Ok(())
}

// =============================================================================
// Table Function implementations for the VM engine
// =============================================================================

/// Compile-time metadata for table functions that produce columnar integer data.
/// Used by `mem()`.
pub struct ColumnarIntMetadata {
    column_names: Vec<String>,
}

impl ColumnarIntMetadata {
    pub fn new(column_names: Vec<String>) -> Self {
        ColumnarIntMetadata { column_names }
    }
}

impl DataSourceMetadata for ColumnarIntMetadata {
    fn buffer_stability(&self) -> BufferStability {
        BufferStability::UntilNext
    }

    fn resolve(&self, field_name: &str) -> Option<ScanSource> {
        self.column_names
            .iter()
            .position(|name| name.eq_ignore_ascii_case(field_name))
            .map(|index| ScanSource::column(index, PhysicalType::I64))
    }
}

/// Compile-time metadata for Ion table functions (dynamic schema).
pub struct DynamicSchemaMetadata;

impl DataSourceMetadata for DynamicSchemaMetadata {
    fn buffer_stability(&self) -> BufferStability {
        BufferStability::UntilNext
    }

    fn resolve(&self, field_name: &str) -> Option<ScanSource> {
        Some(ScanSource::field(field_name, PhysicalType::Dynamic))
    }
}

/// Table function: `mem(total_rows, num_columns)`
///
/// Generates sequential integer data. Row N has value N in all columns.
pub struct MemTableFunction;

impl VmTableFunction for MemTableFunction {
    fn create(
        &self,
        reader: &RegisterReader<'_>,
        arg_slots: &[SlotId],
        layout: &ScanLayout,
    ) -> EvalResult<Box<dyn DataSource>> {
        let total_rows = reader.get_i64(arg_slots[0] as usize).ok_or_else(|| {
            partiql_vm::EngineError::ReaderError("mem: arg 0 must be integer".into())
        })? as usize;
        let num_columns = reader.get_i64(arg_slots[1] as usize).ok_or_else(|| {
            partiql_vm::EngineError::ReaderError("mem: arg 1 must be integer".into())
        })? as usize;
        Ok(Box::new(InMemGeneratedReader::new(
            total_rows,
            num_columns,
            layout.clone(),
        )))
    }
}

/// JSON/Ion ingestion — `read(path)`, `stdin()`, `exec(cmd)`, `curl(url)`. The
/// four differ only in where their bytes come from, so they share one type;
/// the extractor closure captures the arg and returns a factory that opens
/// a fresh reader on demand.
pub struct JsonIonTableFunction {
    extract: fn(&RegisterReader<'_>, &[SlotId]) -> EvalResult<IonReaderFactory>,
}

impl JsonIonTableFunction {
    pub fn read() -> Self {
        Self {
            extract: |r, s| {
                let path = get_str_arg(r, s, "read")?;
                Ok(Box::new(move || open_file_reader(&path)))
            },
        }
    }
    pub fn stdin() -> Self {
        Self {
            extract: |_, _| Ok(Box::new(open_stdin_reader)),
        }
    }
    pub fn exec() -> Self {
        Self {
            extract: |r, s| {
                let cmd = get_str_arg(r, s, "exec")?;
                Ok(Box::new(move || open_exec_reader(&cmd)))
            },
        }
    }
    pub fn curl() -> Self {
        Self {
            extract: |r, s| {
                let url = get_str_arg(r, s, "curl")?;
                Ok(Box::new(move || open_curl_reader(&url)))
            },
        }
    }
}

impl VmTableFunction for JsonIonTableFunction {
    fn create(
        &self,
        reader: &RegisterReader<'_>,
        arg_slots: &[SlotId],
        layout: &ScanLayout,
    ) -> EvalResult<Box<dyn DataSource>> {
        let factory = (self.extract)(reader, arg_slots)?;
        Ok(Box::new(IonDataSource::new(factory, layout.clone())))
    }
}

fn get_str_arg(
    reader: &RegisterReader<'_>,
    arg_slots: &[SlotId],
    fn_name: &'static str,
) -> EvalResult<String> {
    reader
        .get_str(arg_slots[0] as usize)
        .ok_or_else(|| {
            partiql_vm::EngineError::ReaderError(format!("{fn_name}: arg 0 must be string"))
        })
        .map(str::to_string)
}

/// CompilationCatalog that provides table function metadata for pqlite.
pub struct TableFnCompilationCatalog {
    column_names: Vec<String>,
}

impl TableFnCompilationCatalog {
    pub fn new(column_names: Vec<String>) -> Self {
        TableFnCompilationCatalog { column_names }
    }
}

impl CompilationCatalog for TableFnCompilationCatalog {
    fn get_table(&self, _path: &[BindingsName<'_>]) -> Option<DataSourceHandle> {
        None
    }

    fn get_table_function(&self, name: &str) -> Option<VmTableFunctionHandle> {
        match name {
            "mem" => Some(VmTableFunctionHandle::new(Arc::new(
                ColumnarIntMetadata::new(self.column_names.clone()),
            ))),
            "read" | "stdin" | "exec" | "curl" => {
                Some(VmTableFunctionHandle::new(Arc::new(DynamicSchemaMetadata)))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_vm::source::ScanProjection;

    #[test]
    fn ion_data_source_keeps_layout_across_close() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "{a: 1}").unwrap();
        let layout = ScanLayout {
            projections: vec![ScanProjection {
                source: ScanSource::field("a", PhysicalType::Dynamic),
                target_slot: 0,
            }],
        };
        let path = file.path().display().to_string();
        let factory: IonReaderFactory = Box::new(move || open_file_reader(&path));
        let mut source = IonDataSource::new(factory, layout);

        // Re-opening after close must still project `a` into slot 0.
        for _ in 0..2 {
            source.open().unwrap();
            source.close().unwrap();
            assert_eq!(source.field_to_slot.get("a"), Some(&0));
        }
    }
}
