use super::*;
use crate::{tuple, DateTime, List, Value};
use ordered_float::OrderedFloat;
use rust_decimal::Decimal;
use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::str::FromStr;

const D: EdgeDirection = EdgeDirection::Directed;
const U: EdgeDirection = EdgeDirection::Undirected;
const NO_LABELS: [&str; 0] = [];

fn hash_of<T: Hash>(t: &T) -> u64 {
    let mut h = DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

fn graph(b: GraphBuilder) -> Graph {
    Graph::from(b.build().expect("valid graph"))
}

/// A graph with one node whose payload is `v`.
fn one_node(v: Option<Value>) -> Graph {
    graph(GraphBuilder::new().node("n", NO_LABELS, v))
}

fn assert_equal(a: &Graph, b: &Graph) {
    assert_eq!(a, b);
    assert_eq!(b, a);
    assert_eq!(a.cmp(b), Ordering::Equal);
    assert_eq!(hash_of(a), hash_of(b));
    assert_eq!(
        hash_of(&Value::from(a.clone())),
        hash_of(&Value::from(b.clone()))
    );
}

fn assert_unequal(a: &Graph, b: &Graph) {
    assert_ne!(a, b);
    assert_ne!(a.cmp(b), Ordering::Equal);
    assert_eq!(a.cmp(b), b.cmp(a).reverse());
}

fn small() -> GraphBuilder {
    GraphBuilder::new()
        .node("a", ["Person", "Admin"], Some(Value::from(1)))
        .node("b", ["Person"], Some(Value::Null))
        .node("c", NO_LABELS, None)
        .edge("e1", "a", "b", ["Knows"], Some(Value::from("x")), D)
        .edge("e2", "c", "b", NO_LABELS, None, U)
}

fn spec_nodes(ids: &[&str]) -> (Vec<String>, Vec<HashSet<String>>, Vec<Option<Value>>) {
    (
        ids.iter().map(|s| s.to_string()).collect(),
        ids.iter().map(|_| HashSet::new()).collect(),
        ids.iter().map(|_| None).collect(),
    )
}

#[allow(clippy::type_complexity)]
fn spec_edges(
    edges: &[(&str, &str, &str)],
) -> (
    Vec<String>,
    Vec<HashSet<String>>,
    Vec<EdgeSpec>,
    Vec<Option<Value>>,
) {
    (
        edges.iter().map(|e| e.0.to_string()).collect(),
        edges.iter().map(|_| HashSet::new()).collect(),
        edges
            .iter()
            .map(|e| EdgeSpec::Directed(e.1.to_string(), e.2.to_string()))
            .collect(),
        edges.iter().map(|_| None).collect(),
    )
}

#[test]
fn builder_rejects_duplicate_node_id() {
    let err = GraphBuilder::new()
        .node("a", NO_LABELS, None)
        .node("a", NO_LABELS, None)
        .build()
        .unwrap_err();
    assert_eq!(err, GraphBuildError::DuplicateId("a".into()));
    assert_eq!(err.to_string(), "graph has two elements with id 'a'");
}

#[test]
fn builder_rejects_duplicate_edge_id() {
    let err = GraphBuilder::new()
        .node("a", NO_LABELS, None)
        .edge("e", "a", "a", NO_LABELS, None, D)
        .edge("e", "a", "a", NO_LABELS, None, U)
        .build()
        .unwrap_err();
    assert_eq!(err, GraphBuildError::DuplicateId("e".into()));
}

#[test]
fn builder_rejects_node_and_edge_sharing_an_id() {
    let err = GraphBuilder::new()
        .node("x", NO_LABELS, None)
        .edge("x", "x", "x", NO_LABELS, None, D)
        .build()
        .unwrap_err();
    assert_eq!(err, GraphBuildError::DuplicateId("x".into()));
}

#[test]
fn builder_rejects_unknown_endpoints() {
    let to_missing = GraphBuilder::new()
        .node("a", NO_LABELS, None)
        .edge("e", "a", "m", NO_LABELS, None, D)
        .build()
        .unwrap_err();
    assert_eq!(
        to_missing,
        GraphBuildError::UnknownEndpoint {
            edge: "e".into(),
            node: "m".into()
        }
    );
    assert_eq!(
        to_missing.to_string(),
        "edge 'e' has endpoint 'm', which is not a node of the graph"
    );
    let from_missing = GraphBuilder::new()
        .node("a", NO_LABELS, None)
        .edge("e", "m", "a", NO_LABELS, None, U)
        .build()
        .unwrap_err();
    assert!(matches!(
        from_missing,
        GraphBuildError::UnknownEndpoint { .. }
    ));
    // An edge id is not a node.
    let to_edge = GraphBuilder::new()
        .node("a", NO_LABELS, None)
        .edge("e", "a", "a", NO_LABELS, None, D)
        .edge("f", "a", "e", NO_LABELS, None, D)
        .build()
        .unwrap_err();
    assert!(matches!(to_edge, GraphBuildError::UnknownEndpoint { .. }));
}

#[test]
fn builder_allows_edges_before_nodes() {
    let g = GraphBuilder::default()
        .edge("e", "a", "b", NO_LABELS, None, D)
        .node("a", NO_LABELS, None)
        .node("b", NO_LABELS, None)
        .build()
        .unwrap();
    assert_eq!(g.g_dir, vec![(GNodeId(0), GEdgeId(0), GNodeId(1))]);
}

#[test]
fn try_from_spec_rejects_length_mismatch() {
    let (ids, labels, _) = spec_nodes(&["a"]);
    let err = SimpleGraph::try_from_spec((ids, labels, vec![]), spec_edges(&[])).unwrap_err();
    assert_eq!(err, GraphBuildError::SpecLengthMismatch);
    let (ids, labels, ends, _) = spec_edges(&[("e", "a", "a")]);
    let err =
        SimpleGraph::try_from_spec(spec_nodes(&["a"]), (ids, labels, ends, vec![])).unwrap_err();
    assert_eq!(err, GraphBuildError::SpecLengthMismatch);
}

#[test]
fn try_from_spec_reports_build_errors() {
    let err = SimpleGraph::try_from_spec(spec_nodes(&["a", "a"]), spec_edges(&[])).unwrap_err();
    assert_eq!(err, GraphBuildError::DuplicateId("a".into()));
    let err =
        SimpleGraph::try_from_spec(spec_nodes(&["a"]), spec_edges(&[("e", "a", "z")])).unwrap_err();
    assert!(matches!(err, GraphBuildError::UnknownEndpoint { .. }));
}

#[test]
#[should_panic(expected = "graph has two elements with id 'a'")]
#[allow(deprecated)]
fn from_spec_panics_on_invalid_spec() {
    let _ = SimpleGraph::from_spec(spec_nodes(&["a", "a"]), spec_edges(&[]));
}

#[test]
#[allow(deprecated)]
fn from_spec_still_builds() {
    let g = SimpleGraph::from_spec(spec_nodes(&["a", "b"]), spec_edges(&[("e", "a", "b")]));
    assert_eq!(g.edges[0].id, "e");
}

#[test]
fn ids_are_kept() {
    let g = small().build().unwrap();
    let nodes: Vec<_> = g.nodes.iter().map(|n| n.id.as_str()).collect();
    let edges: Vec<_> = g.edges.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(nodes, ["a", "b", "c"]);
    assert_eq!(edges, ["e1", "e2"]);
    let g = SimpleGraph::try_from_spec(spec_nodes(&["x", "y"]), spec_edges(&[("k", "y", "x")]))
        .unwrap();
    assert_eq!(g.nodes[1].id, "y");
    assert_eq!(g.edges[0].id, "k");
    assert_eq!(g.g_dir, vec![(GNodeId(1), GEdgeId(0), GNodeId(0))]);
}

#[test]
fn equality_ignores_element_and_label_order() {
    let reordered = GraphBuilder::new()
        .edge("e2", "b", "c", NO_LABELS, None, U)
        .node("c", NO_LABELS, None)
        .node("b", ["Person"], Some(Value::Null))
        .edge("e1", "a", "b", ["Knows"], Some(Value::from("x")), D)
        .node("a", ["Admin", "Person"], Some(Value::from(1)));
    assert_equal(&graph(small()), &graph(reordered));
}

#[test]
fn different_structure_is_unequal() {
    let base = graph(small());
    let other_node_labels = GraphBuilder::new()
        .node("a", ["Person"], Some(Value::from(1)))
        .node("b", ["Person"], Some(Value::Null))
        .node("c", NO_LABELS, None)
        .edge("e1", "a", "b", ["Knows"], Some(Value::from("x")), D)
        .edge("e2", "c", "b", NO_LABELS, None, U);
    let other_edge_labels = GraphBuilder::new()
        .node("a", ["Person", "Admin"], Some(Value::from(1)))
        .node("b", ["Person"], Some(Value::Null))
        .node("c", NO_LABELS, None)
        .edge("e1", "a", "b", ["Likes"], Some(Value::from("x")), D)
        .edge("e2", "c", "b", NO_LABELS, None, U);
    let reversed_edge = GraphBuilder::new()
        .node("a", ["Person", "Admin"], Some(Value::from(1)))
        .node("b", ["Person"], Some(Value::Null))
        .node("c", NO_LABELS, None)
        .edge("e1", "b", "a", ["Knows"], Some(Value::from("x")), D)
        .edge("e2", "c", "b", NO_LABELS, None, U);
    let undirected_edge = GraphBuilder::new()
        .node("a", ["Person", "Admin"], Some(Value::from(1)))
        .node("b", ["Person"], Some(Value::Null))
        .node("c", NO_LABELS, None)
        .edge("e1", "a", "b", ["Knows"], Some(Value::from("x")), U)
        .edge("e2", "c", "b", NO_LABELS, None, U);
    let other_edge_id = GraphBuilder::new()
        .node("a", ["Person", "Admin"], Some(Value::from(1)))
        .node("b", ["Person"], Some(Value::Null))
        .node("c", NO_LABELS, None)
        .edge("e9", "a", "b", ["Knows"], Some(Value::from("x")), D)
        .edge("e2", "c", "b", NO_LABELS, None, U);
    let other_payload = GraphBuilder::new()
        .node("a", ["Person", "Admin"], Some(Value::from(2)))
        .node("b", ["Person"], Some(Value::Null))
        .node("c", NO_LABELS, None)
        .edge("e1", "a", "b", ["Knows"], Some(Value::from("x")), D)
        .edge("e2", "c", "b", NO_LABELS, None, U);
    for other in [
        other_node_labels,
        other_edge_labels,
        reversed_edge,
        undirected_edge,
        other_edge_id,
        other_payload,
    ] {
        assert_unequal(&base, &graph(other));
    }
}

#[test]
fn undirected_endpoint_order_does_not_matter() {
    let ab = GraphBuilder::new()
        .node("a", NO_LABELS, None)
        .node("b", NO_LABELS, None)
        .edge("e", "a", "b", NO_LABELS, None, U);
    let ba = GraphBuilder::new()
        .node("a", NO_LABELS, None)
        .node("b", NO_LABELS, None)
        .edge("e", "b", "a", NO_LABELS, None, U);
    assert_equal(&graph(ab), &graph(ba));
}

#[test]
fn null_and_missing_payloads() {
    let null = one_node(Some(Value::Null));
    let missing = one_node(Some(Value::Missing));
    let absent = one_node(None);
    assert_equal(&null, &one_node(Some(Value::Null)));
    assert_equal(&missing, &one_node(Some(Value::Missing)));
    // NULL and MISSING are different payloads, and different at every depth.
    assert_unequal(&null, &missing);
    assert_ne!(hash_of(&null), hash_of(&missing));
    let list = |v: Value| one_node(Some(Value::from(List::from(vec![v]))));
    assert_equal(&list(Value::Null), &list(Value::Null));
    assert_equal(&list(Value::Missing), &list(Value::Missing));
    assert_unequal(&list(Value::Null), &list(Value::Missing));
    assert_ne!(hash_of(&list(Value::Null)), hash_of(&list(Value::Missing)));
    // An absent payload equals only another absent payload.
    assert_equal(&absent, &one_node(None));
    assert_unequal(&absent, &missing);
    assert_unequal(&absent, &null);
}

#[test]
fn edge_payloads_null_missing_and_absent() {
    let edge = |v: Option<Value>| {
        graph(
            GraphBuilder::new()
                .node("a", NO_LABELS, None)
                .edge("e", "a", "a", NO_LABELS, v, D),
        )
    };
    let (null, missing, absent) = (
        edge(Some(Value::Null)),
        edge(Some(Value::Missing)),
        edge(None),
    );
    assert_equal(&null, &edge(Some(Value::Null)));
    assert_equal(&missing, &edge(Some(Value::Missing)));
    assert_equal(&absent, &edge(None));
    assert_unequal(&null, &missing);
    assert_unequal(&null, &absent);
    assert_unequal(&missing, &absent);
}

#[test]
fn edge_label_order_does_not_matter() {
    let edge = |labels: [&str; 3]| {
        graph(
            GraphBuilder::new()
                .node("a", NO_LABELS, None)
                .edge("e", "a", "a", labels, None, D),
        )
    };
    assert_equal(&edge(["x", "y", "z"]), &edge(["z", "x", "y"]));
    assert_unequal(&edge(["x", "y", "z"]), &edge(["x", "y", "w"]));
}

#[test]
fn floats_compare_by_exact_value() {
    let real = |f: f64| one_node(Some(Value::from(f)));
    let one_ulp_up = f64::from_bits(1.0f64.to_bits() + 1);
    assert_unequal(&real(1.0), &real(one_ulp_up));
    assert_unequal(&one_node(Some(Value::from(1))), &real(one_ulp_up));
    assert_unequal(&real(1e-30), &real(2e-30));
    // `1e-30` has no exact decimal form here; it is not the decimal `0` it would round to.
    assert_unequal(&real(1e-30), &one_node(Some(Value::from(Decimal::ZERO))));
    assert_equal(&real(1e-30), &real(1e-30));
    assert!(real(0.0) < real(1e-30));
    assert!(real(1e-30) < real(2e-30));
    assert!(real(1.0) < real(one_ulp_up));
    assert!(real(one_ulp_up) < one_node(Some(Value::from(2))));
}

#[test]
fn numbers_compare_by_value() {
    let int = one_node(Some(Value::from(1)));
    let real = one_node(Some(Value::from(1.0)));
    let dec = one_node(Some(Value::from(Decimal::from_str("1.00").unwrap())));
    assert_equal(&int, &real);
    assert_equal(&int, &dec);
    assert_equal(&real, &dec);
    assert_equal(
        &one_node(Some(Value::from(0.0))),
        &one_node(Some(Value::from(-0.0))),
    );
    assert_unequal(&int, &one_node(Some(Value::from(2))));
    // Nested numbers too.
    let nested = |v: Value| one_node(Some(Value::from(tuple![("a", List::from(vec![v]))])));
    assert_equal(&nested(Value::from(1)), &nested(Value::from(1.0)));
}

#[test]
fn nan_equals_nan() {
    let nan = || one_node(Some(Value::Real(OrderedFloat(f64::NAN))));
    assert_equal(&nan(), &nan());
    assert_equal(
        &nan(),
        &one_node(Some(Value::Real(OrderedFloat(-f64::NAN)))),
    );
    assert_unequal(&nan(), &one_node(Some(Value::from(f64::INFINITY))));
    assert_unequal(&nan(), &one_node(Some(Value::from(1))));
}

#[test]
fn bags_and_tuples_compare_as_multisets() {
    let bag = |vs: Vec<Value>| one_node(Some(Value::from(crate::Bag::from(vs))));
    assert_equal(
        &bag(vec![Value::from(1), Value::from(2.0)]),
        &bag(vec![Value::from(2), Value::from(1.0)]),
    );
    assert_unequal(
        &bag(vec![Value::from(1), Value::from(1)]),
        &bag(vec![Value::from(1)]),
    );
    let t1 = Value::from(tuple![("a", 1), ("b", Value::Null)]);
    let t2 = Value::from(tuple![("b", Value::Null), ("a", 1.0)]);
    let t3 = Value::from(tuple![("b", Value::Missing), ("a", 1.0)]);
    assert_equal(&one_node(Some(t1.clone())), &one_node(Some(t2)));
    assert_unequal(&one_node(Some(t1)), &one_node(Some(t3)));
}

#[test]
fn datetimes_with_offsets() {
    let t = |h: u8, off: i8| {
        one_node(Some(Value::from(DateTime::from_hms_nano_tz(
            h,
            0,
            0,
            0,
            Some(off),
            None,
        ))))
    };
    assert_equal(&t(1, 0), &t(1, 0));
    // `DateTime`'s ordering puts these together; they are still different values.
    assert_eq!(
        DateTime::from_hms_nano_tz(1, 0, 0, 0, Some(1), None).cmp(&DateTime::from_hms_nano_tz(
            2,
            0,
            0,
            0,
            Some(0),
            None
        )),
        Ordering::Equal
    );
    assert_unequal(&t(1, 1), &t(2, 0));
}

#[test]
fn graph_payloads_nest() {
    let inner = |v: i64| Value::from(one_node(Some(Value::from(v))));
    assert_equal(&one_node(Some(inner(1))), &one_node(Some(inner(1))));
    assert_unequal(&one_node(Some(inner(1))), &one_node(Some(inner(2))));
}

#[test]
fn ordering_is_total_and_agrees_with_equality() {
    let graphs = [
        graph(GraphBuilder::new()),
        one_node(None),
        one_node(Some(Value::Null)),
        one_node(Some(Value::Missing)),
        one_node(Some(Value::from(List::from(vec![Value::Null])))),
        one_node(Some(Value::from(List::from(vec![Value::Missing])))),
        one_node(Some(Value::from(1e-30))),
        one_node(Some(Value::from(Decimal::ZERO))),
        one_node(Some(Value::from(f64::from_bits(1.0f64.to_bits() + 1)))),
        one_node(Some(Value::from(1))),
        one_node(Some(Value::from(1.0))),
        one_node(Some(Value::from(1e300))),
        one_node(Some(Value::Real(OrderedFloat(f64::NAN)))),
        one_node(Some(Value::from("s"))),
        graph(
            GraphBuilder::new()
                .node("a", NO_LABELS, None)
                .node("b", NO_LABELS, None),
        ),
        graph(
            GraphBuilder::new()
                .node("a", NO_LABELS, None)
                .node("b", NO_LABELS, None)
                .edge("e", "a", "b", NO_LABELS, None, D),
        ),
        graph(
            GraphBuilder::new()
                .node("a", NO_LABELS, None)
                .node("b", NO_LABELS, None)
                .edge("e", "a", "b", NO_LABELS, None, U),
        ),
        graph(small()),
    ];
    for a in &graphs {
        for b in &graphs {
            let ord = a.cmp(b);
            assert_eq!(ord, b.cmp(a).reverse(), "{a:?} {b:?}");
            assert_eq!(ord == Ordering::Equal, a == b, "{a:?} {b:?}");
            if a == b {
                assert_eq!(hash_of(a), hash_of(b));
            }
            for c in &graphs {
                if a <= b && b <= c {
                    assert!(a <= c, "{a:?} {b:?} {c:?}");
                }
            }
        }
    }
    // Fewer nodes sort first, then fewer edges.
    assert!(graphs[0] < graphs[1]);
    assert!(graphs[14] < graphs[15]);
}

#[test]
fn value_cmp_of_huge_real_and_decimal_does_not_panic() {
    let huge = Value::from(1e300);
    let neg = Value::from(-1e300);
    let one = Value::from(Decimal::from_str("1.0").unwrap());
    assert_eq!(huge.cmp(&one), Ordering::Greater);
    assert_eq!(one.cmp(&huge), Ordering::Less);
    assert_eq!(neg.cmp(&one), Ordering::Less);
    assert_eq!(one.cmp(&neg), Ordering::Greater);
}

#[test]
fn value_cmp_past_the_decimal_range_is_transitive() {
    let big = Value::from(2f64.powi(96));
    let max = Value::from(Decimal::MAX);
    let below = Value::from(Decimal::MAX - Decimal::ONE);
    assert_eq!(big.cmp(&max), Ordering::Greater);
    assert_eq!(max.cmp(&big), Ordering::Less);
    assert_eq!(max.cmp(&below), Ordering::Greater);
    assert_eq!(big.cmp(&below), Ordering::Greater);
    assert_eq!(below.cmp(&big), Ordering::Less);
    let small = Value::from(-(2f64.powi(96)));
    let min = Value::from(Decimal::MIN);
    assert_eq!(small.cmp(&min), Ordering::Less);
    assert_eq!(min.cmp(&small), Ordering::Greater);
}

#[test]
fn hand_edited_graph_compares_without_panicking() {
    let mut bad = small().build().unwrap();
    bad.g_dir.push((GNodeId(0), GEdgeId(7), GNodeId(9)));
    bad.g_undir.push((GNodeId(42), GEdgeId(0), GNodeId(1)));
    let bad = Graph::from(bad);
    let good = graph(small());
    assert_unequal(&bad, &good);
    assert_eq!(bad, bad.clone());
    let _ = hash_of(&bad);
    let _ = format!("{bad:?}");
}

/// `n` graphs of three nodes and two edges, each element added in reverse id order.
fn many_graphs(n: usize) -> Vec<Graph> {
    (0..n)
        .map(|i| {
            let i = i as i64;
            graph(
                GraphBuilder::new()
                    .node("c", ["C"], Some(Value::from(i % 3)))
                    .node("b", ["B", "A"], None)
                    .node("a", NO_LABELS, Some(Value::from(i % 5)))
                    .edge("f", "c", "a", ["F"], None, U)
                    .edge("e", "a", "b", NO_LABELS, Some(Value::from(i % 2)), D),
            )
        })
        .collect()
}

#[test]
fn sorting_graphs_sorts_each_graph_once() {
    let before = canonical::sorts();
    let graphs = many_graphs(64);
    assert_eq!(canonical::sorts() - before, 64);

    let before = canonical::sorts();
    let mut values: Vec<Value> = graphs.iter().cloned().map(Value::from).collect();
    values.sort();
    let distinct: HashSet<&Value> = values.iter().collect();
    assert_eq!(distinct.len(), 30);
    for pair in values.windows(2) {
        assert_ne!(pair[0].cmp(&pair[1]), Ordering::Greater);
    }
    assert_eq!(canonical::sorts() - before, 0);
}

#[test]
fn edits_that_reorder_elements_are_seen() {
    let built = |b: GraphBuilder| b.build().unwrap();
    // Renaming a node changes where it sorts.
    let mut g = built(small());
    g.nodes[0].id = "z".to_string();
    let want = graph(
        GraphBuilder::new()
            .node("z", ["Person", "Admin"], Some(Value::from(1)))
            .node("b", ["Person"], Some(Value::Null))
            .node("c", NO_LABELS, None)
            .edge("e1", "z", "b", ["Knows"], Some(Value::from("x")), D)
            .edge("e2", "c", "b", NO_LABELS, None, U),
    );
    let before = canonical::sorts();
    let g = Graph::from(g);
    assert_equal(&g, &want);
    assert!(canonical::sorts() > before);

    // Moving an edge's triple between the directed and undirected lists.
    let mut g = built(small());
    let t = g.g_undir.pop().unwrap();
    g.g_dir.push(t);
    let want = graph(
        GraphBuilder::new()
            .node("a", ["Person", "Admin"], Some(Value::from(1)))
            .node("b", ["Person"], Some(Value::Null))
            .node("c", NO_LABELS, None)
            .edge("e1", "a", "b", ["Knows"], Some(Value::from("x")), D)
            .edge("e2", "c", "b", NO_LABELS, None, D),
    );
    assert_equal(&Graph::from(g), &want);

    // Swapping two triples in place, so each edge's triple is somewhere else.
    let mut g = built(
        GraphBuilder::new()
            .node("a", NO_LABELS, None)
            .node("b", NO_LABELS, None)
            .edge("e1", "a", "b", NO_LABELS, None, D)
            .edge("e2", "b", "a", NO_LABELS, None, D),
    );
    g.g_dir.swap(0, 1);
    let same = graph(
        GraphBuilder::new()
            .node("a", NO_LABELS, None)
            .node("b", NO_LABELS, None)
            .edge("e1", "a", "b", NO_LABELS, None, D)
            .edge("e2", "b", "a", NO_LABELS, None, D),
    );
    assert_equal(&Graph::from(g), &same);

    // Swapping two nodes keeps the graph equal only when the triples follow them.
    let mut g = built(small());
    g.nodes.swap(0, 2);
    for t in g.g_dir.iter_mut().chain(g.g_undir.iter_mut()) {
        for n in [&mut t.0, &mut t.2] {
            n.0 = match n.0 {
                0 => 2,
                2 => 0,
                x => x,
            };
        }
    }
    assert_equal(&Graph::from(g), &graph(small()));
}

#[test]
fn edits_that_keep_the_order_need_no_sort() {
    let mut g = small().build().unwrap();
    g.nodes[1].value = Some(Value::from(2));
    let (g, other) = (Graph::from(g), graph(small()));
    let before = canonical::sorts();
    assert_unequal(&g, &other);
    let _ = hash_of(&g);
    assert_eq!(canonical::sorts() - before, 0);
}

#[test]
fn shared_graphs_are_equal() {
    let g = graph(small());
    assert_equal(&g, &g.clone());
}

#[test]
fn pretty_prints_the_literal_shape() {
    use partiql_common::pretty::ToPretty;
    let g = Value::from(graph(
        GraphBuilder::new()
            .node("a", ["L"], Some(Value::from(1)))
            .node("b", NO_LABELS, None)
            .edge("e", "a", "b", NO_LABELS, None, D),
    ));
    let text = g.to_pretty_string(200).unwrap();
    assert_eq!(
        text,
        r#"$graph::{nodes: [ {id: 'a', labels: ["L"], payload: 1}, {id: 'b', labels: []} ], edges: [ {id: 'e', labels: [], ends: ('a' -> 'b')} ]}"#
    );
}

#[cfg(feature = "serde")]
mod serde {
    use super::*;

    fn round_trip(g: &Graph) -> Graph {
        let json = serde_json::to_string(g).unwrap();
        serde_json::from_str(&json).unwrap()
    }

    fn rich() -> Graph {
        graph(
            GraphBuilder::new()
                .node(
                    "a",
                    ["B", "A"],
                    Some(Value::from(tuple![
                        ("x", List::from(vec![Value::from(1), Value::from(2.5)])),
                        ("y", "s")
                    ])),
                )
                .node("b", NO_LABELS, Some(Value::Null))
                .node("c", NO_LABELS, Some(Value::Missing))
                .node("d", NO_LABELS, None)
                .edge("d1", "a", "b", ["R"], Some(Value::from(true)), D)
                .edge("u1", "c", "d", NO_LABELS, None, U)
                .edge("self", "a", "a", NO_LABELS, None, D),
        )
    }

    fn payloads(g: &Graph) -> Vec<Option<Value>> {
        let Graph::Simple(g) = g;
        g.nodes.iter().map(|n| n.value.clone()).collect()
    }

    #[test]
    fn round_trip_is_lossless() {
        let g = rich();
        let back = round_trip(&g);
        assert_equal(&g, &back);
        // NULL, MISSING and absent stay distinct, and ids, order and directions are kept.
        assert_eq!(payloads(&back)[1], Some(Value::Null));
        assert_eq!(payloads(&back)[2], Some(Value::Missing));
        assert_eq!(payloads(&back)[3], None);
        let Graph::Simple(b) = &back;
        let ids: Vec<_> = b.edges.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["d1", "u1", "self"]);
        assert_eq!(b.g_undir, vec![(GNodeId(2), GEdgeId(1), GNodeId(3))]);
    }

    #[test]
    fn shape_matches_the_ion_literal() {
        let g = graph(
            GraphBuilder::new()
                .node("a", ["Z", "A"], None)
                .node("b", NO_LABELS, Some(Value::from(1)))
                .edge("e", "a", "b", NO_LABELS, None, D),
        );
        let json: serde_json::Value = serde_json::to_value(&g).unwrap();
        assert_eq!(json["nodes"][0]["id"], "a");
        assert_eq!(json["nodes"][0]["labels"], serde_json::json!(["A", "Z"]));
        assert_eq!(json["nodes"][0]["payload"], serde_json::Value::Null);
        assert_eq!(
            json["edges"][0]["ends"],
            serde_json::json!(["a", "->", "b"])
        );
    }

    #[test]
    fn empty_graph_round_trips() {
        let g = graph(GraphBuilder::new());
        assert_equal(&g, &round_trip(&g));
        let v = Value::from(g);
        let back: Value = serde_json::from_str(&serde_json::to_string(&v).unwrap()).unwrap();
        assert_eq!(v, back);
    }

    #[test]
    fn reversed_edge_is_written_forward() {
        let json = r#"{"nodes": [{"id": "a"}, {"id": "b"}],
                       "edges": [{"id": "e", "ends": ["a", "<-", "b"]}]}"#;
        let g: Graph = serde_json::from_str(json).unwrap();
        let out = serde_json::to_value(&g).unwrap();
        assert_eq!(out["edges"][0]["ends"], serde_json::json!(["b", "->", "a"]));
    }

    #[test]
    fn invalid_input_is_an_error() {
        for json in [
            r#"{"nodes": [{"id": "a"}, {"id": "a"}], "edges": []}"#,
            r#"{"nodes": [{"id": "a"}], "edges": [{"id": "a", "ends": ["a", "->", "a"]}]}"#,
            r#"{"nodes": [{"id": "a"}], "edges": [{"id": "e", "ends": ["a", "->", "z"]}]}"#,
            r#"{"nodes": [{"id": "a"}], "edges": [{"id": "e", "ends": ["a", "=>", "a"]}]}"#,
        ] {
            assert!(serde_json::from_str::<Graph>(json).is_err(), "{json}");
        }
    }

    #[test]
    fn hand_edited_graph_fails_to_serialize() {
        let err = |g: SimpleGraph| {
            serde_json::to_string(&Graph::from(g))
                .unwrap_err()
                .to_string()
        };
        // Two connections for one edge.
        let mut g = small().build().unwrap();
        g.g_dir.push((GNodeId(0), GEdgeId(0), GNodeId(1)));
        assert!(err(g).contains("edge 'e1' has 2 connections"));
        // No connection for an edge.
        let mut g = small().build().unwrap();
        g.g_undir.clear();
        assert!(err(g).contains("edge 'e2' has 0 connections"));
        // A connection for an edge index that is not an edge.
        let mut g = small().build().unwrap();
        g.g_dir.push((GNodeId(0), GEdgeId(7), GNodeId(1)));
        assert!(err(g).contains("edge index 7"));
        // A connection to a node index that is not a node.
        let mut g = small().build().unwrap();
        g.g_dir[0].2 = GNodeId(9);
        assert!(err(g).contains("node index 9"));
    }
}

