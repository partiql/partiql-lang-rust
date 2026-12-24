//! The SQL/JSON path evaluator: the General Rules of SQL:2023 §9.46 in lax and strict mode. EXPERIMENTAL.
//!
//! [`JsonPath::evaluate`] runs a compiled path over a context item and returns an SQL/JSON sequence. It ports PLK
//! 1.9.0's `JsonPathEvaluator` (`partiql-spi/src/main/kotlin/org/partiql/spi/internal/value/json/path/`), so the
//! same path over the same item gives the same sequence, or the same SQLSTATE.
//!
//! # Errors
//!
//! A path call fails in one of two ways, and [`EvalError`] keeps them apart:
//! - [`EvalError::Status`] is an exception condition of §9.46, such as 2203A for a missing member in strict mode.
//!   The query operator applies its `ON ERROR` clause to it.
//! - [`EvalError::Fatal`] is JSON_LIMIT_EXCEEDED, FEATURE_NOT_SUPPORTED or INTERNAL_ERROR. It skips `ON ERROR` in
//!   both typing modes, because its result would depend on a limit or on a missing feature, not on the data. This
//!   is PLK's split between `PathFailure` and `PRuntimeException` (`JsonPathEvaluator.kt:120-131`).
//!   INTERNAL_ERROR is a broken invariant, such as a call whose `PASSING` values do not match the path's variable
//!   slots. It is a bug in the caller or in this crate, never a property of the data.
//!
//! # Resource bounds
//!
//! Every bound is per path call, so the result depends only on the path, the item and the [`PathLimits`]:
//! - **Work.** Each call has a budget of [`PathLimits::max_steps`] steps, [`DEFAULT_MAX_JSON_STEPS`] by default.
//!   PLK can cancel a long run with a thread interrupt, and this crate can't, so the budget bounds time, not events. A
//!   step is charged at each place PLK's run checks for an interrupt: each item a member step, an array step or a
//!   filter visits, each item added to a result, and each pair a comparison tests. Work that grows with the data
//!   costs more: one step for each member a key lookup examines beyond the first, one per 64 bytes a string
//!   comparison reads, and the steps [`Meter`](crate::num::Meter) charges for each `BigInt` operation.
//! - **Sequence length.** A sequence holds at most [`PathLimits::max_sequence_length`] items,
//!   [`DEFAULT_MAX_PATH_SEQUENCE_LENGTH`] by default, as in PLK. The cap is on each sequence, not the call, because a
//!   filter evaluates its operands again for each item.
//! - **Memory.** The live sequences of a call hold at most [`DEFAULT_MAX_PATH_SEQUENCE_BYTES`], counted by capacity, and
//!   its computed items at most [`DEFAULT_MAX_PATH_ARENA_BYTES`], counted by the arena's capacity, the bytes its strings
//!   and big numbers hold, and the `.keyvalue()` id map. Every buffer grows with `try_reserve`, so a large path
//!   fails with JSON_LIMIT_EXCEEDED instead of aborting the process. PLK has no memory limit of its own.
//!
//! # Scratch
//!
//! A [`PathScratch`] holds the buffers of a call: a pool of sequence buffers, and the arena of computed items. The
//! caller keeps one per path site and passes it to every call, so a warm scratch allocates nothing for an ordinary
//! path. A reused buffer counts with its whole capacity against [`PathLimits::max_sequence_bytes`]. A scratch keeps
//! less than 1 MiB between calls, so only a caller that sets a byte limit that low can see an earlier call in a
//! later one's limit. The [`PathResult`] borrows it, so no item outlives its call.
//!
//! An item is 12 bytes: a view into the context item, a `PASSING` item or the path's literals, a member's key in one
//! of those, an INTEGER, BIGINT, DOUBLE PRECISION, BOOLEAN or fixed name, such as a `.type()` result, held inline,
//! or an index into the arena. A step copies nothing from its input.
//!
//! # Item methods
//!
//! The item methods of §9.46 GR 11g.ii.6 port PLK's `JsonPathMethods`. In lax mode, every method but `type()` and
//! `size()` unwraps its input first. `.datetime()` is refused when the path compiles. Three cases raise
//! FEATURE_NOT_SUPPORTED, fatal, as in PLK: `.time_tz()` and `.timestamp_tz()` on a number or on a string with no
//! time zone, which would need the session time zone, and `.boolean()` on `'unknown'`. Each item a method converts
//! costs a step, each member `.keyvalue()` returns costs one more, and a string a method reads costs one step per 64
//! bytes. A `.keyvalue()` result counts as 10 items against the sequence cap, as in PLK.

