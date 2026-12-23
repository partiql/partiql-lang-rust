//! The target type of a `CAST`.
//!
//! The parser gives a target as a name (`INT`), a literal (`NULL`, `MISSING`), a call of a name
//! with parameters (`DECIMAL(5, 2)`) or an [`ast::Type`] (`VARCHAR(3)`, `DOUBLE PRECISION`,
//! `TIMESTAMP WITH TIME ZONE`).

use partiql_ast::ast::{self, CallArg, CustomTypePart, Expr};
use partiql_logical::Type;

/// The target of `CAST(x AS <target>)`, given as the call's second argument; `Err` names a
/// target that has no plan yet.
pub(super) fn target(arg: &CallArg) -> Result<Type, String> {
    match arg {
        CallArg::Named(n) => of_expr(&n.value),
        CallArg::NamedType(n) => of_type(&n.ty),
        _ => Err("this CAST form".to_string()),
    }
}

/// Why the target `arg` is invalid, if it is a character string type whose length is outside 1 to
/// [`MAX_CHAR_LENGTH`]: a 0, which parses and is rejected here, or one past the largest, which
/// only a hand-built syntax tree can hold; the other planner rejects the same range. The message
/// is the other planner's: the type is named `CHAR` or `VARCHAR`, whatever spelling was written,
/// as the syntax tree keeps no spelling.
pub(super) fn invalid_char_length(arg: &CallArg) -> Option<String> {
    let name = match arg {
        CallArg::NamedType(n) => match n.ty {
            ast::Type::CharacterType(Some(n)) if !is_valid_length(n) => "CHAR",
            ast::Type::CharacterVaryingType(Some(n)) if !is_valid_length(n) => "VARCHAR",
            _ => return None,
        },
        _ => return None,
    };
    Some(format!(
        "the length of {name} must be from 1 to {MAX_CHAR_LENGTH}"
    ))
}

/// The largest length of a character string type, 2147483647.
const MAX_CHAR_LENGTH: u32 = i32::MAX as u32;

/// Whether `n` is a valid character string length, 1 to [`MAX_CHAR_LENGTH`].
fn is_valid_length(n: u32) -> bool {
    (1..=MAX_CHAR_LENGTH).contains(&n)
}

/// The name of a cast target, for messages, as the engines name it.
pub(super) fn type_name(t: &Type) -> String {
    match t {
        Type::BooleanType => "BOOL".into(),
        Type::Integer2Type => "SMALLINT".into(),
        Type::Integer4Type => "INT".into(),
        Type::Integer8Type => "BIGINT".into(),
        Type::DecimalType => "DECIMAL".into(),
        Type::NumericType => "NUMERIC".into(),
        Type::RealType => "REAL".into(),
        Type::DoublePrecisionType => "DOUBLE PRECISION".into(),
        Type::StringType => "STRING".into(),
        Type::CharacterType(n) => format!("CHAR({})", n.unwrap_or(1)),
        Type::CharacterVaryingType(n) => format!("VARCHAR({})", n.unwrap_or(1)),
        Type::DateType => "DATE".into(),
        Type::TimeType => "TIME".into(),
        Type::TimestampType => "TIMESTAMP".into(),
        Type::ZonedTimestampType => "TIMESTAMP WITH TIME ZONE".into(),
        Type::ListType => "LIST".into(),
        Type::BagType => "BAG".into(),
        Type::StructType => "STRUCT".into(),
        Type::TupleType => "TUPLE".into(),
        Type::AnyType => "ANY".into(),
        Type::JsonType => "JSON".into(),
        other => format!("{other:?}"),
    }
}

/// Whether the target `arg` is `JSON`, as one unquoted name.
pub(super) fn is_json(arg: &CallArg) -> bool {
    let named =
        |name: &ast::SymbolPrimitive| is_regular(name) && name.value.eq_ignore_ascii_case("json");
    match arg {
        CallArg::Named(n) => matches!(&*n.value, Expr::VarRef(v) if named(&v.node.name)),
        CallArg::NamedType(n) => matches!(
            &n.ty,
            ast::Type::CustomType(c) if matches!(c.parts.as_slice(), [CustomTypePart::Name(name)] if named(name))
        ),
        _ => false,
    }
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
        T::CharacterType(n) => Type::CharacterType(*n),
        T::CharacterVaryingType(n) => Type::CharacterVaryingType(*n),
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
