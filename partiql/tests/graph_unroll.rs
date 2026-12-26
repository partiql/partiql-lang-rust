//! A counted `COUNT(*)` over a path pattern with one quantified edge, such as
//! `TRAIL (a WHERE a.id = 3) -[:E]->{1,3} (b)`, counts its paths level by level instead of
//! searching them. These tests check it against the search.
//!
//! Each case runs the counted query and a reference query with an `ELEMENT_ID(a) || ''` column,
//! whose rows the search builds. The count gives the reference's result and errors at every
//! budget that fits its work, and the budget error below it. Its work is the work it does,
//! which [`expected_work`] recomputes from the edge list: the heads, then one unit per step
//! read and one per path kept below the last level, then one unit per step count read at the
//! last level, plus one per edge looked up under `TRAIL`.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::eval::EvalPlan;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{tuple, EdgeDirection, Graph, GraphBuilder, Value};

use crate::common::{compile, lower, parse, CountingContext};

mod common;

/// One edge of a test graph.
#[derive(Debug, Clone)]
struct Edge {
    src: usize,
    dst: usize,
    labels: Vec<&'static str>,
    directed: bool,
}

/// A test graph: its value and its edges.
struct TestGraph {
    value: Value,
    nodes: usize,
    edges: Vec<Edge>,
}

/// 40 nodes and 130 edges: labels A and B, node 7 with no payload, node 11 with a string id,
/// parallel edges, four directed self-loops and one undirected one (edges 0, 31, 62, 93 and
/// 124), edges labeled E, F or both, and 10 undirected edges (120 to 129). With `clean`, every
/// node has an integer `id` and `w`, so a WHERE raises no error in strict mode.
fn graph(clean: bool) -> TestGraph {
    let nodes = 40;
    let mut edges = vec![];
    let mut x: u64 = 0x5EED;
    for k in 0..130 {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let src = ((x >> 33) % 40) as usize;
        let src = if k % 5 == 0 { src % 4 } else { src };
        // Some self-loops, directed and undirected.
        let dst = if k % 31 == 0 {
            src
        } else {
            ((x >> 13) % 40) as usize
        };
        let labels = match k % 7 {
            0 => vec!["F"],
            3 => vec!["E", "F"],
            _ => vec!["E"],
        };
        edges.push(Edge {
            src,
            dst,
            labels,
            directed: k < 120,
        });
    }
    build(nodes, edges, clean)
}

/// A dense graph of 6 nodes, so that paths of 4 edges are many: every ordered pair has an edge
/// E, node 0 has two parallel self-loops, nodes 1 and 2 have an undirected edge E, and node 3 has
/// an undirected self-loop E.
fn dense() -> TestGraph {
    let mut edges = vec![];
    for src in 0..6 {
        for dst in 0..6 {
            if src != dst {
                edges.push(Edge {
                    src,
                    dst,
                    labels: vec!["E"],
                    directed: true,
                });
            }
        }
    }
    for _ in 0..2 {
        edges.push(Edge {
            src: 0,
            dst: 0,
            labels: vec!["E", "F"],
            directed: true,
        });
    }
    for (src, dst) in [(1, 2), (3, 3)] {
        edges.push(Edge {
            src,
            dst,
            labels: vec!["E"],
            directed: false,
        });
    }
    build(6, edges, true)
}

fn build(nodes: usize, edges: Vec<Edge>, clean: bool) -> TestGraph {
    let mut g = GraphBuilder::new();
    for i in 0..nodes {
        let label = if i % 2 == 0 { "A" } else { "B" };
        let w = ((i * 37) % 100) as i64;
        let payload = match i {
            7 if !clean => None,
            11 if !clean => Some(Value::from(tuple![("id", "eleven"), ("w", w)])),
            _ => Some(Value::from(tuple![("id", i as i64), ("w", w)])),
        };
        g = g.node(format!("n{i}"), [label], payload);
    }
    for (k, e) in edges.iter().enumerate() {
        g = g.edge(
            format!("e{k}"),
            format!("n{}", e.src),
            format!("n{}", e.dst),
            e.labels.iter().copied(),
            Some(Value::from(tuple![("w", ((k * 13) % 100) as i64)])),
            if e.directed {
                EdgeDirection::Directed
            } else {
                EdgeDirection::Undirected
            },
        );
    }
    TestGraph {
        value: Value::from(Graph::from(g.build().expect("graph"))),
        nodes,
        edges,
    }
}

