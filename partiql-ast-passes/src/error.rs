use partiql_catalog::call_defs::CallLookupError;
use std::error::Error;
use thiserror::Error;

/// Contains the errors that occur during AST transformations
#[derive(Debug)]
pub struct AstTransformationError {
    pub errors: Vec<AstTransformError>,
}

/// Represents an AST transform Error
#[derive(Error, Debug)]
#[non_exhaustive]
pub enum AstTransformError {
    /// Indicates an unqualified name that could be an attribute of more than one `FROM` binding.
    #[error("Ambiguous reference `{name}`: could be an attribute of any of {candidates:?}")]
    AmbiguousReference {
        name: String,
        candidates: Vec<String>,
    },

    /// Indicates that AST lowering has not yet been implemented for this feature.
    #[error("Not yet implemented: {0}")]
    NotYetImplemented(String),

    /// Indicates that there is an internal error that was not due to user input or API violation.
    #[error("Illegal State: {0}")]
    IllegalState(String),

    /// Indicates that there was an error interpreting a literal value.
    #[error("Error with literal: {literal}: {error}")]
    Literal { literal: String, error: String },

    /// Invalid number of arguments to the function call.
    #[error("Invalid number of arguments: {0}")]
    InvalidNumberOfArguments(String),

    /// Indicates that this function is not supported.
    #[error("Unsupported function: {0}")]
    UnsupportedFunction(String),

    /// Indicates that this aggregation function is not supported.
    #[error("Unsupported aggregation function: {0}")]
    UnsupportedAggregationFunction(String),

    /// Any other lowering error.
    #[error("Lowering error: {0}")]
    Unknown(String),

    /// Indicates a `GRAPH_TABLE` or graph match that breaks a rule of SQL/PGQ.
    #[error("{0}")]
    InvalidGraphTable(String),

    /// Indicates a `CREATE PROPERTY GRAPH` or `DROP PROPERTY GRAPH` that breaks a rule of
    /// SQL/PGQ, or needs a clause the catalog cannot infer.
    #[error("{0}")]
    InvalidPropertyGraph(String),

    /// Indicates that a `HAVING` clause was provided without a `GROUP BY`
    #[error("HAVING clause provided without GROUP BY")]
    HavingWithoutGroupBy,

    /// The input of `JSON(...)` has a type that lowering knows and that is not a string, as in `JSON(42)`.
    /// This is PLK's TYPE_UNEXPECTED. `expected` lists the types `JSON(...)` takes (EXPERIMENTAL).
    #[error("Unexpected type encountered: {actual}. Allowed types: {}.", expected.join(", "))]
    JsonTypeUnexpected {
        actual: String,
        expected: Vec<&'static str>,
    },

    /// An operator mixes a value of type JSON with a value of another type that lowering knows, or takes a value
    /// of type JSON that it doesn't accept, as in `COALESCE(JSON('1'), 'a')` or `SUM(JSON('1'))` (EXPERIMENTAL).
    #[error("{0}")]
    JsonTypeMismatch(String),

    /// Some other error; likely from a plugin
    #[error(transparent)]
    Other(Box<dyn Error>),
}

impl From<Box<dyn Error>> for AstTransformError {
    fn from(value: Box<dyn Error>) -> Self {
        Self::Other(value)
    }
}

impl From<CallLookupError> for AstTransformError {
    fn from(err: CallLookupError) -> Self {
        match err {
            CallLookupError::InvalidNumberOfArguments(e) => {
                AstTransformError::InvalidNumberOfArguments(e)
            }
            CallLookupError::UnsupportedFunction(name) => {
                AstTransformError::UnsupportedFunction(name)
            }
            e => AstTransformError::Unknown(e.to_string()),
        }
    }
}
