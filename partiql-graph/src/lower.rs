//! Lowering a logical graph pattern to the plan the matcher runs, and the checks every engine
//! makes on a graph match before it runs one: [`lower_pattern`] checks the pattern's groups,
//! [`check_paths`] its path variables and [`check_element_args`] each graph function call.
//! The last two read the match's variables and the calls in its expressions, which an engine
//! plans on its own, so each engine calls them where it plans those. An engine lowers each
//! WHERE clause itself, through [`WhereLowering`], and the plan names them by [`FilterId`].

use crate::plan::{self as physical, FilterId, ValueFilter};
use crate::string_graph::StringGraphTypes;
use partiql_common::{MAX_GRAPH_GROUP_DEPTH, MAX_GRAPH_QUANTIFIER_BOUND};
use partiql_logical as logical;
use partiql_logical::{
    AggFunc, BinaryOp, BindingsOp, GraphMatchExpr, GraphMatchOutput, GroupingStrategy,
    PathComponent, SetQuantifier, UnaryOp, ValueExpr, VarRefType,
};
use partiql_value::BindingsName;
use thiserror::Error;

/// Why a graph pattern did not lower. Each text is the one `partiql-eval` reports.
#[derive(Error, Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LowerError {
    /// The plan is one the logical planner never builds.
    #[error("{0}")]
    IllegalState(String),
    /// A part of a pattern that no engine runs yet.
    #[error("{0}")]
    NotYetImplemented(String),
}

/// Where a WHERE clause sits in a pattern.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum WhereSite<'p> {
    /// A node pattern's WHERE, with the node pattern's label expression.
    Node(&'p physical::LabelFilter<StringGraphTypes>),
    /// Any other: an edge's, a path's, a group's or the graph pattern's.
    Other,
}

/// The engine that lowers a pattern's WHERE clauses.
pub trait WhereLowering {
    /// Lowers the expressions of one WHERE clause, at `site`, and returns the id the plan names
    /// each one by, in order.
    fn lower_where(
        &mut self,
        exprs: &[ValueExpr],
        site: WhereSite<'_>,
    ) -> Result<Box<[FilterId]>, LowerError>;
}

/// Lowers `pattern`, after checking that each group of it is one the search can run: a plan
/// built or edited another way than by the logical planner is checked again here, and refused
/// rather than searched.
pub fn lower_pattern(
    pattern: &logical::graph::PathPatternMatch,
    wheres: &mut impl WhereLowering,
) -> Result<physical::PathPatternMatch<StringGraphTypes>, LowerError> {
    check_groups(pattern)?;
    Lowering { wheres }.path_pattern_match(pattern)
}

fn invalid_path(what: &str) -> LowerError {
    LowerError::IllegalState(format!("invalid graph path plan: {what}"))
}

fn check_groups(pattern: &logical::graph::PathPatternMatch) -> Result<(), LowerError> {
    let check = |group: &logical::graph::PathGroup, different_edges: bool| {
        group
            .check(
                MAX_GRAPH_QUANTIFIER_BOUND,
                MAX_GRAPH_GROUP_DEPTH,
                different_edges,
            )
            .map_err(invalid_path)
    };
    match pattern {
        logical::graph::PathPatternMatch::Group(group) => check(group, false)?,
        logical::graph::PathPatternMatch::Graph(g) => {
            let different_edges = g.match_mode == logical::graph::MatchMode::DifferentEdges;
            for (i, p) in g.patterns.iter().enumerate() {
                match p {
                    logical::graph::PathPatternMatch::Group(group) => {
                        check(group, different_edges)?
                    }
                    logical::graph::PathPatternMatch::Selective(_, group) => {
                        // §10.4 SR 12: under DIFFERENT EDGES, a selective path pattern is the
                        // only one.
                        if different_edges && g.patterns.len() > 1 {
                            return Err(invalid_path(&format!(
                                "path pattern {} has a search prefix under DIFFERENT EDGES with other path patterns",
                                i + 1
                            )));
                        }
                        group
                            .check_selective(MAX_GRAPH_QUANTIFIER_BOUND, MAX_GRAPH_GROUP_DEPTH)
                            .map_err(|what| {
                                invalid_path(&format!(
                                    "path pattern {} has a search prefix and {what}",
                                    i + 1
                                ))
                            })?
                    }
                    _ => {}
                }
            }
        }
        // A selective path pattern is one of a graph pattern's, so that the graph pattern's
        // WHERE runs after selection (§4.7.6).
        logical::graph::PathPatternMatch::Selective(..) => {
            return Err(invalid_path(
                "a path pattern with a search prefix outside a graph pattern",
            ))
        }
        _ => {}
    }
    Ok(())
}

