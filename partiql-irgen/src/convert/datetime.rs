//! Typed datetime literals: `DATE '..'`, `TIME [(p)] [WITH | WITHOUT TIME ZONE] '..'` and
//! `TIMESTAMP [(p)] [WITH | WITHOUT TIME ZONE] '..'`, read as in the reference typing results
//! (release 1.6.1, whose parser checks the text's form and whose planner reads its value):
//! - `DATE 'YYYY-MM-DD'`: a `DATE`;
//! - `TIME 'hh:mm:ss[.f]'`: a `TIME`, and with an offset `[+-]hh:mm` a `TIME WITH TIME ZONE`
//!   even when no `WITH TIME ZONE` is written (`WITH TIME ZONE` needs an offset, `WITHOUT TIME
//!   ZONE` takes none);
//! - `TIMESTAMP 'YYYY-MM-DD hh:mm:ss[.f]'`, one whitespace character between the date and the
//!   time, with an offset as for `TIME`;
//! - the precision is the one written, from 0 to 9, else 6 for both `TIME` and `TIMESTAMP`,
//!   whatever digits the text has; the value keeps the fraction as written, not rounded to the
//!   precision (`TIME(0) '12:00:00.5'` holds half a second), as the reference's planner keeps
//!   it; a fraction's digits past the ninth are dropped. A `CAST(.. AS TIME)` defaults to the
//!   SQL precision 0 instead: the two defaults differ in the reference too.
//!
//! The reference rejects other text, an offset `-00:00` and an offset beyond 18 hours, and
//! reports a [`ProblemCode::InternalError`](crate::ProblemCode::InternalError); so does this
//! planner, for the literal. Its parser rejects text not of the form and a time zone clause the
//! text does not agree with (the typing records have text not of the form); its planner rejects
//! text of the form that is no value, such as `2023-02-29`, `24:00:00` or those offsets (no
//! record has such a literal).
//!
//! A literal precision out of range, not an integer or not alone (`TIME(10)`, `TIME(1.5)`,
//! `TIME(3, 4)`) is an [`ProblemCode::InvalidType`](crate::ProblemCode::InvalidType), with the
//! message of the same parameter of a `CAST` target. This differs from the reference on
//! purpose: its parser rejects these with the same error as malformed text (which this planner
//! would report as an `INTERNAL_ERROR`), but no record pins it, and the `CAST` rule keeps one
//! code for one mistake. Other type forms the reference does not parse (`DATE(3) '..'`,
//! `ZONE '..'`, `TIME(INT) '..'`) are not converted, each with its own message.

use partiql_ast::ast;
use partiql_types::TypeParams;
use partiql_value::DateTime;
use std::num::NonZeroU8;

use super::is_regular;
use super::types::{self, TypeError, ZoneClause};
use crate::internal::LitType;

/// The precision of a `TIME` literal written without one: microseconds, as in the reference,
/// where a `CAST` target defaults to the SQL precision 0.
const DEFAULT_TIME_PRECISION: usize = TypeParams::TIME_MICROSECOND_PRECISION;

/// The precision of a `TIMESTAMP` literal written without one, as for a `CAST` target.
const DEFAULT_TIMESTAMP_PRECISION: usize = TypeParams::DEFAULT_TIMESTAMP_PRECISION;

/// Why a typed literal has no value.
#[derive(Debug, PartialEq)]
pub(crate) enum LitError {
    /// A type form this planner does not convert; the text names it.
    NotImplemented(&'static str),
    /// A precision out of range, not an integer or not alone, which is an invalid type in a
    /// `CAST` target too; the text says why.
    InvalidType(String),
    /// Text the reference rejects; the text says why.
    Rejected(String),
}

/// What a typed literal's type form is.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Form {
    Date,
    Time,
    Timestamp,
}

