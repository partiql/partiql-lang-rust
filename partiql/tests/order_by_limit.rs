//! ORDER BY with a LIMIT keeps few rows in the VM. It gives the rows of the whole sort, in the same order where they tie,
//! and the same errors.

use partiql_value::{Bag, List, Tuple, Value};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rust_decimal::Decimal;

mod vm_runner;

/// The rows of `query` over `table`, and how it ended.
fn run(table: &Value, strict: bool, query: &str) -> (Vec<String>, Result<(), String>) {
    let mut rows = vec![];
    let (outcome, _) = vm_runner::run_vm_rows(table, strict, 1_000, query, &mut |row| {
        rows.push(format!("{row:?}"));
    });
    (rows, outcome.map(|_| ()))
}

/// Checks `ORDER BY` with several counts of LIMIT and OFFSET. Gives whether the whole sort is an error.
#[track_caller]
fn assert_same(table: &Value, strict: bool, order_by: &str) -> bool {
    let limits = [(1, 0), (2, 1), (10, 0), (7, 30), (2_000, 3)];
    assert_same_limits(table, strict, order_by, &limits)
}

#[track_caller]
fn assert_same_limits(
    table: &Value,
    strict: bool,
    order_by: &str,
    limits: &[(usize, usize)],
) -> bool {
    let query = format!("SELECT VALUE t FROM g AS t ORDER BY {order_by}");
    let (all, ended) = run(table, strict, &query);
    for (limit, offset) in limits {
        let limited = format!("{query} LIMIT {limit} OFFSET {offset}");
        let (rows, limited_ended) = run(table, strict, &limited);
        assert_eq!(limited_ended, ended, "{limited}, strict {strict}");
        let expected: Vec<_> = all.iter().skip(*offset).take(*limit).cloned().collect();
        assert_eq!(rows, expected, "{limited}, strict {strict}");
    }
    ended.is_err()
}

/// Rows with a number `n` of their own, keys `a`, `b` and `c`, and rarely the text of a JSON value in `j`.
fn table(rng: &mut StdRng, rows: i64, json: bool) -> Value {
    let kinds = rng.random_range(1..=8);
    let values = [2, 10, 1_000][rng.random_range(0..3)];
    let mut row = |n: i64| {
        let mut row = Tuple::from([("n", Value::from(n))]);
        for name in ["a", "b", "c"] {
            let v = rng.random_range(0..values);
            let value = match rng.random_range(0..kinds) {
                0 | 1 => Value::from(v),
                2 => Value::Null,
                3 => Value::from(Decimal::new(v * 10, 1)),
                4 => Value::from(format!("s{v}")),
                5 => Value::from(v as f64),
                6 => Value::from(List::from(vec![Value::from(v), Value::Null])),
                _ => Value::from(v % 2 == 0),
            };
            row.insert(name, value);
        }
        let j = match json && rng.random_range(0..rows) == 0 {
            true => Value::from("1"),
            false => Value::Null,
        };
        row.insert("j", j);
        Value::from(row)
    };
    Value::from(Bag::from((0..rows).map(&mut row).collect::<Vec<_>>()))
}

#[test]
fn a_limit_gives_the_first_rows_of_the_whole_sort() {
    let mut rng = StdRng::seed_from_u64(0x70B);
    for i in 0..4 {
        let rows = [0, 40, 8_300, 9_500][i % 4];
        let table = table(&mut rng, rows, false);
        for order_by in [
            "t.a",
            "t.a DESC",
            "t.a DESC NULLS LAST, t.b",
            "t.a, t.b DESC, t.c NULLS FIRST",
        ] {
            for strict in [false, true] {
                assert!(!assert_same(&table, strict, order_by));
            }
        }
    }
}

