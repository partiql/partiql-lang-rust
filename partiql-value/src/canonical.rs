//! The equality and hash of values nested in a list, bag or tuple.
//!
//! [`List`], [`Bag`] and [`Tuple`] implement `PartialEq`, `Eq` and `Hash` with [`value_cmp`] and
//! [`value_hash`], so that equal collections hash alike. Hash-based operators (`DISTINCT`,
//! `GROUP BY`, the set operators) rely on that. To them a `NULL` and a `MISSING` are one value, so
//! partiql-eval makes each `MISSING` in a value `NULL` before it compares (`duplicates.rs`). Here
//! they stay apart, so that `==` tells a result with one from a result with the other.
//!
//! [`value_cmp`] is `PartiQL`'s `eqg` (spec section 7.1.1) as a total order:
//! - `NULL` equals `NULL` and `MISSING` equals `MISSING`, but not each other;
//! - numbers are equal by value, whatever their type, so `1`, `1.0e0` and `1.00` are equal,
//!   but an integer past 2^53 is not equal to the float it rounds to. An integral float maps
//!   to its exact value. A fractional float maps to the decimal that `Decimal::from_f64`
//!   gives for it (the short form: `0.1e0` maps to `0.1`), when that decimal rounds back to
//!   the same float, so `0.1e0` equals `0.1`; else it stays a float, equal only to itself;
//! - `NaN` equals `NaN`, which `Eq` needs;
//! - a bag's elements and a tuple's attributes compare in any order;
//! - a `Variant` (such as a boxed Ion value) compares and hashes as the value it lowers to,
//!   after every other kind but JSON, so Ion `1` equals Ion `1e0`, but not the integer `1`;
//! - a value of type JSON comes last, and compares and hashes by its SQL/JSON item's canonical
//!   order (see `partiql-json-item`). That is not an SQL order: SQL refuses to compare JSON.
//!
//! A list, bag or tuple of scalars other than variants compares here directly, converting each
//! element to its canonical form once per sort; a fractional float converts through a string
//! (see [`nearest_f64`]). Anything nested, or a variant, goes through `forest.rs`, which sorts
//! each nested bag and tuple once, lowers each variant once, and walks without recursion.
//!
//! A top-level [`Value`] keeps its derived `PartialEq` and `Hash`, so `DISTINCT VALUE` and
//! `GROUP BY` over bare `1` and `1e0` still keep two values. TODO: spec section 7.1.1 applies
//! `eqg` at every depth, so a top-level number should follow this order too.
//!
//! This is not the only definition of nested `eqg` in the crate. `NullableEq` (the `=`
//! operator, in `comparison.rs`) still compares an integer with a float through
//! `coerce_int_to_real` and treats a nested `NULL` as equal to a nested `MISSING`. So
//! `[9007199254740993] = [9007199254740992e0]` is `true`, while `DISTINCT` keeps both lists.
//! TODO: make `=` use this order.
//!
//! `Ord` on these types is a different order, the one `<` uses: it puts `NULL` with `MISSING`
//! and compares an integer with a float as floats. So `cmp` can return `Equal` for two values
//! that are not `==`.

use crate::datum::DatumLower;
use crate::forest::{self, Kind};
use crate::json::JsonItem;
use crate::util::coerce_f64_to_decimal;
use crate::{Bag, DateTime, Graph, Interval, List, Tuple, Value, Variant};
use rust_decimal::Decimal;
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

/// A number in canonical form. An integer, a decimal, and a finite float whose decimal form
/// converts back to the same float are an exact, normalized decimal, so `1`, `1.0` and `1.00`
/// are equal. Other floats stay floats: NaN, the infinities, magnitudes past the decimal range,
/// and floats that have no exact decimal form here (`1e-30`, which would round to `0`, or
/// `1.0` plus one ulp, which would round to `1`).
#[derive(Clone, Copy)]
pub(crate) enum Num {
    Exact(Decimal),
    Float(f64),
}

fn exact(d: Decimal) -> Num {
    if d.is_zero() {
        Num::Exact(Decimal::ZERO)
    } else {
        Num::Exact(d.normalize())
    }
}

