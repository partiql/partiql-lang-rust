//! The target type of a `CAST`.
//!
//! The parser gives a target as a name (`INT`), a literal (`NULL`, `MISSING`), a call of a name
//! with parameters (`DECIMAL(5, 2)`) or an [`ast::Type`] (`VARCHAR(3)`, `DOUBLE PRECISION`,
//! `TIMESTAMP WITH TIME ZONE`).

use partiql_ast::ast::{self, CallArg, CustomTypePart, Expr};
use partiql_ast_passes::error::AstTransformError;
use partiql_logical::Type;

/// The target of `CAST(x AS <target>)`, given as the call's second argument; `Err` is a lowering
/// error for an invalid character string length in it (see [`invalid_char_length`]), or names a
/// target that has no plan yet.
pub(super) fn target(arg: &CallArg) -> Result<Type, AstTransformError> {
    match arg {
        CallArg::Named(n) => of_expr(&n.value).map_err(AstTransformError::NotYetImplemented),
        CallArg::NamedType(n) => {
            // `Unknown`, the lowering error variant: a dedicated variant would add to the public
            // `AstTransformError`, which this change leaves as it is; the message names the cause
            if let Some(why) = invalid_char_length(&n.ty) {
                return Err(AstTransformError::Unknown(why));
            }
            of_type(&n.ty).map_err(AstTransformError::NotYetImplemented)
        }
        _ => Err(AstTransformError::NotYetImplemented(
            "this CAST form".to_string(),
        )),
    }
}

/// The largest length of a character string type.
const MAX_CHAR_LENGTH: u64 = i32::MAX as u64;

