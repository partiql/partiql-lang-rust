#![no_main]
//! Arbitrary bytes through `from_trusted`. Every accessor, `Display`, `==`, `cmp`, `Hash` and `item` must return
//! without a panic, and the iterators must stay within the input.

use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;

use libfuzzer_sys::fuzz_target;
use partiql_json_item::{JsonBuilder, JsonItem, JsonView};

fuzz_target!(|data: &[u8]| {
    let v = JsonView::from_trusted(data);
    let n = data.len();
    let _ = (v.kind(), v.scalar(), v.len(), v.is_empty(), v.to_string());
    for i in 0..8 {
        if let Some(e) = v.get(i) {
            let _ = e.to_string();
        }
    }
    let elements = v.elements();
    assert!(elements.size_hint().1.is_some_and(|m| m <= n));
    assert!(elements.count() <= n);
    let members = v.members();
    assert!(members.size_hint().1.is_some_and(|m| m <= n));
    for (k, m) in members {
        let _ = (k.len(), m.to_string());
    }
    assert!(v == JsonView::from_trusted(data));
    let half = JsonView::from_trusted(&data[..n / 2]);
    let _ = (v.cmp(&half), v == half);
    v.hash(&mut DefaultHasher::new());
    let mut b = JsonBuilder::new();
    if b.item(v).is_ok() {
        let item = b.finish().expect("a validated copy");
        assert!(JsonItem::from_stored(&item.to_stored()).is_ok());
    }
});
