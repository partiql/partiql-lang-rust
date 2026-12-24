//! ORDER BY over a few thousand rows, with one sort key and with three, on the legacy engine and on the VM.
//! Each plan is compiled once, before the timed loop, so an iteration only runs the query.

use std::ops::Deref;
use std::time::Duration;

use criterion::{black_box, criterion_group, criterion_main, Criterion};
use once_cell::sync::Lazy;
use partiql_catalog::catalog::{PartiqlCatalog, PartiqlSharedCatalog, SharedCatalog};
use partiql_catalog::context::SystemContext;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::eval::BasicContext;
use partiql_eval::plan::{EvaluationMode, EvaluatorPlanner};
use partiql_logical::{BindingsOp, LogicalPlan};
use partiql_logical_planner::{LogicalPlanner, VarRefResolution};
use partiql_parser::Parser;
use partiql_value::{tuple, Bag, DateTime, Value};
use partiql_vm::{
    CompilationContext, EvaluationMode as VmMode, ExecutionContext, ExecutionResult, PartiQLVM,
    PlanCompiler,
};

static SHARED_CATALOG: Lazy<PartiqlSharedCatalog> =
    Lazy::new(|| PartiqlCatalog::default().to_shared_catalog());

const ROWS: i64 = 4_000;

/// The sort keys of row `i`: a small integer, a short string and a unique integer.
fn row(i: i64) -> (i64, String, i64) {
    (i * 7_919 % 97, format!("x{}", i % 13), (i * 104_729) % ROWS)
}

/// The rows as table `t`, for the legacy engine.
fn table() -> MapBindings<Value> {
    let rows: Bag = (0..ROWS)
        .map(|i| {
            let (a, b, c) = row(i);
            tuple![("a", a), ("b", b), ("c", c)]
        })
        .collect();
    tuple![("t", rows)].into()
}

/// The rows as a bag literal, for the VM, which reads it with no catalog.
fn literal() -> String {
    let rows: Vec<String> = (0..ROWS)
        .map(|i| {
            let (a, b, c) = row(i);
            format!("{{'a': {a}, 'b': '{b}', 'c': {c}}}")
        })
        .collect();
    format!("<<{}>>", rows.join(", "))
}

fn lower(
    catalog: &dyn SharedCatalog,
    text: &str,
    resolution: VarRefResolution,
) -> LogicalPlan<BindingsOp> {
    let parsed = Parser::default().parse(text).expect("a query");
    LogicalPlanner::with_var_resolution(catalog, resolution)
        .lower(&parsed)
        .expect("a plan")
}

fn bench_order_by(c: &mut Criterion) {
    let catalog: &PartiqlSharedCatalog = SHARED_CATALOG.deref();
    let bindings = table();
    let rows = literal();
    for (name, keys) in [("one key", "t.a"), ("three keys", "t.a, t.b DESC, t.c")] {
        let legacy = lower(
            catalog,
            &format!("SELECT VALUE t.c FROM t AS t ORDER BY {keys}"),
            VarRefResolution::Dynamic,
        );
        let plan = EvaluatorPlanner::new(EvaluationMode::Permissive, catalog)
            .compile(&legacy)
            .expect("a plan");
        let ctx = BasicContext::new(
            bindings.clone(),
            SystemContext {
                now: DateTime::from_system_now_utc(),
            },
        );
        c.bench_function(&format!("order by {name}, legacy"), |b| {
            b.iter(|| black_box(plan.execute(&ctx).expect("a result").result))
        });

        let logical = lower(
            catalog,
            &format!("SELECT VALUE t.c FROM {rows} AS t ORDER BY {keys}"),
            VarRefResolution::Static,
        );
        let compiled = PlanCompiler::new(&CompilationContext::new(), VmMode::Permissive)
            .compile(&logical)
            .expect("a program");
        let context = ExecutionContext::new();
        let mut vm = PartiQLVM::new(compiled, &context).expect("a VM");
        c.bench_function(&format!("order by {name}, vm"), |b| {
            b.iter(|| {
                let ExecutionResult::Query(mut rows) = vm.execute().expect("an execution");
                let mut count = 0usize;
                while let Some(row) = rows.next() {
                    row.expect("a row");
                    count += 1;
                }
                black_box(count)
            })
        });
    }
}

criterion_group! {
    name = eval;
    config = Criterion::default().measurement_time(Duration::new(5, 0));
    targets = bench_order_by
}

criterion_main!(eval);