/// The length of a character string type written as `length`: one unsigned integer from 1 to
/// 2147483647. `Err` says why it is not one; the messages name no type, as the spelling written
/// (`CHAR`, `CHARACTER VARYING`, ...) is not kept.
fn char_length(length: &ast::CharLength) -> Result<u32, String> {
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
                Some(n) if (1..=MAX_CHAR_LENGTH).contains(&n) => Ok(n as u32),
                _ => Err(format!(
                    "a character string length must be from 1 to {MAX_CHAR_LENGTH}, not `{}`",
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
const MAX_DIGITS: usize = (MAX_CHAR_LENGTH.ilog10() + 1) as usize;

/// The text of a length in a message, cut to its first 32 characters (with `...`) when longer;
/// the same in both planners, so that they give the same messages.
fn clip_length(text: &str) -> String {
    const CLIP: usize = 32;
    match text.char_indices().nth(CLIP) {
        Some((i, _)) => format!("{}...", &text[..i]),
        None => text.to_string(),
    }
}

/// Why the written type `t` is invalid, if a character string length in it is not one unsigned
/// integer from 1 to 2147483647: its own, or one in a `MAP`'s key or value type or in a custom
/// type's type parameters, the first in written order. The walk keeps its own stack rather than
/// recursing, as types nest as deep as the text does.
pub(super) fn invalid_char_length(t: &ast::Type) -> Option<String> {
    let mut pending = vec![t];
    while let Some(t) = pending.pop() {
        match t {
            ast::Type::CharacterType(Some(n)) | ast::Type::CharacterVaryingType(Some(n)) => {
                if let Err(why) = char_length(n) {
                    return Some(why);
                }
            }
            // pushed in reverse, so that the key is checked before the value
            ast::Type::MapType(k, v) => pending.extend([&**v, &**k]),
            ast::Type::CustomType(c) => {
                let params: Vec<&ast::Type> = c
                    .parts
                    .iter()
                    .flat_map(|p| match p {
                        CustomTypePart::Parameterized(_, ps) => ps.as_slice(),
                        _ => &[],
                    })
                    .filter_map(|p| match p {
                        ast::CustomTypeParam::Type(t) => Some(t),
                        _ => None,
                    })
                    .collect();
                pending.extend(params.into_iter().rev());
            }
            _ => {}
        }
    }
    None
}

/// Whether `arg` is the `AS <target>` argument of a `CAST`.
pub(super) fn is_target(arg: &CallArg) -> bool {
    match arg {
        CallArg::Named(n) => n.name.value.eq_ignore_ascii_case("as"),
        CallArg::NamedType(n) => n.name.value.eq_ignore_ascii_case("as"),
        _ => false,
    }
}

fn of_expr(e: &Expr) -> Result<Type, String> {
    match e {
        Expr::Lit(l) => match l.node {
            ast::Lit::Null => Ok(Type::NullType),
            ast::Lit::Missing => Ok(Type::MissingType),
            _ => Err("CAST to a literal".to_string()),
        },
        Expr::VarRef(v) if is_regular(&v.node.name) => named(&v.node.name.value),
        Expr::VarRef(v) => Err(format!("CAST to \"{}\"", v.node.name.value)),
        Expr::Call(c) => Err(format!(
            "CAST to {} with parameters",
            c.node.func_name.value.to_ascii_uppercase()
        )),
        _ => Err("this CAST target".to_string()),
    }
}

fn of_type(t: &ast::Type) -> Result<Type, String> {
    use ast::Type as T;
    Ok(match t {
        T::NullType => Type::NullType,
        T::MissingType => Type::MissingType,
        T::BooleanType => Type::BooleanType,
        T::Integer2Type => Type::Integer2Type,
        T::Integer4Type => Type::Integer4Type,
        T::Integer8Type => Type::Integer8Type,
        T::DecimalType => Type::DecimalType,
        T::NumericType => Type::NumericType,
        T::RealType => Type::RealType,
        T::DoublePrecisionType => Type::DoublePrecisionType,
        T::TimestampType => Type::TimestampType,
        T::ZonedTimestampType => Type::ZonedTimestampType,
        // a length is valid here: `target` checks it first
        T::CharacterType(n) => Type::CharacterType(valid_length(n)?),
        T::CharacterVaryingType(n) => Type::CharacterVaryingType(valid_length(n)?),
        T::StringType => Type::StringType,
        T::DateType => Type::DateType,
        T::TimeType => Type::TimeType,
        T::StructType => Type::StructType,
        T::TupleType => Type::TupleType,
        T::ListType => Type::ListType,
        T::BagType => Type::BagType,
        T::AnyType => Type::AnyType,
        T::CustomType(c) => return custom(&c.parts),
        T::IntervalType(_) => return Err("CAST to an INTERVAL type".to_string()),
        T::MapType(..) => return Err("CAST to a MAP type".to_string()),
        T::SymbolType => return Err("CAST to SYMBOL".to_string()),
        T::BlobType => return Err("CAST to BLOB".to_string()),
        T::ClobType => return Err("CAST to CLOB".to_string()),
        _ => return Err("CAST to this type".to_string()),
    })
}

/// A character string length, if one is written, of a type [`invalid_char_length`] accepts.
fn valid_length(n: &Option<ast::CharLength>) -> Result<Option<u32>, String> {
    n.as_ref().map(char_length).transpose()
}

/// A type written as words: one name (`DATE`), or `TIME` or `TIMESTAMP` with `WITHOUT TIME ZONE`,
/// and `TIMESTAMP WITH TIME ZONE`. A precision has no plan yet.
fn custom(parts: &[CustomTypePart]) -> Result<Type, String> {
    let words: Option<Vec<String>> = parts
        .iter()
        .map(|p| match p {
            CustomTypePart::Name(n) if is_regular(n) => Some(n.value.to_ascii_uppercase()),
            _ => None,
        })
        .collect();
    let written = || {
        let head = match parts.first() {
            Some(CustomTypePart::Name(n) | CustomTypePart::Parameterized(n, _)) => {
                n.value.to_ascii_uppercase()
            }
            _ => String::new(),
        };
        format!("CAST to {head} with parameters")
    };
    let Some(words) = words else {
        return Err(written());
    };
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["TIME"] | ["TIME", "WITHOUT", "TIME", "ZONE"] => Ok(Type::TimeType),
        ["TIMESTAMP"] | ["TIMESTAMP", "WITHOUT", "TIME", "ZONE"] => Ok(Type::TimestampType),
        ["TIMESTAMP", "WITH", "TIME", "ZONE"] => Ok(Type::ZonedTimestampType),
        [name] => named(name),
        _ => Err(format!("CAST to {}", words.join(" "))),
    }
}

/// A type written as one unquoted name.
fn named(name: &str) -> Result<Type, String> {
    let upper = name.to_ascii_uppercase();
    Ok(match upper.as_str() {
        "BOOL" | "BOOLEAN" => Type::BooleanType,
        "SMALLINT" | "INT2" | "INTEGER2" => Type::Integer2Type,
        "INT" | "INTEGER" | "INT4" | "INTEGER4" => Type::Integer4Type,
        "BIGINT" | "INT8" | "INTEGER8" => Type::Integer8Type,
        "DECIMAL" | "DEC" => Type::DecimalType,
        "NUMERIC" => Type::NumericType,
        "REAL" | "FLOAT" => Type::RealType,
        "STRING" => Type::StringType,
        "CHAR" | "CHARACTER" => Type::CharacterType(None),
        "VARCHAR" => Type::CharacterVaryingType(None),
        "DATE" => Type::DateType,
        "TIME" => Type::TimeType,
        "TIMESTAMP" => Type::TimestampType,
        "STRUCT" => Type::StructType,
        "TUPLE" => Type::TupleType,
        "LIST" => Type::ListType,
        "BAG" => Type::BagType,
        "ANY" => Type::AnyType,
        _ => return Err(format!("CAST to {upper}")),
    })
}

fn is_regular(name: &ast::SymbolPrimitive) -> bool {
    name.case == ast::CaseSensitivity::CaseInsensitive
}
