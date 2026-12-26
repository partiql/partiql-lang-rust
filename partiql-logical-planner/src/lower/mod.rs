//! Lowering of the AST into a logical plan.
//!
//! Lowering is one recursive walk over the AST. A SELECT query is lowered clause by clause in
//! scoping order (FROM, WHERE, GROUP BY, HAVING, SELECT, ORDER BY, LIMIT), and each clause
//! resolves its names against the [`Scope`] that the clauses before it built. See
//! `docs/scratch/clause_ordered_lowering.md`.

mod cast;
mod datetime;
mod expr;
mod group_alias;
mod group_keys;
mod json;
mod literal;
mod names;
mod property_graph;
mod scope;
#[cfg(test)]
mod tests;

use partiql_ast::ast::{
    self, BagOpExpr, BagOperator, CaseSensitivity, Expr, FromLet, FromLetKind, FromSource,
    GroupByExpr, GroupingStrategy, Join, JoinKind, JoinSpec, LimitOffsetClause, NullOrderingSpec,
    OrderByExpr, OrderingSpec, PathStep, ProjectItem, Projection, ProjectionKind, Query, QuerySet,
    ScopeQualifier, Select, SetQuantifier, SymbolPrimitive,
};
use partiql_ast::visit::Visit;
use partiql_ast_passes::error::{AstTransformError, AstTransformationError};
use partiql_ast_passes::graph::GraphForm;
use partiql_catalog::catalog::SharedCatalog;
use partiql_common::node::NodeId;
use partiql_common::pretty::ToPretty;
use partiql_json::feature;
use partiql_logical as logical;
use partiql_logical::{
    AggregateExpression, BindingsOp, GraphMatchOutput, LogicalPlan, OpId, PathComponent,
    ProjectAllMode, SortSpecOrder, ValueExpr, VarRefType,
};
use partiql_value::BindingsName;
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::hash_map::Entry;
use std::mem::replace;
use std::rc::Rc;

use crate::builtins::{FnSymTab, FN_SYM_TAB};
use group_alias::NamedItem;
use group_keys::{key_ref, GroupKeys, Read};
use names::NumberedNames;
use scope::{BindingKind, Clause, Cx, Scope, Source};

pub(crate) use property_graph::lower_property_graph;

pub(crate) type Result<T> = std::result::Result<T, AstTransformError>;

/// How variable references are lowered.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum VarRefResolution {
    /// Emit a [`ValueExpr::DynamicLookup`] over every candidate binding, resolved at evaluation
    /// time. This is what the `partiql-eval` evaluator expects.
    #[default]
    Dynamic,
    /// Resolve each reference at plan time to a single local `VarRef`/`Path` or a catalog
    /// [`logical::DBRef`]. Used by the `partiql-vm` engine.
    Static,
}

/// What the expression being lowered is part of, which decides what its names may be and what it
/// may contain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Position {
    Query,
    /// The subquery of an element table (SQL/PGQ feature G923). It reads tables and nothing
    /// else, since a stored definition runs again in every statement that names the graph.
    ElementSubquery,
    /// A property expression of an element table. A bare name in it is a column of the table,
    /// never a table of the catalog (§9.12 SR 9)b)ii)).
    ElementProperty,
}

/// How many expression nodes the ORDER BY keys of one statement may copy from its SELECT lists
/// ([`Lowerer::copy_select_item`]): each key that names a SELECT alias is a copy of the aliased
/// expression. It is half of `partiql_irgen::MAX_PLAN_SIZE`, which counts each copied node twice:
/// change both together.
pub(crate) const MAX_COPIED_NODES: usize = 1_000_000;

/// Lowers one query into a [`LogicalPlan`].
pub(crate) struct Lowerer<'a> {
    catalog: &'a dyn SharedCatalog,
    fnsym_tab: &'static FnSymTab,
    resolution: VarRefResolution,
    /// The plan being built; a subquery is built in a plan of its own.
    plan: LogicalPlan<BindingsOp>,
    /// Counters for generated binding names (`_1`, ...) and aggregate names (`$__agg_1`, ...).
    fresh_ids: u32,
    /// The names of the variables of the FROM that is lowered now.
    from_names: Vec<String>,
    agg_ids: u32,
    /// The names of the statement that look like generated binding names.
    numbered_names: NumberedNames,
    /// The aggregate calls of the SELECT query being lowered.
    aggs: Vec<AggregateExpression>,
    /// Whether the subquery being lowered is in a SELECT, HAVING or ORDER BY that can hold an
    /// aggregate of an enclosing query.
    in_aggregate_clause: bool,
    /// Errors that do not stop lowering, so several can be reported together.
    errors: Vec<AstTransformError>,
    /// For each `VarRef` that references an element variable of a `GRAPH_TABLE`, the variable's
    /// name as declared and its position among the pattern's variables.
    graph_element_vars: FxHashMap<NodeId, (SymbolPrimitive, usize)>,
    /// For each `VarRef` that references a path variable of a `GRAPH_TABLE`, the variable's
    /// name as declared and its position among the match's variables, after the element
    /// variables.
    graph_path_vars: FxHashMap<NodeId, (SymbolPrimitive, usize)>,
    /// The aggregates over group variables of graph matches, by the id of their `CallAgg`:
    /// each variable's name and index.
    graph_aggregates: FxHashMap<NodeId, (String, usize)>,
    position: Position,
    /// The catalog tables that names resolved to.
    tables: RefCell<Vec<BindingsName<'static>>>,
    /// The expression nodes that ORDER BY keys have copied so far ([`MAX_COPIED_NODES`]).
    copied: Cell<usize>,
    /// What the names being lowered are, during [`Self::recorded`].
    reads: RefCell<Option<Vec<Read>>>,
    /// Whether a SELECT item is lowered only to see what it reads ([`Self::needs_alias`]).
    trial: bool,
    /// The tables that a FROM reads and the catalog does not have.
    unknown_tables: RefCell<Vec<BindingsName<'static>>>,
}

