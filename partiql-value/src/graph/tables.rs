//! Building a topology from tables of elements.

use super::index;
use super::topology::{offset, Elements};
use super::{
    EdgeDirection, EdgeEnds, GEdgeId, GElemRef, GLabelId, GNodeId, GraphBuildError, GraphTopology,
};
use std::ops::Range;
use std::sync::Arc;

/// The elements that follow one call of [`TopologyBuilder::table`].
#[derive(Debug, Default)]
struct Table {
    /// Sorted and distinct.
    labels: Vec<String>,
    /// The position after its last element, among all elements.
    end: usize,
}

/// The ids of elements, one after another in one buffer (EXPERIMENTAL). A thread can collect the
/// ids of a part of a table, for [`TopologyBuilder::nodes`] or [`TopologyBuilder::edges`].
#[derive(Debug, Default, Clone)]
pub struct ElementIds {
    text: String,
    /// Where each id ends in `text`.
    ends: Vec<usize>,
}

impl ElementIds {
    /// No ids.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `id`.
    pub fn push(&mut self, id: &str) {
        self.text.push_str(id);
        self.ends.push(self.text.len());
    }

    /// Every id, in order.
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        let mut start = 0;
        self.ends.iter().map(move |end| {
            let id = &self.text[start..*end];
            start = *end;
            id
        })
    }

    /// The number of ids.
    #[must_use]
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }
}

/// Builds a [`GraphTopology`] from tables of elements, the nodes first, where the elements of a
/// table have the same labels (EXPERIMENTAL). It copies each id once and keeps no map of them,
/// so it takes less time and memory than [`super::GraphBuilder`].
///
/// The caller gives each element an id that no other element has. That is not checked: a graph
/// with an id twice compares and hashes wrongly, and nothing else about it is wrong.
///
/// ```
/// use partiql_value::{EdgeDirection, GElemRef, GEdgeId, TopologyBuilder};
/// let mut graph = TopologyBuilder::new();
/// graph.table(["Person"]);
/// let (a, b) = (graph.node("a")?, graph.node("b")?);
/// graph.table(["Knows"]);
/// graph.edge("e", a, b, EdgeDirection::Directed)?;
/// let graph = graph.build()?;
/// assert_eq!(graph.id(GElemRef::Edge(GEdgeId::new(0))), Some("e"));
/// # Ok::<(), partiql_value::GraphBuildError>(())
/// ```
#[derive(Debug)]
pub struct TopologyBuilder {
    ids: String,
    /// Where each id starts in `ids`, and the end of the last.
    id_offsets: Vec<u32>,
    /// The first holds the elements added before any call of [`Self::table`].
    tables: Vec<Table>,
    ends: Vec<EdgeEnds>,
    /// The most of anything that a graph holds, `u32::MAX` outside tests.
    limit: u64,
}

impl Default for TopologyBuilder {
    fn default() -> Self {
        Self::within(u64::from(u32::MAX))
    }
}

impl TopologyBuilder {
    /// A builder without elements.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A builder with `limit`, which is at most `u32::MAX`, in place of `u32::MAX` for every
    /// count, so tests can reach it.
    pub(super) fn within(limit: u64) -> Self {
        TopologyBuilder {
            ids: String::new(),
            id_offsets: vec![0],
            tables: vec![Table::default()],
            ends: vec![],
            limit,
        }
    }

    /// Starts a table: the elements added from here to the next table have `labels`. An element
    /// before the first table has no label.
    pub fn table<L: Into<String>>(&mut self, labels: impl IntoIterator<Item = L>) {
        let mut labels: Vec<String> = labels.into_iter().map(Into::into).collect();
        labels.sort_unstable();
        labels.dedup();
        let end = self.len();
        self.tables.push(Table { labels, end });
    }

    /// The number of elements so far.
    fn len(&self) -> usize {
        self.id_offsets.len() - 1
    }

    /// The number of nodes so far.
    #[must_use]
    pub fn node_count(&self) -> usize {
        self.len() - self.ends.len()
    }

