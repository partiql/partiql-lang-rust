//! The options of `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` (SQL:2023 §6.28, §6.35 and §8.23). EXPERIMENTAL.
//!
//! These are the clauses the query operators keep in a plan, after lowering has refused what PLK 1.9.0 refuses:
//! `ERROR ON EMPTY` and `ERROR ON ERROR` are not here, because no plan can hold them.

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
