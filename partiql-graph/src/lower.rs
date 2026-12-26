//! Lowering a logical graph pattern to the plan the matcher runs, and the checks every engine
//! makes on a graph match before it runs one: [`lower_pattern`] checks the pattern's groups,
//! [`check_paths`] its path variables and [`check_element_args`] each graph function call.
//! The last two read the match's variables and the calls in its expressions, which an engine
//! plans on its own, so each engine calls them where it plans those. An engine lowers each
//! WHERE clause itself, through [`WhereLowering`], and the plan names them by [`FilterId`].

use crate::kernel::{CmpOp, Comparison, GroupProof, Kernel, Needs, Operand, Scalar};
use crate::plan::{self as physical, FilterId, ValueFilter, Where};
use crate::reach::{names as names_variable, variables_read};
use crate::seed::{SeedKey, SeedRead};
use crate::store_read::StoreReads;
use crate::string_graph::StringGraphTypes;
use partiql_common::{MAX_GRAPH_GROUP_DEPTH, MAX_GRAPH_QUANTIFIER_BOUND};
use partiql_logical as logical;
use partiql_logical::Lit;
use partiql_logical::{
    AggFunc, BinaryOp, BindingsOp, GraphColumn, GraphMatchExpr, GraphMatchOutput, GroupingStrategy,
    PathComponent, SetQuantifier, UnaryOp, ValueExpr, VarRefType,
};
use partiql_value::BindingsName;
use std::borrow::Cow;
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
    Lowering {
        wheres,
        pattern,
        variables: None,
    }
    .path_pattern_match(pattern)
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

struct Lowering<'w, 'p, W> {
    wheres: &'w mut W,
    /// The whole pattern.
    pattern: &'p logical::graph::PathPatternMatch,
    /// The element variables of the pattern, once a WHERE needs them.
    variables: Option<Vec<&'p logical::graph::BindSpec>>,
}

/// The element variables of `pattern`, each once, in no order.
fn element_variables(pattern: &logical::graph::PathPatternMatch) -> Vec<&logical::graph::BindSpec> {
    let mut variables = pattern.binders();
    variables.retain(|b| !b.is_anon());
    variables.sort_unstable_by_key(|b| &b.0);
    variables.dedup();
    variables
}

impl<W: WhereLowering> Lowering<'_, '_, W> {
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
            outside: group.outside.iter().map(bind_spec).collect(),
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
                let pattern = self.pattern;
                let variables = self
                    .variables
                    .get_or_insert_with(|| element_variables(pattern));
                let read = variables_read(exprs, variables);
                ValueFilter::Filter(Where::new(self.wheres.lower_where(exprs, site)?, read))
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
                    // A WHERE that only compares properties also keeps its comparisons, which
                    // the evaluator can test before the path is whole.
                    let filter = filter.map(|filter| match (&series.filter, filter) {
                        (
                            logical::graph::ValueFilter::Filter(exprs),
                            ValueFilter::Filter(condition),
                        ) => {
                            let all = match (exprs.as_slice(), &*condition.exprs) {
                                ([expr], [_]) => comparisons(expr),
                                _ => None,
                            };
                            match all {
                                Some(all) => {
                                    ValueFilter::Compare(condition, all.into_boxed_slice())
                                }
                                None => ValueFilter::Filter(condition),
                            }
                        }
                        (_, filter) => filter,
                    });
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
/// them: `scan` scans, with no `AT`, a `(g MATCH ...)` or a `GRAPH_TABLE` whose columns cannot
/// fail ([`column_cannot_fail`]), and `group` has no keys and no `GROUP AS`, and only `COUNT`
/// aggregates of literals that are not NULL or MISSING. Such columns raise no error and do no
/// work, so not building them changes nothing but the time. A `(g MATCH ...)` row only reads
/// payloads. The count does not ask a graph store for them, so it gives a number where building
/// the rows would fail on a payload that the store cannot read.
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
    if !columns_cannot_fail(graph_match, strict) {
        return None;
    }
    let BindingsOp::GroupBy(logical::GroupBy {
        strategy: GroupingStrategy::GroupFull,
        exprs,
        aggregate_exprs,
        group_as_alias: None,
        ..
    }) = group
    else {
        return None;
    };
    if !exprs.is_empty() || aggregate_exprs.is_empty() || !aggregate_exprs.iter().all(counts_rows) {
        return None;
    }
    let names = aggregate_exprs.iter().map(|a| a.name.to_string()).collect();
    Some((graph_match, names))
}

