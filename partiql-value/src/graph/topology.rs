//! The topology of a graph: everything but its payloads.

use super::canonical::CanonicalOrder;
use super::tally::LabelTally;
use super::{EdgeEnds, GEdgeId, GElemRef, GLabelId, GNodeId, GraphBuildError, GraphIndex};
use std::fmt::{Debug, Formatter};
use std::sync::OnceLock;

/// A graph's ids, labels, edge ends, adjacency index and canonical order, without its payloads.
///
/// [`super::GraphBuilder`] or [`super::TopologyBuilder`] builds it once per graph value, and it never changes, so the index
/// and the order are never built again. The index is built with the value by design, not on
/// first use: every size check then fails when the graph is built, and a read of the index is a
/// plain field. The order has no size of its own to check, and only comparisons and hashes of
/// graphs read it, so the first of them sorts it. It holds no payloads, so it is `Send + Sync`
/// whatever payloads a graph has.
///
/// Elements are numbered from 0, nodes and edges apart, in the order they were added.
/// Element ids are kept in one buffer, and labels in one table sorted by name.
pub struct GraphTopology {
    nodes: u32,
    /// Every element's id, the nodes and then the edges, one after another.
    ids: Box<str>,
    /// `ids[id_offsets[i]..id_offsets[i + 1]]` is the id of element position `i`.
    id_offsets: Box<[u32]>,
    /// The label names, sorted, one after another. A [`GLabelId`] is a position in this list.
    label_names: Box<str>,
    /// `label_names[label_offsets[l]..label_offsets[l + 1]]` is the name of label `l`.
    label_offsets: Box<[u32]>,
    /// `elem_labels[elem_label_offsets[i]..elem_label_offsets[i + 1]]` are the labels of
    /// element position `i`, sorted and distinct.
    elem_label_offsets: Box<[u32]>,
    elem_labels: Box<[GLabelId]>,
    /// `label_nodes[label_node_offsets[l]..label_node_offsets[l + 1]]` are the nodes that have
    /// label `l`, in order.
    label_node_offsets: Box<[u32]>,
    label_nodes: Box<[GNodeId]>,
    /// The ends of each edge, by edge position.
    ends: Box<[EdgeEnds]>,
    index: GraphIndex,
    order: OnceLock<CanonicalOrder>,
    tally: LabelTally,
}

const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<GraphTopology>();
};

