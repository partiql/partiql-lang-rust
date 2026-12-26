//! PLK's cast cases from `partiql-eval/src/test/kotlin/org/partiql/eval/internal/JsonQueryOperatorsTest.kt`, with
//! PLK's expected values. The full matrix of its literals and types is in the golden test.

use partiql_json_item::{JsonBuilder, JsonDate, JsonItem, JsonTime};

use super::*;

const TODAY: JsonDate = JsonDate {
    year: 2026,
    month: 12,
    day: 17,
};

fn item(
    build: impl FnOnce(&mut JsonBuilder) -> Result<(), partiql_json_item::BuildError>,
) -> JsonItem {
    let mut b = JsonBuilder::new();
    build(&mut b).expect("a scalar");
    b.finish().expect("an item")
}

fn cast(i: &JsonItem, ty: SqlJsonType) -> Result<CastValue<'_>, CastError> {
    json_value_cast(&i.scalar().expect("a scalar"), &ty, TODAY)
}

fn string(s: &str) -> JsonItem {
    item(|b| b.string(s))
}

fn text(s: &str) -> CastValue<'static> {
    CastValue::String(Cow::Owned(s.to_string()))
}

/// `DIVERGENCES`: where PLK's cast gives the result the cast rule implies, and PLK's `CAST` doesn't.
#[test]
fn plk_divergences_from_cast() {
    let zero = item(|b| b.decimal_i128(0, 1));
    assert_eq!(
        cast(&zero, SqlJsonType::Boolean),
        Ok(CastValue::Boolean(false))
    );
    let neg = item(|b| b.double(-2.5));
    assert_eq!(cast(&neg, SqlJsonType::Real), Ok(CastValue::Real(-2.5)));
    let big = item(|b| b.double(3.5e38));
    assert_eq!(
        cast(&big, SqlJsonType::SmallInt),
        Err(CastError::OutOfRange)
    );
    let date = JsonDate {
        year: 2024,
        month: 1,
        day: 31,
    };
    let d = item(|b| b.date(date));
    assert_eq!(
        cast(&d, SqlJsonType::Timestamp),
        Ok(CastValue::Timestamp(date, MIDNIGHT))
    );
    assert_eq!(
        cast(&d, SqlJsonType::TimestampTz),
        Ok(CastValue::TimestampTz(date, MIDNIGHT, 0))
    );
}

/// `aDefaultIsCastWhenTheQueryCompiles` and `errorsGoToOnErrorInBothModes`.
#[test]
fn plk_default_and_error_cases() {
    assert_eq!(
        cast(&item(|b| b.int(-1)), SqlJsonType::Integer),
        Ok(CastValue::Integer(-1))
    );
    assert_eq!(
        cast(&item(|b| b.bool(true)), SqlJsonType::Integer),
        Ok(CastValue::Integer(1))
    );
    let date = item(|b| {
        b.date(JsonDate {
            year: 2024,
            month: 1,
            day: 31,
        })
    });
    assert_eq!(cast(&date, SqlJsonType::String), Ok(text("2024-01-31")));
    assert_eq!(
        cast(&string("x"), SqlJsonType::Integer),
        Err(CastError::InvalidCharValue)
    );
    assert_eq!(
        cast(&item(|b| b.bigint(3_000_000_000)), SqlJsonType::Integer),
        Err(CastError::OutOfRange)
    );
    assert_eq!(
        cast(&item(|b| b.int(1)), SqlJsonType::Date),
        Err(CastError::Undefined)
    );
    // `RETURNING STRING` writes CAST's text: `JSON_VALUE('[1e3]', 'lax $[0]')` is `1000.0`.
    assert_eq!(
        cast(&item(|b| b.double(1e3)), SqlJsonType::String),
        Ok(text("1000.0"))
    );
    assert_eq!(
        cast(&item(|b| b.int(7)), SqlJsonType::Integer),
        Ok(CastValue::Integer(7))
    );
}