/// Whether no column of `graph_match` can fail. A `(g MATCH ...)` has none.
fn columns_cannot_fail(graph_match: &GraphMatchExpr, strict: bool) -> bool {
    let columns: &[_] = match &graph_match.output {
        GraphMatchOutput::Payloads => &[],
        GraphMatchOutput::Columns(columns) => columns,
        _ => return false,
    };
    let elements = element_count(graph_match);
    let singletons = no_groups(&graph_match.pattern);
    columns
        .iter()
        .all(|c| column_cannot_fail(&c.expr, strict, elements, singletons))
}

/// The number of element variables of `graph_match`, which come first in its variables.
fn element_count(graph_match: &GraphMatchExpr) -> usize {
    graph_match
        .variables
        .len()
        .saturating_sub(graph_match.paths.len())
}

/// Whether `aggregate` is a `COUNT` of a literal that is not NULL or MISSING, which counts rows.
fn counts_rows(aggregate: &logical::AggregateExpression) -> bool {
    aggregate.func == AggFunc::AggCount
        && aggregate.setq == SetQuantifier::All
        && matches!(&aggregate.expr, ValueExpr::Lit(lit)
            if !matches!(lit.as_ref(), Lit::Null | Lit::Missing))
}

/// A graph match that gives one row per element of one variable with the number of its matches,
/// not one row per match.
#[derive(Debug, Clone)]
pub struct MatchGroup {
    /// The element variable.
    pub variable: String,
    /// The name of the attribute of each row that holds the number of matches.
    pub matches: String,
    /// What the match read of each variable before it was grouped, so that a graph store is
    /// asked for the same names, with the same charges and errors.
    pub reads: StoreReads,
    /// What must hold of a graph value for the match to group over it. Over any other graph, and
    /// over a graph store, it gives one row per match, each with 1 in [`Self::matches`].
    pub proof: Option<GroupProof>,
}

/// A scan of a graph match below a `GROUP BY`, rewritten to match in groups.
#[derive(Debug, Clone)]
pub struct GroupedScan {
    /// The scan, of a `GRAPH_TABLE` with only the columns that the `GROUP BY` reads. An engine
    /// adds [`MatchGroup::matches`] to each row.
    pub scan: BindingsOp,
    /// The number of matches that a row stands for, or one when it gives no integer, as for a value
    /// that is no graph, which is scanned as one row. It is at least one. The `GROUP BY` runs as it
    /// is written, but each aggregate takes its input this many times. That must be one step of work,
    /// since a row can stand for billions of matches.
    pub weight: ValueExpr,
    /// The element that the scan gives one row for, and where each row has its number of matches.
    pub match_group: MatchGroup,
}

