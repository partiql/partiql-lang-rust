//! Tests for values of type JSON, and a pin of the order of every other kind.

use crate::canonical::value_cmp;
use crate::datum::{Datum, DatumCategory, DatumCategoryOwned, DatumCategoryRef};
use crate::json::{BuildError, JsonBuilder, JsonItem};
use crate::{bag, list, tuple, DateTime, Graph, GraphBuilder, Interval, Value};
use rust_decimal_macros::dec;
use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::mem::{forget, size_of};

/// One value of each kind but JSON, with two of some kinds.
fn old_kinds() -> Vec<Value> {
    vec![
        Value::Null,
        Value::Missing,
        Value::from(false),
        Value::from(true),
        Value::from(1),
        Value::from(1.5),
        Value::from(f64::NAN),
        Value::from(dec!(2.5)),
        Value::from(DateTime::from_hms(1, 2, 3)),
        Value::from(Interval::from_months(1)),
        Value::from("s"),
        Value::Blob(Box::new(vec![1, 2])),
        Value::from(list![1]),
        Value::from(list![Value::Null]),
        Value::from(tuple![("a", 1)]),
        Value::from(bag![1, 2]),
        Value::from(Graph::from(
            GraphBuilder::new().build().expect("an empty graph"),
        )),
    ]
}

fn table(vals: &[Value], f: impl Fn(&Value, &Value) -> Ordering) -> String {
    let mut out = String::new();
    for a in vals {
        for b in vals {
            out.push(match f(a, b) {
                Ordering::Less => '<',
                Ordering::Equal => '=',
                Ordering::Greater => '>',
            });
        }
        out.push('\n');
    }
    out
}

/// `Value`'s `Ord` and the canonical order of every pair of kinds other than JSON, as they were before
/// `Value::Json`. One row per value of [`old_kinds`].
const OLD_ORD: &str = concat!(
    "==<<<<<<<<<<<<<<<\n",
    "==<<<<<<<<<<<<<<<\n",
    ">>=<<<<<<<<<<<<<<\n",
    ">>>=<<<<<<<<<<<<<\n",
    ">>>>=<><<<<<<<<<<\n",
    ">>>>>=><<<<<<<<<<\n",
    ">>>><<=<<<<<<<<<<\n",
    ">>>>>>>=<<<<<<<<<\n",
    ">>>>>>>>=<<<<<<<<\n",
    ">>>>>>>>>=<<<<<<<\n",
    ">>>>>>>>>>=<<<<<<\n",
    ">>>>>>>>>>>=<<<<<\n",
    ">>>>>>>>>>>>=><<<\n",
    ">>>>>>>>>>>><=<<<\n",
    ">>>>>>>>>>>>>>=<<\n",
    ">>>>>>>>>>>>>>>=<\n",
    ">>>>>>>>>>>>>>>>=\n",
);
const OLD_CANONICAL: &str = concat!(
    "=<<<<<<<<<<<<<<<<\n",
    ">=<<<<<<<<<<<<<<<\n",
    ">>=<<<<<<<<<<<<<<\n",
    ">>>=<<<<<<<<<<<<<\n",
    ">>>>=<><<<<<<<<<<\n",
    ">>>>>=><<<<<<<<<<\n",
    ">>>><<=<<<<<<<<<<\n",
    ">>>>>>>=<<<<<<<<<\n",
    ">>>>>>>>=<<<<<<<<\n",
    ">>>>>>>>>=<<<<<<<\n",
    ">>>>>>>>>>=<<<<<<\n",
    ">>>>>>>>>>>=<<<<<\n",
    ">>>>>>>>>>>>=><<<\n",
    ">>>>>>>>>>>><=<<<\n",
    ">>>>>>>>>>>>>>=<<\n",
    ">>>>>>>>>>>>>>>=<\n",
    ">>>>>>>>>>>>>>>>=\n",
);

#[test]
fn no_existing_order_changes() {
    let vals = old_kinds();
    let ord = table(&vals, Value::cmp);
    let canonical = table(&vals, value_cmp);
    assert_eq!(ord, OLD_ORD);
    assert_eq!(canonical, OLD_CANONICAL);
}

fn json(f: impl FnOnce(&mut JsonBuilder) -> Result<(), BuildError>) -> JsonItem {
    let mut b = JsonBuilder::new();
    f(&mut b).expect("build");
    b.finish().expect("finish")
}

/// `{'a': [1, null]}`, with its members in the given order after `a`.
fn object(first_b: bool) -> Value {
    Value::from(json(|b| {
        b.begin_object()?;
        if first_b {
            b.key("b")?;
            b.bool(true)?;
        }
        b.key("a")?;
        b.begin_array()?;
        b.int(1)?;
        b.null()?;
        b.end()?;
        if !first_b {
            b.key("b")?;
            b.bool(true)?;
        }
        b.end()
    }))
}

