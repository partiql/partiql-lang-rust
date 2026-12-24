//! One path call: the steps, filters, predicates and operators of §9.46, a port of `JsonPathEvaluator.Run`
//! (`JsonPathEvaluator.kt:168-451`).
//!
//! The evaluator walks an accessor chain, and a left-deep chain of binary operators, with a loop that
//! finds each link again from the head. It recurses only into a nested wff, such as a subscript, a filter's predicate or the right operand
//! of an operator, and into a chain longer than [`CHAIN`]. So its stack depth grows with the path's nesting, which
//! the reader bounds by [`MAX_NESTING`](crate::path::MAX_NESTING), not with its length.

use std::collections::HashMap;
use std::mem;

use partiql_json_item::{JsonKind, JsonScalar, JsonView};

use super::cmp::{self, Val};
use super::item::{Computed, Datetime, Item, Tag, ITEM_BYTES, KEY_VALUE_NAMES};
use super::tape::{self, Container, Fast};
use super::{var_slot, EvalError, PassingValue, PathLimits, PathScratch, PathStatus, SqlState};
use crate::error::JsonLimit;
use crate::num::{Dec, Meter, Num};
use crate::path::ir::{
    BinaryOp, JsonPath, PathExpr, PathMode, PathPredicate, StartsWithInitial, Subscript, UnaryOp,
};

pub(super) type R<T> = Result<T, EvalError>;
pub(super) type Buf = Vec<Item>;
type Ranges = Vec<(i64, i64)>;

/// The links of an accessor or operator chain the evaluator walks in one loop. A longer chain recurses once per
/// this many links.
const CHAIN: usize = 32;

/// The most bytes the pools keep between calls, over all their buffers. A buffer that doesn't fit is dropped, so one
/// large call doesn't keep its memory for every later call. With [`ARENA_KEEP_ENTRIES`], a scratch at rest holds
/// less than 1 MiB.
const POOL_KEEP_BYTES: usize = 1 << 19;

/// An arena or id map with a larger capacity than this, in entries, is dropped instead of kept.
const ARENA_KEEP_ENTRIES: usize = 1 << 12;

/// The bytes of one subscript range.
const RANGE_BYTES: usize = mem::size_of::<(i64, i64)>();

/// A string comparison or scan costs one step per this many bytes it reads.
pub(super) const BYTES_PER_STEP: usize = 64;

/// The fewest bytes of text a step of a member scan takes, for [`member_steps_bound`].
const MEMBER_BYTES_PER_STEP: usize = 4;

/// At least the steps that `keys` member steps, such as `$.a.b`, take over a text of `text_len` bytes. Keep it in step
/// with the charges in `Run::member_into`.
///
/// Each key takes 1 step, and this counts 2. A member examined takes 1 step and at least 5 bytes of text. Comparing
/// its key takes 1 step for each [`BYTES_PER_STEP`] bytes of the key, which are in the text too.
pub(crate) fn member_steps_bound(text_len: usize, keys: usize) -> usize {
    const { assert!(MEMBER_BYTES_PER_STEP <= 5 && MEMBER_BYTES_PER_STEP <= BYTES_PER_STEP) };
    (text_len / MEMBER_BYTES_PER_STEP).saturating_add(keys.saturating_mul(2))
}

/// The bytes an arena entry takes in the arena's buffer.
const COMPUTED_BYTES: usize = mem::size_of::<Computed>();

/// The bytes one entry of the `.keyvalue()` id map takes: a key, an id and a control byte. It is a lower bound. The
/// map keeps up to twice as many buckets as its capacity reports.
const ID_ENTRY_BYTES: usize = mem::size_of::<(usize, i32)>() + 1;

/// The tapes the items of one call point into: the context item, the path's literals, and the `PASSING` items.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Roots<'a> {
    input: &'a [u8],
    literals: &'a [u8],
    vars: &'a [PassingValue<'a>],
}

impl<'a> Roots<'a> {
    pub(crate) fn new(
        input: &'a [u8],
        literals: &'a [u8],
        vars: &'a [PassingValue<'a>],
    ) -> R<Roots<'a>> {
        // An item holds a 16-bit slot and 32-bit offsets.
        if u16::try_from(vars.len().saturating_add(2)).is_err() {
            return Err(EvalError::not_supported(
                "more than 65,533 PASSING arguments in one SQL/JSON path",
            ));
        }
        let fits = |b: &[u8]| u32::try_from(b.len()).is_ok();
        let vars_fit = vars.iter().all(|v| match v {
            PassingValue::Json(j) => fits(j.as_bytes()),
            PassingValue::Empty => true,
        });
        if !fits(input) || !fits(literals) || !vars_fit {
            return Err(EvalError::limit(
                JsonLimit::TapeSize,
                partiql_json_item::MAX_TAPE_BYTES as u64,
            ));
        }
        Ok(Roots {
            input,
            literals,
            vars,
        })
    }

    fn root(&self, slot: u16) -> Option<&'a [u8]> {
        match slot {
            0 => Some(self.input),
            1 => Some(self.literals),
            s => match self.vars.get(usize::from(s.checked_sub(2)?))? {
                PassingValue::Json(v) => Some(v.as_bytes()),
                PassingValue::Empty => None,
            },
        }
    }

    /// The node a view item names.
    pub(crate) fn view(&self, item: Item) -> Option<JsonView<'a>> {
        if item.tag() != Tag::View {
            return None;
        }
        let root = self.root(item.slot())?;
        let (offset, len) = item.span();
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(usize::try_from(len).ok()?)?;
        // The node was cut out of a valid tape, so it is a valid node itself.
        Some(JsonView::from_trusted(root.get(start..end)?))
    }

    /// The UTF-8 bytes of a key item.
    pub(crate) fn key_bytes(&self, item: Item) -> Option<&'a [u8]> {
        if item.tag() != Tag::Key {
            return None;
        }
        let root = self.root(item.slot())?;
        let (offset, len) = item.span();
        let start = usize::try_from(offset).ok()?;
        root.get(start..start.checked_add(usize::try_from(len).ok()?)?)
    }

    /// The item for `node`, a node of the tape in `slot`.
    fn item(&self, slot: u16, node: JsonView<'_>) -> R<Item> {
        let root = self
            .root(slot)
            .ok_or_else(|| EvalError::internal("a view of a tape that isn't bound"))?;
        let bytes = node.as_bytes();
        let offset = (bytes.as_ptr() as usize)
            .checked_sub(root.as_ptr() as usize)
            .filter(|o| o.saturating_add(bytes.len()) <= root.len())
            .ok_or_else(|| EvalError::internal("a node outside its tape"))?;
        // `Roots::new` checked that every tape's length fits a `u32`.
        match (u32::try_from(offset), u32::try_from(bytes.len())) {
            (Ok(o), Ok(l)) => Ok(Item::view(slot, o, l)),
            _ => Err(EvalError::internal("a node outside its tape")),
        }
    }
}

