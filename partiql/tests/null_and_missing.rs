//! Where the evaluator gives NULL or MISSING, and where the two are one value. `=` and the conformance tests take them as
//! equal, so these compare the printed values. Every expected value is what PartiQL Kotlin 1.9.0 gives, unless a comment
//! says otherwise.

use itertools::Itertools;
use partiql_eval::plan::EvaluationMode;
use partiql_value::Value;

#[allow(dead_code)]
mod common;
mod vm_runner;
use common::TestError;
use vm_runner::{error_of_run, run_vm};

/// Whether to run in strict mode.
const BOTH: [bool; 2] = [false, true];

/// `value`, printed. The rows of a bag are sorted, as their order is open.
fn print(value: Value) -> String {
    match value {
        Value::Bag(rows) => {
            let rows = rows.iter().map(|row| format!("{row:?}")).sorted();
            format!("<<{}>>", rows.format(", "))
        }
        value => format!("{value:?}"),
    }
}

/// The result of `query` on partiql-eval, printed.
#[track_caller]
fn eval(query: &str, strict: bool) -> String {
    let mode = if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    };
    match common::eval_query(query, mode).map(|evaluated| evaluated.result) {
        Ok(value) => print(value),
        Err(TestError::Eval(_)) => "error".to_string(),
        Err(err) => panic!("{query}: {err}"),
    }
}

#[track_caller]
fn assert_values(modes: &[bool], cases: &[(&str, &str)]) {
    for (query, expected) in cases {
        for &strict in modes {
            assert_eq!(eval(query, strict), *expected, "{query}, strict {strict}");
        }
    }
}

/// A query, and its printed result in permissive and in strict mode.
type Case<'a> = (&'a str, &'a str, &'a str);

/// The same result in both modes.
const fn same<'a>(query: &'a str, value: &'a str) -> Case<'a> {
    (query, value, value)
}

/// A step that finds no value or a value of a wrong type: MISSING, and an error in strict mode.
const fn fails(query: &str) -> Case<'_> {
    (query, "MISSING", "error")
}

