use crate::{BindingsName, Value};
use hashbrown::hash_table::Entry;
use hashbrown::HashTable;
use partiql_graph_store::{Elem, ElemKey, GraphStoreHandle};
use std::any::{Any, TypeId};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::{Debug, Formatter};
use std::hash::{BuildHasher, RandomState};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use thiserror::Error;

pub use canonical::GraphPayload;
pub use index::{EdgeEnds, GraphIndex, Step};
pub use partiql_graph_store::{Adjacent, EdgeDirection};
pub use store::property_value;
pub use tables::{ElementIds, TopologyBuilder};
pub use topology::GraphTopology;
use topology::{offset, Elements};

mod canonical;
mod index;
#[cfg(feature = "serde")]
mod serde_impl;
mod store;
mod tables;
mod tally;
#[cfg(test)]
mod tests;
mod topology;

/// Counters that this workspace's tests read. Unstable, and not part of the API.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod graph_test_support {
    /// How many adjacency indexes this thread has built.
    pub fn index_builds() -> usize {
        super::index::builds()
    }
}

/// A graph value.
///
/// Equality, hashing and ordering of a [`Graph::Simple`] are structural; they do not depend on the order in which
/// elements or labels were added. See [`SimpleGraph`] for the rules.
///
/// With the `serde` feature, a [`Graph::Simple`] serializes in the shape of the Ion `$graph::` literal:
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
///   does.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Graph {
    /// A graph in memory.
    Simple(Rc<SimpleGraph>),
    /// A graph in a store of another kind, which graph patterns read as they match.
    ///
    /// It equals only the same store: two stores are compared by identity, never by what they
    /// hold. It has no literal form, so it does not serialize.
    Store(GraphStoreHandle),
}

impl From<SimpleGraph> for Graph {
    fn from(graph: SimpleGraph) -> Self {
        Graph::Simple(Rc::new(graph))
    }
}

impl From<GraphStoreHandle> for Graph {
    fn from(store: GraphStoreHandle) -> Self {
        Graph::Store(store)
    }
}

/// The id of a node in a graph: its position among the graph's nodes, in the order they were
/// added.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct GNodeId(u32);

impl GNodeId {
    /// The node at position `index`.
    pub const fn new(index: u32) -> Self {
        GNodeId(index)
    }

    /// The node's position among the graph's nodes.
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// The id of an edge in a graph: its position among the graph's edges, in the order they were
/// added.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct GEdgeId(u32);

impl GEdgeId {
    /// The edge at position `index`.
    pub const fn new(index: u32) -> Self {
        GEdgeId(index)
    }

    /// The edge's position among the graph's edges.
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// A label of a graph: its position in the graph's label table, which is sorted by name. So
/// within one graph, label ids order as their names do. An id means nothing in another graph.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct GLabelId(u32);

impl GLabelId {
    /// The label at position `index` of a label table.
    pub const fn new(index: u32) -> Self {
        GLabelId(index)
    }

    /// The label's position in its graph's label table.
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// The index of an element variable among the variables a graph pattern declares, in the
/// order it declares them.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct GraphVarIndex(pub usize);

/// A node or an edge of a [`GraphTopology`], by its position among the graph's nodes or edges.
/// Nodes order before edges.
pub type GElemRef = Elem<GNodeId, GEdgeId>;

/// The graph an element is in, as an expression of a match reads it.
#[derive(Copy, Clone, Debug)]
#[non_exhaustive]
pub enum MatchedGraph<'a> {
    /// The topology of a graph in memory.
    Topology(&'a GraphTopology),
    /// A graph in a store.
    Store(&'a GraphStoreHandle),
}

/// What an element variable is bound to in one match of a graph pattern: an element of a
/// graph, or nothing. It borrows the graph, and only lives while an expression is evaluated.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct GElemBinding<'a> {
    graph: MatchedGraph<'a>,
    elem: Option<ElemKey>,
    payload: Option<Cow<'a, Value>>,
}

impl<'a> GElemBinding<'a> {
    /// `elem` of `graph`, with its `payload`, or no element (an unbound variable) when `elem` is
    /// `None`.
    pub fn new(
        graph: MatchedGraph<'a>,
        elem: Option<ElemKey>,
        payload: Option<Cow<'a, Value>>,
    ) -> Self {
        GElemBinding {
            graph,
            elem,
            payload,
        }
    }

