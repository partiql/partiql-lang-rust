//! PLR's own parser tests: UTF-16 counting at each limit, the tape at the text limit, a reused parser, and the
//! error type. The golden file covers PLK parity.

mod common;

use partiql_json::{
    parse, parse_utf8, InvalidTextReason, JsonError, JsonErrorCode, JsonLimit, JsonTextParser,
    MAX_KEY_LENGTH, MAX_STRING_LENGTH, MAX_TEXT_LENGTH,
};

fn limit_of(r: Result<partiql_json_item::JsonItem, JsonError>) -> Option<JsonLimit> {
    match r {
        Err(JsonError::JsonLimitExceeded { limit, .. }) => Some(limit),
        Err(e) => panic!("{e}"),
        Ok(_) => None,
    }
}

/// One character of each UTF-8 width, with its UTF-16 width.
const WIDTHS: &[(&str, usize)] = &[("a", 1), ("\u{e9}", 1), ("\u{20ac}", 1), ("\u{1F600}", 2)];

#[test]
fn a_string_at_its_limit_and_one_past_in_utf16_units() {
    for &(c, w) in WIDTHS {
        let n = MAX_STRING_LENGTH / w;
        let at = format!("\"{}\"", c.repeat(n));
        assert_eq!(limit_of(parse(&at, false)), None, "{c:?} at the limit");
        // One more unit: an ASCII character after the run.
        let past = format!("\"{}a\"", c.repeat(n));
        assert_eq!(
            limit_of(parse(&past, false)),
            Some(JsonLimit::StringLength),
            "{c:?} past the limit"
        );
    }
}

#[test]
fn a_key_at_its_limit_and_one_past_in_utf16_units() {
    for &(c, w) in WIDTHS {
        let n = MAX_KEY_LENGTH / w;
        let at = format!("{{\"{}\":1}}", c.repeat(n));
        assert_eq!(limit_of(parse(&at, true)), None, "{c:?} at the limit");
        let past = format!("{{\"{}a\":1}}", c.repeat(n));
        assert_eq!(
            limit_of(parse(&past, true)),
            Some(JsonLimit::KeyLength),
            "{c:?} past the limit"
        );
    }
}

#[test]
fn an_escape_counts_the_units_it_decodes_to() {
    let at = format!("\"{}\"", "\\n".repeat(MAX_STRING_LENGTH));
    assert_eq!(limit_of(parse(&at, false)), None);
    let past = format!("\"{}\\n\"", "\\n".repeat(MAX_STRING_LENGTH));
    assert_eq!(limit_of(parse(&past, false)), Some(JsonLimit::StringLength));
    // An escaped surrogate pair is 2 units.
    let at = format!("{{\"{}\":1}}", "\\uD83D\\uDE00".repeat(MAX_KEY_LENGTH / 2));
    assert_eq!(limit_of(parse(&at, false)), None);
    let past = format!("{{\"{}a\":1}}", "\\uD83D\\uDE00".repeat(MAX_KEY_LENGTH / 2));
    assert_eq!(limit_of(parse(&past, false)), Some(JsonLimit::KeyLength));
}

#[test]
fn the_text_limit_counts_utf16_units() {
    // 20,000,000 units in 60,000,000 bytes is within the limit.
    let at = "\u{20ac}".repeat(MAX_TEXT_LENGTH);
    assert_eq!(
        parse(&at, false).unwrap_err().code(),
        JsonErrorCode::InvalidJsonText,
        "a bad word, not the text limit"
    );
    let past = format!("{at} ");
    assert_eq!(limit_of(parse(&past, false)), Some(JsonLimit::TextLength));
    // An astral character counts 2.
    let astral = "\u{1F600}".repeat(MAX_TEXT_LENGTH / 2 + 1);
    assert_eq!(limit_of(parse(&astral, false)), Some(JsonLimit::TextLength));
}

#[test]
fn the_tape_at_the_text_limit_fits_the_cap() {
    // About 6.5 tape bytes per character is the worst case (see `MAX_TAPE_BYTES`). `[0.0,0.0,...]` is 6.25.
    let mut t = String::with_capacity(MAX_TEXT_LENGTH);
    t.push('[');
    while t.len() + 8 <= MAX_TEXT_LENGTH {
        t.push_str("0.0,");
    }
    t.push_str("0.0]");
    let item = parse(&t, false).unwrap();
    let tape = item.view().as_bytes().len();
    assert!(tape <= 130_000_001, "tape of {tape} bytes");

    let mut t = String::with_capacity(MAX_TEXT_LENGTH);
    t.push('[');
    while t.len() + 6 <= MAX_TEXT_LENGTH {
        t.push_str("[],");
    }
    t.push_str("[]]");
    let item = parse(&t, false).unwrap();
    assert!(item.view().as_bytes().len() <= 130_000_001);
}

