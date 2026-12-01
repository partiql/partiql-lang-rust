//! The conformance runs: one test per suite, each holding the producer to its pass list
//! (`ledger/<suite>.txt`). Set `PARTIQL_TYPING_CASES` to a substring of the case ids to run
//! only those cases. The producer is [`NoProducer`] until a typer is plugged in, so both lists
//! are empty.

use partiql_conformance_typing::golden::Suite;
use partiql_conformance_typing::runner::{check_suite, NoProducer, CASE_FILTER_VAR};

fn run(suite: Suite) {
    match check_suite(suite, &NoProducer) {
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