impl<'a> Lowerer<'a> {
    pub fn new(catalog: &'a dyn SharedCatalog, resolution: VarRefResolution) -> Self {
        Lowerer {
            catalog,
            fnsym_tab: &FN_SYM_TAB,
            resolution,
            plan: LogicalPlan::default(),
            fresh_ids: 0,
            from_names: vec![],
            agg_ids: 0,
            numbered_names: NumberedNames::default(),
            aggs: vec![],
            in_aggregate_clause: false,
            errors: vec![],
            graph_element_vars: FxHashMap::default(),
            graph_path_vars: FxHashMap::default(),
            graph_aggregates: FxHashMap::default(),
            position: Position::Query,
            tables: RefCell::default(),
            copied: Cell::default(),
            reads: RefCell::default(),
            trial: false,
            unknown_tables: RefCell::default(),
        }
    }

    /// An error if the expression being lowered is part of a property graph definition, which
    /// cannot have `what`.
    fn refuse_in_property_graph(&self, what: &str) -> Result<()> {
        let place = match self.position {
            Position::Query => return Ok(()),
            Position::ElementSubquery => "an element table's subquery",
            Position::ElementProperty => "a property expression",
        };
        Err(AstTransformError::InvalidPropertyGraph(format!(
            "{place} cannot have {what}"
        )))
    }

    pub fn lower(
        mut self,
        query: &ast::TopLevelQuery,
    ) -> std::result::Result<LogicalPlan<BindingsOp>, AstTransformationError> {
        query.visit(&mut self.numbered_names);
        if let Err(err) = self.lower_top_level_query(query) {
            self.errors.push(err);
        }
        if self.errors.is_empty() {
            Ok(self.plan)
        } else {
            Err(AstTransformationError {
                errors: self.errors,
            })
        }
    }

    fn lower_top_level_query(&mut self, query: &ast::TopLevelQuery) -> Result<()> {
        if query.with.is_some() {
            return Err(nyi("WITH"));
        }
        let out = self.lower_query(&query.query.node, None)?;
        let sink = self.plan.add_operator(BindingsOp::Sink);
        self.plan.add_flow(out, sink);
        Ok(())
    }

    /// The query of a DELETE from `target`, or of an UPDATE of it with `assignments`: for each row
    /// for which `condition` is true, its position and the values of the assignments. See
    /// [`logical::LogicalStatement::Delete`] and [`logical::LogicalStatement::Update`].
    pub fn lower_row_changes(
        mut self,
        target: &FromLet,
        assignments: Option<&[ast::Assignment]>,
        condition: Option<&Expr>,
    ) -> std::result::Result<LogicalPlan<BindingsOp>, AstTransformationError> {
        target.visit(&mut self.numbered_names);
        for assignment in assignments.into_iter().flatten() {
            assignment.visit(&mut self.numbered_names);
        }
        condition.visit(&mut self.numbered_names);
        if let Err(err) = self.add_row_changes(target, assignments, condition) {
            self.errors.push(err);
        }
        if self.errors.is_empty() {
            Ok(self.plan)
        } else {
            Err(AstTransformationError {
                errors: self.errors,
            })
        }
    }

    fn add_row_changes(
        &mut self,
        target: &FromLet,
        assignments: Option<&[ast::Assignment]>,
        condition: Option<&Expr>,
    ) -> Result<()> {
        let source = self.lower_from_expr(target, &Scope::new(None))?;
        let as_key = match target.as_alias.clone().or_else(|| infer_id(&source)) {
            Some(name) => name,
            None => self.fresh_name(BindingKind::FromAs),
        };
        let mut ops = vec![self.plan.add_operator(BindingsOp::Scan(logical::Scan {
            expr: source,
            as_key: as_key.value.clone(),
            at_key: Some(logical::ROW_POSITION.to_string()),
        }))];
        // The position is not bound: it is not a name of the statement
        let mut scope = Scope::new(None);
        scope.bind(as_key, false, BindingKind::FromAs);

        if let Some(condition) = condition {
            let cx = Cx::new(&scope, Clause::Where);
            ops.push(self.lower_filter(condition, cx)?);
        }
        let position = ValueExpr::VarRef(
            BindingsName::CaseSensitive(logical::ROW_POSITION.into()),
            VarRefType::Local,
        );
        let projection = match assignments {
            None => BindingsOp::ProjectValue(logical::ProjectValue { expr: position }),
            Some(assignments) => {
                let mut exprs = vec![("0".to_string(), position)];
                let cx = Cx::new(&scope, Clause::Set);
                for (i, assignment) in assignments.iter().enumerate() {
                    let value = self.lower_expr(&assignment.value, cx)?;
                    exprs.push(((i + 1).to_string(), value));
                }
                BindingsOp::Project(logical::Project { exprs })
            }
        };
        ops.push(self.plan.add_operator(projection));
        ops.push(self.plan.add_operator(BindingsOp::Sink));
        for pair in ops.windows(2) {
            self.plan.add_flow(pair[0], pair[1]);
        }
        Ok(())
    }

    /// Lowers `query` into the current plan; returns the operator producing its result.
    fn lower_query(&mut self, query: &Query, outer: Option<&Scope<'_>>) -> Result<OpId> {
        let order_by = query.order_by.as_deref().map(|o| &o.node);
        let limit_offset = query.limit_offset.as_deref().map(|l| &l.node);
        if let QuerySet::Select(select) = &query.set.node {
            return self.lower_select(&select.node, order_by, limit_offset, outer);
        }

        if order_by.is_none() && limit_offset.is_none() {
            return self.lower_query_set(&query.set.node, outer);
        }
        self.lower_ordered_query_set(&query.set.node, order_by, limit_offset, outer)
    }

