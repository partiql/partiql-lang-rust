use crate::graph::bind_name::BindNameExt;
use crate::ValueExpr;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use std::fmt::Debug;
use std::num::NonZeroU32;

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
    /// A path pattern with a quantifier, or with a path mode on a parenthesized part of it
    /// (SQL/PGQ §10.6, §10.7). Its path mode, WHERE and quantifier are those of the root group.
    Group(PathGroup),
    /// A selective path pattern: a path pattern with a search prefix other than `ALL`
    /// (SQL/PGQ §10.5 SR 4), whose matches are selected per partition by §9.8. The root group
    /// has the prefix's path mode, no WHERE and no quantifier. It is always one of the
    /// patterns of a [`PathPatternMatch::Graph`], so that the graph pattern's WHERE runs after
    /// selection (§4.7.6).
    Selective(SearchPrefix, PathGroup),
}

/// What a search prefix selects from each partition of a selective path pattern's matches
/// (SQL/PGQ §9.8 GR 13). Every prefix other than `ALL` is one of these with a count
/// (§10.5 SR 2).
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum SearchKind {
    /// `ANY N`: any N paths. `ANY` is `ANY 1`.
    Any,
    /// `SHORTEST N PATHS`: the N shortest paths. `ANY SHORTEST` is `SHORTEST 1 PATH`.
    ShortestPaths,
    /// `SHORTEST N GROUPS`: every path of the N smallest lengths. `ALL SHORTEST` is
    /// `SHORTEST 1 GROUP`.
    ShortestGroups,
}

/// A search prefix in its normal form (SQL/PGQ §10.5 SR 2c): a kind and a positive count.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct SearchPrefix {
    /// What the prefix selects.
    pub kind: SearchKind,
    /// How many paths, or for [`SearchKind::ShortestGroups`] how many lengths, it keeps per
    /// partition.
    pub count: NonZeroU32,
}

impl SearchPrefix {
    /// A prefix that keeps `count` of `kind` per partition.
    pub fn new(kind: SearchKind, count: NonZeroU32) -> Self {
        SearchPrefix { kind, count }
    }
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
            PathPatternMatch::Group(g) | PathPatternMatch::Selective(_, g) => {
                let mut binders = vec![];
                g.collect_binders(&mut binders);
                binders
            }
        }
    }
}

/// A part of a [`PathGroup`]: a node pattern, an edge pattern, or a parenthesized path.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum PathElement {
    /// A node pattern.
    Node(NodeMatch),
    /// An edge pattern, with the directions it matches.
    Edge(DirectionFilter, EdgeMatch),
    /// A parenthesized path, or the body of a quantifier.
    Group(Box<PathGroup>),
}

/// How often a [`PathGroup`] repeats: from `lower` to `upper` times, with no upper bound when
/// `upper` is `None` (SQL/PGQ §10.7).
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct Quantifier {
    /// The fewest repetitions.
    pub lower: u32,
    /// The most repetitions; `None` for no upper bound.
    pub upper: Option<u32>,
}

impl Quantifier {
    /// A quantifier from `lower` to `upper` repetitions.
    pub fn new(lower: u32, upper: Option<u32>) -> Self {
        Quantifier { lower, upper }
    }
}

/// A path pattern, or a parenthesized path inside one, as a tree: its parts in order, its path
/// mode, its WHERE clause and how often it repeats. Every edge has a node pattern on each side,
/// and a root path pattern starts and ends with a node pattern. A node pattern next to a group
/// binds the same vertex as the group's first or last node (§9.6 GR 16b).
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct PathGroup {
    /// The parts, in order.
    pub elements: Vec<PathElement>,
    /// The path mode of each instance of the group; `Walk` restricts nothing.
    pub mode: PathMode,
    /// The parenthesized WHERE, evaluated as each instance of the group ends. For a root path
    /// pattern, the graph pattern's WHERE.
    pub filter: ValueFilter,
    /// How often the group repeats; `None` for exactly once.
    pub quantifier: Option<Quantifier>,
    /// The variables declared outside the group that its WHERE reads. Each binds one element
    /// there: one declared in this path pattern, outside the repetitions of the group, or in
    /// another path pattern.
    #[cfg_attr(feature = "serde", serde(default))]
    pub outside: Vec<BindSpec>,
}

impl PathGroup {
    /// A group of `elements` with path mode `mode`, WHERE clause `filter` and `quantifier`.
    pub fn new(
        elements: Vec<PathElement>,
        mode: PathMode,
        filter: ValueFilter,
        quantifier: Option<Quantifier>,
    ) -> Self {
        PathGroup {
            elements,
            mode,
            filter,
            quantifier,
            outside: vec![],
        }
    }

