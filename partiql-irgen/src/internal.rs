//! The crate-private untyped plan: what conversion produces from the AST and the typer
//! consumes. Variables are unresolved names; binding names are known, types are not.

use std::rc::Rc;

use partiql_catalog::typed::{IdentPart, Identifier};
use partiql_ir::QualifiedName;
use partiql_types::PartiqlShape;
use partiql_value::Value;

/// How a variable reference is looked up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VarScope {
    /// By the typer's current strategy (local bindings or tables first).
    Default,
    /// Local bindings only first (`@x`).
    Local,
}

/// The kind of a collection constructor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CollKind {
    Array,
    Bag,
}

/// An argument of `TUPLEUNION`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TupleUnionArg {
    /// An argument as written.
    Expr(Rex),
    /// The struct of `x.*` (or one source of `SELECT *`): `x` itself when it is a struct, else
    /// `{'_n': x}`, `n` the one-based position given (of the item in its SELECT list, or of the
    /// source in its FROM clause).
    Star(Rex, usize),
}

/// An untyped scalar expression.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Rex {
    /// A literal and its type.
    Lit(Value, LitType),
    /// An unresolved variable reference.
    Var(Identifier, VarScope),
    /// A resolved local variable: `depth` scopes out, binding `offset`.
    Local {
        depth: u32,
        offset: u32,
    },
    /// A resolved table and its schema.
    Table(QualifiedName, PartiqlShape),
    /// The value of the `n`-th window function call of the query block whose projection holds
    /// it (made by conversion, which resolves it to a [`Rex::Local`] once the block's windows are
    /// known; the typer reports one left unresolved as an internal error).
    WindowValue(u32),
    /// A resolved WITH element: the `n`-th element visible to the typer (made by the typer's
    /// name resolution only, never by conversion).
    With(u32),
    /// A GROUP BY key read in a query block nested in the grouped block's projection (made by
    /// conversion), `depth` query blocks (`SELECT`, subquery, row value, `PIVOT`) below it:
    /// the binding `alias` of the aggregation, looked up from the projection's scope out, so no
    /// nested binding captures it. It is `written` instead where a scope nested in that
    /// projection binds or qualifies one of `names` (the first names of the key's free
    /// variables), or, for one of `fields` (those names that are no FROM source of the grouped
    /// block: implicit attributes), has a binding that may have that field; a FROM source a
    /// nested aggregation hides from the read counts as a binding.
    GroupKey {
        depth: u32,
        alias: IdentPart,
        written: Box<Rex>,
        names: Vec<IdentPart>,
        fields: Vec<IdentPart>,
    },
    PathKey(Box<Rex>, Box<Rex>),
    PathSymbol(Box<Rex>, String),
    PathIndex(Box<Rex>, Box<Rex>),
    Collection(CollKind, Vec<Rex>),
    Struct(Vec<(Rex, Rex)>),
    TupleUnion(Vec<TupleUnionArg>),
    /// `SELECT VALUE` over `rel`; the constructor is the single binding of `rel`.
    Select(Box<Rel>),
    /// A SELECT list or `SELECT *` (a `SELECT VALUE` of a struct over `rel`) used as an
    /// expression, coerced to the value of its single column; one compared with the row value
    /// `(a, b)` too.
    Subquery(Box<Rel>),
    /// A SELECT list or `SELECT *` compared with an array constructor `[a, b]`
    /// (`<`, `<=`, `>`, `>=`, `=`, `<>`): coerced to a row value, as in the reference typing
    /// results.
    RowSubquery(Box<Rel>),
    /// `PIVOT value AT key` over the rows of a query block: `rel` is the projection of the key
    /// then the value over them.
    Pivot(Box<Rel>),
    /// A call of the scalar routine `name`, resolved by the typer.
    Call(Callee, Vec<Rex>),
    /// `CAST(operand AS target)`.
    Cast(Box<Rex>, PartiqlShape),
    /// `CASE [operand] WHEN .. THEN .. ELSE default END`: the operand of a simple `CASE`, the
    /// `WHEN` values (conditions, for a searched `CASE`) and results in order, then the `ELSE`
    /// result (`NULL` when the query has none). The typer makes each condition of a simple
    /// `CASE` an `eq` call of the operand and the `WHEN` value; the operand is shared, not
    /// copied per branch.
    Case(Option<Rc<Rex>>, Vec<(Rex, Rex)>, Box<Rex>),
    /// `COALESCE(args)`.
    Coalesce(Vec<Rex>),
    /// `NULLIF(value, nullifier)`.
    NullIf(Box<Rex>, Box<Rex>),
    /// A node that could not be converted; its problem is already reported.
    Error,
    /// A node that could not be converted (its problem is already reported) over an operand
    /// that is still typed, for the operand's own problems: an error node.
    Failed(Box<Rex>),
}

