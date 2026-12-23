//! A port of PLK 1.9.0's `JsonPathEvaluatorTest`
//! (`partiql-spi/src/test/kotlin/org/partiql/spi/internal/value/json/path/JsonPathEvaluatorTest.kt`): the General
//! Rules of SQL:2023 §9.46 in lax and strict mode. The table keeps PLK's rows in PLK's order, so a diff against
//! PLK's file shows any drop. PLK's file has no item method rows; those are in `JsonPathMethodsTest`.
//!
//! Adapted:
//! - "an interrupt stops a long run" becomes a budget test: PLR has no cancellation, and the same run stops at
//!   the work budget instead.
//! - "the input must be a value of type JSON, and every variable bound" checks types the Rust signature already
//!   fixes. Its variable half becomes a `bind` test.
//! - "the arithmetic failure keeps the PartiQL error as its cause" checks `PathStatus::cause`.
//! - The `assertTimeoutPreemptively` limits stay at PLK's 30 s.

mod common;

use std::time::{Duration, Instant};

use common::eval::{json, outcome, run, run_limits, run_vars};
use partiql_json::num::NumericCause;
use partiql_json::path::{
    compile, EvalError, PassingValue, PathLimits, PathScratch, SqlState, MAX_DEPTH, MAX_NESTING,
};
use partiql_json::{JsonError, JsonLimit};
use partiql_json_item::{JsonBuilder, JsonDate, JsonItem, JsonTime};

/// The RFC's sample document.
const P: &str = r#"{"id": 7, "customer": {"name": "Bob", "Tier": "gold"},
            "items": [{"sku": "A1", "price": 10.5}, {"sku": "B2", "price": 4}], "note": null}"#;

