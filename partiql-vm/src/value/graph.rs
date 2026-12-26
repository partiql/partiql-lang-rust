//! Graph values in the VM.
//!
//! A [`VmGraph`] shares its topology (ids, labels, edge ends, adjacency index and canonical
//! order) with the `partiql_value` graph it was made from, and holds its own payloads as VM
//! values. It is `Send + Sync`, so a compiled plan and its results can cross threads.
//!
//! A [`GraphHandle`] holds a graph by `Arc`. Registers hold a [`GraphRef`], a `Copy`
//! reference to a handle's `Arc` that an [`crate::arena::Arena`] keeps alive until it is
//! rewound past it. Every path that keeps a value longer than its arena takes a new handle
//! ([`GraphRef::to_handle`]).
//!
//! Equality, hashing and ordering follow the rules of [`partiql_value::SimpleGraph`]: payloads
//! compare by `partiql_value`'s canonical order, so a `VmGraph` and the graph it was made from
//! agree on every comparison.

use super::datetime::{Date, Offset, Time, Timestamp, MAX_PRECISION};
use super::internal::ValueRef;
use super::payload::PayloadValue;
use super::value_owned::{TupleFieldOwned, TupleOwned, ValueOwned};
use super::value_view::ValueView;
use crate::arena::Arena;
use crate::error::{EngineError, Result};
use crate::source::field_matches;
use ordered_float::OrderedFloat;
use partiql_graph::kernel::{NodePayloads, NodeProperty};
use partiql_graph::seed::{SeedEdits, SeedIndexes, SeedKey, SeedValue};
use partiql_graph_store::GraphStoreHandle;
use partiql_value::{
    BindingsName, Derived, GElemRef, GNodeId, Graph, GraphPayload, GraphTopology, SimpleGraph,
    Tuple, Value,
};
use std::any::Any;
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::num::NonZeroU8;
use std::rc::Rc;
use std::sync::Arc;
use unicase::UniCase;

/// The room that [`VmGraph::heap_bytes`] leaves for the allocator, as one part in so many of the
/// topology's size. The topology's large arrays grow and then shrink, and an allocator can keep
/// one in a larger block. On macOS that took up to a third more over all of them, so half is
/// enough there. Another allocator can differ.
const TOPOLOGY_ROUNDING: usize = 2;

/// A graph value in the VM: a shared topology and one optional payload per element.
///
/// Make one from a `partiql_value` graph with [`VmGraph::try_from_simple`], and go back with
/// [`VmGraph::to_simple`].
pub struct VmGraph {
    topology: Arc<GraphTopology>,
    /// One payload per element: the nodes in order, then the edges.
    payloads: Box<[Option<ValueOwned>]>,
    /// What is derived from this graph value and kept with it, such as seed indexes.
    derived: Derived,
}

const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<VmGraph>();
};

impl VmGraph {
    /// The VM graph of `graph`. The topology is shared, not copied; each payload is converted
    /// to a VM value.
    ///
    /// # Errors
    /// [`EngineError::TypeError`] for a payload that holds a value the VM cannot hold exactly:
    /// a time or timestamp with more than 6 fractional digits, a time zone offset with
    /// seconds, or an Ion variant. The message names the element's
    /// position, never its id or payload.
    pub fn try_from_simple(graph: &SimpleGraph) -> Result<Arc<VmGraph>> {
        let payloads = graph.payloads().iter().map(Option::as_ref);
        Self::try_convert(Arc::clone(graph.topology()), payloads, from_value)
    }

    /// As [`Self::try_from_simple`], for a graph that nothing else needs: the text and the lists
    /// of its payloads are moved, not copied.
    ///
    /// # Errors
    /// As [`Self::try_from_simple`].
    pub fn try_from_owned(graph: SimpleGraph) -> Result<Arc<VmGraph>> {
        let (topology, payloads) = graph.into_parts();
        Self::try_convert(topology, Vec::from(payloads).into_iter(), from_owned_value)
    }

    /// The graph of `topology` with `payloads`, one per element in element order: the nodes, then
    /// the edges (EXPERIMENTAL).
    ///
    /// # Errors
    /// [`EngineError::IllegalState`] if there is not one payload per element.
    pub fn try_from_payloads(
        topology: Arc<GraphTopology>,
        payloads: Vec<Option<PayloadValue>>,
    ) -> Result<Arc<VmGraph>> {
        let elements = topology.node_count() + topology.edge_count();
        if payloads.len() != elements {
            let payloads = payloads.len();
            return Err(EngineError::IllegalState(format!(
                "a graph of {elements} elements got {payloads} payloads"
            )));
        }
        let payloads = payloads.into_iter().map(|p| p.map(|PayloadValue(v)| v));
        Ok(Arc::new(VmGraph {
            topology,
            payloads: payloads.collect(),
            derived: Derived::default(),
        }))
    }

    /// The payloads of `graph`, to make another graph of them (EXPERIMENTAL). They are moved if
    /// nothing else holds the graph, and copied if not.
    pub fn into_payloads(graph: Arc<VmGraph>) -> GraphPayloads {
        GraphPayloads {
            nodes: graph.topology.node_count(),
            seeds: SeedEdits::new(&*graph),
            payloads: match Arc::try_unwrap(graph) {
                Ok(graph) => graph.payloads.into_vec(),
                Err(shared) => shared.payloads.to_vec(),
            },
        }
    }

    fn try_convert<V>(
        topology: Arc<GraphTopology>,
        payloads: impl ExactSizeIterator<Item = Option<V>>,
        convert: impl Fn(V) -> std::result::Result<ValueOwned, String>,
    ) -> Result<Arc<VmGraph>> {
        // A `collect` of results does not know the length, so it takes up to twice the room
        let mut converted = Vec::with_capacity(payloads.len());
        for (i, payload) in payloads.enumerate() {
            let payload = payload.map(&convert).transpose();
            converted.push(payload.map_err(|why| payload_error(&topology, i, why))?);
        }
        let payloads = converted.into_boxed_slice();
        Ok(Arc::new(VmGraph {
            topology,
            payloads,
            derived: Derived::default(),
        }))
    }

    /// The `partiql_value` graph of this graph, sharing its topology.
    ///
    /// # Errors
    /// [`EngineError::TypeError`] for a payload with a date outside the years -9999 to 9999,
    /// which `partiql_value` cannot hold.
    pub fn to_simple(&self) -> Result<SimpleGraph> {
        let payloads = self
            .payloads
            .iter()
            .enumerate()
            .map(|(i, payload)| match payload {
                None => Ok(None),
                Some(v) => to_value(v)
                    .map(Some)
                    .map_err(|why| payload_error(&self.topology, i, why)),
            })
            .collect::<Result<Box<[_]>>>()?;
        SimpleGraph::try_from_parts(Arc::clone(&self.topology), payloads)
            .map_err(|e| EngineError::IllegalState(e.to_string()))
    }

    /// The payload of `elem`, if it has one.
    pub(crate) fn payload(&self, elem: GElemRef) -> Option<&ValueOwned> {
        let i = match elem {
            GElemRef::Node(n) => n.index(),
            GElemRef::Edge(e) => self.topology.node_count().checked_add(e.index())?,
        };
        self.payloads.get(i)?.as_ref()
    }

    /// The graph's ids, labels, edge ends, adjacency index and order.
    pub fn topology(&self) -> &Arc<GraphTopology> {
        &self.topology
    }

