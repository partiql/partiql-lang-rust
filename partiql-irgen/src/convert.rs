//! Conversion of the AST into the untyped plan ([`crate::internal`]).
//!
//! A query block becomes a pipeline of relational operators (FROM and its joins, WHERE, the
//! aggregation, HAVING, ORDER BY, OFFSET, LIMIT, the projection, DISTINCT) under a
//! `SELECT VALUE`: a SELECT list is the `SELECT VALUE` of a struct of its items, and `SELECT *`
//! (or an `x.*` item) the `TUPLEUNION` of the structs of its sources. A FROM source without an
//! alias is named by its binder, else `_n` for the n-th such source of its query block
//! (counting from 0, across the sides of its joins).
//! Operators, predicates and calls become calls of routines (see [`calls`]). Constructs the
//! typer does not handle yet are reported as [`ProblemCode::NotImplemented`] and become error
//! nodes.

mod calls;
mod datetime;
mod interval;
mod types;

use partiql_ast::ast;
use std::collections::HashSet;

use partiql_catalog::typed::{IdentPart, Identifier};
use partiql_common::node::NodeId;
use partiql_common::syntax::metadata::LocationMap;
use partiql_value::Value;
use rust_decimal::Decimal;

use crate::internal::{
    self, AggCall, CollKind, ExcludePath, ExcludeStep, JoinKind, LitType, Rel, RelOp, Rex, SetKind,
    SortKey, TupleUnionArg, VarScope, WindowCall,
};
use crate::normalize::{
    binder, is_session_attribute, select_item_counter, star_operand, StarOperand,
};
use crate::problems::{Problem, ProblemCode};

/// A window function call of a query block, with its window's partitions and sort keys.
type Window = (WindowCall, Vec<Rex>, Vec<SortKey>);

pub(crate) struct Converter<'p> {
    problems: &'p mut Vec<Problem>,
    /// The parser's locations of the statement's nodes, when planned with them: the location of
    /// a problem the reference parser locates.
    locations: Option<&'p LocationMap>,
    /// The nesting of the node being converted, in levels of the plan it becomes.
    depth: usize,
    /// Whether nesting too deep was reported (it is reported once).
    too_deep: bool,
    /// Whether the problem limit was reported (it is reported once).
    limited: bool,
    /// The aggregation calls of the query block being converted, while converting the clauses
    /// whose aggregation calls the block computes (its projection, `HAVING` and `ORDER BY`).
    aggs: Option<Vec<AggCall>>,
    /// While converting a query block: the aggregation calls of the enclosing block, when the
    /// block is in a clause whose calls the enclosing block computes. The enclosing block then
    /// computes the calls of this block's `ORDER BY`, `LIMIT` and `OFFSET` too.
    enclosing_aggs: Option<Vec<AggCall>>,
    /// Whether the node being converted is in an argument of a function call (other than an
    /// aggregation call and the special forms): a query block there does not give the calls of
    /// its `ORDER BY`, `LIMIT` and `OFFSET` to the enclosing block.
    in_call_args: bool,
    /// This block's own aggregation calls, while [`Converter::enclosing`] gives the enclosing
    /// block the calls being converted. A call in a function call's argument there stays this
    /// block's, as the enclosing block does not look into the argument. Its three states:
    /// - `None`: not in [`Converter::enclosing`], so a call goes to `aggs`;
    /// - `Some(None)`: in it, where this block computes no calls (its `LIMIT` and `OFFSET`), so a
    ///   call in a function call's argument is read by name;
    /// - `Some(Some(calls))`: in it, in this block's `ORDER BY`, so such a call is one of `calls`.
    ///
    /// (These are fields, not a pre-pass over the nested clauses, so that each call is still
    /// converted once, where it is written.)
    own_aggs: Option<Option<Vec<AggCall>>>,
    /// The window function calls of the query block being converted, with their windows'
    /// partitions and sort keys, while converting its projection (the only clause whose window
    /// function calls it computes).
    windows: Option<Vec<Window>>,
    /// The window function calls reported as [`ProblemCode::Experimental`] so far: each call in
    /// the text is reported once, also when a copy of a select item converts it again.
    windows_reported: HashSet<NodeId>,
    /// What a window function call is, where [`Converter::windows`] is `None`: the problem it
    /// reports.
    no_windows: &'static str,
    /// The names bound to positions (`AT`) and to unpivoted keys and values by the FROM
    /// sources converted so far in the enclosing query blocks: values that need not be rows.
    non_rows: Vec<String>,
    /// The work done so far that grows faster than the query text (comparing the parts of a
    /// projection with the GROUP BY keys, looking ORDER BY names up among the aliases), in
    /// units of [`crate::MAX_PLAN_SIZE`]. The plan's size starts at it when typing.
    work: usize,
    /// The nodes of the copies made of select items for the ORDER BY names of their aliases.
    /// They count toward [`crate::MAX_PLAN_SIZE`] here, so that none is made past it, and the
    /// plan's size starts at them too: a copy is held untyped and then typed, and typing counts
    /// its typed nodes as it does any other node.
    copied: usize,
    /// Whether the work limit was reported (it is reported once).
    overworked: bool,
}

impl<'p> Converter<'p> {
    pub(crate) fn new(problems: &'p mut Vec<Problem>) -> Self {
        Converter {
            problems,
            locations: None,
            depth: 0,
            too_deep: false,
            limited: false,
            aggs: None,
            enclosing_aggs: None,
            in_call_args: false,
            own_aggs: None,
            windows: None,
            windows_reported: HashSet::new(),
            no_windows: OUTSIDE_THE_PROJECTION,
            non_rows: Vec::new(),
            work: 0,
            copied: 0,
            overworked: false,
        }
    }

    /// The converter, locating problems by the parser's `locations` when given.
    pub(crate) fn located(self, locations: Option<&'p LocationMap>) -> Self {
        Converter { locations, ..self }
    }

    /// The work done so far and the nodes copied, in units of [`crate::MAX_PLAN_SIZE`]: where
    /// typing starts the plan's size.
    pub(crate) fn work(&self) -> usize {
        self.work.saturating_add(self.copied)
    }

    /// The units of [`crate::MAX_PLAN_SIZE`] the work and the copies have left.
    fn remaining(&self) -> usize {
        crate::MAX_PLAN_SIZE.saturating_sub(self.work.saturating_add(self.copied))
    }

    /// Adds `units` to the conversion's work; past [`crate::MAX_PLAN_SIZE`] reports the limit
    /// (once) and returns `false`, and the work is not done.
    fn charge(&mut self, units: usize) -> bool {
        self.work = self.work.saturating_add(units);
        self.within_limit()
    }

    /// Adds `nodes` to the copies made of select items; past [`crate::MAX_PLAN_SIZE`] (with the
    /// work) reports the limit (once) and returns `false`.
    fn charge_copy(&mut self, nodes: usize) -> bool {
        self.copied = self.copied.saturating_add(nodes);
        self.within_limit()
    }

    /// Whether the work and the copies are within [`crate::MAX_PLAN_SIZE`]; reports the limit
    /// (once) when not.
    fn within_limit(&mut self) -> bool {
        if self.work.saturating_add(self.copied) <= crate::MAX_PLAN_SIZE {
            return true;
        }
        if !self.overworked {
            self.overworked = true;
            self.report(Problem::new(
                ProblemCode::LimitExceeded,
                format!(
                    "the query would take too much work to convert (limit: {} units)",
                    crate::MAX_PLAN_SIZE
                ),
            ));
            // The limit is reported once: past the problem limit, problems are then dropped.
            self.limited = true;
        }
        false
    }

    /// Runs `f` `levels` deeper; past [`crate::MAX_NESTING`] reports the nesting (once) and
    /// returns an error node instead, so that neither conversion nor typing (which follows the
    /// converted tree) recurses without bound on deeply nested query text.
    fn nested(&mut self, levels: usize, f: impl FnOnce(&mut Self) -> Rex) -> Rex {
        self.nested_or(levels, f, || Rex::Error)
    }

    /// [`Converter::nested`] for any result: `deep` is the result past the limit.
    fn nested_or<T>(
        &mut self,
        levels: usize,
        f: impl FnOnce(&mut Self) -> T,
        deep: impl FnOnce() -> T,
    ) -> T {
        self.depth += levels;
        let out = if self.depth > crate::MAX_NESTING {
            if !self.too_deep {
                self.too_deep = true;
                self.report(Problem::new(
                    ProblemCode::NestingTooDeep,
                    format!(
                        "the query is nested too deeply to plan (limit: {} plan levels; a query \
                         block takes 4)",
                        crate::MAX_NESTING
                    ),
                ));
            }
            deep()
        } else {
            f(self)
        };
        self.depth -= levels;
        out
    }

    /// Reports `problem`; past [`crate::MAX_PROBLEMS`] problems, reports the limit (once)
    /// instead.
    pub(crate) fn report(&mut self, problem: Problem) {
        if self.problems.len() >= crate::MAX_PROBLEMS {
            if !self.limited {
                self.limited = true;
                self.problems.push(Problem::new(
                    ProblemCode::LimitExceeded,
                    "too many problems: no more are reported",
                ));
            }
            return;
        }
        self.problems.push(problem);
    }

    /// Reports `problem` at the parser's location of the node `id`, when known.
    fn report_at(&mut self, problem: Problem, id: NodeId) {
        let location = self.locations.and_then(|l| l.get(&id)).cloned();
        self.report(match location {
            Some(location) => problem.with_location(location),
            None => problem,
        });
    }

    fn not_implemented(&mut self, what: &str) -> Rex {
        self.report(Problem::new(
            ProblemCode::NotImplemented,
            format!("not implemented yet: {what}"),
        ));
        Rex::Error
    }

    pub(crate) fn statement(&mut self, stmt: &ast::Statement) -> Rex {
        match stmt {
            ast::Statement::Query(q) => match &q.with {
                // The WITH is a level of the plan above the query.
                Some(with) => self.nested(1, |c| c.with(&with.node, &q.query.node)),
                None => self.query(&q.query.node, Position::Top),
            },
            ast::Statement::Ddl(_) | ast::Statement::Dml(_) => {
                self.not_implemented("DDL and DML statements")
            }
            #[allow(unreachable_patterns)]
            _ => self.not_implemented("this statement"),
        }
    }