/// Text casts to each datetime type, with and without an offset in the text.
#[test]
fn strings_to_datetimes() {
    let date = JsonDate {
        year: 2024,
        month: 1,
        day: 31,
    };
    let time = |nanosecond| JsonTime {
        hour: 10,
        minute: 20,
        second: 30,
        nanosecond,
    };
    for (text, ty, expected) in [
        (" 2024-01-31 ", SqlJsonType::Date, CastValue::Date(date)),
        (
            "10:20:30.25",
            SqlJsonType::Time,
            CastValue::Time(time(250_000_000)),
        ),
        (
            "10:20:30+01:30",
            SqlJsonType::Time,
            CastValue::Time(time(0)),
        ),
        (
            "10:20:30",
            SqlJsonType::TimeTz,
            CastValue::TimeTz(time(0), 0),
        ),
        (
            "10:20:30-01:30",
            SqlJsonType::TimeTz,
            CastValue::TimeTz(time(0), -90),
        ),
        (
            "2024-01-31 10:20:30",
            SqlJsonType::Timestamp,
            CastValue::Timestamp(date, time(0)),
        ),
        (
            "2024-01-31T10:20:30Z",
            SqlJsonType::Timestamp,
            CastValue::Timestamp(date, time(0)),
        ),
        (
            "2024-01-31 10:20:30",
            SqlJsonType::TimestampTz,
            CastValue::TimestampTz(date, time(0), 0),
        ),
        (
            "2024-01-31T10:20:30+18:00",
            SqlJsonType::TimestampTz,
            CastValue::TimestampTz(date, time(0), 1080),
        ),
    ] {
        assert_eq!(cast(&string(text), ty), Ok(expected), "{text} as {ty:?}");
    }
    for (text, ty) in [
        ("", SqlJsonType::Date),
        ("2024-02-30", SqlJsonType::Date),
        ("2024-01-31 10:20:30", SqlJsonType::Date),
        ("24:00:00", SqlJsonType::Time),
        ("10:20:30+18:01", SqlJsonType::TimeTz),
        ("2024-01-31", SqlJsonType::Timestamp),
        ("2024-01-31  10:20:30", SqlJsonType::TimestampTz),
    ] {
        assert_eq!(
            cast(&string(text), ty),
            Err(CastError::InvalidDatetime),
            "{text} as {ty:?}"
        );
    }
}

/// The CLI cases of the design: a string goes through PLK's `normalize` and then Ion's reader.
#[test]
fn strings_to_numbers() {
    let int = |s: &str| cast(&string(s), SqlJsonType::Integer).map(CastValue::into_owned);
    assert_eq!(int("0x10"), Ok(CastValue::Integer(16)));
    assert_eq!(int("1_000"), Ok(CastValue::Integer(1000)));
    assert_eq!(int("1d3"), Ok(CastValue::Integer(1000)));
    assert_eq!(int("5 /* c */"), Ok(CastValue::Integer(5)));
    assert_eq!(int("a::5"), Ok(CastValue::Integer(5)));
    assert_eq!(int(" 5 "), Ok(CastValue::Integer(5)));
    assert_eq!(int("+007"), Ok(CastValue::Integer(7)));
    assert_eq!(int("null"), Ok(CastValue::Null));
    assert_eq!(int("null.string"), Ok(CastValue::Null));
    assert_eq!(int("+inf"), Err(CastError::InvalidCharValue));
    assert_eq!(int("-inf"), Err(CastError::OutOfRange));
    // `normalize` drops the zero of `0.5`, and `.5` isn't Ion.
    assert_eq!(int("0.5"), Err(CastError::InvalidCharValue));
    assert_eq!(int(""), Err(CastError::InvalidCharValue));
    assert_eq!(int("5 6"), Err(CastError::InvalidCharValue));
    assert_eq!(
        cast(&string("1e3"), SqlJsonType::Double),
        Ok(CastValue::Double(1000.0))
    );
    // DECIMAL to an integer rounds half to even.
    assert_eq!(
        cast(&item(|b| b.decimal_i128(15, 1)), SqlJsonType::Integer),
        Ok(CastValue::Integer(2))
    );
    assert_eq!(
        cast(&item(|b| b.decimal_i128(25, 1)), SqlJsonType::Integer),
        Ok(CastValue::Integer(2))
    );
    // DECIMAL(p, s) rounds half up.
    assert_eq!(
        cast(
            &item(|b| b.decimal_i128(25, 1)),
            SqlJsonType::Decimal {
                precision: 1,
                scale: 0
            }
        ),
        Ok(CastValue::Decimal {
            unscaled: 3,
            scale: 0
        })
    );
}

/// A known PLK bug, ported: the string `'nan'` is 0 for an integer type (partiql/partiql-lang-kotlin#2072).
#[test]
fn nan_is_zero_for_an_integer_as_in_plk() {
    for ty in [
        SqlJsonType::TinyInt,
        SqlJsonType::SmallInt,
        SqlJsonType::Integer,
        SqlJsonType::BigInt,
    ] {
        assert_eq!(
            cast(&string("nan"), ty),
            Ok(CastValue::Integer(0)),
            "{ty:?}"
        );
    }
    assert_eq!(
        cast(&string("-nan"), SqlJsonType::Integer),
        Err(CastError::InvalidCharValue)
    );
    assert!(
        matches!(cast(&string("nan"), SqlJsonType::Double), Ok(CastValue::Double(x)) if x.is_nan())
    );
    assert_eq!(
        cast(
            &string("nan"),
            SqlJsonType::Decimal {
                precision: 5,
                scale: 2
            }
        ),
        Err(CastError::OutOfRange)
    );
}

