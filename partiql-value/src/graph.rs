use crate::Value;
use lasso::{Key, Rodeo, RodeoReader, Spur};
use std::collections::{HashMap, HashSet};
use std::fmt::{Debug, Formatter};
use std::rc::Rc;
use thiserror::Error;

pub use index::{Adjacent, EdgeEnds, GraphIndex, Step};

mod canonical;
mod index;
#[cfg(feature = "serde")]
mod serde_impl;
#[cfg(test)]
mod tests;

/// A graph value.
///
/// Equality, hashing and ordering are structural; they do not depend on the order in which
/// elements or labels were added. See [`SimpleGraph`] for the rules.
///
/// With the `serde` feature, a graph serializes in the shape of the Ion `$graph::` literal:
///
/// ```json
/// {"nodes": [{"id": "n1", "labels": ["A"], "payload": 1}],
///  "edges": [{"id": "e1", "labels": [], "ends": ["n1", "->", "n1"], "payload": null}]}
/// ```
///
/// - `payload` is always written; `null` stands for an absent payload, and `NULL` and
///   `MISSING` payloads are written as values, so the three stay distinct.
/// - Labels are written sorted.
/// - A directed edge is written `->` from its source, so an edge read as `(a <- b)` is
///   written `["b", "->", "a"]`. An undirected edge is written `--`.
/// - Reading accepts `->`, `<-` and `--`, and checks the graph as [`GraphBuilder::build`]
///   does. Writing a graph whose edges were edited by hand to have no connection, several,
///   or one to a missing node is an error.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Graph {
    Simple(Rc<SimpleGraph>),
}

impl From<SimpleGraph> for Graph {
    fn from(graph: SimpleGraph) -> Self {
        Graph::Simple(Rc::new(graph))
    }
}

/// The id of a node in the graph: its index in [`SimpleGraph::nodes`].
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct GNodeId(pub usize);

/// The id of an edge in the graph: its index in [`SimpleGraph::edges`].
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct GEdgeId(pub usize);

/// A label; backed by a [`Rodeo`] interner.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
pub struct GLabelId(pub Spur);

/// A set of labels applied to an element.
///
/// Equality compares interned label keys, so it is only meaningful between elements of the
/// same graph.
#[derive(Clone, PartialEq, Eq)]
pub struct GLabels(pub HashSet<GLabelId>);

/// An element's attributes: the id its caller gave it, its labels, and an optional payload.
///
/// Equality compares interned label keys, so it is only meaningful between elements of the
/// same graph. To compare graphs, compare [`Graph`] values.
#[derive(Clone, PartialEq, Eq)]
pub struct GElem {
    /// The caller's id for the element, unique among all nodes and edges of its graph.
    pub id: String,
    pub value: Option<Value>,
    pub labels: GLabels,
}

impl GElem {
    pub fn new(id: String, value: Option<Value>, labels: GLabels) -> Self {
        GElem { id, value, labels }
    }
}

/// The index of an element variable among the variables a graph pattern declares, in the
/// order it declares them.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct GraphVarIndex(pub usize);

/// A node or an edge of a [`SimpleGraph`]. Nodes order before edges.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum GElemRef {
    /// A node, by its index in [`SimpleGraph::nodes`].
    Node(GNodeId),
    /// An edge, by its index in [`SimpleGraph::edges`].
    Edge(GEdgeId),
}

/// What an element variable is bound to in one match of a graph pattern: an element of a
/// graph, or nothing. It borrows the graph, and only lives while an expression is evaluated.
#[derive(Copy, Clone)]
#[non_exhaustive]
pub struct GElemBinding<'a> {
    graph: &'a SimpleGraph,
    index: Option<&'a GraphIndex>,
    elem: Option<GElemRef>,
}

impl<'a> GElemBinding<'a> {
    /// `elem` of `graph`, or no element (an unbound variable) when `elem` is `None`.
    pub fn new(graph: &'a SimpleGraph, elem: Option<GElemRef>) -> Self {
        GElemBinding {
            graph,
            index: None,
            elem,
        }
    }

