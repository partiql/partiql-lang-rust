//! The raw tree that the grammar's actions build. The actions never fail and never check: the checker in
//! [`reader`](super::reader) applies PLK's rules to this tree.
//!
//! A chain of steps or of operators is a list, not nested boxes, so the tree's depth grows only with nesting,
//! which the token checks bound to [`MAX_NESTING`](super::MAX_NESTING) before the parse. A path of 100,000 steps
//! is one list, and dropping it can't overflow the stack.
//!
//! Every `usize` is the index of a token in the lexer's output.

use super::ir::{BinaryOp, CompOp, DatetimeKind, ItemMethod, PathMode, UnaryOp};

pub(crate) struct RawPath {
    pub(crate) mode: PathMode,
    pub(crate) wff: Wff,
}

/// `pathWff`: an `additiveExpr` as a list, `first (op next)*`.
pub(crate) struct Wff {
    pub(crate) first: Multiplicative,
    pub(crate) rest: Vec<(BinaryOp, Multiplicative)>,
}

/// `multiplicativeExpr` as a list.
pub(crate) struct Multiplicative {
    pub(crate) first: Unary,
    pub(crate) rest: Vec<(BinaryOp, Unary)>,
}

/// `unaryExpr` as a list of prefix operators, outermost first, and an `accessorExpr`.
pub(crate) struct Unary {
    pub(crate) prefix: Vec<UnaryOp>,
    pub(crate) accessor: Accessor,
}

/// `accessorExpr` as a `pathPrimary` and its `accessorOp`s, in source order.
pub(crate) struct Accessor {
    pub(crate) primary: Primary,
    pub(crate) steps: Vec<Step>,
}

/// `pathPrimary`.
pub(crate) enum Primary {
    /// `literal`: its label and its token.
    Literal(LiteralKind, usize),
    Dollar,
    NamedVariable(usize),
    AtSign(usize),
    Last(usize),
    Parenthesized(Box<Wff>),
}

/// The labels of `literal`.
#[derive(Clone, Copy)]
pub(crate) enum LiteralKind {
    Null,
    True,
    False,
    Number,
    HexNumber,
    String,
}

/// `accessorOp`, one variant per label of `JsonPath.g4`.
pub(crate) enum Step {
    /// `MemberAccessorKey`: the token of the `keyName`.
    MemberKey(usize),
    /// `MemberAccessorString`: the `STRING` token.
    MemberString(usize),
    WildcardMember,
    ArrayAccessor(Vec<Subscript>),
    WildcardArray,
    Filter(Box<Predicate>),
    Method(Method),
}

/// `subscript`.
pub(crate) struct Subscript {
    pub(crate) from: Wff,
    pub(crate) to: Option<Wff>,
}

/// `method`. Precisions and scales are the tokens the grammar matched, which the checker reads.
pub(crate) enum Method {
    /// `MethodNoArgs`.
    NoArgs(ItemMethod),
    /// `MethodDatetime`.
    Datetime,
    /// `MethodDecimal`.
    Decimal {
        precision: Option<usize>,
        scale: Option<usize>,
    },
    /// `MethodDatetimePrecision`.
    DatetimePrecision {
        kind: DatetimeKind,
        precision: Option<usize>,
    },
}

/// `pathPredicate`: a `booleanDisjunction` as a list.
pub(crate) struct Predicate {
    pub(crate) first: Conjunction,
    pub(crate) rest: Vec<Conjunction>,
}

/// `booleanConjunction` as a list.
pub(crate) struct Conjunction {
    pub(crate) first: Negation,
    pub(crate) rest: Vec<Negation>,
}

/// `booleanNegation`.
pub(crate) enum Negation {
    Not(Delimited),
    Primary(PredicatePrimary),
}

/// `delimitedPredicate`.
pub(crate) enum Delimited {
    Exists(Box<Wff>),
    Parenthesized(Box<Predicate>),
}

/// `predicatePrimary`, with `nonDelimitedPredicate`'s labels inline.
pub(crate) enum PredicatePrimary {
    Delimited(Delimited),
    Comparison(Box<Wff>, CompOp, Box<Wff>),
    LikeRegex(Box<Wff>),
    /// The whole and the initial's token, a `STRING` or a `NAMED_VARIABLE`.
    StartsWith(Box<Wff>, usize),
    Unknown(Box<Predicate>),
}