/// A known PLK bug, ported: a double equal to 2^63 passes PLK's BIGINT range check and saturates.
#[test]
fn two_to_the_63_saturates_to_bigint_max_as_in_plk() {
    let two_63 = 9_223_372_036_854_775_808.0_f64;
    assert_eq!(
        cast(&item(|b| b.double(two_63)), SqlJsonType::BigInt),
        Ok(CastValue::Integer(i64::MAX))
    );
    assert_eq!(
        cast(&string("9223372036854775808e0"), SqlJsonType::BigInt),
        Ok(CastValue::Integer(i64::MAX))
    );
    assert_eq!(
        cast(&item(|b| b.double(-two_63)), SqlJsonType::BigInt),
        Ok(CastValue::Integer(i64::MIN))
    );
    assert_eq!(
        cast(&string("9223372036854775808"), SqlJsonType::BigInt),
        Err(CastError::OutOfRange)
    );
    assert_eq!(
        cast(&item(|b| b.double(2.0 * two_63)), SqlJsonType::BigInt),
        Err(CastError::OutOfRange)
    );
}

/// A known PLK bug, ported: the strings `'-'` and `'+'` are 0, because PLK's `normalize` makes them `'0'`.
#[test]
fn a_lone_sign_is_zero_as_in_plk() {
    for s in ["-", "+"] {
        for ty in [
            SqlJsonType::TinyInt,
            SqlJsonType::SmallInt,
            SqlJsonType::Integer,
            SqlJsonType::BigInt,
        ] {
            assert_eq!(
                cast(&string(s), ty),
                Ok(CastValue::Integer(0)),
                "{s} {ty:?}"
            );
        }
        assert_eq!(
            cast(
                &string(s),
                SqlJsonType::Decimal {
                    precision: 5,
                    scale: 2
                }
            ),
            Ok(CastValue::Decimal {
                unscaled: 0,
                scale: 2
            })
        );
        assert_eq!(
            cast(&string(s), SqlJsonType::Real),
            Ok(CastValue::Real(0.0))
        );
        assert_eq!(
            cast(&string(s), SqlJsonType::Double),
            Ok(CastValue::Double(0.0))
        );
    }
    assert_eq!(
        cast(&string(""), SqlJsonType::Integer),
        Err(CastError::InvalidCharValue)
    );
}

/// A type the numeric cast doesn't know is an internal error, not a cast rule.
#[test]
fn a_number_to_a_type_it_does_not_know_is_internal() {
    assert_eq!(
        Number::Long(1).cast(&SqlJsonType::Boolean),
        Err(CastError::Internal)
    );
    let s = string("1");
    assert_eq!(
        Number::from_scalar(&s.scalar().expect("a scalar")).err(),
        Some(CastError::Internal)
    );
    let d = item(|b| b.double(1.0));
    assert_eq!(cast(&d, SqlJsonType::Date), Err(CastError::Undefined));
    assert_eq!(CastError::Internal.code(), JsonErrorCode::InternalError);
    assert_eq!(CastError::Internal.sqlstate(), None);
}

#[test]
fn type_error_messages() {
    assert_eq!(
        SqlJsonTypeError::LengthTooLarge.to_string(),
        "a character string length cannot be above 20000000"
    );
    assert_eq!(
        SqlJsonTypeError::PrecisionTooLarge.to_string(),
        "a DECIMAL precision cannot be above 38"
    );
    assert_eq!(
        SqlJsonTypeError::ScaleTooLarge.to_string(),
        "a DECIMAL scale cannot be above 28"
    );
    assert_eq!(
        CastError::Type(SqlJsonTypeError::ScaleTooLarge).to_string(),
        "an invalid RETURNING type: a DECIMAL scale cannot be above 28"
    );
}

