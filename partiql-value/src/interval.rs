//! PartiQL's interval values (SQL:2023 4.6.3): a year-month interval, a number of months, or a
//! day-time interval, a number of nanoseconds. Either may be negative. An interval is 16 bytes
//! (a day-time one holds whole seconds and the nanoseconds past them), so that it fits where a
//! timestamp does.
//!
//! The value is its amount only. Its qualifier (`YEAR TO MONTH`, `DAY(3) TO SECOND(6)`, ...)
//! is the type of the literal or expression that made it, checked when that is planned, as a
//! [`DateTime`]'s precision is: so `INTERVAL '1' YEAR` and `INTERVAL '12' MONTH` are the same
//! value, as SQL compares them equal.

use crate::datetime::DateTimeKey;
use crate::DateTime;
use partiql_json_item::MAX_YEAR;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fmt::{Debug, Display, Formatter};

const NANOS_PER_SECOND: i128 = 1_000_000_000;
const NANOS_PER_MINUTE: i128 = 60 * NANOS_PER_SECOND;
const NANOS_PER_HOUR: i128 = 60 * NANOS_PER_MINUTE;
const NANOS_PER_DAY: i128 = 24 * NANOS_PER_HOUR;

/// The two kinds of interval, which do not compare with each other or mix in arithmetic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum IntervalKind {
    /// Years and months.
    YearMonth,
    /// Days, hours, minutes, seconds and fractions of a second.
    DayTime,
}

/// An interval value: an amount of months, or of nanoseconds (see the module docs).
///
/// `==` and [`Hash`] are by kind and amount. [`Ord`] is a total order for sorting: year-month
/// intervals before day-time ones, each by amount; [`Interval::compare`] is SQL's comparison,
/// defined only for two of one kind.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(
    feature = "serde",
    derive(Serialize, Deserialize),
    serde(try_from = "Repr", into = "Repr")
)]
pub struct Interval(Repr);

#[cfg(feature = "serde")]
impl From<Interval> for Repr {
    fn from(interval: Interval) -> Self {
        interval.0
    }
}

/// A deserialized interval is checked: a day-time interval's nanoseconds past its whole seconds
/// are fewer than a second's, as `==`, [`Hash`] and [`Ord`] need.
#[cfg(feature = "serde")]
impl TryFrom<Repr> for Interval {
    type Error = String;

    fn try_from(repr: Repr) -> Result<Self, Self::Error> {
        match repr {
            Repr::DayTime { nanos, .. } if i128::from(nanos) >= NANOS_PER_SECOND => Err(format!(
                "an interval's nanoseconds past its seconds must be under a second, not {nanos}"
            )),
            repr => Ok(Interval(repr)),
        }
    }
}

// The variant order is the sort order of `Interval`'s derived `Ord`. A day-time interval is
// `seconds` whole seconds (rounded down) and `nanos` (0 to 999,999,999) more, so the derived
// order of the two is the order of the amounts.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
enum Repr {
    YearMonth { months: i64 },
    DayTime { seconds: i64, nanos: u32 },
}

impl Interval {
    /// A year-month interval of `months` months.
    #[must_use]
    pub fn from_months(months: i64) -> Self {
        Interval(Repr::YearMonth { months })
    }

    /// A day-time interval of `nanos` nanoseconds; `None` beyond about ±292 billion years
    /// (whole seconds that fit an `i64`).
    #[must_use]
    pub fn from_nanos(nanos: i128) -> Option<Self> {
        let seconds = i64::try_from(nanos.div_euclid(NANOS_PER_SECOND)).ok()?;
        let nanos = nanos.rem_euclid(NANOS_PER_SECOND) as u32;
        Some(Interval(Repr::DayTime { seconds, nanos }))
    }

    /// Which kind of interval this is.
    #[must_use]
    pub fn kind(&self) -> IntervalKind {
        match self.0 {
            Repr::YearMonth { .. } => IntervalKind::YearMonth,
            Repr::DayTime { .. } => IntervalKind::DayTime,
        }
    }

    /// The signed number of months of a year-month interval.
    #[must_use]
    pub fn total_months(&self) -> Option<i64> {
        match self.0 {
            Repr::YearMonth { months } => Some(months),
            Repr::DayTime { .. } => None,
        }
    }

    /// The signed number of nanoseconds of a day-time interval.
    #[must_use]
    pub fn total_nanos(&self) -> Option<i128> {
        match self.0 {
            Repr::DayTime { seconds, nanos } => {
                Some(i128::from(seconds) * NANOS_PER_SECOND + i128::from(nanos))
            }
            Repr::YearMonth { .. } => None,
        }
    }

