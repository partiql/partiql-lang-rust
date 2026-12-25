//! The text pqlite shows for an error of the engine.

use partiql_graph::GraphError;
use partiql_vm::EngineError;

use crate::session::DEFAULT_MAX_MATCH_WORK;

/// The text of `error`: how to raise the limit for a graph match that reached it, and the text
/// of any other error. The engine's own text for that limit names `max_graph_bindings`, which
/// in pqlite is another setting, the budget for reading stored graphs.
pub(super) fn engine_error(error: &EngineError) -> String {
    let (limit, place) = match error {
        EngineError::Graph(GraphError::LimitExceeded {
            limit,
            pattern,
            patterns,
        }) => (limit, format!("at path pattern {pattern} of {patterns}")),
        EngineError::Graph(GraphError::AggregateLimitExceeded { limit }) => {
            (limit, "in an aggregate over a group variable".to_string())
        }
        // The place in pqlite that made it says what it is
        EngineError::ReaderError(text) => return text.clone(),
        other => return other.to_string(),
    };
    format!(
        "the query's graph matching reached its work limit (--max-match-work {limit}) {place}. \
         Raise it with --max-match-work N, or with .match-work N in the REPL. Its cap is \
         --max-query-budget, but at least {DEFAULT_MAX_MATCH_WORK}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both graph match limits say how to raise them, and any other error prints its text.
    #[test]
    fn graph_match_limits_say_how_to_raise_them() {
        let (limit, pattern, patterns) = (7, 1, 2);
        let reached = GraphError::LimitExceeded {
            limit,
            pattern,
            patterns,
        };
        for (error, place) in [
            (reached, "at path pattern 1 of 2"),
            (
                GraphError::AggregateLimitExceeded { limit },
                "in an aggregate over a group variable",
            ),
        ] {
            assert_eq!(
                engine_error(&EngineError::Graph(error)),
                format!(
                    "the query's graph matching reached its work limit (--max-match-work 7) \
                     {place}. Raise it with --max-match-work N, or with .match-work N in the \
                     REPL. Its cap is --max-query-budget, but at least 1000000"
                )
            );
        }
        let other = EngineError::Graph(GraphError::TooLarge { pattern, patterns });
        assert_eq!(engine_error(&other), other.to_string());
        let reader = EngineError::ReaderError("read `x`: cannot open".to_string());
        assert_eq!(engine_error(&reader), "read `x`: cannot open");
    }
}
