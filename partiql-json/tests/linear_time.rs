//! Adversarial texts parse in time linear in their size. Each shape must stay within 4 times the time per byte of
//! ordinary rows. A quadratic shape at these sizes would take thousands of times longer.
//!
//! The texts are 19 MB, just under the text limit, in a release build and 4 MB in a debug build, which is about 15 times slower.

use std::time::{Duration, Instant};

use partiql_json::{parse, JsonErrorCode};

fn size() -> usize {
    if cfg!(debug_assertions) {
        4_000_000
    } else {
        19_000_000
    }
}

/// An array of rows of about 300 bytes, nested 3 levels.
fn ordinary_rows(size: usize) -> String {
    let row = r#"{"id":12345,"name":"customer name here","tags":["a","b","c"],"addr":{"city":"Seattle","zip":"98109","geo":[47.6,-122.3]},"score":10.5,"ok":true,"note":"some text with \"escapes\" and \u00e9"}"#;
    let mut t = String::with_capacity(size + row.len());
    t.push('[');
    while t.len() + row.len() + 2 < size {
        t.push_str(row);
        t.push(',');
    }
    t.push_str("1]");
    t
}

/// The shortest of three parses, in seconds per byte.
fn time_per_byte(text: &str, unique_keys: bool, must_parse: bool) -> f64 {
    let mut best = Duration::MAX;
    for _ in 0..3 {
        let start = Instant::now();
        let r = parse(text, unique_keys);
        best = best.min(start.elapsed());
        if must_parse {
            r.unwrap_or_else(|e| panic!("{e}"));
        }
    }
    best.as_secs_f64() / text.len() as f64
}

fn check(name: &str, text: &str, unique_keys: bool, must_parse: bool) {
    let base = time_per_byte(&ordinary_rows(size()), false, true);
    let t = time_per_byte(text, unique_keys, must_parse);
    assert!(
        t <= base * 4.0,
        "{name}: {:.2} ns per byte, ordinary rows {:.2}",
        t * 1e9,
        base * 1e9
    );
}

#[test]
fn a_wide_object_then_many_small_objects_with_unique_keys() {
    // One object with about a third of the text in keys, then small objects. Each small object reuses a pooled
    // key set, and the wide object's large set is not pooled, so each small object costs its own size.
    let n = size() / 30;
    let mut t = String::from("[{");
    for i in 0..n {
        if i > 0 {
            t.push(',');
        }
        t.push_str(&format!("\"k{i}\":0"));
    }
    t.push('}');
    while t.len() < size() {
        t.push_str(",{\"a\":1,\"b\":2}");
    }
    t.push(']');
    check("wide then small", &t, true, true);
}

#[test]
fn a_wide_object_of_escaped_keys_with_unique_keys() {
    let mut t = String::from("{");
    let mut i = 0;
    while t.len() < size() {
        if i > 0 {
            t.push(',');
        }
        t.push_str(&format!("\"\\u0041{i}\":0"));
        i += 1;
    }
    t.push('}');
    check("escaped keys", &t, true, true);
}

#[test]
fn levels_254_deep_around_a_wide_array() {
    let mut t = "[".repeat(254);
    t.push('1');
    while t.len() < size() {
        t.push_str(",1");
    }
    t.push_str(&"]".repeat(254));
    check("254 levels", &t, false, true);
}

#[test]
fn many_39_digit_numbers() {
    let n = "123456789012345678901234567890123456789";
    let mut t = String::from("[");
    t.push_str(n);
    while t.len() < size() {
        t.push(',');
        t.push_str(n);
    }
    t.push(']');
    check("39-digit numbers", &t, false, true);
}

#[test]
fn long_invalid_words() {
    // Jackson's error stops 256 characters into a bad word, so a long word costs no more than a short one.
    let t = format!("[{}]", "a".repeat(size()));
    let e = parse(&t, false).unwrap_err();
    assert_eq!(e.code(), JsonErrorCode::InvalidJsonText);
    check("a long word", &t, false, false);
}

#[test]
fn repeated_maximum_length_keys() {
    // Objects of one 50,000-unit key each, the same key in every object, with unique keys: each key is hashed
    // once and compared only within its own object.
    let key = "k".repeat(partiql_json::MAX_KEY_LENGTH);
    let mut t = String::from("[");
    while t.len() < size() {
        if t.len() > 1 {
            t.push(',');
        }
        t.push_str(&format!("{{\"{key}\":1}}"));
    }
    t.push(']');
    check("long keys", &t, true, true);
}

#[test]
fn deep_nesting_past_the_limit_stops_at_once() {
    // The depth check fires at the 256th `[`, before the rest of the text is read.
    let t = "[".repeat(size());
    let start = Instant::now();
    let e = parse(&t, false).unwrap_err();
    assert_eq!(e.code(), JsonErrorCode::JsonLimitExceeded);
    assert!(start.elapsed() < Duration::from_secs(1));
}
