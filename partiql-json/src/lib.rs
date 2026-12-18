//! JSON text for PartiQL. EXPERIMENTAL: the API may change in any release.
//!
//! [`parse`] reads JSON text (RFC 8259) into an SQL/JSON item of `partiql-json-item`, as SQL:2023 Subclause 9.42,
//! "Parsing JSON text", describes. It follows PLK 1.9.0's `JsonTextParser`
//! (`partiql-spi/src/main/kotlin/org/partiql/spi/internal/value/json/JsonTextParser.kt`), so the same text gives the
//! same item, or the same error code, REASON and OFFSET.
//!
//! # Numbers
//!
//! A number has the type of the PartiQL literal written the same way: DOUBLE PRECISION with an exponent, DECIMAL
//! with a fraction, and otherwise INTEGER, BIGINT or DECIMAL by size. An exact number keeps every digit, and its
//! precision is the digit count of its unscaled value, so `0.001` is DECIMAL(1,3).
//!
//! # Limits
//!
//! Every length counts UTF-16 code units, as PLK's do, so the same text hits the same limit in both. The limits
//! are [`MAX_TEXT_LENGTH`], [`MAX_DEPTH`], [`MAX_NUMBER_LENGTH`], [`MAX_STRING_LENGTH`] and [`MAX_KEY_LENGTH`].
//!
//! # The order of errors
//!
//! PLK hands tokenizing to Jackson 2.17 and checks each token Jackson returns. Jackson reads ahead of the token it
//! returns, so PLK's errors come in Jackson's order, not the text's. This parser keeps that order:
//!
//! - Jackson returns a key only after it has read the `:` and lexed the start of the member's value. A number or
//!   a `true`, `false` or `null` value is lexed in full, but a string or container value is only started. Only then
//!   are the key's lone surrogates and repeats checked. The key length is Jackson's own check, at the key's end.
//! - With unique keys, a repeated key is reported before a syntax error later in the text, as PLK does, though
//!   SQL:2023 Subclause 9.42, General Rule 3.a.iii checks for invalid text first.
//! - After the root value, one more token is lexed. If it lexes, the error is "there is more text after the
//!   value". If it doesn't, the error is that token's own.
//!
//! Jackson reads a text of more than 32,768 characters 4,000 characters at a time, and a number that crosses a
//! boundary takes a slower path with other error offsets. This parser follows the same boundaries. PLK's real
//! buffer can be larger, because Jackson reuses a thread's largest buffer, so only offsets of such numbers can
//! differ on the JVM.
//!
//! # Errors
//!
//! A lone surrogate, escaped, is [`JsonError::FeatureNotSupported`], and a limit is
//! [`JsonError::JsonLimitExceeded`]. Both are fatal in both modes: one row can stop a permissive query.

#![deny(rust_2018_idioms)]
#![deny(clippy::all)]
#![forbid(unsafe_code)]

mod error;
mod ident;
#[allow(clippy::all)]
mod java_ident;
mod keys;
mod parse;
mod utf16;

pub use error::{InvalidTextReason, JsonError, JsonErrorCode, JsonLimit};
pub use parse::{parse, parse_utf8, JsonTextParser};

/// The deepest nesting of arrays and objects: 255 levels parse, and 256 fail.
pub const MAX_DEPTH: usize = partiql_json_item::MAX_DEPTH;

/// The most characters a number may have, its sign included.
pub const MAX_NUMBER_LENGTH: usize = 1_000;

/// The longest string, in UTF-16 code units, after escapes are decoded.
pub const MAX_STRING_LENGTH: usize = 5_000_000;

/// The longest key, in UTF-16 code units, after escapes are decoded.
pub const MAX_KEY_LENGTH: usize = 50_000;

/// The longest text, in UTF-16 code units. It is checked before the text is parsed.
pub const MAX_TEXT_LENGTH: usize = 20_000_000;

/// The most characters of an out-of-range number kept in its error.
pub const MAX_NUMBER_PREVIEW_LENGTH: usize = 32;
