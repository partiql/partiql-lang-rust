//! Tests of the JSON text writer: PLK's `JsonTextWriterTest`, ported with its expected values, then the limit,
//! the order of failures, and round trips.
//!
//! Dropped from PLK's file, as PLR can't express them:
//! - `a lone surrogate is not supported yet`: a Rust `str` can't hold a lone surrogate.
//! - `an interrupt stops writing`: PLR has no cancellation.

mod common;

use partiql_json::{parse, write, InvalidTextReason, JsonError, JsonErrorCode, MAX_DEPTH};
use partiql_json_item::{JsonBuilder, JsonDate, JsonItem, JsonTime};
use serde_json::Value;

fn write_text(text: &str) -> String {
    write_item(&parse(text, false).unwrap())
}

fn write_item(item: &JsonItem) -> String {
    write(item.view(), usize::MAX).unwrap().unwrap()
}

fn build(f: impl FnOnce(&mut JsonBuilder)) -> JsonItem {
    let mut b = JsonBuilder::new();
    f(&mut b);
    b.finish().unwrap()
}

fn date() -> JsonDate {
    JsonDate {
        year: 2024,
        month: 1,
        day: 1,
    }
}

// ------------------------------------------------------------------------------------- PLK's JsonTextWriterTest

/// A datetime has no JSON text, which is an error of its own with no offset.
fn assert_no_text(result: Result<Option<String>, JsonError>) {
    let error = result.unwrap_err();
    assert!(
        matches!(
            error,
            JsonError::InvalidJsonText {
                reason: InvalidTextReason::DatetimeHasNoText,
                offset: None,
                ..
            }
        ),
        "{error:?}"
    );
}

