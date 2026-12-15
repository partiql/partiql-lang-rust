//! Structural equality, hashing and ordering of graphs.
//!
//! All three work on a canonical form: elements sorted by id, labels sorted by name, and each
//! edge with the sorted list of its ends. Payloads compare with [`value_cmp`], one total order,
//! so that `Eq`, `Hash` and `Ord` agree by construction.

use super::{EdgeDirection, GElem, Graph, SimpleGraph};
use crate::util::coerce_f64_to_decimal;
use crate::{DateTime, Value};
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

/// A number in canonical form. Every integer, every decimal, and every finite float with a
/// decimal form is an exact, normalized decimal, so `1`, `1.0` and `1.00` are equal. Other
/// floats (NaN, the infinities, magnitudes past the decimal range) stay floats.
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

fn num(v: &Value) -> Option<Num> {
    match v {
        Value::Integer(i) => Some(exact(Decimal::from(*i))),
        Value::Decimal(d) => Some(exact(**d)),
        Value::Real(f) => {
            let f = f.0;
            if f == 0.0 {
                Some(Num::Exact(Decimal::ZERO))
            } else if let Some(d) = coerce_f64_to_decimal(&f) {
                Some(exact(d))
            } else {
                Some(Num::Float(f))
            }
        }
        _ => None,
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

/// The order of kinds, as in `Value`'s ordering. `NULL` and `MISSING` are one kind.
fn rank(v: &Value) -> u8 {
    match v {
        Value::Null | Value::Missing => 0,
        Value::Boolean(_) => 1,
        Value::Integer(_) | Value::Real(_) | Value::Decimal(_) => 2,
        Value::DateTime(_) => 3,
        Value::String(_) => 4,
        Value::Blob(_) => 5,
        Value::List(_) => 6,
        Value::Tuple(_) => 7,
        Value::Bag(_) => 8,
        Value::Graph(_) => 9,
        Value::Variant(_) => 10,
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

fn sorted_pairs(t: &crate::Tuple) -> Vec<(&String, &Value)> {
    let mut ps: Vec<_> = t.pairs().collect();
    ps.sort_by(|(lk, lv), (rk, rv)| lk.cmp(rk).then_with(|| value_cmp(lv, rv)));
    ps
}

/// The payload order: `PartiQL`'s `eqg` with nulls equal and `NaN`s equal, made a total order.
/// It differs from `eqg` only where `eqg` is not transitive (an integer beyond 2^53 against a
/// float, which `eqg` rounds through `f64`). Bags and tuples compare as sorted multisets.
pub(crate) fn value_cmp(l: &Value, r: &Value) -> Ordering {
    match (l, r) {
        (Value::Boolean(a), Value::Boolean(b)) => a.cmp(b),
        (
            Value::Integer(_) | Value::Real(_) | Value::Decimal(_),
            Value::Integer(_) | Value::Real(_) | Value::Decimal(_),
        ) => match (num(l), num(r)) {
            (Some(a), Some(b)) => num_cmp(a, b),
            _ => Ordering::Equal,
        },
        (Value::DateTime(a), Value::DateTime(b)) => datetime_cmp(a, b),
        (Value::String(a), Value::String(b)) => a.cmp(b),
        (Value::Blob(a), Value::Blob(b)) => a.cmp(b),
        (Value::List(a), Value::List(b)) => seq_cmp(a.iter(), b.iter()),
        (Value::Bag(a), Value::Bag(b)) => {
            seq_cmp(sorted(a.iter()).into_iter(), sorted(b.iter()).into_iter())
        }
        (Value::Tuple(a), Value::Tuple(b)) => {
            let (a, b) = (sorted_pairs(a), sorted_pairs(b));
            for ((ak, av), (bk, bv)) in a.iter().zip(&b) {
                let ord = ak.cmp(bk).then_with(|| value_cmp(av, bv));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            a.len().cmp(&b.len())
        }
        (Value::Graph(a), Value::Graph(b)) => a.cmp(b),
        (Value::Variant(a), Value::Variant(b)) => a.cmp(b),
        _ => rank(l).cmp(&rank(r)),
    }
}

/// A hash that agrees with [`value_cmp`].
pub(crate) fn value_hash<H: Hasher>(v: &Value, state: &mut H) {
    rank(v).hash(state);
    match v {
        Value::Null | Value::Missing => {}
        Value::Boolean(b) => b.hash(state),
        Value::Integer(_) | Value::Real(_) | Value::Decimal(_) => {
            if let Some(n) = num(v) {
                num_hash(n, state);
            }
        }
        Value::DateTime(d) => d.hash(state),
        Value::String(s) => s.hash(state),
        Value::Blob(b) => b.hash(state),
        Value::List(l) => {
            l.len().hash(state);
            for x in l.iter() {
                value_hash(x, state);
            }
        }
        Value::Bag(b) => {
            b.len().hash(state);
            for x in sorted(b.iter()) {
                value_hash(x, state);
            }
        }
        Value::Tuple(t) => {
            let ps = sorted_pairs(t);
            ps.len().hash(state);
            for (k, x) in ps {
                k.hash(state);
                value_hash(x, state);
            }
        }
        Value::Graph(g) => g.hash(state),
        Value::Variant(x) => x.hash(state),
    }
}
