//! Datetimes of every pair of kinds compare by one rule (`DateTime::key`) in every operator: on both engines, in
//! both modes. The expected results are those of partiql-lang-kotlin 1.9.0, but for the time that wraps and for
//! ORDER BY, which is as in partiql-tests.

use crate::common::eval_query;
use crate::vm_runner::run_vm;
use itertools::Itertools;
use partiql_eval::plan::EvaluationMode;
use partiql_value::Value;
use std::collections::BTreeMap;

mod common;
mod vm_runner;

/// Each value and its rank: equal values have one rank, and a lower one is less. The ranks below [`INSTANTS`] are
/// times.
const VALUES: [(&str, i64); 21] = [
    ("TIME '00:00:00'", 0),
    // It wraps at midnight. partiql-lang-kotlin does not wrap.
    ("TIME WITH TIME ZONE '23:30:00-02:00'", 1),
    ("TIME '01:30:00'", 1),
    ("TIME '10:00:00'", 2),
    ("TIME WITH TIME ZONE '10:00:00+00:00'", 2),
    ("TIME WITH TIME ZONE '11:30:00.000+01:30'", 2),
    ("TIME '10:00:00.5'", 3),
    ("TIME WITH TIME ZONE '10:00:00.500000+00:00'", 3),
    // The smallest dates and the largest offset
    (
        "TIMESTAMP WITH TIME ZONE '0000-01-01 00:00:00+18:00'",
        INSTANTS,
    ),
    ("DATE '0000-01-01'", 11),
    (
        "TIMESTAMP WITH TIME ZONE '2020-01-01 23:59:59.999999+00:00'",
        12,
    ),
    ("DATE '2020-01-02'", 13),
    ("TIMESTAMP '2020-01-02 00:00:00'", 13),
    (
        "TIMESTAMP WITH TIME ZONE '2020-01-02 00:00:00.000+00:00'",
        13,
    ),
    // Instants of another local day
    ("TIMESTAMP WITH TIME ZONE '2020-01-01 19:00:00-05:00'", 13),
    ("TIMESTAMP WITH TIME ZONE '2020-01-02 05:30:00+05:30'", 13),
    ("TIMESTAMP '2020-01-02 00:00:00.000001'", 14),
    ("TIMESTAMP WITH TIME ZONE '2020-01-02 00:00:00-05:00'", 15),
    ("DATE '2020-01-03'", 16),
    ("TIMESTAMP '9999-12-31 23:59:59'", 17),
    ("TIMESTAMP WITH TIME ZONE '9999-12-31 23:59:59-18:00'", 18),
];
const INSTANTS: i64 = 10;

fn comparable(a: i64, b: i64) -> bool {
    (a < INSTANTS) == (b < INSTANTS)
}

