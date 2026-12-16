//! Comparison and hashing of lists, bags and tuples through a sorted view, built once.
//!
//! Comparing two bags, or two tuples, compares their elements in sorted order. Sorting each
//! nested bag again at every level, as each comparison of its parent needs, costs time
//! exponential in the depth. Instead, [`Forest`] holds a value's lists, bags and tuples as
//! nodes, and sorts each node's children once, from the leaves up, so that every child is
//! already in canonical order when its parent is sorted. Comparisons and hashes then walk the
//! sorted nodes.
//!
//! The walks over lists, bags and tuples are iterative, with their own stacks on the heap, so
//! no nesting of lists, bags and tuples overflows the thread's stack in `cmp`, `==` or `hash`.
//! This covers only those three: a `Variant` is a scalar here, and its own comparison may
//! recurse through its boxed type, and `Value`'s `Drop`, `Clone` and `Debug` still recurse.
//!
//! Each caller passes two orders of scalars, that is, of pairs of values that are not both
//! lists, both bags or both tuples. `canon` is the order a bag's elements and a tuple's
//! attributes (after their names) are sorted in, and `leaf` is the order the sorted values are
//! then compared with. That keeps the semantics of `Ord`, `NullSortedValue` and
//! `EqualityValue`, which each used their own.
//!
//! A list, or a bag or tuple that holds only scalars, takes a shorter path that builds no
//! `Forest`: a list compares element by element and stops at the first difference.

use crate::{Bag, EqualityValue, List, NullSortedValue, NullableEq, Tuple, Value};
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Scalar,
    List,
    Bag,
    Tuple,
}

fn kind(v: &Value) -> Kind {
    match v {
        Value::List(_) => Kind::List,
        Value::Bag(_) => Kind::Bag,
        Value::Tuple(_) => Kind::Tuple,
        _ => Kind::Scalar,
    }
}

fn is_scalar(v: &Value) -> bool {
    kind(v) == Kind::Scalar
}

/// The order a bag's elements, or a tuple's attributes after their names, are sorted in.
pub(crate) trait Canon {
    fn order(&self, kind: Kind, l: &Value, r: &Value) -> Ordering;
}

/// One order for bags and tuples.
impl<F: Fn(&Value, &Value) -> Ordering> Canon for F {
    fn order(&self, _: Kind, l: &Value, r: &Value) -> Ordering {
        self(l, r)
    }
}

/// One order for bags and another for tuples.
pub(crate) struct ByKind<B, T> {
    bag: B,
    tuple: T,
}

impl<B, T> Canon for ByKind<B, T>
where
    B: Fn(&Value, &Value) -> Ordering,
    T: Fn(&Value, &Value) -> Ordering,
{
    fn order(&self, kind: Kind, l: &Value, r: &Value) -> Ordering {
        match kind {
            Kind::Tuple => (self.tuple)(l, r),
            _ => (self.bag)(l, r),
        }
    }
}

type Order = fn(&Value, &Value) -> Ordering;

/// The orders `eqg` sorted in before: a bag with `NullSortedValue<false>`, and a tuple's
/// attributes with `Value`'s `Ord`.
pub(crate) fn eqg_canon() -> ByKind<Order, Order> {
    ByKind {
        bag: null_sorted_leaf::<false>,
        tuple: Value::cmp,
    }
}

/// A child of a node: the attribute name (empty for a list or bag element) and the node.
type Child<'a> = (&'a str, usize);

struct Node<'a> {
    /// The value, or `None` for a root that is a bare `List`, `Bag` or `Tuple`.
    value: Option<&'a Value>,
    kind: Kind,
    children: Vec<Child<'a>>,
}

/// A value's lists, bags and tuples, each bag's elements and each tuple's attributes sorted.
/// Node 0 is the root. A parent's index is below its children's.
struct Forest<'a> {
    nodes: Vec<Node<'a>>,
}

impl<'a> Forest<'a> {
    fn of_value<C: Canon>(v: &'a Value, canon: &C) -> Self {
        let mut forest = Forest {
            nodes: vec![Node {
                value: Some(v),
                kind: kind(v),
                children: vec![],
            }],
        };
        let mut pending = vec![];
        push_children(&mut pending, 0, v);
        forest.build(pending, canon);
        forest
    }

