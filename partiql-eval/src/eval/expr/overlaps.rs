//! The `OVERLAPS` predicate (SQL:2023 8.14), `p1 OVERLAPS p2`, where a period is a list (an
//! array `[a, b]` or a row value `(a, b)`) or a bag of two values: a start datetime, and an
//! end datetime or an interval.
//!
//! - A side that is MISSING makes the result MISSING; else a side that is NULL makes it NULL.
//! - A period's start is a datetime, its second value a datetime or an interval (a bag's
//!   values have no order, so a bag's interval is its second value wherever it is); either may be
//!   NULL or MISSING, which are both unknown and make no result MISSING. Anything else, and a
//!   period of other than two values, is a data error: MISSING, or an error in strict mode.
//! - With an interval, the end is the start plus the interval ([`Interval::add_to`]).
//! - A period's start is the earlier of its two values (an unknown start makes the end the
//!   start and the end unknown), and the result is
//!   `(S1 > S2 AND NOT (S1 >= T2 AND T1 >= T2)) OR (S2 > S1 AND NOT (S2 >= T1 AND T2 >= T1))
//!   OR (S1 = S2 AND (T1 <> T2 OR T1 = T2))` in three-valued logic.
//!   With equal starts the first two disjuncts are false, so the periods overlap when both ends
//!   are known, and the result is unknown when either is.
//! - Two known values compare only when they are of one datetime type: `DATE`, `TIME`,
//!   `TIME WITH TIME ZONE`, `TIMESTAMP` or `TIMESTAMP WITH TIME ZONE`, zoned ones by their UTC
//!   instant; any other pair is a data error.

use crate::error::EvaluationError;
use crate::eval::expr::EvalExpr;
use crate::eval::EvalContext;
use partiql_value::datum::{DatumLower, RefTupleView};
use partiql_value::{DateTime, Interval, Value};
use std::borrow::Cow;
use std::cmp::Ordering;

#[derive(Debug)]
pub(crate) struct EvalOverlapsExpr {
    pub(crate) lhs: Box<dyn EvalExpr>,
    pub(crate) rhs: Box<dyn EvalExpr>,
    pub(crate) strict: bool,
}

impl EvalExpr for EvalOverlapsExpr {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        let lhs = self.lhs.evaluate(bindings, ctx);
        let rhs = self.rhs.evaluate(bindings, ctx);
        match overlaps(&lhs, &rhs) {
            Ok(v) => Cow::Owned(v),
            Err(why) => {
                if self.strict {
                    ctx.add_error(EvaluationError::IllegalState(format!("OVERLAPS: {why}")));
                }
                Cow::Owned(Value::Missing)
            }
        }
    }
}

/// A period's value: unknown (NULL or MISSING), a datetime, or (as its second value) an
/// interval.
enum Point {
    Unknown,
    At(DateTime),
    Interval(Interval),
}

fn overlaps(lhs: &Value, rhs: &Value) -> Result<Value, String> {
    use partiql_value::datum::Datum;
    if lhs.is_missing() || rhs.is_missing() {
        return Ok(Value::Missing);
    }
    if lhs.is_null() || rhs.is_null() {
        return Ok(Value::Null);
    }
    let (d1, f1) = period(lhs)?;
    let (d2, f2) = period(rhs)?;
    let (s1, t1) = start_end(d1, f1)?;
    let (s2, t2) = start_end(d2, f2)?;

    // Every comparison of the formula is made, so a pair that does not compare is an error
    // whatever the others' results.
    let s1_s2 = compare(&s1, &s2)?;
    let s1_t2 = compare(&s1, &t2)?;
    let t1_t2 = compare(&t1, &t2)?;
    let s2_t1 = compare(&s2, &t1)?;
    let t2_t1 = compare(&t2, &t1)?;
    let gt = |o: Option<Ordering>| o.map(|o| o == Ordering::Greater);
    let ge = |o: Option<Ordering>| o.map(|o| o != Ordering::Less);
    let reverse = |o: Option<Ordering>| o.map(Ordering::reverse);
    let first = and(gt(s1_s2), not(and(ge(s1_t2), ge(t1_t2))));
    let second = and(gt(reverse(s1_s2)), not(and(ge(s2_t1), ge(t2_t1))));
    // `S1 = S2 AND (T1 <> T2 OR T1 = T2)`: true when the ends are known, else unknown.
    let eq = |o: Option<Ordering>| o.map(|o| o == Ordering::Equal);
    let equal = and(eq(s1_s2), or(not(eq(t1_t2)), eq(t1_t2)));
    Ok(match or(or(first, second), equal) {
        Some(b) => Value::Boolean(b),
        None => Value::Null,
    })
}

