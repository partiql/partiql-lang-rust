use crate::error::{ErrorNode, PlanErr, PlanningError};
use crate::eval;
use crate::eval::evaluable::{
    AggregateFunction, Any, Avg, Count, EvalGroupingStrategy, EvalJoinKind, EvalOrderBy,
    EvalOrderBySortCondition, EvalOrderBySortSpec, EvalOuterExcept, EvalOuterIntersect,
    EvalOuterUnion, EvalSubQueryExpr, Evaluable, Every, GraphCountSource, Max, Min, Sum, Takes,
};
use crate::eval::expr::{
    is_cast_target, BindError, BindEvalExpr, ChainOperand, EvalBagExpr, EvalBetweenExpr,
    EvalCastExpr, EvalChain, EvalCollFn, EvalDynamicLookup, EvalExpr, EvalExtractFn, EvalFnAbs,
    EvalFnBaseTableExpr, EvalFnCardinality, EvalFnCollToScalar, EvalFnExists, EvalFnInRows,
    EvalFnOverlay, EvalFnPosition, EvalFnSubstring, EvalGraphElementCall, EvalGraphGroup,
    EvalGraphMatch, EvalIsTypeExpr, EvalJsonOp, EvalJsonParse, EvalLikeMatch,
    EvalLikeNonStringNonLiteralMatch, EvalListExpr, EvalLitExpr, EvalOpBinary, EvalOpUnary,
    EvalOverlapsExpr, EvalPath, EvalPathLength, EvalSearchedCaseExpr, EvalStringFn, EvalTrimFn,
    EvalTupleExpr, EvalVarRef, JsonOpKind, LookupCandidate,
};
use crate::eval::graph::kernel::KernelHint;
use crate::eval::graph::plan::FilterId;
use crate::eval::graph::seed::SeedHint;
use crate::eval::graph::string_graph::StringGraphTypes;
use crate::eval::EvalPlan;
use itertools::Itertools;
use partiql_catalog::catalog::{FunctionEntryFunction, SharedCatalog};
use partiql_extension_ion::boxed_ion::BoxedIonType;
use partiql_graph::element::ElementFn;
use partiql_graph::lower::{
    check_element_args, check_paths, counted_graph_match, grouped_graph_match, label_filter,
    lower_pattern, node_only_reads, path_patterns, plan_kernel, seed_conjunct, LowerError,
    MatchGroup, WhereLowering, WhereSite,
};
use partiql_graph::reach::ends_only;
use partiql_graph::store_read::StoreReads;
use partiql_json::ops::{JsonOpSite, JsonQueryOptions, JsonValueOptions, PassingSpec};
use partiql_logical as logical;
use partiql_logical::{
    AggFunc, BagOperator, BinaryOp, BindingsOp, CallName, GraphMatchExpr, GraphMatchOutput,
    GroupingStrategy, IsTypeExpr, JoinKind, Lit, LogicalPlan, OpId, PathComponent, Pattern,
    PatternMatchExpr, ProjectAllMode, SearchedCase, SetQuantifier, SortSpecNullOrder,
    SortSpecOrder, Type, UnaryOp, ValueExpr, VarRefType,
};
use partiql_value::boxed_variant::DynBoxedVariantTypeFactory;
use partiql_value::{Bag, BindingsName, GraphVarIndex, List, Tuple, Value, Variant};
use petgraph::prelude::StableGraph;
use rustc_hash::FxHashMap;

#[macro_export]
macro_rules! correct_num_args_or_err {
    ($self:expr, $args:expr, $exact_num:literal, $name:expr) => {
        if $args.len() != $exact_num {
            $self.errors.push(PlanningError::IllegalState(format!(
                "Wrong number of arguments for {}",
                $name.to_string()
            )));
            return Box::new(ErrorNode::new());
        }
    };
    ($self:expr, $args:expr, $min_num:literal, $max_num:literal, $name:expr) => {
        if !($min_num..=$max_num).contains(&$args.len()) {
            $self
                .errors
                .push(PlanningError::IllegalState($name.to_string()));
            return Box::new(ErrorNode::new());
        }
    };
}

#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum EvaluationMode {
    Strict,
    Permissive,
}

pub struct EvaluatorPlanner<'c> {
    mode: EvaluationMode,
    catalog: &'c dyn SharedCatalog,
    errors: Vec<PlanningError>,
    /// For each graph match being planned, innermost last: how many of its variables are
    /// element variables, and how many it has with its path variables.
    graph_scopes: Vec<(usize, usize)>,
    /// For each graph match being planned, innermost last, the expressions of its WHERE
    /// clauses, which its plan names by [`partiql_graph::FilterId`].
    graph_filters: Vec<Vec<Box<dyn EvalExpr>>>,
    /// For each graph match being planned, innermost last, its node WHERE clauses that can
    /// seed a path's head from an index.
    graph_seeds: Vec<Vec<SeedHint>>,
    /// For each graph match being planned, innermost last, its node WHERE clauses whose result
    /// at a node can be kept ([`node_only_reads`]), with the variables each one reads.
    graph_node_wheres: Vec<Vec<(FilterId, Vec<BindingsName<'static>>)>>,
    /// For each graph match being planned, innermost last, its node WHERE expressions that have
    /// a proven kernel ([`kernel`](crate::eval::graph::kernel)).
    graph_kernels: Vec<Vec<KernelHint>>,
    /// Set while the subquery of an `EXISTS` is planned, which reads only whether it has a
    /// row; [`Self::plan_eval`] takes it.
    exists_subquery: bool,
    /// For each subquery being planned, outermost first, the names that it reads from outside it, each once.
    outer_names: Vec<Vec<BindingsName<'static>>>,
    /// Set while a scan that [`partiql_graph::reach::reach_scans`] chose is planned; its graph match takes
    /// it, and runs its path pattern as [`physical::PathPatternMatch::Reach`].
    reach_next: bool,
    /// Set while a scan that [`grouped_graph_match`] rewrote is planned; its graph match takes it.
    group_next: Option<MatchGroup>,
    /// How many rows each row of the next `GROUP BY` stands for, when it reads such a match.
    weight_next: Option<logical::ValueExpr>,
}

impl From<(&str, BindError)> for PlanningError {
    fn from((name, err): (&str, BindError)) -> Self {
        match err {
            BindError::ArgNumMismatch { .. } => {
                PlanningError::IllegalState(format!("Wrong number of arguments for {name}"))
            }
            BindError::Unknown => {
                PlanningError::IllegalState(format!("Unknown error binding {name}"))
            }
            BindError::NotYetImplemented(name) => PlanningError::NotYetImplemented(name),
            BindError::ArgumentConstraint(msg) => PlanningError::IllegalState(msg),
            BindError::LiteralValue(err) => {
                PlanningError::IllegalState(format!("Literal error: {err}"))
            }
        }
    }
}

impl TryFrom<&logical::SetQuantifier> for eval::evaluable::SetQuantifier {
    type Error = BindError;

    fn try_from(setq: &SetQuantifier) -> Result<Self, Self::Error> {
        Ok(match setq {
            SetQuantifier::All => eval::evaluable::SetQuantifier::All,
            SetQuantifier::Distinct => eval::evaluable::SetQuantifier::Distinct,
            _ => return Err(BindError::NotYetImplemented("set quantifier".into())),
        })
    }
}

impl TryFrom<&UnaryOp> for EvalOpUnary {
    type Error = BindError;

    fn try_from(op: &UnaryOp) -> Result<Self, Self::Error> {
        Ok(match op {
            UnaryOp::Pos => EvalOpUnary::Pos,
            UnaryOp::Neg => EvalOpUnary::Neg,
            UnaryOp::Not => EvalOpUnary::Not,
            _ => return Err(BindError::NotYetImplemented("unary operator".into())),
        })
    }
}

impl EvalOpBinary {
    /// The operator `op`, whose right operand is `rhs`.
    fn try_new(op: &BinaryOp, rhs: &ValueExpr) -> Result<Self, BindError> {
        let skip = rhs.is_boolean_or_unknown();
        Ok(match op {
            BinaryOp::And => EvalOpBinary::And { skip },
            BinaryOp::Or => EvalOpBinary::Or { skip },
            BinaryOp::Concat => EvalOpBinary::Concat,
            BinaryOp::Eq => EvalOpBinary::Eq,
            BinaryOp::Neq => EvalOpBinary::Neq,
            BinaryOp::Gt => EvalOpBinary::Gt,
            BinaryOp::Gteq => EvalOpBinary::Gteq,
            BinaryOp::Lt => EvalOpBinary::Lt,
            BinaryOp::Lteq => EvalOpBinary::Lteq,
            BinaryOp::Add => EvalOpBinary::Add,
            BinaryOp::Sub => EvalOpBinary::Sub,
            BinaryOp::Mul => EvalOpBinary::Mul,
            BinaryOp::Div => EvalOpBinary::Div,
            BinaryOp::Mod => EvalOpBinary::Mod,
            BinaryOp::Exp => EvalOpBinary::Exp,
            BinaryOp::BitwiseAnd => EvalOpBinary::BitwiseAnd,
            BinaryOp::In => EvalOpBinary::In,
            _ => return Err(BindError::NotYetImplemented("binary operator".into())),
        })
    }
}

