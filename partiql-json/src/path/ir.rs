//! The IR of a compiled SQL/JSON path. EXPERIMENTAL: the IR may change in any release.
//!
//! It is PLK 1.9.0's AST (`partiql-spi/src/main/kotlin/org/partiql/spi/internal/value/json/path/JsonPath.kt`) with
//! three changes:
//! - Named variables are slots: [`VarSlot`] indexes [`JsonPath::variables`].
//! - Literals are items of one small tape that the path owns: [`LiteralRef`] indexes it, and
//!   [`JsonPath::literal`] reads one.
//! - The path keeps its source text, which is its serialized form and the basis of `==` and `Hash`.
//!
//! Parentheses leave no node, as in PLK. A compiled path is at most [`MAX_DEPTH`](super::MAX_DEPTH) nodes deep.

use std::fmt;
use std::hash::{Hash, Hasher};

use partiql_json_item::{JsonItem, JsonView};

/// A compiled SQL/JSON path: `<JSON path expression>` in SQL:2023 §9.46. EXPERIMENTAL.
///
/// Make one with [`compile`](super::compile). It is `Send + Sync`, so one compiled path can serve every row and
/// every thread.
#[derive(Clone)]
pub struct JsonPath {
    pub(crate) mode: PathMode,
    pub(crate) root: PathExpr,
    /// The named variables, without `$`, in the order of their first use.
    pub(crate) variables: Box<[Box<str>]>,
    /// An array whose elements are the path's literals, in source order.
    pub(crate) literals: JsonItem,
    /// The path string, as the query wrote it.
    pub(crate) source: Box<str>,
}

impl JsonPath {
    /// The path mode, `lax` or `strict`.
    pub fn mode(&self) -> PathMode {
        self.mode
    }

    /// The `<JSON path wff>`.
    pub fn root(&self) -> &PathExpr {
        &self.root
    }

    /// The named variables, without `$`, in the order of their first use. [`VarSlot`] indexes this list.
    pub fn variables(&self) -> &[Box<str>] {
        &self.variables
    }

    /// The name of a variable slot, or `None` for a slot of another path.
    pub fn variable(&self, slot: VarSlot) -> Option<&str> {
        self.variables.get(slot.index()).map(|v| &**v)
    }

    /// The value of a literal: SQL/JSON null or a scalar. `None` only for a [`LiteralRef`] of another path.
    pub fn literal(&self, r: LiteralRef) -> Option<JsonView<'_>> {
        self.literals.view().get(r.index())
    }

    /// The path string, as the query wrote it.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// PLK's S-expression form of the path, such as `(lax (member $ "a"))`, for tests and debugging
    /// (`JsonPathPrinter.kt`).
    pub fn to_sexp(&self) -> String {
        super::printer::print(self)
    }
}

/// Two paths are equal when their source text and variables are. Derived equality isn't possible, because a
/// DOUBLE literal has no `Eq`.
impl PartialEq for JsonPath {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source && self.variables == other.variables
    }
}

impl Eq for JsonPath {}

impl Hash for JsonPath {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.source.hash(state);
        self.variables.hash(state);
    }
}

impl fmt::Debug for JsonPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_sexp())
    }
}

/// `<JSON path mode>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PathMode {
    /// `lax`: structural errors are relaxed (SQL:2023 §9.46 GR 1).
    Lax,
    /// `strict`: structural errors are errors.
    Strict,
}

/// A named variable's index in [`JsonPath::variables`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VarSlot(pub(crate) u32);