    /// `WITH name AS (query), .. body`: a `SELECT VALUE` over a `With` of the body's relation and
    /// the elements' queries, as the reference typing results plan it (the typer inlines each
    /// reference to an element). As recorded for reference release 1.6.1 (`TestProvider/000`),
    /// `WITH RECURSIVE` reports [`ProblemCode::FeatureNotSupported`] once and is planned as a
    /// `WITH` (an element does not see itself). Each element with a column list reports it too
    /// and is planned without the list (no record has one; release 1.6.1 ignores it). A later
    /// reference may plan both differently (see [`ProblemCode::FeatureNotSupported`]). Elements
    /// may share a name, which SQL does not allow but the reference typer (release 1.6.1) does
    /// not check, under `WITH RECURSIVE` either: a deliberate extension, and the typer resolves
    /// a name among them (see `typer::with`). A body that is not a `SELECT`
    /// is not converted yet (the statement is an error node). An element that is not a `SELECT`
    /// (not a query, a `PIVOT`, or a query not converted yet) is an error node, and the rest of
    /// the plan is kept.
    fn with(&mut self, with: &ast::WithClause, body: &ast::Query) -> Rex {
        if with.recursive {
            self.report(Problem::new(
                ProblemCode::FeatureNotSupported,
                "not supported: WITH RECURSIVE (planned as a non-recursive WITH)",
            ));
        }
        for w in &with.withs {
            if w.node.columns.is_some() {
                // The name is charged below; `quoted` bounds the message.
                let name = &w.node.query_name.value;
                self.report(Problem::new(
                    ProblemCode::FeatureNotSupported,
                    format!(
                        "not supported: a WITH column list (element {}; the list is ignored)",
                        quoted(name)
                    ),
                ));
            }
        }
        // Each name is charged once, by its length.
        for w in &with.withs {
            let name = &w.node.query_name.value;
            if !self.charge(crate::typer::shapes::text_units(name.len()).saturating_add(1)) {
                return Rex::Error;
            }
        }
        let mut elements = Vec::with_capacity(with.withs.len());
        for w in &with.withs {
            let rex = match &w.node.subquery.node {
                ast::Expr::Query(q) => self.nested(1, |c| c.query(&q.node, Position::From)),
                _ => self.not_implemented("a WITH element that is not a query"),
            };
            // Only a SELECT is an element. Any other element is an error node, as one that
            // failed to convert is (its problem reported), and the rest of the plan is kept.
            let rex = match rex {
                Rex::Select(_) | Rex::Error => rex,
                _ => self.not_implemented("a WITH element that is not a SELECT"),
            };
            elements.push((w.node.query_name.value.clone(), rex));
        }
        match self.query(body, Position::Top) {
            Rex::Select(rel) => {
                let bindings = rel.bindings.clone();
                Rex::Select(Box::new(Rel {
                    op: RelOp::With(rel, elements),
                    bindings,
                    qualifier: None,
                }))
            }
            Rex::Error => Rex::Error,
            _ => self.not_implemented("WITH over a query that is not a SELECT"),
        }
    }

    fn query(&mut self, q: &ast::Query, pos: Position) -> Rex {
        match &q.set.node {
            ast::QuerySet::Select(sel) => {
                let sel = &sel.node;
                let (limit, offset) = match q.limit_offset.as_deref() {
                    Some(lo) => (lo.node.limit.as_deref(), lo.node.offset.as_deref()),
                    None => (None, None),
                };
                let block = Block {
                    order_by: q.order_by.as_deref().map(|o| &o.node),
                    limit,
                    offset,
                };
                // A query block is a SELECT over a project over a filter over a scan, and one
                // level more for each other clause it has. (An aggregation without GROUP BY, or
                // the filter over a correlated join side, is not counted here: the typed plan's
                // depth is checked again when planning ends.)
                let extra = [
                    sel.project.node.setq == Some(ast::SetQuantifier::Distinct),
                    block.order_by.is_some(),
                    limit.is_some(),
                    offset.is_some(),
                    sel.group_by.is_some(),
                    sel.having.is_some(),
                    sel.exclude.is_some(),
                ]
                .into_iter()
                .filter(|b| *b)
                .count();
                let rex = self.nested(4 + extra, |c| c.select(sel, &block));
                if pos == Position::Scalar && is_sql_select(q) {
                    // A SELECT list in a scalar position is coerced to a scalar subquery.
                    subquery(rex)
                } else {
                    rex
                }
            }
            _ if q.order_by.is_some() || q.limit_offset.is_some() => {
                self.not_implemented("ORDER BY, LIMIT and OFFSET on this query")
            }
            ast::QuerySet::Expr(e) => match pos {
                Position::From => self.rel_source(e),
                _ => self.expr(e),
            },
            ast::QuerySet::BagOp(op) => {
                if pos == Position::Scalar {
                    return self.not_implemented("a set operation as a scalar subquery");
                }
                // The set operation is a level of the plan above its sides.
                let rel = self.nested_or(1, |c| c.set_op(&op.node), || None);
                match rel {
                    Some(rel) => Rex::Select(Box::new(rel)),
                    None => Rex::Error,
                }
            }
            ast::QuerySet::Values(_) => self.not_implemented("VALUES"),
            ast::QuerySet::Table(_) => self.not_implemented("TABLE"),
            #[allow(unreachable_patterns)]
            _ => self.not_implemented("this query"),
        }
    }

    /// `e`, where a query is not coerced to a scalar (it is the collection itself).
    pub(crate) fn expr_uncoerced(&mut self, e: &ast::Expr) -> Rex {
        match e {
            ast::Expr::Query(q) => self.nested(1, |c| c.query(&q.node, Position::From)),
            _ => self.expr(e),
        }
    }

    /// A query block: FROM, WHERE, the aggregation and HAVING, ORDER BY, OFFSET, LIMIT and the
    /// projection (then DISTINCT), under a `SELECT VALUE`.
    ///
    /// The aggregation calls in the projection, HAVING and ORDER BY (in that order, not in nested
    /// query blocks) become the variables `$agg_0`, `$agg_1`, ... that the aggregation binds. So do
    /// the calls in the ORDER BY, LIMIT and OFFSET (in that order) of a query nested in those three
    /// clauses, or in such a nested query's ORDER BY, LIMIT or OFFSET, but not in an argument of a
    /// function call (other than the special forms, such as `CAST`, and `MOD`, which is the
    /// operator `%`), as the reference typer (release 1.6.1) plans them (no reference typing result
    /// records one): the nested block reads them by name, as variables of the enclosing block, and
    /// is not an aggregation for them. A nested block that is an aggregation itself binds the same
    /// names, so it reads its own calls instead: `ORDER BY SUM(o.a)` in `SELECT VALUE COUNT(*)
    /// ...` sorts by the `COUNT(*)`. This is kept to match the reference typer. Within a clause,
    /// the calls are numbered in the order of the text, a moved call among the clause's own.
    /// (The reference does not take the block's own calls from a function call's arguments either,
    /// as in `ABS(SUM(a))`; here it does, and no reference typing result records either: #838.)
    ///
    /// The aggregation also binds each GROUP BY key by its alias (else its binder, else `_n` for
    /// the n-th key). In the projection only, each part equal to a key becomes a variable of the
    /// key's alias; in nested query blocks, a reference to the key that no nested binding
    /// captures, unless a nested binding is the key's own name ([`substitute_keys`]). HAVING and
    /// ORDER BY are not substituted. An ORDER BY key that is a variable named like one select
    /// item's alias is that item's expression as written, also not substituted, as the reference
    /// typing results type it: `tpc_ds/query03` and `/query52` order by the alias of the key
    /// `item.i_brand_id`, whose copy is an error node there (the aggregation's bindings are
    /// qualified by `dt`, and `item` then names a table).
    fn select(&mut self, sel: &ast::Select, block: &Block<'_>) -> Rex {
        // A nested block's aggregations are its own, except those of its ORDER BY, LIMIT and
        // OFFSET where the enclosing block computes the calls of the clause it is in, and the
        // block is not in a function call's argument.
        let held = std::mem::take(&mut self.in_call_args).then(|| self.aggs.take());
        let outer_own = self.own_aggs.take();
        let outer_aggs = std::mem::replace(&mut self.enclosing_aggs, self.aggs.take());
        // So are its window function calls, and the reason one is not planned where it is.
        let outer_windows = self.windows.take();
        let outer_reason = std::mem::replace(&mut self.no_windows, OUTSIDE_THE_PROJECTION);
        // The names a block's FROM binds are visible in it and its nested blocks only.
        let outer_names = self.non_rows.len();
        let out = self.select_at(sel, block);
        self.non_rows.truncate(outer_names);
        self.aggs = std::mem::replace(&mut self.enclosing_aggs, outer_aggs);
        self.own_aggs = outer_own;
        if let Some(held) = held {
            self.aggs = held;
            self.in_call_args = true;
        }
        self.windows = outer_windows;
        self.no_windows = outer_reason;
        out
    }

