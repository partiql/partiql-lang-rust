use num::Integer;
use partiql_ast::ast;

use partiql_ast::ast::GraphPathPrefix;
use partiql_ast_passes::error::AstTransformError;
use partiql_ast_passes::graph::GraphAnalysis;
use partiql_logical::graph::bind_name::FreshBinder;
use partiql_logical::graph::{
    BindSpec, DirectionFilter, EdgeFilter, EdgeMatch, GraphPatternMatch, LabelFilter, MatchMode,
    NodeFilter, NodeMatch, PathElement, PathGroup, PathMode, PathPattern, PathPatternMatch,
    Quantifier, StepFilter, TripleFilter, TripleMatch, TripleSeriesMatch, ValueFilter,
};
use partiql_logical::ValueExpr;
use std::mem::take;

type Result<T> = std::result::Result<T, AstTransformError>;

macro_rules! not_yet_implemented_result {
    ($msg:expr) => {
        return Err(nyi($msg))
    };
}

fn nyi(msg: &str) -> AstTransformError {
    AstTransformError::NotYetImplemented(msg.to_string())
}

/// Plans a graph `MATCH`; `lower_expr` lowers the predicates in the pattern.
pub(crate) struct GraphToLogical<'a, F> {
    id_generator: FreshBinder,
    lower_expr: F,
    analysis: &'a GraphAnalysis,
}

impl<'a, F> GraphToLogical<'a, F>
where
    F: FnMut(&ast::Expr) -> Result<ValueExpr>,
{
    /// `analysis` is the shared analysis of the match; each declaration of a variable is
    /// planned under the name it was first declared with.
    pub fn new(analysis: &'a GraphAnalysis, lower_expr: F) -> Self {
        Self {
            id_generator: Default::default(),
            lower_expr,
            analysis,
        }
    }

    /// The binder of a declared variable: the name of its first declaration, so that `(x)` and
    /// `(X)` bind one variable.
    fn binder(&self, variable: &ast::SymbolPrimitive) -> String {
        match self.analysis.variable_named(variable) {
            Some(idx) => self.analysis.variables[idx].name.value.clone(),
            None => variable.value.clone(),
        }
    }

    fn filter(&mut self, expr: Option<&ast::Expr>) -> Result<ValueFilter> {
        Ok(match expr {
            Some(expr) => ValueFilter::Filter(vec![(self.lower_expr)(expr)?]),
            None => ValueFilter::Always,
        })
    }
}

#[derive(Debug, Clone)]
enum MatchElement {
    Node(NodeMatch),
    Edge(DirectionFilter, EdgeMatch),
    Pattern(Vec<MatchElement>, ValueFilter, PathMode),
}

#[derive(Debug)]
struct Normalize<'a> {
    head: Option<NodeMatch>,
    tail: Vec<(DirectionFilter, EdgeMatch, Option<NodeMatch>)>,
    fresh_binder: &'a FreshBinder,
}

impl<'a> Normalize<'a> {
    pub fn new(fresh_binder: &'a FreshBinder) -> Self {
        Self {
            head: Default::default(),
            tail: Default::default(),
            fresh_binder,
        }
    }

    /// 'Normalize' a series of node/edge/subpath match elements into a rigid pattern of
    ///    (<node> ( <edge> <node>)*)
    pub fn normalize(mut self, elements: Vec<MatchElement>) -> Result<Vec<PathPattern>> {
        let path_mode = PathMode::Walk; // TODO replace with input to function?
        self.do_normalize(elements, path_mode)
    }

    fn fresh_node(&mut self) -> NodeMatch {
        NodeMatch {
            binder: BindSpec(self.fresh_binder.node()),
            spec: NodeFilter {
                label: LabelFilter::Always,
                filter: ValueFilter::Always,
            },
        }
    }

