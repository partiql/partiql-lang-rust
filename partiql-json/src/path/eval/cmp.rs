//! Comparison of SQL/JSON items, as GR 12c.ii.2.D and §4.48.3 define it, a port of `compareItems` and
//! `compareScalars` (`JsonPathEvaluator.kt:533-582`).

// The datetime arithmetic runs on fields the tape validated: years of at most four digits, offsets of at most
// 18 hours. No sum or product comes near the range of an `i64`.
#![allow(clippy::arithmetic_side_effects)]

use std::cmp::Ordering;

use partiql_json_item::{JsonDate, JsonTime};

use crate::num::{Meter, Num};
use crate::path::ir::CompOp;

use super::EvalError;

/// An item, read for a comparison or an operator.
#[derive(Debug, Clone)]
pub(crate) enum Val<'a> {
    Null,
    /// An array or an object.
    Container,
    Num(Num),
    /// A string's UTF-8 bytes. Their byte order is code point order.
    Str(&'a [u8]),
    Bool(bool),
    Date(JsonDate),
    Time(JsonTime),
    TimeTz(JsonTime, i16),
    Timestamp(JsonDate, JsonTime),
    TimestampTz(JsonDate, JsonTime, i16),
}

impl Val<'_> {
    /// What kind of item this is, for a status's reason (`JsonPathItems.kind`).
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Val::Null => "null",
            Val::Container => "an array or an object",
            Val::Num(_) => "a number",
            Val::Str(_) => "a string",
            Val::Bool(_) => "a boolean",
            Val::Date(_) => "a date",
            Val::Time(_) => "a time",
            Val::TimeTz(..) => "a time with time zone",
            Val::Timestamp(..) => "a timestamp",
            Val::TimestampTz(..) => "a timestamp with time zone",
        }
    }
}

/// Compares two items with `op`: `Some(true)` when the pair is FOUND, `Some(false)` when it isn't, and `None` when
/// the pair isn't comparable (ERR). `meter` gets the cost of a long string or a big number, in steps.
pub(crate) fn compare(
    op: CompOp,
    x: &Val<'_>,
    y: &Val<'_>,
    meter: &mut Meter,
) -> Result<Option<bool>, EvalError> {
    let x_null = matches!(x, Val::Null);
    let y_null = matches!(y, Val::Null);
    if x_null || y_null {
        // One SQL/JSON null makes the pair comparable for every operator (§4.48.3).
        return Ok(Some(match op {
            CompOp::Eq | CompOp::Le | CompOp::Ge => x_null && y_null,
            CompOp::Ne => x_null != y_null,
            CompOp::Lt | CompOp::Gt => false,
        }));
    }
    let Some(c) = compare_scalars(x, y, meter)? else {
        return Ok(None);
    };
    Ok(Some(match op {
        CompOp::Eq => c == Ordering::Equal,
        CompOp::Ne => c != Ordering::Equal,
        CompOp::Lt => c == Ordering::Less,
        CompOp::Gt => c == Ordering::Greater,
        CompOp::Le => c != Ordering::Greater,
        CompOp::Ge => c != Ordering::Less,
    }))
}

/// Numbers with numbers by exact value, strings by code point, booleans, and datetimes of the same kind. `None`
/// for any other pair. A datetime with and without a time zone is FEATURE_NOT_SUPPORTED, fatal, because SQL
/// compares them in the session time zone, which the evaluator doesn't have.
fn compare_scalars(
    x: &Val<'_>,
    y: &Val<'_>,
    meter: &mut Meter,
) -> Result<Option<Ordering>, EvalError> {
    Ok(Some(match (x, y) {
        (Val::Num(a), Val::Num(b)) => a.compare(b, meter),
        (Val::Str(a), Val::Str(b)) => {
            // UTF-8 byte order is code point order. A compare reads at most the shorter string.
            let read = a.len().min(b.len()) / super::run::BYTES_PER_STEP;
            meter_charge(meter, read);
            a.cmp(b)
        }
        (Val::Bool(a), Val::Bool(b)) => a.cmp(b),
        (Val::Date(a), Val::Date(b)) => date_key(a).cmp(&date_key(b)),
        (Val::Time(a), Val::Time(b)) => time_key(a).cmp(&time_key(b)),
        (Val::TimeTz(a, oa), Val::TimeTz(b, ob)) => utc_time(a, *oa).cmp(&utc_time(b, *ob)),
        (Val::Timestamp(da, ta), Val::Timestamp(db, tb)) => {
            (date_key(da), time_key(ta)).cmp(&(date_key(db), time_key(tb)))
        }
        (Val::TimestampTz(da, ta, oa), Val::TimestampTz(db, tb, ob)) => {
            instant(da, ta, *oa).cmp(&instant(db, tb, *ob))
        }
        (Val::Time(_), Val::TimeTz(..))
        | (Val::TimeTz(..), Val::Time(_))
        | (Val::Timestamp(..), Val::TimestampTz(..))
        | (Val::TimestampTz(..), Val::Timestamp(..)) => {
            return Err(EvalError::not_supported(
                "comparing a datetime with and without a time zone in an SQL/JSON path",
            ))
        }
        _ => return Ok(None),
    }))
}

fn meter_charge(meter: &mut Meter, steps: usize) {
    meter.charge(u64::try_from(steps).unwrap_or(u64::MAX));
}

fn date_key(d: &JsonDate) -> (i16, u8, u8) {
    (d.year, d.month, d.day)
}

fn time_key(t: &JsonTime) -> (u8, u8, u8, u32) {
    (t.hour, t.minute, t.second, t.nanosecond)
}

fn seconds_of_day(t: &JsonTime) -> i64 {
    i64::from(t.hour) * 3600 + i64::from(t.minute) * 60 + i64::from(t.second)
}

/// The UTC time of day of a TIME WITH TIME ZONE, as `withOffsetSameInstant(UTC).toLocalTime()` gives it.
fn utc_time(t: &JsonTime, offset_minutes: i16) -> (i64, u32) {
    let s = (seconds_of_day(t) - i64::from(offset_minutes) * 60).rem_euclid(86_400);
    (s, t.nanosecond)
}

/// The instant of a TIMESTAMP WITH TIME ZONE: seconds from 1970-01-01T00:00Z, and nanoseconds.
fn instant(d: &JsonDate, t: &JsonTime, offset_minutes: i16) -> (i64, u32) {
    let days = days_from_civil(i64::from(d.year), i64::from(d.month), i64::from(d.day));
    (
        days * 86_400 + seconds_of_day(t) - i64::from(offset_minutes) * 60,
        t.nanosecond,
    )
}

/// Days from 1970-01-01 to a date of the proleptic Gregorian calendar (H. Hinnant's `days_from_civil`).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_from_civil_matches_known_dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(days_from_civil(1969, 12, 31), -1);
        assert_eq!(days_from_civil(0, 3, 1), -719_468);
    }

    #[test]
    fn time_with_time_zone_compares_utc_time() {
        let ten = JsonTime {
            hour: 10,
            minute: 0,
            second: 0,
            nanosecond: 0,
        };
        let eight = JsonTime { hour: 8, ..ten };
        assert_eq!(utc_time(&ten, 120), utc_time(&eight, 0));
        let one_am = JsonTime { hour: 1, ..ten };
        // 01:00+02:00 is 23:00Z the day before.
        assert_eq!(utc_time(&one_am, 120).0, 23 * 3600);
    }
}