    /// The number of edges so far.
    #[must_use]
    pub fn edge_count(&self) -> usize {
        self.ends.len()
    }

    /// The id of `node`, or `None` for a node that is not added.
    #[must_use]
    pub fn node_id(&self, node: GNodeId) -> Option<&str> {
        let at = node.index();
        (at < self.node_count()).then(|| self.id_at(at))?
    }

    /// The id of `edge`, or `None` for an edge that is not added.
    #[must_use]
    pub fn edge_id(&self, edge: GEdgeId) -> Option<&str> {
        self.id_at(self.node_count().saturating_add(edge.index()))
    }

    /// The id of the element at position `at` among all elements.
    fn id_at(&self, at: usize) -> Option<&str> {
        let (start, end) = (self.id_offsets.get(at)?, self.id_offsets.get(at + 1)?);
        self.ids.get(*start as usize..*end as usize)
    }

    fn check(&self, what: &'static str, count: usize) -> Result<u32, GraphBuildError> {
        let limit = self.limit;
        match u32::try_from(count) {
            Ok(count) if u64::from(count) <= limit => Ok(count),
            _ => Err(GraphBuildError::TooLarge { what, limit }),
        }
    }

    /// Adds an element's id and returns the element's position among all elements.
    fn element(&mut self, id: &str) -> Result<u32, GraphBuildError> {
        self.check("elements", self.len().saturating_add(1))?;
        let end = self.ids.len().saturating_add(id.len());
        let end = self.check("bytes of element ids", end)?;
        let at = self.check("elements", self.len())?;
        self.ids.push_str(id);
        self.id_offsets.push(end);
        if let Some(table) = self.tables.last_mut() {
            table.end += 1;
        }
        Ok(at)
    }

    /// Adds a node.
    ///
    /// # Errors
    /// [`GraphBuildError::NodeAfterEdge`] once there is an edge, and
    /// [`GraphBuildError::TooLarge`] past a `u32` limit.
    pub fn node(&mut self, id: &str) -> Result<GNodeId, GraphBuildError> {
        if !self.ends.is_empty() {
            return Err(GraphBuildError::NodeAfterEdge(id.to_string()));
        }
        self.element(id).map(GNodeId)
    }

    /// Adds an edge.
    ///
    /// # Errors
    /// [`GraphBuildError::UnknownEndpoint`], which names the position of the node, if an end is
    /// not a node of this builder, and [`GraphBuildError::TooLarge`] past a `u32` limit.
    pub fn edge(
        &mut self,
        id: &str,
        from: GNodeId,
        to: GNodeId,
        direction: EdgeDirection,
    ) -> Result<(), GraphBuildError> {
        let nodes = self.node_count();
        if let Some(node) = [from, to].iter().find(|n| n.index() >= nodes) {
            return Err(GraphBuildError::UnknownEndpoint {
                edge: id.to_string(),
                node: node.index().to_string(),
            });
        }
        self.element(id)?;
        self.ends.push(EdgeEnds {
            from,
            to,
            direction,
        });
        Ok(())
    }

    /// Adds the ids of more elements.
    fn elements(&mut self, ids: &ElementIds) -> Result<(), GraphBuildError> {
        self.check("elements", self.len().saturating_add(ids.len()))?;
        let start = self.ids.len();
        let end = start.saturating_add(ids.text.len());
        self.check("bytes of element ids", end)?;
        self.ids.push_str(&ids.text);
        // Every one is at most `end`, which fits
        let ends = ids.ends.iter().map(|end| start + end);
        let ends = ends.map(|end| u32::try_from(end).unwrap_or(u32::MAX));
        self.id_offsets.extend(ends);
        if let Some(table) = self.tables.last_mut() {
            table.end += ids.len();
        }
        Ok(())
    }

