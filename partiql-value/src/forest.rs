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
//! This covers only those three (and, for `==` and `hash`, the values a `Variant` lowers to).
//! `Value`'s `Drop`, `Clone` and `Debug` still recurse.
//!
//! Each caller passes two [`Order`]s of scalars, that is, of pairs of values that are not both
//! lists, both bags or both tuples. `canon` is the order a bag's elements and a tuple's
//! attributes (after their names) are sorted in, and `leaf` is the order the sorted values are
//! then compared with. That keeps the semantics of `Ord`, `NullSortedValue` and
//! `EqualityValue`, which each used their own.
//!
//! The canonical order of `PartialEq` and `Hash` (see `canonical.rs`) builds its forests with
//! [`Lowered`]: each `Variant` that lowers, at any depth, is lowered once and becomes a node
//! whose one child is its value, as `canonical::value_hash` sees it; and each scalar's
//! canonical form is computed once.
//!
//! A list, or a bag or tuple that holds only scalars, takes a shorter path that builds no
//! `Forest`: a list compares element by element and stops at the first difference.

use crate::canonical::{self, View};
use crate::datum::DatumLower;
use crate::{Bag, EqualityValue, List, NullSortedValue, NullableEq, Tuple, Value};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    Scalar,
    List,
    Bag,
    Tuple,
    /// A `Variant`, lowered: its one child is the value it lowers to.
    Variant,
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

/// An order of scalars: of two values that are not both lists, both bags or both tuples.
/// `kind` is the kind of the collection being sorted, for an order that depends on it.
pub(crate) trait Order {
    fn values(&self, kind: Kind, l: &Value, r: &Value) -> Ordering;

    fn nodes(&self, kind: Kind, l: &Node<'_>, r: &Node<'_>) -> Ordering {
        self.values(kind, l.value(), r.value())
    }
}

/// One order for bags and tuples.
impl<F: Fn(&Value, &Value) -> Ordering> Order for F {
    fn values(&self, _: Kind, l: &Value, r: &Value) -> Ordering {
        self(l, r)
    }
}

/// One order for bags and another for tuples.
pub(crate) struct ByKind<B, T> {
    bag: B,
    tuple: T,
}

impl<B, T> Order for ByKind<B, T>
where
    B: Fn(&Value, &Value) -> Ordering,
    T: Fn(&Value, &Value) -> Ordering,
{
    fn values(&self, kind: Kind, l: &Value, r: &Value) -> Ordering {
        match kind {
            Kind::Tuple => (self.tuple)(l, r),
            Kind::Bag | Kind::List | Kind::Scalar | Kind::Variant => (self.bag)(l, r),
        }
    }
}

type ValueOrder = fn(&Value, &Value) -> Ordering;

/// The orders `eqg` sorted in before: a bag with `NullSortedValue<false>`, and a tuple's
/// attributes with `Value`'s `Ord`.
pub(crate) fn eqg_canon() -> ByKind<ValueOrder, ValueOrder> {
    ByKind {
        bag: null_sorted_leaf::<false>,
        tuple: Value::cmp,
    }
}

/// The canonical order (`canonical::value_cmp`) on scalars, from each node's cached form.
pub(crate) struct CanonicalOrder;

impl Order for CanonicalOrder {
    fn values(&self, _: Kind, l: &Value, r: &Value) -> Ordering {
        canonical::value_cmp(l, r)
    }

    fn nodes(&self, _: Kind, l: &Node<'_>, r: &Node<'_>) -> Ordering {
        // A lowered variant against a node of another kind. Its value may be the one it was
        // lowered to in place, so order it by kind: after every kind ranked before variants,
        // but before a variant that failed to lower, as `canonical::variant_cmp` has it, and
        // before JSON, which ranks after variants. Testing `== VARIANT_RANK` here would put a
        // lowered variant after JSON, while JSON sorts after an unlowered variant: a cycle.
        let at_or_after_variants = |n: &Node<'_>| n.view_now().rank() >= canonical::VARIANT_RANK;
        match (l.kind == Kind::Variant, r.kind == Kind::Variant) {
            (true, false) if at_or_after_variants(r) => return Ordering::Less,
            (true, false) => return Ordering::Greater,
            (false, true) if at_or_after_variants(l) => return Ordering::Greater,
            (false, true) => return Ordering::Less,
            _ => {}
        }
        match (&l.view, &r.view) {
            (Some(lv), Some(rv)) => canonical::view_cmp(lv, rv),
            // A collection or a lowered variant against a node of another kind: their ranks
            // differ, and computing a collection's `View` is cheap.
            _ => canonical::view_cmp(&l.view_now(), &r.view_now()),
        }
    }
}

