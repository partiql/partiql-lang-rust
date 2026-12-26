use crate::kernel::Comparison;
use crate::string_graph::StringGraphTypes;
use crate::types::GraphTypes;
use partiql_graph_store::ElemKind;
use partiql_logical::graph::bind_name::BindNameExt;
use std::fmt::Debug;
use std::hash::Hash;

pub use partiql_logical::graph::{SearchKind, SearchPrefix};

/// A plan specification for an edge's direction filtering.
#[allow(clippy::upper_case_acronyms)]
#[derive(Debug, Clone, Copy)]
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
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub struct BindSpec<GT: GraphTypes>(pub GT::Binder);

/// A plan specification for label filtering.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub enum LabelFilter<GT: GraphTypes> {
    /// No label expression: every element matches, labeled or not.
    #[default]
    Always,
    /// The wildcard label `%`: an element with at least one label matches.
    AnyLabel,
    Named(GT::Label),
    Negated(Box<LabelFilter<GT>>),
    Disjunction(Vec<LabelFilter<GT>>),
    Conjunction(Vec<LabelFilter<GT>>),
    Never,
}

/// Whether an element satisfies `filter` (SQL/PGQ §9.4), given whether it has any label and a
/// test for each named label.
pub fn label_filter_matches<GT: GraphTypes>(
    filter: &LabelFilter<GT>,
    has_any_label: bool,
    has_label: &impl Fn(&GT::Label) -> bool,
) -> bool {
    let matches = |f: &LabelFilter<GT>| label_filter_matches(f, has_any_label, has_label);
    match filter {
        LabelFilter::Always => true,
        LabelFilter::Never => false,
        LabelFilter::AnyLabel => has_any_label,
        LabelFilter::Named(l) => has_label(l),
        LabelFilter::Negated(inner) => !matches(inner),
        LabelFilter::Disjunction(inner) => inner.iter().any(matches),
        LabelFilter::Conjunction(inner) => inner.iter().all(matches),
    }
}

/// One expression of a WHERE clause, by its index in the table of the engine that compiled it.
/// The plan holds no expression, so any engine can run it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FilterId(pub u32);

/// The expressions of one WHERE clause, true when each of them is, tested in order.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Where {
    pub exprs: Box<[FilterId]>,
    /// The units of work that testing it once costs: one for each variable of the pattern that it
    /// reads, and at least one. An element of a group costs one more.
    pub units: usize,
}

impl Where {
    /// A WHERE of `exprs`, which read `variables` variables of the pattern.
    pub fn new(exprs: Box<[FilterId]>, variables: usize) -> Self {
        Where {
            exprs,
            units: variables.max(1),
        }
    }
}

/// A plan specification for value filtering.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub enum ValueFilter {
    #[default]
    Always,
    /// True when the WHERE is.
    Filter(Where),
    /// The WHERE of a series of steps whose one expression only compares properties: the
    /// expression, and the comparisons it is the `AND` of. An evaluator may answer it from them
    /// ([`GraphHost::property`](crate::GraphHost::property)), without the engine that compiled
    /// it. It stands only as the filter of a [`PathPatternMatch::Concat`].
    Compare(Where, Box<[Comparison]>),
}

impl ValueFilter {
    /// The WHERE that must be true, if there is one.
    pub fn condition(&self) -> Option<&Where> {
        match self {
            ValueFilter::Always => None,
            ValueFilter::Filter(filter) | ValueFilter::Compare(filter, _) => Some(filter),
        }
    }
}

/// A plan specification for node label & value filtering.
#[derive(Debug, Clone)]
pub struct NodeFilter<GT: GraphTypes> {
    pub label: LabelFilter<GT>,
    pub filter: ValueFilter,
}

/// A plan specification for edge label & value filtering.
#[derive(Debug, Clone)]
pub struct EdgeFilter<GT: GraphTypes> {
    pub label: LabelFilter<GT>,
    pub filter: ValueFilter,
}

/// A plan specification for triple (node, edge, node) matching.
#[derive(Debug, Clone)]
pub struct TripleFilter<GT: GraphTypes> {
    pub lhs: NodeFilter<GT>,
    pub e: EdgeFilter<GT>,
    pub rhs: NodeFilter<GT>,
}

