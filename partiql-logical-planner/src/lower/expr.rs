//! Lowering of expressions.

use ordered_float::OrderedFloat;
use partiql_ast::ast::{
    self, Between, BinOp, BinOpKind, Call, CallAgg, CallArg, CallArgNamed, Case, CaseSensitivity,
    Expr, In, IsType, Like, Lit, Overlaps, Path, PathStep, ProjectionKind, Query, QuerySet, Struct,
    UniOp, UniOpKind,
};
use partiql_ast_passes::error::AstTransformError;
use partiql_ast_passes::graph::{analyze_graph_match, element_call_outside_graph_table, GraphForm};
use partiql_catalog::call_defs::{CallArgument, CallDef};
use partiql_json::feature;
use partiql_logical as logical;
use partiql_logical::AggFunc::{AggAny, AggAvg, AggCount, AggEvery, AggMax, AggMin, AggSum};
use partiql_logical::{
    AggregateExpression, BagExpr, BetweenExpr, CastExpr, GraphColumn, GraphElementArg,
    GraphElementCallExpr, GraphMatchExpr, GraphMatchOutput, GraphPathVariable, IsTypeExpr,
    LikeMatch, LikeNonStringNonLiteralMatch, ListExpr, OverlapsExpr, PathComponent, Pattern,
    PatternMatchExpr, TupleExpr, Type, ValueExpr, VarRefType,
};
use partiql_value::BindingsName;
use std::borrow::Cow;

use super::cast;
use super::datetime::{self, DatetimeError};
use super::group_keys::attribute;
use super::json;
use super::scope::{BindingKind, Clause, Cx, Scope};
use super::{nyi, symprim_to_binding, Lowerer, Position, Result};
use crate::functions::Function;
use crate::graph::{plan_graph_pattern_label, GraphToLogical};
use crate::graph_ddl::quoted;