/// The value and literal type of the datetime literal `text` of the written type `parts`.
pub(crate) fn literal(
    parts: &[ast::CustomTypePart],
    text: &str,
) -> Result<(DateTime, LitType), LitError> {
    let (form, precision, zone) = form(parts)?;
    let rejected = |what: &str| LitError::Rejected(format!("{what} {}", quoted(text)));
    match form {
        Form::Date => {
            let (y, m, d) = date(text.as_bytes()).ok_or_else(|| rejected("not a DATE:"))?;
            Ok((DateTime::from_ymd(y, m, d), LitType::Date))
        }
        Form::Time => {
            let t = time(text.as_bytes()).ok_or_else(|| rejected("not a TIME:"))?;
            let offset = zone_offset(t.offset, zone).map_err(rejected)?;
            let p = precision.unwrap_or(DEFAULT_TIME_PRECISION);
            Ok(match offset {
                None => (
                    DateTime::from_hms_nano(t.hour, t.minute, t.second, t.nanos),
                    LitType::Time(p),
                ),
                Some(minutes) => (
                    DateTime::from_hms_nano_tz(
                        t.hour,
                        t.minute,
                        t.second,
                        t.nanos,
                        Some(i8::try_from(minutes / 60).expect("|offset| <= 18 hours")),
                        Some(i8::try_from(minutes % 60).expect("|minutes| < 60")),
                    ),
                    LitType::TimeTz(p),
                ),
            })
        }
        Form::Timestamp => {
            let b = text.as_bytes();
            // `YYYY-MM-DD`, one whitespace character, then the time.
            let parsed = (b.len() > 11 && is_java_space(b[10]))
                .then(|| Some((date(&b[..10])?, time(&b[11..])?)))
                .flatten();
            let ((y, mo, d), t) = parsed.ok_or_else(|| rejected("not a TIMESTAMP:"))?;
            let offset = zone_offset(t.offset, zone).map_err(rejected)?;
            let p = precision.unwrap_or(DEFAULT_TIMESTAMP_PRECISION);
            let value = DateTime::from_ymdhms_nano_offset_minutes(
                y, mo, d, t.hour, t.minute, t.second, t.nanos, offset,
            );
            // A written type without a precision is flagged as such, but a literal's type is
            // its value's: the reference records it as a plain `TIMESTAMP(6)`
            // (`unionSchemaCases/007`).
            let ty = if offset.is_some() {
                LitType::TimestampTz(p)
            } else {
                LitType::Timestamp(p)
            };
            Ok((value, ty))
        }
    }
}

/// The literal's offset in minutes, if it has one, when the time zone clause allows it;
/// otherwise why not.
fn zone_offset(offset: Option<i32>, zone: ZoneClause) -> Result<Option<i32>, &'static str> {
    match (offset, zone) {
        (None, ZoneClause::With) => Err(NEEDS_OFFSET),
        (Some(_), ZoneClause::Without) => Err(TAKES_NO_OFFSET),
        (offset, _) => Ok(offset),
    }
}

const NEEDS_OFFSET: &str = "WITH TIME ZONE needs an offset in the literal text:";
const TAKES_NO_OFFSET: &str = "WITHOUT TIME ZONE takes no offset in the literal text:";
const ONE_PRECISION: &str = "a datetime literal takes one precision";

