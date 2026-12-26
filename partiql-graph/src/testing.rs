//! Hooks for tests that compare the searches of a selective path pattern, behind the
//! `test-support` feature. Not part of the API.

use std::cell::Cell;

/// Which search runs a selective path pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SearchPath {
    /// The search a query picks: what queries run.
    Auto,
    /// The general search, for every selective path pattern. A path pattern read only
    /// through its endpoints then matches every path, as with no rewrite.
    General,
    /// The search a query picks, but never from both ends: only from the sources.
    FromSources,
    /// The search a query picks, with every path pattern of a graph pattern matched before the
    /// join, over the whole graph.
    BeforeJoin,
}

thread_local! {
    static SEARCH_PATH: Cell<SearchPath> = const { Cell::new(SearchPath::Auto) };
}

/// Puts the previous setting back when dropped, also on a panic.
#[derive(Debug)]
#[must_use = "the setting lasts only while the guard lives"]
pub struct SearchPathGuard(SearchPath);

impl Drop for SearchPathGuard {
    fn drop(&mut self) {
        SEARCH_PATH.with(|p| p.set(self.0));
    }
}

/// Makes selective path patterns run on `path`, on this thread only, until the guard drops.
pub fn set_search_path(path: SearchPath) -> SearchPathGuard {
    SearchPathGuard(SEARCH_PATH.with(|p| p.replace(path)))
}

/// The search selective path patterns on this thread run on.
pub fn search_path() -> SearchPath {
    SEARCH_PATH.with(Cell::get)
}
