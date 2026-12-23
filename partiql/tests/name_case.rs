//! The case rule of an attribute name in a path, on both engines. An unquoted name (`t.id`) matches any case. A quoted
//! name (`t."Id"`) and a string in brackets (`t['Id']`) match only their own.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{bag, list, tuple, Value};

mod common;
mod vm_runner;

fn rows() -> Value {
    bag![
        tuple![("Id", 1), ("s", tuple![("Key", "x")])],
        tuple![("id", 2), ("ID", 3), ("s", tuple![("key", "y")])],
    ]
    .into()
}

/// `query` over `g`, the rows above, on `partiql-eval` and on `partiql-vm`, which loads each field by its name.
#[track_caller]
fn check(query: &str, expected: Value) {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = common::parse(query).expect("parse");
    let logical = common::lower(&catalog, &parsed).expect("lower");
    let plan = common::compile(EvaluationMode::Permissive, &catalog, logical).expect("compile");
    let mut bindings = MapBindings::default();
    bindings.insert("g", rows());
    let legacy = common::evaluate(plan, bindings).expect("evaluate").result;
    assert_eq!(legacy, expected, "partiql-eval: {query}");
    let vm = vm_runner::run_vm(&rows(), false, 1_000, query).result;
    assert_eq!(vm, Ok(expected), "partiql-vm: {query}");
}

#[test]
fn an_unquoted_name_matches_any_case() {
    for name in ["id", "Id", "ID"] {
        check(
            &format!("SELECT VALUE t.{name} FROM g AS t"),
            bag![1, 2].into(),
        );
        check(
            &format!("SELECT VALUE t.{name} FROM <<{{'Id': 1}}>> AS t"),
            bag![1].into(),
        );
    }
    check("SELECT VALUE T.S.KEY FROM g AS t", bag!["x", "y"].into());
}

#[test]
fn a_quoted_name_matches_only_its_case() {
    let missing = || Value::Missing;
    for (id, upper_id, key) in [
        ("t.\"id\"", "t.\"ID\"", "t.s.\"key\""),
        ("t['id']", "t['ID']", "t['s']['key']"),
    ] {
        let select = |e: &str| format!("SELECT VALUE {e} FROM g AS t");
        check(&select(id), bag![missing(), 2].into());
        check(&select(upper_id), bag![missing(), 3].into());
        check(&select(key), bag![missing(), "y"].into());
        check(
            &format!("SELECT VALUE {id} FROM <<{{'Id': 1}}>> AS t"),
            bag![missing()].into(),
        );
    }
    check(
        "SELECT VALUE t.\"S\" FROM g AS t",
        bag![missing(), missing()].into(),
    );
}

#[test]
fn names_that_differ_only_in_case_are_read_apart() {
    check(
        "SELECT VALUE [t.ID, t.\"ID\", t.\"id\", t.\"Id\"] FROM g AS t WHERE t.id = 2",
        bag![list![2, 3, 2, Value::Missing]].into(),
    );
    check(
        "SELECT t.\"ID\" AS a, t.id AS b FROM g AS t ORDER BY t.\"id\"",
        list![tuple![("a", 3), ("b", 2)], tuple![("b", 1)]].into(),
    );
    check(
        "SELECT VALUE x.id FROM g AS x, g AS y WHERE x.\"id\" = y.\"id\"",
        bag![2].into(),
    );
}
