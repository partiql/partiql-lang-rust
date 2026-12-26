//! A record of what the writes of this open database did to the rows of its tables, so that a kept
//! property graph can follow them (see [`crate::session`]) without reading the whole tables.
//!
//! A write is noted after its commit, with the versions of the table before and after it. The writes
//! to a table are kept only as an unbroken run: each starts at the version where the one before it
//! ended. A write of another process, or one that was not noted, so ends the run, and the graph is
//! built from all rows.
//!
//! Only the tables of kept graphs are followed, see [`Followed`]. That also gives the most rows that
//! the record can have. Writing more rows than the graphs were built from takes far longer than
//! building them again.

use std::collections::HashMap;

use crate::storage::TableVersion;

/// A row that a write changed or removed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LoggedRow {
    pub(crate) key: u64,
    /// The number of rows before it, before the write.
    pub(crate) position: u64,
    /// Its bytes before the write.
    pub(crate) old_bytes: u32,
    /// Whether the write removed it.
    pub(crate) deleted: bool,
}

/// A committed write to the rows of a table, or several in a row that only added rows at the end.
#[derive(Debug)]
pub(crate) struct LoggedWrite {
    /// The table's version before it.
    pub(crate) from: TableVersion,
    /// The version after it.
    pub(crate) to: TableVersion,
    /// In order. `None` for rows added at the end.
    pub(crate) changed: Option<Box<[LoggedRow]>>,
}

/// What a [`WriteLog`] notes.
#[derive(Debug, Default)]
pub(crate) struct Followed {
    /// The tables that kept graphs read, and for each the lowest number of writes that it had when
    /// one of them was built.
    pub(crate) tables: HashMap<String, u64>,
    /// The most changed rows to have: those of the tables, each at the oldest version that one of
    /// the graphs has.
    pub(crate) rows: usize,
    /// The most memory to take, in bytes.
    pub(crate) bytes: usize,
}

/// The writes that this open database made to the followed tables, each after the one before
/// without another write in between.
#[derive(Debug, Default)]
pub(crate) struct WriteLog {
    followed: Followed,
    tables: HashMap<String, Vec<LoggedWrite>>,
    /// The rows of all writes.
    rows: usize,
}

impl WriteLog {
    /// Drops the writes to the table `name`, as after one that is not noted.
    pub(crate) fn drop_table(&mut self, name: &str) {
        self.drop_first(name, usize::MAX);
    }

    /// Drops the first `n` writes to the table `name`.
    fn drop_first(&mut self, name: &str, n: usize) {
        let Some(writes) = self.tables.get_mut(name) else {
            return;
        };
        let gone = writes.drain(..n.min(writes.len()));
        self.rows -= gone.map(|write| write.rows()).sum::<usize>();
        if writes.is_empty() {
            self.tables.remove(name);
        }
    }

    /// Whether a write that changes `rows` rows of the table `name` can be noted.
    pub(crate) fn takes(&self, name: &str, rows: usize) -> bool {
        self.followed.tables.contains_key(name)
            && self.rows.saturating_add(rows) <= self.followed.rows
            && rows.saturating_mul(size_of::<LoggedRow>()) <= self.followed.bytes
    }

    /// Notes `write`, which was committed to the table `name`, if the table is followed. All writes
    /// to it are dropped if they do not fit.
    pub(crate) fn add(&mut self, name: &str, write: LoggedWrite) {
        if !self.followed.tables.contains_key(name) {
            return;
        }
        let last = self.tables.get(name).and_then(|writes| writes.last());
        if last.is_some_and(|last| last.to != write.from) {
            self.drop_table(name);
        }
        let writes = self.tables.entry(name.to_string()).or_default();
        match writes.last_mut() {
            Some(last) if last.changed.is_none() && write.changed.is_none() => last.to = write.to,
            _ => {
                self.rows += write.rows();
                writes.push(write);
            }
        }
        if self.rows > self.followed.rows || self.bytes() > self.followed.bytes {
            self.drop_table(name);
        }
    }

    /// What was done to the table `name` between its versions `from` and `to`. `None` if that is not
    /// known.
    pub(crate) fn changes(
        &self,
        name: &str,
        from: &TableVersion,
        to: &TableVersion,
    ) -> Option<Changes> {
        if from == to {
            return Changes::over(from, &[]);
        }
        let writes = self.tables.get(name)?;
        let first = writes.iter().rposition(|write| write.starts_at(from))?;
        (writes.last()?.to == *to).then_some(())?;
        Changes::over(from, &writes[first..])
    }

    /// Whether [`Self::changes`] would know the changes, without working them out.
    pub(crate) fn knows_changes(&self, name: &str, from: &TableVersion, to: &TableVersion) -> bool {
        let writes = self.tables.get(name).map_or(&[][..], |writes| writes);
        from == to
            || writes.last().is_some_and(|last| last.to == *to)
                && writes.iter().any(|write| write.starts_at(from))
    }

