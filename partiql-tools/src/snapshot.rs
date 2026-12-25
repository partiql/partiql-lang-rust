//! One read of the database for a whole statement.

use std::ops::{Bound, Deref};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::storage::{HeedDB, RowDb, StorageError};

/// A read transaction that owns what it needs, so that no lifetime ties a scan to it. It keeps the
/// database too, so the last [`HeedDB`] of a file always goes after the transactions on it.
pub(crate) struct OwnedTxn {
    // Dropped first
    txn: heed::RoTxn<'static>,
    _db: Arc<HeedDB>,
}

impl Deref for OwnedTxn {
    type Target = heed::RoTxn<'static>;

    fn deref(&self) -> &Self::Target {
        &self.txn
    }
}

/// The database as one commit left it. A statement opens one before it is planned, and its name
/// lookups, its property graphs and its scans all read from it, so a commit in the middle changes
/// nothing that the statement sees.
///
/// It stays open as long as it or a [`SnapshotTable`] of it does. Until then LMDB can't use the
/// pages again that later writes free, so nothing should hold one for longer than a statement.
///
/// # When tables are opened
///
/// LMDB gives a table opened in a read transaction a number that another transaction of the process
/// can take over. If this one opens a table after that, it can get the rows of another table. So
/// [`Snapshot::table`] must open all tables of a statement before anything else in the process can
/// open or end a transaction. A [`SnapshotTable`], which is all that a scan has, can't open one.
/// That is enough: LMDB looks at a number's name and state only for a table's first read, which
/// [`Snapshot::table`] does, and the transaction itself then keeps where the table's pages are.
///
/// This needs all of them on one thread, so a [`HeedDB`] starts transactions and opens tables only on
/// the thread that opened it. The engine asks for catalogs that are `Send`, so this type is too. What
/// a user of the crate gets of it, a [`crate::session::QueryHandle`], is not.
pub(crate) struct Snapshot {
    db: Arc<HeedDB>,
    txn: Arc<Mutex<OwnedTxn>>,
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot").field("db", &self.db).finish()
    }
}

fn lock(txn: &Mutex<OwnedTxn>) -> MutexGuard<'_, OwnedTxn> {
    // A read changes nothing, so a panic in one leaves nothing half done
    txn.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Snapshot {
    /// The database `db` as its last commit left it.
    pub(crate) fn new(db: &Arc<HeedDB>) -> Result<Arc<Snapshot>, StorageError> {
        let txn = OwnedTxn {
            txn: db.owned_read_txn()?,
            _db: Arc::clone(db),
        };
        Ok(Arc::new(Snapshot {
            db: Arc::clone(db),
            txn: Arc::new(Mutex::new(txn)),
        }))
    }

    pub(crate) fn db(&self) -> &Arc<HeedDB> {
        &self.db
    }

    /// The transaction, for the reads that a statement does before its first row.
    pub(crate) fn txn(&self) -> MutexGuard<'_, OwnedTxn> {
        lock(&self.txn)
    }

    /// The table `name`, for a scan.
    pub(crate) fn table(&self, name: &str) -> Result<SnapshotTable, StorageError> {
        let txn = self.txn();
        let rows = self.db.open_table(&txn, name)?;
        // LMDB finds a table by its name at the first read, so that has to be now too
        rows.len(&txn)?;
        let writes = self.db.table_writes(&txn, name)?;
        drop(txn);
        Ok(SnapshotTable {
            txn: Arc::clone(&self.txn),
            rows,
            writes,
        })
    }
}

/// A table in a [`Snapshot`].
#[derive(Clone)]
pub(crate) struct SnapshotTable {
    txn: Arc<Mutex<OwnedTxn>>,
    rows: RowDb,
    writes: u64,
}

impl SnapshotTable {
    /// The table's write count.
    pub(crate) fn writes(&self) -> u64 {
        self.writes
    }