impl Lowerer<'_> {
    /// Lowers `expr`, resolving its names in `cx`.
    ///
    /// A SQL `SELECT` subquery is coerced to its single value (spec section 9.1). Where the position takes
    /// a collection, [`Self::lower_collection`] lowers the expression instead.
    pub(super) fn lower_expr(&mut self, expr: &Expr, cx: Cx<'_>) -> Result<ValueExpr> {
        self.check_property_expr(expr)?;
        let reads = self.read_count();
        // Lowering recurses here once per level of the query, so each arm is only a call: what an
        // arm needs is then on the stack only while that arm runs.
        let lowered = match expr {
            Expr::Lit(lit) => self.lower_lit(&lit.node),
            // A reference to an element variable of a graph match reads the current match.
            Expr::VarRef(var) => match self.graph_element_vars.get(&var.id) {
                Some((name, _)) => symprim_to_binding(name)
                    .map(|name| ValueExpr::VarRef(name, VarRefType::GraphElement)),
                None => self.resolve_var(&var.node, &cx),
            },
            Expr::BinOp(bin_op) => self.lower_bin_op(&bin_op.node, cx),
            Expr::UniOp(uni_op) => self.lower_uni_op(&uni_op.node, cx),
            Expr::Like(like) => self.lower_like(&like.node, cx),
            Expr::Between(between) => self.lower_between(&between.node, cx),
            Expr::Overlaps(overlaps) => self.lower_overlaps(&overlaps.node, cx),
            Expr::In(in_expr) => self.lower_in(&in_expr.node, cx),
            Expr::Case(case) => self.lower_case(&case.node, cx),
            Expr::Struct(tuple) => self.lower_struct(&tuple.node, cx),
            Expr::Bag(bag) => self.lower_exprs(&bag.node.values, cx).map(bag_expr),
            Expr::List(list) => self.lower_exprs(&list.node.values, cx).map(list_expr),
            Expr::Path(path) => self.lower_path(&path.node, cx),
            Expr::Call(call) => self.lower_call(&call.node, cx),
            Expr::CallAgg(call) => match self.graph_aggregates.get(&call.id).cloned() {
                Some((name, index)) => self.lower_graph_aggregate(&call.node, name, index, cx),
                None => self.lower_call_agg(&call.node, cx),
            },
            Expr::GraphMatch(graph_match) => {
                self.lower_graph_match(&graph_match.node, cx, GraphForm::Match)
            }
            Expr::GraphElementCall(call) => self.lower_graph_element_call(&call.node),
            Expr::Query(query) => self.lower_query_expr(&query.node, cx),
            Expr::IsType(is_type) => self.lower_is_type(&is_type.node, cx),
            Expr::Json(json) => self.lower_json(&json.node, cx),
            Expr::Error => Err(AstTransformError::IllegalState(
                "error node in expression".into(),
            )),
            _ => Err(nyi("Unsupported expression")),
        };
        self.key_or(lowered?, reads, &cx)
    }

    fn lower_lit(&mut self, lit: &Lit) -> Result<ValueExpr> {
        let lit = lit_to_lit(lit).unwrap_or_else(|err| {
            self.errors.push(err);
            logical::Lit::Missing
        });
        Ok(ValueExpr::Lit(Box::new(lit)))
    }

    fn lower_uni_op(&mut self, uni_op: &UniOp, cx: Cx<'_>) -> Result<ValueExpr> {
        let op = match uni_op.kind {
            UniOpKind::Pos => logical::UnaryOp::Pos,
            UniOpKind::Neg => logical::UnaryOp::Neg,
            UniOpKind::Not => logical::UnaryOp::Not,
            _ => return Err(nyi("Unsupported unary operator")),
        };
        let mut operand = self.lower_expr(&uni_op.expr, cx)?;
        // `x IS NOT STRING` parses as `NOT (x IS STRING)`. One node, as for `IS NOT DATE`
        if let (logical::UnaryOp::Not, ValueExpr::IsTypeExpr(is)) = (&op, &mut operand) {
            if !is.not && is_named_type(&is.is_type) {
                is.not = true;
                return Ok(operand);
            }
        }
        Ok(ValueExpr::UnExpr(op, Box::new(operand)))
    }

    fn lower_between(&mut self, between: &Between, cx: Cx<'_>) -> Result<ValueExpr> {
        Ok(ValueExpr::BetweenExpr(BetweenExpr {
            value: Box::new(self.lower_expr(&between.value, cx)?),
            from: Box::new(self.lower_expr(&between.from, cx)?),
            to: Box::new(self.lower_expr(&between.to, cx)?),
        }))
    }

    fn lower_overlaps(&mut self, overlaps: &Overlaps, cx: Cx<'_>) -> Result<ValueExpr> {
        Ok(ValueExpr::OverlapsExpr(OverlapsExpr::new(
            Box::new(self.lower_expr(&overlaps.lhs, cx)?),
            Box::new(self.lower_expr(&overlaps.rhs, cx)?),
        )))
    }

    fn lower_in(&mut self, in_expr: &In, cx: Cx<'_>) -> Result<ValueExpr> {
        let lhs = self.lower_expr(&in_expr.lhs, cx)?;
        let mut rhs = self.lower_collection(&in_expr.rhs, cx)?;
        if let (Expr::Query(query), ValueExpr::SubQueryExpr(subquery)) = (&*in_expr.rhs, &mut rhs) {
            // `OUTER UNION` and the like combine whole rows, so `IN` compares those
            if is_sql_select(&query.node) && !project_values(&mut subquery.plan) {
                return Ok(ValueExpr::Call(logical::CallExpr {
                    name: logical::CallName::InRows,
                    arguments: vec![lhs, rhs],
                }));
            }
        }
        Ok(ValueExpr::BinaryExpr(
            logical::BinaryOp::In,
            Box::new(lhs),
            Box::new(rhs),
        ))
    }

    fn lower_struct(&mut self, tuple: &Struct, cx: Cx<'_>) -> Result<ValueExpr> {
        let mut attrs = Vec::with_capacity(tuple.fields.len());
        let mut values = Vec::with_capacity(tuple.fields.len());
        for field in &tuple.fields {
            attrs.push(self.lower_expr(&field.first, cx)?);
            values.push(self.lower_expr(&field.second, cx)?);
        }
        Ok(ValueExpr::TupleExpr(TupleExpr { attrs, values }))
    }

    /// Lowers `expr` where a collection is expected: a FROM item, the right side of `IN`, the operand of
    /// `EXISTS`, or a whole query. A subquery there is its rows.
    pub(super) fn lower_collection(&mut self, expr: &Expr, cx: Cx<'_>) -> Result<ValueExpr> {
        match expr {
            Expr::Query(query) => {
                self.check_property_expr(expr)?;
                self.lower_subquery_in(&query.node, cx)
            }
            _ => self.lower_expr(expr, cx),
        }
    }

    fn lower_subquery_in(&mut self, query: &Query, cx: Cx<'_>) -> Result<ValueExpr> {
        let outer = self.in_aggregate_clause;
        self.in_aggregate_clause |= cx.aggregate_scope.is_some();
        let subquery = self.lower_subquery(query, cx.scope);
        self.in_aggregate_clause = outer;
        subquery
    }

    /// Lowers a subquery that is an operand or an element. `SELECT VALUE` builds a collection, which stays one.
    ///
    /// TODO: compared with an array literal, as in `[7] = (SELECT v.n FROM t AS v)`, a SQL `SELECT` is the array of
    /// its rows' values (spec section 9.1). It is a single value here.
    fn lower_query_expr(&mut self, query: &Query, cx: Cx<'_>) -> Result<ValueExpr> {
        let subquery = self.lower_subquery_in(query, cx)?;
        Ok(if is_sql_select(query) {
            ValueExpr::Call(logical::CallExpr {
                name: logical::CallName::CollToScalar,
                arguments: vec![subquery],
            })
        } else {
            subquery
        })
    }

    fn lower_is_type(&mut self, is_type: &IsType, cx: Cx<'_>) -> Result<ValueExpr> {
        let expr = Box::new(self.lower_expr(&is_type.value, cx)?);
        let ty = match datetime::is_type(&is_type.ty) {
            Ok(ty) => ty,
            Err(DatetimeError::NotYetImplemented(what)) => return Err(nyi(&what)),
            // The parser rejects these forms; a query error, should one get here.
            Err(DatetimeError::Invalid(why)) => {
                return Err(AstTransformError::Unknown(why.to_string()))
            }
        };
        Ok(ValueExpr::IsTypeExpr(IsTypeExpr {
            not: is_type.not,
            expr,
            is_type: ty,
        }))
    }

    /// Refuses what a property expression of a stored graph definition cannot hold (SQL/PGQ
    /// §9.12 SR 9)b)ii)5)).
    fn check_property_expr(&self, expr: &Expr) -> Result<()> {
        match expr {
            _ if self.position != Position::ElementProperty => Ok(()),
            Expr::Query(_) => self.refuse_in_property_graph("a subquery"),
            Expr::CallAgg(_) => self.refuse_in_property_graph("an aggregate"),
            _ => Ok(()),
        }
    }

    fn lower_exprs(&mut self, exprs: &[Box<Expr>], cx: Cx<'_>) -> Result<Vec<ValueExpr>> {
        exprs.iter().map(|e| self.lower_expr(e, cx)).collect()
    }

    /// Lowers a binary operator. A chain such as `a + b + c` nests to the left, so its left
    /// operands are lowered in a loop: a long chain takes no more stack than a short one.
    fn lower_bin_op(&mut self, bin_op: &BinOp, cx: Cx<'_>) -> Result<ValueExpr> {
        let (mut first, mut chain) = (&bin_op.lhs, vec![bin_op]);
        while let Expr::BinOp(lhs) = &**first {
            chain.push(&lhs.node);
            first = &lhs.node.lhs;
        }
        let reads = self.read_count();
        let mut lhs = self.lower_expr(first, cx)?;
        // The operators before the last can be a GROUP BY key, as `a + b` in `a + b + c`. Only those with as many
        // operators as a key are compared with the keys, as to compare each takes quadratic time.
        let operators = |expr: &ValueExpr| expr.operator_chain().1.len();
        let key_lengths: Vec<usize> = match chain.len() {
            1 => vec![],
            _ => cx
                .scope
                .levels()
                .filter_map(|scope| scope.keys.as_ref())
                .flat_map(|group| &group.keys)
                .map(|key| operators(&key.expr))
                .collect(),
        };
        let mut length = operators(&lhs);
        while let Some(op) = chain.pop() {
            if let (BinOpKind::Is, Some(is_type)) = (&op.kind, named_type_test(&op.rhs)) {
                lhs = ValueExpr::IsTypeExpr(IsTypeExpr {
                    not: false,
                    expr: Box::new(lhs),
                    is_type,
                });
            } else {
                let rhs = self.lower_expr(&op.rhs, cx)?;
                lhs = bin_op_expr(&op.kind, lhs, rhs)?;
            }
            let is_chain = matches!(lhs, ValueExpr::BinaryExpr(..));
            length = if is_chain { length + 1 } else { 0 };
            if !chain.is_empty() && key_lengths.contains(&length) {
                lhs = self.key_or(lhs, reads, &cx)?;
                if !matches!(lhs, ValueExpr::BinaryExpr(..)) {
                    length = 0;
                }
            }
        }
        Ok(lhs)
    }

    fn lower_like(&mut self, like: &Like, cx: Cx<'_>) -> Result<ValueExpr> {
        let value = Box::new(self.lower_expr(&like.value, cx)?);
        let pattern = self.lower_expr(&like.pattern, cx)?;
        let escape = match &like.escape {
            Some(escape) => self.lower_expr(escape, cx)?,
            None => ValueExpr::Lit(Box::new(logical::Lit::String(String::default()))),
        };
        let pattern = match (&pattern, &escape) {
            (ValueExpr::Lit(pattern_lit), ValueExpr::Lit(escape_lit)) => {
                match (pattern_lit.as_ref(), escape_lit.as_ref()) {
                    (logical::Lit::String(pattern), logical::Lit::String(escape)) => {
                        Some(Pattern::Like(LikeMatch {
                            pattern: pattern.clone(),
                            escape: escape.clone(),
                        }))
                    }
                    _ => None,
                }
            }
            _ => None,
        }
        .unwrap_or_else(|| {
            Pattern::LikeNonStringNonLiteral(LikeNonStringNonLiteralMatch {
                pattern: Box::new(pattern),
                escape: Box::new(escape),
            })
        });
        Ok(ValueExpr::PatternMatchExpr(PatternMatchExpr {
            value,
            pattern,
        }))
    }

    fn lower_case(&mut self, case: &Case, cx: Cx<'_>) -> Result<ValueExpr> {
        let (operand, pairs, default) = match case {
            Case::SimpleCase(c) => (Some(&c.expr), &c.cases, &c.default),
            Case::SearchedCase(c) => (None, &c.cases, &c.default),
            _ => return Err(nyi("Unsupported CASE")),
        };
        let operand = match operand {
            Some(operand) => Some(Box::new(self.lower_expr(operand, cx)?)),
            None => None,
        };
        let mut cases = Vec::with_capacity(pairs.len());
        for pair in pairs {
            let when = self.lower_expr(&pair.first, cx)?;
            let then = self.lower_expr(&pair.second, cx)?;
            cases.push((Box::new(when), Box::new(then)));
        }
        let default = match default {
            Some(default) => Some(Box::new(self.lower_expr(default, cx)?)),
            None => None,
        };
        Ok(match operand {
            Some(expr) => ValueExpr::SimpleCase(logical::SimpleCase {
                expr,
                cases,
                default,
            }),
            None => ValueExpr::SearchedCase(logical::SearchedCase { cases, default }),
        })
    }

    fn lower_path(&mut self, path: &Path, cx: Cx<'_>) -> Result<ValueExpr> {
        let reads = self.read_count();
        let root_cx = Cx {
            path_root: true,
            ..cx
        };
        let Some(attribute) = self.lower_first_attribute(path, &root_cx)? else {
            let root = self.lower_expr(&path.root, root_cx)?;
            // Around GROUP BY, `s.a` is one path, as `t.s.a` is: they can be the same key
            let joined = cx.clause == Clause::GroupBy
                || match self.column(&path.root, &root_cx)? {
                    Some(column) => cx.scope.key_column(&column).is_some(),
                    None => false,
                };
            return self.lower_path_steps(root, joined, &path.steps, cx);
        };
        if path.steps.len() == 1 {
            return Ok(attribute);
        }
        // `t.s.a` reads the attribute `a` of the key `t.s`
        let root = self.key_or(attribute, reads, &cx)?;
        self.lower_path_steps(root, true, &path.steps[1..], cx)
    }

    /// `t.a` of a path `t.a` or `t.a.b`, if `t` is a FROM variable.
    fn lower_first_attribute(&mut self, path: &Path, cx: &Cx<'_>) -> Result<Option<ValueExpr>> {
        let (Expr::VarRef(root), Some(name)) = (&*path.root, first_attribute(path)) else {
            return Ok(None);
        };
        if self.graph_element_vars.contains_key(&root.id) {
            return Ok(None);
        }
        let Some(column) = self.source(&root.node, cx)?.step(name) else {
            return Ok(None);
        };
        if let Some(lowered) = cx.scope.key_column(&column).cloned() {
            self.add_read(column, &lowered, cx);
            return Ok(Some(lowered));
        }
        let reads = self.read_count();
        let variable = self.resolve_var(&root.node, cx)?;
        let variable = self.key_or(variable, reads, cx)?;
        let is_key = self.read_count() == reads;
        let lowered = attribute(variable, name)?;
        if !is_key {
            // It reads the attribute, not all of `t`
            self.drop_reads_after(reads);
            self.add_read(column, &lowered, cx);
        }
        Ok(Some(lowered))
    }

    /// `path`, the steps after a root that is lowered to `root`. If `joined` and `root` is a path, they are part of
    /// that path. A step on a root lowering knows has type
    /// JSON is a compile error, whatever the step (`j.a`, `j['a']`, `j[0]`, `j[*]` or `j.*`), as in
    /// partiql-lang-kotlin 1.9.0 (`PlanTyper.kt:1385`, `:1431`, `:1486`, `:694`). SQL:2023's simplified accessor
    /// (§6.36) would give these a meaning, which partiql-lang-kotlin doesn't implement yet, so lowering refuses them
    /// too, an SQL NULL of type JSON included.
    fn lower_path_steps(
        &mut self,
        mut root: ValueExpr,
        joined: bool,
        path: &[PathStep],
        cx: Cx<'_>,
    ) -> Result<ValueExpr> {
        if json::is_known_json(&root) {
            self.errors
                .push(json::refuse_known_json("path step", feature::PATH_STEP));
            return Ok(ValueExpr::Lit(Box::new(logical::Lit::Missing)));
        }
        let mut steps = Vec::with_capacity(path.len());
        for step in path {
            let step = match step {
                PathStep::PathProject(step) => match &*step.index {
                    // In `a.b`, `b` is an attribute name, not a variable.
                    Expr::VarRef(var) => PathComponent::Key(symprim_to_binding(&var.node.name)?),
                    // The parser writes no other step after a dot
                    _ => return Err(nyi("Unsupported path step")),
                },
                PathStep::PathIndex(step) => self.lower_index(&step.index, cx)?,
                PathStep::PathForEach => return Err(nyi("PathStep::PathForEach")),
                PathStep::PathUnpivot => return Err(nyi("PathStep::PathUnpivot")),
                _ => return Err(nyi("Unsupported path step")),
            };
            steps.push(step);
        }
        // A key step on a NULL value is NULL, but a step on the literal NULL is MISSING, in both modes. The
        // conformance tests pin that: `(NULL).a IS MISSING` in permissive and in strict mode, and
        // `(NULL)[0] IS MISSING` in permissive mode (primitives/path.ion). A step after it is a step on MISSING, an
        // error in strict mode, as in partiql-lang-kotlin.
        if !steps.is_empty()
            && matches!(&root, ValueExpr::Lit(lit) if matches!(**lit, logical::Lit::Null))
        {
            let missing = ValueExpr::Lit(Box::new(logical::Lit::Missing));
            steps.remove(0);
            return Ok(match steps.is_empty() {
                true => missing,
                false => ValueExpr::Path(Box::new(missing), steps),
            });
        }
        if let (true, ValueExpr::Path(_, first)) = (joined, &mut root) {
            first.append(&mut steps);
            return Ok(root);
        }
        Ok(ValueExpr::Path(Box::new(root), steps))
    }

    fn lower_index(&mut self, index: &Expr, cx: Cx<'_>) -> Result<PathComponent> {
        let is_key = is_key(index);
        let index = self.lower_expr(index, cx)?;
        if let ValueExpr::Lit(lit) = &index {
            match (&**lit, is_key) {
                (logical::Lit::String(key), true) => {
                    let key = Cow::Owned(key.clone());
                    return Ok(PathComponent::Key(BindingsName::CaseSensitive(key)));
                }
                (logical::Lit::Int8(i), false) => return Ok(PathComponent::Index((*i).into())),
                (logical::Lit::Int16(i), false) => return Ok(PathComponent::Index((*i).into())),
                (logical::Lit::Int32(i), false) => return Ok(PathComponent::Index((*i).into())),
                (logical::Lit::Int64(i), false) => return Ok(PathComponent::Index(*i)),
                _ => {}
            }
        }
        Ok(match is_key {
            true => PathComponent::KeyExpr(Box::new(index)),
            false => PathComponent::IndexExpr(Box::new(index)),
        })
    }

    fn lower_call_args(
        &mut self,
        args: &[ast::AstNode<CallArg>],
        cx: Cx<'_>,
    ) -> Result<Vec<CallArgument>> {
        let mut lowered = Vec::with_capacity(args.len());
        for arg in args {
            lowered.push(match &arg.node {
                CallArg::Star() => CallArgument::Star,
                CallArg::Positional(expr) => CallArgument::Positional(self.lower_expr(expr, cx)?),
                CallArg::Named(CallArgNamed { name, value }) => {
                    CallArgument::Named(name.value.to_lowercase(), self.lower_expr(value, cx)?)
                }
                CallArg::PositionalType(_) => return Err(nyi("PositionalType call argument")),
                CallArg::NamedType(_) => return Err(nyi("NamedType call argument")),
                _ => return Err(nyi("Unsupported call argument")),
            });
        }
        Ok(lowered)
    }

    fn lower_call(&mut self, call: &Call, cx: Cx<'_>) -> Result<ValueExpr> {
        let name = call.func_name.value.to_lowercase();
        if name == "cast" {
            if let [operand, target] = call.args.as_slice() {
                if let (CallArg::Positional(operand), true) =
                    (&operand.node, cast::is_target(&target.node))
                {
                    return self.lower_cast(operand, &target.node, cx);
                }
            }
        }
        // Any other call with a type argument (e.g. `CAN_CAST(x AS INT)`) has no lowering yet.
        // Lower its other arguments, so that errors in them are reported, then report the call
        // as not implemented and keep lowering, to report further errors too.
        // TODO: once CAN_CAST, TRY_CAST, CAN_LOSSLESS_CAST and type arguments of other calls are
        // lowered, a character string length of 0 there must be the lowering error it is in a
        // CAST target (`cast::invalid_char_length`), as partiql-irgen's type walk reports it.
        if call
            .args
            .iter()
            .any(|a| matches!(a.node, CallArg::PositionalType(_) | CallArg::NamedType(_)))
        {
            for arg in &call.args {
                match &arg.node {
                    CallArg::Positional(expr)
                    | CallArg::Named(CallArgNamed { value: expr, .. }) => {
                        self.lower_expr(expr, cx)?;
                    }
                    _ => {}
                }
            }
            self.errors
                .push(AstTransformError::NotYetImplemented(format!(
                    "`{name}` with a type argument"
                )));
            return Ok(ValueExpr::Lit(Box::new(logical::Lit::Missing)));
        }
        let args = match call.args.as_slice() {
            // Its operand is a table subquery (SQL:2023 part 2, 8.10)
            [ast::AstNode {
                node: CallArg::Positional(expr),
                ..
            }] if name == "exists" => {
                vec![CallArgument::Positional(self.lower_collection(expr, cx)?)]
            }
            args => self.lower_call_args(args, cx)?,
        };
        // The planner's own functions are deterministic. One the catalog adds may not be, and a
        // table function may read a file or run a command, so a stored definition calls neither
        // (§9.12 SR 9)b)ii)7)).
        if self.fnsym_tab.lookup(&name).is_none() && self.catalog.get_function(&name).is_some() {
            self.refuse_in_property_graph(&format!(
                "a call of {}: only built-in functions can be called",
                quoted(&call.func_name)
            ))?;
        }
        let call_def_to_vexpr = |call_def: &CallDef| call_def.lookup(&args, &name);
        let expr = self
            .fnsym_tab
            .lookup(&name)
            .map(call_def_to_vexpr)
            .or_else(|| {
                self.catalog
                    .get_function(&name)
                    .map(|e| e.resolve(&name, &args))
            })
            .map(|res| res.map_err(Into::into))
            .unwrap_or_else(|| Err(json::function_not_found(&call.func_name, &name)));
        // Report the error but keep lowering, to report further errors too.
        Ok(expr.unwrap_or_else(|err| {
            self.errors.push(err);
            ValueExpr::Lit(Box::new(logical::Lit::Missing))
        }))
    }

    /// Lowers `CAST(operand AS target)`. A target with no plan yet is reported as not
    /// implemented, after lowering the operand (so that its errors are reported too), and
    /// lowering goes on, to report further errors.
    fn lower_cast(&mut self, operand: &Expr, target: &CallArg, cx: Cx<'_>) -> Result<ValueExpr> {
        let expr = self.lower_expr(operand, cx)?;
        Ok(self.cast_to(expr, target))
    }

    fn cast_to(&mut self, expr: ValueExpr, target: &CallArg) -> ValueExpr {
        // a length outside 1 to 2147483647 is a lowering error (`Unknown`: no variant is added
        // to the public `AstTransformError` for it)
        // TODO: once MAP key and value types are lowered (`cast::target` reports them as not
        // implemented), a character string length of 0 in them must be this lowering error too.
        if let Some(why) = cast::invalid_char_length(target) {
            self.errors.push(AstTransformError::Unknown(why));
            return ValueExpr::Lit(Box::new(logical::Lit::Missing));
        }
        // RFC 0107's CAST table, from SQL:2023 §6.13: only a value of type JSON casts to JSON, unchanged, and a NULL
        // literal gives SQL NULL of type JSON. A value of type JSON casts to nothing else. A cast whose types are
        // known here is decided here, and the others when the query runs (`Type::JsonType`).
        if cast::is_json(target) {
            return match (&expr, json::known_type(&expr)) {
                (_, Some(json::Known::Json)) => expr,
                (ValueExpr::Lit(lit), _) if matches!(**lit, logical::Lit::Null) => ValueExpr::Json(
                    logical::JsonExpr::Parse(logical::JsonParseExpr::new(Box::new(expr), false)),
                ),
                (_, Some(known)) => {
                    self.errors.push(json::undefined_cast(
                        known.name(),
                        "JSON",
                        "Use JSON(text) to parse JSON text.",
                    ));
                    ValueExpr::Lit(Box::new(logical::Lit::Missing))
                }
                (_, None) => ValueExpr::CastExpr(CastExpr::new(Box::new(expr), Type::JsonType)),
            };
        }
        match cast::target(target) {
            Ok(as_type) if json::is_known_json(&expr) => {
                self.errors.push(json::undefined_cast(
                    "JSON",
                    &as_type.name(),
                    "Use JSON_VALUE with RETURNING to read a value of type JSON as an SQL value.",
                ));
                ValueExpr::Lit(Box::new(logical::Lit::Missing))
            }
            Ok(as_type) => ValueExpr::CastExpr(CastExpr::new(Box::new(expr), as_type)),
            Err(what) => {
                self.errors.push(AstTransformError::NotYetImplemented(what));
                ValueExpr::Lit(Box::new(logical::Lit::Missing))
            }
        }
    }

    /// An aggregate over a group variable of a graph match, such as `SUM(e.w)`: a collection
    /// aggregate over the list of its argument for each element of the group, in path order
    /// (SQL/PGQ §6.3 SR 2c). It is per match, not per GROUP BY group.
    fn lower_graph_aggregate(
        &mut self,
        call: &CallAgg,
        variable: String,
        index: usize,
        cx: Cx<'_>,
    ) -> Result<ValueExpr> {
        let mut args = self.lower_call_args(&call.args, cx)?;
        let (setq, expr) = match args.pop() {
            Some(CallArgument::Positional(expr)) => (logical::SetQuantifier::All, expr),
            Some(CallArgument::Named(quantifier, expr)) if quantifier == "all" => {
                (logical::SetQuantifier::All, expr)
            }
            Some(CallArgument::Named(quantifier, expr)) if quantifier == "distinct" => {
                (logical::SetQuantifier::Distinct, expr)
            }
            _ => return Err(nyi("this argument of an aggregate in a graph pattern")),
        };
        let name = call.func_name.value.to_lowercase();
        let name = match aggregate(&name) {
            Some(AggAvg) => logical::CallName::CollAvg(setq),
            Some(AggCount) => logical::CallName::CollCount(setq),
            Some(AggMax) => logical::CallName::CollMax(setq),
            Some(AggMin) => logical::CallName::CollMin(setq),
            Some(AggSum) => logical::CallName::CollSum(setq),
            Some(AggAny) => logical::CallName::CollAny(setq),
            Some(AggEvery) => logical::CallName::CollEvery(setq),
            _ => return Err(AstTransformError::UnsupportedFunction(name)),
        };
        let group = ValueExpr::GraphGroup(Box::new(logical::GraphGroupExpr::new(
            GraphElementArg::new(variable, index),
            Box::new(expr),
        )));
        Ok(ValueExpr::Call(logical::CallExpr {
            name,
            arguments: vec![group],
        }))
    }

    /// Lowers an SQL aggregate call (`SUM(b)`, not the `COLL_` functions) to a reference to the
    /// value the GROUP BY computes for it: `SELECT a, SUM(b) FROM t GROUP BY a` becomes
    /// `SELECT a, $__agg_1 FROM t GROUP BY a` with `$__agg_1 = SUM(b)` on the GROUP BY.
    fn lower_call_agg(&mut self, call: &CallAgg, cx: Cx<'_>) -> Result<ValueExpr> {
        // The argument is evaluated per input row: it sees the names from before GROUP BY,
        // and no SELECT aliases. A clause that can hold an aggregate (SELECT, HAVING, ORDER BY)
        // sets `aggregate_scope` via `Cx::aggregates_over`. It is unset everywhere else.
        let Some(scope) = cx.aggregate_scope else {
            return Err(AstTransformError::AggregateNotAllowed {
                aggregate: quoted(&call.func_name),
                place: cx.aggregate_place(self.in_aggregate_clause),
            });
        };
        let arg_cx = Cx {
            scope,
            clause: Clause::AggregateArgument,
            aggregate_scope: None,
            select_aliases: None,
            ..cx
        };
        let mut args = self.lower_call_args(&call.args, arg_cx)?;
        let name = call.func_name.value.to_lowercase();
        let new_name = self.fresh_agg_name();

        // The set quantifier defaults to `ALL`.
        let (setq, expr) = match args.pop() {
            Some(CallArgument::Positional(expr)) => (logical::SetQuantifier::All, expr),
            Some(CallArgument::Named(quantifier, expr)) => match quantifier.as_str() {
                "all" => (logical::SetQuantifier::All, expr),
                "distinct" => (logical::SetQuantifier::Distinct, expr),
                _ => {
                    return Err(AstTransformError::IllegalState(
                        "Invalid set quantifier".to_string(),
                    ))
                }
            },
            Some(CallArgument::Star) => (
                logical::SetQuantifier::All,
                ValueExpr::Lit(Box::new(logical::Lit::Int8(1))),
            ),
            Some(_) => return Err(nyi("Unsupported aggregate argument")),
            None => return Err(AstTransformError::IllegalState("env is empty".to_string())),
        };
        let func = match aggregate(&name) {
            Some(func) => func,
            None => {
                // Report the error but keep lowering, to report further errors too.
                self.errors
                    .push(AstTransformError::UnsupportedFunction(name));
                AggAvg
            }
        };
        self.aggs.push(AggregateExpression {
            name: new_name.clone(),
            expr,
            func,
            setq,
        });
        Ok(ValueExpr::VarRef(
            BindingsName::CaseSensitive(Cow::Owned(new_name)),
            VarRefType::Local,
        ))
    }

    /// `<graph> MATCH <pattern>`, written in `form`: predicates in the pattern, and the
    /// `COLUMNS` of a `GRAPH_TABLE`, see its node and edge variables.
    pub(super) fn lower_graph_match(
        &mut self,
        graph_match: &ast::GraphMatch,
        cx: Cx<'_>,
        form: GraphForm,
    ) -> Result<ValueExpr> {
        self.refuse_in_property_graph("a graph match")?;
        let analysis = match analyze_graph_match(graph_match, form) {
            Ok(analysis) => analysis,
            Err(mut errors) => {
                let first = errors.remove(0);
                self.errors.extend(errors);
                return Err(first);
            }
        };
        for (id, aggregate) in &analysis.aggregates {
            let name = analysis.variables[aggregate.variable].name.value.clone();
            self.graph_aggregates
                .insert(*id, (name, aggregate.variable));
        }
        let value = Box::new(match self.property_graph(&graph_match.expr)? {
            Some(graph) => graph,
            None => self.lower_expr(&graph_match.expr, cx)?,
        });
        let mut pattern_scope = Scope::graph(cx.scope);
        let kind = match form {
            GraphForm::Match => BindingKind::Graph,
            GraphForm::GraphTable => BindingKind::GraphElement,
            _ => {
                return Err(AstTransformError::IllegalState(format!(
                    "graph form {form:?} has no planning"
                )))
            }
        };
        for variable in &analysis.variables {
            pattern_scope.bind_graph(&variable.name, &variable.other_spellings, kind);
        }
        // A path variable hides an outer name with the same name, as an element variable does.
        for path in &analysis.paths {
            pattern_scope.bind_graph(&path.name, &[], kind);
        }
        // Path variables follow the element variables in `GraphMatchExpr::variables`.
        let elements = analysis.variables.len();
        for (id, reference) in &analysis.references {
            let name = analysis.variables[reference.variable].name.clone();
            self.graph_element_vars
                .insert(*id, (name, reference.variable));
        }
        if form == GraphForm::GraphTable {
            for (id, path) in &analysis.path_references {
                let name = analysis.paths[*path].name.clone();
                self.graph_path_vars.insert(*id, (name, elements + path));
            }
        }
        let pattern = GraphToLogical::new(&analysis, |expr: &Expr, unreadable: &[_]| {
            let refusing = pattern_scope.refusing(unreadable);
            let scope = refusing.as_ref().unwrap_or(&pattern_scope);
            self.lower_expr(expr, Cx::new(scope, Clause::Graph))
        })
        .plan_graph_match(graph_match)?;

        let output = match (form, &graph_match.shape.cols) {
            (GraphForm::GraphTable, Some(cols)) => {
                let mut columns = Vec::with_capacity(cols.node.columns.len());
                for (column, name) in cols.node.columns.iter().zip(&analysis.columns) {
                    let ast::GraphTableColumnDef::Expr(expr, _) = column else {
                        return Err(nyi("x.* in GRAPH_TABLE COLUMNS"));
                    };
                    columns.push(GraphColumn::new(
                        name.value.clone(),
                        self.lower_expr(expr, Cx::new(&pattern_scope, Clause::Graph))?,
                    ));
                }
                GraphMatchOutput::Columns(columns)
            }
            _ => GraphMatchOutput::Payloads,
        };
        let paths = analysis
            .paths
            .iter()
            .enumerate()
            .map(|(i, p)| GraphPathVariable::new(elements + i, p.pattern))
            .collect();
        let variables = analysis.variables.into_iter().map(|v| v.name.value);
        let variables = variables
            .chain(analysis.paths.into_iter().map(|p| p.name.value))
            .collect();
        Ok(ValueExpr::GraphMatch(Box::new(
            GraphMatchExpr::new(value, pattern, output)
                .with_variables(variables)
                .with_paths(paths),
        )))
    }

    /// A graph element function or predicate. The graph pass has checked its arguments inside
    /// a `GRAPH_TABLE`, so an argument that is not an element variable, or for `PATH_LENGTH` a
    /// path variable, is one outside it.
    fn lower_graph_element_call(&mut self, call: &ast::GraphElementCall) -> Result<ValueExpr> {
        let vars = if call.func == ast::GraphElementFn::PathLength {
            &self.graph_path_vars
        } else {
            &self.graph_element_vars
        };
        let mut args = Vec::with_capacity(call.args.len());
        for arg in &call.args {
            match &**arg {
                Expr::VarRef(var) => match vars.get(&var.id) {
                    Some((name, index)) => {
                        args.push(GraphElementArg::new(name.value.clone(), *index))
                    }
                    None => return Err(element_call_outside_graph_table(&call.func)),
                },
                _ => return Err(element_call_outside_graph_table(&call.func)),
            }
        }
        let (func, not) = match &call.func {
            ast::GraphElementFn::ElementId => (logical::GraphElementFn::ElementId, false),
            ast::GraphElementFn::Same => (logical::GraphElementFn::Same, false),
            ast::GraphElementFn::AllDifferent => (logical::GraphElementFn::AllDifferent, false),
            ast::GraphElementFn::PropertyExists(name) => (
                logical::GraphElementFn::PropertyExists(symprim_to_binding(name)?),
                false,
            ),
            ast::GraphElementFn::IsLabeled { label, not } => (
                logical::GraphElementFn::IsLabeled(plan_graph_pattern_label(Some(&label.node))?),
                *not,
            ),
            ast::GraphElementFn::IsDirected { not } => (logical::GraphElementFn::IsDirected, *not),
            ast::GraphElementFn::IsSourceOf { not } => (logical::GraphElementFn::IsSourceOf, *not),
            ast::GraphElementFn::IsDestinationOf { not } => {
                (logical::GraphElementFn::IsDestinationOf, *not)
            }
            ast::GraphElementFn::PathLength => (logical::GraphElementFn::PathLength, false),
            _ => return Err(nyi("graph element function")),
        };
        let call = ValueExpr::GraphElementCall(Box::new(GraphElementCallExpr::new(func, args)));
        Ok(if not {
            ValueExpr::UnExpr(logical::UnaryOp::Not, Box::new(call))
        } else {
            call
        })
    }
}

