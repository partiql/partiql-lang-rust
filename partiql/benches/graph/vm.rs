//! The bench queries on `partiql-vm`: the same plan text, compiled once, run over the graph
//! as a catalog object that is a single value.

use partiql_catalog::catalog::{MutableCatalog, PartiqlCatalog, TypeEnvEntry};
use partiql_common::catalog::EntryId;
use partiql_logical_planner::{LogicalPlanner, VarRefResolution};
use partiql_types::{PartiqlShapeBuilder, StructConstraint, StructType};
use partiql_value::{BindingsName, Value};
use partiql_vm::source::{
    BufferStability, CatalogScans, DataSource, DataSourceHandle, DataSourceMetadata, PhysicalType,
    RegisterWriter, ScanId, ScanSource,
};
use partiql_vm::value::{RowShape, ValueType, VmGraph};
use partiql_vm::{
    CompilationCatalog, CompilationContext, CompiledPlan, EvaluationMode, ExecutionCatalog,
    ExecutionContext, ExecutionResult, PartiQLVM, PlanCompiler,
};
use std::sync::Arc;

/// The VM graph of a generated graph value.
pub fn vm_graph(value: &Value) -> Arc<VmGraph> {
    let Value::Graph(g) = value else {
        panic!("a graph value");
    };
    let partiql_value::Graph::Simple(g) = g.as_ref() else {
        panic!("a simple graph");
    };
    VmGraph::try_from_simple(g).expect("a generated graph fits the VM")
}

/// Lowers and compiles `query` for the VM in permissive mode, with `g` a single value.
pub fn vm_plan(query: &str) -> CompiledPlan {
    let mut catalog = PartiqlCatalog::default();
    let mut shapes = PartiqlShapeBuilder::default();
    let open = shapes.new_struct(StructType::new(
        [StructConstraint::Open(true)].into_iter().collect(),
    ));
    catalog
        .add_type_entry(TypeEnvEntry::new("g", &[], open))
        .expect("g");
    let catalog = catalog.to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse(query)
        .expect("the query parses");
    let logical = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static)
        .lower(&parsed)
        .expect("the query lowers");
    PlanCompiler::new(&context(), EvaluationMode::Permissive)
        .compile(&logical)
        .expect("the query compiles")
}

fn context() -> CompilationContext {
    let mut context = CompilationContext::new();
    context.add_catalog("default", Arc::new(Names));
    context
}

/// A VM over `plan`, reading `graph` as `g`, with a budget of `budget`.
pub fn vm(plan: &CompiledPlan, graph: &Arc<VmGraph>, budget: usize) -> PartiQLVM {
    let context = context();
    let (id, _) = context.get_catalog("default").expect("the catalog");
    let mut exec = ExecutionContext::new().with_max_graph_bindings(budget);
    exec.add_catalog(id, Box::new(Sources(Arc::clone(graph))));
    PartiQLVM::new(plan.clone(), &exec).expect("a VM")
}

/// Runs `vm` once. Returns the count of its `SELECT COUNT(*) AS n` row and the work used.
pub fn vm_run(vm: &mut PartiQLVM) -> (u64, usize) {
    let RowShape::Struct(fields) = vm.shape().row_shape().clone() else {
        panic!("a count row is a struct");
    };
    let RowShape::Register(n, _) = fields[0].value else {
        panic!("a count is a register");
    };
    let ExecutionResult::Query(mut rows) = vm.execute().expect("the run starts");
    let row = rows.next().expect("one row").expect("the query runs");
    let view = row.get_value_view(n).expect("n");
    let count = match view.get_type() {
        ValueType::Integer => u64::try_from(view.get_i64().expect("an integer")).expect("n >= 0"),
        other => panic!("a count is an integer, not {other:?}"),
    };
    drop(rows);
    (count, vm.graph_work_used())
}

struct One;

impl DataSourceMetadata for One {
    fn buffer_stability(&self) -> BufferStability {
        BufferStability::UntilNext
    }

    fn resolve(&self, field: &str) -> Option<ScanSource> {
        Some(ScanSource::field(field, PhysicalType::Dynamic))
    }

    fn is_collection(&self) -> bool {
        false
    }
}

struct Names;

impl CompilationCatalog for Names {
    fn get_table(&self, path: &[BindingsName<'_>]) -> Option<DataSourceHandle> {
        matches!(path, [BindingsName::CaseInsensitive(n)] if n == "g")
            .then(|| DataSourceHandle::new(EntryId::from(0u64), Arc::new(One)))
    }
}

struct Source {
    graph: Arc<VmGraph>,
    done: bool,
}

impl DataSource for Source {
    fn open(&mut self) -> partiql_vm::Result<()> {
        self.done = false;
        Ok(())
    }

    fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> partiql_vm::Result<bool> {
        if std::mem::replace(&mut self.done, true) {
            return Ok(false);
        }
        writer.write_graph(0, Arc::clone(&self.graph))?;
        Ok(true)
    }

    fn close(&mut self) -> partiql_vm::Result<()> {
        Ok(())
    }
}

struct Sources(Arc<VmGraph>);

impl ExecutionCatalog for Sources {
    fn prepare(&mut self, _scans: &CatalogScans) {}

    fn create(&self, _scan: ScanId) -> partiql_vm::Result<Box<dyn DataSource>> {
        Ok(Box::new(Source {
            graph: Arc::clone(&self.0),
            done: false,
        }))
    }
}
