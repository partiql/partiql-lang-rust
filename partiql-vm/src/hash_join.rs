//! Hash joins: what an `EXISTS` or `IN` with an equality between its subquery and the query around it
//! keeps, so that the subquery runs a few times rather than once per outer row.
//!
//! A join first keeps the inner side's keys in its [`KeyTable`], and looks each outer row's key up.
//! Once they pass the join's share of the memory limit, a [`RowBatch`] keeps outer rows instead: the
//! table holds the batch's keys, one run of the inner side marks those it has, and the batch gives
//! its rows back in order. `plan::join_run` runs both.
//!
//! A key is the `eqg` key of a value. Two values that are `=` always have the same one, and a hit is
//! compared again with `=`. NULL, MISSING and NaN equal nothing, so they are never kept.
//!
//! `x IN (SELECT VALUE v ... WHERE k = outer.k)` is true if a row with the key has `v = x`. Otherwise it
//! is NULL if there is such a row and `x` or some `v` is NULL or MISSING, and else false. So its keys are
//! lists: `[k]` for each row, and `[k, v]`, or `[k, NULL]` for a `v` that is NULL or MISSING. A subquery
//! that reads nothing of the outer row has no `k`: `[]`, `[v]` and `[NULL]`.

use crate::arena::{Arena, ArenaMark, SlotId};
use crate::compare::{self, EqgHasher};
use crate::error::{EngineError, Result};
use crate::graph_match::Routine;
use crate::plan::copy_static;
use crate::row_join::RowJoinSite;
use crate::value::{GraphHandle, TupleField, TupleRef, ValueRef};
use rustc_hash::FxHashMap;
use std::collections::hash_map::Entry;
use std::mem;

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

/// How many rows of its kept side the join of a FROM clause reads ahead before it keeps the other side. If
/// there are no more, it stays a nested loop, as keeping rows takes longer than comparing them a few times.
const ROWS_AHEAD: usize = 4;

/// `IN` compares a value with up to this many others one by one, which takes less time than looking it up.
const FEW_VALUES: usize = 10;

/// The value of a subquery with no row, and of one with a row, for `EXISTS`.
pub(crate) const NO_ROW: ValueRef<'static> = ValueRef::Bag(&[]);
const A_ROW: ValueRef<'static> = ValueRef::Bag(&[ValueRef::Bool(true)]);

/// The most an allocation of an arena is padded for alignment.
const PADDING: usize = align_of::<ValueRef<'static>>();

/// The hash joins of a program, and the batches of outer rows they read, by the index their
/// instructions hold.
#[derive(Debug, Clone, Default)]
pub(crate) struct JoinCode {
    pub(crate) joins: Vec<JoinSite>,
    pub(crate) batches: Vec<BatchSite>,
    pub(crate) row_joins: Vec<RowJoinSite>,
    /// The passes over a source that evaluate conditions for `row_joins` of the sources before it.
    pub(crate) source_checks: Vec<u32>,
}

/// Values that a join compares with `=`: one of the outer row, evaluated by `outer`, and one of the
/// inner row, in register `inner`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Sides {
    pub(crate) outer: Routine,
    pub(crate) inner: SlotId,
}

/// One join: the subquery of an `EXISTS` or an `IN`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct JoinSite {
    /// Where the subquery starts, the register it returns through, and the one its rows go to.
    pub(crate) entry: u32,
    pub(crate) ret: SlotId,
    pub(crate) dst: SlotId,
    /// Set once the subquery has run, if it reads nothing of the queries around it: it runs once.
    pub(crate) once: Option<SlotId>,
    /// A `GraphYield`, for the subquery to return to when the join runs it.
    pub(crate) stop: u32,
    /// The equality of the subquery's WHERE.
    pub(crate) key: Option<Sides>,
    /// The two sides of the `IN`.
    pub(crate) member: Option<Sides>,
    /// The batch the outer rows come from.
    pub(crate) batch: u16,
    /// The inner side is the same each time the outer query starts.
    pub(crate) lasting: bool,
    /// The first outer row fills the table. The subquery reads all its rows for that row too: it has no key, or
    /// reads a graph match.
    pub(crate) at_once: bool,
}

