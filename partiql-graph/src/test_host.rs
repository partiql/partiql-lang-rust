//! A [`GraphHost`] for tests, whose WHERE clauses are Rust closures.

use crate::host::GraphHost;
use crate::plan::FilterId;
use crate::work::GraphWork;
use partiql_value::{GElemRef, GNodeId};
use std::cell::Cell;
use std::fmt::{Debug, Formatter};
use std::rc::Rc;

/// One WHERE clause: whether it is true for the singles and groups it is given.
pub(crate) type TestFilter = Box<dyn Fn(&[(&str, GElemRef)], &[(&str, &[GElemRef])]) -> bool>;

/// A host with a limit of work, an optional query counter, and its filters by [`FilterId`].
pub(crate) struct TestHost {
    pub(crate) limit: usize,
    pub(crate) work: Option<GraphWork>,
    pub(crate) filters: Vec<TestFilter>,
    pub(crate) declared: usize,
    /// The answers of [`GraphHost::seed`]: a variable, a filter, and the nodes it is true for.
    pub(crate) seeds: Vec<(String, FilterId, Vec<GNodeId>)>,
    /// What [`GraphHost::failed`] answers.
    pub(crate) failed: Rc<Cell<bool>>,
}

impl TestHost {
    pub(crate) fn new(limit: usize) -> Self {
        TestHost {
            limit,
            work: None,
            filters: vec![],
            declared: 0,
            seeds: vec![],
            failed: Rc::default(),
        }
    }

    /// Adds `filter` and returns its id.
    pub(crate) fn add(&mut self, filter: TestFilter) -> FilterId {
        self.filters.push(filter);
        FilterId(u32::try_from(self.filters.len() - 1).expect("few filters"))
    }
}

impl Debug for TestHost {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "TestHost({} filters)", self.filters.len())
    }
}

impl GraphHost for TestHost {
    fn declared_variables(&self) -> usize {
        self.declared
    }

    fn max_graph_bindings(&self) -> usize {
        self.limit
    }

    fn graph_work(&self) -> Option<&GraphWork> {
        self.work.as_ref()
    }

    fn filter(
        &self,
        filters: &[FilterId],
        singles: &[(&str, GElemRef)],
        groups: &[(&str, &[GElemRef])],
    ) -> bool {
        filters
            .iter()
            .all(|id| (self.filters[id.0 as usize])(singles, groups))
    }

    fn failed(&self) -> bool {
        self.failed.get()
    }

    fn seed(&self, variable: &str, filter: FilterId) -> Option<Vec<GNodeId>> {
        self.seeds
            .iter()
            .find(|(v, f, _)| v == variable && *f == filter)
            .map(|(_, _, nodes)| nodes.clone())
    }
}
