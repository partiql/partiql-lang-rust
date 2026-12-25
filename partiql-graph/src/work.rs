//! The budget of the graph patterns of one query.

use std::cell::Cell;

/// The default most work of the graph patterns of one query: `max_graph_bindings` in
/// `partiql-eval`.
pub const DEFAULT_MAX_GRAPH_BINDINGS: usize = 1_000_000;

/// The work the graph patterns of one query have done, against one limit.
#[derive(Debug)]
pub struct GraphWork {
    used: Cell<usize>,
    limit: usize,
}

impl GraphWork {
    /// A counter with `limit` as its most work: `usize::MAX` is in effect no limit, and `0`
    /// allows no work.
    pub fn new(limit: usize) -> Self {
        GraphWork {
            used: Cell::new(0),
            limit,
        }
    }

    /// Spends `units`, and returns whether the work is still within the limit. A total that
    /// does not fit in `usize` counts as past it.
    pub fn charge(&self, units: usize) -> bool {
        match self.used.get().checked_add(units) {
            Some(total) => {
                self.used.set(total);
                total <= self.limit
            }
            None => {
                self.used.set(usize::MAX);
                self.limit == usize::MAX
            }
        }
    }

    /// Sets the work spent back to `used`, an earlier [`GraphWork::used`]: for an engine that drops
    /// the result of some matches and runs them again, so that only the kept run is charged. It only
    /// gives work back: a `used` above the work spent changes nothing.
    pub fn restore(&self, used: usize) {
        self.used.set(used.min(self.used.get()));
    }

    /// Whether the work has passed the limit.
    pub fn exceeded(&self) -> bool {
        self.used.get() > self.limit
    }

    /// The work spent so far.
    pub fn used(&self) -> usize {
        self.used.get()
    }

    /// The most work allowed.
    pub fn limit(&self) -> usize {
        self.limit
    }
}

#[cfg(test)]
mod graph_work_tests {
    use super::GraphWork;

    #[test]
    fn graph_work_counts_against_one_limit() {
        let work = GraphWork::new(10);
        assert!(work.charge(4));
        assert!(work.charge(6));
        assert!(!work.charge(1));
        assert_eq!(work.used(), 11);
        work.restore(4);
        work.restore(5);
        assert_eq!(work.used(), 4);
        assert!(!work.exceeded());
        assert!(work.charge(6));
        // A total that does not fit never wraps; under the largest limit, in effect none, it
        // stays within it.
        let work = GraphWork::new(usize::MAX);
        assert!(work.charge(usize::MAX));
        assert!(work.charge(1));
        assert_eq!(work.used(), usize::MAX);
        let work = GraphWork::new(usize::MAX - 1);
        assert!(work.charge(usize::MAX - 1));
        assert!(!work.charge(2));
        // 0 allows no work.
        let work = GraphWork::new(0);
        assert!(work.charge(0));
        assert!(!work.charge(1));
    }
}