    /// Runs `f` with the enclosing block's aggregation calls as the block's, when there are
    /// any ([`Converter::enclosing_aggs`]), so that it computes the calls `f` converts.
    fn enclosing<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        if self.enclosing_aggs.is_none() {
            return f(self);
        }
        let own = std::mem::replace(&mut self.aggs, self.enclosing_aggs.take());
        let outer_own = self.own_aggs.replace(own);
        let out = f(self);
        let own = std::mem::replace(&mut self.own_aggs, outer_own).unwrap_or_default();
        self.enclosing_aggs = std::mem::replace(&mut self.aggs, own);
        out
    }

    /// Runs `f` on the arguments of a function call (other than an aggregation call and the
    /// special forms), where a query block keeps the calls of its `ORDER BY`, `LIMIT` and
    /// `OFFSET` (see [`Converter::in_call_args`]).
    pub(super) fn with_call_args<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let outer = std::mem::replace(&mut self.in_call_args, true);
        let out = f(self);
        self.in_call_args = outer;
        out
    }

    /// `lhs [OUTER] UNION | INTERSECT | EXCEPT [ALL | DISTINCT] rhs` of two SELECT lists (or
    /// `SELECT *`, or set operations of them): the set operation of the relations under their
    /// `SELECT VALUE`s, bound by the left side's names; `None` when it cannot be converted (its
    /// problem is reported). Sides of other kinds are not converted yet.
    fn set_op(&mut self, op: &ast::BagOpExpr) -> Option<Rel> {
        let (kind, outer) = match op.bag_op {
            ast::BagOperator::Union => (SetKind::Union, false),
            ast::BagOperator::Intersect => (SetKind::Intersect, false),
            ast::BagOperator::Except => (SetKind::Except, false),
            ast::BagOperator::OuterUnion => (SetKind::Union, true),
            ast::BagOperator::OuterIntersect => (SetKind::Intersect, true),
            ast::BagOperator::OuterExcept => (SetKind::Except, true),
            // The operator is `#[non_exhaustive]`.
            _ => {
                self.not_implemented(&format!("the set operator {:?}", op.bag_op));
                return None;
            }
        };
        let all = op.setq == Some(ast::SetQuantifier::All);
        let left = self.set_operand(&op.lhs.node);
        let right = self.set_operand(&op.rhs.node);
        let (left, right) = (left?, right?);
        let bindings = left.bindings.clone();
        Some(Rel {
            op: RelOp::SetOp {
                kind,
                all,
                outer,
                left: Box::new(left),
                right: Box::new(right),
            },
            bindings,
            qualifier: None,
        })
    }

    /// A side of a set operation: the relation of a SELECT list (or `SELECT *`) or of a nested
    /// set operation, in parentheses or not.
    ///
    /// Invariant: each side is one column named `_1` (the row of a SELECT list; a nested set
    /// operation is bound by its left side's names). Typed, a side has that column too, except a
    /// failed one (no columns) and an `OUTER UNION` over one, whose column the typer names `_0`.
    fn set_operand(&mut self, q: &ast::Query) -> Option<Rel> {
        match &q.set.node {
            ast::QuerySet::Expr(e) if q.order_by.is_none() && q.limit_offset.is_none() => {
                match &**e {
                    ast::Expr::Query(inner) => self.set_operand(&inner.node),
                    _ => {
                        self.not_implemented("this side of a set operation");
                        None
                    }
                }
            }
            ast::QuerySet::BagOp(op) if q.order_by.is_none() && q.limit_offset.is_none() => {
                self.nested_or(1, |c| c.set_op(&op.node), || None)
            }
            // A side with its own ORDER BY or LIMIT (in parentheses) has no record.
            ast::QuerySet::Select(_)
                if is_sql_select(q) && q.order_by.is_none() && q.limit_offset.is_none() =>
            {
                match self.query(q, Position::From) {
                    Rex::Select(rel) => Some(*rel),
                    // The problem is reported.
                    _ => None,
                }
            }
            _ => {
                self.not_implemented("this side of a set operation");
                None
            }
        }
    }

    fn select_at(&mut self, sel: &ast::Select, block: &Block<'_>) -> Rex {
        // The EXCLUDE paths, converted before the clauses, as written.
        let exclude = match &sel.exclude {
            Some(e) => match self.exclude_paths(&e.node) {
                Some(paths) => Some(paths),
                None => return Rex::Error,
            },
            None => None,
        };
        if sel.from_let.is_some() {
            return self.not_implemented("LET");
        }
        if let Some(g) = &sel.group_by {
            if g.node.group_as_alias.is_some() {
                return self.not_implemented("GROUP AS");
            }
            if g.node.strategy == Some(ast::GroupingStrategy::GroupPartial) {
                return self.not_implemented("GROUP PARTIAL BY");
            }
        }
        let pivot = match &sel.project.node.kind {
            ast::ProjectionKind::ProjectPivot(p) => {
                // Only `PIVOT .. FROM .. [WHERE ..]` has records.
                if sel.group_by.is_some()
                    || sel.having.is_some()
                    || exclude.is_some()
                    || sel.project.node.setq.is_some()
                    || block.order_by.is_some()
                    || block.limit.is_some()
                    || block.offset.is_some()
                {
                    return self.not_implemented(
                        "PIVOT with GROUP BY, HAVING, EXCLUDE, DISTINCT, ORDER BY, LIMIT or OFFSET",
                    );
                }
                Some(p)
            }
            _ => None,
        };
        let Some(from) = &sel.from else {
            return self.not_implemented("a query block without FROM");
        };
        // Unnamed FROM sources are numbered per query block.
        let mut sources = 0;
        let mut rel = self.from(&from.node.source, &mut sources);
        if matches!(sel.project.node.kind, ast::ProjectionKind::ProjectStar) && binds_non_rows(&rel)
        {
            return self.not_implemented("SELECT * over FROM ... AT or UNPIVOT");
        }
        if let ast::ProjectionKind::ProjectList(items) = &sel.project.node.kind {
            // Also a name of an enclosing block's or an earlier source's; a nearer binding of
            // the same name is taken for it too.
            let non_rows = &self.non_rows;
            let over_non_row = items.iter().any(|item| {
                matches!(
                    star_operand(&item.node),
                    Some(StarOperand::Expr(ast::Expr::VarRef(v)))
                        if non_rows.iter().any(|n| part(&v.node.name).matches(n))
                )
            });
            if over_non_row {
                return self.not_implemented("x.* over a position or an UNPIVOT binding");
            }
        }
        if let Some(w) = &sel.where_clause {
            let predicate = self.expr(&w.node.expr);
            rel = over(rel, |r| RelOp::Filter(r, predicate));
        }
        if let Some(p) = pivot {
            // The key, then the value, over the rows of the block.
            self.aggs = Some(Vec::new());
            let key = self.expr(&p.key);
            let value = self.expr(&p.value);
            if !self.aggs.take().unwrap_or_default().is_empty() {
                return self.not_implemented("an aggregation call in PIVOT");
            }
            return Rex::Pivot(Box::new(Rel {
                op: RelOp::Project(Box::new(rel), vec![key, value]),
                bindings: vec!["key".to_string(), "value".to_string()],
                qualifier: None,
            }));
        }

        let keys: Vec<&ast::GroupKey> = sel
            .group_by
            .iter()
            .flat_map(|g| g.node.keys.iter().map(|k| &k.node))
            .collect();
        // Each GROUP BY key is bound by its alias, else its binder, else `_n` for the n-th key.
        let aliases: Vec<String> = keys
            .iter()
            .enumerate()
            .map(|(i, key)| match &key.as_alias {
                Some(a) => a.value.clone(),
                None => binder(&key.expr, &mut || i + 1),
            })
            .collect();

        // The clauses whose aggregation calls the block computes, in this order.
        self.aggs = Some(Vec::new());
        let grouped = sel.group_by.is_some().then_some(aliases.as_slice());
        self.windows = Some(Vec::new());
        let projection = self.projection(sel, &rel, grouped);
        let windows = self.windows.take().unwrap_or_default();
        let having = sel.having.as_ref().map(|h| self.expr(&h.node.expr));
        // ORDER BY sees no window function call (the reference does not plan one there, nor one
        // ORDER BY copies by its select item's alias).
        let outer = std::mem::replace(&mut self.no_windows, IN_ORDER_BY);
        let sort_keys = block
            .order_by
            .map(|o| self.enclosing(|c| c.sort_keys(o, &sel.project.node.kind)));
        self.no_windows = outer;
        let aggs = self.aggs.take().unwrap_or_default();
        // Where the enclosing block computes their calls, LIMIT and OFFSET are converted with the
        // ORDER BY, LIMIT first, as the enclosing block numbers their calls, and so also when
        // this block is not converted. This block computes none of theirs. (Elsewhere OFFSET is
        // converted first, after the aggregation, so their problems come in the other order.)
        let moved = self.enclosing_aggs.is_some().then(|| {
            self.enclosing(|c| {
                let limit = block.limit.map(|e| c.expr(e));
                (block.offset.map(|e| c.expr(e)), limit)
            })
        });

        let Some((mut constructor, name)) = projection else {
            return Rex::Error;
        };
        if !windows.is_empty()
            && (sel.group_by.is_some() || sel.having.is_some() || !aggs.is_empty())
        {
            return self.not_implemented(
                "window functions in a query block with GROUP BY, HAVING or aggregation calls",
            );
        }
        if sel.group_by.is_some() || !aggs.is_empty() {
            let mut bindings: Vec<String> = (0..aggs.len()).map(|i| format!("$agg_{i}")).collect();
            let mut groups = Vec::with_capacity(keys.len());
            for (key, alias) in keys.iter().zip(aliases) {
                groups.push((self.expr(&key.expr), alias.clone()));
                bindings.push(alias);
            }
            // The aggregation's bindings are qualified by the first key's qualifier, else by the
            // name of the first binding of its input.
            let qualifier = keys
                .first()
                .and_then(|k| qualifier_of(&k.expr))
                .or_else(|| rel.bindings.first().map(|b| vec![b.clone()]));
            // Comparing each part of the projection with each key is work the plan size bounds.
            // The struct of the keys that `SELECT *` is here has nothing to substitute.
            let star = matches!(sel.project.node.kind, ast::ProjectionKind::ProjectStar);
            let parts = if star {
                0
            } else {
                internal::node_count(&constructor)
            };
            // A key read in a nested block holds its alias and the first names of the key's free
            // variables, which the typer compares with the nested block's bindings: one unit per
            // name of up to a name's length. Finding those names, once per key, is work too.
            let nested = !star && internal::has_query(&constructor);
            // The walk stops once it would exceed the budget left.
            let mut found = 0usize;
            let mut names: Vec<KeyNames> = Vec::with_capacity(groups.len());
            for (g, _) in &groups {
                if !nested {
                    names.push(KeyNames::default());
                    continue;
                }
                let limit = self.remaining().saturating_sub(found);
                match key_names(g, &rel.bindings, limit) {
                    Some((n, cost)) => {
                        found = found.saturating_add(cost);
                        names.push(n);
                    }
                    None => {
                        found = usize::MAX;
                        break;
                    }
                }
            }
            names.resize_with(groups.len(), KeyNames::default);
            let key_parts: usize = groups
                .iter()
                .zip(&names)
                .map(|((g, alias), names)| {
                    let text = |len| crate::typer::shapes::text_units(len);
                    names
                        .names
                        .iter()
                        .chain(&names.fields)
                        .map(|p| text(p.text().len()))
                        .fold(
                            internal::node_count(g).saturating_add(text(alias.len())),
                            usize::saturating_add,
                        )
                })
                .fold(0, usize::saturating_add);
            constructor = if star {
                constructor
            } else if self.charge(found) && self.charge(parts.saturating_mul(key_parts)) {
                substitute_keys(constructor, &groups, &names)
            } else {
                Rex::Error
            };
            rel = Rel {
                op: RelOp::Aggregate(
                    Box::new(rel),
                    aggs,
                    groups.into_iter().map(|(g, _)| g).collect(),
                ),
                bindings,
                qualifier,
            };
        }
        if let Some(predicate) = having {
            rel = over(rel, |r| RelOp::Filter(r, predicate));
        }
        // Each call is a window over the next one's, the last call's over the block's rows; each
        // binds its value as `$window_func_<n>`, after its input's bindings. The projection
        // references the values by position: the n-th call's is the (calls - 1 - n)-th after the
        // block's bindings.
        if !windows.is_empty() {
            constructor = if self.charge(internal::node_count(&constructor)) {
                let mut values = WindowValues {
                    base: rel.bindings.len(),
                    calls: windows.len(),
                    nested: 0,
                };
                internal::rewrite_bottom_up(constructor, &mut values)
            } else {
                Rex::Error
            };
        }
        for (i, (call, partitions, keys)) in windows.into_iter().enumerate().rev() {
            let mut bindings = rel.bindings.clone();
            bindings.push(format!("$window_func_{i}"));
            let qualifier = rel.qualifier.clone();
            rel = Rel {
                op: RelOp::Window(Box::new(rel), call, partitions, keys),
                bindings,
                qualifier,
            };
        }
        if let Some(keys) = sort_keys {
            rel = over(rel, |r| RelOp::Sort(r, keys));
        }
        let (offset, limit) = moved.unwrap_or_else(|| {
            (
                block.offset.map(|e| self.expr(e)),
                block.limit.map(|e| self.expr(e)),
            )
        });
        // OFFSET precedes LIMIT.
        if let Some(offset) = offset {
            rel = over(rel, |r| RelOp::Offset(r, offset));
        }
        if let Some(limit) = limit {
            rel = over(rel, |r| RelOp::Limit(r, limit));
        }
        // EXCLUDE applies to the rows the projection reads.
        if let Some(paths) = exclude {
            rel = over(rel, |r| RelOp::Exclude(r, paths));
        }
        let mut rel = Rel {
            op: RelOp::Project(Box::new(rel), vec![constructor]),
            bindings: vec![name],
            qualifier: None,
        };
        if sel.project.node.setq == Some(ast::SetQuantifier::Distinct) {
            rel = over(rel, RelOp::Distinct);
        }
        Rex::Select(Box::new(rel))
    }

    /// The paths of `EXCLUDE`; `None` when one cannot be converted (its problem is reported).
    fn exclude_paths(&mut self, e: &ast::Exclusion) -> Option<Vec<ExcludePath>> {
        let mut paths = Vec::with_capacity(e.items.len());
        for item in &e.items {
            let item = &item.node;
            let mut steps = Vec::with_capacity(item.steps.len());
            for step in &item.steps {
                steps.push(match step {
                    ast::ExcludePathStep::PathProject(s) => match part(&s.node) {
                        p if p.is_regular() => ExcludeStep::Symbol(p.text().to_string()),
                        p => ExcludeStep::Key(p.text().to_string()),
                    },
                    ast::ExcludePathStep::PathIndex(l) => match &l.node {
                        ast::Lit::CharStringLit(k) | ast::Lit::NationalCharStringLit(k) => {
                            ExcludeStep::Key(k.clone())
                        }
                        other => match int_lit(other).and_then(|n| i32::try_from(n).ok()) {
                            Some(n) => ExcludeStep::Index(n),
                            None => {
                                self.not_implemented(
                                    "an EXCLUDE path index that is not an integer literal in the INT range",
                                );
                                return None;
                            }
                        },
                    },
                    ast::ExcludePathStep::PathForEach => ExcludeStep::CollWildcard,
                    ast::ExcludePathStep::PathUnpivot => ExcludeStep::StructWildcard,
                    #[allow(unreachable_patterns)]
                    _ => {
                        self.not_implemented("this EXCLUDE path step");
                        return None;
                    }
                });
            }
            // Each step is a level of the plan below the exclusion.
            if !self.nested_or(1 + steps.len(), |_| true, || false) {
                return None;
            }
            paths.push(ExcludePath {
                root: part(&item.root.node.name),
                steps,
            });
        }
        Some(paths)
    }

    /// The constructor of a query block's projection and the name of its binding, or `None`
    /// when the projection could not be converted (its problem is reported). `grouped` is the
    /// aliases of the GROUP BY keys of a block that has GROUP BY: there `SELECT *` is the struct
    /// of the keys.
    fn projection(
        &mut self,
        sel: &ast::Select,
        rel: &Rel,
        grouped: Option<&[String]>,
    ) -> Option<(Rex, String)> {
        Some(match &sel.project.node.kind {
            ast::ProjectionKind::ProjectValue(e) => (self.expr(e), binder(e, &mut || 1)),
            ast::ProjectionKind::ProjectList(items) => (self.select_list(items), "_1".to_string()),
            ast::ProjectionKind::ProjectStar if grouped.is_some() => {
                let fields = grouped
                    .unwrap_or_default()
                    .iter()
                    .map(|a| {
                        let var = Rex::Var(
                            Identifier::new(vec![], IdentPart::delimited(a.clone())),
                            VarScope::Local,
                        );
                        (internal::string(a.clone()), var)
                    })
                    .collect();
                (Rex::Struct(fields), "_1".to_string())
            }
            ast::ProjectionKind::ProjectStar => {
                // Each FROM binding contributes its struct, by its (regular) name.
                let args = rel
                    .bindings
                    .iter()
                    .enumerate()
                    .map(|(i, b)| {
                        TupleUnionArg::Star(
                            Rex::Var(
                                Identifier::new(vec![], IdentPart::regular(b.clone())),
                                VarScope::Default,
                            ),
                            i + 1,
                        )
                    })
                    .collect();
                (Rex::TupleUnion(args), "_1".to_string())
            }
            _ => {
                self.not_implemented("this projection");
                return None;
            }
        })
    }

    /// The sort keys of ORDER BY. A key that is a variable named like exactly one select item's
    /// alias (ignoring case unless the variable is delimited) is that item's expression.
    fn sort_keys(
        &mut self,
        order_by: &ast::OrderByExpr,
        projection: &ast::ProjectionKind,
    ) -> Vec<SortKey> {
        let aliases: Vec<(&str, &ast::Expr)> = match projection {
            ast::ProjectionKind::ProjectList(items) => items
                .iter()
                .filter_map(|i| match &i.node {
                    ast::ProjectItem::ProjectExpr(pe) => {
                        pe.as_alias.as_ref().map(|a| (a.value.as_str(), &*pe.expr))
                    }
                    _ => None,
                })
                .collect(),
            _ => vec![],
        };
        let mut keys = Vec::with_capacity(order_by.sort_specs.len());
        for spec in &order_by.sort_specs {
            let spec = &spec.node;
            let mut expr: &ast::Expr = &spec.expr;
            let mut aliased = false;
            // Looking a name up among the aliases (each comparison up to the name's length) is
            // work the plan size bounds.
            let lookup = match expr {
                ast::Expr::VarRef(v) => {
                    crate::typer::shapes::lookup_units(aliases.len(), v.node.name.value.len())
                }
                _ => 0,
            };
            if !self.charge(lookup) {
                keys.push(SortKey {
                    rex: Rex::Error,
                    order: partiql_ir::Order::Asc,
                    nulls: partiql_ir::Nulls::Last,
                });
                continue;
            }
            if let ast::Expr::VarRef(v) = expr {
                let name = part(&v.node.name);
                let found: Vec<&ast::Expr> = aliases
                    .iter()
                    .filter(|(a, _)| name.matches(a))
                    .map(|(_, e)| *e)
                    .collect();
                match found.as_slice() {
                    [] => {}
                    [one] => {
                        expr = one;
                        aliased = true;
                    }
                    many => {
                        let message = format!(
                            "ORDER BY {} is the alias of {} select items",
                            crate::typer::clip(&v.node.name.value),
                            many.len()
                        );
                        self.report(Problem::new(ProblemCode::VarRefAmbiguous, message));
                    }
                }
            }
            let (order, nulls) = ordering(spec);
            // An alias's item is converted again for each key that names it: each copy counts
            // toward the limit, with the aggregation calls it adds, and none is made past it.
            let rex = if !aliased {
                self.expr(expr)
            } else if !self.within_limit() {
                Rex::Error
            } else {
                let calls = self.aggs.as_ref().map_or(0, Vec::len);
                let inner = self.copied;
                let rex = self.expr(expr);
                // Copies made inside this one are counted already.
                let inner = self.copied - inner;
                let added: usize = self.aggs.as_ref().map_or(0, |aggs| {
                    aggs.iter()
                        .skip(calls)
                        .map(|c| {
                            c.args
                                .iter()
                                .map(internal::node_count)
                                .fold(1, usize::saturating_add)
                        })
                        .fold(0, usize::saturating_add)
                });
                let nodes = internal::node_count(&rex)
                    .saturating_add(added)
                    .saturating_sub(inner);
                if self.charge_copy(nodes) {
                    rex
                } else {
                    // The copy is dropped, with the aggregation calls it added.
                    if let Some(aggs) = &mut self.aggs {
                        aggs.truncate(calls);
                    }
                    Rex::Error
                }
            };
            keys.push(SortKey { rex, order, nulls });
        }
        keys
    }

    /// A window function call: in the projection of a query block, the variable its window
    /// binds (`$window_func_<n>` for the block's n-th call, from 0); elsewhere not converted yet.
    /// Each call converted reports [`ProblemCode::Experimental`] at its location (once, however
    /// often it is converted), as the reference parser does for every window function call. A
    /// call in a part of the statement that is not converted (one that reports
    /// [`ProblemCode::NotImplemented`] before reaching it) is not reported.
    fn window_call(&mut self, w: &ast::AstNode<ast::WindowCall>) -> Rex {
        if self.windows_reported.insert(w.id) {
            self.report_at(
                Problem::new(
                    ProblemCode::Experimental,
                    "experimental: window function call",
                ),
                w.id,
            );
        }
        // A window function call's own parts are not the projection.
        let Some(mut windows) = self.windows.take() else {
            return self.not_implemented(self.no_windows);
        };
        // Each call is a level of the plan: past the nesting limit, counted from where the call
        // is written, it is not planned, so the chain of windows is bounded (operators above it
        // are counted when planning ends, which then replaces a plan still too deep).
        let outer = std::mem::replace(&mut self.no_windows, NESTED_IN_A_WINDOW);
        let window = self.nested_or(1 + windows.len(), |c| c.window(&w.node), || Err(vec![]));
        self.no_windows = outer;
        let rex = match window {
            Ok(window) => {
                // The n-th call's value, by its position among the window bindings
                // ([`window_values`] resolves it).
                let n = u32::try_from(windows.len()).unwrap_or(u32::MAX);
                windows.push(window);
                Rex::WindowValue(n)
            }
            Err(parts) if parts.is_empty() => Rex::Error,
            // Typed for the problems of its parts only.
            Err(parts) => Rex::Failed(Box::new(Rex::Collection(CollKind::Array, parts))),
        };
        self.windows = Some(windows);
        rex
    }

    /// A window function call with its window's partitions and sort keys, as the reference
    /// typing results (release 1.6.1) plan it: `RANK`, `DENSE_RANK`, `PERCENT_RANK`, `CUME_DIST`
    /// and `ROW_NUMBER` without arguments; `LEAD` and `LAG` with three, the offset a `BIGINT`
    /// (1 when not written) and the default a `NULL` typed `DYNAMIC` when not written. A
    /// partition is a column reference, resolved as a local variable. `Err` when it is not
    /// converted (its problem is reported), with the parts planned for their own problems (see
    /// [`Self::window_parts`]; empty when there are none, or past the nesting limit, and
    /// `window_call` then plans `Rex::Error` rather than a failed collection): a named window
    /// (only its arguments, and the partitions and sort keys of a window naming an existing one,
    /// are planned; the call is not checked); a name that is no window function of SQL
    /// (`foo(a) OVER`, a special form such as `CAST(..) OVER`, a delimited name such as
    /// `"rank"()`), reported as [`ProblemCode::FunctionNotFound`]; a window function of SQL this
    /// planner has no rule for (`NTILE`, `FIRST_VALUE`, `LAST_VALUE`, `NTH_VALUE`) or an
    /// aggregation call before `OVER` (`SUM(a) OVER`), reported as not implemented, naming it;
    /// arguments or a partition of a form not handled.
    ///
    /// Which names are window functions is decided by fixed lists, not by the catalog: the
    /// parser makes `SUM(a)`, `COUNT(*)` and the other names it knows as aggregates an
    /// aggregation call, and the names of SQL:2023 6.10 below are the window functions (the
    /// parser's `check_window_function` keeps its own copy of them; keep the two in step). So an
    /// aggregation of the catalog that the parser does not know (`my_agg(a) OVER`) is reported
    /// as no window function.
    fn window(&mut self, w: &ast::WindowCall) -> Result<Window, Vec<Rex>> {
        let spec = match &w.window {
            ast::WindowNameOrSpec::Spec(s) if s.node.existing_name.is_none() => &s.node,
            other => {
                self.not_implemented("named windows");
                // The call is not checked, but its arguments and the window's own partitions
                // and sort keys are planned for their problems.
                let mut parts = self.window_args(w);
                if let ast::WindowNameOrSpec::Spec(s) = other {
                    parts.extend(self.window_spec_parts(&s.node));
                }
                return Err(parts);
            }
        };
        // Any call may stand before OVER; the name decides, before the arguments are read. A
        // call not planned still has its parts planned, for their own problems.
        let written = crate::typer::clip(&w.call.func_name().value);
        let regular = is_regular(w.call.func_name());
        let call = match &w.call {
            ast::WindowFunction::CallAgg(_) if regular => {
                self.not_implemented(&format!(
                    "the aggregation call {written} as a window function"
                ));
                return Err(self.window_parts(w, spec));
            }
            ast::WindowFunction::Call(c) => Some(&c.node),
            // A delimited name is no aggregate: it is reported below as no window function.
            ast::WindowFunction::CallAgg(_) => None,
            // A kind of window function the AST may gain (the enum is non-exhaustive).
            _ => {
                self.not_implemented("this window function call");
                return Err(self.window_parts(w, spec));
            }
        };
        let known = regular
            && call.is_some()
            && matches!(
                w.call.func_name().value.to_ascii_uppercase().as_str(),
                "RANK"
                    | "DENSE_RANK"
                    | "PERCENT_RANK"
                    | "CUME_DIST"
                    | "ROW_NUMBER"
                    | "LEAD"
                    | "LAG"
                    | "NTILE"
                    | "FIRST_VALUE"
                    | "LAST_VALUE"
                    | "NTH_VALUE"
            );
        let (true, Some(call)) = (known, call) else {
            let name = if regular {
                written.clone()
            } else {
                quoted(&w.call.func_name().value)
            };
            self.report(Problem::new(
                ProblemCode::FunctionNotFound,
                format!("{name} is not a window function"),
            ));
            return Err(self.window_parts(w, spec));
        };
        let mut args = Vec::with_capacity(call.args.len());
        for a in &call.args {
            match &a.node {
                ast::CallArg::Positional(e) => args.push(&**e),
                _ => {
                    self.not_implemented("these arguments of a window function call");
                    return Err(self.window_parts(w, spec));
                }
            }
        }
        let name = call.func_name.value.to_ascii_lowercase();
        let (name, args): (&'static str, Vec<Rex>) = match (name.as_str(), args.as_slice()) {
            ("rank", []) => ("rank", vec![]),
            ("dense_rank", []) => ("dense_rank", vec![]),
            ("percent_rank", []) => ("percent_rank", vec![]),
            ("cume_dist", []) => ("cume_dist", vec![]),
            ("row_number", []) => ("row_number", vec![]),
            (n @ ("lead" | "lag"), [extent, rest @ ..]) if rest.len() <= 2 => {
                let offset = match rest.first() {
                    None => Some(1),
                    Some(ast::Expr::Lit(l)) => int_lit(&l.node),
                    Some(_) => None,
                };
                let Some(offset) = offset else {
                    self.not_implemented("this offset of a window function call");
                    return Err(self.window_parts(w, spec));
                };
                let extent = self.expr(extent);
                let offset = Rex::Lit(Value::from(offset), LitType::BigInt);
                let default = match rest.get(1) {
                    Some(d) => self.expr(d),
                    None => Rex::Lit(Value::Null, LitType::DynamicNull),
                };
                let n = if n == "lead" { "lead" } else { "lag" };
                (n, vec![extent, offset, default])
            }
            _ => {
                self.not_implemented(&format!("the window function {written}"));
                return Err(self.window_parts(w, spec));
            }
        };
        let mut partitions = Vec::with_capacity(spec.partition_by.len());
        for p in &spec.partition_by {
            match column_reference(p) {
                Some(id) => partitions.push(Rex::Var(id, VarScope::Local)),
                None => {
                    self.not_implemented("a window partition that is not a column reference");
                    // The arguments are planned already; the window is planned for its problems.
                    let mut parts = args;
                    parts.extend(self.window_spec_parts(spec));
                    return Err(parts);
                }
            }
        }
        let keys = spec
            .order_by
            .iter()
            .flat_map(|o| &o.node.sort_specs)
            .map(|spec| {
                let (order, nulls) = ordering(&spec.node);
                SortKey {
                    rex: self.expr(&spec.node.expr),
                    order,
                    nulls,
                }
            })
            .collect();
        let call = WindowCall {
            name,
            written: call.func_name.value.clone(),
            args,
            ignore_nulls: w.null_treatment == Some(ast::NullTreatment::IgnoreNulls),
        };
        Ok((call, partitions, keys))
    }

    /// The positional arguments of a window call that is not planned, and its window's
    /// partitions and sort keys, planned only so that their own problems (an unknown variable,
    /// say) are reported when the call's failed plan is typed. An aggregation call among the
    /// arguments (`foo(SUM(a)) OVER`) is planned as one, so it makes the query block an
    /// aggregation, as it would outside a window call.
    fn window_parts(&mut self, w: &ast::WindowCall, spec: &ast::WindowSpec) -> Vec<Rex> {
        let mut parts = self.window_args(w);
        parts.extend(self.window_spec_parts(spec));
        parts
    }

    /// The positional arguments of a window call that is not planned (see
    /// [`Self::window_parts`]).
    fn window_args(&mut self, w: &ast::WindowCall) -> Vec<Rex> {
        let mut parts = Vec::new();
        // Only the positional arguments that are values: a special form's other operands are
        // named arguments that may name a type (`CAST(a AS INT)`), and the first argument of
        // `DATE_ADD` and `DATE_DIFF` names a field (`day`).
        let name = w.call.func_name();
        let date_fn = is_regular(name)
            && (name.value.eq_ignore_ascii_case("DATE_ADD")
                || name.value.eq_ignore_ascii_case("DATE_DIFF"));
        for (i, a) in w.call.args().iter().enumerate() {
            if let ast::CallArg::Positional(e) = &a.node {
                let field = match &**e {
                    ast::Expr::VarRef(v) if date_fn && i == 0 && is_regular(&v.node.name) => {
                        let f = v.node.name.value.to_ascii_lowercase();
                        calls::DATE_FIELDS.contains(&f.as_str())
                    }
                    _ => false,
                };
                if !field {
                    parts.push(self.expr(e));
                }
            }
        }
        parts
    }

    /// The partitions and sort keys of a window, planned for their problems (see
    /// [`Self::window_parts`]).
    fn window_spec_parts(&mut self, spec: &ast::WindowSpec) -> Vec<Rex> {
        let mut parts = Vec::with_capacity(spec.partition_by.len());
        for p in &spec.partition_by {
            parts.push(self.expr(p));
        }
        let keys = spec.order_by.iter().flat_map(|o| &o.node.sort_specs);
        for key in keys {
            parts.push(self.expr(&key.node.expr));
        }
        parts
    }

    /// An aggregation call: in a clause whose aggregations the query block computes, the
    /// variable the aggregation binds; elsewhere a call of the routine by name (which is then
    /// no scalar function).
    fn call_agg(&mut self, c: &ast::CallAgg) -> Rex {
        let mut distinct = false;
        let mut exprs = Vec::with_capacity(c.args.len());
        for a in &c.args {
            match &a.node {
                ast::CallArg::Star() => {}
                ast::CallArg::Positional(e) => exprs.push(&**e),
                ast::CallArg::Named(n) if n.name.value.eq_ignore_ascii_case("distinct") => {
                    distinct = true;
                    exprs.push(&n.value);
                }
                ast::CallArg::Named(n) if n.name.value.eq_ignore_ascii_case("all") => {
                    exprs.push(&n.value);
                }
                _ => return self.not_implemented("these arguments of an aggregation call"),
            }
        }
        // An aggregation's arguments are not clauses of the query block.
        let aggs = self.aggs.take();
        let own = self.own_aggs.take();
        let args: Vec<Rex> = exprs.into_iter().map(|e| self.expr(e)).collect();
        self.aggs = aggs;
        self.own_aggs = own;
        let name = part(&c.func_name);
        // In a function call's argument, a call the enclosing block would compute is this
        // block's own (a variable of its aggregation, or a call by name where it computes none).
        let target = match &mut self.own_aggs {
            Some(own) if self.in_call_args => own,
            _ => &mut self.aggs,
        };
        match target {
            Some(aggs) => {
                let var =
                    Identifier::new(vec![], IdentPart::delimited(format!("$agg_{}", aggs.len())));
                aggs.push(AggCall {
                    name,
                    distinct,
                    args,
                });
                Rex::Var(var, VarScope::Default)
            }
            None => Rex::Call(internal::Callee::Named(Identifier::new(vec![], name)), args),
        }
    }

    /// A SELECT list: the struct of its items, or, when an item is `x.*`, the `TUPLEUNION` of
    /// one struct per item.
    fn select_list(&mut self, items: &[ast::AstNode<ast::ProjectItem>]) -> Rex {
        let mut counter = select_item_counter();
        let has_star = items.iter().any(|i| star_operand(&i.node).is_some());
        let mut fields = Vec::new();
        let mut args = Vec::new();
        for (i, item) in items.iter().enumerate() {
            if let ast::ProjectItem::ProjectExpr(pe) = &item.node {
                if pe.as_alias.is_some() && star_operand(&item.node).is_some() {
                    return self.not_implemented("an alias on x.*");
                }
            }
            if let Some(operand) = star_operand(&item.node) {
                // A star operand's fields read it under a key step in a struct.
                let operand = self.nested(2, |c| match operand {
                    StarOperand::Expr(e) => c.expr(e),
                    StarOperand::Path(root, steps) => c.path(root, steps),
                });
                args.push(TupleUnionArg::Star(operand, i + 1));
                continue;
            }
            let ast::ProjectItem::ProjectExpr(pe) = &item.node else {
                return self.not_implemented("this select item");
            };
            let name = match &pe.as_alias {
                Some(a) => a.value.clone(),
                None => binder(&pe.expr, &mut counter),
            };
            let value = self.expr(&pe.expr);
            if has_star {
                args.push(TupleUnionArg::Expr(Rex::Struct(vec![(
                    internal::string(name),
                    value,
                )])));
            } else {
                fields.push((internal::string(name), value));
            }
        }
        if has_star {
            Rex::TupleUnion(args)
        } else {
            Rex::Struct(fields)
        }
    }

    /// A FROM source; `sources` counts the query block's sources without an alias (#789), each
    /// named by its binder, else `_<n>` with `n` the count before it. A source named by its
    /// binder counts; one with an alias does not.
    fn from(&mut self, source: &ast::FromSource, sources: &mut usize) -> Rel {
        match source {
            ast::FromSource::FromLet(fl) => {
                let fl = &fl.node;
                let name = match &fl.as_alias {
                    Some(a) => a.value.clone(),
                    None => {
                        let n = *sources;
                        *sources += 1;
                        binder(&fl.expr, &mut || n)
                    }
                };
                if fl.kind == ast::FromLetKind::Unpivot && fl.at_alias.is_none() {
                    // An UNPIVOT without AT counts once more, for its key binding.
                    *sources += 1;
                }
                let at = fl.at_alias.as_ref().map(|a| a.value.clone());
                let unsupported = match fl.kind {
                    _ if fl.by_alias.is_some() => Some("FROM ... BY"),
                    ast::FromLetKind::Unpivot if at.is_none() => Some("UNPIVOT without AT"),
                    ast::FromLetKind::Scan | ast::FromLetKind::Unpivot => None,
                    _ => Some("this FROM source"),
                };
                if let Some(what) = unsupported {
                    self.not_implemented(what);
                    return Rel {
                        op: RelOp::Error,
                        bindings: vec![name],
                        qualifier: None,
                    };
                }
                let source = self.rel_source(&fl.expr);
                let (op, bindings) = match (&fl.kind, at) {
                    // The value, then its position.
                    (ast::FromLetKind::Scan, Some(at)) => {
                        self.non_rows.push(at.clone());
                        (RelOp::Iterate(source), vec![name, at])
                    }
                    // The key, then the value.
                    (ast::FromLetKind::Unpivot, Some(at)) => {
                        self.non_rows.extend([at.clone(), name.clone()]);
                        (RelOp::Unpivot(source), vec![at, name])
                    }
                    _ => (RelOp::Scan(source), vec![name]),
                };
                Rel {
                    op,
                    bindings,
                    qualifier: None,
                }
            }
            // A join is a level of the plan above its sides.
            ast::FromSource::Join(j) => self.nested_or(
                1,
                |c| c.join(&j.node, sources),
                || Rel {
                    op: RelOp::Error,
                    bindings: vec![],
                    qualifier: None,
                },
            ),
            #[allow(unreachable_patterns)]
            _ => {
                self.not_implemented("this FROM source");
                Rel {
                    op: RelOp::Error,
                    bindings: vec![],
                    qualifier: None,
                }
            }
        }
    }

    /// `left JOIN right ON condition`: a comma, `CROSS JOIN` and `JOIN` are inner joins, a join
    /// without `ON` is on `TRUE`.
    fn join(&mut self, j: &ast::Join, sources: &mut usize) -> Rel {
        let kind = match j.kind {
            ast::JoinKind::Left => JoinKind::Left,
            ast::JoinKind::Right => JoinKind::Right,
            ast::JoinKind::Full => JoinKind::Full,
            ast::JoinKind::Inner | ast::JoinKind::Cross => JoinKind::Inner,
            #[allow(unreachable_patterns)]
            _ => {
                // The sides are converted, so that their names stay bound and numbered.
                let left = self.from(&j.left, sources);
                let right = self.from(&j.right, sources);
                self.not_implemented("this join kind");
                return Rel {
                    op: RelOp::Error,
                    bindings: left.bindings.into_iter().chain(right.bindings).collect(),
                    qualifier: None,
                };
            }
        };
        let left = self.from(&j.left, sources);
        let right = self.from(&j.right, sources);
        let condition = match j.predicate.as_ref().map(|p| &p.node) {
            None => Rex::Lit(Value::from(true), LitType::Bool),
            Some(ast::JoinSpec::On(e)) => self.expr(e),
            Some(ast::JoinSpec::Using(_)) => self.not_implemented("JOIN ... USING"),
            Some(ast::JoinSpec::Natural) => self.not_implemented("NATURAL JOIN"),
            #[allow(unreachable_patterns)]
            Some(_) => self.not_implemented("this join condition"),
        };
        let bindings = left
            .bindings
            .iter()
            .chain(&right.bindings)
            .cloned()
            .collect();
        Rel {
            op: RelOp::Join(Box::new(left), Box::new(right), condition, kind),
            bindings,
            qualifier: None,
        }
    }

    /// A FROM source: as an expression, except that a nested query block is not coerced to a
    /// scalar.
    fn rel_source(&mut self, e: &ast::Expr) -> Rex {
        match e {
            ast::Expr::Query(q) => self.query(&q.node, Position::From),
            _ => self.expr(e),
        }
    }

    pub(crate) fn expr(&mut self, e: &ast::Expr) -> Rex {
        self.nested(1, |c| c.expr_at(e))
    }

    fn expr_at(&mut self, e: &ast::Expr) -> Rex {
        match e {
            ast::Expr::Lit(l) => self.lit(&l.node),
            ast::Expr::VarRef(v) if is_session_attribute(&v.node) => {
                self.session_attribute(&v.node)
            }
            ast::Expr::VarRef(v) => var(&v.node),
            ast::Expr::Path(p) => self.path(&p.node.root, &p.node.steps),
            ast::Expr::Struct(s) => {
                let fields = s
                    .node
                    .fields
                    .iter()
                    .map(|f| (self.expr(&f.first), self.expr(&f.second)))
                    .collect();
                Rex::Struct(fields)
            }
            ast::Expr::Bag(b) => {
                let values = b.node.values.iter().map(|v| self.expr(v)).collect();
                Rex::Collection(CollKind::Bag, values)
            }
            ast::Expr::List(l) => {
                let values = l.node.values.iter().map(|v| self.expr(v)).collect();
                Rex::Collection(CollKind::Array, values)
            }
            ast::Expr::Call(c) if is_tuple_union(&c.node.func_name) => {
                let mut args = Vec::new();
                for a in &c.node.args {
                    match &a.node {
                        ast::CallArg::Positional(e) => {
                            let e = self.with_call_args(|cv| cv.expr(e));
                            args.push(TupleUnionArg::Expr(e));
                        }
                        _ => return self.not_implemented("non-positional TUPLEUNION arguments"),
                    }
                }
                Rex::TupleUnion(args)
            }
            ast::Expr::Query(q) => self.query(&q.node, Position::Scalar),
            ast::Expr::Error => {
                self.report(Problem::new(
                    ProblemCode::InternalError,
                    "the query holds an error node",
                ));
                Rex::Error
            }
            ast::Expr::Call(c) => self.call(&c.node),
            ast::Expr::CallAgg(c) => self.call_agg(&c.node),
            ast::Expr::BinOp(b) => self.bin_op(&b.node),
            ast::Expr::UniOp(u) => self.uni_op(&u.node),
            ast::Expr::Like(l) => self.like(&l.node),
            ast::Expr::Between(b) => self.between(&b.node),
            ast::Expr::In(i) => self.in_(&i.node),
            ast::Expr::IsType(t) => self.is_type_node(&t.node),
            ast::Expr::Overlaps(o) => self.overlaps(&o.node),
            ast::Expr::Case(c) => self.case(&c.node),
            ast::Expr::GraphMatch(_) => self.not_implemented("graph matching"),
            ast::Expr::GraphElementCall(_) => self.not_implemented("graph element functions"),
            ast::Expr::WindowCall(w) => self.window_call(w),
            ast::Expr::Map(_) => self.not_implemented("MAP constructors"),
            ast::Expr::Json(_) => self.not_implemented("JSON operators"),
            #[allow(unreachable_patterns)]
            _ => self.not_implemented("this expression"),
        }
    }

    /// A path: leading symbol steps after a variable join the variable's name (the typer splits
    /// them again where the name resolves); the other steps become path operators.
    fn path(&mut self, root: &ast::Expr, steps: &[ast::PathStep]) -> Rex {
        // Each step is a level of the plan.
        self.nested(steps.len(), |c| c.path_at(root, steps))
    }

    fn path_at(&mut self, root: &ast::Expr, steps: &[ast::PathStep]) -> Rex {
        let mut steps = steps.iter().peekable();
        let mut cur = match root {
            ast::Expr::VarRef(v) if !is_session_attribute(&v.node) => {
                let mut parts = vec![part(&v.node.name)];
                while let Some(ast::PathStep::PathProject(p)) = steps.peek() {
                    let ast::Expr::VarRef(step) = &*p.index else {
                        break;
                    };
                    parts.push(part(&step.node.name));
                    steps.next();
                }
                let identifier = Identifier::of(parts).expect("at least one part");
                Rex::Var(identifier, scope_of(&v.node))
            }
            other => self.expr(other),
        };
        for step in steps {
            cur = match step {
                ast::PathStep::PathProject(p) => match &*p.index {
                    ast::Expr::VarRef(v) => internal::to_path(cur, [&part(&v.node.name)]),
                    other => match self.expr(other) {
                        // A failed index's problem is reported; the step's outcome is unknown.
                        Rex::Error => return Rex::Error,
                        failed @ Rex::Failed(_) => return failed,
                        index => Rex::PathIndex(Box::new(cur), Box::new(index)),
                    },
                },
                ast::PathStep::PathIndex(p) => {
                    let key = self.expr(&p.index);
                    if matches!(key, Rex::Error | Rex::Failed(_)) {
                        // The key's problem is reported; the step's outcome is unknown.
                        return key;
                    }
                    if is_string_key(&p.index) {
                        Rex::PathKey(Box::new(cur), Box::new(key))
                    } else {
                        Rex::PathIndex(Box::new(cur), Box::new(key))
                    }
                }
                ast::PathStep::PathForEach | ast::PathStep::PathUnpivot => {
                    return self.not_implemented("path wildcards");
                }
                #[allow(unreachable_patterns)]
                _ => return self.not_implemented("this path step"),
            };
        }
        cur
    }

    fn lit(&mut self, l: &ast::Lit) -> Rex {
        self.nested(1, |c| c.lit_at(l))
    }

    fn lit_at(&mut self, l: &ast::Lit) -> Rex {
        match l {
            ast::Lit::Null => Rex::Lit(Value::Null, LitType::Absent),
            ast::Lit::Missing => Rex::Lit(Value::Missing, LitType::Absent),
            ast::Lit::Int8Lit(n) => int(i64::from(*n)),
            ast::Lit::Int16Lit(n) => int(i64::from(*n)),
            ast::Lit::Int32Lit(n) => int(i64::from(*n)),
            ast::Lit::Int64Lit(n) => int(*n),
            ast::Lit::DecimalLit(d) | ast::Lit::NumericLit(d) => decimal(*d),
            ast::Lit::RealLit(f) | ast::Lit::FloatLit(f) => {
                Rex::Lit(Value::from(f64::from(*f)), LitType::Double)
            }
            ast::Lit::DoubleLit(f) => Rex::Lit(Value::from(*f), LitType::Double),
            ast::Lit::BoolLit(b) => Rex::Lit(Value::from(*b), LitType::Bool),
            ast::Lit::CharStringLit(s) | ast::Lit::NationalCharStringLit(s) => {
                internal::string(s.clone())
            }
            ast::Lit::StructLit(s) => {
                let fields = s
                    .node
                    .fields
                    .iter()
                    .map(|f| (internal::string(f.first.clone()), self.lit(&f.second.node)))
                    .collect();
                Rex::Struct(fields)
            }
            ast::Lit::BagLit(b) => {
                let values = b.node.values.iter().map(|v| self.lit(v)).collect();
                Rex::Collection(CollKind::Bag, values)
            }
            ast::Lit::ListLit(l) => {
                let values = l.node.values.iter().map(|v| self.lit(v)).collect();
                Rex::Collection(CollKind::Array, values)
            }
            ast::Lit::BitStringLit(_) | ast::Lit::HexStringLit(_) => {
                self.not_implemented("bit and hex string literals")
            }
            ast::Lit::EmbeddedDocLit(..) => self.not_implemented("embedded document literals"),
            ast::Lit::TypedLit(text, ast::Type::CustomType(ty)) => {
                match datetime::literal(&ty.parts, text) {
                    Ok((value, ty)) => Rex::Lit(Value::from(value), ty),
                    Err(datetime::LitError::NotImplemented(what)) => self.not_implemented(what),
                    Err(datetime::LitError::InvalidType(why)) => {
                        self.report(Problem::new(ProblemCode::InvalidType, why));
                        Rex::Error
                    }
                    // As the reference reports it: see `ProblemCode::InternalError`.
                    Err(datetime::LitError::Rejected(why)) => {
                        self.report(Problem::new(ProblemCode::InternalError, why));
                        Rex::Error
                    }
                }
            }
            ast::Lit::TypedLit(text, ast::Type::IntervalType(q)) => {
                match interval::check_literal(text, q) {
                    // `partiql_value` holds no interval value.
                    Ok(()) => self.not_implemented("interval literals"),
                    Err(interval::IntervalError::Invalid(why)) => {
                        self.report(Problem::new(ProblemCode::InvalidType, why));
                        Rex::Error
                    }
                    // As the reference reports it: see `ProblemCode::InternalError`.
                    Err(interval::IntervalError::Rejected(why)) => {
                        self.report(Problem::new(ProblemCode::InternalError, why));
                        Rex::Error
                    }
                    Err(interval::IntervalError::NotImplemented(what)) => {
                        self.not_implemented(&what)
                    }
                }
            }
            ast::Lit::TypedLit(..) => self.not_implemented("typed literals of this type"),
            #[allow(unreachable_patterns)]
            _ => self.not_implemented("this literal"),
        }
    }
}