    /// Lowers ORDER BY / LIMIT over a set operation (or other non-SELECT query). Its rows
    /// have no binding name, so its result is scanned as `$__set`, and ORDER BY / LIMIT resolve
    /// against that binding: `(A UNION B) ORDER BY a` is lowered like
    /// `SELECT VALUE $__set FROM (A UNION B) AS $__set ORDER BY $__set.a`.
    fn lower_ordered_query_set(
        &mut self,
        set: &QuerySet,
        order_by: Option<&OrderByExpr>,
        limit_offset: Option<&LimitOffsetClause>,
        outer: Option<&Scope<'_>>,
    ) -> Result<OpId> {
        let outer_plan = std::mem::take(&mut self.plan);
        let result = self.lower_query_set(set, outer);
        let set_plan = std::mem::replace(&mut self.plan, outer_plan);
        result?;

        let name = SymbolPrimitive {
            value: "$__set".to_string(),
            case: CaseSensitivity::CaseInsensitive,
        };
        let mut ops = vec![self.plan.add_operator(BindingsOp::Scan(logical::Scan {
            expr: ValueExpr::SubQueryExpr(logical::SubQueryExpr { plan: set_plan }),
            as_key: name.value.clone(),
            at_key: None,
        }))];
        let row = ValueExpr::VarRef(symprim_to_binding(&name)?, VarRefType::Local);
        let mut scope = Scope::new(outer);
        scope.bind(name, true, BindingKind::FromAs);

        if let Some(order_by) = order_by {
            let op = self.lower_order_by(order_by, Cx::new(&scope, Clause::OrderBy))?;
            ops.push(self.plan.add_operator(op));
        }
        if let Some(limit_offset) = limit_offset {
            let op = self.lower_limit_offset(limit_offset, Cx::new(&scope, Clause::Limit))?;
            ops.push(self.plan.add_operator(op));
        }
        ops.push(
            self.plan
                .add_operator(BindingsOp::ProjectValue(logical::ProjectValue {
                    expr: row,
                })),
        );
        for pair in ops.windows(2) {
            self.plan.add_flow(pair[0], pair[1]);
        }
        Ok(*ops.last().expect("a ProjectValue"))
    }

    /// Lowers a set operation or an expression query (anything but a SELECT).
    fn lower_query_set(&mut self, set: &QuerySet, outer: Option<&Scope<'_>>) -> Result<OpId> {
        match set {
            QuerySet::BagOp(bag_op) => self.lower_bag_op(&bag_op.node, outer),
            QuerySet::Expr(expr) => {
                let scope = Scope::new(outer);
                let expr = self.lower_collection(expr, Cx::new(&scope, Clause::Value))?;
                Ok(self
                    .plan
                    .add_operator(BindingsOp::ExprQuery(logical::ExprQuery { expr })))
            }
            QuerySet::Values(_) => Err(nyi("QuerySet::Values")),
            QuerySet::Table(_) => Err(nyi("QuerySet::Table")),
            _ => Err(nyi("Unsupported query set")),
        }
    }

    /// Lowers a set operation. A chain such as `a UNION b UNION c` nests to the left, so its
    /// left operands are lowered in a loop, as in [`Self::lower_bin_op`].
    fn lower_bag_op(&mut self, bag_op: &BagOpExpr, outer: Option<&Scope<'_>>) -> Result<OpId> {
        let (mut first, mut chain) = (&bag_op.lhs.node, vec![bag_op]);
        while let (QuerySet::BagOp(lhs), None, None) =
            (&first.set.node, &first.order_by, &first.limit_offset)
        {
            chain.push(&lhs.node);
            first = &lhs.node.lhs.node;
        }
        let mut lhs = self.lower_query(first, outer)?;
        while let Some(bag_op) = chain.pop() {
            // Lowering does not check that the two sides' schemas are compatible
            // (`SELECT 1 UNION SELECT DATE '2024-01-01'` is planned and evaluated); the
            // partiql-tests case `set op static analysis UNION INT and DATE` expects it to
            // fail when planned.
            let rhs = self.lower_query(&bag_op.rhs.node, outer)?;
            let op = match bag_op.bag_op {
                BagOperator::Union => logical::BagOperator::Union,
                BagOperator::Except => logical::BagOperator::Except,
                BagOperator::Intersect => logical::BagOperator::Intersect,
                BagOperator::OuterUnion => logical::BagOperator::OuterUnion,
                BagOperator::OuterExcept => logical::BagOperator::OuterExcept,
                BagOperator::OuterIntersect => logical::BagOperator::OuterIntersect,
                _ => return Err(nyi("Unsupported bag operator")),
            };
            let setq = match bag_op.setq {
                Some(SetQuantifier::All) => logical::SetQuantifier::All,
                Some(SetQuantifier::Distinct) | None => logical::SetQuantifier::Distinct,
                Some(_) => return Err(nyi("Unsupported set quantifier")),
            };
            let id = self
                .plan
                .add_operator(BindingsOp::BagOp(logical::BagOp { bag_op: op, setq }));
            self.plan.add_flow_with_branch_num(lhs, id, 0);
            self.plan.add_flow_with_branch_num(rhs, id, 1);
            lhs = id;
        }
        Ok(lhs)
    }

    /// Lowers a SELECT query, clause by clause in scoping order.
    fn lower_select(
        &mut self,
        select: &Select,
        order_by: Option<&OrderByExpr>,
        limit_offset: Option<&LimitOffsetClause>,
        outer: Option<&Scope<'_>>,
    ) -> Result<OpId> {
        if select.having.is_some() && select.group_by.is_none() {
            return Err(AstTransformError::HavingWithoutGroupBy);
        }
        if select.exclude.is_some() {
            return Err(nyi("EXCLUDE"));
        }
        if select.from_let.is_some() {
            return Err(nyi("LET"));
        }

        let outer_aggs = std::mem::take(&mut self.aggs);
        let mut clauses = Box::default();
        self.lower_select_clauses(select, order_by, limit_offset, outer, &mut clauses)?;
        let aggregate_exprs = std::mem::replace(&mut self.aggs, outer_aggs);
        Ok(self.add_select_operators(select, *clauses, aggregate_exprs))
    }

