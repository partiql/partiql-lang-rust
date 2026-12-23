//! The errors of JSON text. The names follow PLK's error codes, and the messages follow PLK's example messages
//! (`partiql-spi/src/main/java/org/partiql/spi/errors/PError.java:750-829`).

use std::error::Error;
use std::fmt;

use partiql_json_item::BuildError;

/// EXPERIMENTAL: an error from JSON text, from `JSON(...)`, `JSON_VALUE`, `JSON_QUERY` or `JSON_EXISTS` at runtime, or
/// from another operator on a value of type JSON that is refused, such as a path step or a `CAST`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum JsonError {
    /// The text is not JSON text, or the item has no JSON text. SQLSTATE 22032.
    ///
    /// `offset` counts UTF-16 code units from the start of the text, as PLK does. It is `None` when PLK reports
    /// none: for an empty text, a text of only whitespace, bytes that are not UTF-8, and an item that
    /// [`write`](crate::write) can't write.
    #[non_exhaustive]
    InvalidJsonText {
        reason: InvalidTextReason,
        offset: Option<u64>,
    },
    /// The text, or the work of one SQL/JSON path call, is over `max`, one of the limits in [`JsonLimit`]. It has no
    /// SQLSTATE, and it is fatal in both modes.
    #[non_exhaustive]
    JsonLimitExceeded { limit: JsonLimit, max: u64 },
    /// With unique keys, an object repeats a key. SQLSTATE 22037. `offset` is the repeated key's opening quote, in
    /// UTF-16 code units.
    #[non_exhaustive]
    JsonDuplicateKey { offset: u64 },
    /// A number is too large for DOUBLE PRECISION, such as `1e400`. SQLSTATE 22003.
    ///
    /// `value` is PLK's preview of the number: the number itself if it has at most 32 characters, else its first
    /// 29 and "...". `ty` is the type the number didn't fit, PLK's TYPE property.
    #[non_exhaustive]
    NumericValueOutOfRange { value: String, ty: &'static str },
    /// The text uses something PLK doesn't support yet, such as a lone surrogate. It has no SQLSTATE, and it is
    /// fatal in both modes.
    #[non_exhaustive]
    FeatureNotSupported { feature: &'static str },
    /// A bug in this crate or in its caller, never a property of the data. Engines report it as an internal error,
    /// and it is fatal in both modes.
    #[non_exhaustive]
    Internal { detail: String },
    /// At runtime, the input of `JSON(...)` is not a string. `actual` names its type. It has no SQLSTATE, and it
    /// gives MISSING in permissive mode, as PLK's FUNCTION_TYPE_MISMATCH does. Build it with
    /// [`JsonError::function_type_mismatch`].
    #[non_exhaustive]
    FunctionTypeMismatch { actual: String },
    /// At runtime, a value has a type its operator doesn't take, as the context item of `JSON_VALUE`, `JSON_QUERY`
    /// or `JSON_EXISTS` that is neither a string nor a value of type JSON (`JsonQueryOperators.kt:82-86`). `actual`
    /// names its type, and `expected` the types the operator takes. It has no SQLSTATE, and it gives MISSING in
    /// permissive mode, as PLK's TYPE_UNEXPECTED does. Build it with [`JsonError::type_unexpected`].
    #[non_exhaustive]
    TypeUnexpected {
        actual: String,
        expected: &'static [&'static str],
    },
    /// At runtime, a `CAST` into or out of JSON that RFC 0107 doesn't allow: only a value of type JSON casts to
    /// JSON, and a value of type JSON casts to nothing else (SQL:2023 §6.13). SQLSTATE 2203G. `input` and `target`
    /// name the two types. It gives MISSING in permissive mode, as UNDEFINED_CAST does. Build it with
    /// [`JsonError::undefined_cast`].
    #[non_exhaustive]
    UndefinedCast { input: String, target: String },
    /// At runtime, an operator that doesn't take an operand of type JSON: `||` with one on either side, or `IN`
    /// with one on the right. `operator` is the operator as written, such as `||`. It has partiql-lang-kotlin
    /// 1.9.0's code, FUNCTION_TYPE_MISMATCH, and gives MISSING in permissive mode. Build it with
    /// [`JsonError::operator_type_mismatch`].
    #[non_exhaustive]
    OperatorTypeMismatch { operator: &'static str },
}

/// EXPERIMENTAL: the feature names of the refusals of a value of type JSON, which [`JsonError::FeatureNotSupported`]
/// carries. Most are partiql-lang-kotlin 1.9.0's names (`JsonValues.kt:48-49`, `PlanTyper.kt:136-142`). Lowering
/// reports the same names at compile time.
pub mod feature {
    /// A path step, such as `j.a`, `j['a']`, `j[0]`, `j[*]` or `j.*`, on a value of type JSON. SQL:2023 calls it the
    /// simplified accessor (§6.36). partiql-lang-kotlin 1.9.0 doesn't implement it, so this crate's engines refuse
    /// it in both modes.
    pub const PATH_STEP: &str = "a path step on a value of type JSON (the simplified accessor)";
    /// `UNPIVOT` of a value of type JSON, an SQL NULL of type JSON included. The RFC doesn't specify it.
    pub const UNPIVOT: &str = "UNPIVOT of a value of type JSON";
    /// `x.*` in a SELECT list, where `x` has type JSON. The RFC doesn't specify it.
    pub const SELECT_STAR: &str = "x.* in a SELECT list on a value of type JSON";
    /// A comparison that reaches a value of type JSON: `=`, `<>`, `<`, `<=`, `>`, `>=`, `BETWEEN`, `IN`, `NULLIF`,
    /// simple `CASE`, a join on a JSON key, `DISTINCT`, in an aggregate or a `COLL_*` function too, `GROUP BY`,
    /// `ORDER BY`, `MIN`, `MAX` and the set operations that match rows, with JSON at any depth. RFC 0107 leaves
    /// comparison for later (SQL:2023 T879 to T882). partiql-lang-kotlin 1.9.0's name
    /// (`DatumComparator.java:761-777`).
    pub const COMPARISON: &str = "comparing a value of type JSON";
    /// `CAST(v AS JSON)` of an Ion value. RFC 0107 allows it, but leaves how each Ion value maps to an SQL/JSON
    /// item for later, so it is refused. partiql-lang-kotlin 1.9.0 has no name for it.
    pub const CAST_ION_TO_JSON: &str = "CAST of an Ion value to JSON";
}

/// EXPERIMENTAL: the code of a [`JsonError`], with PLK's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum JsonErrorCode {
    InvalidJsonText,
    JsonLimitExceeded,
    JsonDuplicateKey,
    NumericValueOutOfRange,
    FeatureNotSupported,
    InternalError,
    /// A cast that is not defined, such as a string to DATE.
    UndefinedCast,
    /// A string that isn't a value of the cast's type.
    InvalidCharValueForCast,
    FunctionTypeMismatch,
    /// A path that is not a `<JSON path expression>`, or that is not a character string literal.
    InvalidJsonPath,
    /// An operand of a type the operator doesn't take. Lowering reports it as
    /// `AstTransformError::JsonTypeUnexpected`, with the types; this code is for errors raised when a query runs,
    /// such as a context item that is neither a string nor JSON.
    TypeUnexpected,
}