/// Three-valued logic (GR 12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Truth {
    True,
    False,
    Unknown,
}

/// What a predicate's operand saved, to restore when the operand raises a status.
struct Saved {
    live_bytes: usize,
    arena_len: usize,
    arena_bytes: usize,
}

pub(crate) struct Run<'a, 'm> {
    pub(super) roots: Roots<'a>,
    pub(super) strict: bool,
    pub(super) sx: &'m mut PathScratch,
    pub(super) limits: PathLimits,
    steps: u64,
    /// The next `.keyvalue()` id. It only goes up, so an arena entry reused after a mark never gets a stale id.
    pub(super) next_id: i32,
    /// `@`, the current item of the innermost filter.
    current: Option<Item>,
    /// `last`, the last index of the innermost array accessor.
    last: Option<i64>,
}

impl<'a, 'm> Run<'a, 'm> {
    /// Runs `path` and leaves its result in `scratch`. Returns the steps the call used.
    pub(crate) fn start(
        path: &'a JsonPath,
        roots: Roots<'a>,
        scratch: &'m mut PathScratch,
        limits: &PathLimits,
    ) -> R<u64> {
        scratch.reset();
        let mut run = Run {
            roots,
            strict: matches!(path.mode(), PathMode::Strict),
            sx: scratch,
            limits: *limits,
            steps: 0,
            next_id: 0,
            current: None,
            last: None,
        };
        let out = run.eval(path.root())?;
        run.sx.result = out;
        Ok(run.steps)
    }

    // ---- budget, buffers and arena ----

    pub(super) fn tick(&mut self, n: u64) -> R<()> {
        self.steps = self.steps.saturating_add(n);
        self.within_budget(0)
    }

    /// Fails when the steps charged so far and `more` pass the budget.
    fn within_budget(&self, more: u64) -> R<()> {
        if self.steps.saturating_add(more) > self.limits.max_steps() {
            return Err(EvalError::limit(
                JsonLimit::PathSteps,
                self.limits.max_steps(),
            ));
        }
        Ok(())
    }

    pub(super) fn tick_bytes(&mut self, bytes: usize) -> R<()> {
        self.tick(u64::try_from(bytes / BYTES_PER_STEP).unwrap_or(u64::MAX))
    }

    pub(super) fn charge(&mut self, meter: Meter) -> R<()> {
        self.tick(meter.steps())
    }

    fn take(&mut self) -> Buf {
        let b = self.sx.pool.pop().unwrap_or_default();
        self.reused(b.capacity().saturating_mul(ITEM_BYTES));
        b
    }

    /// Moves `bytes` from the pools to the live buffers.
    fn reused(&mut self, bytes: usize) {
        self.sx.pool_bytes = self.sx.pool_bytes.saturating_sub(bytes);
        self.sx.live_bytes = self.sx.live_bytes.saturating_add(bytes);
    }

    fn give(&mut self, b: Buf) {
        self.sx.live_bytes = self
            .sx
            .live_bytes
            .saturating_sub(b.capacity().saturating_mul(ITEM_BYTES));
        self.sx.recycle(b);
    }

    fn bytes_limit(&self) -> EvalError {
        EvalError::limit(
            JsonLimit::PathSequenceBytes,
            self.limits.max_sequence_bytes() as u64,
        )
    }

    /// Grows `buf` to hold `additional` more items: to exactly that size when `exact` and `buf` is empty, else at
    /// least doubling.
    fn grow<T>(&mut self, buf: &mut Vec<T>, additional: usize, exact: bool, size: usize) -> R<()> {
        let old = buf.capacity();
        let need = buf
            .len()
            .checked_add(additional)
            .ok_or_else(|| self.bytes_limit())?;
        if need <= old {
            return Ok(());
        }
        // Exact only for the first reservation: growing exactly by each step's size would copy the buffer once
        // per step.
        let target = if exact && buf.is_empty() {
            need
        } else {
            need.max(old.saturating_mul(2)).max(4)
        };
        let delta = target.saturating_sub(old).saturating_mul(size);
        if self.sx.live_bytes.saturating_add(delta) > self.limits.max_sequence_bytes() {
            return Err(self.bytes_limit());
        }
        buf.try_reserve_exact(target.saturating_sub(buf.len()))
            .map_err(|_| self.bytes_limit())?;
        let grown = buf.capacity().saturating_sub(old).saturating_mul(size);
        self.sx.live_bytes = self.sx.live_bytes.saturating_add(grown);
        Ok(())
    }

    /// Reserves room for `n` more items, capped at the sequence limit so the limit fires before the byte cap.
    pub(super) fn reserve(&mut self, buf: &mut Buf, n: usize) -> R<()> {
        let room = self
            .limits
            .max_sequence_length()
            .saturating_sub(buf.len())
            .saturating_add(1);
        self.grow(buf, n.min(room), true, ITEM_BYTES)
    }

    /// Adds `item` to a step's result, which may hold at most the sequence limit, and charges a step
    /// (`JsonPathEvaluator.kt:185-193`).
    pub(super) fn add(&mut self, buf: &mut Buf, item: Item) -> R<()> {
        if buf.len() >= self.limits.max_sequence_length() {
            return Err(EvalError::limit(
                JsonLimit::PathSequenceLength,
                self.limits.max_sequence_length() as u64,
            ));
        }
        self.tick(1)?;
        self.push(buf, item)
    }

    /// Adds `item` without a charge, where PLK builds a list without `add`.
    pub(super) fn push(&mut self, buf: &mut Buf, item: Item) -> R<()> {
        if buf.len() == buf.capacity() {
            self.grow(buf, 1, false, ITEM_BYTES)?;
        }
        buf.push(item);
        Ok(())
    }

    fn one(&mut self, item: Item) -> R<Buf> {
        let mut b = self.take();
        self.push(&mut b, item)?;
        Ok(b)
    }

    /// Runs `f` over `input` into a new buffer. Both buffers go back to the pool on an error too, so a status that
    /// a predicate turns into Unknown costs no allocation on a warm scratch.
    pub(super) fn with_out(
        &mut self,
        input: Buf,
        f: impl FnOnce(&mut Self, &[Item], &mut Buf) -> R<()>,
    ) -> R<Buf> {
        let mut out = self.take();
        let r = f(self, &input, &mut out);
        self.finish(input, out, r)
    }

    fn save(&self) -> Saved {
        Saved {
            live_bytes: self.sx.live_bytes,
            arena_len: self.sx.arena.len(),
            arena_bytes: self.sx.arena_bytes,
        }
    }