    /// Lowers the clauses of a SELECT query into `clauses`, on the heap: a subquery in a clause
    /// lowers inside this call, once per level of nesting.
    fn lower_select_clauses(
        &mut self,
        select: &Select,
        order_by: Option<&OrderByExpr>,
        limit_offset: Option<&LimitOffsetClause>,
        outer: Option<&Scope<'_>>,
        clauses: &mut SelectClauses,
    ) -> Result<()> {
        let mut scope = Scope::new(outer);

        // FROM binds its items' names into `scope`.
        let mut project_all_mode = ProjectAllMode::default();
        if let Some(from) = &select.from {
            let outer = std::mem::take(&mut self.from_names);
            let (op, mode) = self.lower_from_source(&from.node.source, &mut scope)?;
            self.from_names = outer;
            clauses.ops.push(op);
            project_all_mode = mode;
        }

        if let Some(where_clause) = &select.where_clause {
            let cx = Cx::new(&scope, Clause::Where);
            let op = self.lower_filter(&where_clause.node.expr, cx)?;
            clauses.ops.push(op);
        }

        self.lower_clauses_after_where(
            select,
            order_by,
            limit_offset,
            &mut scope,
            project_all_mode,
            clauses,
        )
    }

    /// Apart from [`Self::lower_select_clauses`], so that a query nested in FROM or WHERE does
    /// not hold what these clauses need.
    fn lower_clauses_after_where(
        &mut self,
        select: &Select,
        order_by: Option<&OrderByExpr>,
        limit_offset: Option<&LimitOffsetClause>,
        scope: &mut Scope<'_>,
        project_all_mode: ProjectAllMode,
        clauses: &mut SelectClauses,
    ) -> Result<()> {
        // GROUP BY binds its keys and `GROUP AS` name into `scope`.
        // Aggregate arguments see the names from before GROUP BY.
        let pre_group = scope.prefix(scope.len());
        self.lower_group_and_having(select, scope, &pre_group, clauses)?;

        let items = clauses.group_by.as_ref().map_or(&[][..], |g| &g.items);
        let cx = Cx::new(scope, Clause::Select).aggregates_over(&pre_group);
        let projection =
            self.lower_projection(&select.project.node, items, cx, project_all_mode)?;
        let projection = clauses.projection.insert(projection);

        if let Some(order_by) = order_by {
            let select_aliases = match &*projection {
                BindingsOp::Project(project) => project.exprs.as_slice(),
                _ => &[],
            };
            let cx = Cx {
                select_aliases: Some(select_aliases),
                ..Cx::new(scope, Clause::OrderBy).aggregates_over(&pre_group)
            };
            clauses.order_by = Some(self.lower_order_by(order_by, cx)?);
        }
        if let Some(limit_offset) = limit_offset {
            let cx = Cx::new(scope, Clause::Limit);
            clauses.limit_offset = Some(self.lower_limit_offset(limit_offset, cx)?);
        }
        if let (Some(group_by), Some(keys)) = (&mut clauses.group_by, scope.keys.take()) {
            let is_star = matches!(select.project.node.kind, ProjectionKind::ProjectStar);
            if is_star && keys.has_second_names() {
                return Err(nyi(
                    "SELECT * where a subquery reads a GROUP BY key and binds its name",
                ));
            }
            group_by.keys = keys;
        }
        Ok(())
    }

    fn lower_group_and_having(
        &mut self,
        select: &Select,
        scope: &mut Scope<'_>,
        pre_group: &Scope<'_>,
        clauses: &mut SelectClauses,
    ) -> Result<()> {
        if let Some(group_by) = &select.group_by {
            clauses.group_by = Some(self.lower_group_by(&group_by.node, select, scope)?);
        }

        if let Some(having) = &select.having {
            let cx = Cx::new(scope, Clause::Having).aggregates_over(pre_group);
            clauses.having = Some(self.lower_expr(&having.node.expr, cx)?);
        }
        Ok(())
    }

    fn lower_filter(&mut self, expr: &Expr, cx: Cx<'_>) -> Result<OpId> {
        let expr = self.lower_expr(expr, cx)?;
        Ok(self
            .plan
            .add_operator(BindingsOp::Filter(logical::Filter { expr })))
    }

    /// Adds the operators of a SELECT query after its WHERE to the plan, in evaluation order,
    /// and links them all. Returns the last one.
    fn add_select_operators(
        &mut self,
        select: &Select,
        clauses: SelectClauses,
        aggregate_exprs: Vec<AggregateExpression>,
    ) -> OpId {
        let SelectClauses {
            mut ops,
            group_by,
            having,
            projection,
            order_by,
            limit_offset,
        } = clauses;

        // The GROUP BY operator is built last, once every clause has added its aggregates.
        // Aggregates without a GROUP BY group the whole input into one group, keyed on
        // nothing: it is a group even when the input is empty (`COUNT(*)` of no rows is 0).
        let group_by = match group_by {
            Some(group_by) => Some(group_by.into_op(aggregate_exprs)),
            None if !aggregate_exprs.is_empty() => Some(BindingsOp::GroupBy(logical::GroupBy {
                strategy: logical::GroupingStrategy::GroupFull,
                exprs: FxHashMap::default(),
                aggregate_exprs,
                group_as_alias: None,
                group_as_names: vec![],
            })),
            None => None,
        };

        // DISTINCT removes duplicates before LIMIT and OFFSET count rows, so it is below them;
        // it needs the projected rows, while ORDER BY may read what the projection drops
        let distinct = matches!(select.project.node.setq, Some(SetQuantifier::Distinct));
        let (limit_before_projection, limit_after_distinct) = match distinct {
            true => (None, limit_offset),
            false => (limit_offset, None),
        };
        let rest = [
            group_by,
            having.map(|expr| BindingsOp::Having(logical::Having { expr })),
            order_by,
            limit_before_projection,
            projection,
            distinct.then_some(BindingsOp::Distinct),
            limit_after_distinct,
        ];
        for op in rest.into_iter().flatten() {
            ops.push(self.plan.add_operator(op));
        }
        for pair in ops.windows(2) {
            self.plan.add_flow(pair[0], pair[1]);
        }
        *ops.last().expect("a SELECT has a projection")
    }