    /// About how much heap memory the graph holds, in bytes, without its
    /// [`Self::index_bytes`]. This reads every payload. An attribute name that values outside the
    /// graph share too counts only in part, so the result is lower while there are such values.
    pub fn heap_bytes(&self) -> usize {
        let payloads = self.payloads.iter().flatten().map(ValueOwned::heap_bytes);
        let topology = self.topology.heap_bytes();
        topology
            + topology / TOPOLOGY_ROUNDING
            + size_of_val(&*self.payloads)
            + payloads.sum::<usize>()
    }

    /// About how much heap memory the indexes that queries have built over this graph hold, in
    /// bytes. They are kept with the graph, so this can grow with each query of it.
    pub fn index_bytes(&self) -> usize {
        SeedIndexes::heap_bytes(self)
    }

    /// Calls `f` with a view of the payload of `elem`, `None` for an element with none, and gives
    /// what it returns (EXPERIMENTAL).
    pub fn with_payload<T>(
        &self,
        elem: GElemRef,
        f: impl FnOnce(Option<&mut ValueView<'_>>) -> T,
    ) -> T {
        let arena = Arena::default();
        let payload = self.payload(elem).map(|v| ValueRef::from_owned(v, &arena));
        f(payload.map(ValueView::from_ref).as_mut())
    }

    /// Calls `f` with each element's position (the nodes, then the edges) and a view of its
    /// payload, `None` for an element with none, in order. Stops at the first error.
    pub fn visit_payloads<E>(
        &self,
        mut f: impl FnMut(usize, Option<&mut ValueView<'_>>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        // A payload's tuples and lists are laid out in a scratch arena, reset after each
        let arena = Arena::default();
        for (i, payload) in self.payloads.iter().enumerate() {
            match payload {
                None => f(i, None)?,
                Some(v) => {
                    let mut view = ValueView::from_ref(ValueRef::from_owned(v, &arena));
                    f(i, Some(&mut view))?;
                }
            }
            arena.reset();
        }
        Ok(())
    }
}

/// The payloads of a graph without the graph: one per element, or none for an element that has none
/// (EXPERIMENTAL). They keep the indexes that queries added to the graph, for the graph that is made
/// of them.
#[derive(Debug)]
pub struct GraphPayloads {
    payloads: Vec<Option<ValueOwned>>,
    /// How many of them are of nodes, which come first.
    nodes: usize,
    seeds: SeedEdits,
}

impl GraphPayloads {
    /// Puts each payload of `new` in the place of the one at its position (EXPERIMENTAL).
    ///
    /// # Errors
    /// [`EngineError::IllegalState`] if there is no such position. The payloads before it in `new`
    /// are in their places then.
    pub fn try_replace(
        &mut self,
        new: impl IntoIterator<Item = (usize, Option<PayloadValue>)>,
    ) -> Result<()> {
        let mut last = None;
        for (at, payload) in new {
            let place = self.payloads.get_mut(at).ok_or_else(Self::out_of_place)?;
            if last.replace(at).is_some_and(|last| last >= at) {
                self.seeds.settle();
            }
            let payload = payload.map(|PayloadValue(v)| v);
            if let (true, Some(node)) = (at < self.nodes, node_at(at)) {
                self.seeds.take_out(node, |name| seed_of(place, name));
                self.seeds.put_in(node, |name| seed_of(&payload, name));
            }
            *place = payload;
        }
        self.seeds.settle();
        Ok(())
    }

    /// Removes the payloads at `positions`, each higher than the one before (EXPERIMENTAL).
    ///
    /// # Errors
    /// [`EngineError::IllegalState`] if there is no such position, or one is not higher than the one
    /// before. Nothing is removed then.
    pub fn try_remove(&mut self, positions: &[usize]) -> Result<()> {
        let rising = positions.windows(2).all(|two| two[0] < two[1]);
        if !rising
            || positions
                .last()
                .is_some_and(|last| *last >= self.payloads.len())
        {
            return Err(Self::out_of_place());
        }
        let nodes = &positions[..positions.partition_point(|at| *at < self.nodes)];
        for at in nodes {
            if let Some(node) = node_at(*at) {
                let payload = &self.payloads[*at];
                self.seeds.take_out(node, |name| seed_of(payload, name));
            }
        }
        self.seeds.settle();
        self.nodes -= nodes.len();
        // Nodes move if one that stays comes after one that goes
        if nodes.first().is_some_and(|first| *first < self.nodes) && !self.seeds.is_empty() {
            self.seeds.shift(|node| {
                let before = nodes.partition_point(|gone| *gone < node.index());
                node_at(node.index() - before).unwrap_or(node)
            });
        }
        let mut next = positions.iter().peekable();
        let mut at = 0;
        self.payloads.retain(|_| {
            let gone = next.next_if_eq(&&at).is_some();
            at += 1;
            !gone
        });
        Ok(())
    }

    fn out_of_place() -> EngineError {
        let message = "the changed payloads do not fit the graph's elements";
        EngineError::IllegalState(message.to_string())
    }

    /// The graph of `topology` with these payloads and `added` (EXPERIMENTAL). Each item of `added`
    /// has a position among these payloads, no lower than the item before it, and the payloads
    /// that go in front of the one there.
    ///
    /// # Errors
    /// [`EngineError::IllegalState`] if there is not one payload per element of `topology`, or a
    /// position is out of order or past the end.
    pub fn try_extended(
        self,
        topology: Arc<GraphTopology>,
        added: Vec<(usize, Vec<Option<PayloadValue>>)>,
    ) -> Result<Arc<VmGraph>> {
        let GraphPayloads {
            mut payloads,
            nodes,
            mut seeds,
        } = self;
        let elements = topology.node_count() + topology.edge_count();
        let new: usize = added.iter().map(|(_, payloads)| payloads.len()).sum();
        let mut from = payloads.len();
        let ordered = added.windows(2).all(|two| two[0].0 <= two[1].0)
            && added.last().is_none_or(|(at, _)| *at <= from);
        if !ordered || from + new != elements {
            return Err(Self::out_of_place());
        }
        if !seeds.is_empty() {
            let new_nodes = topology.node_count().saturating_sub(nodes);
            add_nodes(&mut seeds, nodes, new_nodes, &added);
        }
        payloads.reserve_exact(new);
        payloads.resize_with(elements, || None);
        // From the last, so that each payload moves once
        let mut to = elements;
        for (at, new) in added.into_iter().rev() {
            while from > at {
                from -= 1;
                to -= 1;
                payloads.swap(from, to);
            }
            to -= new.len();
            for (place, payload) in payloads[to..].iter_mut().zip(new) {
                *place = payload.map(|PayloadValue(v)| v);
            }
        }
        let derived = Derived::default();
        derived.put(seeds.finish());
        Ok(Arc::new(VmGraph {
            topology,
            payloads: payloads.into_boxed_slice(),
            derived,
        }))
    }
}

/// Adds the first `new` payloads of `added`, which are of nodes, to the indexes of a graph with `nodes`
/// nodes. `added` is as in [`GraphPayloads::try_extended`].
fn add_nodes(
    seeds: &mut SeedEdits,
    nodes: usize,
    new: usize,
    added: &[(usize, Vec<Option<PayloadValue>>)],
) {
    // Where each group of new nodes goes among the others, and how many there are up to its end
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut before = 0;
    for (at, group) in added {
        if before == new {
            break;
        }
        before += group.len();
        groups.push((*at, before));
    }
    if groups.first().is_some_and(|(at, _)| *at < nodes) {
        seeds.shift(|node| {
            let group = groups.partition_point(|(at, _)| *at <= node.index());
            let before = group.checked_sub(1).map_or(0, |group| groups[group].1);
            node_at(node.index() + before).unwrap_or(node)
        });
    }
    let mut before = 0;
    for ((at, _), (_, group)) in groups.iter().zip(added) {
        for payload in group {
            if let Some(node) = node_at(at + before) {
                let payload = payload.as_ref().map(|PayloadValue(v)| v);
                seeds.put_in(node, |name| field_of(payload, name).seed(false));
            }
            before += 1;
        }
    }
}

fn node_at(position: usize) -> Option<GNodeId> {
    u32::try_from(position).ok().map(GNodeId::new)
}

/// What a read of the property `name` gives at a node with `payload`, in permissive mode.
fn seed_of(payload: &Option<ValueOwned>, name: &BindingsName<'_>) -> SeedValue {
    field_of(payload.as_ref(), name).seed(false)
}

/// The error for the payload at element position `i`: `node 4's payload has ...`.
fn payload_error(topology: &GraphTopology, i: usize, why: String) -> EngineError {
    let nodes = topology.node_count();
    let (kind, pos) = if i < nodes {
        ("node", i)
    } else {
        ("edge", i - nodes)
    };
    EngineError::TypeError(format!("{kind} {pos}'s payload {why}"))
}

/// A payload's field as a path step on the payload finds it.
pub(crate) enum ElemField<'a> {
    /// The element has no payload: the step reads MISSING.
    NoPayload,
    /// The payload is NULL.
    Null,
    /// The payload is a value of another type than a struct.
    NotStruct,
    /// A struct with no such field, or a name this code does not know.
    Absent,
    Value(&'a ValueOwned),
}

impl ElemField<'_> {
    /// What a seed index keeps of the field, where a step is exact only if it raises no error.
    pub(crate) fn seed(self, strict: bool) -> SeedValue {
        match self {
            ElemField::Value(ValueOwned::I64(i)) => SeedValue::Key(SeedKey::Int(*i)),
            ElemField::Value(ValueOwned::String(s)) => SeedValue::Key(SeedKey::Str(s.clone())),
            ElemField::Value(ValueOwned::Null) => SeedValue::Null,
            ElemField::Value(ValueOwned::Missing) => SeedValue::Missing,
            ElemField::Value(_) => SeedValue::Inexact,
            // A step on NULL finds MISSING with no error
            ElemField::Null => SeedValue::Missing,
            // A step that finds no value is an error in strict mode
            ElemField::NoPayload | ElemField::NotStruct | ElemField::Absent if strict => {
                SeedValue::Inexact
            }
            ElemField::NoPayload | ElemField::NotStruct | ElemField::Absent => SeedValue::Missing,
        }
    }
}

/// Field `key` of `payload`, as [`VmGraph::field`] has it.
fn field_of<'a>(payload: Option<&'a ValueOwned>, key: &BindingsName<'_>) -> ElemField<'a> {
    let fields = match payload {
        None => return ElemField::NoPayload,
        Some(ValueOwned::Null) => return ElemField::Null,
        Some(ValueOwned::Tuple(t)) => &t.fields,
        Some(_) => return ElemField::NotStruct,
    };
    field_position(fields, key)
        .and_then(|at| fields.get(at))
        .map_or(ElemField::Absent, |f| ElemField::Value(&f.value))
}

impl VmGraph {
    /// Field `key` of `elem`'s payload, matched as `PropertyStep` matches it: a case-sensitive
    /// name exactly, any other by Unicode case folding, the first field that matches.
    pub(crate) fn field(&self, elem: GElemRef, key: &BindingsName<'_>) -> ElemField<'_> {
        field_of(self.payload(elem), key)
    }

    /// The fields of `node`'s payload, when it is a struct.
    fn node_fields(&self, node: GNodeId) -> Option<&[TupleFieldOwned]> {
        match self.payload(GElemRef::Node(node))? {
            ValueOwned::Tuple(t) => Some(&t.fields),
            _ => None,
        }
    }
}

/// The position of the first field that `key` matches, as [`VmGraph::field`] says.
fn field_position(fields: &[TupleFieldOwned], key: &BindingsName<'_>) -> Option<usize> {
    fields.iter().position(|f| field_matches(key, &f.name))
}

impl NodePayloads for VmGraph {
    fn topology(&self) -> &GraphTopology {
        &self.topology
    }

