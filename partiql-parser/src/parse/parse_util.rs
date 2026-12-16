use partiql_ast::ast;

use crate::parse::parser_state::ParserState;
use crate::ParseError;
use bitflags::bitflags;
use partiql_ast::ast::{Expr, Lit};
use partiql_common::node::{IdAnnotated, NodeId, NodeIdGenerator};
use partiql_common::syntax::location::{ByteOffset, BytePosition};
use partiql_common::syntax::metadata::LocationMap;

bitflags! {
    /// Set of AST node attributes to use as synthesized attributes.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(crate) struct Attrs: u8 {
        const LIT = 0b0000_0001;
        /// A parenthesized expression, `( e )`: set where it is reduced and dropped by every
        /// rule that builds a node around it, so it holds only for a value written alone in
        /// parentheses.
        const PAREN = 0b0000_0010;

        const INTERSECTABLE = Self::LIT.bits();
        const UNIONABLE = 0;
    }
}

impl Attrs {
    /// Combine attributes from two nodes.
    #[inline]
    pub fn synthesize(self, other: Self) -> Attrs {
        ((self & Attrs::INTERSECTABLE) & (other & Attrs::INTERSECTABLE))
            | ((self & Attrs::UNIONABLE) | (other & Attrs::UNIONABLE))
    }
}

/// Wrapper attaching synthesized attributes `Attrs` with an AST node.
pub(crate) struct Synth<T> {
    pub(crate) data: T,
    pub(crate) attrs: Attrs,
}

impl<T> Synth<T> {
    #[inline]
    fn new(data: T, attrs: Attrs) -> Self {
        Synth { data, attrs }
    }

    #[inline]
    pub fn empty(data: T) -> Self {
        Self::new(data, Attrs::empty())
    }

    #[inline]
    pub fn lit(data: T) -> Self {
        Self::new(data, Attrs::LIT)
    }

    #[inline]
    pub fn parenthesized(data: T) -> Self {
        Self::new(data, Attrs::PAREN)
    }

    pub fn map_data<U>(self, f: impl FnOnce(T) -> U) -> Synth<U> {
        let Self { data, attrs } = self;
        let data = f(data);
        Synth::new(data, attrs)
    }
}

impl<T> FromIterator<Synth<T>> for Synth<Vec<T>> {
    #[inline]
    fn from_iter<I: IntoIterator<Item = Synth<T>>>(iter: I) -> Synth<Vec<T>> {
        // The identity of `synthesize`: every intersectable attribute, no unionable one (not
        // `Attrs::all()`, which would mark an empty collection as parenthesized).
        let mut attrs = Attrs::INTERSECTABLE;
        let iterator = iter.into_iter().map(|Synth { data, attrs: a }| {
            attrs = attrs.synthesize(a);
            data
        });
        let data = iterator.collect::<Vec<_>>();
        Synth { data, attrs }
    }
}

pub(crate) enum CallSite {
    Call(ast::Call),
    CallAgg(ast::CallAgg),
}

#[inline]
// Removes extra `Query` nesting if it exists, otherwise return the input.
// e.g. `(SELECT a FROM b ORDER BY c LIMIT d OFFSET e)` should be a Query with no additional nesting.
// Put another way: if `q` is a Query(QuerySet::Expr(Query(inner_q), ...), return Query(inner_q).
// Otherwise, return `q`.
pub(crate) fn strip_query(q: ast::AstNode<ast::Query>) -> ast::AstNode<ast::Query> {
    let outer_id = q.id;
    if let ast::AstNode {
        node: ast::QuerySet::Expr(e),
        id: inner_id,
    } = q.node.set
    {
        if let ast::Expr::Query(
            inner_q @ ast::AstNode {
                node: ast::Query { .. },
                ..
            },
        ) = *e
        {
            inner_q
        } else {
            let set = ast::AstNode {
                id: inner_id,
                node: ast::QuerySet::Expr(e),
            };
            ast::AstNode {
                id: outer_id,
                node: ast::Query {
                    set,
                    order_by: None,
                    limit_offset: None,
                },
            }
        }
    } else {
        q
    }
}

