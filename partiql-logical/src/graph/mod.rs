use crate::graph::bind_name::BindNameExt;
use crate::ValueExpr;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use std::fmt::Debug;

pub mod bind_name;

/// A plan specification for an edge's direction filtering.
#[allow(clippy::upper_case_acronyms)]
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum DirectionFilter {
    L,   // <-
    U,   //  ~
    R,   //  ->
    LU,  // <~
    UR,  //  ~>
    LR,  // <->
    LUR, //  -
}

/// A plan specification for a path's matching mode.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum PathMode {
    /// No filtering of edges/nodes.
    Walk,
    /// No repeated edges.
    Trail,
    /// No repeated nodes.
    Acyclic,
    /// No repeated nodes, except that the ﬁrst and last nodes may be the same.
    Simple,
}

/// A plan specification for bind names.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct BindSpec(pub String);

impl BindSpec {
    /// `true` if a bind name is 'anonymous'. Anonymous bind names are stand-ins in places
    /// where the graph match expression doesn't explicitly include a bind name variable.
    pub fn is_anon(&self) -> bool {
        self.0.is_anon()
    }
}

/// A plan specification for label filtering.
#[derive(Default, Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum LabelFilter {
    /// No label expression: every element matches, labeled or not.
    #[default]
    Always,
    /// The wildcard label `%`: an element with at least one label matches (SQL/PGQ §9.4
    /// SR 2)b), NOTE 58).
    AnyLabel,
    Named(String),
    Negated(Box<LabelFilter>),
    Conjunction(Vec<LabelFilter>),
    Disjunction(Vec<LabelFilter>),
    Never,
}

/// A plan specification for value filtering.
#[derive(Default, Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ValueFilter {
    #[default]
    Always,
    Filter(Vec<ValueExpr>),
}

impl ValueFilter {
    pub fn and(mut self, other: ValueFilter) -> ValueFilter {
        self.extend(other);
        self
    }

    pub fn extend(&mut self, other: ValueFilter) {
        match other {
            ValueFilter::Always => {}
            ValueFilter::Filter(rhs) => match self {
                ValueFilter::Always => {
                    *self = ValueFilter::Filter(rhs);
                }
                ValueFilter::Filter(lhs) => {
                    lhs.extend(rhs);
                }
            },
        }
    }
}

/// A plan specification for node label & value filtering.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct NodeFilter {
    pub label: LabelFilter,
    pub filter: ValueFilter,
}

/// A plan specification for edge label & value filtering.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct EdgeFilter {
    pub label: LabelFilter,
    pub filter: ValueFilter,
}

/// A plan specification for triple (node, edge, node) matching.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct TripleFilter {
    pub lhs: NodeFilter,
    pub e: EdgeFilter,
    pub rhs: NodeFilter,
}

/// A plan specification for 'step' (triple + edge direction) matching.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct StepFilter {
    pub dir: DirectionFilter,
    pub triple: TripleFilter,
}

/// A plan specification for 'path patterns' (i.e., sequences of 'node edge node's) matching.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct PathPattern {
    pub head: NodeMatch,
    pub tail: Vec<(DirectionFilter, EdgeMatch, NodeMatch)>,
    pub filter: ValueFilter,
    pub mode: PathMode,
}

/// A plan specification for node matching.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct NodeMatch {
    pub binder: BindSpec,
    pub spec: NodeFilter,
}

/// A plan specification for edge matching.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct EdgeMatch {
    pub binder: BindSpec,
    pub spec: EdgeFilter,
}

/// A plan specification for path (i.e., node, edge, node) matching.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct TripleMatch {
    pub binders: (BindSpec, BindSpec, BindSpec),
    pub spec: StepFilter,
    pub filter: ValueFilter,
    pub path_mode: PathMode,
}

/// A plan specification for path (i.e., node, edge, node) matching.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct TripleSeriesMatch {
    pub triples: Vec<TripleMatch>,
    pub filter: ValueFilter,
    pub path_mode: PathMode,
}