    /// The element, or `None` when the variable is not bound.
    pub fn elem(&self) -> Option<ElemKey> {
        self.elem
    }

    /// The element's graph.
    pub fn graph(&self) -> MatchedGraph<'a> {
        self.graph
    }

    /// The element's payload, if it has one. For a graph in a store, it may hold only the
    /// properties that the match reads.
    pub fn payload(&self) -> Option<&Cow<'a, Value>> {
        self.payload.as_ref()
    }
}

/// What a path variable is bound to in one match of a graph pattern: the path its path pattern
/// matched (SQL/PGQ §10.11). A path is never a value.
#[derive(Copy, Clone, Debug)]
#[non_exhaustive]
pub struct GPathBinding {
    edges: usize,
}

impl GPathBinding {
    /// A path with `edges` edges.
    pub fn new(edges: usize) -> Self {
        GPathBinding { edges }
    }

    /// The number of edges of the path (§6.10 GR 2).
    pub fn edge_count(&self) -> usize {
        self.edges
    }
}

/// A 'simple' graph of nodes and edges in both directed and undirected graphs: a shared
/// [`GraphTopology`] and one optional payload per element.
///
/// Build one with [`GraphBuilder`] or [`SimpleGraph::try_from_spec`]. A graph never changes
/// once built, so its topology, with its adjacency index, is built once.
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
/// - Bags and tuples compare as multisets.
///
/// Hashing and ordering agree with this equality. Graphs order by node count, then edge count,
/// then their elements sorted by id; the order is total.
pub struct SimpleGraph {
    topology: Arc<GraphTopology>,
    /// One payload per element: the nodes in order, then the edges.
    payloads: Box<[Option<Value>]>,
    /// What callers derive from this graph value and keep with it ([`SimpleGraph::derived`]).
    derived: Derived,
}

/// One value of each type that callers keep with a graph value, by type (EXPERIMENTAL). A
/// graph value of another engine, such as `partiql-vm`'s, keeps one too, so the same derived
/// types serve both.
#[derive(Default)]
pub struct Derived(Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>);

impl Derived {
    /// The `T` kept here; the first call for a `T` makes it with `T::default()`.
    pub fn get<T: Any + Default + Send + Sync>(&self) -> Arc<T> {
        let mut derived = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let value = derived
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Arc::new(T::default()))
            .clone();
        drop(derived);
        value
            .downcast::<T>()
            .expect("the entry for TypeId::of::<T>() holds a T")
    }

    /// Keeps `value` here, in the place of any other `T`.
    pub fn put<T: Any + Default + Send + Sync>(&self, value: T) {
        let mut derived = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        derived.insert(TypeId::of::<T>(), Arc::new(value));
    }
}

impl SimpleGraph {
    /// The graph's ids, labels, edge ends, adjacency index and order.
    pub fn topology(&self) -> &Arc<GraphTopology> {
        &self.topology
    }

    /// The payload of `elem`, if it has one. `None` also for an element the graph does not
    /// have.
    pub fn payload(&self, elem: GElemRef) -> Option<&Value> {
        self.topology
            .position(elem)
            .and_then(|i| self.payloads.get(i))
            .and_then(Option::as_ref)
    }

    /// Every element's payload: the nodes in order, then the edges.
    pub fn payloads(&self) -> &[Option<Value>] {
        &self.payloads
    }

    /// The graph of `topology` with `payloads`, one per element in element order: the nodes,
    /// then the edges. The topology is shared, not copied, so its index is not built again.
    ///
    /// # Errors
    /// [`GraphBuildError::PayloadCountMismatch`] if there is not one payload per element.
    pub fn try_from_parts(
        topology: Arc<GraphTopology>,
        payloads: Box<[Option<Value>]>,
    ) -> Result<Self, GraphBuildError> {
        let elements = topology.node_count() + topology.edge_count();
        if payloads.len() != elements {
            return Err(GraphBuildError::PayloadCountMismatch {
                elements,
                payloads: payloads.len(),
            });
        }
        Ok(SimpleGraph {
            topology,
            payloads,
            derived: Derived::default(),
        })
    }

