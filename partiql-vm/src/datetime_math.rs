//! The operators `+` and `-` over datetimes and intervals (SQL:2023 part 2, 6.42 and 6.44), and the
//! sum of a datetime and an interval, which `OVERLAPS` uses too. The same rules as
//! `partiql-eval`'s, over the VM's values:
//!
//! - Two intervals of one kind, and a datetime and an interval, have a sum. An interval can be
//!   subtracted from an interval or a datetime. Two datetimes have a difference, an interval.
//! - An operation that is not defined, such as a time plus a month, is MISSING, or an error in
//!   strict mode. So is one with a datetime field overflow (22008 in SQL): the month of the result
//!   does not have the day (`DATE '2023-01-31'` plus one month), or its year is not 1 to 9999
//!   (6.42 GR 4 and 6 b).
//! - A date and a day-time interval use the interval's whole days, toward zero.

use crate::compare::type_name;
use crate::error::{EngineError, Result};
use crate::expr::arithmetic_mismatch;
use crate::value::{Date, DatetimeKey, Time, Timestamp, ValueRef, MAX_PRECISION};
use partiql_value::{Interval, IntervalKind};

const NANOS_PER_DAY: i128 = 86_400_000_000_000;
const MICROS_PER_DAY: i64 = 86_400_000_000;
/// The last year of a datetime (SQL:2023 part 2, table 13), though the VM's dates reach further.
const MAX_YEAR: i32 = 9999;
const MICROS_PER_SECOND: i64 = 1_000_000;

/// `a + b`, where they are not two numbers.
pub(crate) fn add<'a>(a: ValueRef<'a>, b: ValueRef<'a>, strict: bool) -> Result<ValueRef<'a>> {
    let sum = match (a, b) {
        (ValueRef::Interval(l), ValueRef::Interval(r)) => l.checked_add(&r).map(ValueRef::Interval),
        (datetime, ValueRef::Interval(i)) | (ValueRef::Interval(i), datetime) => plus(datetime, i),
        _ if is_datetime(a) || is_datetime(b) => None,
        _ => return arithmetic_mismatch(&[a, b], strict),
    };
    result(sum, [a, b], '+', strict)
}

/// `a - b`, where they are not two numbers.
pub(crate) fn subtract<'a>(a: ValueRef<'a>, b: ValueRef<'a>, strict: bool) -> Result<ValueRef<'a>> {
    let difference = match (a, b) {
        (ValueRef::Interval(l), ValueRef::Interval(r)) => r
            .checked_neg()
            .and_then(|r| l.checked_add(&r))
            .map(ValueRef::Interval),
        (datetime, ValueRef::Interval(i)) => i.checked_neg().and_then(|i| plus(datetime, i)),
        _ if is_datetime(a) && is_datetime(b) => between(b, a).map(ValueRef::Interval),
        _ if is_datetime(a) || is_datetime(b) || matches!(a, ValueRef::Interval(_)) => None,
        _ => return arithmetic_mismatch(&[a, b], strict),
    };
    result(difference, [a, b], '-', strict)
}

/// `end - start`, as partiql-value's `DateTime::since`, which lists the choices made; `None` for a
/// time and a value with a date.
fn between(start: ValueRef<'_>, end: ValueRef<'_>) -> Option<Interval> {
    let micros = match (DatetimeKey::of(&start)?, DatetimeKey::of(&end)?) {
        (DatetimeKey::Instant(start), DatetimeKey::Instant(end)) => end.checked_sub(start)?,
        _ => (utc_time_micros(end)? - utc_time_micros(start)?) % MICROS_PER_DAY,
    };
    Interval::from_nanos(i128::from(micros) * 1_000)
}

/// The microseconds from midnight UTC to a time, which may be on the day before or after; `None` for
/// a value with a date.
fn utc_time_micros(v: ValueRef<'_>) -> Option<i64> {
    match v {
        ValueRef::Time(t) => Some(t.micros() - t.offset().micros()),
        _ => None,
    }
}

fn is_datetime(v: ValueRef<'_>) -> bool {
    matches!(
        v,
        ValueRef::Date(_) | ValueRef::Time(_) | ValueRef::Timestamp(_)
    )
}

/// `value`, or MISSING where there is none, an error in strict mode.
fn result<'a>(
    value: Option<ValueRef<'a>>,
    [a, b]: [ValueRef<'_>; 2],
    operator: char,
    strict: bool,
) -> Result<ValueRef<'a>> {
    match value {
        None if strict => Err(EngineError::Arithmetic(format!(
            "{} {operator} {} is undefined or out of range",
            type_name(&a),
            type_name(&b)
        ))),
        value => Ok(value.unwrap_or(ValueRef::Missing)),
    }
}

