//! What a graph match needs from the engine that runs it.

use crate::plan::FilterId;
use crate::work::GraphWork;
use partiql_value::{GEdgeId, GElemRef, GNodeId};

/// The element a variable binds to in one match.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ElementRef {
    Node(GNodeId),
    Edge(GEdgeId),
}

impl From<ElementRef> for GElemRef {
    fn from(element: ElementRef) -> Self {
        match element {
            ElementRef::Node(id) => GElemRef::Node(id),
            ElementRef::Edge(id) => GElemRef::Edge(id),
        }
    }
}

/// The engine a graph match runs in: its budget, and the WHERE clauses of the pattern, which
/// the plan names by [`FilterId`] and only the engine can evaluate.
pub trait GraphHost {
    /// The most work a match may do when no query counter is set.
    fn max_graph_bindings(&self) -> usize;

    /// The work counter of the whole query, when the match runs inside one. Its limit then
    /// applies to every graph match of the query together.
    fn graph_work(&self) -> Option<&GraphWork>;

    /// Whether every WHERE clause in `filters` is true, in order, stopping at the first that is
    /// not. Each of `singles` binds its name to its element, and each of `groups` binds its
    /// name to its list of elements, in path order. A WHERE that is not `TRUE` is false.
    fn filter(
        &self,
        filters: &[FilterId],
        singles: &[(&str, ElementRef)],
        groups: &[(&str, &[ElementRef])],
    ) -> bool;
}
