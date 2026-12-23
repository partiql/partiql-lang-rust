//! SQL/JSON for PartiQL. EXPERIMENTAL: the API may change in any release.
//!
//! - [`cast`]: the cast of `JSON_VALUE ... RETURNING`, to a [`SqlJsonType`].
//! - [`num`]: the numbers of SQL/JSON scalars, with PartiQL's arithmetic and exact comparison.
//! - [`parse`] and [`parse_utf8`]: JSON text (RFC 8259) into an SQL/JSON item of `partiql-json-item`, as SQL:2023
//!   §9.42, "Parsing JSON text", describes.
//! - [`write`]: an SQL/JSON item as JSON text, as SQL:2023 §9.43, "Serializing an SQL/JSON item", describes.
//! - [`ops`]: the options of `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` that a plan keeps.
//! - [`path`]: the SQL/JSON path language of SQL:2023 §9.45 and §9.46, compiled to an IR and run over SQL/JSON
//!   items in lax and strict mode, with a work budget and memory caps per call.
//!
//! PLK (partiql-lang-kotlin) 1.9.0 and RFC 0107 are the reference for every behavior here. Untrusted input never
//! panics: the crate forbids `unsafe`, and the hand-written modules deny `unwrap`, `expect`, slice indexing,
//! unchecked arithmetic and truncating casts. The JSON text parser's byte scanners are the one exception for
//! indexing, as `parse.rs` explains.
//! Unchecked arithmetic is allowed in the byte scanners, in parts of `num`, and in the comparison and text code of
//! the path evaluator, and each place explains its bounds. A truncating cast is allowed only where a saturating
//! `as` is the rule, as in `cast`, which converts a double to an integer or a float as Kotlin's `toLong` and
//! `toFloat` do.
//!
//! # Not supported yet
//!
//! Values of type JSON follow RFC 0107 (partiql/partiql-lang#107). What the RFC leaves for later, or
//! partiql-lang-kotlin 1.9.0 doesn't build yet, is refused, never given a guessed result. The refusals, and what
//! to write instead:
//!
//! - **A path step on a value of type JSON**, such as `j.a`, `j['a']`, `j[0]`, `j[*]` or `j.*` (SQL:2023's
//!   simplified accessor, §6.36), is FEATURE_NOT_SUPPORTED in both modes. Read a member with
//!   `JSON_QUERY(j, 'lax $.a')` for a value of type JSON, or `JSON_VALUE(j, 'lax $.a')` for an SQL scalar. When
//!   lowering knows the type, as for `JSON('{}').a`, it is a compile error. Otherwise, as for `i.a` where `i` comes
//!   from `FROM JSON(...) AS i`, the query fails when it runs.
//! - **`UNPIVOT` and `SELECT x.*`** on a value of type JSON are FEATURE_NOT_SUPPORTED. Read the members with an
//!   SQL/JSON path instead, such as `JSON_QUERY(j, 'lax $.keyvalue()' WITH ARRAY WRAPPER)`.
//! - **`CAST`.** Only a value of type JSON, or NULL, casts to JSON, and a value of type JSON casts to nothing
//!   else (SQL:2023 §6.13). Any other cast is UNDEFINED_CAST: a compile error when lowering knows both types, and
//!   otherwise MISSING in permissive mode and an error in strict mode. Use `JSON(text)` to parse JSON text, and
//!   `JSON_VALUE ... RETURNING` to read an SQL value. An Ion value to JSON is FEATURE_NOT_SUPPORTED, because the
//!   RFC hasn't decided how each Ion value maps.
//! - **Comparison.** Comparing a value of type JSON, with JSON or with any other type, is FEATURE_NOT_SUPPORTED
//!   in both modes: `=`, `<>`, `<`, `BETWEEN`, `IN`, `NULLIF`, simple `CASE`, a join on a JSON key,
//!   `DISTINCT`, in an aggregate or a `COLL_*` function too, `GROUP BY`, `ORDER BY`, `MIN`, `MAX` and the set
//!   operations that match rows, with JSON at any depth. A pair with NULL or MISSING at the top is not compared,
//!   and neither is one value alone in `ORDER BY` or `MIN`. Compare an SQL value read with `JSON_VALUE` instead.
//! - **`||` and `IN`** don't take a value of type JSON (`||` on either side, `IN` on the right):
//!   FUNCTION_TYPE_MISMATCH. Read a scalar with `JSON_VALUE` first. `FROM` iterates an SQL/JSON array.
//!
//! # JSON text
//!
//! The parser follows PLK's `JsonTextParser`
//! (`partiql-spi/src/main/kotlin/org/partiql/spi/internal/value/json/JsonTextParser.kt`), so the same text gives the
//! same item, or the same error code, REASON and OFFSET.
//!
//! **Numbers.** A number has the type of the PartiQL literal written the same way: DOUBLE PRECISION with an
//! exponent, DECIMAL with a fraction, and otherwise INTEGER, BIGINT or DECIMAL by size. An exact number keeps every
//! digit, and its precision is the digit count of its unscaled value, so `0.001` is DECIMAL(1,3).
//!
//! **Limits.** Every length counts UTF-16 code units, as PLK's do, so the same text hits the same limit in both. The
//! limits are [`MAX_TEXT_LENGTH`], [`MAX_DEPTH`], [`MAX_NUMBER_LENGTH`], [`MAX_STRING_LENGTH`] and
//! [`MAX_KEY_LENGTH`].
//!
//! **The order of errors.** PLK hands tokenizing to Jackson 2.17 and checks each token Jackson returns. Jackson
//! reads ahead of the token it returns, so PLK's errors come in Jackson's order, not the text's. This parser keeps
//! that order:
//!
//! - Jackson returns a key only after it has read the `:` and lexed the start of the member's value. A number or
//!   a `true`, `false` or `null` value is lexed in full, but a string or container value is only started. Only then
//!   are the key's lone surrogates and repeats checked. The key length is Jackson's own check, at the key's end.
//! - With unique keys, a repeated key is reported before a syntax error later in the text, as PLK does, though
//!   SQL:2023 §9.42, General Rule 3.a.iii checks for invalid text first.
//! - After the root value, one more token is lexed. If it lexes, the error is "there is more text after the
//!   value". If it doesn't, the error is that token's own.
//!
//! Jackson reads a text of more than 32,768 characters 4,000 characters at a time, and a number that crosses a
//! boundary takes a slower path with other error offsets. This parser follows the same boundaries. PLK's real
//! buffer can be larger, because Jackson reuses a thread's largest buffer, so only offsets of such numbers can
//! differ on the JVM.
//!
//! **Fatal errors.** A lone surrogate, escaped, is [`JsonError::FeatureNotSupported`], and a limit is
//! [`JsonError::JsonLimitExceeded`]. [`JsonError::Internal`] is a bug in this crate. All three are fatal in both
//! modes: one row can stop a permissive query.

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