    #[inline]
    fn property_position(&self, node: GNodeId, key: &BindingsName<'_>) -> Option<usize> {
        field_position(self.node_fields(node)?, key)
    }

    #[inline]
    fn property_at(&self, node: GNodeId, at: usize) -> Option<NodeProperty<'_>> {
        Some(match &self.node_fields(node)?.get(at)?.value {
            ValueOwned::I64(i) => NodeProperty::Int(*i),
            ValueOwned::String(s) => NodeProperty::Str(s),
            _ => NodeProperty::Other,
        })
    }

    fn derived<T: Any + Default + Send + Sync>(&self) -> Arc<T> {
        self.derived.get()
    }
}

impl PartialEq for VmGraph {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for VmGraph {}

impl PartialOrd for VmGraph {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for VmGraph {
    fn cmp(&self, other: &Self) -> Ordering {
        if std::ptr::eq(self, other) {
            return Ordering::Equal;
        }
        self.topology
            .cmp_with_payloads(&self.payloads, &other.topology, &other.payloads)
    }
}

impl Hash for VmGraph {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.topology.hash_with_payloads(&self.payloads, state);
    }
}

impl fmt::Debug for VmGraph {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Counts only: ids and payloads may be data the caller does not want in a log
        f.debug_struct("VmGraph")
            .field("nodes", &self.topology.node_count())
            .field("edges", &self.topology.edge_count())
            .finish_non_exhaustive()
    }
}

/// A VM payload compares and hashes as the `partiql_value` value it converts to, so the two
/// engines agree on graph equality by construction. Every payload of a [`VmGraph`] came from
/// a `partiql_value` value, so the conversion succeeds; a payload that would not convert sorts
/// after those that do.
///
/// That costs a conversion of each pair of payloads compared, which graph keys (`DISTINCT`,
/// `GROUP BY`, `ORDER BY` and `=` over graphs) pay. It is deliberate: one order for both
/// engines, until profiles show graph keys are hot. Payloads that are `==` as VM values skip
/// it, since `==` on VM values implies equality in that order.
impl GraphPayload for ValueOwned {
    fn payload_cmp(&self, other: &Self) -> Ordering {
        if self == other {
            return Ordering::Equal;
        }
        match (to_value(self), to_value(other)) {
            (Ok(a), Ok(b)) => a.payload_cmp(&b),
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => Ordering::Equal,
        }
    }

    fn payload_hash<H: Hasher>(&self, state: &mut H) {
        match to_value(self) {
            Ok(v) => {
                0u8.hash(state);
                v.payload_hash(state);
            }
            Err(_) => 1u8.hash(state),
        }
    }