    /// Whether the interval is less than zero.
    #[must_use]
    pub fn is_negative(&self) -> bool {
        match self.0 {
            Repr::YearMonth { months } => months < 0,
            Repr::DayTime { seconds, .. } => seconds < 0,
        }
    }

    /// The interval negated; `None` if that overflows.
    #[must_use]
    pub fn checked_neg(&self) -> Option<Self> {
        match self.0 {
            Repr::YearMonth { months } => Some(Interval::from_months(months.checked_neg()?)),
            Repr::DayTime { .. } => Interval::from_nanos(-self.total_nanos()?),
        }
    }

    /// `self + other` (SQL:2023 part 2, 6.44); `None` for a year-month and a day-time interval, or
    /// if that overflows.
    #[must_use]
    pub fn checked_add(&self, other: &Self) -> Option<Self> {
        match (self.total_months(), other.total_months()) {
            (Some(l), Some(r)) => Some(Interval::from_months(l.checked_add(r)?)),
            (None, None) => Interval::from_nanos(self.total_nanos()? + other.total_nanos()?),
            _ => None,
        }
    }

    /// SQL's comparison: the order of two intervals of one kind, `None` for one of each.
    #[must_use]
    pub fn compare(&self, other: &Self) -> Option<Ordering> {
        match (self.0, other.0) {
            (Repr::YearMonth { months: l }, Repr::YearMonth { months: r }) => Some(l.cmp(&r)),
            (l @ Repr::DayTime { .. }, r @ Repr::DayTime { .. }) => Some(l.cmp(&r)),
            _ => None,
        }
    }

    fn months_abs(&self) -> u64 {
        self.total_months().unwrap_or(0).unsigned_abs()
    }

    fn nanos_abs(&self) -> u128 {
        self.total_nanos().unwrap_or(0).unsigned_abs()
    }

    /// The whole years of a year-month interval's magnitude; 0 for a day-time interval.
    #[must_use]
    pub fn years(&self) -> u64 {
        self.months_abs() / 12
    }

    /// The months of a year-month interval's magnitude beyond its whole years (0 to 11); 0 for
    /// a day-time interval.
    #[must_use]
    pub fn months(&self) -> u64 {
        self.months_abs() % 12
    }

    /// The whole days of a day-time interval's magnitude; 0 for a year-month interval.
    #[must_use]
    pub fn days(&self) -> u64 {
        // At most |i64::MIN| seconds' worth of days: fits.
        (self.nanos_abs() / NANOS_PER_DAY as u128) as u64
    }

    /// The hours of a day-time interval's magnitude beyond its whole days (0 to 23).
    #[must_use]
    pub fn hours(&self) -> u64 {
        (self.nanos_abs() % NANOS_PER_DAY as u128 / NANOS_PER_HOUR as u128) as u64
    }

    /// The minutes of a day-time interval's magnitude beyond its whole hours (0 to 59).
    #[must_use]
    pub fn minutes(&self) -> u64 {
        (self.nanos_abs() % NANOS_PER_HOUR as u128 / NANOS_PER_MINUTE as u128) as u64
    }

    /// The seconds of a day-time interval's magnitude beyond its whole minutes (0 to 59).
    #[must_use]
    pub fn seconds(&self) -> u64 {
        (self.nanos_abs() % NANOS_PER_MINUTE as u128 / NANOS_PER_SECOND as u128) as u64
    }

    /// The nanoseconds of a day-time interval's magnitude beyond its whole seconds.
    #[must_use]
    pub fn nanos(&self) -> u32 {
        (self.nanos_abs() % NANOS_PER_SECOND as u128) as u32
    }

