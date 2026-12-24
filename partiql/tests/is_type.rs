//! `<expr> IS [NOT] STRING | STRUCT | LIST`, on both engines and in both modes. NULL gives NULL. MISSING gives MISSING for
//! `IS` and NULL for `IS NOT`, as for the datetime types.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{bag, Value};

mod common;
mod vm_runner;

#[track_caller]
fn check(expr: &str, expected: Value) {
    let query = format!("SELECT VALUE {expr} FROM <<0>> AS z");
    let row = Value::from(bag![expected]);
    for (strict, mode) in [
        (false, EvaluationMode::Permissive),
        (true, EvaluationMode::Strict),
    ] {
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        let parsed = common::parse(&query).expect("parse");
        let logical = common::lower(&catalog, &parsed).expect("lower");
        let plan = common::compile(mode, &catalog, logical).expect("compile");
        let legacy = common::evaluate(plan, MapBindings::default()).expect("evaluate");
        assert_eq!(legacy.result, row, "partiql-eval, strict {strict}: {expr}");
        let vm = vm_runner::run_vm(&Value::Null, strict, 1_000, &query).result;
        assert_eq!(vm.as_ref(), Ok(&row), "partiql-vm, strict {strict}: {expr}");
    }
}

#[test]
fn each_type_holds_only_its_own_values() {
    let values = [
        ("'a'", "STRING"),
        ("`\"a\"`", "STRING"),
        ("`abc`", "STRING"),
        ("`(1 2)`", "LIST"),
        ("CAST('a' AS VARCHAR(3))", "STRING"),
        ("{'a': 1}", "STRUCT"),
        ("`{a: 1}`", "STRUCT"),
        ("[1]", "LIST"),
        ("[]", "LIST"),
        ("`[1]`", "LIST"),
        ("<<1>>", "BAG"),
        ("1", "INT"),
        ("true", "BOOL"),
        ("DATE '2024-01-02'", "DATE"),
        ("JSON('\"a\"')", "JSON"),
        ("JSON('{}')", "JSON"),
        ("JSON('[1]')", "JSON"),
    ];
    for (value, own) in values {
        for ty in ["STRING", "STRUCT", "LIST"] {
            check(&format!("{value} IS {ty}"), (ty == own).into());
            check(&format!("{value} IS NOT {ty}"), (ty != own).into());
        }
    }
    check("'a' is string", true.into());
}

#[test]
fn null_and_missing_are_of_no_known_type() {
    for ty in ["STRING", "STRUCT", "LIST"] {
        check(&format!("NULL IS {ty}"), Value::Null);
        check(&format!("NULL IS NOT {ty}"), Value::Null);
        check(&format!("MISSING IS {ty}"), Value::Missing);
        check(&format!("MISSING IS NOT {ty}"), Value::Null);
        check(&format!("`null.string` IS {ty}"), Value::Null);
    }
}

// A quoted name after IS is no type, and most types have no plan yet.
#[test]
fn other_names_have_no_plan() {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    for expr in ["'a' IS \"STRING\"", "1 IS INT", "<<1>> IS BAG"] {
        let parsed = common::parse(expr).expect("parse");
        let error = common::lower(&catalog, &parsed).expect_err(expr);
        let error = format!("{error:?}");
        assert!(
            error.contains("Unsupported rhs for `IS`"),
            "{expr}: {error}"
        );
    }
}