    fn of_root<C: Canon>(
        root: Kind,
        children: impl Iterator<Item = (&'a str, &'a Value)>,
        canon: &C,
    ) -> Self {
        let mut forest = Forest {
            nodes: vec![Node {
                value: None,
                kind: root,
                children: vec![],
            }],
        };
        let mut pending: Vec<_> = children.map(|(name, v)| (0, name, v)).collect();
        pending.reverse();
        forest.build(pending, canon);
        forest
    }

    /// Adds the values in `pending` (a stack: the last is next) and everything nested in
    /// them, then sorts every bag and tuple.
    fn build<C: Canon>(&mut self, mut pending: Vec<(usize, &'a str, &'a Value)>, canon: &C) {
        // Lay out the nodes top-down, parents before their children.
        while let Some((parent, name, v)) = pending.pop() {
            let idx = self.nodes.len();
            self.nodes.push(Node {
                value: Some(v),
                kind: kind(v),
                children: vec![],
            });
            self.nodes[parent].children.push((name, idx));
            push_children(&mut pending, idx, v);
        }
        // Sort bottom-up: a node's children have higher indexes, so they are sorted first.
        for idx in (0..self.nodes.len()).rev() {
            let kind = self.nodes[idx].kind;
            if kind != Kind::Bag && kind != Kind::Tuple {
                continue;
            }
            let mut children = std::mem::take(&mut self.nodes[idx].children);
            let order = |a: &Value, b: &Value| canon.order(kind, a, b);
            children.sort_by(|(ln, l), (rn, r)| {
                ln.cmp(rn)
                    .then_with(|| node_cmp(self, *l, self, *r, &order))
            });
            self.nodes[idx].children = children;
        }
    }

    /// Compares the roots of two forests, scalars with `leaf`.
    fn cmp<F: Fn(&Value, &Value) -> Ordering>(&self, other: &Forest<'_>, leaf: &F) -> Ordering {
        node_cmp(self, 0, other, 0, leaf)
    }

    /// Hashes the root's children as the derived hashes of `Value` would hash the sorted
    /// value: each list, bag or tuple nested in it as its `Value` discriminant, then its
    /// children in order, each attribute's name before its value.
    fn hash<H: Hasher>(&self, state: &mut H) {
        enum Item<'a> {
            Name(&'a str),
            Node(usize),
        }
        let mut stack = vec![];
        let push = |stack: &mut Vec<Item<'a>>, node: &Node<'a>| {
            for &(name, child) in node.children.iter().rev() {
                stack.push(Item::Node(child));
                if node.kind == Kind::Tuple {
                    stack.push(Item::Name(name));
                }
            }
        };
        push(&mut stack, &self.nodes[0]);
        while let Some(item) = stack.pop() {
            match item {
                Item::Name(name) => name.hash(state),
                Item::Node(idx) => {
                    let node = &self.nodes[idx];
                    let value = node.value.expect("only the root has no value");
                    match node.kind {
                        Kind::Scalar => value.hash(state),
                        _ => {
                            std::mem::discriminant(value).hash(state);
                            push(&mut stack, node);
                        }
                    }
                }
            }
        }
    }
}

/// Pushes the children of `v`, if it is a list, bag or tuple, onto `pending`, the first on top.
fn push_children<'a>(pending: &mut Vec<(usize, &'a str, &'a Value)>, idx: usize, v: &'a Value) {
    let start = pending.len();
    match v {
        Value::List(l) => pending.extend(l.iter().map(|c| (idx, "", c))),
        Value::Bag(b) => pending.extend(b.iter().map(|c| (idx, "", c))),
        Value::Tuple(t) => pending.extend(t.pairs().map(|(n, c)| (idx, n.as_str(), c))),
        _ => return,
    }
    pending[start..].reverse();
}

