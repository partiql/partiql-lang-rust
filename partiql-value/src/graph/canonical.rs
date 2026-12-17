//! Structural equality, hashing and ordering of graphs.
//!
//! All three work on a canonical form: elements sorted by id, labels sorted by name, and each
//! edge with the sorted list of its ends. Payloads compare and hash with the crate's nested
//! value order, [`crate::canonical::value_cmp`] and [`crate::canonical::value_hash`], so that
//! `Eq`, `Hash` and `Ord` agree by construction. That order sorts each nested bag and tuple
//! once and walks deep values without recursion.
//!
//! [`super::GraphBuilder::build`] sorts the elements by id once and stores the result in the
//! graph as a [`CanonicalOrder`]. A comparison or hash checks in one pass that the stored order
//! still fits the graph, then reads labels, ends and payloads from the graph as it walks the
//! elements. Labels are a `HashSet` with no stored order, so this sorts an element's labels
//! when it reads them: a comparison reads them only when two ids tie, and a hash reads them
//! for each element. The order is a plain field, not a cache: a cache would need interior mutability,
//! and clippy's `mutable_key_type` would then flag every map keyed by `Value`.
//!
//! A graph whose public fields were edited after it was built can stop fitting its stored
//! order. Such a graph gets its canonical form built in full for each comparison and hash.

use super::{EdgeDirection, GEdgeId, GElem, GNodeId, Graph, SimpleGraph};
use crate::canonical::{value_cmp, value_hash};
use crate::Value;
use lasso::Key;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

#[cfg(test)]
thread_local! {
    /// How many times this thread sorted the elements of a graph, to build a stored order or
    /// a full canonical form.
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

/// The elements of a graph sorted by id, with where each edge's triple is. Built once by
/// [`super::GraphBuilder::build`].
#[derive(Debug, Default)]
pub(super) struct CanonicalOrder {
    /// Node indices, sorted by node id.
    nodes: Vec<usize>,
    /// Edge indices sorted by edge id, each with the direction of its triple and the
    /// triple's index in `g_dir` or `g_undir`.
    edges: Vec<(usize, EdgeDirection, usize)>,
}

impl CanonicalOrder {
    /// The order of a graph from [`super::GraphBuilder`]: unique ids, and one triple per edge.
    pub(super) fn new(g: &SimpleGraph) -> Self {
        count_sort();
        let mut nodes: Vec<usize> = (0..g.nodes.len()).collect();
        nodes.sort_unstable_by(|&a, &b| g.nodes[a].id.cmp(&g.nodes[b].id));

        let mut at = vec![None; g.edges.len()];
        let dir = (g.g_dir.iter().enumerate()).map(|t| (EdgeDirection::Directed, t));
        let undir = (g.g_undir.iter().enumerate()).map(|t| (EdgeDirection::Undirected, t));
        for (d, (p, (_, edge, _))) in dir.chain(undir) {
            if let Some(slot) = at.get_mut(edge.0) {
                *slot = Some((d, p));
            }
        }
        let mut edges: Vec<_> = at
            .into_iter()
            .enumerate()
            .filter_map(|(idx, at)| at.map(|(d, p)| (idx, d, p)))
            .collect();
        edges.sort_unstable_by(|a, b| g.edges[a.0].id.cmp(&g.edges[b.0].id));
        CanonicalOrder { nodes, edges }
    }

    /// Whether this order is still the canonical order of `g`: it covers every element, ids
    /// increase strictly along it, and each edge has exactly the one triple recorded for it.
    /// Linear in the size of the graph; it sorts nothing.
    fn fits(&self, g: &SimpleGraph) -> bool {
        let triples = g.g_dir.len() + g.g_undir.len();
        if self.nodes.len() != g.nodes.len()
            || self.edges.len() != g.edges.len()
            || triples != g.edges.len()
        {
            return false;
        }
        // Distinct in-range indices with strictly increasing ids are a sorted permutation.
        let node_ids = self
            .nodes
            .iter()
            .map(|&i| g.nodes.get(i).map(|n| n.id.as_str()));
        let edge_ids = self
            .edges
            .iter()
            .map(|&(i, _, _)| g.edges.get(i).map(|e| e.id.as_str()));
        if !increasing(node_ids) || !increasing(edge_ids) {
            return false;
        }
        // `triples` equals the edge count and each edge names a different triple, so these are
        // all the triples.
        self.edges
            .iter()
            .all(|&(idx, d, p)| matches!(triple(g, d, p), Some((_, e, _)) if e.0 == idx))
    }
}

/// Whether every id is present and each is greater than the one before.
fn increasing<'a>(mut ids: impl Iterator<Item = Option<&'a str>>) -> bool {
    let mut prev: Option<&str> = None;
    ids.all(|id| match (prev, id) {
        (_, None) => false,
        (Some(p), Some(id)) if p >= id => false,
        (_, id) => {
            prev = id;
            true
        }
    })
}