mod cmp;
mod item;
mod methods;
mod run;
mod tape;
mod text;

pub use item::Datetime;

use std::collections::HashMap;
use std::fmt;

use partiql_json_item::JsonView;

use super::ir::{JsonPath, VarSlot};
use super::Bound;
use crate::error::{JsonError, JsonLimit};
use crate::num::{Dec, NumericCause};

use item::{Computed, Item, Tag};
pub(crate) use run::member_steps_bound;

/// The most work one SQL/JSON path call may do. One step is one item visited or added, one pair compared, or one
/// item converted, at the places where PLK's evaluator checks for an interrupt. A key scan, a long string or a big
/// number costs one step per member, per 64 bytes or per `BigInt` limb on top. Each call of `JSON_VALUE`,
/// `JSON_QUERY` or `JSON_EXISTS` on one row gets its own budget.
///
/// The budget bounds one call, not a statement. A step takes a few nanoseconds, so one call at this default can
/// run for about half a second, and a query that runs a path over many rows multiplies that. partiql-lang-rust
/// can't cancel a running statement, so a caller that runs user-supplied paths over many rows needs a
/// statement-level limit or timeout of its own.
///
/// This value is a judgment call, not a derived bound. SQL:2023 has no such limit. It is high enough that no PLK
/// test and no benchmark in this crate comes near it, and low enough to stop a filter that compares two
/// 10,000,000-item sequences. A caller sets another with [`PathLimits::with_max_steps`].
pub const DEFAULT_MAX_JSON_STEPS: u64 = 100_000_000;

/// The most items one SQL/JSON sequence may hold, as in PLK (`JsonPathEvaluator.kt:164`). SQL:2023 sets no such
/// limit. A subscript list multiplies a sequence at every step, so a short path can ask for an exponential number
/// of items: `lax $[0,0][0,0]...` with 24 steps asks for 2^24.
pub const DEFAULT_MAX_PATH_SEQUENCE_LENGTH: usize = 10_000_000;

/// The most bytes the live SQL/JSON sequences of one path call may hold, counted by capacity.
///
/// This value is a judgment call. It holds two full sequences of 10,000,000 items with room to grow, which is what
/// `lax $[*] ? (@ > 0)` needs on the largest array a 20,000,000-character text can hold. Past it is
/// JSON_LIMIT_EXCEEDED, fatal, instead of an allocation failure, which aborts the process.
pub const DEFAULT_MAX_PATH_SEQUENCE_BYTES: usize = 536_870_912; // 512 MiB

/// The most bytes the computed items of one path call may hold: the arena's buffer by capacity, the strings and
/// big numbers its entries own, and the `.keyvalue()` id map. It is the tape cap,
/// [`MAX_TAPE_BYTES`](partiql_json_item::MAX_TAPE_BYTES), the cap that bounds every item the engine builds.
pub const DEFAULT_MAX_PATH_ARENA_BYTES: usize = partiql_json_item::MAX_TAPE_BYTES;

/// The resource limits of one path call. The limits on compiling a path are [`PathLimit`](super::PathLimit).
/// EXPERIMENTAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PathLimits {
    max_steps: u64,
    max_sequence_length: usize,
    max_sequence_bytes: usize,
    max_arena_bytes: usize,
}

impl Default for PathLimits {
    fn default() -> Self {
        PathLimits {
            max_steps: DEFAULT_MAX_JSON_STEPS,
            max_sequence_length: DEFAULT_MAX_PATH_SEQUENCE_LENGTH,
            max_sequence_bytes: DEFAULT_MAX_PATH_SEQUENCE_BYTES,
            max_arena_bytes: DEFAULT_MAX_PATH_ARENA_BYTES,
        }
    }
}

