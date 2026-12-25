//! A statement reads the database as one commit left it, whatever other statements of this process
//! or of another one commit meanwhile, and it lets go of that state when it ends.
#![cfg(unix)]

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use partiql_tools::session::{
    render_query_text, Commands, DebugFlags, PqliteSession, QueryHandle, RunOutcome,
};

const PQLITE: &str = env!("CARGO_BIN_EXE_pqlite");
/// More than the 64 rows that a scan copies at a time, by a few times.
const ROWS: usize = 300;

struct Db {
    session: PqliteSession,
    path: PathBuf,
    _dir: tempfile::TempDir,
}

/// The tables `t` and `u` with `ROWS` rows each, `{id, n: 0}` and `{id, n: 0, u: true}`, and the
/// property graph `g` whose nodes are the rows of `t`.
fn open() -> Db {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.pqlite");
    let session = PqliteSession::open(&path, DebugFlags::default()).unwrap();
    let rows = |more: &str| {
        let rows: Vec<_> = (0..ROWS)
            .map(|id| format!("{{'id': {id}, 'n': 0{more}}}"))
            .collect();
        rows.join(", ")
    };
    let db = Db {
        session,
        path,
        _dir: dir,
    };
    db.run(&format!(
        "CREATE TABLE t AS (SELECT * FROM << {} >>)",
        rows("")
    ));
    db.run(&format!(
        "CREATE TABLE u AS (SELECT * FROM << {} >>)",
        rows(", 'u': true")
    ));
    db.run("CREATE PROPERTY GRAPH g VERTEX TABLES (t KEY (id))");
    db
}

impl Db {
    fn start(&self, sql: &str) -> Result<RunOutcome, String> {
        let query = sql.to_string();
        let (outcome, _) = self.session.run(&Commands::Exec { query });
        outcome.map_err(|e| e.to_string())
    }

    fn query(&self, sql: &str) -> QueryHandle {
        match self.start(sql) {
            Ok(RunOutcome::Query(handle)) => handle,
            Ok(RunOutcome::Statement(_)) => panic!("{sql} is not a query"),
            Err(e) => panic!("{sql}: {e}"),
        }
    }

    /// Runs a statement that writes.
    fn run(&self, sql: &str) {
        match self.start(sql) {
            Ok(RunOutcome::Statement(_)) => {}
            Ok(RunOutcome::Query(_)) => panic!("{sql} is a query"),
            Err(e) => panic!("{sql}: {e}"),
        }
    }

    /// The one value of a query that gives one row.
    fn value(&self, sql: &str) -> String {
        let mut text = Vec::new();
        self.query(sql)
            .drain(|rows, shape| Ok(render_query_text(rows, shape, &mut text)?))
            .unwrap();
        let text = String::from_utf8(text).unwrap();
        text.trim_matches(|c: char| "<>[]".contains(c) || c.is_whitespace())
            .to_string()
    }
}

/// Runs `sql` in another process.
fn elsewhere(path: &Path, sql: &str) {
    let out = Command::new(PQLITE)
        .args(["exec", "--db"])
        .arg(path)
        .arg(sql)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{sql}: {err}");
}

/// How many rows `handle` gives when `between` runs after its first one, if it has one.
fn rows_with(handle: QueryHandle, between: impl FnOnce()) -> usize {
    let rows = handle.drain(|rows, _| {
        rows.next().transpose()?;
        between();
        Ok(())
    });
    rows.unwrap().1.row_count as usize
}

/// Changes every row of `t` and `u`, removes many and adds some.
const CHANGES: &str = "UPDATE t SET n = 1; DELETE FROM t WHERE id >= 100; INSERT INTO t \
     SELECT x.id + 1000 AS id, 1 AS n FROM t AS x; UPDATE u SET n = 1; DELETE FROM u WHERE id < 250";