#[inline]
// If `qs` is a `QuerySet::Expr(Expr::Query(inner_q))`, return Query(inner_q). Otherwise, return `qs` wrapped
// in a `Query` with `None` as the `OrderBy` and `LimitOffset`
pub(crate) fn strip_query_set<Id>(
    qs: ast::AstNode<ast::QuerySet>,
    state: &mut ParserState<'_, Id>,
    lo: ByteOffset,
    hi: ByteOffset,
) -> ast::AstNode<ast::Query>
where
    Id: NodeIdGenerator,
{
    if let ast::AstNode {
        node: ast::QuerySet::Expr(q),
        id: inner_id,
    } = qs
    {
        if let ast::Expr::Query(
            inner_q @ ast::AstNode {
                node: ast::Query { .. },
                ..
            },
        ) = *q
        {
            // preserve query including limit/offset & order by if present
            inner_q
        } else {
            let query = ast::Query {
                set: ast::AstNode {
                    id: inner_id,
                    node: ast::QuerySet::Expr(q),
                },
                order_by: None,
                limit_offset: None,
            };
            state.node(query, lo..hi)
        }
    } else {
        let query = ast::Query {
            set: qs,
            order_by: None,
            limit_offset: None,
        };
        state.node(query, lo..hi)
    }
}

#[inline]
// If this is just a parenthesized expr, lift it out of the query AST, otherwise return input
//      e.g. `(1+2)` should be an `Expr`, not wrapped deep in a `Query`
pub(crate) fn strip_expr(q: ast::AstNode<ast::Query>) -> Box<ast::Expr> {
    if let ast::AstNode {
        node:
            ast::Query {
                set:
                    ast::AstNode {
                        node: ast::QuerySet::Expr(e),
                        ..
                    },
                order_by: None,
                limit_offset: None,
            },
        ..
    } = q
    {
        e
    } else {
        Box::new(ast::Expr::Query(q))
    }
}

#[inline]
#[track_caller]
fn illegal_literal<'a, T>() -> Result<T, crate::error::ParseError<'a, BytePosition>> {
    Err(ParseError::IllegalState("Expected literal".to_string()))
}

pub(crate) type LitFlattenResult<'a, T> = Result<T, ParseError<'a>>;
#[inline]
pub(crate) fn struct_to_lit<'a>(strct: ast::Struct) -> LitFlattenResult<'a, ast::StructLit> {
    strct
        .fields
        .into_iter()
        .map(exprpair_to_lit)
        .collect::<LitFlattenResult<'_, Vec<_>>>()
        .map(|fields| ast::StructLit { fields })
}

#[inline]
pub(crate) fn bag_to_lit<'a>(bag: ast::Bag) -> LitFlattenResult<'a, ast::BagLit> {
    bag.values
        .into_iter()
        .map(|v| expr_to_lit(*v).map(|n| n.node))
        .collect::<LitFlattenResult<'_, Vec<_>>>()
        .map(|values| ast::BagLit { values })
}

#[inline]
pub(crate) fn list_to_lit<'a>(list: ast::List) -> LitFlattenResult<'a, ast::ListLit> {
    let kind = list.kind;
    list.values
        .into_iter()
        .map(|v| expr_to_lit(*v).map(|n| n.node))
        .collect::<LitFlattenResult<'_, Vec<_>>>()
        .map(|values| ast::ListLit { values, kind })
}

#[inline]
pub(crate) fn exprpair_to_lit<'a>(pair: ast::ExprPair) -> LitFlattenResult<'a, ast::LitField> {
    let ast::ExprPair { first, second } = pair;
    let (first, second) = (expr_to_litstr(*first)?, expr_to_lit(*second)?);
    Ok(ast::LitField { first, second })
}

#[inline]
pub(crate) fn expr_to_litstr<'a>(expr: ast::Expr) -> LitFlattenResult<'a, String> {
    match expr_to_lit(expr)?.node {
        Lit::CharStringLit(s) | Lit::NationalCharStringLit(s) => Ok(s),
        _ => illegal_literal(),
    }
}

#[inline]
pub(crate) fn expr_to_lit<'a>(expr: ast::Expr) -> LitFlattenResult<'a, ast::AstNode<ast::Lit>> {
    match expr {
        Expr::Lit(lit) => Ok(lit),
        _ => illegal_literal(),
    }
}

