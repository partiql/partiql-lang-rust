//! End-to-end tests for `read`, `stdin`, `exec`, `curl`.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use partiql_tools::session::{Commands, DebugFlags, PqliteSession, RunOutcome};

const PQLITE: &str = env!("CARGO_BIN_EXE_pqlite");

fn run_exec(query: &str) -> (bool, String, String) {
    let out = Command::new(PQLITE)
        .arg("exec")
        .arg(query)
        .output()
        .expect("failed to spawn pqlite");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn run_with_stdin(query: &str, input: &[u8]) -> (bool, String, String) {
    let mut child = Command::new(PQLITE)
        .arg("exec")
        .arg(query)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn pqlite");
    child
        .stdin
        .as_mut()
        .expect("child stdin")
        .write_all(input)
        .expect("write stdin");
    let out = child.wait_with_output().expect("wait pqlite");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn stdin_reads_jsonl() {
    let (ok, stdout, stderr) = run_with_stdin("SELECT * FROM stdin()", b"{\"a\": 1}\n{\"a\": 2}\n");
    assert!(ok, "stderr: {stderr}");
    assert!(stdout.contains("{ 'a': 1 }"), "got: {stdout}");
    assert!(stdout.contains("{ 'a': 2 }"), "got: {stdout}");
}

#[test]
fn stdin_reads_nested_json() {
    let input = b"{\"id\": 1, \"author\": {\"login\": \"alice\"}, \"tags\": [1, 2]}\n";
    let (ok, stdout, stderr) = run_with_stdin("SELECT * FROM stdin()", input);
    assert!(ok, "stderr: {stderr}");
    assert!(
        stdout.contains("'author': { 'login': 'alice' }"),
        "got: {stdout}"
    );
    assert!(stdout.contains("'tags': [1, 2]"), "got: {stdout}");
}

#[test]
fn stdin_unwraps_top_level_array() {
    let (ok, stdout, stderr) = run_with_stdin(
        "SELECT * FROM stdin()",
        b"[{\"a\": 1}, {\"a\": 2}, {\"a\": 3}]",
    );
    assert!(ok, "stderr: {stderr}");
    assert!(stderr.contains("3 rows"), "got: {stderr}");
    assert!(stdout.contains("{ 'a': 1 }"), "got: {stdout}");
    assert!(stdout.contains("{ 'a': 3 }"), "got: {stdout}");
}

#[test]
fn read_decodes_json_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rows.json");
    std::fs::write(&path, b"[{\"a\": 1}, {\"a\": 2}]").unwrap();
    let (ok, stdout, stderr) = run_exec(&format!("SELECT * FROM read('{}')", path.display()));
    assert!(ok, "stderr: {stderr}");
    assert!(stdout.contains("{ 'a': 1 }"), "got: {stdout}");
    assert!(stdout.contains("{ 'a': 2 }"), "got: {stdout}");
}

#[test]
fn read_decodes_ion_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rows.ion");
    std::fs::write(&path, b"{a: 1}\n{a: 2}\n").unwrap();
    let (ok, stdout, stderr) = run_exec(&format!("SELECT * FROM read('{}')", path.display()));
    assert!(ok, "stderr: {stderr}");
    assert!(stdout.contains("{ 'a': 1 }"), "got: {stdout}");
    assert!(stdout.contains("{ 'a': 2 }"), "got: {stdout}");
}

#[test]
fn read_projects_nested_object_field() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rows.json");
    std::fs::write(
        &path,
        b"[{\"number\": 1, \"state\": \"open\", \"author\": {\"login\": \"alice\"}}]",
    )
    .unwrap();
    let (ok, stdout, stderr) = run_exec(&format!(
        "SELECT number, state, author FROM read('{}')",
        path.display()
    ));
    assert!(ok, "stderr: {stderr}");
    assert!(
        stdout.contains("'author': { 'login': 'alice' }"),
        "got: {stdout}"
    );
}

#[test]
fn exec_reads_subprocess_stdout() {
    let (ok, stdout, stderr) = run_exec("SELECT * FROM exec('echo {\"n\": 7}')");
    assert!(ok, "stderr: {stderr}");
    assert!(stdout.contains("'n': 7"), "got: {stdout}");
}

#[test]
fn exec_surfaces_command_failure() {
    let (ok, _stdout, stderr) = run_exec("SELECT * FROM exec('sh -c \"echo boom 1>&2; exit 1\"')");
    assert!(!ok, "should fail; stderr: {stderr}");
    assert!(
        stderr.contains("exec") && stderr.contains("boom"),
        "got: {stderr}"
    );
}

#[test]
fn create_table_from_stdin_persists_across_processes() {
    let dir = tempfile::tempdir().unwrap();
    let dbp = dir.path().join("t.pqlite");

    let mut child = Command::new(PQLITE)
        .arg("exec")
        .arg("--db")
        .arg(&dbp)
        .arg("CREATE TABLE issues AS (SELECT * FROM stdin())")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn CTAS");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(
            b"[{\"n\": 1, \"a\": {\"login\": \"alice\"}}, {\"n\": 2, \"a\": {\"login\": \"bob\"}}]",
        )
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "CTAS failed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = Command::new(PQLITE)
        .arg("exec")
        .arg("--db")
        .arg(&dbp)
        .arg("SELECT * FROM issues")
        .output()
        .expect("spawn SELECT");
    assert!(
        out.status.success(),
        "reopen SELECT failed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("'a': { 'login': 'alice' }"),
        "got: {stdout}"
    );
    assert!(stdout.contains("'a': { 'login': 'bob' }"), "got: {stdout}");
}

