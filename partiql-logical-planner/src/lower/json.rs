//! Lowering of JSON operators, and the checks on types that lowering knows (EXPERIMENTAL).
//!
//! PLR has no typer in the pipeline, so lowering decides when an expression's type is known ([`known_type`]). A
//! JSON operator's input of a known type that it doesn't take is a compile error, as in PLK. So is an operator that
//! mixes a value of type JSON with a value of another known type, as the partiql-tests JSON cases require.

use partiql_ast::ast;
use partiql_ast_passes::error::AstTransformError;
use partiql_logical as logical;
use partiql_logical::{BinaryOp, BindingsOp, CallName, Lit, OpId, Type, UnaryOp, ValueExpr};
use partiql_value::DateTime;

use super::scope::Cx;
use super::{Lowerer, Result};

/// The types `JSON(...)` takes, with PLK's names (`PType.CHAR`, `VARCHAR`, `CLOB` and `STRING`).
const JSON_PARSE_EXPECTED: [&str; 4] = ["CHAR", "VARCHAR", "CLOB", "STRING"];

/// A type that lowering knows an expression has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Known {
    /// A character string: CHAR, VARCHAR, CLOB or STRING.
    String,
    /// The JSON type.
    Json,
    /// A number, with its type's name.
    Number(&'static str),
    /// Any other type, by name.
    Other(&'static str),
}

impl Known {
    fn name(self) -> &'static str {
        match self {
            Known::String => "STRING",
            Known::Json => "JSON",
            Known::Number(name) | Known::Other(name) => name,
        }
    }
}

