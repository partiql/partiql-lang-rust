//! The graph benchmark suite: a pinned power-law graph generator, the queries, and the
//! counts each query must return.
//!
//! `bench_graph.rs` times these queries with criterion. `tests/graph_bench_targets.rs` checks
//! the pinned counts at 10k edges against the oracle and against PartiQL, and the criterion
//! suite checks every count before it times anything.
#![allow(dead_code)]

use std::any::Any;
use std::borrow::Cow;
use std::collections::BTreeMap;

use partiql_catalog::catalog::{PartiqlCatalog, SharedCatalog};
use partiql_catalog::context::{Bindings, SessionContext, SystemContext};
use partiql_eval::env::basic::MapBindings;
use partiql_eval::error::EvaluationError;
use partiql_eval::eval::{BasicContext, EvalContext, EvalPlan, GraphLimitContext, GraphWork};
use partiql_eval::plan::{EvaluationMode, EvaluatorPlanner};
use partiql_logical_planner::LogicalPlanner;
use partiql_parser::Parser;
use partiql_value::{
    tuple, BindingsName, DateTime, EdgeDirection, Graph, GraphBuilder, SimpleGraph, Value,
};

/// The generator's seed.
pub const SEED: u64 = 0x5EED_2026_1216;
/// Nodes per edge: a graph of `E` edges has `E / 10` nodes, so the mean out-degree is 10.
pub const EDGES_PER_NODE: usize = 10;
/// The exponent of the out-degree distribution. Sources are drawn with weight `1 / (i + 1)`
/// for node `i` (Zipf over ranks with exponent 1), which gives degrees a power law with
/// exponent 2. The weights are integers, so the graph is the same on every platform.
pub const DEGREE_EXPONENT: u32 = 2;
/// No node has more than this many outgoing edges.
pub const DEGREE_CAP: u32 = 1_000;
/// The numerator of the integer source weights, `WEIGHT_SCALE / (i + 1)`.
const WEIGHT_SCALE: u64 = 1 << 40;
/// The fraction of nodes with label `A`, in percent. The others have label `B`.
pub const LABEL_A_PERCENT: u64 = 50;
/// Every node and edge has a property `w` in `0..W_RANGE`.
pub const W_RANGE: u64 = 100;
/// The edge label. Every edge has exactly this one label.
pub const EDGE_LABEL: &str = "E";

/// The three graph sizes, in edges.
pub const SCALES: [usize; 3] = [10_000, 100_000, 1_000_000];

/// SplitMix64: a small generator whose output is fixed by its definition, unlike `StdRng`,
/// whose algorithm may change between `rand` releases.
#[derive(Debug, Clone)]
pub struct SplitMix64(u64);

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        SplitMix64(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number in `0..n`, by multiply and shift. `n` must be above 0.
    pub fn below(&mut self, n: u64) -> u64 {
        ((u128::from(self.next_u64()) * u128::from(n)) >> 64) as u64
    }
}

/// A node: its label is `A` or `B`, and its payload is `{id, w}`.
#[derive(Debug, Clone, Copy)]
pub struct NodeRow {
    pub label_a: bool,
    pub w: u64,
}

/// A directed edge with label [`EDGE_LABEL`] and payload `{w}`.
#[derive(Debug, Clone, Copy)]
pub struct EdgeRow {
    pub src: u32,
    pub dst: u32,
    pub w: u64,
}

/// A generated graph: node `i` has id `n{i}` and property `id = i`, and edge `k` has id `e{k}`.
/// Edges are directed, have no self-loops, and may be parallel.
#[derive(Debug, Clone)]
pub struct GenGraph {
    pub nodes: Vec<NodeRow>,
    pub edges: Vec<EdgeRow>,
}

