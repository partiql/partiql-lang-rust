//! Lowering of JSON operators (EXPERIMENTAL).
//!
//! PLR has no typer in the pipeline, so lowering decides when an expression's type is known ([`known_type`]). A
//! JSON operator's input of a known type that it doesn't take is a compile error, as in PLK.

use partiql_ast::ast;
use partiql_ast_passes::error::AstTransformError;
use partiql_logical as logical;
use partiql_logical::{BinaryOp, CallName, Lit, Type, UnaryOp, ValueExpr};
use partiql_value::DateTime;

use super::scope::Cx;
use super::{Lowerer, Result};

/// The name of `JSON(...)` in [`AstTransformError::JsonTypeUnexpected`].
const JSON_PARSE_OPERATOR: &str = "JSON(...)";

/// The types `JSON(...)` takes, with PLK's names (`PType.CHAR`, `VARCHAR`, `CLOB` and `STRING`).
const JSON_PARSE_EXPECTED: [&str; 4] = ["CHAR", "VARCHAR", "CLOB", "STRING"];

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
    fn name(self) -> &'static str {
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

/// The type of `expr`, where lowering knows it.
///
/// It is known for a literal that isn't a string, NULL or MISSING (an embedded Ion literal is checked at runtime),
/// a constructor, a `CAST` to a type other than `ANY`, a predicate or logical operator, arithmetic on known numbers,
/// and a JSON operator. PLK's typer knows more, such as the result of `UPPER(x)`. Until PLR has a typer in the
/// pipeline, such an input is checked at runtime.
///
/// TODO: replace this with the static type from a typing pass, once the pipeline has one. Until then, only the
/// input check of `JSON(...)` uses it.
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
        ValueExpr::Call(call) if call.name == CallName::Exists => Known::Other("BOOL"),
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
            BinaryOp::Add
            | BinaryOp::Sub
            | BinaryOp::Mul
            | BinaryOp::Div
            | BinaryOp::Mod
            | BinaryOp::Exp => match (known_type(lhs)?, known_type(rhs)?) {
                (Known::Number(l), Known::Number(r)) => Known::Number(l.max(r)),
                _ => return None,
            },
            _ => return None,
        },
        ValueExpr::UnExpr(UnaryOp::Neg | UnaryOp::Pos, operand) => match known_type(operand)? {
            number @ Known::Number(_) => number,
            _ => return None,
        },
        ValueExpr::Json(_) => Known::Json,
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
        _ => return None,
    })
}

impl Lowerer<'_> {
    /// Lowers `JSON(text [FORMAT JSON] [WITH | WITHOUT UNIQUE [KEYS]])`. An input of a known type that isn't a
    /// string is TYPE_UNEXPECTED. It is reported, and lowering goes on with MISSING in its place.
    pub(super) fn lower_json(&mut self, json: &ast::JsonExpr, cx: Cx<'_>) -> Result<ValueExpr> {
        match json {
            ast::JsonExpr::Parse(parse) => {
                let input = self.lower_expr(&parse.input, cx.coerce(true))?;
                if let Some(actual) = known_type(&input).filter(|t| *t != Known::String) {
                    self.errors.push(AstTransformError::JsonTypeUnexpected {
                        operator: JSON_PARSE_OPERATOR,
                        actual: actual.name().to_string(),
                        expected: JSON_PARSE_EXPECTED.to_vec(),
                    });
                    return Ok(ValueExpr::Lit(Box::new(Lit::Missing)));
                }
                Ok(ValueExpr::Json(logical::JsonExpr::Parse(
                    logical::JsonParseExpr::new(Box::new(input), parse.unique_keys),
                )))
            }
            _ => Err(super::nyi("JSON operator")),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::LogicalPlanner;
    use assert_matches::assert_matches;
    use partiql_ast_passes::error::AstTransformError;
    use partiql_catalog::catalog::{PartiqlCatalog, SharedCatalog};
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

    // A path step after `JSON(...)` lowers. Its refusal at plan time is a later change.
    #[test]
    fn a_path_step_after_json_lowers() {
        let plan = lower("JSON('{}').a").unwrap_or_else(|e| panic!("{e:?}"));
        let path = plan.operators().iter().find_map(|op| match op {
            BindingsOp::ExprQuery(q) => Some(&q.expr),
            _ => None,
        });
        assert_matches!(path, Some(ValueExpr::Path(root, _)) if matches!(**root, ValueExpr::Json(_)));
    }

    // `CAST(x AS JSON)` is still not implemented.
    #[test]
    fn cast_to_json_is_not_implemented() {
        let errs = errors("CAST('{}' AS JSON)");
        assert_matches!(
            errs.as_slice(),
            [AstTransformError::NotYetImplemented(m)] if m.contains("CAST to JSON"),
            "{errs:?}"
        );
    }

    // PLK 1.9.0 compiles these, so PLR does too. The partiql-tests cases in fail/static-analysis/primitives/json.ion
    // that expect them to fail wait for PLK.
    #[test]
    fn json_mixed_with_other_types_lowers_as_in_plk() {
        for text in [
            "CAST(JSON('1') AS STRING)",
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
}