/// Checks the forms SQL:2023 6.10 gives some window functions (names in any case, unquoted):
/// `RANK()`, `DENSE_RANK()`, `PERCENT_RANK()`, `CUME_DIST()` and `ROW_NUMBER()` take no arguments;
/// `LEAD` and `LAG` take an expression with an optional non-negative integer-literal offset and
/// an optional default, all positional; a null treatment (`with_null_treatment`) follows only
/// `LEAD`, `LAG`, `FIRST_VALUE`, `LAST_VALUE` and `NTH_VALUE`, and never an aggregation call.
/// Every other call, and every aggregation call, is accepted: which names are window functions
/// is left to planning. The message says what is wrong. partiql-irgen keeps its own list of
/// these names (its window conversion); keep the two in step.
pub(crate) fn check_window_function(
    function: &ast::WindowFunction,
    with_null_treatment: bool,
) -> Result<(), &'static str> {
    const NULL_TREATMENT: &str = "RESPECT NULLS and IGNORE NULLS follow only LEAD, LAG, FIRST_VALUE, LAST_VALUE and NTH_VALUE";
    let call = match function {
        ast::WindowFunction::Call(c) => &c.node,
        ast::WindowFunction::CallAgg(_) if with_null_treatment => return Err(NULL_TREATMENT),
        _ => return Ok(()),
    };
    // a quoted name such as `"LAG"` is a user function, which takes any arguments
    let name = (call.func_name.case == ast::CaseSensitivity::CaseInsensitive)
        .then(|| call.func_name.value.to_ascii_uppercase());
    let name = name.as_deref().unwrap_or("");
    if with_null_treatment
        && !matches!(
            name,
            "LEAD" | "LAG" | "FIRST_VALUE" | "LAST_VALUE" | "NTH_VALUE"
        )
    {
        return Err(NULL_TREATMENT);
    }
    match name {
        "RANK" | "DENSE_RANK" | "PERCENT_RANK" | "CUME_DIST" | "ROW_NUMBER" => {
            if call.args.is_empty() {
                Ok(())
            } else {
                Err("RANK, DENSE_RANK, PERCENT_RANK, CUME_DIST and ROW_NUMBER take no arguments")
            }
        }
        "LEAD" | "LAG" => {
            let positional = call
                .args
                .iter()
                .all(|a| matches!(a.node, ast::CallArg::Positional(_)));
            let offset_ok = call.args.get(1).is_none_or(|a| {
                matches!(&a.node, ast::CallArg::Positional(e)
                    if matches!(e.as_ref(), Expr::Lit(l) if matches!(l.node, Lit::Int64Lit(n) if n >= 0)))
            });
            if positional && (1..=3).contains(&call.args.len()) && offset_ok {
                Ok(())
            } else {
                Err("LEAD and LAG take (<expr> [, <non-negative integer offset> [, <default>]])")
            }
        }
        _ => Ok(()),
    }
}

/// The interval field named `name` (case-insensitive), e.g. `DAY`.
pub(crate) fn datetime_field(name: &str) -> Option<ast::DatetimeField> {
    use ast::DatetimeField as F;
    [
        ("YEAR", F::Year),
        ("MONTH", F::Month),
        ("DAY", F::Day),
        ("HOUR", F::Hour),
        ("MINUTE", F::Minute),
        ("SECOND", F::Second),
    ]
    .into_iter()
    .find_map(|(n, f)| n.eq_ignore_ascii_case(name).then_some(f))
}

/// The largest leading field precision and fractional seconds precision of an interval
/// qualifier, single field or range. SQL:2023 10.1 SR 5-6 leave both maxima to the
/// implementation; here both are 9.
const MAX_INTERVAL_PRECISION: u32 = 9;

/// The parenthesized `(<precision> [, <fractional precision>])` after an interval field.
pub(crate) type FieldPrecision = (u32, Option<u32>);

/// Builds an interval qualifier: a single field takes a
/// precision, and `SECOND` also a fractional precision; in a range, the start field is not
/// `SECOND` and takes a precision, and the end field takes a (fractional) precision only when
/// it is `SECOND`. The values are bounded: a leading field precision is 1 to 9 and a
/// fractional seconds precision 0 to 9, for a single field and a range alike.
/// It does not check that a range's start field is more significant than its end field
/// (SQL:2023 10.1 SR 2) or that a literal's string matches its qualifier (5.3 SR 42):
/// planning checks both (partiql-irgen's `convert/interval.rs`).
pub(crate) fn interval_qualifier(
    start: ast::DatetimeField,
    start_precision: Option<FieldPrecision>,
    end: Option<(ast::DatetimeField, Option<FieldPrecision>)>,
) -> Result<ast::IntervalQualifier, String> {
    use ast::DatetimeField::Second;
    match end {
        None => {
            let (precision, fractional_precision) = match start_precision {
                Some((p, s)) => (Some(p), s),
                None => (None, None),
            };
            if fractional_precision.is_some() && start != Second {
                return Err("only SECOND takes a fractional seconds precision".to_string());
            }
            if precision.is_some_and(|p| !(1..=MAX_INTERVAL_PRECISION).contains(&p)) {
                return Err(format!(
                    "an interval field's precision must be 1 to {MAX_INTERVAL_PRECISION}"
                ));
            }
            if fractional_precision.is_some_and(|s| s > MAX_INTERVAL_PRECISION) {
                return Err(format!(
                    "the fractional seconds precision of an interval must be 0 to {MAX_INTERVAL_PRECISION}"
                ));
            }
            Ok(ast::IntervalQualifier::Single {
                field: start,
                precision,
                fractional_precision,
            })
        }
        Some((end, end_precision)) => {
            if start == Second {
                return Err("an interval range cannot start with SECOND".to_string());
            }
            let start_precision = match start_precision {
                Some((_, Some(_))) => {
                    return Err(
                        "the start field of an interval range takes one precision".to_string()
                    )
                }
                Some((p, None)) if (1..=MAX_INTERVAL_PRECISION).contains(&p) => Some(p),
                Some((_, None)) => {
                    return Err(format!(
                        "the start precision of an interval range must be 1 to {MAX_INTERVAL_PRECISION}"
                    ))
                }
                None => None,
            };
            let end_fractional_precision = match end_precision {
                None => None,
                Some((s, None)) if end == Second && s <= MAX_INTERVAL_PRECISION => Some(s),
                Some((_, None)) if end == Second => {
                    return Err(format!(
                        "the fractional seconds precision of an interval range must be 0 to {MAX_INTERVAL_PRECISION}"
                    ))
                }
                Some(_) => {
                    return Err(
                        "only an end field of SECOND takes a precision, its fractional seconds precision"
                            .to_string(),
                    )
                }
            };
            Ok(ast::IntervalQualifier::Range {
                start,
                start_precision,
                end,
                end_fractional_precision,
            })
        }
    }
}

