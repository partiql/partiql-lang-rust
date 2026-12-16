use crate::eval::graph::engine::{GraphEngine, Stop};
use crate::eval::graph::result::{GraphElement, PathPatternBinding, PathPatternNodes};
use partiql_logical::graph::bind_name::BindNameExt;

use crate::eval::graph::plan::{
    BindSpec, NodeMatch, PathMode, PathPatternMatch, TripleStepMatch, ValueFilter,
};
use crate::eval::graph::string_graph::StringGraphTypes;
use crate::eval::graph::types::GraphTypes;
use crate::eval::EvalContext;
use indexmap::IndexSet;
use partiql_value::{Bag, Tuple, Value};
use rustc_hash::FxBuildHasher;
use std::marker::PhantomData;

type FxIndexSet<T> = IndexSet<T, FxBuildHasher>;

/// An evaluator for [`PathPatternMatch`]s over a graph.
pub struct GraphEvaluator<GT: GraphTypes, G: GraphEngine<GT>> {
    graph: G,
    phantom: PhantomData<GT>,
}

impl<GT: GraphTypes, G: GraphEngine<GT>> GraphEvaluator<GT, G> {
    pub fn new(graph: G) -> Self {
        Self {
            graph,
            phantom: PhantomData,
        }
    }

    /// Matches `matcher` and returns one tuple per match, from each named variable to its
    /// payload. A variable whose element has no payload, or a `MISSING` one, is left out.
    pub fn eval(
        &self,
        matcher: &PathPatternMatch<StringGraphTypes>,
        ctx: &dyn EvalContext,
    ) -> Value {
        self.eval_rows(matcher, ctx, |named| {
            let kvs: Tuple = named
                .iter()
                .filter_map(|(name, elt)| {
                    let value = match elt {
                        GraphElement::Node(n) => self.graph.node(n),
                        GraphElement::Edge(e) => self.graph.edge(e),
                    };
                    match value {
                        None | Some(Value::Missing) => None,
                        Some(v) => Some((*name, v.clone())),
                    }
                })
                .collect();
            Value::from(kvs)
        })
    }

