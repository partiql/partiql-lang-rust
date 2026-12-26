//! Datetimes read from text.

use crate::DateTime;
use partiql_json_item::{parse_date, parse_time, parse_timestamp};
use std::num::NonZeroU8;

pub use partiql_json_item::TextForm;

impl DateTime {
    /// The DATE that `text`, `YYYY-MM-DD`, is (EXPERIMENTAL). The years are 0 to 9999, and 1 to
    /// 9999 in a cast.
    #[must_use]
    pub fn parse_date(text: &str, form: TextForm) -> Option<DateTime> {
        let date = parse_date(text, form)?;
        let month = NonZeroU8::new(date.month)?;
        Some(DateTime::from_ymd(date.year.into(), month, date.day))
    }

    /// The TIME that `text`, `hh:mm:ss[.f][(+|-)hh:mm]`, is (EXPERIMENTAL). It has a time zone if
    /// the text has an offset, at most 18 hours. The digits of `f` after the ninth are dropped.
    #[must_use]
    pub fn parse_time(text: &str, form: TextForm) -> Option<DateTime> {
        let (t, offset) = parse_time(text, form)?;
        Some(match offset {
            None => DateTime::from_hms_nano(t.hour, t.minute, t.second, t.nanosecond),
            Some(minutes) => DateTime::from_hms_nano_tz(
                t.hour,
                t.minute,
                t.second,
                t.nanosecond,
                Some(i8::try_from(minutes / 60).ok()?),
                Some(i8::try_from(minutes % 60).ok()?),
            ),
        })
    }

    /// The TIMESTAMP that `text`, a date, a space and a time, is (EXPERIMENTAL). See
    /// [`DateTime::parse_date`] and [`DateTime::parse_time`].
    #[must_use]
    pub fn parse_timestamp(text: &str, form: TextForm) -> Option<DateTime> {
        let (date, t, offset) = parse_timestamp(text, form)?;
        Some(DateTime::from_ymdhms_nano_offset_minutes(
            date.year.into(),
            NonZeroU8::new(date.month)?,
            date.day,
            t.hour,
            t.minute,
            t.second,
            t.nanosecond,
            offset.map(Into::into),
        ))
    }
}