    /// Adds a node for each of `ids`, as [`Self::node`] does.
    ///
    /// # Errors
    /// As [`Self::node`].
    pub fn nodes(&mut self, ids: &ElementIds) -> Result<(), GraphBuildError> {
        match ids.ends.first() {
            Some(first) if !self.ends.is_empty() => {
                Err(GraphBuildError::NodeAfterEdge(ids.text[..*first].into()))
            }
            _ => self.elements(ids),
        }
    }

    /// Adds an edge for each of `ids`, with the ends at the same position of `ends`, as
    /// [`Self::edge`] does.
    ///
    /// # Errors
    /// [`GraphBuildError::SpecLengthMismatch`] if `ids` and `ends` have different lengths, and
    /// the errors of [`Self::edge`].
    pub fn edges(&mut self, ids: &ElementIds, ends: &[EdgeEnds]) -> Result<(), GraphBuildError> {
        if ids.len() != ends.len() {
            return Err(GraphBuildError::SpecLengthMismatch);
        }
        let nodes = self.node_count();
        let unknown = |node: GNodeId| node.index() >= nodes;
        if let Some(at) = ends.iter().position(|e| unknown(e.from) || unknown(e.to)) {
            let node = if unknown(ends[at].from) {
                ends[at].from
            } else {
                ends[at].to
            };
            let start = if at == 0 { 0 } else { ids.ends[at - 1] };
            return Err(GraphBuildError::UnknownEndpoint {
                edge: ids.text[start..ids.ends[at]].into(),
                node: node.index().to_string(),
            });
        }
        self.elements(ids)?;
        self.ends.extend_from_slice(ends);
        Ok(())
    }

    /// Adds the ids of the elements at the positions `elements` among all elements of `graph`.
    fn elements_of(
        &mut self,
        graph: &GraphTopology,
        elements: Range<usize>,
    ) -> Result<(), GraphBuildError> {
        let count = elements.len();
        let (text, offsets) =
            (graph.ids_of(elements)).ok_or(GraphBuildError::SpecLengthMismatch)?;
        self.check("elements", self.len().saturating_add(count))?;
        let start = self.ids.len();
        let end = start.saturating_add(text.len());
        self.check("bytes of element ids", end)?;
        self.ids.push_str(text);
        let before = offsets.first().map_or(0, |first| *first as usize);
        // Every one is at most `end`, which fits
        let ends = offsets[1..]
            .iter()
            .map(|end| start + (*end as usize - before));
        let ends = ends.map(|end| u32::try_from(end).unwrap_or(u32::MAX));
        self.id_offsets.extend(ends);
        if let Some(table) = self.tables.last_mut() {
            table.end += count;
        }
        Ok(())
    }

    /// Adds a node with the id of each of the nodes `nodes` of `graph`, as [`Self::node`] does.
    /// Their labels are those of the table here, not those in `graph`.
    ///
    /// # Errors
    /// [`GraphBuildError::SpecLengthMismatch`] if `graph` does not have all these nodes, and the
    /// errors of [`Self::node`].
    pub fn nodes_of(
        &mut self,
        graph: &GraphTopology,
        nodes: Range<usize>,
    ) -> Result<(), GraphBuildError> {
        if nodes.end > graph.node_count() {
            return Err(GraphBuildError::SpecLengthMismatch);
        }
        if !self.ends.is_empty() && !nodes.is_empty() {
            let id = graph.id(GElemRef::Node(GNodeId::new(offset(nodes.start))));
            return Err(GraphBuildError::NodeAfterEdge(
                id.unwrap_or_default().into(),
            ));
        }
        self.elements_of(graph, nodes)
    }

