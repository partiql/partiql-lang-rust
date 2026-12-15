//! Structural equality, hashing and ordering of graphs.
//!
//! All three work on a canonical form: elements sorted by id, labels sorted by name, and each
//! edge with the sorted list of its ends. Payloads compare with [`value_cmp`], one total order,
//! so that `Eq`, `Hash` and `Ord` agree by construction.
//!
//! Each comparison and hash rebuilds the canonical form. A cache would need interior
//! mutability, and clippy's `mutable_key_type` would then flag every map keyed by `Value`.

use super::{EdgeDirection, GElem, Graph, SimpleGraph};
use crate::util::coerce_f64_to_decimal;
use crate::{Bag, DateTime, List, Tuple, Value, Variant};
use lasso::Key;
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

/// A label of an element: its name, or for a key the graph's interner does not know (only
/// possible in a graph edited through its public fields), the raw key. Names sort first.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum LabelKey {
    Name(String),
    Unknown(usize),
}

/// An endpoint of an edge: the node's id, or for a node index out of range, the index.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum NodeKey {
    Id(String),
    Index(usize),
}

/// One end of an edge. For an undirected edge, `from` is the smaller endpoint.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct End {
    direction: EdgeDirection,
    from: NodeKey,
    to: NodeKey,
}

/// A node or an edge in canonical form. `ends` is empty for a node; for an edge of a graph
/// from [`super::GraphBuilder`] it has exactly one entry.
#[derive(Debug)]
struct CanonElem {
    idx: usize,
    labels: Vec<LabelKey>,
    ends: Vec<End>,
}

/// A graph in canonical form.
#[derive(Debug)]
struct Canonical {
    nodes: Vec<CanonElem>,
    edges: Vec<CanonElem>,
    /// Triples whose edge index is out of range (`(edge index, end)`), sorted.
    stray: Vec<(usize, End)>,
}

impl Canonical {
    fn build(g: &SimpleGraph) -> Self {
        let labels = |e: &GElem| {
            let mut ls: Vec<_> = e
                .labels
                .0
                .iter()
                .map(|l| match g.labels.try_resolve(&l.0) {
                    Some(name) => LabelKey::Name(name.to_string()),
                    None => LabelKey::Unknown(l.0.into_usize()),
                })
                .collect();
            ls.sort_unstable();
            ls
        };
        let node_key = |idx: usize| match g.nodes.get(idx) {
            Some(n) => NodeKey::Id(n.id.clone()),
            None => NodeKey::Index(idx),
        };
        let end = |direction: EdgeDirection, from: usize, to: usize| {
            let (mut from, mut to) = (node_key(from), node_key(to));
            if direction == EdgeDirection::Undirected && to < from {
                std::mem::swap(&mut from, &mut to);
            }
            End {
                direction,
                from,
                to,
            }
        };

        let (ends, stray) = g.edge_ends();
        let mut nodes: Vec<_> = g
            .nodes
            .iter()
            .enumerate()
            .map(|(idx, n)| CanonElem {
                idx,
                labels: labels(n),
                ends: vec![],
            })
            .collect();
        let mut edges: Vec<_> = g
            .edges
            .iter()
            .zip(ends)
            .enumerate()
            .map(|(idx, (e, es))| {
                let mut ends: Vec<_> = es.into_iter().map(|(d, f, t)| end(d, f, t)).collect();
                ends.sort_unstable();
                CanonElem {
                    idx,
                    labels: labels(e),
                    ends,
                }
            })
            .collect();
        let mut stray: Vec<_> = stray
            .into_iter()
            .map(|(e, d, f, t)| (e, end(d, f, t)))
            .collect();
        stray.sort_unstable();

        nodes.sort_by(|a, b| elem_cmp(&g.nodes, a, &g.nodes, b));
        edges.sort_by(|a, b| elem_cmp(&g.edges, a, &g.edges, b));
        Canonical {
            nodes,
            edges,
            stray,
        }
    }
}

impl SimpleGraph {
    /// The canonical form. It is built for each comparison rather than cached: a cache needs
    /// interior mutability, and clippy's `mutable_key_type` would then flag every map keyed
    /// by `Value`.
    fn canonical(&self) -> Canonical {
        Canonical::build(self)
    }
}

/// Compares two canonical elements: id, then labels, then ends, then payload.
fn elem_cmp(ls: &[GElem], l: &CanonElem, rs: &[GElem], r: &CanonElem) -> Ordering {
    let (le, re) = (&ls[l.idx], &rs[r.idx]);
    le.id
        .cmp(&re.id)
        .then_with(|| l.labels.cmp(&r.labels))
        .then_with(|| l.ends.cmp(&r.ends))
        .then_with(|| payload_cmp(le.value.as_ref(), re.value.as_ref()))
}

