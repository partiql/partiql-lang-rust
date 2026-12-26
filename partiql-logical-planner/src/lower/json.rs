//! Lowering of JSON operators (EXPERIMENTAL).
//!
//! PLR has no typer in the pipeline, so lowering decides when an expression's type is known ([`known_type`]). A
//! JSON operator's input of a known type that it doesn't take is a compile error, as in PLK.
//!
//! `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` follow PLK 1.9.0's `RexConverter` and `PlanTyper`
//! (`RexConverter.kt:1072-1248`, `PlanTyper.kt:270-312`): the path compiles now, a `DEFAULT` literal is cast to the
//! `RETURNING` type now, and everything PLK refuses at compile time is refused here with the same code. Beyond PLK,
//! `RETURNING CLOB`, a `DECIMAL` precision above 38 or scale above 28, and a `DEFAULT` embedded Ion literal are
//! FEATURE_NOT_SUPPORTED, and a `CHAR(n)` or `VARCHAR(n)` above 20,000,000 is JSON_LIMIT_EXCEEDED.

use partiql_ast::ast;
use partiql_ast_passes::error::AstTransformError;
use partiql_common::pretty::ToPretty;
use partiql_json::path::PathError;
use partiql_json::JsonErrorCode;
use partiql_logical as logical;
use partiql_logical::{
    BinaryOp, CallName, IntWidth, JsonApiExpr, JsonPassingExpr, JsonPathPlan, JsonPlanError,
    JsonValueOn, Lit, SqlJsonType, Type, UnaryOp, ValueExpr,
};
use partiql_value::DateTime;

use super::scope::Cx;
use super::{Lowerer, Result};
use std::vec::IntoIter;

/// The name of `JSON(...)` in [`AstTransformError::JsonTypeUnexpected`].
const JSON_PARSE_OPERATOR: &str = "JSON(...)";

/// The types `JSON(...)` takes, with PLK's names (`PType.CHAR`, `VARCHAR`, `CLOB` and `STRING`).
const JSON_PARSE_EXPECTED: [&str; 4] = ["CHAR", "VARCHAR", "CLOB", "STRING"];

/// The types the input of a query operator takes: a string or a value of type JSON (SQL:2023 §10.14 SR 1), with
/// PLK's names (`PlanTyper.kt:279-281`).
const QUERY_INPUT_EXPECTED: [&str; 5] = ["CHAR", "VARCHAR", "CLOB", "STRING", "JSON"];

/// The types `JSON_QUERY ... RETURNING` takes, with PLK's names (`RexConverter.kt:1637`).
const JSON_QUERY_RETURNING: [&str; 4] = ["CHAR", "VARCHAR", "CLOB", "STRING"];

/// The types `JSON_VALUE ... RETURNING` takes, with PLK's names (`RexConverter.kt:1638-1641`).
const JSON_VALUE_RETURNING: [&str; 17] = [
    "CHAR",
    "VARCHAR",
    "CLOB",
    "STRING",
    "TINYINT",
    "SMALLINT",
    "INTEGER",
    "BIGINT",
    "DECIMAL",
    "REAL",
    "DOUBLE PRECISION",
    "BOOL",
    "DATE",
    "TIME",
    "TIME WITH TIME ZONE",
    "TIMESTAMP",
    "TIMESTAMP WITH TIME ZONE",
];

/// The names of the query operators: as lowering's lowercased call names, and as reported.
const QUERY_OPERATOR_NAMES: [(&str, &str); 3] = [
    ("json_value", "JSON_VALUE"),
    ("json_query", "JSON_QUERY"),
    ("json_exists", "JSON_EXISTS"),
];

/// The error of a call of `name` that no function matches. A call of an unquoted query operator name parses as a
/// call only when its path is not a string literal, so the error says what the operator needs, as PLK's
/// `PlanTyper.notFound` does (`PlanTyper.kt:293-302`). A quoted name is an ordinary call.
pub(super) fn function_not_found(
    func_name: &ast::SymbolPrimitive,
    name: &str,
) -> AstTransformError {
    let unquoted = func_name.case == ast::CaseSensitivity::CaseInsensitive;
    match QUERY_OPERATOR_NAMES.iter().find(|(n, _)| *n == name) {
        Some((_, operator)) if unquoted => AstTransformError::Json {
            operator,
            code: JsonErrorCode::InvalidJsonPath,
            message: format!("the path of {operator} must be a character string literal"),
        },
        _ => AstTransformError::UnsupportedFunction(name.to_string()),
    }
}

/// A compile error of a query operator.
struct Refusal {
    code: JsonErrorCode,
    message: String,
    /// For TYPE_UNEXPECTED: the type found and the types expected.
    types: Option<(String, &'static [&'static str])>,
}

impl Refusal {
    fn not_supported(feature: impl Into<String>) -> Self {
        Refusal {
            code: JsonErrorCode::FeatureNotSupported,
            message: feature.into(),
            types: None,
        }
    }

    fn type_unexpected(actual: impl Into<String>, expected: &'static [&'static str]) -> Self {
        Refusal {
            code: JsonErrorCode::TypeUnexpected,
            message: String::new(),
            types: Some((actual.into(), expected)),
        }
    }

    fn into_error(self, operator: &'static str) -> AstTransformError {
        match self.types {
            Some((actual, expected)) => AstTransformError::JsonTypeUnexpected {
                operator,
                actual,
                expected,
            },
            None => AstTransformError::Json {
                operator,
                code: self.code,
                message: self.message,
            },
        }
    }
}

impl From<JsonPlanError> for Refusal {
    /// The message names the feature of a FEATURE_NOT_SUPPORTED once, after its code.
    fn from(e: JsonPlanError) -> Self {
        let message = match &e {
            JsonPlanError::NotSupported(feature) => feature.clone(),
            JsonPlanError::Path(PathError::FeatureNotSupported { feature, .. }) => feature.clone(),
            other => other.to_string(),
        };
        Refusal {
            code: e.code(),
            message,
            types: None,
        }
    }
}

/// Which query operator a `RETURNING` clause belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Returning {
    Value,
    Query,
}

impl Returning {
    fn name(self) -> &'static str {
        match self {
            Returning::Value => "JSON_VALUE",
            Returning::Query => "JSON_QUERY",
        }
    }

    fn expected(self) -> &'static [&'static str] {
        match self {
            Returning::Value => &JSON_VALUE_RETURNING,
            Returning::Query => &JSON_QUERY_RETURNING,
        }
    }
}

/// The `RETURNING` type `ty` of `op`, as PLK's `jsonReturning` and `visitType` read it (`RexConverter.kt:1238-1248`,
/// `:1366-1442`): `JSON` is FEATURE_NOT_SUPPORTED, a type outside the operator's set is TYPE_UNEXPECTED, and the
/// parameters are checked by [`SqlJsonType::check`]. `CLOB` is FEATURE_NOT_SUPPORTED, because PartiQL Rust has no
/// CLOB value; PLK accepts it.
fn returning_type(ty: &ast::Type, op: Returning) -> std::result::Result<SqlJsonType, Refusal> {
    use ast::Type as T;
    let unexpected = || {
        let written = ty
            .to_pretty_string(usize::MAX)
            .unwrap_or_else(|_| "this type".to_string());
        Refusal::type_unexpected(written.to_ascii_uppercase(), op.expected())
    };
    let clob = || Refusal::not_supported(format!("RETURNING CLOB in {}", op.name()));
    let sql = match ty {
        T::CharacterType(n) => SqlJsonType::Char(n.unwrap_or(1)),
        T::CharacterVaryingType(n) => SqlJsonType::Varchar(*n),
        T::StringType => SqlJsonType::String,
        T::ClobType => return Err(clob()),
        T::BooleanType => SqlJsonType::Boolean,
        T::Integer2Type => SqlJsonType::SmallInt,
        T::Integer4Type => SqlJsonType::Integer,
        T::Integer8Type => SqlJsonType::BigInt,
        T::DecimalType | T::NumericType => SqlJsonType::Decimal {
            precision: 38,
            scale: 0,
        },
        T::RealType => SqlJsonType::Real,
        T::DoublePrecisionType => SqlJsonType::Double,
        T::DateType => SqlJsonType::Date,
        T::TimeType => SqlJsonType::Time,
        T::TimestampType => SqlJsonType::Timestamp,
        T::ZonedTimestampType => SqlJsonType::TimestampTz,
        T::CustomType(c) => match custom_returning(&c.parts) {
            Some(Ok(sql)) => sql,
            Some(Err(r)) => return Err(r.with_operator(op)),
            None => return Err(unexpected()),
        },
        _ => return Err(unexpected()),
    };
    let allowed = match op {
        Returning::Value => true,
        Returning::Query => logical::is_query_returning(&sql),
    };
    if !allowed {
        return Err(unexpected());
    }
    sql.check()
        .map_err(|e| Refusal::from(JsonPlanError::Type(e)))?;
    Ok(sql)
}

/// What a type written as words reads as.
enum CustomRefusal {
    Json,
    Clob,
}

impl CustomRefusal {
    fn with_operator(self, op: Returning) -> Refusal {
        match self {
            CustomRefusal::Json => {
                Refusal::not_supported(format!("RETURNING JSON in {}", op.name()))
            }
            CustomRefusal::Clob => {
                Refusal::not_supported(format!("RETURNING CLOB in {}", op.name()))
            }
        }
    }
}

