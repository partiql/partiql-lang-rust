//! GROUP BY in the VM aggregates a row as it reads it, except where a group needs its rows, as GROUP AS does. The two
//! ways give the same rows in the same order, and the same error.

use partiql_value::{tuple, Bag, List, Tuple, Value};
use rust_decimal::Decimal;

#[allow(dead_code)]
mod vm_runner;

const AGGREGATES: &str = "COUNT(*) AS c, COUNT(t.v) AS n, SUM(t.v) AS s, AVG(t.v) AS a, \
                          MIN(t.w) AS lo, MAX(t.w) AS hi";

/// Selects `aggregates` from `rows`, tuples of `k`, `v` and `w`, with and without GROUP AS.
#[track_caller]
fn assert_same(rows: &[(Value, Value, Value)], strict: bool, aggregates: &str, keys: &str) {
    let (keys, having) = keys.split_at(keys.find("HAVING").unwrap_or(keys.len()));
    let table = rows.iter().map(|(k, v, w)| {
        let mut row = Tuple::new();
        for (name, value) in [("k", k), ("v", v), ("w", w)] {
            if !matches!(value, Value::Missing) {
                row.insert(name, value.clone());
            }
        }
        Value::from(row)
    });
    let table = Value::from(Bag::from(table.collect::<Vec<_>>()));
    let run = |group_as: &str| {
        let query = format!("SELECT {aggregates} FROM g AS t {keys} {group_as} {having}");
        let mut rows = vec![];
        let (outcome, _) = vm_runner::run_vm_rows(&table, strict, 1_000, &query, &mut |row| {
            rows.push(format!("{row:?}"));
        });
        (rows, outcome.map(|_| ()))
    };
    let (read, kept) = (run(""), run("GROUP AS rows_of"));
    let differs = read.0.iter().zip(&kept.0).position(|(a, b)| a != b);
    if let Some(i) = differs {
        panic!("row {i}: {} but {}", read.0[i], kept.0[i]);
    }
    assert_eq!((read.0.len(), read.1), (kept.0.len(), kept.1));
}

/// Pseudo-random numbers, the same on every run.
fn numbers() -> impl FnMut(u64) -> u64 {
    let mut state = 7u64;
    move |below| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (state >> 33) % below
    }
}

/// Keys of every kind, some equal but written another way, and values whose sum depends on their order.
#[test]
fn rows_are_aggregated_as_the_records_are() {
    let mut below = numbers();
    let mut key = || {
        let n = below(12) as i64;
        match below(8) {
            0 => Value::from(n),
            1 => Value::from(n as f64),
            2 => Value::from(Decimal::new(n * 10, 1)),
            3 => Value::from(format!("k{n}")),
            // A NULL or a MISSING in a list. Both ways to aggregate must agree on whether they are one key
            4 => {
                let absent = [Value::Null, Value::Missing][n as usize % 2].clone();
                Value::from(List::from(vec![Value::from(n % 3), absent]))
            }
            5 => Value::from(tuple![("x", n % 3), ("y", 1.0)]),
            6 => Value::Null,
            _ => Value::Missing,
        }
    };
    let keys: Vec<Value> = (0..20_000).map(|_| key()).collect();
    let mut value = || match below(6) {
        0 => Value::from(below(1_000) as i64),
        1 => Value::from(Decimal::new(below(1_000) as i64, 2)),
        2 => Value::Null,
        3 => Value::Missing,
        _ => Value::from(below(1_000) as f64 / 7.0),
    };
    let values: Vec<Value> = (0..20_000).map(|_| value()).collect();
    let mut kept = || match below(5) {
        0 => Value::from(below(100) as i64),
        1 => Value::from(List::from(vec![Value::from(format!("l{}", below(100)))])),
        2 => Value::from(tuple![("a", format!("t{}", below(100)))]),
        _ => Value::from(format!("a longer string {}", below(1_000))),
    };
    let rows: Vec<_> = keys
        .into_iter()
        .zip(values)
        .map(|(k, v)| (k, v, kept()))
        .collect();
    // Strict mode refuses an attribute that is absent
    let present = |v: &Value| match v {
        Value::Missing => Value::Null,
        v => v.clone(),
    };
    let filled: Vec<_> = rows
        .iter()
        .map(|(k, v, w)| (present(k), present(v), w.clone()))
        .collect();
    for (strict, rows) in [(false, &rows), (true, &filled)] {
        assert_same(rows, strict, AGGREGATES, "GROUP BY t.k AS k");
        let columns = format!("k, {AGGREGATES}");
        assert_same(rows, strict, &columns, "GROUP BY t.k AS k");
        assert_same(rows, strict, "k, j", "GROUP BY t.k AS k, t.w AS j");
        assert_same(&[], strict, &columns, "GROUP BY t.k AS k");
    }
    assert_same(
        &rows,
        false,
        "ANY(t.v) AS y, EVERY(t.v) AS e",
        "GROUP BY t.k AS k",
    );
}