/// Unescapes the text between the quotes of a string literal: as in SQL, `''` stands for `'`.
/// Every other character, a backslash included, stands for itself.
#[inline]
pub(crate) fn unescape_string(raw: &str) -> String {
    raw.replace("''", "'")
}

/// Unescapes the text between the quotes of a quoted identifier: `""` stands for `"`.
#[inline]
pub(crate) fn unescape_quoted_ident(raw: &str) -> String {
    raw.replace("\"\"", "\"")
}

/// An integer literal: an `Int64Lit` when it fits in `i64`, else an exact `DecimalLit`
/// (scale 0), or `None` when it is too large for a decimal as well.
pub(crate) fn int_literal(digits: &str) -> Option<Lit> {
    match digits.parse::<i64>() {
        Ok(n) => Some(Lit::Int64Lit(n)),
        Err(_) => rust_decimal::Decimal::from_str_exact(digits)
            .ok()
            .map(Lit::DecimalLit),
    }
}

/// A numeric literal with an exponent (e.g. `1.5E3`): an approximate `DoubleLit`, or
/// `None` when it is outside the finite range of `f64`.
pub(crate) fn exp_literal(text: &str) -> Option<Lit> {
    text.parse::<f64>()
        .ok()
        .filter(|f| f.is_finite())
        .map(Lit::DoubleLit)
}

/// Whether `expr`, written as `text`, is the integer literal 9223372036854775808 (the magnitude
/// of `i64::MIN`) spelled with digits only, so that a minus sign before it makes `i64::MIN`.
pub(crate) fn is_i64_min_magnitude(expr: &Expr, text: &str) -> bool {
    const I64_MIN_MAGNITUDE: rust_decimal::Decimal =
        rust_decimal::Decimal::from_parts(0, 0x8000_0000, 0, false, 0);
    matches!(expr, Expr::Lit(l) if l.node == Lit::DecimalLit(I64_MIN_MAGNITUDE))
        && !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_digit())
}

/// The error for a character string type written with an empty length, `CHAR()`, in every
/// position.
pub(crate) fn empty_char_length_error() -> String {
    "a character string length must be written as one or more values between the parentheses"
        .to_string()
}

/// The error for a parameter of a character string length that is not written as one may be,
/// where the type is written as an expression (`VARCHAR(NULL)`, `VARCHAR(a.b)`, `VARCHAR(DATE)`).
fn char_length_param_error() -> String {
    "a parameter of a character string length must be a number, string or boolean literal, \
     a signed number or a name"
        .to_string()
}

/// Whether the unquoted name `name` (any case) is a character string type with a length:
/// `CHAR`, `CHARACTER` or `VARCHAR`.
pub(crate) fn is_char_type_name(name: &ast::SymbolPrimitive) -> bool {
    name.case == ast::CaseSensitivity::CaseInsensitive && char_type_of_name(&name.value).is_some()
}

/// Whether the two words `first second` are a character string type with a length:
/// `CHAR VARYING` or `CHARACTER VARYING` (any case).
pub(crate) fn is_two_word_char_type(first: &str, second: &str) -> bool {
    matches!(
        two_word_type("", first, second, None),
        Some(Ok(ast::Type::CharacterVaryingType(_)))
    )
}