/// A plan specification for 'step' (triple + edge direction) matching.
#[derive(Debug, Clone)]
pub struct TripleStepFilter<GT: GraphTypes> {
    pub dir: DirectionFilter,
    pub triple: TripleFilter<GT>,
}

/// A plan specification for node matching.
#[derive(Debug, Clone)]
pub struct NodeMatch<GT: GraphTypes> {
    pub binder: BindSpec<GT>,
    pub spec: NodeFilter<GT>,
}

/// A plan specification for path (i.e., node, edge, node) matching.
#[derive(Debug, Clone)]
pub struct TripleStepMatch<GT: GraphTypes> {
    pub binders: (BindSpec<GT>, BindSpec<GT>, BindSpec<GT>),
    pub spec: TripleStepFilter<GT>,
    pub filter: ValueFilter,
    pub path_mode: PathMode,
}

impl<GT: GraphTypes> TripleStepMatch<GT> {
    /// Whether extending a path by this step evaluates no WHERE: none on its edge, its
    /// right-hand node or the triple. Its left-hand node ends the path already, so it was tested
    /// before.
    ///
    /// `GraphEvaluator` relies on it to count the next step early when it is the last one. The
    /// `expand` of an engine must evaluate no other WHERE: a budget error could then come before
    /// an error recorded by that WHERE.
    pub fn has_no_where(&self) -> bool {
        let triple = &self.spec.triple;
        [&self.filter, &triple.e.filter, &triple.rhs.filter]
            .into_iter()
            .all(|f| matches!(f, ValueFilter::Always))
    }
}

/// A plan specification for path patterns (i.e., sequences of [`TripleStepMatch`]s) matching.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum PathPatternMatch<GT: GraphTypes> {
    Node(NodeMatch<GT>),
    Match(TripleStepMatch<GT>),
    Concat(Vec<PathPatternMatch<GT>>, ValueFilter, PathMode),
    /// Several path patterns, joined on the variables they share.
    Graph(GraphPatternMatch<GT>),
    /// A path pattern with quantifiers or path modes on its parts, searched depth first.
    Group(PathGroup<GT>),
    /// A selective path pattern (SQL/PGQ §10.5 SR 4): its root group, searched in order of
    /// length, and the prefix that selects from each partition of its paths (§9.8).
    Selective(SearchPrefix, PathGroup<GT>),
    /// A selective path pattern that the query reads only through its two endpoint variables, so an
    /// evaluator may leave out what is between them ([`crate::reach::ends_only`]). It selects the
    /// rows of [`Self::Selective`], in the same order.
    SelectiveEnds(SearchPrefix, PathGroup<GT>),
    /// A path pattern whose matches are read only through its two endpoint variables, by a
    /// query that removes duplicate rows anyway. The evaluator may keep one path per
    /// pair of endpoints, found by a reachability search, where that search gives the same
    /// pairs as matching every path. Elsewhere it matches every path, as for
    /// [`Self::Group`]. The planner proves that nothing reads the rest of the match, not even the
    /// length of the path: an evaluator that builds only the ends gives a path of one edge for
    /// any longer one.
    Reach(PathGroup<GT>),
}

impl<GT: GraphTypes> From<TripleStepMatch<GT>> for PathPatternMatch<GT> {
    fn from(value: TripleStepMatch<GT>) -> Self {
        Self::Match(value)
    }
}

impl<GT: GraphTypes> From<NodeMatch<GT>> for PathPatternMatch<GT> {
    fn from(value: NodeMatch<GT>) -> Self {
        Self::Node(value)
    }
}

impl PathPatternMatch<StringGraphTypes> {
    /// Appends the named binders of this pattern that `declared` does not hold yet, in order of
    /// first appearance.
    pub fn declare_variables(&self, declared: &mut Vec<String>) {
        let mut add = |name: &String| {
            if !name.is_anon() && !declared.contains(name) {
                declared.push(name.clone());
            }
        };
        match self {
            PathPatternMatch::Node(n) => add(&n.binder.0),
            PathPatternMatch::Match(m) => {
                let (l, e, r) = &m.binders;
                add(&l.0);
                add(&e.0);
                add(&r.0);
            }
            PathPatternMatch::Concat(parts, _, _) => {
                for part in parts {
                    part.declare_variables(declared);
                }
            }
            PathPatternMatch::Graph(g) => {
                for part in &g.patterns {
                    part.declare_variables(declared);
                }
            }
            PathPatternMatch::Group(g)
            | PathPatternMatch::Selective(_, g)
            | PathPatternMatch::SelectiveEnds(_, g)
            | PathPatternMatch::Reach(g) => group_variables(g, &mut add),
        }
    }
}