    /// `datetime + self` (SQL:2023 part 2, 6.42), or `None` when the sum is not defined or SQL has a
    /// datetime field overflow (22008):
    /// - a `DATE` plus a year-month interval adds the months and keeps the day (GR 4). There is no
    ///   sum when the month does not have the day, as in `DATE '2023-01-31'` plus one month (GR 6 b).
    ///   Plus a day-time interval it adds the interval's whole days, toward zero (36 hours is one
    ///   day), as the reference results do;
    /// - a `TIME` plus a day-time interval wraps around midnight; a year-month interval has no
    ///   sum with a time;
    /// - a `TIMESTAMP` adds either, keeping its offset if it has one: months as for a date,
    ///   nanoseconds to the instant;
    /// - the year of a sum is 1 to 9999.
    #[must_use]
    pub fn add_to(&self, datetime: &DateTime) -> Option<DateTime> {
        let sum = match (self.0, datetime) {
            (Repr::YearMonth { months }, DateTime::Date(d)) => {
                add_months(*d, months).map(DateTime::Date)
            }
            (Repr::DayTime { .. }, DateTime::Date(d)) => {
                let nanos = self.total_nanos()?;
                let days = i64::try_from(nanos / NANOS_PER_DAY).ok()?;
                let julian = i64::from(d.to_julian_day()).checked_add(days)?;
                time::Date::from_julian_day(i32::try_from(julian).ok()?)
                    .ok()
                    .map(DateTime::Date)
            }
            (Repr::YearMonth { .. }, DateTime::Time(_) | DateTime::TimeWithTz(..)) => None,
            (Repr::DayTime { .. }, DateTime::Time(t)) => {
                Some(DateTime::Time(add_to_time(*t, self.total_nanos()?)))
            }
            (Repr::DayTime { .. }, DateTime::TimeWithTz(t, offset)) => Some(DateTime::TimeWithTz(
                add_to_time(*t, self.total_nanos()?),
                *offset,
            )),
            (Repr::YearMonth { months }, DateTime::Timestamp(ts)) => Some(DateTime::Timestamp(
                ts.replace_date(add_months(ts.date(), months)?),
            )),
            (Repr::DayTime { seconds, nanos }, DateTime::Timestamp(ts)) => ts
                .checked_add(duration(seconds, nanos))
                .map(DateTime::Timestamp),
            (Repr::YearMonth { months }, DateTime::TimestampWithTz(ts)) => Some(
                DateTime::TimestampWithTz(ts.replace_date(add_months(ts.date(), months)?)),
            ),
            (Repr::DayTime { seconds, nanos }, DateTime::TimestampWithTz(ts)) => ts
                .checked_add(duration(seconds, nanos))
                .map(DateTime::TimestampWithTz),
        }?;
        let year = match &sum {
            DateTime::Date(d) => d.year(),
            DateTime::Timestamp(ts) => ts.year(),
            DateTime::TimestampWithTz(ts) => ts.year(),
            DateTime::Time(_) | DateTime::TimeWithTz(..) => return Some(sum),
        };
        (1..=i32::from(MAX_YEAR)).contains(&year).then_some(sum)
    }
}

impl DateTime {
    /// `self - start`, a day-time interval (SQL:2023 part 2, 6.44 GR 7); `None` for a time and a value
    /// with a date, which do not compare (SR 4). These are choices made here:
    /// - A date and a timestamp are instants, as they compare, and a value without a time zone is in
    ///   UTC, so two values that are equal have a difference of zero.
    /// - The difference of two times is that of their local times less that of their offsets. SQL
    ///   has it between -24 and 24 hours and leaves which of the two values it is to the
    ///   implementation (IA026), so a longer one loses a day.
    #[must_use]
    pub fn since(&self, start: &DateTime) -> Option<Interval> {
        let nanos = match (self.key(), start.key()) {
            (DateTimeKey::Instant(end, end_nanos), DateTimeKey::Instant(start, start_nanos)) => {
                i128::from(end - start) * NANOS_PER_SECOND + i128::from(end_nanos)
                    - i128::from(start_nanos)
            }
            _ => (utc_time_nanos(self)? - utc_time_nanos(start)?) % NANOS_PER_DAY,
        };
        Interval::from_nanos(nanos)
    }
}

/// The nanoseconds from midnight UTC to a time, which may be on the day before or after; `None` for
/// a value with a date.
fn utc_time_nanos(datetime: &DateTime) -> Option<i128> {
    let (time, offset) = match datetime {
        DateTime::Time(t) => (t, time::UtcOffset::UTC),
        DateTime::TimeWithTz(t, offset) => (t, *offset),
        _ => return None,
    };
    let local = (*time - time::Time::MIDNIGHT).whole_nanoseconds();
    Some(local - i128::from(offset.whole_seconds()) * NANOS_PER_SECOND)
}

/// `seconds` and `nanos` more as a duration.
fn duration(seconds: i64, nanos: u32) -> time::Duration {
    time::Duration::new(seconds, nanos as i32)
}