    /// Lowers a FROM source, binding each item's names into `scope` right after lowering its
    /// source expression. Returns the operator and the `SELECT *` mode of its last item.
    fn lower_from_source(
        &mut self,
        source: &FromSource,
        scope: &mut Scope<'_>,
    ) -> Result<(OpId, ProjectAllMode)> {
        match source {
            FromSource::FromLet(from_let) => self.lower_from_let(&from_let.node, scope),
            FromSource::Join(join) => self.lower_join(&join.node, scope),
            _ => Err(nyi("Unsupported FROM source")),
        }
    }

    fn lower_from_let(
        &mut self,
        from_let: &FromLet,
        scope: &mut Scope<'_>,
    ) -> Result<(OpId, ProjectAllMode)> {
        let expr = self.lower_from_expr(from_let, scope)?;
        self.scan_from_let(from_let, expr, scope)
    }

    fn lower_from_expr(&mut self, from_let: &FromLet, scope: &Scope<'_>) -> Result<ValueExpr> {
        // The source sees the items before this one, not this item's own names.
        match (&from_let.kind, &*from_let.expr) {
            (FromLetKind::GraphTable, Expr::GraphMatch(graph_match)) => self.lower_graph_match(
                &graph_match.node,
                Cx::new(scope, Clause::From),
                GraphForm::GraphTable,
            ),
            (FromLetKind::GraphTable, _) => Err(AstTransformError::IllegalState(
                "GRAPH_TABLE over an expression that is not a graph match".into(),
            )),
            (_, expr) => self.lower_collection(expr, Cx::new(scope, Clause::From)),
        }
    }

    /// Adds the scan of a FROM item, whose source is lowered, and binds its names.
    fn scan_from_let(
        &mut self,
        from_let: &FromLet,
        expr: ValueExpr,
        scope: &mut Scope<'_>,
    ) -> Result<(OpId, ProjectAllMode)> {
        let (as_key, generated) = match from_let.as_alias.clone().or_else(|| infer_id(&expr)) {
            Some(name) => (name, false),
            None => (self.fresh_name(BindingKind::FromAs), true),
        };
        let attributes = match &expr {
            ValueExpr::GraphMatch(graph_match) => match &graph_match.output {
                GraphMatchOutput::Payloads => Some(graph_match.variables.clone()),
                GraphMatchOutput::Columns(columns) => {
                    Some(columns.iter().map(|c| c.name.clone()).collect())
                }
                _ => None,
            },
            _ => None,
        };
        let as_row_name = self.row_name(&as_key);
        let at = from_let.at_alias.as_ref();
        let at_row_name = at.and_then(|at| self.row_name(at));
        let scan = |expr| logical::Scan {
            expr,
            as_key: as_row_name.as_ref().unwrap_or(&as_key.value).clone(),
            at_key: at.map(|at| at_row_name.as_ref().unwrap_or(&at.value).clone()),
        };
        // `UNPIVOT` of a value lowering knows has type JSON is a compile error, as in PLK 1.9.0
        // (`PlanTyper.kt:689-695`): the RFC doesn't specify it.
        let expr = if from_let.kind == FromLetKind::Unpivot && json::is_known_json(&expr) {
            self.errors
                .push(json::refuse_known_json("UNPIVOT", feature::UNPIVOT));
            ValueExpr::Lit(Box::new(logical::Lit::Missing))
        } else {
            expr
        };
        let (op, mode) = match from_let.kind {
            FromLetKind::Scan | FromLetKind::GraphTable => {
                (BindingsOp::Scan(scan(expr)), ProjectAllMode::Unwrap)
            }
            FromLetKind::Unpivot => {
                let logical::Scan {
                    expr,
                    as_key,
                    at_key,
                } = scan(expr);
                (
                    BindingsOp::Unpivot(logical::Unpivot {
                        expr,
                        as_key,
                        at_key,
                    }),
                    ProjectAllMode::PassThrough,
                )
            }
            _ => return Err(nyi("Unsupported FROM kind")),
        };
        let id = self.plan.add_operator(op);

        let kind = BindingKind::FromAs;
        scope.bind_from(as_key, generated, kind, as_row_name, attributes);
        if let Some(at) = at {
            scope.bind_from(at.clone(), false, BindingKind::FromAt, at_row_name, None);
        }
        Ok((id, mode))
    }

    /// The name in a row for the FROM variable `name`, if a variable before it in the FROM has the name.
    /// Each one is a value of its own, though the name then finds neither ([`Scope::variable`]).
    fn row_name(&mut self, name: &SymbolPrimitive) -> Option<String> {
        if self.from_names.contains(&name.value) {
            return Some(self.fresh_name(BindingKind::FromAs).value);
        }
        self.from_names.push(name.value.clone());
        None
    }

    fn lower_join(&mut self, join: &Join, scope: &mut Scope<'_>) -> Result<(OpId, ProjectAllMode)> {
        let kind = match join.kind {
            JoinKind::Inner => logical::JoinKind::Inner,
            JoinKind::Left => logical::JoinKind::Left,
            JoinKind::Right => logical::JoinKind::Right,
            JoinKind::Full => logical::JoinKind::Full,
            JoinKind::Cross => logical::JoinKind::Cross,
            _ => return Err(nyi("Unsupported join kind")),
        };

        let before_left = scope.len();
        let (lid, _) = self.lower_from_source(&join.left, scope)?;
        // INNER, LEFT and CROSS (and comma) joins are lateral: the right side sees the left
        // side's names. RIGHT and FULL joins are not.
        let (rid, mode) = match join.kind {
            JoinKind::Right | JoinKind::Full => {
                let mut right_scope = scope.prefix(before_left);
                let right = self.lower_from_source(&join.right, &mut right_scope)?;
                scope.bind_all(&right_scope, before_left);
                right
            }
            _ => self.lower_from_source(&join.right, scope)?,
        };

        let on = match join.predicate.as_ref().map(|spec| &spec.node) {
            Some(JoinSpec::On(expr)) => Some(self.lower_expr(expr, Cx::new(scope, Clause::On))?),
            Some(JoinSpec::Using(_)) => return Err(nyi("JoinSpec::Using")),
            Some(JoinSpec::Natural) => return Err(nyi("JoinSpec::Natural")),
            Some(_) => return Err(nyi("Unsupported join specification")),
            None => None,
        };

        let operator = |id| Box::new(self.plan.operator(id).expect("operator").clone());
        let op = BindingsOp::Join(logical::Join {
            kind,
            left: operator(lid),
            right: operator(rid),
            on,
        });
        let id = self.plan.add_operator(op);
        self.plan.add_flow_with_branch_num(lid, id, 0);
        self.plan.add_flow_with_branch_num(rid, id, 1);
        Ok((id, mode))
    }