#[test]
fn text_types() {
    let s = string("\u{1F600}\u{1F600}\u{1F600}\u{1F600}");
    assert_eq!(
        cast(&s, SqlJsonType::Varchar(Some(3))),
        Ok(text("\u{1F600}\u{1F600}\u{1F600}"))
    );
    assert_eq!(cast(&string("a"), SqlJsonType::Char(3)), Ok(text("a  ")));
    assert!(matches!(
        cast(&string("abc"), SqlJsonType::Varchar(None)),
        Ok(CastValue::String(Cow::Borrowed("abc")))
    ));
    let t = item(|b| {
        b.time(
            JsonTime {
                hour: 12,
                minute: 34,
                second: 56,
                nanosecond: 0,
            },
            Some(60),
        )
    });
    assert_eq!(cast(&t, SqlJsonType::String), Ok(text("12:34:56+01:00")));
    assert_eq!(
        cast(&t, SqlJsonType::Varchar(Some(10))),
        Err(CastError::Undefined)
    );
    assert_eq!(
        cast(&item(|b| b.decimal_i128(1, 7)), SqlJsonType::String),
        Ok(text("1E-7"))
    );
    assert_eq!(
        cast(&item(|b| b.decimal_i128(1050, 2)), SqlJsonType::String),
        Ok(text("10.50"))
    );
    for (s, b) in [(" TRUE ", true), ("\u{A0}false\u{1C}", false)] {
        assert_eq!(
            cast(&string(s), SqlJsonType::Boolean),
            Ok(CastValue::Boolean(b)),
            "{s:?}"
        );
    }
    assert_eq!(
        cast(&string("\u{85}true"), SqlJsonType::Boolean),
        Err(CastError::InvalidCharValue)
    );
}

#[test]
fn time_to_timestamp_takes_today() {
    let t = JsonTime {
        hour: 1,
        minute: 2,
        second: 3,
        nanosecond: 4,
    };
    let i = item(|b| b.time(t, Some(-330)));
    assert_eq!(
        cast(&i, SqlJsonType::Timestamp),
        Ok(CastValue::Timestamp(TODAY, t))
    );
    assert_eq!(
        cast(&i, SqlJsonType::TimestampTz),
        Ok(CastValue::TimestampTz(TODAY, t, -330))
    );
    assert_eq!(cast(&i, SqlJsonType::Time), Ok(CastValue::Time(t)));
}

#[test]
fn type_checks() {
    let ok = |ty: SqlJsonType| ty.check();
    let code = |ty: SqlJsonType| ty.check().map_err(|e| e.code());
    assert_eq!(
        ok(SqlJsonType::Decimal {
            precision: 38,
            scale: 28
        }),
        Ok(())
    );
    assert_eq!(ok(SqlJsonType::Char(MAX_RETURNING_LENGTH)), Ok(()));
    assert_eq!(ok(SqlJsonType::Varchar(None)), Ok(()));
    assert_eq!(
        code(SqlJsonType::Decimal {
            precision: 39,
            scale: 0
        }),
        Err(JsonErrorCode::FeatureNotSupported)
    );
    assert_eq!(
        code(SqlJsonType::Decimal {
            precision: 38,
            scale: 29
        }),
        Err(JsonErrorCode::FeatureNotSupported)
    );
    assert_eq!(
        code(SqlJsonType::Decimal {
            precision: 5,
            scale: 6
        }),
        Err(JsonErrorCode::InternalError)
    );
    assert_eq!(
        code(SqlJsonType::Decimal {
            precision: 0,
            scale: 0
        }),
        Err(JsonErrorCode::InternalError)
    );
    assert_eq!(
        code(SqlJsonType::Char(0)),
        Err(JsonErrorCode::InternalError)
    );
    assert_eq!(
        code(SqlJsonType::Char(20_000_001)),
        Err(JsonErrorCode::JsonLimitExceeded)
    );
    assert_eq!(
        code(SqlJsonType::Varchar(Some(u32::MAX))),
        Err(JsonErrorCode::JsonLimitExceeded)
    );
    // The cast checks the type too, so a plan that skipped lowering can't pad a row to gigabytes.
    assert_eq!(
        cast(&string("a"), SqlJsonType::Char(u32::MAX)),
        Err(CastError::Type(SqlJsonTypeError::LengthTooLarge))
    );
}

#[test]
fn error_codes() {
    assert_eq!(CastError::Undefined.sqlstate(), Some("2203G"));
    assert_eq!(CastError::InvalidCharValue.sqlstate(), Some("22018"));
    assert_eq!(CastError::InvalidDatetime.sqlstate(), Some("22007"));
    assert_eq!(CastError::OutOfRange.sqlstate(), Some("22003"));
    assert_eq!(
        CastError::InvalidCharValue.code().name(),
        "INVALID_CHAR_VALUE_FOR_CAST"
    );
    assert_eq!(CastError::Undefined.code().name(), "UNDEFINED_CAST");
}
