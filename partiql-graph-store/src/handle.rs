//! [`GraphStoreHandle`], a shared store of any type.

use crate::store::{
    Adjacent, EdgeEnds, EdgeShape, Elem, ElemKey, ElemKind, GraphStore, NoNative, PropRead,
    SeedKey, StoreElem, StoreError, StoreKey,
};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt::{Debug, Formatter};
use std::hash::{Hash, Hasher};
use std::ops::ControlFlow;
use std::sync::Arc;

/// A shared [`GraphStore`] of any type, whose keys are all 64 bits. It is what a graph value
/// that is a store holds, and a clone of it is the same store.
///
/// Two handles are equal when they share one store. The graphs are never compared: reading two
/// stores through is no query operation. The order of handles is total, and means nothing.
#[derive(Clone)]
pub struct GraphStoreHandle(Arc<dyn DynStore>);

impl GraphStoreHandle {
    /// A handle to `store`.
    pub fn new<S>(store: S) -> Self
    where
        S: GraphStore<Native = NoNative> + Send + Sync,
    {
        Self::from(Arc::new(store))
    }

    fn address(&self) -> *const () {
        Arc::as_ptr(&self.0).cast()
    }
}

impl<S> From<Arc<S>> for GraphStoreHandle
where
    S: GraphStore<Native = NoNative> + Send + Sync,
{
    fn from(store: Arc<S>) -> Self {
        GraphStoreHandle(store)
    }
}

impl PartialEq for GraphStoreHandle {
    fn eq(&self, other: &Self) -> bool {
        self.address() == other.address()
    }
}

impl Eq for GraphStoreHandle {}

impl PartialOrd for GraphStoreHandle {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for GraphStoreHandle {
    fn cmp(&self, other: &Self) -> Ordering {
        self.address().cmp(&other.address())
    }
}

impl Hash for GraphStoreHandle {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.address().hash(state);
    }
}

impl Debug for GraphStoreHandle {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphStoreHandle")
            .field("nodes", &self.0.node_count())
            .finish_non_exhaustive()
    }
}

/// The callback of [`GraphStore::count_edges_by_labels`].
type OnEdgeGroup<'f> = dyn FnMut(&[u64], EdgeShape, u64) -> ControlFlow<()> + 'f;