/// `datetime + interval`, as `partiql-eval`'s `Interval::add_to`, in the VM's microseconds (an
/// interval's nanoseconds below a microsecond are dropped, toward the earlier instant); `None` when
/// the sum is undefined or has a datetime field overflow (see the module docs).
pub(crate) fn plus<'a>(datetime: ValueRef<'a>, interval: Interval) -> Option<ValueRef<'a>> {
    let sum = plus_unbounded(datetime, interval)?;
    let year = match sum {
        ValueRef::Date(d) => d.ymd().0,
        ValueRef::Timestamp(ts) => ts.local().0.ymd().0,
        // A time of day has no year: it wraps around midnight.
        ValueRef::Time(_) => return Some(sum),
        // `plus_unbounded` makes only datetimes.
        _ => return None,
    };
    (1..=MAX_YEAR).contains(&year).then_some(sum)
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
            let digits = t.precision().max(fraction_digits(delta));
            Time::from_parts(of_day, t.offset(), digits).map(ValueRef::Time)
        }
        (ValueRef::Timestamp(ts), IntervalKind::YearMonth) => {
            let (date, time) = ts.local();
            let date = add_months(date, interval.total_months()?)?;
            Timestamp::from_local(date, time, ts.offset(), ts.precision()).map(ValueRef::Timestamp)
        }
        (ValueRef::Timestamp(ts), IntervalKind::DayTime) => {
            let delta = micros(interval.total_nanos()?)?;
            let at = ts.micros().checked_add(delta)?;
            let digits = ts.precision().max(fraction_digits(delta));
            Timestamp::from_parts(at, ts.offset(), digits).map(ValueRef::Timestamp)
        }
        _ => None,
    }
}

/// The digits of a second's fraction that `micros` microseconds need. A sum has as many as the
/// operand with more (SQL:2023 part 2, 6.42 SR 5 b).
fn fraction_digits(micros: i64) -> u8 {
    let mut fraction = micros.rem_euclid(MICROS_PER_SECOND);
    let mut digits = if fraction == 0 { 0 } else { MAX_PRECISION };
    while digits > 0 && fraction % 10 == 0 {
        fraction /= 10;
        digits -= 1;
    }
    digits
}

/// The date `months` months after `d`, on the same day; `None` where the month does not have it.
fn add_months(d: Date, months: i64) -> Option<Date> {
    let (year, month, day) = d.ymd();
    let index = i64::from(year)
        .checked_mul(12)?
        .checked_add(i64::from(month) - 1)?
        .checked_add(months)?;
    let year = i32::try_from(index.div_euclid(12)).ok()?;
    let month = (index.rem_euclid(12) + 1) as u8;
    Date::from_ymd(year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Offset;

    fn date(y: i32, m: u8, d: u8) -> ValueRef<'static> {
        ValueRef::Date(Date::from_ymd(y, m, d).unwrap())
    }

    #[test]
    fn plus_follows_partiql_eval() {
        let months = |n| Interval::from_months(n);
        let d = |y, m, day| Date::from_ymd(y, m, day).unwrap();
        assert_eq!(add_months(d(2023, 1, 31), 1), None);
        assert_eq!(add_months(d(2024, 1, 29), 1), Some(d(2024, 2, 29)));
        assert_eq!(add_months(d(2023, 3, 31), -1), None);
        assert_eq!(add_months(d(2023, 1, 15), -13), Some(d(2021, 12, 15)));
        assert_eq!(add_months(d(2023, 1, 1), i64::MAX), None);
        let date_of = |v: Option<ValueRef<'_>>| match v {
            Some(ValueRef::Date(d)) => Some(d),
            _ => None,
        };
        assert_eq!(
            date_of(plus(date(2023, 1, 31), months(2))),
            Some(d(2023, 3, 31))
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
        // Outside the years 1 to 9999, though a VM date holds them
        assert!(plus(
            date(9999, 12, 31),
            Interval::from_nanos(NANOS_PER_DAY).unwrap()
        )
        .is_none());
        assert!(plus(date(9999, 12, 1), months(1)).is_none());
        assert!(plus(date(1, 1, 1), Interval::from_nanos(-NANOS_PER_DAY).unwrap()).is_none());
    }

    #[test]
    fn fraction_digits_of_a_sum() {
        for (micros, digits) in [
            (0, 0),
            (3_000_000, 0),
            (100_000, 1),
            (-1_100_000, 1),
            (1, 6),
        ] {
            assert_eq!(fraction_digits(micros), digits, "{micros}");
        }
    }
}