/// A `RETURNING` type written as words, with optional parameters: `None` for a type no query operator returns.
fn custom_returning(
    parts: &[ast::CustomTypePart],
) -> Option<std::result::Result<SqlJsonType, CustomRefusal>> {
    use ast::CustomTypePart as P;
    let word = |p: &P| match p {
        P::Name(n) | P::Parameterized(n, _) => n.value.to_ascii_uppercase(),
        _ => String::new(),
    };
    let params = |p: &P| -> Option<Vec<u32>> {
        match p {
            P::Name(_) => Some(vec![]),
            P::Parameterized(_, args) => args
                .iter()
                .map(|a| match a {
                    ast::CustomTypeParam::Lit(ast::Lit::Int8Lit(n)) => u32::try_from(*n).ok(),
                    ast::CustomTypeParam::Lit(ast::Lit::Int16Lit(n)) => u32::try_from(*n).ok(),
                    ast::CustomTypeParam::Lit(ast::Lit::Int32Lit(n)) => u32::try_from(*n).ok(),
                    ast::CustomTypeParam::Lit(ast::Lit::Int64Lit(n)) => {
                        u32::try_from(*n).ok().or((*n > 0).then_some(u32::MAX))
                    }
                    _ => None,
                })
                .collect(),
            _ => None,
        }
    };
    let (head, rest) = parts.split_first()?;
    let name = word(head);
    let ps = params(head)?;
    let rest: Vec<String> = rest.iter().map(word).collect();
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    let zone = match rest.as_slice() {
        [] => None,
        ["WITH", "TIME", "ZONE"] => Some(true),
        ["WITHOUT", "TIME", "ZONE"] => Some(false),
        _ => return None,
    };
    let datetime = matches!(name.as_str(), "TIME" | "TIMESTAMP");
    if zone.is_some() && !datetime {
        return None;
    }
    // A datetime precision is read and dropped: PLK keeps every digit (`Datum.java:853-856`).
    if datetime && ps.len() > 1 {
        return None;
    }
    Some(Ok(match (name.as_str(), ps.as_slice()) {
        ("TIME", _) if zone == Some(true) => SqlJsonType::TimeTz,
        ("TIME", _) => SqlJsonType::Time,
        ("TIMESTAMP", _) if zone == Some(true) => SqlJsonType::TimestampTz,
        ("TIMESTAMP", _) => SqlJsonType::Timestamp,
        ("JSON", []) => return Some(Err(CustomRefusal::Json)),
        ("CLOB", [] | [_]) => return Some(Err(CustomRefusal::Clob)),
        ("STRING", []) => SqlJsonType::String,
        ("CHAR" | "CHARACTER", []) => SqlJsonType::Char(1),
        ("CHAR" | "CHARACTER", [n]) => SqlJsonType::Char(*n),
        ("VARCHAR", []) => SqlJsonType::Varchar(None),
        ("VARCHAR", [n]) => SqlJsonType::Varchar(Some(*n)),
        ("TINYINT", []) => SqlJsonType::TinyInt,
        ("SMALLINT" | "INT2" | "INTEGER2", []) => SqlJsonType::SmallInt,
        ("INT" | "INTEGER" | "INT4" | "INTEGER4", []) => SqlJsonType::Integer,
        ("BIGINT" | "INT8" | "INTEGER8", []) => SqlJsonType::BigInt,
        ("DECIMAL" | "DEC" | "NUMERIC", []) => SqlJsonType::Decimal {
            precision: 38,
            scale: 0,
        },
        ("DECIMAL" | "DEC" | "NUMERIC", [p]) => SqlJsonType::Decimal {
            precision: *p,
            scale: 0,
        },
        ("DECIMAL" | "DEC" | "NUMERIC", [p, s]) => SqlJsonType::Decimal {
            precision: *p,
            scale: *s,
        },
        ("REAL" | "FLOAT", []) => SqlJsonType::Real,
        ("DOUBLE", []) => SqlJsonType::Double,
        ("BOOL" | "BOOLEAN", []) => SqlJsonType::Boolean,
        ("DATE", []) => SqlJsonType::Date,
        _ => return None,
    }))
}

/// The value of an expression that is a literal, or a sign on a numeric literal, as PLK's `literalOf` reads it
/// (`RexConverter.kt:1209-1230`); `None` for any other expression.
pub(super) fn literal_of(e: &ValueExpr) -> Option<Lit> {
    match e {
        ValueExpr::Lit(l) => Some(l.as_ref().clone()),
        ValueExpr::UnExpr(op @ (UnaryOp::Neg | UnaryOp::Pos), operand) => {
            let ValueExpr::Lit(l) = operand.as_ref() else {
                return None;
            };
            let neg = matches!(op, UnaryOp::Neg);
            Some(match l.as_ref() {
                Lit::Int8(i) => Lit::Int64(if neg { -i64::from(*i) } else { i64::from(*i) }),
                Lit::Int16(i) => Lit::Int64(if neg { -i64::from(*i) } else { i64::from(*i) }),
                Lit::Int32(i) => Lit::Int64(if neg { -i64::from(*i) } else { i64::from(*i) }),
                // As Kotlin's `-Long.MIN_VALUE`, which wraps.
                Lit::Int64(i) => Lit::Int64(if neg { i.wrapping_neg() } else { *i }),
                Lit::Decimal(d) => Lit::Decimal(if neg { -*d } else { *d }),
                Lit::Double(d) => Lit::Double(if neg { -*d } else { *d }),
                _ => return None,
            })
        }
        _ => None,
    }
}

/// The integer width of a `PASSING` value, where lowering knows it.
///
/// TODO: where it doesn't, the engines take the width from the integer's size, so a BIGINT 1 from the data is an
/// INT. partiql-lang-kotlin keeps it a BIGINT. A `Value` doesn't say which integer type it had.
fn int_width(value: &ValueExpr) -> Option<IntWidth> {
    match known_type(value)? {
        Known::Number(Num::SmallInt | Num::Int) => Some(IntWidth::Int),
        Known::Number(Num::BigInt) => Some(IntWidth::BigInt),
        _ => None,
    }
}

/// A type that lowering knows an expression has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Known {
    /// A character string: CHAR, VARCHAR, CLOB or STRING.
    String,
    /// The JSON type.
    Json,
    /// A number.
    Number(Num),
    /// Any other type, by name.
    Other(&'static str),
}

/// A number type, from the narrowest to the widest, so that arithmetic on two of them has the larger one.
///
/// The order is partiql-lang-kotlin's `TypePrecedence`, which puts NUMERIC below DECIMAL. Its `DiadicOperator`
/// also gives DECIMAL for NUMERIC op DECIMAL in either order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Num {
    SmallInt,
    Int,
    BigInt,
    Numeric,
    Decimal,
    Real,
    Double,
}

impl Known {
    /// The type's name in an error. These are SQL's names. partiql-lang-kotlin prints its own `PType` names, such as
    /// `INTEGER` for INT and `DOUBLE` for DOUBLE PRECISION, so only the error code and the allowed types agree.
    pub(super) fn name(self) -> &'static str {
        match self {
            Known::String => "STRING",
            Known::Json => "JSON",
            Known::Number(Num::SmallInt) => "SMALLINT",
            Known::Number(Num::Int) => "INT",
            Known::Number(Num::BigInt) => "BIGINT",
            Known::Number(Num::Decimal) => "DECIMAL",
            Known::Number(Num::Numeric) => "NUMERIC",
            Known::Number(Num::Real) => "REAL",
            Known::Number(Num::Double) => "DOUBLE PRECISION",
            Known::Other(name) => name,
        }
    }
}

/// The compile error for a `CAST` into or out of JSON whose types lowering knows, which RFC 0107 doesn't allow:
/// UNDEFINED_CAST, with the input and target types and what to use instead.
pub(super) fn undefined_cast(input: &str, target: &str, instead: &str) -> AstTransformError {
    AstTransformError::Json {
        operator: "CAST",
        code: JsonErrorCode::UndefinedCast,
        message: format!("Cannot cast input ({input}) to type: {target}. {instead}"),
    }
}

/// Whether lowering knows that `expr` has type JSON, as [`known_type`] does.
pub(super) fn is_known_json(expr: &ValueExpr) -> bool {
    known_type(expr) == Some(Known::Json)
}

/// The compile error for `feature` on a value lowering knows has type JSON: FEATURE_NOT_SUPPORTED, with PLK
/// 1.9.0's feature name from [`partiql_json::feature`] (`PlanTyper.kt:136-142`). `operator` names the form, such as
/// `path step`. A value whose type is known only at runtime gets the same refusal from the engine, fatal in both
/// modes, except `SELECT x.*`.
pub(super) fn refuse_known_json(
    operator: &'static str,
    feature: &'static str,
) -> AstTransformError {
    AstTransformError::Json {
        operator,
        code: JsonErrorCode::FeatureNotSupported,
        message: feature.to_string(),
    }
}

