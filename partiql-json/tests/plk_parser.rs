//! PLK 1.9.0's `JsonTextParserTest`
//! (`partiql-spi/src/test/kotlin/org/partiql/spi/internal/value/json/JsonTextParserTest.kt`), ported with its
//! expected values. Four tests are dropped, each for a reason given where it would be.

mod common;

use partiql_json::{
    parse, parse_utf8, InvalidTextReason, JsonError, JsonErrorCode, JsonLimit, MAX_DEPTH,
    MAX_KEY_LENGTH, MAX_NUMBER_LENGTH, MAX_NUMBER_PREVIEW_LENGTH, MAX_STRING_LENGTH,
    MAX_TEXT_LENGTH,
};

fn ok(text: &str) -> String {
    ok_with(text, false)
}

fn ok_with(text: &str, unique_keys: bool) -> String {
    let item = parse(text, unique_keys).unwrap_or_else(|e| panic!("{text:.60}: {e}"));
    common::render(item.view(), true)
}

fn error(text: &str) -> JsonError {
    error_with(text, false)
}

fn error_with(text: &str, unique_keys: bool) -> JsonError {
    match parse(text, unique_keys) {
        Ok(item) => panic!(
            "{text:.60}: parsed as {}",
            common::render(item.view(), true)
        ),
        Err(e) => e,
    }
}

fn reason(e: &JsonError) -> InvalidTextReason {
    match e {
        JsonError::InvalidJsonText { reason, .. } => *reason,
        other => panic!("not INVALID_JSON_TEXT: {other}"),
    }
}

fn offset(e: &JsonError) -> Option<u64> {
    match e {
        JsonError::InvalidJsonText { offset, .. } => *offset,
        JsonError::JsonDuplicateKey { offset, .. } => Some(*offset),
        _ => None,
    }
}

fn assert_limit(limit: JsonLimit, e: &JsonError) {
    let max = match limit {
        JsonLimit::NestingDepth => MAX_DEPTH,
        JsonLimit::NumberLength => MAX_NUMBER_LENGTH,
        JsonLimit::StringLength => MAX_STRING_LENGTH,
        JsonLimit::KeyLength => MAX_KEY_LENGTH,
        _ => MAX_TEXT_LENGTH,
    };
    match e {
        JsonError::JsonLimitExceeded {
            limit: l, max: m, ..
        } => {
            assert_eq!((*l, *m), (limit, Some(max as u64)), "{e}");
        }
        other => panic!("not JSON_LIMIT_EXCEEDED: {other}"),
    }
    assert!(e.is_fatal());
}

// -------------------------------------------------------------------- values

