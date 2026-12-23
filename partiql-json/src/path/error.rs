use std::error::Error;
use std::fmt;

/// The error code of a [`PathError`]: PLK's `PError` name. EXPERIMENTAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PathErrorCode {
    /// `INVALID_JSON_PATH`: the path is not a `<JSON path expression>` (SQL:2023 §9.46 SR 3), or names a variable
    /// that no `PASSING` argument binds (SR 4).
    InvalidJsonPath,
    /// `JSON_LIMIT_EXCEEDED`: the path breaks one of the reader's limits.
    JsonLimitExceeded,
    /// `FEATURE_NOT_SUPPORTED`: the path uses a part of the language that isn't supported yet.
    FeatureNotSupported,
    /// `INTERNAL_ERROR`: a bug in the reader, never a property of the path.
    InternalError,
}

impl PathErrorCode {
    /// PLK's name for the code, such as `INVALID_JSON_PATH`.
    pub fn name(self) -> &'static str {
        match self {
            PathErrorCode::InvalidJsonPath => "INVALID_JSON_PATH",
            PathErrorCode::JsonLimitExceeded => "JSON_LIMIT_EXCEEDED",
            PathErrorCode::FeatureNotSupported => "FEATURE_NOT_SUPPORTED",
            PathErrorCode::InternalError => "INTERNAL_ERROR",
        }
    }
}

/// A limit of the path reader, which compiles a path. The limits on running one are
/// [`PathLimits`](super::PathLimits). EXPERIMENTAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PathLimit {
    /// The nesting of `(`, `[` and prefix operators, [`MAX_NESTING`](super::MAX_NESTING).
    Nesting,
    /// The depth of the IR, [`MAX_DEPTH`](super::MAX_DEPTH).
    Depth,
    /// The length of a numeric literal, [`MAX_NUMBER_LENGTH`](super::MAX_NUMBER_LENGTH) characters.
    NumberLength,
    /// The size of the tape that holds the path's literals,
    /// [`MAX_TAPE_BYTES`](partiql_json_item::MAX_TAPE_BYTES). PLK has no such limit. Only a path of hundreds of
    /// megabytes reaches it.
    TapeSize,
}

impl PathLimit {
    /// PLK's `LIMIT` property, such as `path nesting`.
    pub fn name(self) -> &'static str {
        match self {
            PathLimit::Nesting => "path nesting",
            PathLimit::Depth => "path depth",
            PathLimit::NumberLength => "path number length",
            PathLimit::TapeSize => "path literal size",
        }
    }
}

/// An error from compiling an SQL/JSON path. All of them are compile-time errors, in both typing modes.
/// EXPERIMENTAL.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PathError {
    /// `INVALID_JSON_PATH`, with PLK's `REASON` and `OFFSET`, the code point offset of the problem in the path. A
    /// variable that no `PASSING` argument binds has no offset, as in PLK.
    #[non_exhaustive]
    InvalidJsonPath { reason: String, offset: Option<u64> },
    /// `JSON_LIMIT_EXCEEDED`, with PLK's `LIMIT` and `MAX`.
    #[non_exhaustive]
    JsonLimitExceeded { limit: PathLimit, max: u64 },
    /// `FEATURE_NOT_SUPPORTED`, with PLK's `FEATURE_NAME`.
    #[non_exhaustive]
    FeatureNotSupported { feature: String },
    /// `INTERNAL_ERROR`: a bug in the reader.
    #[non_exhaustive]
    Internal { reason: &'static str },
}

impl PathError {
    /// The error code, PLK's name for the error.
    pub fn code(&self) -> PathErrorCode {
        match self {
            PathError::InvalidJsonPath { .. } => PathErrorCode::InvalidJsonPath,
            PathError::JsonLimitExceeded { .. } => PathErrorCode::JsonLimitExceeded,
            PathError::FeatureNotSupported { .. } => PathErrorCode::FeatureNotSupported,
            PathError::Internal { .. } => PathErrorCode::InternalError,
        }
    }

    /// The `REASON` of an `INVALID_JSON_PATH`.
    pub fn reason(&self) -> Option<&str> {
        match self {
            PathError::InvalidJsonPath { reason, .. } => Some(reason),
            _ => None,
        }
    }

    /// The `OFFSET` of an `INVALID_JSON_PATH`: a code point offset, starting at 0.
    pub fn offset(&self) -> Option<u64> {
        match self {
            PathError::InvalidJsonPath { offset, .. } => *offset,
            _ => None,
        }
    }

    /// The limit of a `JSON_LIMIT_EXCEEDED`.
    pub fn limit(&self) -> Option<PathLimit> {
        match self {
            PathError::JsonLimitExceeded { limit, .. } => Some(*limit),
            _ => None,
        }
    }

    pub(crate) fn syntax(reason: impl Into<String>, offset: usize) -> Self {
        PathError::InvalidJsonPath {
            reason: reason.into(),
            offset: Some(offset as u64),
        }
    }

    pub(crate) fn limit_exceeded(limit: PathLimit, max: usize) -> Self {
        PathError::JsonLimitExceeded {
            limit,
            max: max as u64,
        }
    }

    /// SR 4: a named variable that no `PASSING` argument binds. It has no offset, as in PLK (`JsonPaths.kt:37-38`).
    pub(crate) fn unbound(name: &str) -> Self {
        PathError::InvalidJsonPath {
            reason: format!("no PASSING argument is named {name}"),
            offset: None,
        }
    }

    /// Two `PASSING` arguments with one name (`JsonPaths.kt:29-31`).
    pub(crate) fn duplicate_passing(name: &str) -> Self {
        PathError::not_supported(format!("two PASSING arguments named {name}"))
    }

    pub(crate) fn not_supported(feature: impl Into<String>) -> Self {
        PathError::FeatureNotSupported {
            feature: feature.into(),
        }
    }
}

/// The messages are PLK's example messages (`PError.java`).
impl fmt::Display for PathError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PathError::InvalidJsonPath {
                reason,
                offset: Some(o),
            } => write!(f, "Invalid SQL/JSON path at offset {o}: {reason}."),
            PathError::InvalidJsonPath {
                reason,
                offset: None,
            } => write!(f, "Invalid SQL/JSON path: {reason}."),
            PathError::JsonLimitExceeded { limit, max } => {
                write!(
                    f,
                    "The SQL/JSON path exceeds the {} limit of {max}.",
                    limit.name()
                )
            }
            PathError::FeatureNotSupported { feature } => {
                write!(f, "Feature not supported: {feature}.")
            }
            PathError::Internal { reason } => write!(f, "Internal error: {reason}."),
        }
    }
}

impl Error for PathError {}
