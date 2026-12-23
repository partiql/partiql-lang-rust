//! SQL/JSON items for PartiQL. EXPERIMENTAL: the API and the tape layout may change in any release.
//!
//! An SQL/JSON item is SQL/JSON null, a scalar, an array of items, or an object of members, where a member is a
//! key and an item. Objects keep their members in order, repeated keys included. A value of type JSON holds one
//! item. This crate holds items. It does not read or write JSON text.
//!
//! The model follows PLK 1.9.0's `DatumJson` (`partiql-spi/src/main/java/org/partiql/spi/value/DatumJson.java`):
//! the same 11 scalar types, no NaN or infinity, and `-0e0` stored as `0e0`.
//!
//! No crate release is cut while values of type JSON are partly supported, from the change that adds
//! `partiql_value::Value::Json` until SQL refuses to compare them. Until then, `ORDER BY`, `DISTINCT` and
//! `GROUP BY` reach this crate's `Ord` and `Hash`, which are not SQL semantics.
//!
//! - [`JsonBuilder`] builds an item, checking every cap before it writes.
//! - [`JsonItem`] owns an item, and [`JsonView`] borrows one.
//! - [`JsonView::validate`] and [`JsonItem::from_stored`] check bytes from outside in one O(n) pass.
//!
//! # The tape
//!
//! An item is one node of a byte tape. All integers are little-endian. A node starts with a one-byte tag, and its
//! size includes the tag.
//!
//! | Tag | Node | Payload after the tag | Size |
//! |---|---|---|---|
//! | `0x01` | SQL/JSON null | none | 1 |
//! | `0x02` | `false` | none | 1 |
//! | `0x03` | `true` | none | 1 |
//! | `0x04` | INTEGER | `i32` | 5 |
//! | `0x05` | BIGINT | `i64` | 9 |
//! | `0x06` | DECIMAL, up to 38 digits | `i128` mantissa, `u16` scale, `u16` precision | 21 |
//! | `0x07` | EXACT, 39 to 1,000 digits | `u8` sign (0 or 1), `u16` scale, `u16` precision, `u16` digit count n, n ASCII digits | 8 + n |
//! | `0x08` | DOUBLE PRECISION | `f64` bits | 9 |
//! | `0x09` | STRING | `u32` byte length m, m bytes of UTF-8 | 5 + m |
//! | `0x0A` | DATE | `i16` year, `u8` month, `u8` day | 5 |
//! | `0x0B` | TIME | `u8` hour, `u8` minute, `u8` second, `u32` nanosecond | 8 |
//! | `0x0C` | TIME WITH TIME ZONE | TIME's payload, `i16` offset minutes | 10 |
//! | `0x0D` | TIMESTAMP | DATE's payload, TIME's payload | 12 |
//! | `0x0E` | TIMESTAMP WITH TIME ZONE | TIMESTAMP's payload, `i16` offset minutes | 14 |
//! | `0x10` | Array | `u32` node length L, `u32` count c, the c elements, then c `u32` offsets | L |
//! | `0x11` | Object | `u32` node length L, `u32` count c, the c members, then c `u32` offsets | L |
//!
//! Every other tag is invalid. A member is a `u32` key length k, k bytes of UTF-8, then the value node. Offset i is
//! where element or member i starts, counted from the container's first byte. The offset table is at the end of
//! the node, so the builder writes children in one pass and patches only the 9-byte header when the container
//! ends. Because offsets are relative, any element or member value is a valid node on its own, and
//! [`JsonView::get`] reads one offset.
//!
//! A *stored tape* is [`TAPE_VERSION`] followed by one node and nothing else. It is the form that crosses a trust
//! boundary, such as serde or a stored row.
//!
//! # Canonical bytes
//!
//! Each item has one encoding, so items that are equal have equal bytes, with one exception, the precision:
//!
//! - A DECIMAL with at most 38 digits uses `0x06`, and any other uses `0x07`, whose digits have no leading zero.
//! - A zero decimal has no sign, so `-0.0` is mantissa 0 and scale 1, as in Java's `BigDecimal`.
//! - A DOUBLE `-0.0` is stored as `0.0`.
//! - The exception: the precision field of `0x06` and `0x07` is PLK's declared precision, `p` in DECIMAL(p,s). A
//!   computed DECIMAL(12,1) keeps its 12, as in PLK. PLK's matcher ignores it (`runner/util/ResultMatch.kt`), so
//!   `==` and `Hash` skip it, and two items that differ only in precision are equal, with different bytes.
//!
//! # Equality and order
//!
//! `==` is PLK's matcher rule: the same kind, objects as multisets that count repeated keys, arrays in order,
//! scalars by type and value, a DECIMAL by value and scale (`10.5` is not `10.50`, and `7` is not `7.0`), and a
//! datetime by every field, offset included. `Hash` agrees with it.
//!
//! `Ord` is the canonical order, a total order that `==` agrees with: SQL/JSON null, then scalars, then arrays,
//! then objects, as PLK's `JsonKind` numbers them. Two scalars compare by tag and then by their tape bytes, so the
//! order inside a tag is not numeric. Arrays compare element by element, then by count. Objects compare their
//! members sorted by key and value, then their count.
//!
//! None of these is an SQL comparison: SQL refuses to compare values of type JSON, so a PartiQL comparison must
//! not delegate to them.
//!
//! `==` and `cmp` take O(depth) memory, unless an object of two or more members makes them rank the nodes of both
//! items. The rank path holds 29 bytes per node, so two large items of tiny nodes can need about 6 times their
//! size.
//!
//! # Bytes that were never validated
//!
//! [`JsonView::from_trusted`] skips validation, for bytes copied out of a valid item. On other bytes the results
//! are unspecified, but no accessor panics or hangs, and none allocates more than a small multiple of its input:
//!
//! - A walk over a whole item, as in [`JsonView::elements`], [`JsonView::members`], `==`, `cmp`, `Hash` and
//!   `Display`,
//!   reads children in sequence. Child i+1 starts where child i ends, and each child must end inside its parent's
//!   payload. It never follows the offset table, and it stops at the first broken rule.
//! - Every walk stops at [`MAX_DEPTH`], so its stack holds at most 255 frames.
//! - Only [`JsonView::get`] reads the offset table, and it checks the offset and the child it finds.
//! - The iterators' `size_hint` is clamped to the bytes left, so `collect` can't allocate past the input.
//! - All length and offset arithmetic is checked, so a 32-bit target can't wrap.

