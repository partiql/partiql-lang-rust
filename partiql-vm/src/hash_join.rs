//! Hash joins: what an `EXISTS` with an equality between its subquery and the query around it
//! keeps, so that the subquery runs a few times rather than once per outer row.
//!
//! A join first keeps the inner side's keys in its [`KeyTable`], and looks each outer row's key up.
//! Once they pass the join's share of the memory limit, a [`RowBatch`] keeps outer rows instead: the
//! table holds the batch's keys, one run of the inner side marks those it has, and the batch gives
//! its rows back in order. `plan::join_run` runs both.
//!
//! A key is the `eqg` key of a value. Two values that are `=` always have the same one, and a hit is
//! compared again with `=`. NULL, MISSING and NaN equal nothing, so they are never kept.

use crate::arena::{Arena, ArenaMark, SlotId};
use crate::compare::{self, EqgHasher};
use crate::error::{EngineError, Result};
use crate::graph_match::Routine;
use crate::plan::copy_static;
use crate::value::{GraphHandle, TupleField, TupleRef, ValueRef};
use rustc_hash::FxHashMap;

/// What a kept key costs beside the bytes it points to: its value, its link and mark, its slot in the
/// map, and what the vectors and the map allocate ahead.
const KEY_COST: usize = 128;

/// What a row of a batch costs beside its values.
const ROW_COST: usize = 32;

/// What a value of a batch's row costs beside the bytes it points to: the vector allocates ahead.
const VALUE_COST: usize = 2 * size_of::<ValueRef<'static>>();

/// The rows of the first batch, so that a query that stops early reads few rows ahead.
const FIRST_BATCH_ROWS: usize = 1024;

/// How many times more rows each batch may have than the one before.
const BATCH_GROWTH: usize = 8;

/// The most an allocation of an arena is padded for alignment.
const PADDING: usize = align_of::<ValueRef<'static>>();

/// The hash joins of a program, and the batches of outer rows they read, by the index their
/// instructions hold.
#[derive(Debug, Clone, Default)]
pub(crate) struct JoinCode {
    pub(crate) joins: Vec<JoinSite>,
    pub(crate) batches: Vec<BatchSite>,
}

/// One join: the subquery of an `EXISTS`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct JoinSite {
    /// Where the subquery starts, the register it returns through, and the one its rows go to.
    pub(crate) entry: u32,
    pub(crate) ret: SlotId,
    pub(crate) dst: SlotId,
    /// A `GraphYield`, for the subquery to return to when the join runs it.
    pub(crate) stop: u32,
    /// Evaluates the outer row's key.
    pub(crate) key: Routine,
    /// The batch the outer rows come from.
    pub(crate) batch: u16,
    /// The inner side is the same each time the outer query starts.
    pub(crate) lasting: bool,
}

/// The outer rows of some joins.
#[derive(Debug, Clone)]
pub(crate) struct BatchSite {
    /// The routine that gives the rows, each ended by a `GraphYield`, and all by a `BatchEnd`.
    pub(crate) entry: u32,
    /// The registers a row is in.
    pub(crate) regs: Vec<SlotId>,
    pub(crate) joins: Vec<u16>,
}

/// Where a join is, since its outer query last started, or since the first start if it is `lasting`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum State {
    /// No outer row has asked. The first one runs the subquery itself: it is often the only one.
    #[default]
    First,
    /// The next outer row fills the table with the inner keys.
    Build,
    /// The table has every inner key.
    Table,
    /// The inner keys don't fit: the table has the keys of the batch's rows.
    Batch,
    /// A run for the table failed, so each outer row runs the subquery, for the error it may raise.
    PerRow,
}

/// What a running subquery does with the inner keys.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Use {
    /// Nothing: it gives its rows.
    #[default]
    Rows,
    /// Puts them in the table.
    Build,
    /// Marks the keys of the table that they equal.
    Mark,
}

/// An outer row's key.
#[derive(Debug, Clone, Copy)]
pub(crate) enum OuterKey<K> {
    Key(K),
    /// It equals no inner key: `EXISTS` is false.
    Never,
    /// It can't be told, as evaluating it failed: the subquery runs for the row.
    Unknown,
}

