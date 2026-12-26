//! An expression that is a GROUP BY key reads the key in every clause after GROUP BY. The keys can be NULL or MISSING, which
//! `=` takes as equal, so these compare the printed values. Every expected value is what PartiQL Kotlin 1.9.0 gives, unless a
//! comment says otherwise.

use itertools::Itertools;
use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::plan::EvaluationMode;
use partiql_value::{bag, tuple, Value};
use vm_runner::run_vm;

#[allow(dead_code)]
mod common;
#[allow(dead_code)]
mod vm_runner;

/// Whether to run in strict mode.
const BOTH: [bool; 2] = [false, true];

/// The results of `query` on partiql-eval and on partiql-vm, printed. The rows of a bag are sorted, as their order is open.
#[track_caller]
fn run(query: &str, strict: bool) -> [String; 2] {
    let vm = run_vm(&Value::Missing, strict, usize::MAX, query).result;
    [
        run_eval(query, strict, MapBindings::default()),
        vm.map_or_else(|_| "error".to_string(), |value| print(&value)),
    ]
}

#[track_caller]
fn run_eval(query: &str, strict: bool, tables: MapBindings<Value>) -> String {
    let mode = if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = common::parse(query).expect("parse");
    let logical = common::lower(&catalog, &parsed).expect("lower");
    let plan = common::compile(mode, &catalog, logical).expect("compile");
    match common::evaluate(plan, tables) {
        Ok(evaluated) => print(&evaluated.result),
        Err(_) => "error".to_string(),
    }
}

/// The message of the `AstTransformError::AmbiguousGroupKey` for `name`.
fn ambiguous(name: &str, candidates: &[&str]) -> String {
    format!(
        "Ambiguous reference `{name}`: it names a GROUP BY key and could be any of {candidates:?}"
    )
}

/// In both modes, `name` in `query` is MISSING on partiql-eval, which prints `expected`, and is ambiguous on partiql-vm.
#[track_caller]
fn assert_ambiguous(query: &str, expected: &str, name: &str, candidates: &[&str]) {
    for strict in BOTH {
        assert_eq!(
            run_eval(query, strict, MapBindings::default()),
            expected,
            "{query}, strict {strict}"
        );
        assert_eq!(
            run_vm(&Value::Missing, strict, usize::MAX, query).result,
            Err(ambiguous(name, candidates)),
            "{query}, strict {strict}"
        );
    }
}

fn print(value: &Value) -> String {
    match value {
        Value::Bag(rows) => {
            let rows = rows.iter().map(|row| format!("{row:?}")).sorted();
            format!("<<{}>>", rows.format(", "))
        }
        value => format!("{value:?}"),
    }
}

#[track_caller]
fn assert_values(modes: &[bool], cases: &[(&str, &str)]) {
    for (query, expected) in cases {
        for &strict in modes {
            assert_eq!(
                run(query, strict),
                [*expected; 2],
                "{query}, strict {strict}"
            );
        }
    }
}

