//! `TIME WITH TIME ZONE` values compare by their time of day in UTC, whatever their offsets:
//! `=`, `<` and `>`, `DISTINCT`, `GROUP BY`, `ORDER BY`, and values nested in lists.
//!
//! The time of day wraps at midnight: `23:30:00-02:00` is `01:30:00` UTC, so it equals
//! `01:30:00+00:00` and sorts before `23:00:00+00:00`.

use partiql_eval::plan::EvaluationMode;
use partiql_value::Value;

mod common;

/// Evaluates `query` in both modes, which must agree.
#[track_caller]
fn eval(query: &str) -> Value {
    let run = |mode| common::eval_query(query, mode).expect("eval").result;
    let (permissive, strict) = (run(EvaluationMode::Permissive), run(EvaluationMode::Strict));
    assert_eq!(
        format!("{permissive:?}"),
        format!("{strict:?}"),
        "{query}: modes differ"
    );
    permissive
}

#[track_caller]
fn assert_eval(query: &str, expected: Value) {
    assert_eq!(eval(query), expected, "{query}");
}

#[track_caller]
fn assert_debug(query: &str, expected: &str) {
    assert_eq!(format!("{:?}", eval(query)), expected, "{query}");
}

#[track_caller]
fn assert_rows(query: &str, expected: usize) {
    match eval(query) {
        Value::Bag(b) => assert_eq!(b.len(), expected, "{query}: {b:?}"),
        Value::List(l) => assert_eq!(l.len(), expected, "{query}: {l:?}"),
        other => panic!("{query}: expected a collection, got {other:?}"),
    }
}

fn tz(t: &str) -> String {
    format!("TIME WITH TIME ZONE '{t}'")
}

/// `l op r` for each of `=`, `<` and `>`, against what each should give.
#[track_caller]
fn assert_compare(l: &str, r: &str, eq: bool, lt: bool, gt: bool) {
    let (l, r) = (tz(l), tz(r));
    assert_eval(&format!("{l} = {r}"), Value::from(eq));
    assert_eval(&format!("{l} <> {r}"), Value::from(!eq));
    assert_eval(&format!("{l} < {r}"), Value::from(lt));
    assert_eval(&format!("{l} > {r}"), Value::from(gt));
    assert_eval(&format!("{l} <= {r}"), Value::from(lt || eq));
    assert_eval(&format!("{l} >= {r}"), Value::from(gt || eq));
}

#[test]
fn compare_by_utc_time() {
    // `10:00:00+01:00` is `09:00:00` UTC.
    assert_compare("10:00:00+01:00", "09:00:00+00:00", true, false, false);
    assert_compare("10:00:00+01:00", "11:00:00+00:00", false, true, false);
    assert_compare("10:00:00+01:00", "08:30:00+00:00", false, false, true);
    assert_compare("10:00:00+01:00", "10:30:00+00:00", false, true, false);
    assert_compare("09:00:00-05:30", "14:30:00+00:00", true, false, false);
    assert_compare("10:00:00+01:00", "10:00:00+01:00", true, false, false);
}

#[test]
fn compare_wraps_at_midnight() {
    // `23:30:00-02:00` is `01:30:00` UTC on the next day.
    assert_compare("23:30:00-02:00", "01:30:00+00:00", true, false, false);
    assert_compare("23:30:00-02:00", "23:00:00+00:00", false, true, false);
    assert_compare("23:30:00-02:00", "01:00:00+00:00", false, false, true);
    // `00:30:00+02:00` is `22:30:00` UTC on the day before.
    assert_compare("00:30:00+02:00", "22:30:00+00:00", true, false, false);
    assert_compare("00:30:00+02:00", "01:00:00+00:00", false, false, true);
    // The example in the datetime RFC draft: `17:00:00-07:00` is midnight UTC.
    assert_compare("17:00:00-07:00", "00:00:00+00:00", true, false, false);
}

#[test]
fn distinct_by_utc_time() {
    let q =
        |a: &str, b: &str| format!("SELECT DISTINCT VALUE x FROM <<{}, {}>> AS x", tz(a), tz(b));
    assert_rows(&q("10:00:00+01:00", "09:00:00+00:00"), 1);
    assert_rows(&q("23:30:00-02:00", "01:30:00+00:00"), 1);
    assert_rows(&q("10:00:00+01:00", "10:00:00+00:00"), 2);
}