fn elem_hash<H: Hasher>(es: &[GElem], c: &CanonElem, state: &mut H) {
    let e = &es[c.idx];
    e.id.hash(state);
    c.labels.hash(state);
    c.ends.hash(state);
    match &e.value {
        None => 0u8.hash(state),
        Some(v) => {
            1u8.hash(state);
            value_hash(v, state);
        }
    }
}

/// An absent payload equals only another absent payload, and sorts first.
fn payload_cmp(l: Option<&Value>, r: Option<&Value>) -> Ordering {
    match (l, r) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(l), Some(r)) => value_cmp(l, r),
    }
}

fn simple_graph_cmp(a: &Rc<SimpleGraph>, b: &Rc<SimpleGraph>) -> Ordering {
    if Rc::ptr_eq(a, b) {
        return Ordering::Equal;
    }
    let ord = a
        .nodes
        .len()
        .cmp(&b.nodes.len())
        .then_with(|| a.edges.len().cmp(&b.edges.len()));
    if ord != Ordering::Equal {
        return ord;
    }
    let (ca, cb) = (a.canonical(), b.canonical());
    for (l, r) in ca.nodes.iter().zip(&cb.nodes) {
        let ord = elem_cmp(&a.nodes, l, &b.nodes, r);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    for (l, r) in ca.edges.iter().zip(&cb.edges) {
        let ord = elem_cmp(&a.edges, l, &b.edges, r);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    ca.stray.cmp(&cb.stray)
}

impl PartialEq for Graph {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Graph {}

impl PartialOrd for Graph {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Graph {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Graph::Simple(a), Graph::Simple(b)) => simple_graph_cmp(a, b),
        }
    }
}

impl Hash for Graph {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Graph::Simple(g) => {
                let c = g.canonical();
                g.nodes.len().hash(state);
                g.edges.len().hash(state);
                for n in &c.nodes {
                    elem_hash(&g.nodes, n, state);
                }
                for e in &c.edges {
                    elem_hash(&g.edges, e, state);
                }
                c.stray.hash(state);
            }
        }
    }
}

