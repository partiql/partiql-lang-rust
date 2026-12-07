#![deny(rust_2018_idioms)]
#![deny(clippy::all)]
//! Typing conformance for PartiQL: reference typing results for the PartiQL typing cases, and
//! the tools to hold a typer to them.
//!
//! - [`golden`]: the records (the typer suite and the fixture inputs, each with its reference
//!   plan, types and problems) and their manifest;
//! - [`typing`]: the shared typing cases and catalogs of `partiql-tests`, and a runner that
//!   holds a typer to the cases' result types;
//! - [`catalog`]: the catalogs the records are planned against, from the shared catalogs;
//! - [`ir`]: a record's plan as a [`partiql_ir::Plan`], built through the public constructors;
//! - [`compare`]: a produced plan and its problems against a record;
//! - [`ledger`] and [`runner`]: per-suite pass lists, held as a ratchet.
//!
//! The data is generated outside this repository; see the crate README for its provenance and
//! how it is regenerated.

pub mod catalog;
pub mod compare;
pub mod golden;
pub mod ir;
pub mod ledger;
pub mod runner;
mod sha256;
pub mod typing;
