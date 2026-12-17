use crate::error::EvaluationError;

use crate::eval::expr::EvalExpr;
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
                let key = attr.evaluate(bindings, ctx);
                match key.as_ref() {
                    Value::String(key) => {
                        let val = val.evaluate(bindings, ctx);
                        match val.as_ref() {
                            Missing => None,
                            _ => Some((key.to_string(), val.into_owned())),
                        }
                    }
                    _ => None,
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
    /// The datetime test of `is_type`, if it is one, found once when the plan is built.
    datetime: Option<DatetimeTest>,
}

impl EvalIsTypeExpr {
    pub(crate) fn new(expr: Box<dyn EvalExpr>, is_type: Type, invert: bool) -> Self {
        let datetime = DatetimeTest::of(&is_type);
        EvalIsTypeExpr {
            expr,
            is_type,
            invert,
            datetime,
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
        if let Some(datetime) = self.datetime {
            // NULL for NULL, MISSING for MISSING; `IS NOT` is `NOT (.. IS ..)`, so it is NULL for
            // either, as in the reference results.
            return Cow::Owned(match expr.category() {
                DatumCategoryRef::Null => Value::Null,
                DatumCategoryRef::Missing if self.invert => Value::Null,
                DatumCategoryRef::Missing => Value::Missing,
                // A tuple or collection is no datetime; a scalar Ion value is tested as the
                // value it decodes to.
                DatumCategoryRef::Scalar(_) => match expr.as_ref().lower() {
                    Ok(value) => (datetime.matches(value.as_ref()) != self.invert).into(),
                    Err(e) => {
                        // As a CAST of an Ion value that cannot be read reports it.
                        ctx.add_error(EvaluationError::IllegalState(format!(
                            "IS {}: the Ion literal cannot be read: {e:?}",
                            datetime.name()
                        )));
                        Value::Missing
                    }
                },
                _ => self.invert.into(),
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

/// The datetime type an `IS` tests: `DATE`, or `TIME` or `TIMESTAMP` with or without a time zone.
#[derive(Debug, Clone, Copy)]
enum DatetimeTest {
    Date,
    Time,
    Timestamp,
}

impl DatetimeTest {
    fn of(ty: &Type) -> Option<Self> {
        match ty {
            Type::DateType => Some(DatetimeTest::Date),
            Type::TimeType => Some(DatetimeTest::Time),
            Type::TimestampType => Some(DatetimeTest::Timestamp),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            DatetimeTest::Date => "DATE",
            DatetimeTest::Time => "TIME",
            DatetimeTest::Timestamp => "TIMESTAMP",
        }
    }

    fn matches(self, value: &Value) -> bool {
        let Value::DateTime(dt) = value else {
            return false;
        };
        matches!(
            (self, dt.as_ref()),
            (DatetimeTest::Date, DateTime::Date(_))
                | (
                    DatetimeTest::Time,
                    DateTime::Time(_) | DateTime::TimeWithTz(..)
                )
                | (
                    DatetimeTest::Timestamp,
                    DateTime::Timestamp(_) | DateTime::TimestampWithTz(_)
                )
        )
    }
}
