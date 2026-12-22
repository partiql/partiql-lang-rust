use crate::error::{ErrorNode, PlanErr, PlanningError};
use crate::eval;
use crate::eval::evaluable::{
    AggregateFunction, Any, Avg, Count, EvalGroupingStrategy, EvalJoinKind, EvalOrderBy,
    EvalOrderBySortCondition, EvalOrderBySortSpec, EvalOuterExcept, EvalOuterIntersect,
    EvalOuterUnion, EvalSubQueryExpr, Evaluable, Every, GraphCountSource, Max, Min, Sum,
};
use crate::eval::expr::{
    is_cast_target, BindError, BindEvalExpr, ElementFn, EvalBagExpr, EvalBetweenExpr, EvalCastExpr,
    EvalCollFn, EvalDynamicLookup, EvalExpr, EvalExtractFn, EvalFnAbs, EvalFnBaseTableExpr,
    EvalFnCardinality, EvalFnCollToScalar, EvalFnExists, EvalFnOverlay, EvalFnPosition,
    EvalFnSubstring, EvalGraphElementCall, EvalGraphGroup, EvalGraphMatch, EvalIsTypeExpr,
    EvalJsonOp, EvalJsonParse, EvalLikeMatch, EvalLikeNonStringNonLiteralMatch, EvalListExpr,
    EvalLitExpr, EvalOpBinary, EvalOpUnary, EvalOverlapsExpr, EvalPath, EvalPathLength,
    EvalSearchedCaseExpr, EvalStringFn, EvalTrimFn, EvalTupleExpr, EvalVarRef, JsonOpKind,
};
use crate::eval::graph::kernel::{CmpOp, Kernel, KernelHint, Scalar};
use crate::eval::graph::plan::{FilterId, ValueFilter};
use crate::eval::graph::seed::{SeedHint, SeedKey, SeedRead};
use crate::eval::graph::string_graph::StringGraphTypes;
use crate::eval::EvalPlan;
use eval::graph::plan as physical;
use itertools::Itertools;
use partiql_catalog::catalog::{FunctionEntryFunction, SharedCatalog};
use partiql_common::{MAX_GRAPH_GROUP_DEPTH, MAX_GRAPH_QUANTIFIER_BOUND};
use partiql_extension_ion::boxed_ion::BoxedIonType;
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

mod reach;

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
    /// Set while a scan that [`reach::reach_scans`] chose is planned; its graph match takes
    /// it, and runs its path pattern as [`physical::PathPatternMatch::Reach`].
    reach_next: bool,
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

impl TryFrom<&BinaryOp> for EvalOpBinary {
    type Error = BindError;

