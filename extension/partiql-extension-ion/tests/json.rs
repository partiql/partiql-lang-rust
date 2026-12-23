//! Values of type JSON in PartiQL-encoded Ion, `$json`. The first tests port PLK's
//! `test/partiql-tests-runner/src/test/kotlin/org/partiql/runner/io/JsonAnnotationTest.kt` (v1.9.0), with its
//! expected values copied.

use ion_rs_old::element::writer::TextKind;
use ion_rs_old::{Int, IonReader, IonType, IonWriter, StreamItem};
use num_bigint::{BigInt, BigUint};
use partiql_extension_ion::decode::{
    decode_json, is_json, IonDecodeError, IonDecodeResult, IonDecoderBuilder, IonDecoderConfig,
};
use partiql_extension_ion::encode::{IonEncodeError, IonEncoderBuilder, IonEncoderConfig};
use partiql_extension_ion::Encoding;
use partiql_value::datum::Datum;
use partiql_value::json::{JsonBuilder, JsonDecimal, JsonItem, JsonKind, JsonScalar};
use partiql_value::Value;
use std::time::{Duration, Instant};

fn decode(ion: &str) -> IonDecodeResult {
    let reader = ion_rs_old::ReaderBuilder::new().build(ion)?;
    let mut iter = IonDecoderBuilder::new(
        IonDecoderConfig::default().with_mode(Encoding::PartiqlEncodedAsIon),
    )
    .build(reader)?;
    iter.next().expect("one value")
}

fn read(ion: &str) -> JsonItem {
    match decode(ion) {
        Ok(Value::Json(j)) => *j,
        other => panic!("{ion} read as {other:?}"),
    }
}

fn encode(value: &Value, encoding: Encoding) -> Result<String, IonEncodeError> {
    let mut buf = vec![];
    let mut writer = ion_rs_old::TextWriterBuilder::new(TextKind::Compact)
        .build(&mut buf)
        .expect("writer");
    let mut encoder = IonEncoderBuilder::new(IonEncoderConfig::default().with_mode(encoding))
        .build(&mut writer)?;
    encoder.write_value(value)?;
    drop(encoder);
    drop(writer);
    Ok(String::from_utf8(buf).expect("utf-8"))
}

fn error_message(ion: &str) -> String {
    match decode(ion) {
        Err(e @ IonDecodeError::InvalidJson(_)) => e.to_string(),
        other => panic!("{ion} should be an invalid $json value, got {other:?}"),
    }
}

/// The name of a scalar's type, as PLK's `PType` names it.
fn type_name(item: &JsonItem) -> &'static str {
    match item.scalar() {
        Some(JsonScalar::String(_)) => "STRING",
        Some(JsonScalar::Bool(_)) => "BOOL",
        Some(JsonScalar::Int(_)) => "INTEGER",
        Some(JsonScalar::BigInt(_)) => "BIGINT",
        Some(JsonScalar::Decimal(_)) => "DECIMAL",
        Some(JsonScalar::Double(_)) => "DOUBLE",
        Some(JsonScalar::Date(_)) => "DATE",
        Some(JsonScalar::Time(_)) => "TIME",
        Some(JsonScalar::TimeTz(..)) => "TIMEZ",
        Some(JsonScalar::Timestamp(..)) => "TIMESTAMP",
        Some(JsonScalar::TimestampTz(..)) => "TIMESTAMPZ",
        _ => "not a scalar",
    }
}

fn decimal(item: &JsonItem) -> (u16, u16) {
    match item.scalar() {
        Some(JsonScalar::Decimal(d)) => (d.precision(), d.scale()),
        other => panic!("not a decimal: {other:?}"),
    }
}