    /// As [`GElemBinding::new`], with the [`GraphIndex`] of `graph`, which makes
    /// [`edge_ends`](Self::edge_ends) a lookup instead of a scan.
    pub fn with_index(
        graph: &'a SimpleGraph,
        index: &'a GraphIndex,
        elem: Option<GElemRef>,
    ) -> Self {
        GElemBinding {
            graph,
            index: Some(index),
            elem,
        }
    }

    /// The ends of the element when it is an edge. `None` for a node, for an unbound
    /// variable, and for an edge whose endpoints were edited by hand so that it has no
    /// triple or several.
    pub fn edge_ends(&self) -> Option<EdgeEnds> {
        let GElemRef::Edge(edge) = self.elem? else {
            return None;
        };
        if let Some(index) = self.index {
            return index.ends(edge);
        }
        let dir = self
            .graph
            .g_dir
            .iter()
            .map(|t| (EdgeDirection::Directed, t));
        let undir = self
            .graph
            .g_undir
            .iter()
            .map(|t| (EdgeDirection::Undirected, t));
        let mut found = dir.chain(undir).filter(|(_, (_, e, _))| *e == edge);
        match (found.next(), found.next()) {
            (Some((direction, (from, _, to))), None) => Some(EdgeEnds {
                from: *from,
                to: *to,
                direction,
            }),
            _ => None,
        }
    }

    /// The element, or `None` when the variable is not bound.
    pub fn elem(&self) -> Option<GElemRef> {
        self.elem
    }

    fn gelem(&self) -> Option<&'a GElem> {
        match self.elem? {
            GElemRef::Node(id) => self.graph.nodes.get(id.0),
            GElemRef::Edge(id) => self.graph.edges.get(id.0),
        }
    }

    /// The id the caller gave the element.
    pub fn id(&self) -> Option<&'a str> {
        self.gelem().map(|e| e.id.as_str())
    }

    /// Whether the element has the label `name`. Labels compare exactly.
    pub fn has_label(&self, name: &str) -> bool {
        match (self.gelem(), self.graph.labels.get(name)) {
            (Some(e), Some(key)) => e.labels.0.contains(&GLabelId(key)),
            _ => false,
        }
    }

    /// Whether the element has at least one label.
    pub fn has_any_label(&self) -> bool {
        self.gelem().is_some_and(|e| !e.labels.0.is_empty())
    }

    /// The element's payload, if it has one.
    pub fn payload(&self) -> Option<&'a Value> {
        self.gelem().and_then(|e| e.value.as_ref())
    }
}

/// What a path variable is bound to in one match of a graph pattern: the path its path pattern
/// matched (SQL/PGQ §10.11). It borrows the graph, and only lives while an expression is
/// evaluated. A path is never a value.
#[derive(Copy, Clone, Debug)]
#[non_exhaustive]
pub struct GPathBinding<'a> {
    graph: &'a SimpleGraph,
    edges: usize,
}

impl<'a> GPathBinding<'a> {
    /// A path of `graph` with `edges` edges.
    pub fn new(graph: &'a SimpleGraph, edges: usize) -> Self {
        GPathBinding { graph, edges }
    }

    /// The number of edges of the path (§6.10 GR 2).
    pub fn edge_count(&self) -> usize {
        self.edges
    }

    /// The graph the path is in, which a function that reads the path's elements, rather than
    /// only its length, needs.
    pub fn graph(&self) -> &'a SimpleGraph {
        self.graph
    }
}

impl Debug for GElemBinding<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GElemBinding")
            .field("elem", &self.elem)
            .field("id", &self.id())
            .finish()
    }
}

/// Whether an edge is directed or undirected.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum EdgeDirection {
    /// The edge goes from its first endpoint (the source) to its second (the destination).
    Directed,
    /// The edge connects its two endpoints with no direction; their order does not matter.
    Undirected,
}