#[test]
fn a_reused_parser_gives_the_same_results() {
    let mut p = JsonTextParser::new();
    let texts = [
        (r#"{"a":1,"b":{"a":2}}"#, true),
        (r#"{"a":1,"a":2}"#, true),
        (r#"{"a":[1,"x\ny"],"b":{"é":3}}"#, true),
        ("[1, 2", false),
        (r#"{"a":{"b":{"c":1}},"d":"é"}"#, true),
        ("1e400", false),
        (r#"[{"a":1},{"a":1},{"b":1,"b":2}]"#, true),
    ];
    for _ in 0..3 {
        for (t, u) in texts {
            let fresh = parse(t, u).map(|i| common::render(i.view(), false));
            let reused = p.parse(t, u).map(|i| common::render(i.view(), false));
            assert_eq!(fresh, reused, "{t}");
        }
    }
    assert_eq!(
        p.parse_utf8(b"[1]", false)
            .map(|i| common::render(i.view(), false)),
        Ok("[INTEGER(1)]".to_string())
    );
}

#[test]
fn an_escaped_key_repeats_a_plain_one_across_nesting() {
    // The outer object's escaped keys stay in the key buffer while an inner object adds and drops its own.
    let t = r#"{"\u0061":1,"b":{"\u0063":1,"d":{"e":1}},"\u0062x":2,"a":3}"#;
    match parse(t, true).unwrap_err() {
        JsonError::JsonDuplicateKey { offset, .. } => {
            assert_eq!(offset, t.rfind("\"a\"").unwrap() as u64)
        }
        other => panic!("{other}"),
    }
    assert!(parse(t, false).is_ok());
}

#[test]
fn errors_have_plks_codes_and_messages() {
    let e = parse("[1,]", false).unwrap_err();
    assert_eq!(e.code(), JsonErrorCode::InvalidJsonText);
    assert_eq!(e.code().name(), "INVALID_JSON_TEXT");
    assert_eq!(
        e.to_string(),
        "Invalid JSON text at offset 3: an unexpected character."
    );

    let e = parse("", false).unwrap_err();
    assert_eq!(
        e.to_string(),
        "Invalid JSON text: the text ends before a value is complete."
    );

    let e = parse_utf8(b"\xff", false).unwrap_err();
    assert!(matches!(
        e,
        JsonError::InvalidJsonText {
            reason: InvalidTextReason::NotUtf8,
            offset: None,
            ..
        }
    ));

    let e = parse(&"[".repeat(256), false).unwrap_err();
    assert_eq!(
        e.to_string(),
        "JSON text exceeds the nesting depth limit of 255."
    );
    assert_eq!(e.sqlstate(), None);
    assert!(e.is_fatal());

    let e = parse(r#"{"a":1,"a":2}"#, true).unwrap_err();
    assert_eq!(
        e.to_string(),
        "JSON text repeats a key at offset 7, which WITH UNIQUE KEYS does not allow."
    );

    let e = parse("1e400", false).unwrap_err();
    assert_eq!(
        e.to_string(),
        "Numeric value out of range for DOUBLE: 1e400."
    );

    let e = parse(r#""\uD800""#, false).unwrap_err();
    assert_eq!(e.code().name(), "FEATURE_NOT_SUPPORTED");
    assert_eq!(
        e.to_string(),
        "This database implementation does not yet support: a lone surrogate in JSON text"
    );
}

#[test]
fn offsets_count_utf16_units() {
    // "é" is one unit and "😀" is two, so the `]` after `1,` is at unit 9, byte 11.
    let offset = |t: &str| match parse(t, false).unwrap_err() {
        JsonError::InvalidJsonText { offset, .. } => offset,
        other => panic!("{other}"),
    };
    assert_eq!(offset("[\"\u{e9}\u{1F600}\",1,]"), Some(9));
    assert_eq!(offset("\"\u{1F600}\\x\""), Some(4));
}

#[test]
fn numbers_keep_their_exact_value_and_scale() {
    let r = |t: &str| common::render(parse(t, false).unwrap().view(), false);
    assert_eq!(r("0.001"), "DECIMAL(1,3)(0.001)");
    assert_eq!(r("-0.0"), "DECIMAL(1,1)(0.0)");
    assert_eq!(r("10.50"), "DECIMAL(4,2)(10.50)");
    assert_eq!(
        r("123456789012345678901234567890123456789"),
        "DECIMAL(39,0)(123456789012345678901234567890123456789)"
    );
    assert_eq!(
        r("-100000000000000000000000000000000000000"),
        "DECIMAL(39,0)(-100000000000000000000000000000000000000)"
    );
    let scale_998 = format!("0.{}1", "0".repeat(997));
    assert_eq!(r(&scale_998), format!("DECIMAL(1,998)({scale_998})"));
    assert_eq!(r("-0e0"), format!("DOUBLE(0x{:016x})", 0f64.to_bits()));
}

#[test]
fn function_type_mismatch_has_plk_code_and_no_sqlstate() {
    let e = partiql_json::JsonError::function_type_mismatch("INT");
    assert_eq!(e.code().name(), "FUNCTION_TYPE_MISMATCH");
    assert_eq!(e.sqlstate(), None);
    assert!(!e.is_fatal());
    assert_eq!(
        e.to_string(),
        "Function reference JSON(INT) cannot resolve to one of: JSON(CHAR), JSON(VARCHAR), JSON(CLOB), JSON(STRING)."
    );
}