#[test]
fn writes_compact_text_in_stored_order_repeated_keys_included() {
    assert_eq!(
        write_text(r#"{ "b": 1, "a": [true, false, null], "b": "x" }"#),
        r#"{"b":1,"a":[true,false,null],"b":"x"}"#
    );
}

#[test]
fn numbers_keep_their_kind() {
    assert_eq!(
        write_text("[7, 3000000000, 10.50, 1e3, 0e0, -1.5e-7, 123456789012345678901234567890]"),
        "[7,3000000000,10.50,1.0E3,0E0,-1.5E-7,123456789012345678901234567890]"
    );
}

#[test]
fn the_text_reads_back_as_the_same_item() {
    for text in [
        "[7, 3000000000, 10.50, 1e3, 1.5e-7, 1e23]",
        "{\"a\": {\"b\": [1, \"x\\n\\\"y\\\\\"]}}",
        "\"\\u0001\\u001f\u{e9}\u{1F600}\"",
    ] {
        let once = write_text(text);
        assert_eq!(write_text(&once), once, "{text}");
    }
}

#[test]
fn strings_escape_quotes_backslashes_and_control_characters() {
    let item = build(|b| b.string("a\"b\\c\n\t\u{1}\u{e9}").unwrap());
    assert_eq!(write_item(&item), "\"a\\\"b\\\\c\\n\\t\\u0001\u{e9}\"");
}

#[test]
fn a_datetime_has_no_json_text() {
    let item = build(|b| {
        b.begin_array().unwrap();
        b.int(1).unwrap();
        b.begin_object().unwrap();
        b.key("d").unwrap();
        b.date(date()).unwrap();
        b.end().unwrap();
        b.end().unwrap();
    });
    let e = write(item.view(), usize::MAX).unwrap_err();
    assert_eq!(e.code(), JsonErrorCode::InvalidJsonText);
    assert!(matches!(
        e,
        JsonError::InvalidJsonText {
            reason: InvalidTextReason::DatetimeHasNoText,
            offset: None,
            ..
        }
    ));
    assert_eq!(
        e.to_string(),
        "Invalid JSON text: an SQL/JSON item that holds a datetime has no JSON text."
    );
}

#[test]
fn an_item_of_any_depth_is_written_without_recursion() {
    // PLK nests 20,000 arrays. An item holds at most MAX_DEPTH levels.
    let item = build(|b| {
        for _ in 0..MAX_DEPTH {
            b.begin_array().unwrap();
        }
        for _ in 0..MAX_DEPTH {
            b.end().unwrap();
        }
    });
    let text = write_item(&item);
    assert_eq!(text.len(), 2 * MAX_DEPTH);
    assert_eq!(write_text("[[[]]]"), "[[[]]]");
}

#[test]
fn writing_stops_past_the_limit() {
    let item = parse("[1, 2, 3]", false).unwrap();
    assert_eq!(write(item.view(), 7).unwrap().as_deref(), Some("[1,2,3]"));
    assert_eq!(write(item.view(), 6).unwrap(), None);
    let abc = build(|b| b.string("abc").unwrap());
    assert_eq!(write(abc.view(), 4).unwrap(), None);
}

// ------------------------------------------------------------------------------------------------- PLR's own

#[test]
fn the_limit_counts_utf16_units() {
    // é is 1 unit and 2 bytes, 😀 is 2 units and 4 bytes, and \u0001 is 6 units.
    for (s, units) in [("\u{e9}", 3), ("\u{1F600}", 4), ("\u{1}", 8), ("a\"", 5)] {
        let item = build(|b| b.string(s).unwrap());
        assert!(write(item.view(), units).unwrap().is_some(), "{s:?}");
        assert_eq!(write(item.view(), units - 1).unwrap(), None, "{s:?}");
    }
}

#[test]
fn a_long_escaped_string_stops_before_it_is_written() {
    // 5,000,000 control characters would be 30,000,002 units.
    let item = build(|b| b.string(&"\u{1}".repeat(5_000_000)).unwrap());
    assert_eq!(write(item.view(), 30_000_001).unwrap(), None);
    assert_eq!(
        write(item.view(), 30_000_002).unwrap().map(|s| s.len()),
        Some(30_000_002)
    );
}

#[test]
fn every_limit_from_zero_to_the_length() {
    let item = parse(
        r#"{"a": [1, -2.50, 1e-7, "x\ny", {"": null}], "b\u0001": true}"#,
        false,
    )
    .unwrap();
    let text = write_item(&item);
    let units = text.encode_utf16().count();
    for max in 0..units {
        assert_eq!(write(item.view(), max).unwrap(), None, "{max}");
    }
    assert_eq!(write(item.view(), units).unwrap(), Some(text));
}

#[test]
fn the_limit_comes_before_a_later_datetime() {
    let item = build(|b| {
        b.begin_array().unwrap();
        b.string("abcdef").unwrap();
        b.timestamp(
            date(),
            JsonTime {
                hour: 1,
                minute: 2,
                second: 3,
                nanosecond: 0,
            },
            None,
        )
        .unwrap();
        b.end().unwrap();
    });
    // `["abcdef",` is 10 units. Past them is the datetime.
    for max in 0..10 {
        assert_eq!(write(item.view(), max).unwrap(), None, "{max}");
    }
    for max in [10, 11, usize::MAX] {
        assert_no_text(write(item.view(), max));
    }
}

#[test]
fn a_datetime_at_the_root_and_as_a_member() {
    let t = JsonTime {
        hour: 0,
        minute: 0,
        second: 0,
        nanosecond: 1,
    };
    let items = [
        build(|b| b.date(date()).unwrap()),
        build(|b| b.time(t, None).unwrap()),
        build(|b| b.time(t, Some(-60)).unwrap()),
        build(|b| b.timestamp(date(), t, Some(0)).unwrap()),
        build(|b| {
            b.begin_object().unwrap();
            b.key("k").unwrap();
            b.time(t, None).unwrap();
            b.end().unwrap();
        }),
    ];
    for item in items {
        assert_no_text(write(item.view(), usize::MAX));
    }
}

#[test]
fn decimals_are_plain_with_their_scale() {
    for (text, want) in [
        ("0.00", "0.00"),
        ("-0.0", "0.0"),
        ("0.05", "0.05"),
        ("-0.001", "-0.001"),
        ("10.50", "10.50"),
        ("-1234.5", "-1234.5"),
        (
            "99999999999999999999999999999999999999",
            "99999999999999999999999999999999999999",
        ),
        (
            "-123456789012345678901234567890.123456789",
            "-123456789012345678901234567890.123456789",
        ),
        (
            "0.000000000000000000000000000000000000000001",
            "0.000000000000000000000000000000000000000001",
        ),
    ] {
        assert_eq!(write_text(text), want, "{text}");
    }
}

#[test]
fn every_control_character_is_escaped() {
    let s: String = (0u8..0x20).map(char::from).collect();
    let item = build(|b| b.string(&s).unwrap());
    let text = write_item(&item);
    assert_eq!(
        text,
        "\"\\u0000\\u0001\\u0002\\u0003\\u0004\\u0005\\u0006\\u0007\\b\\t\\n\\u000b\\f\\r\\u000e\\u000f\
         \\u0010\\u0011\\u0012\\u0013\\u0014\\u0015\\u0016\\u0017\\u0018\\u0019\\u001a\\u001b\\u001c\\u001d\\u001e\\u001f\""
    );
    // `/` and DEL are kept as they are, as in PLK.
    assert_eq!(write_text("\"/\u{7f}\""), "\"/\u{7f}\"");
}

// ------------------------------------------------------------------------------------------------ round trips

/// `parse(write(parse(t)))` gives the same tape bytes as `parse(t)`.
fn round_trip(name: &str, item: &JsonItem, failures: &mut Vec<String>) {
    let text = write_item(item);
    match parse(&text, false) {
        Ok(back) if back.to_stored() == item.to_stored() => {}
        Ok(back) => failures.push(format!("{name}: {item:.200} came back as {back:.200}")),
        Err(e) => failures.push(format!("{name}: the written text {text:.200} fails: {e}")),
    }
}

#[test]
fn every_golden_success_and_json_test_suite_file_round_trips() {
    let mut failures = Vec::new();
    let mut count = 0;
    let golden = include_str!("data/plk-golden/text-golden.jsonl");
    for line in golden.lines().skip(1) {
        let case: Value = serde_json::from_str(line).unwrap();
        let parts = case["input"].as_array().unwrap();
        let unique = case["unique"].as_bool().unwrap();
        let got = if case["entry"] == "utf8" {
            partiql_json::parse_utf8(&common::input_bytes(parts), unique)
        } else {
            parse(&common::input_text(parts), unique)
        };
        if let Ok(item) = got {
            count += 1;
            round_trip(case["name"].as_str().unwrap(), &item, &mut failures);
        }
    }
    let suite = include_str!("data/JSONTestSuite/test_parsing.jsonl");
    for line in suite.lines().skip(1) {
        let case: Value = serde_json::from_str(line).unwrap();
        let name = case["name"].as_str().unwrap();
        let got = partiql_json::parse_utf8(
            &common::input_bytes(case["input"].as_array().unwrap()),
            false,
        );
        if name.starts_with("y_") {
            count += 1;
            round_trip(name, &got.unwrap(), &mut failures);
        }
    }
    assert!(count >= 200, "{count}");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