/// Compares node `l` of `lf` with node `r` of `rf`. Two lists, bags or tuples compare their
/// sorted children in order, a tuple's names before each value, and a prefix first; any other
/// pair compares with `leaf`.
fn node_cmp<F: Fn(&Value, &Value) -> Ordering>(
    lf: &Forest<'_>,
    l: usize,
    rf: &Forest<'_>,
    r: usize,
    leaf: &F,
) -> Ordering {
    let start = |l: usize, r: usize| -> Option<Ordering> {
        let (ln, rn) = (&lf.nodes[l], &rf.nodes[r]);
        if ln.kind != Kind::Scalar && ln.kind == rn.kind {
            None
        } else {
            let (lv, rv) = (ln.value, rn.value);
            Some(leaf(
                lv.expect("a root is a collection"),
                rv.expect("a root is a collection"),
            ))
        }
    };
    if let Some(ord) = start(l, r) {
        return ord;
    }
    // Each frame is a pair of nodes being compared and the position reached in their children.
    let mut stack: Vec<(usize, usize, usize)> = vec![(l, r, 0)];
    while let Some(top) = stack.last_mut() {
        let (l, r, pos) = *top;
        let (ln, rn) = (&lf.nodes[l], &rf.nodes[r]);
        match (ln.children.get(pos), rn.children.get(pos)) {
            (Some(&(lname, lc)), Some(&(rname, rc))) => {
                top.2 += 1;
                let ord = lname.cmp(rname);
                if ord != Ordering::Equal {
                    return ord;
                }
                match start(lc, rc) {
                    Some(Ordering::Equal) => {}
                    Some(ord) => return ord,
                    None => stack.push((lc, rc, 0)),
                }
            }
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => {
                stack.pop();
            }
        }
    }
    Ordering::Equal
}

/// Compares two values: through a `Forest` each when both are lists, bags or tuples of the
/// same kind, else with `leaf`.
fn elem_cmp<F, C>(a: &Value, b: &Value, leaf: &F, canon: &C) -> Ordering
where
    F: Fn(&Value, &Value) -> Ordering,
    C: Canon,
{
    if !is_scalar(a) && kind(a) == kind(b) {
        Forest::of_value(a, canon).cmp(&Forest::of_value(b, canon), leaf)
    } else {
        leaf(a, b)
    }
}

/// Compares two sequences of scalars in order with `leaf`, a prefix first.
fn seq_cmp<'v, F: Fn(&Value, &Value) -> Ordering>(
    l: impl IntoIterator<Item = (&'v str, &'v Value)>,
    r: impl IntoIterator<Item = (&'v str, &'v Value)>,
    leaf: &F,
) -> Ordering {
    let (mut l, mut r) = (l.into_iter(), r.into_iter());
    loop {
        match (l.next(), r.next()) {
            (None, None) => return Ordering::Equal,
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (Some((ln, lv)), Some((rn, rv))) => match ln.cmp(rn).then_with(|| leaf(lv, rv)) {
                Ordering::Equal => continue,
                ord => return ord,
            },
        }
    }
}

/// Sorted (name, value) pairs of scalars.
fn sorted_scalars<'v, C: Canon>(
    kind: Kind,
    items: impl Iterator<Item = (&'v str, &'v Value)>,
    canon: &C,
) -> Vec<(&'v str, &'v Value)> {
    let mut items: Vec<_> = items.collect();
    items.sort_by(|(ln, lv), (rn, rv)| ln.cmp(rn).then_with(|| canon.order(kind, lv, rv)));
    items
}

fn bag_items(b: &Bag) -> impl Iterator<Item = (&str, &Value)> + Clone {
    b.iter().map(|v| ("", v))
}

fn tuple_items(t: &Tuple) -> impl Iterator<Item = (&str, &Value)> + Clone {
    t.pairs().map(|(k, v)| (k.as_str(), v))
}

pub(crate) fn list_cmp<F, C>(l: &List, r: &List, leaf: &F, canon: &C) -> Ordering
where
    F: Fn(&Value, &Value) -> Ordering,
    C: Canon,
{
    let mut li = l.iter();
    let mut ri = r.iter();
    loop {
        match (li.next(), ri.next()) {
            (None, None) => return Ordering::Equal,
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (Some(a), Some(b)) => match elem_cmp(a, b, leaf, canon) {
                Ordering::Equal => continue,
                ord => return ord,
            },
        }
    }
}

/// Bags or tuples: sorted scalars when both hold only scalars, else a `Forest` each.
fn unordered_cmp<'v, F, C, I>(root: Kind, l: I, r: I, leaf: &F, canon: &C) -> Ordering
where
    F: Fn(&Value, &Value) -> Ordering,
    C: Canon,
    I: Iterator<Item = (&'v str, &'v Value)> + Clone,
{
    if l.clone().all(|(_, v)| is_scalar(v)) && r.clone().all(|(_, v)| is_scalar(v)) {
        seq_cmp(
            sorted_scalars(root, l, canon),
            sorted_scalars(root, r, canon),
            leaf,
        )
    } else {
        Forest::of_root(root, l, canon).cmp(&Forest::of_root(root, r, canon), leaf)
    }
}