/// Checks each case on partiql-eval and on partiql-vm.
#[track_caller]
fn assert_engines(cases: &[Case<'_>]) {
    for &(query, permissive, strict) in cases {
        assert_values(&[false], &[(query, permissive)]);
        assert_values(&[true], &[(query, strict)]);
        for (is_strict, expected) in [(false, permissive), (true, strict)] {
            let vm = run_vm(&Value::Missing, is_strict, usize::MAX, query).result;
            let vm = vm.map_or_else(|_| error_of_run(is_strict, query), print);
            assert_eq!(vm, expected, "partiql-vm: {query}, strict {is_strict}");
        }
    }
}

/// [`assert_engines`] for an expression over one row `t` that has each kind of value.
#[track_caller]
fn assert_engines_over_row(cases: &[Case<'_>]) {
    let row = "{'n': NULL, 'i': 1, 's': 'a', 'l': [1, 2], 'st': {'a': 1}}";
    let of_row = |value: &str| match value {
        "error" => value.to_string(),
        value => format!("<<{value}>>"),
    };
    for (expr, permissive, strict) in cases {
        let query = format!("SELECT VALUE {expr} FROM <<{row}>> AS t");
        assert_engines(&[(&query, &of_row(permissive), &of_row(strict))]);
    }
}

#[test]
fn distinct_keeps_the_first_of_null_and_missing() {
    let distinct = [
        ("<<NULL, MISSING>>", "<<NULL>>"),
        ("<<MISSING, NULL>>", "<<MISSING>>"),
        ("<<[NULL], [MISSING]>>", "<<[NULL]>>"),
        ("[[MISSING], [NULL]]", "<<[MISSING]>>"),
        ("<<[], [NULL], [MISSING]>>", "<<[NULL], []>>"),
        ("<<<<1, NULL>>, <<MISSING, 1>>>>", "<<<<1, NULL>>>>"),
        ("<<{'a': [NULL]}, {'a': [MISSING]}>>", "<<{ 'a': [NULL] }>>"),
        // An attribute that is MISSING is absent
        (
            "<<{'a': NULL}, {'a': MISSING}, {}>>",
            "<<{ 'a': NULL }, {}>>",
        ),
    ];
    for (rows, expected) in distinct {
        let select = format!("SELECT DISTINCT VALUE v FROM {rows} AS v");
        assert_values(&BOTH, &[(&select, expected)]);
    }
    assert_values(
        &BOTH,
        &[
            // A column that is MISSING is an absent attribute
            (
                "SELECT DISTINCT v[0] AS a, v[1] AS b FROM [[NULL, MISSING], [MISSING, NULL], [NULL, MISSING]] AS v",
                "<<{ 'a': NULL }, { 'b': NULL }>>",
            ),
            (
                "SELECT DISTINCT VALUE [v] FROM <<NULL, MISSING>> AS v",
                "<<[NULL]>>",
            ),
            (
                "SELECT VALUE COUNT(DISTINCT v) FROM <<[NULL], [MISSING], [1]>> AS v",
                "<<2>>",
            ),
            (
                "SELECT VALUE COUNT(DISTINCT v) FROM <<NULL, MISSING, 1>> AS v",
                "<<1>>",
            ),
            (
                "SELECT VALUE COUNT(DISTINCT v) FROM <<{'a': NULL}, {'a': MISSING}, {}>> AS v",
                "<<2>>",
            ),
            ("COLL_COUNT(DISTINCT [[NULL], [MISSING]])", "1"),
        ],
    );
}

#[test]
fn set_operators_take_null_and_missing_as_one() {
    assert_values(
        &BOTH,
        &[
            // UNION keeps the first
            ("<<NULL>> OUTER UNION <<MISSING>>", "<<NULL>>"),
            ("<<MISSING>> OUTER UNION <<NULL>>", "<<MISSING>>"),
            ("<<[NULL]>> OUTER UNION <<[MISSING]>>", "<<[NULL]>>"),
            ("<<[MISSING]>> OUTER UNION <<[NULL]>>", "<<[MISSING]>>"),
            (
                "<<[NULL]>> OUTER UNION ALL <<[MISSING]>>",
                "<<[MISSING], [NULL]>>",
            ),
            (
                "<<{'a': NULL}>> OUTER UNION <<{'a': MISSING}, {}>>",
                "<<{ 'a': NULL }, {}>>",
            ),
            // INTERSECT keeps the right side's
            ("<<[NULL]>> OUTER INTERSECT <<[MISSING]>>", "<<[MISSING]>>"),
            ("<<[MISSING]>> OUTER INTERSECT <<[NULL]>>", "<<[NULL]>>"),
            (
                "<<[NULL]>> OUTER INTERSECT <<[NULL], [MISSING]>>",
                "<<[NULL]>>",
            ),
            (
                "<<[NULL], [NULL]>> OUTER INTERSECT ALL <<[MISSING], [MISSING], [NULL]>>",
                "<<[MISSING], [MISSING]>>",
            ),
            (
                "<<{'a': NULL}, {'a': MISSING}>> OUTER INTERSECT <<{}>>",
                "<<{}>>",
            ),
            ("<<MISSING>> OUTER INTERSECT <<NULL>>", "<<NULL>>"),
            ("<<NULL>> OUTER EXCEPT <<MISSING>>", "<<>>"),
            ("<<MISSING>> OUTER EXCEPT <<NULL>>", "<<>>"),
            ("<<[NULL]>> OUTER EXCEPT <<[MISSING]>>", "<<>>"),
            (
                "<<[NULL], [MISSING], [1]>> OUTER EXCEPT <<[MISSING]>>",
                "<<[1]>>",
            ),
            (
                "<<[NULL], [MISSING], [1]>> OUTER EXCEPT ALL <<[MISSING]>>",
                "<<[1], [MISSING]>>",
            ),
            (
                "<<{'a': NULL}, {'a': MISSING}>> OUTER EXCEPT <<{}>>",
                "<<{ 'a': NULL }>>",
            ),
            // PartiQL Kotlin gives NULL for a row of these that is itself MISSING, as its result has no MISSING row
            ("<<NULL>> OUTER INTERSECT <<MISSING>>", "<<MISSING>>"),
            ("<<MISSING>> OUTER EXCEPT <<1>>", "<<MISSING>>"),
            ("<<NULL>> OUTER UNION ALL <<MISSING>>", "<<MISSING, NULL>>"),
            // EXCEPT without ALL gives no duplicates (SQL:2023 part 2, 7.17). PartiQL Kotlin keeps both rows
            ("<<[NULL], [MISSING]>> OUTER EXCEPT <<[1]>>", "<<[NULL]>>"),
        ],
    );
}

#[test]
fn a_group_has_the_rows_of_null_and_missing() {
    let count = "SELECT v AS k, COUNT(*) AS c FROM";
    for (rows, expected) in [
        ("<<[NULL], [MISSING]>>", "<<{ 'k': [NULL], 'c': 2 }>>"),
        ("[[MISSING], [NULL]]", "<<{ 'k': [MISSING], 'c': 2 }>>"),
        // A key that is itself MISSING is NULL (spec section 11.1)
        ("[MISSING, NULL]", "<<{ 'k': NULL, 'c': 2 }>>"),
        (
            "<<{'a': NULL}, {'a': MISSING}, {}>>",
            "<<{ 'k': { 'a': NULL }, 'c': 1 }, { 'k': {}, 'c': 2 }>>",
        ),
    ] {
        assert_values(
            &BOTH,
            &[(&format!("{count} {rows} AS v GROUP BY v"), expected)],
        );
    }
    let group_as = "SELECT VALUE g FROM [[MISSING], [NULL]] AS v GROUP BY v GROUP AS g";
    let rows = "<<<<{ 'v': [MISSING] }, { 'v': [NULL] }>>>>";
    assert_values(&BOTH, &[(group_as, rows)]);
}

#[test]
fn arithmetic_on_a_datetime_or_interval_and_null_is_null() {
    let operands = [
        "DATE '2020-01-02'",
        "TIME '01:02:03'",
        "TIMESTAMP '2020-01-02 03:04:05'",
        "INTERVAL '1' DAY",
        "INTERVAL '3' YEAR",
        "INTERVAL '2 4:5:10.5' DAY TO SECOND",
    ];
    for operand in operands {
        for op in ["+", "-", "*", "/", "%", "&"] {
            for absent in ["NULL", "MISSING"] {
                for query in [
                    format!("{operand} {op} {absent}"),
                    format!("{absent} {op} {operand}"),
                ] {
                    assert_values(&BOTH, &[(&query, absent)]);
                }
            }
        }
    }
    let column = "SELECT VALUE NULL - v FROM <<DATE '2020-01-02', INTERVAL '1' DAY, 1>> AS v";
    assert_values(&BOTH, &[(column, "<<NULL, NULL, NULL>>")]);
    // Any other operand is of the wrong type, also with a NULL
    for query in [
        "'a' + NULL",
        "NULL + 'a'",
        "TRUE * NULL",
        "[1] + NULL",
        "1 + INTERVAL '1' DAY",
        "INTERVAL '1' DAY * 'a'",
    ] {
        assert_values(&[false], &[(query, "MISSING")]);
        assert_values(&[true], &[(query, "error")]);
    }
}

/// A key step on NULL is NULL, as for a field of a NULL row (SQL:2023 part 2, 6.16 GR 2). PartiQL Kotlin gives MISSING
/// where it knows from the query's static types that the value is no struct.
#[test]
fn a_key_step_on_null_is_null() {
    assert_engines_over_row(&[
        same("t.n.a", "NULL"),
        same("t.n.a.b", "NULL"),
        same("t.n['a']", "NULL"),
        same("t.n[CAST(t.s AS STRING)]", "NULL"),
        same("t.n[CAST(NULL AS STRING)]", "NULL"),
        same("t.n.a IS MISSING", "false"),
        fails("t.nope.a"),
        fails("t.i.a"),
    ]);
    assert_engines(&[
        same("CAST(NULL AS STRUCT).a", "NULL"),
        same("`null.struct`.a", "NULL"),
        same("(NULLIF({'a': 1}, {'a': 1})).a", "NULL"),
        same(
            "SELECT v.a AS a FROM <<NULL, {'a': 1}>> AS v",
            "<<{ 'a': 1 }, { 'a': NULL }>>",
        ),
        fails("(MISSING).a"),
    ]);
}

/// The conformance tests have `(NULL).a IS MISSING` true in both modes. PartiQL Kotlin has an error in strict mode.
#[test]
fn a_step_on_the_literal_null_is_missing() {
    assert_engines(&[
        same("(NULL).a", "MISSING"),
        same("(NULL)['a']", "MISSING"),
        same("(NULL)[0]", "MISSING"),
        same("(NULL).a IS MISSING", "true"),
        // The next step is on MISSING
        fails("(NULL).a.b"),
        fails("(NULL).a[0]"),
        fails("(NULL)[0].a"),
    ]);
}

/// PartiQL Kotlin reads the type of the NULL, which a NULL does not have here. In strict mode it has an error for these,
/// and for a NULL list it gives NULL in both modes.
#[test]
fn an_index_step_on_null_is_missing() {
    assert_engines_over_row(&[
        same("t.n[0]", "MISSING"),
        same("t.n[t.i]", "MISSING"),
        same("t.n.a[0]", "MISSING"),
        same("t.n[0] IS MISSING", "true"),
        fails("t.n[0].a"),
    ]);
    assert_engines(&[
        same("CAST(NULL AS LIST)[0]", "MISSING"),
        same("CAST(NULL AS STRUCT)[0]", "MISSING"),
    ]);
}

/// Specification, "Array navigation evaluation on wrongly typed data": the index does not evaluate into a position of
/// the array.
#[test]
fn an_index_that_is_null_or_missing_finds_no_value() {
    assert_engines(&[fails("[1, 2][NULL]"), fails("[1, 2][MISSING]")]);
    assert_engines_over_row(&[fails("t.l[t.n]"), fails("t.l[t.nope]"), fails("t.i[t.n]")]);
}

/// A row without a match has NULL in each column of the other side (SQL:2023 part 2, 7.10).
#[test]
fn a_column_of_an_unmatched_outer_join_row_is_null() {
    let from = "FROM [{'k': 1}, {'k': 2}] AS a LEFT JOIN [{'k': 1, 'w': 'x'}] AS b ON a.k = b.k";
    let query = |select: &str| format!("SELECT {select} {from}");
    assert_engines(&[
        same(
            &query("a.k AS k, b.w AS w"),
            "<<{ 'k': 1, 'w': 'x' }, { 'k': 2, 'w': NULL }>>",
        ),
        same(&query("VALUE b.w IS MISSING"), "<<false, false>>"),
        // Also of a column that no row has
        (
            &query("a.k AS k, b.nope AS w"),
            "<<{ 'k': 1 }, { 'k': 2, 'w': NULL }>>",
            "error",
        ),
        same(&format!("{} WHERE b.w IS MISSING", query("a.k")), "<<>>"),
        same(
            &query("COUNT(b.w) AS n, COUNT(*) AS c"),
            "<<{ 'n': 1, 'c': 2 }>>",
        ),
    ]);
}

/// A name with no variable may be an attribute of any of them, and a variable that is NULL does not hide it.
// TODO: partiql-vm does not run a name that several variables may have.
#[test]
fn a_null_variable_does_not_hide_an_attribute_of_another() {
    let query = "SELECT w AS w FROM [{'k': 1}] AS a LEFT JOIN [{'z': 1}] AS b ON 1 = 2 LEFT JOIN [{'w': 5}] AS c ON 1 = 1";
    assert_values(&BOTH, &[(query, "<<{ 'w': 5 }>>")]);
}

/// Specification section 7.1.1: equality "never returns MISSING in the permissive mode".
#[test]
fn equality_is_never_missing() {
    for (a, b) in [
        ("NULL", "MISSING"),
        ("MISSING", "NULL"),
        ("MISSING", "MISSING"),
        ("1", "MISSING"),
        ("[1]", "MISSING"),
        ("NULL", "1"),
    ] {
        for op in ["=", "<>", "!="] {
            let compared = format!("{a} {op} {b}");
            assert_engines(&[
                same(&compared, "NULL"),
                same(&format!("NOT ({compared})"), "NULL"),
                same(&format!("({compared}) IS MISSING"), "false"),
            ]);
        }
    }
    let rows = "FROM [{'k': 2}, {}] AS v";
    assert_engines(&[
        (
            &format!("SELECT v.k = 2 AS a {rows}"),
            "<<{ 'a': NULL }, { 'a': true }>>",
            "error",
        ),
        (
            &format!("SELECT VALUE v {rows} WHERE (v.k = 2) IS MISSING"),
            "<<>>",
            "error",
        ),
        // Other functions keep a MISSING
        same("1 < MISSING", "MISSING"),
        same("NULLIF(MISSING, 1)", "MISSING"),
    ]);
}

#[test]
fn concat_of_a_missing_or_a_wrong_type_is_missing() {
    assert_engines(&[
        same("'a' || 'b'", "'ab'"),
        same("'a' || NULL", "NULL"),
        same("NULL || NULL", "NULL"),
        same("'a' || MISSING", "MISSING"),
        same("NULL || MISSING", "MISSING"),
        same("MISSING || NULL", "MISSING"),
        fails("NULL || 1"),
        fails("1 || NULL"),
        fails("MISSING || 1"),
        fails("[1, 2] || NULL"),
        fails("'a' || 1"),
        fails("[1] || [2]"),
    ]);
    assert_engines_over_row(&[same("t.n || t.s", "NULL"), fails("t.n || t.i")]);
}

#[test]
fn in_takes_only_a_collection_on_the_right() {
    assert_engines(&[
        fails("1 IN 1"),
        fails("NULL IN 1"),
        fails("MISSING IN 1"),
        fails("1 IN 'a'"),
        fails("1 IN {'a': 1}"),
        // NOT MISSING is NULL
        ("1 NOT IN 1", "NULL", "error"),
        same("1 IN NULL", "NULL"),
        same("1 IN MISSING", "NULL"),
        same("NULL IN NULL", "NULL"),
        same("1 IN (1)", "true"),
        same("1 IN [MISSING]", "NULL"),
        same("NULL IN []", "false"),
    ]);
    assert_engines_over_row(&[fails("t.i IN t.i"), fails("t.n IN t.i")]);
}

/// SQL:2023 part 2, 9.14 CR 3: collections have no order.
#[test]
fn collections_and_tuples_are_not_ordered() {
    for op in ["<", "<=", ">", ">="] {
        for value in ["[1]", "<<1>>", "{'a': 1}", "`[1]`"] {
            assert_engines(&[fails(&format!("{value} {op} {value}"))]);
        }
        assert_engines(&[same(&format!("[1] {op} NULL"), "NULL")]);
    }
}

/// Specification section 5.1.1: a `FROM` item that is no collection, or `AT` over one that is no list.
#[test]
fn strict_from_takes_only_a_collection() {
    let cases = |from: &str, value: &str| {
        let query = format!("SELECT VALUE x FROM {from} AS x");
        assert_engines(&[(&query, &format!("<<{value}>>"), "error")]);
    };
    cases("NULL", "NULL");
    cases("MISSING", "MISSING");
    cases("1", "1");
    cases("{'a': 1}", "{ 'a': 1 }");
    assert_engines(&[
        same("SELECT VALUE x FROM [1] AS x", "<<1>>"),
        same("SELECT VALUE x FROM <<1>> AS x", "<<1>>"),
        same("SELECT VALUE [x, i] FROM [1] AS x AT i", "<<[1, 0]>>"),
        (
            "SELECT VALUE [x, i] FROM <<1>> AS x AT i",
            "<<[1, MISSING]>>",
            "error",
        ),
        (
            "SELECT VALUE [x, i] FROM 1 AS x AT i",
            "<<[1, MISSING]>>",
            "error",
        ),
    ]);
    // An Ion list or s-expression is a collection
    for ion in ["`[1]`", "`(1)`"] {
        assert_engines(&[same(
            &format!("SELECT VALUE x + 1 FROM {ion} AS x"),
            "<<2>>",
        )]);
    }
}

/// PartiQL Kotlin gives a row for a NULL or MISSING operand in permissive mode. RFC 0007 has no row for it.
#[test]
fn a_strict_set_operator_takes_only_collections() {
    assert_engines(&[
        ("1 OUTER UNION 2", "<<1, 2>>", "error"),
        ("<<1>> OUTER UNION NULL", "<<1>>", "error"),
        ("<<1>> OUTER UNION MISSING", "<<1>>", "error"),
        ("NULL OUTER INTERSECT <<1>>", "<<>>", "error"),
        ("<<1>> OUTER EXCEPT 1", "<<>>", "error"),
        same("`[1]` OUTER EXCEPT `[1]`", "<<>>"),
    ]);
}

// TODO: partiql-vm has no UNPIVOT and no PIVOT.
#[test]
fn strict_unpivot_and_pivot_take_only_a_tuple_and_a_name() {
    let unpivot = |from: &str| format!("SELECT VALUE v FROM UNPIVOT {from} AS v");
    for (from, permissive, strict) in [
        ("NULL", "<<NULL>>", "error"),
        ("MISSING", "<<>>", "error"),
        ("1", "<<1>>", "error"),
        ("[1]", "<<[1]>>", "error"),
        ("{'a': 1}", "<<1>>", "<<1>>"),
    ] {
        assert_values(&[false], &[(&unpivot(from), permissive)]);
        assert_values(&[true], &[(&unpivot(from), strict)]);
    }
    let ion = "SELECT VALUE a FROM UNPIVOT `{a: 1}` AS v AT a";
    assert_values(&BOTH, &[(ion, "<<'a'>>")]);
    let pivot = |name: &str| format!("PIVOT v.a AT v.b FROM <<{{'a': 1, 'b': {name}}}>> AS v");
    for (name, permissive, strict) in [
        ("'x'", "{ 'x': 1 }", "{ 'x': 1 }"),
        ("2", "{}", "error"),
        ("NULL", "{}", "error"),
    ] {
        assert_values(&[false], &[(&pivot(name), permissive)]);
        assert_values(&[true], &[(&pivot(name), strict)]);
    }
}

#[test]
fn a_strict_extract_reads_a_field_the_value_has() {
    assert_engines(&[
        same("EXTRACT(YEAR FROM DATE '2020-01-02')", "2020"),
        same("EXTRACT(YEAR FROM NULL)", "NULL"),
        same("EXTRACT(YEAR FROM MISSING)", "MISSING"),
        fails("EXTRACT(YEAR FROM TIME '01:23:45')"),
        fails("EXTRACT(YEAR FROM 1)"),
    ]);
}

/// An Ion string or symbol names an attribute, as in PartiQL Kotlin.
#[test]
fn an_ion_string_names_an_attribute() {
    let tuple = "SELECT VALUE {v: 1} FROM `[a, \"b\"]` AS v";
    assert_engines(&[same(tuple, "<<{ 'a': 1 }, { 'b': 1 }>>")]);
    // TODO: partiql-vm has no PIVOT.
    let pivot = "PIVOT 1 AT v FROM `[a, \"b\"]` AS v";
    assert_values(&BOTH, &[(pivot, "{ 'a': 1, 'b': 1 }")]);
}