    /// Notes the writes to these tables from now on. Forgets those that no graph needs, and all if
    /// the others do not fit. Returns the memory of the others.
    pub(crate) fn follow(&mut self, followed: Followed) -> usize {
        let old: Vec<(String, usize)> = (self.tables.iter())
            .map(|(name, writes)| {
                let from = followed.tables.get(name).copied().unwrap_or(u64::MAX);
                let old = writes.iter().take_while(|write| write.to.writes() <= from);
                (name.clone(), old.count())
            })
            .collect();
        for (name, n) in old {
            self.drop_first(&name, n);
        }
        let bytes = followed.bytes;
        self.followed = followed;
        self.limit(bytes)
    }

    /// Takes at most `bytes` of memory from now on, and forgets all writes if they do not fit.
    /// Returns the memory of those that stay.
    pub(crate) fn limit(&mut self, bytes: usize) -> usize {
        self.followed.bytes = bytes;
        if self.rows > self.followed.rows || self.bytes() > bytes {
            self.tables.clear();
            self.rows = 0;
        }
        self.bytes()
    }

    /// The memory that it takes, about.
    pub(crate) fn bytes(&self) -> usize {
        /// A write, and the keys of its two versions.
        const WRITE: usize = size_of::<LoggedWrite>() + 2 * 16;
        let writes: usize = self.tables.values().map(Vec::len).sum();
        writes * WRITE + self.rows * size_of::<LoggedRow>()
    }
}

impl LoggedWrite {
    fn rows(&self) -> usize {
        self.changed.as_ref().map_or(0, |rows| rows.len())
    }

    /// Whether `version` is the one before it, or one between the writes that it has.
    fn starts_at(&self, version: &TableVersion) -> bool {
        // In an unbroken run the table has one version at each count between the ends: a write
        // without a count would have broken it
        let within = self.from.writes() < version.writes() && version.writes() < self.to.writes();
        self.from == *version || (self.changed.is_none() && within)
    }
}

/// A row of a table that is not the same in a later version of it, or is not there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChangedRow {
    pub(crate) key: u64,
    /// The number of rows before it in the earlier version.
    pub(crate) position: u64,
    /// Its bytes in the earlier version.
    pub(crate) old_bytes: u32,
    /// Whether it is not in the later one.
    pub(crate) deleted: bool,
}

/// What is different between two versions of a table.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Changes {
    /// The rows that may be different or gone, in order.
    pub(crate) changed: Vec<ChangedRow>,
    /// Every row after this key is new. `None` if all rows are.
    pub(crate) last: Option<u64>,
    /// The rows of the earlier version that came after `last`, which are gone.
    pub(crate) gone: Vec<ChangedRow>,
}

impl Changes {
    /// The changes from `from` over `writes`, of which the first starts at it. `None` if the
    /// writes do not fit each other.
    fn over(from: &TableVersion, writes: &[LoggedWrite]) -> Option<Changes> {
        let key_of = |version: &TableVersion| match version.last_key() {
            None => Some(None),
            Some(key) => <[u8; 8]>::try_from(key)
                .ok()
                .map(|k| Some(u64::from_be_bytes(k))),
        };
        // Rows are only added at the end, so up to the lowest end that rows were added at, every row
        // is one of `from`. After it, none is: they were gone when those rows were added
        let mut last = key_of(from)?;
        // For each write
        let mut touched: Vec<Vec<LoggedRow>> = Vec::new();
        for (at, write) in writes.iter().enumerate() {
            match &write.changed {
                None if at == 0 => {}
                None => last = last.min(key_of(&write.from)?),
                Some(rows) => {
                    let rows = rows.iter().filter(|row| Some(row.key) <= last);
                    touched.push(rows.copied().collect());
                }
            }
        }

        let mut keys: Vec<u64> = touched.iter().flatten().map(|row| row.key).collect();
        keys.sort_unstable();
        keys.dedup();
        // A write's positions do not count the rows that an earlier one removed. `removed` counts
        // those by their place in `keys`, as a binary indexed tree
        let mut removed = vec![0u64; keys.len() + 1];
        let mut first: Vec<Option<ChangedRow>> = vec![None; keys.len()];
        let mut gone = vec![false; keys.len()];
        for rows in touched {
            let mut places = Vec::with_capacity(rows.len());
            for row in &rows {
                let at = keys.binary_search(&row.key).ok()?;
                let mut before = 0;
                let mut i = at;
                while i > 0 {
                    before += removed[i];
                    i &= i - 1;
                }
                let LoggedRow { key, old_bytes, .. } = *row;
                first[at].get_or_insert(ChangedRow {
                    key,
                    position: row.position + before,
                    old_bytes,
                    deleted: false,
                });
                places.push(at);
            }
            for (row, at) in rows.iter().zip(places) {
                // A row that is gone cannot change again
                if std::mem::replace(&mut gone[at], row.deleted) {
                    return None;
                }
                if row.deleted {
                    let mut i = at + 1;
                    while i < removed.len() {
                        removed[i] += 1;
                        i += i & i.wrapping_neg();
                    }
                }
            }
        }
        let mut changed: Vec<ChangedRow> = first.into_iter().collect::<Option<_>>()?;
        for (row, gone) in changed.iter_mut().zip(&gone) {
            row.deleted = *gone;
        }
        let kept = changed.partition_point(|row| Some(row.key) <= last);
        if changed[kept..].iter().any(|row| !row.deleted) {
            return None;
        }
        let gone = changed.split_off(kept);
        Some(Changes {
            changed,
            last,
            gone,
        })
    }
}