impl<'c> EvaluatorPlanner<'c> {
    pub fn new(mode: EvaluationMode, catalog: &'c dyn SharedCatalog) -> Self {
        EvaluatorPlanner {
            mode,
            catalog,
            errors: vec![],
            graph_scopes: vec![],
            graph_filters: vec![],
            graph_seeds: vec![],
            graph_node_wheres: vec![],
            graph_kernels: vec![],
            exists_subquery: false,
            outer_names: vec![],
            reach_next: false,
            group_next: None,
            weight_next: None,
        }
    }

    #[inline]
    pub fn compile(&mut self, plan: &LogicalPlan<BindingsOp>) -> Result<EvalPlan, PlanErr> {
        let plan = match self.mode {
            EvaluationMode::Strict => self.plan_eval::<true>(plan),
            EvaluationMode::Permissive => self.plan_eval::<false>(plan),
        };
        let errors = std::mem::take(&mut self.errors);
        if !errors.is_empty() {
            Err(PlanErr { errors })
        } else {
            Ok(plan)
        }
    }

    #[inline]
    fn plan_eval<const STRICT: bool>(&mut self, lg: &LogicalPlan<BindingsOp>) -> EvalPlan {
        let flows = lg.flows();
        // The graph scans read only through their endpoints, under an operator that removes
        // duplicates, which may run as reachability.
        let reach =
            partiql_graph::reach::reach_scans(lg, std::mem::take(&mut self.exists_subquery));

        let mut plan_graph: StableGraph<_, _> = Default::default();
        let mut seen = FxHashMap::default();

        // A scan of a graph match whose only reader is a `COUNT(*)` with no keys runs as one
        // operator, which counts the matches instead of building a row for each.
        let mut fused = FxHashMap::default();
        // A scan of a graph match below a `GROUP BY` that reads one element of each row runs as
        // this instead: a match that gives a row per element, and how many rows each stands for.
        let mut grouped = FxHashMap::default();
        let mut rewritten = FxHashMap::default();
        let mut weights = FxHashMap::default();
        for (s, d, branch_num) in flows {
            if *branch_num != 0 || seen.contains_key(s) || seen.contains_key(d) {
                continue;
            }
            let readers = flows.iter().filter(|(x, _, _)| x == s).count();
            let sources = flows.iter().filter(|(_, y, _)| y == d).count();
            if readers != 1 || sources != 1 {
                continue;
            }
            let (Some(scan), Some(group)) = (lg.operator(*s), lg.operator(*d)) else {
                continue;
            };
            if let Some(op) = self.graph_count::<{ STRICT }>(scan, group) {
                let node = plan_graph.add_node(op);
                seen.insert(*s, node);
                seen.insert(*d, node);
                fused.insert(*s, *d);
            } else if let Some(group) = grouped_graph_match(scan, group, STRICT) {
                grouped.insert(*s, group.match_group);
                rewritten.insert(*s, group.scan);
                weights.insert(*d, group.weight);
            }
        }

        for (s, d, branch_num) in flows {
            if fused.get(s) == Some(d) {
                continue;
            }
            let mut add_node = |op_id: &OpId| {
                let logical_op = rewritten
                    .get(op_id)
                    .unwrap_or_else(|| lg.operator(*op_id).unwrap());
                *seen.entry(*op_id).or_insert_with(|| {
                    self.reach_next = reach.contains(op_id);
                    self.group_next = grouped.remove(op_id);
                    self.weight_next = weights.remove(op_id);
                    let node = self.get_eval_node::<{ STRICT }>(logical_op);
                    self.reach_next = false;
                    self.group_next = None;
                    self.weight_next = None;
                    plan_graph.add_node(node)
                })
            };

            let (s, d) = (add_node(s), add_node(d));
            plan_graph.add_edge(s, d, *branch_num);
        }
        let mode = if STRICT {
            EvaluationMode::Strict
        } else {
            EvaluationMode::Permissive
        };
        EvalPlan::new(mode, plan_graph)
    }

    /// The fused [`eval::evaluable::EvalGraphCount`] for `scan` into `group`, when `scan`
    /// scans a `GRAPH_TABLE` whose columns cannot fail ([`column_cannot_fail`]), with no
    /// `AT`, and `group` has no keys and no `GROUP AS`, and only `COUNT` aggregates of
    /// literals that are not NULL or MISSING. Such columns raise no error and do no work, so
    /// not building them changes nothing but the time.
    fn graph_count<const STRICT: bool>(
        &mut self,
        scan: &BindingsOp,
        group: &BindingsOp,
    ) -> Option<Box<dyn Evaluable>> {
        let (graph_match, names) = counted_graph_match(scan, group, STRICT)?;
        let source = match self.plan_graph_match::<{ STRICT }>(graph_match) {
            Ok((graph_match, args)) => match graph_match.bind_count::<{ STRICT }>(args) {
                Ok(count) => GraphCountSource::Count(count),
                Err(err) => GraphCountSource::Expr(self.err(("graphmatch expr", err).into())),
            },
            Err(error) => GraphCountSource::Expr(error),
        };
        Some(Box::new(eval::evaluable::EvalGraphCount {
            source,
            names,
            strict: STRICT,
        }))
    }