/// The query's clauses after GROUP BY read a key as it is in the group, where MISSING is NULL.
#[test]
fn a_path_that_is_a_group_key_reads_the_key() {
    let rows =
        "[{'k': 1, 'v': 10}, {'k': NULL, 'v': 20}, {'v': 30}, {'k': 2, 'v': NULL}, {'k': 2}, \
                {'k': NULL, 'v': NULL}, {}]";
    let cases = [
        ("SELECT VALUE v.k", "v.k", "<<1, 2, NULL>>"),
        ("SELECT VALUE [v.k]", "v.k", "<<[1], [2], [NULL]>>"),
        ("SELECT VALUE v.k + 1", "v.k", "<<2, 3, NULL>>"),
        ("SELECT VALUE v.k + 1", "v.k + 1", "<<2, 3, NULL>>"),
        ("SELECT VALUE v.k + 1 + 1", "v.k + 1", "<<3, 4, NULL>>"),
        (
            "SELECT VALUE v.k + v.v",
            "v.k, v.v",
            "<<11, NULL, NULL, NULL, NULL>>",
        ),
        ("SELECT VALUE v.k", "v.k AS v", "<<1, 2, NULL>>"),
        ("SELECT VALUE COUNT(*)", "v.k HAVING v.k IS MISSING", "<<>>"),
        ("SELECT VALUE COUNT(*)", "v.k HAVING v.k IS NULL", "<<4>>"),
        ("SELECT VALUE COUNT(*)", "v.k HAVING v.k = 1", "<<1>>"),
        (
            "SELECT VALUE COUNT(*)",
            "v.k HAVING v.k + 1 > 1",
            "<<1, 2>>",
        ),
        (
            "SELECT VALUE COUNT(*)",
            "v.k HAVING SUM(v.k) IS NULL",
            "<<4>>",
        ),
        (
            "SELECT VALUE v.k",
            "v.k + 1, v.k HAVING v.k + 1 = 2",
            "<<1>>",
        ),
        ("SELECT VALUE COUNT(*)", "v.k ORDER BY v.k", "[1, 2, 4]"),
        (
            "SELECT VALUE COUNT(*)",
            "v.k ORDER BY v.k DESC",
            "[4, 2, 1]",
        ),
        (
            "SELECT VALUE COUNT(*)",
            "v.k ORDER BY v.k + 1 DESC",
            "[4, 2, 1]",
        ),
        (
            "SELECT VALUE COUNT(*)",
            "v.k AS x ORDER BY v.k",
            "[1, 2, 4]",
        ),
        // The key `v.k` is NULL where it was MISSING, and the second key reads the first
        (
            "SELECT VALUE v.k IS MISSING",
            "v.k, v.k IS MISSING",
            "<<false, false, false, false>>",
        ),
        (
            "SELECT VALUE v.k IS MISSING",
            "v.k IS MISSING, v.k",
            "<<false, false, false, false>>",
        ),
        (
            "SELECT VALUE v.k IS MISSING",
            "v.k IS MISSING",
            "<<false, true>>",
        ),
        // As in SELECT, a key with an alias is a key (spec section 11.2.1). PartiQL Kotlin finds no such group
        ("SELECT VALUE x", "v.k AS x HAVING v.k = 2", "<<2>>"),
    ];
    for (select, keys, expected) in cases {
        let query = format!("{select} FROM {rows} AS v GROUP BY {keys}");
        assert_values(&[false], &[(&query, expected)]);
        assert_values(&[true], &[(&query, "error")]);
    }
    // Each path has a value, so strict mode gives no error
    let rows = "[{'k': 1, 's': {'a': 3}}, {'k': NULL, 's': {'a': 4}}]";
    let cases = [
        ("SELECT VALUE v.k + 1", "v.k", "<<2, NULL>>"),
        ("SELECT VALUE COUNT(*)", "v.k HAVING v.k IS NULL", "<<1>>"),
        ("SELECT VALUE v.s.a", "v.s.a HAVING v.s.a = 3", "<<3>>"),
        ("SELECT VALUE v.k", "v.k ORDER BY v.k DESC", "[NULL, 1]"),
        ("SELECT VALUE (v.s).a", "v.s", "<<3, 4>>"),
    ];
    for (select, keys, expected) in cases {
        let query = format!("{select} FROM {rows} AS v GROUP BY {keys}");
        assert_values(&BOTH, &[(&query, expected)]);
    }
}