fn nyi(what: &str) -> LowerError {
    LowerError::NotYetImplemented(what.to_string())
}

struct Lowering<'w, W> {
    wheres: &'w mut W,
}

impl<W: WhereLowering> Lowering<'_, W> {
    fn path_group(
        &mut self,
        group: &logical::graph::PathGroup,
    ) -> Result<physical::PathGroup<StringGraphTypes>, LowerError> {
        let mut elements = Vec::with_capacity(group.elements.len());
        for element in &group.elements {
            elements.push(match element {
                logical::graph::PathElement::Node(n) => {
                    physical::PathElement::Node(self.node_match(n)?)
                }
                logical::graph::PathElement::Edge(dir, e) => {
                    let step = self.step_filter(&logical::graph::StepFilter {
                        dir: dir.clone(),
                        triple: logical::graph::TripleFilter {
                            lhs: logical::graph::NodeFilter {
                                label: logical::graph::LabelFilter::Always,
                                filter: logical::graph::ValueFilter::Always,
                            },
                            e: e.spec.clone(),
                            rhs: logical::graph::NodeFilter {
                                label: logical::graph::LabelFilter::Always,
                                filter: logical::graph::ValueFilter::Always,
                            },
                        },
                    })?;
                    physical::PathElement::Edge(physical::EdgeStep {
                        binder: bind_spec(&e.binder),
                        dir: step.dir,
                        edge: step.triple.e,
                    })
                }
                logical::graph::PathElement::Group(g) => {
                    physical::PathElement::Group(Box::new(self.path_group(g)?))
                }
                _ => return Err(nyi("graph path element")),
            });
        }
        Ok(physical::PathGroup {
            elements,
            mode: path_mode(&group.mode)?,
            filter: self.value_filter(&group.filter, WhereSite::Other)?,
            quantifier: group.quantifier.map(|q| (q.lower, q.upper)),
        })
    }

    fn value_filter(
        &mut self,
        pattern: &logical::graph::ValueFilter,
        site: WhereSite<'_>,
    ) -> Result<ValueFilter, LowerError> {
        Ok(match pattern {
            logical::graph::ValueFilter::Always => ValueFilter::Always,
            logical::graph::ValueFilter::Filter(exprs) => {
                ValueFilter::Filter(self.wheres.lower_where(exprs, site)?)
            }
            _ => return Err(nyi("graph value filter")),
        })
    }

    fn node_filter(
        &mut self,
        pattern: &logical::graph::NodeFilter,
    ) -> Result<physical::NodeFilter<StringGraphTypes>, LowerError> {
        let label = label_filter(&pattern.label)?;
        let filter = self.value_filter(&pattern.filter, WhereSite::Node(&label))?;
        Ok(physical::NodeFilter { label, filter })
    }

    fn edge_filter(
        &mut self,
        pattern: &logical::graph::EdgeFilter,
    ) -> Result<physical::EdgeFilter<StringGraphTypes>, LowerError> {
        Ok(physical::EdgeFilter {
            label: label_filter(&pattern.label)?,
            filter: self.value_filter(&pattern.filter, WhereSite::Other)?,
        })
    }

    fn step_filter(
        &mut self,
        pattern: &logical::graph::StepFilter,
    ) -> Result<physical::TripleStepFilter<StringGraphTypes>, LowerError> {
        let dir = match pattern.dir {
            logical::graph::DirectionFilter::L => physical::DirectionFilter::L,
            logical::graph::DirectionFilter::R => physical::DirectionFilter::R,
            logical::graph::DirectionFilter::U => physical::DirectionFilter::U,
            logical::graph::DirectionFilter::LU => physical::DirectionFilter::LU,
            logical::graph::DirectionFilter::UR => physical::DirectionFilter::UR,
            logical::graph::DirectionFilter::LR => physical::DirectionFilter::LR,
            logical::graph::DirectionFilter::LUR => physical::DirectionFilter::LUR,
            _ => return Err(nyi("graph direction filter")),
        };
        Ok(physical::TripleStepFilter {
            dir,
            triple: physical::TripleFilter {
                lhs: self.node_filter(&pattern.triple.lhs)?,
                e: self.edge_filter(&pattern.triple.e)?,
                rhs: self.node_filter(&pattern.triple.rhs)?,
            },
        })
    }

    fn node_match(
        &mut self,
        pattern: &logical::graph::NodeMatch,
    ) -> Result<physical::NodeMatch<StringGraphTypes>, LowerError> {
        Ok(physical::NodeMatch {
            binder: bind_spec(&pattern.binder),
            spec: self.node_filter(&pattern.spec)?,
        })
    }

    fn path_match(
        &mut self,
        pattern: &logical::graph::TripleMatch,
    ) -> Result<physical::TripleStepMatch<StringGraphTypes>, LowerError> {
        let (l, m, r) = &pattern.binders;
        let binders = (bind_spec(l), bind_spec(m), bind_spec(r));
        let filter = self.value_filter(&pattern.filter, WhereSite::Other)?;
        let path_mode = path_mode(&pattern.path_mode)?;
        Ok(physical::TripleStepMatch {
            binders,
            spec: self.step_filter(&pattern.spec)?,
            filter,
            path_mode,
        })
    }

    fn path_pattern_match(
        &mut self,
        pattern: &logical::graph::PathPatternMatch,
    ) -> Result<physical::PathPatternMatch<StringGraphTypes>, LowerError> {
        Ok(match pattern {
            logical::graph::PathPatternMatch::Node(n) => {
                physical::PathPatternMatch::Node(self.node_match(n)?)
            }
            logical::graph::PathPatternMatch::Match(m) => {
                physical::PathPatternMatch::Match(self.path_match(m)?)
            }
            logical::graph::PathPatternMatch::Concat(ms, mode) => {
                let mode = path_mode(mode)?;
                let mut matches = Vec::with_capacity(ms.len());
                for series in ms {
                    let series_mode = path_mode(&series.path_mode)?;
                    let triples: Result<Vec<_>, _> = series
                        .triples
                        .iter()
                        .map(|triple| {
                            self.path_match(triple)
                                .map(physical::PathPatternMatch::Match)
                        })
                        .collect();
                    let filter = self.value_filter(&series.filter, WhereSite::Other);
                    matches.push(physical::PathPatternMatch::Concat(
                        triples?,
                        filter?,
                        series_mode,
                    ));
                }
                physical::PathPatternMatch::Concat(matches, ValueFilter::Always, mode)
            }
            logical::graph::PathPatternMatch::Graph(g) => {
                let mut patterns = Vec::with_capacity(g.patterns.len());
                for p in &g.patterns {
                    patterns.push(match p {
                        // The logical planner never nests graph patterns; a plan built by hand
                        // or deserialized can, and evaluating one would match nothing.
                        logical::graph::PathPatternMatch::Graph(_) => {
                            return Err(LowerError::IllegalState(
                                "a graph pattern cannot hold another graph pattern".into(),
                            ))
                        }
                        p => self.path_pattern_match(p)?,
                    });
                }
                let match_mode = match g.match_mode {
                    logical::graph::MatchMode::RepeatableElements => {
                        physical::MatchMode::RepeatableElements
                    }
                    logical::graph::MatchMode::DifferentEdges => {
                        physical::MatchMode::DifferentEdges
                    }
                    _ => return Err(nyi("graph match mode")),
                };
                physical::PathPatternMatch::Graph(physical::GraphPatternMatch {
                    patterns,
                    filter: self.value_filter(&g.filter, WhereSite::Other)?,
                    match_mode,
                    join: g.join_plan(),
                })
            }
            logical::graph::PathPatternMatch::Group(g) => {
                physical::PathPatternMatch::Group(self.path_group(g)?)
            }
            logical::graph::PathPatternMatch::Selective(prefix, g) => {
                physical::PathPatternMatch::Selective(*prefix, self.path_group(g)?)
            }
            _ => return Err(nyi("graph path pattern")),
        })
    }
}

