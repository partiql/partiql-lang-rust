//! Conversion of the AST into the untyped plan ([`crate::internal`]).
//!
//! A query block becomes a pipeline of relational operators (FROM, then WHERE, then the
//! projection) under a `SELECT VALUE`: a SELECT list is the `SELECT VALUE` of a struct of its
//! items, and `SELECT *` (or an `x.*` item) the `TUPLEUNION` of the structs of its sources.
//! Operators, predicates and calls become calls of routines (see [`calls`]). Constructs the
//! typer does not handle yet are reported as [`ProblemCode::NotImplemented`] and become error
//! nodes.

mod calls;
mod types;

use partiql_ast::ast;
use partiql_catalog::typed::{IdentPart, Identifier};
use partiql_value::Value;
use rust_decimal::Decimal;

use crate::internal::{self, CollKind, LitType, Rel, RelOp, Rex, TupleUnionArg, VarScope};
use crate::normalize::{
    binder, is_session_attribute, select_item_counter, star_operand, StarOperand,
};
use crate::problems::{Problem, ProblemCode};

pub(crate) struct Converter<'p> {
    problems: &'p mut Vec<Problem>,
    /// The nesting of the node being converted, in levels of the plan it becomes.
    depth: usize,
    /// Whether nesting too deep was reported (it is reported once).
    too_deep: bool,
    /// Whether the problem limit was reported (it is reported once).
    limited: bool,
}

impl<'p> Converter<'p> {
    pub(crate) fn new(problems: &'p mut Vec<Problem>) -> Self {
        Converter {
            problems,
            depth: 0,
            too_deep: false,
            limited: false,
        }
    }

