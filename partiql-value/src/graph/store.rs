//! [`GraphStore`] for PartiQL's in-memory graphs.

use super::{Adjacent, EdgeEnds, GEdgeId, GElemRef, GLabelId, GNodeId, GraphTopology, SimpleGraph};
use crate::{Bag, DateTime, Value};
use partiql_graph_store::{
    EdgeShape, ElemKind, GraphStore, NoNative, PropRead, ScalarRef, StoreError, StoreKey,
};
use rust_decimal::Decimal;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ops::ControlFlow;
use std::sync::{Arc, OnceLock};
use time::{OffsetDateTime, PrimitiveDateTime, UtcOffset};

macro_rules! store_key {
    ($($id:ident),*) => {$(
        impl StoreKey for $id {
            #[inline]
            fn to_u64(self) -> u64 {
                u64::from(self.0)
            }
            #[inline]
            fn from_u64(raw: u64) -> Option<Self> {
                u32::try_from(raw).ok().map($id)
            }
        }
    )*};
}
store_key!(GNodeId, GEdgeId, GLabelId);

/// The error for an element the graph does not have, which only a key of another graph names.
const NOT_HERE: StoreError = StoreError::Contract("an element is not in the graph");

/// The steps of `node` that [`GraphStore::for_each_neighbor`] gives.
#[inline]
fn steps(
    topology: &GraphTopology,
    node: GNodeId,
    dir: Adjacent,
    label: Option<GLabelId>,
) -> &[super::Step] {
    match label {
        Some(label) => topology.index().labeled_steps(node, dir, label),
        None => topology.index().steps(node, dir),
    }
}

/// The graph without its payloads, so with no properties: what matching reads when the engine
/// that runs it reads the payloads itself.
impl GraphStore for GraphTopology {
    type Node = GNodeId;
    type Edge = GEdgeId;
    type Label = GLabelId;
    type Prop = u32;
    type Native = NoNative;

    const REENTRANT: bool = true;

    fn node_count(&self) -> u64 {
        GraphTopology::node_count(self) as u64
    }

    fn label(&self, name: &str, _: ElemKind) -> Result<Option<GLabelId>, StoreError> {
        Ok(self.label_id(name))
    }

    fn prop(&self, _: &str) -> Result<Option<u32>, StoreError> {
        Ok(None)
    }

    fn for_each_prop_name<F>(&self, _: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, u32) -> ControlFlow<()>,
    {
        Ok(())
    }

    #[inline]
    fn has_label(&self, elem: GElemRef, label: GLabelId) -> Result<bool, StoreError> {
        Ok(GraphTopology::has_label(self, elem, label))
    }

    #[inline]
    fn has_any_label(&self, elem: GElemRef) -> Result<bool, StoreError> {
        Ok(!self.labels(elem).is_empty())
    }

    #[inline]
    fn ends(&self, edge: GEdgeId) -> Result<EdgeEnds, StoreError> {
        GraphTopology::ends(self, edge).ok_or(NOT_HERE)
    }

    #[inline]
    fn for_each_node<F>(&self, mut f: F) -> Result<(), StoreError>
    where
        F: FnMut(GNodeId) -> ControlFlow<()>,
    {
        for node in self.nodes() {
            if f(node).is_break() {
                break;
            }
        }
        Ok(())
    }