impl PathLimits {
    /// The default limits.
    pub fn new() -> Self {
        PathLimits::default()
    }

    /// The work budget, in steps.
    pub fn max_steps(&self) -> u64 {
        self.max_steps
    }

    /// The most items one sequence may hold.
    pub fn max_sequence_length(&self) -> usize {
        self.max_sequence_length
    }

    /// The most bytes the live sequences may hold.
    pub fn max_sequence_bytes(&self) -> usize {
        self.max_sequence_bytes
    }

    /// The most bytes the computed items may hold.
    pub fn max_arena_bytes(&self) -> usize {
        self.max_arena_bytes
    }

    /// These limits with a work budget of `steps`.
    pub fn with_max_steps(self, steps: u64) -> Self {
        PathLimits {
            max_steps: steps,
            ..self
        }
    }

    /// These limits with sequences of at most `items` items.
    pub fn with_max_sequence_length(self, items: usize) -> Self {
        PathLimits {
            max_sequence_length: items,
            ..self
        }
    }

    /// These limits with live sequences of at most `bytes` bytes.
    pub fn with_max_sequence_bytes(self, bytes: usize) -> Self {
        PathLimits {
            max_sequence_bytes: bytes,
            ..self
        }
    }

    /// These limits with computed items of at most `bytes` bytes.
    pub fn with_max_arena_bytes(self, bytes: usize) -> Self {
        PathLimits {
            max_arena_bytes: bytes,
            ..self
        }
    }
}

/// The value of one named variable, from the `PASSING` clause. EXPERIMENTAL.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum PassingValue<'p> {
    /// An SQL/JSON item: a value of type JSON, or an SQL scalar the operator converted to an SQL/JSON scalar.
    Json(JsonView<'p>),
    /// The empty SQL/JSON sequence: an SQL NULL of type JSON.
    Empty,
}

/// The SQLSTATEs a path call can return, PLK's `JsonPathSqlState` list (`JsonPathEvaluator.kt:49-71`).
/// EXPERIMENTAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SqlState {
    /// 2203A, no SQL/JSON member.
    MemberNotFound,
    /// 2203B, SQL/JSON number not found.
    NumberNotFound,
    /// 2203C, SQL/JSON object not found.
    ObjectNotFound,
    /// 22033, invalid SQL/JSON subscript.
    InvalidSubscript,
    /// 22038, singleton SQL/JSON item required.
    SingletonRequired,
    /// 22039, SQL/JSON array not found.
    ArrayNotFound,
    /// 22036, non-numeric SQL/JSON item.
    NonNumericItem,
    /// 2202V, non-boolean SQL/JSON item.
    NonBooleanItem,
    /// 2202W, non-date SQL/JSON item.
    NonDateItem,
    /// 2202X, non-string SQL/JSON item.
    NonStringItem,
    /// 2202Y, non-time SQL/JSON item.
    NonTimeItem,
    /// 2202Z, non-timestamp SQL/JSON item.
    NonTimestampItem,
    /// 22003, numeric value out of range.
    NumericValueOutOfRange,
    /// 22007, invalid datetime format.
    InvalidDatetimeFormat,
    /// 22012, division by zero.
    DivisionByZero,
    /// 22018, invalid character value for cast.
    InvalidCharacterValueForCast,
}

impl SqlState {
    /// The five characters of the SQLSTATE, such as `2203A`.
    pub fn code(&self) -> &'static str {
        match self {
            SqlState::MemberNotFound => "2203A",
            SqlState::NumberNotFound => "2203B",
            SqlState::ObjectNotFound => "2203C",
            SqlState::InvalidSubscript => "22033",
            SqlState::SingletonRequired => "22038",
            SqlState::ArrayNotFound => "22039",
            SqlState::NonNumericItem => "22036",
            SqlState::NonBooleanItem => "2202V",
            SqlState::NonDateItem => "2202W",
            SqlState::NonStringItem => "2202X",
            SqlState::NonTimeItem => "2202Y",
            SqlState::NonTimestampItem => "2202Z",
            SqlState::NumericValueOutOfRange => "22003",
            SqlState::InvalidDatetimeFormat => "22007",
            SqlState::DivisionByZero => "22012",
            SqlState::InvalidCharacterValueForCast => "22018",
        }
    }
}

