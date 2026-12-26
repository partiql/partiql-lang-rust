//! The names of a query on both engines: the case rule of an attribute name in a path, and what an alias hides. An unquoted name (`t.id`) matches any case. A quoted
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
fn run(query: &str, strict: bool) -> [Result<Value, String>; 2] {
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = common::parse(query).expect("parse");
    let logical = common::lower(&catalog, &parsed).expect("lower");
    let plan = common::compile(mode, &catalog, logical).expect("compile");
    let mut bindings = MapBindings::default();
    bindings.insert("g", rows());
    let legacy = common::evaluate(plan, bindings)
        .map(|evaluated| evaluated.result)
        .map_err(|e| format!("{e:?}"));
    let vm = vm_runner::run_vm(&rows(), strict, 1_000, query).result;
    [legacy, vm]
}

/// `query` gives `expected` on both engines. In strict mode it is an error when the result holds MISSING, which here
/// comes only from a step that finds no value.
#[track_caller]
fn check(query: &str, expected: Value) {
    let absent = format!("{expected:?}").contains("MISSING");
    check_steps(query, expected, absent);
}

/// `query` gives `expected` on both engines, and is an error in strict mode when a step in it is `absent`, that is,
/// finds no value.
#[track_caller]
fn check_steps(query: &str, expected: Value, absent: bool) {
    for strict in [false, true] {
        for (engine, result) in ["partiql-eval", "partiql-vm"]
            .iter()
            .zip(run(query, strict))
        {
            match strict && absent {
                true => assert!(result.is_err(), "{engine}, strict: {query}: {result:?}"),
                false => assert_eq!(
                    result,
                    Ok(expected.clone()),
                    "{engine}, strict {strict}: {query}"
                ),
            }
        }
    }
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
    check_steps(
        "SELECT t.\"ID\" AS a, t.id AS b FROM g AS t ORDER BY t.\"id\"",
        list![tuple![("a", 3), ("b", 2)], tuple![("b", 1)]].into(),
        true,
    );
    check_steps(
        "SELECT VALUE x.id FROM g AS x, g AS y WHERE x.\"id\" = y.\"id\"",
        bag![2].into(),
        true,
    );
}

/// `e` over one row with a tuple `t`, a list `l`, an untyped row `d`, and variables `v` and `i`.
fn over_row(e: &str) -> String {
    format!(
        "SELECT VALUE [{e}] FROM <<{{'Id': 1, 'v': 7}}>> AS t, <<[10, 20]>> AS l, <<'Id'>> AS v, <<1>> AS i, \
         <<{{'k': 'Id', 'i': 1}}>> AS d"
    )
}

// partiql-lang-kotlin 1.9.0 gives each of these results. The form of the key decides, not its value: see "Tuple
// navigation with array notation" in the specification.
#[test]
fn a_cast_to_string_in_brackets_names_an_attribute() {
    for (e, want) in [
        ("t[CAST('Id' AS STRING)]", 1.into()),
        ("t[CAST('I' || 'd' AS STRING)]", 1.into()),
        ("t[CAST(v AS STRING)]", 1.into()),
        ("t[CAST(d.k AS STRING)]", 1.into()),
        ("t[CAST(NULL AS STRING)]", Value::Null),
        ("t[CAST('id' AS STRING)]", Value::Missing),
        ("t[CAST(1 AS STRING)]", Value::Missing),
        ("t[CAST(MISSING AS STRING)]", Value::Missing),
        ("l[CAST(1 AS STRING)]", Value::Missing),
        ("l[CAST(NULL AS STRING)]", Value::Missing),
        // Not a literal and not a CAST to STRING, so a position
        ("t['I' || 'd']", Value::Missing),
        ("t[`\"Id\"`]", Value::Missing),
        ("MISSING[CAST('Id' AS STRING)]", Value::Missing),
        ("t[d.k]", Value::Missing),
        ("t[CAST('Id' AS CHAR(2))]", Value::Missing),
    ] {
        check(&over_row(e), bag![list![want]].into());
    }
    // The literal NULL is no struct
    for e in ["NULL[CAST('Id' AS STRING)]", "NULL['Id']"] {
        check_steps(&over_row(e), bag![list![Value::Missing]].into(), false);
    }
}

