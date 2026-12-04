//! Every golden plan goes through the partiql-ir constructors and back: built, validated, and
//! rendered as a tree the comparator finds equal to the record. What partiql-ir cannot hold is
//! listed, with the reason, in `ledger/round-trip.txt`, which must match exactly.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use partiql_catalog::typed::Session;
use partiql_conformance_typing::catalog;
use partiql_conformance_typing::compare::{self, Output};
use partiql_conformance_typing::golden::{self, Record, Suite};
use partiql_conformance_typing::ir::{self, BuildError};
use partiql_conformance_typing::ledger;
use partiql_conformance_typing::runner::{self, Producer};

/// The ledger key of a record.
fn key(r: &Record) -> String {
    format!("{}:{}", r.suite.name(), r.id)
}

/// What a record holds that its built plan cannot: the reference's CONTAINS_EXCLUDED_FIELD
/// type flag, which partiql-types has no counterpart for.
fn losses(r: &Record) -> BTreeSet<String> {
    r.types()
        .iter()
        .filter(|t| t["metas"].get("CONTAINS_EXCLUDED_FIELD").is_some())
        .map(|_| "CONTAINS_EXCLUDED_FIELD type flag".to_string())
        .collect()
}

/// `None` when the record's plan builds, validates and matches its tree; otherwise the
/// reason. A record with literals partiql-value cannot hold is still checked, with those
/// literals as NULL.
fn round_trip(r: &Record) -> Option<String> {
    let at = key(r);
    if let Err(e) = compare::types(r) {
        // A type partiql-types cannot hold is ledgered; any other difference is a bug.
        if e.starts_with("unrepresentable") {
            return Some(e);
        }
        panic!("{at}: type mapping differs from the record: {e}");
    }
    let (plan, substituted) = match ir::build_plan_substituting(r) {
        Ok(p) => p,
        Err(e @ BuildError::Unrepresentable(_)) => return Some(e.to_string()),
        Err(e @ BuildError::Malformed(_)) => panic!("{at}: {e}"),
    };
    if let Err(diff) = compare::plan_tree_with_substitutes(r, &partiql_ir::tree(&plan)) {
        panic!("{at}: tree differs from the record: {diff}");
    }
    let substituted: BTreeSet<String> = substituted.into_iter().collect();
    // The strict build fails exactly when a literal had to be substituted.
    match ir::build_plan(r) {
        Ok(_) => assert!(
            substituted.is_empty(),
            "{at}: substituted literals but builds"
        ),
        Err(BuildError::Unrepresentable(_)) => assert!(!substituted.is_empty(), "{at}"),
        Err(e) => panic!("{at}: {e}"),
    }
    let mut reasons = Vec::new();
    let losses = losses(r);
    if !losses.is_empty() {
        reasons.push(format!(
            "lossy: {}",
            losses.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    if !substituted.is_empty() {
        let list: Vec<String> = substituted.into_iter().collect();
        reasons.push(format!("unrepresentable: {}", list.join(", ")));
    }
    if let Err(v) = partiql_ir::validate(&plan) {
        let mut each: Vec<String> = v
            .iter()
            .map(|v| format!("{} at {}", v.kind(), v.path()))
            .collect();
        each.sort();
        reasons.push(format!("validate: {}", each.join("; ")));
    }
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

#[test]
fn golden_plans_round_trip_through_partiql_ir() {
    common::with_big_stack(golden_plans_round_trip_through_partiql_ir_body);
}

fn golden_plans_round_trip_through_partiql_ir_body() {
    let g = golden::load().expect("data loads");
    let mut got = BTreeMap::new();
    let mut planned = 0;
    for r in g.typer.iter().chain(&g.fixtures) {
        if !r.status.has_plan() {
            continue;
        }
        planned += 1;
        if let Some(why) = round_trip(r) {
            got.insert(key(r), why);
        }
    }
    assert_eq!(planned, 337 + 14 + 349 + 30);
    let path = ledger::ledger_root().join("round-trip.txt");
    let listed = ledger::read(&path).expect("ledger");
    if listed != got {
        let mut msg = String::from("ledger/round-trip.txt differs; it should read:\n");
        for (k, v) in &got {
            msg.push_str(&format!("{k}: {v}\n"));
        }
        panic!("{msg}");
    }
}

/// A producer that returns the golden plan and problems themselves.
struct Golden;

impl Producer for Golden {
    fn produce(&self, r: &Record, session: &Session) -> Option<Output> {
        let catalogs: Vec<_> = session.catalogs().iter().cloned().collect();
        let plan = match r.status.has_plan() {
            true => Some(ir::build_plan_in(r, &catalogs).ok()?),
            false => None,
        };
        Some(Output {
            plan,
            problems: r.problems.clone(),
        })
    }
}

/// The full comparison, the case's own expectations included, accepts the reference's own
/// output for every case partiql-ir can hold.
#[test]
fn the_reference_output_passes_the_comparator() {
    common::with_big_stack(the_reference_output_passes_the_comparator_body);
}

fn the_reference_output_passes_the_comparator_body() {
    let g = golden::load().expect("data loads");
    let cats = runner::shared_catalogs(catalog::load().expect("catalogs"));
    let ledgered = ledger::read(&ledger::ledger_root().join("round-trip.txt")).expect("ledger");
    for suite in [Suite::Typer, Suite::Fixtures] {
        let outcomes = runner::run(&g, suite, &Golden, &cats, None).expect("runs");
        assert_eq!(outcomes.len(), g.records(suite).len());
        for (id, o) in outcomes {
            let k = format!("{}:{id}", suite.name());
            let unrepresentable = ledgered
                .get(&k)
                .is_some_and(|why| why.contains("unrepresentable"));
            match o {
                Ok(()) => assert!(!unrepresentable, "{k}: passes, yet unrepresentable"),
                Err(e) => assert!(
                    unrepresentable && e == "not produced",
                    "{k}: reference output rejected: {e}"
                ),
            }
        }
    }
}
