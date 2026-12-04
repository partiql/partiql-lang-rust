//! Running a producer (a typer under test) over a suite and holding it to the suite's ledger.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use partiql_catalog::typed::{Session, TypedCatalog};

use crate::catalog::{self, FixtureCatalog};
use crate::compare::{self, Output};
use crate::golden::{self, err, Error, Golden, Record, Suite};
use crate::ledger;

/// The environment variable that selects cases: only ids containing its value run.
pub const CASE_FILTER_VAR: &str = "PARTIQL_TYPING_CASES";

/// A typer under test.
pub trait Producer {
    /// Parses and plans `record.sql` in `session`; `None` when the producer cannot handle it at
    /// all (the case fails).
    fn produce(&self, record: &Record, session: &Session) -> Option<Output>;
}

/// A producer that handles nothing, so every case fails: a baseline for the ledger checks.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProducer;

impl Producer for NoProducer {
    fn produce(&self, _record: &Record, _session: &Session) -> Option<Output> {
        None
    }
}

/// The outcome of one case: `Ok` when the output matches the golden record.
pub type CaseOutcome = Result<(), String>;

/// The fixture catalogs, shared.
pub fn shared_catalogs(catalogs: Vec<FixtureCatalog>) -> Vec<Arc<dyn TypedCatalog>> {
    catalogs
        .into_iter()
        .map(|c| Arc::new(c) as Arc<dyn TypedCatalog>)
        .collect()
}

/// Runs `producer` over the records of `suite` whose ids contain `filter` (all when `None`).
pub fn run(
    golden: &Golden,
    suite: Suite,
    producer: &dyn Producer,
    catalogs: &[Arc<dyn TypedCatalog>],
    filter: Option<&str>,
) -> Result<BTreeMap<String, CaseOutcome>, Error> {
    let mut out = BTreeMap::new();
    for r in golden.records(suite) {
        if filter.is_some_and(|f| !r.id.contains(f)) {
            continue;
        }
        let session =
            catalog::session(r, catalogs).map_err(|e| err(format!("{}: session: {e:?}", r.id)))?;
        let outcome = match producer.produce(r, &session) {
            Some(o) => compare::output(r, &o).and_then(|()| match &o.plan {
                Some(p) => compare::table_catalogs(r, p, catalogs),
                None => Ok(()),
            }),
            None => Err("not produced".to_string()),
        };
        out.insert(r.id.clone(), outcome);
    }
    Ok(out)
}

/// Runs `producer` over `suite` (honouring [`CASE_FILTER_VAR`]) and checks the outcomes
/// against the suite's pass list ([`ledger::ratchet`]) and pending list ([`ledger::pending`]).
/// Returns the number of cases run and passing.
pub fn check_suite(suite: Suite, producer: &dyn Producer) -> Result<(usize, usize), String> {
    let golden = golden::load().map_err(|e| e.to_string())?;
    let catalogs = shared_catalogs(catalog::load().map_err(|e| e.to_string())?);
    let filter = std::env::var(CASE_FILTER_VAR).ok();
    let outcomes =
        run(&golden, suite, producer, &catalogs, filter.as_deref()).map_err(|e| e.to_string())?;
    let listed = ledger::read(&ledger::pass_list_path(suite)).map_err(|e| e.to_string())?;
    let known: BTreeSet<String> = golden.records(suite).iter().map(|r| r.id.clone()).collect();
    let run: BTreeSet<String> = outcomes.keys().cloned().collect();
    let passing: BTreeSet<String> = outcomes
        .iter()
        .filter(|(_, o)| o.is_ok())
        .map(|(id, _)| id.clone())
        .collect();
    let pending = ledger::read(&ledger::pending_list_path(suite)).map_err(|e| e.to_string())?;
    let mut differences = Vec::new();
    if let Err(p) = ledger::ratchet(&listed, &known, &run, &passing) {
        differences.extend(p);
    }
    if let Err(p) = ledger::pending(&pending, &listed, &known, &run, &passing) {
        differences.extend(p);
    }
    let checked = if differences.is_empty() {
        Ok(())
    } else {
        Err(differences)
    };
    checked.map_err(|p| {
        let mut msg = format!("{} ledger:\n", suite.name());
        for (id, what) in p {
            msg.push_str(&format!("  {id}: {what}"));
            if let Some(Err(why)) = outcomes.get(&id) {
                msg.push_str(" (");
                msg.push_str(why);
                msg.push(')');
            }
            msg.push('\n');
        }
        msg
    })?;
    Ok((run.len(), passing.len()))
}