    /// Gives `row` the first `max` rows whose keys come after `after`, or the first of all. Returns
    /// how many there were.
    pub(crate) fn read_after(
        &self,
        after: Option<&[u8]>,
        max: usize,
        mut row: impl FnMut(&[u8], &[u8]) -> Result<(), StorageError>,
    ) -> Result<usize, StorageError> {
        let txn = lock(&self.txn);
        let from = after.map_or(Bound::Unbounded, Bound::Excluded);
        let range: (Bound<&[u8]>, Bound<&[u8]>) = (from, Bound::Unbounded);
        let mut count = 0;
        for entry in self.rows.range(&txn, &range)?.take(max) {
            let (key, value) = entry?;
            row(key, value)?;
            count += 1;
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db_with(tables: &[&str]) -> (tempfile::TempDir, Arc<HeedDB>) {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(HeedDB::open(&dir.path().join("s.pqlite")).unwrap());
        for name in tables {
            let mut row = Vec::new();
            crate::row_codec::serialize_name_row(&[name], &mut row).unwrap();
            let mut table = db.create_table(name, &row).unwrap();
            table.push_row(name.as_bytes()).unwrap();
            table.commit().unwrap();
        }
        (dir, db)
    }

    fn first_row(table: &SnapshotTable) -> Vec<u8> {
        let mut first = Vec::new();
        let read = table.read_after(None, 1, |_, row| {
            first.extend_from_slice(row);
            Ok(())
        });
        assert_eq!(read.unwrap(), 1);
        first
    }

    /// A name without a table is an error, also if the catalog lists it, and also if a table of that
    /// name comes later.
    #[test]
    fn a_table_that_is_not_there_is_an_error() {
        let (_dir, db) = db_with(&["_tables", "t"]);
        db.inject_name_for_tests("ghost");
        let snapshot = Snapshot::new(&db).unwrap();
        db.create_table("later", &[]).unwrap().commit().unwrap();
        for name in ["ghost", "later", "never"] {
            let error = snapshot.table(name).err().expect(name);
            assert!(matches!(error, StorageError::TableMissing(n) if n == name));
        }
        assert_eq!(first_row(&snapshot.table("t").unwrap()), b"t");
        assert!(Snapshot::new(&db).unwrap().table("later").is_ok());
    }

    #[test]
    fn open_snapshots_do_not_mix_their_tables() {
        let (_dir, db) = db_with(&["_tables", "t", "u"]);
        let open = |name: &str| Snapshot::new(&db).unwrap().table(name).unwrap();
        let (t, u) = (open("t"), open("u"));
        assert_eq!((first_row(&t), first_row(&u)), (b"t".into(), b"u".into()));
        drop(u);
        let u = open("u");
        db.drop_table("t", |_, _| Ok(false)).unwrap();
        assert_eq!((first_row(&t), first_row(&u)), (b"t".into(), b"u".into()));
    }

    /// A scan can outlive every other use of the file, and the file still closes after it.
    #[test]
    fn a_table_keeps_the_file_open() {
        let (dir, db) = db_with(&["_tables", "t"]);
        let path = dir.path().join("s.pqlite");
        let table = Snapshot::new(&db).unwrap().table("t").unwrap();
        drop(db);
        let again = HeedDB::open(&path).unwrap();
        assert_eq!(first_row(&table), b"t");
        drop(again);
        assert_eq!(first_row(&table), b"t");
        drop(table);
        let closing = heed::env_closing_event(path.canonicalize().unwrap());
        assert!(closing.is_none());
    }

    /// LMDB's default for the reads that can be open on one file. The guide gives this number.
    const MOST_SNAPSHOTS: usize = 126;

    #[test]
    fn too_many_open_snapshots_say_what_to_do() {
        let (_dir, db) = db_with(&["_tables"]);
        let mut open = Vec::new();
        let error = loop {
            match Snapshot::new(&db) {
                Ok(snapshot) => open.push(snapshot),
                Err(e) => break e.to_string(),
            }
        };
        assert_eq!(open.len(), MOST_SNAPSHOTS);
        assert!(error.contains("too many statements are open"), "{error}");
        open.pop();
        assert!(Snapshot::new(&db).is_ok());
    }
}
