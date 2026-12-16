use crate::eval::expr::EvalExpr;
use crate::eval::graph::types::GraphTypes;
use std::fmt::Debug;
use std::hash::Hash;
use std::rc::Rc;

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
pub(crate) fn label_filter_matches<GT: GraphTypes>(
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

/// A plan specification for value filtering.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub enum ValueFilter {
    #[default]
    Always,
    Filter(Vec<Rc<dyn EvalExpr>>),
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
            label: self.convert_label_filter(&node.label),
            filter: node.filter.clone(),
        }
    }
    fn convert_edge_filter(&self, edge: &EdgeFilter<In>) -> EdgeFilter<Out> {
        EdgeFilter {
            label: self.convert_label_filter(&edge.label),
            filter: edge.filter.clone(),
        }
    }
    fn convert_node_match(&self, node: &NodeMatch<In>) -> NodeMatch<Out> {
        NodeMatch {
            binder: self.convert_binder(&node.binder),
            spec: self.convert_node_filter(&node.spec),
        }
    }

    fn convert_label_filter(&self, node: &LabelFilter<In>) -> LabelFilter<Out>;
    fn convert_binder(&self, binder: &BindSpec<In>) -> BindSpec<Out>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::graph::string_graph::StringGraphTypes;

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