fn hash_of<T: Hash>(t: &T) -> u64 {
    let mut h = DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

/// `sqlJsonNullIsAValueNotSqlNull` (`DatumJsonTest`): SQL/JSON null is neither NULL nor MISSING. An array is
/// not a sequence.
#[test]
fn sql_json_null_is_a_value_not_sql_null() {
    let null = Value::from(json(|b| b.null()));
    assert!(!null.is_null());
    assert!(!null.is_missing());
    assert!(null.is_present());
    let array = Value::from(json(|b| {
        b.begin_array()?;
        b.int(1)?;
        b.end()
    }));
    assert!(!array.is_sequence());
    assert!(!array.is_ordered());
    assert!(matches!(array.category(), DatumCategoryRef::Json(_)));
    assert!(matches!(
        array.clone().into_category(),
        DatumCategoryOwned::Json(_)
    ));
}

#[test]
fn value_stays_16_bytes() {
    assert_eq!(size_of::<Value>(), 16);
}

/// JSON sorts after every other kind, in `Value`'s `Ord` and in the canonical order, and two values of type
/// JSON compare by their items.
#[test]
fn json_sorts_last() {
    let j = object(false);
    for v in old_kinds() {
        assert_eq!(v.cmp(&j), Ordering::Less, "{v:?}");
        assert_eq!(j.cmp(&v), Ordering::Greater, "{v:?}");
        assert_eq!(value_cmp(&v, &j), Ordering::Less, "{v:?}");
        assert_eq!(value_cmp(&j, &v), Ordering::Greater, "{v:?}");
        assert_ne!(j, v);
    }
    assert_eq!(object(false).cmp(&object(true)), Ordering::Equal);
    assert_eq!(object(false), object(true));
    let one = Value::from(json(|b| b.int(1)));
    assert_eq!(one.cmp(&j), Ordering::Less);
    assert_eq!(value_cmp(&one, &j), Ordering::Less);
}

/// Inside a list, bag or tuple, values of type JSON compare and hash by their items, on the short path and on
/// the forest path.
#[test]
fn nested_json_compares_and_hashes_by_item() {
    let one = || Value::from(json(|b| b.int(1)));
    let pairs = [
        (list![one()], list![one()]),
        (list![object(false)], list![object(true)]),
        (list![list![object(false)]], list![list![object(true)]]),
    ];
    for (a, b) in &pairs {
        assert_eq!(a, b);
        assert_eq!(hash_of(a), hash_of(b));
    }
    let bags = [
        (
            bag![bag![bag![object(false)]]],
            bag![bag![bag![object(true)]]],
        ),
        (bag![object(false), 1], bag![1, object(true)]),
        (
            bag![bag![object(false), one()]],
            bag![bag![one(), object(true)]],
        ),
    ];
    for (a, b) in &bags {
        assert_eq!(a, b);
        assert_eq!(hash_of(a), hash_of(b));
    }
    let (a, b) = (
        tuple![("x", object(false)), ("y", list![one()])],
        tuple![("y", list![one()]), ("x", object(true))],
    );
    assert_eq!(a, b);
    assert_eq!(hash_of(&a), hash_of(&b));
    // SQL/JSON null is not NULL, and the integer 1 is not the item 1.
    assert_ne!(list![Value::from(json(|b| b.null()))], list![Value::Null]);
    assert_ne!(list![one()], list![1]);
    assert_ne!(bag![one()], bag![1]);
}

/// `Debug` and `Display` print the `$json` Ion form.
#[test]
fn json_prints_as_ion() {
    let v = object(false);
    assert_eq!(format!("{v:?}"), "$json::{'a': [1, null], 'b': true}");
    assert_eq!(format!("{v}"), "$json::{'a': [1, null], 'b': true}");
    assert_eq!(
        format!("{:?}", list![v.clone()]),
        "[$json::{'a': [1, null], 'b': true}]"
    );
}

#[cfg(feature = "serde")]
#[test]
fn json_serde_round_trip() {
    let v = Value::from(list![object(true), Value::from(json(|b| b.null()))]);
    let text = serde_json::to_string(&v).expect("serialize");
    let back: Value = serde_json::from_str(&text).expect("deserialize");
    assert_eq!(v, back);
}

/// `contains_json` finds a value of type JSON at any depth, and keeps its own stack, so a value nested 100,000 levels
/// deep doesn't overflow it.
#[test]
fn contains_json_at_any_depth() {
    let item = || Value::from(json(|b| b.null()));
    assert!(item().contains_json());
    assert!(!Value::from(1).contains_json());
    assert!(Value::from(list![1, tuple![("a", bag![item()])]]).contains_json());
    assert!(!Value::from(list![1, tuple![("a", bag![2])]]).contains_json());
    let mut deep = item();
    for _ in 0..100_000 {
        deep = Value::from(list![deep]);
    }
    assert!(deep.contains_json());
    // Dropping the value recurses once per level, which this test doesn't measure
    forget(deep);
}