/// `scan` rewritten to count matches per element, when every key and aggregate of `group` depends
/// on the element of one variable alone: the matches are first grouped by that element, which
/// an engine does while it matches, and the `GROUP BY` then groups one row per element, so it
/// computes and compares each key once per element. The rows come in the order of each element's
/// first match, so each group keeps its first key and its place.
///
/// `scan` scans, with no `AT`, a graph match with no quantified part, whose columns cannot fail
/// ([`column_cannot_fail`]). `group` has keys that read columns of one element variable, no
/// `GROUP AS`, and these aggregates, none of them `DISTINCT`:
/// - `COUNT` of a literal that is not NULL or MISSING.
/// - `COUNT` of what a key may be.
/// - `SUM` and `AVG` of a node's property that is an integer at every node. The scale of a sum of
///   decimals and the rounding of a sum of floats depend on the order of the inputs, so their
///   matches are not grouped.
/// - `MIN` and `MAX` of a node's property that is an integer at every node, or a string at every
///   node.
///
/// In strict mode a read that finds no value is an error. There a key or an argument is a literal,
/// a column that cannot fail, or a node's property that is an integer or a string at every node.
///
/// What must hold at every node is checked for each graph ([`MatchGroup::proof`]).
pub fn grouped_graph_match(
    scan: &BindingsOp,
    group: &BindingsOp,
    strict: bool,
) -> Option<GroupedScan> {
    let BindingsOp::Scan(logical::Scan {
        expr: ValueExpr::GraphMatch(graph_match),
        as_key,
        at_key: None,
    }) = scan
    else {
        return None;
    };
    let BindingsOp::GroupBy(logical::GroupBy {
        strategy: GroupingStrategy::GroupFull,
        exprs,
        aggregate_exprs,
        group_as_alias: None,
        ..
    }) = group
    else {
        return None;
    };
    if !no_groups(&graph_match.pattern) {
        return None;
    }
    let mut reads = vec![];
    for key in exprs.values() {
        let needs = strict.then_some(Needs::Present);
        columns_read(key, as_key, needs, &mut reads)?;
    }
    for aggregate in aggregate_exprs {
        if counts_rows(aggregate) {
            continue;
        }
        let needs = match aggregate.func {
            _ if aggregate.setq != SetQuantifier::All => return None,
            AggFunc::AggCount => strict.then_some(Needs::Present),
            AggFunc::AggSum | AggFunc::AggAvg => Some(Needs::Int),
            AggFunc::AggMin | AggFunc::AggMax => Some(Needs::OneKind),
            _ => return None,
        };
        if matches!(aggregate.expr, ValueExpr::Lit(_)) {
            return None;
        }
        columns_read(&aggregate.expr, as_key, needs, &mut reads)?;
    }
    let columns = row_columns(graph_match)?;
    let mut kept = vec![false; columns.len()];
    let mut variable: Option<&str> = None;
    let mut properties: Vec<(BindingsName<'static>, Needs)> = vec![];
    for read in &reads {
        // The lookup of a key in a row finds one column whatever the others hold.
        let mut found =
            (0..columns.len()).filter(|i| names_variable(read.column, &columns[*i].name));
        let (at, None) = (found.next()?, found.next()) else {
            return None;
        };
        kept[at] = true;
        let column = &columns[at].expr;
        if !matches!(column, ValueExpr::Lit(_)) {
            let of = column_variable(column, graph_match)?;
            if variable.is_some_and(|v| v != of) {
                return None;
            }
            variable = Some(of);
        }
        let Some(needs) = read.needs else {
            continue;
        };
        let steps = match (column, read.steps) {
            (ValueExpr::Path(_, steps), []) => steps.as_slice(),
            (ValueExpr::VarRef(..), steps) => steps,
            (_, []) if needs == Needs::Present => continue,
            // A whole element is refused too: a row leaves out one with no payload, and strict mode
            // makes reading it an error.
            _ => return None,
        };
        let [PathComponent::Key(property)] = steps else {
            return None;
        };
        properties.push((property.clone(), needs));
    }
    // In strict mode a property that is read was given a need above. The rest must not fail.
    let elements = element_count(graph_match);
    let cannot_fail = |(column, kept): (&GraphColumn, &bool)| {
        column_cannot_fail(&column.expr, strict && !kept, elements, true)
    };
    let whole_rows = matches!(graph_match.output, GraphMatchOutput::Payloads);
    if !whole_rows && !columns.iter().zip(&kept).all(cannot_fail) {
        return None;
    }
    let variable = variable?;
    let proof = match properties.is_empty() {
        true => None,
        false => Some(GroupProof::new(
            label_filter(node_label(&graph_match.pattern, variable)?).ok()?,
            properties,
        )),
    };
    // A key may name a column in any case, and must not find the number of matches.
    let mut matches = "$matches".to_string();
    while columns.iter().any(|c| {
        names_variable(
            &BindingsName::CaseInsensitive(matches.as_str().into()),
            &c.name,
        )
    }) {
        matches.push('$');
    }
    let weight = ValueExpr::Path(
        Box::new(ValueExpr::VarRef(
            BindingsName::CaseSensitive(as_key.clone().into()),
            VarRefType::Local,
        )),
        vec![PathComponent::Key(BindingsName::CaseSensitive(
            matches.clone().into(),
        ))],
    );
    let mut table = graph_match.as_ref().clone();
    let kept = columns.iter().zip(kept).filter(|(_, kept)| *kept);
    table.output = GraphMatchOutput::Columns(kept.map(|(c, _)| c.clone()).collect());
    Some(GroupedScan {
        scan: BindingsOp::Scan(logical::Scan {
            expr: ValueExpr::GraphMatch(Box::new(table)),
            as_key: as_key.clone(),
            at_key: None,
        }),
        weight,
        match_group: MatchGroup {
            variable: variable.to_string(),
            matches,
            reads: StoreReads::of(graph_match),
            proof,
        },
    })
}

/// `scan` rewritten to give one row per element of one variable, for a subquery that only asks whether
/// it has a row that `exprs`, its WHERE and its SELECT list, pass. They must read of each row only
/// that element, so its other rows would give the same.
///
/// The rows come in the order of each element's first match, so the first error stays the first. The
/// other conditions are those of [`grouped_graph_match`], with what `exprs` read as the keys.
pub fn distinct_graph_match<'e>(
    scan: &BindingsOp,
    exprs: impl IntoIterator<Item = &'e ValueExpr>,
    strict: bool,
) -> Option<GroupedScan> {
    let BindingsOp::Scan(logical::Scan {
        expr: ValueExpr::GraphMatch(graph_match),
        as_key,
        at_key: None,
    }) = scan
    else {
        return None;
    };
    let columns = row_columns(graph_match)?;
    let mut reads = vec![];
    for expr in exprs {
        row_reads(expr, as_key, &columns, &mut reads)?;
    }
    let keys = reads.into_iter().enumerate();
    let group = BindingsOp::GroupBy(logical::GroupBy {
        strategy: GroupingStrategy::GroupFull,
        exprs: keys.map(|(i, e)| (i.to_string(), e.clone())).collect(),
        aggregate_exprs: vec![],
        group_as_alias: None,
        group_as_names: vec![],
    });
    grouped_graph_match(scan, &group, strict)
}