impl JsonErrorCode {
    /// PLK's name for the code, such as `INVALID_JSON_TEXT`.
    pub fn name(&self) -> &'static str {
        match self {
            JsonErrorCode::InvalidJsonText => "INVALID_JSON_TEXT",
            JsonErrorCode::JsonLimitExceeded => "JSON_LIMIT_EXCEEDED",
            JsonErrorCode::JsonDuplicateKey => "JSON_DUPLICATE_KEY",
            JsonErrorCode::NumericValueOutOfRange => "NUMERIC_VALUE_OUT_OF_RANGE",
            JsonErrorCode::FeatureNotSupported => "FEATURE_NOT_SUPPORTED",
            JsonErrorCode::InternalError => "INTERNAL_ERROR",
            JsonErrorCode::UndefinedCast => "UNDEFINED_CAST",
            JsonErrorCode::InvalidCharValueForCast => "INVALID_CHAR_VALUE_FOR_CAST",
            JsonErrorCode::FunctionTypeMismatch => "FUNCTION_TYPE_MISMATCH",
            JsonErrorCode::InvalidJsonPath => "INVALID_JSON_PATH",
            JsonErrorCode::TypeUnexpected => "TYPE_UNEXPECTED",
        }
    }
}

impl fmt::Display for JsonErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// EXPERIMENTAL: why a text is not JSON text. `Display` is PLK's REASON, word for word
/// (`partiql-spi/src/main/kotlin/org/partiql/spi/internal/value/json/JsonTextParser.kt:171-181`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum InvalidTextReason {
    /// "not valid JSON text": a control character other than whitespace outside a string.
    NotJson,
    /// "the text ends before a value is complete".
    EndsEarly,
    /// "there is more text after the value".
    MoreText,
    /// "an unexpected character".
    UnexpectedCharacter,
    /// "a key must be a string in double quotes".
    KeyNotAString,
    /// "an invalid number".
    InvalidNumber,
    /// "an invalid escape in a string".
    InvalidEscape,
    /// "a control character in a string must be escaped".
    ControlCharacter,
    /// "comments are not allowed in JSON text".
    Comment,
    /// "the text is not valid UTF-8".
    NotUtf8,
    /// "an SQL/JSON item that holds a datetime has no JSON text": the writer's reason
    /// (`JsonTextWriter.kt:99`). It has no offset.
    DatetimeHasNoText,
}