/// `lhs <kind> rhs`, of lowered operands.
fn bin_op_expr(kind: &BinOpKind, lhs: ValueExpr, rhs: ValueExpr) -> Result<ValueExpr> {
    if *kind == BinOpKind::Is {
        let is_type = match &rhs {
            ValueExpr::Lit(lit) => match lit.as_ref() {
                logical::Lit::Null => logical::Type::NullType,
                logical::Lit::Missing => logical::Type::MissingType,
                _ => return Err(nyi("Unsupported rhs literal for `IS`")),
            },
            _ => return Err(nyi("Unsupported rhs for `IS`")),
        };
        return Ok(ValueExpr::IsTypeExpr(IsTypeExpr {
            not: false,
            expr: Box::new(lhs),
            is_type,
        }));
    }
    let op = match kind {
        BinOpKind::Add => logical::BinaryOp::Add,
        BinOpKind::Div => logical::BinaryOp::Div,
        BinOpKind::Exp => logical::BinaryOp::Exp,
        BinOpKind::Mod => logical::BinaryOp::Mod,
        BinOpKind::Mul => logical::BinaryOp::Mul,
        BinOpKind::Sub => logical::BinaryOp::Sub,
        BinOpKind::And => logical::BinaryOp::And,
        BinOpKind::Or => logical::BinaryOp::Or,
        BinOpKind::Concat => logical::BinaryOp::Concat,
        BinOpKind::Eq => logical::BinaryOp::Eq,
        BinOpKind::Gt => logical::BinaryOp::Gt,
        BinOpKind::Gte => logical::BinaryOp::Gteq,
        BinOpKind::Lt => logical::BinaryOp::Lt,
        BinOpKind::Lte => logical::BinaryOp::Lteq,
        BinOpKind::Ne => logical::BinaryOp::Neq,
        BinOpKind::Ampersand => logical::BinaryOp::BitwiseAnd,
        _ => return Err(nyi("Unsupported binary operator")),
    };
    Ok(ValueExpr::BinaryExpr(op, Box::new(lhs), Box::new(rhs)))
}