impl fmt::Display for SqlState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// An exception condition of §9.46, which the query operator's `ON ERROR` clause handles. EXPERIMENTAL.
///
/// Its reason never quotes data: it names the step and the kind of item, as PLK's does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PathStatus {
    state: SqlState,
    what: &'static str,
    on: Option<&'static str>,
    /// Whether the reason ends with " in strict mode", as `.size()`'s does. A flag, not a string, keeps the
    /// status, and so every `Result` of the evaluator, small.
    in_strict_mode: bool,
    cause: Option<NumericCause>,
}

impl PathStatus {
    pub(crate) fn new(state: SqlState, what: &'static str) -> Self {
        PathStatus {
            state,
            what,
            on: None,
            in_strict_mode: false,
            cause: None,
        }
    }

    pub(crate) fn on(state: SqlState, what: &'static str, kind: &'static str) -> Self {
        PathStatus {
            state,
            what,
            on: Some(kind),
            in_strict_mode: false,
            cause: None,
        }
    }

    pub(crate) fn numeric(cause: NumericCause) -> Self {
        let state = match cause {
            NumericCause::OutOfRange => SqlState::NumericValueOutOfRange,
            NumericCause::DivisionByZero => SqlState::DivisionByZero,
        };
        PathStatus {
            state,
            what: match cause {
                NumericCause::OutOfRange => "a numeric value is out of range",
                NumericCause::DivisionByZero => "division by zero",
            },
            on: None,
            in_strict_mode: false,
            cause: Some(cause),
        }
    }

    /// This status with " in strict mode" after its reason.
    pub(crate) fn in_strict_mode(self) -> Self {
        PathStatus {
            in_strict_mode: true,
            ..self
        }
    }

    /// The SQLSTATE.
    pub fn state(&self) -> SqlState {
        self.state
    }

    /// A short description, such as "a member step on an array".
    pub fn reason(&self) -> String {
        let tail = if self.in_strict_mode {
            " in strict mode"
        } else {
            ""
        };
        match self.on {
            Some(kind) => format!("{} on {kind}{tail}", self.what),
            None => format!("{}{tail}", self.what),
        }
    }

    /// The numeric operation's failure behind a 22003 or 22012, as PLK keeps its `PRuntimeException`.
    pub fn cause(&self) -> Option<NumericCause> {
        self.cause
    }
}

impl fmt::Display for PathStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SQLSTATE {}: {}", self.state, self.reason())
    }
}

/// Why a path call failed. EXPERIMENTAL.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EvalError {
    /// An exception condition of §9.46, such as 2203A. The operator applies `ON ERROR`.
    Status(PathStatus),
    /// JSON_LIMIT_EXCEEDED, FEATURE_NOT_SUPPORTED or INTERNAL_ERROR. It skips `ON ERROR`, in both typing modes.
    Fatal(JsonError),
}

impl EvalError {
    /// Whether the error skips `ON ERROR`.
    pub fn is_fatal(&self) -> bool {
        matches!(self, EvalError::Fatal(_))
    }

    /// The exception condition, or `None` for a fatal error.
    pub fn status(&self) -> Option<&PathStatus> {
        match self {
            EvalError::Status(s) => Some(s),
            EvalError::Fatal(_) => None,
        }
    }

    pub(crate) fn limit(limit: JsonLimit, max: u64) -> Self {
        EvalError::Fatal(JsonError::JsonLimitExceeded { limit, max })
    }

    pub(crate) fn not_supported(feature: &'static str) -> Self {
        EvalError::Fatal(JsonError::FeatureNotSupported { feature })
    }

