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

    /// Indicates a name of more than one column of the grouped rows.
    #[error(
        "Ambiguous reference `{name}`: it names a GROUP BY key and could be any of {candidates:?}"
    )]
    AmbiguousGroupKey {
        name: String,
        /// What has the name, as the query writes it, such as `t.a`, `u.b AS a` and `GROUP AS a`.
        candidates: Vec<String>,
    },

    /// Indicates a name of more than one `FROM` variable.
    #[error("Ambiguous reference `{name}`: it could be any of the FROM variables {candidates:?}")]
    AmbiguousVariable {
        name: String,
        /// The variables that have the name, such as `AS e` and `AT e`.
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

    /// Indicates a query whose plan would grow past a limit.
    #[error("Limit exceeded: {0}")]
    LimitExceeded(String),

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

    /// Indicates an aggregate, such as `SUM(x)`, where SQL allows none, or where it is not supported yet.
    #[error("the aggregate {aggregate} is not allowed in {place}")]
    AggregateNotAllowed {
        /// The aggregate's name as the query wrote it, in double quotes.
        aggregate: String,
        /// Where it is, such as `WHERE`.
        place: String,
    },

    /// Indicates a `DELETE` or an `UPDATE` that breaks a rule of SQL.
    #[error("{0}")]
    InvalidDml(String),

    /// Indicates that a `HAVING` clause was provided without a `GROUP BY`
    #[error("HAVING clause provided without GROUP BY")]
    HavingWithoutGroupBy,

    /// The input of a JSON operator has a type that lowering knows and that the operator doesn't take, as in
    /// `JSON(42)`. This is partiql-lang-kotlin's TYPE_UNEXPECTED, with its message (EXPERIMENTAL).
    ///
    /// partiql-lang-kotlin's message starts with the location of the input, which names the expression that
    /// failed. This crate's lowering errors have no location, so `operator` names the operator instead, such as
    /// `JSON(...)`. It is not part of the message, which stays partiql-lang-kotlin's. `expected` lists the types
    /// the operator takes.
    ///
    /// `operator` is a name, not an enum of JSON operators, so that a new operator doesn't change this type. A
    /// location would replace it once lowering errors carry one.
    #[error("Unexpected type encountered: {actual}. Allowed types: {}.", expected.join(", "))]
    JsonTypeUnexpected {
        operator: &'static str,
        actual: String,
        expected: &'static [&'static str],
    },

    /// A JSON operator that lowering refuses, with partiql-lang-kotlin's error code (EXPERIMENTAL), such as
    /// `FEATURE_NOT_SUPPORTED` for `ERROR ON ERROR` or `INVALID_JSON_PATH` for a bad path. `operator` names the
    /// operator, as in [`AstTransformError::JsonTypeUnexpected`]. The message names the cause, never row data or
    /// a literal's text.
    #[error("{code}: {message}")]
    Json {
        operator: &'static str,
        code: partiql_json::JsonErrorCode,
        message: String,
    },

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