impl GenGraph {
    /// The graph of `edges` edges and `edges / 10` nodes. Nodes draw their label and `w`
    /// first, in id order. Then each edge draws its source by weight, again while the source
    /// already has [`DEGREE_CAP`] edges; its destination uniformly, again while it equals the
    /// source; then its `w`.
    pub fn generate(edges: usize) -> Self {
        let node_count = edges / EDGES_PER_NODE;
        assert!(node_count >= 2, "a graph needs at least 2 nodes");
        assert!(
            node_count as u64 * u64::from(DEGREE_CAP) >= edges as u64,
            "the degree cap leaves room for every edge"
        );
        let mut rng = SplitMix64::new(SEED);
        let nodes: Vec<NodeRow> = (0..node_count)
            .map(|_| NodeRow {
                label_a: rng.below(100) < LABEL_A_PERCENT,
                w: rng.below(W_RANGE),
            })
            .collect();

        // cumulative[i] is the sum of the weights of nodes 0..=i.
        let mut cumulative = Vec::with_capacity(node_count);
        let mut total = 0u64;
        for i in 0..node_count as u64 {
            total += WEIGHT_SCALE / (i + 1);
            cumulative.push(total);
        }
        let mut out_degree = vec![0u32; node_count];
        let n = node_count as u64;
        let rows = (0..edges)
            .map(|_| {
                let src = loop {
                    let r = rng.below(total);
                    let i = cumulative.partition_point(|&c| c <= r);
                    if out_degree[i] < DEGREE_CAP {
                        break i;
                    }
                };
                out_degree[src] += 1;
                let dst = loop {
                    let d = rng.below(n) as usize;
                    if d != src {
                        break d;
                    }
                };
                EdgeRow {
                    src: src as u32,
                    dst: dst as u32,
                    w: rng.below(W_RANGE),
                }
            })
            .collect();
        GenGraph { nodes, edges: rows }
    }

    /// The out-degree of each node.
    pub fn out_degrees(&self) -> Vec<u64> {
        let mut out = vec![0u64; self.nodes.len()];
        for e in &self.edges {
            out[e.src as usize] += 1;
        }
        out
    }

    /// The in-degree of each node.
    pub fn in_degrees(&self) -> Vec<u64> {
        let mut inn = vec![0u64; self.nodes.len()];
        for e in &self.edges {
            inn[e.dst as usize] += 1;
        }
        inn
    }

    /// The outgoing edges of each node, as edge indexes.
    pub fn adjacency(&self) -> Vec<Vec<u32>> {
        let mut adj = vec![vec![]; self.nodes.len()];
        for (k, e) in self.edges.iter().enumerate() {
            adj[e.src as usize].push(k as u32);
        }
        adj
    }

    /// The start nodes: the lowest id with the median out-degree, and the lowest id with the
    /// largest.
    pub fn starts(&self) -> Starts {
        let out = self.out_degrees();
        let mut sorted = out.clone();
        sorted.sort_unstable();
        let median_degree = sorted[sorted.len() / 2];
        let max_degree = sorted[sorted.len() - 1];
        let position = |d: u64| out.iter().position(|&x| x == d).expect("a node") as u64;
        Starts {
            median: position(median_degree),
            max: position(max_degree),
        }
    }

    /// The graph as a PartiQL value.
    pub fn to_value(&self) -> Value {
        Value::from(Graph::from(self.to_simple_graph()))
    }

    /// The graph as a [`SimpleGraph`].
    pub fn to_simple_graph(&self) -> SimpleGraph {
        self.to_builder()
            .build()
            .expect("a generated graph is valid")
    }

    /// A [`GraphBuilder`] with every node and edge of the graph added.
    pub fn to_builder(&self) -> GraphBuilder {
        let mut g = GraphBuilder::new();
        for (i, node) in self.nodes.iter().enumerate() {
            let label = if node.label_a { "A" } else { "B" };
            let payload = tuple![("id", i as i64), ("w", node.w as i64)];
            g = g.node(format!("n{i}"), [label], Some(Value::from(payload)));
        }
        for (k, e) in self.edges.iter().enumerate() {
            g = g.edge(
                format!("e{k}"),
                format!("n{}", e.src),
                format!("n{}", e.dst),
                [EDGE_LABEL],
                Some(Value::from(tuple![("w", e.w as i64)])),
                EdgeDirection::Directed,
            );
        }
        g
    }
}

/// The nodes that single-start queries start from.
#[derive(Debug, Clone, Copy)]
pub struct Starts {
    pub median: u64,
    pub max: u64,
}

/// Where a query starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// Every node.
    All,
    /// The median-degree node.
    Median,
    /// The maximum-degree node.
    Max,
}