/// Each path in lax and strict mode, over a document, and the expected sequence or SQLSTATE.
const CASES: &[(&str, &str, &str)] = &[
    // The RFC's examples
    ("lax $.id", P, "(7)"),
    ("lax $.customer.name", P, "(\"Bob\")"),
    ("lax $.note", P, "(null)"),
    ("lax $.age", P, "()"),
    ("strict $.age", P, "error 2203A"),
    (
        "lax $.customer",
        P,
        "({\"name\":\"Bob\",\"Tier\":\"gold\"})",
    ),
    ("lax $.items[*].sku", P, "(\"A1\" \"B2\")"),
    ("lax $.items[*].price", P, "(10.5d3,1 4)"),
    ("lax $.items[1].sku", P, "(\"B2\")"),
    ("lax $.customer.tier", P, "()"), // keys are case sensitive
    ("lax $.customer.Tier", P, "(\"gold\")"),
    // Context variable and literals
    ("lax $", "1", "(1)"),
    ("strict $", "[1,2]", "([1,2])"),
    ("lax 1", "{}", "(1)"),
    ("lax \"a\"", "{}", "(\"a\")"),
    ("lax null", "{}", "(null)"),
    ("lax true", "{}", "(true)"),
    ("lax 0x10", "{}", "(16)"),
    ("lax 1.5e2", "{}", "(150.0e)"),
    // Member accessor: lax unwraps arrays, and skips what isn't an object
    ("lax $.a", "[{\"a\":1},{\"a\":2},3,{\"b\":4}]", "(1 2)"),
    ("strict $.a", "[{\"a\":1},{\"a\":2}]", "error 2203A"),
    ("strict $.a", "{\"a\":[1,2]}", "([1,2])"),
    ("lax $.a", "1", "()"),
    ("strict $.a", "1", "error 2203A"),
    ("strict $.a", "null", "error 2203A"),
    ("lax $.a.b", "{\"a\":[{\"b\":1},{\"b\":2}]}", "(1 2)"),
    ("lax $.a", "[[{\"a\":1}]]", "()"), // Unwrap goes one level only
    ("lax $.\"a b\"", "{\"a b\":1}", "(1)"),
    ("lax $.\"\"", "{\"\":1}", "(1)"),
    // UA075: a repeated key gives its first member; IA071: no error
    ("lax $.a", "{\"a\":1,\"a\":2}", "(1)"),
    ("strict $.a", "{\"a\":1,\"a\":2}", "(1)"),
    // Wildcard member accessor
    ("lax $.*", "{\"a\":1,\"b\":[2]}", "(1 [2])"),
    ("lax $.*", "[{\"a\":1},{\"b\":2},3]", "(1 2)"),
    ("strict $.*", "[{\"a\":1}]", "error 2203C"),
    ("strict $.*", "{\"a\":1,\"a\":2}", "(1 2)"), // UA058: every member
    ("lax $.*", "{}", "()"),
    // Array accessor: lax wraps what isn't an array
    ("lax $[0]", "[1,2,3]", "(1)"),
    ("lax $[2]", "[1,2,3]", "(3)"),
    ("lax $[last]", "[1,2,3]", "(3)"),
    ("lax $[last - 1]", "[1,2,3]", "(2)"),
    ("lax $[0 to 1]", "[1,2,3]", "(1 2)"),
    ("lax $[1 to last]", "[1,2,3]", "(2 3)"),
    ("lax $[2, 0, 1 to 2]", "[1,2,3]", "(3 1 2 3)"),
    ("lax $[0]", "5", "(5)"),
    ("lax $[0]", "{\"a\":1}", "({\"a\":1})"),
    ("lax $[1]", "5", "()"),
    ("strict $[0]", "5", "error 22039"),
    ("strict $[0]", "{\"a\":1}", "error 22039"),
    ("lax $[3]", "[1,2,3]", "()"),
    ("strict $[3]", "[1,2,3]", "error 22033"),
    ("lax $[-1]", "[1,2,3]", "()"),
    ("strict $[-1]", "[1,2,3]", "error 22033"),
    ("lax $[1 to 5]", "[1,2,3]", "(2 3)"),
    ("strict $[1 to 5]", "[1,2,3]", "error 22033"),
    ("lax $[2 to 1]", "[1,2,3]", "()"),
    ("strict $[2 to 1]", "[1,2,3]", "error 22033"),
    ("lax $[last]", "[]", "()"),
    ("strict $[last]", "[]", "error 22033"),
    ("lax $[100000000000]", "[1]", "()"),
    ("lax $[-100000000000000000000 to 0]", "[1]", "(1)"),
    // IA073: a fraction is truncated toward zero
    ("lax $[1.7]", "[1,2,3]", "(2)"),
    ("lax $[0.5]", "[1,2,3]", "(1)"),
    ("lax $[-0.5]", "[1,2,3]", "(1)"),
    ("lax $[1.9e0]", "[1,2,3]", "(2)"),
    // A subscript must be one number
    ("lax $[\"0\"]", "[1]", "error 22033"),
    ("lax $[$]", "[1]", "error 22033"),
    ("lax $[$[*]]", "[0,1]", "error 22033"),
    ("lax $[null]", "[1]", "error 22033"),
    ("lax $.a[$.i]", "{\"a\":[1,2],\"i\":1}", "(2)"),
    ("lax $.a[$.i]", "{\"a\":[1,2],\"i\":[1]}", "error 22033"),
    // "last" is the last index of the innermost array accessor
    ("lax $[$[last]]", "[0,1,2]", "(2)"),
    ("lax $[last][last]", "[[1,2],[3,4,5]]", "(5)"),
    ("lax $[0][1]", "[[1,2],[3]]", "(2)"),
    ("lax $[*][0]", "[[1,2],[3],4]", "(1 3 4)"),
    ("strict $[*][0]", "[[1,2],[3],4]", "error 22039"),
    // Wildcard array accessor
    ("lax $[*]", "[1,[2],3]", "(1 [2] 3)"),
    ("lax $[*]", "7", "(7)"),
    ("strict $[*]", "7", "error 22039"),
    ("lax $[*]", "[]", "()"),
    // Arithmetic
    ("lax 1 + 2 * 3", "{}", "(7)"),
    ("lax 7 / 2", "{}", "(3)"), // PartiQL's integer division
    ("lax 7.0 / 2", "{}", "(3.500000000000d13,12)"), // PartiQL's DECIMAL division scale
    ("lax 7 % 3", "{}", "(1)"),
    ("lax -7 % 3", "{}", "(-1)"),
    ("lax 1 / 0", "{}", "error 22012"),
    ("lax 1.5 / 0", "{}", "error 22012"),
    ("lax 1 % 0", "{}", "error 22012"),
    ("lax 2147483647 + 1", "{}", "error 22003"), // INTEGER overflow, as in PartiQL
    ("lax 2147483648 + 1", "{}", "(2147483649L)"), // a BIGINT literal plus an INTEGER
    ("lax $ + 1", "2147483647", "error 22003"),
    ("lax $ * 2", "9223372036854775807", "error 22003"),
    ("lax $ * 2", "1e308", "error 22003"),
    ("lax 1 + 1.5", "{}", "(2.5d12,1)"),
    ("lax 1 + 1e0", "{}", "(2.0e)"),
    ("lax $.a + $.b", "{\"a\":1,\"b\":2}", "(3)"),
    ("lax $.a * 2", "{\"a\":[3]}", "(6)"), // * unwraps in lax mode
    ("strict $.a * 2", "{\"a\":[3]}", "error 22038"),
    ("lax $.a + 1", "{\"a\":[3]}", "error 22038"), // + doesn't (GR 11j)
    ("lax $[*] + 1", "[1,2]", "error 22038"),
    ("lax $.x + 1", "{}", "error 22038"),
    ("lax \"a\" + 1", "{}", "error 22038"),
    ("lax $.a * 2", "{\"a\":[1,2]}", "error 22038"),
    ("lax -$", "3", "(-3)"),
    ("lax -$[*]", "[1,2.5,-3]", "(-1 -2.5d2,1 3)"),
    ("lax +$[*]", "[1,2]", "(1 2)"),
    ("strict -$", "[1,2]", "error 2203B"),
    ("lax -$", "[1,2]", "(-1 -2)"),
    ("lax -$", "\"a\"", "error 2203B"),
    ("lax +$", "\"a\"", "error 2203B"),
    ("lax -$.x", "{}", "()"),
    ("lax -$", "-2147483648", "error 22003"),
    ("lax -2147483648", "{}", "(-2147483648L)"),
    // The other integer boundaries, as PartiQL's own operators check them.
    ("lax -$", "-9223372036854775808", "error 22003"),
    ("lax -$", "9223372036854775807", "(-9223372036854775807L)"),
    ("lax $ - 1", "-2147483648", "error 22003"),
    ("lax $ / -1", "-2147483648", "error 22003"),
    ("lax $ % -1", "-2147483648", "(0)"),
    ("lax $ + 1", "9223372036854775807", "error 22003"),
    ("lax $ / -1", "-9223372036854775808", "error 22003"),
    // Filters
    ("lax $.items[*] ? (@.price > 5).sku", P, "(\"A1\")"),
    ("lax $.items ? (@.price > 5).sku", P, "(\"A1\")"), // lax unwraps before filtering
    ("strict $.items ? (@.price > 5).sku", P, "()"),    // the array itself has no price
    ("strict $.items[*] ? (@.price > 5).sku", P, "(\"A1\")"),
    ("lax $[*] ? (@ == 1)", "[1,2,1]", "(1 1)"),
    ("lax $[*] ? (@ != 1)", "[1,2,null,\"1\"]", "(2 null)"),
    ("lax $[*] ? (@ <> 1)", "[1,2]", "(2)"),
    ("lax $[*] ? (@ < 2)", "[1,2,3]", "(1)"),
    ("lax $[*] ? (@ <= 2)", "[1,2,3]", "(1 2)"),
    ("lax $[*] ? (@ > 2)", "[1,2,3]", "(3)"),
    ("lax $[*] ? (@ >= 2)", "[1,2,3]", "(2 3)"),
    (
        "lax $[*] ? (@ == 1.0)",
        "[1,1.00,1e0,2]",
        "(1 1.00d3,2 1.0e)",
    ),
    // Numbers compare by numeric value (8.2 GR 2): the double 0.1e0 is a little more than the exact 0.1.
    ("lax $ ? (@ == 0.1)", "0.1e0", "()"),
    ("lax $ ? (@ > 0.1)", "0.1e0", "(0.1e)"),
    ("lax $ ? (@ - 0.1 == 0)", "0.1e0", "(0.1e)"),
    ("lax $[*] ? (@ == \"a\")", "[\"a\",\"A\",\"a \"]", "(\"a\")"),
    (
        "lax $[*] ? (@ < \"b\")",
        "[\"a\",\"B\",\"c\",\"\"]",
        "(\"a\" \"B\" \"\")",
    ),
    ("lax $[*] ? (@ == true)", "[true,false,1]", "(true)"),
    ("lax $[*] ? (@ < true)", "[true,false]", "(false)"),
    ("lax $[*] ? (@ == null)", "[null,0,\"\",false]", "(null)"),
    ("lax $[*] ? (@ <= null)", "[null,0]", "(null)"),
    ("lax $[*] ? (@ < null)", "[null,0]", "()"),
    ("lax $[*] ? (@ != null)", "[null,0,[1]]", "(0 1)"), // lax unwraps [1] before filtering
    ("strict $[*] ? (@ != null)", "[null,0,[1]]", "(0 [1])"), // null is comparable with anything
    // Not comparable: Unknown, so the item is dropped in both modes
    ("strict $[*] ? (@ == 1)", "[\"1\",[1],{\"a\":1},true]", "()"),
    ("lax $[*] ? (@ > \"a\")", "[1,\"b\"]", "(\"b\")"),
    // Lax unwraps the operands: an array matches if any element does
    ("lax $ ? (@.a == 2)", "{\"a\":[1,2]}", "({\"a\":[1,2]})"),
    ("strict $ ? (@.a == 2)", "{\"a\":[1,2]}", "()"),
    ("lax $ ? (@.a[*] == 2)", "{\"a\":[1,2]}", "({\"a\":[1,2]})"),
    (
        "strict $ ? (@.a[*] == 2)",
        "{\"a\":[1,2]}",
        "({\"a\":[1,2]})",
    ),
    // UA073: lax stops at a match, strict at an error
    (
        "lax $ ? (@.a[*] == 2)",
        "{\"a\":[\"x\",2]}",
        "({\"a\":[\"x\",2]})",
    ),
    ("strict $ ? (@.a[*] == 2)", "{\"a\":[\"x\",2]}", "()"),
    ("strict $ ? (@.a[*] == 2)", "{\"a\":[2,\"x\"]}", "()"),
    (
        "lax $ ? ((@.a[*] == 2) is unknown)",
        "{\"a\":[\"x\"]}",
        "({\"a\":[\"x\"]})",
    ),
    // An error in an operand is Unknown, not an error
    ("strict $ ? (@.b == 1)", "{\"a\":1}", "()"),
    (
        "strict $ ? ((@.b == 1) is unknown)",
        "{\"a\":1}",
        "({\"a\":1})",
    ),
    ("lax $ ? (@ + 1 == 2)", "[1,\"a\"]", "(1)"),
    ("lax $ ? (1 / @ > 0)", "[0,1]", "(1)"),
    // exists
    ("lax $.items ? (exists (@.sku)).sku", P, "(\"A1\" \"B2\")"),
    ("lax $ ? (exists (@.x))", "{\"a\":1}", "()"),
    ("lax $ ? (exists (@.a))", "{\"a\":null}", "({\"a\":null})"),
    ("strict $ ? (exists (@.x))", "{\"a\":1}", "()"),
    (
        "strict $ ? ((exists (@.x)) is unknown)",
        "{\"a\":1}",
        "({\"a\":1})",
    ),
    ("lax $ ? ((exists (@.x)) is unknown)", "{\"a\":1}", "()"),
    // starts with
    (
        "lax $[*] ? (@ starts with \"ab\")",
        "[\"abc\",\"ab\",\"a\",\"xab\",1]",
        "(\"abc\" \"ab\")",
    ),
    (
        "lax $[*] ? (@ starts with \"\")",
        "[\"\",\"a\",1]",
        "(\"\" \"a\")",
    ),
    (
        "lax $ ? (@ starts with \"a\")",
        "[\"x\",1,\"ab\"]",
        "(\"ab\")",
    ),
    ("strict $ ? (@[*] starts with \"a\")", "[\"ab\",1]", "()"),
    // starts with a string the path computes: a `.keyvalue()` key, a `.type()` name and a `.string()` result
    (
        "lax $.keyvalue() ? (@.key starts with \"ab\").value",
        "{\"abc\":1,\"x\":2}",
        "(1)",
    ),
    (
        "lax $[*] ? (@.type() starts with \"s\")",
        "[\"a\",1]",
        "(\"a\")",
    ),
    (
        "lax $[*] ? (@.string() starts with \"1\")",
        "[12,3]",
        "(12)",
    ),
    (
        "lax $ ? (@.a[*] starts with \"a\")",
        "{\"a\":[1,\"ab\"]}",
        "({\"a\":[1,\"ab\"]})",
    ),
    (
        "strict $ ? (@.a[*] starts with \"a\")",
        "{\"a\":[1,\"ab\"]}",
        "()",
    ),
    // Boolean operators, with three-valued logic
    ("lax $[*] ? (@ > 1 && @ < 3)", "[1,2,3]", "(2)"),
    ("lax $[*] ? (@ < 2 || @ > 2)", "[1,2,3]", "(1 3)"),
    ("lax $[*] ? (!(@ == 2))", "[1,2,3]", "(1 3)"),
    ("lax $[*] ? (!(@ == 2))", "[\"a\",2]", "()"), // !Unknown is Unknown
    (
        "lax $[*] ? (@ == 2 || @ == \"a\")",
        "[\"a\",2]",
        "(\"a\" 2)",
    ),
    (
        "lax $[*] ? ((@ == 1) is unknown)",
        "[\"a\",1,null]",
        "(\"a\")",
    ),
    (
        "lax $[*] ? ((@ > 0 && @ < 2) is unknown)",
        "[1,\"a\",5]",
        "(\"a\")",
    ),
    ("lax $[*] ? ((@ < 0 && @ == \"x\") is unknown)", "[1]", "()"), // False && Unknown is False
    ("lax $[*] ? ((@ > 0 || @ == \"x\") is unknown)", "[1]", "()"), // True || Unknown is True
    (
        "lax $[*] ? ((@ < 0 || @ == \"x\") is unknown)",
        "[1]",
        "(1)",
    ),
    // @ is the innermost filter's item
    (
        "lax $[*] ? (@.a[*] ? (@ > 1) == 2)",
        "[{\"a\":[1,2]},{\"a\":[3]}]",
        "({\"a\":[1,2]})",
    ),
    ("lax $[*] ? (exists (@ ? (@ > 1)))", "[1,2,3]", "(2 3)"),
    // Chained filters and steps after a filter
    ("lax $[*] ? (@ > 1) ? (@ < 3)", "[1,2,3]", "(2)"),
    ("lax $.items[*] ? (@.price < 5).sku", P, "(\"B2\")"),
    ("lax $[*] ? (@ == $[0])", "[1,2,1]", "(1 1)"),
];