#[test]
fn object_keeps_every_member_in_order_with_repeats() {
    assert_eq!(
        "{b:INTEGER(1),a:INTEGER(2),b:INTEGER(3)}",
        ok(r#"{"b": 1, "a": 2, "b": 3}"#)
    );
}

#[test]
fn nested_values_and_scalars() {
    assert_eq!(
        "{a:[BOOL(true),BOOL(false),null,STRING(x)],o:{}}",
        ok(r#"{"a": [true, false, null, "x"], "o": {}}"#)
    );
}

#[test]
fn top_level_scalars_and_empty_containers() {
    assert_eq!("STRING(abc)", ok("\"abc\""));
    assert_eq!("null", ok(" null "));
    assert_eq!("[]", ok("[]"));
    assert_eq!("{}", ok("{}"));
}

#[test]
fn numbers_have_the_type_of_the_same_literal() {
    assert_eq!("INTEGER(7)", ok("7"));
    assert_eq!("INTEGER(2147483647)", ok("2147483647"));
    assert_eq!("BIGINT(2147483648)", ok("2147483648"));
    assert_eq!("BIGINT(-9223372036854775808)", ok("-9223372036854775808"));
    assert_eq!(
        "DECIMAL(19,0)(9223372036854775808)",
        ok("9223372036854775808")
    );
    assert_eq!("DECIMAL(3,1)(10.5)", ok("10.5"));
    assert_eq!(
        "DECIMAL(41,1)(1234567890123456789012345678901234567890.5)",
        ok("1234567890123456789012345678901234567890.5")
    );
    assert_eq!(
        "DECIMAL(43,0)(1000000000000000000000000000000000000000000)",
        ok("1000000000000000000000000000000000000000000")
    );
    assert_eq!("DOUBLE(1000.0)", ok("1e3"));
    assert_eq!("DOUBLE(150.0)", ok("1.5E+2"));
    assert_eq!("DOUBLE(1.0E308)", ok("1e308"));
    assert_eq!("INTEGER(0)", ok("-0"));
}

#[test]
fn a_number_too_close_to_zero_is_zero() {
    assert_eq!("DOUBLE(0.0)", ok("1e-400"));
}

#[test]
fn a_number_too_large_for_double_precision_is_out_of_range() {
    for text in ["1e309", "1e400", "-1e400", "[1, 1e400]"] {
        let e = error(text);
        assert_eq!(e.code(), JsonErrorCode::NumericValueOutOfRange, "{text}");
        assert_eq!(e.sqlstate(), Some("22003"));
        assert!(!e.is_fatal());
    }
}

#[test]
fn string_escapes_and_a_surrogate_pair() {
    assert_eq!(
        "STRING(a\"\\/\u{8}\u{c}\n\r\tz)",
        ok("\"a\\\"\\\\\\/\\b\\f\\n\\r\\tz\"")
    );
    assert_eq!("STRING(\u{1F600})", ok("\"\\uD83D\\uDE00\""));
    assert_eq!("STRING(\u{1F600})", ok("\"\u{1F600}\""));
}

#[test]
fn an_escaped_lone_surrogate_is_not_supported() {
    for text in [
        "\"\\uD800\"",
        "\"\\uDC00\"",
        "\"a\\uD800b\"",
        "{\"\\uD800\": 1}",
    ] {
        let e = error(text);
        assert_eq!(e.code(), JsonErrorCode::FeatureNotSupported, "{text}");
        assert!(e.is_fatal());
    }
}

// Dropped: aRawLoneSurrogateIsNotSupported. A Rust `str` can't hold a lone surrogate. Its UTF-8 bytes, ED A0 80,
// are not UTF-8, which `parse_utf8` rejects (see `a_raw_lone_surrogate_is_not_utf8`).

#[test]
fn a_raw_lone_surrogate_is_not_utf8() {
    let e = parse_utf8(b"\"a\xED\xA0\x80b\"", false).unwrap_err();
    assert_eq!(reason(&e), InvalidTextReason::NotUtf8);
}

// -------------------------------------------------------------------- invalid text

const INVALID: &[&str] = &[
    "",
    " ",
    "abc",
    "1 2",
    "[1] [2]",
    "[1,]",
    "{\"a\": 1,}",
    "01",
    "\u{FEFF}[1]",
    "NaN",
    "Infinity",
    "[1] // c",
    "/* c */ 1",
    "{'a': 1}",
    "{a: 1}",
    "[\"a\u{1}b\"]",
    "{\"a\": 1",
    "[1",
    "\"abc",
    "tru",
    "[1 2]",
    "{\"a\" 1}",
    "\"\\x\"",
    "-",
    "1.",
    ".5",
    "1e",
    "+1",
];

#[test]
fn invalid_text_is_invalid_json_text() {
    for text in INVALID {
        let e = error(text);
        assert_eq!(e.code(), JsonErrorCode::InvalidJsonText, "{text:?}");
        assert_eq!(e.sqlstate(), Some("22032"));
        assert!(!e.is_fatal());
    }
}

// Every reason is one of the parser's own. In Rust the reason is an enum, so this checks that each text is
// INVALID_JSON_TEXT and that each reason's text is PLK's.
#[test]
fn every_reason_is_the_parsers_own() {
    let plk = [
        "not valid JSON text",
        "the text ends before a value is complete",
        "there is more text after the value",
        "an unexpected character",
        "a key must be a string in double quotes",
        "an invalid number",
        "an invalid escape in a string",
        "a control character in a string must be escaped",
        "comments are not allowed in JSON text",
        "the text is not valid UTF-8",
    ];
    for text in [
        "NaN",
        "[Infinity]",
        "/* c */ 1",
        "[1] // c",
        "{\"a\": 1",
        "[1",
        "\"abc",
        "{'a': 1}",
        "{a: 1}",
        "[\"a\u{1}b\"]",
        "01",
        "[1,]",
        "\"\\x\"",
        "tru",
        "[1 2]",
        "{\"a\" 1}",
        "-",
        "1.",
        ".5",
        "1e",
        "+1",
        "\u{FEFF}[1]",
        "abc",
        "[1] x",
        "[}",
        "",
        "1 2",
    ] {
        let r = reason(&error(text));
        assert!(plk.contains(&r.as_str()), "reason for {text:?}: {r}");
    }
}

#[test]
fn reasons_describe_the_problem() {
    use InvalidTextReason::*;
    assert_eq!(EndsEarly, reason(&error("{\"a\": 1")));
    assert_eq!(EndsEarly, reason(&error("")));
    assert_eq!(MoreText, reason(&error("1 2")));
    assert_eq!(UnexpectedCharacter, reason(&error("[1,]")));
    assert_eq!(UnexpectedCharacter, reason(&error("[}")));
    assert_eq!(KeyNotAString, reason(&error("{'a': 1}")));
    assert_eq!(InvalidNumber, reason(&error("01")));
    assert_eq!(InvalidNumber, reason(&error("NaN")));
    assert_eq!(InvalidNumber, reason(&error("+1")));
    assert_eq!(InvalidEscape, reason(&error("\"\\x\"")));
    assert_eq!(ControlCharacter, reason(&error("[\"a\u{1}b\"]")));
    assert_eq!(Comment, reason(&error("/* c */ 1")));
}

#[test]
fn clob_bytes_are_decoded_strictly_as_utf8() {
    let item = parse_utf8("\"\u{e9}\"".as_bytes(), false).unwrap();
    assert_eq!("STRING(\u{e9})", common::render(item.view(), true));
    let e = parse_utf8(&[0x22, 0xFF, 0xC0, 0x22], false).unwrap_err();
    assert_eq!(e.code(), JsonErrorCode::InvalidJsonText);
    assert_eq!(reason(&e), InvalidTextReason::NotUtf8);
    assert_eq!(offset(&e), None);
}

#[test]
fn clob_bytes_over_the_text_limit_are_rejected_before_decoding() {
    let e = parse_utf8(&vec![0u8; 3 * MAX_TEXT_LENGTH + 1], false).unwrap_err();
    assert_limit(JsonLimit::TextLength, &e);
}

#[test]
fn an_ascii_clob_one_character_over_the_text_limit_stops_decoding_at_the_limit() {
    let e = parse_utf8(&vec![b'x'; MAX_TEXT_LENGTH + 1], false).unwrap_err();
    assert_limit(JsonLimit::TextLength, &e);
}

#[test]
fn a_clob_at_the_text_limit_is_decoded_and_parsed() {
    let text = format!("\"{}\"", "x".repeat(MAX_TEXT_LENGTH - 2));
    let e = parse_utf8(text.as_bytes(), false).unwrap_err();
    // Within the text limit, so the next limit that applies is the string length.
    assert_limit(JsonLimit::StringLength, &e);
}

#[test]
fn a_number_out_of_range_keeps_only_a_short_preview_of_the_text() {
    let e = error(&format!("1{}e400", "0".repeat(500)));
    match &e {
        JsonError::NumericValueOutOfRange { value, ty, .. } => {
            assert_eq!(value.len(), MAX_NUMBER_PREVIEW_LENGTH);
            assert!(
                value.starts_with("1000") && value.ends_with("..."),
                "VALUE is {value}"
            );
            assert_eq!(*ty, "DOUBLE");
        }
        other => panic!("{other}"),
    }
}

// Dropped: aMessageNotRecognizedIsNotJson. It tests PLK's mapping of Jackson's messages, which PLR doesn't have.

#[test]
fn invalid_text_reports_the_offset() {
    assert_eq!(Some(6), offset(&error("[1, 2,]")));
}

#[test]
fn text_after_the_value_reports_the_offset() {
    assert_eq!(Some(2), offset(&error("1 2")));
}

// -------------------------------------------------------------------- unique keys

#[test]
fn with_unique_keys_a_repeated_key_is_invalid() {
    let top = error_with(r#"{"a": 1, "a": 2}"#, true);
    assert_eq!(top.code(), JsonErrorCode::JsonDuplicateKey);
    assert_eq!(top.sqlstate(), Some("22037"));
    assert!(!top.is_fatal());
    assert_eq!(Some(9), offset(&top));
    let nested = error_with(r#"[{"x": {"a": 1, "a": 2}}]"#, true);
    assert_eq!(nested.code(), JsonErrorCode::JsonDuplicateKey);
}

#[test]
fn with_unique_keys_the_same_key_in_different_objects_is_fine() {
    assert_eq!(
        "{a:{a:INTEGER(1)},b:[{a:INTEGER(2)},{a:INTEGER(3)}]}",
        ok_with(r#"{"a": {"a": 1}, "b": [{"a": 2}, {"a": 3}]}"#, true)
    );
}

#[test]
fn keys_compare_by_exact_code_points() {
    assert_eq!(
        "{a:INTEGER(1),A:INTEGER(2)}",
        ok_with(r#"{"a": 1, "A": 2}"#, true)
    );
}

// -------------------------------------------------------------------- limits

fn nested(depth: usize) -> String {
    format!("{}{}", "[".repeat(depth), "]".repeat(depth))
}

#[test]
fn nesting_depth() {
    parse(&nested(MAX_DEPTH), false).unwrap();
    assert_limit(JsonLimit::NestingDepth, &error(&nested(MAX_DEPTH + 1)));
}

#[test]
fn deep_nesting_does_not_overflow_the_stack() {
    assert_limit(JsonLimit::NestingDepth, &error(&nested(200_000)));
}

#[test]
fn number_length() {
    parse(&"1".repeat(MAX_NUMBER_LENGTH), false).unwrap();
    assert_limit(
        JsonLimit::NumberLength,
        &error(&"1".repeat(MAX_NUMBER_LENGTH + 1)),
    );
}

// PLK's aLimitJacksonRaisesFirstHasTheSameError, without the Jackson framing: four plain limit cases.
#[test]
fn a_number_or_key_over_its_limit() {
    let n = MAX_NUMBER_LENGTH;
    assert_limit(JsonLimit::NumberLength, &error(&"1".repeat(n + 1)));
    assert_limit(
        JsonLimit::NumberLength,
        &error(&format!("-{}", "1".repeat(n))),
    );
    assert_limit(
        JsonLimit::NumberLength,
        &error(&format!("{}.5", "1".repeat(n))),
    );
    assert_limit(
        JsonLimit::KeyLength,
        &error(&format!("{{\"{}\": 1}}", "k".repeat(MAX_KEY_LENGTH + 1))),
    );
}

#[test]
fn a_huge_exponent_is_bounded_by_the_number_length() {
    assert_limit(
        JsonLimit::NumberLength,
        &error(&format!("1e{}", "9".repeat(MAX_NUMBER_LENGTH))),
    );
}

#[test]
fn string_length() {
    parse(&format!("\"{}\"", "a".repeat(MAX_STRING_LENGTH)), false).unwrap();
    assert_limit(
        JsonLimit::StringLength,
        &error(&format!("\"{}\"", "a".repeat(MAX_STRING_LENGTH + 1))),
    );
}

#[test]
fn key_length() {
    parse(&format!("{{\"{}\": 1}}", "k".repeat(MAX_KEY_LENGTH)), false).unwrap();
    assert_limit(
        JsonLimit::KeyLength,
        &error(&format!("{{\"{}\": 1}}", "k".repeat(MAX_KEY_LENGTH + 1))),
    );
}

#[test]
fn text_length_is_checked_before_parsing() {
    // Not even JSON: the length alone rejects it, so it is never parsed.
    assert_limit(
        JsonLimit::TextLength,
        &error(&"x".repeat(MAX_TEXT_LENGTH + 1)),
    );
}

// Dropped: raisingJacksonsGlobalDefaultsDoesNotRaiseOurLimits. It tests Jackson's global settings, and PLR's
// limits are constants.

// -------------------------------------------------------------------- interrupts

// Dropped: anInterruptStopsALongParse. PLR has no cancellation. A parse is linear in a text of at most
// 20,000,000 units, so it ends in bounded time (see tests/linear_time.rs).