/// The routine a call names.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Callee {
    /// A routine written by name in the query, looked up along the session's routine path.
    Named(Identifier),
    /// A builtin routine an operator or special form stands for, by its hidden name without
    /// the prefix (`eq`, `is_null`, `trim_leading_chars`, ...).
    Builtin(&'static str),
    /// A builtin routine by a hidden name computed from the query (`extract_year`,
    /// `date_add_day`, ...), without the prefix.
    BuiltinNamed(String),
}

/// A call of the builtin `name` (a hidden name, without its prefix).
pub(crate) fn builtin(name: &'static str, args: Vec<Rex>) -> Rex {
    Rex::Call(Callee::Builtin(name), args)
}

/// `NOT rex`.
pub(crate) fn not(rex: Rex) -> Rex {
    builtin("not", vec![rex])
}

/// The type of a literal, decided by conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LitType {
    Bool,
    Integer,
    BigInt,
    Decimal {
        precision: usize,
        scale: usize,
    },
    Double,
    String,
    /// `NULL` and `MISSING`: absent values, typed as the bottom type.
    Absent,
    /// A `NULL` typed `INTEGER`: an unwritten length passed to a type test (`x IS CHAR`).
    NullInteger,
    /// A `NULL` typed `DYNAMIC`: the implicit `ELSE NULL` of a `CASE`.
    DynamicNull,
    /// `DATE '..'`.
    Date,
    /// `TIME(p) '..'`.
    Time(usize),
    /// `TIME(p) WITH TIME ZONE '..'`.
    TimeTz(usize),
    /// `TIMESTAMP(p) '..'`.
    Timestamp(usize),
    /// `TIMESTAMP(p) WITH TIME ZONE '..'`.
    TimestampTz(usize),
}

/// An untyped relational operator and the names of the bindings it produces.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Rel {
    pub op: RelOp,
    pub bindings: Vec<String>,
    /// The qualifier of every binding (an aggregation's: `t` in `GROUP BY t.a`), by which a
    /// qualified name `t.a` names the binding `a`.
    pub qualifier: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RelOp {
    Scan(Rex),
    /// `FROM x AS v AT i`: the values of `x` and their positions.
    Iterate(Rex),
    /// `FROM UNPIVOT x AS v AT k`: the keys and values of the struct `x`.
    Unpivot(Rex),
    Filter(Box<Rel>, Rex),
    Project(Box<Rel>, Vec<Rex>),
    /// `left JOIN right ON condition` (a comma or `CROSS JOIN` is an inner join on `TRUE`).
    Join(Box<Rel>, Box<Rel>, Rex, JoinKind),
    /// The aggregations of a query block (bound as `$agg_0`, `$agg_1`, ...), then its `GROUP BY`
    /// keys.
    Aggregate(Box<Rel>, Vec<AggCall>, Vec<Rex>),
    /// `ORDER BY`.
    Sort(Box<Rel>, Vec<SortKey>),
    /// A window function call over the input, in its window's partitions (column references)
    /// and sort keys; it binds the input's bindings, then the call's value.
    Window(Box<Rel>, WindowCall, Vec<Rex>, Vec<SortKey>),
    Limit(Box<Rel>, Rex),
    Offset(Box<Rel>, Rex),
    /// `SELECT DISTINCT`.
    Distinct(Box<Rel>),
    /// `EXCLUDE` paths, in the order written.
    Exclude(Box<Rel>, Vec<ExcludePath>),
    /// `left [OUTER] UNION | INTERSECT | EXCEPT [ALL] right`.
    SetOp {
        kind: SetKind,
        all: bool,
        outer: bool,
        left: Box<Rel>,
        right: Box<Rel>,
    },
    /// `WITH name AS (query), .. input`: the statement's query over its WITH elements, each a
    /// name and its query, in the order written.
    With(Box<Rel>, Vec<(String, Rex)>),
    /// A relation that could not be converted; its problem is already reported.
    Error,
}