    fn flush(&mut self, mode: PathMode) -> Option<PathPattern> {
        if self.head.is_none() {
            debug_assert!(self.tail.is_empty());
            return None;
        }

        if !self.tail.is_empty() && self.tail.last().unwrap().2.is_none() {
            let fresh = self.fresh_node();
            self.tail.last_mut().unwrap().2 = Some(fresh);
        }

        let head = self.head.take().unwrap();
        let tail = take(&mut self.tail)
            .into_iter()
            .map(|(d, e, n)| (d, e, n.unwrap()))
            .collect::<Vec<_>>();

        Some(PathPattern {
            head,
            tail,
            filter: ValueFilter::Always,
            mode,
        })
    }

    fn do_normalize(
        &mut self,
        elements: Vec<MatchElement>,
        normalize_mode: PathMode,
    ) -> Result<Vec<PathPattern>> {
        let mut path_patterns = vec![];

        for elt in elements {
            match elt {
                MatchElement::Node(n) => match (&mut self.head, self.tail.last_mut()) {
                    (None, _) => self.head = Some(n),
                    (Some(_), Some((_, _, end @ None))) => *end = Some(n),
                    // Two consecutive node patterns bind one node (§4.7.3 NOTE 17).
                    (Some(_), Some((_, _, Some(end)))) => merge_adjacent(end, n)?,
                    (Some(head), None) => merge_adjacent(head, n)?,
                },
                MatchElement::Edge(d, e) => {
                    if self.head.is_none() {
                        self.head = Some(self.fresh_node());
                    }
                    // Two consecutive edge patterns have a node between them (§4.7.3 NOTE 17,
                    // feature G047).
                    if matches!(self.tail.last(), Some((_, _, None))) {
                        let fresh = self.fresh_node();
                        if let Some((_, _, end)) = self.tail.last_mut() {
                            *end = Some(fresh);
                        }
                    }
                    self.tail.push((d, e, None));
                }
                MatchElement::Pattern(p, filter, pattern_mode) => {
                    path_patterns.extend(self.flush(normalize_mode));
                    let normalized_pattern = self.do_normalize(p, pattern_mode)?;
                    match filter {
                        ValueFilter::Always => {
                            path_patterns.extend(normalized_pattern);
                        }
                        filter @ ValueFilter::Filter(_) => {
                            // The WHERE of a parenthesized path applies to all of it, so its
                            // parts become one path first.
                            let mut merged = merge_parts(normalized_pattern)?;
                            if merged.len() != 1 {
                                return Err(AstTransformError::IllegalState(
                                    "a parenthesized path pattern did not plan as one path".into(),
                                ));
                            }
                            let mut normalized_pattern = merged.remove(0);
                            normalized_pattern.filter.extend(filter);
                            path_patterns.push(normalized_pattern);
                        }
                        _ => return Err(nyi("Unsupported MATCH value filter")),
                    }
                }
            }
        }

        path_patterns.extend(self.flush(normalize_mode));

        Ok(path_patterns)
    }
}