/// The float nearest to `d`, correctly rounded. `Decimal::to_f64` is not (it adds the
/// integral and fractional parts as floats), and the order below needs rounding that is
/// monotonic. Rust's `str::parse::<f64>` rounds correctly, and a decimal's `Display` is exact.
fn nearest_f64(d: Decimal) -> f64 {
    d.to_string()
        .parse()
        .expect("a decimal's text is a valid float")
}

/// Floats with an integral value below this convert to an `i64` exactly.
const EXACT_INT_LIMIT: f64 = 9_223_372_036_854_775_808.0; // 2^63

fn real(f: f64) -> Num {
    if f.fract() == 0.0 && f.abs() < EXACT_INT_LIMIT {
        return exact(Decimal::from(f as i64));
    }
    match coerce_f64_to_decimal(&f) {
        Some(d) if nearest_f64(d) == f => exact(d),
        _ => Num::Float(f),
    }
}

/// NaN first, as in `Value`'s ordering.
fn float_cmp(l: f64, r: f64) -> Ordering {
    match (l.is_nan(), r.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => l.partial_cmp(&r).unwrap_or(Ordering::Equal),
    }
}

/// A decimal against a float that has no exact decimal form; never `Equal`. Rounding to the
/// nearest float is monotonic, so when the decimal's nearest float differs from `f` that
/// difference is exact. When it is `f` itself, the decimal sorts first. This is the order of
/// the key `(nearest float, 0 for a decimal or 1 for a float, value)`, so it is total.
fn exact_float_cmp(d: Decimal, f: f64) -> Ordering {
    if f.is_nan() {
        return Ordering::Greater;
    }
    match float_cmp(nearest_f64(d), f) {
        Ordering::Equal => Ordering::Less,
        ord => ord,
    }
}

fn num_cmp(l: Num, r: Num) -> Ordering {
    match (l, r) {
        (Num::Exact(l), Num::Exact(r)) => l.cmp(&r),
        (Num::Float(l), Num::Float(r)) => float_cmp(l, r),
        (Num::Exact(l), Num::Float(r)) => exact_float_cmp(l, r),
        (Num::Float(l), Num::Exact(r)) => exact_float_cmp(r, l).reverse(),
    }
}

fn num_hash<H: Hasher>(n: Num, state: &mut H) {
    match n {
        Num::Exact(d) => {
            0u8.hash(state);
            d.mantissa().hash(state);
            d.scale().hash(state);
        }
        Num::Float(f) if f.is_nan() => 1u8.hash(state),
        Num::Float(f) => {
            2u8.hash(state);
            f.to_bits().hash(state);
        }
    }
}