/// Each query gives `ROWS` rows from the state before `CHANGES`, and other numbers after them.
const QUERIES: [&str; 5] = [
    "SELECT * FROM t WHERE t.n = 0",
    "SELECT * FROM t AS a JOIN u AS b ON a.id = b.id WHERE a.n = 0 AND b.n = 0",
    // The subquery reads `u` again for each row
    "SELECT * FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.id <= t.id AND u.id >= t.id AND u.n = 0)",
    "SELECT * FROM t WHERE t.id < 150 OUTER UNION ALL SELECT * FROM u WHERE u.id >= 150 AND u.n = 0",
    "SELECT * FROM GRAPH_TABLE (g MATCH (a) COLUMNS (a.id AS id, a.n AS n)) AS v \
     JOIN t ON v.id = t.id WHERE v.n = 0 AND t.n = 0",
];

#[test]
fn a_commit_of_another_process_changes_no_running_query() {
    for sql in QUERIES {
        let db = open();
        let changes = || elsewhere(&db.path, CHANGES);
        assert_eq!(rows_with(db.query(sql), changes), ROWS, "{sql}");
        assert_ne!(rows_with(db.query(sql), || ()), ROWS, "{sql} afterwards");
    }
}

/// The graph of a query is built when the query starts, and its tables are read later.
#[test]
fn a_commit_before_the_first_row_changes_no_query() {
    for sql in QUERIES {
        let db = open();
        let handle = db.query(sql);
        elsewhere(&db.path, CHANGES);
        assert_eq!(rows_with(handle, || ()), ROWS, "{sql}");
    }
}

#[test]
fn a_write_of_this_process_changes_no_running_query() {
    for sql in QUERIES {
        let db = open();
        let changes = || CHANGES.split(';').for_each(|sql| db.run(sql));
        assert_eq!(rows_with(db.query(sql), changes), ROWS, "{sql}");
        assert_ne!(rows_with(db.query(sql), || ()), ROWS, "{sql} afterwards");
    }
}

/// LMDB can give one number to the tables of two open transactions.
#[test]
fn queries_that_are_open_at_once_read_their_own_tables() {
    let db = open();
    let of_u = "SELECT * FROM u WHERE u.u";
    let of_t = "SELECT * FROM t WHERE t.u IS MISSING";
    let (first, second) = (db.query(of_t), db.query(of_u));
    let inner = || {
        let third = || assert_eq!(rows_with(db.query(of_t), || ()), ROWS);
        assert_eq!(rows_with(second, third), ROWS);
        db.run("CREATE TABLE v AS (SELECT * FROM u)");
        assert_eq!(
            rows_with(db.query("SELECT * FROM v WHERE v.u"), || ()),
            ROWS
        );
    };
    assert_eq!(rows_with(first, inner), ROWS);
}

#[test]
fn a_table_dropped_or_made_by_another_process() {
    let db = open();
    let handle = db.query("SELECT * FROM u");
    // Another table takes its name, and its place in the file
    elsewhere(
        &db.path,
        "DROP TABLE u; CREATE TABLE w AS (SELECT * FROM t)",
    );
    assert_eq!(rows_with(handle, || ()), ROWS);
    let error = |sql: &str| db.start(sql).err().expect(sql);
    assert!(error("SELECT * FROM u").contains("Table 'u' not found"));
    assert!(error("INSERT INTO t SELECT * FROM u").contains("Table 'u' not found"));
    elsewhere(&db.path, "CREATE TABLE u; DROP TABLE w");
    assert_eq!(db.value("SELECT VALUE COUNT(*) FROM u"), "0");
}

/// The source of each write runs `exec()`, which makes another process commit to its table. A write
/// that held a lock while it reads would wait for that process forever.
#[test]
fn an_insert_reads_one_state_and_waits_for_nothing() {
    for (from, into) in [("t", "t"), ("t", "u")] {
        let db = open();
        let command = format!(
            "{PQLITE} exec --db {} \"UPDATE {from} SET n = 1; DELETE FROM {from} WHERE id >= 200\" \
             >/dev/null 2>&1; echo {{\\\"c\\\": 1}}",
            db.path.display()
        );
        db.run(&format!(
            "INSERT INTO {into} SELECT x.id + 1000 AS id, x.n FROM {from} AS x, exec('{command}') AS c"
        ));
        let count = |rows: &str| db.value(&format!("SELECT VALUE COUNT(*) FROM {rows}"));
        let old = format!("{into} AS x WHERE x.id >= 1000 AND x.n = 0");
        assert_eq!(count(&old), ROWS.to_string(), "{from} {into}");
        assert_eq!(count(&format!("{from} AS x WHERE x.n = 1")), "200");
        db.run(&format!("INSERT INTO {into} SELECT * FROM {from}"));
        db.run(&format!("CREATE TABLE copy AS (SELECT * FROM {from})"));
    }
}