#[test]
fn a_variable_in_brackets_is_a_position() {
    for (e, want) in [
        ("l[i]", 20.into()),
        ("l[d.i]", 20.into()),
        ("l[v]", Value::Missing),
        ("t[i]", Value::Missing),
        // Not the attribute `v`
        ("t[v]", Value::Missing),
    ] {
        check(&over_row(e), bag![list![want]].into());
    }
    check(
        "SELECT VALUE x[i] FROM [[5, 6], [7, 8]] AS x AT i",
        bag![5, 8].into(),
    );
    // The name of an attribute and of no variable
    check(
        "SELECT VALUE t[v] FROM <<{'v': 7}>> AS t",
        bag![Value::Missing].into(),
    );
    // It names no column
    check(
        "SELECT l[i] FROM <<[10, 20]>> AS l, <<1>> AS i",
        bag![tuple![("_1", 20)]].into(),
    );
}

/// `FROM g AS o` binds `o` alone. In a query inside `FROM g`, `g` is the row of the outer one.
#[test]
fn an_alias_hides_the_table_name_from_an_inner_query() {
    let xs = |a: i64, b: i64| bag![tuple![("x", a)], tuple![("x", b)]];
    check("SELECT VALUE g.id FROM g", bag![1, 2].into());
    for (query, expected) in [
        (
            "SELECT (SELECT o.id FROM g AS o WHERE o.id <> g.id) AS x FROM g",
            xs(2, 1),
        ),
        // Any case, and quoted
        (
            "SELECT (SELECT o.id FROM G AS o WHERE o.id <> \"g\".id) AS x FROM g",
            xs(2, 1),
        ),
        (
            "SELECT (SELECT \"O\".id FROM \"g\" AS \"O\" WHERE \"O\".id <> G.id) AS x FROM g",
            xs(2, 1),
        ),
        // The outer binding has the table's name, but another source
        (
            "SELECT (SELECT o.id FROM g AS o WHERE o.id = g.id) AS x FROM <<{'id': 2}, {'id': 1}>> AS g",
            xs(2, 1),
        ),
        // Three levels deep
        (
            "SELECT (SELECT (SELECT p.id FROM g AS p WHERE p.id <> g.id) AS y FROM g AS o WHERE o.id = g.id) AS x FROM g",
            xs(2, 1),
        ),
        (
            "SELECT g.id AS k FROM g WHERE EXISTS (SELECT 1 FROM g AS o WHERE o.id > g.id)",
            bag![tuple![("k", 1)]],
        ),
        (
            "SELECT VALUE g.id FROM g WHERE g.id IN (SELECT VALUE o.id + 1 FROM g AS o WHERE o.id < g.id)",
            bag![2],
        ),
        (
            "SELECT (SELECT COUNT(*) AS c FROM g AS o WHERE o.id >= g.id) AS x FROM g",
            xs(2, 1),
        ),
        (
            "SELECT (SELECT o.s FROM g AS o WHERE o.s.key <> g.s.key) AS x FROM g",
            bag![
                tuple![("x", tuple![("key", "y")])],
                tuple![("x", tuple![("Key", "x")])]
            ],
        ),
        // In a join, on either side
        (
            "SELECT (SELECT o.id FROM g AS o, <<2, 1>> AS w WHERE o.id = w AND o.id <> g.id) AS x FROM g",
            xs(2, 1),
        ),
        (
            "SELECT (SELECT o.id FROM <<2, 1>> AS w JOIN g AS o ON o.id = w AND o.id <> g.id) AS x FROM g",
            xs(2, 1),
        ),
        // In the keys of GROUP BY and of ORDER BY
        (
            "SELECT (SELECT k FROM g AS o GROUP BY g.id AS k) AS x FROM g",
            xs(1, 2),
        ),
        (
            "SELECT (SELECT o.id FROM g AS o ORDER BY o.id * (3 - 2 * g.id) LIMIT 1) AS x FROM g",
            xs(1, 2),
        ),
    ] {
        check_steps(query, expected.into(), false);
    }
}

/// `FROM g` in a query inside another reads the table, though the outer query binds `g`. `@g`, and a name that is no
/// table, read the outer query's.
#[test]
fn from_reads_a_table_before_a_variable_of_an_outer_query() {
    for (query, expected) in [
        (
            "SELECT (SELECT COUNT(*) AS c FROM g) AS x FROM <<[7]>> AS g",
            2,
        ),
        (
            "SELECT (SELECT COUNT(*) AS c FROM @g) AS x FROM <<[7]>> AS g",
            1,
        ),
        (
            "SELECT (SELECT COUNT(*) AS c FROM r) AS x FROM <<[7]>> AS r",
            1,
        ),
        (
            "SELECT (SELECT COUNT(*) AS c FROM r.a) AS x FROM <<{'a': [7]}>> AS r",
            1,
        ),
    ] {
        check(query, bag![tuple![("x", expected)]].into());
    }
}