/// The character string type, [`ast::Type::CharacterType`] or [`ast::Type::CharacterVaryingType`],
/// for the unquoted one-word name `name` (`CHAR`, `CHARACTER` or `VARCHAR`, any case), as the
/// variant to build it with from its written length, or `None` for any other name.
fn char_type_of_name(name: &str) -> Option<fn(Option<ast::CharLength>) -> ast::Type> {
    match name.to_ascii_uppercase().as_str() {
        "CHAR" | "CHARACTER" => Some(ast::Type::CharacterType),
        "VARCHAR" => Some(ast::Type::CharacterVaryingType),
        _ => None,
    }
}

/// The text of `input` from `lo` to `hi`, or `None` if that is no range of it.
fn text_at(input: &str, lo: ByteOffset, hi: ByteOffset) -> Option<String> {
    input
        .get(lo.0 as usize..hi.0 as usize)
        .map(|t| t.trim().to_string())
}

/// A parameter written between the parentheses of a type name in a type position (a MAP key or
/// value type, a two-word type), with where it is written: a type parameter (`2`, `INT`), or
/// what else a character string length may be written as, a signed number (`-1`, `+3`) or a
/// name (`a`), which only a character string type takes.
pub(crate) struct TypeArg {
    /// The type parameter, or `None` for a signed number or a name.
    pub(crate) param: Option<ast::CustomTypeParam>,
    /// The sign written before a number, `-` or `+`.
    pub(crate) sign: Option<char>,
    /// Where it is written, after the sign.
    pub(crate) lo: ByteOffset,
    pub(crate) hi: ByteOffset,
}

/// The text of a parameter: its sign, if any, then its text in `input` from `lo` to `hi`, so
/// that space or a comment between the sign and the number is left out.
fn param_text(input: &str, sign: Option<char>, lo: ByteOffset, hi: ByteOffset) -> Option<String> {
    let text = text_at(input, lo, hi)?;
    Some(match sign {
        Some(sign) => format!("{sign}{text}"),
        None => text,
    })
}

/// The length of a character string type written as `args`, as written in `input`; an error
/// for a type (`VARCHAR(DATE)`), which is no value, as where the length is an expression.
fn char_length_of_args(input: &str, args: &[TypeArg]) -> Result<ast::CharLength, String> {
    let param = |a: &TypeArg| match a.param {
        Some(ast::CustomTypeParam::Type(_)) => None,
        _ => param_text(input, a.sign, a.lo, a.hi),
    };
    let params: Option<Vec<String>> = args.iter().map(param).collect();
    match params {
        Some(params) if !params.is_empty() => Ok(ast::CharLength { params }),
        Some(_) => Err(empty_char_length_error()),
        None => Err(char_length_param_error()),
    }
}

/// The type parameters of a type that is not a character string type, named `name`: an error
/// for a signed number or a name, which only a character string length may be.
fn type_params(
    name: &ast::SymbolPrimitive,
    args: Vec<TypeArg>,
) -> Result<Vec<ast::CustomTypeParam>, String> {
    args.into_iter()
        .map(|a| match a.param {
            Some(p) => Ok(p),
            None if a.sign == Some('-') => Err(format!(
                "a parameter of the type `{}` must not be negative",
                name.value
            )),
            None => Err(format!(
                "a parameter of the type `{}` must be a literal or a type",
                name.value
            )),
        })
        .collect()
}

/// A SQL type name made of two words: `CHARACTER VARYING [(n)]` and `CHAR VARYING [(n)]` are
/// [`ast::Type::CharacterVaryingType`], the shape `VARCHAR [(n)]` has, with the length as
/// written in `input` (checked in planning), and `DOUBLE PRECISION` is
/// [`ast::Type::DoublePrecisionType`] (case-insensitive); `args` are the parenthesized
/// parameters of the second word, `None` when there are no parentheses. `None` for any other
/// pair of words, or for `DOUBLE PRECISION` with parameters; an error for a length that is a
/// type.
pub(crate) fn two_word_type(
    input: &str,
    first: &str,
    second: &str,
    args: Option<Vec<TypeArg>>,
) -> Option<Result<ast::Type, String>> {
    let (a, b) = (first.to_ascii_uppercase(), second.to_ascii_uppercase());
    match (a.as_str(), b.as_str()) {
        ("CHARACTER" | "CHAR", "VARYING") => Some(
            args.map(|args| char_length_of_args(input, &args))
                .transpose()
                .map(ast::Type::CharacterVaryingType),
        ),
        ("DOUBLE", "PRECISION") if args.is_none() => Some(Ok(ast::Type::DoublePrecisionType)),
        _ => None,
    }
}