fn bind_spec(pattern: &logical::graph::BindSpec) -> physical::BindSpec<StringGraphTypes> {
    physical::BindSpec(pattern.0.clone())
}

/// Lowers a label expression.
pub fn label_filter(
    pattern: &logical::graph::LabelFilter,
) -> Result<physical::LabelFilter<StringGraphTypes>, LowerError> {
    Ok(match pattern {
        logical::graph::LabelFilter::Always => physical::LabelFilter::Always,
        logical::graph::LabelFilter::Never => physical::LabelFilter::Never,
        logical::graph::LabelFilter::AnyLabel => physical::LabelFilter::AnyLabel,
        logical::graph::LabelFilter::Named(n) => physical::LabelFilter::Named(n.clone()),
        logical::graph::LabelFilter::Negated(inner) => {
            physical::LabelFilter::Negated(Box::new(label_filter(inner)?))
        }
        logical::graph::LabelFilter::Conjunction(inner) => physical::LabelFilter::Conjunction(
            inner.iter().map(label_filter).collect::<Result<_, _>>()?,
        ),
        logical::graph::LabelFilter::Disjunction(inner) => physical::LabelFilter::Disjunction(
            inner.iter().map(label_filter).collect::<Result<_, _>>()?,
        ),
        _ => return Err(nyi("graph label filter")),
    })
}