/// The date `months` months after `d`, on the same day; `None` where the month does not have it.
fn add_months(d: time::Date, months: i64) -> Option<time::Date> {
    let index = i64::from(d.year())
        .checked_mul(12)?
        .checked_add(i64::from(u8::from(d.month())) - 1)?
        .checked_add(months)?;
    let year = i32::try_from(index.div_euclid(12)).ok()?;
    let month = time::Month::try_from(u8::try_from(index.rem_euclid(12) + 1).ok()?).ok()?;
    time::Date::from_calendar_date(year, month, d.day()).ok()
}

/// The time of day `nanos` after `t`, around midnight.
fn add_to_time(t: time::Time, nanos: i128) -> time::Time {
    let (h, m, s, n) = t.as_hms_nano();
    let of_day = i128::from(h) * NANOS_PER_HOUR
        + i128::from(m) * NANOS_PER_MINUTE
        + i128::from(s) * NANOS_PER_SECOND
        + i128::from(n);
    let of_day = (of_day + nanos.rem_euclid(NANOS_PER_DAY)).rem_euclid(NANOS_PER_DAY);
    time::Time::from_hms_nano(
        (of_day / NANOS_PER_HOUR) as u8,
        (of_day % NANOS_PER_HOUR / NANOS_PER_MINUTE) as u8,
        (of_day % NANOS_PER_MINUTE / NANOS_PER_SECOND) as u8,
        (of_day % NANOS_PER_SECOND) as u32,
    )
    .expect("a time of day in range")
}

/// The interval as a literal: `INTERVAL '-1-2' YEAR TO MONTH`,
/// `INTERVAL '+41 15:59:59.5' DAY TO SECOND(1)`. A leading field of more than two digits is
/// written with its precision (`YEAR(3)`, `DAY(3)`), as SQL's default precision is 2. The text
/// parses back to the interval when its leading field has at most 9 digits, as every interval
/// literal's has; a larger one (made from Ion or with [`Interval::from_months`] or
/// [`Interval::from_nanos`]) is written with a precision above 9, which no literal takes.
impl Display for Interval {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let sign = if self.is_negative() { '-' } else { '+' };
        let precision = |n: u128| {
            let digits = n.max(1).ilog10() + 1;
            if digits > 2 {
                format!("({digits})")
            } else {
                String::new()
            }
        };
        match self.kind() {
            IntervalKind::YearMonth => write!(
                f,
                "INTERVAL '{sign}{}-{}' YEAR{} TO MONTH",
                self.years(),
                self.months(),
                precision(u128::from(self.years()))
            ),
            IntervalKind::DayTime => {
                let (fraction, digits) = match self.nanos() {
                    0 => (String::new(), 0),
                    n => {
                        let text = format!("{n:09}");
                        let text = text.trim_end_matches('0');
                        (format!(".{text}"), text.len())
                    }
                };
                write!(
                    f,
                    "INTERVAL '{sign}{} {:02}:{:02}:{:02}{fraction}' DAY{} TO SECOND({digits})",
                    self.days(),
                    self.hours(),
                    self.minutes(),
                    self.seconds(),
                    precision(u128::from(self.days()))
                )
            }
        }
    }
}