/// The type of `expr`, where lowering knows it.
///
/// It is known for a literal that isn't a string, NULL or MISSING (an embedded Ion literal is checked at runtime),
/// a constructor, a `CAST` to a type other than `ANY`, a predicate or logical operator, arithmetic on known numbers,
/// and a JSON operator. PLK's typer knows more, such as the result of `UPPER(x)`. Until PLR has a typer in the
/// pipeline, such an input is checked at runtime.
///
/// TODO: replace this with the static type from a typing pass, once the pipeline has one. Until then, only the
/// input checks of the JSON operators and the `PASSING` flags use it.
pub(super) fn known_type(expr: &ValueExpr) -> Option<Known> {
    Some(match expr {
        ValueExpr::Lit(lit) => match lit.as_ref() {
            Lit::Null | Lit::Missing | Lit::Variant(..) => return None,
            Lit::String(_) => Known::String,
            Lit::Int8(_) | Lit::Int16(_) => Known::Number(Num::SmallInt),
            Lit::Int32(_) => Known::Number(Num::Int),
            Lit::Int64(i) if i32::try_from(*i).is_ok() => Known::Number(Num::Int),
            Lit::Int64(_) => Known::Number(Num::BigInt),
            Lit::Decimal(_) => Known::Number(Num::Decimal),
            Lit::Double(_) => Known::Number(Num::Double),
            Lit::Bool(_) => Known::Other("BOOL"),
            Lit::Struct(_) => Known::Other("STRUCT"),
            Lit::Bag(_) => Known::Other("BAG"),
            Lit::List(_) => Known::Other("LIST"),
            Lit::DateTime(dt) => Known::Other(match dt {
                DateTime::Date(_) => "DATE",
                DateTime::Time(_) => "TIME",
                DateTime::TimeWithTz(..) => "TIME WITH TIME ZONE",
                DateTime::Timestamp(_) => "TIMESTAMP",
                DateTime::TimestampWithTz(_) => "TIMESTAMP WITH TIME ZONE",
                _ => "DATETIME",
            }),
            Lit::Interval(_) => Known::Other("INTERVAL"),
            _ => return None,
        },
        ValueExpr::TupleExpr(_) => Known::Other("STRUCT"),
        ValueExpr::ListExpr(_) => Known::Other("LIST"),
        ValueExpr::BagExpr(_) => Known::Other("BAG"),
        ValueExpr::CastExpr(cast) => cast_type(&cast.as_type)?,
        ValueExpr::IsTypeExpr(_)
        | ValueExpr::BetweenExpr(_)
        | ValueExpr::OverlapsExpr(_)
        | ValueExpr::PatternMatchExpr(_)
        | ValueExpr::UnExpr(UnaryOp::Not, _) => Known::Other("BOOL"),
        ValueExpr::Call(call) if matches!(call.name, CallName::Exists | CallName::InRows) => {
            Known::Other("BOOL")
        }
        ValueExpr::BinaryExpr(op, lhs, rhs) => match op {
            BinaryOp::And
            | BinaryOp::Or
            | BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Gt
            | BinaryOp::Gteq
            | BinaryOp::Lt
            | BinaryOp::Lteq
            | BinaryOp::In => Known::Other("BOOL"),
            op if is_arithmetic(op) => {
                // A chain such as `a + b + c` nests to the left, so its left operands are read in a loop
                let (mut first, mut widest) = (lhs, known_number(rhs)?);
                while let ValueExpr::BinaryExpr(op, l, r) = &**first {
                    if !is_arithmetic(op) {
                        break;
                    }
                    widest = widest.max(known_number(r)?);
                    first = l;
                }
                Known::Number(widest.max(known_number(first)?))
            }
            _ => return None,
        },
        ValueExpr::UnExpr(UnaryOp::Neg | UnaryOp::Pos, operand) => match known_type(operand)? {
            number @ Known::Number(_) => number,
            _ => return None,
        },
        ValueExpr::Json(json) => match json {
            logical::JsonExpr::Parse(_) => Known::Json,
            logical::JsonExpr::Value(v) => returning_known(&v.returning)?,
            logical::JsonExpr::Query(q) => match &q.returning {
                Some(ty) => returning_known(ty)?,
                // PLK types the result from the input: JSON for JSON, STRING for a string, and the input's own
                // kind per row when its type isn't known.
                None if q.api.input_json => Known::Json,
                None if known_type(&q.api.input) == Some(Known::String) => Known::String,
                None => return None,
            },
            logical::JsonExpr::Exists(_) => Known::Other("BOOL"),
            _ => return None,
        },
        _ => return None,
    })
}

fn is_arithmetic(op: &BinaryOp) -> bool {
    matches!(
        op,
        BinaryOp::Add
            | BinaryOp::Sub
            | BinaryOp::Mul
            | BinaryOp::Div
            | BinaryOp::Mod
            | BinaryOp::Exp
    )
}

fn known_number(expr: &ValueExpr) -> Option<Num> {
    match known_type(expr)? {
        Known::Number(number) => Some(number),
        _ => None,
    }
}

/// The known type of a `JSON_VALUE` or `JSON_QUERY` result of type `ty`, or `None` for a type this version doesn't
/// know.
fn returning_known(ty: &SqlJsonType) -> Option<Known> {
    Some(match ty {
        SqlJsonType::String | SqlJsonType::Char(_) | SqlJsonType::Varchar(_) => Known::String,
        SqlJsonType::TinyInt | SqlJsonType::SmallInt => Known::Number(Num::SmallInt),
        SqlJsonType::Integer => Known::Number(Num::Int),
        SqlJsonType::BigInt => Known::Number(Num::BigInt),
        SqlJsonType::Decimal { .. } => Known::Number(Num::Decimal),
        SqlJsonType::Real => Known::Number(Num::Real),
        SqlJsonType::Double => Known::Number(Num::Double),
        SqlJsonType::Boolean => Known::Other("BOOL"),
        SqlJsonType::Date => Known::Other("DATE"),
        SqlJsonType::Time => Known::Other("TIME"),
        SqlJsonType::TimeTz => Known::Other("TIME WITH TIME ZONE"),
        SqlJsonType::Timestamp => Known::Other("TIMESTAMP"),
        SqlJsonType::TimestampTz => Known::Other("TIMESTAMP WITH TIME ZONE"),
        _ => return None,
    })
}

/// The known type of a `CAST` to `ty`. `CAST(x AS ANY)` has none.
fn cast_type(ty: &Type) -> Option<Known> {
    Some(match ty {
        Type::CharacterType(_)
        | Type::CharacterVaryingType(_)
        | Type::StringType
        | Type::ClobType => Known::String,
        Type::Integer2Type => Known::Number(Num::SmallInt),
        Type::Integer4Type => Known::Number(Num::Int),
        Type::Integer8Type => Known::Number(Num::BigInt),
        Type::DecimalType => Known::Number(Num::Decimal),
        Type::NumericType => Known::Number(Num::Numeric),
        Type::RealType => Known::Number(Num::Real),
        Type::DoublePrecisionType => Known::Number(Num::Double),
        Type::BooleanType => Known::Other("BOOL"),
        Type::DateType => Known::Other("DATE"),
        Type::TimeType => Known::Other("TIME"),
        Type::TimestampType => Known::Other("TIMESTAMP"),
        Type::ZonedTimestampType => Known::Other("TIMESTAMP WITH TIME ZONE"),
        Type::BlobType => Known::Other("BLOB"),
        Type::StructType | Type::TupleType => Known::Other("STRUCT"),
        Type::ListType => Known::Other("LIST"),
        Type::BagType => Known::Other("BAG"),
        // A runtime cast to JSON gives a value of type JSON, or NULL or MISSING, as `JSON(...)` does
        Type::JsonType => Known::Json,
        _ => return None,
    })
}