/// Run `query` with `--format ion` in `dir`, feeding `input` to stdin, killing pqlite if it
/// runs past `timeout`. Returns success, stdout and stderr.
fn run_ion(dir: &Path, query: &str, input: &[u8], timeout: Duration) -> (bool, String, String) {
    let mut child = Command::new(PQLITE)
        .args(["exec", "--format", "ion", query])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn pqlite");
    child.stdin.take().unwrap().write_all(input).unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > timeout {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("pqlite ran past {timeout:?}: {query}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// The Ion rows of `query` over `input` on stdin.
fn stdin_rows(query: &str, input: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let (ok, stdout, stderr) =
        run_ion(dir.path(), query, input.as_bytes(), Duration::from_secs(60));
    assert!(ok, "stderr: {stderr}");
    stdout
}

/// The error of `query` over `input` on stdin.
fn stdin_error(query: &str, input: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let (ok, stdout, stderr) =
        run_ion(dir.path(), query, input.as_bytes(), Duration::from_secs(60));
    assert!(!ok, "should fail; stdout: {stdout}");
    stderr
}

#[test]
fn json_fractions_are_decimals() {
    // The Ion text reader reads a JSON number with a fraction and no exponent as a decimal
    let expected = "{rows: $bag::[{a: 1.5}]}";
    assert_eq!(
        stdin_rows("SELECT * FROM stdin()", r#"{"a": 1.5}"#),
        expected
    );
    assert_eq!(
        stdin_rows("SELECT t.a FROM stdin() t", r#"{"a": 1.5}"#),
        expected
    );
    assert_eq!(
        stdin_rows("SELECT VALUE t.a FROM stdin() t", r#"{"a": [{"b": 2.25}]}"#),
        "{rows: $bag::[[{b: 2.25}]]}"
    );
}

#[test]
fn integers_wider_than_64_bits_are_decimals() {
    let input = r#"{"id": 12345678901234567890}"#;
    let expected = "{rows: $bag::[{id: 1.2345678901234567890d19}]}";
    assert_eq!(stdin_rows("SELECT * FROM stdin()", input), expected);
    assert_eq!(stdin_rows("SELECT t.id FROM stdin() t", input), expected);
}

#[test]
fn ion_symbols_timestamps_and_sexps_decode() {
    let rows = stdin_rows(
        "SELECT * FROM stdin()",
        "{s: sym, t: 2024-01-02T03:04:05.123Z, x: (1 2)}",
    );
    assert!(rows.contains(r#"s: "sym""#), "got: {rows}");
    assert!(rows.contains("t: 2024-01-02T03:04:05.123"), "got: {rows}");
    assert!(rows.contains("x: [1, 2]"), "got: {rows}");
}

#[test]
fn empty_input_has_no_rows() {
    assert_eq!(stdin_rows("SELECT * FROM stdin()", ""), "{rows: $bag::[]}");
}

#[test]
fn nulls_hold_no_rows() {
    assert_eq!(
        stdin_rows("SELECT * FROM stdin()", r#"null [null, {"a": 1}]"#),
        "{rows: $bag::[{a: 1}]}"
    );
}

#[test]
fn rows_must_be_objects() {
    let err = stdin_error("SELECT * FROM stdin()", "1");
    assert!(
        err.contains("a top-level value must be an object or an array of objects; got int"),
        "got: {err}"
    );
    let err = stdin_error("SELECT * FROM stdin()", "[1, 2]");
    assert!(
        err.contains("a top-level array's element must be an object; got int"),
        "got: {err}"
    );
}

#[test]
fn over_deep_nesting_is_an_error() {
    let input = format!(r#"{{"a": {}{}}}"#, "[".repeat(200), "]".repeat(200));
    let err = stdin_error("SELECT * FROM stdin()", &input);
    assert!(
        err.contains("values nest more than 128 levels deep"),
        "got: {err}"
    );
}

#[test]
fn read_names_a_missing_file() {
    let (ok, _stdout, stderr) = run_exec("SELECT * FROM read('no-such-file.json')");
    assert!(!ok);
    assert!(
        stderr.contains("read `no-such-file.json`: cannot open"),
        "got: {stderr}"
    );
}

#[test]
fn a_join_replays_stdin() {
    // The inner side is read once per outer row
    assert_eq!(
        stdin_rows(
            "SELECT m.a, s.x FROM mem(2, 1) m, stdin() s",
            "{x: 1} {x: 2}"
        ),
        "{rows: $bag::[{a: 0, x: 1}, {a: 0, x: 2}, {a: 1, x: 1}, {a: 1, x: 2}]}"
    );
}

#[test]
fn a_join_runs_an_exec_command_once() {
    let dir = tempfile::tempdir().unwrap();
    let query = r#"SELECT m.a, e.x FROM mem(3, 1) m, exec('echo run >> runs; echo "{x: 1}"') e"#;
    let (ok, stdout, stderr) = run_ion(dir.path(), query, b"", Duration::from_secs(60));
    assert!(ok, "stderr: {stderr}");
    assert_eq!(
        stdout,
        "{rows: $bag::[{a: 0, x: 1}, {a: 1, x: 1}, {a: 2, x: 1}]}"
    );
    let runs = std::fs::read_to_string(dir.path().join("runs")).unwrap();
    assert_eq!(runs.lines().count(), 1, "the command ran {runs:?}");
}

#[test]
fn exec_pipeline_under_limit_does_not_hang() {
    // `yes | cat` never ends on its own: tearing the source down early must stop it
    let dir = tempfile::tempdir().unwrap();
    let query = r#"SELECT t.a FROM exec('yes "{a: 1}" | cat') t LIMIT 1"#;
    let (ok, stdout, stderr) = run_ion(dir.path(), query, b"", Duration::from_secs(30));
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout, "{rows: $bag::[{a: 1}]}");
}

/// Serve `body` to one HTTP request on a loopback port; returns the URL.
fn serve_once(body: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/rows", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
    });
    url
}

#[test]
fn curl_reads_a_response_body() {
    // One request, though the join reads the body once per outer row
    let url = serve_once(r#"[{"n": 1}, {"n": 2.5}]"#);
    let dir = tempfile::tempdir().unwrap();
    let query = format!("SELECT m.a, c.n FROM mem(2, 1) m, curl('{url}') c");
    let (ok, stdout, stderr) = run_ion(dir.path(), &query, b"", Duration::from_secs(60));
    assert!(ok, "stderr: {stderr}");
    assert_eq!(
        stdout,
        "{rows: $bag::[{a: 0, n: 1}, {a: 0, n: 2.5}, {a: 1, n: 1}, {a: 1, n: 2.5}]}"
    );
}

/// `n` rows of `{x: <i>}`, more than the decoder's read buffer holds.
fn many_rows(n: usize) -> String {
    (0..n).map(|i| format!("{{x: {i}}}\n")).collect()
}

#[test]
fn a_self_join_of_one_exec_command_is_an_error() {
    // The inner side opens while the outer side's first read is under way. The output is
    // larger than one buffered read, so that read has not reached its end
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("rows.ion"), many_rows(5000)).unwrap();
    let query = "SELECT a.x FROM exec('cat rows.ion') a, exec('cat rows.ion') b";
    let (ok, _stdout, stderr) = run_ion(dir.path(), query, b"", Duration::from_secs(60));
    assert!(!ok, "should fail");
    assert!(
        stderr.contains(
            "exec('cat rows.ion') is read more than once in this statement, and its first \
             read is not finished"
        ),
        "got: {stderr}"
    );
}

#[test]
fn stdin_after_a_limited_read_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let query = "SELECT * FROM stdin() LIMIT 1; SELECT * FROM stdin()";
    let input = many_rows(5000);
    let (ok, stdout, stderr) =
        run_ion(dir.path(), query, input.as_bytes(), Duration::from_secs(60));
    assert!(!ok, "should fail");
    assert!(stdout.contains("{rows: $bag::[{x: 0}]}"), "got: {stdout}");
    assert!(
        stderr.contains(
            "stdin() was read before, and its first read stopped before its end, so it can't \
             be read again; load it into a table in the first statement that reads it"
        ),
        "got: {stderr}"
    );
}

#[test]
fn stdin_is_replayed_for_a_later_statement() {
    let dir = tempfile::tempdir().unwrap();
    let query = "SELECT * FROM stdin(); SELECT * FROM stdin()";
    let (ok, stdout, stderr) = run_ion(dir.path(), query, b"{x: 1}", Duration::from_secs(60));
    assert!(ok, "stderr: {stderr}");
    assert_eq!(
        stdout.matches("{rows: $bag::[{x: 1}]}").count(),
        2,
        "got: {stdout}"
    );
}

fn run_ion_with_stdin(args: &[&str], query: &str, input: &[u8]) -> (bool, String, String) {
    let mut child = Command::new(PQLITE)
        .arg("exec")
        .args(args)
        .arg("--format")
        .arg("ion")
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

/// A row with two graphs, one in a list, with absent, NULL and MISSING payloads.
const GRAPH_ROWS: &[u8] = br#"{name: "small",
 g: $graph::{nodes: [{id: a, labels: ["P"], payload: {w: 1}}, {id: "b", payload: null},
                     {id: c, payload: $missing::null}],
             edges: [{id: e, labels: ["K"], ends: (a -> b), payload: 2}]},
 gs: [$graph::{nodes: [], edges: []}]}
"#;

/// `read()`, `stdin()` and the other sources read a struct annotated `$graph` as a graph, and
/// Ion output writes it back in the same shape.
#[test]
fn stdin_reads_graphs() {
    let (ok, stdout, stderr) =
        run_ion_with_stdin(&[], "SELECT t.g, t.gs FROM stdin() t", GRAPH_ROWS);
    assert!(ok, "stderr: {stderr}");
    assert_eq!(
        stdout.trim(),
        "{rows: $bag::[{g: $graph::{nodes: [{id: a, labels: [\"P\"], payload: {w: 1}}, \
         {id: b, labels: [], payload: null}, {id: c, labels: [], payload: $missing::null}], \
         edges: [{id: e, labels: [\"K\"], ends: (a '->' b), payload: 2}]}, \
         gs: [$graph::{nodes: [], edges: []}]}]}"
    );
}

/// Two graphs with the same elements in a different order are one value.
#[test]
fn graphs_compare_structurally() {
    let input = br#"{g: $graph::{nodes: [{id: a}, {id: b}], edges: [{id: e, ends: (a -> b)}]}}
{g: $graph::{nodes: [{id: b}, {id: a}], edges: [{id: e, ends: (b <- a)}]}}
{g: $graph::{nodes: [{id: a}], edges: []}}
"#;
    let (ok, stdout, stderr) = run_ion_with_stdin(
        &[],
        "SELECT VALUE COUNT(DISTINCT t.g) FROM stdin() t",
        input,
    );
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout.trim(), "{rows: $bag::[2]}");
}

/// A graph is not a row, and a `$graph` that is no graph is an error that names positions.
#[test]
fn bad_graphs_are_errors() {
    for (input, message) in [
        (
            &b"$graph::{nodes: [], edges: []}"[..],
            "a top-level graph is not a row",
        ),
        (
            &b"{g: $graph::{nodes: [{id: a}], edges: [{id: e, ends: (a -> z)}]}}"[..],
            "invalid graph: edge 0 names an endpoint that is not a node",
        ),
        (
            &b"{g: $graph::{nodes: [{id: a}, {id: a}], edges: []}}"[..],
            "invalid graph: node 0 and node 1 have the same id",
        ),
        (
            &b"{g: $graph::{nodes: []}}"[..],
            "invalid graph: a graph has one `nodes` list and one `edges` list",
        ),
        // Payloads the VM cannot hold exactly
        (
            &b"{g: $graph::{nodes: [{id: a, payload: $ion::x}], edges: []}}"[..],
            "invalid graph: a payload cannot hold an `$ion::` value",
        ),
        (
            &b"{g: $graph::{nodes: [{id: a, payload: $time::{hour: 1, minute: 2, second: 3.123456789e0}}], edges: []}}"[..],
            "node 0's payload has a time with 9 fractional digits; the VM keeps 6",
        ),
    ] {
        let (ok, _stdout, stderr) = run_ion_with_stdin(&[], "SELECT * FROM stdin() t", input);
        assert!(!ok, "{}", String::from_utf8_lossy(input));
        assert!(stderr.contains(message), "{stderr}");
    }
}

/// Every value in a graph, its own lists and structs included, nests at most 128 levels deep.
/// The graph is a field, at level 1, and its payload 3 levels below it, so a payload can hold
/// 124 lists around a scalar and not 125. A deep `$ion::` payload is refused before it is read.
#[test]
fn deep_graph_payloads_are_errors() {
    let graph = |lists: usize, inner: &str| {
        format!(
            "{{g: $graph::{{nodes: [{{id: a, payload: {}{inner}{}}}], edges: []}}}}",
            "[".repeat(lists),
            "]".repeat(lists)
        )
    };
    let (ok, stdout, stderr) = run_ion_with_stdin(
        &[],
        "SELECT VALUE 1 FROM stdin() t",
        graph(124, "1").as_bytes(),
    );
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout.trim(), "{rows: $bag::[1]}");
    let deep_ion = format!(
        "{{g: $graph::{{nodes: [{{id: a, payload: $ion::{}1{}}}], edges: []}}}}",
        "[".repeat(200_000),
        "]".repeat(200_000)
    );
    for (input, message) in [
        (graph(125, "1"), "values nest more than 128 levels deep"),
        (
            deep_ion,
            "invalid graph: a payload cannot hold an `$ion::` value",
        ),
    ] {
        let (ok, _stdout, stderr) =
            run_ion_with_stdin(&[], "SELECT * FROM stdin() t", input.as_bytes());
        assert!(!ok);
        assert!(stderr.contains(message), "{stderr}");
    }
}

/// The schema version a pqlite file is stamped with.
fn schema_version(db: &str) -> u32 {
    partiql_tools::storage::HeedDB::open(Path::new(db))
        .expect("open")
        .read_schema_version()
        .expect("schema version")
}

/// A table stores graphs, as fields and as whole rows, and reads them back equal. The first
/// graph written stamps the file with schema version 2, so an older pqlite refuses it.
#[test]
fn tables_store_graphs() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("g.pqlite");
    let db = db.to_str().unwrap();
    let run = |query: &str, input: &[u8]| {
        let (ok, stdout, stderr) = run_ion_with_stdin(&["--db", db], query, input);
        assert!(ok, "{query}: {stderr}");
        stdout
    };
    run(
        "CREATE TABLE t; CREATE TABLE u; INSERT INTO t SELECT VALUE {'x': 1} FROM << 1 >>",
        b"",
    );
    assert_eq!(schema_version(db), 1, "no graph yet");
    run(
        "INSERT INTO t SELECT t.name, t.g, t.gs FROM stdin() t",
        GRAPH_ROWS,
    );
    assert_eq!(schema_version(db), 2);
    run("INSERT INTO u SELECT VALUE t.g FROM stdin() t", GRAPH_ROWS);

    let stored = run("SELECT t.g, t.gs FROM t WHERE t.name = 'small'", b"");
    let read = run("SELECT t.g, t.gs FROM stdin() t", GRAPH_ROWS);
    assert_eq!(stored, read);
    let stored = run("SELECT VALUE x FROM u x", b"");
    let read = run("SELECT VALUE t.g FROM stdin() t", GRAPH_ROWS);
    assert_eq!(stored, read);
    assert_eq!(
        run("SELECT VALUE COUNT(*) FROM t, u WHERE t.g = u", b"").trim(),
        "{rows: $bag::[1]}"
    );
}

/// A row whose graph has `n` nodes and `n` edges in a ring, each with a payload.
fn ring_row(n: u32) -> Vec<u8> {
    let mut row = String::from("{g: $graph::{nodes: [");
    for i in 0..n {
        row.push_str(&format!("{{id: n{i}, payload: {{i: {i}}}}},"));
    }
    row.push_str("], edges: [");
    for i in 0..n {
        row.push_str(&format!(
            "{{id: e{i}, ends: (n{i} -> n{}), payload: {i}}},",
            (i + 1) % n
        ));
    }
    row.push_str("]}}\n");
    row.into_bytes()
}

/// A graph past 65,536 nodes and edges is stored and reads back equal, and stamps the file
/// with schema version 3. The node, edge and byte caps hold when it is written, and name
/// themselves in the error; a reader takes it whatever its own caps.
#[test]
fn tables_store_graphs_past_65536_elements() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("big.pqlite");
    let db = db.to_str().unwrap();
    let big = ring_row(65_537);
    let run = |args: &[&str], query: &str, input: &[u8]| {
        let mut all = vec!["--db", db];
        all.extend_from_slice(args);
        run_ion_with_stdin(&all, query, input)
    };
    let (ok, _, err) = run(&[], "CREATE TABLE t; CREATE TABLE s", b"");
    assert!(ok, "{err}");
    let (ok, _, err) = run(
        &[],
        "INSERT INTO s SELECT t.name, t.g FROM stdin() t",
        GRAPH_ROWS,
    );
    assert!(ok, "{err}");
    assert_eq!(schema_version(db), 2, "a small graph needs 2");

    // Write limits
    for (args, message) in [
        (
            ["--max-graph-nodes", "65536"],
            "a graph with 65537 nodes cannot be stored; the limit is 65536 (--max-graph-nodes)",
        ),
        (
            ["--max-graph-edges", "65536"],
            "a graph with 65537 edges cannot be stored; the limit is 65536 (--max-graph-edges)",
        ),
        (
            ["--max-graph-bytes", "1000"],
            "a graph of more than 1000 bytes cannot be stored (--max-graph-bytes)",
        ),
        (
            ["--max-graph-bindings", "1000"],
            "more than the 1000 of --max-graph-bindings; raise it to store the graph",
        ),
    ] {
        let (ok, _, err) = run(&args, "INSERT INTO t SELECT t.g FROM stdin() t", &big);
        assert!(!ok && err.contains(message), "{args:?}: {err}");
    }
    assert_eq!(schema_version(db), 2, "nothing written");
    let (ok, _, err) = run(&[], "INSERT INTO t SELECT t.g FROM stdin() t", &big);
    assert!(ok, "{err}");
    assert_eq!(schema_version(db), 3);

    let (ok, stored, err) = run(&[], "SELECT t.g FROM t", b"");
    assert!(ok, "{err}");
    let (ok, read, err) = run(&[], "SELECT t.g FROM stdin() t", &big);
    assert!(ok, "{err}");
    assert_eq!(stored, read);

    // A reader's caps do not apply to what is stored
    let (ok, low, err) = run(
        &[
            "--max-graph-nodes",
            "1",
            "--max-graph-edges",
            "1",
            "--max-graph-bytes",
            "100",
        ],
        "SELECT t.g FROM t",
        b"",
    );
    assert!(ok, "{err}");
    assert_eq!(low, stored);
}

/// Reading a stored graph charges one unit per node, edge and payload value, and a statement's
/// reads must fit the budget together: GRAPH_ROWS' graph has 3 nodes, 1 edge and 5 payload values.
/// A statement charges each stored graph once, so a join that reads a table again for each outer
/// row charges each graph once, not once per outer row. The cache does not change the charge.
#[test]
fn reading_stored_graphs_charges_the_work_budget() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("work.pqlite");
    let db = db.to_str().unwrap();
    let run = |args: &[&str], query: &str, input: &[u8]| {
        let mut all = vec!["--db", db];
        all.extend_from_slice(args);
        run_ion_with_stdin(&all, query, input)
    };
    let (ok, _, err) = run(&[], "CREATE TABLE t", b"");
    assert!(ok, "{err}");
    let mut rows = 0;
    for added in [1, 2, 3] {
        // Each row has one 9-unit graph
        let input = GRAPH_ROWS.repeat(added);
        let (ok, _, err) = run(&[], "INSERT INTO t SELECT t.g FROM stdin() t", &input);
        assert!(ok, "{err}");
        rows += added;
        let need = 9 * rows;
        for (query, out_rows) in [
            ("SELECT t.g FROM t", rows),
            ("SELECT a.g FROM t a, t b", rows * rows),
            ("SELECT a.g FROM t a, t b, t c", rows * rows * rows),
        ] {
            for cache in ["1073741824", "0"] {
                let budget = need.to_string();
                let args = [
                    "--graph-cache-bytes",
                    cache,
                    "--max-graph-bindings",
                    &budget,
                ];
                let (ok, out, err) = run(&args, query, b"");
                assert!(ok, "exactly enough, cache {cache}: {query}: {err}");
                assert_eq!(out.matches("$graph::").count(), out_rows, "{query}");
                let budget = (need - 1).to_string();
                let args = [
                    "--graph-cache-bytes",
                    cache,
                    "--max-graph-bindings",
                    &budget,
                ];
                let (ok, _, err) = run(&args, query, b"");
                let message = format!(
                    "the statement's stored-graph reads passed the limit of {} units of graph work \
                     (--max-graph-bindings)",
                    need - 1
                );
                assert!(
                    !ok && err.contains(&message),
                    "cache {cache}: {query}: {err}"
                );
            }
        }
    }
}

/// The budget may be lowered, or raised up to `--max-query-budget`; above the cap, pqlite
/// refuses to start.
#[test]
fn graph_budget_is_raised_up_to_its_cap() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("cap.pqlite");
    let db = db.to_str().unwrap();
    let run = |args: &[&str], query: &str, input: &[u8]| {
        let mut all = vec!["--db", db];
        all.extend_from_slice(args);
        run_ion_with_stdin(&all, query, input)
    };
    let (ok, _, err) = run(
        &[],
        "CREATE TABLE t; INSERT INTO t SELECT t.g FROM stdin() t",
        GRAPH_ROWS,
    );
    assert!(ok, "{err}");
    // Lowered below the default, and raised to a lowered cap
    let (ok, _, err) = run(
        &["--max-query-budget", "9", "--max-graph-bindings", "9"],
        "SELECT t.g FROM t",
        b"",
    );
    assert!(ok, "raised to the cap: {err}");
    let (ok, _, err) = run(
        &["--max-query-budget", "9", "--max-graph-bindings", "10"],
        "SELECT t.g FROM t",
        b"",
    );
    assert!(
        !ok && err.contains(
            "Error: --max-graph-bindings: a graph work budget of 10 units is above the cap of 9 \
             (--max-query-budget)"
        ),
        "{err}"
    );
    // The default cap is 4 times the default budget
    let (ok, _, err) = run(
        &["--max-graph-bindings", "536870912"],
        "SELECT t.g FROM t",
        b"",
    );
    assert!(ok, "{err}");
    let (ok, _, err) = run(
        &["--max-graph-bindings", "536870913"],
        "SELECT t.g FROM t",
        b"",
    );
    assert!(!ok && err.contains("above the cap of 536870912"), "{err}");
}