/// The outer rows of some joins.
#[derive(Debug, Clone)]
pub(crate) struct BatchSite {
    /// The routine that gives the rows, each ended by a `BatchYield`, and all by a `BatchEnd`.
    pub(crate) entry: u32,
    /// The registers a row is in.
    pub(crate) regs: Vec<SlotId>,
    pub(crate) joins: Vec<u16>,
    /// The join of a FROM clause that they are for.
    pub(crate) row_join: Option<u16>,
}

/// Where a join is, since its outer query last started, or since the first start if it is `lasting`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum State {
    /// No outer row has asked. The first one runs the subquery itself, as it is often the only one, unless the
    /// table is filled [at once](JoinSite::at_once).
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

impl State {
    /// The join stays in this state until it starts again.
    pub(crate) fn is_last(self) -> bool {
        matches!(self, State::Table | State::PerRow)
    }
}

/// What a running subquery does with the inner keys.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Use {
    /// Nothing: it gives its rows.
    #[default]
    Rows,
    /// Puts them in the table.
    Build,
    /// Puts them in the table, and gives its rows: for the join of a FROM clause.
    Fill,
    /// Marks the keys of the table that they equal.
    Mark,
}

/// What an outer row asks a join.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) enum Question<K> {
    /// Which of these keys the inner side has.
    Keys(K),
    /// Nothing: its key equals no inner key.
    Never,
    /// It can't be told, as evaluating it failed: the subquery runs for the row.
    #[default]
    Unknown,
}

/// The keys that decide an outer row's answer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Keys<K> {
    first: K,
    /// Decides if the inner side does not have `first`.
    second: Option<K>,
}

/// The values of an outer row that a join reads.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OuterRow<'a> {
    pub(crate) key: Option<ValueRef<'a>>,
    pub(crate) member: Option<ValueRef<'a>>,
}

impl<'a> OuterRow<'a> {
    /// The keys it looks for, given to `look_up`.
    fn keys<K>(self, mut look_up: impl FnMut(ValueRef<'_>) -> Result<K>) -> Result<Keys<K>> {
        let Some(member) = self.member else {
            return Ok(Keys {
                first: look_up(self.key.unwrap_or(ValueRef::Null))?,
                second: None,
            });
        };
        let mut with = |value| {
            look_up(ValueRef::List(row_key(
                &mut [ValueRef::Null; 2],
                self.key,
                value,
            )))
        };
        Ok(match member {
            // Any row makes the answer NULL
            ValueRef::Null | ValueRef::Missing => Keys {
                first: with(None)?,
                second: None,
            },
            member if equals_nothing(&member) => Keys {
                first: with(Some(ValueRef::Null))?,
                second: None,
            },
            member => Keys {
                first: with(Some(member))?,
                second: Some(with(Some(ValueRef::Null))?),
            },
        })
    }
}

/// The key of the rows of an `IN` with the key `key`, or of those with the value `value` too, in `parts`.
fn row_key<'p, 'a>(
    parts: &'p mut [ValueRef<'a>; 2],
    key: Option<ValueRef<'a>>,
    value: Option<ValueRef<'a>>,
) -> &'p [ValueRef<'a>] {
    let mut len = 0;
    for part in [key, value].into_iter().flatten() {
        parts[len] = part;
        len += 1;
    }
    &parts[..len]
}