impl Start {
    pub fn name(self) -> &'static str {
        match self {
            Start::All => "all",
            Start::Median => "median",
            Start::Max => "max",
        }
    }

    pub fn node(self, starts: Starts) -> Option<u64> {
        match self {
            Start::All => None,
            Start::Median => Some(starts.median),
            Start::Max => Some(starts.max),
        }
    }
}

/// The benchmark queries that run on `partiql-eval` today. Each is a `COUNT(*)` over one
/// `GRAPH_TABLE`, so every engine returns one number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Query {
    /// B1: one-hop count from one node.
    OneHop,
    /// B2: two-hop count from one node.
    TwoHop,
    /// B3: two-hop count over all nodes.
    TwoHopAll,
    /// B4: B3 with a label and a property WHERE on the middle node.
    TwoHopAllFiltered,
    /// B5: `{1,3}` count from one node, WALK.
    Walk1To3,
    /// B5: `{1,3}` count from one node, TRAIL.
    Trail1To3,
    /// B8: B2 with the start found by `ELEMENT_ID`.
    TwoHopElementId,
}

impl Query {
    pub const ALL: [Query; 7] = [
        Query::OneHop,
        Query::TwoHop,
        Query::TwoHopAll,
        Query::TwoHopAllFiltered,
        Query::Walk1To3,
        Query::Trail1To3,
        Query::TwoHopElementId,
    ];

    /// The name used by the criterion suite.
    pub fn name(self) -> &'static str {
        match self {
            Query::OneHop => "b1_one_hop",
            Query::TwoHop => "b2_two_hop",
            Query::TwoHopAll => "b3_two_hop_all",
            Query::TwoHopAllFiltered => "b4_two_hop_all_filtered",
            Query::Walk1To3 => "b5_walk_1_3",
            Query::Trail1To3 => "b5_trail_1_3",
            Query::TwoHopElementId => "b8_two_hop_element_id",
        }
    }

    pub fn from_name(name: &str) -> Option<Query> {
        Query::ALL.into_iter().find(|q| q.name() == name)
    }

    /// The start nodes this query runs from.
    pub fn starts(self) -> &'static [Start] {
        match self {
            Query::TwoHopAll | Query::TwoHopAllFiltered => &[Start::All],
            _ => &[Start::Median, Start::Max],
        }
    }

    /// The PartiQL text, with `g` bound to the graph.
    pub fn partiql(self, start: Option<u64>) -> String {
        let s = start.unwrap_or(0);
        let pattern = match self {
            Query::OneHop => format!("(a WHERE a.id = {s}) -[:E]-> (b)"),
            Query::TwoHop => format!("(a WHERE a.id = {s}) -[:E]-> (m) -[:E]-> (b)"),
            Query::TwoHopAll => "(a) -[:E]-> (m) -[:E]-> (b)".to_string(),
            Query::TwoHopAllFiltered => "(a) -[:E]-> (m:A WHERE m.w < 50) -[:E]-> (b)".to_string(),
            Query::Walk1To3 => format!("WALK (a WHERE a.id = {s}) -[:E]->{{1,3}} (b)"),
            Query::Trail1To3 => format!("TRAIL (a WHERE a.id = {s}) -[:E]->{{1,3}} (b)"),
            Query::TwoHopElementId => {
                format!("(a WHERE ELEMENT_ID(a) = 'n{s}') -[:E]-> (m) -[:E]-> (b)")
            }
        };
        format!("SELECT COUNT(*) AS n FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (1 AS k)) AS r")
    }

    /// The count, from plain loops over the edge list: the oracle the pinned counts are
    /// checked against.
    pub fn oracle(self, graph: &GenGraph, start: Option<u64>) -> u64 {
        let out = graph.out_degrees();
        let adj = graph.adjacency();
        let s = start.unwrap_or(0) as usize;
        match self {
            Query::OneHop => out[s],
            Query::TwoHop | Query::TwoHopElementId => adj[s]
                .iter()
                .map(|&k| out[graph.edges[k as usize].dst as usize])
                .sum(),
            Query::TwoHopAll | Query::TwoHopAllFiltered => {
                let inn = graph.in_degrees();
                let keep = |m: usize| {
                    self == Query::TwoHopAll || (graph.nodes[m].label_a && graph.nodes[m].w < 50)
                };
                (0..graph.nodes.len())
                    .filter(|&m| keep(m))
                    .map(|m| inn[m] * out[m])
                    .sum()
            }
            Query::Walk1To3 => {
                // Walks of length 1 to 3, by the number of walks ending at each node.
                let mut frontier = BTreeMap::from([(s, 1u64)]);
                let mut total = 0;
                for _ in 0..3 {
                    let mut next = BTreeMap::new();
                    for (&node, &walks) in &frontier {
                        for &k in &adj[node] {
                            *next
                                .entry(graph.edges[k as usize].dst as usize)
                                .or_insert(0) += walks;
                        }
                    }
                    total += next.values().sum::<u64>();
                    frontier = next;
                }
                total
            }
            Query::Trail1To3 => {
                // Paths of 1 to 3 edges with no edge twice.
                let mut total = 0;
                for &e1 in &adj[s] {
                    total += 1;
                    let n1 = graph.edges[e1 as usize].dst as usize;
                    for &e2 in &adj[n1] {
                        if e2 == e1 {
                            continue;
                        }
                        total += 1;
                        let n2 = graph.edges[e2 as usize].dst as usize;
                        total += adj[n2].iter().filter(|&&e3| e3 != e1 && e3 != e2).count() as u64;
                    }
                }
                total
            }
        }
    }
}

