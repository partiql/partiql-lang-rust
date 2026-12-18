#![no_main]
//! Any bytes as JSON text, through `parse_utf8` and, when they are UTF-8, `parse`, with unique keys off and on.
//!
//! - No panic, and never an internal error.
//! - On success, the tape validates, and `parse(write(item))` gives the same tape bytes.
//! - On error, the offset is at most the text's length in UTF-16 units.
//! - `parse` and `parse_utf8` agree, and a reused `JsonTextParser` agrees with a fresh one.
//! - `parse`, which takes the fast path when it can, agrees with the exact path alone.
//! - If unique keys on succeeds, unique keys off gives the same tape. If off fails, on fails too, with the same
//!   error or a repeated key, which PLK reports before a later syntax error.

use std::cell::RefCell;

use libfuzzer_sys::fuzz_target;
use partiql_json::{parse, parse_utf8, write, JsonError, JsonErrorCode, JsonTextParser};
use partiql_json_item::{JsonItem, JsonView};

thread_local! {
    /// One parser for every input, so its pooled key sets and buffers carry state from one text to the next.
    static REUSED: RefCell<JsonTextParser> = RefCell::new(JsonTextParser::new());
}

fn units(bytes: &[u8]) -> u64 {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.encode_utf16().count() as u64,
        Err(_) => bytes.len() as u64,
    }
}

fn offset(e: &JsonError) -> Option<u64> {
    match e {
        JsonError::InvalidJsonText { offset, .. } => *offset,
        JsonError::JsonDuplicateKey { offset, .. } => Some(*offset),
        _ => None,
    }
}

fn same(a: &Result<JsonItem, JsonError>, b: &Result<JsonItem, JsonError>) -> bool {
    match (a, b) {
        (Ok(x), Ok(y)) => x.to_stored() == y.to_stored(),
        (Err(x), Err(y)) => x == y,
        _ => false,
    }
}

fn check(data: &[u8], unique_keys: bool) -> Result<JsonItem, JsonError> {
    let r = parse_utf8(data, unique_keys);
    if let Ok(text) = std::str::from_utf8(data) {
        let r2 = parse(text, unique_keys);
        assert!(same(&r, &r2), "parse_utf8 {r:?} but parse {r2:?}");
        let exact = JsonTextParser::new().parse_without_fast_path(text, unique_keys);
        assert!(same(&r2, &exact), "parse {r2:?} but the exact path {exact:?}");
    }
    let r3 = REUSED.with(|p| p.borrow_mut().parse_utf8(data, unique_keys));
    assert!(
        same(&r, &r3),
        "a fresh parser {r:?} but a reused one {r3:?}"
    );
    match &r {
        Ok(item) => {
            let stored = item.to_stored();
            JsonView::validate(&stored).expect("the parser makes a valid tape");
            let text = write(item.view(), usize::MAX)
                .expect("a parsed item has JSON text")
                .expect("no limit");
            let back = parse(&text, unique_keys).unwrap_or_else(|e| panic!("{text:?}: {e}"));
            assert_eq!(back.to_stored(), stored, "{text:?}");
        }
        Err(e) => {
            assert_ne!(e.code(), JsonErrorCode::InternalError, "{e}");
            if let Some(o) = offset(e) {
                assert!(o <= units(data), "{e}");
            }
        }
    }
    r
}

fuzz_target!(|data: &[u8]| {
    let off = check(data, false);
    let on = check(data, true);
    match (&off, &on) {
        (Ok(a), Ok(b)) => assert_eq!(a.to_stored(), b.to_stored()),
        (Ok(_), Err(e)) => assert_eq!(e.code(), JsonErrorCode::JsonDuplicateKey, "{e}"),
        (Err(a), Err(b)) => assert!(
            a == b || b.code() == JsonErrorCode::JsonDuplicateKey,
            "off {a:?}, on {b:?}"
        ),
        (Err(a), Ok(_)) => panic!("unique keys on accepts what off refuses: {a:?}"),
    }
});
