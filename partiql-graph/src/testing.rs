//! Hooks for tests that compare the two searches of a selective path pattern. Not part of the
//! API.

use std::cell::Cell;

/// Which search runs a selective path pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SearchPath {
    /// The multi-source breadth-first search where it applies, and the general search
    /// elsewhere: what queries run.
    Auto,
    /// The general search for every selective path pattern.
    General,
}

thread_local! {
    static SEARCH_PATH: Cell<SearchPath> = const { Cell::new(SearchPath::Auto) };
}

/// Makes selective path patterns on this thread run on `path`, and returns the one before.
pub fn set_search_path(path: SearchPath) -> SearchPath {
    SEARCH_PATH.with(|p| p.replace(path))
}

/// The search selective path patterns on this thread run on.
pub fn search_path() -> SearchPath {
    SEARCH_PATH.with(Cell::get)
}
