//! `Ord`, the canonical order, and its agreement with `==` and `Hash`.

mod common;

use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use common::*;
use partiql_json_item::*;

fn hash_of(item: &JsonItem) -> u64 {
    let mut h = DefaultHasher::new();
    item.hash(&mut h);
    h.finish()
}

fn object(members: &[(&str, i32)]) -> JsonItem {
    build(|b| {
        b.begin_object()?;
        for (k, v) in members {
            b.key(k)?;
            b.int(*v)?;
        }
        b.end()
    })
}

fn array(v: &[i32]) -> JsonItem {
    build(|b| {
        b.begin_array()?;
        for x in v {
            b.int(*x)?;
        }
        b.end()
    })
}

/// About 40 items: every tag, precision variants, repeated keys, reordered members and nested objects.
fn items() -> Vec<JsonItem> {
    let mut v = vec![
        build(|b| b.null()),
        build(|b| b.bool(false)),
        build(|b| b.bool(true)),
        build(|b| b.int(-1)),
        build(|b| b.int(1)),
        build(|b| b.int(256)),
        build(|b| b.bigint(1)),
        build(|b| b.bigint(1 << 40)),
        build(|b| b.decimal_i128(105, 1)),
        build(|b| b.decimal_i128_with_precision(105, 1, 12)),
        build(|b| b.decimal_i128(1050, 2)),
        build(|b| b.decimal_digits(false, &"9".repeat(40), 3)),
        build(|b| b.decimal_digits_with_precision(false, &"9".repeat(40), 3, 900)),
        build(|b| b.decimal_digits(true, &"9".repeat(40), 3)),
        build(|b| b.double(0.0)),
        build(|b| b.double(-0.0)),
        build(|b| b.double(1.5)),
        build(|b| b.string("")),
        build(|b| b.string("a")),
        build(|b| b.string("b")),
        build(|b| b.date(DATE)),
        build(|b| b.time(TIME, None)),
        build(|b| b.time(TIME, Some(0))),
        build(|b| b.time(TIME, Some(OFFSET))),
        build(|b| b.timestamp(DATE, TIME, None)),
        build(|b| b.timestamp(DATE, TIME, Some(OFFSET))),
        array(&[]),
        array(&[1]),
        array(&[1, 2]),
        array(&[2, 1]),
        array(&[1, 1]),
        object(&[]),
        object(&[("a", 1)]),
        object(&[("a", 1), ("b", 2)]),
        object(&[("b", 2), ("a", 1)]),
        object(&[("a", 1), ("a", 1), ("b", 2)]),
        object(&[("a", 1), ("b", 2), ("b", 2)]),
        object(&[("a", 2), ("a", 1), ("b", 2)]),
        object(&[("a", 2), ("b", 1)]),
    ];
    v.extend(samples());
    let nested = |swap: bool| {
        build(|b| {
            b.begin_array()?;
            b.begin_object()?;
            let (x, y) = if swap { ("y", "x") } else { ("x", "y") };
            b.key(x)?;
            b.begin_object()?;
            b.key("p")?;
            b.int(1)?;
            b.key("q")?;
            b.null()?;
            b.end()?;
            b.key(y)?;
            b.string(y)?;
            b.end()?;
            b.end()
        })
    };
    v.push(nested(false));
    v.push(nested(true));
    v
}

/// `a == b` exactly when `cmp` is `Equal`, equal items hash alike, and `cmp` is total, antisymmetric and
/// transitive.
#[test]
fn eq_hash_and_ord_agree() {
    let items = items();
    assert!(items.len() >= 40, "{}", items.len());
    for a in &items {
        for b in &items {
            let ab = a.cmp(b);
            assert_eq!(ab == Ordering::Equal, a == b, "{a} and {b}");
            assert_eq!(ab.reverse(), b.cmp(a), "{a} and {b}");
            assert_eq!(a.partial_cmp(b), Some(ab));
            assert_eq!(a.view().cmp(&b.view()), ab);
            if a == b {
                assert_eq!(hash_of(a), hash_of(b), "{a} and {b}");
            }
            for c in &items {
                if ab != Ordering::Greater && b.cmp(c) != Ordering::Greater {
                    assert_ne!(a.cmp(c), Ordering::Greater, "{a}, {b} and {c}");
                }
            }
        }
    }
}

/// Kinds in PLK's `JsonKind` order: null, scalar, array, object.
#[test]
fn kinds_order_as_plk_numbers_them() {
    let kinds = [
        build(|b| b.null()),
        build(|b| b.bool(false)),
        build(|b| b.string("z")),
        array(&[]),
        array(&[9, 9, 9]),
        object(&[]),
        object(&[("a", 1)]),
    ];
    for w in kinds.windows(2) {
        assert!(w[0] <= w[1], "{} and {}", w[0], w[1]);
    }
    assert!(kinds[1] > kinds[0]);
    assert!(kinds[3] > kinds[2]);
    assert!(kinds[5] > kinds[4]);
}

/// Arrays compare element by element, then by count. Objects compare their sorted members, then their count.
#[test]
fn containers_compare_element_by_element_then_count() {
    assert!(array(&[1]) < array(&[1, 1]));
    assert!(array(&[1, 2]) < array(&[2]));
    assert!(object(&[("a", 1)]) < object(&[("a", 1), ("a", 1)]));
    assert!(object(&[("b", 2), ("a", 1)]) < object(&[("b", 1)]));
    assert_eq!(
        object(&[("b", 2), ("a", 1)]).cmp(&object(&[("a", 1), ("b", 2)])),
        Ordering::Equal
    );
}

/// The order inside a tag is by tape bytes, not numeric: INT 256 sorts before INT 1, since the tape is
/// little-endian. Nothing needs a numeric order, because SQL refuses to compare values of type JSON.
#[test]
fn the_order_inside_a_tag_is_not_numeric() {
    assert!(build(|b| b.int(256)) < build(|b| b.int(1)));
}

/// The declared precision is left out of the order, as it is out of `==`.
#[test]
fn precision_is_not_part_of_the_order() {
    let p3 = build(|b| b.decimal_i128(105, 1));
    let p12 = build(|b| b.decimal_i128_with_precision(105, 1, 12));
    assert_eq!(p3.cmp(&p12), Ordering::Equal);
}

/// Sorting puts equal items next to each other, whatever their member order.
#[test]
fn sorting_groups_equal_items() {
    let mut v = vec![
        object(&[("a", 1), ("b", 2)]),
        array(&[1]),
        object(&[("b", 2), ("a", 1)]),
        array(&[1]),
    ];
    v.sort();
    assert_eq!(v[0], v[1]);
    assert_eq!(v[2], v[3]);
}