impl VarSlot {
    /// The slot's index in [`JsonPath::variables`].
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// A literal's index in the path's literal tape, read with [`JsonPath::literal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LiteralRef(pub(crate) u32);

impl LiteralRef {
    /// The literal's index in the path's literal tape, in source order.
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// `<JSON path wff>` and the productions it contains, in SQL:2023 §9.46.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum PathExpr {
    /// `$`, the `<JSON path context variable>`.
    Context,
    /// `@`, the current item of the innermost filter. Only inside a `<JSON path predicate>` (SR 5).
    Current,
    /// `last`, the `<JSON last subscript>`. Only inside a `<JSON subscript>` (SR 6).
    Last,
    /// `$name`, a `<JSON path named variable>`.
    Variable(VarSlot),
    /// A `<JSON path literal>`: SQL/JSON null or a scalar.
    Literal(LiteralRef),
    /// `.key` or `."key"`, the `<JSON member accessor>`.
    Member { base: Box<PathExpr>, key: Box<str> },
    /// `.*`, the `<JSON wildcard member accessor>`.
    WildcardMember { base: Box<PathExpr> },
    /// `[...]`, the `<JSON array accessor>`, with at least one subscript.
    Elements {
        base: Box<PathExpr>,
        subscripts: Box<[Subscript]>,
    },
    /// `[*]`, the `<JSON wildcard array accessor>`.
    WildcardElements { base: Box<PathExpr> },
    /// `?( ... )`, the `<JSON filter expression>`.
    Filter {
        base: Box<PathExpr>,
        predicate: Box<PathPredicate>,
    },
    /// `.method(...)`, the `<JSON item method>`.
    Method {
        base: Box<PathExpr>,
        method: ItemMethod,
    },
    /// `+x` or `-x`.
    Unary { op: UnaryOp, operand: Box<PathExpr> },
    /// `x + y`, `x - y`, `x * y`, `x / y` or `x % y`.
    Binary {
        op: BinaryOp,
        left: Box<PathExpr>,
        right: Box<PathExpr>,
    },
}

/// A `<JSON subscript>`: one index, or the range `from to to`.
#[derive(Debug, Clone)]
pub struct Subscript {
    pub(crate) from: PathExpr,
    pub(crate) to: Option<PathExpr>,
}

impl Subscript {
    /// The index, or the start of a range.
    pub fn from(&self) -> &PathExpr {
        &self.from
    }

    /// The end of a range, `None` for a single index.
    pub fn to(&self) -> Option<&PathExpr> {
        self.to.as_ref()
    }
}

/// `<JSON path predicate>` and the productions it contains, in SQL:2023 §9.46.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum PathPredicate {
    /// `exists ( ... )`.
    Exists(PathExpr),
    /// `x == y` and the other `<JSON comp op>`s.
    Comparison {
        op: CompOp,
        left: PathExpr,
        right: PathExpr,
    },
    /// `x starts with "s"` or `x starts with $v`.
    StartsWith {
        whole: PathExpr,
        initial: StartsWithInitial,
    },
    /// `( ... ) is unknown`.
    IsUnknown(Box<PathPredicate>),
    /// `! ( ... )`.
    Not(Box<PathPredicate>),
    /// `p && q`.
    And(Box<PathPredicate>, Box<PathPredicate>),
    /// `p || q`.
    Or(Box<PathPredicate>, Box<PathPredicate>),
}

/// `<JSON starts with initial>`: a string literal or a named variable.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StartsWithInitial {
    /// A string literal, its escapes decoded.
    Text(Box<str>),
    /// A named variable, by its slot in the path's variables.
    Variable(VarSlot),
}

/// `<JSON comp op>`. `!=` and `<>` are both `Ne`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CompOp {
    /// `==`.
    Eq,
    /// `!=` or `<>`.
    Ne,
    /// `<`.
    Lt,
    /// `>`.
    Gt,
    /// `<=`.
    Le,
    /// `>=`.
    Ge,
}

/// The operator of [`PathExpr::Unary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum UnaryOp {
    /// Prefix `+`.
    Plus,
    /// Prefix `-`.
    Minus,
}

/// The operator of [`PathExpr::Binary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BinaryOp {
    /// `+`.
    Add,
    /// `-`.
    Subtract,
    /// `*`.
    Multiply,
    /// `/`.
    Divide,
    /// `%`.
    Modulo,
}

/// The type a datetime item method makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DatetimeKind {
    /// `.time()`: TIME WITHOUT TIME ZONE.
    Time,
    /// `.time_tz()`: TIME WITH TIME ZONE.
    TimeTz,
    /// `.timestamp()`: TIMESTAMP WITHOUT TIME ZONE.
    Timestamp,
    /// `.timestamp_tz()`: TIMESTAMP WITH TIME ZONE.
    TimestampTz,
}

/// `<JSON method>`, other than `.datetime()`, which is not supported yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ItemMethod {
    // A variant without a comment is the method of the same name in lower case, such as `.type()`
    Type,
    Size,
    Double,
    Ceiling,
    Floor,
    Abs,
    KeyValue,
    BigInt,
    Boolean,
    Date,
    Integer,
    Number,
    String,
    /// `decimal ( [ <precision> [ , <scale> ] ] )`: a precision from 1 to 38, and a scale from 0 to the precision.
    Decimal {
        precision: Option<u8>,
        scale: Option<u8>,
    },
    /// `time`, `time_tz`, `timestamp` or `timestamp_tz`, with a precision from 0 to 9. PLK's name, so it isn't
    /// confused with `.datetime()`.
    DatetimeWithPrecision {
        kind: DatetimeKind,
        precision: Option<u8>,
    },
}
