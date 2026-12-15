//! Comparison and hashing of lists, bags and tuples through a sorted view, built once.
//!
//! Comparing two bags, or two tuples, compares their elements in sorted order. Sorting each
//! nested bag again at every level, as each comparison of its parent needs, costs time
//! exponential in the depth. Instead, [`Forest`] holds a value's lists, bags and tuples as
//! nodes, and sorts each node's children once, from the leaves up, so that every child is
//! already in canonical order when its parent is sorted. Comparisons and hashes then walk the
//! sorted nodes.
//!
//! Every walk here is iterative, with its own stack on the heap, so no nesting depth
//! overflows the thread's stack.
//!
//! The canonical order of a bag's elements, and of a tuple's attributes after their names, is
//! `Value`'s `Ord`, as before. Each caller then compares the sorted children with its own order
//! of scalars ([`Leaf`]), so that `Ord`, `NullSortedValue` and `EqualityValue` keep their
//! semantics.

use crate::{Bag, EqualityValue, List, NullSortedValue, NullableEq, Tuple, Value};
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};

/// The order of two values that are not both lists, both bags or both tuples.
pub(crate) type Leaf<'f> = &'f dyn Fn(&Value, &Value) -> Ordering;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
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

/// A child of a node: the attribute name (empty for a list or bag element) and the node.
type Child<'a> = (&'a str, usize);

struct Node<'a> {
    /// The value, or `None` for the root, which is a bare `List`, `Bag` or `Tuple`.
    value: Option<&'a Value>,
    kind: Kind,
    children: Vec<Child<'a>>,
}

/// A value's lists, bags and tuples, each bag's elements and each tuple's attributes sorted.
/// Node 0 is the root. A parent's index is below its children's.
pub(crate) struct Forest<'a> {
    nodes: Vec<Node<'a>>,
}

/// `Value`'s `Ord` on scalars: the order bags and tuples are sorted in.
fn value_ord(l: &Value, r: &Value) -> Ordering {
    l.cmp(r)
}

impl<'a> Forest<'a> {
    pub(crate) fn of_list(l: &'a List) -> Self {
        Self::build(Kind::List, l.iter().map(|v| ("", v)))
    }

    pub(crate) fn of_bag(b: &'a Bag) -> Self {
        Self::build(Kind::Bag, b.iter().map(|v| ("", v)))
    }

    pub(crate) fn of_tuple(t: &'a Tuple) -> Self {
        Self::build(Kind::Tuple, t.pairs().map(|(k, v)| (k.as_str(), v)))
    }

    fn build(root: Kind, children: impl Iterator<Item = (&'a str, &'a Value)>) -> Self {
        let mut forest = Forest {
            nodes: vec![Node {
                value: None,
                kind: root,
                children: vec![],
            }],
        };
        // Lay out the nodes top-down, parents before their children.
        let mut pending: Vec<(usize, &'a str, &'a Value)> =
            children.map(|(name, v)| (0, name, v)).collect();
        pending.reverse();
        while let Some((parent, name, v)) = pending.pop() {
            let idx = forest.nodes.len();
            let k = kind(v);
            forest.nodes.push(Node {
                value: Some(v),
                kind: k,
                children: vec![],
            });
            forest.nodes[parent].children.push((name, idx));
            let start = pending.len();
            match v {
                Value::List(l) => pending.extend(l.iter().map(|c| (idx, "", c))),
                Value::Bag(b) => pending.extend(b.iter().map(|c| (idx, "", c))),
                Value::Tuple(t) => pending.extend(t.pairs().map(|(n, c)| (idx, n.as_str(), c))),
                _ => {}
            }
            pending[start..].reverse();
        }
        // Sort bottom-up: a node's children have higher indexes, so they are sorted first.
        for idx in (0..forest.nodes.len()).rev() {
            let kind = forest.nodes[idx].kind;
            if kind != Kind::Bag && kind != Kind::Tuple {
                continue;
            }
            let mut children = std::mem::take(&mut forest.nodes[idx].children);
            let leaf: Leaf<'_> = &value_ord;
            children.sort_by(|(ln, l), (rn, r)| {
                ln.cmp(rn)
                    .then_with(|| node_cmp(&forest, *l, &forest, *r, leaf))
            });
            forest.nodes[idx].children = children;
        }
        forest
    }