/// Rows that come in the order that drops none, in the order that drops all, and all in one tie.
#[test]
fn rows_in_order_and_ties() {
    let table = |key: &dyn Fn(i64) -> i64| {
        let row = |n: i64| Value::from(Tuple::from([("n", n), ("a", key(n))]));
        Value::from(Bag::from((0..10_000).map(row).collect::<Vec<_>>()))
    };
    for key in [&(|n| n) as &dyn Fn(i64) -> i64, &|n| -n, &|_| 1, &|n| n % 7] {
        for order_by in ["t.a", "t.a DESC", "t.a, t.n DESC", "t.n % 3, t.a"] {
            for strict in [false, true] {
                assert!(!assert_same(&table(key), strict, order_by));
            }
        }
    }
}

/// The sorter drops rows two and three times, and keeps as many as fill a block of 1,024 records, or one and a part.
#[test]
fn rows_are_dropped_many_times() {
    let table = |rows: i64, key: &dyn Fn(i64) -> i64| {
        let row = |n: i64| Value::from(Tuple::from([("n", n), ("a", key(n))]));
        Value::from(Bag::from((0..rows).map(row).collect::<Vec<_>>()))
    };
    // In order, in reverse order, in turns, and in reverse order until rows are dropped, so that those kept are the first
    let keys: [&dyn Fn(i64) -> i64; 4] = [&|n| n / 3, &|n| -n / 3, &|n| n % 7, &|n| {
        if n < 8_192 {
            -n / 3
        } else {
            n
        }
    }];
    for key in keys {
        let (few, many) = (table(26_000, key), table(52_000, key));
        for order_by in ["t.a", "t.a DESC", "t.n % 5, t.a"] {
            let limits = [(1, 0), (10, 5)];
            for strict in [false, true] {
                assert!(!assert_same_limits(&few, strict, order_by, &limits));
            }
            let limits = [(1_024, 0), (1_023, 1), (1_500, 0)];
            assert!(!assert_same_limits(&many, false, order_by, &limits));
        }
    }
}

/// A row whose sort key is MISSING ties with one whose key is NULL, and ties keep the order of the rows. In strict mode a
/// path that finds no value is an error, also with a LIMIT.
#[test]
fn a_missing_sort_key_ties_with_null() {
    let row = |n: i64, a: Option<Value>| {
        let mut row = Tuple::from([("n", Value::from(n))]);
        if let Some(a) = a {
            row.insert("a", a);
        }
        Value::from(row)
    };
    let null = || Some(Value::Null);
    let few = [
        row(1, null()),
        row(2, None),
        row(3, Some(Value::from(1))),
        row(4, null()),
        row(5, None),
        row(6, Some(Value::from(0))),
        row(7, None),
    ];
    // More rows than the sorter holds. The first seven are the first of each kind of key.
    let more = (8..20_000).map(|n| match n % 3 {
        0 => row(n, null()),
        1 => row(n, None),
        _ => row(n, Some(Value::from(n))),
    });
    let many: Vec<_> = few.iter().cloned().chain(more).collect();
    let few = Value::from(List::from(few.to_vec()));
    let many = Value::from(List::from(many));
    // From PartiQL Kotlin 1.9.0, over `few`
    let expected: [(&str, [i64; 7]); 5] = [
        ("t.a", [6, 3, 1, 2, 4, 5, 7]),
        ("t.a DESC", [1, 2, 4, 5, 7, 3, 6]),
        ("t.a NULLS FIRST", [1, 2, 4, 5, 7, 6, 3]),
        ("t.a DESC NULLS LAST", [3, 6, 1, 2, 4, 5, 7]),
        ("t.a, t.n DESC", [6, 3, 7, 5, 4, 2, 1]),
    ];
    for (order_by, expected) in expected {
        let query = format!("SELECT VALUE t.n FROM g AS t ORDER BY {order_by}");
        let numbers = |rows: &[i64]| -> Vec<_> {
            let rows = rows.iter().map(|&n| Value::from(n));
            rows.map(|n| format!("{n:?}")).collect()
        };
        for (limit, offset) in [(7, 0), (4, 0), (2, 3)] {
            let (rows, ended) = run(
                &few,
                false,
                &format!("{query} LIMIT {limit} OFFSET {offset}"),
            );
            assert_eq!(ended, Ok(()));
            assert_eq!(rows, numbers(&expected[offset..][..limit]), "{order_by}");
        }
        assert!(!assert_same(&many, false, order_by), "{order_by}");
        assert!(assert_same(&many, true, order_by), "{order_by}");
        // A key that is NULL or MISSING comes first, and the first rows are those of `few`
        if ["t.a DESC", "t.a NULLS FIRST"].contains(&order_by) {
            let (rows, _) = run(&many, false, &format!("{query} LIMIT 5"));
            assert_eq!(rows, numbers(&[1, 2, 4, 5, 7]), "{order_by}");
        }
    }
}

