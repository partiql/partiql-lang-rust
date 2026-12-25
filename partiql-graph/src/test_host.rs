//! A [`GraphHost`] for tests, whose WHERE clauses are Rust closures.

use crate::host::GraphHost;
use crate::plan::FilterId;
use crate::work::GraphWork;
use partiql_graph_store::ElemKey;
use std::cell::Cell;
use std::fmt::{Debug, Formatter};
use std::rc::Rc;

/// One WHERE clause: whether it is true for the singles and groups it is given.
pub(crate) type TestFilter = Box<dyn Fn(&[(&str, ElemKey)], &[(&str, &[ElemKey])]) -> bool>;

/// A host with a limit of work, an optional query counter, and its filters by [`FilterId`].
pub(crate) struct TestHost {
    pub(crate) limit: usize,
    pub(crate) work: Option<GraphWork>,
    pub(crate) filters: Vec<TestFilter>,
    pub(crate) declared: usize,
    /// The answers of [`GraphHost::seed`]: a variable, a filter, and the nodes it is true for.
    pub(crate) seeds: Vec<(String, FilterId, Vec<u64>)>,
    /// Whether [`GraphHost::proven_where`] has a proof of every filter.
    pub(crate) proven: bool,
    /// The node that breaks that proof, if any.
    pub(crate) broken_at: Option<u64>,
    /// How many nodes the test of [`GraphHost::proven_where`] was asked about.
    pub(crate) proven_tests: Cell<usize>,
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
            proven: false,
            broken_at: None,
            proven_tests: Cell::new(0),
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
        singles: &[(&str, ElemKey)],
        groups: &[(&str, &[ElemKey])],
    ) -> bool {
        filters
            .iter()
            .all(|id| (self.filters[id.0 as usize])(singles, groups))
    }

    fn failed(&self) -> bool {
        self.failed.get()
    }

    fn seed(&self, variable: &str, filter: FilterId) -> Option<Vec<u64>> {
        self.seeds
            .iter()
            .find(|(v, f, _)| v == variable && *f == filter)
            .map(|(_, _, nodes)| nodes.clone())
    }

    fn proven_where(
        &self,
        variable: &str,
        filters: &[FilterId],
    ) -> Option<impl Fn(u64) -> Option<bool>> {
        let (variable, filters) = (variable.to_string(), filters.to_vec());
        self.proven.then_some(move |node| {
            self.proven_tests.set(self.proven_tests.get() + 1);
            (self.broken_at != Some(node))
                .then(|| self.filter(&filters, &[(&variable, ElemKey::Node(node))], &[]))
        })
    }
}