    /// Compares the roots of two forests, scalars with `leaf`.
    pub(crate) fn cmp(&self, other: &Forest<'_>, leaf: Leaf<'_>) -> Ordering {
        node_cmp(self, 0, other, 0, leaf)
    }

    /// Hashes the root as the derived hashes of `Value` would hash the sorted value: each
    /// list, bag or tuple nested in it as its `Value` discriminant, then its children in
    /// order, each attribute's name before its value.
    pub(crate) fn hash<H: Hasher>(&self, state: &mut H) {
        enum Item<'a> {
            Name(&'a str),
            Node(usize),
        }
        let mut stack = vec![];
        let push_children = |stack: &mut Vec<Item<'a>>, node: &Node<'a>| {
            for &(name, child) in node.children.iter().rev() {
                stack.push(Item::Node(child));
                if node.kind == Kind::Tuple {
                    stack.push(Item::Name(name));
                }
            }
        };
        push_children(&mut stack, &self.nodes[0]);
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
                            push_children(&mut stack, node);
                        }
                    }
                }
            }
        }
    }
}

/// Compares node `l` of `lf` with node `r` of `rf`. Two lists, bags or tuples compare their
/// sorted children in order, a tuple's names before each value, and a prefix first; any other
/// pair compares with `leaf`.
fn node_cmp(lf: &Forest<'_>, l: usize, rf: &Forest<'_>, r: usize, leaf: Leaf<'_>) -> Ordering {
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
    use crate::{bag, list, tuple, NullSortedValue};
    use rust_decimal_macros::dec;
    use std::collections::hash_map::DefaultHasher;
    use std::time::{Duration, Instant};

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
        leaf: Leaf<'_>,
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
        ref_structural(a, b, &ref_ord, &value_ord)
    }

    fn ref_nsv<const NF: bool>(a: &Value, b: &Value) -> Ordering {
        ref_structural(a, b, &ref_nsv::<NF>, &null_sorted_leaf::<NF>)
    }

    fn ref_eqg(a: &Value, b: &Value) -> bool {
        let same = |l: &[Value], r: &[Value]| {
            l.len() == r.len() && l.iter().zip(r).all(|(x, y)| ref_eqg(x, y))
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
                        .all(|((lk, lv), (rk, rv))| lk == rk && ref_eqg(lv, rv))
            }
            _ => eqg_leaf::<false>(a, b) == Ordering::Equal,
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
            let kinds = if depth == 0 { 9 } else { 12 };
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
                9 => {
                    let n = self.next(3);
                    Value::from(List::from(
                        (0..n).map(|_| self.value(depth - 1)).collect::<Vec<_>>(),
                    ))
                }
                10 => {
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
        for a in &vals {
            let mut ha = DefaultHasher::new();
            ref_hash(a, &mut ha);
            let mut ha2 = DefaultHasher::new();
            match a {
                Value::List(l) => {
                    std::mem::discriminant(a).hash(&mut ha2);
                    Forest::of_list(l).hash(&mut ha2);
                }
                Value::Bag(b) => {
                    std::mem::discriminant(a).hash(&mut ha2);
                    Forest::of_bag(b).hash(&mut ha2);
                }
                Value::Tuple(t) => {
                    std::mem::discriminant(a).hash(&mut ha2);
                    Forest::of_tuple(t).hash(&mut ha2);
                }
                _ => ref_hash(a, &mut ha2),
            }
            assert_eq!(ha.finish(), ha2.finish(), "hash of {a:?}");

            for b in &vals {
                assert_eq!(a.cmp(b), ref_ord(a, b), "Ord of {a:?} and {b:?}");
                let (nt, nf) = (
                    NullSortedValue::<true, Value>(a).cmp(&NullSortedValue(b)),
                    NullSortedValue::<false, Value>(a).cmp(&NullSortedValue(b)),
                );
                assert_eq!(nt, ref_nsv::<true>(a, b), "nulls first {a:?} {b:?}");
                assert_eq!(nf, ref_nsv::<false>(a, b), "nulls last {a:?} {b:?}");
                let eqg = EqualityValue::<'_, true, false, Value>;
                let eq = NullableEq::eq(&eqg(a), &eqg(b)) == Value::Boolean(true);
                assert_eq!(eq, ref_eqg(a, b), "eqg of {a:?} and {b:?}");
            }
        }
    }

    /// `<< <<…<< 0, 1 >>…, 1 >>, 1 >>`, `depth` bags deep, each with two elements.
    fn chain(depth: usize, last: i64) -> Value {
        let mut v = Value::from(bag![0, last]);
        for i in 0..depth {
            let i = i as i64;
            v = Value::from(bag![v, Value::from(bag![i, Value::from(bag![i])])]);
        }
        v
    }

    /// Takes a value apart without recursion: `Value`'s own `Drop` recurses.
    fn dismantle(v: Value) {
        let mut stack = vec![v];
        while let Some(v) = stack.pop() {
            if let Value::Bag(b) = v {
                stack.extend(b.to_vec());
            }
        }
    }

    /// Runs `f` on deep values, on a thread with a small stack.
    fn with_small_stack(depth: usize, f: fn(&Value, &Value, &Value)) {
        std::thread::Builder::new()
            .stack_size(64 * 1024)
            .spawn(move || {
                let (a, b, c) = (chain(depth, 1), chain(depth, 1), chain(depth, 2));
                f(&a, &b, &c);
                [a, b, c].into_iter().for_each(dismantle);
            })
            .expect("spawn")
            .join()
            .expect("no stack overflow");
    }

    #[test]
    fn deep_values_do_not_overflow_the_stack() {
        with_small_stack(20_000, |a, b, c| {
            assert_eq!(a, b);
            assert_ne!(a, c);
            assert_eq!(a.cmp(b), Ordering::Equal);
            assert_ne!(a.cmp(c), Ordering::Equal);
            assert_eq!(a.cmp(c), c.cmp(a).reverse());
            assert_ne!(
                NullSortedValue::<false, Value>(a).cmp(&NullSortedValue(c)),
                Ordering::Equal
            );
            let eq = EqualityValue::<'_, false, false, Value>;
            assert_eq!(NullableEq::eq(&eq(a), &eq(c)), Value::Boolean(false));
            assert_eq!(hash_of(a), hash_of(b));
        });
    }

    #[test]
    fn deep_bags_compare_and_hash_quickly() {
        let (a, b, c) = (chain(40, 1), chain(40, 1), chain(40, 2));
        let start = Instant::now();
        let eq = (a == b, a == c);
        let ord = a.cmp(&c);
        let nsv = NullSortedValue::<true, Value>(&a).cmp(&NullSortedValue(&c));
        let hashes = (hash_of(&a), hash_of(&b));
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(1), "took {elapsed:?}");
        assert_eq!(eq, (true, false));
        assert_ne!(ord, Ordering::Equal);
        assert_eq!(ord, c.cmp(&a).reverse());
        assert_eq!(nsv, ord);
        assert_eq!(hashes.0, hashes.1);
    }

    /// `<<t, t>>` nested `depth` times over `<<0, last>>`: a full binary tree of bags.
    /// Sorting each bag again at every level made comparing two of these take time that
    /// grows four times with each level (about 0.7 s at 11 levels, in a release build).
    fn full_tree(depth: usize, last: i64) -> Value {
        let mut v = Value::from(bag![0, last]);
        for _ in 0..depth {
            v = Value::from(bag![v.clone(), v]);
        }
        v
    }

    #[test]
    fn full_trees_of_bags_compare_and_hash_quickly() {
        let (a, b, c) = (full_tree(14, 1), full_tree(14, 1), full_tree(14, 2));
        let start = Instant::now();
        let eq = (a == b, a == c);
        let ord = (a.cmp(&b), a.cmp(&c));
        let nsv = NullSortedValue::<false, Value>(&a).cmp(&NullSortedValue(&c));
        let hashes = (hash_of(&a), hash_of(&b));
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
        assert_eq!(eq, (true, false));
        assert_eq!(ord, (Ordering::Equal, Ordering::Less));
        assert_eq!(nsv, Ordering::Less);
        assert_eq!(hashes.0, hashes.1);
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
