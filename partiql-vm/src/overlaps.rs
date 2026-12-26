//! The `OVERLAPS` predicate (SQL:2023 8.14), `p1 OVERLAPS p2`, where a period is a list (an
//! array `[a, b]` or a row value `(a, b)`) or a bag of two values: a start datetime, and an
//! end datetime or an interval. The same rules as the legacy evaluator's (`partiql-eval`'s
//! `overlaps` module), over the VM's values:
//!
//! - A side that is MISSING makes the result MISSING; else a side that is NULL makes it NULL.
//! - A period's start is a datetime, its second value a datetime or an interval (a bag's
//!   values have no order, so a bag's interval is its second value wherever it is); either may be
//!   NULL or MISSING, which are both unknown and make no result MISSING. Anything else, and a
//!   period of other than two values, is a data error: MISSING, or an error in strict mode.
//! - With an interval, the end is the start plus the interval (`plus`).
//! - A period's start is the earlier of its two values (an unknown start makes the end the
//!   start and the end unknown), and the result is
//!   `(S1 > S2 AND NOT (S1 >= T2 AND T1 >= T2)) OR (S2 > S1 AND NOT (S2 >= T1 AND T2 >= T1))
//!   OR (S1 = S2 AND (T1 <> T2 OR T1 = T2))` in three-valued logic.
//!   With equal starts the first two disjuncts are false, so the periods overlap when both ends
//!   are known, and the result is unknown when either is.
//! - Two known values compare only when they are both dates, both times or both timestamps, with a
//!   time zone or without; any other pair is a data error.

use crate::arena::Arena;
use crate::compare::datetime_order;
use crate::datetime_math::plus;
use crate::value::{variant, ValueRef};
use partiql_value::Interval;
use std::cmp::Ordering;

/// A period's value: unknown (NULL or MISSING), a datetime, or (as its second value) an
/// interval.
#[derive(Clone, Copy)]
enum Point<'a> {
    Unknown,
    At(ValueRef<'a>),
    Interval(Interval),
}

/// `lhs OVERLAPS rhs`, or why it has no value (a data error).
pub(crate) fn overlaps<'a>(
    lhs: ValueRef<'a>,
    rhs: ValueRef<'a>,
    arena: &'a Arena,
) -> Result<ValueRef<'a>, String> {
    let lower = |v| variant::lower(v, arena).map_err(|e| e.to_string());
    let (lhs, rhs) = (lower(lhs)?, lower(rhs)?);
    if matches!(lhs, ValueRef::Missing) || matches!(rhs, ValueRef::Missing) {
        return Ok(ValueRef::Missing);
    }
    if matches!(lhs, ValueRef::Null) || matches!(rhs, ValueRef::Null) {
        return Ok(ValueRef::Null);
    }
    let (d1, f1) = period(lhs, arena)?;
    let (d2, f2) = period(rhs, arena)?;
    let (s1, t1) = start_end(d1, f1)?;
    let (s2, t2) = start_end(d2, f2)?;

    // Every comparison of the formula is made, so a pair that does not compare is an error
    // whatever the others' results.
    let s1_s2 = compare(s1, s2)?;
    let s1_t2 = compare(s1, t2)?;
    let t1_t2 = compare(t1, t2)?;
    let s2_t1 = compare(s2, t1)?;
    let t2_t1 = compare(t2, t1)?;
    let gt = |o: Option<Ordering>| o.map(|o| o == Ordering::Greater);
    let ge = |o: Option<Ordering>| o.map(|o| o != Ordering::Less);
    let first = and(gt(s1_s2), not(and(ge(s1_t2), ge(t1_t2))));
    let second = and(
        gt(s1_s2.map(Ordering::reverse)),
        not(and(ge(s2_t1), ge(t2_t1))),
    );
    // `S1 = S2 AND (T1 <> T2 OR T1 = T2)`: true when the ends are known, else unknown.
    let eq = |o: Option<Ordering>| o.map(|o| o == Ordering::Equal);
    let equal = and(eq(s1_s2), or(not(eq(t1_t2)), eq(t1_t2)));
    Ok(match or(or(first, second), equal) {
        Some(b) => ValueRef::Bool(b),
        None => ValueRef::Null,
    })
}

/// A side's start and second value, checked.
fn period<'a>(side: ValueRef<'a>, arena: &'a Arena) -> Result<(Point<'a>, Point<'a>), String> {
    let (values, is_bag) = match side {
        ValueRef::List(values) => (values, false),
        ValueRef::Bag(values) => (values, true),
        other => {
            return Err(format!(
                "a period is a list or bag of two values, not {}",
                crate::compare::type_name(&other)
            ))
        }
    };
    let [start, second] = values else {
        return Err(format!("a period has two values, not {}", values.len()));
    };
    let (start, second) = (point(*start, arena)?, point(*second, arena)?);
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