fn mode(strict: bool) -> EvaluationMode {
    if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    }
}

fn plan(query: &str, strict: bool) -> EvalPlan {
    let parsed = parse(query).expect("parse");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parsed).expect("lower");
    compile(mode(strict), &catalog, lowered).expect("compile")
}

type Outcome = (Result<Value, Vec<String>>, usize);

fn outcome(query: &str, strict: bool, g: &Value, limit: usize) -> Outcome {
    let ctx = CountingContext::new(tuple![("g", g.clone())].into(), limit);
    let result = plan(query, strict)
        .execute(&ctx)
        .map(|r| r.result)
        .map_err(|e| e.errors.iter().map(|e| e.to_string()).collect());
    (result, ctx.used())
}

fn count(pattern: &str, columns: &str) -> String {
    format!("SELECT COUNT(*) AS n FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS ({columns})) AS r")
}

fn is_counted(query: &str, strict: bool) -> bool {
    plan(query, strict)
        .to_dot_graph()
        .contains("EvalGraphCount")
}

/// The column of a reference query, whose rows are built.
const REFERENCE: &str = "ELEMENT_ID(a) || '' AS reference";

/// A path mode, a head, a quantified edge and a quantifier, as one pattern.
#[derive(Debug, Clone, Copy)]
struct Shape {
    mode: &'static str,
    head: &'static str,
    edge: &'static str,
    lower: usize,
    upper: usize,
}

impl Shape {
    fn pattern(&self) -> String {
        let Shape {
            mode,
            head,
            edge,
            lower,
            upper,
        } = self;
        format!("{mode} {head} {edge}{{{lower},{upper}}} (b)")
    }
}

/// The edge patterns, each with its directions, its label and whether the engine counts its
/// last level from the index.
struct EdgeSpec {
    pattern: &'static str,
    out: bool,
    into: bool,
    undirected: bool,
    label: Label,
}