impl InvalidTextReason {
    /// PLK's REASON.
    pub fn as_str(&self) -> &'static str {
        match self {
            InvalidTextReason::NotJson => "not valid JSON text",
            InvalidTextReason::EndsEarly => "the text ends before a value is complete",
            InvalidTextReason::MoreText => "there is more text after the value",
            InvalidTextReason::UnexpectedCharacter => "an unexpected character",
            InvalidTextReason::KeyNotAString => "a key must be a string in double quotes",
            InvalidTextReason::InvalidNumber => "an invalid number",
            InvalidTextReason::InvalidEscape => "an invalid escape in a string",
            InvalidTextReason::ControlCharacter => {
                "a control character in a string must be escaped"
            }
            InvalidTextReason::Comment => "comments are not allowed in JSON text",
            InvalidTextReason::NotUtf8 => "the text is not valid UTF-8",
            InvalidTextReason::DatetimeHasNoText => {
                "an SQL/JSON item that holds a datetime has no JSON text"
            }
        }
    }
}

impl fmt::Display for InvalidTextReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// EXPERIMENTAL: a limit on JSON text or on an SQL/JSON path call. The text limits count lengths in UTF-16 code
/// units, as PLK's do. The path limits count steps, items and bytes, and a [`PathLimits`](crate::path::PathLimits)
/// may set each of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum JsonLimit {
    /// Arrays and objects nested deeper than [`MAX_DEPTH`](crate::MAX_DEPTH).
    NestingDepth,
    /// A number written with more than [`MAX_NUMBER_LENGTH`](crate::MAX_NUMBER_LENGTH) characters.
    NumberLength,
    /// A string longer than [`MAX_STRING_LENGTH`](crate::MAX_STRING_LENGTH).
    StringLength,
    /// A key longer than [`MAX_KEY_LENGTH`](crate::MAX_KEY_LENGTH).
    KeyLength,
    /// A text longer than [`MAX_TEXT_LENGTH`](crate::MAX_TEXT_LENGTH).
    TextLength,
    /// An item larger than the tape cap of `partiql-json-item`, in bytes. A text within the text limit never
    /// reaches it.
    TapeSize,
    /// An SQL/JSON path call that does more work than its budget, in steps:
    /// [`PathLimits::max_steps`](crate::path::PathLimits::max_steps), by default
    /// [`DEFAULT_MAX_JSON_STEPS`](crate::path::eval::DEFAULT_MAX_JSON_STEPS).
    PathSteps,
    /// An SQL/JSON sequence longer than
    /// [`DEFAULT_MAX_PATH_SEQUENCE_LENGTH`](crate::path::eval::DEFAULT_MAX_PATH_SEQUENCE_LENGTH) items.
    PathSequenceLength,
    /// The live SQL/JSON sequences of one path call past
    /// [`DEFAULT_MAX_PATH_SEQUENCE_BYTES`](crate::path::eval::DEFAULT_MAX_PATH_SEQUENCE_BYTES).
    PathSequenceBytes,
    /// The computed items of one path call past
    /// [`DEFAULT_MAX_PATH_ARENA_BYTES`](crate::path::eval::DEFAULT_MAX_PATH_ARENA_BYTES).
    PathArenaBytes,
}