/// `--max-match-work` raises or lowers the most work graph matching may do, up to the cap. The
/// error of a match that reaches it says how to raise it, in a query and in a write.
#[test]
fn graph_match_limit_is_set_up_to_its_cap() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("match.pqlite");
    let db = db.to_str().unwrap();
    let run = |args: &[&str], query: &str, input: &[u8]| {
        let mut all = vec!["--db", db];
        all.extend_from_slice(args);
        run_ion_with_stdin(&all, query, input)
    };
    let nodes: Vec<String> = (0..10).map(|i| format!("{{id: n{i}}}")).collect();
    let input = format!(
        "{{g: $graph::{{nodes: [{}], edges: []}}}}",
        nodes.join(", ")
    );
    let (ok, _, err) = run(
        &[],
        "CREATE TABLE t; INSERT INTO t SELECT t.g FROM stdin() t",
        input.as_bytes(),
    );
    assert!(ok, "{err}");

    // Six path patterns over ten nodes have 1,000,000 matches, of six nodes each
    let matches = "SELECT COUNT(*) AS n FROM t AS s, \
                   GRAPH_TABLE (s.g MATCH (a), (b), (c), (d), (e), (f) COLUMNS (1 AS k)) AS r";
    let into_table = format!("CREATE TABLE u AS ({matches})");
    let reached = |limit: &str| {
        format!(
            "the query's graph matching reached its work limit (--max-match-work {limit}) at path \
             pattern"
        )
    };
    for statement in [matches, &into_table] {
        let (ok, _, err) = run(&[], statement, b"");
        assert!(!ok && err.contains(&reached("1000000")), "{err}");
    }
    let (ok, _, err) = run(&["--max-match-work", "5"], matches, b"");
    assert!(!ok && err.contains(&reached("5")), "{err}");
    let (ok, out, err) = run(&["--max-match-work", "10000000"], matches, b"");
    assert!(ok && out.contains("{n: 1000000}"), "{out}{err}");

    // `@` names the row, as PQLITE.md says. Without it, `t.g` reads the whole table, so it is
    // MISSING, and FROM gives one row for that
    for (graph, rows) in [("@t.g", "{n: 10}"), ("t.g", "{n: 1}")] {
        let query = format!(
            "SELECT COUNT(*) AS n FROM t, GRAPH_TABLE ({graph} MATCH (a) COLUMNS (1 AS k)) AS r"
        );
        let (ok, out, err) = run(&[], &query, b"");
        assert!(ok && out.contains(rows), "{query}: {out}{err}");
    }

    // The cap bounds raising the limit. A cap below the default leaves the default as it is
    let pairs =
        "SELECT COUNT(*) AS n FROM t AS s, GRAPH_TABLE (s.g MATCH (a), (b) COLUMNS (1 AS k)) AS r";
    let budget = &["--max-query-budget", "100", "--max-graph-bindings", "100"];
    let (ok, _, err) = run(budget, pairs, b"");
    assert!(ok, "{err}");
    let raised = [&budget[..], &["--max-match-work", "1000001"]].concat();
    let (ok, _, err) = run(&raised, pairs, b"");
    assert!(
        !ok && err.contains(
            "Error: --max-match-work: a graph match limit of 1000001 units is above the cap of \
             1000000 (--max-query-budget, but at least 1000000)"
        ),
        "{err}"
    );
}