/// The type of `expr`, where lowering knows it.
///
/// It is known for a literal that isn't a string, NULL or MISSING (an embedded Ion literal is checked at runtime),
/// a constructor, a `CAST` to a type other than `ANY`, a predicate or logical operator, arithmetic on known numbers,
/// and a JSON operator. PLK's typer knows more, such as the result of `UPPER(x)`. Until PLR has a typer in the
/// pipeline, such an input is checked at runtime.
pub(super) fn known_type(expr: &ValueExpr) -> Option<Known> {
    Some(match expr {
        ValueExpr::Lit(lit) => match lit.as_ref() {
            Lit::Null | Lit::Missing | Lit::Variant(..) => return None,
            Lit::String(_) => Known::String,
            Lit::Int8(_) | Lit::Int16(_) => Known::Number("SMALLINT"),
            Lit::Int32(_) => Known::Number("INT"),
            Lit::Int64(i) if i32::try_from(*i).is_ok() => Known::Number("INT"),
            Lit::Int64(_) => Known::Number("BIGINT"),
            Lit::Decimal(_) => Known::Number("DECIMAL"),
            Lit::Double(_) => Known::Number("DOUBLE PRECISION"),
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
                (Known::Number(l), Known::Number(r)) => Known::Number(wider(l, r)),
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
        Type::Integer2Type => Known::Number("SMALLINT"),
        Type::Integer4Type => Known::Number("INT"),
        Type::Integer8Type => Known::Number("BIGINT"),
        Type::DecimalType => Known::Number("DECIMAL"),
        Type::NumericType => Known::Number("NUMERIC"),
        Type::RealType => Known::Number("REAL"),
        Type::DoublePrecisionType => Known::Number("DOUBLE PRECISION"),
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

/// The wider of two number types, by SMALLINT < INT < BIGINT < DECIMAL and NUMERIC < REAL < DOUBLE PRECISION.
fn wider(l: &'static str, r: &'static str) -> &'static str {
    const ORDER: [&str; 7] = [
        "SMALLINT",
        "INT",
        "BIGINT",
        "DECIMAL",
        "NUMERIC",
        "REAL",
        "DOUBLE PRECISION",
    ];
    let rank = |name| ORDER.iter().position(|n| *n == name).unwrap_or(0);
    if rank(r) > rank(l) {
        r
    } else {
        l
    }
}

/// The message when `site` mixes JSON with `other`, a known type that isn't JSON. SQL:2023 §9.5 needs every input
/// to be JSON when one is.
fn mixed(site: &str, other: Known) -> AstTransformError {
    AstTransformError::JsonTypeMismatch(format!(
        "{site} mixes a value of type JSON with a value of type {}: if one is JSON, every one must be JSON",
        other.name()
    ))
}

/// The first known type that isn't JSON among `exprs`, if one of them is known to be JSON.
fn mixes_json<'e>(exprs: impl IntoIterator<Item = &'e ValueExpr>) -> Option<Known> {
    let types: Vec<Known> = exprs.into_iter().filter_map(known_type).collect();
    if types.contains(&Known::Json) {
        types.into_iter().find(|t| *t != Known::Json)
    } else {
        None
    }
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

    /// Reports a `CAST` of a value of type JSON. JSON has no CAST to another type: SQL:2023 §6.13 allows a CAST
    /// from JSON only to JSON, and PLR has no JSON target type yet. `CAST(x AS ANY)` is not checked.
    pub(super) fn check_json_cast(&mut self, cast: &ValueExpr) {
        if let ValueExpr::CastExpr(c) = cast {
            if known_type(&c.expr) == Some(Known::Json) && c.as_type != Type::AnyType {
                self.errors.push(AstTransformError::JsonTypeMismatch(
                    "a value of type JSON has no CAST to another type".to_string(),
                ));
            }
        }
    }

    /// Reports a `COALESCE`, `NULLIF` or `CASE` whose inputs or results mix JSON with another known type.
    pub(super) fn check_json_mix(&mut self, expr: &ValueExpr) {
        let found = match expr {
            ValueExpr::CoalesceExpr(c) => mixes_json(&c.elements).map(|t| ("COALESCE", t)),
            ValueExpr::NullIfExpr(n) => {
                mixes_json([n.lhs.as_ref(), n.rhs.as_ref()]).map(|t| ("NULLIF", t))
            }
            ValueExpr::SimpleCase(c) => {
                let results = c.cases.iter().map(|(_, then)| then.as_ref());
                mixes_json(results.chain(c.default.as_deref())).map(|t| ("CASE", t))
            }
            ValueExpr::SearchedCase(c) => {
                let results = c.cases.iter().map(|(_, then)| then.as_ref());
                mixes_json(results.chain(c.default.as_deref())).map(|t| ("CASE", t))
            }
            _ => None,
        };
        if let Some((site, other)) = found {
            self.errors.push(mixed(site, other));
        }
    }

    /// Reports `SUM` or `AVG` of a value of type JSON. A numeric aggregate doesn't take JSON.
    pub(super) fn check_json_aggregate(&mut self, func: &logical::AggFunc, arg: &ValueExpr) {
        let name = match func {
            logical::AggFunc::AggSum => "SUM",
            logical::AggFunc::AggAvg => "AVG",
            _ => return,
        };
        if known_type(arg) == Some(Known::Json) {
            self.errors
                .push(AstTransformError::JsonTypeMismatch(format!(
                    "{name} does not take a value of type JSON"
                )));
        }
    }

    /// Reports a set operation whose sides give a column of type JSON and a column of another known type under the
    /// same name, or, for `SELECT VALUE`, values of those types. `lhs` and `rhs` are the sides' last operators.
    pub(super) fn check_json_set_op(&mut self, lhs: OpId, rhs: OpId) {
        let (Some(lhs), Some(rhs)) = (self.projection(lhs), self.projection(rhs)) else {
            return;
        };
        let other = match (lhs, rhs) {
            (BindingsOp::Project(l), BindingsOp::Project(r)) => {
                l.exprs.iter().find_map(|(name, l_expr)| {
                    let (_, r_expr) = r.exprs.iter().find(|(r_name, _)| r_name == name)?;
                    mixes_json([l_expr, r_expr])
                })
            }
            (BindingsOp::ProjectValue(l), BindingsOp::ProjectValue(r)) => {
                mixes_json([&l.expr, &r.expr])
            }
            _ => None,
        };
        if let Some(other) = other {
            self.errors.push(mixed("a set operation", other));
        }
    }

    /// The `SELECT` projection that ends at `id`, through any `DISTINCT`, `ORDER BY` or `LIMIT` after it.
    fn projection(&self, mut id: OpId) -> Option<&BindingsOp> {
        loop {
            match self.plan.operator(id)? {
                op @ (BindingsOp::Project(_) | BindingsOp::ProjectValue(_)) => return Some(op),
                BindingsOp::Distinct | BindingsOp::LimitOffset(_) | BindingsOp::OrderBy(_) => {
                    id = self
                        .plan
                        .flows()
                        .iter()
                        .find(|(_, dst, _)| *dst == id)
                        .map(|(src, _, _)| *src)?;
                }
                _ => return None,
            }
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
                [AstTransformError::JsonTypeUnexpected { actual: a, expected }]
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

    // The partiql-tests cases in fail/static-analysis/primitives/json.ion.
    #[test]
    fn mixing_json_with_another_known_type_is_a_compile_error() {
        for text in [
            "CAST(JSON('1') AS STRING)",
            "CAST(JSON('1') AS INT)",
            "COALESCE(JSON('null'), 'none')",
            "COALESCE(NULL, 1, JSON('null'))",
            "CASE WHEN true THEN JSON('1') ELSE 'a' END",
            "CASE x WHEN 1 THEN 2 WHEN 3 THEN JSON('1') END",
            "NULLIF(JSON('1'), 'a')",
            "SELECT JSON('1') AS a FROM <<1>> AS x UNION ALL SELECT 'a' AS a FROM <<1>> AS y",
            "SELECT DISTINCT JSON('1') AS a FROM <<1>> AS x OUTER UNION SELECT 1 AS a FROM <<1>> AS y",
            "SELECT VALUE JSON('1') FROM <<1>> AS x OUTER INTERSECT SELECT VALUE 'a' FROM <<1>> AS y",
            "SELECT SUM(JSON('1')) AS s FROM <<1>> AS x",
            "SELECT AVG(JSON('1')) AS s FROM <<1>> AS x",
        ] {
            let errs = errors(text);
            assert_matches!(
                errs.as_slice(),
                [AstTransformError::JsonTypeMismatch(_)],
                "{text}: {errs:?}"
            );
        }
    }

    #[test]
    fn json_with_json_null_or_an_unknown_type_lowers() {
        for text in [
            "CAST(JSON('1') AS ANY)",
            "COALESCE(JSON('null'), NULL, MISSING)",
            "COALESCE(JSON('null'), x)",
            "COALESCE(JSON('null'), JSON('1'))",
            "CASE WHEN true THEN JSON('1') ELSE JSON('2') END",
            "CASE WHEN JSON('1') = x THEN 1 ELSE 2 END",
            "NULLIF(JSON('1'), x)",
            "SELECT JSON('1') AS a FROM <<1>> AS x UNION ALL SELECT 'a' AS b FROM <<1>> AS y",
            "SELECT JSON('1') AS a FROM <<1>> AS x UNION ALL SELECT y.v AS a FROM <<1>> AS y",
            "SELECT COUNT(JSON('1')) AS c, MAX(JSON('1')) AS m FROM <<1>> AS x",
        ] {
            lower(text).unwrap_or_else(|e| panic!("{text}: {e:?}"));
        }
    }
}
