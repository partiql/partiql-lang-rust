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
#[derive(Debug, Clone)]
pub(crate) enum TupleUnionArg {
    /// An argument as written.
    Expr(Rex),
    /// The struct of `x.*` (or one source of `SELECT *`): `x` itself when it is a struct, else
    /// `{'_n': x}`, `n` the one-based position given (of the item in its SELECT list, or of the
    /// source in its FROM clause).
    Star(Rex, usize),
}

/// An untyped scalar expression.
#[derive(Debug, Clone)]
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
    PathKey(Box<Rex>, Box<Rex>),
    PathSymbol(Box<Rex>, String),
    PathIndex(Box<Rex>, Box<Rex>),
    Collection(CollKind, Vec<Rex>),
    Struct(Vec<(Rex, Rex)>),
    TupleUnion(Vec<TupleUnionArg>),
    /// `SELECT VALUE` over `rel`; the constructor is the single binding of `rel`.
    Select(Box<Rel>),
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
#[derive(Debug, Clone)]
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
}

/// An untyped relational operator and the names of the bindings it produces.
#[derive(Debug, Clone)]
pub(crate) struct Rel {
    pub op: RelOp,
    pub bindings: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum RelOp {
    Scan(Rex),
    Filter(Box<Rel>, Rex),
    Project(Box<Rel>, Vec<Rex>),
    /// A relation that could not be converted; its problem is already reported.
    Error,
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