/// Runs `query` in `session` and returns how many rows it gave.
fn rows_in(session: &PqliteSession, query: &str) -> usize {
    let cmd = Commands::Exec {
        query: query.to_string(),
    };
    match session.run(&cmd).0.expect(query) {
        RunOutcome::Query(handle) => {
            let (n, _) = handle
                .drain(|rows, _shape| {
                    let mut n = 0;
                    while let Some(row) = rows.next() {
                        row.map_err(|e| format!("{e:?}"))?;
                        n += 1;
                    }
                    Ok(n)
                })
                .expect(query);
            n
        }
        RunOutcome::Statement(_) => 0,
    }
}

/// A commit by another process, with no call into this session, makes its cached graphs
/// unreachable: the next read sees a newer snapshot, drops the old entries and reads the new rows.
#[test]
fn a_commit_by_another_process_drops_cached_graphs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.pqlite");
    let session = PqliteSession::open(&path, DebugFlags::default()).unwrap();
    let cache = Arc::clone(session.graph_settings().graph_cache());
    rows_in(&session, "CREATE TABLE t");
    let (ok, _, err) = run_ion_with_stdin(
        &["--db", path.to_str().unwrap()],
        "INSERT INTO t SELECT t.g FROM stdin() t",
        GRAPH_ROWS,
    );
    assert!(ok, "{err}");

    assert_eq!(rows_in(&session, "SELECT t.g FROM t"), 1);
    assert_eq!(rows_in(&session, "SELECT t.g FROM t"), 1);
    assert_eq!(cache.hits_and_misses(), (1, 1), "the second read hits");

    let (ok, _, err) = run_ion_with_stdin(
        &["--db", path.to_str().unwrap()],
        "INSERT INTO t SELECT t.g FROM stdin() t",
        GRAPH_ROWS,
    );
    assert!(ok, "{err}");
    assert_eq!(
        rows_in(&session, "SELECT t.g FROM t"),
        2,
        "the new row is read"
    );
    assert_eq!(
        cache.hits_and_misses(),
        (1, 3),
        "both rows missed at the newer snapshot"
    );
    assert_eq!(cache.len(), 2, "only the newer snapshot's graphs are kept");
}

