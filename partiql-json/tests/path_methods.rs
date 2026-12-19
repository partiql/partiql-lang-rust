//! A port of PLK 1.9.0's `JsonPathMethodsTest`
//! (`partiql-spi/src/test/kotlin/org/partiql/spi/internal/value/json/path/JsonPathMethodsTest.kt`): the item
//! methods of SQL:2023 §9.46 GR 11g.ii.6 in lax and strict mode. The table keeps PLK's 209 rows in PLK's order, so a
//! diff against PLK's file shows any drop, and each of PLK's other tests follows it in PLK's order.
//!
//! Adapted:
//! - "each conversion checks for an interrupt" becomes a check of each conversion's budget charge: PLR has no
//!   cancellation, so the budget bounds the same loop.
//! - "an out-of-range error shows only a preview of the number": PLR's status keeps no part of the number at all,
//!   only its cause, so the test checks that the reason holds none of its digits.
//! - "keyvalue() gives each object its own id": PLK places one object in an array twice, which a tape can't hold,
//!   because the builder copies bytes. The same object reached twice through `$[0, 0]` gets one id, which is what
//!   PLK's identity rule gives.
//! - The small-stack thread is 512 KB, as in PLK.

mod common;

use common::eval::{json, run, run_limits};
use partiql_json::num::NumericCause;
use partiql_json::path::{compile, EvalError, PathLimits, PathScratch, SqlState};
use partiql_json::{JsonError, JsonLimit};
use partiql_json_item::{JsonBuilder, JsonDate, JsonItem, JsonTime};