impl JsonLimit {
    /// PLK's LIMIT property, such as "nesting depth". PLK has no limit on an item's size or on a path call's steps
    /// or bytes, so those names are this crate's own.
    pub fn name(&self) -> &'static str {
        match self {
            JsonLimit::NestingDepth => "nesting depth",
            JsonLimit::NumberLength => "number length",
            JsonLimit::StringLength => "string length",
            JsonLimit::KeyLength => "key length",
            JsonLimit::TextLength => "text length",
            JsonLimit::TapeSize => "item size",
            JsonLimit::PathSteps => "path evaluation steps",
            JsonLimit::PathSequenceLength => "path sequence length",
            JsonLimit::PathSequenceBytes => "path sequence bytes",
            JsonLimit::PathArenaBytes => "path memory bytes",
        }
    }

    /// The limit's default value. A path limit's error carries the configured value in its `max`.
    pub fn default_max(&self) -> u64 {
        match self {
            JsonLimit::NestingDepth => crate::MAX_DEPTH as u64,
            JsonLimit::NumberLength => crate::MAX_NUMBER_LENGTH as u64,
            JsonLimit::StringLength => crate::MAX_STRING_LENGTH as u64,
            JsonLimit::KeyLength => crate::MAX_KEY_LENGTH as u64,
            JsonLimit::TextLength => crate::MAX_TEXT_LENGTH as u64,
            JsonLimit::TapeSize => partiql_json_item::MAX_TAPE_BYTES as u64,
            JsonLimit::PathSteps => crate::path::eval::DEFAULT_MAX_JSON_STEPS,
            JsonLimit::PathSequenceLength => {
                crate::path::eval::DEFAULT_MAX_PATH_SEQUENCE_LENGTH as u64
            }
            JsonLimit::PathSequenceBytes => {
                crate::path::eval::DEFAULT_MAX_PATH_SEQUENCE_BYTES as u64
            }
            JsonLimit::PathArenaBytes => crate::path::eval::DEFAULT_MAX_PATH_ARENA_BYTES as u64,
        }
    }

    /// Whether the limit is one of an SQL/JSON path call, not of JSON text.
    pub fn is_path_limit(&self) -> bool {
        matches!(
            self,
            JsonLimit::PathSteps
                | JsonLimit::PathSequenceLength
                | JsonLimit::PathSequenceBytes
                | JsonLimit::PathArenaBytes
        )
    }
}

impl JsonError {
    /// The error's code.
    pub fn code(&self) -> JsonErrorCode {
        match self {
            JsonError::InvalidJsonText { .. } => JsonErrorCode::InvalidJsonText,
            JsonError::JsonLimitExceeded { .. } => JsonErrorCode::JsonLimitExceeded,
            JsonError::JsonDuplicateKey { .. } => JsonErrorCode::JsonDuplicateKey,
            JsonError::NumericValueOutOfRange { .. } => JsonErrorCode::NumericValueOutOfRange,
            JsonError::FeatureNotSupported { .. } => JsonErrorCode::FeatureNotSupported,
            JsonError::Internal { .. } => JsonErrorCode::InternalError,
            JsonError::FunctionTypeMismatch { .. } => JsonErrorCode::FunctionTypeMismatch,
            JsonError::TypeUnexpected { .. } => JsonErrorCode::TypeUnexpected,
            JsonError::UndefinedCast { .. } => JsonErrorCode::UndefinedCast,
            JsonError::OperatorTypeMismatch { .. } => JsonErrorCode::FunctionTypeMismatch,
        }
    }