    /// Runs `f` `levels` deeper; past [`crate::MAX_NESTING`] reports the nesting (once) and
    /// returns an error node instead, so that neither conversion nor typing (which follows the
    /// converted tree) recurses without bound on deeply nested query text.
    fn nested(&mut self, levels: usize, f: impl FnOnce(&mut Self) -> Rex) -> Rex {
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
            Rex::Error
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

    fn not_implemented(&mut self, what: &str) -> Rex {
        self.report(Problem::new(
            ProblemCode::NotImplemented,
            format!("not implemented yet: {what}"),
        ));
        Rex::Error
    }

    pub(crate) fn statement(&mut self, stmt: &ast::Statement) -> Rex {
        match stmt {
            ast::Statement::Query(q) => {
                if q.with.is_some() {
                    return self.not_implemented("WITH");
                }
                self.query(&q.query.node, Position::Top)
            }
            ast::Statement::Ddl(_) | ast::Statement::Dml(_) => {
                self.not_implemented("DDL and DML statements")
            }
            #[allow(unreachable_patterns)]
            _ => self.not_implemented("this statement"),
        }
    }

    fn query(&mut self, q: &ast::Query, pos: Position) -> Rex {
        if q.order_by.is_some() {
            return self.not_implemented("ORDER BY");
        }
        if q.limit_offset.is_some() {
            return self.not_implemented("LIMIT and OFFSET");
        }
        match &q.set.node {
            ast::QuerySet::Select(sel) => {
                let is_sql_select = !matches!(
                    sel.node.project.node.kind,
                    ast::ProjectionKind::ProjectValue(_) | ast::ProjectionKind::ProjectPivot(_)
                );
                if pos == Position::Scalar && is_sql_select {
                    // A SELECT list in a scalar position is coerced to a scalar subquery.
                    return self.not_implemented("subqueries");
                }
                // A query block is a SELECT over a project over a filter over a scan.
                self.nested(4, |c| c.select(&sel.node))
            }
            ast::QuerySet::Expr(e) => match pos {
                Position::From => self.rel_source(e),
                _ => self.expr(e),
            },
            ast::QuerySet::BagOp(_) => self.not_implemented("UNION, INTERSECT and EXCEPT"),
            ast::QuerySet::Values(_) => self.not_implemented("VALUES"),
            ast::QuerySet::Table(_) => self.not_implemented("TABLE"),
            #[allow(unreachable_patterns)]
            _ => self.not_implemented("this query"),
        }
    }

    /// A query block: FROM, WHERE and the projection, under a `SELECT VALUE`.
    fn select(&mut self, sel: &ast::Select) -> Rex {
        if sel.exclude.is_some() {
            return self.not_implemented("EXCLUDE");
        }
        if sel.from_let.is_some() {
            return self.not_implemented("LET");
        }
        if sel.group_by.is_some() || sel.having.is_some() {
            return self.not_implemented("GROUP BY and HAVING");
        }
        if sel.project.node.setq == Some(ast::SetQuantifier::Distinct) {
            return self.not_implemented("SELECT DISTINCT");
        }
        let Some(from) = &sel.from else {
            return self.not_implemented("a query block without FROM");
        };
        let mut rel = self.from(&from.node.source);
        if let Some(w) = &sel.where_clause {
            let predicate = self.expr(&w.node.expr);
            let bindings = rel.bindings.clone();
            rel = Rel {
                op: RelOp::Filter(Box::new(rel), predicate),
                bindings,
            };
        }
        let (constructor, name) = match &sel.project.node.kind {
            ast::ProjectionKind::ProjectValue(e) => (self.expr(e), binder(e, &mut || 1)),
            ast::ProjectionKind::ProjectList(items) => (self.select_list(items), "_1".to_string()),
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
            ast::ProjectionKind::ProjectPivot(_) => return self.not_implemented("PIVOT"),
            #[allow(unreachable_patterns)]
            _ => return self.not_implemented("this projection"),
        };
        let project = Rel {
            op: RelOp::Project(Box::new(rel), vec![constructor]),
            bindings: vec![name],
        };
        Rex::Select(Box::new(project))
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

    fn from(&mut self, source: &ast::FromSource) -> Rel {
        match source {
            ast::FromSource::FromLet(fl) => {
                let fl = &fl.node;
                let name = match &fl.as_alias {
                    Some(a) => a.value.clone(),
                    // A source without an alias is named by its binder, else `_0`. A query block
                    // has one FROM source in this part of the planner.
                    // TODO(#789): count `_0`, `_1`, ... per query block once joins are planned.
                    None => binder(&fl.expr, &mut || 0),
                };
                let unsupported = match fl.kind {
                    ast::FromLetKind::Scan if fl.at_alias.is_some() => Some("FROM ... AT"),
                    ast::FromLetKind::Scan if fl.by_alias.is_some() => Some("FROM ... BY"),
                    ast::FromLetKind::Scan => None,
                    ast::FromLetKind::Unpivot => Some("UNPIVOT"),
                    _ => Some("this FROM source"),
                };
                let op = match unsupported {
                    Some(what) => {
                        self.not_implemented(what);
                        RelOp::Error
                    }
                    None => RelOp::Scan(self.rel_source(&fl.expr)),
                };
                Rel {
                    op,
                    bindings: vec![name],
                }
            }
            ast::FromSource::Join(_) => {
                self.not_implemented("joins");
                Rel {
                    op: RelOp::Error,
                    bindings: vec![],
                }
            }
            #[allow(unreachable_patterns)]
            _ => {
                self.not_implemented("this FROM source");
                Rel {
                    op: RelOp::Error,
                    bindings: vec![],
                }
            }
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
                        ast::CallArg::Positional(e) => args.push(TupleUnionArg::Expr(self.expr(e))),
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
            ast::Expr::CallAgg(_) => self.not_implemented("aggregate calls"),
            ast::Expr::BinOp(b) => self.bin_op(&b.node),
            ast::Expr::UniOp(u) => self.uni_op(&u.node),
            ast::Expr::Like(l) => self.like(&l.node),
            ast::Expr::Between(b) => self.between(&b.node),
            ast::Expr::In(i) => self.in_(&i.node),
            ast::Expr::IsType(t) => self.is_type_node(&t.node),
            ast::Expr::Overlaps(o) => self.overlaps(&o.node),
            ast::Expr::Case(c) => self.case(&c.node),
            ast::Expr::GraphMatch(_) => self.not_implemented("graph matching"),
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
            ast::Lit::TypedLit(..) => self.not_implemented("typed literals"),
            #[allow(unreachable_patterns)]
            _ => self.not_implemented("this literal"),
        }
    }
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
