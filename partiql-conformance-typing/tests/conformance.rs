//! The conformance runs: one test per suite, each holding the typed planner (`partiql-irgen`)
//! to its pass list (`ledger/<suite>.txt`) and its pending list (`ledger/<suite>-pending.txt`).
//! Set `PARTIQL_TYPING_CASES` to a substring of the case ids to run only those cases.

use std::collections::BTreeSet;

use partiql_catalog::typed::Session;
use partiql_conformance_typing::compare::Output;
use partiql_conformance_typing::golden::{Problem, Record, Suite};
use partiql_conformance_typing::ledger;
use partiql_conformance_typing::runner::{check_suite, Producer, CASE_FILTER_VAR};
use partiql_irgen::{Collector, Planner};

/// The typed planner as a producer: parses the case's text, plans it, and checks the plan's
/// invariants ([`partiql_ir::validate`]), except for the cases whose reference plan breaks them
/// itself (`validate:` entries of `ledger/round-trip.txt`) and for the planner's one documented
/// exception, a `TUPLEUNION` spread typed `DYNAMIC` (see [`dynamic_spreads_only`]). A text the
/// parser rejects is not produced; a plan that breaks the invariants is a planner bug and fails
/// the run.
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
                if !dynamic_spreads_only(&out.plan, &v) {
                    panic!("{key}: the plan breaks the typed plan's invariants: {v:?}");
                }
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

/// Whether every violation can be one of the plan's spreads typed `DYNAMIC`: each is a struct
/// kind mismatch, and the plan has at least as many such spreads. The planner types
/// `TUPLEUNION` of a `DYNAMIC` argument (an unresolved `x.*`, say) so, as the reference typing
/// results do, and `validate` rejects it.
fn dynamic_spreads_only(plan: &partiql_ir::Plan, violations: &[partiql_ir::Violation]) -> bool {
    struct Count(usize);
    impl partiql_ir::Visitor for Count {
        fn visit_rex(&mut self, rex: &partiql_ir::Rex) {
            if matches!(rex.op(), partiql_ir::RexOp::Spread { .. })
                && *rex.ty() == partiql_types::PartiqlShape::Dynamic
            {
                self.0 += 1;
            }
            partiql_ir::visit::walk_rex(self, rex);
        }
    }
    let mut spreads = Count(0);
    partiql_ir::Visitor::visit_plan(&mut spreads, plan);
    violations.iter().all(|v| {
        *v.kind()
            == partiql_ir::ViolationKind::KindMismatch {
                expected: partiql_ir::ExpectedKind::Struct,
            }
    }) && violations.len() <= spreads.0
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
