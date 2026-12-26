use partiql_json_item::ClockDate;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fmt::{Debug, Formatter};
use std::hash::{Hash, Hasher};
use std::num::NonZeroU8;
use time::UtcOffset;

/// A datetime value.
///
/// Equality, hashing and ordering follow `PartiQL`'s comparison of datetimes: a
/// `TIME WITH TIME ZONE` compares by its time of day in UTC, so `10:00:00+01:00` equals
/// `09:00:00+00:00`. A time of day wraps at midnight, so `23:30:00-02:00` equals
/// `01:30:00+00:00`. A `TIMESTAMP WITH TIME ZONE` compares by its instant.
///
/// The wraparound follows SQL, where the UTC part of a `TIME WITH TIME ZONE` is taken modulo
/// 24 hours, and the `PartiQL` datetime RFC draft, which gives `TIME '17:00:00-07:00' =
/// TIME '00:00:00+00:00'` as `TRUE`. partiql-lang-kotlin does not wrap, so there that
/// comparison is `false`.
#[derive(Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum DateTime {
    Date(time::Date),
    Time(time::Time),
    TimeWithTz(time::Time, time::UtcOffset),
    Timestamp(time::PrimitiveDateTime),
    TimestampWithTz(time::OffsetDateTime),
}

/// Today's date in UTC by this clock, for a TIME that `JSON_VALUE ... RETURNING TIMESTAMP` casts (EXPERIMENTAL).
/// A TIMESTAMP WITH TIME ZONE is converted with `checked_to_offset`, so a clock at the edge of the supported range
/// is [`ClockDate::OutOfRange`], not a panic. A TIME has no date.
impl From<&DateTime> for ClockDate {
    fn from(now: &DateTime) -> Self {
        let date = match now {
            DateTime::TimestampWithTz(ts) => match ts.checked_to_offset(UtcOffset::UTC) {
                Some(utc) => utc.date(),
                None => return ClockDate::OutOfRange,
            },
            DateTime::Timestamp(ts) => ts.date(),
            DateTime::Date(d) => *d,
            _ => return ClockDate::NoDate,
        };
        ClockDate::Date {
            year: date.year(),
            month: u8::from(date.month()),
            day: date.day(),
        }
    }
}

impl DateTime {
    #[must_use]
    pub fn from_system_now_utc() -> Self {
        #[allow(clippy::disallowed_methods, reason = "its own uses are checked")]
        DateTime::TimestampWithTz(time::OffsetDateTime::now_utc())
    }

    #[must_use]
    pub fn from_hms(hour: u8, minute: u8, second: u8) -> Self {
        DateTime::Time(time::Time::from_hms(hour, minute, second).expect("valid time value"))
    }

    #[must_use]
    pub fn from_hms_nano(hour: u8, minute: u8, second: u8, nanosecond: u32) -> Self {
        Self::from_hms_nano_offset(hour, minute, second, nanosecond, None)
    }

    #[must_use]
    pub fn from_hms_nano_tz(
        hour: u8,
        minute: u8,
        second: u8,
        nanosecond: u32,
        tz_hours: Option<i8>,
        tz_minutes: Option<i8>,
    ) -> Self {
        let offset = match (tz_hours, tz_minutes) {
            (Some(h), Some(m)) => Some(UtcOffset::from_hms(h, m, 0).expect("valid offset")),
            (None, Some(m)) => Some(UtcOffset::from_hms(0, m, 0).expect("valid offset")),
            (Some(h), None) => Some(UtcOffset::from_hms(h, 0, 0).expect("valid offset")),
            _ => None,
        };

        Self::from_hms_nano_offset(hour, minute, second, nanosecond, offset)
    }