fn list_expr(elements: Vec<ValueExpr>) -> ValueExpr {
    match literals(&elements) {
        Some(literals) => ValueExpr::Lit(Box::new(logical::Lit::List(literals))),
        None => ValueExpr::ListExpr(ListExpr { elements }),
    }
}

fn bag_expr(elements: Vec<ValueExpr>) -> ValueExpr {
    match literals(&elements) {
        Some(literals) => ValueExpr::Lit(Box::new(logical::Lit::Bag(literals))),
        None => ValueExpr::BagExpr(BagExpr { elements }),
    }
}

/// The elements of a list or bag that is a literal except that some of its numbers have a sign, such as `[-1, 2]`: the
/// parser reads `-1` as an operator and a literal. The negation of the smallest integer is out of range, so it isn't one.
fn literals(elements: &[ValueExpr]) -> Option<Vec<logical::Lit>> {
    let min = ValueExpr::Lit(Box::new(logical::Lit::Int64(i64::MIN)));
    let literal = |element: &ValueExpr| match element {
        ValueExpr::UnExpr(logical::UnaryOp::Neg, operand) if **operand == min => None,
        _ => json::literal_of(element),
    };
    elements.iter().map(literal).collect()
}

pub(super) fn lit_to_lit(lit: &Lit) -> Result<logical::Lit> {
    fn tuple_pair(field: &ast::LitField) -> Option<Result<(String, logical::Lit)>> {
        let key = field.first.clone();
        match &field.second.node {
            Lit::Missing => None,
            value => match lit_to_lit(value) {
                Ok(value) => Some(Ok((key, value))),
                Err(e) => Some(Err(e)),
            },
        }
    }

    let val = match lit {
        Lit::Null => logical::Lit::Null,
        Lit::Missing => logical::Lit::Missing,
        Lit::Int8Lit(n) => logical::Lit::Int8(*n),
        Lit::Int16Lit(n) => logical::Lit::Int16(*n),
        Lit::Int32Lit(n) => logical::Lit::Int32(*n),
        Lit::Int64Lit(n) => logical::Lit::Int64(*n),
        Lit::DecimalLit(d) => logical::Lit::Decimal(*d),
        Lit::NumericLit(n) => logical::Lit::Decimal(*n),
        Lit::RealLit(f) => logical::Lit::Double(OrderedFloat::from(*f as f64)),
        Lit::FloatLit(f) => logical::Lit::Double(OrderedFloat::from(*f as f64)),
        Lit::DoubleLit(f) => logical::Lit::Double(OrderedFloat::from(*f)),
        Lit::BoolLit(b) => logical::Lit::Bool(*b),
        Lit::EmbeddedDocLit(s, _typ) => {
            // TODO fix type for boxed variants
            logical::Lit::Variant(s.clone().into_bytes(), "Ion".to_string())
        }
        Lit::CharStringLit(s) => logical::Lit::String(s.clone()),
        Lit::NationalCharStringLit(s) => logical::Lit::String(s.clone()),
        Lit::BitStringLit(_) => return Err(nyi("Lit::BitStringLit")),
        Lit::HexStringLit(_) => return Err(nyi("Lit::HexStringLit")),
        Lit::BagLit(b) => {
            let bag: Result<_> = b.node.values.iter().map(lit_to_lit).collect();
            logical::Lit::Bag(bag?)
        }
        Lit::ListLit(l) => {
            let l: Result<_> = l.node.values.iter().map(lit_to_lit).collect();
            logical::Lit::List(l?)
        }
        Lit::StructLit(s) => {
            let tuple: Result<_> = s.node.fields.iter().filter_map(tuple_pair).collect();
            logical::Lit::Struct(tuple?)
        }
        Lit::TypedLit(text, ty) => super::literal::typed_lit(text, ty)?,
        _ => return Err(nyi("literal variant")),
    };
    Ok(val)
}