/// A child of a node: the attribute name (empty for a list or bag element) and the node.
type Child<'a> = (&'a str, usize);

pub(crate) struct Node<'a> {
    /// The value, or `None` for a root that is a bare `List`, `Bag` or `Tuple`.
    value: Option<&'a Value>,
    kind: Kind,
    children: Vec<Child<'a>>,
    /// A scalar's canonical form, in a forest built with [`Lowered`].
    view: Option<View<'a>>,
}

impl<'a> Node<'a> {
    fn value(&self) -> &'a Value {
        self.value
            .expect("a root is a collection, compared only by its children")
    }

    fn view_now(&self) -> View<'a> {
        match &self.view {
            Some(v) => v.clone(),
            None => View::of(self.value()),
        }
    }
}

/// The values that the variants in some values lower to, for a forest of the canonical order.
/// Each variant that lowers, at any depth, is lowered once and becomes a [`Kind::Variant`] node
/// over its lowered value. A variant that fails to lower stays a scalar; so does a variant
/// inside a lowered value that lowers to another variant.
///
/// A variant in the given values keeps its lowered value in `values`. A variant inside a
/// lowered value is replaced there by its own lowered value, and its address goes in `inner`,
/// so each variant's copy is dropped once it is lowered and memory stays linear in the input.
pub(crate) struct Lowered {
    /// Boxed, so that each value, and the variants replaced inside it, keep the addresses
    /// that `index` and `inner` are keyed by as `values` grows.
    #[allow(clippy::vec_box)]
    values: Vec<Box<Value>>,
    index: HashMap<*const Value, usize>,
    inner: HashSet<*const Value>,
}

impl Lowered {
    pub(crate) fn of<'v>(roots: impl Iterator<Item = &'v Value>) -> Self {
        let mut lowered = Lowered {
            values: vec![],
            index: HashMap::new(),
            inner: HashSet::new(),
        };
        let mut stack: Vec<&Value> = roots.collect();
        while let Some(v) = stack.pop() {
            match v {
                Value::List(l) => stack.extend(l.iter()),
                Value::Bag(b) => stack.extend(b.iter()),
                Value::Tuple(t) => stack.extend(t.values()),
                Value::Variant(x) => {
                    if let Ok(l) = x.lower() {
                        let mut l = Box::new(l.into_owned());
                        lower_inner(&mut l, &mut lowered.inner);
                        lowered
                            .index
                            .insert(v as *const Value, lowered.values.len());
                        lowered.values.push(l);
                    }
                }
                _ => {}
            }
        }
        lowered
    }

    /// The child of `v`'s [`Kind::Variant`] node, if `v` is a variant that lowered, and
    /// whether that child is `v` itself, a variant replaced by its lowered value.
    fn child<'s>(&'s self, v: &'s Value) -> Option<(&'s Value, bool)> {
        let key = v as *const Value;
        match self.index.get(&key) {
            Some(&i) => Some((&*self.values[i], false)),
            None if self.inner.contains(&key) => Some((v, true)),
            None => None,
        }
    }
}

/// Replaces each variant in `v`, at any depth, that lowers to a value other than a variant
/// with that value, without recursion, and records the address of each replaced value.
fn lower_inner(v: &mut Value, inner: &mut HashSet<*const Value>) {
    let mut stack: Vec<&mut Value> = vec![v];
    while let Some(v) = stack.pop() {
        if let Value::Variant(x) = v {
            match x.lower() {
                Ok(l) if !matches!(l.as_ref(), Value::Variant(_)) => {
                    *v = l.into_owned();
                    inner.insert(&*v as *const Value);
                }
                _ => continue,
            }
        }
        match v {
            Value::List(l) => stack.extend(l.values_mut()),
            Value::Bag(b) => stack.extend(b.values_mut()),
            Value::Tuple(t) => stack.extend(t.values_mut()),
            _ => {}
        }
    }
}

/// A value's lists, bags and tuples, each bag's elements and each tuple's attributes sorted.
/// Node 0 is the root. A parent's index is below its children's.
struct Forest<'a> {
    nodes: Vec<Node<'a>>,
    /// For the canonical order: the lowered variants.
    lowered: Option<&'a Lowered>,
}

