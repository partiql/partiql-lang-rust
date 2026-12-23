#![no_main]
//! UTF-8 text of up to 4 KB, against serde_json as an oracle for valid JSON text (RFC 8259).
//!
//! serde_json accepts exactly when this parser does, with unique keys off. The known differences are skipped:
//! a lone surrogate, nesting deeper than 128 (serde_json's limit), a number out of range for a double, and a
//! limit such as a number of more than 1,000 characters. So is an object with serde_json's own key for a number,
//! which it reads as a number, not as an object ([`NUMBER_KEY`]).
//!
//! When the text has no repeated key, the two values must also match: the same structure and order (serde_json's
//! `preserve_order`), the same strings, and the same numbers, compared on the number's text
//! (`arbitrary_precision`).

use libfuzzer_sys::fuzz_target;
use partiql_json::{parse, write, JsonError};
use partiql_json_item::{JsonKind, JsonScalar, JsonView};
use serde_json::Value;

const MAX_INPUT: usize = 4096;

/// With `arbitrary_precision`, serde_json carries a number through serde as an object with this one key, so it reads
/// such an object in the text as a number, or refuses it.
const NUMBER_KEY: &str = "$serde_json::private::Number";

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT {
        return;
    }
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let ours = parse(text, false);
    let theirs: Result<Value, _> = serde_json::from_str(text);
    if ours.as_ref().is_ok_and(|item| has_number_key(item.view())) {
        return;
    }
    match (&ours, &theirs) {
        (Ok(item), Ok(value)) => {
            if parse(text, true).is_ok() {
                same(item.view(), value, text);
            }
        }
        (Err(e), Ok(_)) if known_difference(e) => {}
        (Err(_), Err(e)) if e.to_string().contains("recursion limit") => {}
        (Ok(_), Err(e)) if e.to_string().contains("recursion limit") => {}
        (Err(_), Err(_)) => {}
        (Ok(_), Err(e)) => panic!("only serde_json refuses {text:?}: {e}"),
        (Err(e), Ok(_)) => panic!("only PartiQL refuses {text:?}: {e}"),
    }
});

/// Whether an object at any depth has [`NUMBER_KEY`], however the text spells it.
fn has_number_key(v: JsonView<'_>) -> bool {
    match v.kind() {
        JsonKind::Array => v.elements().any(has_number_key),
        JsonKind::Object => v.members().any(|(k, e)| k == NUMBER_KEY || has_number_key(e)),
        _ => false,
    }
}

/// The cases where this parser refuses valid JSON text on purpose.
fn known_difference(e: &JsonError) -> bool {
    matches!(
        e,
        JsonError::FeatureNotSupported { .. }
            | JsonError::NumericValueOutOfRange { .. }
            | JsonError::JsonLimitExceeded { .. }
    )
}

/// Walks the item and serde_json's value together. Neither nests past 128 here, as serde_json refused deeper text.
fn same(v: JsonView<'_>, value: &Value, text: &str) {
    match (v.kind(), value) {
        (JsonKind::Null, Value::Null) => {}
        (JsonKind::Array, Value::Array(a)) => {
            assert_eq!(v.len(), Some(a.len()), "{text:?}");
            for (e, x) in v.elements().zip(a) {
                same(e, x, text);
            }
        }
        (JsonKind::Object, Value::Object(o)) => {
            assert_eq!(v.len(), Some(o.len()), "{text:?}");
            for ((k, e), (k2, x)) in v.members().zip(o) {
                assert_eq!(k, k2.as_str(), "{text:?}");
                same(e, x, text);
            }
        }
        (JsonKind::Scalar, _) => scalar(v, value, text),
        (k, x) => panic!("{text:?}: {k:?} but serde_json {x:?}"),
    }
}

fn scalar(v: JsonView<'_>, value: &Value, text: &str) {
    let s = v.scalar().expect("a scalar");
    match (&s, value) {
        (JsonScalar::Bool(a), Value::Bool(b)) => assert_eq!(a, b, "{text:?}"),
        (JsonScalar::String(a), Value::String(b)) => assert_eq!(*a, b.as_str(), "{text:?}"),
        (JsonScalar::Double(d), Value::Number(n)) => {
            let t = n.to_string();
            assert!(t.contains(['e', 'E']), "{text:?}: DOUBLE for {t}");
            let want: f64 = t.parse().expect("a double");
            // The item stores -0.0 as 0.0.
            assert!(*d == want, "{text:?}: {d} for {t}");
        }
        (JsonScalar::Int(_) | JsonScalar::BigInt(_) | JsonScalar::Decimal(_), Value::Number(n)) => {
            let t = n.to_string();
            assert!(!t.contains(['e', 'E']), "{text:?}: an exact number for {t}");
            assert_eq!(
                matches!(s, JsonScalar::Decimal(_)),
                t.contains('.') || i64::from_str_radix(&t, 10).is_err(),
                "{text:?}: {s:?} for {t}"
            );
            // An exact number keeps every digit, but a zero has no sign.
            let want = if t.bytes().all(|b| matches!(b, b'-' | b'0' | b'.')) {
                t.trim_start_matches('-')
            } else {
                t.as_str()
            };
            let got = write(v, usize::MAX).expect("writes").expect("no limit");
            assert_eq!(got, want, "{text:?}");
        }
        (x, y) => panic!("{text:?}: {x:?} but serde_json {y:?}"),
    }
}