    /// Frees what a failed operand held: its buffers were given back to the pool, and nothing alive points into the
    /// arena past the mark.
    fn restore(&mut self, s: Saved) {
        self.sx.live_bytes = s.live_bytes;
        self.truncate_arena(s.arena_len, s.arena_bytes);
    }

    fn truncate_arena(&mut self, len: usize, bytes: usize) {
        self.sx.arena.truncate(len);
        self.sx.arena_bytes = bytes;
    }

    /// The item of a computed number: inline for INTEGER, BIGINT and DOUBLE, else an arena entry.
    pub(super) fn num_item(&mut self, n: Num) -> R<Item> {
        Ok(match n {
            Num::Int(v) => Item::int(v),
            Num::BigInt(v) => Item::bigint(v),
            Num::Double(v) => Item::double(v),
            Num::Dec(d) => self.computed(Computed::Dec(d))?,
        })
    }

    pub(super) fn arena_limit(&self) -> EvalError {
        EvalError::limit(
            JsonLimit::PathArenaBytes,
            self.limits.max_arena_bytes() as u64,
        )
    }

    /// Checks that the arena, with `capacity` entries and `heap` bytes outside them, and the id map, with
    /// `ids` entries of capacity, fit the arena cap.
    pub(super) fn check_arena(&self, capacity: usize, heap: usize, ids: usize) -> R<()> {
        let total = capacity
            .saturating_mul(COMPUTED_BYTES)
            .saturating_add(heap)
            .saturating_add(ids.saturating_mul(ID_ENTRY_BYTES));
        if total > self.limits.max_arena_bytes() {
            return Err(self.arena_limit());
        }
        Ok(())
    }

    /// Adds `c` to the arena and returns its item. The arena counts its buffer by capacity, the bytes its entries
    /// hold outside it, and the id map, against [`PathLimits::max_arena_bytes`].
    pub(super) fn computed(&mut self, c: Computed) -> R<Item> {
        let heap = self.sx.arena_bytes.saturating_add(c.heap_bytes());
        let mut capacity = self.sx.arena.capacity();
        if self.sx.arena.len() == capacity {
            capacity = capacity.saturating_mul(2).max(4);
        }
        self.check_arena(capacity, heap, self.sx.ids.capacity())?;
        let index = u32::try_from(self.sx.arena.len()).map_err(|_| self.arena_limit())?;
        if self.sx.arena.len() == self.sx.arena.capacity() {
            let more = capacity.saturating_sub(self.sx.arena.len());
            if self.sx.arena.try_reserve_exact(more).is_err() {
                return Err(self.arena_limit());
            }
        }
        self.sx.arena.push(c);
        self.sx.arena_bytes = heap;
        Ok(Item::computed(index))
    }

    /// The arena entry a computed item names.
    pub(super) fn entry(&self, item: Item) -> R<&Computed> {
        item.arena_index()
            .and_then(|i| self.sx.arena.get(i))
            .ok_or_else(|| EvalError::internal("an arena index past the arena"))
    }

    /// The members of a `.keyvalue()` object, in order: `key`, `value` and `id`. `None` for any other item.
    pub(super) fn key_value_members(&self, item: Item) -> R<Option<[(u32, Item); 3]>> {
        if item.tag() != Tag::Computed {
            return Ok(None);
        }
        Ok(match self.entry(item)? {
            Computed::KeyValue { key, value, id, .. } => Some([
                (KEY_VALUE_NAMES[0], *key),
                (KEY_VALUE_NAMES[1], *value),
                (KEY_VALUE_NAMES[2], Item::int(*id)),
            ]),
            _ => None,
        })
    }

    // ---- reading items ----