/// A side's start and second value, checked.
fn period(side: &Value) -> Result<(Point, Point), String> {
    let side = side.lower().map_err(|e| e.to_string())?;
    let (values, is_bag): (Vec<&Value>, bool) = match side.as_ref() {
        Value::List(l) => (l.iter().collect(), false),
        Value::Bag(b) => (b.iter().collect(), true),
        other => {
            return Err(format!(
                "a period is a list or bag of two values, not {}",
                describe(other)
            ))
        }
    };
    let [start, second] = values.as_slice() else {
        return Err(format!("a period has two values, not {}", values.len()));
    };
    let (start, second) = (point(start)?, point(second)?);
    // A bag's values have no order: its interval, if it has one, is the second value.
    let (start, second) = match (start, second) {
        (s @ Point::Interval(_), e) if is_bag && !matches!(e, Point::Interval(_)) => (e, s),
        pair => pair,
    };
    match start {
        Point::Interval(_) => Err("a period starts with a datetime, not an interval".into()),
        start => Ok((start, second)),
    }
}

fn point(v: &Value) -> Result<Point, String> {
    let v = v.lower().map_err(|e| e.to_string())?;
    Ok(match v.as_ref() {
        Value::Null | Value::Missing => Point::Unknown,
        Value::DateTime(dt) => Point::At(dt.as_ref().clone()),
        Value::Interval(i) => Point::Interval(*i.as_ref()),
        other => {
            return Err(format!(
                "a period's values are datetimes or an interval, not {}",
                describe(other)
            ))
        }
    })
}

/// The period's start and end (8.14 GR 3 and 4).
fn start_end(d: Point, second: Point) -> Result<(Point, Point), String> {
    let e = match (&d, second) {
        (Point::At(start), Point::Interval(i)) => match i.add_to(start) {
            Some(end) => Point::At(end),
            None => {
                return Err(format!(
                    "{} plus {i} is out of range or undefined",
                    describe_datetime(start)
                ))
            }
        },
        (Point::Unknown, Point::Interval(_)) => Point::Unknown,
        (_, e) => e,
    };
    match d {
        Point::Unknown => Ok((e, Point::Unknown)),
        d => Ok(match compare(&e, &d)? {
            Some(Ordering::Less) => (e, d),
            _ => (d, e),
        }),
    }
}

/// The order of two known datetimes of one type; `None` if either is unknown.
fn compare(a: &Point, b: &Point) -> Result<Option<Ordering>, String> {
    use DateTime as D;
    let (a, b) = match (a, b) {
        (Point::At(a), Point::At(b)) => (a, b),
        _ => return Ok(None),
    };
    Ok(Some(match (a, b) {
        (D::Date(l), D::Date(r)) => l.cmp(r),
        (D::Time(l), D::Time(r)) => l.cmp(r),
        (D::TimeWithTz(l, lo), D::TimeWithTz(r, ro)) => {
            utc_time(l.as_hms_nano(), lo.whole_seconds())
                .cmp(&utc_time(r.as_hms_nano(), ro.whole_seconds()))
        }
        (D::Timestamp(l), D::Timestamp(r)) => l.cmp(r),
        (D::TimestampWithTz(l), D::TimestampWithTz(r)) => l.cmp(r),
        _ => {
            return Err(format!(
                "{} does not compare with {}",
                describe_datetime(a),
                describe_datetime(b)
            ))
        }
    }))
}

/// The nanoseconds since midnight UTC of a `TIME WITH TIME ZONE` of local time `(h, m, s, n)`
/// (as `as_hms_nano` gives it) and an offset of `offset_seconds` east of UTC.
fn utc_time((h, m, s, n): (u8, u8, u8, u32), offset_seconds: i32) -> i128 {
    const NANOS_PER_DAY: i128 = 86_400_000_000_000;
    let local =
        ((i128::from(h) * 60 + i128::from(m)) * 60 + i128::from(s)) * 1_000_000_000 + i128::from(n);
    (local - i128::from(offset_seconds) * 1_000_000_000).rem_euclid(NANOS_PER_DAY)
}

