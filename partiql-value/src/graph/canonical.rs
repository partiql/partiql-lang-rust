//! Structural equality, hashing and ordering of graphs.
//!
//! All three work on a canonical form: elements sorted by id, labels sorted by name, and each
//! edge with the sorted list of its ends. Payloads compare and hash with the crate's nested
//! value order, [`crate::canonical::value_cmp`] and [`crate::canonical::value_hash`], so that
//! `Eq`, `Hash` and `Ord` agree by construction. That order sorts each nested bag and tuple
//! once and walks deep values without recursion.
//!
//! Each comparison and hash rebuilds the canonical form. A cache would need interior
//! mutability, and clippy's `mutable_key_type` would then flag every map keyed by `Value`.

use super::{EdgeDirection, GElem, Graph, SimpleGraph};
use crate::canonical::{value_cmp, value_hash};
use crate::Value;
use lasso::Key;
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