/// An `EXCLUDE` path: a variable (one part, as written) and its steps.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ExcludePath {
    pub root: IdentPart,
    pub steps: Vec<ExcludeStep>,
}

/// A step of an [`ExcludePath`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ExcludeStep {
    /// `.name`: matched ignoring case.
    Symbol(String),
    /// `."name"` or `['name']`: matched exactly.
    Key(String),
    /// `[n]`.
    Index(i32),
    /// `[*]`.
    CollWildcard,
    /// `.*`.
    StructWildcard,
}

/// The kind of a set operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetKind {
    Union,
    Intersect,
    Except,
}

impl SetKind {
    /// The operator's keyword, for messages.
    pub(crate) fn keyword(self) -> &'static str {
        match self {
            SetKind::Union => "UNION",
            SetKind::Intersect => "INTERSECT",
            SetKind::Except => "EXCEPT",
        }
    }
}

/// The kind of a join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
}

/// An aggregation call: the aggregation's name as written, whether it is `DISTINCT`, and its
/// arguments (`COUNT(*)` has none).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct AggCall {
    pub name: IdentPart,
    pub distinct: bool,
    pub args: Vec<Rex>,
}

/// A window function call of [`RelOp::Window`]: its name (lowercase) and arguments.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WindowCall {
    pub name: &'static str,
    /// The name as written, for messages.
    pub written: String,
    pub args: Vec<Rex>,
    /// `IGNORE NULLS`.
    pub ignore_nulls: bool,
}

/// A sort key of `ORDER BY`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SortKey {
    pub rex: Rex,
    pub order: partiql_ir::Order,
    pub nulls: partiql_ir::Nulls,
}

/// A string literal.
pub(crate) fn string(text: impl Into<String>) -> Rex {
    Rex::Lit(Value::from(text.into()), LitType::String)
}

/// `root` followed by one path step per part: a regular part is a symbol step, a delimited part
/// a key step.
pub(crate) fn to_path<'a>(root: Rex, parts: impl IntoIterator<Item = &'a IdentPart>) -> Rex {
    parts.into_iter().fold(root, |cur, part| {
        if part.is_regular() {
            Rex::PathSymbol(Box::new(cur), part.text().to_string())
        } else {
            Rex::PathKey(Box::new(cur), Box::new(string(part.text())))
        }
    })
}

/// Whether `a` and `b` are the same expression as written: structurally equal, with each name
/// written the same (regular or delimited) in both.
pub(crate) fn same(a: &Rex, b: &Rex) -> bool {
    a == b && regular_flags(a) == regular_flags(b)
}

/// The number of nodes of `rex`, including those of the relations in it.
pub(crate) fn node_count(rex: &Rex) -> usize {
    fn child(c: Child<'_>) -> usize {
        let mut n = 1;
        match c {
            Child::Rex(r) => for_each_child(r, &mut |c| n = child(c).saturating_add(n)),
            Child::Rel(r) => for_each_rel_child(r, &mut |c| n = child(c).saturating_add(n)),
        }
        n
    }
    child(Child::Rex(rex))
}

/// Whether each name in `rex` is regular, in order (equality of names ignores it).
fn regular_flags(rex: &Rex) -> Vec<bool> {
    let mut out = Vec::new();
    visit_names(rex, &mut |p| out.push(p.is_regular()));
    out
}

fn visit_names(rex: &Rex, f: &mut dyn FnMut(&IdentPart)) {
    match rex {
        Rex::Var(id, _) | Rex::Call(Callee::Named(id), _) => id.parts().for_each(&mut *f),
        _ => {}
    }
    for_each_child(rex, &mut |c| match c {
        Child::Rex(r) => visit_names(r, f),
        Child::Rel(r) => visit_rel_names(r, f),
    });
}

fn visit_rel_names(rel: &Rel, f: &mut dyn FnMut(&IdentPart)) {
    if let RelOp::Aggregate(_, calls, _) = &rel.op {
        calls.iter().for_each(|c| f(&c.name));
    }
    for_each_rel_child(rel, &mut |c| match c {
        Child::Rex(r) => visit_names(r, f),
        Child::Rel(r) => visit_rel_names(r, f),
    });
}

