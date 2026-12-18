//! The SQL/JSON path language: `<JSON path expression>` in SQL:2023 §9.45 and §9.46. EXPERIMENTAL.
//!
//! [`compile`] reads a path string, with the names of its `PASSING` arguments, into a [`JsonPath`]. It ports PLK
//! 1.9.0's `JsonPaths.compile` and `JsonPathReader` (`partiql-spi/src/main/kotlin/org/partiql/spi/internal/value/json/path/`),
//! whose grammar is `partiql-spi/src/main/antlr/JsonPath.g4`, and returns PLK's error code, reason and offset for
//! every path. Offsets count code points.
//!
//! The reader runs in PLK's order: a lexer, the token checks, an LR parser that builds a flat raw tree, and a
//! checker that applies the rules a grammar can't state and builds the IR. Its work is linear in the path's
//! length, and its stack use is bounded by [`MAX_NESTING`], whatever the input.

mod error;
pub mod ir;
mod lexer;
mod printer;
mod raw;
mod reader;
#[cfg(feature = "serde")]
mod serde_impl;

pub use error::{PathError, PathErrorCode, PathLimit};
pub use ir::JsonPath;

use ir::VarSlot;

/// The deepest nesting of `(`, `[` and prefix operators (`+`, `-`, `!`) a path may have. A deeper path is
/// JSON_LIMIT_EXCEEDED, with LIMIT `path nesting` (`JsonPathReader.kt:120`).
pub const MAX_NESTING: usize = 64;

/// The deepest IR a path may have, counting every expression, predicate and subscript node. A chain of n steps or
/// operators is n levels. A deeper path is JSON_LIMIT_EXCEEDED, with LIMIT `path depth` (`JsonPathReader.kt:138`).
pub const MAX_DEPTH: usize = 256;

/// The longest numeric literal, in characters. A longer one is JSON_LIMIT_EXCEEDED, with LIMIT
/// `path number length` (`JsonTextParser.kt:58`).
pub const MAX_NUMBER_LENGTH: usize = 1_000;

/// The largest precision of `.decimal(p, s)`, PartiQL's largest DECIMAL precision.
pub const MAX_DECIMAL_PRECISION: u8 = 38;

/// The largest precision of `.time(p)` and the other datetime methods: nanoseconds.
pub const MAX_FRACTIONAL_SECONDS_PRECISION: u8 = 9;

/// Compiles a path string with the names of its `PASSING` arguments, as written. EXPERIMENTAL.
///
/// This ports `JsonPaths.compile` (`JsonPaths.kt:28-41`). It fails, in this order, with:
/// - FEATURE_NOT_SUPPORTED for two `PASSING` arguments with the same name;
/// - the reader's errors: INVALID_JSON_PATH for a path that isn't a `<JSON path expression>` (§9.46 SR 3, 5 and
///   6), JSON_LIMIT_EXCEEDED for a path past [`MAX_NESTING`], [`MAX_DEPTH`] or [`MAX_NUMBER_LENGTH`], and
///   FEATURE_NOT_SUPPORTED for `like_regex`, `.datetime()` and the lexical forms of later ECMAScript editions;
/// - INVALID_JSON_PATH, "no PASSING argument is named x", for a named variable that no `PASSING` argument binds
///   (SR 4).
///
/// A `PASSING` name binds the variable with the same text: `AS foo` binds `$foo`, and `AS FOO` and `AS "FOO"`
/// bind `$FOO`.
pub fn compile(path: &str, passing: &[&str]) -> Result<JsonPath, PathError> {
    let mut seen = std::collections::HashSet::new();
    for name in passing {
        if !seen.insert(*name) {
            return Err(PathError::FeatureNotSupported {
                feature: format!("two PASSING arguments named {name}"),
            });
        }
    }
    let compiled = reader::read(path)?;
    if let Some(v) = compiled.variables.iter().find(|v| !seen.contains(&***v)) {
        return Err(PathError::InvalidJsonPath {
            reason: format!("no PASSING argument is named {v}"),
            offset: None,
        });
    }
    Ok(compiled)
}

/// The binding of a path's variable slots to `PASSING` arguments, made once at plan time by [`JsonPath::bind`].
/// EXPERIMENTAL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bound {
    /// For each slot, the position of its `PASSING` argument.
    passing_of_slot: Box<[usize]>,
}

impl Bound {
    /// The number of slots, which is the number of values an evaluation takes.
    pub fn slot_count(&self) -> usize {
        self.passing_of_slot.len()
    }

    /// The position of the `PASSING` argument that binds `slot`.
    pub fn passing_index(&self, slot: VarSlot) -> Option<usize> {
        self.passing_of_slot.get(slot.index()).copied()
    }
}

impl JsonPath {
    /// Binds each variable slot to the `PASSING` argument of the same name. A `PASSING` argument the path doesn't
    /// use has no slot. It fails with INVALID_JSON_PATH, as [`compile`] does, if a variable has no argument.
    pub fn bind(&self, passing: &[&str]) -> Result<Bound, PathError> {
        let passing_of_slot =
            self.variables
                .iter()
                .map(|v| {
                    passing.iter().position(|p| *p == &**v).ok_or_else(|| {
                        PathError::InvalidJsonPath {
                            reason: format!("no PASSING argument is named {v}"),
                            offset: None,
                        }
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
        Ok(Bound {
            passing_of_slot: passing_of_slot.into_boxed_slice(),
        })
    }
}