#![deny(rust_2018_idioms)]
#![deny(clippy::all)]
#![forbid(unsafe_code)]

mod builder;
mod display;
mod eq;
mod error;
mod item;
mod scalar;
#[cfg(feature = "serde")]
mod serde_impl;
mod tape;
mod validate;
mod view;
mod walk;

pub use builder::JsonBuilder;
pub use error::{BuildError, TapeError};
pub use item::{ItemElements, ItemMembers, JsonItem};
pub use scalar::{ClockDate, JsonDate, JsonDecimal, JsonKind, JsonScalar, JsonTime};
pub use view::{Elements, JsonView, Members};

/// The version byte at the start of a stored tape.
pub const TAPE_VERSION: u8 = 1;

/// The deepest nesting of arrays and objects. A scalar is depth 0 and `[]` is depth 1. PLK accepts 255 and refuses
/// 256 (`partiql-spi/src/main/kotlin/org/partiql/spi/internal/value/json/JsonTextParser.kt:55`).
pub const MAX_DEPTH: usize = 255;

/// The largest tape the builder makes, in bytes, version byte included.
///
/// The largest JSON text PLK accepts (20,000,000 characters) makes at most about 130,000,001 tape bytes, 6.5 per
/// character. This leaves about twice that as room for what the path evaluator builds from it, such as a wrapper
/// array or the result of `.keyvalue()`. The value is a judgment call, not a derived bound. It bounds the memory
/// one item holds, and every offset fits in a `u32`.
pub const MAX_TAPE_BYTES: usize = 268_435_456; // 256 MiB

/// The most digits a DECIMAL has, PLK's cap on Ion decimals inside `$json`
/// (`test/partiql-tests-runner/src/test/kotlin/org/partiql/runner/io/DatumIonReader.kt:45`).
pub const MAX_DECIMAL_DIGITS: usize = 1_000;

/// The largest DECIMAL scale, the same cap as [`MAX_DECIMAL_DIGITS`].
pub const MAX_DECIMAL_SCALE: usize = 1_000;

/// The largest declared DECIMAL precision. PLK's `$json` reader declares the larger of the digit count and the
/// scale (`DatumIonReader.kt:496`), so a precision can reach the scale cap.
pub const MAX_DECIMAL_PRECISION: usize = 1_000;

/// The largest time zone offset, in minutes either side of UTC: ±18:00, the range of Java's `ZoneOffset`.
pub const MAX_OFFSET_MINUTES: i16 = 1_080;

/// The earliest year of a DATE or TIMESTAMP. The range is that of the `time` crate, which `partiql-value`'s
/// datetimes use, so every item datetime converts to one.
pub const MIN_YEAR: i16 = -9999;

/// The latest year of a DATE or TIMESTAMP.
pub const MAX_YEAR: i16 = 9999;