/// Each path over a document, and the expected sequence, `error <SQLSTATE>` or `fatal <code>`.
#[rustfmt::skip]
const CASES: &[(&str, &str, &str)] = &[
    // type()
    ("lax $[*].type()", "[null,1,1.5,1e0,\"a\",true,[],{}]", "(\"null\" \"number\" \"number\" \"number\" \"string\" \"boolean\" \"array\" \"object\")"),
    ("lax $.type()", "[1,2]", "(\"array\")"), // type() doesn't unwrap
    ("strict $.type()", "{}", "(\"object\")"),
    ("lax $.a.type()", "{}", "()"),
    // size()
    ("lax $.size()", "[1,2,3]", "(3)"),
    ("lax $.size()", "[]", "(0)"),
    ("lax $.size()", "{\"a\":1}", "(1)"),
    ("lax $.size()", "5", "(1)"),
    ("strict $.size()", "[1,2]", "(2)"),
    ("strict $.size()", "5", "error 22039"),
    ("lax $[*].size()", "[[1,2],3]", "(2 1)"),
    // double()
    ("lax $.double()", "1", "(1.0e)"),
    ("lax $.double()", "1.5", "(1.5e)"),
    ("lax $.double()", "\" -2.5e1 \"", "(-25.0e)"),
    ("lax $.double()", "\"1\"", "(1.0e)"),
    ("lax $.double()", "\"abc\"", "error 22018"),
    ("lax $.double()", "\"1e400\"", "error 22003"),
    ("lax $.double()", "\"NaN\"", "error 22018"),
    ("lax $.double()", "\"0x\"", "error 22018"),
    ("lax $.integer()", "\"1_\"", "error 22018"), // not a T662 literal either
    ("lax $.integer()", "\"0b12\"", "error 22018"),
    ("lax $.double()", "true", "error 22036"),
    ("lax $.double()", "null", "error 22036"),
    ("lax $.double()", "{}", "error 22036"),
    ("lax $.double()", "[1,\"2\"]", "(1.0e 2.0e)"), // lax unwraps
    ("strict $.double()", "[1]", "error 22036"),
    // ceiling(), floor(), abs()
    ("lax $.ceiling()", "1.2", "(2d2,0)"),
    ("lax $.ceiling()", "-1.2", "(-1d2,0)"),
    ("lax $.floor()", "1.8", "(1d2,0)"),
    ("lax $.floor()", "-1.2", "(-2d2,0)"),
    ("lax $.ceiling()", "7", "(7)"),
    ("lax $.floor()", "1.5e0", "(1.0e)"),
    ("lax $.ceiling()", "\"1.5\"", "error 22036"), // numbers only
    ("lax $.abs()", "-3", "(3)"),
    ("lax $.abs()", "-1.50", "(1.50d3,2)"),
    ("lax $.abs()", "-2e0", "(2.0e)"),
    ("lax $.abs()", "-2147483648", "error 22003"), // an INTEGER, as in PartiQL's ABS
    ("lax $.abs()", "-2147483649", "(2147483649L)"),
    ("lax $.abs()", "\"-1\"", "error 22036"),
    ("lax $[*].abs()", "[-1,2]", "(1 2)"),
    // keyvalue()
    ("lax $.keyvalue()", "{\"a\":1,\"b\":[2]}", "({\"key\":\"a\",\"value\":1,\"id\":0} {\"key\":\"b\",\"value\":[2],\"id\":0})"),
    ("lax $.keyvalue()", "{}", "()"),
    ("lax $[*].keyvalue().id", "[{\"a\":1},{\"b\":2}]", "(0 1)"),
    ("lax $.keyvalue()", "{\"a\":1,\"a\":2}", "({\"key\":\"a\",\"value\":1,\"id\":0} {\"key\":\"a\",\"value\":2,\"id\":0})"), // IA072
    ("lax $.keyvalue()", "[{\"a\":1}]", "({\"key\":\"a\",\"value\":1,\"id\":0})"),
    ("strict $.keyvalue()", "[{\"a\":1}]", "error 2203C"),
    ("lax $.keyvalue()", "1", "error 2203C"),
    ("lax $.keyvalue() ? (@.value > 1).key", "{\"a\":1,\"b\":2}", "(\"b\")"),
    // bigint(), integer()
    ("lax $.integer()", "7", "(7)"),
    ("lax $.integer()", "\"7\"", "(7)"),
    ("lax $.integer()", "\" +7 \"", "(7)"),
    ("lax $.integer()", "2.5", "(2)"), // half to even, as PartiQL's CAST rounds a DECIMAL
    ("lax $.integer()", "3.5", "(4)"),
    ("lax $.integer()", "-2.5", "(-2)"),
    ("lax $.integer()", "2.9e0", "(2)"), // truncated, as PartiQL's CAST does a DOUBLE
    ("lax $.integer()", "\"2.5\"", "(2)"),
    ("lax $.integer()", "\"1e2\"", "(100)"),
    ("lax $.integer()", "2147483648", "error 22003"),
    ("lax $.integer()", "1e300", "error 22003"),
    ("lax $.integer()", "\"x\"", "error 22018"),
    ("lax $.integer()", "\"\"", "error 22018"),
    ("lax $.integer()", "\"1 2\"", "error 22018"),
    ("lax $.integer()", "true", "error 22036"),
    ("lax $.bigint()", "2147483648", "(2147483648L)"),
    ("lax $.bigint()", "\"9223372036854775807\"", "(9223372036854775807L)"),
    ("lax $.bigint()", "9223372036854775808", "error 22003"),
    ("lax $.bigint()", "\"-1.5\"", "(-2L)"),
    // boolean()
    ("lax $.boolean()", "true", "(true)"),
    ("lax $.boolean()", "\"TRUE\"", "(true)"),
    ("lax $.boolean()", "\" false \"", "(false)"),
    ("lax $.boolean()", "\"yes\"", "error 22018"),
    ("lax $.boolean()", "1", "error 2202V"),
    ("lax $.boolean()", "null", "error 2202V"),
    // decimal()
    ("lax $.decimal()", "1.5", "(2d38,0)"), // PartiQL's DECIMAL is DECIMAL(38, 0)
    ("lax $.decimal(5)", "123.4", "(123d5,0)"),
    ("lax $.decimal(5, 2)", "123.456", "(123.46d5,2)"),
    ("lax $.decimal(5, 2)", "\"1.005\"", "(1.01d5,2)"),
    ("lax $.decimal(5, 2)", "1.5e0", "(1.50d5,2)"),
    ("lax $.decimal(3, 1)", "123.4", "error 22003"),
    ("lax $.decimal(4, 2)", "1.0449", "(1.04d4,2)"), // rounded once, not to 1.045 and then 1.05
    ("lax $.decimal(38, 38)", "1", "error 22003"),
    ("lax $.decimal(2, 2)", "0.995", "error 22003"), // 1.00 needs three digits
    ("lax $.decimal(5, 2)", "\"x\"", "error 22018"),
    ("lax $.decimal(5, 2)", "[]", "()"), // lax unwraps an empty array to nothing
    ("lax $.decimal(5, 2)", "{}", "error 22036"),
    // number(): IV186, DECIMAL keeping every digit
    ("lax $.number()", "7", "(7d1,0)"),
    ("lax $.number()", "1.50", "(1.50d3,2)"),
    ("lax $.number()", "\"123456789012345678901234567890.5\"", "(123456789012345678901234567890.5d31,1)"),
    ("lax $.number()", "\"-0.05\"", "(-0.05d2,2)"),
    ("lax $.number()", "1.5e0", "(1.5d2,1)"),
    ("lax $.number()", "1e20", "(100000000000000000000d21,0)"),
    ("lax $.number()", "\"1e2\"", "(100d3,0)"), // an approximate literal, then its shortest decimal
    ("lax $.number()", "\"abc\"", "error 22018"),
    ("lax $.number()", "false", "error 22036"),
    // string(): IL006, PartiQL's unbounded STRING, with SQL:2023's text (Subclause 6.13 GR 12)
    ("lax $.string()", "\"a\"", "(\"a\")"),
    ("lax $.string()", "7", "(\"7\")"),
    ("lax $.string()", "-9223372036854775808", "(\"-9223372036854775808\")"),
    ("lax $.string()", "1.50", "(\"1.50\")"),
    ("lax $.string()", "0.0000001", "(\"0.0000001\")"),
    ("lax $.string()", "-12345678901234567890.5", "(\"-12345678901234567890.5\")"),
    ("lax $.string()", "1.5e0", "(\"1.5E0\")"),
    ("lax $.string()", "1e2", "(\"1.0E2\")"),
    ("lax $.string()", "1e23", "(\"1.0E23\")"), // Double.toString gives 9.999999999999999E22 on Java 11 and 17
    ("lax $.string()", "5.6843418860808015e-14", "(\"5.684341886080802E-14\")"), // the 16-digit neighbor above
    // A double becomes the shortest decimal that reads back as it, on every JVM (Java 17's
    // BigDecimal.valueOf gives 99999999999999990000000 for 1e23), then rounds once.
    ("lax $.number()", "1e23", "(100000000000000000000000d24,0)"),
    ("lax $.number()", "\"1e23\"", "(100000000000000000000000d24,0)"),
    ("lax $.number()", "2e23", "(200000000000000000000000d24,0)"),
    ("lax $.number()", "0.1e0", "(0.1d1,1)"),
    ("lax $.decimal(38, 0)", "1e23", "(100000000000000000000000d38,0)"),
    ("lax $.decimal(3, 2)", "2.675e0", "(2.68d3,2)"),
    ("lax $.string()", "4.9e-324", "(\"5.0E-324\")"), // the shortest digits that read back
    ("lax $.string()", "0.1e0", "(\"1.0E-1\")"),
    ("lax $.string()", "-1e-7", "(\"-1.0E-7\")"),
    ("lax $.string()", "123.456e10", "(\"1.23456E12\")"),
    ("lax $.string()", "0e0", "(\"0E0\")"),
    ("lax $.string()", "-0.0e0", "(\"0E0\")"),
    ("lax $.string()", "true", "(\"TRUE\")"),
    ("lax $.string()", "false", "(\"FALSE\")"),
    ("lax $.string()", "null", "error 2202X"),
    ("lax $.string()", "{}", "error 2202X"),
    ("lax $[*].string()", "[1,\"b\"]", "(\"1\" \"b\")"),
    ("lax $.string()", "[1,\"b\"]", "(\"1\" \"b\")"),
    ("strict $.string()", "[1]", "error 2202X"),
    // date()
    ("lax $.date()", "\"2024-01-31\"", "(DATE(2024-01-31))"),
    ("lax $.date()", "\" 2024-1-5 \"", "(DATE(2024-01-05))"),
    ("lax $.date()", "\"DATE '2024-01-31'\"", "(DATE(2024-01-31))"),
    ("lax $.date()", "\"date'2024-01-31'\"", "(DATE(2024-01-31))"),
    ("lax $.date()", "\"2024-02-30\"", "error 22007"),
    ("lax $.date()", "\"2024-13-01\"", "error 22007"),
    ("lax $.date()", "\"0000-01-01\"", "error 22007"),
    ("lax $.date()", "\"2024/01/31\"", "error 22007"),
    ("lax $.date()", "\"2024-01-31 10:00:00\"", "error 22007"),
    ("lax $.date()", "20240131", "error 2202W"),
    ("lax $.date().type()", "\"2024-01-31\"", "(\"date\")"),
    // time(), timestamp(), and the _tz forms
    ("lax $.time()", "\"10:20:30\"", "(TIME(0)(10:20:30))"),
    ("lax $.time()", "\"10:20:30.123456\"", "(TIME(0)(10:20:30))"), // TIME's precision is 0
    ("lax $.time(3)", "\"10:20:30.123456\"", "(TIME(3)(10:20:30.123))"),
    ("lax $.time(9)", "\"1:2:3.5\"", "(TIME(9)(01:02:03.500))"),
    ("lax $.time()", "\"10:20:30+02:00\"", "(TIME(0)(10:20:30))"), // keeps the local fields
    ("lax $.time()", "\"TIME '10:20:30'\"", "(TIME(0)(10:20:30))"),
    ("lax $.time()", "\"24:00:00\"", "error 22007"),
    ("lax $.time()", "\"10:20\"", "error 22007"),
    ("lax $.time()", "\"10:20:30Z\"", "error 22007"),
    ("lax $.time()", "1", "error 2202Y"),
    ("lax $.time_tz()", "\"10:20:30+02:00\"", "(TIMEZ(0)(10:20:30+02:00))"),
    ("lax $.time_tz(2)", "\"10:20:30.999-05:30\"", "(TIMEZ(2)(10:20:30.990-05:30))"),
    ("lax $.time_tz()", "\"10:20:30+19:00\"", "error 22007"),
    ("lax $.time_tz()", "true", "error 2202Y"),
    ("lax $.timestamp()", "\"2024-01-31 10:20:30.5\"", "(TIMESTAMP(6)(2024-01-31T10:20:30.500))"),
    ("lax $.timestamp(0)", "\"2024-01-31 10:20:30.5\"", "(TIMESTAMP(0)(2024-01-31T10:20:30))"),
    ("lax $.timestamp()", "\"2024-01-31 10:20:30+01:00\"", "(TIMESTAMP(6)(2024-01-31T10:20:30))"),
    ("lax $.timestamp()", "\"TIMESTAMP '2024-01-31 10:20:30'\"", "(TIMESTAMP(6)(2024-01-31T10:20:30))"),
    ("lax $.timestamp()", "\"2024-01-31T10:20:30\"", "error 22007"), // SQL needs a space
    ("lax $.timestamp()", "\"2024-01-31\"", "error 22007"),
    ("lax $.timestamp()", "1", "error 2202Z"),
    ("lax $.timestamp_tz()", "\"2024-01-31 10:20:30+01:00\"", "(TIMESTAMPZ(6)(2024-01-31T10:20:30+01:00))"),
    ("lax $.timestamp_tz()", "null", "error 2202Z"),
    // Every method in strict mode: a scalar works, and an array isn't unwrapped
    ("strict $.ceiling()", "1.5", "(2d2,0)"),
    ("strict $.floor()", "1.5", "(1d2,0)"),
    ("strict $.abs()", "-1", "(1)"),
    ("strict $.bigint()", "\"7\"", "(7L)"),
    ("strict $.integer()", "7", "(7)"),
    ("strict $.decimal(3, 1)", "1.25", "(1.3d3,1)"),
    ("strict $.number()", "7", "(7d1,0)"),
    ("strict $.boolean()", "true", "(true)"),
    ("strict $.type()", "[1]", "(\"array\")"),
    ("strict $.ceiling()", "[1]", "error 22036"),
    ("strict $.floor()", "[1]", "error 22036"),
    ("strict $.abs()", "[1]", "error 22036"),
    ("strict $.bigint()", "[1]", "error 22036"),
    ("strict $.integer()", "[1]", "error 22036"),
    ("strict $.decimal()", "[1]", "error 22036"),
    ("strict $.number()", "[1]", "error 22036"),
    ("strict $.boolean()", "[true]", "error 2202V"),
    ("strict $.date()", "[\"2024-01-01\"]", "error 2202W"),
    ("strict $.time()", "[\"12:00:00\"]", "error 2202Y"),
    ("strict $.time_tz()", "[\"12:00:00+01:00\"]", "error 2202Y"),
    ("strict $.timestamp()", "[\"2024-01-01 12:00:00\"]", "error 2202Z"),
    ("strict $.timestamp_tz()", "[\"2024-01-01 12:00:00+01:00\"]", "error 2202Z"),
    // Every method on SQL/JSON null
    ("lax $.type()", "null", "(\"null\")"),
    ("lax $.size()", "null", "(1)"),
    ("strict $.size()", "null", "error 22039"),
    ("lax $.ceiling()", "null", "error 22036"),
    ("lax $.floor()", "null", "error 22036"),
    ("lax $.abs()", "null", "error 22036"),
    ("lax $.keyvalue()", "null", "error 2203C"),
    ("lax $.bigint()", "null", "error 22036"),
    ("lax $.integer()", "null", "error 22036"),
    ("lax $.decimal()", "null", "error 22036"),
    ("lax $.number()", "null", "error 22036"),
    ("lax $.date()", "null", "error 2202W"),
    ("lax $.time()", "null", "error 2202Y"),
    ("lax $.time_tz()", "null", "error 2202Y"),
    ("lax $.timestamp()", "null", "error 2202Z"),
    // BIGINT and INTEGER boundaries
    ("lax $.abs()", "-9223372036854775808", "error 22003"),
    ("lax $.abs()", "-9223372036854775807", "(9223372036854775807L)"),
    ("lax $.abs()", "-2147483648", "error 22003"),
    ("lax $.bigint()", "1e19", "error 22003"),
    ("lax $.bigint()", "9223372036854775807", "(9223372036854775807L)"),
    ("lax $.integer()", "2147483647.5", "error 22003"), // rounds half to even, to 2147483648
    ("lax $.timestamp().type()", "\"2024-01-31 10:20:30\"", "(\"timestamp without time zone\")"),
    ("lax $.timestamp_tz().type()", "\"2024-01-31 10:20:30+00:00\"", "(\"timestamp with time zone\")"),
    ("lax $.time().type()", "\"10:20:30\"", "(\"time without time zone\")"),
    ("lax $.time_tz().type()", "\"10:20:30-01:00\"", "(\"time with time zone\")"),
    // Methods in filters and arithmetic
    ("lax $[*] ? (@.type() == \"number\")", "[1,\"a\",2]", "(1 2)"),
    ("lax $[*] ? (@.date() > \"2024-01-01\".date())", "[\"2023-12-31\",\"2024-06-01\"]", "(\"2024-06-01\")"),
    ("lax $[*] ? (@.integer() > 1)", "[\"1\",\"2\",\"x\"]", "(\"2\")"), // "x" fails, so Unknown
    ("lax $.a.size() + 1", "{\"a\":[1,2]}", "(3)"),
    ("lax $.a.number() * 2", "{\"a\":\"1.5\"}", "(3.0d13,1)"),
];