    /// The topology and the payloads that [`Self::try_from_parts`] makes this graph of. What is
    /// derived from the graph is dropped.
    #[must_use]
    pub fn into_parts(self) -> (Arc<GraphTopology>, Box<[Option<Value>]>) {
        (self.topology, self.payloads)
    }

    /// The `T` kept with this graph value. EXPERIMENTAL: this may change or go without notice.
    /// The first call for a `T` makes it with `T::default()`, and every later call gets the
    /// same one.
    ///
    /// A caller keeps here what it derives from the graph, such as an index of a property's
    /// values, so that it is built once per graph value and not once per plan. A graph never
    /// changes, so what is derived from it stays right. It depends on the payloads, which
    /// graph values that share a topology need not share, so it is kept with the value, not
    /// the topology. Each caller should use a private type for `T`. `T` lives as long as the
    /// graph value and is dropped with it. Equality, hashing, ordering, `Debug` and
    /// serialization ignore it.
    ///
    /// A graph value is shared through an `Rc` today, so one thread reaches it. The slot is a
    /// `Mutex`, and `T` must be `Send + Sync`, so that it stays sound when graph values can be
    /// shared across threads.
    pub fn derived<T: Any + Default + Send + Sync>(&self) -> Arc<T> {
        self.derived.get()
    }

    /// The payload slot of `elem`, `&None` for an element the graph does not have.
    pub(crate) fn payload_slot(&self, elem: GElemRef) -> &Option<Value> {
        const NONE: &Option<Value> = &None;
        self.topology
            .position(elem)
            .and_then(|i| self.payloads.get(i))
            .unwrap_or(NONE)
    }
}

impl Debug for SimpleGraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let t = &self.topology;
        let elem = |e: GElemRef| DebugGElem(self, e);
        f.debug_struct("SimpleGraph")
            .field(
                "nodes",
                &DebugList(t.nodes().map(GElemRef::Node).map(elem).collect()),
            )
            .field(
                "edges",
                &DebugList(t.edges().map(GElemRef::Edge).map(elem).collect()),
            )
            .finish()
    }
}

struct DebugList<'a>(Vec<DebugGElem<'a>>);

impl Debug for DebugList<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(&self.0).finish()
    }
}

/// Wrapper to debug output an element.
struct DebugGElem<'a>(&'a SimpleGraph, GElemRef);

impl Debug for DebugGElem<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let DebugGElem(g, e) = *self;
        let t = &g.topology;
        let labels: Vec<_> = t.label_names(e).collect();
        let (name, index) = match e {
            GElemRef::Node(n) => ("node", n.index()),
            GElemRef::Edge(e) => ("edge", e.index()),
        };
        let mut s = f.debug_struct(name);
        s.field("index", &index)
            .field("id", &t.id(e).unwrap_or_default())
            .field("value", g.payload_slot(e))
            .field("labels", &labels);
        if let GElemRef::Edge(edge) = e {
            s.field("ends", &t.ends(edge));
        }
        s.finish()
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
    /// [`TopologyBuilder`] got a node after an edge.
    #[error("graph has node '{0}' after an edge; add every node first")]
    NodeAfterEdge(String),
    /// The parallel vectors given to [`SimpleGraph::try_from_spec`] have different lengths.
    #[error("graph spec vectors have different lengths")]
    SpecLengthMismatch,
    /// The graph has more of something than a graph value can hold: elements, bytes of ids,
    /// adjacency entries, labeled adjacency entries, element labels or bytes of label names.
    #[error("graph has more than {limit} {what}, more than a graph value can hold")]
    TooLarge { what: &'static str, limit: u64 },
    /// [`SimpleGraph::try_from_parts`] got a number of payloads other than the topology's
    /// number of elements.
    #[error("graph has {elements} elements but {payloads} payloads")]
    PayloadCountMismatch { elements: usize, payloads: usize },
}

/// The nodes or the edges of a [`GraphBuilder`], in the order they were added.
///
/// An offset past `u32::MAX` is kept as `u32::MAX`. The build checks the lengths before it uses
/// what the offsets point to, so such a graph is only ever an error.
#[derive(Debug)]
struct Pending<P> {
    /// The ids, one after another.
    ids: String,
    /// Where each id starts in `ids`, and the end of the last.
    id_offsets: Vec<u32>,
    /// The labels as given, as positions in [`GraphBuilder::label_names`].
    labels: Vec<GLabelId>,
    /// Where the labels of each element start in `labels`, and the end of the last.
    label_offsets: Vec<u32>,
    payloads: Vec<Option<P>>,
}