    /// Lowers the GROUP BY keys and binds them (and `GROUP AS`) into `scope`. The operator is
    /// built by [`GroupBy::into_op`] once all aggregates are known.
    fn lower_group_by(
        &mut self,
        group_by: &GroupByExpr,
        select: &Select,
        scope: &mut Scope<'_>,
    ) -> Result<GroupBy> {
        let strategy = match group_by.strategy {
            None | Some(GroupingStrategy::GroupFull) => logical::GroupingStrategy::GroupFull,
            Some(GroupingStrategy::GroupPartial) => logical::GroupingStrategy::GroupPartial,
            Some(_) => return Err(nyi("Unsupported grouping strategy")),
        };

        // Keys see the FROM names but not each other. A key is a single value (spec section 9.1).
        let pre_group = scope.prefix(scope.len());
        let key_cx = Cx::new(&pre_group, Clause::GroupBy);
        let keys: Vec<_> = group_by.keys.iter().map(|key| &key.node).collect();
        let mut columns = vec![];
        let mut names = vec![];
        let mut named: Vec<Option<NamedItem<'_>>> = vec![];
        // What each key is as a whole, which only a key with the name of another one needs
        let mut sources: Vec<OnceCell<Option<Source>>> = vec![];
        let mut exprs = vec![];
        // The binding of each key, by its index in `scope`
        let mut bound: Vec<usize> = vec![];
        for key in &keys {
            let item = self.named_item(select, key, &key_cx)?;
            let expr = match item {
                Some(item) if item.same_column => item.expr,
                _ => &key.expr,
            };
            // A key that is an alias may be no column, so its error can wait
            columns.push(self.recorded(|this| this.lower_expr(expr, key_cx)));
            named.push(item);
            let name = key.as_alias.clone().or_else(|| infer_alias(&key.expr));
            let generated = name.is_none();
            let name = name.unwrap_or_else(|| self.fresh_name(BindingKind::GroupKey));
            // `a` is one value after `GROUP BY t.a, t.a` and `GROUP BY t.a, t.A`
            let this = names.len();
            exprs.push(expr);
            sources.push(OnceCell::new());
            let earlier = (0..this).find(|&i| {
                let is_same = || match (&columns[i], &columns[this], &named[i], &named[this]) {
                    ((Ok(a), _), (Ok(b), _), ..) => {
                        let source = |i: usize| {
                            let column = || self.column(exprs[i], &key_cx).ok().flatten();
                            sources[i].get_or_init(column).as_ref()
                        };
                        a == b
                            || source(i)
                                .is_some_and(|a| source(this).is_some_and(|b| a.is_written_as(b)))
                    }
                    (_, _, Some(a), Some(b)) => a.index == b.index,
                    _ => false,
                };
                unicase::eq(&names[i], &name.value) && is_same()
            });
            bound.push(match earlier {
                Some(i) => {
                    scope.add_spelling(bound[i], name.clone());
                    bound[i]
                }
                None => {
                    scope.bind(name.clone(), generated, BindingKind::GroupKey);
                    scope.len() - 1
                }
            });
            names.push(name.value);
        }
        if let Some(group_as) = &group_by.group_as_alias {
            scope.bind(group_as.clone(), false, BindingKind::GroupAs);
        }
        // Each key is a value of its own (SQL:2023, 7.13), so the `u.a` of `GROUP BY t.a, u.a` has
        // another name in the row
        let group_as = group_by.group_as_alias.iter();
        // The binding that has each name in the row, and the names of the other keys
        let mut used: FxHashMap<String, usize> = group_as
            .map(|name| (name.value.clone(), scope.len() - 1))
            .collect();
        let mut renamed: Vec<(usize, String, String)> = vec![];
        for (name, &at) in names.iter_mut().zip(&bound) {
            if *used.entry(name.clone()).or_insert(at) == at {
                continue;
            }
            // A repeated key has one name in the row
            let known = renamed.iter().find(|(b, old, _)| *b == at && old == name);
            let row = match known {
                Some((_, _, row)) => row.clone(),
                // A key without a name can be read as `_1`, but not this one, so it is no name that
                // the statement reads
                None => self.fresh_name(BindingKind::FromAs).value,
            };
            renamed.push((at, replace(name, row.clone()), row));
        }

        // The scope after GROUP BY if no key is an alias
        let mut group_keys = GroupKeys::default();
        for ((column, reads), name) in columns.iter().zip(&names) {
            if let Ok(column) = column {
                group_keys.push(name.clone(), column.clone(), reads.clone());
            }
        }
        scope.keys = Some(Rc::new(group_keys));
        let mut trials = FxHashMap::default();
        for (key, item) in keys.iter().zip(&named) {
            let Some(item) = item else {
                continue;
            };
            if let Entry::Vacant(trial) = trials.entry(item.index) {
                trial.insert(self.needs_alias(select, key, item, &pre_group, scope)?);
            }
        }
        // Once one alias is needed, the query is not SQL, so every key that names an item is an alias
        let use_aliases = trials
            .values()
            .any(|trial| trial.needs_alias && !trial.has_aggregate);

        let mut group_keys = GroupKeys::default();
        let mut items: Vec<(usize, String)> = vec![];
        for (((column, reads), name), item) in columns.into_iter().zip(names).zip(named) {
            let item = item.filter(|item| use_aliases && !trials[&item.index].has_aggregate);
            let Some(item) = item else {
                self.add_reads(reads.iter().cloned());
                group_keys.push(name, column?, reads);
                continue;
            };
            // `GROUP BY x, x` groups by one key
            if items.iter().any(|(index, _)| *index == item.index) {
                continue;
            }
            items.push((item.index, name.clone()));
            if !self.trial {
                let (key, reads) = self.recorded(|this| this.lower_expr(item.expr, key_cx));
                self.add_reads(reads.iter().cloned());
                group_keys.push(name, key?, reads);
            }
        }
        if self.trial {
            // What the items read is known, so they need no second lowering
            for (index, trial) in trials {
                self.add_reads(trial.reads);
                if items.iter().all(|(known, _)| *known != index) {
                    items.push((index, String::new()));
                }
            }
        }
        scope.keys = Some(Rc::new(group_keys));
        for (key, &at) in keys.iter().zip(&bound) {
            scope.write_shared(at, || key.to_pretty_string(80).unwrap_or_default());
        }
        if let Some(name) = &group_by.group_as_alias {
            scope.write_shared(scope.len() - 1, || {
                format!("GROUP AS {}", name.to_pretty_string(80).unwrap_or_default())
            });
        }
        Ok(GroupBy {
            strategy,
            keys: Rc::default(),
            items,
            group_as_alias: group_by.group_as_alias.as_ref().map(|a| a.value.clone()),
            group_as_names: scope.renamed_variables(),
        })
    }