#[test]
fn group_by_utc_time() {
    let q = |a: &str, b: &str| {
        format!(
            "SELECT VALUE COUNT(*) FROM <<{}, {}>> AS x GROUP BY x",
            tz(a),
            tz(b)
        )
    };
    assert_debug(&q("10:00:00+01:00", "09:00:00+00:00"), "<<2>>");
    assert_debug(&q("23:30:00-02:00", "01:30:00+00:00"), "<<2>>");
    assert_debug(&q("10:00:00+01:00", "10:00:00+00:00"), "<<1, 1>>");
}

#[test]
fn order_by_utc_time() {
    // `10:00:00+01:00` is `09:00:00` UTC, so it sorts first.
    let q = format!(
        "SELECT VALUE x FROM <<{}, {}, {}>> AS x ORDER BY x",
        tz("10:30:00+00:00"),
        tz("10:00:00+01:00"),
        tz("09:30:00+00:00")
    );
    assert_debug(
        &q,
        "[TIME WITH TIME ZONE '10:00:00.0 +01:00:00', \
         TIME WITH TIME ZONE '9:30:00.0 +00:00:00', \
         TIME WITH TIME ZONE '10:30:00.0 +00:00:00']",
    );
    // Wrapping at midnight: `23:30:00-02:00` is `01:30:00` UTC.
    let q = format!(
        "SELECT VALUE x FROM <<{}, {}, {}>> AS x ORDER BY x DESC",
        tz("23:00:00+00:00"),
        tz("23:30:00-02:00"),
        tz("01:00:00+00:00")
    );
    assert_debug(
        &q,
        "[TIME WITH TIME ZONE '23:00:00.0 +00:00:00', \
         TIME WITH TIME ZONE '23:30:00.0 -02:00:00', \
         TIME WITH TIME ZONE '1:00:00.0 +00:00:00']",
    );
}

#[test]
fn nested_in_lists() {
    let l = |t: &str| format!("[{}]", tz(t));
    assert_eval(
        &format!("{} = {}", l("10:00:00+01:00"), l("09:00:00+00:00")),
        Value::from(true),
    );
    assert_eval(
        &format!("{} = {}", l("23:30:00-02:00"), l("01:30:00+00:00")),
        Value::from(true),
    );
    assert_eval(
        &format!("{} = {}", l("10:00:00+01:00"), l("10:00:00+00:00")),
        Value::from(false),
    );
    assert_eval(
        &format!("{} < {}", l("10:00:00+01:00"), l("09:30:00+00:00")),
        Value::from(true),
    );
    let distinct =
        |a: &str, b: &str| format!("SELECT DISTINCT VALUE x FROM <<{}, {}>> AS x", l(a), l(b));
    assert_rows(&distinct("10:00:00+01:00", "09:00:00+00:00"), 1);
    assert_rows(&distinct("23:30:00-02:00", "01:30:00+00:00"), 1);
    assert_rows(&distinct("10:00:00+01:00", "10:00:00+00:00"), 2);
    let group = |a: &str, b: &str| {
        format!(
            "SELECT VALUE COUNT(*) FROM <<{}, {}>> AS x GROUP BY x",
            l(a),
            l(b)
        )
    };
    assert_debug(&group("10:00:00+01:00", "09:00:00+00:00"), "<<2>>");
    assert_debug(&group("23:30:00-02:00", "01:30:00+00:00"), "<<2>>");
}

#[test]
fn timestamps_with_time_zone_are_unchanged() {
    let ts = |t: &str| format!("TIMESTAMP WITH TIME ZONE '{t}'");
    assert_eval(
        &format!(
            "{} = {}",
            ts("2026-01-01 10:00:00+01:00"),
            ts("2026-01-01 09:00:00+00:00")
        ),
        Value::from(true),
    );
    assert_rows(
        &format!(
            "SELECT DISTINCT VALUE x FROM <<{}, {}>> AS x",
            ts("2026-01-01 10:00:00+01:00"),
            ts("2026-01-01 09:00:00+00:00")
        ),
        1,
    );
}