/// One join's state.
#[derive(Debug, Default)]
pub(crate) struct HashJoin {
    pub(crate) state: State,
    pub(crate) running: Use,
    /// The table had no room for an inner key.
    pub(crate) full: bool,
    pub(crate) table: KeyTable,
    /// What the rows of the batch ask, from row `first` on: keys by their position in the table.
    pub(crate) rows: Vec<Question<Keys<u32>>>,
    pub(crate) first: usize,
    /// The values of the inner side, if they are few and the same for each outer row: the table is then
    /// not read.
    few: Option<ValueRef<'static>>,
    /// One of `rows` is [`Question::Never`].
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
            self.forget_keys();
        }
    }

    pub(crate) fn forget_keys(&mut self) {
        self.few = None;
        self.table.clear();
    }

    /// Forget the batch's rows, which are replaced.
    pub(crate) fn forget_rows(&mut self) {
        self.rows.clear();
        self.first = 0;
    }

    /// What row `row` of the batch asks, if its keys are in the table.
    pub(crate) fn row(&self, row: usize) -> Option<Question<Keys<u32>>> {
        self.rows.get(row.checked_sub(self.first)?).copied()
    }

    /// The table has every inner key.
    pub(crate) fn filled(&mut self, site: &JoinSite) {
        self.state = State::Table;
        // One more key says that there is a row
        if site.key.is_none() && self.table.keys.len() <= FEW_VALUES + 1 {
            let values = self.table.keys.iter().filter_map(|entry| match entry.key {
                ValueRef::List([value]) => Some(*value),
                _ => None,
            });
            let mut values: Vec<_> = values.collect();
            // Each row has a value that equals nothing
            if values.is_empty() && !self.table.keys.is_empty() {
                values.push(ValueRef::F64(f64::NAN));
            }
            self.few = Some(copy_static(ValueRef::Bag(&values), &self.table.arena));
        }
    }

    /// The values to compare with those of every outer row.
    pub(crate) fn few(&self) -> Option<ValueRef<'static>> {
        self.few
    }

    /// The answer for an outer row, from a table with every inner key.
    pub(crate) fn find(
        &self,
        site: &JoinSite,
        row: OuterRow<'_>,
        scratch: &Arena,
    ) -> Result<ValueRef<'static>> {
        let Keys { first, second } = row.keys(|key| self.table.find(key, scratch))?;
        Ok(self.answer(site, first.or(second.flatten())))
    }

    /// The answer for a row of the batch.
    pub(crate) fn marked(&self, site: &JoinSite, keys: Keys<u32>) -> ValueRef<'static> {
        let mut keys = std::iter::once(keys.first).chain(keys.second);
        self.answer(site, keys.find(|&at| self.table.is_marked(at)))
    }

    /// The bag for `IN` or `EXISTS` to read, given the key that decides.
    fn answer(&self, site: &JoinSite, at: Option<u32>) -> ValueRef<'static> {
        let Some(at) = at else { return NO_ROW };
        match self.table.keys[at as usize].key {
            ValueRef::List(parts) if site.member.is_some() => {
                match &parts[usize::from(site.key.is_some())..] {
                    [] => A_ROW,
                    value => ValueRef::Bag(value),
                }
            }
            _ => A_ROW,
        }
    }

    /// Put the keys that a row of the batch asks for in the table, or give `None` if they don't fit.
    pub(crate) fn keep(
        &mut self,
        row: OuterRow<'_>,
        room: usize,
        scratch: &Arena,
    ) -> Result<Option<Keys<u32>>> {
        let table = &mut self.table;
        // `is_skipped` looks for it
        if row.key.is_some() && row.member.is_some() {
            let mut parts = [ValueRef::Null; 2];
            let key = ValueRef::List(row_key(&mut parts, row.key, None));
            if table.insert(key, room, scratch)?.is_none() {
                return Ok(None);
            }
        }
        let Keys { first, second } = row.keys(|key| table.insert(key, room, scratch))?;
        Ok(match (first, second) {
            (Some(first), None) => Some(Keys {
                first,
                second: None,
            }),
            (Some(first), Some(Some(second))) => Some(Keys {
                first,
                second: Some(second),
            }),
            _ => None,
        })
    }

    /// Whether the WHERE of every row of the batch is false at `key`, in a run that marks keys, so the
    /// conditions after it are not evaluated. A NULL or MISSING key, of either side, is no reason: the WHERE
    /// goes on after it, and may fail. So may it at a key that is marked already.
    pub(crate) fn is_skipped(
        &self,
        site: &JoinSite,
        key: ValueRef<'_>,
        scratch: &Arena,
    ) -> Result<bool> {
        if self.running != Use::Mark || self.has_never || is_absent(&key) {
            return Ok(false);
        }
        let at = match site.member {
            Some(_) => self.table.find(ValueRef::List(&[key]), scratch),
            None => self.table.find(key, scratch),
        };
        Ok(at?.is_none())
    }

    /// Give the table the keys of the inner row in `regs`.
    pub(crate) fn inner_row(
        &mut self,
        site: &JoinSite,
        regs: &[ValueRef<'_>],
        room: usize,
        scratch: &Arena,
    ) -> Result<()> {
        // Its key is an `eqg` key already
        let key = site.key.map(|sides| regs[sides.inner as usize]);
        if key.is_some_and(|key| equals_nothing(&key)) {
            return Ok(());
        }
        let Some(member) = site.member else {
            return self.inner_key(key.unwrap_or(ValueRef::Null), room, scratch);
        };
        let mut parts = [ValueRef::Null; 2];
        self.inner_key(
            ValueRef::List(row_key(&mut parts, key, None)),
            room,
            scratch,
        )?;
        let value = match compare::eqg_key(regs[member.inner as usize], scratch)? {
            ValueRef::Missing => ValueRef::Null,
            value => value,
        };
        if self.full || !matches!(value, ValueRef::Null) && equals_nothing(&value) {
            return Ok(());
        }
        let key = ValueRef::List(row_key(&mut parts, key, Some(value)));
        self.inner_key(key, room, scratch)
    }

    fn inner_key(&mut self, key: ValueRef<'_>, room: usize, scratch: &Arena) -> Result<()> {
        match self.running {
            Use::Build => self.full = self.table.insert(key, room, scratch)?.is_none(),
            Use::Mark => self.table.mark(key, scratch)?,
            Use::Rows | Use::Fill => {}
        }
        Ok(())
    }
}