fn triple(
    g: &SimpleGraph,
    direction: EdgeDirection,
    pos: usize,
) -> Option<(GNodeId, GEdgeId, GNodeId)> {
    match direction {
        EdgeDirection::Directed => g.g_dir.get(pos).copied(),
        EdgeDirection::Undirected => g.g_undir.get(pos).copied(),
    }
}

/// A label of an element: its name, or for a key the graph's interner does not know (only
/// possible in a graph edited through its public fields), the raw key. Names sort first.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum LabelKey<'a> {
    Name(&'a str),
    Unknown(usize),
}

/// An endpoint of an edge: the node's id, or for a node index out of range, the index.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum NodeKey<'a> {
    Id(&'a str),
    Index(usize),
}

/// One end of an edge. For an undirected edge, `from` is the smaller endpoint.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct End<'a> {
    direction: EdgeDirection,
    from: NodeKey<'a>,
    to: NodeKey<'a>,
}

/// The labels of `e`, sorted.
fn labels<'a>(g: &'a SimpleGraph, e: &GElem) -> Vec<LabelKey<'a>> {
    let mut ls: Vec<_> = e
        .labels
        .0
        .iter()
        .map(|l| match g.labels.try_resolve(&l.0) {
            Some(name) => LabelKey::Name(name),
            None => LabelKey::Unknown(l.0.into_usize()),
        })
        .collect();
    ls.sort_unstable();
    ls
}

fn end(g: &SimpleGraph, direction: EdgeDirection, from: usize, to: usize) -> End<'_> {
    let node_key = |idx: usize| match g.nodes.get(idx) {
        Some(n) => NodeKey::Id(n.id.as_str()),
        None => NodeKey::Index(idx),
    };
    let (mut from, mut to) = (node_key(from), node_key(to));
    if direction == EdgeDirection::Undirected && to < from {
        std::mem::swap(&mut from, &mut to);
    }
    End {
        direction,
        from,
        to,
    }
}

/// A node or an edge in canonical form. `ends` is empty for a node; for an edge of a graph
/// from [`super::GraphBuilder`] it has exactly one entry.
#[derive(Debug)]
struct CanonElem<'a> {
    idx: usize,
    labels: Vec<LabelKey<'a>>,
    ends: Vec<End<'a>>,
}

/// The full canonical form of a graph that does not fit its stored order.
#[derive(Debug)]
struct Canonical<'a> {
    nodes: Vec<CanonElem<'a>>,
    edges: Vec<CanonElem<'a>>,
    /// Triples whose edge index is out of range (`(edge index, end)`), sorted.
    stray: Vec<(usize, End<'a>)>,
}

impl<'a> Canonical<'a> {
    fn build(g: &'a SimpleGraph) -> Self {
        count_sort();
        let (ends, stray) = g.edge_ends();
        let mut nodes: Vec<_> = g
            .nodes
            .iter()
            .enumerate()
            .map(|(idx, n)| CanonElem {
                idx,
                labels: labels(g, n),
                ends: vec![],
            })
            .collect();
        let mut edges: Vec<_> = g
            .edges
            .iter()
            .zip(ends)
            .enumerate()
            .map(|(idx, (e, es))| {
                let mut ends: Vec<_> = es.into_iter().map(|(d, f, t)| end(g, d, f, t)).collect();
                ends.sort_unstable();
                CanonElem {
                    idx,
                    labels: labels(g, e),
                    ends,
                }
            })
            .collect();
        let mut stray: Vec<_> = stray
            .into_iter()
            .map(|(e, d, f, t)| (e, end(g, d, f, t)))
            .collect();
        stray.sort_unstable();

        let cmp = |es: &'a [GElem]| {
            move |a: &CanonElem<'a>, b: &CanonElem<'a>| {
                parts_cmp(
                    (&es[a.idx], Labels::Sorted(&a.labels), &a.ends),
                    (&es[b.idx], Labels::Sorted(&b.labels), &b.ends),
                )
            }
        };
        nodes.sort_by(cmp(&g.nodes));
        edges.sort_by(cmp(&g.edges));
        Canonical {
            nodes,
            edges,
            stray,
        }
    }
}