pub(crate) fn bag_cmp<F, C>(l: &Bag, r: &Bag, leaf: &F, canon: &C) -> Ordering
where
    F: Fn(&Value, &Value) -> Ordering,
    C: Canon,
{
    unordered_cmp(Kind::Bag, bag_items(l), bag_items(r), leaf, canon)
}

pub(crate) fn tuple_cmp<F, C>(l: &Tuple, r: &Tuple, leaf: &F, canon: &C) -> Ordering
where
    F: Fn(&Value, &Value) -> Ordering,
    C: Canon,
{
    unordered_cmp(Kind::Tuple, tuple_items(l), tuple_items(r), leaf, canon)
}

/// Hashes `v` as its derived hash did; a nested list, bag or tuple through a `Forest`.
fn elem_hash<H: Hasher>(v: &Value, state: &mut H) {
    if is_scalar(v) {
        v.hash(state);
    } else {
        std::mem::discriminant(v).hash(state);
        Forest::of_value(v, &Value::cmp).hash(state);
    }
}

pub(crate) fn list_hash<H: Hasher>(l: &List, state: &mut H) {
    l.iter().for_each(|v| elem_hash(v, state));
}

/// Hashes the sorted items of a bag or tuple, each name (for a tuple) before its value.
fn unordered_hash<'v, H, I>(root: Kind, items: I, state: &mut H)
where
    H: Hasher,
    I: Iterator<Item = (&'v str, &'v Value)> + Clone,
{
    if items.clone().all(|(_, v)| is_scalar(v)) {
        for (name, v) in sorted_scalars(root, items, &Value::cmp) {
            if root == Kind::Tuple {
                name.hash(state);
            }
            v.hash(state);
        }
    } else {
        Forest::of_root(root, items, &Value::cmp).hash(state);
    }
}

pub(crate) fn bag_hash<H: Hasher>(b: &Bag, state: &mut H) {
    unordered_hash(Kind::Bag, bag_items(b), state);
}

pub(crate) fn tuple_hash<H: Hasher>(t: &Tuple, state: &mut H) {
    unordered_hash(Kind::Tuple, tuple_items(t), state);
}

/// `eqg` on two scalars (`NULL` equal to `NULL` and to `MISSING`, as `EqualityValue` has it),
/// as an order that is `Equal` exactly when they are `eqg`.
pub(crate) fn eqg_leaf<const NAN_EQUAL: bool>(l: &Value, r: &Value) -> Ordering {
    let wrap = EqualityValue::<'_, true, { NAN_EQUAL }, Value>;
    if NullableEq::eq(&wrap(l), &wrap(r)) == Value::Boolean(true) {
        Ordering::Equal
    } else {
        Ordering::Less
    }
}