/// A 'simple' graph of nodes and edges in both directed and undirected graphs.
///
/// Build one with [`GraphBuilder`] or [`SimpleGraph::try_from_spec`].
///
/// Two graphs are equal when they have the same node ids and edge ids, each element with a
/// given id has the same set of labels and an equal payload, and each edge has the same
/// endpoints and direction. Element order and label order do not matter. Payloads are equal as
/// under `GROUP BY` and `DISTINCT` (`1` equals `1.0`, `NaN` equals `NaN`), with these
/// exceptions:
/// - `NULL` and `MISSING` are different at every depth, and an absent payload equals only
///   another absent payload.
/// - Numbers compare by exact value: an integer past 2^53 does not equal the float it rounds
///   to, and a float with no exact decimal form (`1e-30`) does not equal the decimal it would
///   round to (`0`).
/// - Two `TIME WITH TIME ZONE` values that `DateTime` orders as equal but that have different
///   offsets are different.
/// - Bags and tuples compare as multisets.
///
/// Hashing and ordering agree with this equality. Graphs order by node count, then edge count,
/// then their elements sorted by id; the order is total.
///
/// [`GraphBuilder::build`] sorts the elements by id once and keeps that order in the graph, so
/// comparing, hashing and ordering graphs does not sort the elements again.
///
/// The fields other than that order are public. A graph edited through them still compares,
/// hashes and orders correctly and without panicking; when an edit makes the kept order stale,
/// each comparison and hash sorts the elements again. Only graphs from [`GraphBuilder`] are
/// sure to be well formed.
pub struct SimpleGraph {
    pub nodes: Vec<GElem>,
    pub edges: Vec<GElem>,
    pub g_dir: Vec<(GNodeId, GEdgeId, GNodeId)>,
    pub g_undir: Vec<(GNodeId, GEdgeId, GNodeId)>,
    pub labels: RodeoReader,
    /// The elements sorted by id, so that comparing and hashing graphs does not sort them.
    order: canonical::CanonicalOrder,
}

impl Debug for SimpleGraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimpleGraph")
            .field("nodes", &DebugGElems("node", &self.nodes, &self.labels))
            .field("edges", &DebugGElems("edge", &self.edges, &self.labels))
            .field("directed", &self.g_dir)
            .field("undirected", &self.g_undir)
            .finish()
    }
}

/// Wrapper to debug output elements.
pub(crate) struct DebugGElems<'a>(&'a str, &'a Vec<GElem>, &'a RodeoReader);

/// Wrapper to debug output an element.
pub(crate) struct DebugGElem<'a>(usize, &'a str, &'a GElem, &'a RodeoReader);

impl Debug for DebugGElems<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut l = f.debug_list();

        for (idx, gelem) in self.1.iter().enumerate() {
            l.entry(&DebugGElem(idx, self.0, gelem, self.2));
        }

        l.finish()
    }
}

impl Debug for DebugGElem<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let DebugGElem(idx, name, GElem { id, value, labels }, reader) = self;
        let mut labels = labels
            .0
            .iter()
            .map(|l| match reader.try_resolve(&l.0) {
                Some(name) => name.to_string(),
                None => format!("<label #{}>", l.0.into_usize()),
            })
            .collect::<Vec<_>>();
        labels.sort_unstable();
        f.debug_struct(name)
            .field("index", idx)
            .field("id", id)
            .field("value", value)
            .field("labels", &labels)
            .finish()
    }
}

/// Specification for an edge; Direciton and end-points.
#[non_exhaustive]
pub enum EdgeSpec {
    Directed(String, String),   // from node, to node
    Undirected(String, String), // node, node
}

/// Specification for a collection of Nodes;
/// Comprises parallel arrays for:
///    - Node names
///    - Node label sets
///    - Node values
type NodeSpec = (Vec<String>, Vec<HashSet<String>>, Vec<Option<Value>>);

/// Specification for a collection of Edges;
/// Comprises parallel arrays for:
///    - Edge names
///    - Edge label sets
///    - Edge specificaiton (direction and endpoints)
///    - Edge values
#[allow(clippy::type_complexity)]
type EdgesSpec = (
    Vec<String>,
    Vec<HashSet<String>>,
    Vec<EdgeSpec>,
    Vec<Option<Value>>,
);

/// An error building a graph.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum GraphBuildError {
    /// Two elements (nodes or edges) have the same id. Nodes and edges share one id space.
    #[error("graph has two elements with id '{0}'")]
    DuplicateId(String),
    /// An edge names an endpoint that is not a node of the graph.
    #[error("edge '{edge}' has endpoint '{node}', which is not a node of the graph")]
    UnknownEndpoint { edge: String, node: String },
    /// The parallel vectors given to [`SimpleGraph::try_from_spec`] have different lengths.
    #[error("graph spec vectors have different lengths")]
    SpecLengthMismatch,
}