/// One element as a comparison sees it: the element, its labels and its sorted ends.
type Parts<'e, 'a> = (&'a GElem, Labels<'e, 'a>, &'e [End<'a>]);

/// The labels of one element: already sorted, or still to be read from the graph and sorted.
#[derive(Clone, Copy)]
enum Labels<'e, 'a> {
    Sorted(&'e [LabelKey<'a>]),
    Of(&'a SimpleGraph),
}

impl<'e, 'a> Labels<'e, 'a> {
    /// The sorted labels of `e`.
    fn of(self, e: &GElem) -> Cow<'e, [LabelKey<'a>]> {
        match self {
            Labels::Sorted(ls) => Cow::Borrowed(ls),
            Labels::Of(g) => Cow::Owned(labels(g, e)),
        }
    }
}

/// A graph's canonical form: the stored order, or a full canonical form when the stored order
/// does not fit.
enum Form<'a> {
    Stored(&'a SimpleGraph),
    Built(&'a SimpleGraph, Canonical<'a>),
}

impl<'a> Form<'a> {
    fn of(g: &'a SimpleGraph) -> Self {
        if g.order.fits(g) {
            Form::Stored(g)
        } else {
            Form::Built(g, Canonical::build(g))
        }
    }

    /// Calls `f` with the `i`-th node in canonical order.
    fn node<R>(&self, i: usize, f: impl FnOnce(Parts<'_, 'a>) -> R) -> R {
        match self {
            Form::Stored(g) => {
                let n = &g.nodes[g.order.nodes[i]];
                f((n, Labels::Of(g), &[]))
            }
            Form::Built(g, c) => {
                let n = &c.nodes[i];
                f((&g.nodes[n.idx], Labels::Sorted(&n.labels), &n.ends))
            }
        }
    }

    /// Calls `f` with the `i`-th edge in canonical order.
    fn edge<R>(&self, i: usize, f: impl FnOnce(Parts<'_, 'a>) -> R) -> R {
        match self {
            Form::Stored(g) => {
                let (idx, d, p) = g.order.edges[i];
                let e = &g.edges[idx];
                // `fits` checked that the triple exists, so `one` is never `None`. The `None`
                // case is only a fallback that avoids a panic; it does not mean the edge has no ends.
                let one = triple(g, d, p).map(|(from, _, to)| end(g, d, from.0, to.0));
                f((e, Labels::Of(g), one.as_slice()))
            }
            Form::Built(g, c) => {
                let e = &c.edges[i];
                f((&g.edges[e.idx], Labels::Sorted(&e.labels), &e.ends))
            }
        }
    }

    fn stray(&self) -> &[(usize, End<'a>)] {
        match self {
            Form::Stored(_) => &[],
            Form::Built(_, c) => &c.stray,
        }
    }
}

/// Compares two elements: id, then labels, then ends, then payload.
fn parts_cmp((le, ll, lends): Parts<'_, '_>, (re, rl, rends): Parts<'_, '_>) -> Ordering {
    le.id
        .cmp(&re.id)
        .then_with(|| ll.of(le).as_ref().cmp(rl.of(re).as_ref()))
        .then_with(|| lends.cmp(rends))
        .then_with(|| payload_cmp(le.value.as_ref(), re.value.as_ref()))
}

fn parts_hash<H: Hasher>((e, labels, ends): Parts<'_, '_>, state: &mut H) {
    e.id.hash(state);
    labels.of(e).as_ref().hash(state);
    ends.hash(state);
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
    let (fa, fb) = (Form::of(a), Form::of(b));
    for i in 0..a.nodes.len() {
        let ord = fa.node(i, |l| fb.node(i, |r| parts_cmp(l, r)));
        if ord != Ordering::Equal {
            return ord;
        }
    }
    for i in 0..a.edges.len() {
        let ord = fa.edge(i, |l| fb.edge(i, |r| parts_cmp(l, r)));
        if ord != Ordering::Equal {
            return ord;
        }
    }
    fa.stray().cmp(fb.stray())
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
                let form = Form::of(g);
                g.nodes.len().hash(state);
                g.edges.len().hash(state);
                for i in 0..g.nodes.len() {
                    form.node(i, |n| parts_hash(n, state));
                }
                for i in 0..g.edges.len() {
                    form.edge(i, |e| parts_hash(e, state));
                }
                form.stray().hash(state);
            }
        }
    }
}