fn and(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

fn or(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

fn not(a: Option<bool>) -> Option<bool> {
    a.map(|b| !b)
}

fn describe_datetime(dt: &DateTime) -> &'static str {
    match dt {
        DateTime::Date(_) => "a DATE",
        DateTime::Time(_) => "a TIME",
        DateTime::TimeWithTz(..) => "a TIME WITH TIME ZONE",
        DateTime::Timestamp(_) => "a TIMESTAMP",
        DateTime::TimestampWithTz(_) => "a TIMESTAMP WITH TIME ZONE",
        #[allow(unreachable_patterns)]
        _ => "a datetime",
    }
}

fn describe(v: &Value) -> &'static str {
    match v {
        Value::Boolean(_) => "a boolean",
        Value::Integer(_) | Value::Real(_) | Value::Decimal(_) => "a number",
        Value::String(_) => "a string",
        Value::Blob(_) => "a blob",
        Value::DateTime(dt) => describe_datetime(dt),
        Value::Interval(_) => "an interval",
        Value::List(_) => "a list",
        Value::Bag(_) => "a bag",
        Value::Tuple(_) => "a tuple",
        _ => "this value",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_value::{bag, list, tuple};
    use std::num::NonZeroU8;

    fn date(y: i32, m: u8, d: u8) -> Value {
        DateTime::from_ymd(y, NonZeroU8::new(m).unwrap(), d).into()
    }

    fn days(n: i128) -> Value {
        Interval::from_nanos(n * 86_400_000_000_000).unwrap().into()
    }

    fn ovl(l: Value, r: Value) -> Result<Value, String> {
        overlaps(&l, &r)
    }

    #[test]
    fn periods() {
        let jan = list![date(2023, 1, 1), date(2023, 1, 31)];
        assert_eq!(
            ovl(
                jan.clone().into(),
                bag![date(2023, 1, 15), date(2023, 2, 15)].into()
            ),
            Ok(Value::Boolean(true))
        );
        // Touching is not overlapping; a reversed period is reordered.
        assert_eq!(
            ovl(
                jan.clone().into(),
                list![date(2023, 2, 28), date(2023, 1, 31)].into()
            ),
            Ok(Value::Boolean(false))
        );
        assert_eq!(
            ovl(
                list![date(2023, 1, 31), days(-30)].into(),
                list![date(2023, 1, 15), date(2023, 2, 15)].into()
            ),
            Ok(Value::Boolean(true))
        );
        assert_eq!(
            ovl(
                list![date(2023, 1, 1), Interval::from_months(1)].into(),
                list![date(2023, 1, 31), date(2023, 2, 1)].into()
            ),
            Ok(Value::Boolean(true))
        );
    }

    #[test]
    fn unknowns() {
        let jan = || Value::from(list![date(2023, 1, 1), date(2023, 1, 31)]);
        assert_eq!(ovl(Value::Null, Value::Missing), Ok(Value::Missing));
        assert_eq!(ovl(Value::Null, jan()), Ok(Value::Null));
        assert_eq!(
            ovl(jan(), list![Value::Null, date(2023, 1, 15)].into()),
            Ok(Value::Boolean(true))
        );
        assert_eq!(
            ovl(
                list![Value::Missing, date(2023, 1, 1)].into(),
                list![date(2023, 1, 15), date(2023, 1, 31)].into()
            ),
            Ok(Value::Null)
        );
        // An unknown start makes the end unknown, interval or not.
        assert_eq!(
            ovl(list![Value::Null, days(1)].into(), jan()),
            Ok(Value::Null)
        );
    }

    #[test]
    fn data_errors() {
        let jan = || Value::from(list![date(2023, 1, 1), date(2023, 1, 31)]);
        for (l, r) in [
            (Value::from("x"), jan()),
            (jan(), Value::from(42)),
            (tuple![("a", date(2023, 1, 1))].into(), jan()),
            (list![date(2023, 1, 1)].into(), jan()),
            (list![days(1), date(2023, 1, 1)].into(), jan()),
            (list![Value::Null, Value::from(1)].into(), jan()),
            // A TIMESTAMP does not compare with a DATE.
            (
                list![
                    DateTime::from_ymdhms_nano_offset_minutes(
                        2023,
                        NonZeroU8::new(1).unwrap(),
                        1,
                        0,
                        0,
                        0,
                        0,
                        None
                    ),
                    Value::Null
                ]
                .into(),
                jan(),
            ),
            // A TIME takes no months.
            (
                list![DateTime::from_hms(1, 0, 0), Interval::from_months(1)].into(),
                jan(),
            ),
        ] {
            assert!(ovl(l.clone(), r.clone()).is_err(), "{l:?} OVERLAPS {r:?}");
        }
    }

    #[test]
    fn zoned_times_compare_in_utc() {
        let t = |h, m, tz| Value::from(DateTime::from_hms_nano_tz(h, m, 0, 0, Some(tz), None));
        // 10:00+02:00 to 11:00+02:00 is 08:00Z to 09:00Z; 08:30Z to 09:30Z overlaps it.
        assert_eq!(
            ovl(
                list![t(10, 0, 2), t(11, 0, 2)].into(),
                list![t(8, 30, 0), t(9, 30, 0)].into()
            ),
            Ok(Value::Boolean(true))
        );
        assert_eq!(
            ovl(
                list![t(10, 0, 2), t(11, 0, 2)].into(),
                list![t(9, 30, 0), t(10, 30, 0)].into()
            ),
            Ok(Value::Boolean(false))
        );
    }
}