/// Whether `e` in `a[e]` names an attribute. Its form decides: a string literal or an explicit `CAST` to STRING does,
/// and anything else is a position, a variable included, even if it turns out to be a string (the specification's
/// section on tuple navigation with array notation).
fn is_key(e: &Expr) -> bool {
    match e {
        Expr::Lit(lit) => matches!(
            lit.node,
            Lit::CharStringLit(_) | Lit::NationalCharStringLit(_)
        ),
        Expr::Call(call) if call.node.func_name.value.eq_ignore_ascii_case("cast") => {
            call.node.args.iter().any(|arg| {
                cast::is_target(&arg.node) && cast::target(&arg.node) == Ok(Type::StringType)
            })
        }
        _ => false,
    }
}

/// The `a` of a path `t.a` or `t.a.b`, whose root is a name.
pub(super) fn first_attribute(path: &Path) -> Option<&ast::SymbolPrimitive> {
    let (Expr::VarRef(_), Some(PathStep::PathProject(step))) = (&*path.root, path.steps.first())
    else {
        return None;
    };
    match &*step.index {
        Expr::VarRef(attribute) => Some(&attribute.node.name),
        _ => None,
    }
}

/// The SQL aggregate named `name`, in lowercase: one list for GROUP BY aggregates and for
/// aggregates over a graph group variable.
fn aggregate(name: &str) -> Option<logical::AggFunc> {
    Some(match name {
        "avg" => AggAvg,
        "count" => AggCount,
        "max" => AggMax,
        "min" => AggMin,
        "sum" => AggSum,
        "any" | "some" => AggAny,
        "every" => AggEvery,
        _ => return None,
    })
}

