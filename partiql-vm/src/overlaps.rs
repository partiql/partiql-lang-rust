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
//! - Two known values compare only when they are of one datetime type (a date, a time or a
//!   timestamp, each with a time zone or each without); any other pair is a data error.

use crate::arena::Arena;
use crate::value::{days_in_month, variant, Date, Time, Timestamp, ValueRef, MAX_PRECISION};
use partiql_value::{Interval, IntervalKind};
use std::cmp::Ordering;

const NANOS_PER_DAY: i128 = 86_400_000_000_000;
const MICROS_PER_DAY: i64 = 86_400_000_000;
/// The last year of the legacy evaluator's dates (partiql-value's `DateTime`, whose `time` dates
/// reach the years -9999 to 9999), to which a sum is held so that both evaluators agree on which
/// periods are out of range.
const MAX_YEAR: i32 = 9999;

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
                "a period is a list or bag of two values, not a {}",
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
                "a period's values are datetimes or an interval, not a {}",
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

/// The order of two known datetimes of one type; `None` if either is unknown.
fn compare(a: Point<'_>, b: Point<'_>) -> Result<Option<Ordering>, String> {
    let (a, b) = match (a, b) {
        (Point::At(a), Point::At(b)) => (a, b),
        _ => return Ok(None),
    };
    let order = match (a, b) {
        (ValueRef::Date(x), ValueRef::Date(y)) => Some(x.cmp(&y)),
        (ValueRef::Time(x), ValueRef::Time(y)) => x.compare(y),
        (ValueRef::Timestamp(x), ValueRef::Timestamp(y)) => x.compare(y),
        _ => None,
    };
    let zoned = |v: &ValueRef<'_>| match v {
        ValueRef::Time(t) => t.offset().get().is_some(),
        ValueRef::Timestamp(t) => t.offset().get().is_some(),
        _ => false,
    };
    let name = |v: &ValueRef<'_>| {
        let name = crate::compare::type_name(v);
        if zoned(v) {
            format!("{name} with time zone")
        } else {
            name.to_string()
        }
    };
    order
        .map(Some)
        .ok_or_else(|| format!("a {} does not compare with a {}", name(&a), name(&b)))
}

/// `datetime + interval`, as the legacy evaluator's `Interval::add_to`, in the VM's
/// microseconds (an interval's nanoseconds below a microsecond are dropped, toward the earlier
/// instant); `None` when the sum is undefined or out of range. The range is the legacy
/// evaluator's, the years -9999 to 9999, though the VM's datetimes reach further, so that the
/// two evaluators agree on which periods are out of range.
fn plus<'a>(datetime: ValueRef<'a>, interval: Interval) -> Option<ValueRef<'a>> {
    let sum = plus_unbounded(datetime, interval)?;
    let year = match sum {
        ValueRef::Date(d) => d.ymd().0,
        ValueRef::Timestamp(ts) => ts.local().0.ymd().0,
        // A time of day has no year: it wraps around midnight.
        ValueRef::Time(_) => return Some(sum),
        // `plus_unbounded` makes only datetimes.
        _ => return None,
    };
    (-MAX_YEAR..=MAX_YEAR).contains(&year).then_some(sum)
}

fn plus_unbounded<'a>(datetime: ValueRef<'a>, interval: Interval) -> Option<ValueRef<'a>> {
    let micros = |nanos: i128| i64::try_from(nanos.div_euclid(1_000)).ok();
    match (datetime, interval.kind()) {
        (ValueRef::Date(d), IntervalKind::YearMonth) => {
            add_months(d, interval.total_months()?).map(ValueRef::Date)
        }
        (ValueRef::Date(d), IntervalKind::DayTime) => {
            let days = i32::try_from(interval.total_nanos()? / NANOS_PER_DAY).ok()?;
            Date::from_days(d.days().checked_add(days)?).map(ValueRef::Date)
        }
        (ValueRef::Time(t), IntervalKind::DayTime) => {
            let delta = micros(interval.total_nanos()?.rem_euclid(NANOS_PER_DAY))?;
            let of_day = (t.micros() + delta).rem_euclid(MICROS_PER_DAY);
            Time::from_parts(of_day, t.offset(), MAX_PRECISION).map(ValueRef::Time)
        }
        (ValueRef::Timestamp(ts), IntervalKind::YearMonth) => {
            let (date, time) = ts.local();
            let date = add_months(date, interval.total_months()?)?;
            Timestamp::from_local(date, time, ts.offset(), ts.precision()).map(ValueRef::Timestamp)
        }
        (ValueRef::Timestamp(ts), IntervalKind::DayTime) => {
            let at = ts.micros().checked_add(micros(interval.total_nanos()?)?)?;
            // The sum may have any microseconds, so it takes all six digits; a year-month sum
            // keeps the timestamp's own, as its time of day is unchanged.
            Timestamp::from_parts(at, ts.offset(), MAX_PRECISION).map(ValueRef::Timestamp)
        }
        _ => None,
    }
}