#[test]
fn runs_an_item_method() {
    let mut failures = Vec::new();
    for (path, input, expected) in CASES {
        let got = run(path, input);
        if got != *expected {
            failures.push(format!(
                "{path} over {input}: expected {expected}, got {got}"
            ));
        }
    }
    assert_eq!(CASES.len(), 209);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn fatal_code(path: &str, input: &JsonItem) -> String {
    common::eval::run_vars(path, input, &[])
}

#[test]
fn a_datetime_without_a_time_zone_cast_to_one_with_a_time_zone_is_not_supported_yet() {
    for path in ["lax $.time_tz()", "lax $.timestamp_tz()"] {
        let input = if path.contains("timestamp") {
            "\"2024-01-31 10:20:30\""
        } else {
            "\"10:20:30\""
        };
        assert_eq!(run(path, input), "fatal FEATURE_NOT_SUPPORTED", "{path}");
    }
}

#[test]
fn time_tz_and_timestamp_tz_on_a_number_are_not_supported_yet() {
    for path in ["lax $.time_tz()", "lax $.timestamp_tz()"] {
        assert_eq!(run(path, "1"), "fatal FEATURE_NOT_SUPPORTED", "{path}");
    }
}

#[test]
fn boolean_on_unknown_is_not_supported_yet() {
    assert_eq!(
        run("lax $.boolean()", "\"Unknown\""),
        "fatal FEATURE_NOT_SUPPORTED"
    );
    // The Kelvin sign lowercases to `k`, as in Kotlin's `lowercase()`.
    assert_eq!(
        run("lax $.boolean()", "\" UN\u{212A}NOWN \""),
        "fatal FEATURE_NOT_SUPPORTED"
    );
}

fn datetimes() -> JsonItem {
    let mut b = JsonBuilder::new();
    let noon = JsonTime {
        hour: 12,
        minute: 0,
        second: 0,
        nanosecond: 0,
    };
    let date = JsonDate {
        year: 2024,
        month: 1,
        day: 1,
    };
    let midnight = JsonTime { hour: 0, ..noon };
    b.begin_array().unwrap();
    b.date(date).unwrap();
    b.time(noon, None).unwrap();
    b.time(noon, Some(0)).unwrap();
    b.timestamp(date, midnight, None).unwrap();
    b.timestamp(date, midnight, Some(0)).unwrap();
    b.end().unwrap();
    b.finish().unwrap()
}

#[test]
fn type_names_each_datetime_kind() {
    assert_eq!(
        fatal_code("lax $[*].type()", &datetimes()),
        "(\"date\" \"time without time zone\" \"time with time zone\" \"timestamp without time zone\" \"timestamp with time zone\")"
    );
}

#[test]
fn a_hex_octal_binary_or_underscored_numeric_string_is_not_a_numeric_literal() {
    // PartiQL doesn't claim T661 or T662, so these are 22018, which a lax filter absorbs.
    for text in [
        "0x10", "-0X1f", "0o17", "0b101", "0x_F", "1_000", "1_0.5", ".5_1", "1e1_0",
    ] {
        assert_eq!(
            run("lax $.integer()", &format!("\"{text}\"")),
            "error 22018",
            "{text}"
        );
        assert_eq!(
            run("lax $[*] ? (@.integer() > 0)", &format!("[\"{text}\", 5]")),
            "(5)",
            "{text}"
        );
    }
}

fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

#[test]
fn a_numeric_string_past_the_length_limit_is_a_limit_error() {
    let long = format!("\"{}\"", "1".repeat(partiql_json::MAX_NUMBER_LENGTH + 1));
    assert_eq!(run("lax $.number()", &long), "fatal JSON_LIMIT_EXCEEDED");
    // A long string that isn't a numeric literal, with separators or letters, is 22018, on a small stack too.
    let separators = format!("\"{}1\"", "1_".repeat(20_000));
    let letters = format!("\"{}\"", "a".repeat(partiql_json::MAX_NUMBER_LENGTH + 1));
    let (s, l) = (separators.clone(), letters.clone());
    let got = on_small_stack(move || (run("strict $.number()", &s), run("strict $.double()", &l)));
    assert_eq!(got, ("error 22018".to_string(), "error 22018".to_string()));
    // So a lax filter drops it, as it drops a short non-numeric string.
    assert_eq!(
        run("lax $[*] ? (@.double() > 0)", &format!("[{letters}, 5]")),
        "(5)"
    );
}

/// The digits of a `.string()` of a double: they read back, and no decimal with one digit fewer does.
#[test]
fn string_writes_the_shortest_digits_that_read_back() {
    let p = compile("lax $.string()", &[]).unwrap();
    let bound = p.bind(&[]).unwrap();
    let mut scratch = PathScratch::new();
    // Powers of two are the hard cases: the gap to the double below is half the gap above.
    let mut candidates = Vec::new();
    for e in -1074..=1023 {
        let p = pow2(e);
        candidates.extend([p, next_up(p), next_down(p)]);
    }
    let mut seed = 42u64;
    for _ in 0..50_000 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        candidates.push(f64::from_bits(seed));
    }
    for candidate in candidates {
        let d = if candidate.is_finite() && candidate != 0.0 {
            candidate
        } else {
            1.5
        };
        let mut b = JsonBuilder::new();
        b.double(d).unwrap();
        let item = b.finish().unwrap();
        let r = p
            .evaluate(
                &bound,
                &mut scratch,
                item.view(),
                &[],
                &PathLimits::default(),
            )
            .unwrap();
        let text = match r.get(0).unwrap() {
            partiql_json::path::ItemRef::String(s) => s.to_string(),
            other => panic!("{other:?}"),
        };
        assert_eq!(text.parse::<f64>().unwrap(), d, "{text}");
        let mantissa = text.split('E').next().unwrap();
        let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
        let digits = digits.trim_end_matches('0');
        if digits.len() > 1 {
            // One digit fewer, rounded down and up, reads back as a neighbor.
            let exp: i32 = text.split('E').nth(1).unwrap().parse().unwrap();
            let shorter = &digits[..digits.len() - 1];
            let last: u64 = shorter.parse().unwrap();
            for v in [last, last + 1] {
                let s = format!("{v}e{}", exp - (shorter.len() as i32 - 1));
                assert_ne!(
                    s.parse::<f64>().unwrap(),
                    d.abs(),
                    "{text} has a shorter spelling {s}"
                );
            }
        }
    }
}