/// Each key is a value of its own, whatever the name of its column (SQL:2023, 7.13). PartiQL Kotlin finds no key by a name that
/// two of them have, and gives MISSING. SQL has the values.
#[test]
fn keys_with_one_name() {
    let from =
        "FROM [{'a': 1, 'A': 5, 'b': {'a': 7}}] AS t, [{'a': 2, 'c': 3}] AS u, [{'a': 4}] AS v";
    let cases = [
        ("SELECT VALUE [t.a, u.a]", "t.a, u.a", "<<[1, 2]>>"),
        ("SELECT VALUE [u.a, t.a]", "t.a, u.a", "<<[2, 1]>>"),
        ("SELECT VALUE [t.a, u.a, v.a]", "t.a, u.a, v.a", "<<[1, 2, 4]>>"),
        ("SELECT VALUE [t.a, t.b.a]", "t.a, t.b.a", "<<[1, 7]>>"),
        ("SELECT VALUE [t.\"a\", t.\"A\"]", "t.\"a\", t.\"A\"", "<<[1, 5]>>"),
        ("SELECT VALUE [t.a, u.a]", "t.a AS k, u.a AS k", "<<[1, 2]>>"),
        ("SELECT VALUE [t.a, u.c]", "t.a, u.c AS a", "<<[1, 3]>>"),
        ("SELECT VALUE [t.a, u.c]", "u.c AS a, t.a", "<<[1, 3]>>"),
        ("SELECT VALUE [t.a, t.b.a]", "t.a AS t, t.b.a AS t", "<<[1, 7]>>"),
        ("SELECT VALUE t.a + u.a", "t.a, u.a", "<<3>>"),
        ("SELECT VALUE [t.a, SUM(t.a), u.a]", "t.a, u.a", "<<[1, 1, 2]>>"),
        ("SELECT t.a, u.a, SUM(u.c) AS a", "t.a, u.a", "<<{ 'a': 1, 'a': 2, 'a': 3 }>>"),
        ("SELECT VALUE [t.a, u.a]", "t.a, u.a HAVING t.a = 1 AND u.a = 2", "<<[1, 2]>>"),
        ("SELECT VALUE [t.a, u.a]", "t.a, u.a HAVING t.a = 2", "<<>>"),
        ("SELECT VALUE [t.a, _1, u.a]", "t.a, u.a, t.a + 1", "<<[1, 2, 2]>>"),
        (
            "SELECT VALUE (SELECT VALUE [t.a, u.a, x] FROM [9] AS x)",
            "t.a, u.a",
            "<<<<[1, 2, 9]>>>>",
        ),
        (
            "SELECT VALUE (SELECT VALUE (SELECT VALUE [t.a, u.a, x, a] FROM [8] AS a) FROM [9] AS x)",
            "t.a, u.a",
            "<<<<<<[1, 2, 9, 8]>>>>>>",
        ),
        ("SELECT VALUE [t.a, u.a]", "t.a, u.a GROUP AS a", "<<[1, 2]>>"),
        ("SELECT VALUE COUNT(*)", "t.a, t.a", "<<1>>"),
        ("SELECT VALUE a", "t.a, t.a", "<<1>>"),
    ];
    for (select, keys, expected) in cases {
        assert_values(
            &BOTH,
            &[(&format!("{select} {from} GROUP BY {keys}"), expected)],
        );
    }
    let from =
        "FROM [{'a': 1}, {'a': 2}] AS t, [{'a': 3}, {'a': 4}, {'a': 4}] AS u GROUP BY t.a, u.a";
    let cases = [
        (
            "ORDER BY t.a DESC, u.a",
            "[[2, 3, 1], [2, 4, 2], [1, 3, 1], [1, 4, 2]]",
        ),
        (
            "ORDER BY u.a, t.a",
            "[[1, 3, 1], [2, 3, 1], [1, 4, 2], [2, 4, 2]]",
        ),
        ("HAVING COUNT(*) > t.a ORDER BY t.a", "[[1, 4, 2]]"),
    ];
    for (clauses, expected) in cases {
        let query = format!("SELECT VALUE [t.a, u.a, COUNT(*)] {from} {clauses}");
        assert_values(&BOTH, &[(&query, expected)]);
    }
}

