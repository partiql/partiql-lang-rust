//! Ledger controls: the ratchet and the pending check fail on each kind of drift, and the pass
//! and pending lists hold only known ids.

use std::collections::{BTreeMap, BTreeSet};

use partiql_conformance_typing::golden::{self, Suite};
use partiql_conformance_typing::ledger::{self, parse, pending, ratchet};

fn set(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

fn listed(ids: &[&str]) -> BTreeMap<String, String> {
    ids.iter().map(|s| (s.to_string(), String::new())).collect()
}

#[test]
fn ratchet_holds_when_the_list_is_exact() {
    let known = set(&["a/1", "a/2", "a/3"]);
    assert!(ratchet(&listed(&["a/1"]), &known, &known, &set(&["a/1"])).is_ok());
    assert!(ratchet(&listed(&[]), &known, &known, &set(&[])).is_ok());
}

#[test]
fn ratchet_fails_on_a_listed_case_that_fails() {
    let known = set(&["a/1", "a/2"]);
    let e = ratchet(&listed(&["a/1", "a/2"]), &known, &known, &set(&["a/1"])).unwrap_err();
    assert_eq!(
        e,
        [(
            "a/2".to_string(),
            "listed as passing, but fails".to_string()
        )]
    );
}

#[test]
fn ratchet_fails_on_a_passing_case_that_is_not_listed() {
    let known = set(&["a/1", "a/2"]);
    let e = ratchet(&listed(&["a/1"]), &known, &known, &set(&["a/1", "a/2"])).unwrap_err();
    assert_eq!(
        e,
        [(
            "a/2".to_string(),
            "passes, but is not listed; add it".to_string()
        )]
    );
}

#[test]
fn ratchet_fails_on_an_unknown_id() {
    let known = set(&["a/1"]);
    let e = ratchet(&listed(&["a/9"]), &known, &known, &set(&[])).unwrap_err();
    assert_eq!(
        e,
        [("a/9".to_string(), "listed, but no such case".to_string())]
    );
}

#[test]
fn a_filtered_run_judges_only_the_cases_it_ran() {
    let known = set(&["a/1", "a/2"]);
    // a/2 is listed but did not run under the filter: no verdict on it.
    assert!(ratchet(
        &listed(&["a/1", "a/2"]),
        &known,
        &set(&["a/1"]),
        &set(&["a/1"])
    )
    .is_ok());
}

fn reasons(ids: &[(&str, &str)]) -> BTreeMap<String, String> {
    ids.iter()
        .map(|(i, r)| (i.to_string(), r.to_string()))
        .collect()
}

#[test]
fn pending_holds_when_every_failing_case_has_a_reason() {
    let known = set(&["a/1", "a/2", "a/3"]);
    let p = reasons(&[("a/2", "why"), ("a/3", "why")]);
    assert!(pending(&p, &listed(&["a/1"]), &known, &known, &set(&["a/1"])).is_ok());
    // Under a filter, a pending case that did not run is not judged.
    assert!(pending(
        &p,
        &listed(&["a/1"]),
        &known,
        &set(&["a/1"]),
        &set(&["a/1"])
    )
    .is_ok());
}

#[test]
fn pending_fails_on_each_kind_of_drift() {
    let known = set(&["a/1", "a/2", "a/3"]);
    let what = |p: &BTreeMap<String, String>, l: &[&str], passing: &[&str]| {
        pending(p, &listed(l), &known, &known, &set(passing)).unwrap_err()
    };
    let one = |id: &str, w: &str| vec![(id.to_string(), w.to_string())];
    assert_eq!(
        what(&reasons(&[("a/2", "why")]), &["a/1"], &["a/1"]),
        one("a/3", "fails, but is not pending; add it with a reason")
    );
    assert_eq!(
        what(
            &reasons(&[("a/2", "why"), ("a/3", "why")]),
            &["a/1"],
            &["a/1", "a/3"]
        ),
        one("a/3", "pending, but passes; move it to the pass list")
    );
    assert_eq!(
        what(&reasons(&[("a/2", ""), ("a/3", "why")]), &["a/1"], &["a/1"]),
        one("a/2", "pending without a reason")
    );
    assert_eq!(
        what(
            &reasons(&[("a/1", "why"), ("a/2", "w"), ("a/3", "w")]),
            &["a/1"],
            &["a/1"]
        ),
        one("a/1", "both passing and pending")
    );
    assert_eq!(
        what(
            &reasons(&[("a/2", "w"), ("a/3", "w"), ("a/9", "w")]),
            &["a/1"],
            &["a/1"]
        ),
        one("a/9", "pending, but no such case")
    );
}

#[test]
fn parse_rejects_a_duplicate_and_reads_reasons() {
    let e = parse("a/1\n# comment\n\na/1\n").unwrap_err();
    assert!(e.0.contains("duplicate id a/1"), "{e}");
    let m = parse("a/1: why it is listed\na/2\n").expect("parses");
    assert_eq!(m["a/1"], "why it is listed");
    assert_eq!(m["a/2"], "");
    assert!(parse("a b\n").is_err());
    // An empty reason, and an id that holds `:` (as the round-trip ledger's do).
    let m = parse("a/1: \na/2:\ntyper:a/3: why\ntyper:a/4\n").expect("parses");
    let ids: Vec<&str> = m.keys().map(String::as_str).collect();
    assert_eq!(ids, ["a/1", "a/2", "typer:a/3", "typer:a/4"]);
    assert_eq!(m["typer:a/3"], "why");
    assert_eq!(m["a/1"], "");
}

#[test]
fn the_ledgers_name_only_known_cases() {
    let g = golden::load().expect("data loads");
    for suite in [Suite::Typer, Suite::Fixtures] {
        let known: BTreeSet<String> = g.records(suite).iter().map(|r| r.id.clone()).collect();
        let l = ledger::read(&ledger::pass_list_path(suite)).expect("ledger");
        let p = ledger::read(&ledger::pending_list_path(suite)).expect("pending");
        for id in l.keys().chain(p.keys()) {
            assert!(known.contains(id), "{}: unknown {id}", suite.name());
        }
        // Every case is passing or pending, never both.
        assert_eq!(l.len() + p.len(), known.len(), "{}", suite.name());
        assert!(l.keys().all(|id| !p.contains_key(id)), "{}", suite.name());
    }
    let rt = ledger::read(&ledger::ledger_root().join("round-trip.txt")).expect("ledger");
    for k in rt.keys() {
        let (s, id) = k.split_once(':').expect("suite:id");
        let suite = match s {
            "typer" => Suite::Typer,
            "fixtures" => Suite::Fixtures,
            o => panic!("{k}: suite {o}"),
        };
        assert!(g.records(suite).iter().any(|r| r.id == id), "{k}: unknown");
    }
}

#[test]
fn check_suite_reports_every_drift_with_the_case_outcome() {
    use partiql_conformance_typing::runner::{check_suite, NoProducer};
    // A producer that handles nothing fails every listed case, and leaves failing cases that
    // the pending list does not have (the listed ones).
    let e = check_suite(Suite::Typer, &NoProducer).unwrap_err();
    assert!(e.starts_with("typer ledger:\n"), "{e}");
    assert!(
        e.contains("TestProvider/003: listed as passing, but fails (not produced)"),
        "{e}"
    );
    assert!(
        !e.contains("TestProvider/003: fails, but is not pending; add it with a reason"),
        "a listed case is reported once, as a regression"
    );
}