/// The type that `rhs` names in `<expr> IS <rhs>`, if it is one of [`NAMED_TYPES`]. A quoted name is no
/// type, and any other name has no plan yet.
fn named_type_test(rhs: &Expr) -> Option<logical::Type> {
    let Expr::VarRef(var) = rhs else {
        return None;
    };
    let name = &var.node.name;
    if name.case != CaseSensitivity::CaseInsensitive {
        return None;
    }
    NAMED_TYPES
        .iter()
        .find_map(|(n, ty)| name.value.eq_ignore_ascii_case(n).then(|| ty.clone()))
}

/// The types an `IS` names that the parser reads as a variable.
const NAMED_TYPES: [(&str, logical::Type); 3] = [
    ("STRING", logical::Type::StringType),
    ("STRUCT", logical::Type::StructType),
    ("LIST", logical::Type::ListType),
];

fn is_named_type(ty: &logical::Type) -> bool {
    NAMED_TYPES.iter().any(|(_, named)| named == ty)
}

/// Whether `query` is a SQL `SELECT`, of a list or of `*`, and not a `SELECT VALUE`.
fn is_sql_select(query: &Query) -> bool {
    matches!(
        &query.set.node,
        QuerySet::Select(select) if matches!(
            select.node.project.node.kind,
            ProjectionKind::ProjectStar | ProjectionKind::ProjectList(_)
        )
    )
}