/// `[[…[0, last]…, [i, [i, NULL]]], …]`, `depth` lists deep, built without recursion.
fn deep_list(depth: usize, last: i64) -> Value {
    let pair = |a: Value, b: Value| Value::from(List::from(vec![a, b]));
    let mut v = pair(Value::from(0), Value::from(last));
    for i in 0..depth {
        let i = Value::from(i as i64);
        v = pair(v, pair(i.clone(), pair(i, Value::Null)));
    }
    v
}

/// `<<t, t>>` nested `depth` times over `<<0, last>>`: a full binary tree of bags.
fn bag_tree(depth: usize, last: i64) -> Value {
    let mut v = Value::from(crate::Bag::from(vec![Value::from(0), Value::from(last)]));
    for _ in 0..depth {
        v = Value::from(crate::Bag::from(vec![v.clone(), v]));
    }
    v
}

/// Takes a one-node graph apart without recursion: `Value`'s own `Drop` recurses.
fn dismantle(g: Graph) {
    let Graph::Simple(g) = g;
    let mut stack: Vec<Value> = match Rc::try_unwrap(g) {
        Ok(mut g) => g.nodes.iter_mut().filter_map(|n| n.value.take()).collect(),
        Err(_) => panic!("the graph is shared"),
    };
    while let Some(v) = stack.pop() {
        match v {
            Value::Bag(b) => stack.extend(b.to_vec()),
            Value::List(l) => stack.extend(l.to_vec()),
            Value::Tuple(t) => stack.extend(t.into_values()),
            _ => {}
        }
    }
}

