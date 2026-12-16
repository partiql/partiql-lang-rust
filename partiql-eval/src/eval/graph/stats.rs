//! Counts of the work one evaluation of a graph pattern does.

use std::cell::Cell;

/// Counts of the work one evaluation of a graph pattern does. Every update saturates, so no
/// count wraps, even where `usize` has 32 bits. Tests read the counts to check that matching
/// reads only what it must.
#[derive(Debug, Default, Clone)]
pub(crate) struct MatchStats {
    /// Nodes tested as path heads, whether or not they matched.
    pub(crate) nodes_tested: Cell<usize>,
    /// Steps read from the graph's index, before their filters.
    pub(crate) steps_read: Cell<usize>,
    /// Paths kept, partial or finished, including paths of length 0.
    pub(crate) paths: Cell<usize>,
    /// Rows inserted into the hash tables of joins.
    pub(crate) join_rows_built: Cell<usize>,
    /// Joined rows probed against a hash table.
    pub(crate) join_rows_probed: Cell<usize>,
    /// Every unit above: the work the budget limits.
    pub(crate) work: Cell<usize>,
}

impl MatchStats {
    /// Adds `units` to `counter`, saturating.
    pub(crate) fn add(counter: &Cell<usize>, units: usize) {
        counter.set(counter.get().saturating_add(units));
    }
}
