//! The types a query writes (`CAST` targets): the parser's forms of a type, as a
//! [`PartiqlShape`].
//!
//! The parser gives a type as a name (`INT`), a call of a name with literal parameters
//! (`DECIMAL(5, 2)`) or an [`ast::Type`] (`VARCHAR(3)`, `TIME(3) WITH TIME ZONE`). Each maps as
//! in the reference typing results:
//! - `CHAR [(n)]` and `VARCHAR [(n)]`: length 1 when none is written; `CLOB [(n)]` and
//!   `BLOB [(n)]`: length 2147483647; `STRING`;
//! - `DECIMAL`, `DEC` and `NUMERIC [(p [, s])]`: `DECIMAL(p, s)` (`NUMERIC` too), `DECIMAL(38, 0)`
//!   when no precision is written and scale 0 when none is;
//! - `TINYINT`, `SMALLINT` (`INT2`, `INTEGER2`), `INTEGER` (`INT`, `INT4`, `INTEGER4`), `BIGINT`
//!   (`INT8`, `INTEGER8`); `REAL` and `FLOAT`, `DOUBLE PRECISION`; `BOOL`, `BOOLEAN`;
//! - `DATE`; `TIME [(p)] [WITH TIME ZONE]`: precision 0 when none is written;
//!   `TIMESTAMP [(p)] [WITH TIME ZONE]`: precision 6;
//! - `STRUCT` and `TUPLE`: an open struct; `LIST`: an array; `BAG`: a bag (of `DYNAMIC`).
//!
//! A parameter left out is marked unspecified ([`TypeParams`]). An interval qualifier, also in
//! a `MAP` type and in a type argument (`foo(INT, INTERVAL YEAR TO DAY)`), is checked first
//! ([`super::interval`]). Other types are not handled yet: intervals and maps, once their
//! qualifiers are checked, and `ANY`, `SYMBOL` and user-defined types.

use partiql_ast::ast;

use super::is_regular;
use partiql_types::{PartiqlShape, Static, TypeParams};

use crate::typer::shapes::builder;

/// Why a written type has no shape.
pub(crate) enum TypeError {
    /// A type the planner does not handle yet; the text names it.
    NotImplemented(String),
    /// A parameter out of range (a zero length, a scale above the precision, ...) or an
    /// interval qualifier out of order; the text says which.
    Invalid(String),
}

/// The largest precision of a `DECIMAL`.
pub(super) const MAX_DECIMAL_PRECISION: u64 = 38;

/// The largest precision of a `TIME` or `TIMESTAMP` (nanoseconds).
const MAX_TIME_PRECISION: u64 = 9;

/// The largest length of a character or binary string type.
const MAX_LENGTH: u64 = i32::MAX as u64;

/// A type written as an expression: a name, or a call of a name with literal parameters.
pub(crate) fn of_expr(e: &ast::Expr) -> Result<PartiqlShape, TypeError> {
    match e {
        ast::Expr::VarRef(v) if is_regular(&v.node.name) => named(&v.node.name.value, &[]),
        ast::Expr::Call(c) if is_regular(&c.node.func_name) => {
            // A type argument (`foo(INT, INTERVAL YEAR TO DAY)`) may hold an interval
            // qualifier, checked before the type is reported as not handled.
            if let Some(why) = super::interval::invalid_in_type_call(&c.node) {
                return Err(TypeError::Invalid(why));
            }
            let mut params = Vec::with_capacity(c.node.args.len());
            for a in &c.node.args {
                match &a.node {
                    ast::CallArg::Positional(p) => match &**p {
                        ast::Expr::Lit(l) => params.push(int_param(&l.node)?),
                        _ => return Err(not_implemented(&c.node.func_name.value)),
                    },
                    _ => return Err(not_implemented(&c.node.func_name.value)),
                }
            }
            named(&c.node.func_name.value, &params)
        }
        _ => Err(TypeError::NotImplemented("this type".to_string())),
    }
}