impl<'a> Forest<'a> {
    fn new(root: Node<'a>, lowered: Option<&'a Lowered>) -> Self {
        Forest {
            nodes: vec![root],
            lowered,
        }
    }

    fn of_value<C: Order>(v: &'a Value, canon: &C, lowered: Option<&'a Lowered>) -> Self {
        let root = Node {
            value: Some(v),
            kind: kind(v),
            children: vec![],
            view: None,
        };
        let mut forest = Forest::new(root, lowered);
        let mut pending = vec![];
        push_children(&mut pending, 0, v);
        forest.build(pending, canon);
        forest
    }

    fn of_root<C: Order>(
        root: Kind,
        children: impl Iterator<Item = (&'a str, &'a Value)>,
        canon: &C,
        lowered: Option<&'a Lowered>,
    ) -> Self {
        let root = Node {
            value: None,
            kind: root,
            children: vec![],
            view: None,
        };
        let mut forest = Forest::new(root, lowered);
        let mut pending: Vec<_> = children.map(|(name, v)| (0, name, v, false)).collect();
        pending.reverse();
        forest.build(pending, canon);
        forest
    }

    /// Adds the values in `pending` (a stack: the last is next) and everything nested in
    /// them, then sorts every bag and tuple. A pending value marked as lowered here is the
    /// child of its own [`Kind::Variant`] node, so it is not looked up as a variant again.
    fn build<C: Order>(&mut self, mut pending: Vec<Pending<'a>>, canon: &C) {
        // Lay out the nodes top-down, parents before their children.
        while let Some((parent, name, v, lowered_here)) = pending.pop() {
            let idx = self.nodes.len();
            let lowered = match (self.lowered, lowered_here) {
                (Some(l), false) => l.child(v),
                _ => None,
            };
            let (kind, view) = match (lowered, kind(v), self.lowered) {
                (Some(_), _, _) => (Kind::Variant, None),
                (None, Kind::Scalar, Some(_)) => (Kind::Scalar, Some(View::of(v))),
                (None, k, _) => (k, None),
            };
            self.nodes.push(Node {
                value: Some(v),
                kind,
                children: vec![],
                view,
            });
            self.nodes[parent].children.push((name, idx));
            match lowered {
                Some((l, same)) => pending.push((idx, "", l, same)),
                None => push_children(&mut pending, idx, v),
            }
        }
        // Sort bottom-up: a node's children have higher indexes, so they are sorted first.
        for idx in (0..self.nodes.len()).rev() {
            let kind = self.nodes[idx].kind;
            if kind != Kind::Bag && kind != Kind::Tuple {
                continue;
            }
            let mut children = std::mem::take(&mut self.nodes[idx].children);
            children.sort_by(|(ln, l), (rn, r)| {
                ln.cmp(rn)
                    .then_with(|| node_cmp(self, *l, self, *r, canon, kind))
            });
            self.nodes[idx].children = children;
        }
    }

    /// Compares the roots of two forests, scalars with `leaf`.
    fn cmp<F: Order>(&self, other: &Forest<'_>, leaf: &F) -> Ordering {
        node_cmp(self, 0, other, 0, leaf, Kind::Scalar)
    }

    /// Hashes the root's children as `canonical::value_hash` would: a scalar as its canonical
    /// form, a nested list, bag or tuple as its rank and length, then its children in order,
    /// and a lowered variant, at any depth, as its rank and `canonical::VARIANT_LOWERED`, then
    /// the value it lowers to.
    fn canonical_hash<H: Hasher>(&self, state: &mut H) {
        self.nodes[0].children.len().hash(state);
        self.walk_hash(state, |node, state| match node.kind {
            Kind::Scalar => canonical::value_hash(node.value(), state),
            // The node's value is the variant, or, for one lowered in place, its lowered value.
            Kind::Variant => {
                canonical::VARIANT_RANK.hash(state);
                canonical::VARIANT_LOWERED.hash(state);
            }
            Kind::List | Kind::Bag | Kind::Tuple => {
                canonical::rank_of(node.value()).hash(state);
                node.children.len().hash(state);
            }
        });
    }

