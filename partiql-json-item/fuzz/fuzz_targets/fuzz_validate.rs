#![no_main]
//! Arbitrary bytes as a stored tape. If the validator accepts them, every accessor, `Display`, `==`, `cmp`, `Hash`
//! and a round trip through `to_stored` must work.

use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use libfuzzer_sys::fuzz_target;
use partiql_json_item::{JsonBuilder, JsonItem, JsonView};

fn walk(item: &JsonItem) {
    let mut stack = vec![item.clone()];
    while let Some(i) = stack.pop() {
        let _ = (i.kind(), i.scalar(), i.len(), i.to_string());
        if let Some(n) = i.len() {
            for k in 0..n {
                assert!(i.get(k).is_some() || i.view().is_object());
            }
        }
        stack.extend(i.elements());
        stack.extend(i.members().map(|(_, v)| v));
    }
}

fuzz_target!(|data: &[u8]| {
    let Ok(view) = JsonView::validate(data) else {
        assert!(JsonItem::from_stored(data).is_err());
        return;
    };
    let item = JsonItem::from_stored(data).expect("the validator accepted it");
    assert_eq!(data, &item.to_stored()[..]);
    walk(&item);
    let back = JsonItem::from_stored(&item.to_stored()).expect("round trip");
    assert_eq!(item, back);
    assert_eq!(item.cmp(&back), Ordering::Equal);
    let (mut h1, mut h2) = (DefaultHasher::new(), DefaultHasher::new());
    item.hash(&mut h1);
    back.hash(&mut h2);
    assert_eq!(h1.finish(), h2.finish());
    assert_eq!(view.to_string(), item.to_string());
    let mut b = JsonBuilder::new();
    b.item(view).expect("a valid view copies");
    assert_eq!(item, b.finish().expect("complete"));
});