/// A type position's `expr`, written as an expression (a cast target, a named argument, the
/// right side of IS), as a character string type when it is one:
/// the unquoted name `CHAR`, `CHARACTER` or `VARCHAR` (any case), alone or called with a length
/// (`VARCHAR(3)`), is the `Type` that every spelling of the type has. The length is each
/// argument's text in `input` (at its location in `locations`), written as a length may be in a
/// type position, a literal, a signed number or a name, valid or not (`VARCHAR(0)`,
/// `VARCHAR(a)`, `VARCHAR(3, 4)`): which lengths are valid is checked in planning. `None` for any
/// other expression, which stays an expression; an error for no arguments, or for an argument
/// that is written otherwise.
pub(crate) fn cast_char_type(
    expr: &Expr,
    input: &str,
    locations: &LocationMap,
) -> Option<Result<ast::Type, String>> {
    let unquoted = |name: &ast::SymbolPrimitive| name.case == ast::CaseSensitivity::CaseInsensitive;
    match expr {
        Expr::VarRef(v)
            if unquoted(&v.node.name) && v.node.qualifier == ast::ScopeQualifier::Unqualified =>
        {
            char_type_of_name(&v.node.name.value).map(|ty| Ok(ty(None)))
        }
        Expr::Call(c) if unquoted(&c.node.func_name) => {
            // a call of another name is not a type
            let ty = char_type_of_name(&c.node.func_name.value)?;
            let loc = |id: &NodeId| locations.get(id);
            // the text of a node, at its location
            let at = |id: &NodeId, sign: Option<char>| {
                let l = loc(id)?;
                param_text(input, sign, l.start.0, l.end.0)
            };
            // A length is written as in a type position (see [`TypeArg`]): a literal number,
            // string or boolean, a signed number or an unquoted name, not in parentheses (the
            // argument spans just it); anything else (`a.b`, `1 + 2`, `NULL`, `(3)`, a syntax
            // error) is not a length.
            let param = |arg: &ast::AstNode<ast::CallArg>| {
                let ast::CallArg::Positional(e) = &arg.node else {
                    return None;
                };
                let whole = loc(&arg.id)?;
                let spans_arg = |id: &NodeId| loc(id) == Some(whole);
                match e.as_ref() {
                    // `-9223372036854775808` is one folded literal that spans its sign: its text
                    // is the sign and the digits, as for any other signed number
                    Expr::Lit(l) if l.node == Lit::Int64Lit(i64::MIN) && spans_arg(&l.id) => {
                        let text = at(&l.id, None)?;
                        let digits = text.trim_end_matches(|c: char| c.is_ascii_digit());
                        Some(format!("-{}", &text[digits.len()..]))
                    }
                    Expr::Lit(l) if is_length_lit(&l.node) && spans_arg(&l.id) => at(&l.id, None),
                    Expr::UniOp(u) if spans_arg(&u.id) => {
                        let sign = match u.node.kind {
                            ast::UniOpKind::Neg => '-',
                            ast::UniOpKind::Pos => '+',
                            _ => return None,
                        };
                        match u.node.expr.as_ref() {
                            // the number ends where the argument does: it is not in parentheses
                            // one sign: not the folded `-9223372036854775808`, which has its own
                            Expr::Lit(l)
                                if is_number_lit(&l.node)
                                    && l.node != Lit::Int64Lit(i64::MIN)
                                    && loc(&l.id).map(|l| &l.end) == Some(&whole.end) =>
                            {
                                at(&l.id, Some(sign))
                            }
                            _ => None,
                        }
                    }
                    // an identifier, not a non-reserved keyword (`edge`, `to`), which a type
                    // position does not take
                    Expr::VarRef(v)
                        if unquoted(&v.node.name)
                            && v.node.qualifier == ast::ScopeQualifier::Unqualified
                            && spans_arg(&v.id) =>
                    {
                        at(&v.id, None).filter(|t| is_identifier(t))
                    }
                    _ => None,
                }
            };
            let params: Option<Vec<String>> = c.node.args.iter().map(param).collect();
            let length = match params {
                Some(params) if !params.is_empty() => Ok(ast::CharLength { params }),
                Some(_) => Err(empty_char_length_error()),
                None => Err(char_length_param_error()),
            };
            Some(length.map(|n| ty(Some(n))))
        }
        _ => None,
    }
}