/// One join's state.
#[derive(Debug, Default)]
pub(crate) struct HashJoin {
    pub(crate) state: State,
    pub(crate) running: Use,
    /// The table had no room for an inner key.
    pub(crate) full: bool,
    pub(crate) table: KeyTable,
    /// The keys of rows of the batch, from row `first` on, by their position in the table.
    pub(crate) rows: Vec<OuterKey<u32>>,
    pub(crate) first: usize,
    /// One of `rows` is [`OuterKey::Never`].
    pub(crate) has_never: bool,
}

impl HashJoin {
    /// The outer query starts again. A `lasting` join keeps what it knows of the inner side.
    pub(crate) fn restart(&mut self, lasting: bool) {
        self.forget_rows();
        if !lasting {
            self.state = State::First;
        }
        if self.state != State::Table {
            self.table.clear();
        }
    }

    /// Forget the batch's rows, which are replaced.
    pub(crate) fn forget_rows(&mut self) {
        self.rows.clear();
        self.first = 0;
    }

    /// The key of row `row` of the batch, if it is in the table.
    pub(crate) fn row(&self, row: usize) -> Option<OuterKey<u32>> {
        self.rows.get(row.checked_sub(self.first)?).copied()
    }

    /// Whether the WHERE of every row of the batch is false at `key`, in a run that marks keys, so the
    /// conditions after it are not evaluated. A NULL or MISSING key, of either side, is no reason: the WHERE
    /// goes on after it, and may fail. So may it at a key that is marked already.
    pub(crate) fn is_skipped(&self, key: ValueRef<'_>, scratch: &Arena) -> Result<bool> {
        if self.running != Use::Mark
            || self.has_never
            || matches!(key, ValueRef::Null | ValueRef::Missing)
        {
            return Ok(false);
        }
        Ok(self.table.find(key, scratch)?.is_none())
    }

    /// Give the table an inner key.
    pub(crate) fn inner_key(
        &mut self,
        key: ValueRef<'_>,
        room: usize,
        scratch: &Arena,
    ) -> Result<()> {
        match self.running {
            Use::Build if !equals_nothing(&key) => {
                self.full = self.table.insert(key, room, scratch)?.is_none();
            }
            Use::Mark if !equals_nothing(&key) => self.table.mark(key, scratch)?,
            _ => {}
        }
        Ok(())
    }
}

/// Whether `key` is `=` to no value.
pub(crate) fn equals_nothing(key: &ValueRef<'_>) -> bool {
    match key {
        ValueRef::Null | ValueRef::Missing => true,
        ValueRef::F64(n) => n.is_nan(),
        _ => false,
    }
}

/// Distinct keys, each with a mark.
#[derive(Debug, Default)]
pub(crate) struct KeyTable {
    /// Holds what the keys point to.
    arena: Arena,
    hasher: EqgHasher,
    /// The last key added with each hash.
    last: FxHashMap<u64, u32>,
    keys: Vec<Entry>,
    /// The bytes the keys use.
    used: usize,
}

#[derive(Debug)]
struct Entry {
    /// A value in the table's arena.
    key: ValueRef<'static>,
    /// The key added before it with the same hash.
    previous: Option<u32>,
    marked: bool,
}

impl KeyTable {
    pub(crate) fn clear(&mut self) {
        self.keys.clear();
        self.last.clear();
        self.arena.reset();
        self.used = 0;
    }

    /// Add `key`, unless the table has it. Gives its position, or `None` if the table would then use
    /// more than `room` bytes. The first key always has room.
    pub(crate) fn insert(
        &mut self,
        key: ValueRef<'_>,
        room: usize,
        scratch: &Arena,
    ) -> Result<Option<u32>> {
        let hash = self.hasher.hash(&key);
        if let Some(at) = self.find_hashed(hash, key, scratch)? {
            return Ok(Some(at));
        }
        let used = self.used.saturating_add(KEY_COST + pointed_size(&key));
        let Ok(at) = u32::try_from(self.keys.len()) else {
            return Ok(None);
        };
        if used > room && at > 0 {
            return Ok(None);
        }
        self.used = used;
        self.keys.push(Entry {
            key: copy_static(key, &self.arena),
            previous: self.last.insert(hash, at),
            marked: false,
        });
        Ok(Some(at))
    }