    /// Appends each binder of the group to `binders` once, in the order it first appears.
    fn collect_binders<'a>(&'a self, binders: &mut Vec<&'a BindSpec>) {
        for element in &self.elements {
            let binder = match element {
                PathElement::Node(n) => &n.binder,
                PathElement::Edge(_, e) => &e.binder,
                PathElement::Group(g) => {
                    g.collect_binders(binders);
                    continue;
                }
            };
            if !binders.contains(&binder) {
                binders.push(binder);
            }
        }
    }

    /// The fewest edges one instance of the group matches, without its own quantifier.
    pub fn min_edges(&self) -> u64 {
        self.elements.iter().fold(0u64, |n, element| {
            n.saturating_add(match element {
                PathElement::Node(_) => 0,
                PathElement::Edge(..) => 1,
                PathElement::Group(g) => {
                    let lower = g.quantifier.map_or(1, |q| q.lower);
                    u64::from(lower).saturating_mul(g.min_edges())
                }
            })
        })
    }

    /// Checks the rules every search of a root group relies on: each quantifier bound is at
    /// most `max_bound`, an upper bound is at least the lower one, an unbounded quantifier sits
    /// in a restrictive path mode (or `different_edges` holds) and repeats at least one edge,
    /// every group has parts, with the root's first and last parts node patterns, the root is
    /// not quantified, and groups nest at most `max_depth` deep. The
    /// graph analysis pass checks the same rules; a plan built another way is checked here.
    pub fn check(
        &self,
        max_bound: u32,
        max_depth: usize,
        different_edges: bool,
    ) -> Result<(), &'static str> {
        self.check_root(max_bound, max_depth, different_edges)
    }

    /// The checks of [`Self::check`] for the root group of a selective path pattern
    /// ([`PathPatternMatch::Selective`]), where an unbounded quantifier needs no restrictive
    /// path mode, since the search prefix keeps the selected matches finite (§10.4 SR 14c).
    /// Every other rule holds, so an unbounded quantifier still repeats at least one edge, and
    /// the root has no WHERE, since the graph pattern's runs after selection.
    pub fn check_selective(&self, max_bound: u32, max_depth: usize) -> Result<(), &'static str> {
        // The graph pattern's WHERE runs after selection (§4.7.6), so the root has none.
        if !matches!(self.filter, ValueFilter::Always) {
            return Err("a WHERE on its root");
        }
        self.check_root(max_bound, max_depth, true)
    }

    /// `unbounded_allowed`: `DIFFERENT EDGES` or a search prefix makes an unbounded quantifier
    /// legal outside a restrictive path mode (§10.4 SR 14c and d).
    fn check_root(
        &self,
        max_bound: u32,
        max_depth: usize,
        unbounded_allowed: bool,
    ) -> Result<(), &'static str> {
        if !matches!(self.elements.first(), Some(PathElement::Node(_)))
            || !matches!(self.elements.last(), Some(PathElement::Node(_)))
        {
            return Err("a path pattern that does not start and end with a node pattern");
        }
        if self.quantifier.is_some() {
            return Err("a quantified path pattern");
        }
        // How deep groups nest inside the root, without recursion, before the recursive checks
        // below.
        let mut stack = vec![(self, 0usize)];
        while let Some((group, depth)) = stack.pop() {
            if depth > max_depth {
                return Err("groups nested too deep");
            }
            for element in &group.elements {
                if let PathElement::Group(inner) = element {
                    stack.push((inner, depth + 1));
                }
            }
        }
        self.check_group(max_bound, unbounded_allowed, self.mode != PathMode::Walk)
    }

    fn check_group(
        &self,
        max_bound: u32,
        unbounded_allowed: bool,
        restrictive: bool,
    ) -> Result<(), &'static str> {
        if self.elements.is_empty() {
            return Err("an empty group");
        }
        let restrictive = restrictive || self.mode != PathMode::Walk;
        for element in &self.elements {
            if let PathElement::Group(g) = element {
                if let Some(q) = g.quantifier {
                    if q.lower > max_bound || q.upper.is_some_and(|u| u > max_bound || u < q.lower)
                    {
                        return Err("a quantifier with a bound out of range");
                    }
                    if q.upper.is_none() {
                        // The group's own mode applies to one repetition, not to all of them.
                        if !restrictive && !unbounded_allowed {
                            return Err("an unbounded quantifier outside a restrictive path mode");
                        }
                        if g.min_edges() == 0 {
                            return Err("an unbounded quantifier that can repeat no edge");
                        }
                    }
                }
                g.check_group(max_bound, unbounded_allowed, restrictive)?;
            }
        }
        Ok(())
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

    /// A plan built without the planner fails the search check unless it follows its rules.
    #[test]
    fn group_check() {
        let edge = |e: &str| {
            PathElement::Edge(
                DirectionFilter::R,
                EdgeMatch {
                    binder: BindSpec(e.into()),
                    spec: EdgeFilter {
                        label: LabelFilter::Always,
                        filter: ValueFilter::Always,
                    },
                },
            )
        };
        let n = |name: &str| PathElement::Node(node(name));
        let body = |q: Quantifier, mode: PathMode| {
            PathElement::Group(Box::new(PathGroup::new(
                vec![n("x"), edge("e"), n("y")],
                mode,
                ValueFilter::Always,
                Some(q),
            )))
        };
        let root = |inner: PathElement, mode: PathMode| {
            PathGroup::new(vec![n("a"), inner, n("b")], mode, ValueFilter::Always, None)
        };
        let unbounded = Quantifier::new(0, None);
        assert_eq!(
            root(
                body(Quantifier::new(1, Some(3)), PathMode::Walk),
                PathMode::Walk
            )
            .check(1000, 256, false),
            Ok(())
        );
        assert_eq!(
            root(body(unbounded, PathMode::Walk), PathMode::Trail).check(1000, 256, false),
            Ok(())
        );
        assert_eq!(
            root(body(unbounded, PathMode::Walk), PathMode::Walk).check(1000, 256, true),
            Ok(())
        );
        assert!(root(body(unbounded, PathMode::Walk), PathMode::Walk)
            .check(1000, 256, false)
            .is_err());
        // The group's own mode bounds one repetition, not all of them.
        assert!(root(body(unbounded, PathMode::Trail), PathMode::Walk)
            .check(1000, 256, false)
            .is_err());
        assert!(root(
            body(Quantifier::new(1, Some(1001)), PathMode::Walk),
            PathMode::Walk
        )
        .check(1000, 256, false)
        .is_err());
        let empty = PathElement::Group(Box::new(PathGroup::new(
            vec![],
            PathMode::Walk,
            ValueFilter::Always,
            Some(Quantifier::new(1, Some(2))),
        )));
        assert!(root(empty, PathMode::Walk).check(1000, 256, false).is_err());
        let no_edge = PathElement::Group(Box::new(PathGroup::new(
            vec![n("x")],
            PathMode::Walk,
            ValueFilter::Always,
            Some(unbounded),
        )));
        assert!(root(no_edge, PathMode::Trail)
            .check(1000, 256, false)
            .is_err());
        let mut quantified = root(
            body(Quantifier::new(1, Some(3)), PathMode::Walk),
            PathMode::Walk,
        );
        quantified.quantifier = Some(Quantifier::new(2, Some(2)));
        assert!(quantified.check(1000, 256, false).is_err());
        let mut deep = PathGroup::new(
            vec![n("x"), edge("e"), n("y")],
            PathMode::Walk,
            ValueFilter::Always,
            None,
        );
        for _ in 0..300 {
            deep = PathGroup::new(
                vec![PathElement::Group(Box::new(deep))],
                PathMode::Walk,
                ValueFilter::Always,
                None,
            );
        }
        assert!(root(PathElement::Group(Box::new(deep)), PathMode::Walk)
            .check(1000, 256, false)
            .is_err());
        let headless = PathGroup::new(vec![edge("e")], PathMode::Walk, ValueFilter::Always, None);
        assert!(headless.check(1000, 256, false).is_err());

        // §10.4 SR 14c: a search prefix allows an unbounded quantifier under WALK, and every
        // other rule still holds.
        assert_eq!(
            root(body(unbounded, PathMode::Walk), PathMode::Walk).check_selective(1000, 256),
            Ok(())
        );
        let no_edge = PathElement::Group(Box::new(PathGroup::new(
            vec![n("x")],
            PathMode::Walk,
            ValueFilter::Always,
            Some(unbounded),
        )));
        assert!(root(no_edge, PathMode::Walk)
            .check_selective(1000, 256)
            .is_err());
        assert!(quantified.check_selective(1000, 256).is_err());
        assert!(headless.check_selective(1000, 256).is_err());
        let mut filtered = root(body(unbounded, PathMode::Walk), PathMode::Walk);
        filtered.filter = ValueFilter::Filter(vec![]);
        assert_eq!(
            filtered.check_selective(1000, 256),
            Err("a WHERE on its root")
        );
        assert!(root(
            body(Quantifier::new(1, Some(1001)), PathMode::Walk),
            PathMode::Walk
        )
        .check_selective(1000, 256)
        .is_err());
    }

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

    /// A join plan step: the pattern, and each key's (joined, added) positions and variable.
    type PlanStep = (usize, Vec<((usize, usize), usize)>);

    fn plan(patterns: Vec<PathPatternMatch>) -> Vec<PlanStep> {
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