#[test]
fn reads_an_object_with_repeated_keys_in_order() {
    let v = read("$json::{ a: 1, b: null, a: 2 }");
    assert_eq!(v.kind(), JsonKind::Object);
    let members: Vec<_> = v.members().collect();
    let names: Vec<&str> = members.iter().map(|(k, _)| *k).collect();
    assert_eq!(names, ["a", "b", "a"]);
    assert_eq!(members[1].1.kind(), JsonKind::Null);
}

#[test]
fn integers_are_int_up_to_32_bits_then_bigint() {
    let v = read("$json::[2147483647, -2147483648, 2147483648, -2147483649, 9223372036854775807, -9223372036854775808]");
    let types: Vec<_> = v.elements().map(|e| type_name(&e)).collect();
    assert_eq!(
        types,
        ["INTEGER", "INTEGER", "BIGINT", "BIGINT", "BIGINT", "BIGINT"]
    );
}

#[test]
fn other_numbers_get_the_type_of_the_same_literal() {
    let v = read("$json::[9223372036854775808., 10.5, 0.000, 1e3]");
    let types: Vec<_> = v.elements().map(|e| type_name(&e)).collect();
    assert_eq!(types, ["DECIMAL", "DECIMAL", "DECIMAL", "DOUBLE"]);
    assert_eq!(decimal(&v.get(2).unwrap()).1, 3);
}

#[test]
fn null_is_sql_json_null() {
    let v = decode("$json::null").unwrap();
    assert!(matches!(&v, Value::Json(j) if j.kind() == JsonKind::Null));
    assert!(!v.is_null());
}

#[test]
fn datetimes_at_the_top_and_inside() {
    assert_eq!(
        type_name(&read("$json::$date::{ year: 2024, month: 1, day: 1 }")),
        "DATE"
    );
    let v = read("$json::{ d: $date::{ year: 2024, month: 1, day: 1 } }");
    assert_eq!(type_name(&v.members().next().unwrap().1), "DATE");
}

#[test]
fn a_null_offset_has_no_time_zone() {
    let time =
        |o: &str| format!("$json::$time::{{ hour: 2, minute: 30, second: 59., offset: {o} }}");
    let ts = |o: &str| {
        format!("$json::$timestamp::{{ year: 2024, month: 1, day: 1, hour: 2, minute: 30, second: 59., offset: {o} }}")
    };
    assert_eq!(type_name(&read(&time("null"))), "TIME");
    assert_eq!(type_name(&read(&time("0"))), "TIMEZ");
    assert_eq!(type_name(&read(&ts("null"))), "TIMESTAMP");
    assert_eq!(type_name(&read(&ts("0"))), "TIMESTAMPZ");
    assert_ne!(read(&time("0")), read(&time("null")));
    assert_ne!(read(&ts("0")), read(&ts("null")));
}