    #[must_use]
    pub fn from_ymd(year: i32, month: NonZeroU8, day: u8) -> Self {
        let month: time::Month = month.get().try_into().expect("valid month");
        let date = time::Date::from_calendar_date(year, month, day).expect("valid ymd");
        DateTime::Date(date)
    }

    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn from_ymdhms_nano_offset_minutes(
        year: i32,
        month: NonZeroU8,
        day: u8,
        hour: u8,
        minute: u8,
        second: u8,
        nanosecond: u32,
        offset: Option<i32>,
    ) -> Self {
        let month: time::Month = month.get().try_into().expect("valid month");
        let date = time::Date::from_calendar_date(year, month, day).expect("valid ymd");
        let time = time_from_hms_nano(hour, minute, second, nanosecond);
        match offset {
            None => DateTime::Timestamp(date.with_time(time)),
            Some(o) => {
                let offset = UtcOffset::from_whole_seconds(o * 60).expect("offset in range");
                let date = date.with_time(time).assume_offset(offset);
                DateTime::TimestampWithTz(date)
            }
        }
    }

    fn from_hms_nano_offset(
        hour: u8,
        minute: u8,
        second: u8,
        nanosecond: u32,
        offset: Option<UtcOffset>,
    ) -> Self {
        let time = time_from_hms_nano(hour, minute, second, nanosecond);
        match offset {
            Some(offset) => DateTime::TimeWithTz(time, offset),
            None => DateTime::Time(time),
        }
    }
}

const NANOS_PER_DAY: i64 = 86_400_000_000_000;

/// The nanoseconds since midnight UTC of a `TIME WITH TIME ZONE` with local time `time` and
/// offset `offset`, wrapped into one day: `23:30:00-02:00` is `01:30:00` UTC.
fn utc_nanos(time: &time::Time, offset: &UtcOffset) -> i64 {
    let (h, m, s, n) = time.as_hms_nano();
    let local =
        ((i64::from(h) * 60 + i64::from(m)) * 60 + i64::from(s)) * 1_000_000_000 + i64::from(n);
    (local - i64::from(offset.whole_seconds()) * 1_000_000_000).rem_euclid(NANOS_PER_DAY)
}

impl PartialEq for DateTime {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (DateTime::Date(l), DateTime::Date(r)) => l == r,
            (DateTime::Time(l), DateTime::Time(r)) => l == r,
            (DateTime::TimeWithTz(l, lo), DateTime::TimeWithTz(r, ro)) => {
                utc_nanos(l, lo) == utc_nanos(r, ro)
            }
            (DateTime::Timestamp(l), DateTime::Timestamp(r)) => l == r,
            (DateTime::TimestampWithTz(l), DateTime::TimestampWithTz(r)) => l == r,
            _ => false,
        }
    }
}

impl Eq for DateTime {}

impl Hash for DateTime {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            DateTime::Date(d) => d.hash(state),
            DateTime::Time(t) => t.hash(state),
            DateTime::TimeWithTz(t, o) => utc_nanos(t, o).hash(state),
            DateTime::Timestamp(ts) => ts.hash(state),
            // `OffsetDateTime` hashes by its instant, as it compares.
            DateTime::TimestampWithTz(ts) => ts.hash(state),
        }
    }
}

fn time_from_hms_nano(hour: u8, minute: u8, second: u8, nanosecond: u32) -> time::Time {
    time::Time::from_hms_nano(hour, minute, second, nanosecond).expect("valid time value")
}

impl Debug for DateTime {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            DateTime::Date(d) => {
                write!(f, "DATE '{d:?}'")
            }
            DateTime::Time(t) => {
                write!(f, "TIME '{t:?}'")
            }
            DateTime::TimeWithTz(t, tz) => {
                write!(f, "TIME WITH TIME ZONE '{t:?} {tz:?}'")
            }
            DateTime::Timestamp(dt) => {
                write!(f, "TIMESTAMP '{dt:?}'")
            }
            DateTime::TimestampWithTz(dt) => {
                write!(f, "TIMESTAMP WITH TIME ZONE '{dt:?}'")
            }
        }
    }
}

impl PartialOrd for DateTime {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DateTime {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (DateTime::Date(l), DateTime::Date(r)) => l.cmp(r),
            (DateTime::Date(_), _) => Ordering::Less,
            (_, DateTime::Date(_)) => Ordering::Greater,

            (DateTime::Time(l), DateTime::Time(r)) => l.cmp(r),
            (DateTime::Time(_), _) => Ordering::Less,
            (_, DateTime::Time(_)) => Ordering::Greater,