/// A graph read from a row matches per row, laterally, and the `(g MATCH ...)` form reads it
/// too.
#[test]
fn graphs_from_rows_match_laterally() {
    let input = br#"{name: "one", g: $graph::{nodes: [{id: a, payload: {w: 1}}, {id: b}], edges: [{id: e, labels: ["K"], ends: (a -> b)}]}}
{name: "two", g: $graph::{nodes: [{id: x}], edges: []}}
{name: "none", g: 5}
"#;
    let (ok, stdout, stderr) = run_ion_with_stdin(
        &[],
        "SELECT t.name, r.s, r.w FROM stdin() t, \
         GRAPH_TABLE (t.g MATCH (s) -[:K]-> (d) COLUMNS (ELEMENT_ID(s) AS s, s.w AS w)) AS r",
        input,
    );
    assert!(ok, "stderr: {stderr}");
    // pqlite runs in permissive mode, where a value that is no graph matches as MISSING,
    // which FROM reads as one row of MISSING
    assert_eq!(
        stdout.trim(),
        "{rows: $bag::[{name: \"one\", s: \"a\", w: 1}, {name: \"none\"}]}"
    );
    let (ok, stdout, stderr) = run_ion_with_stdin(
        &[],
        "SELECT VALUE COUNT(*) FROM stdin() t, (t.g MATCH (n)) AS m",
        input,
    );
    assert!(ok, "stderr: {stderr}");
    // Three nodes, and the non-graph `5` scanned as one row of MISSING
    assert_eq!(stdout.trim(), "{rows: $bag::[4]}");
}

