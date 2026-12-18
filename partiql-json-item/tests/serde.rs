//! Serde: an item is its stored tape, and reading one validates it.
#![cfg(feature = "serde")]

mod common;

use common::*;
use partiql_json_item::JsonItem;

#[test]
fn round_trip() {
    for item in samples() {
        let json = serde_json::to_string(&item).expect("serialize");
        let back: JsonItem = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(item.to_stored(), back.to_stored());
    }
}

#[test]
fn a_corrupt_tape_is_an_error() {
    let mut tape = every_tag().to_stored();
    tape[1] = 0x00;
    let json = serde_json::to_string(&tape).expect("serialize");
    let err = serde_json::from_str::<JsonItem>(&json).expect_err("corrupt");
    assert!(err.to_string().contains("invalid tape at byte 1"), "{err}");
    assert!(serde_json::from_str::<JsonItem>("[2, 1]").is_err());
    assert!(serde_json::from_str::<JsonItem>("\"x\"").is_err());
}
