//! The [`GraphTypes`] of a store.

use crate::result::GraphElement;
use crate::types::GraphTypes;
use lasso::Spur;
use partiql_graph_store::{ElemKey, GraphStore, StoreKey};
use std::fmt::{Debug, Formatter};
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;

/// The [`GraphTypes`] of the store `S`: its keys, and interned variable names.
pub struct StoreTypes<S>(PhantomData<fn() -> S>);

impl<S> Debug for StoreTypes<S> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("StoreTypes")
    }
}

impl<S> Clone for StoreTypes<S> {
    fn clone(&self) -> Self {
        StoreTypes(PhantomData)
    }
}

impl<S> PartialEq for StoreTypes<S> {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl<S> Eq for StoreTypes<S> {}

impl<S> Hash for StoreTypes<S> {
    fn hash<H: Hasher>(&self, _: &mut H) {}
}

impl<S: GraphStore> GraphTypes for StoreTypes<S> {
    type Binder = Spur;
    type Label = S::Label;
    type NodeId = S::Node;
    type EdgeId = S::Edge;
}

impl<S: GraphStore> From<&GraphElement<'_, StoreTypes<S>>> for ElemKey {
    fn from(element: &GraphElement<'_, StoreTypes<S>>) -> Self {
        match element {
            GraphElement::Node(id) => ElemKey::Node(id.to_u64()),
            GraphElement::Edge(id) => ElemKey::Edge(id.to_u64()),
        }
    }
}