/// PLK's 48 rows. Rows 128-130 expect "this runner reads", the runner's text; PLR has the CLI's, "this reader
/// reads". That is the only change.
const INVALID: &[(&str, &str)] = &[
    ("$json::9223372036854775808", "too large for BIGINT"),
    ("$json::1d3", "negative scale"),
    ("$json::1d50000000", "negative scale"),
    ("$json::1d-1000000000", "at most 1000 digits"),
    ("$json::nan", "NaN is not allowed"),
    ("$json::+inf", "Infinity is not allowed"),
    ("$json::-inf", "-Infinity is not allowed"),
    ("$json::abc", "an Ion symbol"),
    ("$json::'abc'", "an Ion symbol"),
    ("$json::null.int", "only an untyped null"),
    ("$json::null.struct", "only an untyped null"),
    ("$json::{ t: 2024-01-01T }", "an Ion timestamp"),
    ("$json::{{ aGVsbG8= }}", "an Ion blob"),
    ("$json::{{ \"clob\" }}", "an Ion clob"),
    ("$json::(1 2)", "an Ion sexp"),
    ("$json::$json::1", "a nested $json"),
    ("$json::[$json::1]", "a nested $json"),
    ("$json::{ a: $json::1 }", "a nested $json"),
    ("$json::[$missing::null]", "[$missing] are not allowed"),
    ("$json::[$bag::[1]]", "[$bag] are not allowed"),
    (
        "$json::[$map::string::integer::[]]",
        "[$map, string, integer] are not allowed",
    ),
    (
        "$json::[$interval_ym::{ years: 1 }]",
        "[$interval_ym] are not allowed",
    ),
    (
        "$json::[$interval_dt::{ days: 1 }]",
        "[$interval_dt] are not allowed",
    ),
    ("$json::[$graph::{}]", "[$graph] are not allowed"),
    ("$json::[a::1]", "[a] are not allowed"),
    (
        "$date::$json::{ year: 2024, month: 1, day: 1 }",
        "must be the outermost annotation",
    ),
    (
        "$json::$date::null",
        "$date must annotate a struct, got null",
    ),
    (
        "$json::$date::\"2024-01-01\"",
        "$date must annotate a struct, got string",
    ),
    (
        "$json::$date::{ year: a::2024, month: 1, day: 1 }",
        "can't have annotations",
    ),
    (
        "$json::$date::{ year: $json::2024, month: 1, day: 1 }",
        "can't have annotations",
    ),
    (
        "$json::$date::{ year: 2024, month: 1 }",
        "$date has no field day",
    ),
    (
        "$json::$date::{ year: 2024, month: 1, day: 1, hour: 1 }",
        "$date has an unexpected field hour",
    ),
    (
        "$json::$date::{ year: 2024, month: 1, day: 1, day: 2 }",
        "repeats the field day",
    ),
    (
        "$json::$date::{ year: 2024, month: 13, day: 1 }",
        "$date is not a valid date",
    ),
    (
        "$json::$date::{ year: 2024, month: 1.0, day: 1 }",
        "must be an Ion int",
    ),
    (
        "$json::$date::{ year: 99999999999, month: 1, day: 1 }",
        "out of range",
    ),
    (
        "$json::$time::{ hour: 2, minute: 30, second: 59, offset: 0 }",
        "must be an Ion decimal",
    ),
    (
        "$json::$time::{ hour: 2, minute: 30, second: 60., offset: 0 }",
        "less than 60",
    ),
    (
        "$json::$time::{ hour: 2, minute: 30, second: 1.0000000001, offset: 0 }",
        "at most 9 digits after the point",
    ),
    (
        "$json::$time::{ hour: 2, minute: 30, second: 1., offset: \"0\" }",
        "must be an Ion int or null",
    ),
    (
        "$json::$time::{ hour: 2, minute: 30, second: 1. }",
        "$time has no field offset",
    ),
    (
        "$json::$time::{ hour: 25, minute: 30, second: 1., offset: 0 }",
        "$time is not a valid time",
    ),
    (
        "$json::$time::{ hour: 2, minute: 30, second: 1., offset: 5000 }",
        "this reader reads the field offset",
    ),
    (
        "$json::$time::{ hour: 2, minute: 30, second: 1., offset: 35791395 }",
        "this reader reads the field offset",
    ),
    (
        "$json::$time::{ hour: 2, minute: 30, second: -0.5, offset: 0 }",
        "this reader reads the field second",
    ),
    (
        "$json::$date::{ year: 0, month: 1, day: 1 }",
        "from 1 to 9999",
    ),
    (
        "$json::$date::{ year: 10000, month: 1, day: 1 }",
        "from 1 to 9999",
    ),
    (
        "$json::$date::{ year: 2023, month: 2, day: 29 }",
        "$date is not a valid date",
    ),
];

#[test]
fn invalid_json_fails_to_load() {
    assert_eq!(INVALID.len(), 48);
    for (ion, reason) in INVALID {
        let message = error_message(ion);
        assert!(
            message.starts_with("Invalid $json value: "),
            "{ion}: {message}"
        );
        assert!(
            message.contains(reason),
            "{ion} was rejected, but for another reason: {message}"
        );
    }
}