/// The date `months` months after `d`, its day made the month's last where the month is
/// shorter.
fn add_months(d: Date, months: i64) -> Option<Date> {
    let (year, month, day) = d.ymd();
    let index = i64::from(year)
        .checked_mul(12)?
        .checked_add(i64::from(month) - 1)?
        .checked_add(months)?;
    let year = i32::try_from(index.div_euclid(12)).ok()?;
    let month = (index.rem_euclid(12) + 1) as u8;
    Date::from_ymd(year, month, day.min(days_in_month(year, month)))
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
    use crate::value::Offset;

    fn date(y: i32, m: u8, d: u8) -> ValueRef<'static> {
        ValueRef::Date(Date::from_ymd(y, m, d).unwrap())
    }

    fn days(n: i128) -> ValueRef<'static> {
        ValueRef::Interval(Interval::from_nanos(n * NANOS_PER_DAY).unwrap())
    }

    #[test]
    fn plus_follows_the_legacy_evaluator() {
        let months = |n| Interval::from_months(n);
        let d = |y, m, day| Date::from_ymd(y, m, day).unwrap();
        assert_eq!(add_months(d(2023, 1, 31), 1), Some(d(2023, 2, 28)));
        assert_eq!(add_months(d(2024, 1, 31), 1), Some(d(2024, 2, 29)));
        assert_eq!(add_months(d(2023, 3, 31), -1), Some(d(2023, 2, 28)));
        assert_eq!(add_months(d(2023, 1, 15), -13), Some(d(2021, 12, 15)));
        assert_eq!(add_months(d(2023, 1, 1), i64::MAX), None);
        let date_of = |v: Option<ValueRef<'_>>| match v {
            Some(ValueRef::Date(d)) => Some(d),
            _ => None,
        };
        assert_eq!(
            date_of(plus(date(2023, 1, 31), months(1))),
            Some(d(2023, 2, 28))
        );
        // Whole days, toward zero
        let hours = |h: i128| Interval::from_nanos(h * 3_600_000_000_000).unwrap();
        assert_eq!(
            date_of(plus(date(2023, 1, 31), hours(36))),
            Some(d(2023, 2, 1))
        );
        assert_eq!(
            date_of(plus(date(2023, 1, 31), hours(-36))),
            Some(d(2023, 1, 30))
        );
        // A time wraps and takes no months
        let t = Time::from_hms_micro(23, 0, 0, 0, Offset::NONE, 0).unwrap();
        match plus(ValueRef::Time(t), hours(2)) {
            Some(ValueRef::Time(t)) => assert_eq!(t.hms_micro(), (1, 0, 0, 0)),
            other => panic!("{other:?}"),
        }
        assert!(plus(ValueRef::Time(t), months(1)).is_none());
        // A timestamp keeps its offset
        let ts = Timestamp::from_local(
            d(2023, 1, 31),
            Time::from_hms_micro(23, 0, 0, 0, Offset::minutes(-300).unwrap(), 0).unwrap(),
            Offset::minutes(-300).unwrap(),
            0,
        )
        .unwrap();
        match plus(ValueRef::Timestamp(ts), hours(2)) {
            Some(ValueRef::Timestamp(t)) => {
                assert_eq!(t.offset(), ts.offset());
                let (date, time) = t.local();
                assert_eq!((date, time.hms_micro()), (d(2023, 2, 1), (1, 0, 0, 0)));
            }
            other => panic!("{other:?}"),
        }
        let most = Interval::from_nanos(i128::from(i64::MAX) * 1_000_000_000).unwrap();
        assert!(plus(date(2023, 1, 1), most).is_none());
        // Past the legacy evaluator's last year, though a VM date holds it
        assert!(plus(
            date(9999, 12, 31),
            Interval::from_nanos(NANOS_PER_DAY).unwrap()
        )
        .is_none());
        assert!(plus(date(9999, 12, 1), months(1)).is_none());
        assert!(plus(
            date(-9999, 1, 1),
            Interval::from_nanos(-NANOS_PER_DAY).unwrap()
        )
        .is_none());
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
        // A time with a time zone does not compare with one without
        let t = |offset| ValueRef::Time(Time::from_hms_micro(10, 0, 0, 0, offset, 0).unwrap());
        let zoned = list(&[t(Offset::minutes(0).unwrap()), ValueRef::Null]);
        let plain = list(&[t(Offset::NONE), ValueRef::Null]);
        assert!(ovl(zoned, plain).is_err());
    }
}
