//! What a graph match needs from the engine that runs it.

use crate::kernel::Operable;
use crate::plan::FilterId;
use crate::work::GraphWork;
use partiql_graph_store::{ElemKey, StoreError};
use partiql_value::BindingsName;
use std::ops::ControlFlow;

/// The engine a graph match runs in: its budget, and the WHERE clauses of the pattern, which
/// the plan names by [`FilterId`] and only the engine can evaluate. An element reaches the host
/// as an [`ElemKey`], the 64 bits of its key, never as a value: expressions see an element only through its payload, or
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
        singles: &[(&str, ElemKey)],
        groups: &[(&str, &[ElemKey])],
    ) -> bool;

    /// Whether the host has failed, such as on a STRICT error in a WHERE that it must report
    /// rather than read as false. The match then stops at its next charge, as at the budget,
    /// and [`StoreEngine::stop_error`](crate::store_engine::StoreEngine::stop_error)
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
    /// The engine still tests each node in the list, its label included, and charges the work that
    /// the scan charges, so the results, the errors and the work are those of the scan. The
    /// default has no index.
    fn seed(&self, variable: &str, filter: FilterId) -> Option<Vec<u64>> {
        let _ = (variable, filter);
        None
    }

    /// Calls `each` with every node a path's head can match, from an index of the graph's store,
    /// under the conditions of [`Self::seed`]. The nodes come in increasing order, and the engine
    /// stops with an error when they do not. `None`, with `each` not called, when there is no
    /// such index.
    ///
    /// The engine charges for the nodes given and tests each one, its label included. It charges
    /// nothing for the graph's other nodes, unlike for [`Self::seed`]. The default has no index.
    fn store_seed(
        &self,
        variable: &str,
        filter: FilterId,
        each: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Option<Result<(), StoreError>> {
        let _ = (variable, filter, each);
        None
    }

    /// Property `key` of `element`, as a WHERE reads it, when the host knows that the read
    /// records no error and gives an integer, a string, NULL or MISSING. `None` otherwise, and
    /// after the query has recorded an error, which an expression can read.
    ///
    /// The engine then answers a comparison of two such values itself, as
    /// [`CmpOp::compare`](crate::kernel::CmpOp::compare) does, and charges what [`Self::filter`]
    /// costs. The default knows nothing.
    fn property(&self, element: ElemKey, key: &BindingsName<'_>) -> Option<Operable<'_>> {
        let _ = (element, key);
        None
    }

    /// What [`Self::filter`] gives for `filters`, the WHERE of a node pattern, with only
    /// `variable` bound to `node`, when the host knows that this records no error, does no
    /// work, and gives the same answer every time it is asked. `None` when it does not know
    /// that, as when the WHERE would record an error at `node`, and nothing is recorded.
    ///
    /// An engine may then test the node once, where matching would test it once per path that
    /// reaches it, as long as it charges the work it does. The default knows nothing.
    fn node_where(&self, variable: &str, filters: &[FilterId], node: u64) -> Option<bool> {
        let _ = (variable, filters, node);
        None
    }

    /// A test of whether every WHERE in `filters` is true with only `variable` bound to a node,
    /// when the host has proven for the whole graph that it records no error and does no work at any
    /// node the label of the node pattern admits. The test is given only such nodes, and gives
    /// `None` for one that breaks the proof; the engine then calls [`Self::filter`] for every node.
    /// `None` when there is no such proof.
    ///
    /// The engine charges for each node what it charges for a call of [`Self::filter`]. The
    /// default has no proof.
    fn proven_where(
        &self,
        variable: &str,
        filters: &[FilterId],
    ) -> Option<impl Fn(u64) -> Option<bool>>
    where
        Self: Sized,
    {
        let _ = (variable, filters);
        None::<fn(u64) -> Option<bool>>
    }
}