fn path_mode(path_mode: &logical::graph::PathMode) -> Result<physical::PathMode, LowerError> {
    Ok(match path_mode {
        logical::graph::PathMode::Walk => physical::PathMode::Walk,
        logical::graph::PathMode::Trail => physical::PathMode::Trail,
        logical::graph::PathMode::Acyclic => physical::PathMode::Acyclic,
        logical::graph::PathMode::Simple => physical::PathMode::Simple,
        _ => return Err(nyi("graph path mode")),
    })
}

fn invalid_plan(msg: String) -> LowerError {
    LowerError::IllegalState(format!("invalid graph plan: {msg}"))
}

/// Checks that a match's path variables follow its element variables, in the order of their
/// path patterns, each naming one of its `patterns` path patterns.
pub fn check_paths(
    variables: &[String],
    paths: &[logical::GraphPathVariable],
    patterns: usize,
) -> Result<(), LowerError> {
    let Some(elements) = variables.len().checked_sub(paths.len()) else {
        return Err(invalid_plan(format!(
            "the match has {} path variables but {} variables",
            paths.len(),
            variables.len()
        )));
    };
    let mut last_pattern = None;
    for (i, path) in paths.iter().enumerate() {
        // Path variables follow the element variables, in the order of their patterns.
        let expected = elements.saturating_add(i);
        let Some(name) = variables
            .get(path.variable)
            .filter(|_| path.variable == expected)
        else {
            return Err(invalid_plan(format!(
                "path variable {} is not at position {expected}, after the {elements} element variables of the match",
                path.variable
            )));
        };
        if path.pattern >= patterns {
            return Err(invalid_plan(format!(
                "path variable `{name}` names path pattern {}, but the match has {patterns}",
                path.pattern.saturating_add(1)
            )));
        }
        if last_pattern.is_some_and(|last| path.pattern <= last) {
            return Err(invalid_plan(format!(
                "path variable `{name}` names path pattern {}, which an earlier path variable names or follows",
                path.pattern.saturating_add(1)
            )));
        }
        last_pattern = Some(path.pattern);
    }
    Ok(())
}

/// The number of path patterns of `pattern`: one, unless it is a graph pattern of several.
pub fn path_patterns(pattern: &logical::graph::PathPatternMatch) -> usize {
    match pattern {
        logical::graph::PathPatternMatch::Graph(g) => g.patterns.len(),
        _ => 1,
    }
}

/// Checks that each argument of a graph function names the kind of variable it takes:
/// `PATH_LENGTH` one path variable, at or after position `elements` and before `total`, and every
/// other function element variables, before position `elements`. `scope` is `(elements, total)`
/// of the innermost graph match, if any; outside one, only the number of arguments is checked.
pub fn check_element_args(
    call: &logical::GraphElementCallExpr,
    scope: Option<(usize, usize)>,
) -> Result<(), LowerError> {
    let path_length = call.func == logical::GraphElementFn::PathLength;
    let name = function_name(&call.func);
    if path_length && call.args.len() != 1 {
        return Err(invalid_plan(format!(
            "PATH_LENGTH takes one path variable, but has {} arguments",
            call.args.len()
        )));
    }
    let Some((elements, total)) = scope else {
        return Ok(());
    };
    for (i, arg) in call.args.iter().enumerate() {
        let fits = if path_length {
            (elements..total).contains(&arg.index)
        } else {
            arg.index < elements
        };
        if !fits {
            let kind = if path_length {
                "a path variable"
            } else {
                "an element variable"
            };
            return Err(invalid_plan(format!(
                "argument {} of {name} names `{}`, which is not {kind}",
                i + 1,
                arg.name
            )));
        }
    }
    Ok(())
}