/// The clauses of a query that apply to its query block.
struct Block<'a> {
    order_by: Option<&'a ast::OrderByExpr>,
    limit: Option<&'a ast::Expr>,
    offset: Option<&'a ast::Expr>,
}

/// Whether the FROM relation `rel` binds a position (`AT`) or an unpivoted key or value: values
/// that need not be rows.
fn binds_non_rows(rel: &Rel) -> bool {
    match &rel.op {
        RelOp::Iterate(_) | RelOp::Unpivot(_) => true,
        RelOp::Join(left, right, ..) => binds_non_rows(left) || binds_non_rows(right),
        _ => false,
    }
}

/// `rel` under the operator `op` makes of it, with the same bindings.
fn over(rel: Rel, op: impl FnOnce(Box<Rel>) -> RelOp) -> Rel {
    let bindings = rel.bindings.clone();
    let qualifier = rel.qualifier.clone();
    Rel {
        op: op(Box::new(rel)),
        bindings,
        qualifier,
    }
}

/// The query `rex` converts to (a `SELECT VALUE`) as a scalar subquery.
fn subquery(rex: Rex) -> Rex {
    match rex {
        Rex::Select(rel) => Rex::Subquery(rel),
        other => other,
    }
}

/// Whether a query is a SELECT list or `SELECT *` (not `SELECT VALUE`).
pub(crate) fn is_sql_select(q: &ast::Query) -> bool {
    match &q.set.node {
        ast::QuerySet::Select(s) => !matches!(
            s.node.project.node.kind,
            ast::ProjectionKind::ProjectValue(_) | ast::ProjectionKind::ProjectPivot(_)
        ),
        _ => false,
    }
}