#[test]
fn deep_payloads_do_not_overflow_the_stack() {
    // A stack overflow aborts the whole test process rather than panicking, so a regression
    // here shows up as an abort.
    std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(|| {
            let depth = 20_000;
            let a = one_node(Some(deep_list(depth, 1)));
            let b = one_node(Some(deep_list(depth, 1)));
            let c = one_node(Some(deep_list(depth, 2)));
            let results = (
                a == b,
                a == c,
                a.cmp(&b),
                a.cmp(&c) == c.cmp(&a).reverse(),
                hash_of(&a) == hash_of(&b),
            );
            [a, b, c].into_iter().for_each(dismantle);
            // Compared only after the graphs are gone, so that a failure doesn't print (and
            // recurse through) them.
            assert_eq!(results, (true, false, Ordering::Equal, true, true));
        })
        .expect("spawn")
        .join()
        .expect("the comparisons agree");
}

#[test]
fn nested_bag_payloads_sort_once_per_level() {
    // Sorting each bag again at every level made this grow four times per level: at 16
    // levels, billions of comparisons.
    let depth = 16;
    let (a, b, c) = (
        one_node(Some(bag_tree(depth, 1))),
        one_node(Some(bag_tree(depth, 1))),
        one_node(Some(bag_tree(depth, 2))),
    );
    assert_equal(&a, &b);
    assert_unequal(&a, &c);
}