/// 2^e, exactly, for e from -1074 to 1023.
fn pow2(e: i32) -> f64 {
    if e >= -1022 {
        f64::from_bits(((e + 1023) as u64) << 52)
    } else {
        f64::from_bits(1u64 << (e + 1074))
    }
}

fn next_up(x: f64) -> f64 {
    f64::from_bits(x.to_bits() + 1)
}

fn next_down(x: f64) -> f64 {
    f64::from_bits(x.to_bits() - 1)
}

/// PLK checks for an interrupt on each item a method converts. Here each conversion costs one budget step.
#[test]
fn each_conversion_is_charged_to_the_budget() {
    let doc = json(&format!(
        "[{}]",
        (0..100_000)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",")
    ));
    // `[*]` charges a visit and an add per element, and `.integer()` one step per element.
    let full = 1 + 100_000 * 2;
    let limits = PathLimits::default().with_max_steps(full);
    assert!(run_limits("lax $[*].integer()", &doc, &[], &limits).starts_with("(0 1 2"));
    let under = PathLimits::default().with_max_steps(full - 1);
    assert_eq!(
        run_limits("lax $[*].integer()", &doc, &[], &under),
        "fatal JSON_LIMIT_EXCEEDED"
    );
}

/// Method paths with their budget charge, counted by hand: a step per item a method converts, a step per member
/// `.keyvalue()` returns, a step per 64 bytes of a string a method reads, and the cost of parsing a number.
#[test]
fn the_budget_charges_of_the_methods_follow_the_rules() {
    let padded = format!("\"{}1\"", " ".repeat(127));
    let cases: Vec<(&str, String, u64)> = vec![
        ("lax $.abs()", "-1".into(), 1),
        // Unwrap adds two, then two conversions.
        ("lax $.abs()", "[1,2]".into(), 4),
        // type() and size() don't unwrap.
        ("lax $.type()", "[1,2]".into(), 1),
        ("lax $.size()", "[1,2]".into(), 1),
        // One step per member, and none for the object.
        ("lax $.keyvalue()", r#"{"a":1,"b":2}"#.into(), 2),
        ("lax $.keyvalue()", "{}".into(), 0),
        // A string returns itself.
        ("lax $.string()", r#""a""#.into(), 1),
        // One conversion, 2 for the 128 bytes read, and 1 for parsing one limb.
        ("lax $.double()", padded, 4),
        // A member step on a `.keyvalue()` object: the third member examined costs two more.
        ("lax $.keyvalue().id", r#"{"a":1}"#.into(), 1 + 1 + 2 + 1),
    ];
    for (path, doc, steps) in &cases {
        let p = compile(path, &[]).unwrap();
        let bound = p.bind(&[]).unwrap();
        let doc = json(doc);
        let mut scratch = PathScratch::new();
        let r = p
            .evaluate(
                &bound,
                &mut scratch,
                doc.view(),
                &[],
                &PathLimits::default(),
            )
            .unwrap_or_else(|e| panic!("{path}: {e}"));
        assert_eq!(r.steps(), *steps, "{path} over {doc:?}");
    }
}

#[test]
fn an_error_names_the_kind_of_item() {
    let p = compile("strict $.string()", &[]).unwrap();
    let bound = p.bind(&[]).unwrap();
    let mut b = JsonBuilder::new();
    b.date(JsonDate {
        year: 2024,
        month: 1,
        day: 31,
    })
    .unwrap();
    let date = b.finish().unwrap();
    let mut scratch = PathScratch::new();
    let e = p
        .evaluate(
            &bound,
            &mut scratch,
            date.view(),
            &[],
            &PathLimits::default(),
        )
        .unwrap_err();
    let s = e.status().unwrap();
    assert_eq!(s.state(), SqlState::NonStringItem);
    assert_eq!(s.reason(), ".string() on a date");
    let p = compile("strict $.size()", &[]).unwrap();
    let e = p
        .evaluate(
            &p.bind(&[]).unwrap(),
            &mut scratch,
            json("5").view(),
            &[],
            &PathLimits::default(),
        )
        .unwrap_err();
    assert_eq!(
        e.status().unwrap().reason(),
        ".size() on a number in strict mode"
    );
}

#[test]
fn an_out_of_range_error_shows_none_of_the_number() {
    let big = json(&format!("1{}", "0".repeat(900)));
    let p = compile("lax $.integer()", &[]).unwrap();
    let bound = p.bind(&[]).unwrap();
    let mut scratch = PathScratch::new();
    let e = p
        .evaluate(
            &bound,
            &mut scratch,
            big.view(),
            &[],
            &PathLimits::default(),
        )
        .unwrap_err();
    let s = e.status().unwrap();
    assert_eq!(s.state().code(), "22003");
    assert_eq!(s.cause(), Some(NumericCause::OutOfRange));
    assert!(!s.reason().contains("100"), "{}", s.reason());
}

#[test]
fn chained_keyvalue_is_a_limit_error_not_out_of_memory() {
    // Each call triples the sequence with new objects.
    let path = format!("lax ${}", ".keyvalue()".repeat(20));
    let p = compile(&path, &[]).unwrap();
    let bound = p.bind(&[]).unwrap();
    let doc = json("{\"a\":1}");
    let mut scratch = PathScratch::new();
    let e = p
        .evaluate(
            &bound,
            &mut scratch,
            doc.view(),
            &[],
            &PathLimits::default(),
        )
        .unwrap_err();
    assert!(
        matches!(
            e,
            EvalError::Fatal(JsonError::JsonLimitExceeded {
                limit: JsonLimit::PathSequenceLength,
                ..
            })
        ),
        "{e}"
    );
}

#[test]
fn keyvalue_gives_each_object_its_own_id_the_same_each_time_it_meets_it() {
    assert_eq!(
        run("lax $.*.keyvalue().id", "{\"a\":{\"x\":1},\"b\":{\"y\":2}}"),
        "(0 1)"
    );
    // PLK places one object in an array twice. A tape copies it, so the same object is reached twice instead.
    assert_eq!(
        run("lax $[0, 0].keyvalue().id", "[{\"x\":1,\"y\":2}]"),
        "(0 0 0 0)"
    );
    // Two copies of one object are two objects.
    assert_eq!(
        run("lax $[*].keyvalue().id", "[{\"x\":1},{\"x\":1}]"),
        "(0 1)"
    );
}

// ---- Not in PLK's file: the bounds and the edges of this port ----

#[test]
fn a_huge_double_is_out_of_range_for_bigint_and_integer() {
    // A double is range-checked before any cast, which in Rust would saturate.
    for path in ["lax $.bigint()", "lax $.integer()"] {
        for doc in ["1e300", "-1e300", "9.3e18", "-9.3e18"] {
            assert_eq!(run(path, doc), "error 22003", "{path} over {doc}");
        }
    }
    assert_eq!(
        run("lax $.bigint()", "-9.223372036854775808e18"),
        "(-9223372036854775808L)"
    );
    assert_eq!(run("lax $.integer()", "-2147483648.9e0"), "(-2147483648)");
}

#[test]
fn keyvalue_over_a_large_object_stays_under_every_cap() {
    let members: Vec<String> = (0..600_000).map(|i| format!("\"k{i}\":{i}")).collect();
    let doc = json(&format!("{{{}}}", members.join(",")));
    let p = compile("lax $.keyvalue()", &[]).unwrap();
    let bound = p.bind(&[]).unwrap();
    let mut scratch = PathScratch::new();
    let r = p
        .evaluate(
            &bound,
            &mut scratch,
            doc.view(),
            &[],
            &PathLimits::default(),
        )
        .unwrap();
    assert_eq!(r.len(), 600_000);
    assert_eq!(r.steps(), 600_000);
}

#[test]
fn computed_items_count_against_the_arena_cap() {
    let doc = json(&format!("[{}]", vec!["1"; 1_000].join(",")));
    let limits = PathLimits::default().with_max_arena_bytes(1_000);
    for path in ["lax $.string()", "lax $[*].number()", "lax $.keyvalue()"] {
        let doc = if path.contains("keyvalue") {
            json(&format!(
                "{{{}}}",
                (0..1_000)
                    .map(|i| format!("\"{i}\":1"))
                    .collect::<Vec<_>>()
                    .join(",")
            ))
        } else {
            doc.clone()
        };
        assert_eq!(
            run_limits(path, &doc, &[], &limits),
            "fatal JSON_LIMIT_EXCEEDED",
            "{path}"
        );
    }
}

#[test]
fn the_arena_is_freed_after_each_filter_item() {
    // Each `.string()` and each datetime is an arena entry, and each is dead once the predicate is known. With a
    // cap far below what 100,000 of them would take, the filter still runs.
    let doc = json(&format!(
        "[{}]",
        (0..100_000)
            .map(|i| format!("\"2024-01-{:02}\"", i % 28 + 1))
            .collect::<Vec<_>>()
            .join(",")
    ));
    let limits = PathLimits::default().with_max_arena_bytes(64 << 10);
    let r = run_limits(
        "lax $[*] ? (@.date() > \"2024-01-27\".date() && @.string() starts with \"2\")",
        &doc,
        &[],
        &limits,
    );
    assert!(r.starts_with("(\"2024-01-28\""), "{}", &r[..40]);
}

#[test]
fn a_keyvalue_object_reads_like_an_object() {
    let kv = r#"{"a":[1]}"#;
    assert_eq!(run("lax $.keyvalue().*", kv), "(\"a\" [1] 0)");
    assert_eq!(run("lax $.keyvalue().value[0]", kv), "(1)");
    assert_eq!(run("strict $.keyvalue().nope", kv), "error 2203A");
    assert_eq!(run("lax $.keyvalue().nope", kv), "()");
    assert_eq!(run("lax $.keyvalue().type()", kv), "(\"object\")");
    assert_eq!(run("lax $.keyvalue().size()", kv), "(1)");
    assert_eq!(run("strict $.keyvalue()[0]", kv), "error 22039");
    assert_eq!(run("lax $.keyvalue()[0].key", kv), "(\"a\")");
    assert_eq!(run("lax $.keyvalue().abs()", kv), "error 22036");
    // A `.keyvalue()` object gets its own id, after the object it came from.
    assert_eq!(
        run("lax $.keyvalue().keyvalue()", kv),
        "({\"key\":\"key\",\"value\":\"a\",\"id\":1} {\"key\":\"value\",\"value\":[1],\"id\":1} {\"key\":\"id\",\"value\":0,\"id\":1})"
    );
    // An object compares with nothing but null.
    assert_eq!(run("lax $ ? ($.keyvalue() == null)", kv), "()");
    assert_eq!(run("lax $ ? ($.keyvalue() != null)", kv), "({\"a\":[1]})");
}