    /// Matches `matcher` and returns a bag of one row per match. `row` builds each row from the
    /// match's named variables and their elements, in the order the pattern declares them.
    pub fn eval_rows<F>(
        &self,
        matcher: &PathPatternMatch<StringGraphTypes>,
        ctx: &dyn EvalContext,
        mut row: F,
    ) -> Value
    where
        F: FnMut(&[(&str, GraphElement<'_, GT>)]) -> Value,
    {
        // encode plan
        let matcher = self.graph.convert_pathpattern_match(matcher);
        // query for path bindings
        let Ok(bindings) = self.eval_path_pattern(matcher, ctx) else {
            // The engine has recorded why it stopped.
            return Value::Missing;
        };

        // decode binders to tuple keys for result tuples
        let keys: Vec<BindSpec<StringGraphTypes>> = bindings
            .binders
            .into_iter()
            .map(|b| self.graph.convert_binder(&b))
            .collect();

        let mut results = Vec::with_capacity(bindings.bindings.len());
        for path in &bindings.bindings {
            debug_assert_eq!(keys.len(), path.len());
            let mut named: Vec<(&str, GraphElement<'_, GT>)> = Vec::with_capacity(keys.len());
            for (key, elt) in keys.iter().zip(path.iter()) {
                // remove anonymous bindings, and keep only the first of each binding name
                if !key.0.is_anon() && named.iter().all(|(name, _)| *name != key.0) {
                    named.push((key.0.as_str(), elt));
                }
            }
            results.push(row(&named));
        }

        Value::from(Bag::from(results))
    }

    /// The bindings of a path pattern: a node, or a series of steps.
    fn eval_path_pattern(
        &self,
        matcher: PathPatternMatch<GT>,
        ctx: &dyn EvalContext,
    ) -> Result<PathPatternBinding<GT>, Stop> {
        match matcher {
            PathPatternMatch::Node(n) => {
                let binding = self.graph.heads(&n, ctx)?;
                Ok(PathPatternBinding {
                    binders: vec![n.binder],
                    bindings: binding
                        .into_iter()
                        .map(|head| PathPatternNodes { head, tail: vec![] })
                        .collect(),
                })
            }
            PathPatternMatch::Match(m) => {
                let mode = m.path_mode;
                self.eval_series(vec![m], vec![], mode, ctx)
            }
            PathPatternMatch::Concat(parts, filter, path_mode) => {
                // Each part is a series of steps that starts where the one before it ends;
                // together they are one path.
                let mut steps = vec![];
                let mut filters = vec![filter];
                flatten_series(parts, &mut steps, &mut filters);
                self.eval_series(steps, filters, path_mode, ctx)
            }
        }
    }

    /// Matches a path of `steps`, each starting at the node the one before it ends at. The
    /// path starts at every node that matches the first step's left-hand node, and each step
    /// extends every path so far from its last node, through the graph's adjacency index.
    /// `filters` then apply to each whole path.
    fn eval_series(
        &self,
        steps: Vec<TripleStepMatch<GT>>,
        filters: Vec<ValueFilter>,
        path_mode: PathMode,
        ctx: &dyn EvalContext,
    ) -> Result<PathPatternBinding<GT>, Stop> {
        let Some(first) = steps.first() else {
            return Ok(PathPatternBinding {
                binders: vec![],
                bindings: Default::default(),
            });
        };
        let head = NodeMatch {
            binder: first.binders.0.clone(),
            spec: first.spec.triple.lhs.clone(),
        };
        let mut binders = vec![head.binder.clone()];
        for step in &steps {
            binders.push(step.binders.1.clone());
            binders.push(step.binders.2.clone());
        }
        // For each position, the first earlier position with the same named binder: a variable
        // declared twice binds one element.
        let earlier: Vec<Option<usize>> = binders
            .iter()
            .enumerate()
            .map(|(i, b)| {
                // Anonymous binders are fresh names, so they never repeat.
                binders[..i].iter().position(|x| x == b)
            })
            .collect();

        let mut paths: Vec<PathPatternNodes<GT>> = self
            .graph
            .heads(&head, ctx)?
            .into_iter()
            .map(|head| PathPatternNodes { head, tail: vec![] })
            .collect();
        let last_step = steps.len() - 1;
        for (k, step) in steps.iter().enumerate() {
            let (edge_pos, node_pos) = (2 * k + 1, 2 * k + 2);
            let mut extended = vec![];
            for path in &paths {
                let from = path.tail.last().map(|(_, n)| n).unwrap_or(&path.head);
                for (e, n) in self.graph.expand(from, step, ctx)? {
                    let elements = || path.iter();
                    let same = |pos: Option<usize>, elt: GraphElement<'_, GT>| match pos {
                        Some(p) => elements().nth(p).is_some_and(|x| x == elt),
                        None => true,
                    };
                    if !same(earlier[edge_pos], GraphElement::Edge(&e))
                        || !same(earlier[node_pos], GraphElement::Node(&n))
                    {
                        continue;
                    }
                    let allowed = match path_mode {
                        PathMode::Walk => true,
                        // No repeated edges.
                        PathMode::Trail => path.tail.iter().all(|(pe, _)| *pe != e),
                        // No repeated nodes.
                        PathMode::Acyclic => !path.nodes().any(|pn| *pn == n),
                        // No repeated nodes, except that the last may be the first.
                        PathMode::Simple => {
                            !path.nodes().any(|pn| *pn == n)
                                || (k == last_step
                                    && path.head == n
                                    && !path.tail.iter().any(|(_, tn)| *tn == n))
                        }
                    };
                    if !allowed {
                        continue;
                    }
                    self.graph.charge(1)?;
                    let mut tail = path.tail.clone();
                    tail.push((e, n));
                    extended.push(PathPatternNodes {
                        head: path.head.clone(),
                        tail,
                    });
                }
            }
            paths = extended;
        }

        let mut bindings: FxIndexSet<PathPatternNodes<GT>> = paths.into_iter().collect();
        for filter in &filters {
            bindings = self
                .graph
                .filter_path_nodes(&binders, filter, bindings, ctx);
        }
        Ok(PathPatternBinding { binders, bindings })
    }
}

/// Appends the steps of `parts`, each a step or a series of steps, to `steps`, and their
/// series filters to `filters`.
fn flatten_series<GT: GraphTypes>(
    parts: Vec<PathPatternMatch<GT>>,
    steps: &mut Vec<TripleStepMatch<GT>>,
    filters: &mut Vec<ValueFilter>,
) {
    for part in parts {
        match part {
            PathPatternMatch::Match(m) => steps.push(m),
            PathPatternMatch::Concat(inner, filter, _) => {
                filters.push(filter);
                flatten_series(inner, steps, filters);
            }
            // A node part adds no step: the series already starts or ends at a node.
            PathPatternMatch::Node(_) => {}
        }
    }
}

impl<GT: GraphTypes, G: GraphEngine<GT>> GraphEvaluator<GT, G> {
    /// The engine, whose counts tests read.
    #[cfg(test)]
    pub(crate) fn engine(&self) -> &G {
        &self.graph
    }
}

/// Counts of the work matching does, not timings: expansion reads only a node's own edges.
#[cfg(test)]
mod count_tests {
    use super::*;
    use crate::eval::graph::plan::{
        DirectionFilter, EdgeFilter, LabelFilter, NodeFilter, TripleFilter, TripleStepFilter,
    };
    use crate::eval::graph::simple_graph::engine::SimpleGraphEngine;
    use crate::eval::{BasicContext, MapBindings};
    use partiql_catalog::context::SystemContext;
    use partiql_value::datum::DatumTupleRef;
    use partiql_value::{DateTime, EdgeDirection, GraphBuilder, GraphIndex, SimpleGraph};
    use std::rc::Rc;

    pub(crate) fn context() -> BasicContext<'static> {
        let sys = SystemContext {
            now: DateTime::from_system_now_utc(),
        };
        BasicContext::new(MapBindings::default(), sys)
    }

    pub(crate) fn node(label: Option<&str>) -> NodeFilter<StringGraphTypes> {
        NodeFilter {
            label: label.map_or(LabelFilter::Always, |l| LabelFilter::Named(l.to_string())),
            filter: ValueFilter::Always,
        }
    }

    pub(crate) fn step(
        binders: (&str, &str, &str),
        lhs: Option<&str>,
        edge: Option<&str>,
    ) -> TripleStepMatch<StringGraphTypes> {
        let b = |s: &str| BindSpec(s.to_string());
        TripleStepMatch {
            binders: (b(binders.0), b(binders.1), b(binders.2)),
            spec: TripleStepFilter {
                dir: DirectionFilter::R,
                triple: TripleFilter {
                    lhs: node(lhs),
                    e: EdgeFilter {
                        label: edge
                            .map_or(LabelFilter::Always, |l| LabelFilter::Named(l.to_string())),
                        filter: ValueFilter::Always,
                    },
                    rhs: node(None),
                },
            },
            filter: ValueFilter::Always,
            path_mode: PathMode::Walk,
        }
    }

    /// A hub `h` with `spokes` edges labeled `SPOKE` and `others` labeled `OTHER` to spoke
    /// nodes, each spoke with one edge onward, and `noise` unrelated edges in a chain.
    pub(crate) fn hub(spokes: usize, others: usize, noise: usize) -> SimpleGraph {
        let none = Vec::<String>::new;
        let mut g = GraphBuilder::new().node("h", ["Hub"], None);
        for i in 0..spokes + others {
            g = g
                .node(format!("s{i}"), none(), None)
                .node(format!("t{i}"), none(), None);
            let label = if i < spokes { "SPOKE" } else { "OTHER" };
            g = g
                .edge(
                    format!("hs{i}"),
                    "h",
                    format!("s{i}"),
                    [label],
                    None,
                    EdgeDirection::Directed,
                )
                .edge(
                    format!("st{i}"),
                    format!("s{i}"),
                    format!("t{i}"),
                    none(),
                    None,
                    EdgeDirection::Directed,
                );
        }
        for i in 0..=noise {
            g = g.node(format!("n{i}"), none(), None);
        }
        for i in 0..noise {
            g = g.edge(
                format!("nn{i}"),
                format!("n{i}"),
                format!("n{}", i + 1),
                none(),
                None,
                EdgeDirection::Directed,
            );
        }
        g.build().expect("graph")
    }

    /// Matches `matcher` over `graph` and returns the number of rows and the engine's counts.
    pub(crate) fn run(
        graph: SimpleGraph,
        matcher: PathPatternMatch<StringGraphTypes>,
    ) -> (usize, crate::eval::graph::stats::MatchStats) {
        let graph = Rc::new(graph);
        let index = Rc::new(GraphIndex::build(&graph));
        let outer = partiql_value::Tuple::new();
        let outer = DatumTupleRef::Tuple(&outer);
        let declared = vec![];
        let engine = SimpleGraphEngine::new(graph, index, &declared, &outer);
        let evaluator = GraphEvaluator::new(engine);
        let ctx = context();
        let rows = match evaluator.eval(&matcher, &ctx) {
            Value::Bag(b) => b.len(),
            other => panic!("expected a bag, got {other:?}"),
        };
        (rows, evaluator.engine().stats.clone())
    }

    #[test]
    fn expansion_reads_only_a_nodes_own_edges() {
        // (h:Hub) -> (s) -> (t), with 100 spokes and 1,000 unrelated edges among 1,001 nodes.
        let matcher = PathPatternMatch::Concat(
            vec![PathPatternMatch::Concat(
                vec![
                    PathPatternMatch::Match(step(("h", "e", "s"), Some("Hub"), None)),
                    PathPatternMatch::Match(step(("s", "f", "t"), None, None)),
                ],
                ValueFilter::Always,
                PathMode::Walk,
            )],
            ValueFilter::Always,
            PathMode::Walk,
        );
        let (rows, stats) = run(hub(100, 0, 1_000), matcher);
        assert_eq!(rows, 100);
        assert_eq!(stats.nodes_tested.get(), 1 + 200 + 1_001);
        // 100 steps from the hub and one from each spoke; a scan of every edge per step would
        // read 2 * 1,200.
        assert_eq!(stats.steps_read.get(), 200);
    }

    #[test]
    fn a_label_reads_only_its_edges() {
        // (h:Hub) -[:SPOKE]-> (s), with 100 SPOKE and 900 OTHER edges at the hub.
        let matcher = PathPatternMatch::Match(step(("h", "e", "s"), Some("Hub"), Some("SPOKE")));
        let (rows, stats) = run(hub(100, 900, 0), matcher);
        assert_eq!(rows, 100);
        assert_eq!(stats.steps_read.get(), 100);
    }
}