/// Whether `text` lexes as one unquoted identifier (no keyword).
fn is_identifier(text: &str) -> bool {
    let mut offsets = partiql_common::syntax::line_offset_tracker::LineOffsetTracker::default();
    let mut tokens = crate::lexer::PartiqlLexer::new(text, &mut offsets);
    matches!(
        tokens.next(),
        Some(Ok((_, crate::lexer::Token::UnquotedIdent(_), _)))
    ) && tokens.next().is_none()
}

/// Whether `l` is a number literal, as the grammar's numbers are: an integer, a decimal or one
/// with an exponent.
fn is_number_lit(l: &Lit) -> bool {
    matches!(l, Lit::Int64Lit(_) | Lit::DecimalLit(_) | Lit::DoubleLit(_))
}

/// Whether `l` is a literal a type parameter may be: a number, a string or a boolean.
fn is_length_lit(l: &Lit) -> bool {
    is_number_lit(l) || matches!(l, Lit::CharStringLit(_) | Lit::BoolLit(_))
}

/// The arguments of a call, with each named argument whose value is a character string type
/// (see [`cast_char_type`]) turned into a named type argument, so that the type has the one shape
/// it has everywhere: the target of a cast form (`CAST(x AS VARCHAR(3))`, which the special form
/// writes as the named argument `"AS": VARCHAR(3)`) and a named argument of any call
/// (`f(x, "to": VARCHAR(3))`) alike. The named arguments the preprocessor writes for the value
/// operands of the other special forms (`COUNT(DISTINCT x)`, `TRIM(BOTH FROM x)`,
/// `SUBSTRING(s FROM x)`, ..., matched as the rewrite matches them) stay as they are. Other
/// arguments are unchanged. An error carries the node id of the argument's value, to locate it.
pub(crate) fn named_type_args(
    func_name: &ast::SymbolPrimitive,
    mut args: Vec<ast::AstNode<ast::CallArg>>,
    input: &str,
    locations: &LocationMap,
) -> Result<Vec<ast::AstNode<ast::CallArg>>, (String, NodeId)> {
    for arg in &mut args {
        let ast::CallArg::Named(named) = &arg.node else {
            continue;
        };
        if crate::preprocessor::BUILT_INS.is_operand_arg(&func_name.value, &named.name.value) {
            continue;
        }
        if let Some(ty) = cast_char_type(&named.value, input, locations) {
            let ty = ty.map_err(|msg| (msg, named.value.id()))?;
            let name = named.name.clone();
            arg.node = ast::CallArg::NamedType(ast::CallArgNamedType { name, ty });
        }
    }
    Ok(args)
}

/// `value IS [NOT] right`, where `right` was parsed as an expression: a character string type
/// (see [`cast_char_type`]) makes an `IsType`, the shape a type test has, and anything else stays
/// `IS <expr>`, or its NOT. An error carries the node id of `right`, to locate it.
pub(crate) fn is_char_type_test(
    value: Expr,
    right: Expr,
    not: bool,
    input: &str,
    locations: &LocationMap,
) -> Result<Result<ast::IsType, (Expr, Expr)>, (String, NodeId)> {
    match cast_char_type(&right, input, locations) {
        Some(Ok(ty)) => Ok(Ok(ast::IsType {
            value: Box::new(value),
            ty,
            not,
        })),
        Some(Err(msg)) => Err((msg, right.id())),
        None => Ok(Err((value, right))),
    }
}

/// Whether `ty`, a [`ast::Type::CustomType`] of type keywords, is a datetime type: `DATE`,
/// or `TIME` or `TIMESTAMP` with an optional precision of 0 to 9 and an optional
/// `WITH TIME ZONE` or `WITHOUT TIME ZONE`.
pub(crate) fn is_datetime_type(ty: &ast::Type) -> bool {
    let ast::Type::CustomType(ast::CustomType { parts }) = ty else {
        return false;
    };
    let word = |p: &ast::CustomTypePart| match p {
        ast::CustomTypePart::Name(n) => Some((n.value.to_ascii_uppercase(), false)),
        ast::CustomTypePart::Parameterized(n, args) => {
            // one precision, 0 to 9
            let precision_ok = matches!(
                args.as_slice(),
                [ast::CustomTypeParam::Lit(Lit::Int64Lit(0..=9))]
            );
            precision_ok.then(|| (n.value.to_ascii_uppercase(), true))
        }
        _ => None,
    };
    let Some(words) = parts.iter().map(word).collect::<Option<Vec<_>>>() else {
        return false;
    };
    let names: Vec<&str> = words.iter().map(|(w, _)| w.as_str()).collect();
    let zone_ok = matches!(
        names[1..],
        [] | ["WITH", "TIME", "ZONE"] | ["WITHOUT", "TIME", "ZONE"]
    );
    // only the first word takes a parameter
    let params_ok = words.iter().skip(1).all(|(_, p)| !p);
    match names.first() {
        Some(&"DATE") => names.len() == 1 && !words[0].1,
        Some(&"TIME" | &"TIMESTAMP") => zone_ok && params_ok,
        _ => false,
    }
}