/// Rewrites `plan`, a SQL `SELECT` on the right of an `IN`, to give the values that `IN` compares and
/// not structs of them: `SELECT a` becomes `SELECT VALUE a`, and `SELECT a, b` becomes
/// `SELECT VALUE [a, b]`. Returns whether each row is then a single value, for a plain `IN`. The
/// columns of `SELECT *` are not known here, so its rows stay structs.
///
/// A row without the column gives MISSING, which makes the comparison unknown, as NULL does.
fn project_values(plan: &mut logical::LogicalPlan<logical::BindingsOp>) -> bool {
    // A nested query has its own plan, so the `SELECT` is the only projection in this one.
    let mut projects = plan
        .operators_by_id()
        .filter(|(_, op)| matches!(op, logical::BindingsOp::Project(_)))
        .map(|(id, _)| id);
    let project = projects.next();
    debug_assert!(projects.next().is_none(), "one SELECT has one projection");
    drop(projects);
    let Some(op) = project.and_then(|id| plan.operator_as_mut(id)) else {
        return false;
    };
    let logical::BindingsOp::Project(project) = op else {
        return false;
    };
    let mut elements: Vec<ValueExpr> = project.exprs.drain(..).map(|(_, expr)| expr).collect();
    let is_single = elements.len() == 1;
    let expr = if is_single {
        elements.remove(0)
    } else {
        ValueExpr::ListExpr(ListExpr { elements })
    };
    *op = logical::BindingsOp::ProjectValue(logical::ProjectValue { expr });
    is_single
}