/// Adds to `reads` each name or path of `expr` that may read the variable `row` of the `FROM`, whose
/// rows have `columns`. `None` unless `expr` has only operators over names, paths and literals.
fn row_reads<'e>(
    expr: &'e ValueExpr,
    row: &str,
    columns: &[GraphColumn],
    reads: &mut Vec<&'e ValueExpr>,
) -> Option<()> {
    let (first, operands) = expr.operator_chain();
    for (_, operand) in operands {
        row_reads(operand, row, columns, reads)?;
    }
    match first {
        ValueExpr::Lit(_) => {}
        ValueExpr::UnExpr(_, operand) => row_reads(operand, row, columns, reads)?,
        ValueExpr::VarRef(..) | ValueExpr::Path(..) | ValueExpr::DynamicLookup(_) => {
            if may_read(first, row, columns) {
                reads.push(first);
            }
        }
        _ => return None,
    }
    Some(())
}

/// Whether `expr`, a name or a path, may read the variable `row` of the `FROM`.
fn may_read(expr: &ValueExpr, row: &str, columns: &[GraphColumn]) -> bool {
    match expr {
        ValueExpr::VarRef(_, VarRefType::Global) => false,
        ValueExpr::VarRef(name, VarRefType::Local) => names_variable(name, row),
        // A name of the query around this one is looked up in the row first, where no column has it
        ValueExpr::DynamicLookup(lookups) => lookups.iter().any(|e| match e {
            ValueExpr::Path(base, steps) if is_row(base, row) => {
                // A name with `$` may be that of the attribute with the number of matches
                !matches!(steps.first(), Some(PathComponent::Key(
                    name @ (BindingsName::CaseSensitive(text) | BindingsName::CaseInsensitive(text)),
                )) if !text.starts_with('$')
                    && !columns.iter().any(|c| names_variable(name, &c.name)))
            }
            e => may_read(e, row, columns),
        }),
        ValueExpr::Path(base, steps) => {
            let known = |s: &_| matches!(s, PathComponent::Key(_) | PathComponent::Index(_));
            !steps.iter().all(known) || may_read(base, row, columns)
        }
        _ => true,
    }
}

/// What a key or an aggregate of a `GROUP BY` reads of a row of a graph match.
struct ColumnRead<'e> {
    column: &'e BindingsName<'static>,
    /// The steps into the value of the column.
    steps: &'e [PathComponent],
    /// What must hold of the value read, if anything.
    needs: Option<Needs>,
}

/// Adds what `expr`, a key or an argument of a `GROUP BY` over the rows `row`, reads to `reads`.
/// `None` when it reads anything that differs from row to row but columns by name, or may raise an
/// error of its own whatever they hold. What each read must hold is `needs`.
fn columns_read<'e>(
    expr: &'e ValueExpr,
    row: &str,
    needs: Option<Needs>,
    reads: &mut Vec<ColumnRead<'e>>,
) -> Option<()> {
    let is_global = |e: &ValueExpr| matches!(e, ValueExpr::VarRef(_, VarRefType::Global));
    match expr {
        ValueExpr::Lit(_) => Some(()),
        ValueExpr::Path(base, steps) => {
            let [PathComponent::Key(column), steps @ ..] = steps.as_slice() else {
                return None;
            };
            let known = |s: &_| matches!(s, PathComponent::Key(_) | PathComponent::Index(_));
            (is_row(base, row) && steps.iter().all(known)).then(|| {
                reads.push(ColumnRead {
                    column,
                    steps,
                    needs,
                });
            })
        }
        // A name with no qualifier is the first of these that is not MISSING. A read that must
        // hold something comes first, so that no global hides it.
        ValueExpr::DynamicLookup(lookups) => {
            if needs.is_some() && lookups.first().is_none_or(is_global) {
                return None;
            }
            lookups
                .iter()
                .filter(|e| !is_global(e))
                .try_for_each(|e| columns_read(e, row, needs, reads))
        }
        _ => None,
    }
}

