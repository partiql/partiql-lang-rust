//! Structural equality, hashing and ordering of graphs.
//!
//! All three work on a canonical form: elements sorted by id, labels sorted by name, and each
//! edge with its ends. Payloads compare and hash through [`GraphPayload`]; for `Value` that is
//! the crate's nested value order, [`crate::canonical::value_cmp`] and
//! [`crate::canonical::value_hash`], so that `Eq`, `Hash` and `Ord` agree by construction.
//!
//! The first comparison or hash of a graph sorts its elements by id and keeps the result in the
//! topology as a [`CanonicalOrder`]. A graph never changes after it is built, so later ones read
//! that order and never sort elements again. The label table is sorted by name, so an
//! element's labels, kept sorted by id, are already sorted by name.

use super::{EdgeDirection, GEdgeId, GElemRef, GNodeId, Graph, GraphTopology};
use crate::BindingsName;
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::OnceLock;

#[cfg(test)]
thread_local! {
    /// How many times this thread sorted the elements of a graph to build its order.
    static SORTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many times this thread sorted the elements of a graph.
#[cfg(test)]
pub(super) fn sorts() -> usize {
    SORTS.with(std::cell::Cell::get)
}

fn count_sort() {
    #[cfg(test)]
    SORTS.with(|s| s.set(s.get() + 1));
}

/// A payload of a graph element: what graph equality, hashing and ordering need from it, and
/// what `PROPERTY_EXISTS` reads.
///
/// `payload_cmp` must be a total order, and `payload_hash` must agree with it: payloads that
/// compare equal hash equally.
pub trait GraphPayload {
    /// Compares two payloads.
    fn payload_cmp(&self, other: &Self) -> Ordering;
    /// Hashes a payload, in agreement with [`Self::payload_cmp`].
    fn payload_hash<H: Hasher>(&self, state: &mut H);
    /// Whether the payload is a struct with an attribute `name`, whatever its value.
    fn has_field(&self, name: &BindingsName<'_>) -> bool;
}

/// The elements of a graph sorted by id. [`LazyOrder`] builds it once.
#[derive(Debug)]
pub(super) struct CanonicalOrder {
    /// Node positions, sorted by node id.
    nodes: Box<[u32]>,
    /// Edge positions, sorted by edge id.
    edges: Box<[u32]>,
}

impl CanonicalOrder {
    /// The order of `t`, whose ids are unique.
    pub(super) fn new(t: &GraphTopology) -> Self {
        count_sort();
        let id = |e: GElemRef| t.id(e).unwrap_or_default();
        let mut nodes: Vec<GNodeId> = t.nodes().collect();
        nodes.sort_unstable_by(|a, b| id(GElemRef::Node(*a)).cmp(id(GElemRef::Node(*b))));
        let mut edges: Vec<GEdgeId> = t.edges().collect();
        edges.sort_unstable_by(|a, b| id(GElemRef::Edge(*a)).cmp(id(GElemRef::Edge(*b))));
        CanonicalOrder {
            nodes: nodes.into_iter().map(|n| n.0).collect(),
            edges: edges.into_iter().map(|e| e.0).collect(),
        }
    }

    /// The heap memory it holds.
    #[cfg(test)]
    pub(super) fn size(&self) -> usize {
        size_of_val(&*self.nodes) + size_of_val(&*self.edges)
    }

    /// The heap memory that the order of `t` holds, once it is built.
    pub(super) fn heap_bytes(t: &GraphTopology) -> usize {
        (t.node_count() + t.edge_count()) * size_of::<u32>()
    }
}

/// A graph's [`CanonicalOrder`], sorted by the first read of it. The order depends only on ids,
/// which never change, so it does not make a graph's equality or hash change.
#[derive(Debug, Default)]
pub(super) struct LazyOrder(OnceLock<CanonicalOrder>);

impl LazyOrder {
    /// The order of `t`, the topology that this belongs to.
    pub(super) fn get(&self, t: &GraphTopology) -> &CanonicalOrder {
        self.0.get_or_init(|| CanonicalOrder::new(t))
    }
}

/// One end of an edge, by node ids. For an undirected edge, `from` is the smaller endpoint.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct End<'a> {
    direction: EdgeDirection,
    from: &'a str,
    to: &'a str,
}

fn end(t: &GraphTopology, edge: GEdgeId) -> Option<End<'_>> {
    let ends = t.ends(edge)?;
    let id = |n: GNodeId| t.id(GElemRef::Node(n)).unwrap_or_default();
    let (mut from, mut to) = (id(ends.from), id(ends.to));
    if ends.direction == EdgeDirection::Undirected && to < from {
        std::mem::swap(&mut from, &mut to);
    }
    Some(End {
        direction: ends.direction,
        from,
        to,
    })
}

/// One graph as a comparison sees it.
struct Side<'a, P> {
    t: &'a GraphTopology,
    order: &'a CanonicalOrder,
    payloads: &'a [Option<P>],
}

