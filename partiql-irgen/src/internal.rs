//! The crate-private untyped plan: what conversion produces from the AST and the typer
//! consumes. Variables are unresolved names; binding names are known, types are not.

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
    /// `{'_n': x}`.
    Star(Rex),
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
    /// A node that could not be converted; its problem is already reported.
    Error,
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