fn group_variables(group: &PathGroup<StringGraphTypes>, add: &mut impl FnMut(&String)) {
    for element in &group.elements {
        match element {
            PathElement::Node(n) => add(&n.binder.0),
            PathElement::Edge(e) => add(&e.binder.0),
            PathElement::Group(g) => group_variables(g, add),
        }
    }
}

/// An edge pattern of a [`PathGroup`]: its binder, direction and filter.
#[derive(Debug, Clone)]
pub struct EdgeStep<GT: GraphTypes> {
    pub binder: BindSpec<GT>,
    pub dir: DirectionFilter,
    pub edge: EdgeFilter<GT>,
}

/// A part of a [`PathGroup`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum PathElement<GT: GraphTypes> {
    Node(NodeMatch<GT>),
    Edge(EdgeStep<GT>),
    Group(Box<PathGroup<GT>>),
}

/// A path pattern, or a parenthesized part of one, as a tree (SQL/PGQ §10.6, §10.7).
#[derive(Debug, Clone)]
pub struct PathGroup<GT: GraphTypes> {
    pub elements: Vec<PathElement<GT>>,
    /// The path mode of each instance of the group.
    pub mode: PathMode,
    /// The WHERE evaluated as each instance ends.
    pub filter: ValueFilter,
    /// The fewest and most repetitions; `None` for exactly once. No upper bound repeats
    /// without one.
    pub quantifier: Option<(u32, Option<u32>)>,
    /// The variables declared outside the group that the WHERE reads, each one element there.
    pub outside: Vec<BindSpec<GT>>,
}

/// How a graph pattern may bind edges (SQL/PGQ §4.7.9).
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum MatchMode {
    /// No restriction.
    RepeatableElements,
    /// No edge is bound at two positions of a match.
    DifferentEdges,
}

/// A plan specification for a graph pattern of several path patterns.
#[derive(Debug, Clone)]
pub struct GraphPatternMatch<GT: GraphTypes> {
    /// One per path pattern, in the order written.
    pub patterns: Vec<PathPatternMatch<GT>>,
    /// The graph pattern's WHERE clause, on each joined match.
    pub filter: ValueFilter,
    pub match_mode: MatchMode,
    /// The order of the join and its keys.
    pub join: Vec<partiql_logical::graph::JoinStep>,
}