/// A plan specification for path patterns (i.e., sequences of [`TripleMatch`]s) matching.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum PathPatternMatch {
    Node(NodeMatch),
    Match(TripleMatch),
    Concat(Vec<TripleSeriesMatch>, PathMode),
    /// Several path patterns, joined on the variables they share, or one path pattern with an
    /// explicit match mode (SQL/PGQ §10.4).
    Graph(GraphPatternMatch),
}

impl PathPatternMatch {
    /// The binders of the path, in order: its head node, then each edge and the node after
    /// it. For a [`PathPatternMatch::Graph`], the binders of its path patterns in order.
    pub fn binders(&self) -> Vec<&BindSpec> {
        match self {
            PathPatternMatch::Node(n) => vec![&n.binder],
            PathPatternMatch::Match(m) => vec![&m.binders.0, &m.binders.1, &m.binders.2],
            PathPatternMatch::Concat(series, _) => {
                let mut binders = vec![];
                for triple in series.iter().flat_map(|s| s.triples.iter()) {
                    if binders.is_empty() {
                        binders.push(&triple.binders.0);
                    }
                    binders.push(&triple.binders.1);
                    binders.push(&triple.binders.2);
                }
                binders
            }
            PathPatternMatch::Graph(g) => g.patterns.iter().flat_map(|p| p.binders()).collect(),
        }
    }
}

/// How a graph pattern may bind edges (SQL/PGQ §4.7.9, §10.4).
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum MatchMode {
    /// No restriction on matched elements: the default (implementation-defined ID022).
    RepeatableElements,
    /// No edge is bound at two positions of a match (feature G002).
    DifferentEdges,
}

/// A graph pattern of several path patterns, matched one by one and joined on the variables
/// they share (SQL/PGQ §4.7.6, §10.4 GR 6 and 7), or with no shared variable crossed.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct GraphPatternMatch {
    /// One per path pattern, in the order written. None is a [`PathPatternMatch::Graph`].
    pub patterns: Vec<PathPatternMatch>,
    /// The graph pattern's WHERE clause, evaluated on each joined match (§10.4 GR 9b).
    pub filter: ValueFilter,
    /// The match mode.
    pub match_mode: MatchMode,
}

impl GraphPatternMatch {
    /// A graph pattern of `patterns`, in the order written, with the graph pattern's WHERE
    /// clause `filter` and its match mode.
    pub fn new(
        patterns: Vec<PathPatternMatch>,
        filter: ValueFilter,
        match_mode: MatchMode,
    ) -> Self {
        GraphPatternMatch {
            patterns,
            filter,
            match_mode,
        }
    }

    /// The order to join the path patterns in, and the keys of each join. The first step is
    /// path pattern 0, with no keys. Each later step adds the first remaining path pattern
    /// that shares a named variable with those already joined, or else the first remaining
    /// one, which is crossed with them. A key compares the first position of a shared name in
    /// the added path pattern with its first position in the joined ones.
    pub fn join_plan(&self) -> Vec<JoinStep> {
        // The named binders of each path pattern, each at its first position.
        let named: Vec<Vec<(usize, &BindSpec)>> = self
            .patterns
            .iter()
            .map(|p| {
                let mut seen: Vec<(usize, &BindSpec)> = vec![];
                for (pos, b) in p.binders().into_iter().enumerate() {
                    if !b.is_anon() && seen.iter().all(|(_, s)| *s != b) {
                        seen.push((pos, b));
                    }
                }
                seen
            })
            .collect();
        // Each name already joined, at its first position: (path pattern, position).
        let mut joined: std::collections::HashMap<&str, (usize, usize)> =
            std::collections::HashMap::new();
        let mut steps: Vec<JoinStep> = Vec::with_capacity(self.patterns.len());
        let mut remaining: Vec<usize> = (0..self.patterns.len()).collect();
        while !remaining.is_empty() {
            let pick = remaining
                .iter()
                .position(|p| {
                    named[*p]
                        .iter()
                        .any(|(_, b)| joined.contains_key(b.0.as_str()))
                })
                .unwrap_or(0);
            let pattern = remaining.remove(pick);
            let keys = named[pattern]
                .iter()
                .filter_map(|(pos, b)| {
                    joined.get(b.0.as_str()).map(|at| JoinKey {
                        joined: *at,
                        added: *pos,
                    })
                })
                .collect();
            for (pos, b) in &named[pattern] {
                joined.entry(b.0.as_str()).or_insert((pattern, *pos));
            }
            steps.push(JoinStep { pattern, keys });
        }
        steps
    }
}

