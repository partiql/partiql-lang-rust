//! The conformance runs, each holding the typed planner (`partiql-irgen`) to a pass list and a
//! pending list:
//! - the shared typing cases of `partiql-tests` (`ledger/cases.txt`, `ledger/cases-pending.txt`),
//!   which check the result type;
//! - one test per golden suite (`ledger/<suite>.txt`, `ledger/<suite>-pending.txt`), which
//!   compares the whole plan and its problems.
//!
//! Set `PARTIQL_TYPING_CASES` to a substring of the case ids to run only those cases.

use std::collections::BTreeSet;

use partiql_catalog::typed::Session;
use partiql_conformance_typing::compare::{self, Output};
use partiql_conformance_typing::golden::{Problem, Record, Suite};
use partiql_conformance_typing::ledger;
use partiql_conformance_typing::runner::{check_suite, Producer, CASE_FILTER_VAR};
use partiql_conformance_typing::typing::{check_cases, TypeChecker, Typed};
use partiql_irgen::{Collector, Planner};

/// The typed planner as a producer: parses the case's text, plans it, and checks the plan's
/// invariants ([`partiql_ir::validate`]), except for the cases whose reference plan breaks them
/// itself (`validate:` entries of `ledger/round-trip.txt`). A text the parser rejects is not
/// produced; a plan that breaks the invariants is a planner bug and fails the run.
struct Irgen {
    /// `<suite>:<id>` of the cases whose reference plan does not validate.
    invalid_references: BTreeSet<String>,
}

impl Irgen {
    fn new() -> Self {
        let rt = ledger::read(&ledger::ledger_root().join("round-trip.txt")).expect("ledger");
        let invalid_references = rt
            .into_iter()
            .filter(|(_, why)| why.starts_with("validate:"))
            .map(|(k, _)| k)
            .collect();
        Irgen { invalid_references }
    }
}

impl Producer for Irgen {
    fn produce(&self, record: &Record, session: &Session) -> Option<Output> {
        let parsed = partiql_parser::Parser::default()
            .parse_statements(&record.sql)
            .ok()?;
        let mut listener = Collector::default();
        let out = Planner::default()
            .plan(session, &parsed, &mut listener)
            .expect("a collector never aborts");
        let key = format!("{}:{}", record.suite.name(), record.id);
        if !self.invalid_references.contains(&key) {
            if let Err(v) = partiql_ir::validate(&out.plan) {
                panic!("{key}: the plan breaks the typed plan's invariants: {v:?}");
            }
        }
        let problems = listener
            .problems
            .iter()
            .map(|p| Problem {
                code: p.code().name().to_string(),
                severity: p.severity().name().to_string(),
                kind: "SEMANTIC".to_string(),
                location: None,
            })
            .collect();
        Some(Output {
            plan: Some(out.plan),
            problems,
        })
    }
}

/// Problems that mean the planner did not type the statement: a construct it does not implement,
/// one of its bounds, or a fault of its own. None is a type error, so none may pass a
/// `TypeCheckFail` case.
const NOT_TYPED: [&str; 4] = [
    "NOT_IMPLEMENTED",
    "NESTING_TOO_DEEP",
    "LIMIT_EXCEEDED",
    "INTERNAL_ERROR",
];

/// The typed planner as a type checker for the shared cases. Type checking fails when it reports
/// an error. The plan's invariants are checked by the golden suites, not here.
struct IrgenChecker;

impl TypeChecker for IrgenChecker {
    fn check(&self, statement: &str, session: &Session) -> Typed {
        let Ok(parsed) = partiql_parser::Parser::default().parse_statements(statement) else {
            return Typed::Unsupported("does not parse".to_string());
        };
        let mut listener = Collector::default();
        let out = Planner::default()
            .plan(session, &parsed, &mut listener)
            .expect("a collector never aborts");
        let codes = |pick: &dyn Fn(&str, &str) -> bool| -> Vec<String> {
            let mut v: Vec<String> = listener
                .problems
                .iter()
                .map(|p| (p.code().name(), p.severity().name()))
                .filter(|(c, s)| pick(c, s))
                .map(|(c, _)| c.to_string())
                .collect();
            v.sort();
            v.dedup();
            v
        };
        let not_typed = codes(&|c, _| NOT_TYPED.contains(&c));
        if !not_typed.is_empty() {
            return Typed::Unsupported(not_typed.join(", "));
        }
        Typed::Checked {
            root: compare::root_type(&out.plan).cloned(),
            errors: codes(&|_, s| s == "ERROR"),
        }
    }
}

#[test]
fn shared_cases() {
    match check_cases(&IrgenChecker) {
        Ok((ran, passing)) => {
            assert!(
                ran > 0 || std::env::var_os(CASE_FILTER_VAR).is_some(),
                "cases: no case run"
            );
            println!("cases: {passing} of {ran} cases pass");
        }
        Err(e) => panic!("{e}"),
    }
}

fn run(suite: Suite) {
    match check_suite(suite, &Irgen::new()) {
        Ok((ran, passing)) => {
            // Under a case filter, a suite may have no matching case.
            assert!(
                ran > 0 || std::env::var_os(CASE_FILTER_VAR).is_some(),
                "{}: no case run",
                suite.name()
            );
            println!("{}: {passing} of {ran} cases pass", suite.name());
        }
        Err(e) => panic!("{e}"),
    }
}

#[test]
fn typer_suite() {
    run(Suite::Typer);
}

#[test]
fn fixtures() {
    run(Suite::Fixtures);
}
