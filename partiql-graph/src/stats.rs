//! Counts of the work one evaluation of a graph pattern does.

use partiql_graph_store::StoreError;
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
    /// Nodes tested in place by a search, with no move: the node patterns after the first.
    pub(crate) node_checks: Cell<usize>,
    /// Entries of the paths a search stored: each node and edge.
    pub(crate) entries_stored: Cell<usize>,
    /// The deepest stack of choices a search held.
    pub(crate) max_depth: Cell<usize>,
    /// Every unit above: the work the budget limits.
    pub(crate) work: Cell<usize>,
}

impl MatchStats {
    /// Adds `units` to `counter`, saturating.
    pub(crate) fn add(counter: &Cell<usize>, units: usize) {
        counter.set(counter.get().saturating_add(units));
    }
}

/// Why matching stopped early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopReason {
    /// The work passed the limit while matching or joining path pattern `pattern` (from 0) of
    /// `patterns`.
    Limit { pattern: usize, patterns: usize },
    /// Path pattern `pattern` (from 0) of `patterns` has more paths than a join can index.
    TooLarge { pattern: usize, patterns: usize },
    /// The plan is one the planner never builds, such as a graph pattern inside a path pattern.
    InvalidPlan(&'static str),
    /// The host failed ([`GraphHost::failed`](crate::GraphHost::failed)), and holds its own
    /// error.
    HostFailed,
    /// The store failed while matching or joining path pattern `pattern` (from 0) of
    /// `patterns`.
    Store {
        error: StoreError,
        pattern: usize,
        patterns: usize,
    },
}

/// A count that can be added and multiplied without wrapping.
pub(crate) trait Count: Copy + PartialOrd {
    fn checked_add(self, other: Self) -> Option<Self>;
    fn checked_mul(self, other: Self) -> Option<Self>;
}

impl Count for usize {
    fn checked_add(self, other: Self) -> Option<Self> {
        usize::checked_add(self, other)
    }
    fn checked_mul(self, other: Self) -> Option<Self> {
        usize::checked_mul(self, other)
    }
}

#[cfg(test)]
impl Count for u32 {
    fn checked_add(self, other: Self) -> Option<Self> {
        u32::checked_add(self, other)
    }
    fn checked_mul(self, other: Self) -> Option<Self> {
        u32::checked_mul(self, other)
    }
}

/// Whether `used` plus the `a * b` rows of a cross product passes `limit`. A sum or product
/// that does not fit counts as passing it.
pub(crate) fn product_exceeds<T: Count>(used: T, a: T, b: T, limit: T) -> bool {
    match a.checked_mul(b).and_then(|rows| used.checked_add(rows)) {
        Some(total) => total > limit,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_check_never_wraps() {
        assert!(!product_exceeds(10usize, 30, 30, 1_000));
        assert!(product_exceeds(101usize, 30, 30, 1_000));
        // With 32-bit counts, as `usize` is on wasm32: 70,000 * 70,000 does not fit, so it
        // counts as over the limit instead of wrapping to a small number.
        assert!(70_000u32.checked_mul(70_000).is_none());
        assert!(product_exceeds(0u32, 70_000, 70_000, u32::MAX));
        assert!(product_exceeds(u32::MAX, 1, 1, u32::MAX));
        assert!(product_exceeds(usize::MAX, 1, 1, usize::MAX));
    }
}