    #[inline]
    fn for_each_labeled_node<F>(&self, label: GLabelId, mut f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(GNodeId) -> ControlFlow<()>,
    {
        for node in self.labeled_nodes(label) {
            if f(*node).is_break() {
                break;
            }
        }
        Some(Ok(()))
    }

    #[inline]
    fn for_each_neighbor<F>(
        &self,
        node: GNodeId,
        dir: Adjacent,
        label: Option<GLabelId>,
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(GEdgeId, GNodeId) -> ControlFlow<()>,
    {
        for step in steps(self, node, dir, label) {
            if f(step.edge, step.other).is_break() {
                break;
            }
        }
        Ok(())
    }

    #[inline]
    fn degree(
        &self,
        node: GNodeId,
        dir: Adjacent,
        label: Option<GLabelId>,
    ) -> Option<Result<u64, StoreError>> {
        Some(Ok(steps(self, node, dir, label).len() as u64))
    }

    #[inline]
    fn degree_reads_edges(&self) -> bool {
        false
    }

    fn read(&self, _: GElemRef, _: u32) -> Result<PropRead<'_, NoNative>, StoreError> {
        Ok(PropRead::Missing)
    }

    fn for_each_prop<F>(&self, _: GElemRef, _: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, PropRead<'_, NoNative>) -> ControlFlow<()>,
    {
        Ok(())
    }

    fn element_id(&self, elem: GElemRef) -> Result<Cow<'_, str>, StoreError> {
        self.id(elem).map(Cow::Borrowed).ok_or(NOT_HERE)
    }

    fn count_nodes_by_labels<F>(&self, mut f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(&[GLabelId], u64) -> ControlFlow<()>,
    {
        for (labels, count) in &self.tally().nodes {
            if f(labels, *count).is_break() {
                break;
            }
        }
        Some(Ok(()))
    }

    fn count_edges_by_labels<F>(&self, mut f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(&[GLabelId], EdgeShape, u64) -> ControlFlow<()>,
    {
        for group in &self.tally().edges {
            let shape = EdgeShape {
                direction: group.direction,
                self_loop: group.self_loop,
            };
            if f(&group.labels, shape, group.count).is_break() {
                break;
            }
        }
        Some(Ok(()))
    }
}

/// The names of the properties of a graph's payloads, sorted. A property's key is its position.
#[derive(Default)]
struct PropNames(OnceLock<Vec<String>>);

impl SimpleGraph {
    fn prop_names(&self) -> Arc<PropNames> {
        let names = self.derived::<PropNames>();
        names.0.get_or_init(|| {
            let tuples = self.payloads().iter().filter_map(|p| match p {
                Some(Value::Tuple(t)) => Some(t),
                _ => None,
            });
            let names: BTreeSet<&String> = tuples.flat_map(|t| t.pairs().map(|(n, _)| n)).collect();
            names.into_iter().cloned().collect()
        });
        names
    }
}

/// A property is an attribute of an element's struct payload. An element with no payload, or one
/// that is not a struct, has no properties.
impl GraphStore for SimpleGraph {
    type Node = GNodeId;
    type Edge = GEdgeId;
    type Label = GLabelId;
    type Prop = u32;
    type Native = Value;

    const REENTRANT: bool = true;

    fn node_count(&self) -> u64 {
        GraphStore::node_count(&**self.topology())
    }

    fn label(&self, name: &str, kind: ElemKind) -> Result<Option<GLabelId>, StoreError> {
        GraphStore::label(&**self.topology(), name, kind)
    }

    fn prop(&self, name: &str) -> Result<Option<u32>, StoreError> {
        let names = self.prop_names();
        let names = names.0.get().map_or(&[][..], Vec::as_slice);
        Ok(names
            .binary_search_by(|n| n.as_str().cmp(name))
            .ok()
            .and_then(|i| u32::try_from(i).ok()))
    }

    fn for_each_prop_name<F>(&self, mut f: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, u32) -> ControlFlow<()>,
    {
        let names = self.prop_names();
        for (name, prop) in names.0.get().into_iter().flatten().zip(0..) {
            if f(name, prop).is_break() {
                break;
            }
        }
        Ok(())
    }

    fn has_label(&self, elem: GElemRef, label: GLabelId) -> Result<bool, StoreError> {
        GraphStore::has_label(&**self.topology(), elem, label)
    }

    fn has_any_label(&self, elem: GElemRef) -> Result<bool, StoreError> {
        GraphStore::has_any_label(&**self.topology(), elem)
    }

    fn ends(&self, edge: GEdgeId) -> Result<EdgeEnds, StoreError> {
        GraphStore::ends(&**self.topology(), edge)
    }

    fn for_each_node<F>(&self, f: F) -> Result<(), StoreError>
    where
        F: FnMut(GNodeId) -> ControlFlow<()>,
    {
        GraphStore::for_each_node(&**self.topology(), f)
    }

    fn for_each_labeled_node<F>(&self, label: GLabelId, f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(GNodeId) -> ControlFlow<()>,
    {
        GraphStore::for_each_labeled_node(&**self.topology(), label, f)
    }

    fn for_each_neighbor<F>(
        &self,
        node: GNodeId,
        dir: Adjacent,
        label: Option<GLabelId>,
        f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(GEdgeId, GNodeId) -> ControlFlow<()>,
    {
        GraphStore::for_each_neighbor(&**self.topology(), node, dir, label, f)
    }

    fn degree(
        &self,
        node: GNodeId,
        dir: Adjacent,
        label: Option<GLabelId>,
    ) -> Option<Result<u64, StoreError>> {
        GraphStore::degree(&**self.topology(), node, dir, label)
    }

    fn degree_reads_edges(&self) -> bool {
        GraphStore::degree_reads_edges(&**self.topology())
    }

    fn read(&self, elem: GElemRef, prop: u32) -> Result<PropRead<'_, Value>, StoreError> {
        let names = self.prop_names();
        let name = names.0.get().and_then(|n| n.get(prop as usize));
        Ok(match (self.payload(elem), name) {
            (Some(Value::Tuple(tuple)), Some(name)) => tuple
                .pairs()
                .find(|(n, _)| *n == name)
                .map_or(PropRead::Missing, |(_, v)| PropRead::Native(v)),
            _ => PropRead::Missing,
        })
    }

    fn for_each_prop<F>(&self, elem: GElemRef, mut f: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, PropRead<'_, Value>) -> ControlFlow<()>,
    {
        if let Some(Value::Tuple(tuple)) = self.payload(elem) {
            for (name, value) in tuple.pairs() {
                if f(name, PropRead::Native(value)).is_break() {
                    break;
                }
            }
        }
        Ok(())
    }

    fn element_id(&self, elem: GElemRef) -> Result<Cow<'_, str>, StoreError> {
        GraphStore::element_id(&**self.topology(), elem)
    }

    fn count_nodes_by_labels<F>(&self, f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(&[GLabelId], u64) -> ControlFlow<()>,
    {
        GraphStore::count_nodes_by_labels(&**self.topology(), f)
    }

    fn count_edges_by_labels<F>(&self, f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(&[GLabelId], EdgeShape, u64) -> ControlFlow<()>,
    {
        GraphStore::count_edges_by_labels(&**self.topology(), f)
    }
}

/// The value a query reads for a property that a store returned, `None` when the element does not
/// have it, or what it has that a [`Value`] cannot hold.
pub fn property_value(read: PropRead<'_, NoNative>) -> Result<Option<Value>, &'static str> {
    Ok(match read {
        PropRead::Missing => None,
        PropRead::Null => Some(Value::Null),
        PropRead::Scalar(scalar) => Some(scalar_value(scalar)?),
        PropRead::Bag(items) => {
            let items: Result<Vec<Value>, &'static str> =
                items.into_iter().map(scalar_value).collect();
            Some(Value::from(Bag::from(items?)))
        }
        PropRead::Native(never) => match *never {},
        _ => return Err("has a kind of value that PartiQL does not know"),
    })
}

fn scalar_value(scalar: ScalarRef<'_>) -> Result<Value, &'static str> {
    const PAST_DECIMAL: &str = "has a decimal that PartiQL cannot hold";
    const PAST_TIMESTAMP: &str = "has a timestamp that PartiQL cannot hold";
    Ok(match scalar {
        ScalarRef::Bool(b) => Value::Boolean(b),
        ScalarRef::Int(i) => Value::Integer(i),
        ScalarRef::UInt(u) => match i64::try_from(u) {
            Ok(i) => Value::Integer(i),
            Err(_) => Value::from(Decimal::from(u)),
        },
        ScalarRef::Float(f) => Value::from(f),
        ScalarRef::Decimal { mantissa, scale } => Value::from(
            Decimal::try_from_i128_with_scale(mantissa, scale).map_err(|_| PAST_DECIMAL)?,
        ),
        ScalarRef::Timestamp {
            nanos,
            offset_minutes,
        } => {
            let past = |_| PAST_TIMESTAMP;
            let utc = OffsetDateTime::from_unix_timestamp_nanos(nanos).map_err(past)?;
            Value::from(match offset_minutes {
                None => DateTime::Timestamp(PrimitiveDateTime::new(utc.date(), utc.time())),
                Some(minutes) => {
                    let offset =
                        UtcOffset::from_whole_seconds(i32::from(minutes) * 60).map_err(past)?;
                    DateTime::TimestampWithTz(utc.checked_to_offset(offset).ok_or(PAST_TIMESTAMP)?)
                }
            })
        }
        ScalarRef::Str(s) => Value::from(s.into_owned()),
        _ => return Err("has a kind of value that PartiQL does not know"),
    })
}
