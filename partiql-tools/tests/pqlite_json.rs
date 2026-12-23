//! Values of type JSON in pqlite (EXPERIMENTAL): read from `$json` Ion, printed as PartiQL that
//! reads back, written as `$json` Ion, and stored in tables.
//!
//! The first tests port PLK 1.9.0's `JsonIoTest` (`partiql-cli/src/test/kotlin/org/partiql/cli/io/JsonIoTest.kt`).
//! Its three datetime cases print forms that 1.9.0 can't read back (PLK #2071), so their ports
//! check pqlite's forms instead, and `sqlNullOfTypeJsonPrintsNull` is dropped: PLR has no NULL of
//! type JSON.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

const PQLITE: &str = env!("CARGO_BIN_EXE_pqlite");

/// Runs `query` with `args` before it and `input` on stdin: success, stdout, stderr.
fn run(args: &[&str], query: &str, input: &[u8]) -> (bool, String, String) {
    let mut child = Command::new(PQLITE)
        .arg("exec")
        .args(args)
        .arg(query)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn pqlite");
    // pqlite may stop reading at an error before taking all the input
    match child.stdin.as_mut().expect("child stdin").write_all(input) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
        other => other.expect("write stdin"),
    }
    let out = child.wait_with_output().expect("wait pqlite");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The text output of `query`, which must succeed.
fn text(query: &str, input: &[u8]) -> String {
    let (ok, stdout, stderr) = run(&[], query, input);
    assert!(ok, "{query}: {stderr}");
    stdout.trim_end().to_string()
}

/// The Ion output of `query`, which must succeed.
fn ion(args: &[&str], query: &str, input: &[u8]) -> String {
    let mut all = args.to_vec();
    all.extend(["--format", "ion"]);
    let (ok, stdout, stderr) = run(&all, query, input);
    assert!(ok, "{query}: {stderr}");
    stdout.trim_end().to_string()
}

/// The text form of the field `j` of the one row on stdin.
fn printed(row: &str) -> String {
    let out = text("SELECT VALUE t.j FROM stdin() t", row.as_bytes());
    let form = out
        .strip_prefix("<<\n  ")
        .and_then(|s| s.strip_suffix("\n>>"))
        .unwrap_or_else(|| panic!("one row: {out}"));
    form.to_string()
}

/// The error of `query` over `input`, which must fail.
fn error(query: &str, input: &[u8]) -> String {
    let (ok, _stdout, stderr) = run(&[], query, input);
    assert!(!ok, "{query} should fail");
    stderr
}