    fn get_eval_node<const STRICT: bool>(&mut self, be: &BindingsOp) -> Box<dyn Evaluable> {
        match be {
            BindingsOp::Scan(logical::Scan {
                expr,
                as_key,
                at_key,
            }) => {
                if let Some(at_key) = at_key {
                    Box::new(
                        eval::evaluable::EvalScan::new_with_at_key(
                            self.plan_value::<{ STRICT }>(expr),
                            as_key,
                            at_key,
                        )
                        .with_strict(STRICT),
                    )
                } else {
                    Box::new(
                        eval::evaluable::EvalScan::new(self.plan_value::<{ STRICT }>(expr), as_key)
                            .with_strict(STRICT),
                    )
                }
            }
            BindingsOp::Project(logical::Project { exprs }) => {
                let exprs: Vec<(_, _)> = exprs
                    .iter()
                    .map(|(k, v)| (k.clone(), self.plan_value::<{ STRICT }>(v)))
                    .collect();
                Box::new(eval::evaluable::EvalSelect::new(exprs))
            }
            BindingsOp::ProjectAll(mode) => {
                let pass_through = match mode {
                    ProjectAllMode::PassThrough => true,
                    ProjectAllMode::Unwrap => false,
                    _ => return self.err_nyi("project-all mode"),
                };
                Box::new(eval::evaluable::EvalSelectAll::new(pass_through))
            }
            BindingsOp::ProjectValue(logical::ProjectValue { expr }) => {
                let expr = self.plan_value::<{ STRICT }>(expr);
                Box::new(eval::evaluable::EvalSelectValue::new(expr))
            }
            BindingsOp::Filter(logical::Filter { expr }) => Box::new(
                eval::evaluable::EvalFilter::new(self.plan_value::<{ STRICT }>(expr)),
            ),
            BindingsOp::Having(logical::Having { expr }) => Box::new(
                eval::evaluable::EvalHaving::new(self.plan_value::<{ STRICT }>(expr)),
            ),
            BindingsOp::Distinct => Box::new(eval::evaluable::EvalDistinct::new()),
            BindingsOp::Sink => Box::new(eval::evaluable::EvalSink {}),
            BindingsOp::Pivot(logical::Pivot { key, value }) => {
                Box::new(eval::evaluable::EvalPivot {
                    key: self.plan_value::<{ STRICT }>(key),
                    value: self.plan_value::<{ STRICT }>(value),
                    strict: STRICT,
                })
            }
            BindingsOp::Unpivot(logical::Unpivot {
                expr,
                as_key,
                at_key,
            }) => {
                let expr = self.plan_value::<{ STRICT }>(expr);
                let unpivot = eval::evaluable::EvalUnpivot::new(expr, as_key, at_key.clone());
                Box::new(unpivot.with_strict(STRICT))
            }
            BindingsOp::Join(logical::Join {
                kind,
                left,
                right,
                on,
            }) => {
                let kind = match kind {
                    // Model CROSS JOINs as INNER JOINs as mentioned by equivalence mentioned in
                    // section 5.3 of spec https://partiql.org/assets/PartiQL-Specification.pdf#subsection.5.3
                    JoinKind::Cross | JoinKind::Inner => EvalJoinKind::Inner,
                    JoinKind::Left => EvalJoinKind::Left,
                    JoinKind::Right => EvalJoinKind::Right,
                    JoinKind::Full => EvalJoinKind::Full,
                    _ => return self.err_nyi("join kind"),
                };
                let on = on
                    .as_ref()
                    .map(|on_condition| self.plan_value::<{ STRICT }>(on_condition));
                Box::new(eval::evaluable::EvalJoin::new(
                    kind,
                    self.get_eval_node::<{ STRICT }>(left),
                    self.get_eval_node::<{ STRICT }>(right),
                    on,
                    STRICT,
                ))
            }
            BindingsOp::GroupBy(logical::GroupBy {
                strategy,
                exprs,
                aggregate_exprs,
                group_as_alias,
                group_as_names,
            }) => {
                let weight = self.weight_next.take();
                // A row with no number of matches counts as one, which is no error in either mode
                let weight = weight.map(|w| self.plan_value::<false>(&w));
                let strategy = match strategy {
                    GroupingStrategy::GroupFull => EvalGroupingStrategy::GroupFull,
                    GroupingStrategy::GroupPartial => EvalGroupingStrategy::GroupPartial,
                    _ => return self.err_nyi("grouping strategy"),
                };
                let (aliases, exprs): (Vec<String>, Vec<Box<dyn EvalExpr>>) = exprs
                    .iter()
                    .map(|(k, v)| (k.clone(), self.plan_value::<{ STRICT }>(v)))
                    .unzip();

                let mut aggs = Vec::new();
                let mut distinct_aggs = Vec::new();
                for a_e in aggregate_exprs {
                    let takes = match &a_e.func {
                        AggFunc::AggMin | AggFunc::AggMax => Takes::Compared,
                        AggFunc::AggSum => Takes::Numbers("SUM"),
                        AggFunc::AggAvg => Takes::Numbers("AVG"),
                        AggFunc::AggAny => Takes::Booleans("ANY"),
                        AggFunc::AggEvery => Takes::Booleans("EVERY"),
                        _ => Takes::Any,
                    };
                    let func = match &a_e.func {
                        AggFunc::AggAvg => Box::new(Avg {}) as Box<dyn AggregateFunction>,
                        AggFunc::AggCount => Box::new(Count {}) as Box<dyn AggregateFunction>,
                        AggFunc::AggMax => Box::new(Max {}) as Box<dyn AggregateFunction>,
                        AggFunc::AggMin => Box::new(Min {}) as Box<dyn AggregateFunction>,
                        AggFunc::AggSum => Box::new(Sum {}) as Box<dyn AggregateFunction>,
                        AggFunc::AggAny => Box::new(Any {}) as Box<dyn AggregateFunction>,
                        AggFunc::AggEvery => Box::new(Every {}) as Box<dyn AggregateFunction>,
                        _ => return self.err_nyi("aggregate function"),
                    };
                    let agg = eval::evaluable::AggregateExpression {
                        name: a_e.name.to_string(),
                        expr: self.plan_value::<{ STRICT }>(&a_e.expr),
                        func,
                        takes,
                        strict: STRICT,
                    };
                    match a_e.setq {
                        SetQuantifier::All => aggs.push(agg),
                        SetQuantifier::Distinct => distinct_aggs.push(agg),
                        _ => return self.err_nyi("aggregate set quantifier"),
                    }
                }

                let group_as_alias = group_as_alias
                    .as_ref()
                    .map(std::string::ToString::to_string);
                let group_by = eval::evaluable::EvalGroupBy::new(
                    strategy,
                    exprs,
                    aliases,
                    aggs,
                    distinct_aggs,
                    group_as_alias,
                    group_as_names.clone(),
                );
                Box::new(group_by.with_weight(weight))
            }
            BindingsOp::ExprQuery(logical::ExprQuery { expr }) => {
                let expr = self.plan_value::<{ STRICT }>(expr);
                Box::new(eval::evaluable::EvalExprQuery::new(expr))
            }
            BindingsOp::OrderBy(logical::OrderBy { specs }) => {
                let mut cmp = Vec::with_capacity(specs.len());
                for spec in specs {
                    let expr = self.plan_value::<{ STRICT }>(&spec.expr);
                    let spec = match (&spec.order, &spec.null_order) {
                        (SortSpecOrder::Asc, SortSpecNullOrder::First) => {
                            EvalOrderBySortSpec::AscNullsFirst
                        }
                        (SortSpecOrder::Asc, SortSpecNullOrder::Last) => {
                            EvalOrderBySortSpec::AscNullsLast
                        }
                        (SortSpecOrder::Desc, SortSpecNullOrder::First) => {
                            EvalOrderBySortSpec::DescNullsFirst
                        }
                        (SortSpecOrder::Desc, SortSpecNullOrder::Last) => {
                            EvalOrderBySortSpec::DescNullsLast
                        }
                        _ => return self.err_nyi("sort specification"),
                    };
                    cmp.push(EvalOrderBySortCondition { expr, spec });
                }
                Box::new(EvalOrderBy { cmp })
            }
            BindingsOp::LimitOffset(logical::LimitOffset { limit, offset }) => {
                Box::new(eval::evaluable::EvalLimitOffset {
                    limit: limit.as_ref().map(|e| self.plan_value::<{ STRICT }>(e)),
                    offset: offset.as_ref().map(|e| self.plan_value::<{ STRICT }>(e)),
                })
            }
            BindingsOp::BagOp(logical::BagOp {
                bag_op: setop,
                setq,
            }) => {
                let setq = match setq.try_into() {
                    Ok(setq) => setq,
                    Err(err) => return self.err(("set quantifier", err).into()),
                };
                match setop {
                    BagOperator::Union => self.err_nyi("BagOperator::Union"),
                    BagOperator::Intersect => self.err_nyi("BagOperator::Intersect"),
                    BagOperator::Except => self.err_nyi("BagOperator::Except"),
                    BagOperator::OuterUnion => {
                        Box::new(EvalOuterUnion::new(setq).with_strict(STRICT))
                    }
                    BagOperator::OuterIntersect => {
                        Box::new(EvalOuterIntersect::new(setq).with_strict(STRICT))
                    }
                    BagOperator::OuterExcept => {
                        Box::new(EvalOuterExcept::new(setq).with_strict(STRICT))
                    }
                    _ => self.err_nyi("bag operator"),
                }
            }
            _ => self.err_nyi("bindings operator"),
        }
    }

    #[inline]
    fn err_nyi(&mut self, feature: &str) -> Box<ErrorNode> {
        self.err(not_yet_implemented(feature))
    }

    #[inline]
    fn err(&mut self, err: PlanningError) -> Box<ErrorNode> {
        self.errors.push(err);
        Box::new(ErrorNode::new())
    }

    fn unwrap_bind(
        &mut self,
        name: &str,
        op: Result<Box<dyn EvalExpr>, BindError>,
    ) -> Box<dyn EvalExpr> {
        match op {
            Ok(op) => op,
            Err(err) => self.err((name, err).into()),
        }
    }

    /// A graph match, unbound, and the expression of its graph. `Err` holds the error node of
    /// a match that did not plan, whose error is recorded.
    #[allow(clippy::type_complexity)]
    fn plan_graph_match<const STRICT: bool>(
        &mut self,
        graph_match: &GraphMatchExpr,
    ) -> Result<(EvalGraphMatch, Vec<Box<dyn EvalExpr>>), Box<dyn EvalExpr>> {
        let reach = std::mem::take(&mut self.reach_next);
        let group = self.group_next.take();
        let GraphMatchExpr {
            value,
            pattern,
            output,
            variables,
            paths,
            ..
        } = graph_match;
        let patterns = path_patterns(pattern);
        if let Err(e) = check_paths(variables, paths, patterns).map_err(planning_error) {
            return Err(self.err(e));
        }
        let paths: Vec<(usize, usize)> = paths.iter().map(|p| (p.variable, p.pattern)).collect();
        let args = self.plan_values::<{ STRICT }, _>(std::iter::once(value.as_ref()));
        self.graph_scopes
            .push((variables.len() - paths.len(), variables.len()));
        self.graph_filters.push(vec![]);
        self.graph_seeds.push(vec![]);
        self.graph_node_wheres.push(vec![]);
        self.graph_kernels.push(vec![]);
        let planned = self
            .plan_graph_plan::<{ STRICT }>(pattern)
            .map(|planned| ends_only(planned, graph_match, reach));
        let filters = self
            .graph_filters
            .pop()
            .expect("graph filter table pushed for this match");
        let seeds = self
            .graph_seeds
            .pop()
            .expect("graph seed table pushed for this match");
        let node_wheres = self
            .graph_node_wheres
            .pop()
            .expect("graph node WHERE table pushed for this match");
        let kernels = self
            .graph_kernels
            .pop()
            .expect("graph kernel table pushed for this match");
        let planned = match (output, planned) {
            (_, Err(e)) => Err(self.err(e) as Box<dyn EvalExpr>),
            (GraphMatchOutput::Payloads, Ok(pattern)) => Ok(EvalGraphMatch::new(pattern, filters)),
            (GraphMatchOutput::Columns(columns), Ok(pattern)) => {
                let columns = columns
                    .iter()
                    .map(|c| (c.name.clone(), self.plan_value::<{ STRICT }>(&c.expr)))
                    .collect();
                Ok(EvalGraphMatch::with_columns(
                    pattern,
                    filters,
                    variables.clone(),
                    paths,
                    columns,
                ))
            }
            _ => Err(self.err_nyi("graph match output") as Box<dyn EvalExpr>),
        };
        self.graph_scopes.pop();
        planned.map(|m| {
            let reads = match &group {
                Some(group) => group.reads.clone(),
                None => StoreReads::of(graph_match),
            };
            (
                m.with_group(group)
                    .with_reads(reads)
                    .with_seeds(seeds)
                    .with_node_wheres(node_wheres)
                    .with_kernels(kernels),
                args,
            )
        })
    }