#[derive(Debug)]
struct PendingNode {
    id: String,
    labels: Vec<String>,
    payload: Option<Value>,
}

#[derive(Debug)]
struct PendingEdge {
    id: String,
    from: String,
    to: String,
    labels: Vec<String>,
    payload: Option<Value>,
    direction: EdgeDirection,
}

/// Builds a [`SimpleGraph`].
///
/// [`GraphBuilder::node`] and [`GraphBuilder::edge`] only record elements; [`GraphBuilder::build`]
/// checks them, so edges may be added before their endpoints. Elements keep the order in which
/// they were added.
///
/// ```
/// use partiql_value::{EdgeDirection, GraphBuilder, Value};
/// let graph = GraphBuilder::new()
///     .node("a", ["Person"], Some(Value::from(1)))
///     .node("b", ["Person"], None)
///     .edge("e", "a", "b", ["Knows"], None, EdgeDirection::Directed)
///     .build()
///     .expect("a valid graph");
/// assert_eq!(graph.nodes[0].id, "a");
/// ```
#[derive(Debug, Default)]
pub struct GraphBuilder {
    nodes: Vec<PendingNode>,
    edges: Vec<PendingEdge>,
}

impl GraphBuilder {
    /// An empty builder; the same as [`GraphBuilder::default`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a node.
    #[must_use]
    pub fn node<I, L>(mut self, id: impl Into<String>, labels: I, payload: Option<Value>) -> Self
    where
        I: IntoIterator<Item = L>,
        L: Into<String>,
    {
        self.nodes.push(PendingNode {
            id: id.into(),
            labels: labels.into_iter().map(Into::into).collect(),
            payload,
        });
        self
    }

    /// Adds an edge between the nodes with ids `from` and `to`. A directed edge goes from
    /// `from` to `to`; for an undirected edge their order does not matter.
    #[must_use]
    pub fn edge<I, L>(
        mut self,
        id: impl Into<String>,
        from: impl Into<String>,
        to: impl Into<String>,
        labels: I,
        payload: Option<Value>,
        direction: EdgeDirection,
    ) -> Self
    where
        I: IntoIterator<Item = L>,
        L: Into<String>,
    {
        self.edges.push(PendingEdge {
            id: id.into(),
            from: from.into(),
            to: to.into(),
            labels: labels.into_iter().map(Into::into).collect(),
            payload,
            direction,
        });
        self
    }

    /// Checks the elements and builds the graph.
    ///
    /// # Errors
    /// [`GraphBuildError::DuplicateId`] if two elements share an id, and
    /// [`GraphBuildError::UnknownEndpoint`] if an edge's endpoint is not a node.
    pub fn build(self) -> Result<SimpleGraph, GraphBuildError> {
        // Node index for node ids, `None` for edge ids.
        let mut ids: HashMap<&str, Option<usize>> =
            HashMap::with_capacity(self.nodes.len() + self.edges.len());
        for (idx, node) in self.nodes.iter().enumerate() {
            if ids.insert(&node.id, Some(idx)).is_some() {
                return Err(GraphBuildError::DuplicateId(node.id.clone()));
            }
        }
        for edge in &self.edges {
            if ids.insert(&edge.id, None).is_some() {
                return Err(GraphBuildError::DuplicateId(edge.id.clone()));
            }
        }
        let endpoint = |edge: &PendingEdge, node: &str| match ids.get(node) {
            Some(Some(idx)) => Ok(GNodeId(*idx)),
            _ => Err(GraphBuildError::UnknownEndpoint {
                edge: edge.id.clone(),
                node: node.to_string(),
            }),
        };
        let mut g_dir = vec![];
        let mut g_undir = vec![];
        for (idx, edge) in self.edges.iter().enumerate() {
            let triple = (
                endpoint(edge, &edge.from)?,
                GEdgeId(idx),
                endpoint(edge, &edge.to)?,
            );
            match edge.direction {
                EdgeDirection::Directed => g_dir.push(triple),
                EdgeDirection::Undirected => g_undir.push(triple),
            }
        }
        drop(ids);

        let mut label_ids = Rodeo::default();
        let mut intern = |labels: Vec<String>| {
            GLabels(
                labels
                    .into_iter()
                    .map(|l| GLabelId(label_ids.get_or_intern(l)))
                    .collect(),
            )
        };
        let nodes = self
            .nodes
            .into_iter()
            .map(|n| GElem::new(n.id, n.payload, intern(n.labels)))
            .collect();
        let edges = self
            .edges
            .into_iter()
            .map(|e| GElem::new(e.id, e.payload, intern(e.labels)))
            .collect();

        let mut graph = SimpleGraph {
            nodes,
            edges,
            g_dir,
            g_undir,
            labels: label_ids.into_reader(),
            order: canonical::CanonicalOrder::default(),
        };
        graph.order = canonical::CanonicalOrder::new(&graph);
        Ok(graph)
    }
}