/// A property graph kept by a session is built again after another process commits to one of its
/// tables, or makes the graph again, and is kept when that process writes to another table.
#[test]
fn a_commit_by_another_process_builds_a_property_graph_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("shared.pqlite");
    let session = PqliteSession::open(&path, DebugFlags::default()).unwrap();
    let cache = Arc::clone(session.graph_settings().graph_cache());
    let other_process = |statement: &str| {
        let (ok, _, err) = run_ion_with_stdin(&["--db", path.to_str().unwrap()], statement, b"");
        assert!(ok, "{err}");
    };
    rows_in(
        &session,
        "CREATE TABLE t AS (SELECT * FROM << {'id': 1} >>)",
    );
    rows_in(&session, "CREATE TABLE u");
    rows_in(
        &session,
        "CREATE PROPERTY GRAPH g VERTEX TABLES (t KEY (id))",
    );
    let nodes = "SELECT * FROM (g MATCH (a)) AS m";

    assert_eq!(rows_in(&session, nodes), 1);
    other_process("INSERT INTO u SELECT * FROM << {'id': 1} >>");
    assert_eq!(rows_in(&session, nodes), 1);
    assert_eq!(cache.hits_and_misses(), (1, 1));

    other_process("INSERT INTO t SELECT * FROM << {'id': 2} >>");
    assert_eq!(rows_in(&session, nodes), 2);
    assert_eq!(cache.hits_and_misses(), (1, 2));

    other_process("DROP PROPERTY GRAPH g RESTRICT");
    other_process("CREATE PROPERTY GRAPH g VERTEX TABLES (u KEY (id))");
    assert_eq!(rows_in(&session, nodes), 1);
    assert_eq!(cache.hits_and_misses(), (1, 3));
}

