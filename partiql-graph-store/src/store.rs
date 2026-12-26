//! The [`GraphStore`] trait and its types.

use std::borrow::Cow;
use std::error::Error;
use std::fmt::{Debug, Display, Formatter};
use std::hash::Hash;
use std::ops::ControlFlow;

/// A node, edge, label or property key of a store: a small value the store chooses, which fits
/// in 64 bits. Its order is the store's own; it breaks ties between shortest paths.
///
/// A key is valid for one state of the store: PartiQL never keeps one past the query.
pub trait StoreKey: Copy + Ord + Hash + Debug + Send + Sync + 'static {
    /// The key as 64 bits. Two different keys give different numbers, in the same order.
    fn to_u64(self) -> u64;
    /// The key that [`Self::to_u64`] gives `raw` for, or `None` for a number that is no key.
    fn from_u64(raw: u64) -> Option<Self>;
}

impl StoreKey for u32 {
    fn to_u64(self) -> u64 {
        u64::from(self)
    }
    fn from_u64(raw: u64) -> Option<Self> {
        u32::try_from(raw).ok()
    }
}

impl StoreKey for u64 {
    fn to_u64(self) -> u64 {
        self
    }
    fn from_u64(raw: u64) -> Option<Self> {
        Some(raw)
    }
}

/// A node or an edge, by its key. Nodes order before edges.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum Elem<N, E> {
    /// A node.
    Node(N),
    /// An edge.
    Edge(E),
}

/// An element of the store `S`.
pub type StoreElem<S> = Elem<<S as GraphStore>::Node, <S as GraphStore>::Edge>;

/// An element of any store, by its key's 64 bits ([`StoreKey::to_u64`]).
pub type ElemKey = Elem<u64, u64>;

impl<N: StoreKey, E: StoreKey> Elem<N, E> {
    /// The element with its key as 64 bits.
    pub fn to_key(self) -> ElemKey {
        match self {
            Elem::Node(n) => Elem::Node(n.to_u64()),
            Elem::Edge(e) => Elem::Edge(e.to_u64()),
        }
    }

    /// The element whose [`Self::to_key`] is `key`, if there is one.
    pub fn from_key(key: ElemKey) -> Option<Self> {
        Some(match key {
            Elem::Node(n) => Elem::Node(N::from_u64(n)?),
            Elem::Edge(e) => Elem::Edge(E::from_u64(e)?),
        })
    }
}

/// Whether a label is asked for on nodes or on edges. A store may keep the two apart.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
pub enum ElemKind {
    /// A node's label.
    Node,
    /// An edge's label.
    Edge,
}

/// The edges at one node, seen from that node.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum Adjacent {
    /// Directed edges whose source is the node.
    Out,
    /// Directed edges whose destination is the node.
    In,
    /// Undirected edges with the node as an endpoint.
    Undirected,
}

/// Whether an edge is directed or undirected.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum EdgeDirection {
    /// The edge goes from its first endpoint (the source) to its second (the destination).
    Directed,
    /// The edge connects its two endpoints with no direction; their order does not matter.
    Undirected,
}

/// The endpoints and direction of an edge.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
pub struct EdgeEnds<N> {
    /// The source of a directed edge; the first endpoint of an undirected one.
    pub from: N,
    /// The destination of a directed edge; the second endpoint of an undirected one.
    pub to: N,
    /// Whether the edge is directed.
    pub direction: EdgeDirection,
}

/// What [`GraphStore::count_edges_by_labels`] tells apart besides labels: how many matches an edge
/// gives a step from one end to the other depends on it.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub struct EdgeShape {
    /// Whether the edge is directed.
    pub direction: EdgeDirection,
    /// Whether the edge has one node at both ends.
    pub self_loop: bool,
}

/// A property's value at one element. `N` is the store's [`GraphStore::Native`].
#[derive(Debug)]
#[non_exhaustive]
pub enum PropRead<'a, N: ?Sized> {
    /// The element does not have the property. The query reads `MISSING`.
    Missing,
    /// The property is there and is null. The query reads `NULL`.
    Null,
    /// One scalar.
    Scalar(ScalarRef<'a>),
    /// A property with several values, in no order. The query reads a bag.
    Bag(Vec<ScalarRef<'a>>),
    /// The store's own value.
    Native(&'a N),
}

/// A scalar a store returns.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ScalarRef<'a> {
    /// A BOOLEAN.
    Bool(bool),
    /// An integer.
    Int(i64),
    /// Past `i64::MAX` the query reads a DECIMAL.
    UInt(u64),
    /// A DOUBLE. It may be infinite or not a number.
    Float(f64),
    /// `mantissa / 10^scale`. One with more digits than PartiQL keeps stops the query.
    Decimal { mantissa: i128, scale: u32 },
    /// Nanoseconds from 1970-01-01T00:00:00. With an offset they count from that instant in UTC,
    /// and the query reads a TIMESTAMP WITH TIME ZONE at the offset. With none they count local
    /// time, and the query reads a TIMESTAMP.
    Timestamp {
        nanos: i128,
        offset_minutes: Option<i16>,
    },
    /// Text, borrowed when the store can lend it, or owned when it cannot, such as text read
    /// under a lock.
    Str(Cow<'a, str>),
}

/// What [`GraphStore::seed`] looks up.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SeedKey<'a> {
    /// An integer literal. It equals a value of any numeric type with the same number.
    Int(i64),
    /// A string literal, compared exactly.
    Str(&'a str),
}

/// The [`GraphStore::Native`] of a store with no values of its own. It has no values.
#[derive(Debug, Copy, Clone)]
pub enum NoNative {}

/// Why a store could not answer. It stops the query with an error in every mode.
///
/// It holds no text of the store's, so nothing the store holds can reach a query's error
/// message. A store that wants the cause kept logs it before it returns this. The query's error
/// has nothing that points to that log entry.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StoreError {
    /// A read failed.
    Failed,
    /// The store broke a rule of [`GraphStore`]; the text says which.
    Contract(&'static str),
}

impl Display for StoreError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Failed => f.write_str("the graph store failed"),
            StoreError::Contract(rule) => write!(f, "the graph store broke its contract: {rule}"),
        }
    }
}