/// The name of a graph function, as an error message writes it.
fn function_name(func: &logical::GraphElementFn) -> &'static str {
    match func {
        logical::GraphElementFn::ElementId => "ELEMENT_ID",
        logical::GraphElementFn::Same => "SAME",
        logical::GraphElementFn::AllDifferent => "ALL_DIFFERENT",
        logical::GraphElementFn::PropertyExists(_) => "PROPERTY_EXISTS",
        logical::GraphElementFn::IsLabeled(_) => "IS LABELED",
        logical::GraphElementFn::IsDirected => "IS DIRECTED",
        logical::GraphElementFn::IsSourceOf => "IS SOURCE OF",
        logical::GraphElementFn::IsDestinationOf => "IS DESTINATION OF",
        logical::GraphElementFn::PathLength => "PATH_LENGTH",
        _ => "a graph function",
    }
}

/// The graph match `scan` scans, and the name of each `COUNT` of `group`, when the rows of
/// `group` over `scan` are only counted, so an engine may count the matches without building
/// them: `scan` scans a `GRAPH_TABLE` with no `AT` whose columns cannot fail
/// ([`column_cannot_fail`]), and `group` has no keys and no `GROUP AS`, and only `COUNT`
/// aggregates of literals that are not NULL or MISSING. Such columns raise no error and do no
/// work, so not building them changes nothing but the time.
pub fn counted_graph_match<'p>(
    scan: &'p BindingsOp,
    group: &BindingsOp,
    strict: bool,
) -> Option<(&'p GraphMatchExpr, Vec<String>)> {
    let BindingsOp::Scan(logical::Scan {
        expr: ValueExpr::GraphMatch(graph_match),
        at_key: None,
        ..
    }) = scan
    else {
        return None;
    };
    let GraphMatchOutput::Columns(columns) = &graph_match.output else {
        return None;
    };
    let elements = graph_match
        .variables
        .len()
        .saturating_sub(graph_match.paths.len());
    let singletons = no_groups(&graph_match.pattern);
    if !columns
        .iter()
        .all(|c| column_cannot_fail(&c.expr, strict, elements, singletons))
    {
        return None;
    }
    let BindingsOp::GroupBy(logical::GroupBy {
        strategy: GroupingStrategy::GroupFull,
        exprs,
        aggregate_exprs,
        group_as_alias: None,
    }) = group
    else {
        return None;
    };
    let counts_rows = |a: &logical::AggregateExpression| {
        a.func == AggFunc::AggCount
            && a.setq == SetQuantifier::All
            && matches!(&a.expr, ValueExpr::Lit(lit)
                if !matches!(lit.as_ref(), logical::Lit::Null | logical::Lit::Missing))
    };
    if !exprs.is_empty() || aggregate_exprs.is_empty() || !aggregate_exprs.iter().all(counts_rows) {
        return None;
    }
    let names = aggregate_exprs.iter().map(|a| a.name.to_string()).collect();
    Some((graph_match, names))
}

/// Whether evaluating `expr` as a `GRAPH_TABLE` column records no error and does no work, so a
/// count that does not evaluate it records and charges what building the rows does.
/// `elements` is the number of element variables, and `singletons` whether each is bound to
/// one element in every match.
///
/// The columns are literals, and `ELEMENT_ID`, `IS LABELED` and
/// `PROPERTY_EXISTS` of one element variable when every variable is a singleton. In
/// permissive mode a property read `v.key`, with keys and indexes only, is one too: a path step
/// that finds no value gives MISSING with no error. In strict mode it is an error .
pub fn column_cannot_fail(
    expr: &ValueExpr,
    strict: bool,
    elements: usize,
    singletons: bool,
) -> bool {
    match expr {
        ValueExpr::Lit(_) => true,
        ValueExpr::Path(base, steps) => {
            !strict
                && matches!(
                    base.as_ref(),
                    ValueExpr::VarRef(_, VarRefType::GraphElement)
                )
                && steps
                    .iter()
                    .all(|s| matches!(s, PathComponent::Key(_) | PathComponent::Index(_)))
        }
        ValueExpr::GraphElementCall(call) => {
            singletons
                && matches!(
                    call.func,
                    logical::GraphElementFn::ElementId
                        | logical::GraphElementFn::IsLabeled(_)
                        | logical::GraphElementFn::PropertyExists(_)
                )
                && element_args(call, elements)
        }
        _ => false,
    }
}