    pub(crate) fn internal(detail: &str) -> Self {
        EvalError::Fatal(JsonError::Internal {
            detail: detail.to_string(),
        })
    }
}

impl From<PathStatus> for EvalError {
    fn from(s: PathStatus) -> Self {
        EvalError::Status(s)
    }
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EvalError::Status(s) => fmt::Display::fmt(s, f),
            EvalError::Fatal(e) => fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for EvalError {}

/// The buffers of path calls, kept from one call to the next. EXPERIMENTAL.
///
/// Keep one per path site and pass it to every call. Each call clears it first. A [`PathResult`] borrows it, so
/// the next call can't start until the result is gone.
#[derive(Debug, Default)]
pub struct PathScratch {
    /// Sequence buffers that no step holds.
    pool: Vec<Vec<Item>>,
    /// Subscript range buffers that no step holds.
    range_pool: Vec<Vec<(i64, i64)>>,
    /// The computed items that aren't held inline.
    arena: Vec<Computed>,
    /// The bytes the arena's entries hold outside the arena's buffer.
    arena_bytes: usize,
    /// The `.keyvalue()` id of each object of a tape the call has met, by the address of its node, so an object
    /// gets the same id however the path reaches it.
    ids: HashMap<usize, i32>,
    /// The bytes the two pools hold, by capacity.
    pool_bytes: usize,
    /// The bytes the live sequence buffers hold, by capacity.
    live_bytes: usize,
    /// The last call's result.
    result: Vec<Item>,
}

impl PathScratch {
    /// An empty scratch.
    pub fn new() -> Self {
        PathScratch::default()
    }
}

/// An item of a path's result. EXPERIMENTAL.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum ItemRef<'s> {
    /// An item of the context item, of a `PASSING` item or of the path's literals. Nothing is copied.
    View(JsonView<'s>),
    /// A computed INTEGER.
    Int(i32),
    /// A computed BIGINT.
    BigInt(i64),
    /// A computed DOUBLE PRECISION, finite and never `-0.0`.
    Double(f64),
    /// A computed BOOLEAN.
    Bool(bool),
    /// A computed DECIMAL, with its declared precision.
    Decimal(&'s Dec),
    /// A computed string: a `.type()` name, `.string()` of a number or a boolean, or the key of a `.keyvalue()`
    /// object.
    String(&'s str),
    /// A datetime `.date()`, `.time()`, `.time_tz()`, `.timestamp()` or `.timestamp_tz()` made.
    Datetime(Datetime),
    /// An object `{"key": k, "value": v, "id": n}` that `.keyvalue()` made.
    KeyValue(KeyValue<'s>),
}

/// An object that `.keyvalue()` made: one member of an object, with the id of that object. EXPERIMENTAL.
///
/// Its members are `key`, `value` and `id`, in that order. The id is an INTEGER that counts from 0 in the order
/// the path call first meets each object, so the members of one object share it (§9.46 GR 11g.ii.6.C.VIII).
#[derive(Debug, Clone, Copy)]
pub struct KeyValue<'s> {
    key: &'s str,
    value: Item,
    id: i32,
    arena: &'s [Computed],
    roots: run::Roots<'s>,
}

impl<'s> KeyValue<'s> {
    /// The member's key.
    pub fn key(&self) -> &'s str {
        self.key
    }

    /// The member's value. [`JsonPath::evaluate`] checks that it resolves before it returns, so this is `None`
    /// only for a result built some other way, which can't happen.
    pub fn value(&self) -> Option<ItemRef<'s>> {
        resolve(self.value, self.arena, self.roots)
    }

    /// The id of the object the member is from.
    pub fn id(&self) -> i32 {
        self.id
    }
}

/// The item `it` names in a call's arena and tapes, or `None` if it names nothing there.
fn resolve<'s>(it: Item, arena: &'s [Computed], roots: run::Roots<'s>) -> Option<ItemRef<'s>> {
    Some(match it.tag() {
        Tag::View => ItemRef::View(roots.view(it)?),
        Tag::Int => ItemRef::Int(it.as_i32()),
        Tag::BigInt => ItemRef::BigInt(it.as_i64()),
        Tag::Double => ItemRef::Double(it.as_f64()),
        Tag::Bool => ItemRef::Bool(it.as_bool()),
        Tag::Name => ItemRef::String(it.as_name()?),
        Tag::Key => ItemRef::String(std::str::from_utf8(roots.key_bytes(it)?).ok()?),
        Tag::Computed => match arena.get(it.arena_index()?)? {
            Computed::Dec(d) => ItemRef::Decimal(d),
            Computed::Str(s) => ItemRef::String(s),
            Computed::Datetime(d) => ItemRef::Datetime(*d),
            Computed::KeyValue { key, value, id, .. } => {
                let ItemRef::String(key) = resolve(*key, arena, roots)? else {
                    return None;
                };
                ItemRef::KeyValue(KeyValue {
                    key,
                    value: *value,
                    id: *id,
                    arena,
                    roots,
                })
            }
        },
    })
}

/// Whether `it` and, for a `.keyvalue()` object, its value, resolve.
fn resolves(it: Item, arena: &[Computed], roots: run::Roots<'_>) -> bool {
    match it.tag() {
        // An inline item always resolves. A view is made only from a node of a bound tape, by `Roots::item`,
        // which checks its bounds, or as a child inside such a node, so it resolves too.
        Tag::Int | Tag::BigInt | Tag::Double | Tag::Bool | Tag::View => return true,
        Tag::Computed | Tag::Name | Tag::Key => {}
    }
    match resolve(it, arena, roots) {
        Some(ItemRef::KeyValue(kv)) => kv.value().is_some(),
        Some(_) => true,
        None => false,
    }
}

/// The SQL/JSON sequence a path call returned. It borrows the call's [`PathScratch`]. EXPERIMENTAL.
#[derive(Debug, Clone, Copy)]
pub struct PathResult<'s> {
    items: &'s [Item],
    arena: &'s [Computed],
    roots: run::Roots<'s>,
    steps: u64,
}