/// The label expression of a node pattern of `pattern` that binds `variable`, one that tests labels
/// if there is one. Every node that `variable` binds has it. `None` for an edge variable.
fn node_label<'p>(
    pattern: &'p logical::graph::PathPatternMatch,
    variable: &str,
) -> Option<&'p logical::graph::LabelFilter> {
    use logical::graph::{LabelFilter, PathPatternMatch as P, TripleMatch};
    fn add<'p>(pattern: &'p P, variable: &str, found: &mut Vec<&'p LabelFilter>) {
        let of_triple = |triple: &'p TripleMatch| {
            let (left, _, right) = &triple.binders;
            let spec = &triple.spec.triple;
            [(left, &spec.lhs), (right, &spec.rhs)]
        };
        let mut add_named =
            |(binder, node): (&logical::graph::BindSpec, &'p logical::graph::NodeFilter)| {
                if binder.0 == variable {
                    found.push(&node.label);
                }
            };
        match pattern {
            P::Node(node) => add_named((&node.binder, &node.spec)),
            P::Match(triple) => of_triple(triple).into_iter().for_each(add_named),
            P::Concat(series, _) => {
                let triples = series.iter().flat_map(|s| &s.triples);
                triples.flat_map(of_triple).for_each(add_named);
            }
            P::Graph(graph) => graph.patterns.iter().for_each(|p| add(p, variable, found)),
            _ => {}
        }
    }
    let mut found = vec![];
    add(pattern, variable, &mut found);
    let tests = found.iter().find(|l| !matches!(l, LabelFilter::Always));
    tests.or(found.first()).copied()
}

/// Whether `expr` is the variable `row` of the `FROM`, or a global of its name where `row` is
/// MISSING.
fn is_row(expr: &ValueExpr, row: &str) -> bool {
    let local = match expr {
        ValueExpr::DynamicLookup(lookups) => match lookups.as_slice() {
            [first, rest @ ..]
                if rest
                    .iter()
                    .all(|e| matches!(e, ValueExpr::VarRef(_, VarRefType::Global))) =>
            {
                first
            }
            _ => return false,
        },
        expr => expr,
    };
    matches!(local, ValueExpr::VarRef(name, VarRefType::Local) if names_variable(name, row))
}

/// The one element variable that `expr`, a column that cannot fail and is not a literal, reads.
fn column_variable<'g>(expr: &ValueExpr, graph_match: &'g GraphMatchExpr) -> Option<&'g str> {
    let variables = &graph_match.variables[..element_count(graph_match)];
    match expr {
        ValueExpr::Path(base, _) => column_variable(base, graph_match),
        ValueExpr::VarRef(name, VarRefType::GraphElement) => {
            let mut found = pattern_variables(&graph_match.pattern)
                .into_iter()
                .filter(|v| names_variable(name, v));
            match (found.next(), found.next()) {
                (Some(one), None) => Some(one),
                _ => None,
            }
        }
        ValueExpr::GraphElementCall(call) => match call.args.as_slice() {
            [arg] => variables.get(arg.index).map(String::as_str),
            _ => None,
        },
        _ => None,
    }
}

/// The attributes of a row of `graph_match`, as `GRAPH_TABLE` columns.
fn row_columns(graph_match: &GraphMatchExpr) -> Option<Cow<'_, [GraphColumn]>> {
    match &graph_match.output {
        GraphMatchOutput::Payloads => Some(payload_columns(&graph_match.pattern).into()),
        GraphMatchOutput::Columns(columns) => Some(columns.into()),
        _ => None,
    }
}