impl<F> GraphToLogical<'_, F>
where
    F: FnMut(&ast::Expr) -> Result<ValueExpr>,
{
    pub(crate) fn plan_graph_match(
        mut self,
        graph_match: &ast::GraphMatch,
    ) -> Result<PathPatternMatch> {
        // COLUMNS is checked by the graph analysis pass, and lowered by the caller.
        if graph_match.shape.export.is_some() {
            not_yet_implemented_result!("MATCH expression EXPORT are not yet supported.");
        }
        match graph_match.shape.rows.as_ref().map(|rows| &rows.node) {
            None | Some(ast::GraphTableRows::OneRowPerMatch) => {}
            Some(_) => {
                not_yet_implemented_result!("MATCH expression ROWS are not yet supported.");
            }
        }

        self.plan_graph_pattern(&graph_match.pattern)
    }

    fn plan_graph_pattern(&mut self, pattern: &ast::GraphPattern) -> Result<PathPatternMatch> {
        if pattern.keep.is_some() {
            // TODO... this overrides mode and search prefixes
            not_yet_implemented_result!("MATCH expression KEEP is not yet supported.");
        }
        let match_mode = match &pattern.match_mode {
            None | Some(ast::GraphMatchMode::RepeatableElements) => MatchMode::RepeatableElements,
            Some(ast::GraphMatchMode::DifferentEdges) => MatchMode::DifferentEdges,
            Some(_) => not_yet_implemented_result!("Unsupported MATCH match mode"),
        };

        let filter = self.filter(pattern.where_clause.as_deref())?;
        let mode = plan_path_mode(None)?; // TODO replace with processing of `keep`

        if let ([path], MatchMode::RepeatableElements) = (pattern.patterns.as_slice(), match_mode) {
            // One path pattern in the default match mode: the graph pattern's WHERE is the
            // path's own.
            if needs_group(&path.path.node) {
                return self.plan_group_path(path, filter);
            }
            let planned = self.plan_graph_path_pattern(path)?;
            return self.plan_path(vec![MatchElement::Pattern(planned, filter, mode)]);
        }

        // Several path patterns, or an explicit match mode: each path pattern is planned on its
        // own, and the graph pattern's WHERE applies after they are joined (§10.4 GR 9b).
        let mut patterns = Vec::with_capacity(pattern.patterns.len());
        for path in &pattern.patterns {
            if needs_group(&path.path.node) {
                patterns.push(self.plan_group_path(path, ValueFilter::Always)?);
                continue;
            }
            let planned = self.plan_graph_path_pattern(path)?;
            patterns.push(self.plan_path(vec![MatchElement::Pattern(
                planned,
                ValueFilter::Always,
                mode,
            )])?);
        }
        Ok(PathPatternMatch::Graph(GraphPatternMatch::new(
            patterns, filter, match_mode,
        )))
    }

    /// Plans the elements of one path pattern as one path.
    fn plan_path(&mut self, elements: Vec<MatchElement>) -> Result<PathPatternMatch> {
        let normalized = self.normalize(elements)?;
        let expanded = self.expand(normalized)?;
        self.plan(expanded)
    }

    fn plan_graph_path_pattern(
        &mut self,
        pattern: &ast::GraphPathPattern,
    ) -> Result<Vec<MatchElement>> {
        let (mode, prefix) = match &pattern.prefix {
            None => (None, None),
            Some(GraphPathPrefix::Mode(mode)) => (Some(mode), None),
            Some(GraphPathPrefix::Search(prefix, mode)) => (mode.as_ref(), Some(prefix)),
            _ => return Err(nyi("Unsupported MATCH path prefix")),
        };
        if prefix.is_some() {
            not_yet_implemented_result!("MATCH pattern SEARCH prefix are not yet supported.");
        }
        if pattern.variable.is_some() {
            not_yet_implemented_result!("MATCH pattern path variables are not yet supported.");
        }

        let elts = self.plan_graph_match_path_pattern(&pattern.path, mode)?;
        let mode = plan_path_mode(mode)?;
        Ok(vec![MatchElement::Pattern(elts, ValueFilter::Always, mode)])
    }

    fn plan_graph_subpath_pattern(
        &mut self,
        pattern: &ast::GraphPathSubPattern,
        mode: Option<&ast::GraphPathMode>,
    ) -> Result<Vec<MatchElement>> {
        // override mode if supplied in sub-path
        let mode = pattern.mode.as_ref().or(mode);

        if pattern.variable.is_some() {
            not_yet_implemented_result!("MATCH pattern path variables are not yet supported.");
        }

        let filter = self.filter(pattern.where_clause.as_deref())?;

        let elts = self.plan_graph_match_path_pattern(&pattern.path, mode)?;
        let mode = plan_path_mode(mode)?;
        Ok(vec![MatchElement::Pattern(elts, filter, mode)])
    }

    fn plan_graph_match_path_pattern(
        &mut self,
        pattern: &ast::GraphMatchPathPattern,
        mode: Option<&ast::GraphPathMode>,
    ) -> Result<Vec<MatchElement>> {
        match pattern {
            ast::GraphMatchPathPattern::Path(path) => {
                let path: Result<Vec<Vec<_>>> = path
                    .iter()
                    .map(|elt| self.plan_graph_match_path_pattern(elt, mode))
                    .collect();
                Ok(path?.into_iter().flatten().collect())
            }
            ast::GraphMatchPathPattern::Union(_) => {
                not_yet_implemented_result!("MATCH expression UNION is not yet supported.");
            }
            ast::GraphMatchPathPattern::Multiset(_) => {
                not_yet_implemented_result!("MATCH expression MULTISET is not yet supported.");
            }
            ast::GraphMatchPathPattern::Questioned(_) => {
                not_yet_implemented_result!(QUESTIONED);
            }
            // A quantified path plans as a group.
            ast::GraphMatchPathPattern::Quantified(_) => Err(AstTransformError::IllegalState(
                "a quantified path outside a group".into(),
            )),
            ast::GraphMatchPathPattern::Sub(subpath) => {
                self.plan_graph_subpath_pattern(subpath, mode)
            }
            ast::GraphMatchPathPattern::Node(n) => self.plan_graph_pattern_part_node(n),
            ast::GraphMatchPathPattern::Edge(e) => self.plan_graph_pattern_part_edge(e),
            ast::GraphMatchPathPattern::Simplified(_) => {
                not_yet_implemented_result!(
                    "MATCH expression Simplified Edge Expressions are not yet supported."
                );
            }
            _ => Err(nyi("Unsupported MATCH path pattern")),
        }
    }

    fn plan_graph_pattern_part_node(
        &mut self,
        node: &ast::GraphMatchNode,
    ) -> Result<Vec<MatchElement>> {
        let binder = match &node.variable {
            None => self.id_generator.node(),
            Some(v) => self.binder(v),
        };
        let label = plan_graph_pattern_label(node.label.as_deref())?;
        let filter = self.filter(node.where_clause.as_deref())?;
        let node_match = NodeMatch {
            binder: BindSpec(binder),
            spec: NodeFilter { label, filter },
        };
        Ok(vec![MatchElement::Node(node_match)])
    }

    fn plan_graph_pattern_part_edge(
        &mut self,
        edge: &ast::GraphMatchEdge,
    ) -> Result<Vec<MatchElement>> {
        let direction = match &edge.direction {
            ast::GraphMatchDirection::Left => DirectionFilter::L,
            ast::GraphMatchDirection::Undirected => DirectionFilter::U,
            ast::GraphMatchDirection::Right => DirectionFilter::R,
            ast::GraphMatchDirection::LeftOrUndirected => DirectionFilter::LU,
            ast::GraphMatchDirection::UndirectedOrRight => DirectionFilter::UR,
            ast::GraphMatchDirection::LeftOrRight => DirectionFilter::LR,
            ast::GraphMatchDirection::LeftOrUndirectedOrRight => DirectionFilter::LUR,
            _ => return Err(nyi("Unsupported MATCH edge direction")),
        };
        let binder = match &edge.variable {
            None => self.id_generator.edge(),
            Some(v) => self.binder(v),
        };
        let label = plan_graph_pattern_label(edge.label.as_deref())?;
        let filter = self.filter(edge.where_clause.as_deref())?;
        let edge_match = EdgeMatch {
            binder: BindSpec(binder),
            spec: EdgeFilter { label, filter },
        };
        Ok(vec![MatchElement::Edge(direction, edge_match)])
    }

    /// Plans a path pattern with a quantifier, or with a path mode on a part of it, as a tree
    /// of groups (SQL/PGQ §10.6, §10.7). `filter` is its WHERE, after the path is matched.
    fn plan_group_path(
        &mut self,
        pattern: &ast::GraphPathPattern,
        filter: ValueFilter,
    ) -> Result<PathPatternMatch> {
        let mode = match &pattern.prefix {
            None => None,
            Some(GraphPathPrefix::Mode(mode)) => Some(mode),
            Some(GraphPathPrefix::Search(..)) => {
                not_yet_implemented_result!("MATCH pattern SEARCH prefix are not yet supported.");
            }
            _ => return Err(nyi("Unsupported MATCH path prefix")),
        };
        if pattern.variable.is_some() {
            not_yet_implemented_result!("MATCH pattern path variables are not yet supported.");
        }
        let elements = self.group_elements(&pattern.path.node)?;
        let elements = self.normalize_group(elements, true)?;
        Ok(PathPatternMatch::Group(PathGroup::new(
            elements,
            plan_path_mode(mode)?,
            filter,
            None,
        )))
    }

    /// The parts of `pattern`, as written, for a group.
    fn group_elements(&mut self, pattern: &ast::GraphMatchPathPattern) -> Result<Vec<PathElement>> {
        use ast::GraphMatchPathPattern as P;
        Ok(match pattern {
            P::Path(parts) => {
                let mut elements = vec![];
                for part in parts {
                    elements.extend(self.group_elements(&part.node)?);
                }
                elements
            }
            P::Node(n) => self
                .plan_graph_pattern_part_node(n)?
                .into_iter()
                .map(|e| match e {
                    MatchElement::Node(n) => Ok(PathElement::Node(n)),
                    _ => Err(AstTransformError::IllegalState(
                        "a node pattern that planned as another part".into(),
                    )),
                })
                .collect::<Result<_>>()?,
            P::Edge(e) => self
                .plan_graph_pattern_part_edge(e)?
                .into_iter()
                .map(|e| match e {
                    MatchElement::Edge(d, e) => Ok(PathElement::Edge(d, e)),
                    _ => Err(AstTransformError::IllegalState(
                        "an edge pattern that planned as another part".into(),
                    )),
                })
                .collect::<Result<_>>()?,
            P::Sub(sub) => vec![PathElement::Group(Box::new(self.sub_group(&sub.node)?))],
            P::Quantified(quantified) => {
                let quant = &quantified.quant.node;
                let quantifier = Some(Quantifier::new(quant.lower, quant.upper.map(u32::from)));
                let mut group = match &quantified.path.node {
                    P::Sub(sub) => self.sub_group(&sub.node)?,
                    // A quantified edge repeats `(() -[e]-> ())` (§10.6 SR 13a).
                    body => {
                        let elements = self.group_elements(body)?;
                        PathGroup::new(
                            self.normalize_group(elements, false)?,
                            PathMode::Walk,
                            ValueFilter::Always,
                            None,
                        )
                    }
                };
                group.quantifier = quantifier;
                vec![PathElement::Group(Box::new(group))]
            }
            P::Questioned(_) => not_yet_implemented_result!(QUESTIONED),
            P::Union(_) => {
                not_yet_implemented_result!("MATCH expression UNION is not yet supported.")
            }
            P::Multiset(_) => {
                not_yet_implemented_result!("MATCH expression MULTISET is not yet supported.")
            }
            P::Simplified(_) => not_yet_implemented_result!(
                "MATCH expression Simplified Edge Expressions are not yet supported."
            ),
            _ => return Err(nyi("Unsupported MATCH path pattern")),
        })
    }

    /// A parenthesized path as a group, with its own path mode and WHERE.
    fn sub_group(&mut self, sub: &ast::GraphPathSubPattern) -> Result<PathGroup> {
        if sub.variable.is_some() {
            not_yet_implemented_result!("MATCH pattern path variables are not yet supported.");
        }
        let filter = self.filter(sub.where_clause.as_deref())?;
        let elements = self.group_elements(&sub.path.node)?;
        Ok(PathGroup::new(
            self.normalize_group(elements, false)?,
            plan_path_mode(sub.mode.as_ref())?,
            filter,
            None,
        ))
    }

    /// Puts the parts of a group in normal form: neighboring node patterns merge into one, and
    /// every edge pattern gets a node pattern on each side, a fresh one where none is written
    /// (§10.6 SR 13b to 13d). A root path pattern also starts and ends with a node pattern, so
    /// that its matches have a first node to start from.
    fn normalize_group(
        &mut self,
        elements: Vec<PathElement>,
        root: bool,
    ) -> Result<Vec<PathElement>> {
        let mut out: Vec<PathElement> = Vec::with_capacity(elements.len() + 2);
        for element in elements {
            match element {
                PathElement::Node(node) => match out.last_mut() {
                    Some(PathElement::Node(previous)) => merge_adjacent(previous, node)?,
                    _ => out.push(PathElement::Node(node)),
                },
                PathElement::Edge(d, e) => {
                    if !matches!(out.last(), Some(PathElement::Node(_))) {
                        out.push(PathElement::Node(self.fresh_node()));
                    }
                    out.push(PathElement::Edge(d, e));
                }
                group => {
                    if matches!(out.last(), Some(PathElement::Edge(..))) || (root && out.is_empty())
                    {
                        out.push(PathElement::Node(self.fresh_node()));
                    }
                    out.push(group);
                }
            }
        }
        let needs_end = match out.last() {
            Some(PathElement::Edge(..)) | None => true,
            Some(PathElement::Group(_)) => root,
            _ => false,
        };
        if needs_end {
            out.push(PathElement::Node(self.fresh_node()));
        }
        Ok(out)
    }

    fn fresh_node(&mut self) -> NodeMatch {
        NodeMatch {
            binder: BindSpec(self.id_generator.node()),
            spec: NodeFilter {
                label: LabelFilter::Always,
                filter: ValueFilter::Always,
            },
        }
    }

    fn normalize(&mut self, elements: Vec<MatchElement>) -> Result<Vec<PathPattern>> {
        Normalize::new(&self.id_generator).normalize(elements)
    }

    fn expand(&mut self, paths: Vec<PathPattern>) -> Result<Vec<PathPattern>> {
        debug_assert!(!paths.is_empty());
        // TODO handle expansion as described in 6.3 of https://arxiv.org/pdf/2112.06217
        // TODO   this will enable alternation and union; quantified paths plan as groups
        // TODO   (`plan_group_path`) and never reach here.

        // first, add disjuncts for alternation/union

        // third, the parts of the path pattern become one path: each part starts at the node
        //   where the one before it ends.
        let path_patterns = merge_parts(paths)?;
        Ok(path_patterns)
    }

    fn plan(&mut self, mut paths: Vec<PathPattern>) -> Result<PathPatternMatch> {
        if paths.len() != 1 {
            return Err(AstTransformError::IllegalState(
                "a path pattern did not plan as one path".into(),
            ));
        }
        let path_pattern = paths.remove(0);
        // pattern at this point should be a node, or a series of node-[edge-node]+
        debug_assert!((1 + (2 * path_pattern.tail.len())).is_odd());

        let path_mode = path_pattern.mode;

        if path_pattern.tail.is_empty() {
            // A path of one node: the path's WHERE sees only that node, so it joins the node's.
            let mut node = path_pattern.head;
            node.spec.filter.extend(path_pattern.filter);
            Ok(PathPatternMatch::Node(node))
        } else {
            let mut triples = vec![];
            let mut head = &path_pattern.head;
            for (d, e, n) in &path_pattern.tail {
                let binders = (head.binder.clone(), e.binder.clone(), n.binder.clone());
                let spec = StepFilter {
                    dir: d.clone(),
                    triple: TripleFilter {
                        lhs: head.spec.clone(),
                        e: e.spec.clone(),
                        rhs: n.spec.clone(),
                    },
                };
                triples.push(TripleMatch {
                    binders,
                    spec,
                    filter: ValueFilter::Always,
                    path_mode,
                });
                head = n;
            }
            if triples.len() == 1 {
                let mut triple = triples.remove(0);
                triple.filter.extend(path_pattern.filter);
                Ok(PathPatternMatch::Match(triple))
            } else {
                Ok(PathPatternMatch::Concat(
                    vec![TripleSeriesMatch {
                        triples,
                        filter: path_pattern.filter,
                        path_mode,
                    }],
                    path_mode,
                ))
            }
        }
    }
}