#[test]
fn decimals_at_the_limits_load() {
    for ion in [
        "$json::12345678901234567890123456789012345678.", // 38 digits
        "$json::0.00000000000000000000000000000000000001", // scale 38
        "$json::123456789012345678901234567890123456789.", // 39 digits
        "$json::0.000000000000000000000000000000000000001", // scale 39
        "$json::1234567890123456789012345678901234567890.5", // 41 digits
        "$json::1.5d0",
        "$json::1.00d2",
        "$json::1.5d1",
    ] {
        assert_eq!(type_name(&read(ion)), "DECIMAL", "{ion}");
    }
}

#[test]
fn datetimes_at_the_limits_load() {
    for ion in [
        "$json::$date::{ year: 2024, month: 2, day: 29 }",
        "$json::$date::{ year: 1, month: 1, day: 1 }",
        "$json::$date::{ year: 9999, month: 12, day: 31 }",
        "$json::$time::{ hour: 23, minute: 59, second: 59.999999999, offset: 1080 }",
        "$json::$time::{ hour: 0, minute: 0, second: 0., offset: -1080 }",
        "$json::$time::{ hour: 0, minute: 0, second: 5d1, offset: null }",
    ] {
        assert_eq!(read(ion).kind(), JsonKind::Scalar, "{ion}");
    }
}

#[test]
fn error_messages_stay_short() {
    let message = error_message(&format!("$json::{}", "9".repeat(100_000)));
    assert!(message.len() < 200, "{message}");
}

#[test]
fn a_reported_value_reads_back_as_the_same_value() {
    for ion in [
        "$json::{ a: [1, null, \"x\", true], b: { c: 10.50 }, d: 1e3 }",
        "$json::$date::{ year: 2024, month: 1, day: 1 }",
        "$json::[$time::{ hour: 2, minute: 30, second: 59.5, offset: null }, $time::{ hour: 2, minute: 30, second: 59., offset: -480 }]",
        "$json::{ t: $timestamp::{ year: 2024, month: 1, day: 1, hour: 2, minute: 30, second: 0., offset: null } }",
        "$json::$timestamp::{ year: 2024, month: 1, day: 1, hour: 2, minute: 30, second: 0.25, offset: 330 }",
        "$json::null",
    ] {
        let value = decode(ion).unwrap();
        let written = encode(&value, Encoding::PartiqlEncodedAsIon).unwrap();
        assert!(written.starts_with("$json::"), "{ion} was written as {written}");
        let reread = decode(&written).unwrap();
        assert_eq!(reread, value, "{ion} was written as {written}");
    }
}

// PLR's own tests.

#[test]
fn json_must_be_the_outermost_annotation() {
    let message = error_message("a::$json::1");
    assert_eq!(
        message,
        "Invalid $json value: $json must be the outermost annotation, got [a, $json]"
    );
    assert!(error_message("$ion::$json::1").contains("must be the outermost annotation"));
    assert!(error_message("$bag::$json::[1]").contains("must be the outermost annotation"));
    assert!(error_message("$missing::$json::null").contains("must be the outermost annotation"));
}

#[test]
fn json_inside_a_partiql_value_is_a_value_of_type_json() {
    let v = decode("{ a: $json::{ b: 1 }, c: $bag::[$json::null, 2] }").unwrap();
    let Value::Tuple(t) = &v else { panic!("{v:?}") };
    assert!(matches!(
        t.get(&partiql_value::BindingsName::CaseSensitive("a".into())),
        Some(Value::Json(_))
    ));
    let c = t.get(&partiql_value::BindingsName::CaseSensitive("c".into()));
    let Some(Value::Bag(c)) = c else {
        panic!("{c:?}")
    };
    let items: Vec<_> = c.iter().collect();
    assert!(matches!(items[0], Value::Json(j) if j.kind() == JsonKind::Null));
    assert_eq!(items[1], &Value::from(2));
    assert!(error_message("{ a: $json::null.int }").contains("only an untyped null"));
}

