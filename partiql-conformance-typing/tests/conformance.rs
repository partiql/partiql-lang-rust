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
use partiql_conformance_typing::golden::{Location, Problem, Record, Suite};
use partiql_conformance_typing::ledger;
use partiql_conformance_typing::runner::{check_suite, Producer, CASE_FILTER_VAR};
use partiql_conformance_typing::typing::{check_cases, TypeChecker, Typed};
use partiql_irgen::{Collector, Planner, ProblemCode};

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
        // A problem's location is the byte range of its node; the records give it as the
        // reference parser does ([`Location::of_node`]).
        let problems = listener
            .problems
            .iter()
            .map(|p| Problem {
                code: p.code().name().to_string(),
                severity: p.severity().name().to_string(),
                // The kind cannot come from the code: EXPERIMENTAL is reported both by the
                // reference parser (SYNTAX, located) and by its typer (SEMANTIC, not located).
                // This assumes that only the problems the reference parser reports have a
                // location (`partiql_irgen::Problem::location`); a located semantic problem
                // would need its kind here.
                kind: if p.location().is_some() {
                    "SYNTAX"
                } else {
                    "SEMANTIC"
                }
                .to_string(),
                location: p.location().map(|l| {
                    let (start, end) = (l.start.0.to_usize(), l.end.0.to_usize());
                    Location::of_node(&record.sql, start, end)
                        .unwrap_or_else(|| panic!("{}: a problem outside the text", record.id))
                }),
            })
            .collect();
        Some(Output {
            plan: Some(out.plan),
            problems,
        })
    }
}

/// How a shared case reads a problem of the typed planner.
#[derive(Debug, PartialEq, Eq)]
enum Reading {
    /// A type error under the format's strict typing, which fails type checking.
    TypeError,
    /// The planner did not type the statement, so no case may pass on it.
    NotTyped,
    /// A note that leaves the typing as it is: the statement is checked as typed.
    Note,
}

/// Reads a problem code by its variant, so a renamed or removed code is a compile error here.
///
/// The planner reports its typing problems as warnings and still types the statement (an
/// unresolved name as an absent value or `DYNAMIC`, a mismatched routine call as `DYNAMIC`). The
/// cases assume strict typing, under which each of them is a type error: the shared README
/// approximates strict typing by leaving out every recorded result that carries a typing
/// warning. So each typing warning fails type checking, whatever its severity. The planner's
/// other problems (a construct it does not implement, one of its bounds, a fault of its own) are
/// not type errors, and neither is a code added later until it is read here: a new code makes a
/// statement not typed, so it cannot pass a `TypeCheckFail` case by accident.
fn reading(code: ProblemCode) -> Reading {
    match code {
        ProblemCode::VarRefNotFound
        | ProblemCode::PathKeyNeverSucceeds
        | ProblemCode::PathSymbolNeverSucceeds
        | ProblemCode::PathIndexNeverSucceeds
        | ProblemCode::FunctionTypeMismatch
        | ProblemCode::AlwaysMissing
        | ProblemCode::UndefinedCast
        | ProblemCode::TypeUnexpected
        | ProblemCode::InvalidExcludePath => Reading::TypeError,
        // Error-severity problems of the query (no such routine, an ambiguous one, a type
        // parameter out of range, an ambiguous ORDER BY name, a scalar subquery of other than
        // one column): the statement is not typed.
        ProblemCode::FunctionNotFound
        | ProblemCode::VarRefAmbiguous
        | ProblemCode::DegreeViolationScalarSubquery
        | ProblemCode::SetOpSchemaIncompatible
        | ProblemCode::FunctionAmbiguous
        | ProblemCode::InvalidType
        | ProblemCode::InternalError
        | ProblemCode::NotImplemented
        | ProblemCode::FeatureNotSupported
        | ProblemCode::NestingTooDeep
        | ProblemCode::LimitExceeded => Reading::NotTyped,
        // A warning on a statement the reference still plans and types (`tpc_ds/query44` is
        // planned with it): it does not change the result type, so it is neither a type error
        // nor a reason to leave the statement untyped.
        ProblemCode::Experimental => Reading::Note,
        _ => Reading::NotTyped,
    }
}