/// One query at one scale from one start: the pinned count and the work budget it runs with.
#[derive(Debug, Clone, Copy)]
pub struct Target {
    pub edges: usize,
    pub query: Query,
    pub start: Start,
    /// The count every engine must return.
    pub expected: u64,
    /// The `max_graph_bindings` the query runs with, above the work it uses.
    pub budget: usize,
}

use Query as Q;
use Start as S;

/// Every target, with its pinned count and budget. Each count equals [`Query::oracle`]. Each
/// budget is a round number at least twice the work PartiQL used when the table was made, and
/// at least the default of 1,000,000.
pub const TARGETS: &[Target] = &[
    t(10_000, Q::OneHop, S::Median, 3, 1_000_000),
    t(10_000, Q::OneHop, S::Max, 1_000, 1_000_000),
    t(10_000, Q::TwoHop, S::Median, 26, 1_000_000),
    t(10_000, Q::TwoHop, S::Max, 7_827, 1_000_000),
    t(10_000, Q::TwoHopAll, S::All, 103_231, 1_000_000),
    t(10_000, Q::TwoHopAllFiltered, S::All, 25_313, 1_000_000),
    t(10_000, Q::Walk1To3, S::Median, 156, 1_000_000),
    t(10_000, Q::Walk1To3, S::Max, 95_095, 1_000_000),
    t(10_000, Q::Trail1To3, S::Median, 156, 1_000_000),
    t(10_000, Q::Trail1To3, S::Max, 95_078, 1_000_000),
    t(10_000, Q::TwoHopElementId, S::Median, 26, 1_000_000),
    t(10_000, Q::TwoHopElementId, S::Max, 7_827, 1_000_000),
    t(100_000, Q::OneHop, S::Median, 3, 1_000_000),
    t(100_000, Q::OneHop, S::Max, 1_000, 1_000_000),
    t(100_000, Q::TwoHop, S::Median, 5, 1_000_000),
    t(100_000, Q::TwoHop, S::Max, 7_974, 1_000_000),
    t(100_000, Q::TwoHopAll, S::All, 994_072, 10_000_000),
    t(100_000, Q::TwoHopAllFiltered, S::All, 244_184, 5_000_000),
    t(100_000, Q::Walk1To3, S::Median, 21, 1_000_000),
    t(100_000, Q::Walk1To3, S::Max, 82_191, 1_000_000),
    t(100_000, Q::Trail1To3, S::Median, 21, 1_000_000),
    t(100_000, Q::Trail1To3, S::Max, 82_190, 1_000_000),
    t(100_000, Q::TwoHopElementId, S::Median, 5, 1_000_000),
    t(100_000, Q::TwoHopElementId, S::Max, 7_974, 1_000_000),
    t(1_000_000, Q::OneHop, S::Median, 3, 1_000_000),
    t(1_000_000, Q::OneHop, S::Max, 1_000, 1_000_000),
    t(1_000_000, Q::TwoHop, S::Median, 4, 1_000_000),
    t(1_000_000, Q::TwoHop, S::Max, 11_669, 1_000_000),
    t(1_000_000, Q::TwoHopAll, S::All, 9_966_182, 100_000_000),
    t(
        1_000_000,
        Q::TwoHopAllFiltered,
        S::All,
        2_450_559,
        50_000_000,
    ),
    t(1_000_000, Q::Walk1To3, S::Median, 55, 1_000_000),
    t(1_000_000, Q::Walk1To3, S::Max, 129_806, 1_000_000),
    t(1_000_000, Q::Trail1To3, S::Median, 55, 1_000_000),
    t(1_000_000, Q::Trail1To3, S::Max, 129_806, 1_000_000),
    t(1_000_000, Q::TwoHopElementId, S::Median, 4, 1_000_000),
    t(1_000_000, Q::TwoHopElementId, S::Max, 11_669, 1_000_000),
];