#[test]
fn a_symbol_with_no_text_is_invalid() {
    for ion in [
        "$json::$0::1",
        "$json::[$0::1]",
        "$0::$json::1",
        "$json::{ $0: 1 }",
        "$json::$time::{ $0: 1 }",
    ] {
        assert!(error_message(ion).contains("must have text"), "{ion}");
    }
}

#[test]
fn a_timestamp_with_a_bad_field_is_invalid() {
    let timestamp = |fields: &str| {
        error_message(&format!(
            "$json::$timestamp::{{ year: 2024, month: 1, day: 1, hour: 2, {fields} }}"
        ))
    };
    for (fields, reason) in [
        (
            "minute: 30, second: 59., offset: 0, zone: 0",
            "$timestamp has an unexpected field zone",
        ),
        ("minute: 30, second: 59.", "$timestamp has no field offset"),
        ("second: 59., offset: 0", "$timestamp has no field minute"),
        (
            "minute: 60, second: 59., offset: 0",
            "$timestamp is not a valid",
        ),
        (
            "minute: 30, second: 59, offset: 0",
            "must be an Ion decimal",
        ),
        ("minute: 30, second: 59., $0: 0", "must have text"),
    ] {
        let message = timestamp(fields);
        assert!(message.contains(reason), "{fields}: {message}");
    }
}

#[test]
fn messages_name_a_few_short_annotations() {
    let long = "é".repeat(40);
    let message = error_message(&format!("$json::'{long}'::1"));
    let shown: String = "é".repeat(32);
    assert!(message.contains(&format!("[{shown}]")), "{message}");
    assert!(!message.contains(&"é".repeat(33)), "{message}");

    let message = error_message("$json::a::b::c::d::e::1");
    assert!(
        message.contains("[a, b, c, ...] are not allowed"),
        "{message}"
    );
}

#[test]
fn nesting_is_capped_at_255() {
    let ok = format!("$json::{}{}", "[".repeat(255), "]".repeat(255));
    assert_eq!(read(&ok).kind(), JsonKind::Array);
    let too_deep = format!("$json::{}{}", "[".repeat(256), "]".repeat(256));
    assert!(error_message(&too_deep).contains("nested deeper than 255"));
}

#[test]
fn decimals_keep_plk_precision_and_scale() {
    // PLK passes max(precision, scale) as the precision (`DatumIonReader.kt:496`).
    assert_eq!(decimal(&read("$json::0.05")), (2, 2));
    assert_eq!(decimal(&read("$json::0.000")), (3, 3));
    assert_eq!(decimal(&read("$json::-0.00")), (2, 2));
    assert_eq!(decimal(&read("$json::0.")), (1, 0));
    assert_eq!(decimal(&read("$json::10.5")), (3, 1));
    assert_eq!(decimal(&read("$json::1.5d1")), (2, 0));
    assert!(matches!(
        read("$json::123456789012345678901234567890123456789.").scalar(),
        Some(JsonScalar::Decimal(JsonDecimal::Exact { .. }))
    ));
    let max = format!("$json::{}.", "9".repeat(1000));
    assert_eq!(decimal(&read(&max)), (1000, 0));
    let max_scale = format!("$json::0.{}", "0".repeat(999) + "1");
    assert_eq!(decimal(&read(&max_scale)), (1000, 1000));
    assert!(error_message(&format!("$json::{}.", "9".repeat(1001))).contains("at most 1000 digits"));
    assert!(
        error_message(&format!("$json::0.{}", "0".repeat(1000) + "1"))
            .contains("at most 1000 digits")
    );
}