#[test]
fn reads_an_object_as_json() {
    assert_eq!(
        printed(r#"{j: $json::{ id: 7, items: [ { sku: "A1", price: 10.5 } ], note: null }}"#),
        r#"JSON('{"id": 7, "items": [{"sku": "A1", "price": 10.5}], "note": null}')"#
    );
}

#[test]
fn a_json_value_inside_a_tuple_is_read_too() {
    assert_eq!(
        ion(
            &[],
            "SELECT VALUE t.t FROM stdin() t",
            br#"{ t: $json::[1, "x"] }"#
        ),
        r#"{rows: $bag::[$json::[1, "x"]]}"#
    );
}

#[test]
fn json_null_is_an_sql_json_null_not_sql_null() {
    assert_eq!(printed("{j: $json::null}"), "JSON('null')");
    assert_eq!(
        text(
            "SELECT VALUE t.j IS NULL FROM stdin() t",
            b"{j: $json::null}"
        ),
        "<<\n  false\n>>"
    );
}

#[test]
fn a_repeated_key_keeps_both_members() {
    assert_eq!(
        printed("{j: $json::{ a: 1, a: 2 }}"),
        r#"JSON('{"a": 1, "a": 2}')"#
    );
}

#[test]
fn a_double_keeps_an_exponent_so_it_reads_back_as_double() {
    assert_eq!(
        printed("{j: $json::[1.5e0, 1e10, 2.5]}"),
        "JSON('[1.5e0, 1.0E10, 2.5]')"
    );
}

#[test]
fn a_long_exact_number_keeps_every_digit() {
    assert_eq!(
        printed("{j: $json::1234567890123456789012345678901234567890.5}"),
        "JSON('1234567890123456789012345678901234567890.5')"
    );
}

#[test]
fn strings_are_escaped_for_json_and_then_for_partiql() {
    // The JSON text "it's \"q\"\n\u0001", as a string literal
    let query = r#"JSON('"it''s \"q\"\n\u0001"')"#;
    assert_eq!(text(query, b""), query);
    // A string from Ion holds the characters themselves
    assert_eq!(
        printed("{j: $json::\"it's \\\"q\\\"\\n\\x01\\x08\"}"),
        r#"JSON('"it''s \"q\"\n\u0001\u0008"')"#
    );
}

/// Replaces `aDatetimeIsWrittenWithJsonScalar`: PLK's `JSON_SCALAR(DATE '2024-01-01')` doesn't
/// read back on 1.9.0 (PLK #2071), and pqlite's form does.
#[test]
fn a_datetime_is_written_as_a_query_that_reads_back() {
    let row = "{j: $json::$date::{ year: 2024, month: 1, day: 1 }}";
    let form = printed(row);
    assert_eq!(
        form,
        "JSON_QUERY(JSON('{}'), 'lax $d' PASSING DATE '2024-01-01' AS d)"
    );
    assert_eq!(
        ion(&[], &form, b""),
        "{rows: $json::$date::{year: 2024, month: 1, day: 1}}"
    );
    for (datetime, literal) in [
        (
            "$time::{hour: 12, minute: 30, second: 1.5, offset: null}",
            "TIME '12:30:01.5'",
        ),
        (
            "$time::{hour: 12, minute: 30, second: 1., offset: -90}",
            "TIME WITH TIME ZONE '12:30:01-01:30'",
        ),
        (
            "$timestamp::{year: 2024, month: 2, day: 29, hour: 0, minute: 0, second: 0.25, offset: null}",
            "TIMESTAMP '2024-02-29 00:00:00.25'",
        ),
        (
            "$timestamp::{year: 2024, month: 1, day: 1, hour: 23, minute: 59, second: 59.123456, offset: 60}",
            "TIMESTAMP WITH TIME ZONE '2024-01-01 23:59:59.123456+01:00'",
        ),
    ] {
        let form = printed(&format!("{{j: $json::{datetime}}}"));
        assert_eq!(
            form,
            format!("JSON_QUERY(JSON('{{}}'), 'lax $d' PASSING {literal} AS d)")
        );
        assert_eq!(
            ion(&[], &form, b""),
            format!("{{rows: $json::{datetime}}}")
        );
    }
}

/// Replaces `anItemHoldingADatetimeIsWrittenWithConstructors` and
/// `anArrayHoldingADatetimeKeepsItsNullElements`: 1.9.0 has no `JSON_OBJECT` or `JSON_ARRAY`
/// (PLK #2071), so pqlite prints the `$json` Ion form, marked as Ion, which its Ion input reads
/// back with every datetime, null and repeated key.
#[test]
fn an_item_holding_a_datetime_is_written_in_its_ion_form() {
    for (item, form) in [
        (
            "$json::{d: $date::{year: 2024, month: 1, day: 1}, n: null, xs: [1, null]}",
            "`$json::{d: $date::{year: 2024, month: 1, day: 1}, n: null, xs: [1, null]}`",
        ),
        (
            "$json::[$date::{year: 2024, month: 1, day: 1}, null]",
            "`$json::[$date::{year: 2024, month: 1, day: 1}, null]`",
        ),
        (
            "$json::{a: [$date::{year: 2024, month: 1, day: 1}], a: \"it's\"}",
            // ion-rs' writer escapes the quote, which Ion reads back as it
            "`$json::{a: [$date::{year: 2024, month: 1, day: 1}], a: \"it\\'s\"}`",
        ),
    ] {
        let row = format!("{{j: {item}}}");
        assert_eq!(printed(&row), form);
        let ion_text = form.trim_matches('`');
        assert_eq!(
            ion(
                &[],
                "SELECT VALUE t.j FROM stdin() t",
                format!("{{j: {ion_text}}}").as_bytes()
            ),
            ion(&[], "SELECT VALUE t.j FROM stdin() t", row.as_bytes())
        );
    }
}

#[test]
fn a_json_value_inside_a_bag_is_indented() {
    assert_eq!(
        text("SELECT VALUE JSON('10.5') FROM << 1 >>", b""),
        "<<\n  JSON('10.5')\n>>"
    );
}

#[test]
fn invalid_json_is_rejected() {
    for value in [
        "$json::{ a: $json::1 }",
        "$json::2024-01-01T",
        "$json::nan",
        "$date::$json::1",
    ] {
        let err = error(
            "SELECT * FROM stdin() t",
            format!("{{j: {value}}}").as_bytes(),
        );
        assert!(err.contains("Invalid $json value"), "{value}: {err}");
    }
}

/// Each `JSON('...')` form prints values nested in lists, bags and tuples, and reads back as the
/// same value.
#[test]
fn printed_forms_read_back() {
    // A zero decimal has no sign, so -0.0 prints as 0.0
    let rows = br#"{j: $json::{a: [1, 2.50, -0.0, 1.5e-7, "x'y", true, null], b: {}}}
{j: $json::[]}
{j: $json::-12345678901234567890123456789012345678901234567890.}
{j: $json::0.005}
"#;
    let out = text("SELECT VALUE [t.j, {'k': t.j}] FROM stdin() t", rows);
    let query = out.replace('\n', " ");
    assert_eq!(
        ion(&[], &format!("SELECT VALUE x FROM {query} x"), b""),
        ion(&[], "SELECT VALUE [t.j, {'k': t.j}] FROM stdin() t", rows)
    );
    assert!(
        out.contains(r#"JSON('{"a": [1, 2.50, 0.0, 1.5E-7, "x''y", true, null], "b": {}}')"#),
        "{out}"
    );
    assert!(out.contains("JSON('0.005')"), "{out}");
}

/// A top-level value of type JSON is no row.
#[test]
fn a_top_level_json_value_is_not_a_row() {
    for input in [&b"$json::{a: 1}"[..], b"[$json::null]", b"$json::null"] {
        let err = error("SELECT * FROM stdin() t", input);
        assert!(
            err.contains("a top-level value of type JSON is not a row"),
            "{err}"
        );
    }
}

/// An item read from Ion nests up to its own cap, 255 levels, wherever it is in the row.
#[test]
fn an_item_may_nest_255_levels() {
    let deep = |n: usize| format!("{{a: {{b: $json::{}{}}}}}", "[".repeat(n), "]".repeat(n));
    let (ok, _, err) = run(
        &["--format", "none"],
        "SELECT * FROM stdin() t",
        deep(255).as_bytes(),
    );
    assert!(ok, "{err}");
    let err = error("SELECT * FROM stdin() t", deep(256).as_bytes());
    assert!(err.contains("nested deeper than 255"), "{err}");
}

/// The schema version a pqlite file is stamped with.
fn schema_version(db: &str) -> u32 {
    partiql_tools::storage::HeedDB::open(Path::new(db))
        .expect("open")
        .read_schema_version()
        .expect("schema version")
}

/// A table stores values of type JSON, as fields, inside containers and as whole rows, and reads
/// them back equal. The first one written stamps the file with schema version 4, so an older
/// pqlite refuses it.
#[test]
fn tables_store_json_values() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("j.pqlite");
    let db = db.to_str().unwrap();
    let rows = br#"{n: 1, j: $json::{d: $date::{year: 2024, month: 1, day: 1}, a: [1, 2.50, 1e3, "s"], a: null}}
{n: 2, j: $json::null, js: [$json::true, {k: $json::"v"}]}
"#;
    let ok = |query: &str, input: &[u8]| ion(&["--db", db], query, input);
    ok("CREATE TABLE t; CREATE TABLE u", b"");
    assert_eq!(schema_version(db), 1, "no JSON yet");
    ok("INSERT INTO t SELECT * FROM stdin() s", rows);
    assert_eq!(schema_version(db), 4);
    ok("INSERT INTO u SELECT VALUE s.j FROM stdin() s", rows);
    assert_eq!(
        ok("SELECT * FROM t", b""),
        ok("SELECT * FROM stdin() s", rows)
    );
    assert_eq!(
        ok("SELECT VALUE x FROM u x", b""),
        ok("SELECT VALUE s.j FROM stdin() s", rows)
    );
    assert_eq!(ok("SELECT VALUE COUNT(*) FROM t", b""), "{rows: $bag::[2]}");
}

/// A stored item nests at most 128 levels and takes at most 1 MiB, its version byte included. An
/// item past either is refused when it is written, and the table is left as it was.
#[test]
fn stored_json_values_have_smaller_caps() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("c.pqlite");
    let db = db.to_str().unwrap();
    let insert = |row: String| {
        run(
            &["--db", db],
            "INSERT INTO t SELECT * FROM stdin() s",
            row.as_bytes(),
        )
    };
    assert!(run(&["--db", db], "CREATE TABLE t", b"").0);
    let deep = |n: usize| format!("{{j: $json::{}{}}}", "[".repeat(n), "]".repeat(n));
    let (ok, _, err) = insert(deep(128));
    assert!(ok, "{err}");
    let (ok, _, err) = insert(deep(129));
    assert!(!ok);
    assert!(
        err.contains(
            "field 'j': a value of type JSON cannot be stored: its arrays and objects nest more \
             than 128 levels deep"
        ),
        "{err}"
    );
    // A string tape node is 5 bytes and its text, after the version byte
    let string = |len: usize| format!("{{j: $json::\"{}\"}}", "x".repeat(len));
    let (ok, _, err) = insert(string(1024 * 1024 - 6));
    assert!(ok, "{err}");
    let (ok, _, err) = insert(string(1024 * 1024 - 5));
    assert!(!ok);
    assert!(
        err.contains("a value of type JSON cannot be stored: it takes more than 1048576 bytes"),
        "{err}"
    );
    assert_eq!(
        ion(&["--db", db], "SELECT VALUE COUNT(*) FROM t", b""),
        "{rows: $bag::[2]}"
    );
}