impl<'s> PathResult<'s> {
    /// The number of items.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether the sequence is empty.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Item `i`, or `None` past the end.
    pub fn get(&self, i: usize) -> Option<ItemRef<'s>> {
        self.items.get(i).and_then(|it| self.item(*it))
    }

    /// The items, in order. [`JsonPath::evaluate`] checks that every item resolves, so this yields
    /// [`len`](Self::len) items.
    pub fn iter(&self) -> impl Iterator<Item = ItemRef<'s>> + '_ {
        self.items.iter().filter_map(|it| self.item(*it))
    }

    /// The steps of the budget the call used.
    pub fn steps(&self) -> u64 {
        self.steps
    }

    fn item(&self, it: Item) -> Option<ItemRef<'s>> {
        resolve(it, self.arena, self.roots)
    }
}

impl JsonPath {
    /// Runs the path over `input`, the context item. EXPERIMENTAL.
    ///
    /// `bound` is the binding [`JsonPath::bind`] made at plan time, and `variables` holds one value per slot, in
    /// slot order. `input` is never SQL NULL or MISSING: the operator handles those, and parses a string context
    /// item, before the path runs. The result borrows `scratch`.
    pub fn evaluate<'p, 's>(
        &'p self,
        bound: &Bound,
        scratch: &'s mut PathScratch,
        input: JsonView<'p>,
        variables: &'s [PassingValue<'p>],
        limits: &PathLimits,
    ) -> Result<PathResult<'s>, EvalError>
    where
        'p: 's,
    {
        if bound.slot_count() != self.variables.len() || variables.len() != bound.slot_count() {
            return Err(EvalError::internal(
                "the PASSING values do not match the path's variable slots",
            ));
        }
        let roots = run::Roots::new(input.as_bytes(), self.literals.view().as_bytes(), variables)?;
        let steps = run::Run::start(self, roots, scratch, limits)?;
        let scratch: &'s PathScratch = scratch;
        // An item that names nothing is a broken invariant. Report it, rather than return a shorter sequence. Only
        // names, keys and arena items are checked, which costs nothing on a result of views.
        if !scratch
            .result
            .iter()
            .all(|it| resolves(*it, &scratch.arena, roots))
        {
            return Err(EvalError::internal("a result item that names nothing"));
        }
        Ok(PathResult {
            items: &scratch.result,
            arena: &scratch.arena,
            roots,
            steps,
        })
    }
}