/// One step of a join of path patterns: the path pattern added, and the keys it joins on.
#[derive(Debug, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub struct JoinStep {
    /// The index of the path pattern added.
    pub pattern: usize,
    /// The keys to join on; none for the first step, and for a cross product.
    pub keys: Vec<JoinKey>,
}

impl JoinStep {
    /// A join step that adds path pattern `pattern`, joining on `keys`.
    pub fn new(pattern: usize, keys: Vec<JoinKey>) -> Self {
        JoinStep { pattern, keys }
    }
}

/// A key of a join: a shared variable, by its position in a path pattern already joined and
/// its position in the path pattern added.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub struct JoinKey {
    /// The index of a path pattern already joined, and the variable's position in it.
    pub joined: (usize, usize),
    /// The variable's position in the path pattern added.
    pub added: usize,
}

impl JoinKey {
    /// A key that compares position `joined.1` of joined path pattern `joined.0` with
    /// position `added` of the path pattern added.
    pub fn new(joined: (usize, usize), added: usize) -> Self {
        JoinKey { joined, added }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str) -> NodeMatch {
        NodeMatch {
            binder: BindSpec(name.to_string()),
            spec: NodeFilter {
                label: LabelFilter::Always,
                filter: ValueFilter::Always,
            },
        }
    }

    fn step(l: &str, e: &str, r: &str) -> PathPatternMatch {
        let edge = EdgeFilter {
            label: LabelFilter::Always,
            filter: ValueFilter::Always,
        };
        PathPatternMatch::Match(TripleMatch {
            binders: (BindSpec(l.into()), BindSpec(e.into()), BindSpec(r.into())),
            spec: StepFilter {
                dir: DirectionFilter::R,
                triple: TripleFilter {
                    lhs: node(l).spec,
                    e: edge,
                    rhs: node(r).spec,
                },
            },
            filter: ValueFilter::Always,
            path_mode: PathMode::Walk,
        })
    }

    fn plan(patterns: Vec<PathPatternMatch>) -> Vec<(usize, Vec<((usize, usize), usize)>)> {
        GraphPatternMatch::new(patterns, ValueFilter::Always, MatchMode::RepeatableElements)
            .join_plan()
            .into_iter()
            .map(|s| {
                (
                    s.pattern,
                    s.keys.iter().map(|k| (k.joined, k.added)).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn join_plan_in_written_order() {
        // (d)-[a]->(f), (f)-[b]->(s): join on f, at position 2 of pattern 0 and 0 of pattern 1.
        let p = plan(vec![step("d", "a", "f"), step("f", "b", "s")]);
        assert_eq!(p, vec![(0, vec![]), (1, vec![((0, 2), 0)])]);
    }

    #[test]
    fn join_plan_takes_patterns_that_share_a_variable_first() {
        // (a), (b), (a)-[e]->(b): the third pattern joins the first, then the second joins on b.
        let p = plan(vec![
            PathPatternMatch::Node(node("a")),
            PathPatternMatch::Node(node("b")),
            step("a", "e", "b"),
        ]);
        assert_eq!(
            p,
            vec![(0, vec![]), (2, vec![((0, 0), 0)]), (1, vec![((2, 2), 0)])]
        );
    }

    #[test]
    fn join_plan_crosses_patterns_with_no_shared_variable() {
        let p = plan(vec![
            PathPatternMatch::Node(node("a")),
            PathPatternMatch::Node(node("b")),
            PathPatternMatch::Node(node(&bind_name::FreshBinder::default().node())),
        ]);
        assert_eq!(p, vec![(0, vec![]), (1, vec![]), (2, vec![])]);
    }
}
