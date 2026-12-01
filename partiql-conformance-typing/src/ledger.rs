//! Ratchet ledgers: per suite, the list of the cases a producer passes.
//!
//! A ledger is a text file of one entry per line, `<id>` or `<id>: <reason>`; blank lines and
//! lines starting with `#` are ignored. [`ratchet`] fails on an id the suite does not have, on a
//! listed case that fails (a regression), and on a passing case that is not listed (progress
//! to record), so the list always says exactly which cases pass.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::golden::{err, Error, Suite};

/// `ledger/` of this crate.
pub fn ledger_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("ledger")
}

/// The pass list of `suite`.
pub fn pass_list_path(suite: Suite) -> PathBuf {
    ledger_root().join(format!("{}.txt", suite.name()))
}

/// Parses a ledger: id to reason (empty when none). A duplicate id is an error.
pub fn parse(text: &str) -> Result<BTreeMap<String, String>, Error> {
    let mut out = BTreeMap::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // `<id>: <reason>`, `<id>:` (an empty reason) or `<id>`; an id may itself hold `:`.
        let (id, reason) = match line.split_once(": ") {
            Some((id, r)) => (id.trim(), r.trim()),
            None => (line.strip_suffix(':').unwrap_or(line).trim(), ""),
        };
        if id.is_empty() || id.contains(char::is_whitespace) {
            return Err(err(format!("ledger line {}: bad id {id:?}", n + 1)));
        }
        if out.insert(id.to_string(), reason.to_string()).is_some() {
            return Err(err(format!("ledger line {}: duplicate id {id}", n + 1)));
        }
    }
    Ok(out)
}

/// Reads and parses a ledger file.
pub fn read(path: &Path) -> Result<BTreeMap<String, String>, Error> {
    let text =
        fs::read_to_string(path).map_err(|e| err(format!("read {}: {e}", path.display())))?;
    parse(&text).map_err(|e| err(format!("{}: {e}", path.display())))
}

/// Checks `listed` (a pass list) against the run: every listed id is one of `known`, and the
/// listed ids among `run` are exactly the ones in `passing`. `run` is the ids that were run
/// (all of `known`, or those a case filter selected). Returns every difference, as the case
/// id and what is wrong.
pub fn ratchet(
    listed: &BTreeMap<String, String>,
    known: &BTreeSet<String>,
    run: &BTreeSet<String>,
    passing: &BTreeSet<String>,
) -> Result<(), Vec<(String, String)>> {
    let mut problems = Vec::new();
    for id in listed.keys() {
        if !known.contains(id) {
            problems.push((id.clone(), "listed, but no such case".to_string()));
        } else if run.contains(id) && !passing.contains(id) {
            problems.push((id.clone(), "listed as passing, but fails".to_string()));
        }
    }
    for id in passing {
        if !listed.contains_key(id) {
            problems.push((id.clone(), "passes, but is not listed; add it".to_string()));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}
