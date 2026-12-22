//! What a graph match needs from the engine that runs it.

use crate::plan::FilterId;
use crate::work::GraphWork;
use partiql_value::{GElemRef, GNodeId};

/// The engine a graph match runs in: its budget, and the WHERE clauses of the pattern, which
/// the plan names by [`FilterId`] and only the engine can evaluate. An element reaches the host
/// as a [`GElemRef`], never as a value: expressions see an element only through its payload, or
/// through functions that take the variable.
pub trait GraphHost {
    /// The number of variables the pattern declares, which every WHERE binds. Each WHERE
    /// evaluated costs one unit of work for each, and at least one.
    fn declared_variables(&self) -> usize;

    /// The most work a match may do when no query counter is set.
    fn max_graph_bindings(&self) -> usize;

    /// The work counter of the whole query, when the match runs inside one. Its limit then
    /// applies to every graph match of the query together.
    fn graph_work(&self) -> Option<&GraphWork>;

    /// Whether every WHERE clause in `filters` is true, in order, stopping at the first that is
    /// not. Each of `singles` binds its name to its element, and each of `groups` binds its
    /// name to its list of elements, in path order. A WHERE that is not `TRUE` is false. A host
    /// records its own errors, such as a STRICT error in a WHERE, and answers false; the search
    /// goes on, and stops only at the budget.
    fn filter(
        &self,
        filters: &[FilterId],
        singles: &[(&str, GElemRef)],
        groups: &[(&str, &[GElemRef])],
    ) -> bool;

    /// Whether the host has failed, such as on a STRICT error in a WHERE that it must report
    /// rather than read as false. The match then stops at its next charge, as at the budget,
    /// and [`SimpleGraphEngine::stop_error`](crate::simple_graph::engine::SimpleGraphEngine::stop_error)
    /// gives no error: the host has its own. The default never fails, so a host that records
    /// its errors and answers false lets the match go on.
    fn failed(&self) -> bool {
        false
    }

    /// The nodes a path's head can match, from an index, when its only WHERE is `filter` and
    /// the host has an index that answers it exactly: `filter` is true for `variable` bound to
    /// a node only if the node is in the list, and false for the others with no error recorded.
    /// The list is strictly increasing and holds only nodes of the graph; the engine scans
    /// when it is not. A list that leaves out a node the WHERE is true for gives wrong
    /// results. `None` when the host has no such index; the engine then tests every node.
    ///
    /// The engine still evaluates `filter` on each node in the list, and charges the work that
    /// testing every node charges, so the results, the errors and the work are those of the
    /// scan. The default has no index.
    fn seed(&self, variable: &str, filter: FilterId) -> Option<Vec<GNodeId>> {
        let _ = (variable, filter);
        None
    }
}
