//! A search run through the public traits, by a host that is not `partiql-eval`.

use partiql_graph::evaluator::GraphEvaluator;
use partiql_graph::plan::{
    BindSpec, DirectionFilter, EdgeFilter, EdgeStep, LabelFilter, NodeFilter, NodeMatch,
    PathElement, PathGroup, PathMode, PathPatternMatch, ValueFilter,
};
use partiql_graph::simple_graph::engine::SimpleGraphEngine;
use partiql_graph::string_graph::StringGraphTypes;
use partiql_graph::{FilterId, GraphError, GraphHost, GraphWork};
use partiql_value::{
    EdgeDirection, GElemRef, GNodeId, GraphBuilder, GraphIndex, SimpleGraph, Value,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// A host with one WHERE clause, `FilterId(0)`: true when the group `e` binds `edges` edges.
/// It records the head and tail of every candidate it is asked about.
struct EdgeCountHost {
    edges: usize,
    work: GraphWork,
    calls: Cell<usize>,
    seen: RefCell<Vec<(GElemRef, GElemRef)>>,
}

impl GraphHost for EdgeCountHost {
    fn declared_variables(&self) -> usize {
        // a, e and b; the anonymous nodes are not declared.
        3
    }

    fn max_graph_bindings(&self) -> usize {
        unreachable!("the query counter's limit applies")
    }

    fn graph_work(&self) -> Option<&GraphWork> {
        Some(&self.work)
    }

    fn filter(
        &self,
        filters: &[FilterId],
        singles: &[(&str, GElemRef)],
        groups: &[(&str, &[GElemRef])],
    ) -> bool {
        assert_eq!(filters, [FilterId(0)]);
        self.calls.set(self.calls.get() + 1);
        let single = |name: &str| {
            singles
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, e)| *e)
                .expect("a bound single")
        };
        self.seen.borrow_mut().push((single("a"), single("b")));
        let edges = groups
            .iter()
            .find(|(n, _)| *n == "e")
            .map_or(0, |(_, list)| list.len());
        edges == self.edges
    }
}

/// A chain p0 -> p1 -> p2 -> p3.
fn chain() -> SimpleGraph {
    let none = Vec::<String>::new;
    let mut g = GraphBuilder::new();
    for i in 0..4 {
        g = g.node(format!("p{i}"), none(), None);
    }
    for i in 0..3 {
        g = g.edge(
            format!("e{i}"),
            format!("p{i}"),
            format!("p{}", i + 1),
            none(),
            None,
            EdgeDirection::Directed,
        );
    }
    g.build().expect("graph")
}

fn node(name: &str) -> PathElement<StringGraphTypes> {
    PathElement::Node(NodeMatch {
        binder: BindSpec(name.to_string()),
        spec: NodeFilter {
            label: LabelFilter::Always,
            filter: ValueFilter::Always,
        },
    })
}

/// `(a) (() -[e]-> ()){1,3} (b) WHERE <FilterId(0)>`.
fn pattern() -> PathPatternMatch<StringGraphTypes> {
    let body = PathGroup {
        elements: vec![
            node("_n1"),
            PathElement::Edge(EdgeStep {
                binder: BindSpec("e".to_string()),
                dir: DirectionFilter::R,
                edge: EdgeFilter {
                    label: LabelFilter::Always,
                    filter: ValueFilter::Always,
                },
            }),
            node("_n2"),
        ],
        mode: PathMode::Walk,
        filter: ValueFilter::Always,
        quantifier: Some((1, Some(3))),
    };
    PathPatternMatch::Group(PathGroup {
        elements: vec![node("a"), PathElement::Group(Box::new(body)), node("b")],
        mode: PathMode::Walk,
        filter: ValueFilter::Filter(Box::new([FilterId(0)])),
        quantifier: None,
    })
}

/// Runs the pattern with `host` and returns the rows, or the error that stopped them.
fn run(host: &EdgeCountHost) -> Result<Value, GraphError> {
    let graph = Rc::new(chain());
    let index = Rc::new(GraphIndex::build(&graph));
    let engine = SimpleGraphEngine::new(graph, index, host);
    let evaluator = GraphEvaluator::new(engine);
    let rows = evaluator.eval(&pattern());
    match evaluator.engine().stop_error() {
        Some(error) => Err(error),
        None => Ok(rows),
    }
}

#[test]
fn the_search_asks_the_host_for_each_where() {
    let host = EdgeCountHost {
        edges: 2,
        work: GraphWork::new(usize::MAX),
        calls: Cell::new(0),
        seen: RefCell::default(),
    };
    let rows = run(&host).expect("rows");
    // Paths of 2 edges: p0 to p2 and p1 to p3. The nodes have no payloads, so each row is {}.
    let Value::Bag(rows) = rows else {
        panic!("a bag, not {rows:?}")
    };
    assert_eq!(rows.len(), 2);
    // The WHERE is asked once per path the search finds: 3 of 1 edge, 2 of 2, 1 of 3.
    assert_eq!(host.calls.get(), 6);
    let node = |i| GElemRef::Node(GNodeId(i));
    let mut seen = host.seen.borrow().clone();
    seen.sort_by_key(|(a, b)| format!("{a:?}{b:?}"));
    assert_eq!(
        seen,
        [
            (node(0), node(1)),
            (node(0), node(2)),
            (node(0), node(3)),
            (node(1), node(2)),
            (node(1), node(3)),
            (node(2), node(3)),
        ]
    );
    // The work is spent from the host's counter. The 6 WHEREs
    // cost 28 of it: 3 units each for the declared variables, and 1 for each edge of the
    // group `e`, 1 + 1 + 1 + 2 + 2 + 3.
    assert_eq!(host.work.used(), 302);
}

#[test]
fn the_search_stops_at_the_hosts_limit() {
    let host = EdgeCountHost {
        edges: 2,
        work: GraphWork::new(10),
        calls: Cell::new(0),
        seen: RefCell::default(),
    };
    assert_eq!(
        run(&host),
        Err(GraphError::LimitExceeded {
            limit: 10,
            pattern: 1,
            patterns: 1,
        })
    );
    assert!(host.work.exceeded());
}