    fn has_field(&self, name: &BindingsName<'_>) -> bool {
        match self {
            ValueOwned::Tuple(t) => t.fields.iter().any(|f| match name {
                BindingsName::CaseSensitive(n) => *f.name == **n,
                BindingsName::CaseInsensitive(n) => UniCase::new(&*f.name) == UniCase::new(&**n),
                // A kind of name this code does not know: match as `partiql_value` does
                _ => to_value(self).is_ok_and(|v| v.has_field(name)),
            }),
            _ => false,
        }
    }
}

/// A `partiql_value` value as a VM value, or why the VM cannot hold it exactly.
pub(crate) fn from_value(value: &Value) -> std::result::Result<ValueOwned, String> {
    Ok(match value {
        Value::Null => ValueOwned::Null,
        Value::Missing => ValueOwned::Missing,
        Value::Boolean(b) => ValueOwned::Bool(*b),
        Value::Integer(i) => ValueOwned::I64(*i),
        Value::Real(f) => ValueOwned::F64(*f),
        Value::Decimal(d) => ValueOwned::Decimal(**d),
        Value::String(s) => ValueOwned::String(s.as_ref().clone()),
        Value::Blob(b) => ValueOwned::Bytes(b.as_ref().clone()),
        Value::DateTime(dt) => datetime_from_value(dt)?,
        Value::Interval(i) => ValueOwned::Interval(**i),
        Value::List(l) => ValueOwned::List(
            l.iter()
                .map(from_value)
                .collect::<std::result::Result<_, _>>()?,
        ),
        Value::Bag(b) => ValueOwned::Bag(
            b.iter()
                .map(from_value)
                .collect::<std::result::Result<_, _>>()?,
        ),
        Value::Tuple(t) => ValueOwned::Tuple(TupleOwned {
            fields: t
                .pairs()
                .map(|(name, v)| {
                    Ok(TupleFieldOwned {
                        name: name.as_str().into(),
                        value: from_value(v)?,
                    })
                })
                .collect::<std::result::Result<_, String>>()?,
        }),
        Value::Graph(g) => match g.as_ref() {
            Graph::Simple(g) => ValueOwned::Graph(GraphHandle::Value(
                VmGraph::try_from_simple(g).map_err(|e| match e {
                    EngineError::TypeError(msg) => format!("has a graph whose {msg}"),
                    other => format!("has a graph the VM cannot hold: {other}"),
                })?,
            )),
            Graph::Store(store) => ValueOwned::Graph(GraphHandle::from(store.clone())),
            _ => return Err("has a kind of graph the VM cannot hold".into()),
        },
        Value::Variant(_) => {
            return Err("has an Ion value, which a graph payload in the VM cannot hold".into())
        }
        // The item's node, as `ValueRef::Json` holds it. `to_value` turns it back into the item.
        Value::Json(item) => ValueOwned::Json(item.view().as_bytes().into()),
        _ => return Err("has a kind of value the VM cannot hold".into()),
    })
}

/// As [`from_value`], moving text, binary data and lists where it can.
pub(super) fn from_owned_value(value: Value) -> std::result::Result<ValueOwned, String> {
    Ok(match value {
        Value::String(s) => ValueOwned::String(*s),
        Value::Blob(b) => ValueOwned::Bytes(*b),
        Value::List(l) => ValueOwned::List(
            l.into_iter()
                .map(from_owned_value)
                .collect::<std::result::Result<_, _>>()?,
        ),
        Value::Bag(b) => ValueOwned::Bag(
            b.into_iter()
                .map(from_owned_value)
                .collect::<std::result::Result<_, _>>()?,
        ),
        Value::Tuple(t) => ValueOwned::Tuple(TupleOwned {
            fields: t
                .into_pairs()
                .map(|(name, v)| {
                    Ok(TupleFieldOwned {
                        name: name.into(),
                        value: from_owned_value(v)?,
                    })
                })
                .collect::<std::result::Result<_, String>>()?,
        }),
        value => from_value(&value)?,
    })
}

/// A `partiql_value` datetime in the VM's microseconds.
fn datetime_from_value(value: &partiql_value::DateTime) -> std::result::Result<ValueOwned, String> {
    use partiql_value::DateTime as D;
    let (kind, nanos) = match value {
        D::Date(_) => ("date", 0),
        D::Time(t) | D::TimeWithTz(t, _) => ("time", t.nanosecond()),
        D::Timestamp(ts) => ("timestamp", ts.nanosecond()),
        D::TimestampWithTz(ts) => ("timestamp", ts.nanosecond()),
        _ => return Err("has a kind of datetime the VM cannot hold".into()),
    };
    if nanos % 1_000 != 0 {
        let digits = format!("{nanos:09}").trim_end_matches('0').len();
        return Err(format!(
            "has a {kind} with {digits} fractional digits; the VM keeps {MAX_PRECISION}"
        ));
    }
    let micros = nanos / 1_000;
    let precision = format!("{micros:06}").trim_end_matches('0').len() as u8;
    let offset = |seconds: i32| match seconds % 60 {
        0 => Offset::minutes(seconds / 60)
            .ok_or_else(|| format!("has a {kind} with an offset the VM cannot hold")),
        _ => Err(format!(
            "has a {kind} with an offset in seconds, which the VM cannot hold"
        )),
    };
    let out_of_range = || format!("has a {kind} the VM cannot hold");
    Ok(match value {
        D::Date(d) => ValueOwned::Date(
            Date::from_ymd(d.year(), u8::from(d.month()), d.day()).ok_or_else(out_of_range)?,
        ),
        D::Time(t) | D::TimeWithTz(t, _) => {
            let offset = match value {
                D::TimeWithTz(_, o) => offset(o.whole_seconds())?,
                _ => Offset::NONE,
            };
            ValueOwned::Time(
                Time::from_hms_nano(t.hour(), t.minute(), t.second(), nanos, offset, precision)
                    .ok_or_else(out_of_range)?,
            )
        }
        D::Timestamp(ts) => {
            let date = Date::from_ymd(ts.year(), u8::from(ts.month()), ts.day())
                .ok_or_else(out_of_range)?;
            ValueOwned::Timestamp(
                Timestamp::from_local_nano(
                    date,
                    (ts.hour(), ts.minute(), ts.second()),
                    nanos,
                    Offset::NONE,
                    precision,
                )
                .ok_or_else(out_of_range)?,
            )
        }
        D::TimestampWithTz(ts) => {
            let offset = offset(ts.offset().whole_seconds())?;
            let date = Date::from_ymd(ts.year(), u8::from(ts.month()), ts.day())
                .ok_or_else(out_of_range)?;
            ValueOwned::Timestamp(
                Timestamp::from_local_nano(
                    date,
                    (ts.hour(), ts.minute(), ts.second()),
                    nanos,
                    offset,
                    precision,
                )
                .ok_or_else(out_of_range)?,
            )
        }
        _ => return Err("has a kind of datetime the VM cannot hold".into()),
    })
}

/// A VM value as a `partiql_value` value, or why `partiql_value` cannot hold it.
pub(super) fn to_value(value: &ValueOwned) -> std::result::Result<Value, String> {
    Ok(match value {
        ValueOwned::Json(node) => {
            let item = crate::json::item_of(node)
                .map_err(|e| format!("has a value of type JSON that cannot be copied: {e}"))?;
            Value::from(item)
        }
        ValueOwned::Missing => Value::Missing,
        ValueOwned::Null => Value::Null,
        ValueOwned::Bool(b) => Value::Boolean(*b),
        ValueOwned::I64(i) => Value::Integer(*i),
        ValueOwned::F64(f) => Value::Real(OrderedFloat(f.0)),
        ValueOwned::Decimal(d) => Value::Decimal(Box::new(*d)),
        ValueOwned::String(s) => Value::String(Box::new(s.clone())),
        ValueOwned::Bytes(b) => Value::Blob(Box::new(b.clone())),
        ValueOwned::Tuple(t) => {
            let mut tuple = Tuple::new();
            for field in &t.fields {
                tuple.insert(&field.name, to_value(&field.value)?);
            }
            Value::Tuple(Box::new(tuple))
        }
        ValueOwned::List(items) => Value::List(Box::new(
            items
                .iter()
                .map(to_value)
                .collect::<std::result::Result<Vec<_>, _>>()?
                .into(),
        )),
        ValueOwned::Bag(items) => Value::Bag(Box::new(
            items
                .iter()
                .map(to_value)
                .collect::<std::result::Result<Vec<_>, _>>()?
                .into(),
        )),
        ValueOwned::Date(d) => {
            Value::DateTime(Box::new(date_to_value(*d).ok_or_else(|| {
                "has a date outside the years -9999 to 9999".to_string()
            })?))
        }
        ValueOwned::Time(t) => Value::DateTime(Box::new(time_to_value(*t))),
        ValueOwned::Timestamp(ts) => {
            Value::DateTime(Box::new(timestamp_to_value(*ts).ok_or_else(|| {
                "has a timestamp outside the years -9999 to 9999".to_string()
            })?))
        }
        ValueOwned::Interval(i) => Value::from(*i),
        ValueOwned::Variant(..) => return Err("has an Ion value".into()),
        ValueOwned::Graph(GraphHandle::Value(g)) => {
            let simple = g.to_simple().map_err(|e| match e {
                EngineError::TypeError(msg) => format!("has a graph whose {msg}"),
                other => format!("has a graph partiql-value cannot hold: {other}"),
            })?;
            Value::from(Graph::Simple(Rc::new(simple)))
        }
        ValueOwned::Graph(GraphHandle::Store(store)) => {
            Value::from(Graph::Store(store.as_ref().clone()))
        }
    })
}

fn date_to_value(date: Date) -> Option<partiql_value::DateTime> {
    let (year, month, day) = date.ymd();
    let month = NonZeroU8::new(month)?;
    (-9999..=9999)
        .contains(&year)
        .then(|| partiql_value::DateTime::from_ymd(year, month, day))
}

fn time_to_value(time: Time) -> partiql_value::DateTime {
    let (hour, minute, second, micros) = time.hms_micro();
    let (tz_hours, tz_minutes) = match time.offset().get() {
        Some(m) => (Some((m / 60) as i8), Some((m % 60) as i8)),
        None => (None, None),
    };
    partiql_value::DateTime::from_hms_nano_tz(
        hour,
        minute,
        second,
        micros * 1_000,
        tz_hours,
        tz_minutes,
    )
}

fn timestamp_to_value(ts: Timestamp) -> Option<partiql_value::DateTime> {
    let (date, time) = ts.local();
    let (year, month, day) = date.ymd();
    let (hour, minute, second, micros) = time.hms_micro();
    let month = NonZeroU8::new(month)?;
    (-9999..=9999).contains(&year).then(|| {
        partiql_value::DateTime::from_ymdhms_nano_offset_minutes(
            year,
            month,
            day,
            hour,
            minute,
            second,
            micros * 1_000,
            ts.offset().get().map(i32::from),
        )
    })
}

/// A graph value as the VM holds it, shared: a copy is an `Arc` clone.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum GraphHandle {
    /// A graph value with VM payloads.
    Value(Arc<VmGraph>),
    /// A graph in a store, which matching reads. It equals only the same store.
    Store(Arc<GraphStoreHandle>),
}