/// The qualifier of a GROUP BY key that is a path (`t.a` is qualified by `t`, `t.a.b` by
/// `t.a`): its root variable and its symbol steps but the last, as regular names.
fn qualifier_of(expr: &ast::Expr) -> Option<Vec<String>> {
    let ast::Expr::Path(p) = expr else {
        return None;
    };
    let p = &p.node;
    let mut parts = Vec::new();
    if let ast::Expr::VarRef(v) = &*p.root {
        parts.push(v.node.name.value.clone());
    }
    let before_last = p.steps.len().saturating_sub(1);
    for step in &p.steps[..before_last] {
        if let ast::PathStep::PathProject(s) = step {
            if let ast::Expr::VarRef(v) = &*s.index {
                parts.push(v.node.name.value.clone());
            }
        }
    }
    (!parts.is_empty()).then_some(parts)
}

/// The first names of a GROUP BY key's free variables ([`internal::free_var_roots`]), each
/// once, and those of them that name no FROM source of the grouped block (implicit attributes).
#[derive(Debug, Clone, Default)]
struct KeyNames {
    names: Vec<IdentPart>,
    fields: Vec<IdentPart>,
}

/// The [`KeyNames`] of the key `key` of a block whose FROM sources are `sources`, and the work
/// finding them took; `None`, the work stopped, once that is more than `limit`.
fn key_names(key: &Rex, sources: &[String], limit: usize) -> Option<(KeyNames, usize)> {
    let mut out = KeyNames::default();
    // A name is kept once by its text and whether it is regular, as names compare.
    let mut seen = HashSet::new();
    let walked = internal::free_var_roots(key, limit, &mut |p| {
        if seen.insert((p.text().to_string(), p.is_regular())) {
            out.names.push(p.clone());
        }
    })?;
    // Each name is compared with each source.
    let cost = out
        .names
        .len()
        .saturating_mul(sources.len().saturating_add(1))
        .saturating_add(walked);
    if cost > limit {
        return None;
    }
    out.fields = out
        .names
        .iter()
        .filter(|p| !sources.iter().any(|s| p.matches(s)))
        .cloned()
        .collect();
    Some((out, cost))
}