    /// Walks the root's descendants in order, calling `visit` on each node before its
    /// children, and hashing each tuple attribute's name before its value.
    fn walk_hash<H: Hasher>(&self, state: &mut H, visit: impl Fn(&Node<'a>, &mut H)) {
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
                    visit(node, state);
                    push(&mut stack, node);
                }
            }
        }
    }
}

/// A value to add to a forest: its parent's index, its attribute name, the value, and whether
/// it is a variant already lowered in place (see [`Lowered`]).
type Pending<'a> = (usize, &'a str, &'a Value, bool);

/// Pushes the children of `v`, if it is a list, bag or tuple, onto `pending`, the first on top.
fn push_children<'a>(pending: &mut Vec<Pending<'a>>, idx: usize, v: &'a Value) {
    let start = pending.len();
    match v {
        Value::List(l) => pending.extend(l.iter().map(|c| (idx, "", c, false))),
        Value::Bag(b) => pending.extend(b.iter().map(|c| (idx, "", c, false))),
        Value::Tuple(t) => pending.extend(t.pairs().map(|(n, c)| (idx, n.as_str(), c, false))),
        _ => return,
    }
    pending[start..].reverse();
}

/// Compares node `l` of `lf` with node `r` of `rf`. Two lists, bags, tuples or lowered
/// variants compare their sorted children in order, a tuple's names before each value, and a
/// prefix first; any other pair compares with `leaf`. `kind` is passed on to `leaf`.
fn node_cmp<F: Order>(
    lf: &Forest<'_>,
    l: usize,
    rf: &Forest<'_>,
    r: usize,
    leaf: &F,
    kind: Kind,
) -> Ordering {
    let start = |l: usize, r: usize| -> Option<Ordering> {
        let (ln, rn) = (&lf.nodes[l], &rf.nodes[r]);
        if ln.kind != Kind::Scalar && ln.kind == rn.kind {
            None
        } else {
            Some(leaf.nodes(kind, ln, rn))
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
fn elem_cmp<F: Order, C: Order>(a: &Value, b: &Value, leaf: &F, canon: &C) -> Ordering {
    if !is_scalar(a) && kind(a) == kind(b) {
        Forest::of_value(a, canon, None).cmp(&Forest::of_value(b, canon, None), leaf)
    } else {
        leaf.values(Kind::Scalar, a, b)
    }
}

/// Compares two sequences of scalars in order with `leaf`, a prefix first.
fn seq_cmp<'v, F: Order>(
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
            (Some((ln, lv)), Some((rn, rv))) => {
                match ln.cmp(rn).then_with(|| leaf.values(Kind::Scalar, lv, rv)) {
                    Ordering::Equal => continue,
                    ord => return ord,
                }
            }
        }
    }
}

/// Sorted (name, value) pairs of scalars.
fn sorted_scalars<'v, C: Order>(
    kind: Kind,
    items: impl Iterator<Item = (&'v str, &'v Value)>,
    canon: &C,
) -> Vec<(&'v str, &'v Value)> {
    let mut items: Vec<_> = items.collect();
    items.sort_by(|(ln, lv), (rn, rv)| ln.cmp(rn).then_with(|| canon.values(kind, lv, rv)));
    items
}

pub(crate) fn bag_items(b: &Bag) -> impl Iterator<Item = (&str, &Value)> + Clone {
    b.iter().map(|v| ("", v))
}

pub(crate) fn tuple_items(t: &Tuple) -> impl Iterator<Item = (&str, &Value)> + Clone {
    t.pairs().map(|(k, v)| (k.as_str(), v))
}

pub(crate) fn list_items(l: &List) -> impl Iterator<Item = (&str, &Value)> + Clone {
    l.iter().map(|v| ("", v))
}

