//! The text pqlite shows for an error of the engine.

use partiql_graph::GraphError;
use partiql_vm::EngineError;

/// The text of `error`: how to raise the limit for a graph match that reached it, and the debug
/// form of any other error.
pub(super) fn engine_error(error: &EngineError) -> String {
    match error {
        EngineError::Graph(
            GraphError::LimitExceeded { limit, .. } | GraphError::AggregateLimitExceeded { limit },
        ) => format!(
            "the query's graph matching reached its work limit of {limit} units. Raise it with \
             --max-match-work N, or with .match-work N in the REPL"
        ),
        other => format!("{other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both graph match limits say how to raise them, and any other error keeps its debug form.
    #[test]
    fn graph_match_limits_say_how_to_raise_them() {
        let text = "the query's graph matching reached its work limit of 7 units. Raise it with \
                    --max-match-work N, or with .match-work N in the REPL";
        let (limit, pattern, patterns) = (7, 1, 2);
        for error in [
            GraphError::LimitExceeded {
                limit,
                pattern,
                patterns,
            },
            GraphError::AggregateLimitExceeded { limit },
        ] {
            assert_eq!(engine_error(&EngineError::Graph(error)), text);
        }
        let other = EngineError::Graph(GraphError::TooLarge { pattern, patterns });
        assert_eq!(engine_error(&other), format!("{other:?}"));
    }
}