/// The attributes of a row of a `(g MATCH ...)`, as `GRAPH_TABLE` columns: each named variable's
/// payload.
fn payload_columns(pattern: &logical::graph::PathPatternMatch) -> Vec<GraphColumn> {
    pattern_variables(pattern)
        .into_iter()
        .map(|name| {
            let element = ValueExpr::VarRef(
                BindingsName::CaseSensitive(name.to_string().into()),
                VarRefType::GraphElement,
            );
            GraphColumn::new(name.to_string(), element)
        })
        .collect()
}

/// The named variables of a `pattern` with [`no_groups`], each once.
fn pattern_variables(pattern: &logical::graph::PathPatternMatch) -> Vec<&str> {
    use logical::graph::{PathPatternMatch as P, TripleMatch};
    fn of_triple(triple: &TripleMatch) -> Vec<&logical::graph::BindSpec> {
        let (left, edge, right) = &triple.binders;
        vec![left, edge, right]
    }
    fn add<'p>(pattern: &'p P, binders: &mut Vec<&'p logical::graph::BindSpec>) {
        match pattern {
            P::Node(node) => binders.push(&node.binder),
            P::Match(triple) => binders.extend(of_triple(triple)),
            P::Concat(series, _) => {
                binders.extend(series.iter().flat_map(|s| &s.triples).flat_map(of_triple));
            }
            P::Graph(graph) => graph.patterns.iter().for_each(|p| add(p, binders)),
            _ => {}
        }
    }
    let mut binders = vec![];
    add(pattern, &mut binders);
    let mut names: Vec<&str> = vec![];
    for binder in binders {
        if !binder.is_anon() && !names.contains(&binder.0.as_str()) {
            names.push(&binder.0);
        }
    }
    names
}

/// Whether evaluating `expr` as a `GRAPH_TABLE` column records no error and does no work, so a
/// count that does not evaluate it records and charges what building the rows does.
/// `elements` is the number of element variables, and `singletons` whether each is bound to
/// one element in every match.
///
/// The columns are literals, and `ELEMENT_ID`, `IS LABELED` and
/// `PROPERTY_EXISTS` of one element variable when every variable is a singleton. In
/// permissive mode a property read `v.key`, with keys and indexes only, is one too: a path step
/// that finds no value gives MISSING with no error. In strict mode it is an error.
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
/// only on the node, so the host can keep its result at each node where it records no error.
/// The planner does not prove that it cannot fail: the host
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
        ValueExpr::BinaryExpr(..) => {
            let (first, chain) = expr.operator_chain();
            chain.iter().all(|(op, _)| {
                matches!(
                    op,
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
                        | BinaryOp::In
                )
            }) && each(first)
                && chain.iter().rev().all(|(_, right)| each(right))
        }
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

/// `expr` as a side of a comparison: a property of an element variable, or an integer or string
/// literal.
fn operand(expr: &ValueExpr) -> Option<Operand> {
    match expr {
        ValueExpr::Path(base, steps) => match (base.as_ref(), steps.as_slice()) {
            (ValueExpr::VarRef(variable, VarRefType::GraphElement), [PathComponent::Key(key)]) => {
                Some(Operand::Property {
                    variable: variable.clone(),
                    key: key.clone(),
                })
            }
            _ => None,
        },
        ValueExpr::Lit(lit) => Some(Operand::Literal(match lit.as_ref() {
            Lit::Int8(i) => Scalar::Int(i64::from(*i)),
            Lit::Int16(i) => Scalar::Int(i64::from(*i)),
            Lit::Int32(i) => Scalar::Int(i64::from(*i)),
            Lit::Int64(i) => Scalar::Int(*i),
            Lit::String(s) => Scalar::Str(s.clone()),
            _ => return None,
        })),
        _ => None,
    }
}

fn cmp_op(op: &BinaryOp) -> Option<CmpOp> {
    Some(match op {
        BinaryOp::Eq => CmpOp::Eq,
        BinaryOp::Neq => CmpOp::Neq,
        BinaryOp::Lt => CmpOp::Lt,
        BinaryOp::Lteq => CmpOp::Lteq,
        BinaryOp::Gt => CmpOp::Gt,
        BinaryOp::Gteq => CmpOp::Gteq,
        _ => return None,
    })
}

