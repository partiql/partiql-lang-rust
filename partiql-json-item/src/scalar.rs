use std::hash::{Hash, Hasher};
use std::str::from_utf8;

use crate::tape::*;
use crate::validate::check_scalar;
use crate::{MAX_OFFSET_MINUTES, MAX_YEAR, MIN_YEAR};

/// The kind of an SQL/JSON item, in the order of PLK's `JsonKind` (`partiql-spi/src/main/java/org/partiql/spi/value/JsonKind.java:16-32`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum JsonKind {
    /// SQL/JSON null. It is a value, not SQL NULL.
    Null,
    /// A scalar of one of the types in [`JsonScalar`].
    Scalar,
    /// An array of items.
    Array,
    /// An object of members. A member is a key and an item.
    Object,
}

/// What a query clock gives for today's date in UTC, for a TIME that `JSON_VALUE ... RETURNING TIMESTAMP` casts.
/// `partiql-value` converts its datetimes into one, so both engines read their clock the same way, and
/// `partiql_json::ops::today_utc` turns it into a [`JsonDate`]. EXPERIMENTAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ClockDate {
    /// The clock's date in UTC.
    Date { year: i32, month: u8, day: u8 },
    /// The clock holds no date, such as a TIME.
    NoDate,
    /// The clock's date in UTC is outside the range the clock's datetime type holds.
    OutOfRange,
}

/// A date in the proleptic Gregorian calendar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JsonDate {
    /// From [`MIN_YEAR`] to [`MAX_YEAR`].
    pub year: i16,
    /// From 1 to 12.
    pub month: u8,
    /// From 1 to the length of the month.
    pub day: u8,
}

/// A time of day, at nanosecond precision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JsonTime {
    /// From 0 to 23.
    pub hour: u8,
    /// From 0 to 59.
    pub minute: u8,
    /// From 0 to 59. There is no leap second, as in PLK's `LocalTime`.
    pub second: u8,
    /// From 0 to 999,999,999.
    pub nanosecond: u32,
}

/// An exact number: an unscaled value, a scale and a declared precision. The value is the unscaled value times
/// 10 to the power of minus the scale.
///
/// The precision is PLK's declared precision, `p` in DECIMAL(p,s). It is at least the number of digits of the
/// unscaled value, where zero has one digit. It is not part of the value: two decimals that differ only in
/// precision are `==` and hash alike, as two items holding them are.
///
/// A precision may be below the scale: PLK types the JSON text `0.05` as DECIMAL(1,2)
/// (`JsonTextParser.kt:99`). Only an item makes a `JsonDecimal`, so its values are always canonical.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum JsonDecimal<'a> {
    /// At most 38 digits.
    #[non_exhaustive]
    Small {
        mantissa: i128,
        scale: u16,
        precision: u16,
    },
    /// From 39 to [`MAX_DECIMAL_DIGITS`](crate::MAX_DECIMAL_DIGITS) digits, as ASCII with no leading zero.
    #[non_exhaustive]
    Exact {
        negative: bool,
        digits: &'a str,
        scale: u16,
        precision: u16,
    },
}

impl PartialEq for JsonDecimal<'_> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                JsonDecimal::Small {
                    mantissa: m1,
                    scale: s1,
                    ..
                },
                JsonDecimal::Small {
                    mantissa: m2,
                    scale: s2,
                    ..
                },
            ) => m1 == m2 && s1 == s2,
            (
                JsonDecimal::Exact {
                    negative: n1,
                    digits: d1,
                    scale: s1,
                    ..
                },
                JsonDecimal::Exact {
                    negative: n2,
                    digits: d2,
                    scale: s2,
                    ..
                },
            ) => n1 == n2 && d1 == d2 && s1 == s2,
            // The canonical form gives each number one of the two forms.
            _ => false,
        }
    }
}

impl Eq for JsonDecimal<'_> {}

impl Hash for JsonDecimal<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            JsonDecimal::Small {
                mantissa, scale, ..
            } => (0u8, mantissa, scale).hash(state),
            JsonDecimal::Exact {
                negative,
                digits,
                scale,
                ..
            } => (1u8, negative, digits, scale).hash(state),
        }
    }
}

impl JsonDecimal<'_> {
    /// The number of digits after the decimal point.
    pub fn scale(&self) -> u16 {
        match self {
            JsonDecimal::Small { scale, .. } | JsonDecimal::Exact { scale, .. } => *scale,
        }
    }

    /// The declared precision.
    pub fn precision(&self) -> u16 {
        match self {
            JsonDecimal::Small { precision, .. } | JsonDecimal::Exact { precision, .. } => {
                *precision
            }
        }
    }

    /// Whether the number is below zero. A zero is never negative.
    pub fn is_negative(&self) -> bool {
        match self {
            JsonDecimal::Small { mantissa, .. } => *mantissa < 0,
            JsonDecimal::Exact { negative, .. } => *negative,
        }
    }
}