/// What each engine gives for `query`, as text, since a DATE and a TIMESTAMP can be equal. `None` is an error.
fn run(query: &str, strict: bool) -> [(&'static str, Option<String>); 2] {
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let eval = eval_query(query, mode).ok();
    let vm = run_vm(&Value::Missing, strict, usize::MAX, query);
    let text = |value: Value| format!("{value:?}");
    [
        ("partiql-eval", eval.map(|value| text(value.result))),
        ("partiql-vm", vm.result.ok().map(text)),
    ]
}

#[track_caller]
fn check(query: &str, strict: bool, expected: Option<&str>) {
    for (engine, value) in run(query, strict) {
        assert_eq!(
            value.as_deref(),
            expected,
            "{engine}, strict: {strict}, for `{query}`"
        );
    }
}

/// The values as rows `{'i': index, 'v': value}`.
fn rows() -> String {
    let rows = VALUES.iter().enumerate();
    let rows: Vec<_> = rows
        .map(|(i, (v, _))| format!("{{'i': {i}, 'v': {v}}}"))
        .collect();
    format!("[{}]", rows.join(", "))
}

/// The pairs of values whose ranks `accepts`, as each engine writes a list of lists.
fn pairs(accepts: impl Fn(i64, i64) -> bool) -> String {
    let mut pairs = vec![];
    for (i, (_, a)) in VALUES.iter().enumerate() {
        for (j, (_, b)) in VALUES.iter().enumerate() {
            if accepts(*a, *b) {
                pairs.push(format!("{{'i': {i}, 'j': {j}}}"));
            }
        }
    }
    let list = format!("[{}]", pairs.join(", "));
    let value = eval_query(&list, EvaluationMode::Strict).expect("a list");
    format!("{:?}", value.result)
}

#[test]
fn literals() {
    for (a, rank_a) in VALUES {
        for (b, rank_b) in VALUES {
            let equal = if rank_a == rank_b { "true" } else { "false" };
            let less = if rank_a < rank_b { "true" } else { "false" };
            for strict in [false, true] {
                check(&format!("{a} = {b}"), strict, Some(equal));
                let less = match (comparable(rank_a, rank_b), strict) {
                    (true, _) => Some(less),
                    (false, false) => Some("MISSING"),
                    (false, true) => None,
                };
                check(&format!("{a} < {b}"), strict, less);
            }
        }
    }
}

/// A join on each condition, so that `=` is a hash join where the engine has one.
#[test]
fn every_operator_on_columns() {
    let rows = rows();
    let equal = pairs(|a, b| a == b);
    for (condition, expected) in [
        ("l.v = r.v", equal.clone()),
        ("l.v IN [r.v]", equal.clone()),
        ("NULLIF(l.v, r.v) IS NULL", equal.clone()),
        ("CASE l.v WHEN r.v THEN true ELSE false END", equal.clone()),
        ("[l.v] = [r.v]", equal.clone()),
        ("{'a': <<l.v>>} = {'a': <<r.v>>}", equal),
        ("l.v <> r.v", pairs(|a, b| a != b)),
        ("l.v < r.v", pairs(|a, b| comparable(a, b) && a < b)),
        ("l.v <= r.v", pairs(|a, b| comparable(a, b) && a <= b)),
        ("l.v > r.v", pairs(|a, b| comparable(a, b) && a > b)),
        ("l.v >= r.v", pairs(|a, b| comparable(a, b) && a >= b)),
        ("l.v BETWEEN r.v AND r.v", pairs(|a, b| a == b)),
    ] {
        let query = format!(
            "SELECT l.i AS i, r.i AS j FROM {rows} AS l JOIN {rows} AS r ON {condition} ORDER BY i, j"
        );
        for strict in [false, true] {
            // Strict mode has no order of a time and an instant
            let expected = match strict && (condition.contains("BETWEEN") || is_order(condition)) {
                true => None,
                false => Some(expected.as_str()),
            };
            check(&query, strict, expected);
        }
    }
}

fn is_order(condition: &str) -> bool {
    [" < ", " <= ", " > ", " >= "]
        .iter()
        .any(|op| condition.contains(op))
}

#[test]
fn groups_and_sets() {
    let rows = rows();
    let mut counts = BTreeMap::new();
    for (_, rank) in VALUES {
        *counts.entry(rank).or_insert(0) += 1;
    }
    let list = |items: Vec<String>| format!("[{}]", items.join(", "));
    let groups = counts.len().to_string();
    let mut sizes: Vec<_> = counts.values().copied().collect();
    sizes.sort_unstable();
    let sizes = list(sizes.iter().map(ToString::to_string).collect());
    let all = VALUES.map(|(v, _)| v).join(", ");
    for (query, expected) in [
        (
            format!("COLL_COUNT(SELECT DISTINCT VALUE r.v FROM {rows} AS r)"),
            groups.clone(),
        ),
        (
            format!("SELECT VALUE COUNT(DISTINCT r.v) FROM {rows} AS r"),
            format!("[{groups}]"),
        ),
        (
            format!("SELECT VALUE n FROM (SELECT v, COUNT(*) AS n FROM {rows} AS r GROUP BY r.v AS v) AS g ORDER BY n"),
            sizes,
        ),
        (format!("COLL_MIN([{all}])"), text_of(VALUES[0].0)),
        (format!("COLL_MAX([{all}])"), text_of(VALUES[20].0)),
        (
            "SELECT DISTINCT VALUE x FROM [DATE '2020-01-02', TIMESTAMP '2020-01-02 00:00:00'] AS x".to_string(),
            text_of("<<DATE '2020-01-02'>>"),
        ),
    ] {
        for strict in [false, true] {
            for (engine, value) in run(&query, strict) {
                let value = value.map(|v| v.replace("<<", "[").replace(">>", "]"));
                let expected = expected.replace("<<", "[").replace(">>", "]");
                assert_eq!(value, Some(expected), "{engine}, strict: {strict}, for `{query}`");
            }
        }
    }
    let side = format!("SELECT r.v FROM {rows} AS r");
    // Without row 11, its value is still there
    for (query, count) in [
        (format!("{side} OUTER UNION {side}"), counts.len()),
        (format!("{side} OUTER INTERSECT {side}"), counts.len()),
        (
            format!("SELECT DISTINCT r.v FROM {rows} AS r OUTER EXCEPT {side} WHERE r.i <> 11"),
            0,
        ),
    ] {
        for strict in [false, true] {
            for (engine, value) in run(&query, strict) {
                let value = value.map(|v| v.matches("'v':").count());
                assert_eq!(
                    value,
                    Some(count),
                    "{engine}, strict: {strict}, for `{query}`"
                );
            }
        }
    }
}

/// The place of a value's kind in ORDER BY: dates, then times, then timestamps, as in partiql-tests.
fn kind(value: &str) -> usize {
    let kinds = ["DATE ", "TIME ", "TIMESTAMP "];
    let is = |kind: &&str| value.starts_with(*kind);
    kinds.iter().position(is).expect("a datetime")
}

/// The values beside a number, a string, NULL and MISSING, so all 25 rows have one order. It has the kinds apart, also
/// for equal values, and equal values of one kind by `i`.
#[test]
fn order_by_is_one_order() {
    let count = VALUES.len();
    let (number, string, null, missing) = (count, count + 1, count + 2, count + 3);
    let rows = rows();
    let rows = rows.trim_end_matches(']');
    let rows = format!("{rows}, {{'i': {number}, 'v': 1}}, {{'i': {string}, 'v': 'a'}}, {{'i': {null}, 'v': NULL}}, {{'i': {missing}, 'v': MISSING}}]");
    // The present values, in groups that tie
    let mut present: Vec<Vec<usize>> = vec![vec![number]];
    let mut datetimes = BTreeMap::new();
    for (i, (value, rank)) in VALUES.iter().enumerate() {
        let ties: &mut Vec<usize> = datetimes.entry((kind(value), *rank)).or_default();
        ties.push(i);
    }
    present.extend(datetimes.into_values());
    present.push(vec![string]);
    for (direction, descending) in [("ASC", false), ("DESC", true)] {
        for (nulls, first) in [("NULLS FIRST", true), ("NULLS LAST", false)] {
            let mut order = present.clone();
            if descending {
                order.reverse();
            }
            order.insert(if first { 0 } else { order.len() }, vec![null, missing]);
            let order = order.concat();
            let without_missing: Vec<_> = order.iter().copied().filter(|i| *i != missing).collect();
            let list = |rows: &[usize]| format!("[{}]", rows.iter().join(", "));
            let by = |key: &str| format!("ORDER BY {key} {direction} {nulls}, i");
            // The key itself, and inside a list, a tuple and a bag
            for key in ["r.v", "[r.v]", "{'a': r.v}", "<<r.v>>"] {
                // `{'a': MISSING}` is `{}`, which is no NULL
                let (filter, order) = match key {
                    "r.v" => ("", &order),
                    _ => ("WHERE r.v IS NOT MISSING ", &without_missing),
                };
                let query = format!("SELECT VALUE r.i FROM {rows} AS r {filter}{}", by(key));
                check(&query, false, Some(&list(order)));
                if key == "r.v" {
                    for (limit, offset) in [(1, 0), (3, 4), (9, 2), (40, 5)] {
                        let page = &order[offset..(offset + limit).min(order.len())];
                        let query = format!("{query} LIMIT {limit} OFFSET {offset}");
                        check(&query, false, Some(&list(page)));
                    }
                }
            }
            // After a set operator, and by a group key and by an aggregate, where each group is one row
            let split = format!("(SELECT r.i, r.v FROM {rows} AS r WHERE r.i < 9) OUTER UNION ALL (SELECT r.i, r.v FROM {rows} AS r WHERE r.i >= 9)");
            for query in [
                format!("SELECT VALUE r.i FROM ({split} {}) AS r", by("v")),
                format!(
                    "SELECT VALUE i FROM {rows} AS r GROUP BY r.i AS i, r.v AS v {}",
                    by("v")
                ),
                format!(
                    "SELECT VALUE i FROM {rows} AS r GROUP BY r.i AS i {}",
                    by("MIN(r.v)")
                ),
            ] {
                let expected = list(&order);
                for (engine, value) in run(&query, false) {
                    let value = value.map(|v| v.replace("<<", "[").replace(">>", "]"));
                    assert_eq!(
                        value.as_deref(),
                        Some(expected.as_str()),
                        "{engine}, for `{query}`"
                    );
                }
            }
        }
    }
}

/// Equality takes the elements of a bag in the order of the comparison, not in that of ORDER BY.
#[test]
fn bags_with_equal_values_are_equal() {
    let (day, midnight) = ("DATE '2020-01-02'", "TIMESTAMP '2020-01-02 00:00:00'");
    let (next, next_midnight) = ("DATE '2020-01-03'", "TIMESTAMP '2020-01-03 00:00:00'");
    let (a, b) = (
        format!("<<{day}, {next_midnight}>>"),
        format!("<<{midnight}, {next}>>"),
    );
    for (query, expected) in [
        (format!("{a} = {b}"), "true"),
        (format!("[{a}] = [{b}]"), "true"),
        (format!("{a} IN [{b}]"), "true"),
        (format!("{a} = <<{midnight}, {midnight}>>"), "false"),
        (format!("COLL_COUNT(DISTINCT [{a}, {b}])"), "1"),
        (format!("COLL_COUNT(SELECT VALUE x FROM [{a}, {b}] AS x GROUP BY x)"), "1"),
        // Neither is before the other, so `i` decides
        (format!("SELECT VALUE r.i FROM [{{'i': 2, 'v': <<{day}, {midnight}>>}}, {{'i': 1, 'v': <<{midnight}, {day}>>}}] AS r ORDER BY r.v, r.i"), "[1, 2]"),
    ] {
        for strict in [false, true] {
            check(&query, strict, Some(expected));
        }
    }
}

fn text_of(query: &str) -> String {
    format!(
        "{:?}",
        eval_query(query, EvaluationMode::Strict)
            .expect("a value")
            .result
    )
}