/// A `u32` offset into an array whose length the builder checked against `u32::MAX`.
fn offset(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The nodes of each of `labels` labels, by a counting sort of the nodes' labels: the offsets of
/// each label's nodes, and the nodes. `offsets` are those of the nodes in `elem_labels`.
fn nodes_by_label(
    labels: usize,
    offsets: &[u32],
    elem_labels: &[GLabelId],
) -> (Box<[u32]>, Box<[GNodeId]>) {
    let of_nodes = &elem_labels[..offsets.last().map_or(0, |end| *end as usize)];
    let mut starts = vec![0u32; labels + 1];
    for label in of_nodes {
        starts[label.index() + 1] += 1;
    }
    for l in 0..labels {
        starts[l + 1] += starts[l];
    }
    let mut next = starts.clone();
    let mut nodes = vec![GNodeId(0); of_nodes.len()];
    for (node, ends) in offsets.windows(2).enumerate() {
        for label in &of_nodes[ends[0] as usize..ends[1] as usize] {
            let at = &mut next[label.index()];
            nodes[*at as usize] = GNodeId(offset(node));
            *at += 1;
        }
    }
    (starts.into_boxed_slice(), nodes.into_boxed_slice())
}

/// The arrays of a [`GraphTopology`] that hold its elements, as its fields of the same names say.
pub(super) struct Elements {
    pub(super) ids: String,
    pub(super) id_offsets: Vec<u32>,
    pub(super) elem_label_offsets: Vec<u32>,
    pub(super) elem_labels: Vec<GLabelId>,
    pub(super) ends: Vec<EdgeEnds>,
}

impl GraphTopology {
    /// Builds the topology of elements given as `(id, labels)`, the nodes and then the edges,
    /// where the last `ends.len()` are the edges. The caller has checked ids, endpoints and
    /// every other count against `limit`, which is at most `u32::MAX`.
    pub(super) fn build(
        elems: Vec<(String, Vec<String>)>,
        ends: Vec<EdgeEnds>,
        limit: u64,
    ) -> Result<GraphTopology, GraphBuildError> {
        let mut names: Vec<&str> = elems
            .iter()
            .flat_map(|(_, labels)| labels.iter().map(String::as_str))
            .collect();
        names.sort_unstable();
        names.dedup();

        let mut elem_label_offsets = Vec::with_capacity(elems.len() + 1);
        let mut elem_labels = Vec::with_capacity(elems.iter().map(|(_, l)| l.len()).sum());
        elem_label_offsets.push(0);
        let mut ids = String::with_capacity(elems.iter().map(|(id, _)| id.len()).sum());
        let mut id_offsets = Vec::with_capacity(elems.len() + 1);
        id_offsets.push(0);
        for (id, labels) in &elems {
            ids.push_str(id);
            id_offsets.push(offset(ids.len()));
            let start = elem_labels.len();
            for label in labels {
                // Every label is in `names`.
                if let Ok(pos) = names.binary_search(&label.as_str()) {
                    elem_labels.push(GLabelId(offset(pos)));
                }
            }
            elem_labels[start..].sort_unstable();
            let mut kept = start;
            for i in start..elem_labels.len() {
                if kept == start || elem_labels[kept - 1] != elem_labels[i] {
                    elem_labels[kept] = elem_labels[i];
                    kept += 1;
                }
            }
            elem_labels.truncate(kept);
            elem_label_offsets.push(offset(elem_labels.len()));
        }
        let names: Vec<String> = names.into_iter().map(String::from).collect();
        // Freed before the index is built, which takes more memory
        drop(elems);
        let elements = Elements {
            ids,
            id_offsets,
            elem_label_offsets,
            elem_labels,
            ends,
        };
        Self::assemble(&names, elements, limit)
    }

    /// The topology of `elements`, whose labels are positions in `names`, which is sorted and
    /// distinct. The caller has checked the ends and every count but the bytes of `names`
    /// against `limit`, which is at most `u32::MAX`.
    pub(super) fn assemble(
        names: &[String],
        elements: Elements,
        limit: u64,
    ) -> Result<GraphTopology, GraphBuildError> {
        let Elements {
            ids,
            id_offsets,
            elem_label_offsets,
            elem_labels,
            ends,
        } = elements;
        let nodes = id_offsets.len() - 1 - ends.len();
        let name_bytes = names
            .iter()
            .fold(0usize, |sum, n| sum.saturating_add(n.len()));
        if u64::try_from(name_bytes).map_or(true, |n| n > limit) {
            return Err(GraphBuildError::TooLarge {
                what: "bytes of label names",
                limit,
            });
        }
        let mut label_names = String::with_capacity(name_bytes);
        let mut label_offsets = Vec::with_capacity(names.len() + 1);
        label_offsets.push(0);
        for name in names {
            label_names.push_str(name);
            label_offsets.push(offset(label_names.len()));
        }
        let (label_node_offsets, label_nodes) =
            nodes_by_label(names.len(), &elem_label_offsets[..=nodes], &elem_labels);

        let mut topology = GraphTopology {
            nodes: offset(nodes),
            ids: ids.into_boxed_str(),
            id_offsets: id_offsets.into_boxed_slice(),
            label_names: label_names.into_boxed_str(),
            label_offsets: label_offsets.into_boxed_slice(),
            elem_label_offsets: elem_label_offsets.into_boxed_slice(),
            elem_labels: elem_labels.into_boxed_slice(),
            label_node_offsets,
            label_nodes,
            ends: ends.into_boxed_slice(),
            index: GraphIndex::empty(),
            order: OnceLock::new(),
            tally: LabelTally::default(),
        };
        topology.index = GraphIndex::build(&topology);
        topology.tally = LabelTally::build(&topology);
        Ok(topology)
    }

    /// The number of nodes.
    pub fn node_count(&self) -> usize {
        self.nodes as usize
    }

    /// The number of edges.
    pub fn edge_count(&self) -> usize {
        self.ends.len()
    }

    /// The nodes, in order.
    pub fn nodes(&self) -> impl ExactSizeIterator<Item = GNodeId> + DoubleEndedIterator {
        (0..self.nodes).map(GNodeId)
    }

    /// The edges, in order.
    pub fn edges(&self) -> impl ExactSizeIterator<Item = GEdgeId> + DoubleEndedIterator {
        (0..offset(self.ends.len())).map(GEdgeId)
    }

    /// The position of `elem` among all elements, nodes first, or `None` for an element the
    /// graph does not have.
    pub(crate) fn position(&self, elem: GElemRef) -> Option<usize> {
        match elem {
            GElemRef::Node(n) => (n.0 < self.nodes).then(|| n.index()),
            GElemRef::Edge(e) => {
                (e.index() < self.ends.len()).then(|| self.node_count() + e.index())
            }
        }
    }

    /// The id the caller gave `elem`, or `None` for an element the graph does not have.
    pub fn id(&self, elem: GElemRef) -> Option<&str> {
        let i = self.position(elem)?;
        let (start, end) = (*self.id_offsets.get(i)?, *self.id_offsets.get(i + 1)?);
        self.ids.get(start as usize..end as usize)
    }

    /// The labels of `elem`, sorted by name, so in id order. Empty for an element the graph
    /// does not have.
    pub fn labels(&self, elem: GElemRef) -> &[GLabelId] {
        let range = self.position(elem).and_then(|i| {
            let start = *self.elem_label_offsets.get(i)?;
            let end = *self.elem_label_offsets.get(i + 1)?;
            Some(start as usize..end as usize)
        });
        range
            .and_then(|r| self.elem_labels.get(r))
            .unwrap_or_default()
    }

    /// The label names of `elem`, sorted.
    pub fn label_names(&self, elem: GElemRef) -> impl Iterator<Item = &str> + '_ {
        self.labels(elem)
            .iter()
            .map(|l| self.label_name(*l).unwrap_or_default())
    }

    /// Whether `elem` has `label`.
    pub fn has_label(&self, elem: GElemRef, label: GLabelId) -> bool {
        self.labels(elem).binary_search(&label).is_ok()
    }

    /// The number of distinct labels in the graph.
    pub fn label_count(&self) -> usize {
        self.label_offsets.len().saturating_sub(1)
    }

    /// The name of `label`, or `None` for a label of another graph past this graph's table.
    pub fn label_name(&self, label: GLabelId) -> Option<&str> {
        let start = *self.label_offsets.get(label.index())?;
        let end = *self.label_offsets.get(label.index() + 1)?;
        self.label_names.get(start as usize..end as usize)
    }

    /// The label named `name`, if any element of the graph has it. Labels compare exactly.
    pub fn label_id(&self, name: &str) -> Option<GLabelId> {
        let (mut lo, mut hi) = (0, self.label_count());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.label_name(GLabelId(offset(mid)))?.cmp(name) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(GLabelId(offset(mid))),
            }
        }
        None
    }

    /// The nodes that have `label`, in order. Empty for a label that no node has.
    pub fn labeled_nodes(&self, label: GLabelId) -> &[GNodeId] {
        let l = label.index();
        let range = || {
            let start = *self.label_node_offsets.get(l)?;
            let end = *self.label_node_offsets.get(l + 1)?;
            self.label_nodes.get(start as usize..end as usize)
        };
        range().unwrap_or_default()
    }

    /// The ends of `edge`, or `None` for an edge the graph does not have.
    pub fn ends(&self, edge: GEdgeId) -> Option<EdgeEnds> {
        self.ends.get(edge.index()).copied()
    }

    /// The ends of every edge, in order.
    pub(super) fn all_ends(&self) -> &[EdgeEnds] {
        &self.ends
    }

    /// The adjacency index, built with the topology.
    pub fn index(&self) -> &GraphIndex {
        &self.index
    }

    /// The number of elements with each list of labels, built with the topology.
    pub(super) fn tally(&self) -> &LabelTally {
        &self.tally
    }

    /// The canonical order, sorted by the first read of it.
    pub(super) fn order(&self) -> &CanonicalOrder {
        self.order.get_or_init(|| CanonicalOrder::new(self))
    }

    /// The heap memory it holds, in bytes, without what the allocator adds (EXPERIMENTAL). The
    /// canonical order counts before it is sorted too, so this never changes.
    pub fn heap_bytes(&self) -> usize {
        size_of_val(&*self.ids)
            + size_of_val(&*self.id_offsets)
            + size_of_val(&*self.label_names)
            + size_of_val(&*self.label_offsets)
            + size_of_val(&*self.elem_label_offsets)
            + size_of_val(&*self.elem_labels)
            + size_of_val(&*self.label_node_offsets)
            + size_of_val(&*self.label_nodes)
            + size_of_val(&*self.ends)
            + self.index.heap_bytes()
            + CanonicalOrder::heap_bytes(self)
            + self.tally.heap_bytes()
    }
}

impl Debug for GraphTopology {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphTopology")
            .field("nodes", &self.node_count())
            .field("edges", &self.edge_count())
            .field("labels", &self.label_count())
            .finish_non_exhaustive()
    }
}