    /// The position of `key`.
    pub(crate) fn find(&self, key: ValueRef<'_>, scratch: &Arena) -> Result<Option<u32>> {
        self.find_hashed(self.hasher.hash(&key), key, scratch)
    }

    fn find_hashed(&self, hash: u64, key: ValueRef<'_>, scratch: &Arena) -> Result<Option<u32>> {
        let mut next = self.last.get(&hash).copied();
        while let Some(at) = next {
            let entry = &self.keys[at as usize];
            if let ValueRef::Bool(true) = compare::eq(entry.key, key, scratch)? {
                return Ok(Some(at));
            }
            next = entry.previous;
        }
        Ok(None)
    }

    fn mark(&mut self, key: ValueRef<'_>, scratch: &Arena) -> Result<()> {
        if let Some(at) = self.find(key, scratch)? {
            self.keys[at as usize].marked = true;
        }
        Ok(())
    }

    pub(crate) fn is_marked(&self, at: u32) -> bool {
        self.keys[at as usize].marked
    }
}

/// The outer rows of some joins, read ahead once a join needs it.
#[derive(Debug)]
pub(crate) struct RowBatch {
    /// Where the input goes on.
    pub(crate) ip: usize,
    /// The input has given its last row.
    pub(crate) ended: bool,
    /// The error that ended the input, raised after the rows before it.
    pub(crate) error: Option<EngineError>,
    /// The input's last row is in the registers, but not yet in the batch.
    pub(crate) pending: bool,
    /// The registers as the input left them, while the batch gives its rows.
    left: Vec<ValueRef<'static>>,
    /// Where the scratch bank was then.
    pub(crate) scratch: ArenaMark,
    /// Holds what the rows' values point to.
    arena: Arena,
    /// The values of the rows, one after the other.
    values: Vec<ValueRef<'static>>,
    pub(crate) len: usize,
    /// The next row to give.
    pub(crate) next: usize,
    most: usize,
    used: usize,
}

impl Default for RowBatch {
    fn default() -> Self {
        RowBatch {
            ip: 0,
            ended: false,
            error: None,
            pending: false,
            left: vec![],
            scratch: ArenaMark::default(),
            arena: Arena::default(),
            values: vec![],
            len: 0,
            next: 0,
            most: FIRST_BATCH_ROWS,
            used: 0,
        }
    }
}

impl RowBatch {
    /// Start the input again, at `ip`.
    pub(crate) fn restart(&mut self, ip: usize) {
        self.drop_rows();
        self.ip = ip;
        self.ended = false;
        self.error = None;
        self.pending = false;
        self.most = FIRST_BATCH_ROWS;
    }

    fn drop_rows(&mut self) {
        self.values.clear();
        self.arena.reset();
        self.len = 0;
        self.next = 0;
        self.used = 0;
    }

    /// The row being given, or 0 when the rows pass through without being kept.
    pub(crate) fn row(&self) -> usize {
        self.next.saturating_sub(1)
    }