/// Fails fast on numbers whose digit work would be large. Without the checks each takes minutes, so the budget
/// leaves room for a debug build on a busy machine.
fn assert_fast(ion: &[u8], reason: &str) {
    let start = Instant::now();
    let result = ion_rs_old::ReaderBuilder::new()
        .build(ion)
        .map_err(IonDecodeError::from)
        .and_then(|reader| {
            IonDecoderBuilder::new(
                IonDecoderConfig::default().with_mode(Encoding::PartiqlEncodedAsIon),
            )
            .build(reader)?
            .next()
            .expect("one value")
        });
    let elapsed = start.elapsed();
    match result {
        Err(e @ IonDecodeError::InvalidJson(_)) => assert!(e.to_string().contains(reason), "{e}"),
        other => panic!("should be an invalid $json value, got {other:?}"),
    }
    assert!(elapsed < Duration::from_secs(30), "took {elapsed:?}");
}

/// `$json::` and then a value, as binary Ion. The text reader parses a long number into a big integer before the
/// decoder sees it, and that takes seconds for a million digits. Binary Ion holds the bytes, so the decoder's own
/// checks are what is timed.
fn binary_json(write: impl FnOnce(&mut ion_rs_old::BinaryWriter<&mut Vec<u8>>)) -> Vec<u8> {
    let mut buf = vec![];
    {
        let mut writer = ion_rs_old::BinaryWriterBuilder::new()
            .build(&mut buf)
            .expect("writer");
        writer.set_annotations(["$json"]);
        write(&mut writer);
        writer.flush().expect("flush");
    }
    buf
}

#[test]
fn huge_numbers_fail_fast() {
    // About a million digits.
    let huge = || BigUint::from_bytes_be(&[0xFF; 415_000]);
    let int = binary_json(|w| w.write_int(&Int::BigInt(BigInt::from(huge()))).unwrap());
    assert_fast(&int, "too large for BIGINT");
    // ion-rs' binary writer refuses a decimal this long, so the decimal is text, and shorter.
    let dec = format!("$json::{}.5", "9".repeat(20_000));
    assert_fast(dec.as_bytes(), "at most 1000 digits");
    for second in [
        "5d1000000000",
        "5d-1000000000",
        "1d-9223372036854775807",
        "1d-9223372036854775808",
        "1d9223372036854775807",
    ] {
        let ion = format!("$json::$time::{{ hour: 0, minute: 0, second: {second}, offset: 0 }}");
        assert_fast(ion.as_bytes(), "this reader reads the field second");
    }
    assert_fast(b"$json::5d-1000000000", "at most 1000 digits");
    assert_fast(b"$json::5d1000000000", "negative scale");
    // An exponent of i64::MIN, whose scale overflows an i64.
    assert_fast(b"$json::1d-9223372036854775808", "at most 1000 digits");
    assert_fast(b"$json::0d-9223372036854775808", "at most 1000 digits");
}

#[test]
fn plain_ion_does_not_write_json() {
    let v = decode("$json::{ a: 1 }").unwrap();
    assert_eq!(
        encode(&v, Encoding::Ion),
        Err(IonEncodeError::UnsupportedType("json"))
    );
}

#[test]
fn every_scalar_round_trips() {
    for ion in [
        "$json::\"x\"",
        "$json::true",
        "$json::-7",
        "$json::-9223372036854775808",
        "$json::-1.5e-3",
        "$json::-12.340",
        "$json::-123456789012345678901234567890123456789.123",
        "$json::$time::{ hour: 23, minute: 59, second: 59.999999999, offset: -1080 }",
        "$json::$timestamp::{ year: 1, month: 1, day: 1, hour: 0, minute: 0, second: 0.000000001, offset: null }",
        "$json::[]",
        "$json::{}",
    ] {
        let value = decode(ion).unwrap();
        let written = encode(&value, Encoding::PartiqlEncodedAsIon).unwrap();
        assert_eq!(decode(&written).unwrap(), value, "{ion} was written as {written}");
    }
    // A datetime is written with `second` trimmed and `offset` in minutes or null.
    let v = decode("$json::$time::{ hour: 2, minute: 30, second: 59.500, offset: null }").unwrap();
    assert_eq!(
        encode(&v, Encoding::PartiqlEncodedAsIon).unwrap(),
        "$json::$time::{hour: 2, minute: 30, second: 59.5, offset: null}"
    );
}