/// `a` is none of the keys that have the name `a`, as in PartiQL Kotlin. SQL refuses it. In strict mode, partiql-eval gives
/// MISSING too, as for each name that nothing has.
#[test]
fn a_name_of_several_keys() {
    let from = "FROM [{'a': 1, 'b': {'c': 3}}] AS t, [{'a': 2}] AS u";
    let cases = [
        (
            "SELECT VALUE a",
            "t.a, u.a",
            "<<MISSING>>",
            "a",
            &["t.a", "u.a"][..],
        ),
        (
            "SELECT VALUE @a",
            "t.a, u.a",
            "<<MISSING>>",
            "a",
            &["t.a", "u.a"],
        ),
        (
            "SELECT VALUE a",
            "t.a, u.a GROUP AS a",
            "<<MISSING>>",
            "a",
            &["t.a", "u.a", "GROUP AS a"],
        ),
        (
            "SELECT VALUE k",
            "t.a AS k, u.a AS K",
            "<<MISSING>>",
            "k",
            &["t.a AS k", "u.a AS K"],
        ),
        (
            "SELECT VALUE COUNT(*)",
            "t.a, u.a HAVING a = 2",
            "<<>>",
            "a",
            &["t.a", "u.a"],
        ),
    ];
    for (select, keys, expected, name, candidates) in cases {
        let query = format!("{select} {from} GROUP BY {keys}");
        assert_ambiguous(&query, expected, name, candidates);
    }
    // A path into MISSING and a FROM over it are errors in strict mode
    let cases = [
        (
            "SELECT VALUE a.c",
            "t.b AS a, u.a",
            "<<MISSING>>",
            &["t.b AS a", "u.a"],
        ),
        (
            "SELECT VALUE (SELECT VALUE x FROM a AS x)",
            "t.a, u.a",
            "<<<<MISSING>>>>",
            &["t.a", "u.a"],
        ),
    ];
    for (select, keys, expected, candidates) in cases {
        let query = format!("{select} {from} GROUP BY {keys}");
        for (strict, expected) in [(false, expected), (true, "error")] {
            assert_eq!(
                run_eval(&query, strict, MapBindings::default()),
                expected,
                "{query}"
            );
            let vm = run_vm(&Value::Missing, strict, usize::MAX, &query).result;
            assert_eq!(vm, Err(ambiguous("a", candidates)), "{query}");
        }
    }
    // A name in quotes has one key, and so has `a` where it is a column that is a key
    let cases = [
        (
            "SELECT VALUE [\"k\", \"K\"]",
            "t.a AS k, u.a AS K",
            "<<[1, 2]>>",
        ),
        ("SELECT VALUE a", "t.a AS k, u.a", "<<2>>"),
    ];
    for (select, keys, expected) in cases {
        assert_values(
            &BOTH,
            &[(&format!("{select} {from} GROUP BY {keys}"), expected)],
        );
    }
    let query = "SELECT VALUE a FROM [{'a': 1, 'b': 2}] AS t GROUP BY t.a, t.b AS a";
    assert_values(&BOTH, &[(query, "<<1>>")]);
    let query = "SELECT VALUE (SELECT VALUE a FROM [{'a': 5}] AS x) FROM [{'a': 1, 'b': 2}] AS t \
                 GROUP BY t.a AS a, t.b AS a";
    assert_values(&BOTH, &[(query, "<<<<5>>>>")]);
}

/// The name of a key and of the `GROUP AS` is neither of them, as in PartiQL Kotlin.
#[test]
fn a_key_with_the_name_of_the_group_as() {
    let from = "FROM [{'k': 1}] AS t GROUP BY";
    let query = format!("SELECT VALUE g {from} t.k AS g GROUP AS g");
    assert_ambiguous(&query, "<<MISSING>>", "g", &["t.k AS g", "GROUP AS g"]);
    let query = format!("SELECT VALUE g {from} t.k AS G GROUP AS g");
    assert_ambiguous(&query, "<<MISSING>>", "g", &["t.k AS G", "GROUP AS g"]);
    let query = format!("SELECT VALUE COLL_COUNT(g) {from} t.k AS g GROUP AS g");
    for strict in BOTH {
        let vm = run_vm(&Value::Missing, strict, usize::MAX, &query).result;
        assert_eq!(vm, Err(ambiguous("g", &["t.k AS g", "GROUP AS g"])));
    }
    let query = format!("SELECT VALUE [t.k, COUNT(*)] {from} t.k AS g GROUP AS g");
    assert_values(&BOTH, &[(&query, "<<[1, 1]>>")]);
    let query =
        format!("SELECT VALUE [t.k, \"G\", COLL_COUNT(\"g\")] {from} t.k AS \"G\" GROUP AS \"g\"");
    assert_values(&BOTH, &[(&query, "<<[1, 1, 1]>>")]);
}

/// A name of several keys is no table either. After FROM a table comes before a key.
#[test]
fn a_table_with_the_name_of_several_keys() {
    let table: Value = bag![tuple![("h", 9)]].into();
    let from = "FROM [{'g': 1}] AS t, [{'g': 2}] AS u GROUP BY t.g, u.g";
    for strict in BOTH {
        let run = |query: &str| {
            let mut tables = MapBindings::default();
            tables.insert("g", table.clone());
            let vm = run_vm(&table, strict, usize::MAX, query).result;
            (run_eval(query, strict, tables), vm)
        };
        let (eval, vm) = run(&format!("SELECT VALUE g {from}"));
        assert_eq!(eval, "<<MISSING>>", "strict {strict}");
        assert_eq!(vm, Err(ambiguous("g", &["t.g", "u.g"])), "strict {strict}");
        let (eval, vm) = run(&format!(
            "SELECT VALUE (SELECT VALUE x.h FROM g AS x) {from}"
        ));
        assert_eq!(eval, "<<<<9>>>>", "strict {strict}");
        assert_eq!(vm.map(|v| print(&v)), Ok(eval), "strict {strict}");
    }
}