#[derive(Clone, Copy)]
enum Label {
    Any,
    /// One label: the index lists its steps.
    Named(&'static str),
    /// A label test the index does not list, read over every step.
    Either(&'static str, &'static str),
    /// `!l`, read over every step.
    Not(&'static str),
    /// `%`, an edge with any label, read over every step.
    Labeled,
}

const EDGES: &[EdgeSpec] = &[
    EdgeSpec {
        pattern: "-[:E]->",
        out: true,
        into: false,
        undirected: false,
        label: Label::Named("E"),
    },
    EdgeSpec {
        pattern: "<-[:F]-",
        out: false,
        into: true,
        undirected: false,
        label: Label::Named("F"),
    },
    EdgeSpec {
        pattern: "~[:E]~",
        out: false,
        into: false,
        undirected: true,
        label: Label::Named("E"),
    },
    EdgeSpec {
        pattern: "-[]->",
        out: true,
        into: false,
        undirected: false,
        label: Label::Any,
    },
    EdgeSpec {
        pattern: "-[:E|F]->",
        out: true,
        into: false,
        undirected: false,
        label: Label::Either("E", "F"),
    },
    EdgeSpec {
        pattern: "-[:E]-",
        out: true,
        into: true,
        undirected: true,
        label: Label::Named("E"),
    },
    EdgeSpec {
        pattern: "-[:!E]->",
        out: true,
        into: false,
        undirected: false,
        label: Label::Not("E"),
    },
    EdgeSpec {
        pattern: "<-[:%]-",
        out: false,
        into: true,
        undirected: false,
        label: Label::Labeled,
    },
    EdgeSpec {
        pattern: "-[:Nope]->",
        out: true,
        into: false,
        undirected: false,
        label: Label::Named("Nope"),
    },
];

/// The steps `expand` reads and returns at `node`: the number read, and each returned edge
/// with its other end.
fn steps(g: &TestGraph, spec: &EdgeSpec, node: usize) -> (usize, Vec<(usize, usize)>) {
    let has = |e: &Edge, l: &str| e.labels.contains(&l);
    let listed = |e: &Edge| match spec.label {
        Label::Named(l) => has(e, l),
        _ => true,
    };
    let matches = |e: &Edge| match spec.label {
        Label::Any => true,
        Label::Named(l) => has(e, l),
        Label::Either(l, m) => has(e, l) || has(e, m),
        Label::Not(l) => !has(e, l),
        Label::Labeled => !e.labels.is_empty(),
    };
    let mut read = 0;
    let mut found = vec![];
    // In the order `expand` reads its slots: undirected, out, in.
    for (wanted, slot) in [(spec.undirected, 2), (spec.out, 0), (spec.into, 1)] {
        if !wanted {
            continue;
        }
        for (id, e) in g.edges.iter().enumerate() {
            let other = match slot {
                0 if e.directed && e.src == node => e.dst,
                1 if e.directed && e.dst == node => e.src,
                2 if !e.directed && e.src == node => e.dst,
                2 if !e.directed && e.dst == node => e.src,
                _ => continue,
            };
            if !listed(e) {
                continue;
            }
            read += 1;
            // A directed self-loop is listed out and in, and returned once.
            if slot == 1 && spec.out && other == node {
                continue;
            }
            if matches(e) {
                found.push((id, other));
            }
        }
    }
    (read, found)
}

/// The count and the work of `shape`'s unrolled count over `g` from `heads`, after the heads'
/// own work.
fn expected_work(g: &TestGraph, shape: &Shape, spec: &EdgeSpec, heads: &[usize]) -> (usize, usize) {
    let trail = shape.mode == "TRAIL";
    let one_slot = [spec.out, spec.into, spec.undirected]
        .iter()
        .filter(|w| **w)
        .count()
        == 1;
    let counted = one_slot && matches!(spec.label, Label::Any | Label::Named(_));
    let known = |l: &str| g.edges.iter().any(|e| e.labels.contains(&l));
    let never = matches!(spec.label, Label::Named(l) if !known(l));
    let mut level: Vec<(usize, Vec<usize>)> = heads.iter().map(|h| (*h, vec![])).collect();
    let (mut total, mut work) = (0, 0);
    for depth in 1..=shape.upper {
        let last = depth == shape.upper;
        let mut next = vec![];
        for (node, path) in &level {
            let except: &[usize] = if trail { path } else { &[] };
            let (read, found) = if never {
                (0, vec![])
            } else {
                steps(g, spec, *node)
            };
            if last && counted {
                if !never {
                    work += 1 + except.len();
                    total += found.iter().filter(|(e, _)| !except.contains(e)).count();
                }
                continue;
            }
            work += read;
            for (e, other) in found {
                if except.contains(&e) {
                    continue;
                }
                if last {
                    total += 1;
                } else {
                    work += 1;
                    let mut edges = path.clone();
                    edges.push(e);
                    next.push((other, edges));
                }
            }
        }
        if last {
            break;
        }
        if depth >= shape.lower {
            total += next.len();
        }
        if next.is_empty() {
            break;
        }
        level = next;
    }
    (total, work)
}

/// The heads of `head` over `g`, by node number.
fn heads(head: &str, g: &TestGraph) -> Vec<usize> {
    let query = format!(
        "SELECT VALUE r.id FROM GRAPH_TABLE (g MATCH {head} COLUMNS (ELEMENT_ID(a) AS id)) AS r"
    );
    let (Ok(Value::Bag(ids)), _) = outcome(&query, false, &g.value, usize::MAX) else {
        panic!("{query}");
    };
    let mut heads: Vec<usize> = ids
        .iter()
        .map(|id| match id {
            Value::String(s) => s[1..].parse().expect("a node id"),
            other => panic!("{other:?}"),
        })
        .collect();
    heads.sort_unstable();
    assert!(heads.len() <= g.nodes);
    heads
}

/// The number `n` of a `COUNT(*) AS n` result.
fn rows_of(value: &Value) -> usize {
    let Value::Bag(rows) = value else {
        panic!("{value:?}")
    };
    let Some(Value::Tuple(row)) = rows.iter().next() else {
        panic!("{value:?}")
    };
    match row.get(&partiql_value::BindingsName::CaseSensitive("n".into())) {
        Some(Value::Integer(n)) => usize::try_from(*n).expect("a count"),
        other => panic!("{other:?}"),
    }
}

/// Checks `shape` over `g` in `strict` mode at `budgets`, or at every budget up to one past its
/// work when `budgets` is `None`.
#[track_caller]
fn check(shape: &Shape, spec: &EdgeSpec, g: &TestGraph, strict: bool, budgets: Option<&[usize]>) {
    let pattern = shape.pattern();
    let counted = count(&pattern, "1 AS k");
    let reference = count(&pattern, REFERENCE);
    assert!(is_counted(&counted, strict), "{counted}");
    assert!(!is_counted(&reference, strict), "{reference}");
    let (expected, _) = outcome(&reference, strict, &g.value, usize::MAX);
    let (result, used) = outcome(&counted, strict, &g.value, usize::MAX);
    assert_eq!(result, expected, "strict {strict}: {pattern}");
    if let Ok(rows) = &expected {
        // The heads' work is that of the same head with a step the graph has no label for,
        // which reads nothing. It is quantified, since counts by label answer a plain step
        // without finding the heads.
        let head_only = count(
            &format!("{} {} -[:Nope]->{{1,1}} (b)", shape.mode, shape.head),
            "1 AS k",
        );
        let (_, head_work) = outcome(&head_only, strict, &g.value, usize::MAX);
        let (total, work) = expected_work(g, shape, spec, &heads(shape.head, g));
        assert_eq!(total, rows_of(rows), "strict {strict}: {pattern}");
        assert_eq!(used, head_work + work, "strict {strict}: {pattern}");
    }
    let all: Vec<usize> = (0..=used + 1).collect();
    for &limit in budgets.unwrap_or(&all) {
        let (result, spent) = outcome(&counted, strict, &g.value, limit);
        if limit >= used {
            assert_eq!(
                (&result, spent),
                (&expected, used),
                "strict {strict} at limit {limit}: {pattern}"
            );
            continue;
        }
        let errors = result.expect_err("over the budget");
        let (failed, reference_used) = outcome(&reference, strict, &g.value, limit);
        if reference_used > limit {
            assert_eq!(
                Err(errors),
                failed,
                "strict {strict} at limit {limit}: {pattern}"
            );
        } else {
            assert!(
                errors
                    .iter()
                    .any(|e| e.contains(&format!("limit of {limit} "))),
                "strict {strict} at limit {limit}: {pattern}: {errors:?}"
            );
        }
    }
}

const QUANTIFIERS: &[(usize, usize)] = &[(1, 1), (1, 2), (1, 3), (1, 4), (2, 3), (3, 4)];

const HEADS: &[&str] = &[
    "(a)",
    "(a:A)",
    "(a WHERE a.w < 30)",
    // Seeded from the index.
    "(a WHERE a.id = 3)",
];

#[test]
fn an_unrolled_count_is_the_search_at_every_budget() {
    let g = graph(false);
    let clean = graph(true);
    for mode in ["WALK", "TRAIL"] {
        for (lower, upper) in [(1, 3), (2, 4)] {
            for spec in &EDGES[..3] {
                for head in ["(a WHERE a.id = 3)", "(a WHERE a.w < 30)"] {
                    let shape = Shape {
                        mode,
                        head,
                        edge: spec.pattern,
                        lower,
                        upper,
                    };
                    check(&shape, spec, &g, false, None);
                    check(&shape, spec, &clean, true, None);
                }
            }
        }
    }
}

#[test]
fn an_unrolled_count_is_the_search_for_every_shape() {
    let graphs = [graph(false), graph(true), dense()];
    for g in &graphs {
        for mode in ["WALK", "TRAIL"] {
            for &(lower, upper) in QUANTIFIERS {
                for spec in EDGES {
                    for head in HEADS {
                        let shape = Shape {
                            mode,
                            head,
                            edge: spec.pattern,
                            lower,
                            upper,
                        };
                        for strict in [false, true] {
                            // Strict mode on the mixed graph raises the head's WHERE errors. The
                            // search first charges for its program, 15 units for a single step, so
                            // at a budget from 19 to 33 it stops before a head whose WHERE fails,
                            // and the count after it.
                            let budgets = [0, 1, 2, 7, 16, 64, 300];
                            check(&shape, spec, g, strict, Some(&budgets));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn a_dense_graph_counts_four_levels() {
    // From every node of the dense graph, TRAIL and WALK of up to 4 edges differ only by the
    // paths that reuse an edge.
    let g = dense();
    let walk = outcome(
        &count("WALK (a) -[:E]->{1,4} (b)", "1 AS k"),
        false,
        &g.value,
        usize::MAX,
    );
    let trail = outcome(
        &count("TRAIL (a) -[:E]->{1,4} (b)", "1 AS k"),
        false,
        &g.value,
        usize::MAX,
    );
    let (walk_rows, trail_rows) = (
        rows_of(walk.0.as_ref().unwrap()),
        rows_of(trail.0.as_ref().unwrap()),
    );
    assert!(trail_rows < walk_rows, "{trail_rows} {walk_rows}");
    // The count does less work than the search that builds the same rows.
    let (_, searched) = outcome(
        &count("TRAIL (a) -[:E]->{1,4} (b)", REFERENCE),
        false,
        &g.value,
        usize::MAX,
    );
    assert!(trail.1 * 10 < searched, "{} {searched}", trail.1);
}

#[test]
fn a_group_in_trail_mode_checks_nothing_more() {
    // A repetition of `(TRAIL () -[:E]-> ())` has one edge, so its own `TRAIL` checks nothing:
    // only the root's mode decides whether an edge may repeat. As in the test at every budget,
    // strict mode runs on the graph whose WHEREs raise no error: the count and the search stop
    // at different budgets, so below its work one can reach a node's error the other does not.
    let (mixed, clean, dense) = (graph(false), graph(true), dense());
    for mode in ["WALK", "TRAIL"] {
        let shape = Shape {
            mode,
            head: "(a WHERE a.w < 30)",
            edge: "(TRAIL () -[:E]-> ())",
            lower: 1,
            upper: 3,
        };
        check(&shape, &EDGES[0], &mixed, false, None);
        for g in [&clean, &dense] {
            for strict in [false, true] {
                check(&shape, &EDGES[0], g, strict, None);
            }
        }
    }
}

/// Patterns that are searched, with the work of the search.
const SEARCHED: &[&str] = &[
    "WALK (a) -[:E]->{1,5} (b)",
    "WALK (a) -[:E]->{0,3} (b)",
    "ACYCLIC (a) -[:E]->{1,3} (b)",
    "SIMPLE (a) -[:E]->{1,3} (b)",
    "WALK (a) -[:E]->{1,3} (b:A)",
    "WALK (a) -[:E]->{1,3} (b WHERE b.w > 20)",
    "WALK (a) -[e:E WHERE e.w > 20]->{1,3} (b)",
    "WALK (a) ((x:A) -[:E]-> ()){1,3} (b)",
    "WALK (a) -[:E]->{1,3} (a)",
    "WALK (a) -[:E]->{1,3} (b) -[:F]-> (c)",
    "WALK (a) (() -[e:E]-> () WHERE e.w < 50){1,3} (b)",
    "WALK (a) (ACYCLIC () -[:E]-> ()){1,3} (b)",
    // A WHERE on the whole path.
    "WALK (a) -[:E]->{1,3} (b) WHERE a.w < b.w",
    "TRAIL ((a) -[:E]->{1,3} (b) WHERE a.w < b.w)",
];

#[test]
fn other_quantified_shapes_are_searched() {
    let g = graph(false);
    for pattern in SEARCHED {
        let counted = count(pattern, "1 AS k");
        let reference = count(pattern, REFERENCE);
        for strict in [false, true] {
            assert!(is_counted(&counted, strict), "{counted}");
            let (_, used) = outcome(&reference, strict, &g.value, usize::MAX);
            for limit in [0, 1, used / 2, used, usize::MAX] {
                assert_eq!(
                    outcome(&counted, strict, &g.value, limit),
                    outcome(&reference, strict, &g.value, limit),
                    "strict {strict} at limit {limit}: {pattern}"
                );
            }
        }
    }
}