/// `NullSortedValue`'s order on two scalars.
pub(crate) fn null_sorted_leaf<const NULLS_FIRST: bool>(l: &Value, r: &Value) -> Ordering {
    let wrap = NullSortedValue::<'_, { NULLS_FIRST }, Value>;
    wrap(l).cmp(&wrap(r))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bag, list, tuple, DateTime};
    use rust_decimal_macros::dec;
    use std::cell::Cell;
    use std::collections::hash_map::DefaultHasher;
    use std::num::NonZeroU8;

    fn hash_of<T: Hash>(t: &T) -> u64 {
        let mut h = DefaultHasher::new();
        t.hash(&mut h);
        h.finish()
    }

    // The recursive algorithms this module replaces, kept to check that results are unchanged.

    fn ref_sorted(items: &[&Value]) -> Vec<Value> {
        let mut items: Vec<Value> = items.iter().map(|v| (*v).clone()).collect();
        items.sort_by(ref_ord);
        items
    }

    fn ref_pairs(t: &Tuple) -> Vec<(String, Value)> {
        let mut ps: Vec<_> = t.pairs().map(|(k, v)| (k.clone(), v.clone())).collect();
        ps.sort_by(|(lk, lv), (rk, rv)| lk.cmp(rk).then_with(|| ref_ord(lv, rv)));
        ps
    }

    fn ref_seq(l: &[Value], r: &[Value], cmp: &dyn Fn(&Value, &Value) -> Ordering) -> Ordering {
        for (a, b) in l.iter().zip(r) {
            let ord = cmp(a, b);
            if ord != Ordering::Equal {
                return ord;
            }
        }
        l.len().cmp(&r.len())
    }

    fn ref_pair_seq(
        l: &[(String, Value)],
        r: &[(String, Value)],
        cmp: &dyn Fn(&Value, &Value) -> Ordering,
    ) -> Ordering {
        for ((lk, lv), (rk, rv)) in l.iter().zip(r) {
            let ord = lk.cmp(rk).then_with(|| cmp(lv, rv));
            if ord != Ordering::Equal {
                return ord;
            }
        }
        l.len().cmp(&r.len())
    }

    /// Compares two values with `cmp` for elements, as the old `Ord` and `NullSortedValue` did.
    fn ref_structural(
        a: &Value,
        b: &Value,
        cmp: &dyn Fn(&Value, &Value) -> Ordering,
        leaf: &dyn Fn(&Value, &Value) -> Ordering,
    ) -> Ordering {
        match (a, b) {
            (Value::List(l), Value::List(r)) => {
                let l: Vec<_> = l.iter().cloned().collect();
                let r: Vec<_> = r.iter().cloned().collect();
                ref_seq(&l, &r, cmp)
            }
            (Value::Bag(l), Value::Bag(r)) => ref_seq(
                &ref_sorted(&l.iter().collect::<Vec<_>>()),
                &ref_sorted(&r.iter().collect::<Vec<_>>()),
                cmp,
            ),
            (Value::Tuple(l), Value::Tuple(r)) => ref_pair_seq(&ref_pairs(l), &ref_pairs(r), cmp),
            _ => leaf(a, b),
        }
    }

    fn ref_ord(a: &Value, b: &Value) -> Ordering {
        ref_structural(a, b, &ref_ord, &Value::cmp)
    }

    fn ref_nsv<const NF: bool>(a: &Value, b: &Value) -> Ordering {
        ref_structural(a, b, &ref_nsv::<NF>, &null_sorted_leaf::<NF>)
    }

    fn ref_eqg<const NAN_EQUAL: bool>(a: &Value, b: &Value) -> bool {
        let same = |l: &[Value], r: &[Value]| {
            l.len() == r.len() && l.iter().zip(r).all(|(x, y)| ref_eqg::<NAN_EQUAL>(x, y))
        };
        match (a, b) {
            (Value::List(l), Value::List(r)) => same(
                &l.iter().cloned().collect::<Vec<_>>(),
                &r.iter().cloned().collect::<Vec<_>>(),
            ),
            (Value::Bag(l), Value::Bag(r)) => {
                let sort = |b: &Bag| {
                    let mut items: Vec<Value> = b.iter().cloned().collect();
                    items.sort_by(ref_nsv::<false>);
                    items
                };
                same(&sort(l), &sort(r))
            }
            (Value::Tuple(l), Value::Tuple(r)) => {
                let (l, r) = (ref_pairs(l), ref_pairs(r));
                l.len() == r.len()
                    && l.iter()
                        .zip(&r)
                        .all(|((lk, lv), (rk, rv))| lk == rk && ref_eqg::<NAN_EQUAL>(lv, rv))
            }
            _ => eqg_leaf::<NAN_EQUAL>(a, b) == Ordering::Equal,
        }
    }

    fn ref_hash<H: Hasher>(v: &Value, state: &mut H) {
        match v {
            Value::List(l) => {
                std::mem::discriminant(v).hash(state);
                l.iter().for_each(|x| ref_hash(x, state));
            }
            Value::Bag(b) => {
                std::mem::discriminant(v).hash(state);
                ref_sorted(&b.iter().collect::<Vec<_>>())
                    .iter()
                    .for_each(|x| ref_hash(x, state));
            }
            Value::Tuple(t) => {
                std::mem::discriminant(v).hash(state);
                ref_pairs(t).iter().for_each(|(k, x)| {
                    k.hash(state);
                    ref_hash(x, state);
                });
            }
            _ => v.hash(state),
        }
    }

    /// A small deterministic generator of nested values.
    struct Gen(u64);

    impl Gen {
        fn next(&mut self, n: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % n
        }

        fn value(&mut self, depth: u32) -> Value {
            let kinds = if depth == 0 { 11 } else { 14 };
            match self.next(kinds) {
                0 => Value::Null,
                1 => Value::Missing,
                2 => Value::Integer(1),
                3 => Value::from(1.0),
                4 => Value::from(dec!(1.00)),
                5 => Value::Integer(2),
                6 => Value::from(f64::NAN),
                7 => Value::from("a"),
                8 => Value::from(true),
                9 => Value::from(DateTime::from_hms(1, 2, 3)),
                10 => Value::from(DateTime::from_ymd(
                    2026,
                    NonZeroU8::new(1).expect("a month"),
                    1,
                )),
                11 => {
                    let n = self.next(3);
                    Value::from(List::from(
                        (0..n).map(|_| self.value(depth - 1)).collect::<Vec<_>>(),
                    ))
                }
                12 => {
                    let n = self.next(4);
                    Value::from(Bag::from(
                        (0..n).map(|_| self.value(depth - 1)).collect::<Vec<_>>(),
                    ))
                }
                _ => {
                    let n = self.next(3);
                    let mut t = Tuple::new();
                    for _ in 0..n {
                        let name = ["a", "b"][self.next(2) as usize];
                        t.insert(name, self.value(depth - 1));
                    }
                    Value::from(t)
                }
            }
        }
    }

    #[test]
    fn results_match_the_recursive_algorithms() {
        let mut g = Gen(7);
        let vals: Vec<Value> = (0..400).map(|_| g.value(3)).collect();
        let is_collection = |v: &Value| !is_scalar(v);
        for a in &vals {
            let mut expected = DefaultHasher::new();
            ref_hash(a, &mut expected);
            assert_eq!(hash_of(a), expected.finish(), "hash of {a:?}");

            for b in &vals {
                assert_eq!(a.cmp(b), ref_ord(a, b), "Ord of {a:?} and {b:?}");
                let (nt, nf) = (
                    NullSortedValue::<true, Value>(a).cmp(&NullSortedValue(b)),
                    NullSortedValue::<false, Value>(a).cmp(&NullSortedValue(b)),
                );
                assert_eq!(nt, ref_nsv::<true>(a, b), "nulls first {a:?} {b:?}");
                assert_eq!(nf, ref_nsv::<false>(a, b), "nulls last {a:?} {b:?}");

                let gn = NullableEq::eq(
                    &EqualityValue::<'_, true, false, Value>(a),
                    &EqualityValue(b),
                );
                assert_eq!(
                    gn,
                    Value::Boolean(ref_eqg::<false>(a, b)),
                    "eqg {a:?} {b:?}"
                );
                let gy = NullableEq::eq(
                    &EqualityValue::<'_, true, true, Value>(a),
                    &EqualityValue(b),
                );
                assert_eq!(
                    gy,
                    Value::Boolean(ref_eqg::<true>(a, b)),
                    "eqg nan {a:?} {b:?}"
                );
                // `=` propagates a top-level NULL or MISSING; two collections of one kind
                // compare their contents with `eqg`.
                if is_collection(a) && kind(a) == kind(b) {
                    let eq = NullableEq::eq(
                        &EqualityValue::<'_, false, false, Value>(a),
                        &EqualityValue(b),
                    );
                    assert_eq!(eq, Value::Boolean(ref_eqg::<false>(a, b)), "= {a:?} {b:?}");
                }
            }
        }
    }

    /// `<< <<…<< 0, 1 >>…, << i, <<i>> >> >>, … >>`, `depth` bags deep, each with two
    /// elements; and the same shape with lists or tuples.
    fn chain(depth: usize, last: i64, wrap: fn(Value, Value) -> Value) -> Value {
        let mut v = wrap(Value::from(0), Value::from(last));
        for i in 0..depth {
            let i = Value::from(i as i64);
            v = wrap(v, wrap(i.clone(), wrap(i, Value::Null)));
        }
        v
    }

    fn in_bag(a: Value, b: Value) -> Value {
        Value::from(bag![a, b])
    }

    fn in_list(a: Value, b: Value) -> Value {
        Value::from(list![a, b])
    }

    fn in_tuple(a: Value, b: Value) -> Value {
        Value::from(tuple![("a", a), ("b", b)])
    }

    /// Takes a value apart without recursion: `Value`'s own `Drop` recurses.
    fn dismantle(v: Value) {
        let mut stack = vec![v];
        while let Some(v) = stack.pop() {
            match v {
                Value::Bag(b) => stack.extend(b.to_vec()),
                Value::List(l) => stack.extend(l.to_vec()),
                Value::Tuple(t) => stack.extend(t.into_values()),
                _ => {}
            }
        }
    }

    #[test]
    fn deep_values_do_not_overflow_the_stack() {
        for wrap in [in_bag, in_list, in_tuple] {
            // A stack overflow aborts the whole test process rather than panicking, so a
            // regression here shows up as an abort.
            std::thread::Builder::new()
                .stack_size(64 * 1024)
                .spawn(move || {
                    let depth = 20_000;
                    let (a, b, c) = (
                        chain(depth, 1, wrap),
                        chain(depth, 1, wrap),
                        chain(depth, 2, wrap),
                    );
                    let eqg = EqualityValue::<'_, false, false, Value>;
                    let results = (
                        a == b,
                        a == c,
                        a.cmp(&b),
                        a.cmp(&c) == c.cmp(&a).reverse() && a.cmp(&c) != Ordering::Equal,
                        NullSortedValue::<false, Value>(&a).cmp(&NullSortedValue(&c))
                            != Ordering::Equal,
                        NullableEq::eq(&eqg(&a), &eqg(&c)),
                        hash_of(&a) == hash_of(&b),
                    );
                    [a, b, c].into_iter().for_each(dismantle);
                    // Compared only after the values are gone, so that a failure doesn't
                    // print (and recurse through) them.
                    assert_eq!(
                        results,
                        (
                            true,
                            false,
                            Ordering::Equal,
                            true,
                            true,
                            Value::Boolean(false),
                            true
                        )
                    );
                })
                .expect("spawn")
                .join()
                .expect("the comparisons agree");
        }
    }

    /// `<<t, t>>` nested `depth` times over `<<0, last>>`: a full binary tree of bags.
    /// Sorting each bag again at every level made comparing two of these take time that
    /// grew four times with each level (about 0.7 s at 11 levels, in a release build).
    fn full_tree(depth: usize, last: i64) -> Value {
        let mut v = Value::from(bag![0, last]);
        for _ in 0..depth {
            v = Value::from(bag![v.clone(), v]);
        }
        v
    }

    #[test]
    fn full_trees_of_bags_take_n_log_n_comparisons() {
        let depth = 12;
        let (av, cv) = (full_tree(depth, 1), full_tree(depth, 2));
        let (Value::Bag(a), Value::Bag(c)) = (&av, &cv) else {
            unreachable!()
        };
        // Bags in each value, and scalars at the leaves.
        let nodes = (1usize << (depth + 2)) - 1;
        let calls = Cell::new(0usize);
        let leaf = |l: &Value, r: &Value| {
            calls.set(calls.get() + 1);
            l.cmp(r)
        };
        assert_eq!(bag_cmp(a, a, &leaf, &leaf), Ordering::Equal);
        assert_eq!(bag_cmp(a, c, &leaf, &leaf), Ordering::Less);
        // Each level of the tree sorts its bags once, walking each subtree a bounded number
        // of times: `O(n log n)` scalar comparisons, where they used to grow as 4^depth.
        let bound = 4 * nodes * (depth + 2);
        assert!(
            calls.get() < bound,
            "{} calls for {nodes} nodes",
            calls.get()
        );

        let b = full_tree(depth, 1);
        assert_eq!(hash_of(&av), hash_of(&b));
        assert_eq!(av, b);
        assert_ne!(av, cv);
    }

    #[test]
    fn tuples_and_lists_nest_in_bags() {
        let a = bag![tuple![("b", list![bag![2, 1]]), ("a", 1)], 3];
        let b = bag![3, tuple![("a", 1), ("b", list![bag![1, 2]])]];
        assert_eq!(a, b);
        assert_eq!(a.cmp(&b), Ordering::Equal);
        assert_eq!(hash_of(&a), hash_of(&b));
        let c = bag![3, tuple![("a", 1), ("b", list![bag![1, 3]])]];
        assert_ne!(a, c);
        assert_eq!(a.cmp(&c), Ordering::Less);
    }
}