/// A number in canonical form. An integer, a decimal, and a finite float whose decimal form
/// converts back to the same float are an exact, normalized decimal, so `1`, `1.0` and `1.00`
/// are equal. Other floats stay floats: NaN, the infinities, magnitudes past the decimal range,
/// and floats that have no exact decimal form here (`1e-30`, which would round to `0`, or
/// `1.0` plus one ulp, which would round to `1`).
#[derive(Clone, Copy)]
enum Num {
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

fn real(f: f64) -> Num {
    match coerce_f64_to_decimal(&f) {
        Some(d) if d.to_f64() == Some(f) => exact(d),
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

/// A decimal against a float that has no exact decimal form; never `Equal`. Rounding is
/// monotonic, so when the decimal's nearest float differs from `f` that difference is exact.
/// When it is `f` itself, the decimal sorts first. This is the order of the key
/// `(nearest float, 0 for a decimal or 1 for a float, value)`, so it is total.
fn exact_float_cmp(d: Decimal, f: f64) -> Ordering {
    if f.is_nan() {
        return Ordering::Greater;
    }
    match d.to_f64().map(|d| float_cmp(d, f)) {
        Some(Ordering::Equal) | None => Ordering::Less,
        Some(ord) => ord,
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

/// A payload as the canonical order sees it. Every number becomes a [`Num`].
enum View<'a> {
    Null,
    Missing,
    Boolean(bool),
    Num(Num),
    DateTime(&'a DateTime),
    String(&'a str),
    Blob(&'a [u8]),
    List(&'a List),
    Tuple(&'a Tuple),
    Bag(&'a Bag),
    Graph(&'a Graph),
    Variant(&'a Variant),
}

impl<'a> View<'a> {
    fn of(v: &'a Value) -> Self {
        match v {
            Value::Null => View::Null,
            Value::Missing => View::Missing,
            Value::Boolean(b) => View::Boolean(*b),
            Value::Integer(i) => View::Num(exact(Decimal::from(*i))),
            Value::Decimal(d) => View::Num(exact(**d)),
            Value::Real(f) => View::Num(real(f.0)),
            Value::DateTime(d) => View::DateTime(d),
            Value::String(s) => View::String(s),
            Value::Blob(b) => View::Blob(b),
            Value::List(l) => View::List(l),
            Value::Tuple(t) => View::Tuple(t),
            Value::Bag(b) => View::Bag(b),
            Value::Graph(g) => View::Graph(g),
            Value::Variant(x) => View::Variant(x),
        }
    }

    /// The order of kinds, as in `Value`'s ordering. `NULL` and `MISSING` are two kinds, so a
    /// graph keeps them apart at every depth.
    fn rank(&self) -> u8 {
        match self {
            View::Null => 0,
            View::Missing => 1,
            View::Boolean(_) => 2,
            View::Num(_) => 3,
            View::DateTime(_) => 4,
            View::String(_) => 5,
            View::Blob(_) => 6,
            View::List(_) => 7,
            View::Tuple(_) => 8,
            View::Bag(_) => 9,
            View::Graph(_) => 10,
            View::Variant(_) => 11,
        }
    }
}

/// `DateTime`'s ordering puts times with different offsets but the same instant together;
/// break the tie by offset, so that `Equal` means `==` (and so equal hashes).
fn datetime_cmp(l: &DateTime, r: &DateTime) -> Ordering {
    l.cmp(r).then_with(|| match (l, r) {
        (DateTime::TimeWithTz(_, lo), DateTime::TimeWithTz(_, ro)) => lo.cmp(ro),
        _ => Ordering::Equal,
    })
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

fn sorted<'a>(vs: impl Iterator<Item = &'a Value>) -> Vec<&'a Value> {
    let mut vs: Vec<_> = vs.collect();
    vs.sort_by(|a, b| value_cmp(a, b));
    vs
}

fn sorted_pairs(t: &Tuple) -> Vec<(&String, &Value)> {
    let mut ps: Vec<_> = t.pairs().collect();
    ps.sort_by(|(lk, lv), (rk, rv)| lk.cmp(rk).then_with(|| value_cmp(lv, rv)));
    ps
}

/// The payload order, a total order. It is `PartiQL`'s `eqg` with `NaN`s equal, except that
/// `NULL` and `MISSING` stay apart at every depth, numbers compare by exact value (an integer
/// past 2^53 does not equal the float it rounds to, and `1e-30` does not equal `0`), and bags
/// and tuples compare as sorted multisets.
fn value_cmp(l: &Value, r: &Value) -> Ordering {
    let (lv, rv) = (View::of(l), View::of(r));
    match (&lv, &rv) {
        (View::Boolean(a), View::Boolean(b)) => a.cmp(b),
        (View::Num(a), View::Num(b)) => num_cmp(*a, *b),
        (View::DateTime(a), View::DateTime(b)) => datetime_cmp(a, b),
        (View::String(a), View::String(b)) => a.cmp(b),
        (View::Blob(a), View::Blob(b)) => a.cmp(b),
        (View::List(a), View::List(b)) => seq_cmp(a.iter(), b.iter()),
        (View::Bag(a), View::Bag(b)) => {
            seq_cmp(sorted(a.iter()).into_iter(), sorted(b.iter()).into_iter())
        }
        (View::Tuple(a), View::Tuple(b)) => {
            let (a, b) = (sorted_pairs(a), sorted_pairs(b));
            for ((ak, av), (bk, bv)) in a.iter().zip(&b) {
                let ord = ak.cmp(bk).then_with(|| value_cmp(av, bv));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            a.len().cmp(&b.len())
        }
        (View::Graph(a), View::Graph(b)) => a.cmp(b),
        (View::Variant(a), View::Variant(b)) => a.cmp(b),
        _ => lv.rank().cmp(&rv.rank()),
    }
}

/// A hash that agrees with [`value_cmp`].
fn value_hash<H: Hasher>(v: &Value, state: &mut H) {
    let view = View::of(v);
    view.rank().hash(state);
    match view {
        View::Null | View::Missing => {}
        View::Boolean(b) => b.hash(state),
        View::Num(n) => num_hash(n, state),
        View::DateTime(d) => d.hash(state),
        View::String(s) => s.hash(state),
        View::Blob(b) => b.hash(state),
        View::List(l) => {
            l.len().hash(state);
            for x in l.iter() {
                value_hash(x, state);
            }
        }
        View::Bag(b) => {
            b.len().hash(state);
            for x in sorted(b.iter()) {
                value_hash(x, state);
            }
        }
        View::Tuple(t) => {
            let ps = sorted_pairs(t);
            ps.len().hash(state);
            for (k, x) in ps {
                k.hash(state);
                value_hash(x, state);
            }
        }
        View::Graph(g) => g.hash(state),
        View::Variant(x) => x.hash(state),
    }
}