/// A type the parser built as an [`ast::Type`].
pub(crate) fn of_type(t: &ast::Type) -> Result<PartiqlShape, TypeError> {
    use ast::Type as T;
    match t {
        T::BooleanType => named("BOOLEAN", &[]),
        T::Integer2Type => named("SMALLINT", &[]),
        T::Integer4Type => named("INTEGER", &[]),
        T::Integer8Type => named("BIGINT", &[]),
        T::DecimalType => named("DECIMAL", &[]),
        T::NumericType => named("NUMERIC", &[]),
        T::RealType => named("REAL", &[]),
        T::DoublePrecisionType => Ok(PartiqlShape::of(Static::Float64)),
        T::TimestampType => named("TIMESTAMP", &[]),
        T::CharacterType(n) => named("CHAR", &written_length(n)?),
        T::CharacterVaryingType(n) => named("VARCHAR", &written_length(n)?),
        T::StringType => named("STRING", &[]),
        T::BlobType => named("BLOB", &[]),
        T::ClobType => named("CLOB", &[]),
        T::DateType => named("DATE", &[]),
        T::TimeType => named("TIME", &[]),
        T::ZonedTimestampType => zoned("TIMESTAMP", &[]),
        T::StructType => named("STRUCT", &[]),
        T::TupleType => named("TUPLE", &[]),
        T::ListType => named("LIST", &[]),
        T::BagType => named("BAG", &[]),
        // A type parameter of a custom type may hold an interval qualifier.
        T::CustomType(c) => match super::interval::invalid_in_type(t) {
            Some(why) => Err(TypeError::Invalid(why)),
            None => custom(&c.parts),
        },
        // Not handled yet, once their interval qualifiers are checked.
        T::IntervalType(_) | T::MapType(..) => match super::interval::invalid_in_type(t) {
            Some(why) => Err(TypeError::Invalid(why)),
            None => Err(TypeError::NotImplemented("this type".to_string())),
        },
        _ => Err(TypeError::NotImplemented("this type".to_string())),
    }
}

/// A multi-word or parameterized type: `TIME [(p)] WITH TIME ZONE`, `TIMESTAMP [(p)] [WITH TIME
/// ZONE]`, or a single name with literal parameters.
fn custom(parts: &[ast::CustomTypePart]) -> Result<PartiqlShape, TypeError> {
    let (head, params) = match parts.first() {
        Some(ast::CustomTypePart::Name(n)) => (n, vec![]),
        Some(ast::CustomTypePart::Parameterized(n, ps)) => {
            let mut params = Vec::with_capacity(ps.len());
            for p in ps {
                match p {
                    ast::CustomTypeParam::Lit(l) => params.push(int_param(l)?),
                    _ => return Err(not_implemented(&n.value)),
                }
            }
            (n, params)
        }
        _ => return Err(TypeError::NotImplemented("this type".to_string())),
    };
    if !is_regular(head) {
        return Err(not_implemented(&head.value));
    }
    match zone_clause(&parts[1..]) {
        Some(ZoneClause::Unwritten) => named(&head.value, &params),
        Some(ZoneClause::With) => zoned(&head.value, &params),
        Some(ZoneClause::Without) => match head.value.to_ascii_uppercase().as_str() {
            "TIME" | "TIMESTAMP" => named(&head.value, &params),
            _ => Err(not_implemented(&head.value)),
        },
        None => Err(not_implemented(&head.value)),
    }
}

/// The time zone clause written after a type's name.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum ZoneClause {
    Unwritten,
    With,
    Without,
}