    pub(super) fn view(&self, item: Item) -> Option<JsonView<'a>> {
        self.roots.view(item)
    }

    pub(super) fn is_array(&self, item: Item) -> bool {
        self.container(item).is_some_and(|c| !c.is_object())
    }

    /// The array or object a view item names.
    pub(super) fn container(&self, item: Item) -> Option<Container<'a>> {
        Container::new(self.view(item)?)
    }

    /// The item of a child of `parent`, a container item, at `span` in its node.
    pub(super) fn child(&self, parent: Item, span: (usize, usize)) -> R<Item> {
        let (offset, _) = parent.span();
        let start = u32::try_from(span.0)
            .ok()
            .and_then(|s| offset.checked_add(s));
        let len = span
            .1
            .checked_sub(span.0)
            .and_then(|l| u32::try_from(l).ok());
        match (start, len) {
            (Some(s), Some(l)) => Ok(Item::view(parent.slot(), s, l)),
            _ => Err(EvalError::internal("a child outside its container")),
        }
    }

    /// Element or member value `i` of `c`, the container `parent` names.
    fn child_at(&self, parent: Item, c: &Container<'a>, i: usize) -> R<Item> {
        let span = c
            .child(i)
            .ok_or_else(|| EvalError::internal("a child past its container"))?;
        self.child(parent, span)
    }

    /// The item read as a value, for a comparison, an operator or an item method.
    pub(super) fn val<'b>(&'b self, item: Item, meter: &mut Meter) -> R<Val<'b>>
    where
        'a: 'b,
    {
        Ok(match item.tag() {
            Tag::Int => Val::Num(Num::Int(item.as_i32())),
            Tag::BigInt => Val::Num(Num::BigInt(item.as_i64())),
            Tag::Double => Val::Num(Num::Double(item.as_f64())),
            Tag::Bool => Val::Bool(item.as_bool()),
            Tag::Name => Val::Str(
                item.as_name()
                    .ok_or_else(|| EvalError::internal("a name past the name table"))?
                    .as_bytes(),
            ),
            Tag::Key => Val::Str(
                self.roots
                    .key_bytes(item)
                    .ok_or_else(|| EvalError::internal("a key outside its tape"))?,
            ),
            Tag::Computed => match self.entry(item)? {
                Computed::Dec(d) => Val::Num(Num::Dec(d.clone())),
                Computed::Str(s) => Val::Str(s.as_bytes()),
                Computed::Datetime(d) => match *d {
                    Datetime::Date(d) => Val::Date(d),
                    Datetime::Time { time, .. } => Val::Time(time),
                    Datetime::TimeTz {
                        time,
                        offset_minutes,
                        ..
                    } => Val::TimeTz(time, offset_minutes),
                    Datetime::Timestamp { date, time, .. } => Val::Timestamp(date, time),
                    Datetime::TimestampTz {
                        date,
                        time,
                        offset_minutes,
                        ..
                    } => Val::TimestampTz(date, time, offset_minutes),
                },
                Computed::KeyValue { .. } => Val::Container,
            },
            Tag::View => {
                let v = self
                    .view(item)
                    .ok_or_else(|| EvalError::internal("a view of a tape that isn't bound"))?;
                if let Some(f) = tape::fast(v.as_bytes()) {
                    return Ok(match f {
                        Fast::Null => Val::Null,
                        Fast::Bool(b) => Val::Bool(b),
                        Fast::Int(i) => Val::Num(Num::Int(i)),
                        Fast::BigInt(i) => Val::Num(Num::BigInt(i)),
                        Fast::Double(d) => Val::Num(Num::Double(d)),
                        Fast::Dec(m, s, p) => Val::Num(Num::Dec(Dec::from_tape(m, s, p))),
                        Fast::Str(s) => Val::Str(s),
                        Fast::Container => Val::Container,
                    });
                }
                match v.kind() {
                    JsonKind::Null => Val::Null,
                    JsonKind::Array | JsonKind::Object => Val::Container,
                    JsonKind::Scalar => scalar_val(
                        v.scalar().ok_or_else(|| {
                            EvalError::internal("a scalar node that doesn't read")
                        })?,
                        meter,
                    )?,
                    _ => return Err(EvalError::not_supported("a kind of SQL/JSON item")),
                }
            }
        })
    }

    /// The number in an item, or `None` for any other item.
    pub(super) fn number(&self, item: Item, meter: &mut Meter) -> R<Option<Num>> {
        Ok(match self.val(item, meter)? {
            Val::Num(n) => Some(n),
            _ => None,
        })
    }

    // ---- expressions ----

    /// Evaluates `e`. An accessor chain is walked from its innermost base outward, in a loop.
    ///
    /// The evaluator recurses once per level of a subscript, a filter or an operand, up to the reader's
    /// MAX_NESTING levels. Each function on that path keeps few locals, and the rest of its work is in a helper
    /// that returns before the next level starts. A debug build gives every local its own stack slot, so the
    /// helpers are `inline(never)` there, which keeps a deep path well under a 512 KB thread stack. Optimized
    /// builds inline as the compiler chooses. For the same reason the links
    /// of a chain aren't kept in an array: link `i` is found again by walking `i` bases from `e`, which is at most
    /// CHAIN steps.
    fn eval(&mut self, e: &'a PathExpr) -> R<Buf> {
        let (links, inner) = chain_of(e);
        let mut seq = if base_of(inner).is_some() {
            // A chain longer than CHAIN: its inner part recurses.
            self.eval(inner)?
        } else {
            self.primary(inner)?
        };
        for i in (0..links).rev() {
            seq = self.step(nth_link(e, i), seq)?;
        }
        Ok(seq)
    }

    /// A wff that isn't a link of a chain.
    fn primary(&mut self, e: &'a PathExpr) -> R<Buf> {
        match e {
            PathExpr::Context => {
                let item = self
                    .roots
                    .item(0, JsonView::from_trusted(self.roots.input))?;
                self.one(item)
            }
            PathExpr::Current => {
                let item = self
                    .current
                    .ok_or_else(|| EvalError::internal("'@' outside a filter"))?;
                self.one(item)
            }
            PathExpr::Last => {
                let last = self
                    .last
                    .ok_or_else(|| EvalError::internal("'last' outside a subscript"))?;
                let item = match i32::try_from(last) {
                    Ok(v) => Item::int(v),
                    Err(_) => Item::bigint(last),
                };
                self.one(item)
            }
            PathExpr::Variable(slot) => match self.roots.vars.get(slot.index()) {
                Some(PassingValue::Json(v)) => {
                    let s =
                        var_slot(*slot).ok_or_else(|| EvalError::internal("a slot past 65,533"))?;
                    let item = self.roots.item(s, *v)?;
                    self.one(item)
                }
                Some(PassingValue::Empty) => Ok(self.take()),
                None => Err(EvalError::internal("a variable with no value")),
            },
            PathExpr::Literal(r) => {
                let lits = JsonView::from_trusted(self.roots.literals);
                let v = lits
                    .get(r.index())
                    .ok_or_else(|| EvalError::internal("a literal past the literal tape"))?;
                let item = self.roots.item(1, v)?;
                self.one(item)
            }
            PathExpr::Unary { op, operand } => self.unary(*op, operand),
            _ => Err(EvalError::internal("a chain link as a primary")),
        }
    }

    /// One link of a chain, applied to its base's sequence.
    fn step(&mut self, link: &'a PathExpr, seq: Buf) -> R<Buf> {
        match link {
            PathExpr::Member { key, .. } => self.member(seq, Some(key)),
            PathExpr::WildcardMember { .. } => self.member(seq, None),
            PathExpr::Elements { subscripts, .. } => self.elements(seq, Some(subscripts)),
            PathExpr::WildcardElements { .. } => self.elements(seq, None),
            PathExpr::Filter { predicate, .. } => self.filter(seq, predicate),
            PathExpr::Method { method, .. } => self.method(method, seq),
            PathExpr::Binary { op, right, .. } => self.binary(*op, seq, right),
            _ => Err(EvalError::internal("a primary as a chain link")),
        }
    }

    /// GR 8, Unwrap: each array is replaced by its elements, one level only. A sequence with no array is returned
    /// as it is, at no charge (`JsonPathEvaluator.kt:216-224`).
    pub(super) fn unwrap(&mut self, seq: Buf) -> R<Buf> {
        if !seq.iter().any(|i| self.is_array(*i)) {
            return Ok(seq);
        }
        let total = seq.iter().fold(0usize, |n, i| {
            n.saturating_add(self.container(*i).map_or(1, |c| c.len()))
        });
        self.with_out(seq, |s, seq, out| {
            s.reserve(out, total)?;
            for &item in seq {
                match s.container(item).filter(|c| !c.is_object()) {
                    Some(arr) => {
                        for i in 0..arr.len() {
                            let it = s.child_at(item, &arr, i)?;
                            s.add(out, it)?;
                        }
                    }
                    None => s.add(out, item)?,
                }
            }
            Ok(())
        })
    }

    /// GR 11g.ii.1 and 2: `.key` and `.*` (when `key` is `None`).
    fn member(&mut self, base: Buf, key: Option<&'a str>) -> R<Buf> {
        let items = if self.strict {
            base
        } else {
            self.unwrap(base)?
        };
        self.with_out(items, |s, items, out| s.member_into(items, key, out))
    }

    fn member_into(&mut self, items: &[Item], key: Option<&'a str>, out: &mut Buf) -> R<()> {
        for &item in items {
            self.tick(1)?;
            // Only a computed item can be a `.keyvalue()` object, so a view skips the arena lookup.
            if item.tag() == Tag::Computed {
                if let Some(members) = self.key_value_members(item)? {
                    self.key_value_member(members, key, out)?;
                    continue;
                }
            }
            let Some(obj) = self.container(item).filter(|c| c.is_object()) else {
                if !self.strict {
                    continue;
                }
                let kind = self.kind(item)?;
                return Err(match key {
                    None => {
                        PathStatus::on(SqlState::ObjectNotFound, "a member wildcard step", kind)
                    }
                    Some(_) => PathStatus::on(SqlState::MemberNotFound, "a member step", kind),
                }
                .into());
            };
            match key {
                None => {
                    self.reserve(out, obj.len())?;
                    for i in 0..obj.len() {
                        let it = self.child_at(item, &obj, i)?;
                        self.add(out, it)?;
                    }
                }
                Some(k) => {
                    // UA075: the first member with the key. Each member examined beyond the first costs a step,
                    // and each key compare one step per `BYTES_PER_STEP` bytes. The scan is charged when it
                    // ends: one scan reads at most one object, which the tape cap bounds. `member_steps_bound` must
                    // stay at or above these charges.
                    let found = obj.find(k.as_bytes());
                    self.tick(u64::try_from(found.examined.saturating_sub(1)).unwrap_or(u64::MAX))?;
                    let per_key = k.len() / BYTES_PER_STEP;
                    self.tick(
                        u64::try_from(found.same_length.saturating_mul(per_key))
                            .unwrap_or(u64::MAX),
                    )?;
                    match found.value {
                        Some(span) => {
                            let it = self.child(item, span)?;
                            self.add(out, it)?;
                        }
                        None if self.strict => {
                            return Err(PathStatus::new(
                                SqlState::MemberNotFound,
                                "an object has no member with the key",
                            )
                            .into())
                        }
                        None => {}
                    }
                }
            }
        }
        Ok(())
    }

    /// A member step on a `.keyvalue()` object, with the same charges as on a tape's object.
    fn key_value_member(
        &mut self,
        members: [(u32, Item); 3],
        key: Option<&'a str>,
        out: &mut Buf,
    ) -> R<()> {
        let Some(k) = key else {
            self.reserve(out, members.len())?;
            for (_, value) in members {
                self.add(out, value)?;
            }
            return Ok(());
        };
        let found = members
            .iter()
            .position(|(name, _)| Item::name(*name).as_name() == Some(k));
        let examined = found.map_or(members.len(), |i| i.saturating_add(1));
        self.tick(u64::try_from(examined.saturating_sub(1)).unwrap_or(u64::MAX))?;
        match found.and_then(|i| members.get(i)) {
            Some((_, value)) => self.add(out, *value),
            None if self.strict => Err(PathStatus::new(
                SqlState::MemberNotFound,
                "an object has no member with the key",
            )
            .into()),
            None => Ok(()),
        }
    }

    /// GR 11g.ii.3 and 4: `[...]` and `[*]` (when `subscripts` is `None`).
    fn elements(&mut self, base: Buf, subscripts: Option<&'a [Subscript]>) -> R<Buf> {
        if self.strict {
            if let Some(e) = self.not_all_arrays(&base) {
                self.give(base);
                return Err(e);
            }
        }
        // `with_out`, written out to keep a frame off the recursion.
        let mut out = self.take();
        let r = self.elements_into(&base, subscripts, &mut out);
        self.finish(base, out, r)
    }

    /// In strict mode, the error for an array step over an item that isn't an array.
    #[cfg_attr(debug_assertions, inline(never))]
    fn not_all_arrays(&self, base: &[Item]) -> Option<EvalError> {
        let &bad = base.iter().find(|i| !self.is_array(**i))?;
        Some(match self.kind(bad) {
            Ok(kind) => PathStatus::on(SqlState::ArrayNotFound, "an array step", kind).into(),
            Err(e) => e,
        })
    }

    /// The end of [`Run::with_out`]: gives `input` back, and `out` too when `r` is an error.
    #[cfg_attr(debug_assertions, inline(never))]
    fn finish(&mut self, input: Buf, out: Buf, r: R<()>) -> R<Buf> {
        self.give(input);
        match r {
            Ok(()) => Ok(out),
            Err(e) => {
                self.give(out);
                Err(e)
            }
        }
    }

    fn elements_into(
        &mut self,
        base: &[Item],
        subscripts: Option<&'a [Subscript]>,
        out: &mut Buf,
    ) -> R<()> {
        for &item in base {
            self.tick(1)?;
            match subscripts {
                Some(subscripts) => self.subscripted(item, subscripts, out)?,
                None => self.all_elements(item, out)?,
            }
        }
        Ok(())
    }

    /// `[*]` on one item. GR 7, Wrap: in lax mode an item that isn't an array is read as a one-element array. It
    /// isn't built.
    #[cfg_attr(debug_assertions, inline(never))]
    fn all_elements(&mut self, item: Item, out: &mut Buf) -> R<()> {
        match self.container(item).filter(|c| !c.is_object()) {
            Some(a) => {
                self.reserve(out, a.len())?;
                for i in 0..a.len() {
                    let it = self.child_at(item, &a, i)?;
                    self.add(out, it)?;
                }
                Ok(())
            }
            None => self.add(out, item),
        }
    }

    /// `[...]` on one item, wrapped as `all_elements` wraps it.
    fn subscripted(&mut self, item: Item, subscripts: &'a [Subscript], out: &mut Buf) -> R<()> {
        let (arr, size) = self.array_of(item);
        let ranges = self.ranges(subscripts, size.saturating_sub(1))?;
        let r = self.add_ranges(item, arr, size, &ranges, out);
        self.give_ranges(ranges);
        r
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn array_of(&self, item: Item) -> (Option<Container<'a>>, i64) {
        let arr = self.container(item).filter(|c| !c.is_object());
        let size = match arr {
            Some(a) => i64::try_from(a.len()).unwrap_or(i64::MAX),
            None => 1,
        };
        (arr, size)
    }

    /// Adds the elements of each range of one array accessor, which reads `arr`, or `item` wrapped.
    fn add_ranges(
        &mut self,
        item: Item,
        arr: Option<Container<'a>>,
        size: i64,
        ranges: &[(i64, i64)],
        out: &mut Buf,
    ) -> R<()> {
        for &(from, to) in ranges {
            let bad = from < 0 || from >= size || to < 0 || to >= size || from > to;
            if bad && self.strict {
                return Err(PathStatus::new(
                    SqlState::InvalidSubscript,
                    "a subscript is out of range",
                )
                .into());
            }
            let lo = from.max(0);
            let hi = to.min(size.saturating_sub(1));
            if lo <= hi {
                let n =
                    usize::try_from(hi.saturating_sub(lo).saturating_add(1)).unwrap_or(usize::MAX);
                self.reserve(out, n)?;
            }
            let mut i = lo;
            while i <= hi {
                let it = match arr {
                    Some(a) => {
                        let i = usize::try_from(i)
                            .map_err(|_| EvalError::internal("an element past its array"))?;
                        self.child_at(item, &a, i)?
                    }
                    None => item,
                };
                self.add(out, it)?;
                i = i.saturating_add(1);
            }
        }
        Ok(())
    }

    /// The ranges of one array accessor, with `last` set to `last`. All subscripts are read before any element
    /// (GR 11g.ii.3.E and F), each once. The arena is truncated after, since a range is two integers.
    fn ranges(&mut self, subscripts: &'a [Subscript], last: i64) -> R<Ranges> {
        let saved_last = self.last.replace(last);
        let mark = (self.sx.arena.len(), self.sx.arena_bytes);
        let mut ranges = self.take_ranges();
        let r = self.fill_ranges(subscripts, &mut ranges);
        self.last = saved_last;
        self.truncate_arena(mark.0, mark.1);
        self.ranges_of(ranges, r)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn take_ranges(&mut self) -> Ranges {
        let mut ranges = self.sx.range_pool.pop().unwrap_or_default();
        ranges.clear();
        self.reused(ranges.capacity().saturating_mul(RANGE_BYTES));
        ranges
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn ranges_of(&mut self, ranges: Ranges, r: R<()>) -> R<Ranges> {
        match r {
            Ok(()) => Ok(ranges),
            Err(e) => {
                self.give_ranges(ranges);
                Err(e)
            }
        }
    }

    fn fill_ranges(&mut self, subscripts: &'a [Subscript], ranges: &mut Ranges) -> R<()> {
        self.grow(ranges, subscripts.len(), true, RANGE_BYTES)?;
        for s in subscripts {
            let from = self.index(s.from())?;
            let to = match s.to() {
                Some(t) => self.index(t)?,
                None => from,
            };
            ranges.push((from, to));
        }
        Ok(())
    }

    fn give_ranges(&mut self, r: Ranges) {
        let bytes = r.capacity().saturating_mul(RANGE_BYTES);
        self.sx.live_bytes = self.sx.live_bytes.saturating_sub(bytes);
        if self.sx.keeps(bytes) {
            self.sx.range_pool.push(r);
        }
    }

    /// A subscript's value: a singleton number (GR 11g.ii.3.E), truncated toward zero (IA073) and clamped to `i64`.
    fn index(&mut self, e: &'a PathExpr) -> R<i64> {
        let seq = self.eval(e)?;
        self.index_of(seq)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn index_of(&mut self, seq: Buf) -> R<i64> {
        let mut meter = Meter::new();
        let n = match seq.as_slice() {
            [item] => self.number(*item, &mut meter)?,
            _ => None,
        };
        self.give(seq);
        let i = n.map(|n| n.to_index(&mut meter));
        self.charge(meter)?;
        i.ok_or_else(|| {
            PathStatus::new(
                SqlState::InvalidSubscript,
                "a subscript is not a single number",
            )
            .into()
        })
    }

    /// GR 11g.ii.5: `? (...)`. An item passes when the predicate is True for it.
    fn filter(&mut self, base: Buf, predicate: &'a PathPredicate) -> R<Buf> {
        let items = if self.strict {
            base
        } else {
            self.unwrap(base)?
        };
        self.with_out(items, |s, items, out| {
            let saved = s.current;
            let r = s.filter_items(items, predicate, out);
            s.current = saved;
            r
        })
    }

    fn filter_items(
        &mut self,
        items: &[Item],
        predicate: &'a PathPredicate,
        out: &mut Buf,
    ) -> R<()> {
        for &item in items {
            self.tick(1)?;
            self.current = Some(item);
            // A predicate returns only a truth value, so what it computed is dead after it.
            let mark = (self.sx.arena.len(), self.sx.arena_bytes);
            let t = self.test(predicate);
            self.truncate_arena(mark.0, mark.1);
            if t? == Truth::True {
                self.push(out, item)?;
            }
        }
        Ok(())
    }

    /// GR 11h: unary `+` and `-`. Every item must be a number, checked before any is negated, so `lax -$` on
    /// `[-2147483648, "a"]` is 2203B, not 22003.
    fn unary(&mut self, op: UnaryOp, operand: &'a PathExpr) -> R<Buf> {
        let base = self.eval(operand)?;
        let base = if self.strict {
            base
        } else {
            self.unwrap(base)?
        };
        // The decodes are charged on every exit, a status included, as `binary` charges them: a lax filter turns
        // the status into Unknown and runs the operand again for its next item.
        let mut meter = Meter::new();
        if let Err(e) = self.check_numbers(op, &base, &mut meter) {
            self.give(base);
            self.charge(meter)?;
            return Err(e);
        }
        if matches!(op, UnaryOp::Plus) {
            self.charge(meter)?;
            return Ok(base);
        }
        self.with_out(base, |s, base, out| {
            let r = s.negate_into(base, out, &mut meter);
            s.charge(meter)?;
            r
        })
    }

    fn negate_into(&mut self, base: &[Item], out: &mut Buf, meter: &mut Meter) -> R<()> {
        self.reserve(out, base.len())?;
        for &item in base {
            let n = self
                .number(item, meter)?
                .ok_or_else(|| EvalError::internal("a number that isn't one"))?;
            let neg = n.negate(meter).map_err(PathStatus::numeric)?;
            let it = self.num_item(neg)?;
            self.push(out, it)?;
        }
        Ok(())
    }

    fn check_numbers(&self, op: UnaryOp, base: &[Item], meter: &mut Meter) -> R<()> {
        for &item in base {
            if self.number(item, meter)?.is_none() {
                let what = match op {
                    UnaryOp::Plus => "unary +",
                    UnaryOp::Minus => "unary -",
                };
                return Err(
                    PathStatus::on(SqlState::NumberNotFound, what, self.kind(item)?).into(),
                );
            }
        }
        Ok(())
    }

    /// GR 11i and 11j: `* / %` unwrap their operands in lax mode, and `+ -` don't. Each operand must be a
    /// singleton number.
    fn binary(&mut self, op: BinaryOp, left: Buf, right: &'a PathExpr) -> R<Buf> {
        let unwraps =
            !self.strict && matches!(op, BinaryOp::Multiply | BinaryOp::Divide | BinaryOp::Modulo);
        let left = if unwraps { self.unwrap(left)? } else { left };
        let right = match self.eval(right) {
            Ok(r) if unwraps => self.unwrap(r),
            other => other,
        };
        let right = match right {
            Ok(r) => r,
            Err(e) => {
                self.give(left);
                return Err(e);
            }
        };
        let mut meter = Meter::new();
        let x = match left.as_slice() {
            [item] => self.number(*item, &mut meter)?,
            _ => None,
        };
        let y = match right.as_slice() {
            [item] => self.number(*item, &mut meter)?,
            _ => None,
        };
        self.give(left);
        self.give(right);
        let (Some(x), Some(y)) = (x, y) else {
            self.charge(meter)?;
            return Err(PathStatus::new(
                SqlState::SingletonRequired,
                match op {
                    BinaryOp::Add => "an operand of + is not a single number",
                    BinaryOp::Subtract => "an operand of - is not a single number",
                    BinaryOp::Multiply => "an operand of * is not a single number",
                    BinaryOp::Divide => "an operand of / is not a single number",
                    BinaryOp::Modulo => "an operand of % is not a single number",
                },
            )
            .into());
        };
        let r = Num::binary(op, &x, &y, &mut meter);
        self.charge(meter)?;
        let item = self.num_item(r.map_err(PathStatus::numeric)?)?;
        self.one(item)
    }

    pub(super) fn kind(&self, item: Item) -> R<&'static str> {
        Ok(match self.view(item).map(|v| v.kind()) {
            Some(JsonKind::Array) => "an array",
            Some(JsonKind::Object) => "an object",
            _ if self.key_value_members(item)?.is_some() => "an object",
            _ => self.val(item, &mut Meter::new())?.kind(),
        })
    }

    // ---- predicates ----

    /// Tests a predicate. A status raised in an operand makes it Unknown, so only a fatal error comes out.
    fn test(&mut self, p: &'a PathPredicate) -> R<Truth> {
        Ok(match p {
            PathPredicate::Exists(e) => self.exists(e)?,
            PathPredicate::Comparison { op, left, right } => self.compare(*op, left, right)?,
            PathPredicate::StartsWith { whole, initial } => self.starts_with(whole, initial)?,
            other => self.logical(other)?,
        })
    }

    /// GR 12f to 12i: `is unknown`, `!`, `&&` and `||`.
    #[cfg_attr(debug_assertions, inline(never))]
    fn logical(&mut self, p: &'a PathPredicate) -> R<Truth> {
        Ok(match p {
            PathPredicate::IsUnknown(q) => {
                if self.test(q)? == Truth::Unknown {
                    Truth::True
                } else {
                    Truth::False
                }
            }
            PathPredicate::Not(q) => match self.test(q)? {
                Truth::True => Truth::False,
                Truth::False => Truth::True,
                Truth::Unknown => Truth::Unknown,
            },
            // GR 12h and 12i. The right side is skipped when the left decides.
            PathPredicate::And(l, r) => match self.test(l)? {
                Truth::False => Truth::False,
                lt => match (lt, self.test(r)?) {
                    (_, Truth::False) => Truth::False,
                    (Truth::Unknown, _) | (_, Truth::Unknown) => Truth::Unknown,
                    _ => Truth::True,
                },
            },
            PathPredicate::Or(l, r) => match self.test(l)? {
                Truth::True => Truth::True,
                lt => match (lt, self.test(r)?) {
                    (_, Truth::True) => Truth::True,
                    (Truth::Unknown, _) | (_, Truth::Unknown) => Truth::Unknown,
                    _ => Truth::False,
                },
            },
            PathPredicate::Exists(_)
            | PathPredicate::Comparison { .. }
            | PathPredicate::StartsWith { .. } => {
                return Err(EvalError::internal("a predicate that `test` takes"))
            }
        })
    }

    fn exists(&mut self, e: &'a PathExpr) -> R<Truth> {
        let saved = self.save();
        let r = self.eval(e);
        self.exists_of(r, saved)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn exists_of(&mut self, r: R<Buf>, saved: Saved) -> R<Truth> {
        match r {
            Ok(seq) => {
                let t = if seq.is_empty() {
                    Truth::False
                } else {
                    Truth::True
                };
                self.give(seq);
                Ok(t)
            }
            Err(EvalError::Status(_)) => {
                self.restore(saved);
                Ok(Truth::Unknown)
            }
            Err(e) => Err(e),
        }
    }

    /// The one item of an operand that is `$`, `@` or a literal, read without a buffer. `None` for any other
    /// operand, and for an array in lax mode, which unwrap would expand. The result is what [`Run::operand`] gives,
    /// at the same charge: reading these costs nothing, and unwrap costs nothing without an array.
    fn single_operand(&self, e: &'a PathExpr) -> R<Option<Item>> {
        let item = match e {
            PathExpr::Current => self
                .current
                .ok_or_else(|| EvalError::internal("'@' outside a filter"))?,
            PathExpr::Context => self
                .roots
                .item(0, JsonView::from_trusted(self.roots.input))?,
            PathExpr::Literal(r) => {
                let v = JsonView::from_trusted(self.roots.literals)
                    .get(r.index())
                    .ok_or_else(|| EvalError::internal("a literal past the literal tape"))?;
                self.roots.item(1, v)?
            }
            _ => return Ok(None),
        };
        if !self.strict && self.is_array(item) {
            return Ok(None);
        }
        Ok(Some(item))
    }

    /// The operand of a predicate, unwrapped in lax mode. A status gives `None`, which makes the predicate Unknown.
    fn operand(&mut self, e: &'a PathExpr) -> R<Option<Buf>> {
        let saved = self.save();
        let r = match self.eval(e) {
            Ok(seq) if self.strict => Ok(seq),
            Ok(seq) => self.unwrap(seq),
            Err(err) => Err(err),
        };
        match r {
            Ok(seq) => Ok(Some(seq)),
            Err(EvalError::Status(_)) => {
                self.restore(saved);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// GR 12c: every pair is compared. Lax mode is True at the first match, and strict mode Unknown at the first
    /// error (UA073).
    fn compare(
        &mut self,
        op: crate::path::ir::CompOp,
        left: &'a PathExpr,
        right: &'a PathExpr,
    ) -> R<Truth> {
        // The common filter `@ > 5` compares two single items, which need no buffer.
        if let Some(x) = self.single_operand(left)? {
            if let Some(y) = self.single_operand(right)? {
                return self.compare_pairs(op, &[x], &[y]);
            }
        }
        let Some(a) = self.operand(left)? else {
            return Ok(Truth::Unknown);
        };
        let Some(b) = self.operand(right)? else {
            self.give(a);
            return Ok(Truth::Unknown);
        };
        let r = self.compare_pairs(op, &a, &b);
        self.give(a);
        self.give(b);
        r
    }

    fn compare_pairs(&mut self, op: crate::path::ir::CompOp, a: &[Item], b: &[Item]) -> R<Truth> {
        let mut err = false;
        let mut found = false;
        if b.is_empty() {
            return Ok(Truth::False);
        }
        for &x in a {
            let mut used = 0;
            let r = self.compare_row(op, x, b, &mut used, &mut err, &mut found);
            self.tick(used)?;
            if let Some(t) = r? {
                return Ok(t);
            }
        }
        Ok(if found {
            Truth::True
        } else if err {
            Truth::Unknown
        } else {
            Truth::False
        })
    }

    /// Compares `x` with each item of `b`. The left item is decoded and charged once, before the first pair's step,
    /// not once per pair. The steps go into `used`, which the caller charges, since the decoded item borrows the
    /// run. It returns the predicate's truth when a pair settles it. Reading an item fails only fatally, so the
    /// steps of a failed read don't matter.
    fn compare_row(
        &self,
        op: crate::path::ir::CompOp,
        x: Item,
        b: &[Item],
        used: &mut u64,
        err: &mut bool,
        found: &mut bool,
    ) -> R<Option<Truth>> {
        let add = |used: &mut u64, n: u64| -> R<()> {
            *used = used.saturating_add(n);
            self.within_budget(*used)
        };
        let mut meter = Meter::new();
        let vx = self.val(x, &mut meter)?;
        add(used, meter.steps())?;
        for &y in b {
            add(used, 1)?;
            let mut meter = Meter::new();
            let vy = self.val(y, &mut meter)?;
            let c = cmp::compare(op, &vx, &vy, &mut meter);
            add(used, meter.steps())?;
            match c? {
                None => *err = true,
                Some(true) => *found = true,
                Some(false) => {}
            }
            if self.strict && *err {
                return Ok(Some(Truth::Unknown));
            }
            if !self.strict && *found {
                return Ok(Some(Truth::True));
            }
        }
        Ok(None)
    }

    /// GR 12e: `starts with`. A `$v` that isn't one string makes the predicate Unknown at runtime
    /// (`JsonPathEvaluator.kt:425-426`), where §9.46 SR 8 checks it at compile time.
    fn starts_with(&mut self, whole: &'a PathExpr, initial: &'a StartsWithInitial) -> R<Truth> {
        let Some(a) = self.operand(whole)? else {
            return Ok(Truth::Unknown);
        };
        let prefix: Option<&'a [u8]> = match initial {
            StartsWithInitial::Text(t) => Some(t.as_bytes()),
            StartsWithInitial::Variable(slot) => match self.roots.vars.get(slot.index()) {
                Some(PassingValue::Json(v)) => match tape::fast(v.as_bytes()) {
                    Some(Fast::Str(s)) => Some(s),
                    _ => None,
                },
                _ => None,
            },
        };
        let Some(prefix) = prefix else {
            self.give(a);
            return Ok(Truth::Unknown);
        };
        let r = self.starts_with_items(&a, prefix);
        self.give(a);
        r
    }

    fn starts_with_items(&mut self, a: &[Item], prefix: &[u8]) -> R<Truth> {
        let mut err = false;
        let mut found = false;
        for &x in a {
            self.tick(1)?;
            // The string is an item of a tape, or one the path computed: a `.keyvalue()` key, a `.type()` name or a
            // `.string()` result. Only the length and the test leave the match, so that the steps can be charged.
            let tested = if x.tag() == Tag::View {
                match self.view(x).and_then(|v| tape::fast(v.as_bytes())) {
                    Some(Fast::Str(s)) => Some((s.len(), s.starts_with(prefix))),
                    _ => None,
                }
            } else {
                match self.val(x, &mut Meter::new())? {
                    Val::Str(s) => Some((s.len(), s.starts_with(prefix))),
                    _ => None,
                }
            };
            match tested {
                None => err = true,
                Some((len, starts)) => {
                    if len >= prefix.len() {
                        self.tick_bytes(prefix.len())?;
                    }
                    found |= starts;
                }
            }
            if self.strict && err {
                return Ok(Truth::Unknown);
            }
            if !self.strict && found {
                return Ok(Truth::True);
            }
        }
        Ok(if found {
            Truth::True
        } else if err {
            Truth::Unknown
        } else {
            Truth::False
        })
    }
}

/// The number of links of the chain `e` heads, at most CHAIN, and the expression below them.
#[cfg_attr(debug_assertions, inline(never))]
fn chain_of(e: &PathExpr) -> (usize, &PathExpr) {
    let mut links = 0;
    let mut cur = e;
    while links < CHAIN {
        match base_of(cur) {
            Some(base) => {
                cur = base;
                links = links.saturating_add(1);
            }
            None => break,
        }
    }
    (links, cur)
}

/// The link `i` bases below `e`, which [`Run::eval`] found has at least `i` bases.
fn nth_link(e: &PathExpr, i: usize) -> &PathExpr {
    let mut cur = e;
    for _ in 0..i {
        match base_of(cur) {
            Some(base) => cur = base,
            None => break,
        }
    }
    cur
}

/// The base of a chain link: an accessor's base, or a binary operator's left operand.
fn base_of(e: &PathExpr) -> Option<&PathExpr> {
    match e {
        PathExpr::Member { base, .. }
        | PathExpr::WildcardMember { base }
        | PathExpr::Elements { base, .. }
        | PathExpr::WildcardElements { base }
        | PathExpr::Filter { base, .. }
        | PathExpr::Method { base, .. } => Some(base),
        PathExpr::Binary { left, .. } => Some(left),
        _ => None,
    }
}

/// A scalar read as a value. A numeric type this version doesn't read is FEATURE_NOT_SUPPORTED.
fn scalar_val<'a>(s: JsonScalar<'a>, meter: &mut Meter) -> R<Val<'a>> {
    Ok(match s {
        JsonScalar::String(v) => Val::Str(v.as_bytes()),
        JsonScalar::Bool(b) => Val::Bool(b),
        JsonScalar::Date(d) => Val::Date(d),
        JsonScalar::Time(t) => Val::Time(t),
        JsonScalar::TimeTz(t, o) => Val::TimeTz(t, o),
        JsonScalar::Timestamp(d, t) => Val::Timestamp(d, t),
        JsonScalar::TimestampTz(d, t, o) => Val::TimestampTz(d, t, o),
        other => match Num::from_scalar(&other, meter) {
            Ok(Some(n)) => Val::Num(n),
            _ => return Err(EvalError::not_supported("a kind of SQL/JSON scalar")),
        },
    })
}

impl PathScratch {
    /// Clears the scratch for a new call. Buffers keep their capacity.
    fn reset(&mut self) {
        let r = mem::take(&mut self.result);
        self.recycle(r);
        self.arena.clear();
        if self.arena.capacity() > ARENA_KEEP_ENTRIES {
            self.arena = Vec::new();
        }
        self.ids.clear();
        if self.ids.capacity() > ARENA_KEEP_ENTRIES {
            self.ids = HashMap::new();
        }
        self.arena_bytes = 0;
        self.live_bytes = 0;
    }

    fn recycle(&mut self, mut b: Buf) {
        if b.capacity() > 0 && self.keeps(b.capacity().saturating_mul(ITEM_BYTES)) {
            b.clear();
            self.pool.push(b);
        }
    }

    /// Whether the pools have room for a buffer of `bytes` bytes. If so, it counts them.
    fn keeps(&mut self, bytes: usize) -> bool {
        let total = self.pool_bytes.saturating_add(bytes);
        let fits = total <= POOL_KEEP_BYTES;
        if fits {
            self.pool_bytes = total;
        }
        fits
    }
}