/// Whether `key` is `=` to no value.
pub(crate) fn equals_nothing(key: &ValueRef<'_>) -> bool {
    is_absent(key) || is_nan(key)
}

pub(crate) fn is_absent(key: &ValueRef<'_>) -> bool {
    matches!(key, ValueRef::Null | ValueRef::Missing)
}

pub(crate) fn is_nan(key: &ValueRef<'_>) -> bool {
    matches!(key, ValueRef::F64(n) if n.is_nan())
}

/// Distinct keys, each with a mark.
#[derive(Debug, Default)]
pub(crate) struct KeyTable {
    /// Holds what the keys point to.
    arena: Arena,
    hasher: EqgHasher,
    /// The last key added with each hash.
    last: FxHashMap<u64, u32>,
    keys: Vec<Kept>,
    /// The bytes the keys use.
    used: usize,
}

#[derive(Debug)]
struct Kept {
    /// A value in the table's arena.
    key: ValueRef<'static>,
    /// The key added before it with the same hash.
    previous: Option<u32>,
    marked: bool,
}

/// The position of `key` among those with its hash, from the one at `next` on.
fn find_from(
    keys: &[Kept],
    mut next: Option<u32>,
    key: ValueRef<'_>,
    scratch: &Arena,
) -> Result<Option<u32>> {
    while let Some(at) = next {
        let kept = &keys[at as usize];
        if let ValueRef::Bool(true) = compare::eq(kept.key, key, scratch)? {
            return Ok(Some(at));
        }
        next = kept.previous;
    }
    Ok(None)
}

impl KeyTable {
    pub(crate) fn clear(&mut self) {
        self.keys.clear();
        self.last.clear();
        self.arena.reset();
        self.used = 0;
    }

    pub(crate) fn used(&self) -> usize {
        self.used
    }