/// Runs `query` with each `F` in it as the path, in quotes, of a new file `name` that holds `bytes`.
fn read_file(name: &str, bytes: &[u8], query: &str) -> (bool, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(name);
    std::fs::write(&path, bytes).unwrap();
    run_exec(&query.replace('F', &format!("'{}'", path.display())))
}

/// The rows of `SELECT * FROM read(F)`, or of `read(F, options)`, without the `<<` and `>>`.
fn csv_rows(name: &str, bytes: &[u8], options: &str) -> String {
    let (ok, stdout, stderr) = read_file(name, bytes, &format!("select * from read(F{options})"));
    assert!(ok, "stderr: {stderr}");
    let rows = stdout
        .trim()
        .trim_start_matches("<<")
        .trim_end_matches(">>");
    rows.trim().replace("\n  ", " ")
}

fn csv_error(bytes: &[u8], options: &str) -> String {
    let (ok, stdout, stderr) =
        read_file("x.csv", bytes, &format!("select * from read(F{options})"));
    assert!(!ok, "stdout: {stdout}");
    stderr
}

/// A column gets one type from all of its values, and only if each one prints back as it was.
#[test]
fn csv_columns_get_one_type() {
    let rows = |text: &str| csv_rows("x.csv", text.as_bytes(), "");
    assert_eq!(
        rows("id,zip,price,ok,note\n1,02139,3,true,\n-20,10001,2.50,FALSE,\"\"\n,,,,\n"),
        "{ 'id': 1, 'zip': '02139', 'price': 3, 'ok': true, 'note': NULL }, \
         { 'id': -20, 'zip': '10001', 'price': 2.50, 'ok': false, 'note': NULL }, \
         { 'id': NULL, 'zip': NULL, 'price': NULL, 'ok': NULL, 'note': NULL }"
    );
    // Each of these keeps its column a string
    for text in [
        "+5",
        "1e5",
        "-0",
        "00",
        "0x1F",
        "1_000",
        ".5",
        "5.",
        " 7",
        "NaN",
        "2024-01-02",
    ] {
        assert_eq!(
            rows(&format!("a\n1\n{text}\n")),
            format!("{{ 'a': '1' }}, {{ 'a': '{text}' }}")
        );
    }
    assert_eq!(rows("a\n1\ntrue\n"), "{ 'a': '1' }, { 'a': 'true' }");
    // Past 64 bits, a decimal, and past a decimal, a string
    assert_eq!(
        rows("a\n9223372036854775807\n"),
        "{ 'a': 9223372036854775807 }"
    );
    assert_eq!(
        rows("a,b\n9223372036854775808,123456789012345678901234567890\n"),
        "{ 'a': 9223372036854775808, 'b': '123456789012345678901234567890' }"
    );
}

#[test]
fn csv_follows_rfc_4180() {
    // A byte order mark, CRLF, a delimiter, a quote and a line break in quotes, and a last line
    // with no line break
    let text = "\u{feff}a, b \r\n\"x, \"\"y\"\"\r\nz\", 1 \r\n\r\n\"\",\u{e9}";
    assert_eq!(
        csv_rows("x.CSV", text.as_bytes(), ""),
        "{ 'a': 'x, \"y\"\r\nz', 'b': ' 1 ' }, { 'a': NULL, 'b': '\u{e9}' }"
    );
    assert_eq!(
        csv_rows("x.tsv", b"a\tb\n1\tx,y\n", ""),
        "{ 'a': 1, 'b': 'x,y' }"
    );
    // Rows of one empty value, the last of them too
    assert_eq!(
        csv_rows("x.csv", b"a\n\"\"\n1\n\"\"\n\"\"", ""),
        "{ 'a': NULL }, { 'a': 1 }, { 'a': NULL }, { 'a': NULL }"
    );
    for empty in ["", "\n", "\r\n\n", "\u{feff}"] {
        assert_eq!(csv_rows("x.csv", empty.as_bytes(), ""), "");
        assert_eq!(
            csv_rows("x.csv", empty.as_bytes(), ", {'header': false}"),
            ""
        );
    }
    assert_eq!(csv_rows("x.csv", b"a,b\n", ""), "");
}