/// The typed planner as a type checker for the shared cases. Type checking fails when it reports
/// a type error ([`reading`]). The plan's invariants are checked by the golden suites, not here.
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
        let codes = |want: Reading| -> Vec<String> {
            let mut v: Vec<String> = listener
                .problems
                .iter()
                .filter(|p| reading(p.code()) == want)
                .map(|p| p.code().name().to_string())
                .collect();
            v.sort();
            v.dedup();
            v
        };
        let not_typed = codes(Reading::NotTyped);
        if !not_typed.is_empty() {
            return Typed::Unsupported(not_typed.join(", "));
        }
        Typed::Checked {
            root: compare::root_type(&out.plan).cloned(),
            errors: codes(Reading::TypeError),
        }
    }
}

/// A statement the planner does not implement is unsupported, not a type error, and an
/// unresolved name is a type error.
#[test]
fn checker_reads_problems() {
    // EXPERIMENTAL, a warning the reference still types, leaves the typing as it is (nothing
    // reports it yet, so no case reaches this reading).
    assert_eq!(reading(ProblemCode::Experimental), Reading::Note);
    assert_eq!(reading(ProblemCode::FeatureNotSupported), Reading::NotTyped);
    let session = Session::empty();
    match IrgenChecker.check("INTERVAL '1' DAY", &session) {
        Typed::Unsupported(why) => assert!(why.contains("NOT_IMPLEMENTED"), "{why}"),
        other => panic!("an interval literal: {other:?}"),
    }
    // A call no overload takes is a type error.
    match IrgenChecker.check("1 & 'x'", &session) {
        Typed::Checked { errors, .. } => assert!(
            errors.contains(&"FUNCTION_TYPE_MISMATCH".to_string()),
            "{errors:?}"
        ),
        other => panic!("a mismatched call: {other:?}"),
    }
    match IrgenChecker.check("SELECT x.a FROM no_such_table AS x", &session) {
        Typed::Checked { errors, .. } => {
            assert!(
                errors.contains(&"VAR_REF_NOT_FOUND".to_string()),
                "{errors:?}"
            )
        }
        other => panic!("unresolved table: {other:?}"),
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

/// `tpc_ds/query80` stays pending on its interval literals, so the fixture run only checks that it
/// fails. Its ALWAYS_MISSING warnings, read from always-MISSING row fields, already match the
/// record: this keeps that count from slipping while the case is pending.
#[test]
fn a_pending_fixture_keeps_its_always_missing_count() {
    use partiql_conformance_typing::{catalog, golden, runner};
    let golden = golden::load().expect("golden");
    let catalogs = runner::shared_catalogs(catalog::load().expect("catalogs"));
    let record = golden
        .records(Suite::Fixtures)
        .iter()
        .find(|r| r.id == "tpc_ds/query80")
        .expect("tpc_ds/query80");
    let session = catalog::session(record, &catalogs).expect("session");
    let out = Irgen::new().produce(record, &session).expect("produced");
    let count = |ps: &[Problem]| ps.iter().filter(|p| p.code == "ALWAYS_MISSING").count();
    let codes = |ps: &[Problem]| ps.iter().map(|p| p.code.clone()).collect::<Vec<_>>();
    assert!(
        count(&record.problems) > 0,
        "tpc_ds/query80's record has no ALWAYS_MISSING: {:?}",
        codes(&record.problems)
    );
    assert_eq!(
        count(&out.problems),
        count(&record.problems),
        "tpc_ds/query80: ALWAYS_MISSING count; planned {:?}, recorded {:?}",
        codes(&out.problems),
        codes(&record.problems)
    );
}