/// Whether `call` takes one argument, an element variable, so that it finds its element or an
/// unbound variable (NULL) and never a group or a path, which are errors.
pub fn element_args(call: &logical::GraphElementCallExpr, elements: usize) -> bool {
    matches!(call.args.as_slice(), [arg] if arg.index < elements)
}

/// Whether `pattern` has no quantified or parenthesized part, so that each of its element
/// variables binds one element in every match. Planning rejects `?` and path unions.
pub fn no_groups(pattern: &logical::graph::PathPatternMatch) -> bool {
    use logical::graph::PathPatternMatch as P;
    match pattern {
        P::Node(_) | P::Match(_) | P::Concat(..) => true,
        P::Graph(g) => g.patterns.iter().all(no_groups),
        _ => false,
    }
}

/// Whether `expr`, one expression of a node WHERE, reads nothing but element variables and
/// literals, and does no work: no subquery, no graph match, no function from the catalog and
/// no read of the enclosing query. Each element variable it reads is pushed to `reads`.
///
/// When every read is the node's own variable, the WHERE's result and errors at a node depend
/// only on the node, so the host can keep its result at each node where it records no error
/// . The planner does not prove that it cannot fail: the host
/// finds that out per node, by evaluating it in a context that notes errors.
pub fn node_only_reads(
    expr: &ValueExpr,
    elements: usize,
    reads: &mut Vec<BindingsName<'static>>,
) -> bool {
    let mut each = |e: &ValueExpr| node_only_reads(e, elements, reads);
    match expr {
        ValueExpr::Lit(_) => true,
        ValueExpr::VarRef(name, VarRefType::GraphElement) => {
            reads.push(name.clone());
            true
        }
        ValueExpr::Path(base, steps) => {
            steps
                .iter()
                .all(|s| matches!(s, PathComponent::Key(_) | PathComponent::Index(_)))
                && matches!(
                    base.as_ref(),
                    ValueExpr::VarRef(_, VarRefType::GraphElement)
                )
                && each(base)
        }
        // Each of these operators reads only its operands. One added later is not kept until it
        // is checked and listed here.
        ValueExpr::UnExpr(UnaryOp::Pos | UnaryOp::Neg | UnaryOp::Not, e) => each(e),
        ValueExpr::BinaryExpr(
            BinaryOp::And
            | BinaryOp::Or
            | BinaryOp::Concat
            | BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Gt
            | BinaryOp::Gteq
            | BinaryOp::Lt
            | BinaryOp::Lteq
            | BinaryOp::Add
            | BinaryOp::Sub
            | BinaryOp::Mul
            | BinaryOp::Div
            | BinaryOp::Mod
            | BinaryOp::Exp
            | BinaryOp::BitwiseAnd
            | BinaryOp::In,
            l,
            r,
        ) => each(l) && each(r),
        ValueExpr::BetweenExpr(logical::BetweenExpr { value, from, to }) => {
            each(value) && each(from) && each(to)
        }
        ValueExpr::IsTypeExpr(logical::IsTypeExpr { expr, .. }) => each(expr),
        ValueExpr::GraphElementCall(call) => {
            // Each of these reads only its element arguments. A variant added later is not
            // kept until it is checked and listed here.
            matches!(
                call.func,
                logical::GraphElementFn::ElementId
                    | logical::GraphElementFn::Same
                    | logical::GraphElementFn::AllDifferent
                    | logical::GraphElementFn::PropertyExists(_)
                    | logical::GraphElementFn::IsLabeled(_)
                    | logical::GraphElementFn::IsDirected
                    | logical::GraphElementFn::IsSourceOf
                    | logical::GraphElementFn::IsDestinationOf
            ) && call.args.iter().all(|arg| {
                arg.index < elements && {
                    reads.push(BindingsName::CaseSensitive(arg.name.clone().into()));
                    true
                }
            })
        }
        _ => false,
    }
}