/// The time zone clause of the words after a type's name: none, `WITH TIME ZONE` or
/// `WITHOUT TIME ZONE`; `None` for other words.
pub(super) fn zone_clause(rest: &[ast::CustomTypePart]) -> Option<ZoneClause> {
    let words: Vec<&str> = rest
        .iter()
        .map(|p| match p {
            ast::CustomTypePart::Name(n) if is_regular(n) => Some(n.value.as_str()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let is = |clause: &[&str]| {
        words.len() == clause.len()
            && words
                .iter()
                .zip(clause)
                .all(|(w, c)| w.eq_ignore_ascii_case(c))
    };
    if words.is_empty() {
        Some(ZoneClause::Unwritten)
    } else if is(&["WITH", "TIME", "ZONE"]) {
        Some(ZoneClause::With)
    } else if is(&["WITHOUT", "TIME", "ZONE"]) {
        Some(ZoneClause::Without)
    } else {
        None
    }
}

/// `TIME [(p)] WITH TIME ZONE` or `TIMESTAMP [(p)] WITH TIME ZONE`.
fn zoned(name: &str, params: &[u64]) -> Result<PartiqlShape, TypeError> {
    match name.to_ascii_uppercase().as_str() {
        "TIME" => time(params, TypeParams::DEFAULT_TIME_PRECISION, Static::TimeTz),
        "TIMESTAMP" => time(
            params,
            TypeParams::DEFAULT_TIMESTAMP_PRECISION,
            Static::TimestampTz,
        ),
        _ => Err(not_implemented(name)),
    }
}

/// A type by its (regular) name and literal parameters.
fn named(name: &str, params: &[u64]) -> Result<PartiqlShape, TypeError> {
    let upper = name.to_ascii_uppercase();
    let simple = |ty: Static| -> Result<PartiqlShape, TypeError> {
        if params.is_empty() {
            Ok(PartiqlShape::of(ty))
        } else {
            Err(TypeError::Invalid(format!("{upper} takes no parameters")))
        }
    };
    match upper.as_str() {
        "CHAR" | "CHARACTER" => length(
            &upper,
            params,
            TypeParams::DEFAULT_CHAR_LENGTH,
            Static::StringFixed,
        ),
        "VARCHAR" => length(
            &upper,
            params,
            TypeParams::DEFAULT_CHAR_LENGTH,
            Static::StringVarying,
        ),
        "CLOB" => length(&upper, params, TypeParams::DEFAULT_LOB_LENGTH, Static::Clob),
        "BLOB" => length(&upper, params, TypeParams::DEFAULT_LOB_LENGTH, Static::Blob),
        "STRING" => simple(Static::String),
        "DECIMAL" | "DEC" | "NUMERIC" => decimal(&upper, params),
        "BIGINT" | "INT8" | "INTEGER8" => simple(Static::Int64),
        "INTEGER" | "INT" | "INT4" | "INTEGER4" => simple(Static::Int32),
        "SMALLINT" | "INT2" | "INTEGER2" => simple(Static::Int16),
        "TINYINT" => simple(Static::Int8),
        "REAL" | "FLOAT" => simple(Static::Float32),
        "BOOL" | "BOOLEAN" => simple(Static::Bool),
        "DATE" => simple(Static::Date),
        "TIME" => time(params, TypeParams::DEFAULT_TIME_PRECISION, Static::Time),
        "TIMESTAMP" => time(
            params,
            TypeParams::DEFAULT_TIMESTAMP_PRECISION,
            Static::Timestamp,
        ),
        "STRUCT" | "TUPLE" if params.is_empty() => Ok(builder().new_struct_of_dyn()),
        "LIST" if params.is_empty() => Ok(builder().new_array_of_dyn()),
        "BAG" if params.is_empty() => Ok(builder().new_bag_of_dyn()),
        _ => Err(not_implemented(name)),
    }
}

/// A string type of one optional length, at least 1.
fn length(
    name: &str,
    params: &[u64],
    default: usize,
    ty: fn(usize) -> Static,
) -> Result<PartiqlShape, TypeError> {
    match params {
        [] => Ok(with_params(
            ty(default),
            TypeParams::default().with_unspecified_length(true),
        )),
        [n] if (1..=MAX_LENGTH).contains(n) => Ok(PartiqlShape::of(ty(*n as usize))),
        [_] => Err(TypeError::Invalid(format!(
            "the length of {name} must be from 1 to {MAX_LENGTH}"
        ))),
        _ => Err(TypeError::Invalid(format!("{name} takes one length"))),
    }
}

/// `DECIMAL [(p [, s])]`: `0 < p <= 38`, `0 <= s <= p`.
fn decimal(name: &str, params: &[u64]) -> Result<PartiqlShape, TypeError> {
    let (p, s, flags) = match params {
        [] => (
            TypeParams::DEFAULT_DECIMAL_PRECISION as u64,
            TypeParams::DEFAULT_DECIMAL_SCALE as u64,
            TypeParams::default()
                .with_unspecified_precision(true)
                .with_unspecified_scale(true),
        ),
        [p] => (
            *p,
            TypeParams::DEFAULT_DECIMAL_SCALE as u64,
            TypeParams::default().with_unspecified_scale(true),
        ),
        [p, s] => (*p, *s, TypeParams::default()),
        _ => {
            return Err(TypeError::Invalid(format!(
                "{name} takes a precision and a scale"
            )))
        }
    };
    if !(1..=MAX_DECIMAL_PRECISION).contains(&p) {
        return Err(TypeError::Invalid(format!(
            "the precision of {name} must be from 1 to {MAX_DECIMAL_PRECISION}"
        )));
    }
    if s > p {
        return Err(TypeError::Invalid(format!(
            "the scale of {name} cannot be greater than its precision"
        )));
    }
    Ok(with_params(Static::DecimalP(p as usize, s as usize), flags))
}

/// A time or timestamp type of one optional precision, from 0 to 9.
fn time(
    params: &[u64],
    default: usize,
    ty: fn(usize) -> Static,
) -> Result<PartiqlShape, TypeError> {
    match params {
        [] => Ok(with_params(
            ty(default),
            TypeParams::default().with_unspecified_precision(true),
        )),
        [p] if *p <= MAX_TIME_PRECISION => Ok(PartiqlShape::of(ty(*p as usize))),
        _ => Err(time_precision_out_of_range()),
    }
}

/// The precision of a time or timestamp type written as the literal `l`, from 0 to 9.
pub(super) fn time_precision(l: &ast::Lit) -> Result<usize, TypeError> {
    match int_param(l)? {
        p if p <= MAX_TIME_PRECISION => Ok(p as usize),
        _ => Err(time_precision_out_of_range()),
    }
}

fn time_precision_out_of_range() -> TypeError {
    TypeError::Invalid(format!(
        "the precision of a time or timestamp type must be from 0 to {MAX_TIME_PRECISION}"
    ))
}

fn with_params(ty: Static, params: TypeParams) -> PartiqlShape {
    builder().new_static_with_params(ty, params)
}

/// The length of a character string type, if one is written, as its one parameter.
fn written_length(n: &Option<ast::CharLength>) -> Result<Vec<u64>, TypeError> {
    Ok(match n {
        None => vec![],
        Some(n) => vec![u64::from(char_length(n).map_err(TypeError::Invalid)?)],
    })
}

/// The length of a character string type written as `length`: one unsigned integer from 1 to
/// 2147483647. `Err` says why it is not one, an invalid type; the messages name no type, as the
/// spelling written is not kept, and are the other planner's.
pub(super) fn char_length(length: &ast::CharLength) -> Result<u32, String> {
    let written = || clip_length(&length.params.join(", "));
    match length.params.as_slice() {
        [p] if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            let digits = p.trim_start_matches('0');
            // a length of more digits than the largest has is out of range, and is not parsed,
            // so that no length overflows
            let n = if digits.len() > MAX_DIGITS {
                None
            } else if digits.is_empty() {
                Some(0)
            } else {
                digits.parse::<u64>().ok()
            };
            match n {
                // in range, so it fits a `u32`
                Some(n) if (1..=MAX_LENGTH).contains(&n) => Ok(n as u32),
                _ => Err(format!(
                    "a character string length must be from 1 to {MAX_LENGTH}, not `{}`",
                    written()
                )),
            }
        }
        [_] => Err(format!(
            "a character string length must be an unsigned integer, not `{}`",
            written()
        )),
        _ => Err(format!(
            "a character string type takes one length, not `{}`",
            written()
        )),
    }
}

/// The number of digits of the largest length, 2147483647.
const MAX_DIGITS: usize = (MAX_LENGTH.ilog10() + 1) as usize;

/// The text of a length in a message, cut to its first 32 characters (with `...`) when longer;
/// the same in both planners, so that they give the same messages.
fn clip_length(text: &str) -> String {
    const CLIP: usize = 32;
    match text.char_indices().nth(CLIP) {
        Some((i, _)) => format!("{}...", &text[..i]),
        None => text.to_string(),
    }
}

/// A literal type parameter: a non-negative integer.
fn int_param(l: &ast::Lit) -> Result<u64, TypeError> {
    let Some(n) = super::int_lit(l) else {
        return Err(TypeError::Invalid(
            "a type parameter must be an integer".to_string(),
        ));
    };
    u64::try_from(n)
        .map_err(|_| TypeError::Invalid("a type parameter cannot be negative".to_string()))
}

fn not_implemented(name: &str) -> TypeError {
    TypeError::NotImplemented(format!("the type {}", crate::typer::clip(name)))
}

/// Whether a written type is `STRING` (a key step's `CAST(.. AS STRING)`).
pub(crate) fn is_string_type(e: &ast::Expr) -> bool {
    matches!(e, ast::Expr::VarRef(v)
        if is_regular(&v.node.name) && v.node.name.value.eq_ignore_ascii_case("STRING"))
}