    /// `JSON_VALUE`, `JSON_QUERY` or `JSON_EXISTS`. The node is checked again first, as lowering checks it,
    /// since the plan may not come from `partiql-logical-planner`: a deserialized plan is untrusted.
    fn plan_json_op<const STRICT: bool>(&mut self, json: &logical::JsonExpr) -> Box<dyn EvalExpr> {
        let (kind, site, api) = match json_op(json) {
            Ok(op) => op,
            Err(e) => return self.err(e),
        };
        let input = self.plan_value::<{ STRICT }>(&api.input);
        let passing = self.plan_values::<{ STRICT }, _>(api.passing.iter().map(|p| &p.value));
        Box::new(EvalJsonOp::new(kind, site, input, passing, STRICT))
    }

    fn plan_values<'v, const STRICT: bool, I>(&mut self, vals: I) -> Vec<Box<dyn EvalExpr>>
    where
        I: Iterator<Item = &'v ValueExpr>,
    {
        vals.map(|arg| self.plan_value::<{ STRICT }>(arg))
            .collect_vec()
    }

    /// The evaluator of `ve`.
    ///
    /// This recurses once per level of the query, so each arm is only a call: what an arm needs
    /// is then on the stack only while that arm runs.
    fn plan_value<const STRICT: bool>(&mut self, ve: &ValueExpr) -> Box<dyn EvalExpr> {
        match ve {
            ValueExpr::UnExpr(op, operand) => self.plan_unary::<{ STRICT }>(op, operand),
            ValueExpr::BinaryExpr(..) => self.plan_binary::<{ STRICT }>(ve),
            ValueExpr::Lit(lit) => self.plan_literal::<{ STRICT }>(lit),
            ValueExpr::Path(expr, components) => self.plan_path::<{ STRICT }>(expr, components),
            ValueExpr::VarRef(name, scope) => self.plan_var_ref::<{ STRICT }>(name, scope),
            // TODO: Convert DBReg to VarRef for legacy evaluator.
            // DBRef should be resolved at compile time by PlanCompiler, not during evaluation
            ValueExpr::DBRef(_) => self.err(PlanningError::IllegalState(
                "DBRef expressions must be resolved by PlanCompiler before evaluation planning"
                    .to_string(),
            )),
            ValueExpr::TupleExpr(expr) => {
                let attrs = self.plan_values::<{ STRICT }, _>(expr.attrs.iter());
                let vals = self.plan_values::<{ STRICT }, _>(expr.values.iter());
                Box::new(EvalTupleExpr { attrs, vals })
            }
            ValueExpr::ListExpr(expr) => {
                let elements = self.plan_values::<{ STRICT }, _>(expr.elements.iter());
                Box::new(EvalListExpr { elements })
            }
            ValueExpr::BagExpr(expr) => {
                let elements = self.plan_values::<{ STRICT }, _>(expr.elements.iter());
                Box::new(EvalBagExpr { elements })
            }
            ValueExpr::BetweenExpr(between) => self.plan_between::<{ STRICT }>(between),
            ValueExpr::Json(json) => self.plan_json::<{ STRICT }>(json),
            ValueExpr::OverlapsExpr(o) => {
                let lhs = self.plan_value::<{ STRICT }>(&o.lhs);
                let rhs = self.plan_value::<{ STRICT }>(&o.rhs);
                Box::new(EvalOverlapsExpr {
                    lhs,
                    rhs,
                    strict: STRICT,
                })
            }
            ValueExpr::PatternMatchExpr(pm) => self.plan_pattern::<{ STRICT }>(pm),
            ValueExpr::GraphMatch(graph_match) => {
                self.plan_graph_match_expr::<{ STRICT }>(graph_match)
            }
            ValueExpr::GraphElementCall(call) => self.plan_graph_call(call),
            ValueExpr::GraphGroup(group) => self.plan_graph_group::<{ STRICT }>(group),
            ValueExpr::SubQueryExpr(expr) => {
                self.outer_names.push(vec![]);
                let plan = self.plan_eval::<{ STRICT }>(&expr.plan);
                let names = self.outer_names.pop().unwrap_or_default();
                // The enclosing query's own subquery has to bind them too
                for name in &names {
                    self.reads_outer_name(name);
                }
                Box::new(EvalSubQueryExpr::new(plan, names))
            }
            ValueExpr::SimpleCase(case) => self.plan_simple_case::<{ STRICT }>(case),
            ValueExpr::SearchedCase(case) => self.plan_searched_case::<{ STRICT }>(case),
            ValueExpr::IsTypeExpr(i) => {
                let expr = self.plan_value::<{ STRICT }>(&i.expr);
                Box::new(EvalIsTypeExpr::new(expr, i.is_type.clone(), i.not))
            }
            ValueExpr::CastExpr(cast) => self.plan_cast::<{ STRICT }>(cast),
            ValueExpr::NullIfExpr(nullif) => self.plan_null_if::<{ STRICT }>(nullif),
            ValueExpr::CoalesceExpr(coalesce) => self.plan_coalesce::<{ STRICT }>(coalesce),
            ValueExpr::DynamicLookup(candidates) => self.plan_lookup::<{ STRICT }>(candidates),
            ValueExpr::Call(call) => {
                let args = self.plan_call_args::<{ STRICT }>(call);
                self.plan_call::<{ STRICT }>(&call.name, args)
            }
            _ => self.unwrap_bind(
                "expression",
                Err(BindError::NotYetImplemented("expression variant".into())),
            ),
        }
    }

    fn plan_unary<const STRICT: bool>(
        &mut self,
        op: &UnaryOp,
        operand: &ValueExpr,
    ) -> Box<dyn EvalExpr> {
        let args = vec![self.plan_value::<{ STRICT }>(operand)];
        let bind = EvalOpUnary::try_from(op).and_then(|op| op.bind::<{ STRICT }>(args));
        self.unwrap_bind("unary operator", bind)
    }

    /// The evaluator of a binary operator, or of a chain such as `a + b + c`, which nests to the
    /// left: a long chain takes no more stack than a short one.
    fn plan_binary<const STRICT: bool>(&mut self, expr: &ValueExpr) -> Box<dyn EvalExpr> {
        let (first, chain) = expr.operator_chain();
        let mut lhs = self.plan_value::<{ STRICT }>(first);
        let mut links = Vec::with_capacity(chain.len());
        for (op, rhs) in chain.into_iter().rev() {
            let args = vec![lhs, self.plan_value::<{ STRICT }>(rhs)];
            let bind = EvalOpBinary::try_new(op, rhs).and_then(|op| op.bind::<{ STRICT }>(args));
            links.push(self.unwrap_bind("binary operator", bind));
            lhs = Box::new(ChainOperand);
        }
        let first = links.remove(0);
        if links.is_empty() {
            first
        } else {
            Box::new(EvalChain { first, links })
        }
    }

    fn plan_literal<const STRICT: bool>(&mut self, lit: &Lit) -> Box<dyn EvalExpr> {
        match plan_lit(lit) {
            Ok(lit) => {
                let bind = EvalLitExpr::new(lit).bind::<{ STRICT }>(vec![]);
                self.unwrap_bind("literal", bind)
            }
            Err(e) => self.err(e),
        }
    }

    fn plan_path<const STRICT: bool>(
        &mut self,
        base: &ValueExpr,
        components: &[PathComponent],
    ) -> Box<dyn EvalExpr> {
        let expr = match base {
            // The step is the STRICT error if the name has no value
            ValueExpr::DynamicLookup(_) => self.plan_value::<false>(base),
            _ => self.plan_value::<{ STRICT }>(base),
        };
        let mut planned_components = Vec::with_capacity(components.len());
        for c in components {
            planned_components.push(match c {
                PathComponent::Key(k) => eval::expr::EvalPathComponent::Key(k.clone()),
                PathComponent::Index(i) => eval::expr::EvalPathComponent::Index(*i),
                PathComponent::KeyExpr(k) => {
                    eval::expr::EvalPathComponent::KeyExpr(self.plan_value::<{ STRICT }>(k))
                }
                PathComponent::IndexExpr(i) => {
                    eval::expr::EvalPathComponent::IndexExpr(self.plan_value::<{ STRICT }>(i))
                }
                _ => return self.err_nyi("path component"),
            });
        }
        let path = EvalPath {
            expr,
            components: planned_components,
        };
        self.unwrap_bind("path", path.bind::<{ STRICT }>(vec![]))
    }