impl<P> Pending<P> {
    fn new() -> Self {
        Pending {
            ids: String::new(),
            id_offsets: vec![0],
            labels: vec![],
            label_offsets: vec![0],
            payloads: vec![],
        }
    }

    fn len(&self) -> usize {
        self.payloads.len()
    }

    fn id(&self, at: usize) -> &str {
        let offset = |at: usize| self.id_offsets.get(at).map_or(0, |end| *end as usize);
        self.ids.get(offset(at)..offset(at + 1)).unwrap_or_default()
    }

    /// Adds an element with these labels.
    fn push(&mut self, id: &str, labels: impl IntoIterator<Item = GLabelId>, payload: Option<P>) {
        self.ids.push_str(id);
        self.id_offsets.push(offset(self.ids.len()));
        self.labels.extend(labels);
        self.label_offsets.push(offset(self.labels.len()));
        self.payloads.push(payload);
    }

    /// Adds every element of `other`.
    fn append(&mut self, mut other: Self) {
        let after = |offsets: &mut Vec<u32>, more: Vec<u32>, start: usize| {
            offsets.reserve_exact(more.len() - 1);
            offsets.extend(more[1..].iter().map(|end| offset(start + *end as usize)));
        };
        after(&mut self.id_offsets, other.id_offsets, self.ids.len());
        self.ids.reserve_exact(other.ids.len());
        self.ids.push_str(&other.ids);
        drop(other.ids);
        let start = self.labels.len();
        after(&mut self.label_offsets, other.label_offsets, start);
        self.labels.reserve_exact(other.labels.len());
        self.labels.append(&mut other.labels);
        self.payloads.reserve_exact(other.payloads.len());
        self.payloads.append(&mut other.payloads);
    }
}

/// An end of an edge that was added before its node.
#[derive(Debug)]
struct OpenEnd {
    edge: usize,
    is_from: bool,
    node: String,
}

/// Builds a graph with payloads of type `P`: a [`SimpleGraph`] for `Value` payloads, or a
/// [`GraphTopology`] and its payloads for any other.
///
/// [`GraphBuilder::node`] and [`GraphBuilder::edge`] only record elements; the build checks
/// them, so edges may be added before their endpoints. Elements keep the order in which they
/// were added. The build makes the adjacency index once.
///
/// The builder keeps the ids in one buffer, each label name once, and the ends of an edge as
/// numbers. An edge takes the least memory when its nodes are added first.
///
/// ```
/// use partiql_value::{EdgeDirection, GElemRef, GNodeId, GraphBuilder, Value};
/// let graph = GraphBuilder::new()
///     .node("a", ["Person"], Some(Value::from(1)))
///     .node("b", ["Person"], None)
///     .edge("e", "a", "b", ["Knows"], None, EdgeDirection::Directed)
///     .build()
///     .expect("a valid graph");
/// let a = GElemRef::Node(GNodeId::new(0));
/// assert_eq!(graph.topology().id(a), Some("a"));
/// assert_eq!(graph.payload(a), Some(&Value::from(1)));
/// ```
#[derive(Debug)]
pub struct GraphBuilder<P = Value> {
    nodes: Pending<P>,
    edges: Pending<P>,
    /// The ends of each edge. One that is in `open_ends` holds node 0 until the build.
    ends: Vec<EdgeEnds>,
    /// The ends whose nodes were not there yet, in the order they were added.
    open_ends: Vec<OpenEnd>,
    /// Every label name, with its position in the order the names were first given.
    label_names: HashMap<String, GLabelId>,
    /// The position of each node, found by the node's id.
    positions: HashTable<u32>,
    hasher: RandomState,
    /// The first id that a second node was given.
    duplicate_node: Option<String>,
}

impl Default for GraphBuilder<Value> {
    fn default() -> Self {
        GraphBuilder::with_payload_type()
    }
}

impl GraphBuilder<Value> {
    /// An empty builder; the same as [`GraphBuilder::default`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Checks the elements and builds the graph.
    ///
    /// # Errors
    /// [`GraphBuildError::DuplicateId`] if two elements share an id,
    /// [`GraphBuildError::UnknownEndpoint`] if an edge's endpoint is not a node, and
    /// [`GraphBuildError::TooLarge`] for a graph past a `u32` limit.
    pub fn build(self) -> Result<SimpleGraph, GraphBuildError> {
        let (topology, payloads) = self.build_parts()?;
        Ok(SimpleGraph {
            topology,
            payloads,
            derived: Derived::default(),
        })
    }
}

