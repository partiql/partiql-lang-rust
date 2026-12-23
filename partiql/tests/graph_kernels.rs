//! Proven kernels for node WHERE clauses, checked against the evaluator.
//!
//! A node WHERE that compares its node's properties with integer or string literals, or tests
//! its labels, runs as a typed kernel over a graph value where the graph's shape proves it
//! cannot fail. Each case runs such a WHERE against two references, each always equal to the
//! WHERE's own value and raising no error:
//!
//! - `AND ELEMENT_ID(v) IS NOT NULL` has no kernel, but the per-node table and the two-step count
//!   still apply to it, so the plan is the same apart from the kernel. Results, recorded errors
//!   and work must be equal at several budgets.
//! - `AND x.t = 1`, where `x` is a row of the enclosing query with `t` equal to 1, gets neither a
//!   kernel nor the per-node table: it is evaluated as written at every test. It is not counted
//!   per middle node either, so its work differs where the kernel's pattern is, and only the
//!   results and recorded errors with no budget must be equal.
//!
//! The graphs are random, some proven and some not, and every case runs in both modes.

mod vm_runner;

use std::any::Any;
use std::borrow::Cow;

use partiql_catalog::catalog::{PartiqlCatalog, SharedCatalog};
use partiql_catalog::context::{Bindings, SessionContext, SystemContext};
use partiql_eval::env::basic::MapBindings;
use partiql_eval::error::EvaluationError;
use partiql_eval::eval::{BasicContext, EvalContext, GraphLimitContext, GraphWork};
use partiql_eval::plan::{EvaluationMode, EvaluatorPlanner};
use partiql_logical_planner::LogicalPlanner;
use partiql_parser::Parser;
use partiql_value::{tuple, BindingsName, DateTime, EdgeDirection, Graph, GraphBuilder, Value};

/// A context whose query counts its graph work, so a test can read the work used.
#[derive(Debug)]
struct WorkContext<'a> {
    inner: GraphLimitContext<BasicContext<'a>>,
    work: GraphWork,
}

impl SessionContext for WorkContext<'_> {
    fn system_context(&self) -> &SystemContext {
        self.inner.system_context()
    }
    fn user_context(&self, name: &str) -> Option<&dyn Any> {
        self.inner.user_context(name)
    }
}

impl Bindings<Value> for WorkContext<'_> {
    fn get<'b>(&'b self, name: &BindingsName<'_>) -> Option<Cow<'b, Value>> {
        self.inner.get(name)
    }
}

impl EvalContext for WorkContext<'_> {
    fn add_error(&self, error: EvaluationError) {
        self.inner.add_error(error);
    }
    fn has_errors(&self) -> bool {
        self.inner.has_errors()
    }
    fn errors(&self) -> Vec<EvaluationError> {
        self.inner.errors()
    }
    fn has_fatal_error(&self) -> bool {
        self.inner.has_fatal_error()
    }
    fn max_graph_bindings(&self) -> usize {
        self.work.limit()
    }
    fn graph_work(&self) -> Option<&GraphWork> {
        Some(&self.work)
    }
}

/// A graph of `nodes` nodes and `edges` directed `E` edges from the seed `seed`. `shape` picks
/// the payloads: 0, every node `{w: int, s: string}`; 1, the same but some nodes lack `w`; 2,
/// clean `A` nodes and odd `B` nodes (no payload, a NULL `w`, a string `w` or a decimal `w`);
/// 3, values of every kind anywhere; 4, keys that differ only by case: an integer `W` before the
/// integer `w`, and on some nodes only a string `W`.
fn graph(seed: u64, nodes: usize, edges: usize, shape: u64) -> Value {
    let mut x = seed;
    let mut next = move || {
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let words = ["abc", "k", "m", "x", "zz", ""];
    let mut g = GraphBuilder::new();
    for i in 0..nodes {
        let a = next().is_multiple_of(2);
        let w = (next() % 100) as i64;
        let s = words[(next() % words.len() as u64) as usize];
        let clean = Some(Value::from(tuple![("w", w), ("s", s)]));
        let odd = match next() % 5 {
            0 => None,
            1 => Some(Value::from(tuple![("s", s)])),
            2 => Some(Value::from(tuple![("w", Value::Null), ("s", s)])),
            3 => Some(Value::from(tuple![("w", "7"), ("s", w)])),
            _ => Some(Value::from(tuple![
                ("w", Value::from(rust_decimal::Decimal::new(w, 1))),
                ("s", s)
            ])),
        };
        let payload = match shape {
            0 => clean,
            1 if next() % 4 == 0 => Some(Value::from(tuple![("s", s)])),
            1 => clean,
            2 if a => clean,
            2 => odd,
            3 if next() % 3 == 0 => odd,
            3 => clean,
            _ if next() % 4 == 0 => Some(Value::from(tuple![("W", s), ("s", s)])),
            _ => Some(Value::from(tuple![("W", w / 2), ("w", w), ("s", s)])),
        };
        let labels: &[&str] = if a { &["A"] } else { &["B"] };
        g = g.node(format!("n{i}"), labels.iter().copied(), payload);
    }
    for k in 0..edges {
        let src = (next() % nodes as u64) as usize;
        let dst = (next() % nodes as u64) as usize;
        g = g.edge(
            format!("e{k}"),
            format!("n{src}"),
            format!("n{dst}"),
            ["E"],
            None,
            EdgeDirection::Directed,
        );
    }
    Value::from(Graph::from(g.build().expect("graph")))
}

fn plan(query: &str, strict: bool) -> partiql_eval::eval::EvalPlan {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = Parser::default().parse(query).expect("parse");
    let logical = LogicalPlanner::new(&catalog as &dyn SharedCatalog)
        .lower(&parsed)
        .expect("lower");
    let mode = if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    };
    EvaluatorPlanner::new(mode, &catalog)
        .compile(&logical)
        .expect("plan")
}

