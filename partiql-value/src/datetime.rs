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
/// Equality, hashing and ordering are `PartiQL`'s comparison of datetimes, see [`DateTime::key`].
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

const NANOS_PER_SECOND: i64 = 1_000_000_000;
const SECONDS_PER_DAY: i64 = 86_400;
const NANOS_PER_DAY: i64 = SECONDS_PER_DAY * NANOS_PER_SECOND;

/// What a datetime is in a comparison. Two datetimes are equal exactly when their keys are, and
/// ordered as them. See [`DateTime::key`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DateTimeKey {
    /// The nanoseconds since midnight UTC of a TIME.
    TimeOfDay(i64),
    /// The seconds since the start of 1970 UTC of a DATE or a TIMESTAMP, and the nanoseconds after them.
    Instant(i64, u32),
}

impl Hash for DateTimeKey {
    /// One number for either: equal keys give the same, and unequal ones rarely do.
    fn hash<H: Hasher>(&self, state: &mut H) {
        let nanos = match *self {
            DateTimeKey::TimeOfDay(nanos) => nanos,
            DateTimeKey::Instant(seconds, nanos) => seconds
                .wrapping_mul(NANOS_PER_SECOND)
                .wrapping_add(i64::from(nanos)),
        };
        state.write_i64(nanos);
    }
}

impl DateTime {
    /// The one rule of how datetimes compare: `=`, `<`, DISTINCT, GROUP BY, joins, MIN and the keys
    /// of a property graph all use it. ORDER BY sorts by kind first ([`DateTime::sort_cmp`]).
    ///
    /// - A DATE and a TIMESTAMP are instants, a DATE the one of its midnight. SQL has no comparison of the two, so
    ///   this is the one of partiql-lang-kotlin 1.9.0.
    /// - A TIME is a time of day. It never equals an instant, has no `<` with one, and sorts before it.
    /// - A value without a time zone is in UTC. SQL:2023 part 2, 4.7.3 takes the time zone of the session, and there
    ///   is none here.
    /// - A `TIME WITH TIME ZONE` wraps at midnight, so `23:30:00-02:00` equals `01:30:00+00:00`, as the UTC part of
    ///   one in SQL. partiql-lang-kotlin does not wrap.
    pub(crate) fn key(&self) -> DateTimeKey {
        match self {
            DateTime::Date(d) => DateTimeKey::Instant(days(*d) * SECONDS_PER_DAY, 0),
            DateTime::Time(t) => DateTimeKey::TimeOfDay(nanos_of_day(*t)),
            DateTime::TimeWithTz(t, offset) => DateTimeKey::TimeOfDay(utc_nanos(*t, *offset)),
            DateTime::Timestamp(ts) => instant(ts.date(), ts.time(), UtcOffset::UTC),
            DateTime::TimestampWithTz(ts) => instant(ts.date(), ts.time(), ts.offset()),
        }
    }

    /// The order of `<` (EXPERIMENTAL): that of [`Ord`], and none for a TIME and a DATE or TIMESTAMP.
    #[inline]
    #[must_use]
    pub fn compare(&self, other: &DateTime) -> Option<Ordering> {
        let is_time = |d| matches!(d, &DateTime::Time(_) | &DateTime::TimeWithTz(..));
        let comparable = std::mem::discriminant(self) == std::mem::discriminant(other)
            || is_time(self) == is_time(other);
        comparable.then(|| self.cmp(other))
    }

    /// The order of ORDER BY: dates, then times, then timestamps, each in the order of their keys. It
    /// is the one of partiql-tests, where partiql-lang-kotlin 1.9.0 puts a date among the timestamps. So a DATE sorts
    /// before a TIMESTAMP that it equals.
    pub(crate) fn sort_cmp(&self, other: &DateTime) -> Ordering {
        let kind = |d: &DateTime| match d {
            DateTime::Date(_) => 0,
            DateTime::Time(_) | DateTime::TimeWithTz(..) => 1,
            DateTime::Timestamp(_) | DateTime::TimestampWithTz(_) => 2,
        };
        kind(self).cmp(&kind(other)).then_with(|| self.cmp(other))
    }
}

fn nanos_of_day(time: time::Time) -> i64 {
    let (h, m, s, nanos) = time.as_hms_nano();
    let seconds = (i64::from(h) * 60 + i64::from(m)) * 60 + i64::from(s);
    seconds * NANOS_PER_SECOND + i64::from(nanos)
}

/// The nanoseconds from midnight UTC of the local day: before 0 or past a day for one on another day in UTC.
fn offset_nanos(time: time::Time, offset: UtcOffset) -> i64 {
    nanos_of_day(time) - i64::from(offset.whole_seconds()) * NANOS_PER_SECOND
}

fn utc_nanos(time: time::Time, offset: UtcOffset) -> i64 {
    offset_nanos(time, offset).rem_euclid(NANOS_PER_DAY)
}

/// The days from the start of 1970 to `date`.
fn days(date: time::Date) -> i64 {
    i64::from(date.to_julian_day()) - i64::from(time::macros::date!(1970 - 01 - 01).to_julian_day())
}

/// The instant of a local `date` and `time`. No date the type holds overflows here.
fn instant(date: time::Date, time: time::Time, offset: UtcOffset) -> DateTimeKey {
    let (h, m, s, nanos) = time.as_hms_nano();
    let seconds = (i64::from(h) * 60 + i64::from(m)) * 60 + i64::from(s);
    let offset = i64::from(offset.whole_seconds());
    DateTimeKey::Instant(days(date) * SECONDS_PER_DAY + seconds - offset, nanos)
}