/// `rex` with each part equal to a GROUP BY key (the last of equal keys) replaced, children
/// first: in the grouped block's own projection by a local variable of the key's alias, in a
/// query block nested in it by a [`Rex::GroupKey`] of its depth, which the typer reads from the
/// grouped projection's scope, so that no nested binding captures it (#795). The typer keeps a
/// nested reference as written where a nested binding is named like one of the key's `names`,
/// or, for one of its `fields`, where a nested binding may have that field: there the name is
/// the nested block's own.
fn substitute_keys(rex: Rex, keys: &[(Rex, String)], names: &[KeyNames]) -> Rex {
    struct Keys<'k> {
        keys: &'k [(Rex, String)],
        names: &'k [KeyNames],
        /// The depth in nested query blocks of the part being rewritten.
        nested: usize,
    }
    impl internal::Rewrite for Keys<'_> {
        fn node(&mut self, r: Rex) -> Rex {
            let key = self
                .keys
                .iter()
                .zip(self.names)
                .rev()
                .find(|((k, _), _)| internal::same(k, &r));
            let Some(((_, alias), names)) = key else {
                return r;
            };
            let alias = IdentPart::regular(alias.clone());
            if self.nested == 0 {
                return Rex::Var(Identifier::new(vec![], alias), VarScope::Local);
            }
            Rex::GroupKey {
                depth: u32::try_from(self.nested).unwrap_or(u32::MAX),
                alias,
                written: Box::new(r),
                names: names.names.clone(),
                fields: names.fields.clone(),
            }
        }
        fn enter(&mut self, _: &Rel) {
            self.nested += 1;
        }
        fn leave(&mut self) {
            self.nested -= 1;
        }
    }
    let mut f = Keys {
        keys,
        names,
        nested: 0,
    };
    internal::rewrite_bottom_up(rex, &mut f)
}

