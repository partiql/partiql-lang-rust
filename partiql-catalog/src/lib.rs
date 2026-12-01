#![deny(rust_2018_idioms)]
#![deny(clippy::all)]

pub mod call_defs;

pub mod context;

pub mod catalog;
pub mod extension;
pub mod scalar_fn;
pub mod table_fn;
// EXPERIMENTAL: the typed planning API, behind the `experimental` feature.
#[cfg(feature = "experimental")]
pub mod typed;