    /// Adds an edge with the id and the direction of each of the edges `edges` of `graph`, as
    /// [`Self::edge`] does. `node` gives the node here for a node of `graph`.
    ///
    /// # Errors
    /// [`GraphBuildError::SpecLengthMismatch`] if `graph` does not have all these edges, and the
    /// errors of [`Self::edge`].
    pub fn edges_of(
        &mut self,
        graph: &GraphTopology,
        edges: Range<usize>,
        node: impl Fn(GNodeId) -> GNodeId,
    ) -> Result<(), GraphBuildError> {
        let of_edges =
            (graph.all_ends().get(edges.clone())).ok_or(GraphBuildError::SpecLengthMismatch)?;
        let (nodes, before) = (self.node_count(), self.ends.len());
        let mut unknown = None;
        self.ends
            .extend(of_edges.iter().enumerate().map(|(at, ends)| {
                let (from, to) = (node(ends.from), node(ends.to));
                let bad = [from, to].into_iter().find(|node| node.index() >= nodes);
                if let (None, Some(node)) = (unknown, bad) {
                    unknown = Some((at, node));
                }
                EdgeEnds { from, to, ..*ends }
            }));
        let added = match unknown {
            None => {
                let first = graph.node_count();
                self.elements_of(graph, first + edges.start..first + edges.end)
            }
            Some((at, node)) => {
                let edge = GElemRef::Edge(GEdgeId::new(offset(edges.start + at)));
                Err(GraphBuildError::UnknownEndpoint {
                    edge: graph.id(edge).unwrap_or_default().into(),
                    node: node.index().to_string(),
                })
            }
        };
        if added.is_err() {
            self.ends.truncate(before);
        }
        added
    }

    /// Makes room for this many more nodes and edges, or for as many as a graph can still have.
    pub fn reserve(&mut self, nodes: usize, edges: usize) {
        let most = usize::try_from(self.limit).unwrap_or(usize::MAX);
        let room = most.saturating_sub(self.len());
        self.id_offsets
            .reserve_exact(nodes.saturating_add(edges).min(room));
        self.ends.reserve_exact(edges.min(room));
    }