impl SimpleGraph {
    /// Builds a graph from parallel vectors of node and edge attributes.
    ///
    /// # Errors
    /// [`GraphBuildError::SpecLengthMismatch`] if the parallel vectors differ in length, and
    /// the errors of [`GraphBuilder::build`].
    pub fn try_from_spec(
        node_specs: NodeSpec,
        edge_specs: EdgesSpec,
    ) -> Result<Self, GraphBuildError> {
        let (ids, labels, values) = node_specs;
        if ids.len() != labels.len() || ids.len() != values.len() {
            return Err(GraphBuildError::SpecLengthMismatch);
        }
        let (eids, elabels, ends, evalues) = edge_specs;
        if eids.len() != elabels.len() || eids.len() != ends.len() || eids.len() != evalues.len() {
            return Err(GraphBuildError::SpecLengthMismatch);
        }

        let mut builder = GraphBuilder::new();
        for ((id, labels), value) in ids.into_iter().zip(labels).zip(values) {
            builder = builder.node(id, labels, value);
        }
        for (((id, labels), end), value) in eids.into_iter().zip(elabels).zip(ends).zip(evalues) {
            let (from, to, direction) = match end {
                EdgeSpec::Directed(l, r) => (l, r, EdgeDirection::Directed),
                EdgeSpec::Undirected(l, r) => (l, r, EdgeDirection::Undirected),
            };
            builder = builder.edge(id, from, to, labels, value, direction);
        }
        builder.build()
    }

    /// Builds a graph from parallel vectors of node and edge attributes.
    ///
    /// # Panics
    /// Panics where [`SimpleGraph::try_from_spec`] returns an error.
    #[deprecated(
        since = "0.16.0",
        note = "use `SimpleGraph::try_from_spec` or `GraphBuilder`, which return an error"
    )]
    pub fn from_spec(node_specs: NodeSpec, edge_specs: EdgesSpec) -> Self {
        match Self::try_from_spec(node_specs, edge_specs) {
            Ok(graph) => graph,
            Err(e) => panic!("invalid graph spec: {e}"),
        }
    }

    /// For each edge (by index), the triples that name it, as
    /// `(direction, from node index, to node index)`; built in one pass over the triples.
    /// Triples whose edge index is out of range are returned separately.
    #[allow(clippy::type_complexity)]
    pub(crate) fn edge_ends(
        &self,
    ) -> (
        Vec<Vec<(EdgeDirection, usize, usize)>>,
        Vec<(usize, EdgeDirection, usize, usize)>,
    ) {
        let mut ends = vec![Vec::new(); self.edges.len()];
        let mut stray = vec![];
        let dir = self.g_dir.iter().map(|t| (EdgeDirection::Directed, t));
        let undir = self.g_undir.iter().map(|t| (EdgeDirection::Undirected, t));
        for (d, (from, edge, to)) in dir.chain(undir) {
            match ends.get_mut(edge.0) {
                Some(e) => e.push((d, from.0, to.0)),
                None => stray.push((edge.0, d, from.0, to.0)),
            }
        }
        (ends, stray)
    }

    /// The label names of an element, sorted. `None` for a label the interner does not know.
    pub(crate) fn label_names<'a>(&'a self, elem: &'a GElem) -> Vec<Option<&'a str>> {
        let mut names: Vec<_> = elem
            .labels
            .0
            .iter()
            .map(|l| self.labels.try_resolve(&l.0))
            .collect();
        names.sort_unstable();
        names
    }
}