/// An item keeps nanoseconds, as PLK's does, and the VM keeps a `PASSING` datetime to the
/// microsecond, so a datetime with digits past microseconds prints in its Ion form, which reads
/// back exactly.
#[test]
fn a_datetime_past_microseconds_prints_in_its_ion_form() {
    let item = "$json::$time::{hour: 1, minute: 2, second: 3.123456789, offset: null}";
    let row = format!("{{j: {item}}}");
    assert_eq!(printed(&row), format!("`{item}`"));
    assert_eq!(
        ion(&[], "SELECT VALUE t.j FROM stdin() t", row.as_bytes()),
        format!("{{rows: $bag::[{item}]}}")
    );
    // Whole microseconds still print as a query
    let micros = "{j: $json::$time::{hour: 1, minute: 2, second: 3.123456, offset: null}}";
    assert_eq!(
        printed(micros),
        "JSON_QUERY(JSON('{}'), 'lax $d' PASSING TIME '01:02:03.123456' AS d)"
    );
}

/// A graph payload holds a value of type JSON, and a table stores and reads it back exactly.
#[test]
fn graph_payloads_hold_json_values_through_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("g.pqlite");
    let db = db.to_str().unwrap();
    let row = br#"{g: $graph::{nodes: [{id: a, payload: {x: $json::[$time::{hour: 1, minute: 2, second: 3.123456789, offset: null}, {k: 2.50}]}}], edges: []}}"#;
    ion(
        &["--db", db],
        "CREATE TABLE t AS (SELECT * FROM stdin() s)",
        row,
    );
    assert_eq!(schema_version(db), 4);
    assert_eq!(
        ion(&["--db", db], "SELECT * FROM t", b""),
        ion(&[], "SELECT * FROM stdin() s", row)
    );
}