/// The type form: `DATE`, or `TIME` or `TIMESTAMP` with an optional precision and time zone
/// clause.
fn form(parts: &[ast::CustomTypePart]) -> Result<(Form, Option<usize>, ZoneClause), LitError> {
    let not_converted = LitError::NotImplemented;
    let (head, params) = match parts.first() {
        Some(ast::CustomTypePart::Name(n)) => (n, None),
        Some(ast::CustomTypePart::Parameterized(n, ps)) => (n, Some(ps.as_slice())),
        _ => return Err(not_converted("typed literals of this type")),
    };
    if !is_regular(head) {
        return Err(not_converted("typed literals of a quoted type name"));
    }
    let form = match head.value.to_ascii_uppercase().as_str() {
        "DATE" => Form::Date,
        "TIME" => Form::Time,
        "TIMESTAMP" => Form::Timestamp,
        _ => return Err(not_converted("typed literals of this type")),
    };
    let zone = types::zone_clause(&parts[1..]).ok_or(not_converted(
        "a datetime literal type other than WITH TIME ZONE or WITHOUT TIME ZONE after its name",
    ))?;
    if form == Form::Date {
        if params.is_some() {
            return Err(not_converted("a DATE literal with a precision"));
        }
        if zone != ZoneClause::Unwritten {
            return Err(not_converted("a DATE literal with a time zone clause"));
        }
    }
    let precision = match params {
        None => None,
        Some([ast::CustomTypeParam::Lit(l)]) => match types::time_precision(l) {
            Ok(p) => Some(p),
            Err(TypeError::Invalid(why)) => return Err(LitError::InvalidType(why)),
            // The shared check reports only invalid precisions today; anything it cannot
            // convert is not converted here either, as for a CAST target.
            Err(TypeError::NotImplemented(_)) => {
                return Err(not_converted("a datetime literal with this precision"))
            }
        },
        // A type, not a literal (`TIME(INT)`), is no precision at all.
        Some([_]) => {
            return Err(not_converted(
                "a datetime literal whose precision is a type, not an integer",
            ))
        }
        Some(_) => return Err(LitError::InvalidType(ONE_PRECISION.to_string())),
    };
    Ok((form, precision, zone))
}

/// A time's fields and its offset in minutes.
struct Time {
    hour: u8,
    minute: u8,
    second: u8,
    nanos: u32,
    offset: Option<i32>,
}

/// `YYYY-MM-DD`, a valid date of the years 0 to 9999.
fn date(b: &[u8]) -> Option<(i32, NonZeroU8, u8)> {
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y = i32::from(digits(&b[0..4])?);
    let m = u8::try_from(digits(&b[5..7])?).ok()?;
    let d = u8::try_from(digits(&b[8..10])?).ok()?;
    let m = NonZeroU8::new(m).filter(|m| m.get() <= 12)?;
    (d >= 1 && d <= days_in_month(y, m.get())).then_some((y, m, d))
}

/// `hh:mm:ss[.f][(+|-)hh:mm]`, a valid time of day and an offset within 18 hours other than
/// `-00:00`.
fn time(b: &[u8]) -> Option<Time> {
    if b.len() < 8 || b[2] != b':' || b[5] != b':' {
        return None;
    }
    let hour = u8::try_from(digits(&b[0..2])?).ok()?;
    let minute = u8::try_from(digits(&b[3..5])?).ok()?;
    let second = u8::try_from(digits(&b[6..8])?).ok()?;
    let mut rest = &b[8..];
    let mut nanos = 0u32;
    if let Some(after) = rest.strip_prefix(b".") {
        let n = after.iter().take_while(|c| c.is_ascii_digit()).count();
        if n == 0 {
            return None;
        }
        // The first nine digits, padded: later digits are dropped.
        for i in 0..9 {
            let d = after
                .get(i)
                .filter(|_| i < n)
                .map_or(0, |c| u32::from(c - b'0'));
            nanos = nanos * 10 + d;
        }
        rest = &after[n..];
    }
    let offset = match rest {
        [] => None,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let h = i32::from(digits(&[*h1, *h2])?);
            let m = i32::from(digits(&[*m1, *m2])?);
            let total = h * 60 + m;
            if m > 59 || total > 18 * 60 || (*sign == b'-' && total == 0) {
                return None;
            }
            Some(if *sign == b'-' { -total } else { total })
        }
        _ => return None,
    };
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some(Time {
        hour,
        minute,
        second,
        nanos,
        offset,
    })
}

/// ASCII digits as a number (at most 4 digits).
fn digits(b: &[u8]) -> Option<u16> {
    if b.is_empty() || b.len() > 4 || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(b.iter().fold(0u16, |n, c| n * 10 + u16::from(c - b'0')))
}