    fn lower_projection(
        &mut self,
        projection: &Projection,
        grouped: &[(usize, String)],
        cx: Cx<'_>,
        project_all_mode: ProjectAllMode,
    ) -> Result<BindingsOp> {
        let op = match &projection.kind {
            ProjectionKind::ProjectStar => BindingsOp::ProjectAll(project_all_mode),
            ProjectionKind::ProjectList(items) => self.lower_project_list(items, grouped, cx)?,
            ProjectionKind::ProjectPivot(pivot) => BindingsOp::Pivot(logical::Pivot {
                key: self.lower_expr(&pivot.key, cx)?,
                value: self.lower_expr(&pivot.value, cx)?,
            }),
            ProjectionKind::ProjectValue(expr) => BindingsOp::ProjectValue(logical::ProjectValue {
                expr: self.lower_expr(expr, cx)?,
            }),
            _ => return Err(nyi("Unsupported projection kind")),
        };
        Ok(op)
    }

    /// `grouped` has the items that a GROUP BY key names ([`GroupBy::items`]), each with the name of
    /// its key: such an item reads the key.
    fn lower_project_list(
        &mut self,
        items: &[ast::AstNode<ProjectItem>],
        grouped: &[(usize, String)],
        cx: Cx<'_>,
    ) -> Result<BindingsOp> {
        let mut exprs = Vec::with_capacity(items.len());
        let mut unnamed = 0;
        for (i, item) in items.iter().enumerate() {
            let ProjectItem::ProjectExpr(item) = &item.node else {
                return Err(nyi("SELECT <expr>.*"));
            };
            let expr = match grouped.iter().find(|(grouped, _)| *grouped == i) {
                Some((_, key)) => key_ref(key),
                None => self.lower_select_item(&item.expr, cx)?,
            };
            let alias = item
                .as_alias
                .clone()
                .or_else(|| infer_alias(&item.expr))
                .map_or_else(
                    // Items without a name are `_1`, `_2`, ... Items with a name don't count, as in
                    // `select_item_counter` of partiql-irgen.
                    || {
                        unnamed += 1;
                        format!("_{unnamed}")
                    },
                    |alias| alias.value,
                );
            exprs.push((alias, expr));
        }
        Ok(BindingsOp::Project(logical::Project { exprs }))
    }

    /// Lowers a SELECT-list item, a single-value context (spec section 9.1).
    fn lower_select_item(&mut self, item: &Expr, cx: Cx<'_>) -> Result<ValueExpr> {
        match item {
            // `SELECT x.*` parses as a path with one `.*` step. On a value lowering knows has
            // type JSON it is a compile error, as in PLK 1.9.0 (`PlanTyper.kt:1931`). Any other
            // `x.*` has no lowering yet.
            Expr::Path(path) if matches!(path.node.steps.as_slice(), [PathStep::PathUnpivot]) => {
                let root = self.lower_expr(&path.node.root, cx)?;
                if !json::is_known_json(&root) {
                    return Err(nyi("PathStep::PathUnpivot"));
                }
                self.errors
                    .push(json::refuse_known_json("SELECT x.*", feature::SELECT_STAR));
                Ok(ValueExpr::Lit(Box::new(logical::Lit::Missing)))
            }
            expr => self.lower_expr(expr, cx),
        }
    }

    /// Lowers a sort key. A key that is one name and a
    /// SELECT alias stands for the projected expression, even where a variable or a GROUP BY key
    /// has that name: `SELECT e AS a ... ORDER BY a` is `ORDER BY e` (spec, "Use of `SELECT`
    /// variables in `ORDER BY`"). `@a` names the variable or key `a`, if there is one.
    fn lower_sort_key(&mut self, key: &Expr, cx: Cx<'_>) -> Result<ValueExpr> {
        if let Expr::VarRef(var) = key {
            if var.node.qualifier == ScopeQualifier::Unqualified {
                if let Some(expr) = cx.select_alias(&var.node.name) {
                    return self.copy_select_item(expr);
                }
            }
        }
        self.lower_expr(key, cx)
    }

    fn lower_order_by(&mut self, order_by: &OrderByExpr, cx: Cx<'_>) -> Result<BindingsOp> {
        let mut specs = Vec::with_capacity(order_by.sort_specs.len());
        for spec in &order_by.sort_specs {
            let spec = &spec.node;
            let expr = self.lower_sort_key(&spec.expr, cx)?;
            let order = match spec.ordering_spec.as_ref().unwrap_or(&OrderingSpec::Asc) {
                OrderingSpec::Asc => SortSpecOrder::Asc,
                OrderingSpec::Desc => SortSpecOrder::Desc,
                _ => return Err(nyi("Unsupported sort order")),
            };
            let null_order = match (&spec.null_ordering_spec, &order) {
                (Some(NullOrderingSpec::First), _) | (None, SortSpecOrder::Desc) => {
                    logical::SortSpecNullOrder::First
                }
                (Some(NullOrderingSpec::Last), _) | (None, SortSpecOrder::Asc) => {
                    logical::SortSpecNullOrder::Last
                }
                _ => return Err(nyi("Unsupported null ordering")),
            };
            specs.push(logical::SortSpec {
                expr,
                order,
                null_order,
            });
        }
        Ok(BindingsOp::OrderBy(logical::OrderBy { specs }))
    }