#[test]
fn runs_a_path() {
    let mut failures = Vec::new();
    for (path, input, expected) in CASES {
        let got = run(path, input);
        if got != *expected {
            failures.push(format!(
                "{path} over {input}: expected {expected}, got {got}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} rows differ:\n{}",
        failures.len(),
        CASES.len(),
        failures.join("\n")
    );
}

fn string(s: &str) -> JsonItem {
    let mut b = JsonBuilder::new();
    b.string(s).unwrap();
    b.finish().unwrap()
}

#[test]
fn named_variables_are_bound_from_the_passing_clause() {
    let one = json("1");
    let p = json(P);
    let empty = json("{}");
    assert_eq!(
        run_vars("lax $.items[$i].sku", &p, &[("i", Some(&one))]),
        "(\"B2\")"
    );
    let s = json("{\"a\": 5}");
    assert_eq!(run_vars("lax $s.a", &empty, &[("s", Some(&s))]), "(5)");
    // A string that holds JSON text is a string, not an object.
    let text = string("{\"a\": 5}");
    assert_eq!(run_vars("lax $s.a", &empty, &[("s", Some(&text))]), "()");
    assert_eq!(run_vars("lax $n", &empty, &[("n", None)]), "()");
    let null = json("null");
    assert_eq!(run_vars("lax $n", &empty, &[("n", Some(&null))]), "(null)");
    let ab = json("[\"ab\",\"b\"]");
    let a = string("a");
    assert_eq!(
        run_vars("lax $[*] ? (@ starts with $p)", &ab, &[("p", Some(&a))]),
        "(\"ab\")"
    );
    // A starts with variable that isn't one string is Unknown.
    let just_ab = json("[\"ab\"]");
    assert_eq!(
        run_vars(
            "lax $[*] ? (@ starts with $p)",
            &just_ab,
            &[("p", Some(&one))]
        ),
        "()"
    );
    for (path, passing, expected) in [
        (
            "lax $[*] ? ((@ starts with $p) is unknown)",
            Some(&one),
            "(\"ab\")",
        ),
        // A SQL NULL or MISSING argument is an empty sequence: it compares as False, is Unknown to `starts with`, and
        // is no number
        ("lax $[*] ? ((@ == $p) is unknown)", None, "()"),
        ("lax $[*] ? (!(@ == $p))", None, "(\"ab\")"),
        (
            "lax $[*] ? ((@ starts with $p) is unknown)",
            None,
            "(\"ab\")",
        ),
        ("lax $p + 1", None, "error 22038"),
    ] {
        assert_eq!(
            run_vars(path, &just_ab, &[("p", passing)]),
            expected,
            "{path}"
        );
    }
    assert_eq!(run_vars("lax $$", &empty, &[("$", Some(&one))]), "(1)");
}

fn date(year: i16, month: u8, day: u8) -> JsonDate {
    JsonDate { year, month, day }
}

fn time(hour: u8) -> JsonTime {
    JsonTime {
        hour,
        minute: 0,
        second: 0,
        nanosecond: 0,
    }
}

fn item(f: impl FnOnce(&mut JsonBuilder)) -> JsonItem {
    let mut b = JsonBuilder::new();
    f(&mut b);
    b.finish().unwrap()
}

fn count(r: &str) -> usize {
    let inner = r.trim_start_matches('(').trim_end_matches(')');
    if inner.is_empty() {
        0
    } else {
        inner.split(' ').count()
    }
}

#[test]
fn datetime_scalars_compare_with_the_same_kind() {
    let d1 = item(|b| b.date(date(2024, 1, 1)).unwrap());
    let d2 = item(|b| b.date(date(2024, 6, 1)).unwrap());
    let input = item(|b| {
        b.begin_array().unwrap();
        b.date(date(2024, 1, 1)).unwrap();
        b.date(date(2024, 6, 1)).unwrap();
        b.string("2024-01-01").unwrap();
        b.end().unwrap();
    });
    assert_eq!(
        count(&run_vars(
            "lax $[*] ? (@ < $d)",
            &input,
            &[("d", Some(&d2))]
        )),
        1
    );
    assert_eq!(
        count(&run_vars(
            "lax $[*] ? (@ == $d)",
            &input,
            &[("d", Some(&d1))]
        )),
        1
    );
    // TIME WITH TIME ZONE compares instants: 10:00+02:00 is 08:00Z.
    let t1 = item(|b| b.time(time(10), Some(120)).unwrap());
    let t2 = item(|b| b.time(time(8), Some(0)).unwrap());
    assert_eq!(
        count(&run_vars("lax $ ? (@ == $t)", &t1, &[("t", Some(&t2))])),
        1
    );
    // A date and a time aren't comparable.
    let t = item(|b| b.time(time(12), None).unwrap());
    assert_eq!(
        count(&run_vars("lax $ ? (@ == $t)", &d1, &[("t", Some(&t))])),
        0
    );
    assert_eq!(
        count(&run_vars(
            "lax $ ? ((@ == $t) is unknown)",
            &d1,
            &[("t", Some(&t))]
        )),
        1
    );
}

#[test]
fn timestamps_compare_by_fields_and_by_instant() {
    let ts =
        |d: u8, h: u8, o: Option<i16>| item(|b| b.timestamp(date(2024, 1, d), time(h), o).unwrap());
    let a = ts(1, 23, None);
    let b = ts(2, 0, None);
    assert_eq!(
        count(&run_vars("lax $ ? (@ < $t)", &a, &[("t", Some(&b))])),
        1
    );
    // 2024-01-02T01:00+02:00 is 2024-01-01T23:00Z.
    let x = ts(2, 1, Some(120));
    let y = ts(1, 23, Some(0));
    assert_eq!(
        count(&run_vars("lax $ ? (@ == $t)", &x, &[("t", Some(&y))])),
        1
    );
}

#[test]
fn a_datetime_with_and_without_a_time_zone_is_not_supported_yet() {
    let t = item(|b| b.time(time(12), None).unwrap());
    let tz = item(|b| b.time(time(12), Some(0)).unwrap());
    assert_eq!(
        run_vars("lax $ ? (@ == $t)", &t, &[("t", Some(&tz))]),
        "fatal FEATURE_NOT_SUPPORTED"
    );
    let ts = item(|b| b.timestamp(date(2024, 1, 1), time(12), None).unwrap());
    let tstz = item(|b| b.timestamp(date(2024, 1, 1), time(12), Some(0)).unwrap());
    // A fatal error is not caught by `is unknown`.
    assert_eq!(
        run_vars("lax $ ? ((@ == $t) is unknown)", &ts, &[("t", Some(&tstz))]),
        "fatal FEATURE_NOT_SUPPORTED"
    );
}

#[test]
fn strings_compare_by_code_point() {
    // U+FF5E is less than U+1F600 by code point, but greater by UTF-16 unit.
    assert_eq!(
        run(
            "lax $[*] ? (@ < \"\u{1F600}\")",
            "[\"\\uFF5E\",\"\\uD83D\\uDE00\"]"
        ),
        "(\"\u{FF5E}\")"
    );
}

fn eval(path: &str, input: &JsonItem, limits: &PathLimits) -> Result<(String, u64), EvalError> {
    let p = compile(path, &[]).unwrap();
    let bound = p.bind(&[]).unwrap();
    let mut scratch = PathScratch::new();
    let r = p.evaluate(&bound, &mut scratch, input.view(), &[], limits)?;
    let steps = r.steps();
    Ok((common::eval::render_result(&r), steps))
}

#[test]
fn an_arithmetic_failure_keeps_the_numeric_cause() {
    let e = eval("lax 1 / 0", &json("{}"), &PathLimits::default()).unwrap_err();
    let s = e.status().expect("a status");
    assert_eq!(s.state(), SqlState::DivisionByZero);
    assert_eq!(s.cause(), Some(NumericCause::DivisionByZero));
    let e = eval("lax 2147483647 + 1", &json("{}"), &PathLimits::default()).unwrap_err();
    assert_eq!(e.status().unwrap().cause(), Some(NumericCause::OutOfRange));
    assert!(!e.is_fatal());
}

#[test]
fn one_scratch_runs_the_path_for_many_inputs() {
    let p = compile("lax $.a", &[]).unwrap();
    let bound = p.bind(&[]).unwrap();
    let mut scratch = PathScratch::new();
    let mut out = Vec::new();
    for doc in ["{\"a\":1}", "{\"a\":2}"] {
        let doc = json(doc);
        let r = p
            .evaluate(
                &bound,
                &mut scratch,
                doc.view(),
                &[],
                &PathLimits::default(),
            )
            .unwrap();
        out.push(common::eval::render_result(&r));
    }
    assert_eq!(out, ["(1)", "(2)"]);
}

fn on_thread(stack: usize, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(stack)
        .spawn(f)
        .unwrap()
        .join()
        .expect("the thread panicked");
}

#[test]
fn a_path_at_the_depth_limit_runs_on_a_256_kb_thread_stack() {
    on_thread(256 * 1024, || {
        let depth = MAX_DEPTH - 1;
        let text = format!("{}1{}", "{\"a\":".repeat(200), "}".repeat(200));
        assert_eq!(run(&format!("lax ${}", ".a".repeat(200)), &text), "(1)");
        assert_eq!(run(&format!("lax ${}", ".a".repeat(depth)), &text), "()");
        assert_eq!(
            run(&format!("lax 1{}", " + 1".repeat(depth / 2)), "{}"),
            format!("({})", depth / 2 + 1)
        );
    });
}

#[test]
fn a_path_at_the_nesting_limit_runs_on_a_512_kb_thread_stack() {
    on_thread(512 * 1024, || {
        let n = MAX_NESTING;
        let paths = [
            format!(
                "lax ${}{}",
                " ? (exists(@".repeat(n / 2),
                "))".repeat(n / 2)
            ),
            format!("lax {}${}", "(".repeat(n), ")".repeat(n)),
            format!("lax ${}[0]{}", "[$".repeat(n - 1), "]".repeat(n - 1)),
        ];
        for p in &paths {
            let r = run(p, "[0]");
            assert!(r.starts_with('('), "{p}: {r}");
        }
    });
}

/// The run above needs about 312 KB in a debug build. This tighter stack fails when the frames grow, before
/// the 512 KB one does.
#[test]
fn a_filter_at_the_nesting_limit_runs_on_a_384_kb_thread_stack() {
    on_thread(384 * 1024, || {
        let half = MAX_NESTING / 2;
        let path = format!("lax ${}{}", " ? (exists(@".repeat(half), "))".repeat(half));
        assert_eq!(run(&path, "[0]"), "(0)");
    });
}

#[test]
fn a_nested_subscript_is_evaluated_once() {
    // Evaluating each subscript twice made this 2^60 steps.
    let n = MAX_NESTING - 4;
    let start = Instant::now();
    assert_eq!(
        run(
            &format!("lax ${}[0]{}", "[$".repeat(n), "]".repeat(n)),
            "[0]"
        ),
        "(0)"
    );
    assert!(start.elapsed() < Duration::from_secs(30));
}

#[test]
fn a_filter_that_reads_many_operands_stays_under_the_limit() {
    // The limit is on each sequence: this semi-join reads about 10^7 items over the run, far over 20,000, but no
    // sequence holds more than 10,000 at a time.
    let orders: Vec<String> = (0..10_000).map(|i| format!("{{\"id\":{i}}}")).collect();
    let ids: Vec<String> = (0..999).map(|i| format!("{}", i * 10)).collect();
    let doc = json(&format!(
        "{{\"orders\":[{}],\"ids\":[{}]}}",
        orders.join(","),
        ids.join(",")
    ));
    let limits = PathLimits::default().with_max_sequence_length(20_000);
    let start = Instant::now();
    let r = run_limits("lax $.orders[*] ? (@.id == $.ids[*])", &doc, &[], &limits);
    assert_eq!(count(&r), 999);
    assert!(start.elapsed() < Duration::from_secs(30));
}

fn fatal_limit(r: Result<(String, u64), EvalError>) -> JsonLimit {
    match r {
        Err(EvalError::Fatal(JsonError::JsonLimitExceeded { limit, .. })) => limit,
        other => panic!("expected a limit, got {other:?}"),
    }
}

#[test]
fn a_path_that_grows_its_sequence_past_the_limit_is_a_limit_error() {
    let doubling = format!("lax ${}", "[0,0]".repeat(30));
    let small = PathLimits::default().with_max_sequence_length(1_000);
    assert_eq!(
        fatal_limit(eval(&doubling, &json("1"), &small)),
        JsonLimit::PathSequenceLength
    );
    // With the default limit: 1,000 subscripts read three times ask for 10^9 items.
    let thousand = format!("[{}]", vec!["0"; 1_000].join(","));
    let three = thousand.repeat(3);
    assert_eq!(
        fatal_limit(eval(
            &format!("lax ${three}"),
            &json("1"),
            &PathLimits::default()
        )),
        JsonLimit::PathSequenceLength
    );
    // A path error doesn't hide it, so ON ERROR can't either.
    assert_eq!(
        fatal_limit(eval(
            &format!("lax $ ? (exists(${three}))"),
            &json("1"),
            &PathLimits::default()
        )),
        JsonLimit::PathSequenceLength
    );
}

#[test]
fn a_subscript_reads_an_array_without_copying_it() {
    // Copying the array at each step made this quadratic: 10^10 steps for 100,000 elements.
    let big = format!(
        "[{}]",
        (0..100_000)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    let start = Instant::now();
    assert_eq!(run("lax $[*] ? (@ == $[0])", &big), "(0)");
    assert!(start.elapsed() < Duration::from_secs(30));
}

#[test]
fn the_budget_stops_a_long_run() {
    // PLK's interrupt test: 10^8 pairs is past the default budget. A smaller budget stops it the same way, in a
    // debug build too. `path_attacks.rs` runs the default budget in a release build.
    let big = format!(
        "[{}]",
        (0..10_000)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    assert_eq!(
        fatal_limit(eval(
            "lax $[*] ? (@ == $[*])",
            &json(&big),
            &PathLimits::default()
        )),
        JsonLimit::PathSteps
    );
}

#[test]
fn every_variable_must_be_bound() {
    let p = compile("lax $ ? (@ == $x)", &["x"]).unwrap();
    assert!(p.bind(&[]).is_err());
    let bound = p.bind(&["x"]).unwrap();
    // A call with a value for each PASSING argument, but none for the slot, is a bug of the caller.
    let mut scratch = PathScratch::new();
    let one = json("1");
    let e = p
        .evaluate(
            &bound,
            &mut scratch,
            one.view(),
            &[],
            &PathLimits::default(),
        )
        .unwrap_err();
    assert!(e.is_fatal());
    let values = [PassingValue::Json(one.view())];
    let r = p.evaluate(
        &bound,
        &mut scratch,
        one.view(),
        &values,
        &PathLimits::default(),
    );
    assert_eq!(outcome(r), "(1)");
}

// ---- The budget, the caps, and the split between a status and a fatal error ----

/// Paths with their budget charge, counted by hand from the rules in the `eval` module docs:
/// a step per item a member, array or filter step visits; per item added to a result (unwrap included); per pair
/// compared; per member a key lookup examines beyond the first; and per 64 bytes a string compare reads.
#[test]
fn the_budget_charges_follow_the_rules() {
    let long = "k".repeat(64);
    let s128 = "a".repeat(128);
    let cases: Vec<(String, String, u64)> = vec![
        // The context item costs nothing.
        ("lax $".into(), "1".into(), 0),
        // One item visited, one added. The first member examined is free.
        ("lax $.a".into(), r#"{"a":1}"#.into(), 2),
        // The second member examined costs one.
        ("lax $.b".into(), r#"{"a":1,"b":2}"#.into(), 3),
        ("strict $.a".into(), r#"{"a":1}"#.into(), 2),
        // Unwrap adds two, then two visits and two adds.
        ("lax $.a".into(), r#"[{"a":1},{"a":2}]"#.into(), 6),
        ("lax $[*]".into(), "[1,2,3]".into(), 4),
        ("lax $[0]".into(), "[1,2,3]".into(), 2),
        // 4 for the array step, 3 filter visits, 3 pairs.
        ("lax $[*] ? (@ > 1)".into(), "[1,2,3]".into(), 10),
        ("lax $.*".into(), r#"{"a":1,"b":2}"#.into(), 3),
        // Operators and literals cost nothing.
        ("lax 1 + 2".into(), "{}".into(), 0),
        // The member step, then unwrap adds 3.
        ("lax $.a * 2".into(), r#"{"a":[3]}"#.into(), 3),
        ("lax -$[*]".into(), "[1,2]".into(), 3),
        // One filter visit, then a member step inside exists.
        ("lax $ ? (exists (@.a))".into(), r#"{"a":1}"#.into(), 3),
        // 3 for the array step, 2 filter visits, one item tested each.
        (
            "lax $[*] ? (@ starts with \"a\")".into(),
            r#"["ab","b"]"#.into(),
            7,
        ),
        // A 64-byte key compare costs one more.
        (format!("lax $.{long}"), format!("{{\"{long}\":1}}"), 3),
        // A 128-byte string compare costs two more.
        (
            format!("lax $ ? (@ == \"{s128}\")"),
            format!("\"{s128}\""),
            4,
        ),
        ("lax $[0,1]".into(), "[1,2]".into(), 3),
        // 3, then per item 1 visit, 3 for the operand's array step, and 2 pairs: strict doesn't stop at a match.
        ("strict $[*] ? (@ == $[*])".into(), "[1,2]".into(), 15),
        ("lax $.a.b".into(), r#"{"a":{"b":1}}"#.into(), 4),
        ("lax $[last]".into(), "[1,2,3]".into(), 2),
    ];
    for (path, doc, steps) in &cases {
        let (_, used) = eval(path, &json(doc), &PathLimits::default())
            .unwrap_or_else(|e| panic!("{path}: {e}"));
        assert_eq!(used, *steps, "{path} over {doc}");
    }
}

#[test]
fn a_big_number_costs_more_than_a_small_one() {
    let big = format!("1{}.5", "0".repeat(400));
    // One filter visit and one pair, plus the `BigInt` limbs of the 402-digit number.
    let (_, small) = eval("lax $ ? (@ > 1)", &json("1.5"), &PathLimits::default()).unwrap();
    let (_, large) = eval("lax $ ? (@ > 1)", &json(&big), &PathLimits::default()).unwrap();
    assert_eq!(small, 2);
    assert!(large > 2, "{large}");
}

#[test]
fn a_unary_status_still_charges_its_decodes() {
    // `-$.ys[*]` decodes the big number, then fails on "a" with 2203B, which `exists` makes Unknown. The decode is
    // charged on that path too, so the run costs more with the big number than with a small one.
    let big = format!("1{}.5", "0".repeat(400));
    let path = "lax $.xs ? (exists (-$.ys[*]))";
    let doc = |n: &str| json(&format!(r#"{{"xs":[1,2,3],"ys":[{n},"a"]}}"#));
    let (r, small) = eval(path, &doc("1.5"), &PathLimits::default()).unwrap();
    assert_eq!(r, "()");
    let (r, large) = eval(path, &doc(&big), &PathLimits::default()).unwrap();
    assert_eq!(r, "()");
    assert!(large > small, "{large} <= {small}");
    // The same holds when the negation itself fails, with 22003, after the decode.
    let doc = |n: &str| json(&format!(r#"{{"xs":[1],"ys":[{n},-2147483648]}}"#));
    let (r, small) = eval(path, &doc("1.5"), &PathLimits::default()).unwrap();
    assert_eq!(r, "()");
    let (r, large) = eval(path, &doc(&big), &PathLimits::default()).unwrap();
    assert_eq!(r, "()");
    assert!(large > small, "{large} <= {small}");
}

#[test]
fn a_comparison_decodes_its_left_item_once() {
    // The 402-digit left item is charged once for its 3 pairs. Charged per pair, the gap to a small left item
    // would be 3 times as large. The right items are strings, so no pair does number work of its own.
    let big = format!("1{}.5", "0".repeat(400));
    let path = "lax $ ? (@.a == @.b[*])";
    let doc = |a: &str, n: usize| {
        json(&format!(
            r#"{{"a":{a},"b":[{}]}}"#,
            vec!["\"x\""; n].join(",")
        ))
    };
    let (_, small1) = eval(path, &doc("1.5", 1), &PathLimits::default()).unwrap();
    let (_, large1) = eval(path, &doc(&big, 1), &PathLimits::default()).unwrap();
    let (_, small3) = eval(path, &doc("1.5", 3), &PathLimits::default()).unwrap();
    let (_, large3) = eval(path, &doc(&big, 3), &PathLimits::default()).unwrap();
    assert!(large1 > small1, "{large1} <= {small1}");
    assert_eq!(large3 - small3, large1 - small1);
}

#[test]
fn the_budget_error_fires_at_exactly_the_limit() {
    let doc = json("[1,2,3]");
    let path = "lax $[*] ? (@ > 1)";
    let at = PathLimits::default().with_max_steps(10);
    let (r, steps) = eval(path, &doc, &at).unwrap();
    assert_eq!((r.as_str(), steps), ("(2 3)", 10));
    let under = PathLimits::default().with_max_steps(9);
    let e = eval(path, &doc, &under).unwrap_err();
    assert!(e.is_fatal());
    assert_eq!(fatal_limit(Err(e)), JsonLimit::PathSteps);
    // Two calls in a row on one scratch each get the full budget.
    let p = compile(path, &[]).unwrap();
    let bound = p.bind(&[]).unwrap();
    let mut scratch = PathScratch::new();
    for _ in 0..2 {
        let r = p
            .evaluate(&bound, &mut scratch, doc.view(), &[], &at)
            .unwrap();
        assert_eq!(r.steps(), 10);
    }
}

#[test]
fn the_budget_error_skips_a_status_handler() {
    // A limit inside `exists` is not Unknown: it stops the path, so ON ERROR can't hide it.
    let doc = json("[1,2,3]");
    let limits = PathLimits::default().with_max_steps(3);
    assert_eq!(
        fatal_limit(eval("lax $ ? (exists ($[*] ? (@ > 1)))", &doc, &limits)),
        JsonLimit::PathSteps
    );
}

#[test]
fn twenty_four_doubling_subscripts_hit_the_sequence_cap() {
    let path = format!("lax ${}", "[0,0]".repeat(24));
    assert_eq!(
        fatal_limit(eval(&path, &json("1"), &PathLimits::default())),
        JsonLimit::PathSequenceLength
    );
}

#[test]
fn live_sequences_hit_the_byte_cap_not_the_allocator() {
    // 2^20 items is 12 MiB of one sequence. The filter keeps it alive while its operand builds another.
    let grow = "[0,0]".repeat(20);
    let path = format!("lax ${grow} ? (exists (${grow}))");
    let limits = PathLimits::default().with_max_sequence_bytes(24 << 20);
    // The sequence alone fits.
    assert!(eval(&format!("lax ${grow}"), &json("1"), &limits).is_ok());
    assert_eq!(
        fatal_limit(eval(&path, &json("1"), &limits)),
        JsonLimit::PathSequenceBytes
    );
    // A single sequence past the cap fails the same way.
    let one = PathLimits::default().with_max_sequence_bytes(1 << 20);
    assert_eq!(
        fatal_limit(eval(&format!("lax ${grow}"), &json("1"), &one)),
        JsonLimit::PathSequenceBytes
    );
}

#[test]
fn the_arena_cap_is_fatal() {
    // Each negated DECIMAL is an arena entry.
    let doc = json(&format!("[{}]", vec!["1.5"; 1_000].join(",")));
    let limits = PathLimits::default().with_max_arena_bytes(1_000);
    assert_eq!(
        fatal_limit(eval("lax -$[*]", &doc, &limits)),
        JsonLimit::PathArenaBytes
    );
}

#[test]
fn ordinary_paths_over_large_documents_succeed() {
    // Ordinary paths over large documents keep few arena entries and stay under every cap and the budget.
    let rows = format!(
        "{{\"rows\":[{}]}}",
        vec![r#"{"tags":[1]}"#; 700_000].join(",")
    );
    let (r, _) = eval(
        "lax $.rows[*].tags[last]",
        &json(&rows),
        &PathLimits::default(),
    )
    .unwrap();
    let ones = r.trim_matches(['(', ')']).split(' ');
    assert_eq!(ones.filter(|i| *i == "1").count(), 700_000);
    let xs = format!(
        "{{\"xs\":[{}]}}",
        (0..500_000)
            .map(|i| format!("{}.5", i % 7))
            .collect::<Vec<_>>()
            .join(",")
    );
    let (r, _) = eval("lax $.xs ? (@ * 2 > 5)", &json(&xs), &PathLimits::default()).unwrap();
    assert!(r.starts_with("(3.5d2,1 4.5d2,1"), "{}", &r[..40]);
}

#[test]
fn a_status_in_a_filter_operand_restores_the_current_item() {
    // The inner filter's status is Unknown for `exists`, and `@` is the outer item again for the `||` after it.
    assert_eq!(
        run(
            "lax $[*] ? (exists (@.a ? (@ + 1 > 0)) || @.b == 1)",
            r#"[{"a":["x"],"b":1}]"#
        ),
        "({\"a\":[\"x\"],\"b\":1})"
    );
}

#[test]
fn lax_mode_unwraps_a_methods_input_except_for_type_and_size() {
    // GR 11g.ii.6.A (`JsonPathEvaluator.kt:207-212`). Unwrap goes one level, so `[-2]` is not a number.
    assert_eq!(run("lax $.abs()", "[-1,[-2]]"), "error 22036");
    assert_eq!(run("lax $.abs()", "[-1,-2]"), "(1 2)");
    assert_eq!(run("lax $.type()", "[1]"), "(\"array\")");
    assert_eq!(run("lax $.size()", "[[1,2]]"), "(1)");
    assert_eq!(run("strict $.abs()", "[1]"), "error 22036");
    // The method's input is evaluated first, so a status there wins.
    assert_eq!(run("strict $.a.type()", "1"), "error 2203A");
}
