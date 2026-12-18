//! SQL/JSON for PartiQL. EXPERIMENTAL: the API may change in any release.
//!
//! - [`num`]: the numbers of SQL/JSON scalars, with PartiQL's arithmetic and exact comparison.
//! - [`path`]: the SQL/JSON path language of SQL:2023 §9.45 and §9.46, compiled to an IR.
//!
//! PLK (partiql-lang-kotlin) 1.9.0 is the reference for every behavior here. Untrusted input never panics: the crate forbids `unsafe`,
//! and the hand-written modules deny `unwrap`, `expect`, slice indexing, unchecked arithmetic and truncating casts.

#![deny(rust_2018_idioms)]
#![deny(clippy::all)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::cast_possible_truncation
    )
)]

pub mod num;
pub mod path;