    /// Builds the topology, whose elements are in the order they were added.
    ///
    /// # Errors
    /// [`GraphBuildError::TooLarge`] past a `u32` limit.
    pub fn build(self) -> Result<Arc<GraphTopology>, GraphBuildError> {
        let nodes = self.node_count();
        // Each table that has elements, with their positions. Another gives the graph no label.
        let mut start = 0;
        let mut tables = Vec::with_capacity(self.tables.len());
        for Table { labels, end } in &self.tables {
            if *end > start {
                tables.push((labels, start..*end));
                start = *end;
            }
        }

        let mut names: Vec<String> = (tables.iter())
            .flat_map(|(labels, _)| labels.iter().cloned())
            .collect();
        names.sort_unstable();
        names.dedup();

        let mut labels = 0usize;
        let (mut entries, mut labeled) = (0u64, 0u64);
        for (of_table, elements) in &tables {
            labels = labels.saturating_add(of_table.len().saturating_mul(elements.len()));
            let edges = elements.start.max(nodes) - nodes..elements.end.max(nodes) - nodes;
            let of_table_entries: u64 = self.ends[edges].iter().map(index::entries).sum();
            let of_table_labels = u64::try_from(of_table.len()).unwrap_or(u64::MAX);
            entries = entries.saturating_add(of_table_entries);
            labeled = labeled.saturating_add(of_table_entries.saturating_mul(of_table_labels));
        }
        let count = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
        self.check("adjacency entries", count(entries))?;
        self.check("labeled adjacency entries", count(labeled))?;
        self.check("element labels", labels)?;

        let mut elem_label_offsets = Vec::with_capacity(self.len() + 1);
        let mut elem_labels: Vec<GLabelId> = Vec::with_capacity(labels);
        elem_label_offsets.push(0);
        for (of_table, elements) in &tables {
            let of_table: Vec<GLabelId> = (of_table.iter())
                .filter_map(|label| names.binary_search(label).ok())
                .map(|at| GLabelId(u32::try_from(at).unwrap_or(u32::MAX)))
                .collect();
            for _ in elements.clone() {
                elem_labels.extend_from_slice(&of_table);
                elem_label_offsets.push(self.check("element labels", elem_labels.len())?);
            }
        }
        let elements = Elements {
            ids: self.ids,
            id_offsets: self.id_offsets,
            elem_label_offsets,
            elem_labels,
            ends: self.ends,
        };
        GraphTopology::assemble(&names, elements, self.limit).map(Arc::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Graph, GraphBuilder, SimpleGraph};
    use std::rc::Rc;

    /// Tables of a graph: labels, and the elements' ids, with the ends of an edge.
    type Tables<'a> = (
        &'a [(&'a [&'a str], &'a [&'a str])],
        &'a [(&'a [&'a str], &'a [(&'a str, u32, u32, EdgeDirection)])],
    );

    const D: EdgeDirection = EdgeDirection::Directed;
    const U: EdgeDirection = EdgeDirection::Undirected;

    const TABLES: Tables<'static> = (
        &[
            (&["Person", "Admin", "Person"], &["a", "b"]),
            (&["Nobody"], &[]),
            (&[], &["c"]),
            (&["Admin"], &["d"]),
        ],
        &[
            (
                &["Knows"],
                &[("e", 0, 1, D), ("f", 3, 3, D), ("g", 1, 0, D)],
            ),
            (&["Never"], &[]),
            (&["Likes", "Hates"], &[("h", 2, 2, U), ("i", 0, 1, U)]),
            (&[], &[("j", 0, 1, D)]),
        ],
    );

    fn by_table(
        (nodes, edges): Tables<'_>,
        limit: u64,
    ) -> Result<Arc<GraphTopology>, GraphBuildError> {
        let mut b = TopologyBuilder::within(limit);
        for (labels, ids) in nodes {
            b.table(labels.iter().copied());
            for id in *ids {
                b.node(id)?;
            }
        }
        for (labels, of_table) in edges {
            b.table(labels.iter().copied());
            for (id, from, to, direction) in *of_table {
                b.edge(id, GNodeId(*from), GNodeId(*to), *direction)?;
            }
        }
        b.build()
    }

    fn by_element(
        (nodes, edges): Tables<'_>,
        limit: u64,
    ) -> Result<Arc<GraphTopology>, GraphBuildError> {
        let mut b = GraphBuilder::new();
        let mut ids = vec![];
        for (labels, of_table) in nodes {
            for id in *of_table {
                b = b.node(*id, labels.iter().copied(), None);
                ids.push(*id);
            }
        }
        for (labels, of_table) in edges {
            for (id, from, to, direction) in *of_table {
                let (from, to) = (ids[*from as usize], ids[*to as usize]);
                b = b.edge(*id, from, to, labels.iter().copied(), None, *direction);
            }
        }
        b.build_within(limit).map(|(topology, _)| topology)
    }

    fn graph(t: &Arc<GraphTopology>) -> Graph {
        let payloads = vec![None; t.node_count() + t.edge_count()].into_boxed_slice();
        Graph::Simple(Rc::new(
            SimpleGraph::try_from_parts(Arc::clone(t), payloads).unwrap(),
        ))
    }

    #[test]
    fn element_ids_come_back_in_order() {
        let mut ids = ElementIds::new();
        assert_eq!(ids.iter().next(), None);
        for id in ["a", "", "bc"] {
            ids.push(id);
        }
        assert!(ids.iter().eq(["a", "", "bc"]));
    }

    #[test]
    fn it_builds_what_the_graph_builder_does() {
        let max = u64::from(u32::MAX);
        let (a, b) = (
            by_table(TABLES, max).unwrap(),
            by_element(TABLES, max).unwrap(),
        );
        assert_eq!(graph(&a), graph(&b));
        assert_eq!(a.label_count(), 5);
        for t in [&a, &b] {
            assert_eq!(t.label_id("Nobody"), None);
            assert_eq!(t.label_id("Never"), None);
        }
        assert_eq!(format!("{:?}", a.index()), format!("{:?}", b.index()));
        assert_eq!(format!("{:?}", a.tally()), format!("{:?}", b.tally()));
        for label in 0..5 {
            let label = GLabelId(label);
            assert_eq!(a.label_name(label), b.label_name(label));
            assert_eq!(a.labeled_nodes(label), b.labeled_nodes(label));
        }
        for elem in a
            .nodes()
            .map(GElemRef::Node)
            .chain(a.edges().map(GElemRef::Edge))
        {
            assert_eq!(a.id(elem), b.id(elem));
            assert_eq!(a.labels(elem), b.labels(elem));
        }
        assert_eq!(a.heap_bytes(), b.heap_bytes());
    }

    /// Adding many elements at once is adding each of them.
    #[test]
    fn elements_can_come_in_parts() {
        let ids = |ids: &[&str]| {
            let mut all = ElementIds::new();
            ids.iter().for_each(|id| all.push(id));
            all
        };
        let ends = |from, to| EdgeEnds {
            from: GNodeId(from),
            to: GNodeId(to),
            direction: D,
        };
        let mut b = TopologyBuilder::within(19);
        b.reserve(3, 2);
        b.table(["N"]);
        b.nodes(&ids(&["a", ""])).unwrap();
        b.nodes(&ids(&[])).unwrap();
        b.nodes(&ids(&["ccc"])).unwrap();
        assert_eq!(b.node_id(GNodeId(1)), Some(""));
        assert_eq!(b.node_id(GNodeId(2)), Some("ccc"));
        b.table(["E"]);
        let (two, far) = (ids(&["e", "fg"]), [ends(0, 1), ends(1, 3)]);
        assert_eq!(
            b.edges(&two, &far[..1]),
            Err(GraphBuildError::SpecLengthMismatch)
        );
        let error = GraphBuildError::UnknownEndpoint {
            edge: "fg".into(),
            node: "3".into(),
        };
        assert_eq!(b.edges(&two, &far), Err(error));
        b.edges(&two, &[ends(0, 1), ends(1, 2)]).unwrap();
        assert_eq!(
            b.nodes(&ids(&["x"])),
            Err(GraphBuildError::NodeAfterEdge("x".into()))
        );
        b.nodes(&ids(&[])).unwrap();
        let long = ids(&["0123456789012"]);
        let too_large = b.edges(&long, &[ends(0, 0)]).map_err(|e| e.to_string());
        assert!(too_large.unwrap_err().contains("bytes of element ids"));

        let mut one = TopologyBuilder::new();
        one.table(["N"]);
        for id in ["a", "", "ccc"] {
            one.node(id).unwrap();
        }
        one.table(["E"]);
        one.edge("e", GNodeId(0), GNodeId(1), D).unwrap();
        one.edge("fg", GNodeId(1), GNodeId(2), D).unwrap();
        let (a, b) = (b.build().unwrap(), one.build().unwrap());
        assert_eq!(graph(&a), graph(&b));
        assert_eq!(format!("{:?}", a.index()), format!("{:?}", b.index()));
    }

    /// Ranges of a graph, with an element more in the first and in the last table, are the graph
    /// that adding every element gives.
    #[test]
    fn a_graph_can_be_built_from_parts_of_another() {
        let max = u64::from(u32::MAX);
        let old = by_table(TABLES, max).unwrap();
        let (nodes, edges) = TABLES;
        let mut b = TopologyBuilder::new();
        let mut next = 0;
        for (at, (labels, ids)) in nodes.iter().enumerate() {
            b.table(labels.iter().copied());
            b.nodes_of(&old, next..next + ids.len()).unwrap();
            next += ids.len();
            if at == 0 {
                b.node("new").unwrap();
            }
        }
        // The first table has two nodes
        let moved = |n: GNodeId| GNodeId(n.0 + u32::from(n.0 >= 2));
        next = 0;
        for (labels, of_table) in edges {
            b.table(labels.iter().copied());
            b.edges_of(&old, next..next + of_table.len(), moved)
                .unwrap();
            next += of_table.len();
        }
        b.edge("last", GNodeId(2), GNodeId(4), D).unwrap();
        assert_eq!((b.node_count(), b.edge_count()), (5, 7));

        let nodes = [
            (nodes[0].0, &["a", "b", "new"][..]),
            nodes[1],
            nodes[2],
            nodes[3],
        ];
        let far = |ends: &[(&'static str, u32, u32, EdgeDirection)]| -> Vec<_> {
            let moved = |n: u32| moved(GNodeId(n)).0;
            ends.iter()
                .map(|(id, f, t, d)| (*id, moved(*f), moved(*t), *d))
                .collect()
        };
        let mut moved_edges: Vec<_> = edges.iter().map(|(l, e)| (*l, far(e))).collect();
        moved_edges[3].1.push(("last", 2, 4, D));
        let moved_edges: Vec<_> = moved_edges.iter().map(|(l, e)| (*l, &e[..])).collect();
        let all = by_table((&nodes, &moved_edges), max).unwrap();
        let b = b.build().unwrap();
        assert_eq!(graph(&b), graph(&all));
        assert_eq!(format!("{:?}", b.index()), format!("{:?}", all.index()));
        assert_eq!(format!("{:?}", b.tally()), format!("{:?}", all.tally()));
        assert_eq!(
            format!("{:?}", b.all_ends()),
            format!("{:?}", all.all_ends())
        );
    }

    #[test]
    fn parts_of_another_graph_are_checked() {
        let old = by_table(TABLES, u64::from(u32::MAX)).unwrap();
        let mut b = TopologyBuilder::within(20);
        let mismatch = Err(GraphBuildError::SpecLengthMismatch);
        assert_eq!(b.nodes_of(&old, 3..5), mismatch);
        b.nodes_of(&old, 0..2).unwrap();
        assert_eq!(b.edges_of(&old, 5..7, |n| n), mismatch);
        let unknown = Err(GraphBuildError::UnknownEndpoint {
            edge: "f".into(),
            node: "3".into(),
        });
        assert_eq!(b.edges_of(&old, 0..2, |n| n), unknown);
        assert_eq!(b.edge_count(), 0);
        b.edges_of(&old, 0..1, |n| n).unwrap();
        let late = Err(GraphBuildError::NodeAfterEdge("c".into()));
        assert_eq!(b.nodes_of(&old, 2..3), late);
        b.nodes_of(&old, 2..2).unwrap();
        let mut small = TopologyBuilder::within(1);
        let too_large = small.nodes_of(&old, 0..2).map_err(|e| e.to_string());
        assert!(too_large.unwrap_err().contains("elements"));
    }

    #[test]
    fn room_is_made_for_no_more_than_a_graph_can_have() {
        let mut b = TopologyBuilder::within(10);
        b.reserve(usize::MAX, usize::MAX);
        assert!(b.id_offsets.capacity() < 100 && b.ends.capacity() < 100);
    }

    /// It fails at the same limits, though what it reports first can differ.
    #[test]
    fn every_count_is_checked_against_the_limit() {
        for limit in 0..80 {
            let (a, b) = (by_table(TABLES, limit), by_element(TABLES, limit));
            assert_eq!(a.is_ok(), b.is_ok(), "{limit}");
        }
        assert!(by_table(TABLES, 80).is_ok());
    }

    #[test]
    fn it_refuses_nodes_and_ends_out_of_place() {
        let mut b = TopologyBuilder::new();
        let a = b.node("a").unwrap();
        assert_eq!((b.node_id(a), b.node_id(GNodeId(1))), (Some("a"), None));
        let error = b.edge("e", a, GNodeId(1), D).unwrap_err();
        assert_eq!(
            error.to_string(),
            "edge 'e' has endpoint '1', which is not a node of the graph"
        );
        b.edge("e", a, a, D).unwrap();
        assert_eq!(b.node_count(), 1);
        assert_eq!(b.node_id(GNodeId(1)), None);
        let error = b.node("b").unwrap_err();
        assert_eq!(
            error.to_string(),
            "graph has node 'b' after an edge; add every node first"
        );
        let t = b.build().unwrap();
        assert_eq!(t.ends(GEdgeId(0)).map(|e| (e.from, e.to)), Some((a, a)));
        assert_eq!(TopologyBuilder::new().build().unwrap().node_count(), 0);
    }
}