/// An SQL/JSON scalar. These are the 11 types PLK's `DatumJson` accepts (`partiql-spi/src/main/java/org/partiql/spi/value/DatumJson.java:30-42`).
/// An offset is in minutes east of UTC.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum JsonScalar<'a> {
    String(&'a str),
    Bool(bool),
    /// INTEGER, 32 bits.
    Int(i32),
    /// BIGINT, 64 bits.
    BigInt(i64),
    Decimal(JsonDecimal<'a>),
    /// DOUBLE PRECISION. Always finite, and never `-0.0`.
    Double(f64),
    Date(JsonDate),
    Time(JsonTime),
    /// TIME WITH TIME ZONE.
    TimeTz(JsonTime, i16),
    Timestamp(JsonDate, JsonTime),
    /// TIMESTAMP WITH TIME ZONE.
    TimestampTz(JsonDate, JsonTime, i16),
}

pub(crate) fn is_leap_year(year: i16) -> bool {
    let y = i32::from(year);
    y.rem_euclid(4) == 0 && (y.rem_euclid(100) != 0 || y.rem_euclid(400) == 0)
}

pub(crate) fn days_in_month(year: i16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

pub(crate) fn check_date(d: &JsonDate) -> Result<(), &'static str> {
    if !(MIN_YEAR..=MAX_YEAR).contains(&d.year) {
        return Err("the year is out of range");
    }
    if !(1..=12).contains(&d.month) {
        return Err("the month is out of range");
    }
    if d.day == 0 || d.day > days_in_month(d.year, d.month) {
        return Err("the day is not in the month");
    }
    Ok(())
}

pub(crate) fn check_time(t: &JsonTime) -> Result<(), &'static str> {
    if t.hour > 23 {
        return Err("the hour is out of range");
    }
    if t.minute > 59 {
        return Err("the minute is out of range");
    }
    if t.second > 59 {
        return Err("the second is out of range");
    }
    if t.nanosecond > 999_999_999 {
        return Err("the nanosecond is out of range");
    }
    Ok(())
}

pub(crate) fn check_offset(offset: i16) -> Result<(), &'static str> {
    if offset.unsigned_abs() > MAX_OFFSET_MINUTES.unsigned_abs() {
        return Err("the offset is out of range");
    }
    Ok(())
}

pub(crate) fn read_date(b: &[u8], i: usize) -> Option<JsonDate> {
    Some(JsonDate {
        year: i16_at(b, i)?,
        month: *b.get(i.checked_add(2)?)?,
        day: *b.get(i.checked_add(3)?)?,
    })
}

pub(crate) fn read_time(b: &[u8], i: usize) -> Option<JsonTime> {
    Some(JsonTime {
        hour: *b.get(i)?,
        minute: *b.get(i.checked_add(1)?)?,
        second: *b.get(i.checked_add(2)?)?,
        nanosecond: u32_at(b, i.checked_add(3)?)?,
    })
}

/// Reads the scalar at the start of `node`. `None` for SQL/JSON null, a container, or bytes that break a rule of
/// the tape layout.
pub(crate) fn read_scalar(node: &[u8]) -> Option<JsonScalar<'_>> {
    let tag = *node.first()?;
    if is_container(tag) {
        return None;
    }
    // The validator's rules for one scalar, so bytes that were never validated still give a scalar whose fields
    // are in range, and `Display` stays a small multiple of the node.
    let len = check_scalar(node).ok()?;
    let node = node.get(..len)?;
    Some(match tag {
        TAG_FALSE => JsonScalar::Bool(false),
        TAG_TRUE => JsonScalar::Bool(true),
        TAG_INT => JsonScalar::Int(i32_at(node, 1)?),
        TAG_BIGINT => JsonScalar::BigInt(i64_at(node, 1)?),
        TAG_DECIMAL => JsonScalar::Decimal(JsonDecimal::Small {
            mantissa: i128_at(node, 1)?,
            scale: u16_at(node, 17)?,
            precision: u16_at(node, 19)?,
        }),
        TAG_EXACT => JsonScalar::Decimal(JsonDecimal::Exact {
            negative: *node.get(1)? != 0,
            scale: u16_at(node, 2)?,
            precision: u16_at(node, 4)?,
            digits: exact_digits(node.get(EXACT_HEADER..)?)?,
        }),
        TAG_DOUBLE => JsonScalar::Double(f64::from_bits(u64_at(node, 1)?)),
        TAG_STRING => JsonScalar::String(from_utf8(node.get(5..)?).ok()?),
        TAG_DATE => JsonScalar::Date(read_date(node, 1)?),
        TAG_TIME => JsonScalar::Time(read_time(node, 1)?),
        TAG_TIME_TZ => JsonScalar::TimeTz(read_time(node, 1)?, i16_at(node, 8)?),
        TAG_TIMESTAMP => JsonScalar::Timestamp(read_date(node, 1)?, read_time(node, 5)?),
        TAG_TIMESTAMP_TZ => {
            JsonScalar::TimestampTz(read_date(node, 1)?, read_time(node, 5)?, i16_at(node, 12)?)
        }
        _ => return None,
    })
}

/// The digits of an EXACT node, only if each is an ASCII digit, so a byte index into them is a char boundary.
fn exact_digits(b: &[u8]) -> Option<&str> {
    if !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    from_utf8(b).ok()
}

/// The number of decimal digits of `v`, where zero has one digit.
pub(crate) fn digit_count(v: u128) -> usize {
    // Not a loop of divisions: a u128 division is a library call.
    v.checked_ilog10().map_or(1, |l| l as usize + 1)
}

/// 10^38. A DECIMAL node's mantissa is below it in absolute value.
pub(crate) const TEN_POW_38: u128 = 100_000_000_000_000_000_000_000_000_000_000_000_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digit_count_at_each_power_of_ten() {
        assert_eq!(digit_count(0), 1);
        let mut p = 1u128;
        for n in 1..=38 {
            assert_eq!(digit_count(p), n, "10^{}", n - 1);
            assert_eq!(digit_count(p * 10 - 1), n, "10^{n} - 1");
            p *= 10;
        }
        assert_eq!(digit_count(u128::from(u64::MAX)), 20);
        assert_eq!(digit_count(u128::from(u64::MAX) + 1), 20);
        assert_eq!(digit_count(u128::MAX), 39);
    }
}