            (DateTime::TimeWithTz(l, lo), DateTime::TimeWithTz(r, ro)) => {
                utc_nanos(l, lo).cmp(&utc_nanos(r, ro))
            }
            (DateTime::TimeWithTz(_, _), _) => Ordering::Less,
            (_, DateTime::TimeWithTz(_, _)) => Ordering::Greater,

            (DateTime::Timestamp(l), DateTime::Timestamp(r)) => l.cmp(r),
            (DateTime::Timestamp(_), _) => Ordering::Less,
            (_, DateTime::Timestamp(_)) => Ordering::Greater,

            (DateTime::TimestampWithTz(l), DateTime::TimestampWithTz(r)) => l.cmp(r),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::hash_map::DefaultHasher;

    // A clock's date in UTC: converted with `checked_to_offset`, so the edge of the range is not a panic.
    #[test]
    fn clock_dates() {
        let month = |m| NonZeroU8::new(m).expect("a month");
        let zoned = |y, m, d, h, offset| {
            DateTime::from_ymdhms_nano_offset_minutes(y, month(m), d, h, 30, 0, 0, Some(offset))
        };
        assert_eq!(
            ClockDate::from(&zoned(2024, 3, 15, 23, -120)),
            ClockDate::Date {
                year: 2024,
                month: 3,
                day: 16
            }
        );
        assert_eq!(
            ClockDate::from(&zoned(9999, 12, 31, 23, -60)),
            ClockDate::OutOfRange
        );
        assert_eq!(
            ClockDate::from(&DateTime::from_hms(1, 2, 3)),
            ClockDate::NoDate
        );
        assert_eq!(
            ClockDate::from(&DateTime::from_ymd(2000, month(1), 2)),
            ClockDate::Date {
                year: 2000,
                month: 1,
                day: 2
            }
        );
    }

    fn hash_of(d: &DateTime) -> u64 {
        let mut h = DefaultHasher::new();
        d.hash(&mut h);
        h.finish()
    }

    fn tz(hour: u8, minute: u8, offset_hours: i8) -> DateTime {
        DateTime::from_hms_nano_tz(hour, minute, 0, 0, Some(offset_hours), None)
    }

    #[track_caller]
    fn assert_same(a: &DateTime, b: &DateTime) {
        assert_eq!(a, b);
        assert_eq!(a.cmp(b), Ordering::Equal);
        assert_eq!(hash_of(a), hash_of(b), "{a:?} and {b:?} hash differently");
    }

    #[test]
    fn time_with_tz_compares_in_utc() {
        // `10:00+01:00` is `09:00Z`.
        assert_same(&tz(10, 0, 1), &tz(9, 0, 0));
        assert_ne!(tz(10, 0, 1), tz(10, 0, 0));
        assert_eq!(tz(10, 0, 1).cmp(&tz(10, 30, 0)), Ordering::Less);
        assert_eq!(tz(10, 0, 1).cmp(&tz(11, 0, 0)), Ordering::Less);
        assert_eq!(tz(10, 0, 1).cmp(&tz(8, 30, 0)), Ordering::Greater);
    }

    #[test]
    fn time_with_tz_wraps_at_midnight() {
        // `23:30-02:00` is `01:30Z` on the next day, and `00:30+02:00` is `22:30Z` the day before.
        assert_same(&tz(23, 30, -2), &tz(1, 30, 0));
        assert_same(&tz(0, 30, 2), &tz(22, 30, 0));
        assert_same(&tz(17, 0, -7), &tz(0, 0, 0));
        assert_eq!(tz(23, 30, -2).cmp(&tz(23, 0, 0)), Ordering::Less);
        assert_eq!(tz(0, 30, 2).cmp(&tz(1, 0, 0)), Ordering::Greater);
    }

    #[test]
    fn other_kinds_are_unchanged() {
        assert_ne!(DateTime::from_hms(9, 0, 0), tz(9, 0, 0));
        assert_eq!(
            DateTime::from_hms(9, 0, 0).cmp(&tz(9, 0, 0)),
            Ordering::Less
        );
    }
}
