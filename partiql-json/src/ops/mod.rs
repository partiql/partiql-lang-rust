//! The options of `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` (SQL:2023 §6.28, §6.35 and §8.23). EXPERIMENTAL.
//!
//! These are the clauses the query operators keep in a plan, after lowering has refused what PLK 1.9.0 refuses:
//! `ERROR ON EMPTY` and `ERROR ON ERROR` are not here, because no plan can hold them.
//!
//! [`json_value`], [`json_query`] and [`json_exists`] run the operators. They port PLK 1.9.0's
//! `JsonQueryOperators` and take engine values as [`SqlIn`], so both engines share one implementation and only
//! convert values at their edges. Each call gets its own work budget, [`OpCx::limits`].
//!
//! # Errors
//!
//! An exception condition inside an operator, such as invalid JSON text (22032), a path error, or a failed
//! `RETURNING` cast, goes to the operator's `ON EMPTY` or `ON ERROR` behavior, in both typing modes. The functions
//! return an error only for what PLK raises as it is:
//!
//! - TYPE_UNEXPECTED for a context item that is neither a string nor a value of type JSON. An engine gives MISSING
//!   for it in permissive mode, and an error in strict mode.
//! - JSON_LIMIT_EXCEEDED, FEATURE_NOT_SUPPORTED and INTERNAL_ERROR, which are fatal in both modes:
//!   [`JsonError::is_fatal`](crate::JsonError::is_fatal).
//!
//! # Differences from PLK
//!
//! - PLR has no CLOB, so a CLOB input or argument has no case here.
//! - An item PLK can hold and an SQL/JSON item of `partiql-json-item` can't is refused, fatal: a wrapper array
//!   nested deeper than 255 levels is JSON_LIMIT_EXCEEDED, and a computed DECIMAL past 1,000 digits or scale is
//!   FEATURE_NOT_SUPPORTED.

mod run;

pub use partiql_json_item::ClockDate;

pub use run::{
    json_exists, json_query, json_value, today_utc, ExistsOutcome, JsonOpSite, JsonOut,
    JsonQueryOptions, JsonValueOptions, OpCx, OpScratch, PassingSpec, QueryOutcome, SqlIn,
    ValueOutcome, UNUSED_DATE,
};

/// The wrapper clause of `JSON_QUERY`. With no clause, it is [`JsonWrapper::Without`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum JsonWrapper {
    /// `WITHOUT [ARRAY] WRAPPER`.
    #[default]
    Without,
    /// `WITH CONDITIONAL [ARRAY] WRAPPER`.
    Conditional,
    /// `WITH [UNCONDITIONAL] [ARRAY] WRAPPER`.
    Unconditional,
}

/// The quotes clause of `JSON_QUERY`. With no clause, it is [`JsonQuotes::Keep`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum JsonQuotes {
    /// `KEEP QUOTES [ON SCALAR STRING]`.
    #[default]
    Keep,
    /// `OMIT QUOTES [ON SCALAR STRING]`.
    Omit,
}

/// What `JSON_QUERY` returns for an empty result (`ON EMPTY`) or an error (`ON ERROR`). With no clause, it is
/// [`JsonQueryOn::Null`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum JsonQueryOn {
    /// `NULL ON ...`.
    #[default]
    Null,
    /// `EMPTY ARRAY ON ...`.
    EmptyArray,
    /// `EMPTY OBJECT ON ...`.
    EmptyObject,
}

/// What `JSON_EXISTS` returns on an error. With no clause, it is [`JsonExistsOn::False`] (§8.23 SR 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum JsonExistsOn {
    /// `TRUE ON ERROR`.
    True,
    /// `FALSE ON ERROR`.
    #[default]
    False,
    /// `UNKNOWN ON ERROR`: SQL NULL.
    Unknown,
}

/// The SQL integer type of a `PASSING` argument, where lowering knows it. PLK keeps it in the SQL/JSON item, and
/// path arithmetic overflows at its bounds: `$v + 2147483647` is out of range for an INT `$v`, and not for a BIGINT
/// one. TINYINT and SMALLINT are INT, as PLK's `scalarOf` makes them (`JsonQueryOperators.kt:138-139`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum IntWidth {
    /// INT, 32 bits.
    Int,
    /// BIGINT, 64 bits.
    BigInt,
}