    fn reads_outer_name(&mut self, name: &BindingsName<'static>) {
        if let Some(names) = self.outer_names.last_mut() {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
    }

    fn plan_var_ref<const STRICT: bool>(
        &mut self,
        name: &BindingsName<'static>,
        scope: &VarRefType,
    ) -> Box<dyn EvalExpr> {
        let var = match scope {
            VarRefType::Global => {
                self.reads_outer_name(name);
                EvalVarRef::Global(name.clone())
            }
            VarRefType::Local | VarRefType::GraphElement => EvalVarRef::Local(name.clone()),
            _ => return self.err_nyi("variable reference type"),
        };
        self.unwrap_bind("var ref", var.bind::<{ STRICT }>(vec![]))
    }

    fn plan_between<const STRICT: bool>(
        &mut self,
        between: &logical::BetweenExpr,
    ) -> Box<dyn EvalExpr> {
        let logical::BetweenExpr { value, from, to } = between;
        let args =
            self.plan_values::<{ STRICT }, _>([value, from, to].into_iter().map(Box::as_ref));
        self.unwrap_bind("between", EvalBetweenExpr {}.bind::<{ STRICT }>(args))
    }

    fn plan_json<const STRICT: bool>(&mut self, json: &logical::JsonExpr) -> Box<dyn EvalExpr> {
        match json {
            logical::JsonExpr::Parse(parse) => {
                let input = self.plan_value::<{ STRICT }>(&parse.input);
                Box::new(EvalJsonParse::new(input, parse.unique_keys, STRICT))
            }
            json => self.plan_json_op::<{ STRICT }>(json),
        }
    }

    fn plan_pattern<const STRICT: bool>(&mut self, pm: &PatternMatchExpr) -> Box<dyn EvalExpr> {
        let PatternMatchExpr { value, pattern } = pm;
        let bind = match pattern {
            Pattern::Like(logical::LikeMatch { pattern, escape }) => {
                match EvalLikeMatch::create(pattern, escape) {
                    Ok(like) => like.bind::<{ STRICT }>(vec![self.plan_value::<{ STRICT }>(value)]),
                    Err(err) => Ok(self.err(err) as Box<dyn EvalExpr>),
                }
            }
            Pattern::LikeNonStringNonLiteral(logical::LikeNonStringNonLiteralMatch {
                pattern,
                escape,
            }) => {
                let args = self.plan_values::<{ STRICT }, _>(
                    [value, pattern, escape].into_iter().map(Box::as_ref),
                );
                EvalLikeNonStringNonLiteralMatch {}.bind::<{ STRICT }>(args)
            }
            _ => Err(BindError::NotYetImplemented("pattern variant".into())),
        };
        self.unwrap_bind("pattern expr", bind)
    }

    fn plan_graph_match_expr<const STRICT: bool>(
        &mut self,
        graph_match: &GraphMatchExpr,
    ) -> Box<dyn EvalExpr> {
        match self.plan_graph_match::<{ STRICT }>(graph_match) {
            Ok((graph_match, args)) => {
                self.unwrap_bind("graphmatch expr", graph_match.bind::<{ STRICT }>(args))
            }
            Err(error) => error,
        }
    }

    fn plan_graph_call(&mut self, call: &logical::GraphElementCallExpr) -> Box<dyn EvalExpr> {
        if let Err(e) =
            check_element_args(call, self.graph_scopes.last().copied()).map_err(planning_error)
        {
            return self.err(e);
        }
        if call.func == logical::GraphElementFn::PathLength {
            let Some(arg) = call.args.first() else {
                return self.err(PlanningError::IllegalState(
                    "invalid graph plan: PATH_LENGTH has no argument".into(),
                ));
            };
            return Box::new(EvalPathLength::new(
                arg.name.clone(),
                GraphVarIndex(arg.index),
            ));
        }
        let args = call
            .args
            .iter()
            .map(|a| (a.name.clone(), GraphVarIndex(a.index)))
            .collect();
        let mut property = None;
        let func = match &call.func {
            logical::GraphElementFn::ElementId => ElementFn::ElementId,
            logical::GraphElementFn::Same => ElementFn::Same,
            logical::GraphElementFn::AllDifferent => ElementFn::AllDifferent,
            logical::GraphElementFn::PropertyExists(name) => {
                property = Some(name.clone());
                ElementFn::PropertyExists
            }
            logical::GraphElementFn::IsLabeled(label) => {
                match label_filter(label).map_err(planning_error) {
                    Ok(label) => ElementFn::IsLabeled(label),
                    Err(e) => return self.err(e),
                }
            }
            logical::GraphElementFn::IsDirected => ElementFn::IsDirected,
            logical::GraphElementFn::IsSourceOf => ElementFn::IsSourceOf,
            logical::GraphElementFn::IsDestinationOf => ElementFn::IsDestinationOf,
            _ => return self.err_nyi("graph element function"),
        };
        Box::new(EvalGraphElementCall::new(func, property, args))
    }

    fn plan_graph_group<const STRICT: bool>(
        &mut self,
        group: &logical::GraphGroupExpr,
    ) -> Box<dyn EvalExpr> {
        if let Some(&(elements, _)) = self.graph_scopes.last() {
            if group.variable.index >= elements {
                return self.err(PlanningError::IllegalState(format!(
                    "invalid graph plan: the aggregate over `{}` names a variable that is not an element variable",
                    group.variable.name
                )));
            }
        }
        let element = self.plan_value::<{ STRICT }>(&group.element);
        Box::new(EvalGraphGroup::new(
            group.variable.name.clone(),
            GraphVarIndex(group.variable.index),
            element,
        ))
    }

    /// Here, rewrite `SimpleCaseExpr`s as `SearchedCaseExpr`s
    fn plan_simple_case<const STRICT: bool>(
        &mut self,
        case: &logical::SimpleCase,
    ) -> Box<dyn EvalExpr> {
        let cases = case
            .cases
            .iter()
            .map(|(when, then)| {
                (
                    self.plan_value::<{ STRICT }>(&ValueExpr::BinaryExpr(
                        BinaryOp::Eq,
                        case.expr.clone(),
                        when.clone(),
                    )),
                    self.plan_value::<{ STRICT }>(then),
                )
            })
            .collect();
        let default = self.plan_case_default::<{ STRICT }>(case.default.as_deref());
        Box::new(EvalSearchedCaseExpr { cases, default })
    }

    fn plan_searched_case<const STRICT: bool>(&mut self, case: &SearchedCase) -> Box<dyn EvalExpr> {
        let cases = case
            .cases
            .iter()
            .map(|(when, then)| {
                (
                    self.plan_value::<{ STRICT }>(when),
                    self.plan_value::<{ STRICT }>(then),
                )
            })
            .collect();
        let default = self.plan_case_default::<{ STRICT }>(case.default.as_deref());
        Box::new(EvalSearchedCaseExpr { cases, default })
    }

    /// If no `ELSE` clause is specified, use implicit `ELSE NULL` (see section 6.9, pg 142 of SQL-92 spec)
    fn plan_case_default<const STRICT: bool>(
        &mut self,
        default: Option<&ValueExpr>,
    ) -> Box<dyn EvalExpr> {
        match default {
            None => self.plan_literal::<{ STRICT }>(&Lit::Null),
            Some(def) => self.plan_value::<{ STRICT }>(def),
        }
    }

    fn plan_cast<const STRICT: bool>(&mut self, cast: &logical::CastExpr) -> Box<dyn EvalExpr> {
        if !is_cast_target(&cast.as_type) {
            return self.err(PlanningError::IllegalState(format!(
                "there is no cast to {}",
                match cast.as_type {
                    Type::NullType => "NULL",
                    _ => "MISSING",
                }
            )));
        }
        let expr = self.plan_value::<{ STRICT }>(&cast.expr);
        Box::new(EvalCastExpr {
            expr,
            as_type: cast.as_type.clone(),
            strict: STRICT,
        })
    }

    /// NULLIF can be rewritten using CASE WHEN expressions as per section 6.9 pg 142 of SQL-92 spec:
    ///     1) NULLIF (V1, V2) is equivalent to the following `<case specification>`:
    ///         CASE WHEN V1=V2 THEN NULL ELSE V1 END
    fn plan_null_if<const STRICT: bool>(&mut self, n: &logical::NullIfExpr) -> Box<dyn EvalExpr> {
        let rewritten_as_case = ValueExpr::SearchedCase(SearchedCase {
            cases: vec![(
                Box::new(ValueExpr::BinaryExpr(
                    BinaryOp::Eq,
                    n.lhs.clone(),
                    n.rhs.clone(),
                )),
                Box::new(ValueExpr::Lit(Box::new(Lit::Null))),
            )],
            default: Some(n.lhs.clone()),
        });
        self.plan_value::<{ STRICT }>(&rewritten_as_case)
    }

    fn plan_coalesce<const STRICT: bool>(
        &mut self,
        c: &logical::CoalesceExpr,
    ) -> Box<dyn EvalExpr> {
        // COALESCE can be rewritten using CASE WHEN expressions as per section 6.9 pg 142 of SQL-92 spec:
        //     2) COALESCE (V1, V2) is equivalent to the following <case specification>:
        //         CASE WHEN V1 IS NOT NULL THEN V1 ELSE V2 END
        //
        //     3) COALESCE (V1, V2, . . . ,n ), for n >= 3, is equivalent to the following <case specification>:
        //         CASE WHEN V1 IS NOT NULL THEN V1 ELSE COALESCE (V2, . . . ,n )
        //         END
        fn as_case(v: &ValueExpr, elems: &[ValueExpr]) -> ValueExpr {
            let sc = SearchedCase {
                cases: vec![(
                    Box::new(ValueExpr::IsTypeExpr(IsTypeExpr {
                        not: true,
                        expr: Box::new(v.clone()),
                        is_type: Type::NullType,
                    })),
                    Box::new(v.clone()),
                )],
                default: elems.first().map(|v2| Box::new(as_case(v2, &elems[1..]))),
            };
            ValueExpr::SearchedCase(sc)
        }
        match c.elements.split_first() {
            Some((first, rest)) => self.plan_value::<{ STRICT }>(&as_case(first, rest)),
            None => self.err(PlanningError::IllegalState(
                "Wrong number of arguments to coalesce".to_string(),
            )),
        }
    }

    fn plan_lookup<const STRICT: bool>(&mut self, candidates: &[ValueExpr]) -> Box<dyn EvalExpr> {
        // Each candidate is a probe: one that finds no value is skipped for the next,
        // so its path steps must not raise STRICT errors. The candidates are variable
        // references, paths of one key on them, and the table that a subquery's FROM reads
        // first, which the planner builds. A name that none of them has is a STRICT error.
        let required = STRICT.then(|| required_name(candidates)).flatten();
        let lookups = candidates
            .iter()
            .map(|candidate| LookupCandidate {
                value: match candidate {
                    ValueExpr::DBRef(db_ref) => self.plan_table_candidate(db_ref),
                    candidate => self.plan_value::<false>(candidate),
                },
                base: match candidate {
                    ValueExpr::Path(base, _) => Some(self.plan_value::<false>(base)),
                    _ => None,
                },
            })
            .collect();
        Box::new(EvalDynamicLookup { lookups, required })
    }

    /// The table that a `FROM` in a subquery reads before a variable of an enclosing query. This
    /// evaluator's tables are the bindings of its session, so the reference's catalog is not used.
    fn plan_table_candidate(&mut self, table: &logical::DBRef) -> Box<dyn EvalExpr> {
        match table.path.as_slice() {
            [name] => {
                let var = EvalVarRef::Session(name.clone());
                self.unwrap_bind("table", var.bind::<false>(vec![]))
            }
            _ => self.err_nyi("a table whose path is not one name"),
        }
    }

    fn plan_call_args<const STRICT: bool>(
        &mut self,
        call: &logical::CallExpr,
    ) -> Vec<Box<dyn EvalExpr>> {
        if call.name != CallName::Exists {
            return self.plan_values::<{ STRICT }, _>(call.arguments.iter());
        }
        // The subquery of an `EXISTS` is read only for whether it has a row.
        call.arguments
            .iter()
            .map(|arg| {
                self.exists_subquery = matches!(arg, ValueExpr::SubQueryExpr(_));
                let arg = self.plan_value::<{ STRICT }>(arg);
                self.exists_subquery = false;
                arg
            })
            .collect()
    }

    /// The evaluator of a call of `name` on `args`, which are already planned.
    fn plan_call<const STRICT: bool>(
        &mut self,
        name: &CallName,
        args: Vec<Box<dyn EvalExpr>>,
    ) -> Box<dyn EvalExpr> {
        let (name, bind) = match name {
            CallName::Lower => ("lower", EvalStringFn::Lower.bind::<{ STRICT }>(args)),
            CallName::Upper => ("upper", EvalStringFn::Upper.bind::<{ STRICT }>(args)),
            CallName::CharLength => (
                "char_length",
                EvalStringFn::CharLength.bind::<{ STRICT }>(args),
            ),
            CallName::OctetLength => (
                "octet_length",
                EvalStringFn::OctetLength.bind::<{ STRICT }>(args),
            ),
            CallName::BitLength => (
                "bit_length",
                EvalStringFn::BitLength.bind::<{ STRICT }>(args),
            ),
            CallName::LTrim => ("ltrim", EvalTrimFn::Start.bind::<{ STRICT }>(args)),
            CallName::BTrim => ("btrim", EvalTrimFn::Both.bind::<{ STRICT }>(args)),
            CallName::RTrim => ("rtrim", EvalTrimFn::End.bind::<{ STRICT }>(args)),
            CallName::Substring => ("substring", EvalFnSubstring {}.bind::<{ STRICT }>(args)),
            CallName::Position => ("position", EvalFnPosition {}.bind::<{ STRICT }>(args)),
            CallName::Overlay => ("overlay", EvalFnOverlay {}.bind::<{ STRICT }>(args)),
            CallName::Exists => ("exists", EvalFnExists {}.bind::<{ STRICT }>(args)),
            CallName::Abs => ("abs", EvalFnAbs {}.bind::<{ STRICT }>(args)),
            CallName::Mod => ("mod", EvalOpBinary::Mod.bind::<{ STRICT }>(args)),
            CallName::Cardinality => ("cardinality", EvalFnCardinality {}.bind::<{ STRICT }>(args)),
            CallName::CollToScalar => (
                "coll_to_scalar",
                EvalFnCollToScalar {}.bind::<{ STRICT }>(args),
            ),
            CallName::InRows => ("in rows", EvalFnInRows {}.bind::<{ STRICT }>(args)),
            CallName::ExtractYear => ("extract year", EvalExtractFn::Year.bind::<{ STRICT }>(args)),
            CallName::ExtractMonth => (
                "extract month",
                EvalExtractFn::Month.bind::<{ STRICT }>(args),
            ),
            CallName::ExtractDay => ("extract day", EvalExtractFn::Day.bind::<{ STRICT }>(args)),
            CallName::ExtractHour => ("extract hour", EvalExtractFn::Hour.bind::<{ STRICT }>(args)),
            CallName::ExtractMinute => (
                "extract minute",
                EvalExtractFn::Minute.bind::<{ STRICT }>(args),
            ),
            CallName::ExtractSecond => (
                "extract second",
                EvalExtractFn::Second.bind::<{ STRICT }>(args),
            ),
            CallName::ExtractTimezoneHour => (
                "extract timezone_hour",
                EvalExtractFn::TzHour.bind::<{ STRICT }>(args),
            ),
            CallName::ExtractTimezoneMinute => (
                "extract timezone_minute",
                EvalExtractFn::TzMinute.bind::<{ STRICT }>(args),
            ),

            CallName::CollAvg(setq) => (
                "coll_avg",
                setq.try_into()
                    .and_then(|setq| EvalCollFn::Avg(setq).bind::<{ STRICT }>(args)),
            ),
            CallName::CollCount(setq) => (
                "coll_count",
                setq.try_into()
                    .and_then(|setq| EvalCollFn::Count(setq).bind::<{ STRICT }>(args)),
            ),
            CallName::CollMax(setq) => (
                "coll_max",
                setq.try_into()
                    .and_then(|setq| EvalCollFn::Max(setq).bind::<{ STRICT }>(args)),
            ),
            CallName::CollMin(setq) => (
                "coll_min",
                setq.try_into()
                    .and_then(|setq| EvalCollFn::Min(setq).bind::<{ STRICT }>(args)),
            ),
            CallName::CollSum(setq) => (
                "coll_sum",
                setq.try_into()
                    .and_then(|setq| EvalCollFn::Sum(setq).bind::<{ STRICT }>(args)),
            ),
            CallName::CollAny(setq) => (
                "coll_any",
                setq.try_into()
                    .and_then(|setq| EvalCollFn::Any(setq).bind::<{ STRICT }>(args)),
            ),
            CallName::CollEvery(setq) => (
                "coll_every",
                setq.try_into()
                    .and_then(|setq| EvalCollFn::Every(setq).bind::<{ STRICT }>(args)),
            ),
            CallName::ByName(name) => {
                let plan = match self.catalog.get_function(name) {
                    None => {
                        self.errors.push(PlanningError::IllegalState(format!(
                            "Function call spec {name} does not exist in catalog",
                        )));

                        Ok(Box::new(ErrorNode::new()) as Box<dyn EvalExpr>)
                    }
                    Some(function) => match function.entry() {
                        FunctionEntryFunction::Scalar(_) => {
                            todo!("Scalar functions in catalog by name")
                        }
                        FunctionEntryFunction::Table(tbl_fn) => Ok(Box::new(EvalFnBaseTableExpr {
                            args,
                            expr: tbl_fn.plan_eval(),
                        })
                            as Box<dyn EvalExpr>),
                        FunctionEntryFunction::Aggregate() => {
                            todo!("Aggregate functions in catalog by name")
                        }
                        _ => Err(BindError::NotYetImplemented(
                            "catalog function variant".into(),
                        )),
                    },
                };
                (name.as_str(), plan)
            }
            CallName::ById(name, oid, overload_idx) => {
                let func = self.catalog.get_function_by_id(*oid);
                let plan = match func {
                    Some(func) => match func.entry() {
                        FunctionEntryFunction::Table(_) => {
                            todo!("table functions in catalog by id")
                        }
                        FunctionEntryFunction::Scalar(scfn) => match scfn.get(*overload_idx) {
                            None => {
                                self.errors.push(PlanningError::IllegalState(format!(
                                        "Function call spec {name} overload #{overload_idx} does not exist in catalog",
                                    )));

                                Ok(Box::new(ErrorNode::new()) as Box<dyn EvalExpr>)
                            }
                            Some(overload) => overload.clone().bind::<{ STRICT }>(args),
                        },
                        FunctionEntryFunction::Aggregate() => {
                            todo!("Aggregate functions in catalog by id")
                        }
                        _ => Err(BindError::NotYetImplemented(
                            "catalog function variant".into(),
                        )),
                    },
                    None => {
                        self.errors.push(PlanningError::IllegalState(format!(
                            "Function call spec {name} does not exist in catalog",
                        )));

                        Ok(Box::new(ErrorNode::new()) as Box<dyn EvalExpr>)
                    }
                };
                (name.as_str(), plan)
            }
            _ => (
                "function",
                Err(BindError::NotYetImplemented("function variant".into())),
            ),
        };
        self.unwrap_bind(name, bind)
    }

    fn plan_graph_plan<const STRICT: bool>(
        &mut self,
        pattern: &logical::graph::PathPatternMatch,
    ) -> Result<eval::graph::plan::PathPatternMatch<StringGraphTypes>, PlanningError> {
        let mut wheres = EvalWheres::<'_, '_, STRICT> { planner: self };
        lower_pattern(pattern, &mut wheres).map_err(planning_error)
    }

    /// Plans the expressions of one WHERE of the innermost graph match into its table, and
    /// returns their ids. A node WHERE can also seed a head, be kept per node, or run as a
    /// kernel.
    fn plan_graph_where<const STRICT: bool>(
        &mut self,
        exprs: &[ValueExpr],
        site: WhereSite<'_>,
    ) -> Result<Box<[FilterId]>, PlanningError> {
        let errors = self.errors.len();
        // A WHERE may hold a graph match of its own, which plans its filters into its own
        // table, so this match's table is found after its expressions are planned.
        let planned = self.plan_values::<{ STRICT }, _>(exprs.iter());
        let Some(table) = self.graph_filters.last_mut() else {
            return Err(PlanningError::IllegalState(
                "a graph WHERE outside a graph match".into(),
            ));
        };
        let mut ids = Vec::with_capacity(planned.len());
        for expr in planned {
            let id = u32::try_from(table.len()).map_err(|_| {
                PlanningError::IllegalState("a graph match with too many WHERE clauses".into())
            })?;
            table.push(expr);
            ids.push(FilterId(id));
        }
        // A WHERE that failed to plan gets no seed, so planning its read again reports nothing
        // twice.
        let planned = self.errors.len() == errors;
        if let WhereSite::Node(label) = site {
            let elements = self
                .graph_scopes
                .last()
                .map_or(0, |&(elements, _)| elements);
            if planned && exprs.len() == ids.len() {
                for (expr, id) in exprs.iter().zip(ids.iter()) {
                    let mut reads = vec![];
                    if node_only_reads(expr, elements, &mut reads) {
                        if let Some(kernel) = plan_kernel(expr) {
                            if let Some(table) = self.graph_kernels.last_mut() {
                                table.push(KernelHint {
                                    filter: *id,
                                    kernel,
                                    label: label.clone(),
                                });
                            }
                        }
                        if let Some(table) = self.graph_node_wheres.last_mut() {
                            table.push((*id, reads));
                        }
                    }
                }
            }
            if let ([expr], [id], true) = (exprs, ids.as_slice(), planned) {
                if let Some((var, read, read_expr, key)) = seed_conjunct(expr, elements) {
                    let expr = self.plan_value::<{ STRICT }>(read_expr);
                    if let Some(seeds) = self.graph_seeds.last_mut() {
                        seeds.push(SeedHint {
                            filter: *id,
                            var,
                            read,
                            expr,
                            key,
                        });
                    }
                }
            }
        }
        Ok(ids.into_boxed_slice())
    }
}

/// The WHERE clauses of a graph pattern, as [`EvaluatorPlanner`] plans them.
struct EvalWheres<'p, 'c, const STRICT: bool> {
    planner: &'p mut EvaluatorPlanner<'c>,
}

impl<const STRICT: bool> WhereLowering for EvalWheres<'_, '_, STRICT> {
    fn lower_where(
        &mut self,
        exprs: &[ValueExpr],
        site: WhereSite<'_>,
    ) -> Result<Box<[FilterId]>, LowerError> {
        self.planner
            .plan_graph_where::<STRICT>(exprs, site)
            .map_err(|e| match e {
                PlanningError::NotYetImplemented(what) => LowerError::NotYetImplemented(what),
                PlanningError::IllegalState(what) | PlanningError::InvalidPlan(what) => {
                    LowerError::IllegalState(what)
                }
            })
    }
}

/// The name that the `candidates` of a lookup are for, if it is an error that none of them has it. A
/// variable can be MISSING, which is no error. It is a candidate only in a `FROM`: as a local, or, for
/// one of an enclosing query, as a global after the table. A name of several GROUP BY keys has only
/// attributes as candidates.
fn required_name(candidates: &[ValueExpr]) -> Option<BindingsName<'static>> {
    let (mut table, mut global, mut attribute) = (None, None, None);
    for candidate in candidates {
        match candidate {
            ValueExpr::VarRef(_, VarRefType::Local) => return None,
            ValueExpr::VarRef(name, VarRefType::Global) => global = Some(name),
            ValueExpr::DBRef(db_ref) => table = db_ref.path.last(),
            ValueExpr::Path(_, steps) => {
                if let [PathComponent::Key(name)] = &steps[..] {
                    attribute = Some(name);
                }
            }
            _ => {}
        }
    }
    match (table, global) {
        (Some(_), Some(_)) => None,
        (table, global) => table.or(global).or(attribute).cloned(),
    }
}