    fn lower_limit_offset(
        &mut self,
        limit_offset: &LimitOffsetClause,
        cx: Cx<'_>,
    ) -> Result<BindingsOp> {
        let limit = match &limit_offset.limit {
            Some(limit) => Some(self.lower_expr(limit, cx)?),
            None => None,
        };
        let offset = match &limit_offset.offset {
            Some(offset) => Some(self.lower_expr(offset, cx)?),
            None => None,
        };
        Ok(BindingsOp::LimitOffset(logical::LimitOffset {
            limit,
            offset,
        }))
    }

    /// Lowers `query` into a plan of its own, as a value. `scope` is its enclosing scope.
    fn lower_subquery(&mut self, query: &Query, scope: &Scope<'_>) -> Result<ValueExpr> {
        let outer_plan = std::mem::take(&mut self.plan);
        let result = self.lower_query(query, Some(scope));
        let plan = std::mem::replace(&mut self.plan, outer_plan);
        result?;
        Ok(ValueExpr::SubQueryExpr(logical::SubQueryExpr { plan }))
    }

    /// A name `_1`, `_2`, ... for a binding the query does not name, other than the names that the
    /// statement binds. For a FROM item, it is not a name that the statement reads either, so `_1` is
    /// still a column. A GROUP BY key can be read by its generated name, as in partiql-lang-kotlin.
    fn fresh_name(&mut self, kind: BindingKind) -> SymbolPrimitive {
        let NumberedNames { bound, read } = &self.numbered_names;
        loop {
            self.fresh_ids += 1;
            let id = &self.fresh_ids;
            if !bound.contains(id) && (kind == BindingKind::GroupKey || !read.contains(id)) {
                break;
            }
        }
        SymbolPrimitive {
            value: format!("_{}", self.fresh_ids),
            case: CaseSensitivity::CaseInsensitive,
        }
    }

    fn fresh_agg_name(&mut self) -> String {
        self.agg_ids += 1;
        format!("$__agg_{}", self.agg_ids)
    }
}

/// The lowered clauses of a SELECT query.
#[derive(Default)]
struct SelectClauses {
    /// The operators of FROM and WHERE, already in the plan, in evaluation order.
    ops: Vec<OpId>,
    group_by: Option<GroupBy>,
    having: Option<ValueExpr>,
    projection: Option<BindingsOp>,
    order_by: Option<BindingsOp>,
    limit_offset: Option<BindingsOp>,
}

/// A lowered GROUP BY, waiting for the query's aggregates.
struct GroupBy {
    strategy: logical::GroupingStrategy,
    /// Set after the last clause that reads them in its [`Scope`].
    keys: Rc<GroupKeys>,
    /// The SELECT items that a key names, by index, each with the name of that key.
    items: Vec<(usize, String)>,
    group_as_alias: Option<String>,
    group_as_names: Vec<logical::GroupAsName>,
}

impl GroupBy {
    fn into_op(self, aggregate_exprs: Vec<AggregateExpression>) -> BindingsOp {
        BindingsOp::GroupBy(logical::GroupBy {
            strategy: self.strategy,
            exprs: Rc::unwrap_or_clone(self.keys).into_exprs().collect(),
            aggregate_exprs,
            group_as_alias: self.group_as_alias,
            group_as_names: self.group_as_names,
        })
    }
}

fn nyi(what: &str) -> AstTransformError {
    AstTransformError::NotYetImplemented(what.to_string())
}

/// Convert a `SymbolPrimitive` into a `BindingsName`
pub(crate) fn symprim_to_binding(sym: &SymbolPrimitive) -> Result<BindingsName<'static>> {
    Ok(match sym.case {
        CaseSensitivity::CaseSensitive => {
            BindingsName::CaseSensitive(Cow::Owned(sym.value.clone()))
        }
        CaseSensitivity::CaseInsensitive => {
            BindingsName::CaseInsensitive(Cow::Owned(sym.value.clone()))
        }
        _ => return Err(nyi("case sensitivity")),
    })
}

/// The name a SELECT-list item or GROUP BY key without `AS` gets from its expression:
/// `a` for `a`, `e` for `b.c.d.e`. A step in brackets gives none.
///
/// TODO: partiql-lang-kotlin names `t['a']` `a`.
fn infer_alias(expr: &Expr) -> Option<SymbolPrimitive> {
    match expr {
        Expr::VarRef(var) => Some(var.node.name.clone()),
        Expr::Path(path) => match path.node.steps.last() {
            Some(ast::PathStep::PathProject(step)) => infer_alias(&step.index),
            _ => None,
        },
        _ => None,
    }
}

/// The name a FROM item without `AS` gets from its lowered source: `t` for `FROM t`, `c`
/// for `FROM a.b.c`.
fn infer_id(expr: &ValueExpr) -> Option<SymbolPrimitive> {
    let symbol = |name: &BindingsName<'_>| match name {
        BindingsName::CaseInsensitive(s) => Some(SymbolPrimitive {
            value: s.to_string(),
            case: CaseSensitivity::CaseInsensitive,
        }),
        BindingsName::CaseSensitive(s) => Some(SymbolPrimitive {
            value: s.to_string(),
            case: CaseSensitivity::CaseSensitive,
        }),
        _ => None,
    };
    match expr {
        ValueExpr::VarRef(name, _) => symbol(name),
        ValueExpr::DBRef(db_ref) => db_ref.path.last().and_then(symbol),
        ValueExpr::Path(_root, steps) => match steps.last() {
            Some(PathComponent::Key(name)) => symbol(name),
            _ => None,
        },
        ValueExpr::DynamicLookup(lookups) => lookups.first().and_then(infer_id),
        _ => None,
    }
}