/// Where a query appears: what a nested SELECT list becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Position {
    /// The statement itself.
    Top,
    /// A FROM source.
    From,
    /// Any other expression position.
    Scalar,
}

/// `name` as written in a query, delimited (an embedded `"` doubled), for a problem message: cut
/// to 200 characters before the quotes are doubled, with `...` after the closing quote when cut.
pub(crate) fn quoted(name: &str) -> String {
    const MAX: usize = 200;
    let cut = match name.char_indices().nth(MAX) {
        None => name,
        Some((at, _)) => &name[..at],
    };
    let more = if cut.len() < name.len() { "..." } else { "" };
    format!("\"{}\"{more}", cut.replace('"', "\"\""))
}

fn part(s: &ast::SymbolPrimitive) -> IdentPart {
    match s.case {
        ast::CaseSensitivity::CaseInsensitive => IdentPart::regular(s.value.clone()),
        _ => IdentPart::delimited(s.value.clone()),
    }
}

fn scope_of(v: &ast::VarRef) -> VarScope {
    match v.qualifier {
        ast::ScopeQualifier::Qualified => VarScope::Local,
        _ => VarScope::Default,
    }
}

fn var(v: &ast::VarRef) -> Rex {
    Rex::Var(Identifier::new(vec![], part(&v.name)), scope_of(v))
}