    fn try_from(op: &BinaryOp) -> Result<Self, Self::Error> {
        Ok(match op {
            BinaryOp::And => EvalOpBinary::And,
            BinaryOp::Or => EvalOpBinary::Or,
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
            reach_next: false,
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
        let reach = reach::reach_scans(lg, std::mem::take(&mut self.exists_subquery));

        let mut plan_graph: StableGraph<_, _> = Default::default();
        let mut seen = FxHashMap::default();

        // A scan of a `GRAPH_TABLE` whose only reader is a `COUNT(*)` with no keys runs as one
        // operator, which counts the matches instead of building a row for each.
        let mut fused = FxHashMap::default();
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
            }
        }

        for (s, d, branch_num) in flows {
            if fused.get(s) == Some(d) {
                continue;
            }
            let mut add_node = |op_id: &OpId| {
                let logical_op = lg.operator(*op_id).unwrap();
                *seen.entry(*op_id).or_insert_with(|| {
                    self.reach_next = reach.contains(op_id);
                    let node = self.get_eval_node::<{ STRICT }>(logical_op);
                    self.reach_next = false;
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
            .all(|c| column_cannot_fail(&c.expr, STRICT, elements, singletons))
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
        if !exprs.is_empty()
            || aggregate_exprs.is_empty()
            || !aggregate_exprs.iter().all(counts_rows)
        {
            return None;
        }
        let source = match self.plan_graph_match::<{ STRICT }>(graph_match) {
            Ok((graph_match, args)) => match graph_match.bind_count::<{ STRICT }>(args) {
                Ok(count) => GraphCountSource::Count(count),
                Err(err) => GraphCountSource::Expr(self.err(("graphmatch expr", err).into())),
            },
            Err(error) => GraphCountSource::Expr(error),
        };
        Some(Box::new(eval::evaluable::EvalGraphCount {
            source,
            names: aggregate_exprs.iter().map(|a| a.name.to_string()).collect(),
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
                Box::new(eval::evaluable::EvalPivot::new(
                    self.plan_value::<{ STRICT }>(key),
                    self.plan_value::<{ STRICT }>(value),
                ))
            }
            BindingsOp::Unpivot(logical::Unpivot {
                expr,
                as_key,
                at_key,
            }) => Box::new(eval::evaluable::EvalUnpivot::new(
                self.plan_value::<{ STRICT }>(expr),
                as_key,
                at_key.clone(),
            )),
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
            }) => {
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
                Box::new(eval::evaluable::EvalGroupBy::new(
                    strategy,
                    exprs,
                    aliases,
                    aggs,
                    distinct_aggs,
                    group_as_alias,
                ))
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
                    BagOperator::OuterUnion => Box::new(EvalOuterUnion::new(setq)),
                    BagOperator::OuterIntersect => Box::new(EvalOuterIntersect::new(setq)),
                    BagOperator::OuterExcept => Box::new(EvalOuterExcept::new(setq)),
                    _ => self.err_nyi("bag operator"),
                }
            }
            _ => self.err_nyi("bindings operator"),
        }
    }

    #[inline]
    fn err_nyi(&mut self, feature: &str) -> Box<ErrorNode> {
        let msg = format!("{feature} not yet implemented in evaluator");
        self.err(PlanningError::NotYetImplemented(msg))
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
        let GraphMatchExpr {
            value,
            pattern,
            output,
            variables,
            paths,
            ..
        } = graph_match;
        let patterns = match pattern {
            logical::graph::PathPatternMatch::Graph(g) => g.patterns.len(),
            _ => 1,
        };
        if let Err(e) = check_graph_paths(variables, paths, patterns) {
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
            .map(|planned| match planned {
                physical::PathPatternMatch::Group(group) if reach => {
                    physical::PathPatternMatch::Reach(group)
                }
                other => other,
            });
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
            (
                m.with_seeds(seeds)
                    .with_node_wheres(node_wheres)
                    .with_kernels(kernels),
                args,
            )
        })
    }

    /// `JSON_VALUE`, `JSON_QUERY` or `JSON_EXISTS`. The node is checked again first, as lowering checks it,
    /// since the plan may not come from `partiql-logical-planner`: a deserialized plan is untrusted.
    fn plan_json_op<const STRICT: bool>(&mut self, json: &logical::JsonExpr) -> Box<dyn EvalExpr> {
        use logical::JsonExpr;
        use partiql_json::ops::{JsonOpSite, JsonQueryOptions, JsonValueOptions, PassingSpec};
        if let Err(e) = json.validate() {
            return self.err(PlanningError::IllegalState(format!(
                "{}: {e}",
                e.code().name()
            )));
        }
        let api = match json {
            JsonExpr::Value(v) => &v.api,
            JsonExpr::Query(q) => &q.api,
            JsonExpr::Exists(e) => &e.api,
            JsonExpr::Parse(_) => return self.err_nyi("JSON(...) as a query operator"),
            _ => return self.err_nyi("this JSON operator"),
        };
        let names: Vec<&str> = api.passing.iter().map(|p| p.name.as_str()).collect();
        let specs = api
            .passing
            .iter()
            .map(|p| PassingSpec::new(p.format_json, p.typed_json, p.int_width))
            .collect();
        let site = match JsonOpSite::new(&api.path.path, &names, specs) {
            Ok(site) => site,
            Err(e) => return self.err(PlanningError::IllegalState(e.to_string())),
        };
        let kind = match json {
            JsonExpr::Value(v) => {
                let default = |on: &logical::JsonValueOn| match on {
                    logical::JsonValueOn::Default(lit) => match plan_lit(lit) {
                        // A CHAR(n) default is kept unpadded in the plan: pad it once here.
                        Ok(Value::String(s)) => match v.returning {
                            logical::SqlJsonType::Char(n) => {
                                let n = usize::try_from(n).unwrap_or(usize::MAX);
                                let count = s.chars().count();
                                let mut s = *s;
                                s.extend(std::iter::repeat_n(' ', n.saturating_sub(count)));
                                Ok(Value::from(s))
                            }
                            _ => Ok(Value::String(s)),
                        },
                        other => other,
                    },
                    _ => Ok(Value::Null),
                };
                let (on_empty, on_error) = match (default(&v.on_empty), default(&v.on_error)) {
                    (Ok(a), Ok(b)) => (a, b),
                    (Err(e), _) | (_, Err(e)) => return self.err(e),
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
            _ => return self.err_nyi("this JSON operator"),
        };
        let input = self.plan_value::<{ STRICT }>(api.input.as_ref());
        let passing = api
            .passing
            .iter()
            .map(|p| self.plan_value::<{ STRICT }>(&p.value))
            .collect();
        Box::new(EvalJsonOp::new(kind, site, input, passing, STRICT))
    }

    fn plan_values<'v, const STRICT: bool, I>(&mut self, vals: I) -> Vec<Box<dyn EvalExpr>>
    where
        I: Iterator<Item = &'v ValueExpr>,
    {
        vals.map(|arg| self.plan_value::<{ STRICT }>(arg))
            .collect_vec()
    }

    fn plan_value<const STRICT: bool>(&mut self, ve: &ValueExpr) -> Box<dyn EvalExpr> {
        let mut plan_args = |arguments: &[&ValueExpr]| {
            self.plan_values::<{ STRICT }, _>(arguments.iter().map(std::ops::Deref::deref))
        };

        let (name, bind) = match ve {
            ValueExpr::UnExpr(op, operand) => (
                "unary operator",
                EvalOpUnary::try_from(op)
                    .and_then(|op| op.bind::<{ STRICT }>(plan_args(&[operand]))),
            ),
            ValueExpr::BinaryExpr(op, lhs, rhs) => (
                "binary operator",
                EvalOpBinary::try_from(op)
                    .and_then(|op| op.bind::<{ STRICT }>(plan_args(&[lhs, rhs]))),
            ),
            ValueExpr::Lit(lit) => (
                "literal",
                match plan_lit(lit.as_ref()) {
                    Ok(lit) => EvalLitExpr::new(lit).bind::<{ STRICT }>(vec![]),
                    Err(e) => Ok(self.err(e) as Box<dyn EvalExpr>),
                },
            ),
            ValueExpr::Path(expr, components) => {
                let expr = self.plan_value::<{ STRICT }>(expr);
                let mut planned_components = Vec::with_capacity(components.len());
                for c in components {
                    planned_components.push(match c {
                        PathComponent::Key(k) => eval::expr::EvalPathComponent::Key(k.clone()),
                        PathComponent::Index(i) => eval::expr::EvalPathComponent::Index(*i),
                        PathComponent::KeyExpr(k) => {
                            eval::expr::EvalPathComponent::KeyExpr(self.plan_value::<{ STRICT }>(k))
                        }
                        PathComponent::IndexExpr(i) => eval::expr::EvalPathComponent::IndexExpr(
                            self.plan_value::<{ STRICT }>(i),
                        ),
                        _ => return self.err_nyi("path component"),
                    });
                }
                (
                    "path",
                    EvalPath {
                        expr,
                        components: planned_components,
                    }
                    .bind::<{ STRICT }>(vec![]),
                )
            }
            ValueExpr::VarRef(name, var_ref_type) => (
                "var ref",
                match var_ref_type {
                    VarRefType::Global => EvalVarRef::Global(name.clone()),
                    VarRefType::Local | VarRefType::GraphElement => EvalVarRef::Local(name.clone()),
                    _ => return self.err_nyi("variable reference type"),
                }
                .bind::<{ STRICT }>(vec![]),
            ),
            ValueExpr::DBRef(_) => {
                // TODO: Convert DBReg to VarRef for legacy evaluator.
                // DBRef should be resolved at compile time by PlanCompiler, not during evaluation
                self.errors.push(PlanningError::IllegalState(
                    "DBRef expressions must be resolved by PlanCompiler before evaluation planning"
                        .to_string(),
                ));
                return Box::new(ErrorNode::new());
            }
            ValueExpr::TupleExpr(expr) => {
                let attrs: Vec<Box<dyn EvalExpr>> = expr
                    .attrs
                    .iter()
                    .map(|attr| self.plan_value::<{ STRICT }>(attr))
                    .collect();
                let vals: Vec<Box<dyn EvalExpr>> = expr
                    .values
                    .iter()
                    .map(|attr| self.plan_value::<{ STRICT }>(attr))
                    .collect();
                (
                    "tuple expr",
                    Ok(Box::new(EvalTupleExpr { attrs, vals }) as Box<dyn EvalExpr>),
                )
            }
            ValueExpr::ListExpr(expr) => {
                let elements: Vec<Box<dyn EvalExpr>> = expr
                    .elements
                    .iter()
                    .map(|elem| self.plan_value::<{ STRICT }>(elem))
                    .collect();
                (
                    "list expr",
                    Ok(Box::new(EvalListExpr { elements }) as Box<dyn EvalExpr>),
                )
            }
            ValueExpr::BagExpr(expr) => {
                let elements: Vec<Box<dyn EvalExpr>> = expr
                    .elements
                    .iter()
                    .map(|elem| self.plan_value::<{ STRICT }>(elem))
                    .collect();
                (
                    "bag expr",
                    Ok(Box::new(EvalBagExpr { elements }) as Box<dyn EvalExpr>),
                )
            }
            ValueExpr::BetweenExpr(logical::BetweenExpr { value, from, to }) => {
                let args = plan_args(&[value, from, to]);
                ("between", EvalBetweenExpr {}.bind::<{ STRICT }>(args))
            }
            ValueExpr::Json(logical::JsonExpr::Parse(parse)) => (
                "json parse",
                Ok(Box::new(EvalJsonParse::new(
                    self.plan_value::<{ STRICT }>(parse.input.as_ref()),
                    parse.unique_keys,
                    STRICT,
                )) as Box<dyn EvalExpr>),
            ),
            ValueExpr::Json(json) => return self.plan_json_op::<{ STRICT }>(json),
            ValueExpr::OverlapsExpr(o) => (
                "overlaps",
                Ok(Box::new(EvalOverlapsExpr {
                    lhs: self.plan_value::<{ STRICT }>(o.lhs.as_ref()),
                    rhs: self.plan_value::<{ STRICT }>(o.rhs.as_ref()),
                    strict: STRICT,
                }) as Box<dyn EvalExpr>),
            ),
            ValueExpr::PatternMatchExpr(PatternMatchExpr { value, pattern }) => {
                let expr = match pattern {
                    Pattern::Like(logical::LikeMatch { pattern, escape }) => {
                        match EvalLikeMatch::create(pattern, escape) {
                            Ok(like) => like.bind::<{ STRICT }>(plan_args(&[value])),
                            Err(err) => Ok(self.err(err) as Box<dyn EvalExpr>),
                        }
                    }
                    Pattern::LikeNonStringNonLiteral(logical::LikeNonStringNonLiteralMatch {
                        pattern,
                        escape,
                    }) => {
                        let args = plan_args(&[value, pattern, escape]);
                        EvalLikeNonStringNonLiteralMatch {}.bind::<{ STRICT }>(args)
                    }
                    _ => Err(BindError::NotYetImplemented("pattern variant".into())),
                };

                ("pattern expr", expr)
            }
            ValueExpr::GraphMatch(graph_match) => {
                let expr = match self.plan_graph_match::<{ STRICT }>(graph_match) {
                    Ok((graph_match, args)) => graph_match.bind::<{ STRICT }>(args),
                    Err(error) => Ok(error),
                };
                ("graphmatch expr", expr)
            }
            ValueExpr::GraphElementCall(call) => {
                if let Err(e) = check_graph_args(call, self.graph_scopes.last().copied()) {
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
                let func = match &call.func {
                    logical::GraphElementFn::ElementId => ElementFn::ElementId,
                    logical::GraphElementFn::Same => ElementFn::Same,
                    logical::GraphElementFn::AllDifferent => ElementFn::AllDifferent,
                    logical::GraphElementFn::PropertyExists(name) => {
                        ElementFn::PropertyExists(name.clone())
                    }
                    logical::GraphElementFn::IsLabeled(label) => {
                        match self.plan_label_filter::<{ STRICT }>(label) {
                            Ok(label) => ElementFn::IsLabeled(label),
                            Err(e) => return self.err(e),
                        }
                    }
                    logical::GraphElementFn::IsDirected => ElementFn::IsDirected,
                    logical::GraphElementFn::IsSourceOf => ElementFn::IsSourceOf,
                    logical::GraphElementFn::IsDestinationOf => ElementFn::IsDestinationOf,
                    _ => return self.err_nyi("graph element function"),
                };
                (
                    "graph element function",
                    Ok(Box::new(EvalGraphElementCall::new(func, args)) as Box<dyn EvalExpr>),
                )
            }
            ValueExpr::GraphGroup(group) => {
                if let Some(&(elements, _)) = self.graph_scopes.last() {
                    if group.variable.index >= elements {
                        return self.err(PlanningError::IllegalState(format!(
                            "invalid graph plan: the aggregate over `{}` names a variable that is not an element variable",
                            group.variable.name
                        )));
                    }
                }
                let element = self.plan_value::<{ STRICT }>(&group.element);
                (
                    "graph group",
                    Ok(Box::new(EvalGraphGroup::new(
                        group.variable.name.clone(),
                        GraphVarIndex(group.variable.index),
                        element,
                    )) as Box<dyn EvalExpr>),
                )
            }
            ValueExpr::SubQueryExpr(expr) => (
                "subquery",
                Ok(Box::new(EvalSubQueryExpr::new(
                    self.plan_eval::<{ STRICT }>(&expr.plan),
                )) as Box<dyn EvalExpr>),
            ),
            ValueExpr::SimpleCase(e) => {
                let cases = e
                    .cases
                    .iter()
                    .map(|case| {
                        (
                            self.plan_value::<{ STRICT }>(&ValueExpr::BinaryExpr(
                                BinaryOp::Eq,
                                e.expr.clone(),
                                case.0.clone(),
                            )),
                            self.plan_value::<{ STRICT }>(case.1.as_ref()),
                        )
                    })
                    .collect();
                let default = match &e.default {
                    // If no `ELSE` clause is specified, use implicit `ELSE NULL` (see section 6.9, pg 142 of SQL-92 spec)
                    None => self.unwrap_bind(
                        "simple case default",
                        EvalLitExpr::new(Value::Null).bind::<{ STRICT }>(vec![]),
                    ),
                    Some(def) => self.plan_value::<{ STRICT }>(def),
                };
                // Here, rewrite `SimpleCaseExpr`s as `SearchedCaseExpr`s
                (
                    "simple case",
                    Ok(Box::new(EvalSearchedCaseExpr { cases, default }) as Box<dyn EvalExpr>),
                )
            }
            ValueExpr::SearchedCase(e) => {
                let cases = e
                    .cases
                    .iter()
                    .map(|case| {
                        (
                            self.plan_value::<{ STRICT }>(case.0.as_ref()),
                            self.plan_value::<{ STRICT }>(case.1.as_ref()),
                        )
                    })
                    .collect();
                let default = match &e.default {
                    // If no `ELSE` clause is specified, use implicit `ELSE NULL` (see section 6.9, pg 142 of SQL-92 spec)
                    None => self.unwrap_bind(
                        "searched case default",
                        EvalLitExpr::new(Value::Null).bind::<{ STRICT }>(vec![]),
                    ),
                    Some(def) => self.plan_value::<{ STRICT }>(def.as_ref()),
                };
                (
                    "searched case",
                    Ok(Box::new(EvalSearchedCaseExpr { cases, default }) as Box<dyn EvalExpr>),
                )
            }
            ValueExpr::IsTypeExpr(i) => (
                "is type",
                Ok(Box::new(EvalIsTypeExpr::new(
                    self.plan_value::<{ STRICT }>(i.expr.as_ref()),
                    i.is_type.clone(),
                    i.not,
                )) as Box<dyn EvalExpr>),
            ),
            ValueExpr::CastExpr(c) => {
                if !is_cast_target(&c.as_type) {
                    self.errors.push(PlanningError::IllegalState(format!(
                        "there is no cast to {}",
                        match c.as_type {
                            Type::NullType => "NULL",
                            _ => "MISSING",
                        }
                    )));
                    return Box::new(ErrorNode::new());
                }
                (
                    "cast",
                    Ok(Box::new(EvalCastExpr {
                        expr: self.plan_value::<{ STRICT }>(c.expr.as_ref()),
                        as_type: c.as_type.clone(),
                        strict: STRICT,
                    }) as Box<dyn EvalExpr>),
                )
            }
            ValueExpr::NullIfExpr(n) => {
                // NULLIF can be rewritten using CASE WHEN expressions as per section 6.9 pg 142 of SQL-92 spec:
                //     1) NULLIF (V1, V2) is equivalent to the following <case specification>:
                //         CASE WHEN V1=V2 THEN NULL ELSE V1 END
                let rewritten_as_case = ValueExpr::SearchedCase(SearchedCase {
                    cases: vec![(
                        Box::new(ValueExpr::BinaryExpr(
                            BinaryOp::Eq,
                            n.lhs.clone(),
                            n.rhs.clone(),
                        )),
                        Box::new(ValueExpr::Lit(Box::new(logical::Lit::Null))),
                    )],
                    default: Some(n.lhs.clone()),
                });
                (
                    "null if",
                    Ok(self.plan_value::<{ STRICT }>(&rewritten_as_case)),
                )
            }
            ValueExpr::CoalesceExpr(c) => {
                // COALESCE can be rewritten using CASE WHEN expressions as per section 6.9 pg 142 of SQL-92 spec:
                //     2) COALESCE (V1, V2) is equivalent to the following <case specification>:
                //         CASE WHEN V1 IS NOT NULL THEN V1 ELSE V2 END
                //
                //     3) COALESCE (V1, V2, . . . ,n ), for n >= 3, is equivalent to the following <case specification>:
                //         CASE WHEN V1 IS NOT NULL THEN V1 ELSE COALESCE (V2, . . . ,n )
                //         END
                if c.elements.is_empty() {
                    self.errors.push(PlanningError::IllegalState(
                        "Wrong number of arguments to coalesce".to_string(),
                    ));
                    return Box::new(ErrorNode::new());
                }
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
                (
                    "coalesce",
                    Ok(self.plan_value::<{ STRICT }>(&as_case(
                        c.elements.first().unwrap(),
                        &c.elements[1..],
                    ))),
                )
            }
            ValueExpr::DynamicLookup(candidates) => {
                // Each candidate is a probe: one that finds no value is skipped for the next,
                // so its path steps must not raise STRICT errors. The candidates are variable
                // references and paths of one key on them, which the planner builds. When none
                // has a value the lookup is MISSING, with no error: it cannot tell a name that
                // nothing binds from a variable bound to MISSING, as `v` in
                // `SELECT VALUE v FROM << MISSING >> AS v`.
                let lookups = candidates
                    .iter()
                    .map(|lookup| self.plan_value::<false>(lookup))
                    .collect_vec();

                (
                    "dynamic lookup",
                    Ok(Box::new(EvalDynamicLookup { lookups }) as Box<dyn EvalExpr>),
                )
            }
            ValueExpr::Call(logical::CallExpr { name, arguments }) => {
                let args = if *name == CallName::Exists {
                    // The subquery of an `EXISTS` is read only for whether it has a row.
                    arguments
                        .iter()
                        .map(|arg| {
                            self.exists_subquery = matches!(arg, ValueExpr::SubQueryExpr(_));
                            let arg = self.plan_value::<{ STRICT }>(arg);
                            self.exists_subquery = false;
                            arg
                        })
                        .collect()
                } else {
                    self.plan_values::<{ STRICT }, _>(arguments.iter())
                };
                match name {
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
                    CallName::Substring => {
                        ("substring", EvalFnSubstring {}.bind::<{ STRICT }>(args))
                    }
                    CallName::Position => ("position", EvalFnPosition {}.bind::<{ STRICT }>(args)),
                    CallName::Overlay => ("overlay", EvalFnOverlay {}.bind::<{ STRICT }>(args)),
                    CallName::Exists => ("exists", EvalFnExists {}.bind::<{ STRICT }>(args)),
                    CallName::Abs => ("abs", EvalFnAbs {}.bind::<{ STRICT }>(args)),
                    CallName::Mod => ("mod", EvalOpBinary::Mod.bind::<{ STRICT }>(args)),
                    CallName::Cardinality => {
                        ("cardinality", EvalFnCardinality {}.bind::<{ STRICT }>(args))
                    }
                    CallName::CollToScalar => (
                        "coll_to_scalar",
                        EvalFnCollToScalar {}.bind::<{ STRICT }>(args),
                    ),
                    CallName::ExtractYear => {
                        ("extract year", EvalExtractFn::Year.bind::<{ STRICT }>(args))
                    }
                    CallName::ExtractMonth => (
                        "extract month",
                        EvalExtractFn::Month.bind::<{ STRICT }>(args),
                    ),
                    CallName::ExtractDay => {
                        ("extract day", EvalExtractFn::Day.bind::<{ STRICT }>(args))
                    }
                    CallName::ExtractHour => {
                        ("extract hour", EvalExtractFn::Hour.bind::<{ STRICT }>(args))
                    }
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
                                FunctionEntryFunction::Table(tbl_fn) => {
                                    Ok(Box::new(EvalFnBaseTableExpr {
                                        args,
                                        expr: tbl_fn.plan_eval(),
                                    }) as Box<dyn EvalExpr>)
                                }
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
                                FunctionEntryFunction::Scalar(scfn) => {
                                    match scfn.get(*overload_idx) {
                                        None => {
                                            self.errors.push(PlanningError::IllegalState(format!(
                                                "Function call spec {name} overload #{overload_idx} does not exist in catalog",
                                            )));

                                            Ok(Box::new(ErrorNode::new()) as Box<dyn EvalExpr>)
                                        }
                                        Some(overload) => overload.clone().bind::<{ STRICT }>(args),
                                    }
                                }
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
                }
            }
            _ => (
                "expression",
                Err(BindError::NotYetImplemented("expression variant".into())),
            ),
        };

        self.unwrap_bind(name, bind)
    }

    fn plan_graph_plan<const STRICT: bool>(
        &mut self,
        pattern: &logical::graph::PathPatternMatch,
    ) -> Result<eval::graph::plan::PathPatternMatch<StringGraphTypes>, PlanningError> {
        // A group runs a search that relies on the planner's checks; a plan built or edited
        // another way is checked again here, and refused rather than searched.
        let check = |group: &logical::graph::PathGroup, different_edges: bool| {
            group
                .check(
                    MAX_GRAPH_QUANTIFIER_BOUND,
                    MAX_GRAPH_GROUP_DEPTH,
                    different_edges,
                )
                .map_err(|what| {
                    PlanningError::IllegalState(format!("invalid graph path plan: {what}"))
                })
        };
        let invalid =
            |what: &str| PlanningError::IllegalState(format!("invalid graph path plan: {what}"));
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
                            // §10.4 SR 12: under DIFFERENT EDGES, a selective path pattern is
                            // the only one.
                            if different_edges && g.patterns.len() > 1 {
                                return Err(invalid(&format!(
                                    "path pattern {} has a search prefix under DIFFERENT EDGES with other path patterns",
                                    i + 1
                                )));
                            }
                            group
                                .check_selective(MAX_GRAPH_QUANTIFIER_BOUND, MAX_GRAPH_GROUP_DEPTH)
                                .map_err(|what| {
                                    invalid(&format!(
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
                return Err(invalid(
                    "a path pattern with a search prefix outside a graph pattern",
                ))
            }
            _ => {}
        }
        self.plan_path_pattern_match::<{ STRICT }>(pattern)
    }

    fn plan_path_group<const STRICT: bool>(
        &mut self,
        group: &logical::graph::PathGroup,
    ) -> Result<physical::PathGroup<StringGraphTypes>, PlanningError> {
        let mut elements = Vec::with_capacity(group.elements.len());
        for element in &group.elements {
            elements.push(match element {
                logical::graph::PathElement::Node(n) => {
                    physical::PathElement::Node(self.plan_node_match::<{ STRICT }>(n)?)
                }
                logical::graph::PathElement::Edge(dir, e) => {
                    let step =
                        self.plan_step_filter::<{ STRICT }>(&logical::graph::StepFilter {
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
                        binder: self.plan_bind_spec::<{ STRICT }>(&e.binder)?,
                        dir: step.dir,
                        edge: step.triple.e,
                    })
                }
                logical::graph::PathElement::Group(g) => {
                    physical::PathElement::Group(Box::new(self.plan_path_group::<{ STRICT }>(g)?))
                }
                _ => {
                    return Err(PlanningError::NotYetImplemented(
                        "graph path element".into(),
                    ))
                }
            });
        }
        Ok(physical::PathGroup {
            elements,
            mode: plan_path_mode(&group.mode)?,
            filter: self.plan_value_filter::<{ STRICT }>(&group.filter)?,
            quantifier: group.quantifier.map(|q| (q.lower, q.upper)),
        })
    }

    fn plan_bind_spec<const STRICT: bool>(
        &mut self,
        pattern: &logical::graph::BindSpec,
    ) -> Result<physical::BindSpec<StringGraphTypes>, PlanningError> {
        Ok(physical::BindSpec(pattern.0.clone()))
    }

    #[allow(clippy::only_used_in_recursion)]
    fn plan_label_filter<const STRICT: bool>(
        &mut self,
        pattern: &logical::graph::LabelFilter,
    ) -> Result<physical::LabelFilter<StringGraphTypes>, PlanningError> {
        Ok(match pattern {
            logical::graph::LabelFilter::Always => physical::LabelFilter::Always,
            logical::graph::LabelFilter::Never => physical::LabelFilter::Never,
            logical::graph::LabelFilter::AnyLabel => physical::LabelFilter::AnyLabel,
            logical::graph::LabelFilter::Named(n) => physical::LabelFilter::Named(n.clone()),
            logical::graph::LabelFilter::Negated(inner) => physical::LabelFilter::Negated(
                Box::new(self.plan_label_filter::<{ STRICT }>(inner)?),
            ),
            logical::graph::LabelFilter::Conjunction(inner) => {
                let inner: Result<Vec<_>, _> = inner
                    .iter()
                    .map(|p| self.plan_label_filter::<{ STRICT }>(p))
                    .collect();
                physical::LabelFilter::Conjunction(inner?)
            }
            logical::graph::LabelFilter::Disjunction(inner) => {
                let inner: Result<Vec<_>, _> = inner
                    .iter()
                    .map(|p| self.plan_label_filter::<{ STRICT }>(p))
                    .collect();
                physical::LabelFilter::Disjunction(inner?)
            }
            _ => {
                return Err(PlanningError::NotYetImplemented(
                    "graph label filter".into(),
                ))
            }
        })
    }

    fn plan_value_filter<const STRICT: bool>(
        &mut self,
        pattern: &logical::graph::ValueFilter,
    ) -> Result<physical::ValueFilter, PlanningError> {
        Ok(match pattern {
            logical::graph::ValueFilter::Always => physical::ValueFilter::Always,
            logical::graph::ValueFilter::Filter(exprs) => {
                // A WHERE may hold a graph match of its own, which plans its filters into its
                // own table, so this match's table is found after its expressions are planned.
                let planned = self.plan_values::<{ STRICT }, _>(exprs.iter());
                let Some(table) = self.graph_filters.last_mut() else {
                    return Err(PlanningError::IllegalState(
                        "a graph WHERE outside a graph match".into(),
                    ));
                };
                let mut ids = Vec::with_capacity(planned.len());
                for expr in planned {
                    let id = u32::try_from(table.len()).map_err(|_| {
                        PlanningError::IllegalState(
                            "a graph match with too many WHERE clauses".into(),
                        )
                    })?;
                    table.push(expr);
                    ids.push(FilterId(id));
                }
                physical::ValueFilter::Filter(ids.into_boxed_slice())
            }
            _ => {
                return Err(PlanningError::NotYetImplemented(
                    "graph value filter".into(),
                ))
            }
        })
    }

    fn plan_node_filter<const STRICT: bool>(
        &mut self,
        pattern: &logical::graph::NodeFilter,
    ) -> Result<physical::NodeFilter<StringGraphTypes>, PlanningError> {
        let label = self.plan_label_filter::<{ STRICT }>(&pattern.label)?;
        let errors = self.errors.len();
        let filter = self.plan_value_filter::<{ STRICT }>(&pattern.filter)?;
        // A WHERE that failed to plan gets no seed, so planning its read again reports nothing
        // twice.
        let planned = self.errors.len() == errors;
        // A WHERE that is one equality of a read of the node and a literal can seed a head.
        if let (logical::graph::ValueFilter::Filter(exprs), physical::ValueFilter::Filter(ids)) =
            (&pattern.filter, &filter)
        {
            let elements = self
                .graph_scopes
                .last()
                .map_or(0, |&(elements, _)| elements);
            if planned && exprs.len() == ids.len() {
                for (expr, id) in exprs.iter().zip(ids.iter()) {
                    let mut reads = vec![];
                    if node_only_reads(expr, elements, &mut reads) {
                        if let Some(kernel) = self.plan_kernel::<{ STRICT }>(expr) {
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
            if let ([expr], [id], true) = (exprs.as_slice(), ids.as_ref(), planned) {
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
        Ok(physical::NodeFilter { label, filter })
    }

    /// The kernel of `expr`, one expression of a node WHERE that reads only its own node
    /// ([`node_only_reads`]): comparisons of a property with an integer or string literal,
    /// `IS LABELED`, boolean literals, and `NOT`, `AND` and `OR` of these. `None` for any other
    /// expression, which is evaluated as written.
    fn plan_kernel<const STRICT: bool>(&mut self, expr: &ValueExpr) -> Option<Kernel> {
        let property = |e: &ValueExpr| match e {
            ValueExpr::Path(base, steps) => match (base.as_ref(), steps.as_slice()) {
                (ValueExpr::VarRef(_, VarRefType::GraphElement), [PathComponent::Key(key)]) => {
                    Some(key.clone())
                }
                _ => None,
            },
            _ => None,
        };
        let literal = |e: &ValueExpr| match e {
            ValueExpr::Lit(lit) => match lit.as_ref() {
                Lit::Int8(i) => Some(Scalar::Int(i64::from(*i))),
                Lit::Int16(i) => Some(Scalar::Int(i64::from(*i))),
                Lit::Int32(i) => Some(Scalar::Int(i64::from(*i))),
                Lit::Int64(i) => Some(Scalar::Int(*i)),
                Lit::String(s) => Some(Scalar::Str(s.clone())),
                _ => None,
            },
            _ => None,
        };
        Some(match expr {
            ValueExpr::Lit(lit) => match lit.as_ref() {
                Lit::Bool(b) => Kernel::Bool(*b),
                _ => return None,
            },
            ValueExpr::UnExpr(UnaryOp::Not, e) => {
                Kernel::Not(Box::new(self.plan_kernel::<STRICT>(e)?))
            }
            ValueExpr::BinaryExpr(BinaryOp::And, l, r) => Kernel::And(
                Box::new(self.plan_kernel::<STRICT>(l)?),
                Box::new(self.plan_kernel::<STRICT>(r)?),
            ),
            ValueExpr::BinaryExpr(BinaryOp::Or, l, r) => Kernel::Or(
                Box::new(self.plan_kernel::<STRICT>(l)?),
                Box::new(self.plan_kernel::<STRICT>(r)?),
            ),
            ValueExpr::BinaryExpr(op, l, r) => {
                let op = match op {
                    BinaryOp::Eq => CmpOp::Eq,
                    BinaryOp::Neq => CmpOp::Neq,
                    BinaryOp::Lt => CmpOp::Lt,
                    BinaryOp::Lteq => CmpOp::Lteq,
                    BinaryOp::Gt => CmpOp::Gt,
                    BinaryOp::Gteq => CmpOp::Gteq,
                    _ => return None,
                };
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
                logical::GraphElementFn::IsLabeled(label) => {
                    Kernel::Labeled(self.plan_label_filter::<{ STRICT }>(label).ok()?)
                }
                _ => return None,
            },
            _ => return None,
        })
    }

    fn plan_edge_filter<const STRICT: bool>(
        &mut self,
        pattern: &logical::graph::EdgeFilter,
    ) -> Result<physical::EdgeFilter<StringGraphTypes>, PlanningError> {
        Ok(physical::EdgeFilter {
            label: self.plan_label_filter::<{ STRICT }>(&pattern.label)?,
            filter: self.plan_value_filter::<{ STRICT }>(&pattern.filter)?,
        })
    }

    fn plan_step_filter<const STRICT: bool>(
        &mut self,
        pattern: &logical::graph::StepFilter,
    ) -> Result<physical::TripleStepFilter<StringGraphTypes>, PlanningError> {
        let dir = match pattern.dir {
            logical::graph::DirectionFilter::L => physical::DirectionFilter::L,
            logical::graph::DirectionFilter::R => physical::DirectionFilter::R,
            logical::graph::DirectionFilter::U => physical::DirectionFilter::U,
            logical::graph::DirectionFilter::LU => physical::DirectionFilter::LU,
            logical::graph::DirectionFilter::UR => physical::DirectionFilter::UR,
            logical::graph::DirectionFilter::LR => physical::DirectionFilter::LR,
            logical::graph::DirectionFilter::LUR => physical::DirectionFilter::LUR,
            _ => {
                return Err(PlanningError::NotYetImplemented(
                    "graph direction filter".into(),
                ))
            }
        };
        Ok(physical::TripleStepFilter {
            dir,
            triple: self.plan_triple_filter::<{ STRICT }>(&pattern.triple)?,
        })
    }

    fn plan_triple_filter<const STRICT: bool>(
        &mut self,
        pattern: &logical::graph::TripleFilter,
    ) -> Result<physical::TripleFilter<StringGraphTypes>, PlanningError> {
        Ok(physical::TripleFilter {
            lhs: self.plan_node_filter::<{ STRICT }>(&pattern.lhs)?,
            e: self.plan_edge_filter::<{ STRICT }>(&pattern.e)?,
            rhs: self.plan_node_filter::<{ STRICT }>(&pattern.rhs)?,
        })
    }

    fn plan_node_match<const STRICT: bool>(
        &mut self,
        pattern: &logical::graph::NodeMatch,
    ) -> Result<physical::NodeMatch<StringGraphTypes>, PlanningError> {
        Ok(physical::NodeMatch {
            binder: self.plan_bind_spec::<{ STRICT }>(&pattern.binder)?,
            spec: self.plan_node_filter::<{ STRICT }>(&pattern.spec)?,
        })
    }

    fn plan_path_match<const STRICT: bool>(
        &mut self,
        pattern: &logical::graph::TripleMatch,
    ) -> Result<physical::TripleStepMatch<StringGraphTypes>, PlanningError> {
        let (l, m, r) = &pattern.binders;
        let binders = (
            self.plan_bind_spec::<{ STRICT }>(l)?,
            self.plan_bind_spec::<{ STRICT }>(m)?,
            self.plan_bind_spec::<{ STRICT }>(r)?,
        );
        let filter = self.plan_value_filter::<{ STRICT }>(&pattern.filter)?;
        let path_mode = plan_path_mode(&pattern.path_mode)?;
        Ok(physical::TripleStepMatch {
            binders,
            spec: self.plan_step_filter::<{ STRICT }>(&pattern.spec)?,
            filter,
            path_mode,
        })
    }

    fn plan_path_pattern_match<const STRICT: bool>(
        &mut self,
        pattern: &logical::graph::PathPatternMatch,
    ) -> Result<physical::PathPatternMatch<StringGraphTypes>, PlanningError> {
        Ok(match pattern {
            logical::graph::PathPatternMatch::Node(n) => {
                physical::PathPatternMatch::Node(self.plan_node_match::<{ STRICT }>(n)?)
            }
            logical::graph::PathPatternMatch::Match(m) => {
                physical::PathPatternMatch::Match(self.plan_path_match::<{ STRICT }>(m)?)
            }
            logical::graph::PathPatternMatch::Concat(ms, path_mode) => {
                let path_mode = plan_path_mode(path_mode)?;
                let matches: Result<Vec<_>, _> = ms
                    .iter()
                    .map(|triples_series| {
                        let path_mode = plan_path_mode(&triples_series.path_mode)?;
                        let triples: Result<Vec<_>, _> = triples_series
                            .triples
                            .iter()
                            .map(|triple| {
                                self.plan_path_match::<{ STRICT }>(triple)
                                    .map(physical::PathPatternMatch::Match)
                            })
                            .collect();
                        let filter = self.plan_value_filter::<{ STRICT }>(&triples_series.filter);
                        match (triples, filter) {
                            (Err(e), _) => Err(e),
                            (_, Err(e)) => Err(e),
                            (Ok(triples), Ok(filter)) => Ok(physical::PathPatternMatch::Concat(
                                triples, filter, path_mode,
                            )),
                        }
                    })
                    .collect();
                physical::PathPatternMatch::Concat(matches?, ValueFilter::Always, path_mode)
            }
            logical::graph::PathPatternMatch::Graph(g) => {
                let patterns: Result<Vec<_>, _> = g
                    .patterns
                    .iter()
                    .map(|p| match p {
                        // The logical planner never nests graph patterns; a plan built by hand
                        // or deserialized can, and evaluating one would match nothing.
                        logical::graph::PathPatternMatch::Graph(_) => {
                            Err(PlanningError::IllegalState(
                                "a graph pattern cannot hold another graph pattern".into(),
                            ))
                        }
                        p => self.plan_path_pattern_match::<{ STRICT }>(p),
                    })
                    .collect();
                let match_mode = match g.match_mode {
                    logical::graph::MatchMode::RepeatableElements => {
                        physical::MatchMode::RepeatableElements
                    }
                    logical::graph::MatchMode::DifferentEdges => {
                        physical::MatchMode::DifferentEdges
                    }
                    _ => return Err(PlanningError::NotYetImplemented("graph match mode".into())),
                };
                physical::PathPatternMatch::Graph(physical::GraphPatternMatch {
                    patterns: patterns?,
                    filter: self.plan_value_filter::<{ STRICT }>(&g.filter)?,
                    match_mode,
                    join: g.join_plan(),
                })
            }
            logical::graph::PathPatternMatch::Group(g) => {
                physical::PathPatternMatch::Group(self.plan_path_group::<{ STRICT }>(g)?)
            }
            logical::graph::PathPatternMatch::Selective(prefix, g) => {
                physical::PathPatternMatch::Selective(
                    *prefix,
                    self.plan_path_group::<{ STRICT }>(g)?,
                )
            }
            _ => {
                return Err(PlanningError::NotYetImplemented(
                    "graph path pattern".into(),
                ))
            }
        })
    }
}

fn plan_path_mode(
    path_mode: &logical::graph::PathMode,
) -> Result<physical::PathMode, PlanningError> {
    Ok(match path_mode {
        logical::graph::PathMode::Walk => physical::PathMode::Walk,
        logical::graph::PathMode::Trail => physical::PathMode::Trail,
        logical::graph::PathMode::Acyclic => physical::PathMode::Acyclic,
        logical::graph::PathMode::Simple => physical::PathMode::Simple,
        _ => return Err(PlanningError::NotYetImplemented("graph path mode".into())),
    })
}

/// The seed parts ([`seed_parts`]) of one conjunct of a node WHERE, when every other conjunct
/// cannot fail ([`test_cannot_fail`]). For a node the index leaves out, the seeded conjunct is
/// then FALSE, NULL or MISSING with no error, and so is the whole WHERE, which is what the
/// index promises. `elements` is the number of element variables of the match.
fn seed_conjunct(
    expr: &ValueExpr,
    elements: usize,
) -> Option<(BindingsName<'static>, SeedRead, &ValueExpr, SeedKey)> {
    fn conjuncts<'e>(expr: &'e ValueExpr, out: &mut Vec<&'e ValueExpr>) {
        match expr {
            ValueExpr::BinaryExpr(BinaryOp::And, l, r) => {
                conjuncts(l, out);
                conjuncts(r, out);
            }
            _ => out.push(expr),
        }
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
fn test_cannot_fail(expr: &ValueExpr, elements: usize) -> bool {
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
        ValueExpr::BinaryExpr(BinaryOp::And | BinaryOp::Or, l, r) => {
            test_cannot_fail(l, elements) && test_cannot_fail(r, elements)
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

/// Whether `expr`, one expression of a node WHERE, reads nothing but element variables and
/// literals, and does no work: no subquery, no graph match, no function from the catalog and
/// no read of the enclosing query. Each element variable it reads is pushed to `reads`.
///
/// When every read is the node's own variable, the WHERE's result and errors at a node depend
/// only on the node, so the host can keep its result at each node where it records no error
/// (see "Counting matches" in `docs/graph-queries.md`). The planner does not prove that it cannot fail: the host
/// finds that out per node, by evaluating it in a context that notes errors.
fn node_only_reads(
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

/// Whether evaluating `expr` as a `GRAPH_TABLE` column records no error and does no work, so a
/// count that does not evaluate it records and charges what building the rows does.
/// `elements` is the number of element variables, and `singletons` whether each is bound to
/// one element in every match.
///
/// The columns are literals, and `ELEMENT_ID`, `IS LABELED` and
/// `PROPERTY_EXISTS` of one element variable when every variable is a singleton. In
/// permissive mode a property read `v.key`, with keys and indexes only, is one too: a path step
/// that finds no value gives MISSING with no error. In strict mode it is an error (PR #878).
fn column_cannot_fail(expr: &ValueExpr, strict: bool, elements: usize, singletons: bool) -> bool {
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
fn element_args(call: &logical::GraphElementCallExpr, elements: usize) -> bool {
    matches!(call.args.as_slice(), [arg] if arg.index < elements)
}

/// Whether `pattern` has no quantified or parenthesized part, so that each of its element
/// variables binds one element in every match. Planning rejects `?` and path unions.
fn no_groups(pattern: &logical::graph::PathPatternMatch) -> bool {
    use logical::graph::PathPatternMatch as P;
    match pattern {
        P::Node(_) | P::Match(_) | P::Concat(..) => true,
        P::Graph(g) => g.patterns.iter().all(no_groups),
        _ => false,
    }
}

/// The parts of a node WHERE that can seed a path's head: `v.key = literal`,
/// `ELEMENT_ID(v) = literal`, or either written the other way round, with an integer or string
/// literal. Gives the variable, what is read, the read's expression, and the literal.
fn seed_parts(expr: &ValueExpr) -> Option<(BindingsName<'static>, SeedRead, &ValueExpr, SeedKey)> {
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

/// Checks a graph match's path variables, so that no plan built without the graph pass reaches
/// evaluation with one out of range: each names a variable after the element variables of
/// `variables`, and one of the match's `patterns` path patterns.
fn check_graph_paths(
    variables: &[String],
    paths: &[logical::GraphPathVariable],
    patterns: usize,
) -> Result<(), PlanningError> {
    let invalid = |msg: String| {
        Err(PlanningError::IllegalState(format!(
            "invalid graph plan: {msg}"
        )))
    };
    let Some(elements) = variables.len().checked_sub(paths.len()) else {
        return invalid(format!(
            "the match has {} path variables but {} variables",
            paths.len(),
            variables.len()
        ));
    };
    let mut last_pattern = None;
    for (i, path) in paths.iter().enumerate() {
        // Path variables follow the element variables, in the order of their patterns.
        let expected = elements.saturating_add(i);
        let Some(name) = variables
            .get(path.variable)
            .filter(|_| path.variable == expected)
        else {
            return invalid(format!(
                "path variable {} is not at position {expected}, after the {elements} element variables of the match",
                path.variable
            ));
        };
        if path.pattern >= patterns {
            return invalid(format!(
                "path variable `{name}` names path pattern {}, but the match has {patterns}",
                path.pattern.saturating_add(1)
            ));
        }
        if last_pattern.is_some_and(|last| path.pattern <= last) {
            return invalid(format!(
                "path variable `{name}` names path pattern {}, which an earlier path variable names or follows",
                path.pattern.saturating_add(1)
            ));
        }
        last_pattern = Some(path.pattern);
    }
    Ok(())
}

/// Checks that each argument of a graph function names the kind of variable it takes:
/// `PATH_LENGTH` one path variable, at or after position `elements` and before `total`, and every
/// other function element variables, before position `elements`. `scope` is `(elements, total)`
/// of the innermost graph match, if any; outside one, only the number of arguments is checked.
fn check_graph_args(
    call: &logical::GraphElementCallExpr,
    scope: Option<(usize, usize)>,
) -> Result<(), PlanningError> {
    let invalid = |msg: String| {
        Err(PlanningError::IllegalState(format!(
            "invalid graph plan: {msg}"
        )))
    };
    let path_length = call.func == logical::GraphElementFn::PathLength;
    let name = graph_fn_name(&call.func);
    if path_length && call.args.len() != 1 {
        return invalid(format!(
            "PATH_LENGTH takes one path variable, but has {} arguments",
            call.args.len()
        ));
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
            return invalid(format!(
                "argument {} of {name} names `{}`, which is not {kind}",
                i + 1,
                arg.name
            ));
        }
    }
    Ok(())
}

/// The name of a graph function, as an error message writes it.
fn graph_fn_name(func: &logical::GraphElementFn) -> &'static str {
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
            .plan_path_pattern_match::<false>(&outer)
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