/// A child of an expression or relation.
enum Child<'a> {
    Rex(&'a Rex),
    Rel(&'a Rel),
}

/// Calls `f` on each child of `rex`, in order.
fn for_each_child<'a>(rex: &'a Rex, f: &mut dyn FnMut(Child<'a>)) {
    let mut x = |r: &'a Rex| f(Child::Rex(r));
    match rex {
        Rex::Lit(..)
        | Rex::Var(..)
        | Rex::Local { .. }
        | Rex::Table(..)
        | Rex::With(_)
        | Rex::WindowValue(_)
        | Rex::Error => {}
        Rex::PathKey(a, b) | Rex::PathIndex(a, b) | Rex::NullIf(a, b) => {
            x(a);
            x(b);
        }
        Rex::PathSymbol(a, _) | Rex::Cast(a, _) | Rex::Failed(a) => x(a),
        Rex::GroupKey { written, .. } => x(written),
        Rex::Collection(_, v) | Rex::Call(_, v) | Rex::Coalesce(v) => v.iter().for_each(x),
        Rex::Struct(fields) => fields.iter().for_each(|(k, v)| {
            x(k);
            x(v);
        }),
        Rex::TupleUnion(args) => args.iter().for_each(|a| match a {
            TupleUnionArg::Expr(e) | TupleUnionArg::Star(e, _) => x(e),
        }),
        Rex::Select(rel) | Rex::Subquery(rel) | Rex::RowSubquery(rel) | Rex::Pivot(rel) => {
            f(Child::Rel(rel))
        }
        Rex::Case(operand, branches, default) => {
            if let Some(o) = operand {
                x(o);
            }
            branches.iter().for_each(|(w, t)| {
                x(w);
                x(t);
            });
            x(default);
        }
    }
}

/// Calls `f` on each child of `rel`, in order.
fn for_each_rel_child<'a>(rel: &'a Rel, f: &mut dyn FnMut(Child<'a>)) {
    match &rel.op {
        RelOp::Scan(r) | RelOp::Iterate(r) | RelOp::Unpivot(r) => f(Child::Rex(r)),
        RelOp::Filter(i, r) | RelOp::Limit(i, r) | RelOp::Offset(i, r) => {
            f(Child::Rel(i));
            f(Child::Rex(r));
        }
        RelOp::Project(i, v) => {
            f(Child::Rel(i));
            v.iter().for_each(|r| f(Child::Rex(r)));
        }
        RelOp::Join(l, r, c, _) => {
            f(Child::Rel(l));
            f(Child::Rel(r));
            f(Child::Rex(c));
        }
        RelOp::Aggregate(i, calls, groups) => {
            f(Child::Rel(i));
            calls
                .iter()
                .flat_map(|c| &c.args)
                .for_each(|r| f(Child::Rex(r)));
            groups.iter().for_each(|r| f(Child::Rex(r)));
        }
        RelOp::Sort(i, keys) => {
            f(Child::Rel(i));
            keys.iter().for_each(|k| f(Child::Rex(&k.rex)));
        }
        RelOp::Window(i, call, partitions, keys) => {
            f(Child::Rel(i));
            call.args.iter().for_each(|r| f(Child::Rex(r)));
            partitions.iter().for_each(|r| f(Child::Rex(r)));
            keys.iter().for_each(|k| f(Child::Rex(&k.rex)));
        }
        RelOp::Distinct(i) | RelOp::Exclude(i, _) => f(Child::Rel(i)),
        RelOp::SetOp { left, right, .. } => {
            f(Child::Rel(left));
            f(Child::Rel(right));
        }
        RelOp::With(i, elements) => {
            elements.iter().for_each(|(_, r)| f(Child::Rex(r)));
            f(Child::Rel(i));
        }
        RelOp::Error => {}
    }
}

/// A bottom-up rewrite ([`rewrite_bottom_up`]).
pub(crate) trait Rewrite {
    /// The node to put in place of `rex`, whose children are rewritten already.
    fn node(&mut self, rex: Rex) -> Rex;
    /// Called before the relation of a nested query block is rewritten.
    fn enter(&mut self, rel: &Rel);
    /// Called after it.
    fn leave(&mut self);
}

/// `rex` rebuilt children first (into nested query blocks too, between [`Rewrite::enter`] and
/// [`Rewrite::leave`]), each node then passed to [`Rewrite::node`].
pub(crate) fn rewrite_bottom_up(rex: Rex, f: &mut dyn Rewrite) -> Rex {
    let b = |r: Box<Rex>, f: &mut dyn Rewrite| Box::new(rewrite_bottom_up(*r, f));
    let block = |rel: Box<Rel>, f: &mut dyn Rewrite| {
        f.enter(&rel);
        let rel = rewrite_rel(*rel, f);
        f.leave();
        Box::new(rel)
    };
    let rebuilt = match rex {
        leaf @ (Rex::Lit(..)
        | Rex::Var(..)
        | Rex::Local { .. }
        | Rex::Table(..)
        | Rex::With(_)
        | Rex::WindowValue(_)
        | Rex::Error) => leaf,
        Rex::PathKey(a, k) => Rex::PathKey(b(a, f), b(k, f)),
        Rex::PathIndex(a, i) => Rex::PathIndex(b(a, f), b(i, f)),
        Rex::NullIf(a, n) => Rex::NullIf(b(a, f), b(n, f)),
        Rex::PathSymbol(a, s) => Rex::PathSymbol(b(a, f), s),
        Rex::Cast(a, t) => Rex::Cast(b(a, f), t),
        Rex::Failed(a) => Rex::Failed(b(a, f)),
        Rex::GroupKey {
            depth,
            alias,
            written,
            names,
            fields,
        } => Rex::GroupKey {
            depth,
            alias,
            written: b(written, f),
            names,
            fields,
        },
        Rex::Collection(k, v) => Rex::Collection(k, all(v, f)),
        Rex::Call(c, v) => Rex::Call(c, all(v, f)),
        Rex::Coalesce(v) => Rex::Coalesce(all(v, f)),
        Rex::Struct(fields) => Rex::Struct(
            fields
                .into_iter()
                .map(|(k, v)| (rewrite_bottom_up(k, f), rewrite_bottom_up(v, f)))
                .collect(),
        ),
        Rex::TupleUnion(args) => Rex::TupleUnion(
            args.into_iter()
                .map(|a| match a {
                    TupleUnionArg::Expr(e) => TupleUnionArg::Expr(rewrite_bottom_up(e, f)),
                    TupleUnionArg::Star(e, n) => TupleUnionArg::Star(rewrite_bottom_up(e, f), n),
                })
                .collect(),
        ),
        Rex::Select(rel) => Rex::Select(block(rel, f)),
        Rex::Subquery(rel) => Rex::Subquery(block(rel, f)),
        Rex::RowSubquery(rel) => Rex::RowSubquery(block(rel, f)),
        Rex::Pivot(rel) => Rex::Pivot(block(rel, f)),
        Rex::Case(operand, branches, default) => Rex::Case(
            operand.map(|o| Rc::new(rewrite_bottom_up(Rc::unwrap_or_clone(o), f))),
            branches
                .into_iter()
                .map(|(w, t)| (rewrite_bottom_up(w, f), rewrite_bottom_up(t, f)))
                .collect(),
            b(default, f),
        ),
    };
    f.node(rebuilt)
}

fn all(v: Vec<Rex>, f: &mut dyn Rewrite) -> Vec<Rex> {
    v.into_iter().map(|r| rewrite_bottom_up(r, f)).collect()
}

fn rewrite_rel(rel: Rel, f: &mut dyn Rewrite) -> Rel {
    let r = |x: Box<Rel>, f: &mut dyn Rewrite| Box::new(rewrite_rel(*x, f));
    let op = match rel.op {
        RelOp::Scan(x) => RelOp::Scan(rewrite_bottom_up(x, f)),
        RelOp::Iterate(x) => RelOp::Iterate(rewrite_bottom_up(x, f)),
        RelOp::Unpivot(x) => RelOp::Unpivot(rewrite_bottom_up(x, f)),
        RelOp::Filter(i, x) => RelOp::Filter(r(i, f), rewrite_bottom_up(x, f)),
        RelOp::Limit(i, x) => RelOp::Limit(r(i, f), rewrite_bottom_up(x, f)),
        RelOp::Offset(i, x) => RelOp::Offset(r(i, f), rewrite_bottom_up(x, f)),
        RelOp::Project(i, v) => RelOp::Project(r(i, f), all(v, f)),
        RelOp::Join(l, rr, c, k) => RelOp::Join(r(l, f), r(rr, f), rewrite_bottom_up(c, f), k),
        RelOp::Aggregate(i, calls, groups) => RelOp::Aggregate(
            r(i, f),
            calls
                .into_iter()
                .map(|c| AggCall {
                    args: all(c.args, f),
                    ..c
                })
                .collect(),
            all(groups, f),
        ),
        RelOp::Sort(i, keys) => RelOp::Sort(
            r(i, f),
            keys.into_iter()
                .map(|k| SortKey {
                    rex: rewrite_bottom_up(k.rex, f),
                    ..k
                })
                .collect(),
        ),
        RelOp::Window(i, call, partitions, keys) => RelOp::Window(
            r(i, f),
            WindowCall {
                args: all(call.args, f),
                ..call
            },
            all(partitions, f),
            keys.into_iter()
                .map(|k| SortKey {
                    rex: rewrite_bottom_up(k.rex, f),
                    ..k
                })
                .collect(),
        ),
        RelOp::Distinct(i) => RelOp::Distinct(r(i, f)),
        RelOp::Exclude(i, paths) => RelOp::Exclude(r(i, f), paths),
        RelOp::SetOp {
            kind,
            all,
            outer,
            left,
            right,
        } => RelOp::SetOp {
            kind,
            all,
            outer,
            left: r(left, f),
            right: r(right, f),
        },
        RelOp::With(i, elements) => {
            let elements = elements
                .into_iter()
                .map(|(n, x)| (n, rewrite_bottom_up(x, f)))
                .collect();
            RelOp::With(r(i, f), elements)
        }
        RelOp::Error => RelOp::Error,
    };
    Rel { op, ..rel }
}

/// The first part of each variable in `rex`, in nested query blocks too, but those of a query
/// block that name a binding of an input of the operator they are read in (`i` in
/// `SELECT VALUE i FROM <<x.a>> AS i`), which no name outside `rex` can be. Other names a query
/// in `rex` binds (as qualifiers of its aggregation, or across a join) are still listed. Returns
/// the work done (a unit per variable and per name it is compared with), or `None`, the walk
/// stopped, once that is more than `limit`.
pub(crate) fn free_var_roots<'a>(
    rex: &'a Rex,
    limit: usize,
    f: &mut dyn FnMut(&'a IdentPart),
) -> Option<usize> {
    /// The walk: the names bound around it, the work so far and the limit on it.
    struct Walk<'a> {
        bound: Vec<&'a [String]>,
        cost: usize,
        limit: usize,
    }
    fn rex_roots<'a>(rex: &'a Rex, w: &mut Walk<'a>, f: &mut dyn FnMut(&'a IdentPart)) {
        if w.cost > w.limit {
            return;
        }
        if let Rex::Var(id, _) = rex {
            if let Some(p) = id.parts().next() {
                // The bindings of the inputs around the variable, one slice per input, so that
                // entering an operator copies no names.
                w.cost = w
                    .bound
                    .iter()
                    .map(|b| b.len())
                    .fold(w.cost.saturating_add(1), usize::saturating_add);
                if !w.bound.iter().flat_map(|b| b.iter()).any(|b| p.matches(b)) {
                    f(p);
                }
            }
        }
        for_each_child(rex, &mut |c| match c {
            Child::Rex(r) => rex_roots(r, w, f),
            Child::Rel(r) => rel_roots(r, w, f),
        });
    }
    fn rel_roots<'a>(rel: &'a Rel, w: &mut Walk<'a>, f: &mut dyn FnMut(&'a IdentPart)) {
        if w.cost > w.limit {
            return;
        }
        // The inputs see the names around the operator; its own expressions also its inputs'.
        let outer = w.bound.len();
        let mut inputs = Vec::new();
        for_each_rel_child(rel, &mut |c| {
            if let Child::Rel(r) = c {
                rel_roots(r, w, f);
                inputs.push(r.bindings.as_slice());
            }
        });
        w.bound.extend(inputs);
        for_each_rel_child(rel, &mut |c| {
            if let Child::Rex(r) = c {
                rex_roots(r, w, f);
            }
        });
        w.bound.truncate(outer);
    }
    let mut w = Walk {
        bound: Vec::new(),
        cost: 0,
        limit,
    };
    rex_roots(rex, &mut w, f);
    (w.cost <= w.limit).then_some(w.cost)
}

/// Whether `rex` holds a nested query block.
pub(crate) fn has_query(rex: &Rex) -> bool {
    if matches!(
        rex,
        Rex::Select(_) | Rex::Subquery(_) | Rex::RowSubquery(_) | Rex::Pivot(_)
    ) {
        return true;
    }
    let mut found = false;
    for_each_child(rex, &mut |c| {
        if let Child::Rex(r) = c {
            found = found || has_query(r);
        }
    });
    found
}