fn size(db: &Db) -> u64 {
    std::fs::metadata(&db.path).unwrap().len()
}

/// Between the two sizes that [`grows`] can see, in bytes. 100 small writes add nothing if they can use
/// freed pages again. If not, each copies at least two pages, of 4 KiB or more.
const GROWN: u64 = 500_000;

/// Whether the file grows while many small writes commit. It does if LMDB can't use the pages
/// again that they free, which is as long as an older snapshot is open.
fn grows(db: &Db) -> bool {
    let write = |id| db.run(&format!("UPDATE t SET n = 2 WHERE id = {id}"));
    // The first writes take the pages that a snapshot kept until now
    (0..10).for_each(write);
    let before = size(db);
    (0..100).for_each(write);
    size(db) - before > GROWN
}

#[test]
fn a_query_closes_its_snapshot_when_it_ends() {
    let db = open();
    let open_query = db.query("SELECT * FROM t");
    assert!(grows(&db), "an open query keeps the pages");
    drop(open_query);
    assert!(!grows(&db), "dropped before it ran");

    let ends: [(&str, fn(QueryHandle) -> bool); 4] = [
        ("SELECT * FROM t", |q| q.drain(|_, _| Ok(())).is_ok()),
        ("SELECT * FROM t LIMIT 1", |q| {
            q.drain(|_, _| Ok(())).is_ok()
        }),
        // As when a pager quits
        ("SELECT * FROM t", |q| {
            q.drain(|rows, _| {
                rows.next().expect("a row")?;
                Err::<(), _>("broken pipe".into())
            })
            .is_err()
        }),
        ("SELECT * FROM t", |q| {
            q.drain(|_, _| Err::<(), _>("at once".into())).is_err()
        }),
    ];
    for (sql, end) in ends {
        assert!(end(db.query(sql)), "{sql}");
        assert!(!grows(&db), "{sql}");
    }
    for refused in [
        "SELECT * FROM t, nothing",
        "INSERT INTO t SELECT * FROM t, nothing",
        "UPDATE t SET id.x = 1",
        "CREATE TABLE t AS (SELECT * FROM u)",
    ] {
        db.start(refused).err().expect(refused);
        assert!(!grows(&db), "{refused}");
    }
    // It has its graph and reads no table
    let of_graph = db.query("SELECT * FROM GRAPH_TABLE (g MATCH (a) COLUMNS (a.id AS id)) AS v");
    assert!(!grows(&db), "a query of a graph");
    assert_eq!(rows_with(of_graph, || ()), ROWS);
}

/// A pqlite that has printed `head` of its rows and waits, since a pipe can't hold the rest.
struct Reader {
    child: Child,
    head: [u8; 100],
}

impl Reader {
    fn start(db: &Db) -> Self {
        let mut child = Command::new(PQLITE)
            .args(["exec", "--format", "ion", "--db"])
            .arg(&db.path)
            .arg("SELECT a.id AS a, b.id AS b FROM t AS a, t AS b")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut head = [0; 100];
        child
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut head)
            .unwrap();
        Reader { child, head }
    }

    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    fn finish(self) -> String {
        let out = self.child.wait_with_output().unwrap();
        assert!(out.status.success());
        String::from_utf8([&self.head[..], &out.stdout].concat()).unwrap()
    }
}

/// A process that dies in a query can't close its snapshot, so the next write does. It leaves that of
/// a process that still runs.
#[test]
fn a_write_closes_the_snapshot_of_a_dead_process_only() {
    let db = open();
    let (dies, lives) = (Reader::start(&db), Reader::start(&db));
    dies.kill();
    assert!(grows(&db), "one still reads");
    assert_eq!(lives.finish().matches("b:").count(), ROWS * ROWS);
    assert!(!grows(&db), "none reads");
    Reader::start(&db).kill();
    assert!(!grows(&db), "the one that read is dead");
}