/// The slot of a variable's item in the tape table: the context item is 0, the literals 1, and variable `i` is
/// `2 + i`.
fn var_slot(slot: VarSlot) -> Option<u16> {
    u16::try_from(slot.index()).ok()?.checked_add(2)
}

#[cfg(test)]
mod tests {
    use super::item::ITEM_BYTES;
    use super::*;
    use crate::path::compile;

    /// Runs `path` over `doc` and returns the scratch, so a test can read what the call left in it.
    fn after(path: &str, doc: &str) -> PathScratch {
        let p = compile(path, &[]).unwrap();
        let b = p.bind(&[]).unwrap();
        let doc = crate::parse(doc, false).unwrap();
        let mut s = PathScratch::new();
        p.evaluate(&b, &mut s, doc.view(), &[], &PathLimits::default())
            .unwrap();
        s
    }

    #[test]
    fn a_subscript_copies_nothing() {
        let s = after("lax $[0]", "[[1,2],3]");
        assert!(s.arena.is_empty());
        let s = after(
            "lax $.rows[*].tags[last]",
            r#"{"rows":[{"tags":[1.5]},{"tags":[2.5]}]}"#,
        );
        assert!(s.arena.is_empty());
    }

    #[test]
    fn the_arena_is_empty_after_each_filter_item() {
        // `@ * 2` is a DECIMAL, an arena entry, and dead once the predicate is known.
        let s = after("lax $.xs ? (@ * 2 > 5)", r#"{"xs":[1.5,2.5,3.5]}"#);
        assert!(s.arena.is_empty(), "{:?}", s.arena);
        assert_eq!(s.result.len(), 1);
        // A computed result stays.
        let s = after("lax -$.xs[*]", r#"{"xs":[1.5,2.5]}"#);
        assert_eq!(s.arena.len(), 2);
    }

    #[test]
    fn a_scratch_keeps_less_than_1_mib() {
        // Nested filters over a long array hold several large sequences at once.
        let doc = format!("[{}1]", "1,".repeat(200_000));
        let mut s = after("lax $[*] ? (@ > 0) ? (exists (@ ? (@ == 1)))", &doc);
        let mut held = s
            .pool
            .iter()
            .map(|b| b.capacity() * ITEM_BYTES)
            .sum::<usize>();
        held += s
            .range_pool
            .iter()
            .map(|r| r.capacity() * 16)
            .sum::<usize>();
        assert_eq!(s.pool_bytes, held);
        assert!(held <= 1 << 19, "{held}");
        // A later small call succeeds under a tight byte limit, as it does with a new scratch.
        let p = compile("lax $[*] ? (@ > 1)", &[]).unwrap();
        let b = p.bind(&[]).unwrap();
        let doc = crate::parse("[1,2,3]", false).unwrap();
        let limits = PathLimits::new().with_max_sequence_bytes(1 << 20);
        let r = p.evaluate(&b, &mut s, doc.view(), &[], &limits).unwrap();
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn the_live_bytes_are_the_result_after_a_call() {
        // Every buffer a step took is given back or is the result, so the count is the result's capacity.
        for (path, doc) in [
            ("lax $[*] ? (@ > 1)", "[1,2,3]"),
            ("lax $[0,1][0]", "[[1],[2]]"),
            (
                "lax $.a ? (exists (@.b ? (@ + 1 > 0)))",
                r#"{"a":[{"b":"x"},{"b":1}]}"#,
            ),
            ("strict $[*] ? (@ == $[*])", "[1,2]"),
            ("lax $[$[0] to last]", "[0,1,2]"),
        ] {
            let s = after(path, doc);
            assert_eq!(
                s.live_bytes,
                s.result.capacity() * ITEM_BYTES,
                "{path} over {doc}"
            );
        }
    }
}