/// Joins the consecutive parts of one path pattern into one path. Each part starts at the
/// node where the one before it ends, so those two nodes are one (§4.7.3 NOTE 17).
fn merge_parts(parts: Vec<PathPattern>) -> Result<Vec<PathPattern>> {
    let mut merged: Vec<PathPattern> = Vec::with_capacity(1);
    for part in parts {
        let Some(previous) = merged.last_mut() else {
            merged.push(part);
            continue;
        };
        // A path mode on part of a path plans as a group, so every part here has the same one.
        if previous.mode != part.mode {
            return Err(AstTransformError::IllegalState(
                "parts of a path pattern with different path modes".into(),
            ));
        }
        let PathPattern {
            head, tail, filter, ..
        } = part;
        let end = match previous.tail.last_mut() {
            Some((_, _, end)) => end,
            None => &mut previous.head,
        };
        merge_adjacent(end, head)?;
        previous.tail.extend(tail);
        previous.filter.extend(filter);
    }
    Ok(merged)
}

/// The error for a questioned path, `?`.
const QUESTIONED: &str = "questioned paths `?` (SQL/PGQ feature G037)";

/// Whether a path pattern plans as a group: it has a quantifier, or a path mode on a part.
fn needs_group(pattern: &ast::GraphMatchPathPattern) -> bool {
    use ast::GraphMatchPathPattern as P;
    match pattern {
        P::Quantified(_) => true,
        P::Sub(sub) => sub.node.mode.is_some() || needs_group(&sub.node.path.node),
        P::Path(parts) | P::Union(parts) | P::Multiset(parts) => {
            parts.iter().any(|p| needs_group(&p.node))
        }
        P::Questioned(part) => needs_group(&part.node),
        _ => false,
    }
}