/// Keys that repeat, then many that do not, then rows of all of them. The VM stops looking for a row's group on the way,
/// and the groups it has keep their totals and take their later rows after them.
#[test]
fn a_group_takes_rows_as_they_are_read_and_then_from_records() {
    let few = (0..10_000).map(|i| i % 100);
    let many = 0..20_000;
    // 7,919 is prime, so this is another order of the same keys
    let again = (0..20_000).map(|i| i * 7_919 % 20_000);
    let row = |(i, k): (i64, i64)| {
        let v = match i % 3 {
            0 => Value::from(i),
            _ => Value::from(i as f64 / 7.0),
        };
        (Value::from(k), v, Value::from(format!("w{}", i % 1_000)))
    };
    let rows: Vec<_> = (0..).zip(few.chain(many).chain(again)).map(row).collect();
    let query = format!("k, {AGGREGATES}");
    assert_same(&rows, false, &query, "GROUP BY t.k AS k");
    // Every key is new
    assert_same(&rows[10_000..30_000], false, &query, "GROUP BY t.k AS k");
}

/// Keys in the order the VM sorts them, where each is next to those that are the same key written another way, and next
/// to those that are nearly so. Then the same keys in another order.
#[test]
fn sorted_keys_are_grouped_as_the_records_are() {
    let two = |n: i64| [Value::from(n), Value::from(n as f64)];
    let mut keys = vec![
        vec![Value::Missing, Value::Null, Value::Missing, Value::Null],
        vec![Value::from(f64::NAN), Value::from(-f64::NAN)],
        vec![Value::from(f64::NEG_INFINITY)],
        vec![Value::from(-0.0), Value::from(0), Value::from(0.0)],
        vec![Value::from(0.1), Value::from(0.1)],
    ];
    keys.extend((1..1_500).map(|n| {
        let decimal = Value::from(Decimal::new(n * 100, 2));
        two(n).into_iter().chain([decimal]).collect()
    }));
    keys.extend((0..300).map(|n| vec![Value::from(format!("key {n:03}"))]));
    keys.extend((0..300).map(|n| two(n).map(|n| Value::from(List::from(vec![n]))).into()));
    keys.extend((0..300).map(|n| {
        vec![
            Value::from(tuple![("x", n), ("y", 1)]),
            Value::from(tuple![("y", 1.0), ("x", n)]),
        ]
    }));
    keys.extend((0..300).map(|n| {
        let [a, b] = two(n);
        let bag = |items: Vec<Value>| Value::from(Bag::from(items));
        vec![
            bag(vec![a, Value::from("z")]),
            bag(vec![Value::from("z"), b]),
        ]
    }));
    // Six rows of each key, so the first rows end among the numbers
    let sorted: Vec<Value> = keys
        .iter()
        .flat_map(|same| same.iter().cycle().take(6).cloned())
        .collect();
    assert!(sorted.len() > 2 * 8_192 - 1_000);
    let again = (0..sorted.len()).map(|i| sorted[i * 7_919 % sorted.len()].clone());
    let row = |(i, k): (i64, Value)| (k, Value::from(i), Value::from(format!("w{}", i % 1_000)));
    let rows: Vec<_> = (0..)
        .zip(sorted.iter().cloned().chain(again))
        .map(row)
        .collect();
    let query = format!("k, {AGGREGATES}");
    assert_same(&rows[..sorted.len()], false, &query, "GROUP BY t.k AS k");
    assert_same(&rows, false, &query, "GROUP BY t.k AS k");
}

/// In strict mode the error is that of the first group in the order of the keys, and of its first bad row, whether that
/// is among the first rows or a later one.
#[test]
fn the_first_error_is_the_first_groups() {
    let row = |k: i64, v: Value| (Value::from(k), v, Value::from(0));
    let bad = [
        row(3, Value::from("a string")),
        row(2, Value::from(2)),
        row(2, Value::from(true)),
        row(2, Value::from(List::from(vec![]))),
        row(1, Value::from(1)),
    ];
    let good = |rows: i64| (0..rows).map(|i| row(i % 5, Value::from(i)));
    let early: Vec<_> = bad.iter().cloned().chain(good(10_000)).collect();
    let late: Vec<_> = good(10_000).chain(bad.iter().cloned()).collect();
    for rows in [&bad[..], &early, &late] {
        let query = "k, COUNT(*) AS c, SUM(t.v) AS s";
        assert_same(rows, true, query, "GROUP BY t.k AS k");
        assert_same(rows, false, query, "GROUP BY t.k AS k");
        // HAVING reads every group, so a later one still raises its error. With LIMIT none is read after the first.
        assert_same(rows, true, query, "GROUP BY t.k AS k HAVING k < 2");
        assert_same(rows, true, query, "GROUP BY t.k AS k HAVING TRUE LIMIT 1");
    }
}
