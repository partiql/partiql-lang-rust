//! Where the evaluator gives NULL or MISSING, and where the two are one value. `=` and the conformance tests take them as
//! equal, so these compare the printed values. Every expected value is what PartiQL Kotlin 1.9.0 gives, unless a comment
//! says otherwise.

use itertools::Itertools;
use partiql_eval::plan::EvaluationMode;
use partiql_value::Value;

#[allow(dead_code)]
mod common;
use common::TestError;

/// Whether to run in strict mode.
const BOTH: [bool; 2] = [false, true];

/// The result of `query`, printed. The rows of a bag are sorted, as their order is open.
#[track_caller]
fn eval(query: &str, strict: bool) -> String {
    let mode = if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    };
    match common::eval_query(query, mode).map(|evaluated| evaluated.result) {
        Ok(Value::Bag(rows)) => {
            let rows = rows.iter().map(|row| format!("{row:?}")).sorted();
            format!("<<{}>>", rows.format(", "))
        }
        Ok(value) => format!("{value:?}"),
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
