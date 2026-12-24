use std::error::Error;
use std::fmt;

/// Why a tape failed validation. Each error names the byte position of the problem in the input that was handed
/// to the validator, so a stored tape counts its version byte as position 0.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TapeError {
    /// The input is empty, or its first byte is not [`TAPE_VERSION`](crate::TAPE_VERSION).
    Version { position: usize, found: Option<u8> },
    /// The input is longer than the tape cap.
    TooLarge { position: usize, max: usize },
    /// Arrays and objects are nested deeper than the depth cap.
    Depth { position: usize, max: usize },
    /// The bytes don't follow the tape layout. `reason` says which rule they break.
    Invalid {
        position: usize,
        reason: &'static str,
    },
}

impl TapeError {
    /// The byte position of the problem.
    pub fn position(&self) -> usize {
        match self {
            TapeError::Version { position, .. }
            | TapeError::TooLarge { position, .. }
            | TapeError::Depth { position, .. }
            | TapeError::Invalid { position, .. } => *position,
        }
    }

    pub(crate) fn invalid(position: usize, reason: &'static str) -> Self {
        TapeError::Invalid { position, reason }
    }

    /// The same error with `by` added to its position.
    pub(crate) fn shifted(self, by: usize) -> Self {
        match self {
            TapeError::Version { position, found } => TapeError::Version {
                position: position.saturating_add(by),
                found,
            },
            TapeError::TooLarge { position, max } => TapeError::TooLarge {
                position: position.saturating_add(by),
                max,
            },
            TapeError::Depth { position, max } => TapeError::Depth {
                position: position.saturating_add(by),
                max,
            },
            TapeError::Invalid { position, reason } => TapeError::Invalid {
                position: position.saturating_add(by),
                reason,
            },
        }
    }
}

impl fmt::Display for TapeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TapeError::Version {
                position,
                found: Some(v),
            } => write!(
                f,
                "invalid tape at byte {position}: version {v} is not {}",
                crate::TAPE_VERSION
            ),
            TapeError::Version {
                position,
                found: None,
            } => write!(f, "invalid tape at byte {position}: the tape is empty"),
            TapeError::TooLarge { position, max } => write!(
                f,
                "invalid tape at byte {position}: the tape is longer than {max} bytes"
            ),
            TapeError::Depth { position, max } => write!(
                f,
                "invalid tape at byte {position}: arrays and objects are nested deeper than {max}"
            ),
            TapeError::Invalid { position, reason } => {
                write!(f, "invalid tape at byte {position}: {reason}")
            }
        }
    }
}

impl Error for TapeError {}

/// Why the builder refused a call. The builder's state is as it was before the call.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BuildError {
    /// Arrays and objects would be nested deeper than `max`.
    Depth { max: usize },
    /// The tape would be longer than `max` bytes, version byte included.
    TapeSize { max: usize },
    /// A decimal's digit count, scale or precision (`what`) is larger than `max`.
    DecimalSize { what: &'static str, max: usize },
    /// A DOUBLE is NaN or an infinity, which JSON text can't write.
    NonFinite,
    /// A date or a time is not a real one, such as February 30 or hour 25.
    Datetime(&'static str),
    /// A date, or a time zone offset, that is real but outside what an item holds: a year past ±9999, or an offset past
    /// ±18:00.
    DatetimeRange(&'static str),
    /// The calls are in an order that doesn't make an SQL/JSON item, or an argument breaks the method's contract.
    Misuse(&'static str),
    /// [`JsonBuilder::item`](crate::JsonBuilder::item) was handed bytes that are not a valid node.
    Tape(TapeError),
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BuildError::Depth { max } => {
                write!(f, "arrays and objects are nested deeper than {max}")
            }
            BuildError::TapeSize { max } => {
                write!(f, "the SQL/JSON item is larger than {max} bytes")
            }
            BuildError::DecimalSize { what, max } => {
                write!(f, "a decimal {what} is larger than {max}")
            }
            BuildError::NonFinite => f.write_str("an SQL/JSON item can't hold NaN or an infinity"),
            BuildError::Datetime(reason) => write!(f, "invalid datetime: {reason}"),
            BuildError::DatetimeRange(reason) => {
                write!(f, "a datetime that an SQL/JSON item can't hold: {reason}")
            }
            BuildError::Misuse(reason) => write!(f, "invalid builder call: {reason}"),
            BuildError::Tape(_) => f.write_str("the copied item is not a valid tape"),
        }
    }
}

impl Error for BuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            BuildError::Tape(e) => Some(e),
            _ => None,
        }
    }
}