impl Lowerer<'_> {
    /// Lowers a JSON operator. A compile error is reported, and lowering goes on with MISSING in the operator's
    /// place. A query operator reports at most one error, the first in PLK's order: the `RETURNING` type, the
    /// path, the behaviors, and then the input's type.
    pub(super) fn lower_json(&mut self, json: &ast::JsonExpr, cx: Cx<'_>) -> Result<ValueExpr> {
        let (input, common) = match json {
            ast::JsonExpr::Parse(parse) => (&parse.input, None),
            ast::JsonExpr::Value(v) => (&v.common.input, Some(&v.common)),
            ast::JsonExpr::Query(q) => (&q.common.input, Some(&q.common)),
            ast::JsonExpr::Exists(e) => (&e.common.input, Some(&e.common)),
            _ => return Err(super::nyi("JSON operator")),
        };
        // Apart from the rest, so that an operator nested in an operand does not hold it
        let input = self.lower_expr(input, cx)?;
        let mut others = vec![];
        for p in common.map_or(&[][..], |common| &common.passing) {
            others.push(self.lower_expr(&p.value, cx)?);
        }
        if let ast::JsonExpr::Value(v) = json {
            for behavior in [&v.on_empty, &v.on_error] {
                if let Some(ast::JsonValueBehavior::Default(e)) = behavior {
                    others.push(self.lower_expr(e, cx)?);
                }
            }
        }
        self.lower_json_call(json, input, others.into_iter())
    }

    /// Lowers a JSON operator whose operands are lowered: the input, and in `others` the `PASSING` values and then
    /// the `DEFAULT` values.
    fn lower_json_call(
        &mut self,
        json: &ast::JsonExpr,
        input: ValueExpr,
        others: IntoIter<ValueExpr>,
    ) -> Result<ValueExpr> {
        let (operator, lowered) = match json {
            ast::JsonExpr::Parse(parse) => {
                if let Some(actual) = known_type(&input).filter(|t| *t != Known::String) {
                    self.errors.push(AstTransformError::JsonTypeUnexpected {
                        operator: JSON_PARSE_OPERATOR,
                        actual: actual.name().to_string(),
                        expected: &JSON_PARSE_EXPECTED,
                    });
                    return Ok(ValueExpr::Lit(Box::new(Lit::Missing)));
                }
                return Ok(ValueExpr::Json(logical::JsonExpr::Parse(
                    logical::JsonParseExpr::new(Box::new(input), parse.unique_keys),
                )));
            }
            ast::JsonExpr::Value(v) => ("JSON_VALUE", Self::lower_json_value(v, input, others)),
            ast::JsonExpr::Query(q) => ("JSON_QUERY", Self::lower_json_query(q, input, others)),
            ast::JsonExpr::Exists(e) => ("JSON_EXISTS", Self::lower_json_exists(e, input, others)),
            _ => return Err(super::nyi("JSON operator")),
        };
        match lowered {
            Ok(expr) => Ok(ValueExpr::Json(expr)),
            Err(refusal) => {
                self.errors.push(refusal.into_error(operator));
                Ok(ValueExpr::Lit(Box::new(Lit::Missing)))
            }
        }
    }

    fn lower_json_value(
        v: &ast::JsonValue,
        input: ValueExpr,
        mut others: IntoIter<ValueExpr>,
    ) -> std::result::Result<logical::JsonExpr, Refusal> {
        let returning = match &v.returning {
            None => Ok(SqlJsonType::String),
            Some(ty) => returning_type(ty, Returning::Value),
        };
        let api = Self::lower_json_api(&v.common, input, others.by_ref());
        let mut defaults = Vec::with_capacity(2);
        for (behavior, clause) in [(&v.on_empty, "ON EMPTY"), (&v.on_error, "ON ERROR")] {
            defaults.push(match behavior {
                None | Some(ast::JsonValueBehavior::Null) => None,
                Some(ast::JsonValueBehavior::Error) => Some(Err(Refusal::not_supported(format!(
                    "ERROR {clause} in JSON_VALUE"
                )))),
                Some(ast::JsonValueBehavior::Default(_)) => {
                    Some(others.next().as_ref().and_then(literal_of).ok_or_else(|| {
                        Refusal::not_supported(format!(
                            "DEFAULT {clause} with an expression that isn't a literal in JSON_VALUE"
                        ))
                    }))
                }
                Some(_) => Some(Err(Refusal::not_supported("this JSON_VALUE behavior"))),
            });
        }
        (|| {
            let returning = returning?;
            let api = api?;
            let mut on = [JsonValueOn::Null, JsonValueOn::Null];
            for (slot, default) in on.iter_mut().zip(defaults) {
                if let Some(lit) = default {
                    #[allow(clippy::disallowed_methods, reason = "`reads_today` is true for it")]
                    let today = logical::today_utc()?;
                    *slot = logical::cast_default(&lit?, &returning, today)?;
                }
            }
            check_input(&api)?;
            let [on_empty, on_error] = on;
            let mut node = logical::JsonValueExpr::new(api, returning);
            node.on_empty = on_empty;
            node.on_error = on_error;
            Ok(logical::JsonExpr::Value(Box::new(node)))
        })()
    }

    fn lower_json_query(
        q: &ast::JsonQuery,
        input: ValueExpr,
        others: IntoIter<ValueExpr>,
    ) -> std::result::Result<logical::JsonExpr, Refusal> {
        let returning = q
            .returning
            .as_ref()
            .map(|ty| returning_type(ty, Returning::Query))
            .transpose();
        let api = Self::lower_json_api(&q.common, input, others);
        let behavior = |b: Option<ast::JsonQueryBehavior>, clause: &str| match b {
            None | Some(ast::JsonQueryBehavior::Null) => Ok(logical::JsonQueryOn::Null),
            Some(ast::JsonQueryBehavior::EmptyArray) => Ok(logical::JsonQueryOn::EmptyArray),
            Some(ast::JsonQueryBehavior::EmptyObject) => Ok(logical::JsonQueryOn::EmptyObject),
            Some(ast::JsonQueryBehavior::Error) => Err(Refusal::not_supported(format!(
                "ERROR {clause} in JSON_QUERY"
            ))),
            Some(_) => Err(Refusal::not_supported("this JSON_QUERY behavior")),
        };
        (|| {
            let returning = returning?;
            let api = api?;
            let on_empty = behavior(q.on_empty, "ON EMPTY")?;
            let on_error = behavior(q.on_error, "ON ERROR")?;
            let quotes = match q.quotes {
                None | Some(ast::JsonQuotes::Keep) => logical::JsonQuotes::Keep,
                Some(ast::JsonQuotes::Omit) => logical::JsonQuotes::Omit,
                Some(_) => return Err(Refusal::not_supported("this JSON_QUERY quotes clause")),
            };
            // §6.35 SR 3: OMIT QUOTES needs a string result, and without RETURNING an input of type JSON gives
            // JSON (`PlanTyper.kt:1550-1553`).
            if quotes == logical::JsonQuotes::Omit && returning.is_none() && api.input_json {
                return Err(Refusal::type_unexpected("JSON", &JSON_QUERY_RETURNING));
            }
            // §6.35 SR 8: the parser refuses a quotes clause after a WITH wrapper, so only a hand-built tree has it.
            if q.quotes.is_some()
                && matches!(
                    q.wrapper,
                    Some(ast::JsonWrapper::Conditional | ast::JsonWrapper::Unconditional)
                )
            {
                return Err(Refusal {
                    code: JsonErrorCode::InternalError,
                    message: "a quotes clause with WITH WRAPPER, which the parser refuses (SQL:2023 §6.35 SR 8)"
                        .to_string(),
                    types: None,
                });
            }
            let wrapper = match q.wrapper {
                None | Some(ast::JsonWrapper::Without) => logical::JsonWrapper::Without,
                Some(ast::JsonWrapper::Conditional) => logical::JsonWrapper::Conditional,
                Some(ast::JsonWrapper::Unconditional) => logical::JsonWrapper::Unconditional,
                Some(_) => return Err(Refusal::not_supported("this JSON_QUERY wrapper clause")),
            };
            check_input(&api)?;
            let mut node = logical::JsonQueryExpr::new(api);
            node.returning = returning;
            node.wrapper = wrapper;
            node.quotes = quotes;
            node.on_empty = on_empty;
            node.on_error = on_error;
            Ok(logical::JsonExpr::Query(Box::new(node)))
        })()
    }

    fn lower_json_exists(
        e: &ast::JsonExists,
        input: ValueExpr,
        others: IntoIter<ValueExpr>,
    ) -> std::result::Result<logical::JsonExpr, Refusal> {
        let api = Self::lower_json_api(&e.common, input, others);
        (|| {
            let api = api?;
            // Without ON ERROR, it is FALSE ON ERROR (§8.23 SR 1).
            let on_error = match e.on_error {
                None | Some(ast::JsonExistsBehavior::False) => logical::JsonExistsOn::False,
                Some(ast::JsonExistsBehavior::True) => logical::JsonExistsOn::True,
                Some(ast::JsonExistsBehavior::Unknown) => logical::JsonExistsOn::Unknown,
                Some(ast::JsonExistsBehavior::Error) => {
                    return Err(Refusal::not_supported("ERROR ON ERROR in JSON_EXISTS"));
                }
                Some(_) => return Err(Refusal::not_supported("this JSON_EXISTS behavior")),
            };
            check_input(&api)?;
            let mut node = logical::JsonExistsExpr::new(api);
            node.on_error = on_error;
            Ok(logical::JsonExpr::Exists(Box::new(node)))
        })()
    }

    /// Takes the lowered `PASSING` values from `others`, and compiles the path with the `PASSING` names, as PLK's
    /// `jsonCommon` checks it when the query compiles (`RexConverter.kt:1142-1173`). A name binds the variable
    /// spelled the same, quoted or not.
    fn lower_json_api(
        common: &ast::JsonApiCommon,
        input: ValueExpr,
        others: impl Iterator<Item = ValueExpr>,
    ) -> std::result::Result<JsonApiExpr, Refusal> {
        let mut passing = Vec::with_capacity(common.passing.len());
        for (p, value) in common.passing.iter().zip(others) {
            let typed_json = known_type(&value) == Some(Known::Json);
            let width = int_width(&value);
            passing.push(JsonPassingExpr::new(
                value,
                p.name.value.clone(),
                p.format_json,
                typed_json,
                width,
            ));
        }
        let names: Vec<&str> = passing.iter().map(|p| p.name.as_str()).collect();
        let path = match JsonPathPlan::compile(&common.path, &names) {
            Ok(path) => path,
            Err(e) => return Err(JsonPlanError::Path(e).into()),
        };
        let input_json = known_type(&input) == Some(Known::Json);
        Ok(JsonApiExpr::new(Box::new(input), input_json, path, passing))
    }
}

/// The input of a known type that is neither a string nor JSON is TYPE_UNEXPECTED, as PLK's typer reports it
/// (`PlanTyper.kt:275-285`).
fn check_input(api: &JsonApiExpr) -> std::result::Result<(), Refusal> {
    match known_type(&api.input) {
        Some(Known::String | Known::Json) | None => Ok(()),
        Some(actual) => Err(Refusal::type_unexpected(
            actual.name(),
            &QUERY_INPUT_EXPECTED,
        )),
    }
}

#[cfg(test)]
mod tests {
    use crate::LogicalPlanner;
    use assert_matches::assert_matches;
    use partiql_ast_passes::error::AstTransformError;
    use partiql_catalog::catalog::{PartiqlCatalog, SharedCatalog};
    use partiql_json::{feature, JsonErrorCode};
    use partiql_logical::{BindingsOp, JsonExpr, LogicalPlan, ValueExpr};

    fn lower(text: &str) -> Result<LogicalPlan<BindingsOp>, Vec<AstTransformError>> {
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        let parsed = partiql_parser::Parser::default()
            .parse(text)
            .unwrap_or_else(|e| panic!("{text} must parse: {:?}", e.errors));
        LogicalPlanner::new(&catalog as &dyn SharedCatalog)
            .lower(&parsed)
            .map_err(|e| e.errors)
    }

    fn errors(text: &str) -> Vec<AstTransformError> {
        lower(text).expect_err(text)
    }

    /// The `JSON(...)` node of a query that is one expression.
    fn json_node(plan: &LogicalPlan<BindingsOp>) -> Option<&JsonExpr> {
        plan.operators().iter().find_map(|op| match op {
            BindingsOp::ExprQuery(q) => match &q.expr {
                ValueExpr::Json(json) => Some(json),
                _ => None,
            },
            _ => None,
        })
    }

