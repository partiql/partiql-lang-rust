//! `==` and `Hash`, which follow PLK's matcher rule (`runner/util/ResultMatch.kt:98-138`) and skip a decimal's
//! declared precision.

mod common;

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use common::*;
use partiql_json_item::*;

fn hash_of(item: &JsonItem) -> u64 {
    let mut h = DefaultHasher::new();
    item.hash(&mut h);
    h.finish()
}

fn same(a: &JsonItem, b: &JsonItem) {
    assert_eq!(a, b, "{a} and {b}");
    assert_eq!(hash_of(a), hash_of(b), "{a} and {b}");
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

/// Two items that differ only in precision are equal and hash alike, though their bytes differ. This is the
/// one exception to "equal items have equal bytes".
#[test]
fn precision_is_not_part_of_the_value() {
    let p3 = build(|b| b.decimal_i128(105, 1));
    let p12 = build(|b| b.decimal_i128_with_precision(105, 1, 12));
    assert_ne!(p3.to_stored(), p12.to_stored());
    same(&p3, &p12);

    let digits = "7".repeat(45);
    let e45 = build(|b| b.decimal_digits(false, &digits, 2));
    let e998 = build(|b| b.decimal_digits_with_precision(false, &digits, 2, 998));
    assert_ne!(e45.to_stored(), e998.to_stored());
    same(&e45, &e998);

    // Inside an array, which takes the lockstep walk, and inside a reordered object, which takes the rank walk.
    let in_array = |p: u16| {
        build(|b| {
            b.begin_array()?;
            b.decimal_i128_with_precision(105, 1, p)?;
            b.end()
        })
    };
    same(&in_array(3), &in_array(38));
    let in_object = |p: u16, first: bool| {
        build(|b| {
            b.begin_object()?;
            if first {
                b.key("d")?;
                b.decimal_i128_with_precision(105, 1, p)?;
            }
            b.key("x")?;
            b.null()?;
            if !first {
                b.key("d")?;
                b.decimal_i128_with_precision(105, 1, p)?;
            }
            b.end()
        })
    };
    same(&in_object(3, true), &in_object(20, false));
}

/// `numbersMatchByTypeValueAndScale` (`ResultMatchTest.kt:44-51`): `10.5` is not `10.50`, and `7` is not `7.0`.
#[test]
fn numbers_match_by_type_value_and_scale() {
    assert_ne!(
        build(|b| b.decimal_i128(105, 1)),
        build(|b| b.decimal_i128(1050, 2))
    );
    assert_ne!(build(|b| b.int(7)), build(|b| b.decimal_i128(70, 1)));
    assert_ne!(build(|b| b.int(7)), build(|b| b.bigint(7)));
    assert_ne!(build(|b| b.int(7)), build(|b| b.double(7.0)));
    same(&build(|b| b.double(0.0)), &build(|b| b.double(-0.0)));
}

/// `objectsMatchInAnyOrderAndCountRepeats` (`ResultMatchTest.kt:30-36`).
#[test]
fn objects_match_in_any_order_and_count_repeats() {
    same(
        &object(&[("a", 1), ("b", 2)]),
        &object(&[("b", 2), ("a", 1)]),
    );
    same(
        &object(&[("a", 1), ("a", 2), ("b", 3)]),
        &object(&[("b", 3), ("a", 2), ("a", 1)]),
    );
    // Same length and the same keys, but the repeats differ.
    assert_ne!(
        object(&[("a", 1), ("a", 1), ("b", 2)]),
        object(&[("a", 1), ("b", 2), ("b", 2)])
    );
    assert_ne!(object(&[("a", 1)]), object(&[("a", 1), ("a", 1)]));
    assert_ne!(object(&[("a", 1), ("b", 2)]), object(&[("a", 2), ("b", 1)]));
}

/// `arraysMatchInOrder` (`ResultMatchTest.kt:38-42`).
#[test]
fn arrays_match_in_order() {
    let arr = |v: &[i32]| {
        build(|b| {
            b.begin_array()?;
            for x in v {
                b.int(*x)?;
            }
            b.end()
        })
    };
    same(&arr(&[1, 2]), &arr(&[1, 2]));
    assert_ne!(arr(&[1, 2]), arr(&[2, 1]));
}

/// `timesMatchInEveryFieldIncludingTheOffset` (`ResultMatchTest.kt:53-59`).
#[test]
fn times_match_in_every_field_including_the_offset() {
    let t = |o: Option<i16>| build(|b| b.time(TIME, o));
    same(&t(Some(0)), &t(Some(0)));
    assert_ne!(t(Some(0)), t(Some(60)));
    assert_ne!(t(None), t(Some(0)));
}

/// Kinds never match each other, and SQL/JSON null matches only itself.
#[test]
fn kinds_differ() {
    let items = [
        build(|b| b.null()),
        build(|b| b.bool(false)),
        build(|b| {
            b.begin_array()?;
            b.end()
        }),
        build(|b| {
            b.begin_object()?;
            b.end()
        }),
    ];
    for (i, a) in items.iter().enumerate() {
        for (j, b) in items.iter().enumerate() {
            assert_eq!(i == j, a == b, "{a} and {b}");
        }
    }
}

/// A full binary tree of objects with a repeated key, `{"k": t, "k": t'}`, against a copy whose members are
/// swapped at every level. Equal, with equal hashes.
#[test]
fn nested_reordered_objects() {
    fn tree(b: &mut JsonBuilder, depth: u32, leaf: i32, swap: bool) -> Result<(), BuildError> {
        if depth == 0 {
            return b.int(leaf);
        }
        b.begin_object()?;
        let (x, y) = if swap { (1, 0) } else { (0, 1) };
        b.key("k")?;
        tree(b, depth - 1, 2 * leaf + x, swap)?;
        b.key("k")?;
        tree(b, depth - 1, 2 * leaf + y, swap)?;
        b.end()
    }
    let a = build(|b| tree(b, 10, 0, false));
    let b = build(|b| tree(b, 10, 0, true));
    assert_ne!(a.to_stored(), b.to_stored());
    same(&a, &b);
    let c = build(|b| tree(b, 10, 1, false));
    assert_ne!(a, c);
}

#[test]
fn sub_items_compare_by_content() {
    let item = every_tag();
    let a = item.members().nth(1).expect("bools").1;
    let b = build(|b| {
        b.begin_array()?;
        b.bool(false)?;
        b.bool(true)?;
        b.end()
    });
    same(&a, &b);
    assert!(a.view() == b.view());
}

#[test]
fn decimal_scalars_skip_the_precision_too() {
    let a = build(|b| b.decimal_i128(25, 1));
    let b = build(|b| b.decimal_i128_with_precision(25, 1, 12));
    assert_eq!(a.scalar(), b.scalar());
    assert_ne!(a.scalar(), build(|b| b.decimal_i128(250, 2)).scalar());
}