/// A trait for converting between plans parameterized by different [`GraphTypes`]
pub trait GraphPlanConvert<In: GraphTypes, Out: GraphTypes>: Debug {
    fn convert_pathpattern_match(&self, matcher: &PathPatternMatch<In>) -> PathPatternMatch<Out> {
        match matcher {
            PathPatternMatch::Node(n) => PathPatternMatch::Node(self.convert_node_match(n)),
            PathPatternMatch::Match(m) => PathPatternMatch::Match(self.convert_path_match(m)),
            PathPatternMatch::Concat(ms, filter, path_mode) => PathPatternMatch::Concat(
                ms.iter()
                    .map(|m| self.convert_pathpattern_match(m))
                    .collect(),
                filter.clone(),
                *path_mode,
            ),
            PathPatternMatch::Graph(g) => PathPatternMatch::Graph(GraphPatternMatch {
                patterns: g
                    .patterns
                    .iter()
                    .map(|m| self.convert_pathpattern_match(m))
                    .collect(),
                filter: g.filter.clone(),
                match_mode: g.match_mode,
                join: g.join.clone(),
            }),
            PathPatternMatch::Group(g) => PathPatternMatch::Group(self.convert_group(g)),
            PathPatternMatch::Selective(prefix, g) => {
                PathPatternMatch::Selective(*prefix, self.convert_group(g))
            }
            PathPatternMatch::SelectiveEnds(prefix, g) => {
                PathPatternMatch::SelectiveEnds(*prefix, self.convert_group(g))
            }
            PathPatternMatch::Reach(g) => PathPatternMatch::Reach(self.convert_group(g)),
        }
    }
    fn convert_group(&self, group: &PathGroup<In>) -> PathGroup<Out> {
        PathGroup {
            elements: group
                .elements
                .iter()
                .map(|e| match e {
                    PathElement::Node(n) => PathElement::Node(self.convert_node_match(n)),
                    PathElement::Edge(e) => PathElement::Edge(EdgeStep {
                        binder: self.convert_binder(&e.binder),
                        dir: e.dir,
                        edge: self.convert_edge_filter(&e.edge),
                    }),
                    PathElement::Group(g) => PathElement::Group(Box::new(self.convert_group(g))),
                })
                .collect(),
            mode: group.mode,
            filter: group.filter.clone(),
            quantifier: group.quantifier,
            outside: group
                .outside
                .iter()
                .map(|b| self.convert_binder(b))
                .collect(),
        }
    }
    fn convert_path_match(&self, matcher: &TripleStepMatch<In>) -> TripleStepMatch<Out> {
        let (x, y, z) = &matcher.binders;
        let binders = (
            self.convert_binder(x),
            self.convert_binder(y),
            self.convert_binder(z),
        );
        TripleStepMatch {
            binders,
            spec: self.convert_step_filter(&matcher.spec),
            filter: matcher.filter.clone(),
            path_mode: matcher.path_mode,
        }
    }
    fn convert_step_filter(&self, step: &TripleStepFilter<In>) -> TripleStepFilter<Out> {
        TripleStepFilter {
            dir: step.dir,
            triple: self.convert_triple_filter(&step.triple),
        }
    }
    fn convert_triple_filter(&self, step: &TripleFilter<In>) -> TripleFilter<Out> {
        TripleFilter {
            lhs: self.convert_node_filter(&step.lhs),
            e: self.convert_edge_filter(&step.e),
            rhs: self.convert_node_filter(&step.rhs),
        }
    }
    fn convert_node_filter(&self, node: &NodeFilter<In>) -> NodeFilter<Out> {
        NodeFilter {
            label: self.convert_label_filter(&node.label, ElemKind::Node),
            filter: node.filter.clone(),
        }
    }
    fn convert_edge_filter(&self, edge: &EdgeFilter<In>) -> EdgeFilter<Out> {
        EdgeFilter {
            label: self.convert_label_filter(&edge.label, ElemKind::Edge),
            filter: edge.filter.clone(),
        }
    }
    fn convert_node_match(&self, node: &NodeMatch<In>) -> NodeMatch<Out> {
        NodeMatch {
            binder: self.convert_binder(&node.binder),
            spec: self.convert_node_filter(&node.spec),
        }
    }

    /// Converts the label expression of a node or an edge.
    fn convert_label_filter(&self, label: &LabelFilter<In>, kind: ElemKind) -> LabelFilter<Out>;
    fn convert_binder(&self, binder: &BindSpec<In>) -> BindSpec<Out>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::string_graph::StringGraphTypes;

    #[test]
    fn label_filters() {
        type F = LabelFilter<StringGraphTypes>;
        let labels = ["A".to_string(), "B".to_string()];
        let has = |l: &String| labels.contains(l);
        let named = |l: &str| F::Named(l.to_string());
        let matches = |f: &F, any: bool| label_filter_matches(f, any, &has);
        assert!(matches(&F::Always, false));
        assert!(!matches(&F::Never, true));
        assert!(matches(&F::AnyLabel, true));
        assert!(!matches(&F::AnyLabel, false));
        assert!(matches(&F::Negated(Box::new(F::AnyLabel)), false));
        assert!(matches(&named("A"), true));
        assert!(!matches(&named("a"), true));
        assert!(matches(&F::Conjunction(vec![named("A"), named("B")]), true));
        assert!(!matches(
            &F::Conjunction(vec![named("A"), named("C")]),
            true
        ));
        assert!(matches(&F::Disjunction(vec![named("C"), named("B")]), true));
    }
}