impl Error for StoreError {}

/// A property graph that graph patterns are matched against.
///
/// # Rules
///
/// - **One edge, one key.** An edge has the same key read from either end, and read as `Out` and
///   as `In` for a directed self-loop. Matching compares keys to find a repeated edge.
///   Two parallel edges have two keys. A store with no 64-bit identity for an edge can number
///   the edges it returns, and keep the numbers for as long as the store value lives.
/// - **One state.** A store value answers every call from one state of the graph, and gives
///   nodes and steps in the same order each time. A store that changes is wrapped once per
///   state, for example once per query.
/// - **No lock between calls.** Every method returns before the next is called, and what it
///   returns may be owned, so a store may take a lock inside a call and drop it at the end.
///   PartiQL does not call the store from inside a callback, unless the store sets
///   [`Self::REENTRANT`].
/// - **Stopping.** A callback that returns `Break` wants no more. The store returns `Ok(())`
///   soon after. PartiQL counts the work of each item in the callback and breaks when the
///   query's budget (`max_graph_bindings`) is spent; the store never counts it. The properties
///   of one element ([`Self::for_each_prop`]) are not counted, as in a graph value.
///
/// # What a query checks
///
/// A query stops with [`StoreError::Contract`] at a key that does not read back, and at a
/// [`Self::seed`] list that is out of order. It does not look for any other broken rule, such as a
/// neighbor that is not at the edge's other end or an edge given twice: that would read the store
/// again at each step. A store that breaks one gives wrong rows and no error, so run
/// `testkit::check_store` in its tests. It checks the rules over a whole graph.
///
/// # Names that ignore case
///
/// A query that reads a property by an unquoted name reads the first property of the element that
/// matches ignoring case, in the order of [`Self::for_each_prop`]. So a store lists the properties
/// of an element in one fixed order, as the attributes of a struct have one. When the store has
/// several properties that match, PartiQL lists the element's properties to find the first, and
/// does not use [`Self::seed`]. A quoted name is exact.
///
/// The trait asks for neither `Send` nor `Sync`. A store behind a [`GraphStoreHandle`] needs both.
pub trait GraphStore: 'static {
    type Node: StoreKey;
    type Edge: StoreKey;
    type Label: StoreKey;
    type Prop: StoreKey;
    /// The store's own values, which [`PropRead::Native`] lends. A store behind a
    /// [`GraphStoreHandle`] has none: [`NoNative`].
    type Native: ?Sized + Debug;

    /// Whether a callback may call the store. With `false`, PartiQL collects what a callback is
    /// given and reads more only after the call returns.
    const REENTRANT: bool = false;

    /// The number of nodes.
    fn node_count(&self) -> u64;

    /// The label `name` of nodes or of edges, compared exactly. `None` when no such element has
    /// it. PartiQL asks once per label of a pattern, and once per label each time it evaluates an
    /// `IS LABELED`.
    fn label(&self, name: &str, kind: ElemKind) -> Result<Option<Self::Label>, StoreError>;

    /// The property `name`, compared exactly. `None` when no element has it. PartiQL asks once
    /// per property of a match.
    fn prop(&self, name: &str) -> Result<Option<Self::Prop>, StoreError>;

    /// Calls `f` with every property's name and key, in any order. PartiQL calls it once per
    /// match that reads a property by an unquoted name, which ignores case.
    fn for_each_prop_name<F>(&self, f: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, Self::Prop) -> ControlFlow<()>;

    /// Whether `elem` has `label`.
    fn has_label(&self, elem: StoreElem<Self>, label: Self::Label) -> Result<bool, StoreError>;

    /// Whether `elem` has at least one label.
    fn has_any_label(&self, elem: StoreElem<Self>) -> Result<bool, StoreError>;

    /// The ends of `edge`.
    fn ends(&self, edge: Self::Edge) -> Result<EdgeEnds<Self::Node>, StoreError>;

    /// Calls `f` with every node, each once.
    fn for_each_node<F>(&self, f: F) -> Result<(), StoreError>
    where
        F: FnMut(Self::Node) -> ControlFlow<()>;

    /// Calls `f` with every node that has `label`, each once and in the order
    /// [`Self::for_each_node`] gives them, from a list the store keeps. `None`, with `f` not
    /// called, when the store keeps none; matching then reads every node and tests its label.
    ///
    /// Matching does not test the label of a node given here, and charges nothing for the nodes
    /// not given. So a list with a node that does not have the label, that leaves one out, or that
    /// gives one twice gives wrong rows. `testkit::check_store` finds that. A store gives `None` for
    /// every call or for none. The default is `None`.
    fn for_each_labeled_node<F>(&self, label: Self::Label, f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(Self::Node) -> ControlFlow<()>,
    {
        let _ = (label, f);
        None
    }

    /// Calls `f` with each edge at `node` in direction `dir`, and the node at its other end:
    /// `node` itself for a self-loop. With a `label`, only the edges that have it. Each edge
    /// comes once.
    fn for_each_neighbor<F>(
        &self,
        node: Self::Node,
        dir: Adjacent,
        label: Option<Self::Label>,
        f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(Self::Edge, Self::Node) -> ControlFlow<()>;

    /// The number of edges [`Self::for_each_neighbor`] gives, when the store can tell for less
    /// than it costs to give them to PartiQL. The store may keep the number, or read the node's
    /// edges for it, and [`Self::degree_reads_edges`] says which. A count of matches then does not
    /// list the edges of its last step. Where the store reads no edge for the number, some counts
    /// list no edge at all.
    ///
    /// A store gives `None` for every call or for none. The default is `None`. Matching takes an
    /// answer to mean that the store has an index of the node's edges in `dir`, and may read edges
    /// backward to save work.
    fn degree(
        &self,
        node: Self::Node,
        dir: Adjacent,
        label: Option<Self::Label>,
    ) -> Option<Result<u64, StoreError>> {
        let _ = (node, dir, label);
        None
    }

    /// Whether [`Self::degree`] reads a record for each edge it counts. The default is `true`: the
    /// query's budget is charged one unit for each edge, as when the edges are listed. A store that
    /// keeps the number, or finds it without reading the edges, gives `false`, and each answer is
    /// one unit.
    ///
    /// The charge comes after the answer, so one call may read all the edges of a node when the
    /// budget has room for fewer. A store for which that is too much gives no degree.
    fn degree_reads_edges(&self) -> bool {
        true
    }

    /// The value of `prop` at `elem`.
    fn read(
        &self,
        elem: StoreElem<Self>,
        prop: Self::Prop,
    ) -> Result<PropRead<'_, Self::Native>, StoreError>;

    /// Calls `f` with the name and value of each property `elem` has, each once, and in the same
    /// order each time. An unquoted name, which ignores case, reads the first property that matches,
    /// so with another order a query would give another value. An element with none reads as `MISSING` where a query reads the whole element.
    fn for_each_prop<F>(&self, elem: StoreElem<Self>, f: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, PropRead<'_, Self::Native>) -> ControlFlow<()>;

    /// A string that no other element of the store has, nodes and edges together: the value of
    /// `ELEMENT_ID`.
    fn element_id(&self, elem: StoreElem<Self>) -> Result<Cow<'_, str>, StoreError>;

    /// Calls `f` with every node whose `prop` equals `key`, in increasing key order, each once,
    /// from an index. `None`, with `f` not called, when the store has no index that answers
    /// exactly; matching then tests every node.
    ///
    /// Equality is PartiQL's: `5` equals `5.0`. A node whose `prop` is a bag never matches. A
    /// store that orders or compares a type another way gives `None` for a property of that
    /// type. A node left out by mistake is missing from the results. The default is `None`.
    fn seed<F>(&self, prop: Self::Prop, key: SeedKey<'_>, f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(Self::Node) -> ControlFlow<()>,
    {
        let _ = (prop, key, f);
        None
    }

    /// Calls `f` with the labels of a group of nodes and the number of nodes in it, for groups
    /// that hold each node once. The nodes of a group have exactly the labels given, each listed
    /// once. A group with no labels holds the nodes that have none. Two groups may have the same
    /// labels.
    ///
    /// `None`, with `f` not called, when the store does not keep such counts; a count of nodes
    /// then reads every node. A query is charged for each group, so a store that would give about
    /// as many groups as it has nodes gains nothing, and may give `None`. The default is `None`.
    fn count_nodes_by_labels<F>(&self, f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(&[Self::Label], u64) -> ControlFlow<()>,
    {
        let _ = f;
        None
    }

    /// [`Self::count_nodes_by_labels`] for edges. The edges of a group also have one
    /// [`EdgeShape`].
    fn count_edges_by_labels<F>(&self, f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(&[Self::Label], EdgeShape, u64) -> ControlFlow<()>,
    {
        let _ = f;
        None
    }
}
