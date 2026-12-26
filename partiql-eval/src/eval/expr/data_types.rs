use crate::error::EvaluationError;

use crate::eval::expr::{value_type_name, EvalExpr};
use crate::eval::EvalContext;

use partiql_value::Value::Missing;
use partiql_value::{Bag, DateTime, List, Tuple, Value};
use std::borrow::Cow;
use std::fmt::Debug;

use partiql_logical::Type;
use partiql_value::datum::{DatumCategory, DatumCategoryRef, DatumLower, RefTupleView};
use std::ops::Not;

/// Represents an evaluation operator for Tuple expressions such as `{t1.a: t1.b * 2}` in
/// `SELECT VALUE {t1.a: t1.b * 2} FROM table1 AS t1`.
#[derive(Debug)]
pub(crate) struct EvalTupleExpr {
    pub(crate) attrs: Vec<Box<dyn EvalExpr>>,
    pub(crate) vals: Vec<Box<dyn EvalExpr>>,
}

/// The attribute name that `key` gives. A value that is no string names no attribute, and in strict mode it is an
/// error (specification section 14).
pub(crate) fn attribute_name(
    key: Cow<'_, Value>,
    strict: bool,
    ctx: &dyn EvalContext,
) -> Option<String> {
    let key = match key.as_ref() {
        Value::Variant(ion) => match ion.lower() {
            Ok(held) => Cow::Owned(held.into_owned()),
            // One that cannot be read is no string
            Err(_) => key,
        },
        _ => key,
    };
    if let Value::String(name) = key.as_ref() {
        return Some(name.to_string());
    }
    if strict && !ctx.has_errors() {
        ctx.add_error(EvaluationError::IllegalState(format!(
            "an attribute name must be a string, not `{}`",
            value_type_name(&key)
        )));
    }
    None
}

impl EvalExpr for EvalTupleExpr {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        let tuple = self
            .attrs
            .iter()
            .zip(self.vals.iter())
            .filter_map(|(attr, val)| {
                let name = attribute_name(attr.evaluate(bindings, ctx), false, ctx)?;
                let val = val.evaluate(bindings, ctx);
                match val.as_ref() {
                    Missing => None,
                    _ => Some((name, val.into_owned())),
                }
            })
            .collect::<Tuple>();

        Cow::Owned(Value::from(tuple))
    }
}

/// Represents an evaluation operator for List (ordered array) expressions such as
/// `[t1.a, t1.b * 2]` in `SELECT VALUE [t1.a, t1.b * 2] FROM table1 AS t1`.
#[derive(Debug)]
pub(crate) struct EvalListExpr {
    pub(crate) elements: Vec<Box<dyn EvalExpr>>,
}

impl EvalExpr for EvalListExpr {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        let values = self
            .elements
            .iter()
            .map(|val| val.evaluate(bindings, ctx).into_owned());

        Cow::Owned(Value::from(values.collect::<List>()))
    }
}

/// Represents an evaluation operator for Bag (unordered array) expressions such as
/// `<<t1.a, t1.b * 2>>` in `SELECT VALUE <<t1.a, t1.b * 2>> FROM table1 AS t1`.
#[derive(Debug)]
pub(crate) struct EvalBagExpr {
    pub(crate) elements: Vec<Box<dyn EvalExpr>>,
}

impl EvalExpr for EvalBagExpr {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        let values = self
            .elements
            .iter()
            .map(|val| val.evaluate(bindings, ctx).into_owned());

        Cow::Owned(Value::from(values.collect::<Bag>()))
    }
}

/// Represents a `PartiQL` evaluation `IS` operator, e.g. `a IS INT`.
#[derive(Debug)]
pub(crate) struct EvalIsTypeExpr {
    expr: Box<dyn EvalExpr>,
    is_type: Type,
    invert: bool,
    /// The test of `is_type`, if it is one, found once when the plan is built.
    test: Option<TypeTest>,
}

impl EvalIsTypeExpr {
    pub(crate) fn new(expr: Box<dyn EvalExpr>, is_type: Type, invert: bool) -> Self {
        let test = TypeTest::of(&is_type);
        EvalIsTypeExpr {
            expr,
            is_type,
            invert,
            test,
        }
    }
}

impl EvalExpr for EvalIsTypeExpr {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        let expr = self.expr.evaluate(bindings, ctx);
        if let Some(test) = self.test {
            // NULL for NULL, MISSING for MISSING; `IS NOT` is `NOT (.. IS ..)`, so it is NULL for
            // either, as in the reference results.
            return Cow::Owned(match expr.category() {
                DatumCategoryRef::Null => Value::Null,
                DatumCategoryRef::Missing if self.invert => Value::Null,
                DatumCategoryRef::Missing => Value::Missing,
                // An Ion value is tested as the value it decodes to.
                _ => match expr.as_ref().lower() {
                    Ok(value) => (test.matches(value.as_ref()) != self.invert).into(),
                    Err(e) => {
                        // As a CAST of an Ion value that cannot be read reports it.
                        ctx.add_error(EvaluationError::IllegalState(format!(
                            "IS {}: the Ion literal cannot be read: {e:?}",
                            test.name()
                        )));
                        Value::Missing
                    }
                },
            });
        }
        let result = match (&self.is_type, expr.category()) {
            (Type::NullType, DatumCategoryRef::Null | DatumCategoryRef::Missing) => true,
            (Type::MissingType, DatumCategoryRef::Missing) => true,
            (Type::NullType, _) => false,
            (Type::MissingType, _) => false,
            _ => {
                ctx.add_error(EvaluationError::NotYetImplemented(
                    "`IS` for other types".to_string(),
                ));
                false
            }
        };
        let result = if self.invert { result.not() } else { result };

        Cow::Owned(result.into())
    }
}

/// The type an `IS` tests: `DATE`, `TIME` or `TIMESTAMP` with or without a time zone, `STRING`, `STRUCT` or `LIST`.
#[derive(Debug, Clone, Copy)]
enum TypeTest {
    Date,
    Time,
    Timestamp,
    String,
    Struct,
    List,
}

impl TypeTest {
    fn of(ty: &Type) -> Option<Self> {
        match ty {
            Type::DateType => Some(TypeTest::Date),
            Type::TimeType => Some(TypeTest::Time),
            Type::TimestampType => Some(TypeTest::Timestamp),
            Type::StringType => Some(TypeTest::String),
            Type::StructType => Some(TypeTest::Struct),
            Type::ListType => Some(TypeTest::List),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            TypeTest::Date => "DATE",
            TypeTest::Time => "TIME",
            TypeTest::Timestamp => "TIMESTAMP",
            TypeTest::String => "STRING",
            TypeTest::Struct => "STRUCT",
            TypeTest::List => "LIST",
        }
    }

    fn matches(self, value: &Value) -> bool {
        match self {
            TypeTest::String => matches!(value, Value::String(_)),
            TypeTest::Struct => matches!(value, Value::Tuple(_)),
            TypeTest::List => matches!(value, Value::List(_)),
            TypeTest::Date | TypeTest::Time | TypeTest::Timestamp => {
                let Value::DateTime(dt) = value else {
                    return false;
                };
                matches!(
                    (self, dt.as_ref()),
                    (TypeTest::Date, DateTime::Date(_))
                        | (TypeTest::Time, DateTime::Time(_) | DateTime::TimeWithTz(..))
                        | (
                            TypeTest::Timestamp,
                            DateTime::Timestamp(_) | DateTime::TimestampWithTz(_)
                        )
                )
            }
        }
    }
}