/// The result or the recorded errors of `query` over `g` with at most `limit` units of graph
/// work, and the work it used.
fn outcome(
    query: &str,
    strict: bool,
    g: &Value,
    limit: usize,
) -> (Result<Value, Vec<String>>, usize) {
    let plan = plan(query, strict);
    let sys = SystemContext {
        now: DateTime::from_system_now_utc(),
    };
    let bindings = MapBindings::from(tuple![("g", g.clone())]);
    let ctx = WorkContext {
        inner: BasicContext::new(bindings, sys).with_max_graph_bindings(limit),
        work: GraphWork::new(limit),
    };
    let result = plan
        .execute(&ctx)
        .map(|e| e.result)
        .map_err(|e| e.errors.iter().map(|e| format!("{e:?}")).collect());
    // The VM has no kernels, and must give the same rows and work as partiql-eval with them
    let vm = vm_runner::run_vm(g, strict, limit, query);
    match (&result, &vm.result) {
        // partiql-eval gives NULL for `MISSING OR TRUE`, which is TRUE (PartiQL and SQL's
        // three-valued logic), and the VM gives TRUE: a gap of partiql-eval that is not about
        // graphs, so a WHERE with OR may keep other rows, and spend other work
        _ if query.contains(" OR ") => {}
        (Ok(rows), Ok(vm_rows)) => {
            assert_eq!(
                rows, vm_rows,
                "the VM's rows for `{query}` at limit {limit}"
            );
            assert_eq!(
                ctx.work.used(),
                vm.used,
                "the VM's work for `{query}` at limit {limit}"
            );
        }
        (Err(_), Err(_)) => {}
        (eval, vm) => {
            panic!("`{query}` (strict: {strict}, limit {limit}): eval {eval:?}, VM {vm:?}")
        }
    }
    (result, ctx.work.used())
}

/// WHEREs with a kernel, over the variable `v`.
const WHERES: &[&str] = &[
    "v.w < 50",
    "50 >= v.w",
    "v.w = 7",
    "v.w <> 3 AND v.s < 'k'",
    "NOT (v.w > 20) OR v IS LABELED B",
    "v.s = 'abc'",
    "v.s >= 'm'",
    "TRUE AND v.w > 90",
    "v IS LABELED A AND (v.w <= 10 OR v.s = '')",
    // A case-sensitive key, and a label the graph does not have.
    "v.\"w\" < 50",
    "v.\"W\" < 25",
    "v IS LABELED Nope OR v.w > 30",
];

/// Patterns with a node WHERE `{w}` on the variable it names, factored and not.
const PATTERNS: &[(&str, &str)] = &[
    ("(a) -[:E]-> (m:A WHERE {w}) -[:E]-> (b)", "m"),
    ("(a) -[:E]-> (m WHERE {w}) -[:E]-> (b)", "m"),
    ("(a:B) -[:E]-> (m WHERE {w}) -[:E]-> (b)", "m"),
    ("(m:A WHERE {w}) -[:E]-> (b)", "m"),
    ("WALK (a) -[:E]->{1,2} (b:A WHERE {w})", "b"),
    // The head's WHERE raises an error in strict mode on graphs with odd payloads while the
    // kernel is proven, so this checks that no kernel runs once the query holds an error.
    ("(a WHERE a.w < 5) -[:E]-> (m:A WHERE {w}) -[:E]-> (b)", "m"),
];

#[test]
fn a_proven_kernel_gives_what_the_evaluator_gives() {
    let graphs: Vec<Value> = (0..10u64)
        .map(|i| graph(0x5EED + i, 24 + 3 * i as usize, 70, i % 5))
        .collect();
    for g in &graphs {
        for (pattern, var) in PATTERNS {
            for w in WHERES {
                let w = w
                    .replace("v.", &format!("{var}."))
                    .replace("v IS", &format!("{var} IS"));
                let kernel = pattern.replace("{w}", &w);
                let reference =
                    pattern.replace("{w}", &format!("({w}) AND ELEMENT_ID({var}) IS NOT NULL"));
                let plain = pattern.replace("{w}", &format!("({w}) AND x.t = 1"));
                for columns in ["1 AS k", "ELEMENT_ID(b) || '' AS r"] {
                    let query = |p: &str| {
                        format!(
                            "SELECT x.t, (SELECT COUNT(*) AS n FROM GRAPH_TABLE (g MATCH {p} \
                             COLUMNS ({columns})) AS r) AS c FROM <<{{'t': 1}}>> AS x"
                        )
                    };
                    let (kernel, reference, plain) =
                        (query(&kernel), query(&reference), query(&plain));
                    for strict in [false, true] {
                        assert_eq!(
                            outcome(&kernel, strict, g, usize::MAX).0,
                            outcome(&plain, strict, g, usize::MAX).0,
                            "strict {strict}:\n  {kernel}\n  {plain}"
                        );
                        let (_, used) = outcome(&reference, strict, g, usize::MAX);
                        let limits = [
                            0,
                            1,
                            used / 3,
                            used / 2,
                            used.saturating_sub(1),
                            used,
                            used + 1,
                            usize::MAX,
                        ];
                        for limit in limits {
                            assert_eq!(
                                outcome(&kernel, strict, g, limit),
                                outcome(&reference, strict, g, limit),
                                "strict {strict} at limit {limit}:\n  {kernel}\n  {reference}"
                            );
                        }
                    }
                }
            }
        }
    }
}