    /// Add `key`, unless the table has it. Gives its position, or `None` if the table would then use
    /// more than `room` bytes. The first key always has room.
    pub(crate) fn insert(
        &mut self,
        key: ValueRef<'_>,
        room: usize,
        scratch: &Arena,
    ) -> Result<Option<u32>> {
        let last = self.last.entry(self.hasher.hash(&key));
        let previous = match &last {
            Entry::Occupied(last) => Some(*last.get()),
            Entry::Vacant(_) => None,
        };
        if let Some(at) = find_from(&self.keys, previous, key, scratch)? {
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
        last.insert_entry(at);
        self.keys.push(Kept {
            key: copy_static(key, &self.arena),
            previous,
            marked: false,
        });
        Ok(Some(at))
    }

    /// The position of `key`.
    pub(crate) fn find(&self, key: ValueRef<'_>, scratch: &Arena) -> Result<Option<u32>> {
        let last = self.last.get(&self.hasher.hash(&key)).copied();
        find_from(&self.keys, last, key, scratch)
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

/// Rows, each the values of some registers.
#[derive(Debug, Default)]
pub(crate) struct Rows {
    /// Holds what the values point to.
    arena: Arena,
    /// The values of the rows, one after the other.
    values: Vec<ValueRef<'static>>,
    len: usize,
    used: usize,
}

impl Rows {
    pub(crate) fn clear(&mut self) {
        self.values.clear();
        self.arena.reset();
        self.len = 0;
        self.used = 0;
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn used(&self) -> usize {
        self.used
    }

    /// Add the row in the registers, unless the rows would then use more than `room` bytes. The first row
    /// always has room.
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
        if self.len > 0 && used > room {
            return false;
        }
        self.used = used;
        self.len += 1;
        self.values
            .extend(values().map(|value| copy_static(value, &self.arena)));
        true
    }

    /// Put row `row` in the registers.
    pub(crate) fn load(&self, row: usize, regs: &mut [ValueRef<'static>], slots: &[SlotId]) {
        let values = &self.values[row * slots.len()..];
        for (&slot, &value) in slots.iter().zip(values) {
            regs[slot as usize] = value;
        }
    }
}

/// The outer rows of some joins, read ahead once a join needs it.
#[derive(Debug)]
pub(crate) struct RowBatch {
    /// Where the input goes on.
    pub(crate) ip: usize,
    /// Set to where the `BatchNext` is once no join can need rows kept any more: it then jumps to the
    /// input, which jumps back behind it for each row.
    pub(crate) head: Option<usize>,
    /// The input has given its last row.
    pub(crate) ended: bool,
    /// The error that ended the input, raised after the rows before it.
    pub(crate) error: Option<EngineError>,
    /// The input's last row is in the registers, but not yet in the batch.
    pub(crate) pending: bool,
    /// The first rows were read ahead, to see whether there are more than a few.
    looked_ahead: bool,
    /// The registers as the input left them, while the batch gives its rows.
    left: Vec<ValueRef<'static>>,
    /// Where the scratch bank was then.
    pub(crate) scratch: ArenaMark,
    rows: Rows,
    /// The next row to give.
    pub(crate) next: usize,
    most: usize,
}

impl Default for RowBatch {
    fn default() -> Self {
        RowBatch {
            ip: 0,
            head: None,
            ended: false,
            error: None,
            pending: false,
            looked_ahead: false,
            left: vec![],
            scratch: ArenaMark::default(),
            rows: Rows::default(),
            next: 0,
            most: FIRST_BATCH_ROWS,
        }
    }
}

impl RowBatch {
    /// Start the input again, at `ip`.
    pub(crate) fn restart(&mut self, ip: usize) {
        self.drop_rows();
        self.ip = ip;
        self.head = None;
        self.ended = false;
        self.error = None;
        self.pending = false;
        self.looked_ahead = false;
        self.most = FIRST_BATCH_ROWS;
    }

    /// Where the input goes on, if it is to run in the same dispatch loop as the rest of the query.
    pub(crate) fn passing(&self) -> Option<usize> {
        (self.head.is_some() && !self.ended).then_some(self.ip)
    }

    /// The next batch is a few rows, unless one was before.
    pub(crate) fn look_ahead(&mut self) -> bool {
        self.most = match self.looked_ahead {
            true => self.most,
            false => ROWS_AHEAD,
        };
        !mem::replace(&mut self.looked_ahead, true)
    }

    /// The rows of the first batch are the input's last.
    pub(crate) fn has_few(&self) -> bool {
        self.ended || self.error.is_some()
    }

    fn drop_rows(&mut self) {
        self.rows.clear();
        self.next = 0;
    }

    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    /// The row being given, or 0 when the rows pass through without being kept.
    pub(crate) fn row(&self) -> usize {
        self.next.saturating_sub(1)
    }

    /// Drop the rows, which have all been given, and put the registers back as the input left them.
    pub(crate) fn finish(&mut self, regs: &mut [ValueRef<'static>], slots: &[SlotId]) {
        if self.len() > 0 {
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
        self.len() < self.most && self.rows.push(regs, slots, room)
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
        let more = self.most.saturating_mul(BATCH_GROWTH);
        self.most = more.max(FIRST_BATCH_ROWS);
    }

    /// Put row `row` in the registers.
    pub(crate) fn load(&self, row: usize, regs: &mut [ValueRef<'static>], slots: &[SlotId]) {
        self.rows.load(row, regs, slots);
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
        assert!(batch.rows.used <= ROOM);
        assert!(batch.rows.values.capacity() * size_of::<ValueRef<'static>>() <= SLACK * ROOM);
        let last = batch.len() as i64 - 1;
        assert!(last > 100, "{last}");
        batch.filled(&regs, &slots, ArenaMark::default());

        batch.load(batch.len() - 1, &mut regs, &slots);
        assert!(matches!(regs[0], ValueRef::I64(n) if n == last));
        assert!(matches!(regs[2], ValueRef::Str("abc")));
        batch.finish(&mut regs, &slots);
        assert!(matches!(regs[0], ValueRef::I64(n) if n == last + 1));
        assert_eq!((batch.len(), batch.rows.used), (0, 0));
    }
}