    // PLK's planner JsonParseTest, aStringArgumentTypesAsJson. PLR has no CLOB, so `CAST('{}' AS CLOB)` becomes
    // `CAST('{}' AS STRING)`.
    #[test]
    fn a_string_input_lowers_to_the_json_node() {
        for text in [
            "JSON('{}')",
            "JSON('{}' WITH UNIQUE KEYS)",
            "JSON(CAST('{}' AS VARCHAR(10)))",
            "JSON(CAST('{}' AS CHAR(2)))",
            "JSON(CAST('{}' AS STRING))",
            "JSON(NULL)",
        ] {
            let plan = lower(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
            assert_matches!(json_node(&plan), Some(JsonExpr::Parse(_)), "{text}");
        }
    }

    #[test]
    fn the_node_keeps_the_key_uniqueness() {
        for (text, unique) in [
            ("JSON('{}')", false),
            ("JSON('{}' FORMAT JSON)", false),
            ("JSON('{}' WITHOUT UNIQUE KEYS)", false),
            ("JSON('{}' WITH UNIQUE)", true),
            ("JSON('{}' FORMAT JSON WITH UNIQUE KEYS)", true),
        ] {
            let plan = lower(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
            assert_matches!(
                json_node(&plan),
                Some(JsonExpr::Parse(p)) if p.unique_keys == unique,
                "{text}"
            );
        }
    }

    // A type that lowering doesn't know is checked at runtime: a variable, an embedded Ion value, MISSING, a
    // function result and `CAST(x AS ANY)`.
    #[test]
    fn an_input_whose_type_is_not_known_lowers() {
        for text in [
            "JSON(x)",
            "JSON(`\"{}\"`)",
            "JSON(MISSING)",
            "JSON(UPPER(x))",
            "JSON(CAST(x AS ANY))",
            "JSON(x || 'a')",
            "SELECT VALUE JSON(t.v) FROM t AS t",
        ] {
            lower(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        }
    }

    // PLK's planner JsonParseTest, anArgumentOfAnotherKnownTypeIsACompileError, and the known types PLR adds.
    #[test]
    fn an_input_of_another_known_type_is_type_unexpected() {
        for (text, actual) in [
            ("JSON(42)", "INT"),
            ("JSON(DATE '2024-01-01')", "DATE"),
            ("JSON(true)", "BOOL"),
            ("JSON([1, 2])", "LIST"),
            ("JSON(42 WITH UNIQUE KEYS)", "INT"),
            ("JSON(<<1>>)", "BAG"),
            ("JSON({'a': x})", "STRUCT"),
            ("JSON(CAST(x AS INT))", "INT"),
            ("JSON(1 + 2.5)", "DECIMAL"),
            ("JSON(-1)", "INT"),
            ("JSON(x = 1)", "BOOL"),
            ("JSON(x IS NULL)", "BOOL"),
            ("JSON(x LIKE 'a')", "BOOL"),
            ("JSON(NOT x)", "BOOL"),
            ("JSON(JSON('1'))", "JSON"),
        ] {
            let errs = errors(text);
            assert_matches!(
                errs.as_slice(),
                [AstTransformError::JsonTypeUnexpected { operator: "JSON(...)", actual: a, expected }]
                    if a == actual && expected == &["CHAR", "VARCHAR", "CLOB", "STRING"],
                "{text}: {errs:?}"
            );
        }
    }

    // A path step, `UNPIVOT` and `SELECT x.*` on a value lowering knows has type JSON are compile errors with
    // PLK's feature names. A step on a value whose type isn't known lowers, and the engine refuses it.
    #[test]
    fn steps_unpivot_and_select_star_on_known_json_are_refused() {
        let feature_of = |text: &str| -> Vec<(&'static str, String)> {
            errors(text)
                .into_iter()
                .map(|e| match e {
                    AstTransformError::Json {
                        operator,
                        code: JsonErrorCode::FeatureNotSupported,
                        message,
                    } => (operator, message),
                    other => panic!("{text}: {other:?}"),
                })
                .collect()
        };
        let step = ("path step", feature::PATH_STEP.to_string());
        for text in [
            "JSON('{}').a",
            "JSON('[1]')[0]",
            "JSON('[1]')[*]",
            "JSON('{}').*",
            "JSON(NULL).a",
            "JSON_QUERY(JSON('[1]'), 'lax $').a",
            "SELECT VALUE i FROM JSON('{}').a AS i",
        ] {
            assert_eq!(feature_of(text), [step.clone()], "{text}");
        }
        assert_eq!(
            feature_of("SELECT k FROM UNPIVOT JSON('{}') AS v AT k"),
            [("UNPIVOT", feature::UNPIVOT.to_string())]
        );
        assert_eq!(
            feature_of("SELECT JSON('{}').* FROM <<1>> AS t"),
            [("SELECT x.*", feature::SELECT_STAR.to_string())]
        );
        lower("SELECT VALUE x.a FROM <<JSON('{}')>> AS x").unwrap_or_else(|e| panic!("{e:?}"));
        lower("JSON_QUERY('[1]', 'lax $').a").unwrap_or_else(|e| panic!("{e:?}"));
    }

    // RFC 0107's CAST table: a value of type JSON casts to JSON unchanged, a NULL literal gives SQL NULL of type
    // JSON, a value whose type isn't known is cast when the query runs, and any other cast into or out of JSON
    // whose types are known is UNDEFINED_CAST at compile time.
    #[test]
    fn casts_into_and_out_of_json_follow_the_rfc() {
        let expr_of = |text: &str| {
            let plan = lower(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
            plan.operators().iter().find_map(|op| match op {
                BindingsOp::ExprQuery(q) => Some(q.expr.clone()),
                _ => None,
            })
        };
        assert_matches!(
            expr_of("CAST(JSON('1') AS JSON)"),
            Some(ValueExpr::Json(JsonExpr::Parse(_)))
        );
        assert_matches!(
            expr_of("CAST(NULL AS JSON)").as_ref(),
            Some(ValueExpr::Json(JsonExpr::Parse(p))) if matches!(*p.input, ValueExpr::Lit(_))
        );
        for text in [
            "CAST('{}' AS JSON)",
            "CAST(1 AS json)",
            "CAST(JSON('1') AS INT)",
            "CAST(JSON(NULL) AS STRING)",
        ] {
            let errs = errors(text);
            assert_matches!(
                errs.as_slice(),
                [AstTransformError::Json {
                    operator: "CAST",
                    code: JsonErrorCode::UndefinedCast,
                    ..
                }],
                "{text}: {errs:?}"
            );
        }
        // A runtime cast to JSON has type JSON, so what follows it is decided here too
        for text in [
            "SELECT VALUE CAST(CAST(x AS JSON) AS INT) FROM <<1>> AS x",
            "SELECT VALUE (CAST(x AS JSON)).a FROM <<1>> AS x",
        ] {
            assert!(!errors(text).is_empty(), "{text}");
        }
        assert!(
            errors("CAST(JSON('1') AS INT)")[0]
                .to_string()
                .contains("to type: INT."),
            "the message names the target type"
        );
        assert!(
            errors("CAST('{}' AS JSON)")[0]
                .to_string()
                .contains("Use JSON(text)"),
            "the message names what to use instead"
        );
    }

    // PLK 1.9.0 compiles these, so PLR does too. The partiql-tests cases in fail/static-analysis/primitives/json.ion
    // that expect them to fail wait for PLK.
    #[test]
    fn json_mixed_with_other_types_lowers_as_in_plk() {
        for text in [
            "COALESCE(JSON('null'), 'none')",
            "CASE WHEN true THEN JSON('1') ELSE 'a' END",
            "NULLIF(JSON('1'), 'a')",
            "SELECT JSON('1') AS a FROM <<1>> AS x UNION ALL SELECT 'a' AS a FROM <<1>> AS y",
            "SELECT SUM(JSON('1')) AS s FROM <<1>> AS x",
        ] {
            lower(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        }
    }

    // The name of each known type in TYPE_UNEXPECTED.
    #[test]
    fn type_unexpected_names_each_known_type() {
        for (text, actual) in [
            ("JSON(CAST(x AS SMALLINT))", "SMALLINT"),
            ("JSON(CAST(x AS BIGINT))", "BIGINT"),
            ("JSON(CAST(x AS DECIMAL))", "DECIMAL"),
            ("JSON(CAST(x AS NUMERIC))", "NUMERIC"),
            ("JSON(CAST(x AS REAL))", "REAL"),
            ("JSON(CAST(x AS DOUBLE PRECISION))", "DOUBLE PRECISION"),
            ("JSON(CAST(x AS BOOL))", "BOOL"),
            ("JSON(CAST(x AS DATE))", "DATE"),
            ("JSON(CAST(x AS TIME))", "TIME"),
            ("JSON(CAST(x AS TIMESTAMP))", "TIMESTAMP"),
            (
                "JSON(CAST(x AS TIMESTAMP WITH TIME ZONE))",
                "TIMESTAMP WITH TIME ZONE",
            ),
            ("JSON(CAST(x AS STRUCT))", "STRUCT"),
            ("JSON(CAST(x AS TUPLE))", "STRUCT"),
            ("JSON(CAST(x AS LIST))", "LIST"),
            ("JSON(CAST(x AS BAG))", "BAG"),
            ("JSON(3000000000)", "BIGINT"),
            ("JSON(1.5)", "DECIMAL"),
            ("JSON(1e0)", "DOUBLE PRECISION"),
            ("JSON(1 + 1e0)", "DOUBLE PRECISION"),
            ("JSON(+1.5)", "DECIMAL"),
            ("JSON(TIME '12:00:00')", "TIME"),
            (
                "JSON(TIME WITH TIME ZONE '12:00:00+01:00')",
                "TIME WITH TIME ZONE",
            ),
            ("JSON(TIMESTAMP '2024-01-01 12:00:00')", "TIMESTAMP"),
            (
                "JSON(TIMESTAMP WITH TIME ZONE '2024-01-01 12:00:00+01:00')",
                "TIMESTAMP WITH TIME ZONE",
            ),
            ("JSON(INTERVAL '1' DAY)", "INTERVAL"),
            ("JSON(x BETWEEN 1 AND 2)", "BOOL"),
            ("JSON(x IN [1, 2])", "BOOL"),
            ("JSON(EXISTS(SELECT VALUE 1 FROM <<1>> AS y))", "BOOL"),
            ("JSON(x AND y)", "BOOL"),
            ("JSON((a, b) OVERLAPS (c, d))", "BOOL"),
            // partiql-lang-kotlin has no `^`. Typing it as the wider operand, as with `+`, is this crate's own
            // provisional choice.
            ("JSON(2 ^ 3)", "INT"),
            ("JSON(2 ^ 0.5)", "DECIMAL"),
            ("JSON(CAST(x AS SMALLINT) + 1)", "INT"),
            ("JSON(1 + CAST(x AS NUMERIC))", "NUMERIC"),
            ("JSON(CAST(x AS BIGINT) + 1.5e0)", "DOUBLE PRECISION"),
            ("JSON(CAST(x AS REAL) * 1.5)", "REAL"),
            ("JSON(CAST(x AS NUMERIC) + CAST(y AS DECIMAL))", "DECIMAL"),
            ("JSON(CAST(y AS DECIMAL) - CAST(x AS NUMERIC))", "DECIMAL"),
        ] {
            let errs = errors(text);
            assert_matches!(
                errs.as_slice(),
                [AstTransformError::JsonTypeUnexpected { actual: a, .. }] if a == actual,
                "{text}: {errs:?}"
            );
        }
    }

    // The message is PLK's, which doesn't name the operator. The `operator` field does.
    #[test]
    fn type_unexpected_has_plks_message_and_names_the_operator() {
        let errs =
            errors("SELECT VALUE JSON(t.a + 1) FROM <<{'a': 1}>> AS t WHERE JSON(42) IS NULL");
        assert_matches!(
            errs.as_slice(),
            [AstTransformError::JsonTypeUnexpected {
                operator: "JSON(...)",
                ..
            }],
            "{errs:?}"
        );
        assert_eq!(
            errs[0].to_string(),
            "Unexpected type encountered: INT. Allowed types: CHAR, VARCHAR, CLOB, STRING."
        );
    }

    // `CAST(x AS BLOB)` is not implemented, so the BLOB arm of `cast_type` waits for it.
    #[test]
    fn a_blob_input_waits_for_cast_to_blob() {
        assert_eq!(
            super::cast_type(&partiql_logical::Type::BlobType),
            Some(super::Known::Other("BLOB"))
        );
        let errs = errors("JSON(CAST(x AS BLOB))");
        assert_matches!(
            errs.as_slice(),
            [AstTransformError::NotYetImplemented(m)] if m.contains("CAST to BLOB"),
            "{errs:?}"
        );
    }

    // Arithmetic or a sign on an operand of unknown type has no known type.
    #[test]
    fn arithmetic_on_an_unknown_operand_is_not_known() {
        for text in ["JSON(x + 1)", "JSON(1 - x)", "JSON(-x)", "JSON('a' * 2)"] {
            lower(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        }
    }

    /// The query operator node of a query that is one expression, or the errors.
    fn json_op(text: &str) -> JsonExpr {
        let plan = lower(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        json_node(&plan)
            .cloned()
            .unwrap_or_else(|| panic!("{text}: no JSON node"))
    }

    /// The code of the one error lowering `text` reports.
    fn json_code(text: &str) -> partiql_json::JsonErrorCode {
        let errs = errors(text);
        match errs.as_slice() {
            [AstTransformError::Json { code, .. }] => *code,
            [AstTransformError::JsonTypeUnexpected { .. }] => JsonErrorCode::TypeUnexpected,
            other => panic!("{text}: {other:?}"),
        }
    }

    fn known(text: &str) -> Option<super::Known> {
        let plan = lower(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        let expr = plan.operators().iter().find_map(|op| match op {
            BindingsOp::ExprQuery(q) => Some(q.expr.clone()),
            _ => None,
        });
        super::known_type(&expr.expect("an expression"))
    }

    // PLK's planner JsonQueryOperatorsTest, resultTypes.
    #[test]
    fn result_types() {
        use super::{Known, Num};
        for (text, ty) in [
            ("JSON_VALUE('{}', 'lax $.a')", Some(Known::String)),
            (
                "JSON_VALUE('{}', 'lax $.a' RETURNING INT DEFAULT 0 ON EMPTY)",
                Some(Known::Number(Num::Int)),
            ),
            (
                "JSON_VALUE(JSON('{}'), 'lax $.a' RETURNING DECIMAL(5, 2))",
                Some(Known::Number(Num::Decimal)),
            ),
            ("JSON_QUERY(JSON('{}'), 'lax $.a')", Some(Known::Json)),
            ("JSON_QUERY('{}', 'lax $.a')", Some(Known::String)),
            (
                "JSON_QUERY(JSON('{}'), 'lax $.a' RETURNING VARCHAR(10))",
                Some(Known::String),
            ),
            ("JSON_QUERY(x, 'lax $.a')", None),
            (
                "JSON_EXISTS('{}', 'lax $.a ? (@ == $x)' PASSING 1 AS x)",
                Some(Known::Other("BOOL")),
            ),
        ] {
            assert_eq!(known(text), ty, "{text}");
        }
    }

    #[test]
    fn the_nodes_keep_every_option() {
        use partiql_logical::{
            IntWidth, JsonExistsOn, JsonQueryOn, JsonQuotes, JsonValueOn, JsonWrapper, Lit,
            SqlJsonType,
        };
        let JsonExpr::Value(v) = json_op(
            "JSON_VALUE(JSON('{}'), 'lax $.a[$i] + $j' PASSING 1 AS i, CAST(x AS BIGINT) AS j, y FORMAT JSON AS k \
             RETURNING INT DEFAULT -1 ON EMPTY DEFAULT TRUE ON ERROR)",
        ) else {
            panic!()
        };
        assert!(v.api.input_json);
        assert_eq!(v.returning, SqlJsonType::Integer);
        assert_eq!(v.on_empty, JsonValueOn::Default(Lit::Int64(-1)));
        // PLK: `DEFAULT TRUE` cast to INT is 1.
        assert_eq!(v.on_error, JsonValueOn::Default(Lit::Int64(1)));
        let names: Vec<_> = v.api.passing.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["i", "j", "k"]);
        assert_eq!(v.api.passing[0].int_width, Some(IntWidth::Int));
        assert_eq!(v.api.passing[1].int_width, Some(IntWidth::BigInt));
        assert_eq!(v.api.passing[2].int_width, None);
        assert!(v.api.passing[2].format_json && !v.api.passing[2].typed_json);
        // Slots follow the path's variables in the order of first use: $i, then $j.
        assert_eq!(v.api.path.slots, [0, 1]);

        let JsonExpr::Query(q) = json_op(
            "JSON_QUERY('{}', 'lax $' PASSING JSON('1') AS a, JSON_QUERY(JSON('1'), 'lax $') AS b, \
             JSON_QUERY('1', 'lax $') AS c WITH CONDITIONAL WRAPPER EMPTY ARRAY ON EMPTY EMPTY OBJECT ON ERROR)",
        ) else {
            panic!()
        };
        let typed: Vec<_> = q.api.passing.iter().map(|p| p.typed_json).collect();
        assert_eq!(typed, [true, true, false]);
        assert!(!q.api.input_json && q.returning.is_none());
        assert_eq!(q.wrapper, JsonWrapper::Conditional);
        assert_eq!(q.quotes, JsonQuotes::Keep);
        assert_eq!(q.on_empty, JsonQueryOn::EmptyArray);
        assert_eq!(q.on_error, JsonQueryOn::EmptyObject);

        let JsonExpr::Query(q) = json_op("JSON_QUERY('{}', 'lax $' RETURNING CHAR OMIT QUOTES)")
        else {
            panic!()
        };
        assert_eq!(q.returning, Some(SqlJsonType::Char(1)));
        assert_eq!(q.quotes, JsonQuotes::Omit);
        assert_eq!(q.wrapper, JsonWrapper::Without);

        for (clause, on) in [
            ("", JsonExistsOn::False),
            ("FALSE ON ERROR", JsonExistsOn::False),
            ("TRUE ON ERROR", JsonExistsOn::True),
            ("UNKNOWN ON ERROR", JsonExistsOn::Unknown),
        ] {
            let JsonExpr::Exists(e) = json_op(&format!("JSON_EXISTS('{{}}', 'lax $' {clause})"))
            else {
                panic!()
            };
            assert_eq!(e.on_error, on, "{clause}");
        }
    }

    #[test]
    fn returning_types_map_to_sql_json_types() {
        use partiql_logical::SqlJsonType as T;
        for (ty, expected) in [
            ("STRING", T::String),
            ("CHAR", T::Char(1)),
            ("CHAR(3)", T::Char(3)),
            ("CHARACTER(3)", T::Char(3)),
            ("VARCHAR", T::Varchar(None)),
            ("VARCHAR(10)", T::Varchar(Some(10))),
            ("CHAR VARYING(4)", T::Varchar(Some(4))),
            ("TINYINT", T::TinyInt),
            ("SMALLINT", T::SmallInt),
            ("INT", T::Integer),
            ("INTEGER", T::Integer),
            ("BIGINT", T::BigInt),
            (
                "DECIMAL",
                T::Decimal {
                    precision: 38,
                    scale: 0,
                },
            ),
            (
                "NUMERIC(5)",
                T::Decimal {
                    precision: 5,
                    scale: 0,
                },
            ),
            (
                "DECIMAL(5, 2)",
                T::Decimal {
                    precision: 5,
                    scale: 2,
                },
            ),
            ("FLOAT", T::Real),
            ("REAL", T::Real),
            ("DOUBLE PRECISION", T::Double),
            ("BOOL", T::Boolean),
            ("BOOLEAN", T::Boolean),
            ("DATE", T::Date),
            ("TIME", T::Time),
            ("TIME(3)", T::Time),
            ("TIME WITH TIME ZONE", T::TimeTz),
            ("TIME(3) WITH TIME ZONE", T::TimeTz),
            ("TIME WITHOUT TIME ZONE", T::Time),
            ("TIMESTAMP", T::Timestamp),
            ("TIMESTAMP(6)", T::Timestamp),
            ("TIMESTAMP WITH TIME ZONE", T::TimestampTz),
            ("TIMESTAMP WITHOUT TIME ZONE", T::Timestamp),
        ] {
            let JsonExpr::Value(v) = json_op(&format!("JSON_VALUE('1', 'lax $' RETURNING {ty})"))
            else {
                panic!()
            };
            assert_eq!(v.returning, expected, "{ty}");
        }
    }

    // PLK's anInputOfAnotherKnownTypeIsACompileError.
    #[test]
    fn a_query_operator_input_of_another_known_type_is_type_unexpected() {
        for (text, actual) in [
            ("JSON_VALUE(1, 'lax $')", "INT"),
            ("JSON_QUERY(DATE '2024-01-01', 'lax $')", "DATE"),
            ("JSON_EXISTS(true, 'lax $')", "BOOL"),
            ("JSON_EXISTS(JSON_EXISTS('1', 'lax $'), 'lax $')", "BOOL"),
            (
                "JSON_VALUE(JSON_VALUE('1', 'lax $' RETURNING INT), 'lax $')",
                "INT",
            ),
        ] {
            let errs = errors(text);
            assert_matches!(
                errs.as_slice(),
                [AstTransformError::JsonTypeUnexpected { actual: a, expected, .. }]
                    if a == actual && expected == &["CHAR", "VARCHAR", "CLOB", "STRING", "JSON"],
                "{text}: {errs:?}"
            );
        }
        for text in [
            "JSON_VALUE(JSON('1'), 'lax $')",
            "JSON_VALUE(JSON_QUERY('1', 'lax $'), 'lax $')",
            "JSON_VALUE(CAST(x AS VARCHAR(3)), 'lax $')",
            "JSON_VALUE(x, 'lax $')",
            "JSON_VALUE(NULL, 'lax $')",
            "JSON_VALUE(MISSING, 'lax $')",
        ] {
            lower(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        }
    }

    // PLK's aBadPathIsACompileError and aPathThatIsNotALiteralIsReportedAsSuch.
    #[test]
    fn a_bad_path_is_invalid_json_path() {
        use JsonErrorCode::InvalidJsonPath;
        for text in [
            "JSON_VALUE('{}', 'lax $.')",
            "JSON_VALUE('{}', 'lax $x')",
            "JSON_VALUE('{}', 'lax $FOO' PASSING 1 AS foo)",
            "JSON_VALUE('{}', 'lax $v' PASSING 1 AS V)",
            "SELECT JSON_EXISTS(t.x, 'lax $[') FROM <<>> AS t WHERE false",
            "JSON_VALUE('{\"a\": 1}', 'lax ' || '$.a')",
            "SELECT JSON_QUERY(t.doc, t.p) FROM <<>> AS t",
            "json_exists('{}', CAST('lax $' AS STRING))",
            "JSON_VALUE('{}')",
        ] {
            assert_eq!(json_code(text), InvalidJsonPath, "{text}");
        }
        assert_eq!(
            errors("JSON_QUERY(p, x)")[0].to_string(),
            "INVALID_JSON_PATH: the path of JSON_QUERY must be a character string literal"
        );
    }

    // PLK's aQuotedOperatorNameIsAnOrdinaryCall and aQuotedPassingNameIsMatchedAsWritten.
    #[test]
    fn quoted_names() {
        for text in [
            "\"json_value\"('{\"a\": 1}', 'lax $.a')",
            "\"JSON_VALUE\"('{\"a\": 1}', 'lax $.a')",
        ] {
            let errs = errors(text);
            assert_matches!(
                errs.as_slice(),
                [AstTransformError::UnsupportedFunction(_)],
                "{text}"
            );
        }
        lower("JSON_VALUE('{}', 'lax $FOO' PASSING 1 AS \"FOO\")").unwrap();
    }

    // PLK's notSupportedYet, and PLR's refusal of RETURNING CLOB.
    #[test]
    fn refusals_are_feature_not_supported() {
        assert_eq!(
            errors("JSON_VALUE('{}', 'lax $' ERROR ON ERROR)")[0].to_string(),
            "FEATURE_NOT_SUPPORTED: ERROR ON ERROR in JSON_VALUE"
        );
        assert_eq!(
            errors("JSON_VALUE('{}', 'lax $' PASSING 1 AS a, 2 AS a)")[0].to_string(),
            "FEATURE_NOT_SUPPORTED: two PASSING arguments named a"
        );
        use JsonErrorCode::FeatureNotSupported;
        for text in [
            "JSON_VALUE('{}', 'lax $' ERROR ON ERROR)",
            "JSON_VALUE('{}', 'lax $' ERROR ON EMPTY)",
            "JSON_QUERY('{}', 'lax $' ERROR ON EMPTY)",
            "JSON_QUERY('{}', 'lax $' ERROR ON ERROR)",
            "JSON_EXISTS('{}', 'lax $' ERROR ON ERROR)",
            "JSON_VALUE('{}', 'lax $' DEFAULT 1 + 1 ON EMPTY)",
            "JSON_VALUE('{}', 'lax $' DEFAULT x ON EMPTY)",
            "JSON_VALUE('{}', 'lax $' DEFAULT MISSING ON ERROR)",
            "JSON_VALUE('{}', 'lax $' DEFAULT [1] ON ERROR)",
            "JSON_QUERY('{}', 'lax $' RETURNING JSON)",
            "JSON_VALUE('{}', 'lax $' RETURNING JSON)",
            "JSON_VALUE('{}', 'lax $' PASSING 1 AS a, 2 AS a)",
            "JSON_QUERY('{}', 'lax $' RETURNING CLOB)",
            "JSON_VALUE('{}', 'lax $' RETURNING CLOB(5))",
            "JSON_VALUE('{}', 'lax $' RETURNING DECIMAL(38, 29))",
            "JSON_VALUE('{}', 'lax $' RETURNING DECIMAL(39, 2))",
            "JSON_VALUE('{}', 'lax $ ? (@ like_regex \"a\")')",
        ] {
            assert_eq!(json_code(text), FeatureNotSupported, "{text}");
        }
    }

    // PLK's aReturningTypeThatIsNotAllowedIsACompileError.
    #[test]
    fn a_returning_type_that_is_not_allowed_is_type_unexpected() {
        use JsonErrorCode::TypeUnexpected;
        for text in [
            "JSON_VALUE('{}', 'lax $' RETURNING BAG)",
            "JSON_QUERY('{}', 'lax $' RETURNING INT)",
            "JSON_QUERY('{}', 'lax $' RETURNING BOOLEAN)",
            "JSON_VALUE('{}', 'lax $' RETURNING INTERVAL DAY)",
            "JSON_VALUE('{}', 'lax $' RETURNING STRUCT)",
            "JSON_VALUE('{}', 'lax $' RETURNING FOO)",
            "JSON_VALUE('{}', 'lax $' RETURNING MAP<STRING, INT>)",
            "JSON_QUERY(JSON('{}'), 'lax $' OMIT QUOTES)",
        ] {
            assert_eq!(json_code(text), TypeUnexpected, "{text}");
        }
        // PLK's omitQuotesWithAStringResultIsFine.
        for text in [
            "JSON_QUERY('{}', 'lax $' OMIT QUOTES)",
            "JSON_QUERY(JSON('{}'), 'lax $' RETURNING STRING OMIT QUOTES)",
            "JSON_QUERY(x, 'lax $' OMIT QUOTES)",
        ] {
            lower(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        }
    }

    // A precision or length of 0, or a scale above the precision, is INTERNAL_ERROR, and a length above the text
    // limit is JSON_LIMIT_EXCEEDED.
    #[test]
    fn returning_parameters_are_checked() {
        use JsonErrorCode::{InternalError, JsonLimitExceeded};
        for (text, code) in [
            (
                "JSON_VALUE('{}', 'lax $' RETURNING DECIMAL(0))",
                InternalError,
            ),
            (
                "JSON_VALUE('{}', 'lax $' RETURNING DECIMAL(2, 3))",
                InternalError,
            ),
            (
                "JSON_VALUE('{}', 'lax $' RETURNING CHAR(20000001))",
                JsonLimitExceeded,
            ),
            (
                "JSON_QUERY('{}', 'lax $' RETURNING VARCHAR(20000001))",
                JsonLimitExceeded,
            ),
        ] {
            assert_eq!(json_code(text), code, "{text}");
        }
        lower("JSON_VALUE('{}', 'lax $' RETURNING CHAR(20000000))").unwrap();
    }

    // PLK's aDefaultThatIsNotAValueOfTheTypeIsACompileError and aDefaultCastFailsAtCompileTime.
    #[test]
    fn a_default_that_fails_its_cast_is_a_compile_error() {
        use JsonErrorCode::{InvalidCharValueForCast, NumericValueOutOfRange, UndefinedCast};
        for (text, code) in [
            (
                "JSON_VALUE('{}', 'lax $' RETURNING INT DEFAULT 'x' ON EMPTY)",
                InvalidCharValueForCast,
            ),
            (
                "JSON_VALUE('{}', 'lax $' RETURNING BOOLEAN DEFAULT 'maybe' ON ERROR)",
                InvalidCharValueForCast,
            ),
            (
                "JSON_VALUE('{}', 'lax $' RETURNING TINYINT DEFAULT 300 ON EMPTY)",
                NumericValueOutOfRange,
            ),
            (
                "JSON_VALUE('{}', 'lax $' RETURNING DATE DEFAULT '2024-02-30' ON EMPTY)",
                InvalidCharValueForCast,
            ),
            (
                "JSON_VALUE('{}', 'lax $' RETURNING DATE DEFAULT 1 ON EMPTY)",
                UndefinedCast,
            ),
            (
                "JSON_VALUE('{}', 'lax $' RETURNING INT DEFAULT INTERVAL '1' DAY ON EMPTY)",
                UndefinedCast,
            ),
        ] {
            assert_eq!(json_code(text), code, "{text}");
        }
        // The message names the code's cause, not the literal.
        let message = errors("JSON_VALUE('{}', 'lax $' RETURNING INT DEFAULT 'secret' ON EMPTY)")
            [0]
        .to_string();
        assert!(!message.contains("secret"), "{message}");
    }

    #[test]
    fn defaults_are_cast_when_the_query_compiles() {
        use partiql_logical::{JsonValueOn, Lit};
        use rust_decimal::Decimal;
        let on_empty = |text: &str| match json_op(text) {
            JsonExpr::Value(v) => v.on_empty,
            other => panic!("{other:?}"),
        };
        for (text, expected) in [
            (
                "JSON_VALUE('{}', 'lax $' DEFAULT 'none' ON EMPTY)",
                JsonValueOn::Default(Lit::String("none".into())),
            ),
            (
                "JSON_VALUE('{}', 'lax $' DEFAULT 7 ON EMPTY)",
                JsonValueOn::Default(Lit::String("7".into())),
            ),
            (
                "JSON_VALUE('{}', 'lax $' RETURNING DECIMAL(5, 2) DEFAULT 1.5 ON EMPTY)",
                JsonValueOn::Default(Lit::Decimal(Decimal::new(150, 2))),
            ),
            (
                "JSON_VALUE('{}', 'lax $' RETURNING DOUBLE PRECISION DEFAULT -2 ON EMPTY)",
                JsonValueOn::Default(Lit::Double((-2.0).into())),
            ),
            (
                // Not padded in the plan: an engine pads it.
                "JSON_VALUE('{}', 'lax $' RETURNING CHAR(3) DEFAULT 'a' ON EMPTY)",
                JsonValueOn::Default(Lit::String("a".into())),
            ),
            (
                "JSON_VALUE('{}', 'lax $' RETURNING INT DEFAULT NULL ON EMPTY)",
                JsonValueOn::Null,
            ),
            (
                "JSON_VALUE('{}', 'lax $' RETURNING INT DEFAULT 'null.int' ON EMPTY)",
                JsonValueOn::Null,
            ),
            (
                "JSON_VALUE('{}', 'lax $' RETURNING STRING DEFAULT DATE '2024-01-31' ON EMPTY)",
                JsonValueOn::Default(Lit::String("2024-01-31".into())),
            ),
        ] {
            assert_eq!(on_empty(text), expected, "{text}");
        }
        // `==` on a decimal ignores its scale, so check it too.
        assert_matches!(
            on_empty("JSON_VALUE('{}', 'lax $' RETURNING DECIMAL(5, 2) DEFAULT 1.5 ON EMPTY)"),
            JsonValueOn::Default(Lit::Decimal(d)) if d.scale() == 2
        );
        // A TIME cast to a TIMESTAMP takes today's date in UTC. Yesterday is allowed too, for a run at midnight.
        let JsonValueOn::Default(Lit::DateTime(ts)) = on_empty(
            "JSON_VALUE('{}', 'lax $' RETURNING TIMESTAMP DEFAULT TIME '12:00:00' ON EMPTY)",
        ) else {
            panic!()
        };
        let today = partiql_logical::today_utc().unwrap();
        let day = |d: partiql_json_item::JsonDate| (d.year, d.month, d.day);
        let mut days = vec![day(today)];
        if today.day > 1 {
            days.push((today.year, today.month, today.day - 1));
        }
        let printed = format!("{ts:?}");
        assert!(printed.contains("12:00"), "{printed}");
        assert!(
            days.iter()
                .any(|(y, m, d)| printed.contains(&format!("{y}-{m:02}-{d:02}"))),
            "{printed}: {days:?}"
        );
    }

    // A CHAR(n) DEFAULT is kept unpadded, so a short query can't make the plan hold large strings.
    #[test]
    fn a_char_default_is_not_padded_in_the_plan() {
        use partiql_logical::{JsonValueOn, Lit};
        let one = "JSON_VALUE(x, 'lax $' RETURNING CHAR(20000000) DEFAULT 'a' ON EMPTY DEFAULT 'abc' ON ERROR)";
        let text = format!("SELECT {} FROM <<1>> AS x", vec![one; 200].join(", "));
        let plan = lower(&text).unwrap_or_else(|e| panic!("{e:?}"));
        let debug = format!("{plan:?}");
        assert!(debug.len() < 1_000_000, "{}", debug.len());
        let JsonExpr::Value(v) = json_op(one) else {
            panic!()
        };
        assert_eq!(v.on_empty, JsonValueOn::Default(Lit::String("a".into())));
        assert_eq!(v.on_error, JsonValueOn::Default(Lit::String("abc".into())));
        // It is still cut to n code points.
        let JsonExpr::Value(v) =
            json_op("JSON_VALUE(x, 'lax $' RETURNING CHAR(2) DEFAULT 'abc' ON EMPTY)")
        else {
            panic!()
        };
        assert_eq!(v.on_empty, JsonValueOn::Default(Lit::String("ab".into())));
        JsonExpr::Value(v).validate().unwrap();
    }

    // A deserialized plan is checked again; a node lowering built passes.
    #[test]
    fn validate_checks_each_node() {
        use partiql_logical::{JsonPathPlan, JsonValueOn, Lit, SqlJsonType};
        for text in [
            "JSON_VALUE('{}', 'lax $.a + $b' PASSING 1 AS b RETURNING INT DEFAULT 2 ON EMPTY)",
            "JSON_QUERY('{}', 'lax $' RETURNING VARCHAR(3) WITH WRAPPER)",
            "JSON_EXISTS('{}', 'lax $v' PASSING 1 AS v TRUE ON ERROR)",
            "JSON('{}')",
        ] {
            json_op(text)
                .validate()
                .unwrap_or_else(|e| panic!("{text}: {e}"));
        }
        let JsonExpr::Value(v) =
            json_op("JSON_VALUE('{}', 'lax $.a + $b' PASSING 1 AS b, 2 AS c RETURNING INT)")
        else {
            panic!()
        };
        let mut bad = v.clone();
        bad.api.path.slots = vec![1];
        assert!(JsonExpr::Value(bad).validate().is_err());
        // A path whose variable has no PASSING argument.
        let mut bad = v.clone();
        bad.api.path = JsonPathPlan::compile("lax $d", &["d"]).unwrap();
        assert!(JsonExpr::Value(bad).validate().is_err());
        let mut bad = v.clone();
        bad.api.passing[0].name = "c".into();
        assert!(JsonExpr::Value(bad).validate().is_err());
        let mut bad = v.clone();
        bad.on_empty = JsonValueOn::Default(Lit::String("x".into()));
        assert!(JsonExpr::Value(bad).validate().is_err());
        let mut bad = v.clone();
        bad.on_error = JsonValueOn::Default(Lit::Null);
        assert!(JsonExpr::Value(bad).validate().is_err());
        let mut bad = v.clone();
        bad.returning = SqlJsonType::Char(20_000_001);
        assert!(JsonExpr::Value(bad).validate().is_err());
        // A DECIMAL DEFAULT whose scale is not the type's.
        let JsonExpr::Value(d) =
            json_op("JSON_VALUE('{}', 'lax $' RETURNING DECIMAL(5, 2) DEFAULT 1.5 ON EMPTY)")
        else {
            panic!()
        };
        let mut bad = d.clone();
        bad.on_empty = JsonValueOn::Default(Lit::Decimal(rust_decimal::Decimal::new(15, 1)));
        assert!(JsonExpr::Value(bad).validate().is_err());

        let JsonExpr::Query(q) = json_op("JSON_QUERY(JSON('{}'), 'lax $.a + $b' PASSING 1 AS b)")
        else {
            panic!()
        };
        let mut bad = q.clone();
        bad.returning = Some(SqlJsonType::Integer);
        assert!(JsonExpr::Query(bad).validate().is_err());
        let mut bad = q.clone();
        bad.quotes = partiql_logical::JsonQuotes::Omit;
        assert!(JsonExpr::Query(bad).validate().is_err());
        let mut bad = q.clone();
        bad.api.path.slots = vec![];
        assert!(JsonExpr::Query(bad).validate().is_err());
        let JsonExpr::Query(w) = json_op("JSON_QUERY('{}', 'lax $' WITH WRAPPER)") else {
            panic!()
        };
        let mut bad = w.clone();
        bad.quotes = partiql_logical::JsonQuotes::Omit;
        assert!(JsonExpr::Query(bad).validate().is_err());

        let JsonExpr::Exists(e) = json_op("JSON_EXISTS('{}', 'lax $v' PASSING 1 AS v)") else {
            panic!()
        };
        let mut bad = e.clone();
        bad.api.passing.clear();
        assert!(JsonExpr::Exists(bad).validate().is_err());
    }

    // The parser refuses a quotes clause after a WITH wrapper; lowering refuses a hand-built tree that has one.
    #[test]
    fn a_hand_built_quotes_clause_after_a_with_wrapper_is_refused() {
        use partiql_ast::ast;
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        let mut parsed = partiql_parser::Parser::default()
            .parse("JSON_QUERY('{}', 'lax $' WITH WRAPPER)")
            .unwrap();
        let ast::Statement::Query(top) = &mut parsed.statements[0].node else {
            panic!()
        };
        let ast::QuerySet::Expr(e) = &mut top.query.node.set.node else {
            panic!()
        };
        let ast::Expr::Json(j) = e.as_mut() else {
            panic!()
        };
        let ast::JsonExpr::Query(q) = &mut j.node else {
            panic!()
        };
        q.quotes = Some(ast::JsonQuotes::Keep);
        let errs = LogicalPlanner::new(&catalog as &dyn SharedCatalog)
            .lower(&parsed)
            .expect_err("refused")
            .errors;
        assert_matches!(
            errs.as_slice(),
            [AstTransformError::Json {
                code: JsonErrorCode::InternalError,
                ..
            }]
        );
    }

    // A query operator reports one error, the first in PLK's order.
    #[test]
    fn one_error_per_operator_in_plks_order() {
        use JsonErrorCode::{FeatureNotSupported, InvalidJsonPath, TypeUnexpected};
        for (text, code) in [
            // RETURNING before the path
            (
                "JSON_VALUE(1, 'lax $.' RETURNING JSON ERROR ON ERROR)",
                FeatureNotSupported,
            ),
            ("JSON_QUERY(1, 'lax $.' RETURNING INT)", TypeUnexpected),
            // the path before the behaviors and the input
            ("JSON_VALUE(1, 'lax $.' ERROR ON ERROR)", InvalidJsonPath),
            // the behaviors before the input
            (
                "JSON_EXISTS(1, 'lax $' ERROR ON ERROR)",
                FeatureNotSupported,
            ),
            ("JSON_VALUE(1, 'lax $')", TypeUnexpected),
        ] {
            assert_eq!(json_code(text), code, "{text}");
        }
        // Two operators report one error each.
        let errs = errors(
            "SELECT JSON_VALUE(1, 'lax $') AS a, JSON_EXISTS('1', 'lax $.') AS b FROM <<1>> AS t",
        );
        assert_eq!(errs.len(), 2, "{errs:?}");
    }
}