/// The planning error of a graph pattern that did not lower.
fn planning_error(e: LowerError) -> PlanningError {
    match e {
        LowerError::NotYetImplemented(what) => PlanningError::NotYetImplemented(what),
        other => PlanningError::IllegalState(other.to_string()),
    }
}

fn not_yet_implemented(feature: &str) -> PlanningError {
    PlanningError::NotYetImplemented(format!("{feature} not yet implemented in evaluator"))
}

/// The kind of the JSON query operator `json`, its path and options checked, and its operands.
fn json_op(
    json: &logical::JsonExpr,
) -> Result<(JsonOpKind, JsonOpSite, &logical::JsonApiExpr), PlanningError> {
    use logical::JsonExpr;
    if let Err(e) = json.validate() {
        return Err(PlanningError::InvalidPlan(format!(
            "{}: {e}",
            e.code().name()
        )));
    }
    let api = match json {
        JsonExpr::Value(v) => &v.api,
        JsonExpr::Query(q) => &q.api,
        JsonExpr::Exists(e) => &e.api,
        JsonExpr::Parse(_) => return Err(not_yet_implemented("JSON(...) as a query operator")),
        _ => return Err(not_yet_implemented("this JSON operator")),
    };
    let names: Vec<&str> = api.passing.iter().map(|p| p.name.as_str()).collect();
    let specs = api
        .passing
        .iter()
        .map(|p| PassingSpec::new(p.format_json, p.typed_json, p.int_width))
        .collect();
    let site = match JsonOpSite::new(&api.path.path, &names, specs) {
        Ok(site) => site,
        Err(e) => return Err(PlanningError::InvalidPlan(e.to_string())),
    };
    let kind = match json {
        JsonExpr::Value(v) => {
            let default = |on: &logical::JsonValueOn| match on {
                logical::JsonValueOn::Default(lit) => match plan_lit(lit) {
                    // A CHAR(n) default is kept unpadded in the plan: pad it once here, with the bound
                    // `padded_default` checks.
                    Ok(Value::String(s)) => {
                        match partiql_json::cast::padded_default(*s, &v.returning) {
                            Ok(s) => Ok(Value::from(s)),
                            Err(e) => Err(PlanningError::InvalidPlan(e.to_string())),
                        }
                    }
                    other => other,
                },
                _ => Ok(Value::Null),
            };
            let (on_empty, on_error) = match (default(&v.on_empty), default(&v.on_error)) {
                (Ok(a), Ok(b)) => (a, b),
                (Err(e), _) | (_, Err(e)) => return Err(e),
            };
            JsonOpKind::Value {
                options: JsonValueOptions::new(
                    v.returning,
                    matches!(v.on_empty, logical::JsonValueOn::Default(_)),
                    matches!(v.on_error, logical::JsonValueOn::Default(_)),
                ),
                on_empty,
                on_error,
            }
        }
        JsonExpr::Query(q) => JsonOpKind::Query(JsonQueryOptions::new(
            q.returning,
            q.wrapper,
            q.quotes,
            q.on_empty,
            q.on_error,
        )),
        JsonExpr::Exists(e) => JsonOpKind::Exists(e.on_error),
        _ => return Err(not_yet_implemented("this JSON operator")),
    };
    Ok((kind, site, api))
}