/// [`GraphStore`] with 64-bit keys and no generic methods, which every store gives.
trait DynStore: Send + Sync {
    fn node_count(&self) -> u64;
    fn label(&self, name: &str, kind: ElemKind) -> Result<Option<u64>, StoreError>;
    fn prop(&self, name: &str) -> Result<Option<u64>, StoreError>;
    fn for_each_prop_name(
        &self,
        f: &mut dyn FnMut(&str, u64) -> ControlFlow<()>,
    ) -> Result<(), StoreError>;
    fn has_label(&self, elem: ElemKey, label: u64) -> Result<bool, StoreError>;
    fn has_any_label(&self, elem: ElemKey) -> Result<bool, StoreError>;
    fn ends(&self, edge: u64) -> Result<EdgeEnds<u64>, StoreError>;
    fn for_each_node(&self, f: &mut dyn FnMut(u64) -> ControlFlow<()>) -> Result<(), StoreError>;
    fn for_each_labeled_node(
        &self,
        label: u64,
        f: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Option<Result<(), StoreError>>;
    fn for_each_neighbor(
        &self,
        node: u64,
        dir: Adjacent,
        label: Option<u64>,
        f: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
    ) -> Result<(), StoreError>;
    fn degree(
        &self,
        node: u64,
        dir: Adjacent,
        label: Option<u64>,
    ) -> Option<Result<u64, StoreError>>;
    fn degree_reads_edges(&self) -> bool;
    fn read(&self, elem: ElemKey, prop: u64) -> Result<PropRead<'_, NoNative>, StoreError>;
    fn for_each_prop(
        &self,
        elem: ElemKey,
        f: &mut dyn FnMut(&str, PropRead<'_, NoNative>) -> ControlFlow<()>,
    ) -> Result<(), StoreError>;
    fn element_id(&self, elem: ElemKey) -> Result<Cow<'_, str>, StoreError>;
    fn seed(
        &self,
        prop: u64,
        key: SeedKey<'_>,
        f: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Option<Result<(), StoreError>>;
    fn count_nodes_by_labels(
        &self,
        f: &mut dyn FnMut(&[u64], u64) -> ControlFlow<()>,
    ) -> Option<Result<(), StoreError>>;
    fn count_edges_by_labels(&self, f: &mut OnEdgeGroup<'_>) -> Option<Result<(), StoreError>>;
}

/// The key of a number the store gave before.
fn key<K: StoreKey>(raw: u64) -> Result<K, StoreError> {
    K::from_u64(raw).ok_or(StoreError::Contract("a key did not read back"))
}

/// The keys of `labels`, in `keys`.
fn raw_labels<'k, L: StoreKey>(labels: &[L], keys: &'k mut Vec<u64>) -> &'k [u64] {
    keys.clear();
    keys.extend(labels.iter().map(|l| l.to_u64()));
    keys
}

fn elem<S: GraphStore>(raw: ElemKey) -> Result<StoreElem<S>, StoreError> {
    Elem::from_key(raw).ok_or(StoreError::Contract("a key did not read back"))
}

impl<S: GraphStore<Native = NoNative> + Send + Sync> DynStore for S {
    fn node_count(&self) -> u64 {
        GraphStore::node_count(self)
    }

    fn label(&self, name: &str, kind: ElemKind) -> Result<Option<u64>, StoreError> {
        Ok(GraphStore::label(self, name, kind)?.map(StoreKey::to_u64))
    }

    fn prop(&self, name: &str) -> Result<Option<u64>, StoreError> {
        Ok(GraphStore::prop(self, name)?.map(StoreKey::to_u64))
    }

    fn for_each_prop_name(
        &self,
        f: &mut dyn FnMut(&str, u64) -> ControlFlow<()>,
    ) -> Result<(), StoreError> {
        GraphStore::for_each_prop_name(self, |name, prop| f(name, prop.to_u64()))
    }

    fn has_label(&self, e: ElemKey, label: u64) -> Result<bool, StoreError> {
        GraphStore::has_label(self, elem::<S>(e)?, key(label)?)
    }

    fn has_any_label(&self, e: ElemKey) -> Result<bool, StoreError> {
        GraphStore::has_any_label(self, elem::<S>(e)?)
    }

    fn ends(&self, edge: u64) -> Result<EdgeEnds<u64>, StoreError> {
        let ends = GraphStore::ends(self, key(edge)?)?;
        Ok(EdgeEnds {
            from: ends.from.to_u64(),
            to: ends.to.to_u64(),
            direction: ends.direction,
        })
    }

    fn for_each_node(&self, f: &mut dyn FnMut(u64) -> ControlFlow<()>) -> Result<(), StoreError> {
        GraphStore::for_each_node(self, |n| f(n.to_u64()))
    }

    fn for_each_labeled_node(
        &self,
        label: u64,
        f: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Option<Result<(), StoreError>> {
        match key(label) {
            Ok(label) => GraphStore::for_each_labeled_node(self, label, |n| f(n.to_u64())),
            Err(e) => Some(Err(e)),
        }
    }

    fn for_each_neighbor(
        &self,
        node: u64,
        dir: Adjacent,
        label: Option<u64>,
        f: &mut dyn FnMut(u64, u64) -> ControlFlow<()>,
    ) -> Result<(), StoreError> {
        let label = label.map(key).transpose()?;
        GraphStore::for_each_neighbor(self, key(node)?, dir, label, |e, n| {
            f(e.to_u64(), n.to_u64())
        })
    }

    fn degree(
        &self,
        node: u64,
        dir: Adjacent,
        label: Option<u64>,
    ) -> Option<Result<u64, StoreError>> {
        let read = || Ok((key(node)?, label.map(key).transpose()?));
        match read() {
            Ok((node, label)) => GraphStore::degree(self, node, dir, label),
            Err(e) => Some(Err(e)),
        }
    }

    fn degree_reads_edges(&self) -> bool {
        GraphStore::degree_reads_edges(self)
    }

    fn read(&self, e: ElemKey, prop: u64) -> Result<PropRead<'_, NoNative>, StoreError> {
        GraphStore::read(self, elem::<S>(e)?, key(prop)?)
    }

    fn for_each_prop(
        &self,
        e: ElemKey,
        f: &mut dyn FnMut(&str, PropRead<'_, NoNative>) -> ControlFlow<()>,
    ) -> Result<(), StoreError> {
        GraphStore::for_each_prop(self, elem::<S>(e)?, f)
    }

    fn element_id(&self, e: ElemKey) -> Result<Cow<'_, str>, StoreError> {
        GraphStore::element_id(self, elem::<S>(e)?)
    }

    fn seed(
        &self,
        prop: u64,
        seed: SeedKey<'_>,
        f: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Option<Result<(), StoreError>> {
        match key(prop) {
            Ok(prop) => GraphStore::seed(self, prop, seed, |n| f(n.to_u64())),
            Err(e) => Some(Err(e)),
        }
    }

    fn count_nodes_by_labels(
        &self,
        f: &mut dyn FnMut(&[u64], u64) -> ControlFlow<()>,
    ) -> Option<Result<(), StoreError>> {
        let mut keys = vec![];
        GraphStore::count_nodes_by_labels(self, |labels, n| f(raw_labels(labels, &mut keys), n))
    }

    fn count_edges_by_labels(&self, f: &mut OnEdgeGroup<'_>) -> Option<Result<(), StoreError>> {
        let mut keys = vec![];
        GraphStore::count_edges_by_labels(self, |labels, shape, n| {
            f(raw_labels(labels, &mut keys), shape, n)
        })
    }
}

impl GraphStore for GraphStoreHandle {
    type Node = u64;
    type Edge = u64;
    type Label = u64;
    type Prop = u64;
    type Native = NoNative;

    fn node_count(&self) -> u64 {
        self.0.node_count()
    }

    fn label(&self, name: &str, kind: ElemKind) -> Result<Option<u64>, StoreError> {
        self.0.label(name, kind)
    }

    fn prop(&self, name: &str) -> Result<Option<u64>, StoreError> {
        self.0.prop(name)
    }

    fn for_each_prop_name<F>(&self, mut f: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, u64) -> ControlFlow<()>,
    {
        self.0.for_each_prop_name(&mut f)
    }

    fn has_label(&self, elem: ElemKey, label: u64) -> Result<bool, StoreError> {
        self.0.has_label(elem, label)
    }

    fn has_any_label(&self, elem: ElemKey) -> Result<bool, StoreError> {
        self.0.has_any_label(elem)
    }

    fn ends(&self, edge: u64) -> Result<EdgeEnds<u64>, StoreError> {
        self.0.ends(edge)
    }

    fn for_each_node<F>(&self, mut f: F) -> Result<(), StoreError>
    where
        F: FnMut(u64) -> ControlFlow<()>,
    {
        self.0.for_each_node(&mut f)
    }

    fn for_each_labeled_node<F>(&self, label: u64, mut f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(u64) -> ControlFlow<()>,
    {
        self.0.for_each_labeled_node(label, &mut f)
    }

    fn for_each_neighbor<F>(
        &self,
        node: u64,
        dir: Adjacent,
        label: Option<u64>,
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(u64, u64) -> ControlFlow<()>,
    {
        self.0.for_each_neighbor(node, dir, label, &mut f)
    }

    fn degree(
        &self,
        node: u64,
        dir: Adjacent,
        label: Option<u64>,
    ) -> Option<Result<u64, StoreError>> {
        self.0.degree(node, dir, label)
    }

    fn degree_reads_edges(&self) -> bool {
        self.0.degree_reads_edges()
    }

    fn read(&self, elem: ElemKey, prop: u64) -> Result<PropRead<'_, NoNative>, StoreError> {
        self.0.read(elem, prop)
    }

    fn for_each_prop<F>(&self, elem: ElemKey, mut f: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, PropRead<'_, NoNative>) -> ControlFlow<()>,
    {
        self.0.for_each_prop(elem, &mut f)
    }

    fn element_id(&self, elem: ElemKey) -> Result<Cow<'_, str>, StoreError> {
        self.0.element_id(elem)
    }

    fn seed<F>(&self, prop: u64, key: SeedKey<'_>, mut f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(u64) -> ControlFlow<()>,
    {
        self.0.seed(prop, key, &mut f)
    }

    fn count_nodes_by_labels<F>(&self, mut f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(&[u64], u64) -> ControlFlow<()>,
    {
        self.0.count_nodes_by_labels(&mut f)
    }

    fn count_edges_by_labels<F>(&self, mut f: F) -> Option<Result<(), StoreError>>
    where
        F: FnMut(&[u64], EdgeShape, u64) -> ControlFlow<()>,
    {
        self.0.count_edges_by_labels(&mut f)
    }
}