/// A [`Target`] row of [`TARGETS`].
const fn t(edges: usize, query: Query, start: Start, expected: u64, budget: usize) -> Target {
    Target {
        edges,
        query,
        start,
        expected,
        budget,
    }
}

/// The pinned target for `edges`, `query` and `start`.
pub fn target(edges: usize, query: Query, start: Start) -> Target {
    *TARGETS
        .iter()
        .find(|t| t.edges == edges && t.query == query && t.start == start)
        .unwrap_or_else(|| panic!("no target for {edges} {} {}", query.name(), start.name()))
}

/// Lowers and plans `query` in permissive mode.
pub fn plan(query: &str) -> EvalPlan {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let logical = lower(&catalog, query);
    EvaluatorPlanner::new(EvaluationMode::Permissive, &catalog)
        .compile(&logical)
        .expect("the query plans")
}

/// Lowers `query` as [`plan`] does, with no catalog.
pub fn logical(query: &str) -> partiql_logical::LogicalPlan<partiql_logical::BindingsOp> {
    lower(&PartiqlCatalog::default().to_shared_catalog(), query)
}

fn lower(
    catalog: &dyn SharedCatalog,
    query: &str,
) -> partiql_logical::LogicalPlan<partiql_logical::BindingsOp> {
    let parsed = Parser::default().parse(query).expect("the query parses");
    LogicalPlanner::new(catalog)
        .lower(&parsed)
        .expect("the query lowers")
}

/// The bindings of a query over `graph`: `g` is the graph. Cloning them shares the graph, so
/// a plan run again over the clone finds the index it built.
pub fn bindings(graph: &Value) -> MapBindings<Value> {
    MapBindings::from(tuple![("g", graph.clone())])
}

/// Runs `plan` with a budget of `budget`. Returns the count and the work used.
pub fn run(plan: &EvalPlan, bindings: MapBindings<Value>, budget: usize) -> (u64, usize) {
    let sys = SystemContext {
        now: DateTime::from_system_now_utc(),
    };
    let ctx = WorkContext {
        inner: BasicContext::new(bindings, sys).with_max_graph_bindings(budget),
        work: GraphWork::new(budget),
    };
    let out = plan
        .execute(&ctx)
        .unwrap_or_else(|e| panic!("the query fails: {:?}", e.errors));
    (count_of(&out.result), ctx.work.used())
}

/// The `n` of the one row of a `SELECT COUNT(*) AS n` result.
fn count_of(result: &Value) -> u64 {
    let Value::Bag(bag) = result else {
        panic!("a count query returns a bag, not {result}");
    };
    let row = bag.iter().next().expect("one row");
    let Value::Tuple(row) = row else {
        panic!("a count row is a tuple, not {row}");
    };
    match row.get(&BindingsName::CaseSensitive(Cow::Borrowed("n"))) {
        Some(Value::Integer(n)) => u64::try_from(*n).expect("a count is not negative"),
        other => panic!("the count is not an integer: {other:?}"),
    }
}

/// A context that owns the query's [`GraphWork`], so the caller can read the work used.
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
    fn session_binding<'a>(&'a self, name: &BindingsName<'_>) -> Option<Cow<'a, Value>> {
        self.inner.session_binding(name)
    }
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

pub mod search;
pub mod vm;