    /// Drop the rows, which have all been given, and put the registers back as the input left them.
    pub(crate) fn finish(&mut self, regs: &mut [ValueRef<'static>], slots: &[SlotId]) {
        if self.len > 0 {
            for (&slot, &value) in slots.iter().zip(&self.left) {
                regs[slot as usize] = value;
            }
            self.drop_rows();
        }
    }

    /// Keep the row in the registers, unless the batch has its most rows, or would then use more than
    /// `room` bytes. The first row always has room.
    pub(crate) fn push(
        &mut self,
        regs: &[ValueRef<'static>],
        slots: &[SlotId],
        room: usize,
    ) -> bool {
        let values = || slots.iter().map(|&slot| regs[slot as usize]);
        let size = values().fold(ROW_COST, |size, value| {
            size.saturating_add(VALUE_COST + pointed_size(&value))
        });
        let used = self.used.saturating_add(size);
        if self.len > 0 && (used > room || self.len == self.most) {
            return false;
        }
        self.used = used;
        self.len += 1;
        self.values
            .extend(values().map(|value| copy_static(value, &self.arena)));
        true
    }

    /// The input stops here, and the batch gives its rows.
    pub(crate) fn filled(
        &mut self,
        regs: &[ValueRef<'static>],
        slots: &[SlotId],
        scratch: ArenaMark,
    ) {
        self.left.clear();
        self.left
            .extend(slots.iter().map(|&slot| regs[slot as usize]));
        self.scratch = scratch;
        self.most = self.most.saturating_mul(BATCH_GROWTH);
    }

    /// Put row `row` in the registers.
    pub(crate) fn load(&self, row: usize, regs: &mut [ValueRef<'static>], slots: &[SlotId]) {
        let values = &self.values[row * slots.len()..];
        for (&slot, &value) in slots.iter().zip(values) {
            regs[slot as usize] = value;
        }
    }
}

/// The bytes that a copy of `value` takes in an arena, beside the value itself.
fn pointed_size(value: &ValueRef<'_>) -> usize {
    let items = |items: &[ValueRef<'_>]| {
        items.iter().fold(PADDING, |size, item| {
            size.saturating_add(size_of::<ValueRef<'static>>() + pointed_size(item))
        })
    };
    match value {
        ValueRef::Str(s) => s.len(),
        ValueRef::Bytes(bytes) | ValueRef::Json(bytes) => bytes.len(),
        ValueRef::Variant(bytes, type_name) => bytes.len() + type_name.len(),
        ValueRef::List(elements) | ValueRef::Bag(elements) => items(elements),
        ValueRef::Tuple(tuple) => {
            let start = size_of::<TupleRef<'static>>() + 2 * PADDING;
            tuple.fields.iter().fold(start, |size, field| {
                let field = field.name.len() + pointed_size(&field.value);
                size.saturating_add(size_of::<TupleField<'static>>() + field)
            })
        }
        // A graph is shared, not copied
        ValueRef::Graph(_) => size_of::<GraphHandle>(),
        ValueRef::Missing
        | ValueRef::Null
        | ValueRef::Bool(_)
        | ValueRef::I64(_)
        | ValueRef::F64(_)
        | ValueRef::Decimal(_)
        | ValueRef::Date(_)
        | ValueRef::Time(_)
        | ValueRef::Timestamp(_)
        | ValueRef::Interval(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How much more than it counts a batch may allocate: vectors double.
    const SLACK: usize = 2;

    #[test]
    fn a_table_stops_at_its_room() {
        const ROOM: usize = 1 << 20;
        let scratch = Arena::default();
        let mut table = KeyTable::default();
        let texts: Vec<String> = (0..).map(|i| format!("{i:0100}")).take(20_000).collect();
        let kept = texts
            .iter()
            .take_while(|text| {
                let at = table.insert(ValueRef::Str(text), ROOM, &scratch);
                at.expect("strings compare").is_some()
            })
            .count();
        assert!(kept > 1000 && kept < texts.len(), "{kept} keys");
        assert!(table.used <= ROOM);
        // A key it has takes no room
        let first = table.insert(ValueRef::Str(&texts[0]), 0, &scratch);
        assert_eq!(first.expect("strings compare"), Some(0));
        table.clear();
        assert_eq!(table.used, 0);
        assert!(table
            .insert(ValueRef::Str(&texts[0]), 0, &scratch)
            .expect("strings compare")
            .is_some());
    }

    #[test]
    fn a_batch_stops_at_its_room_and_gives_its_rows_back() {
        const ROOM: usize = 1 << 16;
        let slots = [2, 0];
        let mut batch = RowBatch::default();
        let mut regs = [ValueRef::I64(0), ValueRef::Null, ValueRef::Str("abc")];
        while batch.push(&regs, &slots, ROOM) {
            let ValueRef::I64(n) = regs[0] else {
                unreachable!()
            };
            regs[0] = ValueRef::I64(n + 1);
        }
        assert!(batch.used <= ROOM);
        assert!(batch.values.capacity() * size_of::<ValueRef<'static>>() <= SLACK * ROOM);
        let last = batch.len as i64 - 1;
        assert!(last > 100, "{last}");
        batch.filled(&regs, &slots, ArenaMark::default());

        batch.load(batch.len - 1, &mut regs, &slots);
        assert!(matches!(regs[0], ValueRef::I64(n) if n == last));
        assert!(matches!(regs[2], ValueRef::Str("abc")));
        batch.finish(&mut regs, &slots);
        assert!(matches!(regs[0], ValueRef::I64(n) if n == last + 1));
        assert_eq!((batch.len, batch.used), (0, 0));
    }
}