/// Merges the node pattern `next` into `node`, the node pattern just before it: two
/// consecutive node patterns bind one node (§4.7.3 NOTE 17). Their labels and WHERE clauses
/// both apply. They may name at most one variable.
fn merge_adjacent(node: &mut NodeMatch, next: NodeMatch) -> Result<()> {
    if !next.binder.is_anon() && !node.binder.is_anon() && next.binder != node.binder {
        return Err(nyi(&format!(
            "two node patterns next to each other, here `{}` and `{}` (SQL/PGQ feature G046); put an edge pattern between them, or use one variable",
            node.binder.0, next.binder.0
        )));
    }
    if node.binder.is_anon() {
        node.binder = next.binder;
    }
    node.spec.label = match (take(&mut node.spec.label), next.spec.label) {
        (LabelFilter::Always, label) | (label, LabelFilter::Always) => label,
        (a, b) => LabelFilter::Conjunction(vec![a, b]),
    };
    node.spec.filter.extend(next.spec.filter);
    Ok(())
}

fn plan_path_mode(mode: Option<&ast::GraphPathMode>) -> Result<PathMode> {
    Ok(match mode {
        None => PathMode::Walk,
        Some(ast::GraphPathMode::Walk) => PathMode::Walk,
        Some(ast::GraphPathMode::Trail) => PathMode::Trail,
        Some(ast::GraphPathMode::Acyclic) => PathMode::Acyclic,
        Some(ast::GraphPathMode::Simple) => PathMode::Simple,
        _ => return Err(nyi("Unsupported MATCH path mode")),
    })
}