/// In the query that aliases it, a table's name is the table, whose rows are not one row.
#[test]
fn an_alias_hides_the_table_name_from_its_own_query() {
    let missing = || Value::Missing;
    for name in ["g", "G", "\"g\""] {
        check(
            &format!("SELECT VALUE {name}.id FROM g AS o"),
            bag![missing(), missing()].into(),
        );
        check(
            &format!("SELECT VALUE {name}.id FROM g AS o, <<1>> AS w"),
            bag![missing(), missing()].into(),
        );
    }
    check("SELECT VALUE g FROM g AS o", bag![rows(), rows()].into());
    // Another binding may take the name
    check(
        "SELECT VALUE g.k FROM g AS o, <<{'k': 5}>> AS g",
        bag![5, 5].into(),
    );
    check(
        "SELECT VALUE g.k FROM <<{'k': 5}>> AS g, g AS o",
        bag![5, 5].into(),
    );
}

/// A name that is a FROM variable reads it before an attribute of another FROM item, also when they
/// differ in case.
#[test]
fn a_variable_in_any_case_comes_before_an_attribute_of_another() {
    for (name, attribute, alias) in [("t", "t", "T"), ("T", "t", "t"), ("\"T\"", "T", "T")] {
        let s = format!("<< {{'{attribute}': 1}} >> AS s");
        let v = format!("<< 2 >> AS {alias}");
        for from in [format!("{s}, {v}"), format!("{v}, {s}")] {
            check(&format!("SELECT VALUE {name} FROM {from}"), bag![2].into());
        }
    }
    // By the attribute, `i` would be 2 and then 1.
    let from = "FROM << {'t': 1, 'i': 1}, {'t': 3, 'i': 2} >> AS s, << 2 >> AS T";
    check(
        &format!("SELECT VALUE s.i {from} ORDER BY t DESC, s.i"),
        list![1, 2].into(),
    );
}

/// Each of two aliases that differ only in case is bound for a subquery.
#[test]
fn a_subquery_reads_each_of_two_aliases_that_differ_in_case() {
    let from = "FROM << 2 >> AS \"T\", << 3 >> AS \"t\"";
    check(
        &format!("SELECT VALUE [(SELECT VALUE \"T\" + o FROM << 10 >> AS o), (SELECT VALUE \"t\" + o FROM << 10 >> AS o)] {from}"),
        bag![list![bag![12], bag![13]]].into(),
    );
}

/// A subquery reads the variables around it that it names, also through a subquery inside it, and an
/// inner variable hides an outer one, also when it is MISSING.
#[test]
fn a_subquery_reads_only_the_names_it_needs() {
    let from = "FROM << {'k': 1, 'n': 5} >> AS t, << 2 >> AS u, << 3 >> AS v";
    for (subquery, expected) in [
        (
            "SELECT VALUE [t, t.k, u, u] FROM << 0 >> AS o",
            list![tuple![("k", 1), ("n", 5)], 1, 2, 2],
        ),
        (
            "SELECT VALUE [t.n, (SELECT VALUE [T, v] FROM << 0 >> AS o)] FROM << 0 >> AS o",
            list![5, bag![list![tuple![("k", 1), ("n", 5)], 3]]],
        ),
        (
            "SELECT VALUE [(SELECT VALUE u FROM << 0 >> AS o), v] FROM << 7 >> AS u",
            list![bag![7], 3],
        ),
        ("SELECT * FROM << {'q': 1} >> AS o", list![]),
    ] {
        let row = match expected.is_empty() {
            true => Value::from(tuple![("q", 1)]),
            false => expected.into(),
        };
        let from = format!("SELECT VALUE [(SELECT VALUE s FROM ({subquery}) AS s)] {from}");
        check(&from, bag![list![bag![row]]].into());
    }
    // Names that a subquery reads for its `*`, for a bare attribute, or in a subquery inside it
    for subquery in [
        "SELECT * FROM << T.r >> AS o",
        "SELECT * FROM T.l AS o",
        "SELECT k FROM << T.r >> AS o",
        "SELECT (SELECT * FROM T.l AS p) AS k FROM << {} >> AS o",
    ] {
        let t = "<< {'k': 1, 'r': {'k': 1}, 'l': [{'k': 1}]} >> AS t";
        let query = format!("SELECT VALUE ({subquery}) FROM {t}");
        check(&query, bag![1].into());
    }
    check_steps(
        "SELECT VALUE (SELECT VALUE (SELECT VALUE [u IS MISSING, v] FROM << 0 >> AS o) FROM << {} >> AS r, << r.none >> AS u) FROM << 2 >> AS u, << 3 >> AS v",
        bag![bag![bag![list![true, 3]]]].into(),
        true,
    );
}
