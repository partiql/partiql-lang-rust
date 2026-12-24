#![deny(rust_2018_idioms)]
#![deny(clippy::all)]

//! The contract between PartiQL's graph matching and the graph it matches: [`GraphStore`].
//!
//! Implement it for a graph that PartiQL does not own, such as one in a sharded store, and wrap
//! the store in a [`GraphStoreHandle`] to query it as a graph value. PartiQL's own in-memory
//! graphs implement it too, and are matched through generics, with no dynamic dispatch.
//!
//! This crate has no dependencies, so an implementation depends only on it.
//!
//! EXPERIMENTAL: the API of this crate may change in any release.

mod handle;
mod store;
#[cfg(feature = "testkit")]
pub mod testkit;

pub use handle::GraphStoreHandle;
pub use store::{
    Adjacent, EdgeDirection, EdgeEnds, EdgeShape, Elem, ElemKey, ElemKind, GraphStore, NoNative,
    PropRead, ScalarRef, SeedKey, StoreElem, StoreError, StoreKey,
};
