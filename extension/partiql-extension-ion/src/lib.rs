#![deny(rust_2018_idioms)]
#![deny(clippy::all)]

pub mod boxed_ion;
mod common;
pub mod decode;
pub mod encode;
mod json;
mod util;

pub use common::Encoding;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boxed_ion::BoxedIonType;
    use crate::decode::{
        ion_decimal_exponent, IonDecodeError, IonDecodeResult, IonDecoderBuilder, IonDecoderConfig,
    };
    use crate::encode::{IonEncodeError, IonEncoderBuilder, IonEncoderConfig};
    use itertools::Itertools;

    use ion_rs_old::element::writer::TextKind;
    use ion_rs_old::element::{Element, IntoAnnotatedElement};
    use ion_rs_old::types::{Bytes, Sequence, Struct};
    use ion_rs_old::{Decimal, Int, IonReader, IonType, ReaderBuilder, Str, Timestamp};

    use crate::util::ToPartiqlValue;
    use ion_rs::{Decimal as IonDecimal, Element as IonElement};
    use partiql_value::boxed_variant::DynBoxedVariantTypeFactory;
    use partiql_value::datum::{DatumLower, DatumLowerResult};
    use partiql_value::{bag, list, tuple, DateTime, Value, Variant};
    use rust_decimal_macros::dec;
    use std::num::NonZeroU8;

    fn decode_ion_text(contents: &str, encoding: Encoding) -> IonDecodeResult {
        let reader = ion_rs_old::ReaderBuilder::new().build(contents)?;
        let mut iter = IonDecoderBuilder::new(IonDecoderConfig::default().with_mode(encoding))
            .build(reader)?;

        let val = iter.next();

        val.unwrap()
    }

    fn encode_ion_text(value: &Value, encoding: Encoding) -> Result<String, IonEncodeError> {
        let mut buff = vec![];
        let mut writer = ion_rs_old::TextWriterBuilder::new(TextKind::Compact)
            .build(&mut buff)
            .expect("writer");
        let mut encoder = IonEncoderBuilder::new(IonEncoderConfig::default().with_mode(encoding))
            .build(&mut writer)?;

        encoder.write_value(value)?;

        drop(encoder);
        drop(writer);

        Ok(String::from_utf8(buff).expect("string"))
    }

    fn decode_ion_element(
        contents: ion_rs_old::element::Element,
        encoding: Encoding,
    ) -> IonDecodeResult {
        let reader = ion_rs_old::element::element_stream_reader::ElementStreamReader::new(contents);
        let mut iter = IonDecoderBuilder::new(IonDecoderConfig::default().with_mode(encoding))
            .build(reader)?;

        let val = iter.next();

        val.unwrap()
    }

    fn encode_ion_element(
        value: &Value,
        encoding: Encoding,
    ) -> Result<Vec<ion_rs_old::element::Element>, IonEncodeError> {
        let mut out = vec![];
        let mut writer =
            ion_rs_old::element::element_stream_writer::ElementStreamWriter::new(&mut out);
        let mut encoder = IonEncoderBuilder::new(IonEncoderConfig::default().with_mode(encoding))
            .build(&mut writer)?;
        encoder.write_value(value)?;

        drop(encoder);
        drop(writer);

        Ok(out)
    }

    /// Checks `==` and then Debug equality, for every value. `==` compares a TIME or TIMESTAMP
    /// WITH TIME ZONE by its UTC value only; Debug also shows the local time and offset. Debug
    /// equality also pins what `==` ignores on purpose: tuple field order, bag element order
    /// and decimal scale.
    #[track_caller]
    fn assert_same(actual: &Value, expected: &Value) {
        assert_eq!(actual, expected);
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
    }

    #[track_caller]
    fn assert_decode_encode(
        ion: &str,
        element: impl Into<ion_rs_old::element::Element>,
        val: impl Into<Value>,
        encoding: Encoding,
    ) {
        let expected_value = val.into();

        // decode text
        let decoded_ion_text = decode_ion_text(ion, encoding).expect("decode text expected");
        assert_same(&decoded_ion_text, &expected_value);

        // decode element
        let expected_element = element.into();
        let decoded_ion_element =
            decode_ion_element(expected_element, encoding).expect("decode element encoded");
        assert_same(&decoded_ion_element, &expected_value);

        // round-trip value through text
        let encoded_text_value =
            encode_ion_text(&expected_value, encoding).expect("encode to text");
        let decoded_encoded_text_value =
            decode_ion_text(&encoded_text_value, encoding).expect("decode of encode to text");
        assert_same(&decoded_encoded_text_value, &expected_value);

        // round-trip value through element
        let mut encoded_element_value =
            encode_ion_element(&expected_value, encoding).expect("encode to element");
        assert_eq!(encoded_element_value.len(), 1);
        let decoded_encoded_element_value =
            decode_ion_element(encoded_element_value.pop().unwrap(), encoding)
                .expect("decode of encode to element");
        assert_same(&decoded_encoded_element_value, &expected_value);
    }

    #[track_caller]
    fn assert_ion(
        ion: &str,
        element: impl Into<ion_rs_old::element::Element>,
        val: impl Into<Value>,
    ) {
        assert_decode_encode(ion, element, val, Encoding::Ion);
    }

    #[track_caller]
    fn assert_partiql_encoded_ion(
        ion: &str,
        element: impl Into<ion_rs_old::element::Element>,
        val: impl Into<Value>,
    ) {
        assert_decode_encode(ion, element, val, Encoding::PartiqlEncodedAsIon);
    }

    /// The datetime structs of partiql-tests, outside `$json`.
    #[test]
    fn datetime_structs_in_partiql_encoded_ion() {
        let decode = |text: &str| decode_ion_text(text, Encoding::PartiqlEncodedAsIon);
        let month = |m| NonZeroU8::new(m).expect("a month");
        let time = |h, m| DateTime::from_hms_nano_tz(12, 11, 10, 500_000_000, h, m);
        let timestamp = |offset| {
            DateTime::from_ymdhms_nano_offset_minutes(
                2025,
                month(1),
                2,
                3,
                4,
                5,
                60_000_000,
                offset,
            )
        };
        for (text, expected) in [
            (
                "$date::{year: 2021, month: 8, day: 22}",
                DateTime::from_ymd(2021, month(8), 22),
            ),
            (
                "$time::{hour: 12, minute: 11, second: 10.5, offset: null}",
                DateTime::from_hms_nano(12, 11, 10, 500_000_000),
            ),
            (
                "$time::{hour: 12, minute: 11, second: 10.5, offset: null.int}",
                DateTime::from_hms_nano(12, 11, 10, 500_000_000),
            ),
            (
                "$time::{hour: 12, minute: 11, second: 10.5, offset: 0}",
                time(Some(0), Some(0)),
            ),
            (
                "$time::{hour: 12, minute: 11, second: 10.5, offset: -90}",
                time(Some(-1), Some(-30)),
            ),
            (
                "$time::{hour: 12, minute: 11, second: 10.5, offset: 1080}",
                time(Some(18), Some(0)),
            ),
            (
                "$time::{hour: 12, minute: 11, second: 10.5, offset: -1080}",
                time(Some(-18), Some(0)),
            ),
            (
                "$time::{hour: 12, minute: 11, second: 10.5, timezone_hour: 5, timezone_minute: 30}",
                time(Some(5), Some(30)),
            ),
            (
                "$time::{hour: 23, minute: 59, second: 0., timezone_hour: 25, timezone_minute: 59}",
                DateTime::from_hms_nano_tz(23, 59, 0, 0, Some(25), Some(59)),
            ),
            (
                "$time::{hour: 23, minute: 59, second: 0., timezone_hour: -25, timezone_minute: -59}",
                DateTime::from_hms_nano_tz(23, 59, 0, 0, Some(-25), Some(-59)),
            ),
            (
                "$timestamp::{year: 2025, month: 1, day: 2, hour: 3, minute: 4, second: 5.06, offset: null}",
                timestamp(None),
            ),
            (
                "$timestamp::{year: 2025, month: 1, day: 2, hour: 3, minute: 4, second: 5.06, offset: -90}",
                timestamp(Some(-90)),
            ),
            (
                "$timestamp::{year: 2025, month: 1, day: 2, hour: 3, minute: 4, second: 5.06, offset: 1080}",
                timestamp(Some(1080)),
            ),
            (
                "$timestamp::{year: 2025, month: 1, day: 2, hour: 3, minute: 4, second: 5.06, offset: -1080}",
                timestamp(Some(-1080)),
            ),
        ] {
            assert_eq!(decode(text), Ok(Value::from(expected)), "{text}");
        }
        for (text, reason) in [
            (
                "$date::{year: 2021, month: 2, day: 30}",
                "not a valid date",
            ),
            (
                "$date::{year: 2021, month: 0, day: 1}",
                "not a valid date",
            ),
            (
                "$date::{year: 10000, month: 1, day: 1}",
                "field year",
            ),
            (
                "$date::{year: 2021, month: 8}",
                "has no field day",
            ),
            (
                "$date::{year: 2021, month: 8, day: 22, hour: 1}",
                "unexpected field",
            ),
            (
                "$date::{year: 2021, month: 8, day: 22, day: 22}",
                "repeats the field day",
            ),
            (
                "$date::{year: \"2021\", month: 8, day: 22}",
                "must be an Ion int",
            ),
            (
                "$date::{}",
                "has no field year",
            ),
            (
                "$time::{hour: 24, minute: 0, second: 0., offset: 0}",
                "hour outside of range",
            ),
            (
                "$time::{hour: 280, minute: 0, second: 0.}",
                "hour outside of range",
            ),
            (
                "$time::{hour: 1, minute: 60, second: 0.}",
                "minute outside of range",
            ),
            (
                "$time::{hour: 1, minute: 0, second: 60.}",
                "second outside of range",
            ),
            (
                "$time::{hour: 1, minute: 0, second: 300.}",
                "second outside of range",
            ),
            (
                "$time::{hour: 1, minute: 0, second: -1.}",
                "second outside of range",
            ),
            (
                "$time::{hour: 1, minute: 0, second: 59.9999999999}",
                "second outside of range",
            ),
            (
                "$time::{hour: 1, minute: 0, second: nan}",
                "second outside of range",
            ),
            (
                "$time::{hour: 1, minute: 0, second: 0., timezone_hour: 26}",
                "tz_hour outside of range",
            ),
            (
                "$time::{hour: 1, minute: 0, second: 0., timezone_hour: -26}",
                "tz_hour outside of range",
            ),
            (
                "$time::{hour: 1, minute: 0, second: 0., timezone_minute: 60}",
                "tz_minute outside of range",
            ),
            (
                "$time::{hour: 1, minute: 0, second: 0., timezone_minute: -60}",
                "tz_minute outside of range",
            ),
            (
                "$time::{hour: 12, minute: 11, second: 10.5, offset: 1081}",
                "offset outside of range",
            ),
            (
                "$time::{hour: 12, minute: 11, second: 10.5, offset: -1081}",
                "offset outside of range",
            ),
            (
                "$time::{hour: 12, minute: 11, second: 10.5, offset: 9223372036854775808}",
                "offset outside of range",
            ),
            (
                "$time::{hour: 12, minute: 11, second: 10.5, offset: 1.5}",
                "offset unexpected type",
            ),
            (
                "$time::{hour: 12, minute: 11, second: 10.5, offset: 0, offset: 0}",
                "repeated field",
            ),
            (
                "$time::{hour: 12, minute: 11, second: 10.5, timezone_hour: 5, offset: null}",
                "both `offset` and a time zone part",
            ),
            (
                "$time::{hour: 12, minute: 11, second: 10.5, offset: -90, timezone_minute: 30}",
                "both `offset` and a time zone part",
            ),
            (
                "$timestamp::{year: 2025, month: 1, day: 2, hour: 24, minute: 4, second: 5., offset: null}",
                "not a valid timestamp",
            ),
            (
                "$timestamp::{year: 2025, month: 1, day: 2, hour: 3, minute: 4, second: 5., offset: 1081}",
                "field offset",
            ),
            (
                "$timestamp::{year: 2025, month: 1, day: 2, hour: 3, minute: 4, second: 5., offset: null, zone: 1}",
                "unexpected field",
            ),
            (
                "$timestamp::{year: 2025, month: 1, day: 2}",
                "has no field hour",
            ),
            (
                "$timestamp::{}",
                "has no field year",
            ),
        ] {
            let Err(IonDecodeError::ConversionError(error)) = decode(text) else {
                panic!("no conversion error for {text}");
            };
            assert!(error.contains(reason), "{text}: {error}");
        }
    }

    #[test]
    fn intervals_in_partiql_encoded_ion() {
        use partiql_value::Interval;
        const NS: i128 = 1_000_000_000;
        let decode = |text: &str| decode_ion_text(text, Encoding::PartiqlEncodedAsIon);
        let enc = |v: &Value| encode_ion_text(v, Encoding::PartiqlEncodedAsIon).expect("encode");

        // As partiql-tests writes them: absent fields are 0, an absent sign is `+`.
        let ym = Value::from(Interval::from_months(120));
        assert_eq!(decode("$interval_ym::{ years: 10 }").expect("decode"), ym);
        assert_eq!(
            decode("$interval_ym::{ sign: \"-\", years: 100, months: 3 }").expect("decode"),
            Value::from(Interval::from_months(-1203))
        );
        assert_eq!(decode("$interval_ym::{ months: 120 }").expect("decode"), ym);
        let dt =
            Value::from(Interval::from_nanos(-((41 * 24 + 15) * 3600 * NS + 123_450_000)).unwrap());
        assert_eq!(
            decode("$interval_dt::{ sign: \"-\", days: 41, hours: 15, nanos: 123450000 }")
                .expect("decode"),
            dt
        );
        assert_eq!(
            decode("$interval_dt::{}").expect("decode"),
            Value::from(Interval::from_nanos(0).unwrap())
        );

        // Written whole and normalized, and read back.
        assert_eq!(
            enc(&ym),
            "$interval_ym::{sign: \"+\", years: 10, months: 0}"
        );
        assert_eq!(
            enc(&dt),
            "$interval_dt::{sign: \"-\", days: 41, hours: 15, minutes: 0, seconds: 0, nanos: 123450000}"
        );
        for v in [&ym, &dt] {
            assert_eq!(&decode(&enc(v)).expect("round trip"), v);
        }

        // Not an interval.
        for bad in [
            "$interval_ym::{ days: 1 }",
            "$interval_ym::{ years: -1 }",
            "$interval_ym::{ years: 1.5 }",
            "$interval_ym::{ years: 1, years: 2 }",
            "$interval_ym::{ sign: \"*\" }",
            "$interval_ym::{ sign: null }",
            "$interval_dt::{ days: 99999999999999999999 }",
            "$interval_ym::{ years: 9223372036854775807 }",
        ] {
            assert!(decode(bad).is_err(), "{bad}");
        }

        // The most negative intervals read back too.
        for most in [
            Interval::from_months(i64::MIN),
            Interval::from_nanos(i128::from(i64::MIN) * 1_000_000_000).unwrap(),
            Interval::from_months(i64::MAX),
        ] {
            let v = Value::from(most);
            assert_eq!(decode(&enc(&v)).expect("round trip"), v, "{most:?}");
        }

        // Plain Ion has no interval.
        assert!(encode_ion_text(&ym, Encoding::Ion).is_err());
        // There, the annotation is not read as an interval.
        assert_eq!(
            decode_ion_text("$interval_ym::{ years: 10 }", Encoding::Ion).expect("decode"),
            Value::from(tuple![("years", 10)])
        );
    }

    #[test]
    fn partiql_value_from_ion() {
        assert_ion(
            "null",
            ion_rs_old::element::Value::Null(IonType::Null),
            Value::Null,
        );

        // bool
        assert_ion("true", ion_rs_old::element::Value::Bool(true), true);
        assert_ion("false", ion_rs_old::element::Value::Bool(false), false);

        // int
        assert_ion("42", ion_rs_old::element::Value::Int(Int::I64(42)), 42);
        assert_ion("-5", ion_rs_old::element::Value::Int(Int::I64(-5)), -5);

        // float
        assert_ion("1.1e0", ion_rs_old::element::Value::Float(1.1), 1.1);

        // decimal
        assert_ion(
            "1.",
            ion_rs_old::element::Value::Decimal(Decimal::new(1, 0)),
            dec!(1),
        );

        // text
        assert_ion(
            "'foo'",
            ion_rs_old::element::Value::String(Str::from("foo")),
            "foo",
        );
        assert_ion(
            "\"foo\"",
            ion_rs_old::element::Value::String(Str::from("foo")),
            "foo",
        );

        // datetime
        assert_ion(
            "2017-01-01T01:02:03.4+00:30",
            ion_rs_old::element::Value::Timestamp(
                Timestamp::with_ymd_hms_millis(2017, 1, 1, 1, 2, 3, 400)
                    .build_at_offset(30)
                    .expect("ion timestamp"),
            ),
            DateTime::from_ymdhms_nano_offset_minutes(
                2017,
                NonZeroU8::new(1).unwrap(),
                1,
                1,
                2,
                3,
                400_000_000,
                Some(30),
            ),
        );
        assert_ion(
            "2017-01-01T01:02:03.4-00:00",
            ion_rs_old::element::Value::Timestamp(
                Timestamp::with_ymd_hms_millis(2017, 1, 1, 1, 2, 3, 400)
                    .build_at_unknown_offset()
                    .expect("ion timestamp"),
            ),
            DateTime::from_ymdhms_nano_offset_minutes(
                2017,
                NonZeroU8::new(1).unwrap(),
                1,
                1,
                2,
                3,
                400_000_000,
                None,
            ),
        );

        // lob
        assert_ion(
            "{{ +AB/ }}",
            ion_rs_old::element::Value::Blob(Bytes::from(vec![248, 0, 127])),
            Value::Blob(Box::new(vec![248, 0, 127])),
        );
        assert_ion(
            "{{ \"CLOB of text.\" }}",
            ion_rs_old::element::Value::Clob(Bytes::from("CLOB of text.")),
            Value::Blob(Box::new("CLOB of text.".bytes().collect_vec())),
        );

        // list
        assert_ion(
            "[1,2,\"3\"]",
            ion_rs_old::element::Value::List(Sequence::new([
                ion_rs_old::element::Value::Int(Int::I64(1)),
                ion_rs_old::element::Value::Int(Int::I64(2)),
                ion_rs_old::element::Value::String(Str::from("3")),
            ])),
            list![1, 2, "3"],
        );

        // struct
        assert_ion(
            "{\"k\": [1,2,3]}",
            ion_rs_old::element::Value::Struct(
                Struct::builder()
                    .with_field("k", ion_rs_old::element::List(Sequence::new([1, 2, 3])))
                    .build(),
            ),
            tuple![("k", list![1, 2, 3])],
        );
    }

    #[test]
    fn partiql_value_from_partiql_encoded_ion() {
        assert_partiql_encoded_ion(
            "null",
            ion_rs_old::element::Value::Null(IonType::Null),
            Value::Null,
        );
        assert_partiql_encoded_ion(
            "$missing::null",
            ion_rs_old::element::Value::Null(IonType::Null).with_annotations(["$missing"]),
            Value::Missing,
        );

        // bool
        assert_partiql_encoded_ion("true", ion_rs_old::element::Value::Bool(true), true);
        assert_partiql_encoded_ion("false", ion_rs_old::element::Value::Bool(false), false);

        // int
        assert_partiql_encoded_ion("42", ion_rs_old::element::Value::Int(Int::I64(42)), 42);
        assert_partiql_encoded_ion("-5", ion_rs_old::element::Value::Int(Int::I64(-5)), -5);

        // float
        assert_partiql_encoded_ion("1.1e0", ion_rs_old::element::Value::Float(1.1), 1.1);

        // decimal
        assert_partiql_encoded_ion(
            "1.",
            ion_rs_old::element::Value::Decimal(Decimal::new(1, 0)),
            dec!(1),
        );

        // text
        assert_partiql_encoded_ion(
            "'foo'",
            ion_rs_old::element::Value::String(Str::from("foo")),
            "foo",
        );
        assert_partiql_encoded_ion(
            "\"foo\"",
            ion_rs_old::element::Value::String(Str::from("foo")),
            "foo",
        );

        // datetime
        assert_partiql_encoded_ion(
            "2017-01-01T01:02:03.4+00:30",
            ion_rs_old::element::Value::Timestamp(
                Timestamp::with_ymd_hms_millis(2017, 1, 1, 1, 2, 3, 400)
                    .build_at_offset(30)
                    .expect("ion timestamp"),
            ),
            DateTime::from_ymdhms_nano_offset_minutes(
                2017,
                NonZeroU8::new(1).unwrap(),
                1,
                1,
                2,
                3,
                400_000_000,
                Some(30),
            ),
        );
        assert_partiql_encoded_ion(
            "2017-01-01T01:02:03.4-00:00",
            ion_rs_old::element::Value::Timestamp(
                Timestamp::with_ymd_hms_millis(2017, 1, 1, 1, 2, 3, 400)
                    .build_at_unknown_offset()
                    .expect("ion timestamp"),
            ),
            DateTime::from_ymdhms_nano_offset_minutes(
                2017,
                NonZeroU8::new(1).unwrap(),
                1,
                1,
                2,
                3,
                400_000_000,
                None,
            ),
        );
        assert_partiql_encoded_ion(
            "$time::{ hour: 12, minute: 11, second: 10.08}",
            ion_rs_old::element::Value::Struct(
                Struct::builder()
                    .with_fields([
                        ("hour", ion_rs_old::element::Value::Int(Int::I64(12))),
                        ("minute", ion_rs_old::element::Value::Int(Int::I64(11))),
                        ("second", ion_rs_old::element::Value::Float(10.08)),
                    ])
                    .build(),
            )
            .with_annotations(["$time"]),
            DateTime::from_hms_nano(12, 11, 10, 80_000_000),
        );
        assert_partiql_encoded_ion(
            "$time::{ hour: 12, minute: 11, second: 10.08, timezone_hour: 0, timezone_minute: 30}",
            ion_rs_old::element::Value::Struct(
                Struct::builder()
                    .with_fields([
                        ("hour", ion_rs_old::element::Value::Int(Int::I64(12))),
                        ("minute", ion_rs_old::element::Value::Int(Int::I64(11))),
                        ("second", ion_rs_old::element::Value::Float(10.08)),
                        (
                            "timezone_hour",
                            ion_rs_old::element::Value::Int(Int::I64(0)),
                        ),
                        (
                            "timezone_minute",
                            ion_rs_old::element::Value::Int(Int::I64(30)),
                        ),
                    ])
                    .build(),
            )
            .with_annotations(["$time"]),
            DateTime::from_hms_nano_tz(12, 11, 10, 80_000_000, None, Some(30)),
        );
        assert_partiql_encoded_ion(
            "$date::1957-05-25T",
            ion_rs_old::element::Value::Timestamp(
                Timestamp::with_ymd(1957, 5, 25)
                    .build()
                    .expect("ion timestamp"),
            )
            .with_annotations(["$date"]),
            DateTime::from_ymd(1957, NonZeroU8::new(5).unwrap(), 25),
        );

        // lob
        assert_partiql_encoded_ion(
            "{{ +AB/ }}",
            ion_rs_old::element::Value::Blob(Bytes::from(vec![248, 0, 127])),
            Value::Blob(Box::new(vec![248, 0, 127])),
        );
        assert_partiql_encoded_ion(
            "{{ \"CLOB of text.\" }}",
            ion_rs_old::element::Value::Clob(Bytes::from("CLOB of text.")),
            Value::Blob(Box::new("CLOB of text.".bytes().collect_vec())),
        );

        // list
        assert_partiql_encoded_ion(
            "[1,2,\"3\"]",
            ion_rs_old::element::Value::List(Sequence::new([
                ion_rs_old::element::Value::Int(Int::I64(1)),
                ion_rs_old::element::Value::Int(Int::I64(2)),
                ion_rs_old::element::Value::String(Str::from("3")),
            ])),
            list![1, 2, "3"],
        );

        // bag
        assert_partiql_encoded_ion(
            "$bag::[1,2,\"3\", null, $missing::null]",
            ion_rs_old::element::Value::List(Sequence::new::<Element, _>([
                ion_rs_old::element::Value::Int(Int::I64(1)).into(),
                ion_rs_old::element::Value::Int(Int::I64(2)).into(),
                ion_rs_old::element::Value::String(Str::from("3")).into(),
                ion_rs_old::element::Value::Null(IonType::Null).into(),
                ion_rs_old::element::Value::Null(IonType::Null).with_annotations(["$missing"]),
            ]))
            .with_annotations(["$bag"]),
            bag![1, 2, "3", Value::Null, Value::Missing],
        );

        // struct
        assert_partiql_encoded_ion(
            "{\"k\": []}",
            ion_rs_old::element::Value::Struct(
                Struct::builder()
                    .with_field(
                        "k",
                        ion_rs_old::element::List(Sequence::new::<Element, _>([])),
                    )
                    .build(),
            ),
            tuple![("k", list![])],
        );
        assert_partiql_encoded_ion(
            "{\"k\": [1,2,3]}",
            ion_rs_old::element::Value::Struct(
                Struct::builder()
                    .with_field("k", ion_rs_old::element::List(Sequence::new([1, 2, 3])))
                    .build(),
            ),
            tuple![("k", list![1, 2, 3])],
        );
    }

    fn decode_graph(contents: &str) -> IonDecodeResult {
        decode_ion_text(contents, Encoding::PartiqlEncodedAsIon)
    }

    #[test]
    fn graph_literals_decode() {
        use partiql_value::{EdgeDirection, Graph, GraphBuilder};
        let empty = decode_graph("$graph::{nodes: [], edges: []}").expect("empty graph");
        assert_eq!(
            empty,
            Value::from(Graph::from(GraphBuilder::new().build().unwrap()))
        );

        let g = decode_graph(
            "$graph::{nodes: [{id: a, labels: [\"L\"], payload: 1}, {id: b}], \
             edges: [{id: e, ends: (a <- b)}, {id: u, labels: [\"M\"], ends: (a -- b), payload: \"x\"}]}",
        )
        .expect("graph");
        let want = GraphBuilder::new()
            .node("a", ["L"], Some(Value::from(1)))
            .node("b", [] as [&str; 0], None)
            .edge(
                "e",
                "b",
                "a",
                [] as [&str; 0],
                None,
                EdgeDirection::Directed,
            )
            .edge(
                "u",
                "b",
                "a",
                ["M"],
                Some(Value::from("x")),
                EdgeDirection::Undirected,
            )
            .build()
            .unwrap();
        assert_eq!(g, Value::from(Graph::from(want)));
    }

    #[test]
    fn invalid_graph_literals_are_errors() {
        let lists =
            "invalid graph: a graph has one `nodes` list and one `edges` list, and no other field";
        let ends = "invalid graph: the `ends` of edge 0 are not (a -> b), (a <- b) or (a -- b)";
        for (ion, msg) in [
            ("$graph::{}", lists),
            ("$graph::{nodes: []}", lists),
            ("$graph::{edges: []}", lists),
            ("$graph::{nodes: [], edges: [], nodes: []}", lists),
            ("$graph::{nodes: [], edges: [], extra: []}", lists),
            ("$graph::{nodes: {}, edges: []}", lists),
            // Messages name positions, never ids
            (
                "$graph::{nodes: [{id: a}, {id: a}], edges: []}",
                "invalid graph: node 0 and node 1 have the same id",
            ),
            (
                "$graph::{nodes: [{id: a}], edges: [{id: a, ends: (a -> a)}]}",
                "invalid graph: node 0 and edge 0 have the same id",
            ),
            (
                "$graph::{nodes: [{id: a}], edges: [{id: e, ends: (a -> z)}]}",
                "invalid graph: edge 0 names an endpoint that is not a node",
            ),
            (
                "$graph::{nodes: [{id: a}, {id: b}], edges: [{id: e, ends: (a -> b)}, {id: f, ends: (e -- a)}]}",
                "invalid graph: edge 1 names an endpoint that is not a node",
            ),
            ("$graph::{nodes: [{id: a}], edges: [{id: e, ends: (a => a)}]}", ends),
            ("$graph::{nodes: [{id: a}], edges: [{id: e, ends: (a ->)}]}", ends),
            ("$graph::{nodes: [{id: a}], edges: [{id: e, ends: ()}]}", ends),
            ("$graph::{nodes: [{id: a}], edges: [{id: e, ends: (a -> a a)}]}", ends),
            ("$graph::{nodes: [{id: a}], edges: [{id: e, ends: (a 1 a)}]}", ends),
            // The direction is a symbol, not a string
            (r#"$graph::{nodes: [{id: a}], edges: [{id: e, ends: (a "->" a)}]}"#, ends),
            (
                "$graph::{nodes: [{id: a, id: b}], edges: []}",
                "invalid graph: node 0 has `id` twice",
            ),
            (
                "$graph::{nodes: [{id: a}, {id: b, ends: (a -> a)}], edges: []}",
                "invalid graph: node 1 has a field it cannot have",
            ),
            (
                "$graph::{nodes: [{id: a, weight: 1}], edges: []}",
                "invalid graph: node 0 has a field it cannot have",
            ),
            (
                "$graph::{nodes: [{id: 1}], edges: []}",
                "invalid graph: node 0 has `id` of the wrong type",
            ),
            (
                "$graph::{nodes: [{id: a, labels: [x]}], edges: []}",
                "invalid graph: a label of node 0 is not a string",
            ),
            ("$graph::{nodes: [{labels: []}], edges: []}", "invalid graph: node 0 has no `id`"),
            ("$graph::{nodes: [1], edges: []}", "invalid graph: node 0 is not a struct"),
            (
                "$graph::{nodes: [{id: a}], edges: [{id: e}]}",
                "invalid graph: edge 0 has no `ends`",
            ),
            (
                "$graph::{nodes: [{id: a}], edges: [{id: e, ends: [a, '->', a]}]}",
                "invalid graph: edge 0 has `ends` of the wrong type",
            ),
        ] {
            let err = decode_graph(ion).expect_err(ion);
            assert!(
                matches!(&err, IonDecodeError::ConversionError(m) if m == msg),
                "{ion}: {err:?}"
            );
        }
    }

    /// Ids may be strings, and a payload may be `null` or `$missing::null`: three kinds of
    /// payload that stay apart.
    #[test]
    fn graph_ids_and_null_payloads() {
        use partiql_value::{EdgeDirection, Graph, GraphBuilder};
        let g = decode_graph(
            r#"$graph::{nodes: [{id: "a b", payload: null}, {id: b, payload: $missing::null}, {id: c}],
                        edges: [{id: "e", ends: ("a b" -> b)}]}"#,
        )
        .expect("graph");
        let want = GraphBuilder::new()
            .node("a b", [] as [&str; 0], Some(Value::Null))
            .node("b", [] as [&str; 0], Some(Value::Missing))
            .node("c", [] as [&str; 0], None)
            .edge(
                "e",
                "a b",
                "b",
                [] as [&str; 0],
                None,
                EdgeDirection::Directed,
            )
            .build()
            .unwrap();
        assert_eq!(g, Value::from(Graph::from(want)));
    }

    /// A graph writes in the shape the reader takes, and reads back equal. Plain Ion has no
    /// graph type.
    #[test]
    fn graphs_round_trip_in_partiql_encoded_ion() {
        use partiql_value::{bag, tuple, DateTime, EdgeDirection, Graph, GraphBuilder};
        let g = GraphBuilder::new()
            .node(
                "a",
                ["Person", "Admin"],
                Some(Value::from(tuple![("w", bag![1, 2])])),
            )
            .node("b", [] as [&str; 0], Some(Value::Null))
            .node("c c", ["Person"], Some(Value::Missing))
            .node("d", [] as [&str; 0], None)
            .edge(
                "e",
                "a",
                "b",
                ["Knows"],
                Some(Value::from(1.5)),
                EdgeDirection::Directed,
            )
            .edge(
                "f",
                "c c",
                "a",
                [] as [&str; 0],
                None,
                EdgeDirection::Undirected,
            )
            .edge(
                "g",
                "d",
                "d",
                ["Self"],
                Some(Value::from(DateTime::from_hms_nano_tz(
                    1,
                    2,
                    3,
                    0,
                    Some(1),
                    None,
                ))),
                EdgeDirection::Directed,
            )
            .build()
            .unwrap();
        let g = Value::from(Graph::from(g));
        let text = encode_ion_text(&g, Encoding::PartiqlEncodedAsIon).expect("encode");
        assert!(
            text.starts_with(r#"$graph::{nodes: [{id: a, labels: ["Admin", "Person"], payload: "#),
            "{text}"
        );
        assert!(text.contains("ends: (a '->' b)"), "{text}");
        assert!(text.contains("ends: ('c c' '--' a)"), "{text}");
        assert!(text.contains("{id: d, labels: []}"), "{text}");
        assert!(text.contains("payload: $missing::null"), "{text}");
        assert_eq!(decode_graph(&text).expect("decode"), g, "{text}");
        let err = encode_ion_text(&g, Encoding::Ion).expect_err("plain Ion");
        assert_eq!(err, IonEncodeError::UnsupportedType("graph"));

        // Ids that are Ion keywords, symbol ids or operators write quoted and read back
        let mut tricky = GraphBuilder::new();
        let ids = ["$0", "null", "->", "true", "nan", "$ion_1_0", "", "a'b"];
        for id in ids {
            tricky = tricky.node(id, [] as [&str; 0], None);
        }
        let tricky = tricky
            .edge(
                "--",
                "$0",
                "->",
                [] as [&str; 0],
                None,
                EdgeDirection::Directed,
            )
            .build()
            .unwrap();
        let tricky = Value::from(Graph::from(tricky));
        let text = encode_ion_text(&tricky, Encoding::PartiqlEncodedAsIon).expect("encode");
        assert_eq!(decode_graph(&text).expect("decode"), tricky, "{text}");
    }

    /// The public reader works on a plain Ion stream too. Its depth limit counts levels below
    /// the `$graph` struct, the graph's own included, and refuses `$ion::` payloads.
    #[test]
    fn decode_graph_reads_one_graph_with_a_depth_limit() {
        use ion_rs_old::IonReader;
        // The payload is 3 levels below the struct, so the `1` inside 40 lists is 43 below
        let deep = format!(
            "{{g: $graph::{{nodes: [{{id: a, payload: {}1{}}}], edges: []}}}}",
            "[".repeat(40),
            "]".repeat(40)
        );
        let read = |text: &str, max_depth| {
            let mut reader = ion_rs_old::ReaderBuilder::new().build(text).unwrap();
            reader.next().unwrap();
            reader.step_in().unwrap();
            reader.next().unwrap();
            assert!(crate::decode::is_graph(&reader));
            crate::decode::decode_graph(&mut reader, max_depth)
        };
        assert_eq!(
            read(&deep, None).expect("no limit").topology().node_count(),
            1
        );
        assert_eq!(
            read(&deep, Some(43))
                .expect("at the limit")
                .topology()
                .node_count(),
            1
        );
        assert_eq!(
            read(&deep, Some(42)).expect_err("past the limit"),
            IonDecodeError::TooDeep(42)
        );
        // A null payload at the limit counts too
        let null = "{g: $graph::{nodes: [{id: a, payload: null}], edges: []}}";
        assert!(read(null, Some(3)).is_ok());
        assert_eq!(
            read(null, Some(2)).expect_err("past the limit"),
            IonDecodeError::TooDeep(2)
        );
        // An `$ion::` payload would be read whole, so a limit refuses it
        let boxed = "{g: $graph::{nodes: [{id: a, payload: $ion::[[1]]}], edges: []}}";
        assert!(read(boxed, None).is_ok());
        assert_eq!(
            read(boxed, Some(100)).expect_err("boxed Ion"),
            IonDecodeError::BoxedUnderDepthLimit
        );
    }

    /// Text for an Ion decimal at every edge of the exponent and coefficient ranges.
    const EXTREME_DECIMALS: [&str; 10] = [
        "1d100000",
        "1d-100000",
        "-15d100000",
        "1d9223372036854775807",
        "1.5d9223372036854775807",
        "-0d9223372036854775807",
        "1d-9223372036854775808",
        "-0d-9223372036854775808",
        "123456789012345678901234567890123456789d0",
        "123456789012345678901234567890123456789d-9223372036854775808",
    ];

    /// The value of `ion` read by ion-rs 1.0, as for an Ion literal in a query, or `None` when
    /// ion-rs 1.0 can't read `ion`.
    fn lower_boxed(ion: &str) -> Option<DatumLowerResult<Value>> {
        let typ = BoxedIonType::default().to_dyn_type_tag();
        Variant::new(ion, typ).ok().map(DatumLower::into_lower)
    }

    fn convert_decimal(d: IonDecimal) -> DatumLowerResult<()> {
        ToPartiqlValue::<IonElement>::into_partiql_value(d).map(|_| ())
    }

    fn assert_conversion_error(ion: &str, err: impl std::fmt::Display) {
        let err = err.to_string();
        assert!(err.contains("bad decimal conversion"), "{ion}: {err}");
    }

    #[test]
    fn extreme_decimals_are_errors() {
        for ion in EXTREME_DECIMALS {
            for encoding in [Encoding::Ion, Encoding::PartiqlEncodedAsIon] {
                let err = decode_ion_text(ion, encoding).expect_err(ion);
                assert!(
                    matches!(err, IonDecodeError::ConversionError(_)),
                    "{ion}: {err:?}"
                );
            }
            // ion-rs 1.0 can't read an exponent of `i64::MIN`
            if let Some(lowered) = lower_boxed(ion) {
                assert_conversion_error(ion, lowered.expect_err(ion));
            }
        }
        // Ion data in a `$ion` box is lowered with ion-rs 1.0
        for ion in [
            "1d100000",
            "1d-100000",
            "123456789012345678901234567890123456789d0",
        ] {
            let boxed =
                decode_ion_text(&format!("$ion::{ion}"), Encoding::PartiqlEncodedAsIon).expect(ion);
            assert_conversion_error(ion, boxed.into_lower().expect_err(ion));
        }
        for exponent in [i64::MAX, i64::MIN, 29, -100_000] {
            let err = convert_decimal(IonDecimal::new(1, exponent)).expect_err("out of range");
            assert_conversion_error(&format!("1d{exponent}"), err);
        }
    }

    #[test]
    fn decimals_in_range_still_convert() {
        for (ion, expected) in [
            ("1.5", dec!(1.5)),
            ("-0.0", dec!(-0.0)),
            ("15d1", dec!(150)),
            ("1d28", dec!(10000000000000000000000000000)),
            // A long fraction is rounded to 28 digits, as before
            (
                "1.2345678901234567890123456789012",
                dec!(1.2345678901234567890123456789),
            ),
        ] {
            let expected = Value::from(expected);
            for encoding in [Encoding::Ion, Encoding::PartiqlEncodedAsIon] {
                assert_eq!(
                    decode_ion_text(ion, encoding).expect(ion),
                    expected,
                    "{ion}"
                );
            }
            let lowered = lower_boxed(ion).expect(ion).expect(ion);
            assert_eq!(lowered, expected, "{ion}");
        }
    }

    /// SplitMix64, a small generator whose output is fixed by its definition.
    struct SplitMix64(u64);

    impl SplitMix64 {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
    }

    /// Random decimals, with coefficients of up to 80 digits and exponents anywhere in `i64`,
    /// never panic, whether decoded or lowered from a `$ion` box.
    #[test]
    fn random_decimals_never_panic() {
        let mut rng = SplitMix64(7);
        for _ in 0..5_000 {
            let len = 1 + (rng.next() % 80) as usize;
            let digits: String = (0..len)
                .map(|_| char::from(b'0' + (rng.next() % 10) as u8))
                .collect();
            let sign = if rng.next() % 2 == 0 { "" } else { "-" };
            let exponent = match rng.next() % 4 {
                0 => (rng.next() % 81) as i64 - 40,
                1 => i64::MAX - (rng.next() % 100) as i64,
                2 => i64::MIN + (rng.next() % 100) as i64,
                _ => rng.next() as i64,
            };
            let ion = format!("{sign}{digits}d{exponent}");
            for encoding in [Encoding::Ion, Encoding::PartiqlEncodedAsIon] {
                let _ = decode_ion_text(&ion, encoding);
            }
            let _ = lower_boxed(&ion);
            let coefficient = i64::try_from(rng.next() >> 1).expect("63 bits");
            let _ = convert_decimal(IonDecimal::new(coefficient, exponent));
        }
    }

    fn old_decimal(ion: &str) -> Decimal {
        let mut reader = ReaderBuilder::new().build(ion).unwrap();
        reader.next().unwrap();
        reader.read_decimal().unwrap()
    }

    #[test]
    fn ion_decimal_exponent_reads_every_exponent_but_the_lowest() {
        for (ion, exponent) in [
            ("1.50", Some(-2)),
            ("7d28", Some(28)),
            ("0d9223372036854775807", Some(i64::MAX)),
            ("1d-9223372036854775807", Some(i64::MIN + 1)),
            ("1d-9223372036854775808", None),
        ] {
            assert_eq!(ion_decimal_exponent(&old_decimal(ion)), exponent, "{ion}");
        }
    }
}