/// What Ion doesn't keep: a small BIGINT's type, and a DECIMAL precision below the scale.
#[test]
fn an_item_can_read_back_with_another_type_or_precision() {
    let round_trip = |build: fn(&mut JsonBuilder)| {
        let mut b = JsonBuilder::new();
        build(&mut b);
        let value = Value::from(b.finish().unwrap());
        read(&encode(&value, Encoding::PartiqlEncodedAsIon).unwrap())
    };
    let v = round_trip(|b| b.bigint(5).unwrap());
    assert_eq!(type_name(&v), "INTEGER");
    let v = round_trip(|b| b.decimal_i128_with_precision(5, 2, 1).unwrap());
    assert_eq!(decimal(&v), (2, 2));
}

/// ion-rs 0.18 writes a control character to text unescaped, and refuses it when it reads.
#[test]
fn a_control_character_does_not_read_back_from_text() {
    let mut b = JsonBuilder::new();
    b.string("a\u{1}").unwrap();
    let value = Value::from(b.finish().unwrap());
    let text = encode(&value, Encoding::PartiqlEncodedAsIon).unwrap();
    assert!(decode(&text).is_err(), "{text:?}");
}

/// Objects and arrays in turn, 255 deep, through the decoder's recursion, on a small thread stack. The builder's
/// node methods are inlined into each frame in an optimized build, so the release build gets the 256 KB stack it
/// must fit in. It needs about 128 KB on an M-series Mac. A debug build's frames are much larger, so it gets 4 MB.
#[test]
fn mixed_nesting_at_the_cap_fits_a_small_stack() {
    let open: String = (0..255)
        .map(|i| if i % 2 == 0 { "{k:" } else { "[" })
        .collect();
    let close: String = (0..255)
        .rev()
        .map(|i| if i % 2 == 0 { "}" } else { "]" })
        .collect();
    let text = format!("$json::{open}null{close}");
    let stack = if cfg!(debug_assertions) {
        4 << 20
    } else {
        256 << 10
    };
    let kind = std::thread::Builder::new()
        .stack_size(stack)
        .spawn(move || read(&text).kind())
        .expect("a thread")
        .join()
        .expect("no panic");
    assert_eq!(kind, JsonKind::Object);
}

/// `is_json` and `decode_json` read a `$json` value inside plain Ion, with the decoder's rules.
#[test]
fn a_json_value_reads_on_its_own_inside_plain_ion() {
    let mut reader = ion_rs_old::ReaderBuilder::new()
        .build("{a: 1, j: $json::{k: [1, null]}, d: $date::$json::1}")
        .expect("reader");
    assert_eq!(
        reader.next().expect("row"),
        StreamItem::Value(IonType::Struct)
    );
    reader.step_in().expect("step in");
    reader.next().expect("a");
    assert!(!is_json(&reader).expect("plain int"));
    let err = decode_json(&mut reader).expect_err("not $json");
    assert_eq!(
        err.to_string(),
        "Invalid $json value: the value is not annotated $json"
    );
    reader.next().expect("j");
    assert!(is_json(&reader).expect("annotated"));
    let item = decode_json(&mut reader).expect("an item");
    assert_eq!(item, read("$json::{k: [1, null]}"));
    reader.next().expect("d");
    let err = is_json(&reader).expect_err("$json is not first");
    assert!(
        err.to_string()
            .contains("$json must be the outermost annotation"),
        "{err}"
    );
    let err = decode_json(&mut reader).expect_err("$json is not first");
    assert!(
        err.to_string()
            .contains("$json must be the outermost annotation"),
        "{err}"
    );
}
