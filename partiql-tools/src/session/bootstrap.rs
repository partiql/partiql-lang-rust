//! DB open + schema migration ladder. Callers (CLI, tests) go through
//! `open_and_bootstrap`; direct construction is disallowed.

use std::path::Path;
use std::sync::Arc;

use crate::common::parse_statements;
use crate::session::debug::DebugFlags;
use crate::session::exec;
use crate::storage::{HeedDB, StorageError};

/// The schema version this binary bootstraps to and requires.
///
/// Version 2 adds graph columns (`TAG_GRAPH`). A version 1 file is a valid version 2 file, so
/// opening one migrates nothing; the first graph written stamps the file 2 (see
/// [`require_graphs`]), so that an older binary refuses it at open rather than failing per row.
pub(super) const CURRENT_SCHEMA_VERSION: u32 = 2;

/// The schema version that first has graph columns.
const GRAPHS_SCHEMA_VERSION: u32 = 2;

/// Stamp `db` with the version that has graph columns, before a graph is written to it.
///
/// The open checks the version once, so this check also catches a newer pqlite that stamped the
/// file past this binary's version while it was open.
pub(super) fn require_graphs(db: &Arc<HeedDB>) -> Result<(), Box<dyn std::error::Error>> {
    // A read first, so that a file already at 2 takes no write transaction per statement
    let version = match db.read_schema_version()? {
        v if v >= GRAPHS_SCHEMA_VERSION => v,
        _ => db.set_schema_version(GRAPHS_SCHEMA_VERSION)?,
    };
    if version > CURRENT_SCHEMA_VERSION {
        return Err(newer_than_this_binary(version));
    }
    Ok(())
}

fn newer_than_this_binary(version: u32) -> Box<dyn std::error::Error> {
    format!(
        "database schema version {version} is newer than this binary \
         supports ({CURRENT_SCHEMA_VERSION}); upgrade pqlite"
    )
    .into()
}

#[cfg(test)]
mod graph_stamp_tests {
    use super::*;

    fn db_at(version: u32) -> (tempfile::TempDir, Arc<HeedDB>) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(HeedDB::open(&dir.path().join("g.pqlite")).unwrap());
        if version > 0 {
            db.set_schema_version(version).unwrap();
        }
        (dir, db)
    }

    /// A file below 2 is stamped 2; one at 2 stays; one past this binary is refused, also
    /// when a newer pqlite stamped it after this one opened it.
    #[test]
    fn graphs_stamp_version_2_and_refuse_newer_files() {
        for (before, after) in [(0, 2), (1, 2), (2, 2)] {
            let (_dir, db) = db_at(before);
            require_graphs(&db).expect("stamps or keeps 2");
            assert_eq!(db.read_schema_version().unwrap(), after);
        }
        let (_dir, db) = db_at(CURRENT_SCHEMA_VERSION + 1);
        let err = require_graphs(&db).expect_err("a newer file");
        assert!(
            err.to_string()
                .contains("newer than this binary supports (2)"),
            "{err}"
        );
        assert_eq!(
            db.read_schema_version().unwrap(),
            CURRENT_SCHEMA_VERSION + 1
        );
    }
}

/// Open the DB and bring it to CURRENT_SCHEMA_VERSION. Idempotent + crash-safe.
pub(super) fn open_and_bootstrap(path: &Path) -> Result<Arc<HeedDB>, Box<dyn std::error::Error>> {
    let db = Arc::new(HeedDB::open(path)?);
    let version = db.read_schema_version()?;
    if version > CURRENT_SCHEMA_VERSION {
        return Err(format!(
            "database schema version {version} is newer than this binary \
             supports ({CURRENT_SCHEMA_VERSION}); upgrade pqlite"
        )
        .into());
    }
    // A stamped current version must satisfy its postcondition (one extra
    // catalog lookup at startup — a deliberate integrity check).
    if version >= 1 && !db.tables_has_self_entry()? {
        return Err(format!(
            "database reports schema version {version} but the _tables catalog \
             is missing or incomplete"
        )
        .into());
    }
    // Migration ladder: each future migration is its own `version < N` block
    // that stamps N, so an older DB runs every step in order. Bumping
    // CURRENT_SCHEMA_VERSION alone is not enough — add a block. Version 2 is the exception: it
    // has no migration, and `require_graphs` stamps it when the first graph is written.
    if version < 1 {
        bootstrap_v1(&db)?;
        let stamped = db.set_schema_version(1)?;
        // Guards a concurrent writer that stamped a newer version between our
        // read above and this stamp; monotonic set returns that higher version.
        if stamped > CURRENT_SCHEMA_VERSION {
            return Err(format!(
                "database schema version {stamped} is newer than this binary \
                 supports ({CURRENT_SCHEMA_VERSION}); upgrade pqlite"
            )
            .into());
        }
    }
    Ok(db)
}

/// Run the v1 bootstrap script. The `;`-separated script is parsed as a unit
/// and each statement executed in order. Idempotent: a crash-recovery DB whose
/// _tables already exists yields a typed StorageError::TableExists, reconciled
/// against the self-entry; any other error propagates.
fn bootstrap_v1(db: &Arc<HeedDB>) -> Result<(), Box<dyn std::error::Error>> {
    // include_str! resolves relative to this file's directory (src/session/),
    // which is the same depth as the old bin (src/bin/); the path is unchanged.
    let script = include_str!("../bootstrap/v1.pql");
    let debug = DebugFlags::from_args(&[]);
    let parsed = parse_statements(script).map_err(|e| format!("Parse error: {:?}", e))?;
    for stmt in &parsed.statements {
        // Bootstrap statements run muted: no timing footer, no captured debug.
        match exec::execute_statement_silent(stmt, &debug, Arc::clone(db)) {
            Ok(()) => {}
            Err(e) => {
                let is_self_tables_exists = e
                    .downcast_ref::<StorageError>()
                    .map(|se| matches!(se, StorageError::TableExists(n) if n == "_tables"))
                    .unwrap_or(false);
                // Crash-recovery: _tables already created on a prior run. Skip and
                // continue; any other error is real and aborts bootstrap.
                if is_self_tables_exists && db.tables_has_self_entry()? {
                    continue;
                }
                return Err(e);
            }
        }
    }
    Ok(())
}