impl<P> GraphBuilder<P> {
    /// An empty builder for payloads of type `P`.
    #[must_use]
    pub fn with_payload_type() -> Self {
        GraphBuilder {
            nodes: Pending::new(),
            edges: Pending::new(),
            ends: vec![],
            open_ends: vec![],
            label_names: HashMap::new(),
            positions: HashTable::new(),
            hasher: RandomState::new(),
            duplicate_node: None,
        }
    }

    /// The position of `label` among the names, where a new name goes last.
    fn label(names: &mut HashMap<String, GLabelId>, label: impl Into<String>) -> GLabelId {
        let label = label.into();
        match names.get(&label) {
            Some(at) => *at,
            None => {
                let at = GLabelId(offset(names.len()));
                names.insert(label, at);
                at
            }
        }
    }

    /// The node with id `id`, if it is added.
    fn node_at(&self, id: &str) -> Option<GNodeId> {
        let same = |at: &u32| self.nodes.id(*at as usize) == id;
        let at = self.positions.find(self.hasher.hash_one(id), same)?;
        Some(GNodeId(*at))
    }

    /// Adds a node.
    #[must_use]
    pub fn node<I, L>(mut self, id: impl Into<String>, labels: I, payload: Option<P>) -> Self
    where
        I: IntoIterator<Item = L>,
        L: Into<String>,
    {
        let id = id.into();
        let names = &mut self.label_names;
        let labels = labels.into_iter().map(|label| Self::label(names, label));
        self.nodes.push(&id, labels, payload);
        let at = offset(self.nodes.len() - 1);
        let (nodes, hasher) = (&self.nodes, &self.hasher);
        let entry = self.positions.entry(
            hasher.hash_one(id.as_str()),
            |other| nodes.id(*other as usize) == id,
            |other| hasher.hash_one(nodes.id(*other as usize)),
        );
        match entry {
            Entry::Vacant(entry) => {
                entry.insert(at);
            }
            Entry::Occupied(_) => {
                self.duplicate_node.get_or_insert(id);
            }
        }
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
        payload: Option<P>,
        direction: EdgeDirection,
    ) -> Self
    where
        I: IntoIterator<Item = L>,
        L: Into<String>,
    {
        let mut end = |node: String, is_from| {
            self.node_at(&node).unwrap_or_else(|| {
                let edge = self.edges.len();
                self.open_ends.push(OpenEnd {
                    edge,
                    is_from,
                    node,
                });
                GNodeId(0)
            })
        };
        let (from, to) = (end(from.into(), true), end(to.into(), false));
        self.ends.push(EdgeEnds {
            from,
            to,
            direction,
        });
        let names = &mut self.label_names;
        let labels = labels.into_iter().map(|label| Self::label(names, label));
        self.edges.push(&id.into(), labels, payload);
        self
    }

    /// Checks the elements and builds the topology, with the payloads in element order: the
    /// nodes, then the edges.
    ///
    /// # Errors
    /// As [`GraphBuilder::build`].
    #[allow(clippy::type_complexity)]
    pub fn build_parts(self) -> Result<(Arc<GraphTopology>, Box<[Option<P>]>), GraphBuildError> {
        self.build_within(u64::from(u32::MAX))
    }

    /// As [`Self::build_parts`], with `limit` in place of `u32::MAX` for every count, so tests
    /// can reach it.
    #[allow(clippy::type_complexity)]
    pub(crate) fn build_within(
        mut self,
        limit: u64,
    ) -> Result<(Arc<GraphTopology>, Box<[Option<P>]>), GraphBuildError> {
        let check = |what: &'static str, count: u64| {
            if count > limit {
                Err(GraphBuildError::TooLarge { what, limit })
            } else {
                Ok(())
            }
        };
        let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        check("elements", count(self.nodes.len() + self.edges.len()))?;
        let id_bytes = self.nodes.ids.len() + self.edges.ids.len();
        check("bytes of element ids", count(id_bytes))?;
        if let Some(id) = self.duplicate_node.take() {
            return Err(GraphBuildError::DuplicateId(id));
        }
        self.check_edge_ids()?;
        for OpenEnd {
            edge,
            is_from,
            node,
        } in std::mem::take(&mut self.open_ends)
        {
            let Some(at) = self.node_at(&node) else {
                let edge = self.edges.id(edge).to_string();
                return Err(GraphBuildError::UnknownEndpoint { edge, node });
            };
            let ends = &mut self.ends[edge];
            *(if is_from {
                &mut ends.from
            } else {
                &mut ends.to
            }) = at;
        }
        let GraphBuilder {
            nodes: mut elements,
            edges,
            ends,
            label_names,
            positions,
            ..
        } = self;
        drop(positions);