/// A type written as a name with optional parenthesized parameters, e.g. `DYNAMIC` or
/// `VARCHAR(3)`. An unquoted `CHAR`, `CHARACTER` or `VARCHAR` is the character string type with
/// its length as written in `input` (checked in planning; an error for a length that is a type);
/// any other name is a one-part [`ast::Type::CustomType`], whose meaning is left to planning, and
/// an error when a parameter is a signed number or a name.
pub(crate) fn named_type(
    input: &str,
    name: ast::SymbolPrimitive,
    args: Option<Vec<TypeArg>>,
) -> Result<ast::Type, String> {
    let unquoted = name.case == ast::CaseSensitivity::CaseInsensitive;
    if let Some(ty) = char_type_of_name(&name.value).filter(|_| unquoted) {
        let length = args
            .as_deref()
            .map(|args| char_length_of_args(input, args))
            .transpose()?;
        return Ok(ty(length));
    }
    let part = match args {
        None => ast::CustomTypePart::Name(name),
        Some(args) => {
            let params = type_params(&name, args)?;
            ast::CustomTypePart::Parameterized(name, params)
        }
    };
    Ok(ast::Type::CustomType(ast::CustomType { parts: vec![part] }))
}

/// The variable reference `MAP`, the right side of a bare `IS MAP` (no key and value types).
/// `MAP` is a keyword, so this is the tree `x IS map` had before it was reserved.
pub(crate) fn bare_map_var() -> ast::VarRef {
    ast::VarRef {
        name: ast::SymbolPrimitive {
            value: "MAP".to_string(),
            case: ast::CaseSensitivity::CaseInsensitive,
        },
        qualifier: ast::ScopeQualifier::Unqualified,
    }
}

/// The right side of an `IN` predicate: a value written alone in parentheses, `x IN (e)`, is a
/// list of that one value spanning the parentheses (`x IN (1)` is `x IN [1]`), as the reference
/// reads it, unless the value is a query, an array written `[..]` or a bag written `<<..>>`.
/// A graph match, a bag of bindings, is kept as a query is. A row written `(a, b)` is no array,
/// so `x IN ((1, 2))` is `x IN [(1, 2)]`, and an embedded document is a literal, so
/// ``x IN (`[1]`)`` is `x IN [`[1]`]`. Without the parentheses (`x IN e`), or with `e` in an
/// operation (`x IN (a) || b`), the value is the collection itself.
///
/// The grammar marks the value written alone in parentheses ([`Attrs::PAREN`]). Whether a list
/// or a bag is written `[..]` or `<<..>>` is read from its own text, `text` at its location:
/// the parentheses around it make it an expression of a query, which carries only
/// [`Attrs::PAREN`], not how the collection was written. Every list and bag node has a
/// location; one without would be a parser bug, and is then kept as it is (the old meaning of
/// `x IN e`). The list made spans `text[lo..hi]`, the parentheses included.
pub(crate) fn in_rhs<Id: NodeIdGenerator>(
    state: &mut ParserState<'_, Id>,
    text: &str,
    rhs: Synth<Expr>,
    lo: ByteOffset,
    hi: ByteOffset,
) -> Expr {
    let Synth { data: rhs, attrs } = rhs;
    if !attrs.contains(Attrs::PAREN) {
        return rhs;
    }
    // A list or a bag is kept when written as an array or a bag, not as a row `(a, b)`.
    let constructor = |e: &Expr| {
        let located = state.locations.get(&e.id());
        debug_assert!(located.is_some(), "a list or bag without a location: {e:?}");
        located.is_none_or(|l| {
            text.get(l.start.0.to_usize()..l.end.0.to_usize())
                .is_some_and(|t| t.starts_with('[') || t.starts_with("<<"))
        })
    };
    let kept = match &rhs {
        Expr::Error | Expr::Query(_) | Expr::GraphMatch(_) => true,
        Expr::List(_) | Expr::Bag(_) => constructor(&rhs),
        Expr::Lit(l) if matches!(l.node, Lit::ListLit(_) | Lit::BagLit(_)) => constructor(&rhs),
        _ => false,
    };
    if kept {
        rhs
    } else {
        Expr::List(state.node(
            ast::List {
                values: vec![Box::new(rhs)],
                // `x IN (e)` is `x IN [e]`.
                kind: ast::ListKind::Array,
            },
            lo..hi,
        ))
    }
}
