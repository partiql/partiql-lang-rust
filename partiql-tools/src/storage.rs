//! LMDB-backed storage for pqlite.

use std::collections::BTreeMap;
use std::io::Read;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;

use partiql_common::quote::quoted_name;

use crate::change_log::{Changes, LoggedRow, LoggedWrite, WriteLog};
use crate::graph_cache::lock_log;

/// The default of `--max-db-size`, the most bytes a database file may grow to. LMDB reserves this
/// much address space at open, and the file grows only as it is used. On other systems it may take
/// the disk space at once, or not fit the address space.
pub const DEFAULT_MAX_DB_BYTES: usize = if cfg!(all(unix, target_pointer_width = "64")) {
    1 << 36
} else {
    1 << 30
};

/// The map size must be a multiple of the page size: this is one of every page size in use.
const MAP_SIZE_STEP: usize = 1 << 20;

/// The most tables that one open file can use, the system tables included. The file can hold more.
/// Each transaction clears about 53 bytes for each.
const MAX_DBS: u32 = 512;

pub(crate) const TABLES_DB: &str = "_tables";

/// The property graphs of the file: canonical name to definition. The first
/// `CREATE PROPERTY GRAPH` makes it, together with the schema version stamp.
pub(crate) const PROPERTY_GRAPHS_DB: &str = "_property_graphs";

/// Set when `_property_graphs` is the system table, and not a user table of that name from an older
/// pqlite. The schema version cannot tell, since another feature can stamp a later one.
const PROPERTY_GRAPHS_KEY: &str = "\0property_graphs";

/// The schema version that first has property graphs.
pub(crate) const PROPERTY_GRAPH_SCHEMA_VERSION: u32 = 5;

/// The schema version that first has tables that are not append-only, so that a pqlite that has no
/// other way to see that rows changed refuses the file.
pub(crate) const ROW_CHANGES_SCHEMA_VERSION: u32 = 6;

/// The schema version this binary bootstraps to and requires.
///
/// Version 2 adds graph columns (`TAG_GRAPH`), version 3 graphs with more than
/// `V2_MAX_GRAPH_ELEMENTS` nodes or edges, in the same layout, version 4 values of type JSON
/// (`TAG_JSON`), version 5 property graphs (`_property_graphs`), and version 6 tables whose rows
/// changed or were removed. Each is a valid file of the next version, so opening one migrates
/// nothing. The first value written that needs a version stamps the file with it (see
/// `bootstrap::require_schema`), and so do the first property graph (see
/// [`HeedDB::create_property_graph`]) and the first `DELETE`, `UPDATE` (see
/// [`HeedDB::change_rows`]) or `DROP TABLE` (see [`HeedDB::drop_table`]). An older binary then
/// refuses the file at open rather than failing per row.
pub(crate) const CURRENT_SCHEMA_VERSION: u32 = ROW_CHANGES_SCHEMA_VERSION;

/// NUL-prefixed so a user table (names can't contain NUL) can't collide.
const SCHEMA_VERSION_KEY: &str = "\0schema_version";

/// True for exact system-table names. `pub` because
/// the binary is a separate crate target and needs it for the INSERT guard —
/// the single definition of "system name" that every guard checks against.
pub fn is_system_table(name: &str) -> bool {
    name == TABLES_DB || name == PROPERTY_GRAPHS_DB
}

type TablesDb = heed::Database<heed::types::Str, heed::types::Bytes>;

/// Row-store keys are 8-byte big-endian `u64` row ids passed as raw bytes.
/// `Bytes` (not `U64<BigEndian>`) lets the caller pass a stack-local `[u8; 8]`
/// for zero per-put allocations. BE keeps lexicographic key order matching
/// numeric order.
type RowKey = heed::types::Bytes;

pub(crate) type RowDb = heed::Database<RowKey, heed::types::Bytes>;

/// The key of a table's write count is this and the table's name, in the unnamed database.
const WRITES_KEY_PREFIX: &[u8] = b"\0w";

/// LMDB's longest key, and so the longest table name. It is a setting of the LMDB build
/// (`MDB_MAXKEYSIZE`), and this must be its value.
const MAX_KEY_BYTES: usize = 511;

/// Which rows a table has in one snapshot. Two snapshots of one file that give a table the same
/// version hold the same rows of it, whichever process wrote them.
///
/// Every write to the rows of a user table adds one to its `writes` in the same transaction, and the
/// count never starts again. A write that rolls back takes its count with it, but no snapshot has its rows.
///
/// The rest of the version is for the files of a pqlite from before the count, which can also still
/// open a file that has counts, and does not add to them. All it can do to a table's rows is append
/// some, so two of its writes with one count between them differ in `rows`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableVersion {
    /// See [`HeedDB::table_writes`].
    writes: u64,
    /// The number of rows.
    rows: u64,
    /// The key of the last row.
    last_key: Option<Vec<u8>>,
}

impl TableVersion {
    /// The writes to the table before this version, those not counted left out.
    pub(crate) fn writes(&self) -> u64 {
        self.writes
    }

    /// The number of rows.
    pub(crate) fn rows(&self) -> u64 {
        self.rows
    }

    /// The key of the last row, if there is a row.
    pub(crate) fn last_key(&self) -> Option<&[u8]> {
        self.last_key.as_deref()
    }
}

/// The error for the file of a newer pqlite, at schema `version`.
pub(crate) fn newer_schema_error(version: u32) -> String {
    format!(
        "database schema version {version} is newer than this binary supports \
         ({CURRENT_SCHEMA_VERSION}); upgrade pqlite"
    )
}

/// What [`HeedDB::change_rows`] does with a row.
#[non_exhaustive]
pub enum RowChange {
    /// Removes the row.
    Delete,
    /// Stores the bytes the caller wrote.
    Replace,
}

/// The key of the write count of the table `name`. Names that differ only past the longest key
/// share one count, which then changes more often than it has to.
fn writes_key(name: &str) -> Vec<u8> {
    let mut key = [WRITES_KEY_PREFIX, name.as_bytes()].concat();
    key.truncate(MAX_KEY_BYTES);
    key
}

/// Drop without `commit` rolls back. `key_buf` is reused across pushes.
pub struct TableWriter<'env> {
    db: &'env HeedDB,
    wtxn: heed::RwTxn<'env>,
    /// The table's name and its version before the write, unless the write makes the table.
    appends_to: Option<(String, TableVersion)>,
    table: RowDb,
    row_id: u64,
    key_buf: [u8; 8],
    /// Neither `Send` nor `Sync`: see [`HeedDB`].
    _one_thread: PhantomData<*const ()>,
}

// `heed::RwTxn` is not `Debug`, so derive can't be used.
impl<'env> std::fmt::Debug for TableWriter<'env> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TableWriter")
            .field("row_id", &self.row_id)
            .finish_non_exhaustive()
    }
}

impl<'env> TableWriter<'env> {
    /// Append the next row. Storage adds no framing.
    pub fn push_row(&mut self, bytes: &[u8]) -> Result<(), StorageError> {
        self.key_buf = self.row_id.to_be_bytes();
        self.table.put(&mut self.wtxn, &self.key_buf[..], bytes)?;
        self.row_id += 1;
        Ok(())
    }

    /// Commit the write txn and return the row count.
    pub fn commit(self) -> Result<u64, StorageError> {
        let appended = match self.appends_to {
            Some((name, from)) => {
                // The version that the commit makes. It is noted only after that
                let to = self.db.table_version(&self.wtxn, &name)?;
                Some((name, from, to))
            }
            None => None,
        };
        self.wtxn.commit()?;
        if let Some((name, from, to)) = appended {
            let changed = None;
            self.db.log().add(&name, LoggedWrite { from, to, changed });
        }
        Ok(self.row_id)
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum StorageError {
    Io(std::io::Error),
    Heed(heed::Error),
    TableExists(String),
    PropertyGraphExists(String),
    PropertyGraphMissing(String),
    /// `DROP PROPERTY GRAPH` of a table.
    NotAPropertyGraph(String),
    /// A user table made before the name was the system's keeps property graphs out of the file.
    PropertyGraphsNameTaken,
    SystemTableReadOnly(String),
    /// Interior NUL byte (heed would otherwise panic).
    InvalidName(String),
    TableMissing(String),
    /// The file is not a pqlite database.
    NotADatabase,
    /// The file belongs to another thread of this process.
    OtherThread,
    /// This process has the file open with another size limit.
    OtherSizeLimit,
    Execution(String),
    Codec(String),
    /// A statement cannot change a row: why, without the row's data.
    CannotChange(String),
    /// Table scan exceeded 4 GiB; row offsets do not fit in `u32`.
    /// Carries the offending table name and the byte count observed so far.
    ScanTooLarge {
        table: String,
        observed_bytes: usize,
    },
    /// Two table names hashed to the same EntryId. Astronomically unlikely
    /// at u64 widths but craftable against the fixed-seed DefaultHasher; this
    /// would silently make one of the tables unreachable, so we fail hard.
    HashCollision {
        existing: String,
        new: String,
    },
}

/// The "Input/output error" of every Unix.
#[cfg(unix)]
const EIO: i32 = 5;

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StorageError::Io(e) => write!(f, "storage I/O error: {e}"),
            StorageError::Heed(heed::Error::Mdb(heed::MdbError::MapFull)) => write!(
                f,
                "the database is full: it reached the size limit that --max-db-size sets. Start \
                 pqlite with a larger one, such as --max-db-size 200G. If a query on this \
                 file is still open, such as one in a pager, end it first: it holds freed space"
            ),
            StorageError::Heed(heed::Error::Mdb(heed::MdbError::ReadersFull)) => write!(
                f,
                "too many statements are open on this database file, in all processes together. End \
                 a query, or quit one that waits in a pager"
            ),
            StorageError::Heed(heed::Error::Mdb(heed::MdbError::DbsFull)) => write!(
                f,
                "one session can use at most {MAX_DBS} tables, the system tables and dropped tables \
                 included. Open the database again to use others"
            ),
            // LMDB reports a write that a full disk cut short as EIO, the code of a failing disk.
            #[cfg(unix)]
            StorageError::Heed(heed::Error::Io(e)) if e.raw_os_error() == Some(EIO) => write!(
                f,
                "cannot read or write the database file, the disk may be full: {e}"
            ),
            StorageError::Heed(e) => write!(f, "storage engine error: {e}"),
            StorageError::TableExists(name) => write!(f, "table already exists: {name}"),
            StorageError::PropertyGraphExists(name) => {
                write!(f, "property graph {} already exists", quoted_name(name))
            }
            StorageError::PropertyGraphMissing(name) => {
                write!(f, "property graph {} does not exist", quoted_name(name))
            }
            StorageError::NotAPropertyGraph(name) => {
                write!(f, "{} is a table, not a property graph", quoted_name(name))
            }
            StorageError::PropertyGraphsNameTaken => write!(
                f,
                "this database has a table named {PROPERTY_GRAPHS_DB}, the name of the system \
                 table for property graphs: copy the table to another name in a new database to \
                 use property graphs"
            ),
            StorageError::SystemTableReadOnly(name) => {
                write!(f, "cannot modify system table {}", quoted_name(name))
            }
            StorageError::InvalidName(name) => {
                write!(f, "invalid table name {name:?}: contains a NUL byte")
            }
            StorageError::TableMissing(name) => write!(f, "table not found: {name}"),
            StorageError::OtherThread => write!(
                f,
                "a database file is used from one thread, and another thread of this process has this \
                 one open. Keep the database on that thread and send it the work"
            ),
            StorageError::OtherSizeLimit => write!(
                f,
                "this process has the database file open with another size limit. Open it with the \
                 same one, or close it first"
            ),
            StorageError::NotADatabase => write!(f, "the file is not a pqlite database"),
            StorageError::Execution(msg) => write!(f, "execution error: {msg}"),
            StorageError::Codec(msg) | StorageError::CannotChange(msg) => write!(f, "{msg}"),
            StorageError::ScanTooLarge {
                table,
                observed_bytes,
            } => write!(
                f,
                "table scan too large for {table:?}: {observed_bytes} bytes exceeds 4 GiB u32 offset limit"
            ),
            StorageError::HashCollision { existing, new } => write!(
                f,
                "table name hash collision: '{existing}' and '{new}' share an EntryId; rename one to break the tie"
            ),
        }
    }
}

impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StorageError::Io(e) => Some(e),
            StorageError::Heed(e) => Some(e),
            StorageError::TableExists(_)
            | StorageError::PropertyGraphExists(_)
            | StorageError::PropertyGraphMissing(_)
            | StorageError::NotAPropertyGraph(_)
            | StorageError::PropertyGraphsNameTaken
            | StorageError::SystemTableReadOnly(_)
            | StorageError::InvalidName(_)
            | StorageError::TableMissing(_)
            | StorageError::NotADatabase
            | StorageError::OtherThread
            | StorageError::OtherSizeLimit
            | StorageError::Execution(_)
            | StorageError::Codec(_)
            | StorageError::CannotChange(_)
            | StorageError::ScanTooLarge { .. }
            | StorageError::HashCollision { .. } => None,
        }
    }
}

impl From<std::io::Error> for StorageError {
    fn from(e: std::io::Error) -> Self {
        StorageError::Io(e)
    }
}

impl From<heed::Error> for StorageError {
    fn from(e: heed::Error) -> Self {
        StorageError::Heed(e)
    }
}

/// Prefix a bare filename with `./` so heed can canonicalize its parent.
/// Without this, `--db foo.pqlite` fails ENOENT because `parent()` of a bare
/// name is the empty path. Paths with a real directory component are returned
/// unchanged, so a genuinely missing parent still errors.
fn normalize_db_path(path: &Path) -> PathBuf {
    if path.parent() == Some(Path::new("")) {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

/// Whether `path` is a file that LMDB did not write. LMDB makes a lock file before it finds that
/// out itself. A path that does not exist yet and an empty file can become a database.
fn is_another_file(path: &Path) -> bool {
    /// What LMDB writes after the header of the first page, which is 16 bytes, or 12 on a 32-bit
    /// system.
    const MAGIC: [u8; 4] = 0xBEEF_C0DE_u32.to_ne_bytes();
    let mut start = Vec::new();
    let read = std::fs::File::open(path).and_then(|f| f.take(20).read_to_end(&mut start));
    read.is_ok_and(|n| n > 0)
        && start.get(16..20) != Some(&MAGIC)
        && start.get(12..16) != Some(&MAGIC)
}

/// How many [`OpenEnv`]s each file has in this process, and the thread that they belong to.
static OPEN_ENVS: Mutex<BTreeMap<PathBuf, (usize, ThreadId)>> = Mutex::new(BTreeMap::new());

/// An open LMDB environment, which the last one for its file closes. heed keeps every environment
/// open until it is told to close it. On macOS one that is never closed leaves two of the system's
/// semaphores behind for each file, until a restart, and the system has only so many.
///
/// Never keep a clone of the [`heed::Env`] in it: the file would stay open after the last drop, and
/// heed would refuse to open it again.
///
/// It belongs to the thread that opened it: LMDB lets a process open tables from one thread at a time.
/// Every transaction starts and ends on that thread. A handle without one can go to any thread and end
/// there.
#[derive(Debug)]
struct OpenEnv {
    env: Option<heed::Env>,
    thread: ThreadId,
}

impl OpenEnv {
    /// # Safety
    /// As for [`heed::EnvOpenOptions::open`].
    unsafe fn open(options: &heed::EnvOpenOptions, path: &Path) -> Result<OpenEnv, StorageError> {
        // Held while heed opens, so that no other thread closes the environment meanwhile
        let mut open = OPEN_ENVS.lock().unwrap_or_else(PoisonError::into_inner);
        let thread = std::thread::current().id();
        // SAFETY: the caller's
        let env = match unsafe { options.open(path) } {
            Ok(env) => env,
            // The error holds the environment, so it ends here
            Err(heed::Error::BadOpenOptions { env, .. }) => {
                return Err(match open.get(env.path()) {
                    Some((_, owner)) if *owner != thread => StorageError::OtherThread,
                    _ => StorageError::OtherSizeLimit,
                });
            }
            Err(e) => return Err(e.into()),
        };
        let (count, owner) = open.entry(env.path().to_path_buf()).or_insert((0, thread));
        if *owner != thread {
            return Err(StorageError::OtherThread);
        }
        *count += 1;
        Ok(OpenEnv {
            env: Some(env),
            thread,
        })
    }

    /// An error on a thread that it does not belong to. Every start of a transaction and every opening
    /// of a table asks this first.
    fn check_thread(&self) -> Result<(), StorageError> {
        match std::thread::current().id() == self.thread {
            true => Ok(()),
            false => Err(StorageError::OtherThread),
        }
    }
}

impl std::ops::Deref for OpenEnv {
    type Target = heed::Env;

    fn deref(&self) -> &heed::Env {
        self.env
            .as_ref()
            .expect("the environment is here until the drop")
    }
}

impl Drop for OpenEnv {
    fn drop(&mut self) {
        let mut open = OPEN_ENVS.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(env) = self.env.take() else { return };
        match open.remove(env.path()) {
            Some((count, thread)) if count > 1 => {
                open.insert(env.path().to_path_buf(), (count - 1, thread));
            }
            // This was the last use, so it closes here
            _ => {
                env.prepare_for_closing();
            }
        }
    }
}

/// The named-database handles are valid only while the env is alive, so they
/// live together with it.
///
/// All `HeedDB`s of one file belong to the thread that opened the first of them, until the last one is
/// gone. On another thread, opening the file and every read and write give
/// [`StorageError::OtherThread`].
#[derive(Debug)]
pub struct HeedDB {
    env: OpenEnv,
    /// Unnamed LMDB db holding raw schema-version bytes (NUL-prefixed key).
    default_db: heed::Database<heed::types::Str, heed::types::Bytes>,
    path: PathBuf,
    /// This open database's number in the process, unique among every `HeedDB` opened, so
    /// that what is cached from one file is never taken for another's.
    id: u64,
    /// The writes to each table that a kept graph can still follow.
    log: Arc<Mutex<WriteLog>>,
}

/// The number the next `HeedDB` opened takes.
static NEXT_DB_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

impl HeedDB {
    /// Open (or create) the LMDB environment at `path` as a single file. The
    /// `_tables` system catalog is NOT created here — it is materialized by the
    /// startup bootstrap running `CREATE TABLE _tables` through the query
    /// pipeline, and opened on demand thereafter.
    pub fn open(path: &Path) -> Result<HeedDB, StorageError> {
        Self::open_sized(path, DEFAULT_MAX_DB_BYTES)
    }

    /// Like [`HeedDB::open`], with `max_bytes` as the most the file may grow to. A larger file
    /// still opens, and stays readable.
    pub fn open_sized(path: &Path, max_bytes: usize) -> Result<HeedDB, StorageError> {
        let normalized = normalize_db_path(path);
        if is_another_file(&normalized) {
            return Err(StorageError::NotADatabase);
        }
        let steps = max_bytes
            .div_ceil(MAP_SIZE_STEP)
            .clamp(1, usize::MAX / MAP_SIZE_STEP);

        // SAFETY: NO_SUB_DIR only changes the on-disk layout (single file vs.
        // directory). The dangerous flags (NO_SYNC / NO_META_SYNC / NO_LOCK)
        // are not set, and heed has each env path open at most once at a time in a
        // process: `OpenEnv` closes one under the lock that it opens them under.
        let env = unsafe {
            let mut options = heed::EnvOpenOptions::new();
            options.map_size(steps * MAP_SIZE_STEP).max_dbs(MAX_DBS);
            OpenEnv::open(options.flags(heed::EnvFlags::NO_SUB_DIR), &normalized)?
        };

        // As before every write
        env.clear_stale_readers()?;
        let mut wtxn = env.write_txn()?;
        // `create_database` is idempotent.
        let default_db = env.create_database(&mut wtxn, None)?;
        wtxn.commit()?;

        Ok(HeedDB {
            env,
            default_db,
            path: path.to_path_buf(),
            id: NEXT_DB_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            log: Arc::default(),
        })
    }

    /// Open `_tables` for reading if it exists yet. `None` on a fresh DB whose
    /// catalog the bootstrap has not created.
    fn tables_ro(&self, txn: &heed::RoTxn<'_>) -> Result<Option<TablesDb>, StorageError> {
        self.env.check_thread()?;
        Ok(self.env.open_database(txn, Some(TABLES_DB))?)
    }

    /// Reject names the storage layer refuses: interior NUL (would panic heed's
    /// key encoding).
    fn guard_name(name: &str) -> Result<(), StorageError> {
        if name.contains('\0') {
            return Err(StorageError::InvalidName(name.to_string()));
        }
        Ok(())
    }

    /// Open a write handle for a new table. `name` must already be
    /// canonicalized by the caller (lowercase for bare identifiers, verbatim
    /// for quoted). `tables_value` is the caller-encoded catalog row stored in
    /// `_tables` under `name` — storage stays codec-free and writes opaque bytes.
    pub fn create_table(
        &self,
        name: &str,
        tables_value: &[u8],
    ) -> Result<TableWriter<'_>, StorageError> {
        Self::guard_name(name)?;
        if name == PROPERTY_GRAPHS_DB {
            return Err(StorageError::SystemTableReadOnly(name.to_string()));
        }
        let mut wtxn = self.write_txn()?;
        // Tables and property graphs share one namespace (SQL/PGQ §11.19 NOTE 157)
        if let Some(graphs) = self.property_graphs_ro(&wtxn)? {
            if graphs.get(&wtxn, name)?.is_some() {
                return Err(StorageError::PropertyGraphExists(name.to_string()));
            }
        }
        // Create the target DB FIRST. For the bootstrap call `name == "_tables"`
        // this brings the catalog into existence (self-referential, no special-
        // casing). When txn ownership moves to the app layer for streaming, this
        // registration relocates to the binary.
        let table: RowDb = self.env.create_database(&mut wtxn, Some(name))?;
        let tables = self
            .env
            .open_database::<heed::types::Str, heed::types::Bytes>(&wtxn, Some(TABLES_DB))?
            .ok_or_else(|| StorageError::TableMissing(TABLES_DB.to_string()))?;
        if tables.get(&wtxn, name)?.is_some() {
            return Err(StorageError::TableExists(name.to_string()));
        }
        tables.put(&mut wtxn, name, tables_value)?;
        self.count_write(&mut wtxn, name)?;
        Ok(TableWriter {
            db: self,
            wtxn,
            appends_to: None,
            table,
            row_id: 0,
            key_buf: [0u8; 8],
            _one_thread: PhantomData,
        })
    }

    /// Open `_property_graphs` for reading. `None` if the file has never had a property graph; an
    /// older file can have a user table of that name.
    fn property_graphs_ro(&self, txn: &heed::RoTxn<'_>) -> Result<Option<TablesDb>, StorageError> {
        self.env.check_thread()?;
        if self.default_db.get(txn, PROPERTY_GRAPHS_KEY)?.is_none() {
            return Ok(None);
        }
        Ok(self.env.open_database(txn, Some(PROPERTY_GRAPHS_DB))?)
    }

    /// The definition row of the property graph `name`, if there is one.
    pub(crate) fn property_graph_row<'t>(
        &self,
        txn: &'t heed::RoTxn<'_>,
        name: &str,
    ) -> Result<Option<&'t [u8]>, StorageError> {
        Self::guard_name(name)?;
        Ok(match self.property_graphs_ro(txn)? {
            Some(graphs) => graphs.get(txn, name)?,
            None => None,
        })
    }

    /// The name of every property graph, in key order.
    pub(crate) fn list_property_graph_names(
        &self,
        txn: &heed::RoTxn<'_>,
    ) -> Result<Vec<String>, StorageError> {
        let Some(graphs) = self.property_graphs_ro(txn)? else {
            return Ok(Vec::new());
        };
        let names = graphs.iter(txn)?.map(|entry| Ok(entry?.0.to_string()));
        names.collect()
    }

    /// Stores the definition `row` of the new property graph `name`, which reads `tables`. The
    /// first one also makes `_property_graphs`, lists it in `_tables` with `system_row`, and
    /// stamps the schema version, all in the same transaction, so a CREATE that fails leaves the
    /// file as it was.
    pub fn create_property_graph(
        &self,
        name: &str,
        row: &[u8],
        tables: &[String],
        system_row: &[u8],
    ) -> Result<(), StorageError> {
        Self::guard_name(name)?;
        let mut wtxn = self.write_txn()?;
        self.refuse_newer_schema(&wtxn)?;
        let all_tables = self
            .tables_ro(&wtxn)?
            .ok_or_else(|| StorageError::TableMissing(TABLES_DB.to_string()))?;
        if all_tables.get(&wtxn, name)?.is_some() {
            return Err(StorageError::TableExists(name.to_string()));
        }
        for table in tables {
            if all_tables.get(&wtxn, table)?.is_none() {
                return Err(StorageError::TableMissing(table.clone()));
            }
        }
        if self.default_db.get(&wtxn, PROPERTY_GRAPHS_KEY)?.is_none() {
            if all_tables.get(&wtxn, PROPERTY_GRAPHS_DB)?.is_some() {
                return Err(StorageError::PropertyGraphsNameTaken);
            }
            self.env
                .create_database::<heed::types::Str, heed::types::Bytes>(
                    &mut wtxn,
                    Some(PROPERTY_GRAPHS_DB),
                )?;
            all_tables.put(&mut wtxn, PROPERTY_GRAPHS_DB, system_row)?;
            self.default_db.put(&mut wtxn, PROPERTY_GRAPHS_KEY, &[1])?;
            self.stamp(&mut wtxn, PROPERTY_GRAPH_SCHEMA_VERSION)?;
        }
        let graphs = self
            .property_graphs_ro(&wtxn)?
            .ok_or_else(|| StorageError::TableMissing(PROPERTY_GRAPHS_DB.to_string()))?;
        if graphs.get(&wtxn, name)?.is_some() {
            return Err(StorageError::PropertyGraphExists(name.to_string()));
        }
        graphs.put(&mut wtxn, name, row)?;
        Ok(wtxn.commit()?)
    }

    /// Removes the property graph `name`.
    pub fn drop_property_graph(&self, name: &str) -> Result<(), StorageError> {
        Self::guard_name(name)?;
        let mut wtxn = self.write_txn()?;
        self.refuse_newer_schema(&wtxn)?;
        let deleted = match self.property_graphs_ro(&wtxn)? {
            Some(graphs) => graphs.delete(&mut wtxn, name)?,
            None => false,
        };
        if deleted {
            return Ok(wtxn.commit()?);
        }
        let is_table = match self.tables_ro(&wtxn)? {
            Some(tables) => tables.get(&wtxn, name)?.is_some(),
            None => false,
        };
        Err(match is_table {
            true => StorageError::NotAPropertyGraph(name.to_string()),
            false => StorageError::PropertyGraphMissing(name.to_string()),
        })
    }

    /// Open an existing table for appending. Errors if the table is absent, and
    /// seeds the writer's `row_id` at the current high-water key + 1 so appended
    /// rows get fresh keys after the max.
    pub fn open_table_for_append(&self, name: &str) -> Result<TableWriter<'_>, StorageError> {
        Self::guard_name(name)?;
        if is_system_table(name) {
            return Err(StorageError::SystemTableReadOnly(name.to_string()));
        }
        let mut wtxn = self.write_txn()?;
        // Catalog membership defines existence for reads (see `open_table`), so
        // the append path checks it too: a table absent from `_tables` is not
        // appendable, matching what a subsequent SELECT would see. `_tables`
        // must exist to append to any table — a fresh, un-bootstrapped DB has
        // no appendable tables.
        let tables = self
            .env
            .open_database::<heed::types::Str, heed::types::Bytes>(&wtxn, Some(TABLES_DB))?
            .ok_or_else(|| StorageError::TableMissing(TABLES_DB.to_string()))?;
        if tables.get(&wtxn, name)?.is_none() {
            return Err(StorageError::TableMissing(name.to_string()));
        }
        // Open (not create): fail loudly if the named db is absent, rather than
        // silently re-creating an empty table and appending at row_id 0 on a
        // catalog/data drift. (`&wtxn` coerces to `&RoTxn` via Deref.)
        let table: RowDb = self
            .env
            .open_database(&wtxn, Some(name))?
            .ok_or_else(|| StorageError::TableMissing(name.to_string()))?;
        // Keys are 8-byte BE u64, so byte order equals numeric order and the last
        // key is the highest row_id. A non-8-byte key means the row-id scheme
        // changed; fail loudly rather than truncate.
        let next_row_id = match table.last(&wtxn)? {
            Some((k, _)) => {
                let arr = <[u8; 8]>::try_from(k).map_err(|_| {
                    StorageError::Codec(format!(
                        "table {}: row key is {} bytes, expected 8 (BE u64)",
                        name,
                        k.len()
                    ))
                })?;
                u64::from_be_bytes(arr) + 1
            }
            None => 0,
        };
        let version = self.table_version(&wtxn, name)?;
        self.count_write(&mut wtxn, name)?;
        Ok(TableWriter {
            db: self,
            wtxn,
            appends_to: Some((name.to_string(), version)),
            table,
            row_id: next_row_id,
            key_buf: [0u8; 8],
            _one_thread: PhantomData,
        })
    }

    /// Changes the rows of the table `name` at `positions`, which are in order and count from 0 for the
    /// first row, all in one transaction that also stamps `schema`. Returns false, with nothing
    /// changed, if the table no longer has `version`, since the positions are then of other rows.
    ///
    /// `change` gets the number of the row in `positions`, its bytes, and an empty buffer for the new
    /// ones. A changed row keeps its key, so the rows keep their order.
    pub fn change_rows(
        &self,
        name: &str,
        version: &TableVersion,
        positions: Vec<u64>,
        schema: u32,
        mut change: impl FnMut(usize, &[u8], &mut Vec<u8>) -> Result<RowChange, StorageError>,
    ) -> Result<bool, StorageError> {
        Self::guard_name(name)?;
        if is_system_table(name) {
            return Err(StorageError::SystemTableReadOnly(name.to_string()));
        }
        let mut wtxn = self.write_txn()?;
        let table = self.open_table(&wtxn, name)?;
        if self.table_version(&wtxn, name)? != *version {
            return Ok(false);
        }
        let mut rows = table.iter(&wtxn)?;
        let mut keys = Vec::with_capacity(positions.len());
        let mut next = 0;
        for position in &positions {
            let skipped = position
                .checked_sub(next)
                .and_then(|skipped| usize::try_from(skipped).ok())
                .ok_or_else(|| {
                    StorageError::Codec(format!(
                        "table {name}: position {position} is not in order"
                    ))
                })?;
            let row = rows.nth(skipped).transpose()?;
            let key = row.and_then(|(key, _)| <[u8; 8]>::try_from(key).ok());
            let key = key.ok_or_else(|| {
                StorageError::Codec(format!("table {name}: no row with a u64 key at {position}"))
            })?;
            next = *position + 1;
            keys.push(u64::from_be_bytes(key));
        }
        drop(rows);

        let mut logged =
            (self.log().takes(name, keys.len())).then(|| Vec::with_capacity(keys.len()));
        let mut changed = Vec::new();
        for (i, key) in keys.iter().map(|id| id.to_be_bytes()).enumerate() {
            changed.clear();
            let row = table.get(&wtxn, &key)?.ok_or_else(|| {
                StorageError::Codec(format!("table {name}: the row at a key just read is gone"))
            })?;
            let old_bytes = row.len();
            let what = change(i, row, &mut changed)?;
            // A value in the file has less than 4 GiB, so its size always fits
            if let (Some(rows), Ok(old_bytes)) = (&mut logged, u32::try_from(old_bytes)) {
                rows.push(LoggedRow {
                    key: keys[i],
                    position: positions[i],
                    old_bytes,
                    deleted: matches!(what, RowChange::Delete),
                });
            }
            match what {
                RowChange::Delete => {
                    table.delete(&mut wtxn, &key)?;
                }
                RowChange::Replace => table.put(&mut wtxn, &key, &changed)?,
            }
        }
        self.count_write(&mut wtxn, name)?;
        self.stamp(&mut wtxn, schema.max(ROW_CHANGES_SCHEMA_VERSION))?;
        let to = self.table_version(&wtxn, name)?;
        wtxn.commit()?;
        match logged.filter(|rows| rows.len() == keys.len()) {
            Some(rows) => {
                let write = LoggedWrite {
                    from: version.clone(),
                    to,
                    changed: Some(rows.into()),
                };
                self.log().add(name, write);
            }
            None => self.log().drop_table(name),
        }
        Ok(true)
    }

    /// Drops the table `name` and its rows, unless `reads` is true for a property graph, by its name
    /// and its definition's row. The write count goes up and stays. Without such a table it returns
    /// false, and the file does not change.
    pub fn drop_table(
        &self,
        name: &str,
        reads: impl Fn(&str, &[u8]) -> Result<bool, StorageError>,
    ) -> Result<bool, StorageError> {
        Self::guard_name(name)?;
        if is_system_table(name) {
            return Err(StorageError::SystemTableReadOnly(name.to_string()));
        }
        let mut wtxn = self.write_txn()?;
        self.refuse_newer_schema(&wtxn)?;
        let graphs = self.property_graphs_ro(&wtxn)?;
        if let Some(graphs) = graphs {
            if graphs.get(&wtxn, name)?.is_some() {
                return Err(StorageError::CannotChange(format!(
                    "{} is a property graph, not a table",
                    quoted_name(name)
                )));
            }
        }
        let table = match self.open_table(&wtxn, name) {
            Err(StorageError::TableMissing(_)) => return Ok(false),
            table => table?,
        };
        if let Some(graphs) = graphs {
            for graph in graphs.iter(&wtxn)? {
                let (graph, row) = graph?;
                if reads(graph, row)? {
                    return Err(StorageError::CannotChange(format!(
                        "property graph {} reads table {}: drop the property graph first",
                        quoted_name(graph),
                        quoted_name(name)
                    )));
                }
            }
        }
        // The empty LMDB database stays in the file, and a table of the same name uses it again
        table.clear(&mut wtxn)?;
        if let Some(tables) = self.tables_ro(&wtxn)? {
            tables.delete(&mut wtxn, name)?;
        }
        self.count_write(&mut wtxn, name)?;
        self.stamp(&mut wtxn, ROW_CHANGES_SCHEMA_VERSION)?;
        wtxn.commit()?;
        Ok(true)
    }

    /// A write transaction. First it frees the reads that a process left open when it died, since
    /// LMDB can't use the pages again that were freed after them.
    fn write_txn(&self) -> Result<heed::RwTxn<'_>, StorageError> {
        self.env.check_thread()?;
        self.env.clear_stale_readers()?;
        Ok(self.env.write_txn()?)
    }

    /// A read transaction that keeps the environment open, for [`crate::snapshot::Snapshot`].
    pub(crate) fn owned_read_txn(&self) -> Result<heed::RoTxn<'static>, StorageError> {
        self.env.check_thread()?;
        Ok(self.env.clone().static_read_txn()?)
    }

    /// Drop the returned txn to release the read snapshot, on this thread. The type of the txn does not
    /// keep it here, so this is not for users of the crate.
    pub(crate) fn read_txn(&self) -> Result<heed::RoTxn<'_>, StorageError> {
        self.env.check_thread()?;
        Ok(self.env.read_txn()?)
    }

    /// This open database's number in the process, unique among every `HeedDB` opened.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Open the named table for read. Returns `TableMissing` if no named
    /// database called `name` exists in the env (i.e., the table was never
    /// created or was dropped).
    pub(crate) fn open_table(
        &self,
        txn: &heed::RoTxn<'_>,
        name: &str,
    ) -> Result<RowDb, StorageError> {
        match self.tables_ro(txn)? {
            Some(tables) if tables.get(txn, name)?.is_some() => {}
            _ => return Err(StorageError::TableMissing(name.to_string())),
        }
        self.env
            .open_database(txn, Some(name))?
            .ok_or_else(|| StorageError::TableMissing(name.to_string()))
    }

    /// How many times the table `name` was written to, as `txn` sees it: 0 if only by a pqlite from
    /// before the count, which leaves it as it is. A row never changes while the count stays.
    pub(crate) fn table_writes(
        &self,
        txn: &heed::RoTxn<'_>,
        name: &str,
    ) -> Result<u64, StorageError> {
        let counts = self.default_db.remap_key_type::<heed::types::Bytes>();
        let Some(count) = counts.get(txn, &writes_key(name))? else {
            return Ok(0);
        };
        let count = <[u8; 8]>::try_from(count).map_err(|_| {
            StorageError::Codec(format!(
                "the write count of table {} is {} bytes, expected 8 (u64 LE)",
                quoted_name(name),
                count.len()
            ))
        })?;
        Ok(u64::from_le_bytes(count))
    }

    /// Counts a write to the table `name`, which `wtxn` makes. Everything that adds, changes or
    /// removes rows, or drops the table, must call this.
    fn count_write(&self, wtxn: &mut heed::RwTxn<'_>, name: &str) -> Result<(), StorageError> {
        self.refuse_newer_schema(wtxn)?;
        let count = self.table_writes(wtxn, name)? + 1;
        let counts = self.default_db.remap_key_type::<heed::types::Bytes>();
        Ok(counts.put(wtxn, &writes_key(name), &count.to_le_bytes())?)
    }

    /// An error if a newer pqlite stamped the file. It can do so while this one has the file open, so
    /// a write checks this in its own transaction.
    fn refuse_newer_schema(&self, txn: &heed::RoTxn<'_>) -> Result<(), StorageError> {
        match self.schema_version_in(txn)? {
            v if v > CURRENT_SCHEMA_VERSION => {
                Err(StorageError::CannotChange(newer_schema_error(v)))
            }
            _ => Ok(()),
        }
    }

    /// The version of the table `name` in the snapshot of `txn`. In a write transaction that has
    /// changed the table, this is no version of it, since the changes can still roll back.
    pub(crate) fn table_version(
        &self,
        txn: &heed::RoTxn<'_>,
        name: &str,
    ) -> Result<TableVersion, StorageError> {
        let table = self.open_table(txn, name)?;
        Ok(TableVersion {
            writes: self.table_writes(txn, name)?,
            rows: table.len(txn)?,
            last_key: table.last(txn)?.map(|(key, _)| key.to_vec()),
        })
    }

    fn log(&self) -> MutexGuard<'_, WriteLog> {
        lock_log(&self.log)
    }

    /// The writes that a kept graph can still follow.
    pub(crate) fn change_log(&self) -> &Arc<Mutex<WriteLog>> {
        &self.log
    }

    /// What this open database did to the table `name` between its versions `from` and `to`. `None`
    /// if that is not known, such as after a write of another process.
    pub(crate) fn changes(
        &self,
        name: &str,
        from: &TableVersion,
        to: &TableVersion,
    ) -> Option<Changes> {
        self.log().changes(name, from, to)
    }

    /// Whether [`Self::changes`] would know the changes, without working them out.
    pub(crate) fn knows_changes(&self, name: &str, from: &TableVersion, to: &TableVersion) -> bool {
        self.log().knows_changes(name, from, to)
    }

    /// The memory that the noted writes take.
    #[cfg(test)]
    pub(crate) fn log_bytes(&self) -> usize {
        self.log().bytes()
    }

    /// Enumerate every table name in `_tables`, in lexicographic key order.
    /// A fresh DB whose catalog the bootstrap has not created yields an empty
    /// list.
    pub(crate) fn list_table_names(
        &self,
        txn: &heed::RoTxn<'_>,
    ) -> Result<Vec<String>, StorageError> {
        let Some(tables) = self.tables_ro(txn)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::with_capacity(tables.len(txn)? as usize);
        for result in tables.iter(txn)? {
            let (k, _v) = result?;
            out.push(k.to_string());
        }
        Ok(out)
    }

    pub fn read_schema_version(&self) -> Result<u32, StorageError> {
        self.schema_version_in(&self.read_txn()?)
    }

    /// The schema version that `txn` sees, 0 if none is stamped.
    fn schema_version_in(&self, txn: &heed::RoTxn<'_>) -> Result<u32, StorageError> {
        let Some(stamp) = self.default_db.get(txn, SCHEMA_VERSION_KEY)? else {
            return Ok(0);
        };
        let stamp = <[u8; 4]>::try_from(stamp).map_err(|_| {
            StorageError::Codec(format!(
                "schema_version is {} bytes, expected 4 (u32 LE)",
                stamp.len()
            ))
        })?;
        Ok(u32::from_le_bytes(stamp))
    }

    /// Stamp the version (raw u32 LE). Monotonic: never decreases. Returns the
    /// version now on disk (>= requested) so the caller can detect a concurrent
    /// newer stamp and reject the DB.
    pub fn set_schema_version(&self, version: u32) -> Result<u32, StorageError> {
        let mut wtxn = self.write_txn()?;
        let version = self.stamp(&mut wtxn, version)?;
        wtxn.commit()?;
        Ok(version)
    }

    /// [`HeedDB::set_schema_version`], as part of `wtxn`.
    fn stamp(&self, wtxn: &mut heed::RwTxn<'_>, version: u32) -> Result<u32, StorageError> {
        let current = self.schema_version_in(wtxn)?;
        if current >= version {
            return Ok(current);
        }
        self.default_db
            .put(wtxn, SCHEMA_VERSION_KEY, &version.to_le_bytes())?;
        Ok(version)
    }

    pub fn tables_has_self_entry(&self) -> Result<bool, StorageError> {
        let rtxn = self.read_txn()?;
        match self.tables_ro(&rtxn)? {
            Some(tables) => Ok(tables.get(&rtxn, TABLES_DB)?.is_some()),
            None => Ok(false),
        }
    }

    #[cfg(test)]
    pub(crate) fn env(&self) -> &heed::Env {
        &self.env
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
impl HeedDB {
    /// Test-only: write `payload` at `row_id` bypassing the encoder, so tests
    /// can inject malformed rows.
    pub fn inject_row_for_tests(&self, table: &str, row_id: u64, payload: &[u8]) {
        let mut wtxn = self.write_txn().unwrap();
        let tbl: heed::Database<heed::types::Bytes, heed::types::Bytes> = self
            .env
            .open_database(&wtxn, Some(table))
            .unwrap()
            .expect("row db must exist");
        let key = row_id.to_be_bytes();
        tbl.put(&mut wtxn, &key[..], payload).unwrap();
        self.count_write(&mut wtxn, table).unwrap();
        wtxn.commit().unwrap();
    }

    /// List `name` as a table, without the table.
    #[cfg(test)]
    pub fn inject_name_for_tests(&self, name: &str) {
        let mut wtxn = self.write_txn().unwrap();
        let tables = self.tables_ro(&wtxn).unwrap().unwrap();
        tables.put(&mut wtxn, name, &[]).unwrap();
        wtxn.commit().unwrap();
    }

    /// Make the empty table `name`, whatever its name.
    #[cfg(test)]
    pub fn inject_table_for_tests(&self, name: &str) {
        let mut row = Vec::new();
        crate::row_codec::serialize_name_row(&[name], &mut row).unwrap();
        let mut wtxn = self.write_txn().unwrap();
        self.env
            .create_database::<heed::types::Bytes, heed::types::Bytes>(&mut wtxn, Some(name))
            .unwrap();
        let tables = self.tables_ro(&wtxn).unwrap().expect("_tables must exist");
        tables.put(&mut wtxn, name, &row).unwrap();
        wtxn.commit().unwrap();
    }

    /// Remove every row of `table` and write `rows` to it, as if it was dropped and made again.
    #[cfg(test)]
    pub fn replace_table_for_tests(&self, table: &str, rows: &[&[u8]]) {
        let mut wtxn = self.write_txn().unwrap();
        let db: RowDb = self.env.open_database(&wtxn, Some(table)).unwrap().unwrap();
        db.clear(&mut wtxn).unwrap();
        for (id, row) in (0u64..).zip(rows) {
            db.put(&mut wtxn, &id.to_be_bytes()[..], row).unwrap();
        }
        self.count_write(&mut wtxn, table).unwrap();
        wtxn.commit().unwrap();
    }

    /// Write the row of a property graph, whatever it holds.
    #[cfg(test)]
    pub fn inject_property_graph_for_tests(&self, key: &str, row: &[u8]) {
        let mut wtxn = self.write_txn().unwrap();
        let graphs = self
            .property_graphs_ro(&wtxn)
            .unwrap()
            .expect("the file has property graphs");
        graphs.put(&mut wtxn, key, row).unwrap();
        wtxn.commit().unwrap();
    }

    /// Test-only: read raw payload at `row_id`. Row keys are 8-byte BE `u64`.
    pub fn read_row_for_tests(&self, table: &str, row_id: u64) -> Vec<u8> {
        let rtxn = self.read_txn().unwrap();
        let tbl: heed::Database<heed::types::Bytes, heed::types::Bytes> = self
            .env
            .open_database(&rtxn, Some(table))
            .unwrap()
            .expect("row db must exist");
        let key = row_id.to_be_bytes();
        tbl.get(&rtxn, &key[..])
            .unwrap()
            .expect("row must exist")
            .to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::change_log::Followed;

    fn tables_value(name: &str) -> Vec<u8> {
        let mut v = Vec::new();
        crate::row_codec::serialize_name_row(&[name], &mut v).unwrap();
        v
    }

    /// On a full disk LMDB's write is cut short, which it reports as EIO.
    #[cfg(unix)]
    #[test]
    fn a_write_cut_short_says_that_the_disk_may_be_full() {
        let e = StorageError::Heed(heed::Error::Io(std::io::Error::from_raw_os_error(EIO)));
        assert!(e.to_string().contains("the disk may be full"), "{e}");
    }

    #[test]
    fn a_session_out_of_tables_says_how_many_it_can_use() {
        let e = StorageError::Heed(heed::Error::Mdb(heed::MdbError::DbsFull));
        let text = "one session can use at most 512 tables, the system tables and dropped tables included. \
                    Open the database again to use others";
        assert_eq!(e.to_string(), text);
    }

    #[test]
    fn the_last_handle_closes_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.pqlite");
        let is_open = || heed::env_closing_event(path.canonicalize().unwrap()).is_some();
        let first = HeedDB::open(&path).unwrap();
        let second = HeedDB::open(&path).unwrap();
        drop(first);
        assert!(is_open());
        assert!(HeedDB::open(&path).is_ok(), "while another handle has it");
        second.read_txn().unwrap();
        drop(second);
        assert!(!is_open());
        // Threads that open and close one file never find it closing. One has it at a time, and each
        // gets it 50 times
        let refused = || match HeedDB::open(&path) {
            Ok(_) => false,
            Err(StorageError::OtherThread) => true,
            Err(e) => panic!("{e}"),
        };
        std::thread::scope(|threads| {
            for _ in 0..4 {
                threads.spawn(|| {
                    for _ in 0..50 {
                        while refused() {
                            std::thread::yield_now();
                        }
                    }
                });
            }
        });
        assert!(!is_open());
    }

    /// Any other thread gets an error, whatever it tries, until the last handle is gone.
    #[test]
    fn a_file_belongs_to_the_thread_that_opened_it() {
        #[track_caller]
        fn refused<T>(result: Result<T, StorageError>) {
            match result {
                Err(StorageError::OtherThread) => {}
                Err(e) => panic!("another error: {e}"),
                Ok(_) => panic!("not refused"),
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.pqlite");
        let db = open_bootstrapped(&path);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                refused(HeedDB::open(&path));
                refused(HeedDB::open_sized(&path, 2 * DEFAULT_MAX_DB_BYTES));
                refused(db.read_txn());
                refused(db.owned_read_txn());
                refused(db.create_table("t", &tables_value("t")));
                refused(db.open_table_for_append("t"));
                refused(db.drop_property_graph("g"));
                refused(db.read_schema_version());
                refused(db.set_schema_version(9));
                refused(db.tables_has_self_entry());
                assert!(HeedDB::open(&dir.path().join("own.pqlite")).is_ok());
            });
        });
        db.create_table("t", &tables_value("t"))
            .unwrap()
            .commit()
            .unwrap();
        // A handle may end on any thread, also as the last one of the file
        let second = HeedDB::open(&path).unwrap();
        std::thread::scope(|threads| threads.spawn(|| drop(second)).join().unwrap());
        assert!(db.read_txn().is_ok());
        std::thread::scope(|threads| threads.spawn(|| drop(db)).join().unwrap());
        assert!(heed::env_closing_event(path.canonicalize().unwrap()).is_none());
        let open = || HeedDB::open(&path).map(drop);
        std::thread::scope(|threads| threads.spawn(open).join().unwrap()).unwrap();
    }

    #[test]
    fn a_closed_file_opens_with_another_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.pqlite");
        let first = HeedDB::open_sized(&path, MAP_SIZE_STEP).unwrap();
        let refused = HeedDB::open_sized(&path, 2 * MAP_SIZE_STEP);
        assert!(matches!(refused, Err(StorageError::OtherSizeLimit)));
        // The error does not keep the file open
        drop(first);
        let again = HeedDB::open_sized(&path, 2 * MAP_SIZE_STEP).unwrap();
        assert_eq!(again.env().info().map_size, 2 * MAP_SIZE_STEP);
    }

    /// Open a DB and bootstrap `_tables` so user-table creates can proceed.
    fn open_bootstrapped(path: &std::path::Path) -> HeedDB {
        let db = HeedDB::open(path).unwrap();
        db.create_table("_tables", &tables_value("_tables"))
            .unwrap()
            .commit()
            .unwrap();
        db
    }

    /// Open the `_tables` catalog for reading; panics if it does not exist.
    fn tables_of(
        db: &HeedDB,
        rtxn: &heed::RoTxn<'_>,
    ) -> heed::Database<heed::types::Str, heed::types::Bytes> {
        db.env()
            .open_database(rtxn, Some("_tables"))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn open_does_not_create_tables_catalog_eagerly() {
        let dir = tempfile::tempdir().unwrap();
        let db = HeedDB::open(&dir.path().join("lazy.pqlite")).unwrap();
        let rtxn = db.env().read_txn().unwrap();
        let named = db
            .env()
            .open_database::<heed::types::Str, heed::types::Bytes>(&rtxn, Some("_tables"))
            .unwrap();
        assert!(named.is_none(), "_tables must not be created eagerly");
    }

    #[test]
    fn create_user_table_before_catalog_errors() {
        let dir = tempfile::tempdir().unwrap();
        let db = HeedDB::open(&dir.path().join("nocat.pqlite")).unwrap();
        let res = db.create_table("foo", &tables_value("foo"));
        assert!(matches!(res, Err(StorageError::TableMissing(ref n)) if n == "_tables"));
    }

    #[test]
    fn self_referential_create_tables_bootstraps_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let db = HeedDB::open(&dir.path().join("selfref.pqlite")).unwrap();
        db.create_table("_tables", &tables_value("_tables"))
            .unwrap()
            .commit()
            .unwrap();
        assert!(db.tables_has_self_entry().unwrap());
        db.create_table("foo", &tables_value("foo"))
            .unwrap()
            .commit()
            .unwrap();
    }

    #[test]
    fn create_table_stores_caller_supplied_tables_value() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("val.pqlite"));
        let value = tables_value("widgets");
        db.create_table("widgets", &value)
            .unwrap()
            .commit()
            .unwrap();
        let rtxn = db.env().read_txn().unwrap();
        let tables = tables_of(&db, &rtxn);
        assert_eq!(tables.get(&rtxn, "widgets").unwrap().unwrap(), &value[..]);
    }

    #[test]
    fn two_open_databases_have_different_numbers() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("a.pqlite"));
        let other = open_bootstrapped(&dir.path().join("b.pqlite"));
        assert_ne!(db.id(), other.id());
    }

    #[test]
    fn schema_version_absent_reads_zero() {
        let dir = tempfile::tempdir().unwrap();
        let db = HeedDB::open(&dir.path().join("v.pqlite")).unwrap();
        assert_eq!(db.read_schema_version().unwrap(), 0);
    }

    #[test]
    fn schema_version_round_trips_raw_le_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let db = HeedDB::open(&dir.path().join("v.pqlite")).unwrap();
        assert_eq!(db.set_schema_version(1).unwrap(), 1);
        assert_eq!(db.read_schema_version().unwrap(), 1);
        let rtxn = db.env().read_txn().unwrap();
        let d: heed::Database<heed::types::Str, heed::types::Bytes> =
            db.env().open_database(&rtxn, None).unwrap().unwrap();
        assert_eq!(
            d.get(&rtxn, "\0schema_version").unwrap().unwrap(),
            &1u32.to_le_bytes()
        );
    }

    #[test]
    fn set_schema_version_is_monotonic_and_returns_observed() {
        let dir = tempfile::tempdir().unwrap();
        let db = HeedDB::open(&dir.path().join("v.pqlite")).unwrap();
        assert_eq!(db.set_schema_version(2).unwrap(), 2);
        assert_eq!(
            db.set_schema_version(1).unwrap(),
            2,
            "downgrade no-ops, returns observed"
        );
        assert_eq!(db.read_schema_version().unwrap(), 2);
    }

    #[test]
    fn malformed_version_bytes_error_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let db = HeedDB::open(&dir.path().join("v.pqlite")).unwrap();
        {
            let mut wtxn = db.env().write_txn().unwrap();
            let d: heed::Database<heed::types::Str, heed::types::Bytes> =
                db.env().create_database(&mut wtxn, None).unwrap();
            d.put(&mut wtxn, "\0schema_version", &[0x01, 0x02, 0x03])
                .unwrap();
            wtxn.commit().unwrap();
        }
        assert!(matches!(
            db.read_schema_version(),
            Err(StorageError::Codec(_))
        ));
    }

    #[test]
    fn tables_has_self_entry_reflects_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let db = HeedDB::open(&dir.path().join("v.pqlite")).unwrap();
        // No catalog exists until _tables is created as a table.
        assert!(!db.tables_has_self_entry().unwrap());
        db.create_table("_tables", &tables_value("_tables"))
            .unwrap()
            .commit()
            .unwrap();
        assert!(db.tables_has_self_entry().unwrap());
    }

    #[test]
    fn table_writer_round_trip_via_push_and_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("writer.pqlite");
        let db = open_bootstrapped(&path);

        let mut w = db
            .create_table("widgets", &tables_value("widgets"))
            .expect("create_table");
        w.push_row(&[0xDE, 0xAD]).unwrap();
        w.push_row(&[0xBE, 0xEF, 0x01]).unwrap();
        let n = w.commit().unwrap();
        assert_eq!(n, 2);

        let rtxn = db.env().read_txn().unwrap();
        assert!(tables_of(&db, &rtxn)
            .get(&rtxn, "widgets")
            .unwrap()
            .is_some());
        let rowdb: RowDb = db
            .env()
            .open_database(&rtxn, Some("widgets"))
            .unwrap()
            .expect("rowdb must exist after commit");
        assert_eq!(rowdb.len(&rtxn).unwrap(), 2);
    }

    #[test]
    fn create_table_writes_bytes_verbatim_and_registers_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ctas.pqlite");
        let db = open_bootstrapped(&path);

        let payloads: [&[u8]; 3] = [
            &[0xDE, 0xAD, 0xBE, 0xEF],
            &[0x01],
            &[0xFF, 0x00, 0xFF, 0x00, 0xFF],
        ];
        let mut w = db
            .create_table("widgets", &tables_value("widgets"))
            .unwrap();
        for p in payloads.iter() {
            w.push_row(p).unwrap();
        }
        let n = w.commit().unwrap();
        assert_eq!(n, 3);

        let rtxn = db.env().read_txn().unwrap();
        assert!(
            tables_of(&db, &rtxn)
                .get(&rtxn, "widgets")
                .unwrap()
                .is_some(),
            "widgets should be registered in _tables"
        );

        let rowdb: RowDb = db
            .env()
            .open_database::<RowKey, heed::types::Bytes>(&rtxn, Some("widgets"))
            .unwrap()
            .expect("widgets row db should exist");
        assert_eq!(rowdb.len(&rtxn).unwrap(), 3);
        for (i, expected) in payloads.iter().enumerate() {
            let key = (i as u64).to_be_bytes();
            let got = rowdb
                .get(&rtxn, &key[..])
                .unwrap()
                .expect("row should be present");
            assert_eq!(got, *expected, "row {i} bytes must round-trip verbatim");
        }
    }

    #[test]
    fn create_table_with_no_rows_creates_empty_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.pqlite");
        let db = open_bootstrapped(&path);

        let n = db
            .create_table("blank", &tables_value("blank"))
            .unwrap()
            .commit()
            .unwrap();
        assert_eq!(n, 0);

        let rtxn = db.env().read_txn().unwrap();
        assert!(tables_of(&db, &rtxn).get(&rtxn, "blank").unwrap().is_some());
        let rowdb: RowDb = db
            .env()
            .open_database::<RowKey, heed::types::Bytes>(&rtxn, Some("blank"))
            .unwrap()
            .expect("blank row db should exist");
        assert_eq!(rowdb.len(&rtxn).unwrap(), 0);
    }

    #[test]
    fn create_table_rejects_duplicate_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dup.pqlite");
        let db = open_bootstrapped(&path);

        let mut w1 = db.create_table("t", &tables_value("t")).unwrap();
        w1.push_row(&[0x01]).unwrap();
        w1.commit().unwrap();
        let again = db.create_table("t", &tables_value("t"));
        assert!(
            matches!(again, Err(StorageError::TableExists(ref n)) if n == "t"),
            "expected TableExists; got {:?}",
            again
        );

        let rtxn = db.env().read_txn().unwrap();
        // _tables (self-entry) plus the one user table t.
        assert_eq!(tables_of(&db, &rtxn).len(&rtxn).unwrap(), 2);
        // Release the read txn before read_row_for_tests opens its own; LMDB
        // rejects a second concurrent read txn on the same thread (BadRslot).
        drop(rtxn);

        // Rejected re-create must not clear the original row: create_table now
        // creates the target DB before the duplicate check, so a future
        // clear-then-recreate regression would silently drop existing data.
        assert_eq!(db.read_row_for_tests("t", 0), vec![0x01]);
    }

    #[test]
    fn create_table_allows_underscore_prefixed_names_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("underscore.pqlite"));
        for name in ["_x", "_temp", "_internal"] {
            db.create_table(name, &tables_value(name))
                .unwrap()
                .commit()
                .unwrap(); // commit → prove persistence
        }
        let rtxn = db.env().read_txn().unwrap();
        let names = db.list_table_names(&rtxn).unwrap();
        for name in ["_x", "_temp", "_internal"] {
            assert!(names.contains(&name.to_string()), "{name} should persist");
        }
    }

    #[test]
    fn create_table_rejects_interior_nul_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nul.pqlite");
        let db = open_bootstrapped(&path);

        // Interior NUL would otherwise panic heed's CString::new.
        let res = db.create_table("a\0b", &tables_value("x"));
        assert!(
            matches!(res, Err(StorageError::InvalidName(_))),
            "expected InvalidName; got {:?}",
            res
        );

        let rtxn = db.env().read_txn().unwrap();
        // Only the bootstrapped _tables self-entry; the rejected name added nothing.
        assert_eq!(tables_of(&db, &rtxn).len(&rtxn).unwrap(), 1);
    }

    #[test]
    fn dropping_writer_rolls_back_uncommitted_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rb.pqlite");
        let db = open_bootstrapped(&path);
        {
            let mut w = db
                .create_table("partial", &tables_value("partial"))
                .unwrap();
            w.push_row(&[0x42]).unwrap();
            // Drop without commit — wtxn rolls back.
        }
        let rtxn = db.env().read_txn().unwrap();
        assert!(
            tables_of(&db, &rtxn)
                .get(&rtxn, "partial")
                .unwrap()
                .is_none(),
            "rolled-back create must leave no catalog entry"
        );
    }

    #[test]
    fn storage_error_displays_and_converts_from_io() {
        let io = std::io::Error::new(std::io::ErrorKind::NotFound, "boom");
        let err: StorageError = io.into();
        assert!(matches!(err, StorageError::Io(_)));
        let msg = err.to_string();
        assert!(msg.contains("storage I/O error"), "got: {msg}");
        assert!(msg.contains("boom"), "got: {msg}");
    }

    #[test]
    fn new_storage_errors_display() {
        let te = StorageError::TableExists("foo".to_string());
        assert!(te.to_string().contains("already exists"), "got: {te}");
        assert!(te.to_string().contains("foo"), "got: {te}");

        let sr = StorageError::SystemTableReadOnly("_tables".to_string());
        let s = sr.to_string();
        assert!(s.contains("system table"), "got: {s}");
        assert!(s.contains("_tables"), "got: {s}");

        let inv = StorageError::InvalidName("a\0b".to_string());
        let s = inv.to_string();
        assert!(s.contains("invalid table name"), "got: {s}");
        assert!(s.contains("NUL"), "got: {s}");

        let ex = StorageError::Execution("boom".to_string());
        assert!(ex.to_string().contains("boom"), "got: {ex}");

        let tm = StorageError::TableMissing("ghost".to_string());
        let s = tm.to_string();
        assert!(s.contains("table not found"), "got: {s}");
        assert!(s.contains("ghost"), "got: {s}");

        let stl = StorageError::ScanTooLarge {
            table: "widgets".to_string(),
            observed_bytes: 5_000_000_000,
        };
        let s = stl.to_string();
        assert!(s.contains("4 GiB"), "got: {s}");
        assert!(s.contains("widgets"), "got: {s}");
        assert!(s.contains("5000000000"), "got: {s}");
    }

    #[test]
    fn open_is_idempotent_on_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reopen.pqlite");
        {
            let _db = HeedDB::open(&path).unwrap();
        }
        let reopened = HeedDB::open(&path);
        assert!(reopened.is_ok(), "reopening an existing db must succeed");
    }

    #[test]
    fn open_table_yields_pushed_rows_in_insertion_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("read.pqlite");
        let db = open_bootstrapped(&path);

        let mut w = db.create_table("t", &tables_value("t")).unwrap();
        w.push_row(&[0x01, 0x02]).unwrap();
        w.push_row(&[0x03, 0x04, 0x05]).unwrap();
        w.commit().unwrap();

        let rtxn = db.read_txn().unwrap();
        let tbl = db.open_table(&rtxn, "t").unwrap();

        let rows: Vec<Vec<u8>> = tbl
            .iter(&rtxn)
            .unwrap()
            .map(|res| res.unwrap().1.to_vec())
            .collect();

        assert_eq!(rows, vec![vec![0x01, 0x02], vec![0x03, 0x04, 0x05]]);
    }

    #[test]
    fn open_table_returns_table_missing_for_unknown_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.pqlite");
        let db = HeedDB::open(&path).unwrap();
        let rtxn = db.read_txn().unwrap();
        let res = db.open_table(&rtxn, "no_such_table");
        assert!(
            matches!(res, Err(StorageError::TableMissing(ref n)) if n == "no_such_table"),
            "expected TableMissing; got {:?}",
            res
        );
    }

    #[test]
    fn append_to_existing_table_continues_row_ids() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("t.pqlite"));
        let mut w = db.create_table("t", &tables_value("t")).unwrap();
        w.push_row(&[0xAA]).unwrap();
        w.push_row(&[0xBB]).unwrap();
        w.push_row(&[0xCC]).unwrap();
        w.commit().unwrap();
        let mut a = db.open_table_for_append("t").unwrap();
        a.push_row(&[0xDD]).unwrap();
        a.push_row(&[0xEE]).unwrap();
        let final_row_id = a.commit().unwrap();
        assert_eq!(final_row_id, 5, "row_id counter should be 5 after 3+2 rows");
        assert_eq!(db.read_row_for_tests("t", 3), vec![0xDD]);
        assert_eq!(db.read_row_for_tests("t", 4), vec![0xEE]);
        assert_eq!(db.read_row_for_tests("t", 0), vec![0xAA]);
    }

    #[test]
    fn append_to_empty_table_starts_at_zero() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("t.pqlite"));
        db.create_table("t", &tables_value("t"))
            .unwrap()
            .commit()
            .unwrap(); // empty table, no rows
        let mut a = db.open_table_for_append("t").unwrap();
        a.push_row(&[0x01]).unwrap();
        assert_eq!(a.commit().unwrap(), 1);
        assert_eq!(db.read_row_for_tests("t", 0), vec![0x01]);
    }

    #[test]
    fn append_to_missing_table_errors() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("t.pqlite"));
        let r = db.open_table_for_append("ghost");
        assert!(matches!(r, Err(StorageError::TableMissing(ref n)) if n == "ghost"));
    }

    #[test]
    fn append_rejects_nul_names() {
        let dir = tempfile::tempdir().unwrap();
        let db = HeedDB::open(&dir.path().join("t.pqlite")).unwrap();
        assert!(matches!(
            db.open_table_for_append("a\0b"),
            Err(StorageError::InvalidName(_))
        ));
    }

    #[test]
    fn append_rejects_exact_system_table_name() {
        let dir = tempfile::tempdir().unwrap();
        let db = HeedDB::open(&dir.path().join("t.pqlite")).unwrap();
        assert!(
            matches!(db.open_table_for_append("_tables"), Err(StorageError::SystemTableReadOnly(ref n)) if n == "_tables"),
            "INSERT into _tables must be rejected to protect the catalog"
        );
    }

    #[test]
    fn is_system_table_matches_only_tables_db() {
        assert!(is_system_table("_tables"));
        assert!(!is_system_table("_foo"));
        assert!(!is_system_table("tables"));
    }

    #[test]
    fn normalize_db_path_prefixes_bare_filename_with_dot() {
        assert_eq!(
            normalize_db_path(Path::new("foo.pqlite")),
            Path::new("./foo.pqlite")
        );
        assert_eq!(
            normalize_db_path(Path::new("./foo.pqlite")),
            Path::new("./foo.pqlite")
        );
        assert_eq!(
            normalize_db_path(Path::new("sub/foo.pqlite")),
            Path::new("sub/foo.pqlite")
        );
        assert_eq!(
            normalize_db_path(Path::new("/tmp/foo.pqlite")),
            Path::new("/tmp/foo.pqlite")
        );
    }

    /// Every write of this file, by the function that has it, and whether the function counts it.
    /// One that adds, changes or removes a table's rows must, or [`TableVersion`] is wrong.
    /// `push_row` writes for the two functions that make a writer, which count.
    #[test]
    fn every_write_of_rows_is_counted() {
        let source = include_str!("storage.rs");
        let (source, _) = source
            .split_once("#[cfg(any(test, feature = \"test-support\"))]")
            .expect("the test support comes after the code");
        let mut function = "";
        let mut writes = vec![];
        let mut counted = vec![];
        for line in source.lines().map(str::trim) {
            let name = line.strip_prefix("pub ").unwrap_or(line);
            if let Some(name) = name.strip_prefix("fn ") {
                function = name.split(['(', '<']).next().unwrap_or(name);
            }
            let write = ["write_txn()", ".put", ".delete", ".clear(", "_mut("];
            if write.iter().any(|w| line.contains(w)) && !line.starts_with("//") {
                writes.push(function);
            }
            if line.contains("self.count_write(") {
                counted.push(function);
            }
        }
        writes.dedup();
        assert_eq!(
            counted,
            [
                "create_table",
                "open_table_for_append",
                "change_rows",
                "drop_table"
            ]
        );
        assert_eq!(
            writes,
            [
                "push_row",
                "open_sized",
                "create_table",
                "create_property_graph",
                "drop_property_graph",
                "open_table_for_append",
                "change_rows",
                "drop_table",
                "write_txn",
                "count_write",
                "set_schema_version",
                "stamp",
            ]
        );
    }

    /// The version changes with each committed append, and not with a write that rolls back.
    #[test]
    fn a_table_version_follows_committed_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("t.pqlite"));
        let version = |name: &str| db.table_version(&db.read_txn().unwrap(), name).unwrap();
        for name in ["t", "u"] {
            let writer = db.create_table(name, &tables_value(name)).unwrap();
            writer.commit().unwrap();
        }
        let empty = version("t");
        let append = || {
            let mut writer = db.open_table_for_append("t").unwrap();
            writer.push_row(&[1]).unwrap();
            writer
        };
        drop(append());
        assert_eq!(version("t"), empty);
        append().commit().unwrap();
        let one = version("t");
        assert_ne!(one, empty);
        assert_eq!(version("u"), empty);
        append().commit().unwrap();
        assert_ne!(version("t"), one);
        let missing = db.table_version(&db.read_txn().unwrap(), "missing");
        assert!(matches!(missing, Err(StorageError::TableMissing(_))));
        assert_eq!((version("t").writes, version("u").writes), (3, 1));
    }

    /// A row that changes in place, and rows that go and come back, change the version, also after
    /// the file is opened again.
    #[test]
    fn a_table_version_changes_with_the_same_rows_and_last_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.pqlite");
        let db = open_bootstrapped(&path);
        let mut writer = db.create_table("t", &tables_value("t")).unwrap();
        writer.push_row(&[1]).unwrap();
        writer.commit().unwrap();
        let version = |db: &HeedDB| db.table_version(&db.read_txn().unwrap(), "t").unwrap();
        let first = version(&db);
        db.inject_row_for_tests("t", 0, &[2]);
        let second = version(&db);
        assert_ne!(second, first);
        drop(db);
        let db = HeedDB::open(&path).unwrap();
        assert_eq!(version(&db), second);
        db.replace_table_for_tests("t", &[&[1]]);
        let third = version(&db);
        assert_eq!((third.rows, &third.last_key), (first.rows, &first.last_key));
        assert_eq!([first.writes, second.writes, third.writes], [1, 2, 3]);
    }

    /// A pqlite from before the write count appends without counting. Each of its appends still
    /// changes the version, before the first counted write to the table and after one.
    #[test]
    fn an_append_that_is_not_counted_changes_the_version() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("t.pqlite"));
        db.inject_table_for_tests("t");
        let version = || db.table_version(&db.read_txn().unwrap(), "t").unwrap();
        assert_eq!(version().writes, 0);
        let mut versions = vec![version()];
        for row in 0u64..6 {
            if row == 3 {
                let mut writer = db.open_table_for_append("t").unwrap();
                writer.push_row(&[1]).unwrap();
                writer.commit().unwrap();
            } else {
                let mut wtxn = db.env().write_txn().unwrap();
                let table: RowDb = db.env().open_database(&wtxn, Some("t")).unwrap().unwrap();
                table.put(&mut wtxn, &row.to_be_bytes()[..], &[1]).unwrap();
                wtxn.commit().unwrap();
            }
            assert!(!versions.contains(&version()), "{row}");
            versions.push(version());
        }
        assert_eq!(version().writes, 1);
    }

    /// Every name that a table can have has a write count.
    #[test]
    fn the_longest_table_names_have_write_counts() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("t.pqlite"));
        let name = "x".repeat(MAX_KEY_BYTES);
        let writer = db.create_table(&name, &tables_value(&name)).unwrap();
        writer.commit().unwrap();
        let mut writer = db.open_table_for_append(&name).unwrap();
        writer.push_row(&[1]).unwrap();
        writer.commit().unwrap();
        let rtxn = db.read_txn().unwrap();
        assert_eq!(db.table_writes(&rtxn, &name).unwrap(), 2);
        drop(rtxn);
        let longer = format!("{name}x");
        // The two names share a count, so LMDB's own refusal of the longer one matters
        assert_eq!(writes_key(&longer), writes_key(&name));
        let error = db
            .create_table(&longer, &tables_value(&longer))
            .unwrap_err();
        assert!(error.to_string().contains("MDB_BAD_VALSIZE"), "{error}");
    }

    fn table_of(db: &HeedDB, rows: &[u8]) {
        let mut writer = db.create_table("t", &tables_value("t")).unwrap();
        for row in rows {
            writer.push_row(&[*row]).unwrap();
        }
        writer.commit().unwrap();
    }

    /// The table's row ids, each with its row's byte.
    fn rows_of(db: &HeedDB) -> Vec<(u64, u8)> {
        let rtxn = db.read_txn().unwrap();
        let table = db.open_table(&rtxn, "t").unwrap();
        let rows = table.iter(&rtxn).unwrap().map(|row| {
            let (key, row) = row.unwrap();
            (u64::from_be_bytes(key.try_into().unwrap()), row[0])
        });
        rows.collect()
    }

    fn version_of(db: &HeedDB) -> TableVersion {
        db.table_version(&db.read_txn().unwrap(), "t").unwrap()
    }

    #[test]
    fn changed_rows_keep_their_ids_and_order() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("t.pqlite"));
        table_of(&db, &[10, 11, 12, 13, 14]);
        let change = |at: &[u64], change: fn(u8) -> Option<u8>| {
            db.change_rows("t", &version_of(&db), at.to_vec(), 0, |i, row, out| {
                assert!(i < at.len());
                Ok(match change(row[0]) {
                    Some(new) => {
                        out.push(new);
                        RowChange::Replace
                    }
                    None => RowChange::Delete,
                })
            })
        };
        assert!(change(&[1, 3], |_| None).unwrap());
        assert_eq!(rows_of(&db), [(0, 10), (2, 12), (4, 14)]);
        assert_eq!(
            db.read_schema_version().unwrap(),
            ROW_CHANGES_SCHEMA_VERSION
        );
        // Positions count the rows, not the ids
        assert!(change(&[1, 2], |row| Some(row + 100)).unwrap());
        assert_eq!(rows_of(&db), [(0, 10), (2, 112), (4, 114)]);
        // The highest id is used again, at another version of the table
        let before = version_of(&db);
        assert!(change(&[2], |_| None).unwrap());
        table_append(&db, 114);
        assert_eq!(rows_of(&db), [(0, 10), (2, 112), (3, 114)]);
        assert_ne!(version_of(&db), before);
    }

    #[test]
    fn a_change_that_fails_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("t.pqlite"));
        table_of(&db, &[10, 11]);
        let version = version_of(&db);
        let delete = |_: usize, _: &[u8], _: &mut Vec<u8>| Ok(RowChange::Delete);
        // The second row fails after the first is deleted
        let second_fails = |i: usize, _: &[u8], _: &mut Vec<u8>| match i {
            0 => Ok(RowChange::Delete),
            _ => Err(StorageError::CannotChange("no".to_string())),
        };
        db.change_rows("t", &version, vec![0, 1], 0, second_fails)
            .unwrap_err();
        // A position past the last row, and positions out of order or twice
        for positions in [vec![0, 2], vec![1, 0], vec![0, 0]] {
            db.change_rows("t", &version, positions, 0, delete)
                .unwrap_err();
        }
        // A system table, and none
        for name in [TABLES_DB, "none"] {
            db.change_rows(name, &version, vec![0], 0, delete)
                .unwrap_err();
        }
        assert_eq!(rows_of(&db), [(0, 10), (1, 11)]);
        assert_eq!(version_of(&db), version);
        assert_eq!(db.read_schema_version().unwrap(), 0);
        // The positions are of another version
        table_append(&db, 12);
        assert!(!db.change_rows("t", &version, vec![0], 0, delete).unwrap());
        assert_eq!(rows_of(&db), [(0, 10), (1, 11), (2, 12)]);
        assert_eq!(db.read_schema_version().unwrap(), 0);
    }

    /// The changes between any two versions of a table say which rows of the first are gone or
    /// different and where they were, whatever was written in between.
    #[test]
    fn changes_lead_from_each_version_to_the_last() {
        let mut state = 11u64;
        let mut random = move |n: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize % n
        };
        let mut known = 0;
        for _ in 0..40 {
            let dir = tempfile::tempdir().unwrap();
            let db = open_bootstrapped(&dir.path().join("t.pqlite"));
            table_of(&db, &[0, 1, 2, 3, 4, 5]);
            follow(&db, 0, usize::MAX, usize::MAX);
            let mut versions = vec![(version_of(&db), rows_of(&db))];
            for round in 0..12u8 {
                let rows = versions.last().unwrap().1.len();
                if rows == 0 || random(3) == 0 {
                    table_append(&db, 100 + round);
                } else {
                    // Late rows more often, so that ids are used again
                    let first = rows - 1 - random(rows.min(4));
                    let at: Vec<u64> = (first..rows)
                        .filter(|_| random(3) > 0)
                        .map(|at| at as u64)
                        .collect();
                    let deletes = random(2) == 0;
                    let change = |_: usize, _: &[u8], out: &mut Vec<u8>| {
                        out.push(200 + round);
                        Ok(match deletes {
                            true => RowChange::Delete,
                            false => RowChange::Replace,
                        })
                    };
                    let version = version_of(&db);
                    assert!(db.change_rows("t", &version, at, 0, change).unwrap());
                }
                versions.push((version_of(&db), rows_of(&db)));
                let (to, now) = versions.last().unwrap();
                for (from, before) in &versions {
                    assert!(db.knows_changes("t", from, to));
                    let changes = db.changes("t", from, to).unwrap();
                    known += 1;
                    let end = before.len() - changes.gone.len();
                    for row in changes.changed.iter().chain(&changes.gone) {
                        assert_eq!(before[row.position as usize].0, row.key);
                        assert_eq!(row.old_bytes, 1);
                    }
                    let gone = changes.gone.iter().map(|row| row.key);
                    assert!(gone.eq(before[end..].iter().map(|(key, _)| *key)));
                    // The rows before the end, and those after `last`, are all that there is
                    let changed = |key: &u64| changes.changed.iter().any(|row| row.key == *key);
                    let same = |rows: &[(u64, u8)]| -> Vec<(u64, u8)> {
                        let rows = rows.iter().filter(|(key, _)| Some(*key) <= changes.last);
                        rows.filter(|(key, _)| !changed(key)).copied().collect()
                    };
                    assert_eq!(same(&before[..end]), same(now));
                }
            }
        }
        assert!(known > 1000);
    }

    /// Has `db` note the writes to `t` that come after `writes` others.
    fn follow(db: &HeedDB, writes: u64, rows: usize, bytes: usize) {
        let tables = [("t".to_string(), writes)].into();
        db.log().follow(Followed {
            tables,
            rows,
            bytes,
        });
    }

    #[test]
    fn the_record_of_changes_has_the_rows_of_the_graphs_at_most() {
        const ROWS: usize = 100;
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("t.pqlite"));
        table_of(&db, &[0; ROWS + 1]);
        let change = |rows: usize| {
            let from = version_of(&db);
            let replace = |_: usize, row: &[u8], out: &mut Vec<u8>| {
                out.extend_from_slice(row);
                Ok(RowChange::Replace)
            };
            let positions = (0..rows as u64).collect();
            assert!(db.change_rows("t", &from, positions, 0, replace).unwrap());
            from
        };
        let knows = |from: &TableVersion| db.knows_changes("t", from, &version_of(&db));
        // No graph reads the table
        let unread = change(1);
        assert!(!knows(&unread));
        assert_eq!(db.log_bytes(), 0);

        let first = version_of(&db);
        follow(&db, first.writes(), ROWS, usize::MAX);
        change(ROWS);
        assert!(knows(&first));
        // One write too large to note, and one that does not fit with the others
        let second = change(ROWS + 1);
        assert!(!knows(&first) && !knows(&second));
        let third = change(1);
        assert!(!knows(&second) && knows(&third));
        change(ROWS);
        assert!(!knows(&third));
        // Many writes
        let start = change(1);
        (1..ROWS).for_each(|_| drop(change(1)));
        assert!(knows(&start));
        let bytes = db.log_bytes();
        change(1);
        assert!(!knows(&start));

        // The memory, for the writes there are and for those that come
        let start = change(1);
        (1..ROWS).for_each(|_| drop(change(1)));
        follow(&db, start.writes(), ROWS, bytes);
        assert!(knows(&start));
        follow(&db, start.writes(), ROWS, bytes - 1);
        assert!(!knows(&start));
        let start = change(1);
        (2..ROWS).for_each(|_| drop(change(1)));
        assert!(knows(&start));
        change(1);
        assert!(!knows(&start));
        assert_eq!(db.log_bytes(), 0);
    }

    fn table_append(db: &HeedDB, row: u8) {
        let mut writer = db.open_table_for_append("t").unwrap();
        writer.push_row(&[row]).unwrap();
        writer.commit().unwrap();
    }

    /// A table made again under a dropped one's name has a version that none of the first one's had.
    #[test]
    fn a_dropped_table_keeps_its_write_count() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("t.pqlite"));
        table_of(&db, &[10, 11]);
        let first = version_of(&db);
        let commits = || db.env().info().last_txn_id;
        let before = commits();
        assert!(!db.drop_table("missing", |_, _| Ok(true)).unwrap());
        assert_eq!(commits(), before, "a drop of nothing writes nothing");
        assert_eq!(db.read_schema_version().unwrap(), 0);
        assert!(db.drop_table("t", |_, _| Ok(false)).unwrap());
        assert_eq!(
            db.read_schema_version().unwrap(),
            ROW_CHANGES_SCHEMA_VERSION
        );
        let rtxn = db.read_txn().unwrap();
        assert!(matches!(
            db.open_table(&rtxn, "t"),
            Err(StorageError::TableMissing(_))
        ));
        assert_eq!(db.table_writes(&rtxn, "t").unwrap(), first.writes + 1);
        drop(rtxn);
        assert!(!db.drop_table("t", |_, _| Ok(false)).unwrap());
        db.drop_table(TABLES_DB, |_, _| Ok(false)).unwrap_err();
        table_of(&db, &[12, 13]);
        assert_eq!(rows_of(&db), [(0, 12), (1, 13)]);
        let again = version_of(&db);
        assert_eq!((again.rows, &again.last_key), (first.rows, &first.last_key));
        assert_eq!(again.writes, first.writes + 2);
    }

    /// A newer pqlite can stamp the file after a statement checked its version.
    #[test]
    fn no_write_changes_the_file_of_a_newer_pqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_bootstrapped(&dir.path().join("t.pqlite"));
        table_of(&db, &[10]);
        let version = version_of(&db);
        db.set_schema_version(CURRENT_SCHEMA_VERSION + 1).unwrap();
        let delete = |_: usize, _: &[u8], _: &mut Vec<u8>| Ok(RowChange::Delete);
        let errors = [
            db.change_rows("t", &version, vec![0], 0, delete).err(),
            db.drop_table("t", |_, _| Ok(false)).err(),
            db.create_property_graph("g", &[], &[], &[]).err(),
            db.drop_property_graph("g").err(),
            db.open_table_for_append("t").err(),
        ];
        for error in errors {
            let error = error.expect("a refused write").to_string();
            assert!(error.contains("upgrade pqlite"), "{error}");
        }
        assert_eq!(rows_of(&db), [(0, 10)]);
        assert_eq!(version_of(&db), version);
    }
}