    /// The SQLSTATE of the error, where SQL:2023 has one.
    pub fn sqlstate(&self) -> Option<&'static str> {
        match self {
            JsonError::InvalidJsonText { .. } => Some("22032"),
            JsonError::JsonDuplicateKey { .. } => Some("22037"),
            JsonError::NumericValueOutOfRange { .. } => Some("22003"),
            JsonError::UndefinedCast { .. } => Some("2203G"),
            JsonError::JsonLimitExceeded { .. }
            | JsonError::FeatureNotSupported { .. }
            | JsonError::Internal { .. }
            | JsonError::FunctionTypeMismatch { .. }
            | JsonError::TypeUnexpected { .. }
            | JsonError::OperatorTypeMismatch { .. } => None,
        }
    }

    /// Whether the error stops a query in both modes. A limit, a feature that isn't supported and an internal
    /// error are fatal. The others give MISSING in permissive mode.
    pub fn is_fatal(&self) -> bool {
        matches!(
            self,
            JsonError::JsonLimitExceeded { .. }
                | JsonError::FeatureNotSupported { .. }
                | JsonError::Internal { .. }
        )
    }

    /// [`JsonError::FunctionTypeMismatch`]: the runtime input of `JSON(...)` has type `actual`, not a string.
    pub fn function_type_mismatch(actual: impl Into<String>) -> Self {
        JsonError::FunctionTypeMismatch {
            actual: actual.into(),
        }
    }

    /// [`JsonError::TypeUnexpected`]: a value of type `actual`, where the operator takes the types `expected`.
    pub fn type_unexpected(actual: impl Into<String>, expected: &'static [&'static str]) -> Self {
        JsonError::TypeUnexpected {
            actual: actual.into(),
            expected,
        }
    }

    /// [`JsonError::FeatureNotSupported`] for `feature`, one of the names in [`feature`], which is fatal.
    pub fn not_supported(feature: &'static str) -> Self {
        JsonError::FeatureNotSupported { feature }
    }

    /// [`JsonError::UndefinedCast`]: a `CAST` of a value of type `input` to the type `target`.
    pub fn undefined_cast(input: impl Into<String>, target: impl Into<String>) -> Self {
        JsonError::UndefinedCast {
            input: input.into(),
            target: target.into(),
        }
    }

    /// [`JsonError::OperatorTypeMismatch`]: `operator`, as written, on an operand of type JSON.
    pub fn operator_type_mismatch(operator: &'static str) -> Self {
        JsonError::OperatorTypeMismatch { operator }
    }

    /// [`JsonError::Internal`]: a broken invariant in a caller of this crate, such as an engine's conversion.
    pub fn internal(detail: impl Into<String>) -> Self {
        JsonError::Internal {
            detail: detail.into(),
        }
    }

    pub(crate) fn invalid(reason: InvalidTextReason, offset: Option<u64>) -> Self {
        JsonError::InvalidJsonText { reason, offset }
    }

    pub(crate) fn limit(limit: JsonLimit) -> Self {
        JsonError::JsonLimitExceeded {
            limit,
            max: limit.default_max(),
        }
    }

    pub(crate) fn from_build(e: BuildError) -> Self {
        match e {
            BuildError::TapeSize { max } => JsonError::JsonLimitExceeded {
                limit: JsonLimit::TapeSize,
                max: max as u64,
            },
            // The parser checks depth, numbers and order before it calls the builder, so any other refusal is a
            // parser bug. It must not give MISSING.
            other => JsonError::Internal {
                detail: format!("the JSON text parser made an invalid builder call: {other}"),
            },
        }
    }
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JsonError::InvalidJsonText {
                reason,
                offset: Some(o),
            } => write!(f, "Invalid JSON text at offset {o}: {reason}."),
            JsonError::InvalidJsonText {
                reason,
                offset: None,
            } => write!(f, "Invalid JSON text: {reason}."),
            JsonError::JsonLimitExceeded { limit, max } => {
                let what = if limit.is_path_limit() {
                    "The SQL/JSON path"
                } else {
                    "JSON text"
                };
                write!(f, "{what} exceeds the {} limit of {max}.", limit.name())
            }
            JsonError::JsonDuplicateKey { offset } => write!(
                f,
                "JSON text repeats a key at offset {offset}, which WITH UNIQUE KEYS does not allow."
            ),
            JsonError::NumericValueOutOfRange { value, ty } => {
                write!(f, "Numeric value out of range for {ty}: {value}.")
            }
            JsonError::FeatureNotSupported { feature } => {
                write!(
                    f,
                    "This database implementation does not yet support: {feature}"
                )
            }
            JsonError::Internal { detail } => write!(f, "Internal error: {detail}"),
            JsonError::FunctionTypeMismatch { actual } => write!(
                f,
                "Function reference JSON({actual}) cannot resolve to one of: JSON(CHAR), JSON(VARCHAR), JSON(CLOB), JSON(STRING)."
            ),
            JsonError::TypeUnexpected { actual, expected } => write!(
                f,
                "Unexpected type {actual}. Expected types: [{}].",
                expected.join(", ")
            ),
            JsonError::UndefinedCast { input, target } => {
                write!(f, "Cannot cast input ({input}) to type: {target}")
            }
            JsonError::OperatorTypeMismatch { operator } => {
                write!(f, "{operator} does not take a value of type JSON.")
            }
        }
    }
}

impl Error for JsonError {}