impl GraphHandle {
    /// The graph value, if this is one.
    pub fn as_value(&self) -> Option<&Arc<VmGraph>> {
        match self {
            GraphHandle::Value(g) => Some(g),
            GraphHandle::Store(_) => None,
        }
    }

    /// A reference that lives as long as this handle.
    pub(crate) fn as_ref(&self) -> GraphRef<'_> {
        match self {
            // SAFETY: the handle holds the `Arc` for `'_`
            GraphHandle::Value(g) => GraphRef::Value(unsafe { ArcPtr::new(Arc::as_ptr(g)) }),
            // SAFETY: as above
            GraphHandle::Store(s) => GraphRef::Store(unsafe { ArcPtr::new(Arc::as_ptr(s)) }),
        }
    }

    /// A reference that outlives this borrow of the handle, as long as an `Arc` to the graph
    /// does.
    ///
    /// # Safety
    /// The caller must keep an `Arc` to the graph alive for `'b`.
    pub(crate) unsafe fn as_ref_for<'b>(&self) -> GraphRef<'b> {
        match self {
            // SAFETY: the caller keeps the `Arc` alive for `'b`
            GraphHandle::Value(g) => GraphRef::Value(unsafe { ArcPtr::new(Arc::as_ptr(g)) }),
            // SAFETY: as above
            GraphHandle::Store(s) => GraphRef::Store(unsafe { ArcPtr::new(Arc::as_ptr(s)) }),
        }
    }
}

impl From<Arc<VmGraph>> for GraphHandle {
    fn from(graph: Arc<VmGraph>) -> Self {
        GraphHandle::Value(graph)
    }
}

impl From<GraphStoreHandle> for GraphHandle {
    fn from(store: GraphStoreHandle) -> Self {
        // `ArcPtr` needs a thin pointer to a sized value, which the handle's own `Arc<dyn _>` is not.
        GraphHandle::Store(Arc::new(store))
    }
}

/// A graph in a register: a `Copy` reference to the graph a [`GraphHandle`] holds, which an
/// arena or an owned value keeps alive for `'a`.
///
/// [`crate::arena::Arena::alloc_graph`] makes one from a handle the arena holds until it is
/// rewound past it, and [`GraphHandle::as_ref`] from a handle the caller holds. Every path
/// that keeps a value longer than `'a` takes a new handle with [`GraphRef::to_handle`].
///
/// It points at the graph, inside the `Arc`'s allocation, not at the handle: the handle moves
/// when the arena's list grows, and the graph does not.
#[derive(Clone, Copy)]
pub(crate) enum GraphRef<'a> {
    Value(ArcPtr<'a, VmGraph>),
    Store(ArcPtr<'a, GraphStoreHandle>),
}

/// A pointer from `Arc::as_ptr` to a `T` whose `Arc` is alive for `'a`. It is a raw pointer, not
/// a `&'a T`, so that it keeps the provenance of the whole allocation and
/// [`GraphRef::to_handle`] may add to the `Arc`'s count.
pub(crate) struct ArcPtr<'a, T> {
    ptr: *const T,
    _graph: PhantomData<&'a T>,
}

impl<T> Clone for ArcPtr<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for ArcPtr<'_, T> {}

// SAFETY: an `ArcPtr` stands for a `&T`, which is `Send` when `T: Sync`, and it can make an
// `Arc<T>`, which is `Send` when `T: Send + Sync`.
unsafe impl<T: Send + Sync> Send for ArcPtr<'_, T> {}
// SAFETY: as above.
unsafe impl<T: Send + Sync> Sync for ArcPtr<'_, T> {}

impl<'a, T> ArcPtr<'a, T> {
    /// # Safety
    /// `ptr` must come from `Arc::as_ptr` of an `Arc` that stays alive for `'a`.
    unsafe fn new(ptr: *const T) -> Self {
        ArcPtr {
            ptr,
            _graph: PhantomData,
        }
    }

    fn get(self) -> &'a T {
        // SAFETY: the `Arc` is alive for `'a` (see `new`)
        unsafe { &*self.ptr }
    }

    /// Another `Arc` to the same `T`.
    fn to_arc(self) -> Arc<T> {
        // SAFETY: `ptr` came from `Arc::as_ptr` of an `Arc` that is alive for `'a` (see `new`),
        // so its count is at least one while this adds one.
        unsafe {
            Arc::increment_strong_count(self.ptr);
            Arc::from_raw(self.ptr)
        }
    }
}