/// A value as the canonical order sees it. Every number becomes a [`Num`].
#[derive(Clone)]
pub(crate) enum View<'a> {
    Null,
    Missing,
    Boolean(bool),
    Num(Num),
    DateTime(&'a DateTime),
    Interval(&'a Interval),
    String(&'a str),
    Blob(&'a [u8]),
    List(&'a List),
    Tuple(&'a Tuple),
    Bag(&'a Bag),
    Graph(&'a Graph),
    Variant(&'a Variant),
    Json(&'a JsonItem),
}

impl<'a> View<'a> {
    pub(crate) fn of(v: &'a Value) -> Self {
        match v {
            Value::Null => View::Null,
            Value::Missing => View::Missing,
            Value::Boolean(b) => View::Boolean(*b),
            Value::Integer(i) => View::Num(exact(Decimal::from(*i))),
            Value::Decimal(d) => View::Num(exact(**d)),
            Value::Real(f) => View::Num(real(f.0)),
            Value::DateTime(d) => View::DateTime(d),
            Value::Interval(i) => View::Interval(i),
            Value::String(s) => View::String(s),
            Value::Blob(b) => View::Blob(b),
            Value::List(l) => View::List(l),
            Value::Tuple(t) => View::Tuple(t),
            Value::Bag(b) => View::Bag(b),
            Value::Graph(g) => View::Graph(g),
            Value::Variant(x) => View::Variant(x),
            Value::Json(j) => View::Json(j),
        }
    }

    /// The order of kinds, as in `Value`'s ordering, but with `NULL` and `MISSING` apart.
    pub(crate) fn rank(&self) -> u8 {
        match self {
            View::Null => 0,
            View::Missing => 1,
            View::Boolean(_) => 2,
            View::Num(_) => 3,
            View::DateTime(_) => 4,
            // After datetimes and before strings, as in `Value`'s order.
            View::Interval(_) => 5,
            View::String(_) => 6,
            View::Blob(_) => 7,
            View::List(_) => 8,
            View::Tuple(_) => 9,
            View::Bag(_) => 10,
            View::Graph(_) => 11,
            View::Variant(_) => VARIANT_RANK,
            View::Json(_) => JSON_RANK,
        }
    }
}

fn seq_cmp<'a>(l: impl Iterator<Item = &'a Value>, r: impl Iterator<Item = &'a Value>) -> Ordering {
    let mut l = l;
    let mut r = r;
    loop {
        match (l.next(), r.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(a), Some(b)) => match value_cmp(a, b) {
                Ordering::Equal => continue,
                ord => return ord,
            },
        }
    }
}

/// A variant as the value it lowers to; one that fails to lower by its own order, after
/// those that lower.
fn variant_cmp(a: &Variant, b: &Variant) -> Ordering {
    match (a.lower(), b.lower()) {
        (Ok(a), Ok(b)) => value_cmp(&a, &b),
        (Ok(_), Err(_)) => Ordering::Less,
        (Err(_), Ok(_)) => Ordering::Greater,
        (Err(_), Err(_)) => a.cmp(b),
    }
}

/// The rank of a variant, after every other kind but JSON.
pub(crate) const VARIANT_RANK: u8 = 12;

/// The rank of a value of type JSON, last in the order of kinds.
pub(crate) const JSON_RANK: u8 = 13;

/// The tag a variant's hash writes after its rank when it lowers, before the lowered value.
/// `forest.rs` writes it too, so that both paths hash a variant alike.
pub(crate) const VARIANT_LOWERED: u8 = 0;

/// The tag a variant's hash writes after its rank when it fails to lower, before the variant.
const VARIANT_UNLOWERED: u8 = 1;

fn variant_hash<H: Hasher>(x: &Variant, state: &mut H) {
    match x.lower() {
        Ok(v) => {
            VARIANT_LOWERED.hash(state);
            value_hash(&v, state);
        }
        Err(_) => {
            VARIANT_UNLOWERED.hash(state);
            x.hash(state);
        }
    }
}

/// The values sorted, each converted to a [`View`] once.
fn sorted<'a>(vs: impl Iterator<Item = &'a Value>) -> Vec<&'a Value> {
    let mut vs: Vec<_> = vs.map(|v| (View::of(v), v)).collect();
    vs.sort_by(|(a, _), (b, _)| view_cmp(a, b));
    vs.into_iter().map(|(_, v)| v).collect()
}

fn sorted_pairs(t: &Tuple) -> Vec<(&String, &Value)> {
    let mut ps: Vec<_> = t.pairs().map(|(k, v)| (k, View::of(v), v)).collect();
    ps.sort_by(|(lk, lv, _), (rk, rv, _)| lk.cmp(rk).then_with(|| view_cmp(lv, rv)));
    ps.into_iter().map(|(k, _, v)| (k, v)).collect()
}

fn is_flat_scalar(v: &Value) -> bool {
    !matches!(
        v,
        Value::List(_) | Value::Bag(_) | Value::Tuple(_) | Value::Variant(_)
    )
}

/// Whether each item is a scalar that is not a variant, or a list, bag or tuple of such
/// scalars. Then a list, bag or tuple compares and hashes here directly, each element
/// converted to a [`View`] once per sort, and a nested collection sorts its scalars only.
/// Otherwise a `Forest` sorts each nested bag and tuple once and lowers each variant once.
fn shallow<'v>(mut items: impl Iterator<Item = (&'v str, &'v Value)>) -> bool {
    items.all(|(_, v)| match v {
        Value::List(l) => l.iter().all(is_flat_scalar),
        Value::Bag(b) => b.iter().all(is_flat_scalar),
        Value::Tuple(t) => t.values().all(is_flat_scalar),
        v => is_flat_scalar(v),
    })
}

pub(crate) fn list_cmp(a: &List, b: &List) -> Ordering {
    let (ai, bi) = (forest::list_items(a), forest::list_items(b));
    if shallow(ai.clone()) && shallow(bi.clone()) {
        seq_cmp(a.iter(), b.iter())
    } else {
        forest::canonical_cmp(Kind::List, ai, bi)
    }
}

pub(crate) fn bag_cmp(a: &Bag, b: &Bag) -> Ordering {
    let (ai, bi) = (forest::bag_items(a), forest::bag_items(b));
    if shallow(ai.clone()) && shallow(bi.clone()) {
        seq_cmp(sorted(a.iter()).into_iter(), sorted(b.iter()).into_iter())
    } else {
        forest::canonical_cmp(Kind::Bag, ai, bi)
    }
}

pub(crate) fn tuple_cmp(a: &Tuple, b: &Tuple) -> Ordering {
    let (ai, bi) = (forest::tuple_items(a), forest::tuple_items(b));
    if !(shallow(ai.clone()) && shallow(bi.clone())) {
        return forest::canonical_cmp(Kind::Tuple, ai, bi);
    }
    let (a, b) = (sorted_pairs(a), sorted_pairs(b));
    for ((ak, av), (bk, bv)) in a.iter().zip(&b) {
        let ord = ak.cmp(bk).then_with(|| value_cmp(av, bv));
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

/// The canonical order of two nested values: `eqg` as a total order (see the module docs).
pub(crate) fn value_cmp(l: &Value, r: &Value) -> Ordering {
    view_cmp(&View::of(l), &View::of(r))
}

pub(crate) fn view_cmp(lv: &View<'_>, rv: &View<'_>) -> Ordering {
    match (lv, rv) {
        (View::Boolean(a), View::Boolean(b)) => a.cmp(b),
        (View::Num(a), View::Num(b)) => num_cmp(*a, *b),
        // `DateTime`'s order is `Equal` exactly when `==`, which its `Hash` follows: a time or
        // timestamp with a time zone by its time in UTC, whatever its offset.
        (View::DateTime(a), View::DateTime(b)) => a.cmp(b),
        // Equal exactly when `==` (same kind and amount), as `Interval`'s `Ord` and `Hash` are.
        (View::Interval(a), View::Interval(b)) => a.cmp(b),
        (View::String(a), View::String(b)) => a.cmp(b),
        (View::Blob(a), View::Blob(b)) => a.cmp(b),
        (View::List(a), View::List(b)) => list_cmp(a, b),
        (View::Bag(a), View::Bag(b)) => bag_cmp(a, b),
        (View::Tuple(a), View::Tuple(b)) => tuple_cmp(a, b),
        (View::Graph(a), View::Graph(b)) => a.cmp(b),
        (View::Variant(a), View::Variant(b)) => variant_cmp(a, b),
        (View::Json(a), View::Json(b)) => a.cmp(b),
        _ => lv.rank().cmp(&rv.rank()),
    }
}

pub(crate) fn list_hash<H: Hasher>(l: &List, state: &mut H) {
    let items = forest::list_items(l);
    if !shallow(items.clone()) {
        return forest::canonical_hash(Kind::List, items, state);
    }
    l.len().hash(state);
    for x in l.iter() {
        value_hash(x, state);
    }
}

pub(crate) fn bag_hash<H: Hasher>(b: &Bag, state: &mut H) {
    let items = forest::bag_items(b);
    if !shallow(items.clone()) {
        return forest::canonical_hash(Kind::Bag, items, state);
    }
    b.len().hash(state);
    for x in sorted(b.iter()) {
        value_hash(x, state);
    }
}

pub(crate) fn tuple_hash<H: Hasher>(t: &Tuple, state: &mut H) {
    let items = forest::tuple_items(t);
    if !shallow(items.clone()) {
        return forest::canonical_hash(Kind::Tuple, items, state);
    }
    let ps = sorted_pairs(t);
    ps.len().hash(state);
    for (k, x) in ps {
        k.hash(state);
        value_hash(x, state);
    }
}

/// The rank of a value's kind in the canonical order.
pub(crate) fn rank_of(v: &Value) -> u8 {
    View::of(v).rank()
}

/// A hash of a nested value that agrees with [`value_cmp`].
pub(crate) fn value_hash<H: Hasher>(v: &Value, state: &mut H) {
    let view = View::of(v);
    view.rank().hash(state);
    match view {
        View::Null | View::Missing => {}
        View::Boolean(b) => b.hash(state),
        View::Num(n) => num_hash(n, state),
        View::DateTime(d) => d.hash(state),
        View::Interval(i) => i.hash(state),
        View::String(s) => s.hash(state),
        View::Blob(b) => b.hash(state),
        View::List(l) => list_hash(l, state),
        View::Bag(b) => bag_hash(b, state),
        View::Tuple(t) => tuple_hash(t, state),
        View::Graph(g) => g.hash(state),
        View::Variant(x) => variant_hash(x, state),
        View::Json(j) => j.hash(state),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bag, list, tuple};
    use rust_decimal_macros::dec;
    use std::collections::hash_map::DefaultHasher;

    fn hash_of<T: Hash>(t: &T) -> u64 {
        let mut h = DefaultHasher::new();
        t.hash(&mut h);
        h.finish()
    }

    fn assert_same<T: Hash + Eq + std::fmt::Debug>(a: &T, b: &T) {
        assert_eq!(a, b);
        assert_eq!(hash_of(a), hash_of(b), "{a:?} and {b:?} hash differently");
    }

    fn nums() -> Vec<Value> {
        vec![
            Value::Integer(1),
            Value::from(1.0),
            Value::from(dec!(1.0)),
            Value::from(dec!(1.00)),
        ]
    }

    #[test]
    fn equal_numbers_hash_alike_in_collections() {
        for a in nums() {
            for b in nums() {
                assert_same(&tuple![("a", a.clone())], &tuple![("a", b.clone())]);
                assert_same(&bag![a.clone(), 2], &bag![2, b.clone()]);
                assert_same(&list![a.clone()], &list![b.clone()]);
                assert_same(
                    &bag![tuple![("x", list![a.clone()])]],
                    &bag![tuple![("x", list![b.clone()])]],
                );
            }
        }
        assert_same(&bag![0.0], &bag![-0.0]);
        assert_same(&bag![0], &bag![dec!(0.000)]);
    }

    #[test]
    fn nan_equals_nan_in_collections() {
        assert_same(&bag![f64::NAN], &bag![f64::NAN]);
        assert_same(&tuple![("a", f64::NAN)], &tuple![("a", -f64::NAN)]);
        assert_ne!(bag![f64::NAN], bag![f64::INFINITY]);
        assert_ne!(bag![f64::NAN], bag![0]);
    }

    #[test]
    fn null_and_missing_stay_apart_in_collections() {
        assert_same(&bag![Value::Null], &bag![Value::Null]);
        assert_same(&list![Value::Missing], &list![Value::Missing]);
        assert_ne!(list![Value::Null], list![Value::Missing]);
        assert_ne!(bag![Value::Null], bag![Value::Missing]);
        assert_ne!(tuple![("a", Value::Null)], tuple![("a", Value::Missing)]);
    }

    #[test]
    fn numbers_compare_exactly() {
        let big = 1i64 << 53;
        // 2^53 + 1 rounds to the float 2^53, but is not equal to it.
        assert_same(&bag![big], &bag![big as f64]);
        assert_ne!(bag![big + 1], bag![big as f64]);
        assert_ne!(bag![big + 1], bag![big]);
        assert_ne!(list![1e-30], list![0]);
        assert_ne!(list![1.0 + f64::EPSILON], list![1]);
        assert_ne!(list![1], list![2]);
    }

    #[test]
    fn order_is_independent_of_element_order() {
        assert_same(&bag![1, 2.0, dec!(3.0)], &bag![dec!(3), 1.0, 2]);
        assert_same(
            &tuple![("a", 1), ("b", bag![1, 2])],
            &tuple![("b", bag![2.0, 1]), ("a", 1.0)],
        );
        assert_ne!(bag![1, 1, 2], bag![1, 2, 2]);
        assert_ne!(tuple![("a", 1), ("a", 1)], tuple![("a", 1)]);
    }

    #[test]
    fn value_cmp_is_a_total_order() {
        let vals = vec![
            Value::Null,
            Value::Missing,
            Value::from(true),
            Value::Integer(1 << 53),
            Value::Integer((1 << 53) + 1),
            Value::from((1i64 << 53) as f64),
            Value::from(1),
            Value::from(1.0),
            Value::from(dec!(1.00)),
            Value::from(1.0 + f64::EPSILON),
            Value::from(1e-30),
            Value::from(0),
            Value::from(f64::NAN),
            Value::from(f64::INFINITY),
            Value::from(f64::NEG_INFINITY),
            Value::from(1e300),
            Value::from(Interval::from_months(12)),
            Value::from(Interval::from_months(-1)),
            Value::from(Interval::from_nanos(0).expect("in range")),
            Value::from(Interval::from_nanos(-1).expect("in range")),
            Value::from("a"),
            Value::from(list![1]),
            Value::from(bag![1]),
            Value::from(tuple![("a", 1)]),
        ];
        for a in &vals {
            for b in &vals {
                let ab = value_cmp(a, b);
                assert_eq!(ab.reverse(), value_cmp(b, a), "{a:?} {b:?}");
                if ab == Ordering::Equal {
                    let (mut ha, mut hb) = (DefaultHasher::new(), DefaultHasher::new());
                    value_hash(a, &mut ha);
                    value_hash(b, &mut hb);
                    assert_eq!(ha.finish(), hb.finish(), "{a:?} {b:?}");
                }
                for c in &vals {
                    if ab != Ordering::Greater && value_cmp(b, c) != Ordering::Greater {
                        assert_ne!(value_cmp(a, c), Ordering::Greater, "{a:?} {b:?} {c:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn ord_is_not_eq() {
        // `Ord` is the order of `<`, which puts NULL with MISSING and compares an integer
        // with a float as floats. `Eq` tells both pairs apart.
        let big = (1i64 << 53) + 1;
        for (a, b) in [
            (list![Value::Null], list![Value::Missing]),
            (list![big], list![big as f64]),
        ] {
            assert_eq!(a.cmp(&b), Ordering::Equal);
            assert_ne!(a, b);
        }
        assert_eq!(
            bag![Value::Null].cmp(&bag![Value::Missing]),
            Ordering::Equal
        );
        assert_ne!(bag![Value::Null], bag![Value::Missing]);
    }

    #[test]
    fn value_cmp_is_transitive_across_decimal_scales() {
        // Decimals at many scales next to floats with and without an exact decimal form.
        let mut vals = vec![];
        for scale in 0..=28u32 {
            for m in [1i64, 3, 7, 10, 99_999, 123_456_789, 4_503_599_627_370_497] {
                vals.push(Value::from(Decimal::new(m, scale)));
                vals.push(Value::from(Decimal::new(-m, scale)));
            }
        }
        for f in [
            0.1,
            0.3,
            1.0 / 3.0,
            1.0 + f64::EPSILON,
            1.0 - f64::EPSILON / 2.0,
            1e-30,
            1e-20,
            4_503_599_627_370_497.5,
            1e300,
            -0.1,
            f64::MIN_POSITIVE,
        ] {
            vals.push(Value::from(f));
            vals.push(Value::from(f.next_up()));
            vals.push(Value::from(f.next_down()));
        }
        let mut sorted = vals.clone();
        sorted.sort_by(value_cmp);
        for (i, a) in sorted.iter().enumerate() {
            for b in &sorted[i..] {
                assert_ne!(value_cmp(a, b), Ordering::Greater, "{a:?} {b:?}");
                assert_eq!(value_cmp(b, a), value_cmp(a, b).reverse(), "{a:?} {b:?}");
            }
        }
    }

    #[test]
    fn fractional_floats_map_to_short_decimals() {
        assert_same(&list![0.1], &list![dec!(0.1)]);
        assert_same(&bag![0.5, 0.25], &bag![dec!(0.25), dec!(0.50)]);
        // The 28-digit decimal nearest 0.1's binary value is a different number.
        assert_ne!(list![0.1], list![dec!(0.1000000000000000055511151231)]);
    }

    #[test]
    fn hashing_a_huge_float_next_to_a_decimal_does_not_panic() {
        // `Value::cmp` reaches `todo!()` for these, which `Hash` used to sort with.
        assert_same(&bag![1e300, dec!(1.0)], &bag![dec!(1), 1e300]);
        assert_same(
            &tuple![("a", 1e300), ("a", dec!(1.0))],
            &tuple![("a", dec!(1)), ("a", 1e300)],
        );
    }
}