pub mod cast;
mod error;
mod ident;
#[allow(clippy::all)]
mod java_ident;
mod keys;
pub mod num;
pub mod ops;
mod parse;
pub mod path;
mod utf16;
mod write;

pub use cast::SqlJsonType;
pub use error::{feature, InvalidTextReason, JsonError, JsonErrorCode, JsonLimit};
pub use parse::{parse, parse_utf8, JsonTextParser};
pub use write::write;

/// The deepest nesting of arrays and objects in JSON text: 255 levels parse, and 256 fail.
pub const MAX_DEPTH: usize = partiql_json_item::MAX_DEPTH;

/// The most characters a number in JSON text may have, its sign included.
pub const MAX_NUMBER_LENGTH: usize = 1_000;

/// The longest string in JSON text, in UTF-16 code units, after escapes are decoded.
pub const MAX_STRING_LENGTH: usize = 5_000_000;

/// The longest key in JSON text, in UTF-16 code units, after escapes are decoded.
pub const MAX_KEY_LENGTH: usize = 50_000;

/// The longest JSON text, in UTF-16 code units. It is checked before the text is parsed.
pub const MAX_TEXT_LENGTH: usize = 20_000_000;

/// The most characters of an out-of-range number kept in its error.
pub const MAX_NUMBER_PREVIEW_LENGTH: usize = 32;