impl GraphRef<'_> {
    /// A new handle to the graph, which outlives whatever lent this reference.
    pub(crate) fn to_handle(self) -> GraphHandle {
        match self {
            GraphRef::Value(g) => GraphHandle::Value(g.to_arc()),
            GraphRef::Store(s) => GraphHandle::Store(s.to_arc()),
        }
    }

    /// Compares two graphs: structurally for graph values, by the rules of
    /// [`partiql_value::SimpleGraph`], and by identity for stores, which come after them.
    pub(crate) fn cmp(self, other: GraphRef<'_>) -> Ordering {
        match (self, other) {
            (GraphRef::Value(a), GraphRef::Value(b)) => a.get().cmp(b.get()),
            (GraphRef::Store(a), GraphRef::Store(b)) => a.get().cmp(b.get()),
            (GraphRef::Value(_), GraphRef::Store(_)) => Ordering::Less,
            (GraphRef::Store(_), GraphRef::Value(_)) => Ordering::Greater,
        }
    }

    /// Hashes a graph, in agreement with [`Self::cmp`].
    pub(crate) fn hash<H: Hasher>(self, state: &mut H) {
        match self {
            GraphRef::Value(g) => g.get().hash(state),
            GraphRef::Store(s) => s.get().hash(state),
        }
    }
}