/// The comparisons that `expr` is the `AND` of, in order, when it is one: each of a property of
/// an element variable with another, or with an integer or string literal.
fn comparisons(expr: &ValueExpr) -> Option<Vec<Comparison>> {
    let comparison = |e: &ValueExpr| match e {
        ValueExpr::BinaryExpr(op, l, r) => {
            let (op, left, right) = (cmp_op(op)?, operand(l)?, operand(r)?);
            let literals = matches!((&left, &right), (Operand::Literal(_), Operand::Literal(_)));
            (!literals).then_some(Comparison { left, op, right })
        }
        _ => None,
    };
    let (mut first, mut all) = (expr, vec![]);
    while let ValueExpr::BinaryExpr(BinaryOp::And, l, r) = first {
        all.push(comparison(r)?);
        first = l;
    }
    all.push(comparison(first)?);
    all.reverse();
    Some(all)
}

/// The kernel of `expr`, one expression of a node WHERE that reads only its own node
/// ([`node_only_reads`]): comparisons of a property with an integer or string literal,
/// `IS LABELED`, boolean literals, and `NOT`, `AND` and `OR` of these. `None` for any other
/// expression, which is evaluated as written.
pub fn plan_kernel(expr: &ValueExpr) -> Option<Kernel> {
    let property = |e: &ValueExpr| match operand(e) {
        Some(Operand::Property { key, .. }) => Some(key),
        _ => None,
    };
    let literal = |e: &ValueExpr| match operand(e) {
        Some(Operand::Literal(lit)) => Some(lit),
        _ => None,
    };
    Some(match expr {
        ValueExpr::Lit(lit) => match lit.as_ref() {
            Lit::Bool(b) => Kernel::Bool(*b),
            _ => return None,
        },
        ValueExpr::UnExpr(UnaryOp::Not, e) => Kernel::Not(Box::new(plan_kernel(e)?)),
        ValueExpr::BinaryExpr(op @ (BinaryOp::And | BinaryOp::Or), ..) => {
            let (mut first, mut kernels) = (expr, vec![]);
            while let ValueExpr::BinaryExpr(link, l, r) = first {
                if link != op {
                    break;
                }
                kernels.push(plan_kernel(r)?);
                first = l;
            }
            kernels.push(plan_kernel(first)?);
            kernels.reverse();
            match op {
                BinaryOp::And => Kernel::And(kernels),
                _ => Kernel::Or(kernels),
            }
        }
        ValueExpr::BinaryExpr(op, l, r) => {
            let op = cmp_op(op)?;
            if let (Some(key), Some(lit)) = (property(l), literal(r)) {
                Kernel::Cmp { key, op, lit }
            } else if let (Some(lit), Some(key)) = (literal(l), property(r)) {
                Kernel::Cmp {
                    key,
                    op: op.flip(),
                    lit,
                }
            } else {
                return None;
            }
        }
        ValueExpr::GraphElementCall(call) if call.args.len() == 1 => match &call.func {
            logical::GraphElementFn::IsLabeled(label) => Kernel::Labeled(label_filter(label).ok()?),
            _ => return None,
        },
        _ => return None,
    })
}

/// The seed parts ([`seed_parts`]) of one conjunct of a node WHERE, when every other conjunct
/// cannot fail ([`test_cannot_fail`]). For a node the index leaves out, the seeded conjunct is
/// then FALSE, NULL or MISSING with no error, and so is the whole WHERE, which is what the
/// index promises. `elements` is the number of element variables of the match.
pub fn seed_conjunct(
    expr: &ValueExpr,
    elements: usize,
) -> Option<(BindingsName<'static>, SeedRead, &ValueExpr, SeedKey)> {
    fn conjuncts<'e>(expr: &'e ValueExpr, out: &mut Vec<&'e ValueExpr>) {
        let (mut first, mut rest) = (expr, vec![]);
        while let ValueExpr::BinaryExpr(BinaryOp::And, l, r) = first {
            rest.push(r);
            first = l;
        }
        out.push(first);
        rest.into_iter().rev().for_each(|r| conjuncts(r, out));
    }
    let mut all = vec![];
    conjuncts(expr, &mut all);
    all.iter().enumerate().find_map(|(i, conjunct)| {
        let parts = seed_parts(conjunct)?;
        all.iter()
            .enumerate()
            .all(|(j, other)| i == j || test_cannot_fail(other, elements))
            .then_some(parts)
    })
}