/// Whether a call is `TUPLEUNION`: by name, before any catalog lookup, so it cannot be
/// overridden; a regular name matches ignoring case, a delimited one only as `"TUPLEUNION"`, as
/// in the reference typing results.
fn is_tuple_union(name: &ast::SymbolPrimitive) -> bool {
    part(name).matches("TUPLEUNION")
}

/// Whether a bracketed path step is a key step: a string literal, or a `CAST` to `STRING`.
fn is_string_key(e: &ast::Expr) -> bool {
    match e {
        ast::Expr::Lit(l) => matches!(
            l.node,
            ast::Lit::CharStringLit(_) | ast::Lit::NationalCharStringLit(_)
        ),
        ast::Expr::Call(c) if is_cast_call(&c.node) => c.node.args.iter().any(|a| match &a.node {
            ast::CallArg::Named(n) if n.name.value.eq_ignore_ascii_case("AS") => {
                types::is_string_type(&n.value)
            }
            ast::CallArg::NamedType(n) if n.name.value.eq_ignore_ascii_case("AS") => {
                matches!(n.ty, ast::Type::StringType)
            }
            _ => false,
        }),
        _ => false,
    }
}

/// Whether a call is `CAST` (a regular name, ignoring case).
fn is_cast_call(c: &ast::Call) -> bool {
    is_regular(&c.func_name) && c.func_name.value.eq_ignore_ascii_case("CAST")
}

/// Whether a name is regular (unquoted: matched ignoring case).
fn is_regular(s: &ast::SymbolPrimitive) -> bool {
    matches!(s.case, ast::CaseSensitivity::CaseInsensitive)
}

/// The problem of a window function call outside a SELECT list or `SELECT VALUE`.
const OUTSIDE_THE_PROJECTION: &str = "window function calls outside a SELECT list or SELECT VALUE";
/// The problem of a window function call in a part of another.
const NESTED_IN_A_WINDOW: &str =
    "a window function call in the arguments, partitions or ordering of another";
/// The problem of a window function call in ORDER BY, written or copied by an alias.
const IN_ORDER_BY: &str = "window function calls in ORDER BY";

/// The rewrite of a projection's window function call values ([`Rex::WindowValue`]) to the
/// bindings of its block's windows: `base` bindings of the block's rows, then one per call, the
/// last call's first. Only the block's own values are rewritten, not those in nested blocks
/// (each resolves its own first), and a value of no call of the block is an error node.
struct WindowValues {
    base: usize,
    calls: usize,
    nested: usize,
}

impl internal::Rewrite for WindowValues {
    fn node(&mut self, r: Rex) -> Rex {
        match r {
            Rex::WindowValue(n) if self.nested == 0 => {
                let at = self
                    .calls
                    .checked_sub(1)
                    .and_then(|last| last.checked_sub(n as usize))
                    .and_then(|k| self.base.checked_add(k))
                    .and_then(|at| u32::try_from(at).ok());
                match at {
                    Some(offset) => Rex::Local { depth: 0, offset },
                    None => Rex::Error,
                }
            }
            r => r,
        }
    }
    fn enter(&mut self, _: &Rel) {
        self.nested += 1;
    }
    fn leave(&mut self) {
        self.nested -= 1;
    }
}

/// The order and null order of a sort key: `ASC NULLS LAST` unless written, `DESC` with
/// `NULLS FIRST` unless written.
fn ordering(spec: &ast::SortSpec) -> (partiql_ir::Order, partiql_ir::Nulls) {
    match (&spec.ordering_spec, &spec.null_ordering_spec) {
        (Some(ast::OrderingSpec::Desc), Some(ast::NullOrderingSpec::Last)) => {
            (partiql_ir::Order::Desc, partiql_ir::Nulls::Last)
        }
        (Some(ast::OrderingSpec::Desc), _) => (partiql_ir::Order::Desc, partiql_ir::Nulls::First),
        (_, Some(ast::NullOrderingSpec::First)) => {
            (partiql_ir::Order::Asc, partiql_ir::Nulls::First)
        }
        _ => (partiql_ir::Order::Asc, partiql_ir::Nulls::Last),
    }
}

/// The name a window partition references: a variable, or a variable with symbol steps
/// (`t.b`), not `@`-qualified; `None` for any other expression.
fn column_reference(e: &ast::Expr) -> Option<Identifier> {
    let unqualified = |v: &ast::VarRef| {
        (v.qualifier != ast::ScopeQualifier::Qualified && !is_session_attribute(v))
            .then(|| part(&v.name))
    };
    let parts = match e {
        ast::Expr::VarRef(v) => vec![unqualified(&v.node)?],
        ast::Expr::Path(p) => {
            let ast::Expr::VarRef(root) = &*p.node.root else {
                return None;
            };
            let mut parts = vec![unqualified(&root.node)?];
            for step in &p.node.steps {
                let ast::PathStep::PathProject(s) = step else {
                    return None;
                };
                let ast::Expr::VarRef(v) = &*s.index else {
                    return None;
                };
                parts.push(unqualified(&v.node)?);
            }
            parts
        }
        _ => return None,
    };
    Identifier::of(parts)
}

/// The value of an integer literal, or `None` for any other literal.
fn int_lit(l: &ast::Lit) -> Option<i64> {
    match l {
        ast::Lit::Int8Lit(n) => Some(i64::from(*n)),
        ast::Lit::Int16Lit(n) => Some(i64::from(*n)),
        ast::Lit::Int32Lit(n) => Some(i64::from(*n)),
        ast::Lit::Int64Lit(n) => Some(*n),
        _ => None,
    }
}

/// An integer literal: `INTEGER` when it fits 32 bits, else `BIGINT`.
fn int(n: i64) -> Rex {
    let ty = if i32::try_from(n).is_ok() {
        LitType::Integer
    } else {
        LitType::BigInt
    };
    Rex::Lit(Value::from(n), ty)
}

/// An exact numeric literal: `DECIMAL(p, s)` with `p` the number of digits of its unscaled value
/// (at least 1) and `s` its scale, as written. So `0.01` is `DECIMAL(1, 2)`, with the scale above
/// the precision, which SQL's exact numeric types do not allow: kept deliberately to match the
/// reference typing results.
fn decimal(d: Decimal) -> Rex {
    let digits = d.mantissa().unsigned_abs().to_string().len();
    let ty = LitType::Decimal {
        precision: digits,
        scale: d.scale() as usize,
    };
    Rex::Lit(Value::from(d), ty)
}

#[cfg(test)]
mod tests {
    use super::WindowValues;
    use crate::internal::{self, Rel, RelOp, Rex};

    #[test]
    fn window_values_resolve_only_the_blocks_own_calls() {
        let mut values = WindowValues {
            base: 1,
            calls: 2,
            nested: 0,
        };
        // The n-th call's value is the (calls - 1 - n)-th binding after the block's.
        let own = Rex::Collection(
            internal::CollKind::Array,
            vec![
                Rex::WindowValue(0),
                Rex::WindowValue(1),
                Rex::WindowValue(2),
            ],
        );
        let Rex::Collection(_, out) = internal::rewrite_bottom_up(own, &mut values) else {
            unreachable!()
        };
        assert_eq!(
            out,
            [
                Rex::Local {
                    depth: 0,
                    offset: 2
                },
                Rex::Local {
                    depth: 0,
                    offset: 1
                },
                // A value of no call of the block.
                Rex::Error,
            ]
        );
        // A value in a nested block is not the block's: it is left for the typer to report.
        let nested = Rex::Select(Box::new(Rel {
            op: RelOp::Project(
                Box::new(Rel {
                    op: RelOp::Error,
                    bindings: vec![],
                    qualifier: None,
                }),
                vec![Rex::WindowValue(0)],
            ),
            bindings: vec!["v".to_string()],
            qualifier: None,
        }));
        let out = internal::rewrite_bottom_up(nested.clone(), &mut values);
        assert_eq!(out, nested);
    }
}