/// A backtick in a string or a key can't end the backtick literal the Ion form prints in: it is
/// written `\x60`, and the form still reads back.
#[test]
fn a_backtick_in_the_ion_form_is_escaped() {
    let item =
        r#"$json::{s: "x`, (SELECT 1), `y", 'k`': 1, d: $date::{year: 2024, month: 1, day: 1}}"#;
    let row = format!("{{j: {item}}}");
    let form = printed(&row);
    assert_eq!(form.matches('`').count(), 2, "{form}");
    assert!(
        form.contains(r"x\x60, (SELECT 1), \x60y") && form.contains(r"'k\x60'"),
        "{form}"
    );
    let ion_text = &form[1..form.len() - 1];
    assert_eq!(
        ion(
            &[],
            "SELECT VALUE t.j FROM stdin() t",
            format!("{{j: {ion_text}}}").as_bytes()
        ),
        ion(&[], "SELECT VALUE t.j FROM stdin() t", row.as_bytes())
    );
    // Run as a query, the form is one Ion literal
    let (ok, stdout, stderr) = run(&[], &format!("SELECT VALUE {form} FROM << 1 >>"), b"");
    assert!(ok, "{stderr}");
    assert_eq!(stdout.matches("BoxedIon").count(), 1, "{stdout}");
}