/// Whether `expr`, a test in an element WHERE, gives TRUE, FALSE, NULL or MISSING, records no
/// error in either mode and does no work, whatever the graph holds. In an element WHERE every
/// variable is bound to one element or not bound at all.
///
/// The tests are boolean literals, NULL and MISSING, `IS LABELED` and `PROPERTY_EXISTS` of an
/// element variable, `ELEMENT_ID(v) = literal` and `<>`, `ELEMENT_ID(v)` ordered against a
/// string literal (it is a string or NULL), and `NOT`, `AND` and `OR` of tests. A comparison
/// that reads a property is not one: a comparison reads each operand's value, and a payload
/// value of a boxed type that cannot be read is an error in both modes.
pub fn test_cannot_fail(expr: &ValueExpr, elements: usize) -> bool {
    let plain = |e: &ValueExpr| {
        matches!(e, ValueExpr::Lit(lit) if matches!(lit.as_ref(),
            Lit::Null | Lit::Missing | Lit::Bool(_) | Lit::String(_)
                | Lit::Int8(_) | Lit::Int16(_) | Lit::Int32(_) | Lit::Int64(_)))
    };
    let string = |e: &ValueExpr| matches!(e, ValueExpr::Lit(lit) if matches!(lit.as_ref(), Lit::String(_) | Lit::Null));
    let element_id = |e: &ValueExpr| {
        matches!(e, ValueExpr::GraphElementCall(call)
            if call.func == logical::GraphElementFn::ElementId
                && element_args(call, elements))
    };
    match expr {
        ValueExpr::Lit(lit) => matches!(lit.as_ref(), Lit::Null | Lit::Missing | Lit::Bool(_)),
        ValueExpr::UnExpr(UnaryOp::Not, e) => test_cannot_fail(e, elements),
        ValueExpr::BinaryExpr(BinaryOp::And | BinaryOp::Or, ..) => {
            let mut first = expr;
            while let ValueExpr::BinaryExpr(BinaryOp::And | BinaryOp::Or, l, r) = first {
                if !test_cannot_fail(r, elements) {
                    return false;
                }
                first = l;
            }
            test_cannot_fail(first, elements)
        }
        ValueExpr::BinaryExpr(BinaryOp::Eq | BinaryOp::Neq, l, r) => {
            (element_id(l) && plain(r)) || (plain(l) && element_id(r))
        }
        ValueExpr::BinaryExpr(
            BinaryOp::Lt | BinaryOp::Lteq | BinaryOp::Gt | BinaryOp::Gteq,
            l,
            r,
        ) => (element_id(l) && string(r)) || (string(l) && element_id(r)),
        ValueExpr::GraphElementCall(call) => {
            matches!(
                call.func,
                logical::GraphElementFn::IsLabeled(_) | logical::GraphElementFn::PropertyExists(_)
            ) && element_args(call, elements)
        }
        _ => false,
    }
}

/// The parts of a node WHERE that can seed a path's head: `v.key = literal`,
/// `ELEMENT_ID(v) = literal`, or either written the other way round, with an integer or string
/// literal. Gives the variable, what is read, the read's expression, and the literal.
pub fn seed_parts(
    expr: &ValueExpr,
) -> Option<(BindingsName<'static>, SeedRead, &ValueExpr, SeedKey)> {
    let ValueExpr::BinaryExpr(BinaryOp::Eq, l, r) = expr else {
        return None;
    };
    let key = |lit: &ValueExpr| match lit {
        ValueExpr::Lit(lit) => match lit.as_ref() {
            Lit::Int8(i) => Some(SeedKey::Int(i64::from(*i))),
            Lit::Int16(i) => Some(SeedKey::Int(i64::from(*i))),
            Lit::Int32(i) => Some(SeedKey::Int(i64::from(*i))),
            Lit::Int64(i) => Some(SeedKey::Int(*i)),
            Lit::String(s) => Some(SeedKey::Str(s.clone())),
            _ => None,
        },
        _ => None,
    };
    let read = |read: &ValueExpr| match read {
        ValueExpr::Path(base, steps) => match (base.as_ref(), steps.as_slice()) {
            (ValueExpr::VarRef(var, VarRefType::GraphElement), [PathComponent::Key(key)]) => {
                Some((var.clone(), SeedRead::Property(key.clone())))
            }
            _ => None,
        },
        ValueExpr::GraphElementCall(call)
            if call.func == logical::GraphElementFn::ElementId && call.args.len() == 1 =>
        {
            Some((
                BindingsName::CaseSensitive(call.args[0].name.clone().into()),
                SeedRead::ElementId,
            ))
        }
        _ => None,
    };
    if let (Some((var, what)), Some(key)) = (read(l), key(r)) {
        return Some((var, what, l.as_ref(), key));
    }
    if let (Some((var, what)), Some(key)) = (read(r), key(l)) {
        return Some((var, what, r.as_ref(), key));
    }
    None
}