/// Two keys are one only if they are the same column or expression.
#[test]
fn repeated_keys() {
    let from = "FROM [{'a': 1, 'b': 2}] AS t, [{'c': 3}] AS u GROUP BY";
    let cases = [
        (
            "SELECT VALUE [a, \"a\", \"A\"]",
            "t.a, t.A",
            "<<[1, 1, 1]>>",
        ),
        ("SELECT VALUE a", "t.a, t.A, T.a", "<<1>>"),
        ("SELECT VALUE k", "t.a + 1 AS k, t.a + 1 AS K", "<<2>>"),
        (
            "SELECT VALUE [t.a, t.b]",
            "t.a, t.b AS a, t.b AS a",
            "<<[1, 2]>>",
        ),
        ("SELECT t.a + 1 AS x", "x, x HAVING x = 2", "<<{ 'x': 2 }>>"),
    ];
    for (select, keys, expected) in cases {
        assert_values(&BOTH, &[(&format!("{select} {from} {keys}"), expected)]);
    }
    // The aliases `x` and `y` are no columns
    let select = "SELECT t.a AS x, t.b AS y, k FROM [{'a': 1, 'b': 2}] AS t";
    let query = format!("{select}, [{{'c': 3}}] AS u GROUP BY x AS k, y AS k");
    assert_eq!(run(&query, false), ["<<{}>>", "error"]);
    let query = format!("{select} GROUP BY x AS k, y AS k");
    assert_eq!(run(&query, false), ["<<{}>>", "error"]);
    let vm = run_vm(&Value::Missing, false, usize::MAX, &query).result;
    assert_eq!(vm, Err(ambiguous("k", &["x AS k", "y AS k"])));
}

/// The name that the planner gives to a key is none that a query can read. partiql-vm has no `SELECT *` after GROUP BY.
#[test]
fn the_row_name_of_a_key_is_hidden() {
    let from = "FROM [{'a': 1}] AS t, [{'a': 2}] AS u GROUP BY";
    let cases = [
        ("SELECT *", "t.a, u.a", "<<{ '_1': 1, '_1': 2 }>>"),
        ("SELECT *", "t.a, u.a, u.a", "<<{ '_1': 1, '_1': 2 }>>"),
        ("SELECT *", "t.a, t.a", "<<{ '_1': 1 }>>"),
        (
            "SELECT VALUE [_1, _2, _3]",
            "t.a, u.a",
            "<<[MISSING, MISSING, MISSING]>>",
        ),
    ];
    for (select, keys, expected) in cases {
        for strict in BOTH {
            let query = format!("{select} {from} {keys}");
            assert_eq!(run(&query, strict), [expected, "error"], "{query}");
        }
    }
    let query = format!("SELECT VALUE (SELECT * FROM [3]) {from} t.a, u.a");
    assert_values(&BOTH, &[(&query, "<<3>>")]);
    let query = format!("SELECT * FROM (SELECT t.a, u.a {from} t.a, u.a), [3]");
    for strict in BOTH {
        let [eval, vm] = run(&query, strict);
        assert_eq!(eval, "<<{ '_1': 3, 'a': 1, 'a': 2 }>>");
        assert_eq!(vm, "<<{ 'a': 1, 'a': 2, '_1': 3 }>>");
    }
}

/// A column that is no key is not in the group, also if a key has its name. SQL refuses it.
#[test]
fn a_key_is_not_a_column_with_its_name() {
    let from = "FROM [{'a': 1, 'b': 5}] AS t, [{'b': 7}] AS u";
    for keys in ["t.a, u.b", "t.a AS b"] {
        let query = format!("SELECT VALUE t.b {from} GROUP BY {keys}");
        assert_eq!(run(&query, false), ["<<MISSING>>", "error"], "{query}");
        assert_eq!(run(&query, true), ["error", "error"], "{query}");
    }
}
