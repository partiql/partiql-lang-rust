//! Ctrl-C stops the running statement and nothing else. In a process of its own, since the signal
//! reaches every session of the process.
#![cfg(unix)]

use std::time::Duration;

use partiql_tools::interrupt;
use partiql_tools::session::{Commands, DebugFlags, PqliteSession, RunOutcome};

/// The rows that `query` returns or writes.
fn run(session: &PqliteSession, query: &str) -> Result<u64, String> {
    let query = query.to_string();
    let outcome = session.run(&Commands::Exec { query }).0;
    match outcome.map_err(|e| e.to_string())? {
        RunOutcome::Query(rows) => {
            let ran = rows.drain(|_, _| Ok(())).map_err(|e| e.to_string())?;
            Ok(ran.1.row_count)
        }
        RunOutcome::Statement(done) => Ok(done.rows().unwrap_or(0)),
    }
}

#[test]
fn ctrl_c_undoes_the_running_write_and_keeps_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let session = PqliteSession::open(&dir.path().join("t.pqlite"), DebugFlags::default()).unwrap();
    run(&session, "CREATE TABLE t AS (SELECT * FROM mem(3, 1))").unwrap();
    // The second call must not make the first Ctrl-C end the process
    interrupt::listen().unwrap();
    interrupt::listen().unwrap();

    // Each of these reads more rows than it could in a day
    for endless in [
        "INSERT INTO t SELECT m.a FROM mem(1000000000000, 1) AS m WHERE m.a < 5",
        "CREATE TABLE u AS (SELECT m.a FROM mem(1000000000000, 1) AS m WHERE m.a < 5)",
        "UPDATE t SET a = 9 WHERE (SELECT VALUE COUNT(*) FROM mem(1000000000000, 1)) = 0",
        "DELETE FROM t WHERE (SELECT VALUE COUNT(*) FROM mem(1000000000000, 1)) > 0",
        "SELECT COUNT(*) FROM mem(1000000000000, 1)",
        "SELECT COUNT(*) FROM t AS a, t AS b, mem(1000000, 1) AS c, t AS d, mem(1000000, 1) AS e",
    ] {
        let ctrl_c = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            signal_hook::low_level::raise(signal_hook::consts::SIGINT).unwrap();
        });
        let error = run(&session, endless).expect_err(endless);
        ctrl_c.join().unwrap();
        assert!(error.contains("interrupted"), "{error}");
        assert!(interrupt::requested());
        interrupt::reset();

        assert_eq!(run(&session, "SELECT * FROM t"), Ok(3), "after {endless}");
        // It would wait forever if a write transaction were still open
        if let Err(e) = run(&session, "CREATE TABLE w") {
            assert!(e.contains("exists"), "{e}");
        }
        let tables = run(&session, "SELECT * FROM _tables");
        assert_eq!(tables, Ok(3), "_tables, t and w, after {endless}");
    }
}