        // Labels are counted as given, before an element's duplicate labels are dropped. That
        // can only overcount, so a graph within the limits always fits.
        let entries = ends.iter().map(index::entries);
        check("adjacency entries", entries.clone().sum())?;
        let labeled = entries
            .zip(edges.label_offsets.windows(2))
            .fold(0u64, |sum, (n, of_edge)| {
                sum.saturating_add(n * u64::from(of_edge[1] - of_edge[0]))
            });
        // Each label of an edge has an entry or two. Offsets that did not fit count too few.
        let labeled = labeled.max(count(edges.labels.len()));
        check("labeled adjacency entries", labeled)?;
        let labels = elements.labels.len() + edges.labels.len();
        check("element labels", count(labels))?;

        elements.append(edges);
        let Pending {
            ids,
            id_offsets,
            labels: mut elem_labels,
            label_offsets: mut elem_label_offsets,
            payloads,
        } = elements;
        // From the order in which the names were given to the order of the names
        let mut names: Vec<(String, GLabelId)> = label_names.into_iter().collect();
        names.sort_unstable();
        let mut sorted = vec![GLabelId(0); names.len()];
        for (at, (_, given)) in names.iter().enumerate() {
            sorted[given.index()] = GLabelId(offset(at));
        }
        let names: Vec<String> = names.into_iter().map(|(name, _)| name).collect();
        // Each element's labels, sorted and distinct, moved up to where the last ones end
        let (mut start, mut kept) = (0, 0);
        for end in &mut elem_label_offsets[1..] {
            let of_elem = start..*end as usize;
            for label in &mut elem_labels[of_elem.clone()] {
                *label = sorted[label.index()];
            }
            elem_labels[of_elem.clone()].sort_unstable();
            start = of_elem.end;
            let first = kept;
            for at in of_elem {
                if kept == first || elem_labels[kept - 1] != elem_labels[at] {
                    elem_labels[kept] = elem_labels[at];
                    kept += 1;
                }
            }
            *end = offset(kept);
        }
        elem_labels.truncate(kept);
        let elements = Elements {
            ids,
            id_offsets,
            elem_label_offsets,
            elem_labels,
            ends,
        };
        let topology = GraphTopology::assemble(&names, elements, limit)?;
        Ok((Arc::new(topology), payloads.into_boxed_slice()))
    }

    /// Checks that no edge has the id of a node or of another edge.
    fn check_edge_ids(&self) -> Result<(), GraphBuildError> {
        let mut edges: HashTable<u32> = HashTable::with_capacity(self.edges.len());
        for at in 0..self.edges.len() {
            let id = self.edges.id(at);
            let entry = edges.entry(
                self.hasher.hash_one(id),
                |other| self.edges.id(*other as usize) == id,
                |other| self.hasher.hash_one(self.edges.id(*other as usize)),
            );
            match entry {
                Entry::Vacant(entry) if self.node_at(id).is_none() => {
                    entry.insert(offset(at));
                }
                _ => return Err(GraphBuildError::DuplicateId(id.to_string())),
            }
        }
        Ok(())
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
}

impl GraphPayload for Value {
    fn payload_cmp(&self, other: &Self) -> std::cmp::Ordering {
        crate::canonical::value_cmp(self, other)
    }

    fn payload_hash<H: std::hash::Hasher>(&self, state: &mut H) {
        crate::canonical::value_hash(self, state);
    }

    fn has_field(&self, name: &BindingsName<'_>) -> bool {
        match self {
            Value::Tuple(tuple) => tuple.get(name).is_some(),
            _ => false,
        }
    }
}