impl<P> Clone for Side<'_, P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<P> Copy for Side<'_, P> {}

impl<'a, P> Side<'a, P> {
    fn new(t: &'a GraphTopology, payloads: &'a [Option<P>]) -> Self {
        let order = t.order();
        Side { t, order, payloads }
    }

    /// The `i`-th node in canonical order.
    fn node(&self, i: usize) -> GElemRef {
        GElemRef::Node(GNodeId(self.order.nodes[i]))
    }

    /// The `i`-th edge in canonical order.
    fn edge(&self, i: usize) -> GElemRef {
        GElemRef::Edge(GEdgeId(self.order.edges[i]))
    }

    fn payload(&self, e: GElemRef) -> Option<&'a P> {
        let i = self.t.position(e)?;
        self.payloads.get(i)?.as_ref()
    }

    fn end(&self, e: GElemRef) -> Option<End<'a>> {
        match e {
            GElemRef::Edge(edge) => end(self.t, edge),
            GElemRef::Node(_) => None,
        }
    }
}

/// Compares two elements: id, then labels, then ends, then payload.
fn elem_cmp<P: GraphPayload>(
    a: Side<'_, P>,
    ae: GElemRef,
    b: Side<'_, P>,
    be: GElemRef,
) -> Ordering {
    a.t.id(ae)
        .cmp(&b.t.id(be))
        .then_with(|| a.t.label_names(ae).cmp(b.t.label_names(be)))
        .then_with(|| a.end(ae).cmp(&b.end(be)))
        .then_with(|| payload_cmp(a.payload(ae), b.payload(be)))
}

fn elem_hash<P: GraphPayload, H: Hasher>(s: Side<'_, P>, e: GElemRef, state: &mut H) {
    s.t.id(e).unwrap_or_default().hash(state);
    let labels = s.t.labels(e);
    labels.len().hash(state);
    for name in s.t.label_names(e) {
        name.hash(state);
    }
    s.end(e).hash(state);
    match s.payload(e) {
        None => 0u8.hash(state),
        Some(v) => {
            1u8.hash(state);
            v.payload_hash(state);
        }
    }
}

/// An absent payload equals only another absent payload, and sorts first.
fn payload_cmp<P: GraphPayload>(l: Option<&P>, r: Option<&P>) -> Ordering {
    match (l, r) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(l), Some(r)) => l.payload_cmp(r),
    }
}

impl GraphTopology {
    /// Compares the graph of this topology and `payloads` with the graph of `other` and
    /// `other_payloads`, by the rules of [`super::SimpleGraph`]. Payloads are in element
    /// order, the nodes and then the edges; a missing one reads as absent.
    pub fn cmp_with_payloads<P: GraphPayload>(
        &self,
        payloads: &[Option<P>],
        other: &GraphTopology,
        other_payloads: &[Option<P>],
    ) -> Ordering {
        let ord = (self.node_count().cmp(&other.node_count()))
            .then_with(|| self.edge_count().cmp(&other.edge_count()));
        if ord != Ordering::Equal {
            return ord;
        }
        let (a, b) = (Side::new(self, payloads), Side::new(other, other_payloads));
        for i in 0..self.node_count() {
            let ord = elem_cmp(a, a.node(i), b, b.node(i));
            if ord != Ordering::Equal {
                return ord;
            }
        }
        for i in 0..self.edge_count() {
            let ord = elem_cmp(a, a.edge(i), b, b.edge(i));
            if ord != Ordering::Equal {
                return ord;
            }
        }
        Ordering::Equal
    }

    /// Hashes the graph of this topology and `payloads`, in agreement with
    /// [`Self::cmp_with_payloads`].
    pub fn hash_with_payloads<P: GraphPayload, H: Hasher>(
        &self,
        payloads: &[Option<P>],
        state: &mut H,
    ) {
        let s = Side::new(self, payloads);
        self.node_count().hash(state);
        self.edge_count().hash(state);
        for i in 0..self.node_count() {
            elem_hash(s, s.node(i), state);
        }
        for i in 0..self.edge_count() {
            elem_hash(s, s.edge(i), state);
        }
    }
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
            (Graph::Simple(a), Graph::Simple(b)) => {
                if Rc::ptr_eq(a, b) {
                    return Ordering::Equal;
                }
                a.topology()
                    .cmp_with_payloads(a.payloads(), b.topology(), b.payloads())
            }
            (Graph::Store(a), Graph::Store(b)) => a.cmp(b),
            (Graph::Simple(_), Graph::Store(_)) => Ordering::Less,
            (Graph::Store(_), Graph::Simple(_)) => Ordering::Greater,
        }
    }
}

impl Hash for Graph {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Graph::Simple(g) => g.topology().hash_with_payloads(g.payloads(), state),
            Graph::Store(store) => store.hash(state),
        }
    }
}
