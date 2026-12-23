//! The bench queries on `partiql-vm`: the same plan text, compiled once, run over the graph
//! as a catalog object that is a single value.

use partiql_catalog::catalog::{MutableCatalog, PartiqlCatalog, TypeEnvEntry};
use partiql_common::catalog::EntryId;
use partiql_logical::{BindingsOp, LogicalPlan};
use partiql_logical_planner::{LogicalPlanner, VarRefResolution};
use partiql_types::{PartiqlShapeBuilder, StructConstraint, StructType};
use partiql_value::{BindingsName, Value};
use partiql_vm::source::{
    BufferStability, CatalogScans, DataSource, DataSourceHandle, DataSourceMetadata, PhysicalType,
    RegisterWriter, ScanId, ScanSource,
};
use partiql_vm::value::{FieldName, FieldShape, RowShape, ValueType, VmGraph};
use partiql_vm::{
    CompilationCatalog, CompilationContext, CompiledPlan, EvaluationMode, ExecutionCatalog,
    ExecutionContext, ExecutionResult, PartiQLVM, PlanCompiler,
};
use std::sync::{Arc, LazyLock};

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

/// Lowers `query` as the VM needs it: with static name resolution, which resolves `g` only if
/// the planner's catalog has it. `g` is typed as an open struct because the type system has no
/// graph type; a name of any type resolves the same way, and a graph match reads `g` as a
/// value. The plan is the one `partiql-eval`'s planner builds with no catalog, as
/// `the_eval_and_vm_plans_match` checks, so the two series time one plan on two engines.
pub fn vm_logical(query: &str) -> LogicalPlan<BindingsOp> {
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
    LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static)
        .lower(&parsed)
        .expect("the query lowers")
}

/// Lowers and compiles `query` for the VM in permissive mode, with `g` a single value.
pub fn vm_plan(query: &str) -> CompiledPlan {
    PlanCompiler::new(&CONTEXT, EvaluationMode::Permissive)
        .compile(&vm_logical(query))
        .expect("the query compiles")
}

/// The one context every plan is compiled in and every VM runs with. A plan names its catalog by an id, which the VM
/// gives to another context once the context that holds it is dropped, so this one is never dropped.
static CONTEXT: LazyLock<CompilationContext> = LazyLock::new(|| {
    let mut context = CompilationContext::new();
    context.add_catalog("default", Arc::new(Names));
    context
});

/// A VM over a `SELECT COUNT(*) AS n` plan, with the register of `n` found once, so a timed
/// run does no more than run the plan.
pub struct CountVm {
    vm: PartiQLVM,
    n: usize,
}

/// A VM over `plan`, reading `graph` as `g`, with a budget of `budget`.
pub fn vm(plan: &CompiledPlan, graph: &Arc<VmGraph>, budget: usize) -> CountVm {
    let (id, _) = CONTEXT.get_catalog("default").expect("the catalog");
    let mut exec = ExecutionContext::new().with_max_graph_bindings(budget);
    exec.add_catalog(id, Box::new(Sources(Arc::clone(graph))));
    let vm = PartiQLVM::new(plan.clone(), &exec).expect("a VM");
    let RowShape::Struct(fields) = vm.shape().row_shape().clone() else {
        panic!("a count row is a struct");
    };
    let [FieldShape {
        name: FieldName::Static(name),
        value: RowShape::Register(n, _),
    }] = fields.as_slice()
    else {
        panic!("a count row has one field in a register");
    };
    assert_eq!(name, "n", "a count row's field is `n`");
    CountVm { vm, n: *n }
}

/// Runs `vm` once. Returns the count of its one `n` row and the work the run used.
pub fn vm_run(vm: &mut CountVm) -> (u64, usize) {
    let ExecutionResult::Query(mut rows) = vm.vm.execute().expect("the run starts");
    let count = {
        let row = rows.next().expect("one row").expect("the query runs");
        let view = row.get_value_view(vm.n).expect("n");
        match view.get_type() {
            ValueType::Integer => {
                u64::try_from(view.get_i64().expect("an integer")).expect("n >= 0")
            }
            other => panic!("a count is an integer, not {other:?}"),
        }
    };
    assert!(rows.next().is_none(), "a count is one row");
    drop(rows);
    // Read after the run has ended
    (count, vm.vm.graph_work_used())
}

struct One;

impl DataSourceMetadata for One {
    fn buffer_stability(&self) -> BufferStability {
        BufferStability::UntilNext
    }

    fn resolve(&self, field: &BindingsName<'_>) -> Option<ScanSource> {
        Some(ScanSource::field(field, PhysicalType::Dynamic))
    }

    fn is_collection(&self) -> bool {
        false
    }
}

/// The catalog the plans compile against, which holds `g` alone.
pub struct Names;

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