#[test]
fn csv_options() {
    assert_eq!(
        csv_rows(
            "x.txt",
            b"a;b\n1;2\n",
            ", {'type': 'csv', 'delimiter': ';'}"
        ),
        "{ 'a': 1, 'b': 2 }"
    );
    assert_eq!(
        csv_rows("x.csv", b"1,x\n2,y\n", ", {'header': false}"),
        "{ '_1': 1, '_2': 'x' }, { '_1': 2, '_2': 'y' }"
    );
    assert_eq!(
        csv_rows("x.csv", b"a,\n1,\n", ", {'conversion': 'none'}"),
        "{ 'a': '1', '_2': NULL }"
    );
    assert_eq!(
        csv_rows("x.csv", b"{a: 1}", ", {'type': 'ion'}"),
        "{ 'a': 1 }"
    );
    for (options, error) in [
        (", 5", "must be a struct of options"),
        (", {'typ': 'csv'}", "no option 'typ'; the options are"),
        (
            ", {'type': 'xml'}",
            "the option 'type' is 'csv', 'tsv', 'json' or 'ion'",
        ),
        (
            ", {'delimiter': ';;'}",
            "the option 'delimiter' is one ASCII character",
        ),
        (", {'header': 1}", "the option 'header' is true or false"),
        (
            ", {'conversion': 'all'}",
            "the option 'conversion' is 'auto', or 'none'",
        ),
        (
            ", {'type': 'json', 'header': true}",
            "the option 'header' is only for CSV",
        ),
    ] {
        let stderr = csv_error(b"a\n1\n", options);
        assert!(stderr.contains(error), "{options}: {stderr}");
    }
}

#[test]
fn csv_errors_name_the_line() {
    for (bytes, error) in [
        (
            &b"a,b\n1,2\n3\n"[..],
            "line 3 has 1 value, but line 1 has 2",
        ),
        (
            b"a,b\n1,\"x\n2,y\n",
            "a double quote in the row at line 2 is not closed",
        ),
        (
            b"a\n1\n\"x\"\"",
            "a double quote in the row at line 3 is not closed",
        ),
        (b"a\nx\n\xe9\n", "line 3 is not UTF-8 text"),
    ] {
        let stderr = csv_error(bytes, "");
        assert!(stderr.contains(error), "{stderr}");
    }
    let (ok, _, stderr) = run_exec("SELECT * FROM read('/dev/null', {'type': 'csv'})");
    assert!(!ok && stderr.contains("it cannot be a pipe"), "{stderr}");
}

/// Two columns can get one name. `*` has both, and the name reads the first.
#[test]
fn csv_columns_can_share_a_name() {
    assert_eq!(
        csv_rows("x.csv", b"a,,_2,a\n1,2,3,4\n", ""),
        "{ 'a': 1, '_2': 2, '_2': 3, 'a': 4 }"
    );
    let (ok, stdout, stderr) = read_file(
        "x.csv",
        b"a,,_2,a\n1,2,3,4\n",
        "select t.a, t._2 from read(F) t",
    );
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout, "<<\n  { 'a': 1, '_2': 2 }\n>>\n");
    let stderr = csv_error(",".repeat(65_536).as_bytes(), "");
    let error = "line 1 has 65537 values, and a row can have at most 65536";
    assert!(stderr.contains(error), "{stderr}");
}

/// Columns by name, in any case, a column that is not there, and a join that reads the file again.
#[test]
fn csv_columns_by_name() {
    let (ok, stdout, stderr) = read_file(
        "x.csv",
        b"Id,boss\n1,\n2,1\n",
        "select a.id, a.\"id\" as exact, b.Id as boss, a.nope from read(F) a, read(F) b where a.boss = b.id",
    );
    assert!(ok, "stderr: {stderr}");
    assert_eq!(stdout, "<<\n  { 'id': 2, 'boss': 1 }\n>>\n");
}

/// Processes that build one graph from one file at the same time, on any number of threads, all
/// get it right.
#[test]
fn processes_build_a_property_graph_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("build.pqlite");
    let db = db.to_str().unwrap();
    let mut input = String::new();
    for i in 0..20_000 {
        input += &format!("{{\"id\": {i}, \"next\": {}}}\n", (i + 1) % 20_000);
    }
    let setup = "CREATE TABLE t AS (SELECT * FROM stdin() AS t); \
                 CREATE PROPERTY GRAPH g VERTEX TABLES (t KEY (id)) EDGE TABLES (t AS e KEY (id) \
                 SOURCE KEY (id) REFERENCES t (id) DESTINATION KEY (next) REFERENCES t (id))";
    let (ok, _, err) = run_ion_with_stdin(&["--db", db], setup, input.as_bytes());
    assert!(ok, "{err}");

    let query = "SELECT VALUE COUNT(*) FROM (g MATCH (a)-[e]->(b)) AS m";
    let run = |threads: &str| {
        let args = ["--db", db, "--graph-build-threads", threads];
        run_ion_with_stdin(&args, query, b"")
    };
    std::thread::scope(|scope| {
        let all = ["1", "2", "8", "8"].map(|threads| scope.spawn(move || run(threads)));
        for process in all {
            let (ok, out, err) = process.join().unwrap();
            assert!(ok && out.contains("20000"), "{out} {err}");
        }
    });
    for refused in ["0", "65"] {
        let (ok, _, err) = run(refused);
        assert!(!ok && err.contains("1..=64"), "{err}");
    }
}