fn plan_lit(lit: &Lit) -> Result<Value, PlanningError> {
    let lit_to_val = |lit| plan_lit(lit);
    Ok(match lit {
        Lit::Null => Value::Null,
        Lit::Missing => Value::Missing,
        Lit::Int8(n) => Value::from(*n),
        Lit::Int16(n) => Value::from(*n),
        Lit::Int32(n) => Value::from(*n),
        Lit::Int64(n) => Value::from(*n),
        Lit::Decimal(d) => Value::from(*d),
        Lit::Double(f) => Value::from(*f),
        Lit::Bool(b) => Value::from(*b),
        Lit::String(s) => Value::from(s.as_ref()),
        Lit::DateTime(dt) => Value::from(dt.clone()),
        Lit::Interval(i) => Value::from(*i),
        Lit::Variant(contents, _typ) => {
            let ion_typ = BoxedIonType::default().to_dyn_type_tag();
            let variant = Variant::new(contents.clone(), ion_typ)
                .map_err(|e| PlanningError::IllegalState(e.to_string()));
            Value::from(variant?)
        }
        Lit::Struct(strct) => strct
            .iter()
            .map(|(k, v)| lit_to_val(v).map(move |v| (k, v)))
            .collect::<Result<Tuple, _>>()?
            .into(),
        Lit::Bag(bag) => bag
            .iter()
            .map(lit_to_val)
            .collect::<Result<Bag, _>>()?
            .into(),
        Lit::List(list) => list
            .iter()
            .map(lit_to_val)
            .collect::<Result<List, _>>()?
            .into(),
        _ => return Err(PlanningError::NotYetImplemented("literal variant".into())),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_catalog::catalog::PartiqlCatalog;
    use partiql_logical::ExprQuery;
    use partiql_logical::{CallExpr, CallName};

    #[test]
    fn test_logical_to_eval_plan_bad_num_arguments() {
        // Tests that the logical to eval plan can report multiple errors.
        // The following is a logical plan with two functions with the wrong number of arguments.
        // Equivalent query: ABS(1, 2) + MOD(3)
        // We define the logical plan manually because the AST to logical lowering will detect and
        // report the error.
        let mut logical = LogicalPlan::new();
        fn lit_int(i: usize) -> ValueExpr {
            ValueExpr::Lit(Box::new(logical::Lit::Int64(i as i64)))
        }

        let expq = logical.add_operator(BindingsOp::ExprQuery(ExprQuery {
            expr: ValueExpr::BinaryExpr(
                BinaryOp::Add,
                Box::new(ValueExpr::Call(CallExpr {
                    name: CallName::Abs,
                    arguments: vec![lit_int(1), lit_int(2)],
                })),
                Box::new(ValueExpr::Call(CallExpr {
                    name: CallName::Mod,
                    arguments: vec![lit_int(3)],
                })),
            ),
        }));
        let sink = logical.add_operator(BindingsOp::Sink);
        logical.add_flow(expq, sink);

        let catalog = PartiqlCatalog::default().to_shared_catalog();
        let mut planner = EvaluatorPlanner::new(EvaluationMode::Permissive, &catalog);
        let plan = planner.compile(&logical);

        assert!(plan.is_err());
        let planning_errs = plan.expect_err("Expect errs").errors;
        assert_eq!(planning_errs.len(), 2);
    }

    #[test]
    fn a_nested_graph_pattern_is_rejected() {
        use logical::graph::{
            BindSpec, GraphPatternMatch, LabelFilter, MatchMode, NodeFilter, NodeMatch,
            PathPatternMatch, ValueFilter,
        };
        let node = PathPatternMatch::Node(NodeMatch {
            binder: BindSpec("x".to_string()),
            spec: NodeFilter {
                label: LabelFilter::Always,
                filter: ValueFilter::Always,
            },
        });
        let inner = PathPatternMatch::Graph(GraphPatternMatch::new(
            vec![node.clone()],
            ValueFilter::Always,
            MatchMode::RepeatableElements,
        ));
        let outer = PathPatternMatch::Graph(GraphPatternMatch::new(
            vec![node, inner],
            ValueFilter::Always,
            MatchMode::RepeatableElements,
        ));
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        let mut planner = EvaluatorPlanner::new(EvaluationMode::Permissive, &catalog);
        let err = planner
            .plan_graph_plan::<false>(&outer)
            .expect_err("a nested graph pattern");
        assert_eq!(
            err.to_string(),
            PlanningError::IllegalState("a graph pattern cannot hold another graph pattern".into())
                .to_string()
        );
    }

    #[test]
    fn a_node_where_is_kept_only_when_it_reads_element_variables_and_literals() {
        let var = |name: &str, kind| {
            ValueExpr::VarRef(BindingsName::CaseSensitive(name.to_string().into()), kind)
        };
        let w = |base: ValueExpr| {
            ValueExpr::Path(
                Box::new(base),
                vec![PathComponent::Key(BindingsName::CaseSensitive("w".into()))],
            )
        };
        let lt = |l: ValueExpr, r: ValueExpr| {
            ValueExpr::BinaryExpr(BinaryOp::Lt, Box::new(l), Box::new(r))
        };
        let fifty = ValueExpr::Lit(Box::new(Lit::Int64(50)));
        let m_w = w(var("m", VarRefType::GraphElement));
        let mut reads = vec![];
        assert!(node_only_reads(
            &lt(m_w.clone(), fifty.clone()),
            3,
            &mut reads
        ));
        assert_eq!(reads, [BindingsName::CaseSensitive("m".into())]);
        // A read of the enclosing row, or a computed path step, is not kept.
        let x_t = w(var("x", VarRefType::Local));
        assert!(!node_only_reads(&lt(m_w.clone(), x_t), 3, &mut vec![]));
        let computed = ValueExpr::Path(
            Box::new(var("m", VarRefType::GraphElement)),
            vec![PathComponent::KeyExpr(Box::new(var(
                "x",
                VarRefType::Local,
            )))],
        );
        assert!(!node_only_reads(
            &lt(computed, fifty.clone()),
            3,
            &mut vec![]
        ));
        // Every operator form the integration tests keep is kept: `BETWEEN`, `NOT`,
        // `IS NOT NULL`, `||` and element functions.
        let ten = ValueExpr::Lit(Box::new(Lit::Int64(10)));
        let between = ValueExpr::BetweenExpr(logical::BetweenExpr {
            value: Box::new(m_w.clone()),
            from: Box::new(ten.clone()),
            to: Box::new(fifty.clone()),
        });
        let not = ValueExpr::UnExpr(UnaryOp::Not, Box::new(lt(m_w.clone(), fifty.clone())));
        let is_not_null = ValueExpr::IsTypeExpr(logical::IsTypeExpr {
            not: true,
            expr: Box::new(m_w.clone()),
            is_type: logical::Type::NullType,
        });
        let element_id = ValueExpr::GraphElementCall(Box::new(logical::GraphElementCallExpr::new(
            logical::GraphElementFn::ElementId,
            vec![logical::GraphElementArg::new("m".to_string(), 1)],
        )));
        let concat = lt(
            ValueExpr::BinaryExpr(
                BinaryOp::Concat,
                Box::new(element_id),
                Box::new(ValueExpr::Lit(Box::new(Lit::String(String::new())))),
            ),
            ValueExpr::Lit(Box::new(Lit::String("n3".into()))),
        );
        for kept in [between, not, is_not_null, concat] {
            assert!(node_only_reads(&kept, 3, &mut vec![]), "{kept:?}");
        }
        // Nor is a function call, which may do work.
        let call = ValueExpr::Call(CallExpr {
            name: CallName::Abs,
            arguments: vec![m_w],
        });
        assert!(!node_only_reads(&lt(call, fifty), 3, &mut vec![]));
    }
}
