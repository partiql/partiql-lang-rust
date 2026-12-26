//! ORDER BY and IN over a few thousand rows, on the legacy engine and on the VM: a sort by one key and by three,
//! and IN with short and long lists of literals, and with a list that each row makes.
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

/// Benchmarks `SELECT VALUE t.c FROM t` with the clauses `rest`, on both engines.
fn bench_query(
    c: &mut Criterion,
    name: &str,
    bindings: &MapBindings<Value>,
    rows: &str,
    rest: &str,
) {
    let catalog: &PartiqlSharedCatalog = SHARED_CATALOG.deref();
    let legacy = lower(
        catalog,
        &format!("SELECT VALUE t.c FROM t AS t {rest}"),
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
    c.bench_function(&format!("{name}, legacy"), |b| {
        b.iter(|| black_box(plan.execute(&ctx).expect("a result").result))
    });

    let logical = lower(
        catalog,
        &format!("SELECT VALUE t.c FROM {rows} AS t {rest}"),
        VarRefResolution::Static,
    );
    let compiled = PlanCompiler::new(&CompilationContext::new(), VmMode::Permissive)
        .compile(&logical)
        .expect("a program");
    let context = ExecutionContext::new();
    let mut vm = PartiQLVM::new(compiled, &context).expect("a VM");
    c.bench_function(&format!("{name}, vm"), |b| {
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

fn bench_order_by(c: &mut Criterion) {
    let (bindings, rows) = (table(), literal());
    for (name, keys) in [("one key", "t.a"), ("three keys", "t.a, t.b DESC, t.c")] {
        let name = format!("order by {name}");
        bench_query(c, &name, &bindings, &rows, &format!("ORDER BY {keys}"));
    }
}

/// No row's `t.a` or `t.b` is in the lists, so a search reads all of a list.
fn bench_in(c: &mut Criterion) {
    let (bindings, rows) = (table(), literal());
    let integers = |n: i64| {
        (100..100 + n)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let strings = |n: i64| {
        (100..100 + n)
            .map(|i| format!("'x{i}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    for (name, test) in [
        ("3 integers", format!("t.a IN ({})", integers(3))),
        ("10 integers", format!("t.a IN ({})", integers(10))),
        ("1000 integers", format!("t.a IN ({})", integers(1_000))),
        ("10 strings", format!("t.b IN ({})", strings(10))),
        ("1000 strings", format!("t.b IN ({})", strings(1_000))),
        (
            "100 values of the row",
            format!("t.a IN ({}, t.c + 100000)", integers(99)),
        ),
    ] {
        bench_query(
            c,
            &format!("in {name}"),
            &bindings,
            &rows,
            &format!("WHERE {test}"),
        );
    }
}

criterion_group! {
    name = eval;
    config = Criterion::default().measurement_time(Duration::new(5, 0));
    targets = bench_order_by, bench_in
}

criterion_main!(eval);