pub(crate) fn plan_graph_pattern_label(
    label: Option<&ast::GraphMatchLabel>,
) -> Result<LabelFilter> {
    if let Some(label) = label {
        match label {
            ast::GraphMatchLabel::Name(n) => Ok(LabelFilter::Named(n.value.clone())),
            // `%` needs a label (SQL/PGQ §9.4 SR 2)b), NOTE 58); no label expression matches
            // every element.
            ast::GraphMatchLabel::Wildcard => Ok(LabelFilter::AnyLabel),
            ast::GraphMatchLabel::Negated(l) => {
                let inner = plan_graph_pattern_label(Some(l.as_ref()))?;
                Ok(LabelFilter::Negated(Box::new(inner)))
            }
            ast::GraphMatchLabel::Conjunction(inner) => {
                let inner: Result<Vec<_>> = inner
                    .iter()
                    .map(|l| plan_graph_pattern_label(Some(l)))
                    .collect();
                Ok(LabelFilter::Conjunction(inner?))
            }
            ast::GraphMatchLabel::Disjunction(inner) => {
                let inner: Result<Vec<_>> = inner
                    .iter()
                    .map(|l| plan_graph_pattern_label(Some(l)))
                    .collect();
                Ok(LabelFilter::Disjunction(inner?))
            }
            _ => Err(nyi("Unsupported MATCH label filter")),
        }
    } else {
        Ok(LabelFilter::Always)
    }
}