impl fmt::Debug for GraphRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GraphRef::Value(g) => fmt::Debug::fmt(g.get(), f),
            GraphRef::Store(s) => fmt::Debug::fmt(s.get(), f),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::Arena;
    use crate::value::{value_ref_to_owned, ValueRef};
    use partiql_extension_ion::boxed_ion::BoxedIonType;
    use partiql_graph::seed::{SeedIndex, SeedRead};
    use partiql_graph_store::testkit::ShardedTestStore;
    use partiql_graph_store::GraphStore;
    use partiql_value::boxed_variant::DynBoxedVariantTypeFactory;
    use partiql_value::{
        bag, list, tuple, DateTime, EdgeDirection, GraphBuilder, TopologyBuilder, Variant,
    };
    use rust_decimal::Decimal;
    use std::cell::Cell;
    use std::collections::hash_map::DefaultHasher;
    use std::str::FromStr;

    fn one_node(payload: Option<Value>) -> SimpleGraph {
        GraphBuilder::new()
            .node("a", ["A"], payload)
            .build()
            .expect("a valid graph")
    }

    #[test]
    fn payloads_are_one_per_element() {
        let topology = || Arc::clone(one_node(None).topology());
        let made = VmGraph::try_from_payloads(topology(), vec![Some(PayloadValue::NULL)]);
        assert_eq!(made.expect("a graph").payloads.len(), 1);
        for wrong in [vec![], vec![None, None]] {
            let err = VmGraph::try_from_payloads(topology(), wrong).unwrap_err();
            assert!(matches!(err, EngineError::IllegalState(_)), "{err}");
        }
    }

    /// Added payloads go in front of the elements they name, and a graph that something else holds
    /// keeps its own.
    #[test]
    fn a_graph_is_extended_in_place_or_copied() {
        let nodes = |n: i64| {
            let mut topology = TopologyBuilder::new();
            (0..n).for_each(|i| assert!(topology.node(&i.to_string()).is_ok()));
            topology.build().expect("a topology")
        };
        let list = |of: &[i64]| {
            of.iter()
                .map(|i| Some(PayloadValue::from(*i)))
                .collect::<Vec<_>>()
        };
        let shown = |graph: &VmGraph| -> Vec<i64> {
            let ints = graph.payloads.iter().map(|payload| match payload {
                Some(ValueOwned::I64(i)) => *i,
                other => panic!("{other:?}"),
            });
            ints.collect()
        };
        let old = || VmGraph::try_from_payloads(nodes(3), list(&[1, 2, 3])).expect("a graph");
        let added = || {
            vec![
                (0, list(&[10])),
                (1, list(&[])),
                (2, list(&[20, 21])),
                (3, list(&[30])),
                (3, list(&[31])),
            ]
        };
        let new = [10, 1, 2, 20, 21, 3, 30, 31];
        let extended = VmGraph::into_payloads(old())
            .try_extended(nodes(8), added())
            .expect("a graph");
        assert_eq!(shown(&extended), new);
        let held = old();
        let extended = VmGraph::into_payloads(Arc::clone(&held)).try_extended(nodes(8), added());
        assert_eq!(shown(&extended.expect("a graph")), new);
        assert_eq!(shown(&held), [1, 2, 3]);

        for (elements, added) in [
            (5, vec![(3, list(&[4]))]),
            (4, vec![(4, list(&[4]))]),
            (5, vec![(2, list(&[4])), (1, list(&[5]))]),
        ] {
            let err = VmGraph::into_payloads(old())
                .try_extended(nodes(elements), added)
                .unwrap_err();
            assert!(matches!(err, EngineError::IllegalState(_)), "{err}");
        }
    }

    #[test]
    fn payloads_are_replaced_and_removed_by_position() {
        let graph = || {
            let mut topology = TopologyBuilder::new();
            (0..4).for_each(|i| assert!(topology.node(&i.to_string()).is_ok()));
            let payloads = (0..4).map(|i| Some(PayloadValue::from(i))).collect();
            let topology = topology.build().expect("a topology");
            let graph = VmGraph::try_from_payloads(topology, payloads).expect("a graph");
            VmGraph::into_payloads(graph)
        };
        let numbers = |payloads: &GraphPayloads| -> Vec<Option<i64>> {
            let number = |payload: &Option<ValueOwned>| match payload {
                Some(ValueOwned::I64(i)) => Some(*i),
                _ => None,
            };
            payloads.payloads.iter().map(number).collect()
        };
        let mut payloads = graph();
        let new = [(3, Some(PayloadValue::from(30))), (0, None)];
        assert!(payloads.try_replace(new).is_ok());
        assert_eq!(numbers(&payloads), [None, Some(1), Some(2), Some(30)]);
        assert!(payloads.try_remove(&[]).is_ok());
        assert!(payloads.try_remove(&[0, 2]).is_ok());
        assert_eq!(numbers(&payloads), [Some(1), Some(30)]);

        assert!(graph().try_replace([(4, None)]).is_err());
        for wrong in [&[4][..], &[1, 0], &[1, 1]] {
            let mut payloads = graph();
            assert!(payloads.try_remove(wrong).is_err());
            assert_eq!(numbers(&payloads).len(), 4);
        }
    }

    /// A graph made of another one has the same indexes as a new graph, and builds one again only if
    /// the one before or the new one was not exact.
    #[test]
    fn indexes_follow_the_payloads() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % below as u64) as usize
        };
        fn payload(random: &mut impl FnMut(usize) -> usize, odd: bool) -> Option<PayloadValue> {
            let value = match random(if odd { 12 } else { 9 }) {
                0 => return None,
                1 => return Some(PayloadValue::NULL),
                2 => ValueOwned::Null,
                9 => ValueOwned::String("1".to_string()),
                10 => ValueOwned::Bool(true),
                _ => ValueOwned::I64(random(4) as i64),
            };
            let fields = vec![TupleFieldOwned {
                name: "n".into(),
                value,
            }];
            Some(PayloadValue(ValueOwned::Tuple(TupleOwned { fields })))
        }
        fn topology(nodes: usize, edges: usize) -> Arc<GraphTopology> {
            let mut topology = TopologyBuilder::new();
            (0..nodes).for_each(|i| assert!(topology.node(&i.to_string()).is_ok()));
            for i in 0..edges {
                let end = GNodeId::new((i % nodes) as u32);
                let edge = topology.edge(&i.to_string(), end, end, EdgeDirection::Directed);
                assert!(edge.is_ok());
            }
            topology.build().expect("a topology")
        }
        let read = SeedRead::Property(BindingsName::CaseInsensitive("N".into()));
        let ask = |graph: &VmGraph| {
            let reads = Cell::new(0);
            let index = SeedIndexes::answer(graph, &read, false, |node| {
                reads.set(reads.get() + 1);
                graph
                    .field(
                        GElemRef::Node(node),
                        &BindingsName::CaseSensitive("n".into()),
                    )
                    .seed(false)
            });
            (index.index(), reads.get() > 0)
        };
        let copied = |payload: &Option<ValueOwned>| payload.clone().map(PayloadValue);
        let (mut kept, mut built) = (0, 0);
        for round in 0..3000 {
            let (nodes, edges) = (1 + random(8), random(4));
            let odd = random(3) == 0;
            let payloads = (0..nodes + edges)
                .map(|_| payload(&mut random, odd))
                .collect();
            let old =
                VmGraph::try_from_payloads(topology(nodes, edges), payloads).expect("a graph");
            ask(&old);
            let was_exact = ask(&old).0.is_some();
            let held = (random(4) == 0).then(|| (Arc::clone(&old), ask(&old).0));

            let mut edited = VmGraph::into_payloads(old);
            // In any order, and some more than once
            let new: Vec<_> = (0..random(4))
                .map(|_| (random(nodes + edges), payload(&mut random, odd)))
                .collect();
            edited.try_replace(new).expect("in place");
            let gone: Vec<_> = (0..nodes + edges).filter(|_| random(4) == 0).collect();
            edited.try_remove(&gone).expect("in place");
            let nodes = nodes - gone.iter().filter(|at| **at < nodes).count();
            let mut added = Vec::new();
            let mut ats: Vec<_> = (0..random(3)).map(|_| random(nodes + 1)).collect();
            ats.sort_unstable();
            // A graph with edges has a node
            ats.push(nodes);
            let mut new_nodes = 0;
            for at in ats {
                let group: Vec<_> = (0..1 + random(2))
                    .map(|_| payload(&mut random, odd))
                    .collect();
                new_nodes += group.len();
                added.push((at, group));
            }
            let edges = edited.payloads.len() - nodes;
            let new_edges = random(3);
            added.push((
                nodes + random(edges + 1),
                (0..new_edges).map(|_| payload(&mut random, odd)).collect(),
            ));
            let topology = topology(nodes + new_nodes, edges + new_edges);
            let edited = edited
                .try_extended(Arc::clone(&topology), added)
                .expect("a graph");

            let payloads = edited.payloads.iter().map(copied).collect();
            let fresh = VmGraph::try_from_payloads(topology, payloads).expect("a graph");
            ask(&fresh);
            let (expected, _) = ask(&fresh);
            let (index, was_built) = ask(&edited);
            assert_eq!(index.is_some(), expected.is_some(), "round {round}");
            let keys = (0..4)
                .map(SeedKey::Int)
                .chain([SeedKey::Str("1".to_string())]);
            for key in keys {
                let found = index.as_ref().map(|index| index.lookup(&key));
                let right = expected.as_ref().map(|index| index.lookup(&key));
                assert_eq!(found, right, "round {round}, {key:?}");
            }
            if !odd {
                assert!(was_exact && !was_built, "round {round}");
            }
            match was_built {
                true => built += 1,
                false => kept += 1,
            }
            if let Some((held, before)) = held {
                let ints = |index: &Option<Arc<SeedIndex>>| {
                    let nodes = |i| Some(index.as_ref()?.lookup(&SeedKey::Int(i))?.to_vec());
                    (0..4).map(nodes).collect::<Vec<_>>()
                };
                assert_eq!(ints(&ask(&held).0), ints(&before), "round {round}");
                assert_eq!(
                    held.payloads.len(),
                    held.topology.node_count() + held.topology.edge_count()
                );
            }
        }
        assert!(kept > 2000 && built > 100, "{kept} kept, {built} built");
    }

    fn hash_of<T: Hash>(t: &T) -> u64 {
        let mut h = DefaultHasher::new();
        t.hash(&mut h);
        h.finish()
    }

    fn time_tz(nanos: u32, offset_hours: i8) -> Value {
        Value::from(DateTime::from_hms_nano_tz(
            10,
            0,
            0,
            nanos,
            Some(offset_hours),
            None,
        ))
    }

    /// Payloads where `partiql_value`'s graph order is subtle: NULL, MISSING and absent;
    /// 2^53 + 1 against its float; a decimal against a float; times at one instant with two
    /// offsets; nested bags; timestamps with 6 fractional digits.
    fn payloads() -> Vec<Option<Value>> {
        let ts = |micros: u32| {
            Value::from(DateTime::from_ymdhms_nano_offset_minutes(
                2026,
                std::num::NonZeroU8::new(12).unwrap(),
                18,
                1,
                2,
                3,
                micros * 1_000,
                Some(60),
            ))
        };
        vec![
            None,
            Some(Value::Null),
            Some(Value::Missing),
            Some(Value::from(9_007_199_254_740_993_i64)),
            Some(Value::from(9_007_199_254_740_992_f64)),
            Some(Value::from(Decimal::from_str("0.1").unwrap())),
            Some(Value::from(0.1_f64)),
            Some(Value::from(1)),
            Some(Value::from(1.0_f64)),
            Some(time_tz(0, 1)),
            Some(time_tz(0, 2)),
            Some(Value::from(DateTime::from_hms_nano_tz(
                9,
                0,
                0,
                0,
                Some(0),
                None,
            ))),
            Some(Value::from(bag![1, bag![2, 3]])),
            Some(Value::from(bag![bag![3, 2], 1])),
            Some(Value::from(list![Value::Null, Value::Missing])),
            Some(Value::from(tuple![("x", Value::Null)])),
            Some(Value::from(tuple![("x", Value::Missing)])),
            Some(ts(123_456)),
            Some(ts(123_457)),
            Some(Value::from(Graph::from(one_node(Some(Value::from(1)))))),
        ]
    }

    fn vm(g: &SimpleGraph) -> Arc<VmGraph> {
        VmGraph::try_from_simple(g).expect("a payload the VM holds")
    }

    /// The VM graph and the graph it was made from agree on equality, hash and order, and the
    /// conversion back gives an equal graph over the same topology.
    #[test]
    fn agrees_with_partiql_value() {
        let graphs: Vec<Rc<SimpleGraph>> = payloads()
            .into_iter()
            .map(|p| Rc::new(one_node(p)))
            .collect();
        let vms: Vec<Arc<VmGraph>> = graphs.iter().map(|g| vm(g)).collect();
        let simple = |g: &Rc<SimpleGraph>| Graph::Simple(Rc::clone(g));
        for (i, (ga, va)) in graphs.iter().zip(&vms).enumerate() {
            let back = va.to_simple().expect("converts back");
            assert!(Arc::ptr_eq(ga.topology(), back.topology()), "graph {i}");
            assert_eq!(simple(ga), Graph::Simple(Rc::new(back)), "graph {i}");
            for (j, (gb, vb)) in graphs.iter().zip(&vms).enumerate() {
                let want = simple(ga).cmp(&simple(gb));
                assert_eq!(va.cmp(vb), want, "graphs {i} and {j}");
                assert_eq!(va == vb, want.is_eq(), "graphs {i} and {j}");
                if want.is_eq() {
                    assert_eq!(hash_of(va), hash_of(vb), "graphs {i} and {j}");
                }
            }
        }
    }

    /// A time or timestamp with more digits than the VM's microseconds is an error that names
    /// the element by position, not a rounded value.
    #[test]
    fn sub_microsecond_payloads_are_errors() {
        for (nanos, digits) in [(123_456_700, 7), (123_456_780, 8), (123_456_789, 9)] {
            let g = GraphBuilder::new()
                .node("a", ["A"], None)
                .node("b", ["A"], None)
                .edge(
                    "e",
                    "a",
                    "b",
                    ["E"],
                    Some(Value::from(tuple![("t", time_tz(nanos, 0))])),
                    EdgeDirection::Directed,
                )
                .build()
                .expect("a valid graph");
            let err = VmGraph::try_from_simple(&g).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "type error: edge 0's payload has a time with {digits} fractional digits; \
                     the VM keeps 6"
                )
            );
        }
    }

    /// Moving a graph's payloads gives the payloads, and the errors, that copying them gives.
    #[test]
    fn owned_graphs_convert_as_borrowed_ones() {
        let ion = |bytes: &[u8]| {
            let ion = BoxedIonType::default().to_dyn_type_tag();
            Value::from(Variant::new(bytes.to_vec(), ion).expect("Ion"))
        };
        let nested = tuple![
            ("a", "text"),
            ("a", Value::Blob(Box::new(vec![0, 1]))),
            (
                "b",
                list![bag!["x", tuple![("c", list!["y"])]], Value::Null]
            ),
        ];
        let mut cases = payloads();
        cases.push(Some(Value::from(nested)));
        cases.push(Some(Value::from(list!["x", time_tz(123_456_789, 0)])));
        cases.push(Some(Value::from(tuple![("i", bag![ion(b"1")])])));
        let mut errors = 0;
        for payload in cases {
            let g = one_node(payload);
            let borrowed = VmGraph::try_from_simple(&g).map(|g| format!("{:?}", g.payloads));
            errors += usize::from(borrowed.is_err());
            let owned = VmGraph::try_from_owned(g).map(|g| format!("{:?}", g.payloads));
            assert_eq!(
                owned.map_err(|e| e.to_string()),
                borrowed.map_err(|e| e.to_string())
            );
        }
        assert_eq!(errors, 2);
    }

    /// A payload of type JSON converts into the VM and back to an equal item.
    #[test]
    fn json_payloads_convert_both_ways() {
        let item = partiql_json::parse(r#"{"a": [1, "x", null]}"#, false).expect("JSON text");
        let json = Value::Json(Box::new(item));
        let g = one_node(Some(json));
        let back = vm(&g).to_simple().expect("converts back");
        assert_eq!(Graph::Simple(Rc::new(g)), Graph::Simple(Rc::new(back)));
    }

    /// A date past the years `partiql_value` holds converts into the VM but not back.
    #[test]
    fn far_dates_do_not_convert_back() {
        let g = one_node(None);
        let far = VmGraph {
            topology: Arc::clone(g.topology()),
            payloads: vec![Some(ValueOwned::Date(
                Date::from_ymd(20_000, 1, 1).unwrap(),
            ))]
            .into(),
            derived: Derived::default(),
        };
        assert_eq!(
            far.to_simple().unwrap_err().to_string(),
            "type error: node 0's payload has a date outside the years -9999 to 9999"
        );
    }

    /// An error in a graph nested in a payload names both positions, in each direction, with
    /// one `type error:` prefix.
    #[test]
    fn nested_graph_errors_name_both_positions() {
        let inner = one_node(Some(time_tz(123_456_789, 0)));
        let outer = one_node(Some(Value::from(Graph::from(inner))));
        assert_eq!(
            VmGraph::try_from_simple(&outer).unwrap_err().to_string(),
            "type error: node 0's payload has a graph whose node 0's payload has a time with 9 \
             fractional digits; the VM keeps 6"
        );

        let g = one_node(None);
        let far = Arc::new(VmGraph {
            topology: Arc::clone(g.topology()),
            payloads: vec![Some(ValueOwned::Date(
                Date::from_ymd(20_000, 1, 1).unwrap(),
            ))]
            .into(),
            derived: Derived::default(),
        });
        let outer = VmGraph {
            topology: Arc::clone(g.topology()),
            payloads: vec![Some(ValueOwned::Graph(GraphHandle::from(far)))].into(),
            derived: Derived::default(),
        };
        assert_eq!(
            outer.to_simple().unwrap_err().to_string(),
            "type error: node 0's payload has a graph whose node 0's payload has a date outside \
             the years -9999 to 9999"
        );
    }

    /// `has_field` sees an attribute whose value is MISSING, and follows the name's case rule.
    #[test]
    fn has_field_follows_binding_names() {
        let payload = from_value(&Value::from(tuple![("P", Value::Missing)])).unwrap();
        assert!(payload.has_field(&BindingsName::CaseSensitive("P".into())));
        assert!(!payload.has_field(&BindingsName::CaseSensitive("p".into())));
        assert!(payload.has_field(&BindingsName::CaseInsensitive("p".into())));
        assert!(!ValueOwned::I64(1).has_field(&BindingsName::CaseInsensitive("p".into())));
    }

    /// An arena keeps a graph alive until it is rewound past it; a value made owned keeps
    /// its own handle.
    #[test]
    fn arenas_own_their_graphs() {
        let g = vm(&one_node(Some(Value::from(1))));
        let arena = Arena::new(64);
        let before = arena.mark();
        let r = arena.alloc_graph(GraphHandle::from(Arc::clone(&g)));
        assert_eq!(Arc::strong_count(&g), 2);
        let owned = value_ref_to_owned(ValueRef::Graph(r));
        assert_eq!(Arc::strong_count(&g), 3);
        arena.rewind(before);
        assert_eq!(Arc::strong_count(&g), 2, "rewind drops the arena's handle");
        // Many graphs push the list past its capacity; the earlier references stay valid
        let refs: Vec<_> = (0..100)
            .map(|_| arena.alloc_graph(GraphHandle::from(Arc::clone(&g))))
            .collect();
        assert!(refs
            .iter()
            .all(|r| r.cmp(GraphHandle::from(Arc::clone(&g)).as_ref()).is_eq()));
        arena.reset();
        assert_eq!(Arc::strong_count(&g), 2, "reset drops them all");
        // A reference lent by an owned value reads the same graph and takes its own handle
        let lent = ValueRef::from_owned(&owned, &arena);
        assert!(
            matches!(value_ref_to_owned(lent), ValueOwned::Graph(h) if h.as_value() == Some(&g))
        );
        drop(owned);
        assert_eq!(Arc::strong_count(&g), 1);
    }

    /// The same for a store.
    #[test]
    fn arenas_own_their_stores() {
        let store = Arc::new(ShardedTestStore::new(1).node("a", &[], &[]));
        let handle = || GraphHandle::from(GraphStoreHandle::from(Arc::clone(&store)));
        let arena = Arena::new(64);
        let before = arena.mark();
        let r = arena.alloc_graph(handle());
        assert!(r.cmp(handle().as_ref()).is_eq());
        let kept = r.to_handle();
        arena.rewind(before);
        assert_eq!(Arc::strong_count(&store), 2, "only the kept handle is left");
        let GraphHandle::Store(kept_store) = &kept else {
            panic!("a store");
        };
        assert_eq!(kept_store.node_count(), 1);
        drop(kept);
        assert_eq!(Arc::strong_count(&store), 1);
    }
}