/// A whitespace character as the reference's patterns read `\s`: space, tab, line feed,
/// vertical tab, form feed or carriage return.
fn is_java_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | b'\r')
}

fn days_in_month(y: i32, m: u8) -> u8 {
    match m {
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// The literal text for a message, shortened, quoted as in the query: a `'` in it is written
/// `''`.
fn quoted(text: &str) -> String {
    format!("'{}'", crate::typer::clip(text).replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(s: &str) -> ast::CustomTypePart {
        ast::CustomTypePart::Name(ast::SymbolPrimitive {
            value: s.to_string(),
            case: ast::CaseSensitivity::CaseInsensitive,
        })
    }

    fn with_precision(s: &str, p: i32) -> ast::CustomTypePart {
        ast::CustomTypePart::Parameterized(
            ast::SymbolPrimitive {
                value: s.to_string(),
                case: ast::CaseSensitivity::CaseInsensitive,
            },
            vec![ast::CustomTypeParam::Lit(ast::Lit::Int32Lit(p))],
        )
    }

    fn rejected(parts: &[ast::CustomTypePart], text: &str) -> bool {
        matches!(literal(parts, text), Err(LitError::Rejected(_)))
    }

    fn invalid_type(parts: &[ast::CustomTypePart], text: &str) -> bool {
        matches!(literal(parts, text), Err(LitError::InvalidType(_)))
    }

    #[test]
    fn dates() {
        let d = [name("DATE")];
        let leap = literal(&d, "2024-02-29").unwrap();
        assert_eq!(
            leap,
            (
                DateTime::from_ymd(2024, NonZeroU8::new(2).unwrap(), 29),
                LitType::Date
            )
        );
        assert!(literal(&d, "0000-01-01").is_ok());
        for bad in [
            "2023-02-29",
            "1900-02-29",
            "2024-13-01",
            "2024-00-01",
            "2024-04-31",
            "2024-1-01",
            "24-01-01",
            ":2",
            "2024-01-01 ",
            "",
        ] {
            assert!(rejected(&d, bad), "{bad}");
        }
        assert!(literal(&d, "2000-02-29").is_ok());
    }

    #[test]
    fn times_and_offsets() {
        let t = [name("TIME")];
        assert_eq!(
            literal(&t, "23:59:59.1234567891").unwrap(),
            (
                DateTime::from_hms_nano(23, 59, 59, 123_456_789),
                LitType::Time(6)
            )
        );
        // An offset makes it a TIME WITH TIME ZONE, as written or not.
        // `==` compares the UTC time only; Debug also shows the local time and offset.
        assert_eq!(
            format!("{:?}", literal(&t, "01:02:03-05:30").unwrap()),
            format!(
                "{:?}",
                (
                    DateTime::from_hms_nano_tz(1, 2, 3, 0, Some(-5), Some(-30)),
                    LitType::TimeTz(6)
                )
            )
        );
        let tz = [
            with_precision("TIME", 3),
            name("WITH"),
            name("TIME"),
            name("ZONE"),
        ];
        assert_eq!(
            literal(&tz, "01:02:03+18:00").unwrap().1,
            LitType::TimeTz(3)
        );
        assert!(rejected(&tz, "01:02:03"));
        let no_tz = [name("TIME"), name("WITHOUT"), name("TIME"), name("ZONE")];
        assert_eq!(literal(&no_tz, "01:02:03").unwrap().1, LitType::Time(6));
        assert!(rejected(&no_tz, "01:02:03+01:00"));
        for bad in [
            "24:00:00",
            "12:60:00",
            "12:00:60",
            "12:00:00.",
            "12:00:00Z",
            "12:00:00|01:00",
            "12:00:00-00:00",
            "12:00:00+18:01",
            "12:00:00+01:60",
            "12:00",
            "1:00:00",
        ] {
            assert!(rejected(&t, bad), "{bad}");
        }
        assert!(literal(&t, "12:00:00+00:00").is_ok());
    }

    #[test]
    fn timestamps() {
        let ts = [name("TIMESTAMP")];
        assert_eq!(
            literal(&ts, "2024-01-01 00:00:00").unwrap(),
            (
                DateTime::from_ymdhms_nano_offset_minutes(
                    2024,
                    NonZeroU8::new(1).unwrap(),
                    1,
                    0,
                    0,
                    0,
                    0,
                    None
                ),
                LitType::Timestamp(6)
            )
        );
        // `==` compares the instant only; Debug also shows the local time and offset.
        assert_eq!(
            format!(
                "{:?}",
                literal(&ts, "2024-01-01\t00:00:00.5+01:30").unwrap()
            ),
            format!(
                "{:?}",
                (
                    DateTime::from_ymdhms_nano_offset_minutes(
                        2024,
                        NonZeroU8::new(1).unwrap(),
                        1,
                        0,
                        0,
                        0,
                        500_000_000,
                        Some(90)
                    ),
                    LitType::TimestampTz(6)
                )
            )
        );
        let tz = [name("TIMESTAMP"), name("WITH"), name("TIME"), name("ZONE")];
        assert!(rejected(&tz, "2024-01-01 00:00:00"));
        assert_eq!(
            literal(&tz, "2024-01-01 00:00:00-08:00").unwrap().1,
            LitType::TimestampTz(6)
        );
        let no_tz = [
            name("TIMESTAMP"),
            name("WITHOUT"),
            name("TIME"),
            name("ZONE"),
        ];
        assert!(rejected(&no_tz, "2024-01-01 00:00:00+01:00"));
        assert_eq!(
            literal(&no_tz, "2024-01-01 00:00:00").unwrap().1,
            LitType::Timestamp(6)
        );
        // The value keeps the fraction the precision does not hold.
        let p0 = [with_precision("TIMESTAMP", 0)];
        assert_eq!(
            literal(&p0, "2024-01-01 00:00:00.5").unwrap(),
            (
                DateTime::from_ymdhms_nano_offset_minutes(
                    2024,
                    NonZeroU8::new(1).unwrap(),
                    1,
                    0,
                    0,
                    0,
                    500_000_000,
                    None
                ),
                LitType::Timestamp(0)
            )
        );
        assert_eq!(
            literal(&[with_precision("TIME", 0)], "12:00:00.5").unwrap(),
            (
                DateTime::from_hms_nano(12, 0, 0, 500_000_000),
                LitType::Time(0)
            )
        );
        for bad in [
            "2024-01-01T00:00:00",
            "2024-01-01  00:00:00",
            "2024-01-01",
            "2024-02-30 00:00:00",
            "2024-01-01 25:00:00",
        ] {
            assert!(rejected(&ts, bad), "{bad}");
        }
    }

    /// Each rejection says why, in its own words.
    #[test]
    fn messages() {
        let err = |parts: &[ast::CustomTypePart], text: &str| literal(parts, text).unwrap_err();
        let starts = |e: LitError, prefix: &str| match e {
            LitError::Rejected(m) | LitError::InvalidType(m) => {
                assert!(
                    m.starts_with(prefix),
                    "{m:?} does not start with {prefix:?}"
                )
            }
            LitError::NotImplemented(m) => {
                assert!(
                    m.starts_with(prefix),
                    "{m:?} does not start with {prefix:?}"
                )
            }
        };
        let tz = [name("TIME"), name("WITH"), name("TIME"), name("ZONE")];
        starts(err(&tz, "12:00:00"), NEEDS_OFFSET);
        let no_tz = [name("TIME"), name("WITHOUT"), name("TIME"), name("ZONE")];
        starts(err(&no_tz, "12:00:00+01:00"), TAKES_NO_OFFSET);
        starts(err(&[name("TIME")], "12:00"), "not a TIME:");
        starts(
            err(&[with_precision("TIME", 10)], "12:00:00"),
            "the precision of a time or timestamp type must be from 0 to 9",
        );
        let two = ast::CustomTypePart::Parameterized(
            ast::SymbolPrimitive {
                value: "TIME".to_string(),
                case: ast::CaseSensitivity::CaseInsensitive,
            },
            vec![
                ast::CustomTypeParam::Lit(ast::Lit::Int32Lit(3)),
                ast::CustomTypeParam::Lit(ast::Lit::Int32Lit(4)),
            ],
        );
        starts(err(&[two], "12:00:00"), ONE_PRECISION);
        let decimal = ast::CustomTypePart::Parameterized(
            ast::SymbolPrimitive {
                value: "TIME".to_string(),
                case: ast::CaseSensitivity::CaseInsensitive,
            },
            vec![ast::CustomTypeParam::Lit(ast::Lit::DecimalLit(
                rust_decimal::Decimal::new(15, 1),
            ))],
        );
        starts(
            err(&[decimal], "12:00:00"),
            "a type parameter must be an integer",
        );
        starts(
            err(&[with_precision("DATE", 3)], "2024-01-01"),
            "a DATE literal with a precision",
        );
        starts(
            err(
                &[name("DATE"), name("WITH"), name("TIME"), name("ZONE")],
                "2024-01-01",
            ),
            "a DATE literal with a time zone clause",
        );
        // the text is quoted as in the query: a `'` in it is written `''`
        match err(&[name("DATE")], "it's") {
            LitError::Rejected(m) => assert_eq!(m, "not a DATE: 'it''s'"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn type_forms() {
        assert!(invalid_type(&[with_precision("TIME", 10)], "12:00:00"));
        let two = ast::CustomTypePart::Parameterized(
            ast::SymbolPrimitive {
                value: "TIME".to_string(),
                case: ast::CaseSensitivity::CaseInsensitive,
            },
            vec![
                ast::CustomTypeParam::Lit(ast::Lit::Int32Lit(3)),
                ast::CustomTypeParam::Lit(ast::Lit::Int32Lit(4)),
            ],
        );
        assert!(invalid_type(&[two], "12:00:00"));
        let decimal = ast::CustomTypePart::Parameterized(
            ast::SymbolPrimitive {
                value: "TIME".to_string(),
                case: ast::CaseSensitivity::CaseInsensitive,
            },
            vec![ast::CustomTypeParam::Lit(ast::Lit::DecimalLit(
                rust_decimal::Decimal::new(15, 1),
            ))],
        );
        assert!(invalid_type(&[decimal], "12:00:00"));
        let a_type = ast::CustomTypePart::Parameterized(
            ast::SymbolPrimitive {
                value: "TIME".to_string(),
                case: ast::CaseSensitivity::CaseInsensitive,
            },
            vec![ast::CustomTypeParam::Type(ast::Type::Integer4Type)],
        );
        assert!(matches!(
            literal(&[a_type], "12:00:00"),
            Err(LitError::NotImplemented(_))
        ));
        assert!(invalid_type(
            &[with_precision("TIMESTAMP", -1)],
            "2024-01-01 00:00:00"
        ));
        assert_eq!(
            literal(&[with_precision("TIME", 9)], "12:00:00").unwrap().1,
            LitType::Time(9)
        );
        for parts in [
            vec![with_precision("DATE", 3)],
            vec![name("DATE"), name("WITH"), name("TIME"), name("ZONE")],
            vec![name("ZONE")],
            vec![name("TIME"), name("ZONE")],
            vec![name("TIME"), name("WITH"), name("ZONE"), name("TIME")],
        ] {
            assert!(
                matches!(
                    literal(&parts, "12:00:00"),
                    Err(LitError::NotImplemented(_))
                ),
                "{parts:?}"
            );
        }
    }
}