impl Debug for Interval {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        Display::fmt(self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU8;
    use time::macros::{date, datetime, offset, time};

    /// The local parts of a zoned datetime, which `==` does not compare: the date (for a
    /// timestamp), the time and the offset. `None` for any other value.
    fn zoned_parts(
        dt: Option<DateTime>,
    ) -> Option<(Option<time::Date>, time::Time, time::UtcOffset)> {
        match dt {
            Some(DateTime::TimeWithTz(t, o)) => Some((None, t, o)),
            Some(DateTime::TimestampWithTz(ts)) => Some((Some(ts.date()), ts.time(), ts.offset())),
            _ => None,
        }
    }

    fn day_time(days: i128, h: i128, m: i128, s: i128, n: i128) -> Interval {
        Interval::from_nanos(
            days * NANOS_PER_DAY
                + h * NANOS_PER_HOUR
                + m * NANOS_PER_MINUTE
                + s * NANOS_PER_SECOND
                + n,
        )
        .expect("in range")
    }

    #[cfg(feature = "serde")]
    #[test]
    fn deserialized_intervals_are_checked() {
        let too_many = Repr::DayTime {
            seconds: 0,
            nanos: 1_000_000_000,
        };
        assert!(Interval::try_from(too_many).is_err());
        let fine = Repr::DayTime {
            seconds: -1,
            nanos: 999_999_999,
        };
        assert_eq!(
            Interval::try_from(fine),
            Ok(Interval::from_nanos(-1).unwrap())
        );
        assert!(Interval::try_from(Repr::YearMonth { months: -5 }).is_ok());
    }

    #[test]
    fn intervals_add() {
        let month = Interval::from_months(1);
        let day = day_time(1, 0, 0, 0, 0);
        assert_eq!(month.checked_add(&month), Some(Interval::from_months(2)));
        assert_eq!(month.checked_add(&day), None);
        assert_eq!(Interval::from_months(i64::MAX).checked_add(&month), None);
        let most = Interval::from_nanos(i128::from(i64::MAX) * NANOS_PER_SECOND).unwrap();
        assert_eq!(most.checked_add(&day), None);
    }

    #[test]
    fn sixteen_bytes() {
        assert_eq!(std::mem::size_of::<Interval>(), 16);
        assert_eq!(std::mem::align_of::<Interval>(), 8);
    }

    #[test]
    fn nanos_round_trip() {
        for n in [
            0,
            1,
            -1,
            -1_000_000_000,
            -1_500_000_000,
            999_999_999,
            i128::from(i64::MAX),
        ] {
            assert_eq!(
                Interval::from_nanos(n).unwrap().total_nanos(),
                Some(n),
                "{n}"
            );
        }
        let max = i128::from(i64::MAX) * NANOS_PER_SECOND + NANOS_PER_SECOND - 1;
        assert!(Interval::from_nanos(max).is_some());
        assert!(Interval::from_nanos(max + 1).is_none());
        assert!(Interval::from_nanos(i128::MIN).is_none());
        // Ordered by amount across the whole-second boundary.
        assert!(Interval::from_nanos(-1).unwrap() < Interval::from_nanos(0).unwrap());
        assert!(
            Interval::from_nanos(-1_000_000_001).unwrap()
                < Interval::from_nanos(-999_999_999).unwrap()
        );
    }

    #[test]
    fn fields_are_the_normalized_magnitude() {
        let i = Interval::from_months(-1203);
        assert!(i.is_negative());
        assert_eq!((i.years(), i.months()), (100, 3));
        assert_eq!(i.days(), 0);

        let i = day_time(-41, -15, -59, -59, -123_456_789);
        assert_eq!(
            (i.days(), i.hours(), i.minutes(), i.seconds(), i.nanos()),
            (41, 15, 59, 59, 123_456_789)
        );
        assert_eq!((i.years(), i.months()), (0, 0));
        assert_eq!(i.kind(), IntervalKind::DayTime);
    }

    #[test]
    fn equality_is_by_amount() {
        assert_eq!(Interval::from_months(12), Interval::from_months(12));
        assert_ne!(Interval::from_months(0), day_time(0, 0, 0, 0, 0));
        assert_eq!(day_time(1, 0, 0, 0, 0), day_time(0, 24, 0, 0, 0));
    }

    #[test]
    fn compare_only_within_a_kind() {
        let one_day = day_time(1, 0, 0, 0, 0);
        let two_hours = day_time(0, 2, 0, 0, 0);
        assert_eq!(one_day.compare(&two_hours), Some(Ordering::Greater));
        assert_eq!(
            Interval::from_months(-1).compare(&Interval::from_months(1)),
            Some(Ordering::Less)
        );
        assert_eq!(one_day.compare(&Interval::from_months(1)), None);
        // The total order puts year-month intervals first.
        assert!(Interval::from_months(i64::MAX) < day_time(-999_999_999, 0, 0, 0, 0));
    }

    #[test]
    fn neg() {
        assert_eq!(
            Interval::from_months(3).checked_neg(),
            Some(Interval::from_months(-3))
        );
        assert_eq!(Interval::from_months(i64::MIN).checked_neg(), None);
    }

    #[test]
    fn display_parses_back_as_written() {
        assert_eq!(
            Interval::from_months(14).to_string(),
            "INTERVAL '+1-2' YEAR TO MONTH"
        );
        assert_eq!(
            Interval::from_months(-1203).to_string(),
            "INTERVAL '-100-3' YEAR(3) TO MONTH"
        );
        assert_eq!(
            day_time(0, 0, 0, 0, 0).to_string(),
            "INTERVAL '+0 00:00:00' DAY TO SECOND(0)"
        );
        assert_eq!(
            day_time(-999, -23, -59, -59, -500_000_000).to_string(),
            "INTERVAL '-999 23:59:59.5' DAY(3) TO SECOND(1)"
        );
        assert_eq!(
            format!("{:?}", day_time(1, 2, 3, 4, 123_456_789)),
            "INTERVAL '+1 02:03:04.123456789' DAY TO SECOND(9)"
        );
    }

    #[test]
    fn date_plus_months_keeps_the_day() {
        let d = |y, m, day| DateTime::from_ymd(y, NonZeroU8::new(m).unwrap(), day);
        let add = |i: Interval, dt: DateTime| i.add_to(&dt);
        assert_eq!(add(Interval::from_months(1), d(2023, 1, 31)), None);
        assert_eq!(add(Interval::from_months(1), d(2023, 1, 29)), None);
        assert_eq!(
            add(Interval::from_months(1), d(2024, 1, 29)),
            Some(d(2024, 2, 29))
        );
        assert_eq!(add(Interval::from_months(1), d(9999, 12, 1)), None);
        assert_eq!(add(Interval::from_months(-1), d(1, 1, 1)), None);
        assert_eq!(add(day_time(-1, 0, 0, 0, 0), d(1, 1, 1)), None);
        assert_eq!(
            add(Interval::from_months(12), d(2023, 1, 1)),
            Some(d(2024, 1, 1))
        );
        assert_eq!(
            add(Interval::from_months(-13), d(2023, 1, 15)),
            Some(d(2021, 12, 15))
        );
        assert_eq!(add(Interval::from_months(i64::MAX), d(2023, 1, 1)), None);
    }

    #[test]
    fn date_plus_day_time_adds_whole_days() {
        let date = DateTime::Date(date!(2023 - 01 - 31));
        assert_eq!(
            day_time(-30, 0, 0, 0, 0).add_to(&date),
            Some(DateTime::Date(date!(2023 - 01 - 01)))
        );
        assert_eq!(
            day_time(1, 12, 0, 0, 0).add_to(&date),
            Some(DateTime::Date(date!(2023 - 02 - 01)))
        );
        assert_eq!(
            day_time(-1, -12, 0, 0, 0).add_to(&date),
            Some(DateTime::Date(date!(2023 - 01 - 30)))
        );
        assert_eq!(day_time(0, 23, 0, 0, 0).add_to(&date), Some(date.clone()));
        assert_eq!(
            Interval::from_nanos(i128::from(i64::MAX) * NANOS_PER_SECOND)
                .unwrap()
                .add_to(&date),
            None
        );
        assert_eq!(day_time(999_999_999, 0, 0, 0, 0).add_to(&date), None);
    }

    #[test]
    fn time_wraps_and_takes_no_months() {
        let t = DateTime::Time(time!(23:00));
        assert_eq!(
            day_time(0, 2, 0, 0, 0).add_to(&t),
            Some(DateTime::Time(time!(01:00)))
        );
        assert_eq!(
            day_time(-3, -1, 0, 0, 0).add_to(&t),
            Some(DateTime::Time(time!(22:00)))
        );
        let tz = DateTime::TimeWithTz(time!(00:30), offset!(+2));
        assert_eq!(
            zoned_parts(day_time(0, 0, -45, 0, 0).add_to(&tz)),
            Some((None, time!(23:45), offset!(+2)))
        );
        assert_eq!(Interval::from_months(1).add_to(&t), None);
    }

    #[test]
    fn timestamps_keep_their_offset() {
        let ts = DateTime::Timestamp(datetime!(2023-01-31 10:00));
        assert_eq!(Interval::from_months(1).add_to(&ts), None);
        assert_eq!(
            Interval::from_months(2).add_to(&ts),
            Some(DateTime::Timestamp(datetime!(2023-03-31 10:00)))
        );
        assert_eq!(
            day_time(0, 15, 0, 0, 1).add_to(&ts),
            Some(DateTime::Timestamp(
                datetime!(2023-02-01 01:00:00.000_000_001)
            ))
        );
        let tz = DateTime::TimestampWithTz(datetime!(2023-01-31 23:00 -5));
        let zoned = |ts| zoned_parts(Some(DateTime::TimestampWithTz(ts)));
        assert_eq!(
            zoned_parts(day_time(0, 2, 0, 0, 0).add_to(&tz)),
            zoned(datetime!(2023-02-01 01:00 -5))
        );
        assert_eq!(
            zoned_parts(Interval::from_months(-1).add_to(&tz)),
            zoned(datetime!(2022-12-31 23:00 -5))
        );
    }
}