/// A sort refuses to compare a value of type JSON, also with a row that LIMIT does not take. Where nothing is compared
/// with it, there is no error.
#[test]
fn a_comparison_that_the_whole_sort_refuses_is_refused() {
    let mut rng = StdRng::seed_from_u64(0x750);
    let (mut refused, mut taken) = ([0; 3], [0; 3]);
    for i in 0..10 {
        let table = table(&mut rng, [8_300, 9_000][i % 2], true);
        let json = |key: &str| format!("COALESCE(JSON(t.j), t.{key})");
        for (keys, order_by) in [
            json("a"),
            format!("t.a, {}", json("b")),
            format!("t.a DESC, {} NULLS FIRST, t.c", json("b")),
        ]
        .iter()
        .enumerate()
        {
            for strict in [false, true] {
                match assert_same(&table, strict, order_by) {
                    true => refused[keys] += 1,
                    false => taken[keys] += 1,
                }
            }
        }
    }
    assert!(
        refused.iter().chain(&taken).all(|&n| n > 2),
        "{refused:?} {taken:?}"
    );
}

/// The last row has a value of type JSON, and only rows that are dropped by then are compared with it. If those have NULL
/// there, nothing is.
#[test]
fn a_json_key_is_compared_with_dropped_rows() {
    let row = |a: i64, b: Value, j: Value| {
        Value::from(Tuple::from([("a", Value::from(a)), ("b", b), ("j", j)]))
    };
    // The kept rows have an `a` of 0, and NULL as `b`
    let table = |count: i64, b: &dyn Fn(i64) -> Value| {
        let rows = (0..count).map(|n| {
            row(
                n % 5,
                if n % 5 == 0 { Value::Null } else { b(n) },
                Value::Null,
            )
        });
        let last = row(4, Value::Null, Value::from("[1]"));
        Value::from(Bag::from(rows.chain([last]).collect::<Vec<_>>()))
    };
    let key = "COALESCE(JSON(t.j), t.b)";
    let order_by = [format!("t.a, {key}"), format!("{key} NULLS FIRST")];
    for order_by in &order_by {
        for strict in [false, true] {
            // The sorter first drops rows when it holds 8,192
            for count in [8_192, 9_000] {
                let values = table(count, &|n| Value::from(n));
                assert!(assert_same(&values, strict, order_by));
                let nulls = table(count, &|_| Value::Null);
                assert!(!assert_same(&nulls, strict, order_by));
            }
        }
    }
    // The rows that tie with the last on `a` have NULL, and others have a value
    let others = table(9_000, &|n| {
        if n % 5 == 4 {
            Value::Null
        } else {
            Value::from(n)
        }
    });
    assert!(!assert_same(&others, false, &order_by[0]));
    assert!(assert_same(&others, false, &order_by[1]));
}

/// NULL and MISSING are compared with nothing, so a value of type JSON beside only those is no error.
#[test]
fn a_json_key_beside_absent_ones_is_no_error() {
    let row = |n: i64, j: Value| Value::from(Tuple::from([("n", Value::from(n)), ("j", j)]));
    let nulls = (0..9_000).map(|n| row(n, Value::Null));
    let rows: Vec<_> = nulls.chain([row(9_000, Value::from("[1]"))]).collect();
    let table = Value::from(Bag::from(rows));
    for order_by in ["JSON(t.j)", "JSON(t.j) DESC", "1, JSON(t.j) NULLS LAST"] {
        assert!(!assert_same(&table, false, order_by), "{order_by}");
    }
}