fn point<'a>(v: ValueRef<'a>, arena: &'a Arena) -> Result<Point<'a>, String> {
    Ok(match variant::lower(v, arena).map_err(|e| e.to_string())? {
        ValueRef::Null | ValueRef::Missing => Point::Unknown,
        v @ (ValueRef::Date(_) | ValueRef::Time(_) | ValueRef::Timestamp(_)) => Point::At(v),
        ValueRef::Interval(i) => Point::Interval(i),
        other => {
            return Err(format!(
                "a period's values are datetimes or an interval, not {}",
                crate::compare::type_name(&other)
            ))
        }
    })
}

/// The period's start and end (8.14 GR 3 and 4).
fn start_end<'a>(d: Point<'a>, second: Point<'a>) -> Result<(Point<'a>, Point<'a>), String> {
    let e = match (d, second) {
        (Point::At(start), Point::Interval(i)) => match plus(start, i) {
            Some(end) => Point::At(end),
            None => {
                return Err(format!(
                    "a {} plus {i} is out of range or undefined",
                    crate::compare::type_name(&start)
                ))
            }
        },
        (Point::Unknown, Point::Interval(_)) => Point::Unknown,
        (_, e) => e,
    };
    match d {
        Point::Unknown => Ok((e, Point::Unknown)),
        d => Ok(match compare(e, d)? {
            Some(Ordering::Less) => (e, d),
            _ => (d, e),
        }),
    }
}

/// The order of two known datetimes; `None` if either is unknown. It is that of `<`, but a DATE with a TIMESTAMP
/// is refused. SQL has no comparison of the two (8.14 SR 2 here), and each operator follows partiql-lang-kotlin 1.9.0:
/// its `=` and `<` take the pair, and its OVERLAPS does not.
fn compare(a: Point<'_>, b: Point<'_>) -> Result<Option<Ordering>, String> {
    let (a, b) = match (a, b) {
        (Point::At(a), Point::At(b)) => (a, b),
        _ => return Ok(None),
    };
    let is_date = |v: &ValueRef<'_>| matches!(v, ValueRef::Date(_));
    let order = datetime_order(&a, &b).filter(|_| is_date(&a) == is_date(&b));
    order.map(Some).ok_or_else(|| {
        format!(
            "a {} does not compare with a {}",
            crate::compare::type_name(&a),
            crate::compare::type_name(&b)
        )
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::{Date, Offset, Time};

    fn date(y: i32, m: u8, d: u8) -> ValueRef<'static> {
        ValueRef::Date(Date::from_ymd(y, m, d).unwrap())
    }

    fn days(n: i128) -> ValueRef<'static> {
        ValueRef::Interval(Interval::from_nanos(n * 86_400_000_000_000).unwrap())
    }

    #[test]
    fn periods_and_unknowns() {
        let arena = Arena::default();
        let list = |vs: &[ValueRef<'static>]| ValueRef::List(arena.alloc_slice(vs));
        let jan = list(&[date(2023, 1, 1), date(2023, 1, 31)]);
        let ovl = |l, r| overlaps(l, r, &arena);
        assert!(matches!(
            ovl(jan, list(&[date(2023, 1, 31), days(-30)])),
            Ok(ValueRef::Bool(true))
        ));
        assert!(matches!(
            ovl(jan, list(&[date(2023, 2, 28), date(2023, 1, 31)])),
            Ok(ValueRef::Bool(false))
        ));
        assert!(matches!(
            ovl(ValueRef::Null, ValueRef::Missing),
            Ok(ValueRef::Missing)
        ));
        assert!(matches!(ovl(ValueRef::Null, jan), Ok(ValueRef::Null)));
        assert!(matches!(
            ovl(
                list(&[ValueRef::Missing, date(2023, 1, 1)]),
                list(&[date(2023, 1, 15), date(2023, 1, 31)])
            ),
            Ok(ValueRef::Null)
        ));
        for bad in [
            ValueRef::Str("x"),
            list(&[date(2023, 1, 1)]),
            list(&[days(1), date(2023, 1, 1)]),
            list(&[ValueRef::Null, ValueRef::I64(1)]),
        ] {
            assert!(ovl(bad, jan).is_err(), "{bad:?}");
        }
        // A time without a time zone is in UTC
        let t = |offset| ValueRef::Time(Time::from_hms_micro(10, 0, 0, 0, offset, 0).unwrap());
        let zoned = list(&[t(Offset::minutes(0).unwrap()), ValueRef::Null]);
        let plain = list(&[t(Offset::NONE), ValueRef::Null]);
        assert!(matches!(ovl(zoned, plain), Ok(ValueRef::Null)));
    }
}
