//! Ratchet ledgers: per suite, the list of the cases a producer passes, and the list of the
//! cases it does not pass yet, each with the reason.
//!
//! A ledger is a text file of one entry per line, `<id>` or `<id>: <reason>`; blank lines and
//! lines starting with `#` are ignored. [`ratchet`] fails on an id the suite does not have, on a
//! listed case that fails (a regression), and on a passing case that is not listed (progress
//! to record), so the pass list always says exactly which cases pass. [`pending`] holds the
//! pending list to the rest: every case that runs and fails is pending with a reason, and no
//! pending case passes.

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

/// The pending list of `suite`: the cases the producer does not pass yet, with the reason.
pub fn pending_list_path(suite: Suite) -> PathBuf {
    ledger_root().join(format!("{}-pending.txt", suite.name()))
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

/// Checks `pending` (a pending list) against the run: every pending id is one of `known`, has a
/// reason and is not also in `listed` (the pass list); a pending case that ran does not pass;
/// and every case that ran and failed is pending. Returns every difference, as the case id and
/// what is wrong.
pub fn pending(
    pending: &BTreeMap<String, String>,
    listed: &BTreeMap<String, String>,
    known: &BTreeSet<String>,
    run: &BTreeSet<String>,
    passing: &BTreeSet<String>,
) -> Result<(), Vec<(String, String)>> {
    let mut problems = Vec::new();
    for (id, reason) in pending {
        if !known.contains(id) {
            problems.push((id.clone(), "pending, but no such case".to_string()));
        } else if reason.is_empty() {
            problems.push((id.clone(), "pending without a reason".to_string()));
        } else if listed.contains_key(id) {
            problems.push((id.clone(), "both passing and pending".to_string()));
        } else if passing.contains(id) {
            problems.push((
                id.clone(),
                "pending, but passes; move it to the pass list".to_string(),
            ));
        }
    }
    for id in run {
        if !passing.contains(id) && !pending.contains_key(id) && !listed.contains_key(id) {
            problems.push((
                id.clone(),
                "fails, but is not pending; add it with a reason".to_string(),
            ));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}
