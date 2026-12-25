use crate::catalog::HeedPlannerCatalog;
use crate::interrupt;
use crate::snapshot::Snapshot;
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
    field_matches, TableFunction as VmTableFunction, TableFunctionHandle as VmTableFunctionHandle,
};
use partiql_vm::CompilationCatalog;
use std::borrow::Cow;
use std::sync::Arc;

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

/// Create the planner's catalog: the table function stubs, and the tables of `snapshot`.
pub fn create_planner_catalog(snapshot: Option<Arc<Snapshot>>) -> Box<dyn SharedCatalog> {
    let mut catalog = PartiqlCatalog::default();
    let catalog_id = register_table_fn_stubs(&mut catalog);
    Box::new(HeedPlannerCatalog::new(
        catalog.to_shared_catalog(),
        catalog_id,
        snapshot,
    ))
}

/// Each table function of pqlite, with the numbers of arguments it takes.
/// `planner::build_exec_context` registers what runs them.
pub(crate) const TABLE_FUNCTIONS: [(&str, &[usize]); 5] = [
    ("mem", &[2]),
    ("read", &[1, 2]),
    ("stdin", &[0]),
    ("exec", &[1]),
    ("curl", &[1]),
];

/// Register the table function stubs; returns the catalog's id.
fn register_table_fn_stubs(catalog: &mut PartiqlCatalog) -> CatalogId {
    use partiql_catalog::call_defs::CallSpecArg::Positional;
    let mut catalog_id = None;
    for (name, arities) in TABLE_FUNCTIONS {
        let id = catalog
            .add_table_function(TableFunction::new(Box::new(StubTableFn::new(
                name,
                arities.iter().map(|n| vec![Positional; *n]),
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
    fn new(
        name: &'static str,
        inputs: impl Iterator<Item = Vec<partiql_catalog::call_defs::CallSpecArg>>,
    ) -> Self {
        StubTableFn {
            call_def: CallDef {
                names: vec![name],
                overloads: inputs
                    .map(|input| CallSpec {
                        input,
                        output: Box::new(move |args| {
                            partiql_logical::ValueExpr::Call(partiql_logical::CallExpr {
                                name: partiql_logical::CallName::ByName(name.to_string()),
                                arguments: args,
                            })
                        }),
                    })
                    .collect(),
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
        interrupt::check()?;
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

    fn resolve(&self, field: &BindingsName<'_>) -> Option<ScanSource> {
        self.column_names
            .iter()
            .position(|name| field_matches(field, name))
            .map(|index| ScanSource::column(index, PhysicalType::I64))
    }
}

/// Compile-time metadata for Ion table functions (dynamic schema).
pub struct DynamicSchemaMetadata;

impl DataSourceMetadata for DynamicSchemaMetadata {
    fn buffer_stability(&self) -> BufferStability {
        BufferStability::UntilNext
    }

    fn resolve(&self, field: &BindingsName<'_>) -> Option<ScanSource> {
        Some(ScanSource::field(field, PhysicalType::Dynamic))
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
