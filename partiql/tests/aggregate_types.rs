//! SUM, AVG, ANY and EVERY over a value they do not take, on both engines: an error in strict mode, and MISSING in
//! permissive mode.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::plan::EvaluationMode;
use partiql_value::Value;

mod common;
mod vm_runner;

fn legacy(query: &str, strict: bool) -> Result<Value, String> {
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = common::parse(query).expect("parse");
    let logical = common::lower(&catalog, &parsed).expect("lower");
    let plan = common::compile(mode, &catalog, logical).map_err(|e| format!("{e:?}"))?;
    let evaluated = common::evaluate(plan, MapBindings::default()).map_err(|e| format!("{e:?}"))?;
    Ok(evaluated.result)
}

fn vm(query: &str, strict: bool) -> Result<Value, String> {
    vm_runner::run_vm(&Value::Null, strict, 1_000, query).result
}

fn both(query: &str, strict: bool) -> [Result<Value, String>; 2] {
    [legacy(query, strict), vm(query, strict)]
}

/// The one aggregate `call` over `rows`, as `SELECT VALUE` gives it, plain and with DISTINCT.
fn queries(name: &str, rows: &str) -> [String; 5] {
    [
        format!("SELECT {name}(v) AS r FROM {rows} AS v"),
        format!("SELECT {name}(DISTINCT v) AS r FROM {rows} AS v"),
        format!("SELECT {name}(v) AS r FROM {rows} AS v GROUP BY 1"),
        format!("SELECT COLL_{name}({rows}) AS r FROM <<0>> AS z"),
        format!("SELECT COLL_{name}(DISTINCT {rows}) AS r FROM <<0>> AS z"),
    ]
}

#[test]
fn a_value_of_the_wrong_type_is_refused() {
    for (name, all_rows) in [
        (
            "SUM",
            ["<<'a'>>", "<<1, 'a'>>", "<<'a', 1>>", "<<1, true, NULL>>"],
        ),
        (
            "AVG",
            ["<<'a'>>", "<<1, 'a'>>", "<<'a', 1>>", "<<1, true, NULL>>"],
        ),
        (
            "ANY",
            ["<<1>>", "<<true, 1>>", "<<1, true>>", "<<true, 'a', NULL>>"],
        ),
        (
            "EVERY",
            ["<<1>>", "<<true, 1>>", "<<1, true>>", "<<true, 'a', NULL>>"],
        ),
    ] {
        for rows in all_rows {
            for query in queries(name, rows) {
                let want = legacy("<<{}>>", false).unwrap();
                assert_eq!(both(&query, false), [Ok(want.clone()), Ok(want)], "{query}");
                for result in both(&query, true) {
                    assert!(result.is_err(), "{query}: {result:?}");
                }
            }
        }
    }
}

#[test]
fn null_and_missing_are_skipped() {
    for strict in [false, true] {
        for (name, rows, want) in [
            ("SUM", "<<1, NULL, 2>>", "3"),
            ("AVG", "<<1, NULL, 2>>", "1.5"),
            ("ANY", "<<false, NULL, true>>", "true"),
            ("EVERY", "<<false, NULL, true>>", "false"),
            ("SUM", "<<NULL>>", "NULL"),
        ] {
            for query in queries(name, rows) {
                let want = legacy(&format!("<<{{'r': {want}}}>>"), false).unwrap();
                assert_eq!(
                    both(&query, strict),
                    [Ok(want.clone()), Ok(want)],
                    "{query}"
                );
            }
        }
    }
}