pub(crate) fn list_cmp<F: Order, C: Order>(l: &List, r: &List, leaf: &F, canon: &C) -> Ordering {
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
    F: Order,
    C: Order,
    I: Iterator<Item = (&'v str, &'v Value)> + Clone,
{
    if l.clone().all(|(_, v)| is_scalar(v)) && r.clone().all(|(_, v)| is_scalar(v)) {
        seq_cmp(
            sorted_scalars(root, l, canon),
            sorted_scalars(root, r, canon),
            leaf,
        )
    } else {
        Forest::of_root(root, l, canon, None).cmp(&Forest::of_root(root, r, canon, None), leaf)
    }
}

pub(crate) fn bag_cmp<F: Order, C: Order>(l: &Bag, r: &Bag, leaf: &F, canon: &C) -> Ordering {
    unordered_cmp(Kind::Bag, bag_items(l), bag_items(r), leaf, canon)
}

pub(crate) fn tuple_cmp<F: Order, C: Order>(l: &Tuple, r: &Tuple, leaf: &F, canon: &C) -> Ordering {
    unordered_cmp(Kind::Tuple, tuple_items(l), tuple_items(r), leaf, canon)
}

/// The canonical order of two lists, bags or tuples of kind `root`, given their items,
/// through a `Forest` each that lowers their variants once.
pub(crate) fn canonical_cmp<'v, I>(root: Kind, l: I, r: I) -> Ordering
where
    I: Iterator<Item = (&'v str, &'v Value)> + Clone,
{
    let (ll, rl) = (
        Lowered::of(l.clone().map(|(_, v)| v)),
        Lowered::of(r.clone().map(|(_, v)| v)),
    );
    let (lf, rf) = (
        Forest::of_root(root, shorten(l), &CanonicalOrder, Some(&ll)),
        Forest::of_root(root, shorten(r), &CanonicalOrder, Some(&rl)),
    );
    lf.cmp(&rf, &CanonicalOrder)
}

/// The canonical hash of a list, bag or tuple of kind `root`, given its items: its length,
/// then each item as `canonical::value_hash` hashes it.
pub(crate) fn canonical_hash<'v, H, I>(root: Kind, items: I, state: &mut H)
where
    H: Hasher,
    I: Iterator<Item = (&'v str, &'v Value)> + Clone,
{
    let lowered = Lowered::of(items.clone().map(|(_, v)| v));
    Forest::of_root(root, shorten(items), &CanonicalOrder, Some(&lowered)).canonical_hash(state);
}

/// The items, borrowed for a shorter lifetime: that of the [`Lowered`] next to them.
type Item<'v> = (&'v str, &'v Value);

fn shorten<'s, 'v: 's, I: Iterator<Item = Item<'v>>>(
    items: I,
) -> std::iter::Map<I, fn(Item<'v>) -> Item<'s>> {
    items.map(|(name, v)| (name, v))
}

/// `eqg` on two scalars (`NULL` equal to `NULL` and to `MISSING`, as `EqualityValue` has it),
/// as `Equal` exactly when they are `eqg`. It is only an equality test, not an order: use it
/// as `leaf`, never as `canon`, which `sort_by` needs to be a total order.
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
    use crate::{bag, canonical, list, tuple, DateTime};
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

    // The recursive canonical order and hash that `PartialEq` and `Hash` used before they went
    // through a `Forest` (`canonical.rs` as first merged), kept as the reference for them.

    fn ref_canon_sorted(items: &[&Value]) -> Vec<Value> {
        let mut items: Vec<Value> = items.iter().map(|v| (*v).clone()).collect();
        items.sort_by(ref_canon_cmp);
        items
    }

    fn ref_canon_pairs(t: &Tuple) -> Vec<(String, Value)> {
        let mut ps: Vec<_> = t.pairs().map(|(k, v)| (k.clone(), v.clone())).collect();
        ps.sort_by(|(lk, lv), (rk, rv)| lk.cmp(rk).then_with(|| ref_canon_cmp(lv, rv)));
        ps
    }

    fn ref_canon_cmp(a: &Value, b: &Value) -> Ordering {
        match (a, b) {
            (Value::List(l), Value::List(r)) => ref_seq(
                &l.iter().cloned().collect::<Vec<_>>(),
                &r.iter().cloned().collect::<Vec<_>>(),
                &ref_canon_cmp,
            ),
            (Value::Bag(l), Value::Bag(r)) => ref_seq(
                &ref_canon_sorted(&l.iter().collect::<Vec<_>>()),
                &ref_canon_sorted(&r.iter().collect::<Vec<_>>()),
                &ref_canon_cmp,
            ),
            (Value::Tuple(l), Value::Tuple(r)) => {
                ref_pair_seq(&ref_canon_pairs(l), &ref_canon_pairs(r), &ref_canon_cmp)
            }
            _ => canonical::value_cmp(a, b),
        }
    }

    /// The hash of a collection's items, as `List`, `Bag` and `Tuple` hash: the length, then
    /// each item (after its name, for a tuple).
    fn ref_items_hash<H: Hasher>(v: &Value, state: &mut H) {
        match v {
            Value::List(l) => {
                l.len().hash(state);
                l.iter().for_each(|x| ref_canon_hash(x, state));
            }
            Value::Bag(b) => {
                b.len().hash(state);
                ref_canon_sorted(&b.iter().collect::<Vec<_>>())
                    .iter()
                    .for_each(|x| ref_canon_hash(x, state));
            }
            Value::Tuple(t) => {
                t.len().hash(state);
                ref_canon_pairs(t).iter().for_each(|(k, x)| {
                    k.hash(state);
                    ref_canon_hash(x, state);
                });
            }
            _ => unreachable!(),
        }
    }

    fn ref_canon_hash<H: Hasher>(v: &Value, state: &mut H) {
        if is_scalar(v) {
            canonical::value_hash(v, state);
        } else {
            canonical::rank_of(v).hash(state);
            ref_items_hash(v, state);
        }
    }

    /// A top-level collection's hash: `Value`'s derived hash, the discriminant, then the items.
    fn ref_hash<H: Hasher>(v: &Value, state: &mut H) {
        if is_scalar(v) {
            v.hash(state);
        } else {
            std::mem::discriminant(v).hash(state);
            ref_items_hash(v, state);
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
            let kinds = if depth == 0 { 14 } else { 17 };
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
                11 => Value::from(0.1),
                12 => Value::from(dec!(0.1)),
                13 => Value::Integer((1 << 53) + 1),
                14 => {
                    let n = self.next(3);
                    Value::from(List::from(
                        (0..n).map(|_| self.value(depth - 1)).collect::<Vec<_>>(),
                    ))
                }
                15 => {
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

    /// FNV-1a over the bytes a value writes to its hasher, integers in little-endian order,
    /// so that the digest depends on neither std's hasher nor the platform.
    struct Fnv(u64);

    impl Hasher for Fnv {
        fn finish(&self) -> u64 {
            self.0
        }

        fn write(&mut self, bytes: &[u8]) {
            for b in bytes {
                self.0 = (self.0 ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
            }
        }

        fn write_u16(&mut self, i: u16) {
            self.write(&i.to_le_bytes());
        }

        fn write_u32(&mut self, i: u32) {
            self.write(&i.to_le_bytes());
        }

        fn write_u64(&mut self, i: u64) {
            self.write(&i.to_le_bytes());
        }

        fn write_u128(&mut self, i: u128) {
            self.write(&i.to_le_bytes());
        }

        fn write_usize(&mut self, i: usize) {
            self.write_u64(i as u64);
        }

        fn write_i16(&mut self, i: i16) {
            self.write(&i.to_le_bytes());
        }

        fn write_i32(&mut self, i: i32) {
            self.write(&i.to_le_bytes());
        }

        fn write_i64(&mut self, i: i64) {
            self.write(&i.to_le_bytes());
        }

        fn write_i128(&mut self, i: i128) {
            self.write(&i.to_le_bytes());
        }

        fn write_isize(&mut self, i: isize) {
            self.write_i64(i as i64);
        }
    }

    #[test]
    fn hashes_of_values_without_variants_are_pinned() {
        let mut g = Gen(11);
        let mut state = Fnv(0xcbf2_9ce4_8422_2325);
        for _ in 0..400 {
            g.value(3).hash(&mut state);
        }
        for v in [
            Value::from(bag![
                tuple![("a", list![1, 1e0])],
                bag![dec!(1.0), Value::Null]
            ]),
            Value::from(list![bag![0.1, dec!(0.1)], Value::Missing]),
            Value::from(tuple![
                ("b", bag![2, 1]),
                ("a", tuple![("x", list![f64::NAN])])
            ]),
        ] {
            v.hash(&mut state);
        }
        // The digest main gave before nested variants kept their own nodes. This guards only
        // against changing these hashes by accident: the library promises no hash output, so
        // update the digest when hashing changes on purpose.
        assert_eq!(state.finish(), 0x4ab9_302e_5639_df2c);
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
                if is_collection(a) && kind(a) == kind(b) {
                    let eq = ref_canon_cmp(a, b) == Ordering::Equal;
                    assert_eq!(a == b, eq, "== of {a:?} and {b:?}");
                }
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
    #[cfg_attr(
        target_family = "wasm",
        ignore = "needs a thread with a small stack; wasm32 has no threads"
    )]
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