/// The order of two datetimes of different kinds. Out of line, so that comparing two of one kind stays small.
#[inline(never)]
fn key_cmp(l: &DateTime, r: &DateTime) -> Ordering {
    l.key().cmp(&r.key())
}

impl PartialEq for DateTime {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            // As the keys, with less work
            (DateTime::Date(l), DateTime::Date(r)) => l == r,
            (DateTime::Time(l), DateTime::Time(r)) => l == r,
            (DateTime::TimeWithTz(l, lo), DateTime::TimeWithTz(r, ro)) => {
                (offset_nanos(*l, *lo) - offset_nanos(*r, *ro)) % NANOS_PER_DAY == 0
            }
            (DateTime::Timestamp(l), DateTime::Timestamp(r)) => l == r,
            (DateTime::TimestampWithTz(l), DateTime::TimestampWithTz(r)) => l == r,
            _ => key_cmp(self, other).is_eq(),
        }
    }
}

impl Eq for DateTime {}

impl Hash for DateTime {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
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

/// By instant, a value without a time zone in UTC, so a DATE is equal to a TIMESTAMP of its midnight. A TIME is before
/// every DATE and TIMESTAMP. `==` and the hash agree with it.
impl Ord for DateTime {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            // As the keys, with less work
            (DateTime::Date(l), DateTime::Date(r)) => l.cmp(r),
            (DateTime::Time(l), DateTime::Time(r)) => l.cmp(r),
            (DateTime::TimeWithTz(l, lo), DateTime::TimeWithTz(r, ro)) => {
                utc_nanos(*l, *lo).cmp(&utc_nanos(*r, *ro))
            }
            (DateTime::Timestamp(l), DateTime::Timestamp(r)) => l.cmp(r),
            (DateTime::TimestampWithTz(l), DateTime::TimestampWithTz(r)) => l.cmp(r),
            _ => key_cmp(self, other),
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
    fn a_time_without_a_time_zone_is_in_utc() {
        assert_eq!(DateTime::from_hms(9, 0, 0), tz(9, 0, 0));
        assert_eq!(hash_of(&DateTime::from_hms(9, 0, 0)), hash_of(&tz(9, 0, 0)));
        assert!(DateTime::from_hms(9, 0, 0) < tz(9, 1, 0));
    }

    /// The shorter paths of `==`, `<` and `cmp` for two of one kind give what the keys do.
    #[test]
    fn values_compare_and_hash_as_their_keys() {
        let mut values = vec![];
        for (day, hour, nano) in [(1, 0, 0), (1, 23, 5), (2, 0, 0), (2, 1, 0)] {
            let date = time::Date::from_calendar_date(1969, time::Month::December, 30 + day % 2)
                .expect("a date");
            let time = time::Time::from_hms_nano(hour, 30, 0, nano).expect("a time");
            values.extend([DateTime::Date(date), DateTime::Time(time)]);
            values.push(DateTime::Timestamp(date.with_time(time)));
            // An offset of the type can be more than a day
            for hours in [-25, -1, 0, 1, 23, 25] {
                let offset = UtcOffset::from_hms(hours, 0, 0).expect("an offset");
                values.push(DateTime::TimeWithTz(time, offset));
                let zoned = date.with_time(time).assume_offset(offset);
                values.push(DateTime::TimestampWithTz(zoned));
            }
        }
        for (a, b) in values
            .iter()
            .flat_map(|a| values.iter().map(move |b| (a, b)))
        {
            let (ka, kb) = (a.key(), b.key());
            assert_eq!(a == b, ka == kb, "{a:?} = {b:?}");
            assert_eq!(a.cmp(b), ka.cmp(&kb), "{a:?} cmp {b:?}");
            assert!(
                a != b || hash_of(a) == hash_of(b),
                "hash of {a:?} and {b:?}"
            );
            let same_type = matches!(
                (ka, kb),
                (DateTimeKey::TimeOfDay(_), DateTimeKey::TimeOfDay(_))
                    | (DateTimeKey::Instant(..), DateTimeKey::Instant(..))
            );
            assert_eq!(
                a.compare(b),
                same_type.then(|| ka.cmp(&kb)),
                "{a:?} < {b:?}"
            );
        }
    }

    /// The first and last instants that the type holds, with the offsets that move them furthest out.
    #[test]
    fn keys_of_the_first_and_last_instants_are_exact() {
        let offset = |hours| UtcOffset::from_hms(hours, 0, 0).expect("an offset");
        let first = time::PrimitiveDateTime::MIN;
        let last = time::PrimitiveDateTime::MAX;
        for (ts, offset) in [(first, offset(25)), (last, offset(-25))] {
            let plain = DateTime::Timestamp(ts);
            let zoned = DateTime::TimestampWithTz(ts.assume_offset(offset));
            assert_eq!(plain, DateTime::TimestampWithTz(ts.assume_utc()));
            assert_eq!(
                plain.cmp(&zoned),
                if ts == first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            );
            assert_ne!(hash_of(&plain), hash_of(&zoned));
            let day = DateTime::Date(ts.date());
            assert_eq!(day == plain, ts == first);
        }
    }
}
