//! The item methods of SQL:2023 §9.46 GR 11g.ii.6, other than `.datetime()`, which the reader refuses. A port of
//! PLK 1.9.0's `JsonPathMethods` (`partiql-spi/src/main/kotlin/org/partiql/spi/internal/value/json/path/`).
//!
//! Each conversion is the `CAST` the General Rule names, with PartiQL's choices where SQL leaves one open, as in
//! PLK:
//! - A number with a fraction rounds half to even into INTEGER or BIGINT, and a DOUBLE PRECISION truncates
//!   (IA002). Into DECIMAL(p, s) a number rounds half up once, to scale s.
//! - A string must be an SQL `<signed numeric literal>` after trimming spaces, or it is 22018. Hex, octal and
//!   binary integers (T661) and underscores (T662) are not numeric literals here, because PartiQL doesn't claim
//!   either feature. A numeric literal of more than [`MAX_NUMBER_LENGTH`] characters is JSON_LIMIT_EXCEEDED.
//! - A datetime string is an `<unquoted date string>`, `<unquoted time string>` or `<unquoted timestamp string>`,
//!   or the literal with its key word, such as `DATE '2024-01-31'`, or it is 22007. A timestamp has a space, not
//!   `T`, between its date and its time. Extra fractional digits are truncated (IA002). With no precision, TIME has
//!   0 and TIMESTAMP has 6 (§6.1 SR 38).
//! - `.number()` is DECIMAL with the precision and scale of the value (IV186), and `.string()` has no length limit
//!   (IL006).
//!
//! Three cases raise FEATURE_NOT_SUPPORTED, which is fatal and so stops a lax filter too: `.time_tz()` and
//! `.timestamp_tz()` on a number or on a string with no time zone, which SQL reads in the session time zone, and
//! `.boolean()` on `'unknown'`, which SQL casts to the null value.

use super::cmp::Val;
use super::item::{Computed, Datetime, Item, KEY_VALUE_NAMES};
use super::run::{Buf, Run, R};
use super::text;
use super::{EvalError, PathStatus, SqlState};
use crate::error::JsonLimit;
use crate::num::{self, Dec, Meter, Num, Rounding};
use crate::path::ir::{DatetimeKind, ItemMethod};
use crate::path::MAX_NUMBER_LENGTH;

/// How many items one `.keyvalue()` result counts as against the sequence cap, as in PLK
/// (`JsonPathMethods.kt:131`). Each result is a new object, so counting it as one item would let a sequence hold
/// much more memory than the cap means to allow. Chaining the method triples the sequence each time.
const KEYVALUE_COST: usize = 10;

/// The precision of `.time()` and `.time_tz()` with none given (§6.1 SR 38).
const DEFAULT_TIME_PRECISION: u8 = 0;

/// The precision of `.timestamp()` and `.timestamp_tz()` with none given.
const DEFAULT_TIMESTAMP_PRECISION: u8 = 6;

/// PartiQL's DECIMAL with no precision is DECIMAL(38, 0), the type of `.decimal()`.
const DEFAULT_DECIMAL_PRECISION: i64 = 38;

/// The longest trimmed string `.boolean()` lowercases: `unknown`. Lowercasing never makes a string shorter, so a
/// longer one can't be `true`, `false` or `unknown`.
const MAX_BOOLEAN_CHARS: usize = 7;

/// The indexes in the name table of `.type()`'s names, and of `TRUE` and `FALSE`.
mod names {
    pub(super) const NULL: u32 = 0;
    pub(super) const BOOLEAN: u32 = 1;
    pub(super) const NUMBER: u32 = 2;
    pub(super) const STRING: u32 = 3;
    pub(super) const ARRAY: u32 = 4;
    pub(super) const OBJECT: u32 = 5;
    pub(super) const DATE: u32 = 6;
    pub(super) const TIME: u32 = 7;
    pub(super) const TIME_TZ: u32 = 8;
    pub(super) const TIMESTAMP: u32 = 9;
    pub(super) const TIMESTAMP_TZ: u32 = 10;
    pub(super) const TRUE: u32 = 14;
    pub(super) const FALSE: u32 = 15;
}

/// A numeric item's number, or a string item's bytes.
enum NumOrStr<'b> {
    Num(Num),
    Str(&'b [u8]),
}

impl<'a> Run<'a, '_> {
    /// GR 11g.ii.6: applies `method` to each item of `seq`. Lax mode unwraps the items first, except for `type()`
    /// and `size()` (GR 11g.ii.6.A, `JsonPathEvaluator.kt:207-212`).
    pub(super) fn method(&mut self, method: &'a ItemMethod, seq: Buf) -> R<Buf> {
        let unwraps = !self.strict && !matches!(method, ItemMethod::Type | ItemMethod::Size);
        let base = if unwraps { self.unwrap(seq)? } else { seq };
        if matches!(method, ItemMethod::KeyValue) {
            return self.with_out(base, |s, base, out| s.key_value_into(base, out));
        }
        self.with_out(base, |s, base, out| {
            s.reserve(out, base.len())?;
            for &item in base {
                // PLK checks for an interrupt on each item a method converts (`JsonPathMethods.kt:90-93`).
                s.tick(1)?;
                let r = s.apply(method, item)?;
                s.push(out, r)?;
            }
            Ok(())
        })
    }

    fn apply(&mut self, method: &ItemMethod, item: Item) -> R<Item> {
        match method {
            ItemMethod::Type => self.type_name(item),
            ItemMethod::Size => self.size(item),
            ItemMethod::Double => self.cast_double(item),
            ItemMethod::Ceiling => self.round(item, Rounding::Ceiling, ".ceiling()"),
            ItemMethod::Floor => self.round(item, Rounding::Floor, ".floor()"),
            ItemMethod::Abs => self.abs(item),
            ItemMethod::BigInt => self.cast_integer(item, false),
            ItemMethod::Integer => self.cast_integer(item, true),
            ItemMethod::Boolean => self.cast_boolean(item),
            ItemMethod::Date => self.cast_date(item),
            ItemMethod::Decimal { precision, scale } => self.cast_decimal(item, *precision, *scale),
            ItemMethod::Number => self.cast_number(item),
            ItemMethod::String => self.cast_text(item),
            ItemMethod::DatetimeWithPrecision { kind, precision } => {
                self.cast_datetime(item, *kind, *precision)
            }
            ItemMethod::KeyValue => Err(EvalError::internal(".keyvalue() as a one-item method")),
        }
    }

    // ---- reading the input ----

    /// A status for `method` on `item`, naming the kind of item, as PLK's reasons do: ".double() on a boolean".
    fn on(&self, state: SqlState, method: &'static str, item: Item) -> EvalError {
        match self.kind(item) {
            Ok(kind) => PathStatus::on(state, method, kind).into(),
            Err(e) => e,
        }
    }

    /// The number in a numeric item, or 22036.
    fn num(&self, item: Item, method: &'static str, meter: &mut Meter) -> R<Num> {
        match self.number(item, meter)? {
            Some(n) => Ok(n),
            None => Err(self.on(SqlState::NonNumericItem, method, item)),
        }
    }

    /// A numeric or string item, or 22036 (`JsonPathMethods.kt:159-161`).
    fn num_or_str<'b>(
        &'b self,
        item: Item,
        method: &'static str,
        meter: &mut Meter,
    ) -> R<NumOrStr<'b>>
    where
        'a: 'b,
    {
        match self.val(item, meter)? {
            Val::Num(n) => Ok(NumOrStr::Num(n)),
            Val::Str(s) => Ok(NumOrStr::Str(s)),
            _ => Err(self.on(SqlState::NonNumericItem, method, item)),
        }
    }

    /// A number, or the number a numeric string writes: PLK's `literal` (`JsonPathMethods.kt:172-186`). The string
    /// costs one step per 64 bytes.
    fn numeric(&mut self, item: Item, method: &'static str) -> R<Num> {
        let mut meter = Meter::new();
        let (r, read) = match self.num_or_str(item, method, &mut meter) {
            Ok(NumOrStr::Num(n)) => (Ok(n), 0),
            Ok(NumOrStr::Str(s)) => (numeric_string(s, &mut meter), s.len()),
            Err(e) => (Err(e), 0),
        };
        self.charge(meter)?;
        self.tick_bytes(read)?;
        r
    }

    /// A string item's text, trimmed of spaces, or `state`. The string costs one step per 64 bytes.
    fn string_of<T>(
        &mut self,
        item: Item,
        state: SqlState,
        method: &'static str,
        f: impl FnOnce(&str) -> R<T>,
    ) -> R<T> {
        let mut meter = Meter::new();
        let (r, read) = match self.val(item, &mut meter) {
            // Every caller trims spaces first, so trim before the UTF-8 check, which then reads only the rest.
            Ok(Val::Str(s)) => (as_str(trim_spaces(s)).and_then(f), s.len()),
            Ok(_) => (Err(self.on(state, method, item)), 0),
            Err(e) => (Err(e), 0),
        };
        self.charge(meter)?;
        self.tick_bytes(read)?;
        r
    }

    // ---- the methods ----

    /// GR 11g.ii.6.C.I, `type()`: the name of the item's kind (`JsonPathMethods.kt:136-150`).
    fn type_name(&mut self, item: Item) -> R<Item> {
        let mut meter = Meter::new();
        let name = match self.val(item, &mut meter)? {
            Val::Null => names::NULL,
            Val::Container if self.is_array(item) => names::ARRAY,
            Val::Container => names::OBJECT,
            Val::Num(_) => names::NUMBER,
            Val::Str(_) => names::STRING,
            Val::Bool(_) => names::BOOLEAN,
            Val::Date(_) => names::DATE,
            Val::Time(_) => names::TIME,
            Val::TimeTz(..) => names::TIME_TZ,
            Val::Timestamp(..) => names::TIMESTAMP,
            Val::TimestampTz(..) => names::TIMESTAMP_TZ,
        };
        self.charge(meter)?;
        Ok(Item::name(name))
    }

    /// `size()`: an array's element count. In lax mode any other item is 1, and in strict mode it is 22039.
    fn size(&mut self, item: Item) -> R<Item> {
        match self.container(item).filter(|c| !c.is_object()) {
            Some(a) => i32::try_from(a.len())
                .map(Item::int)
                .map_err(|_| EvalError::internal("an array of more than 2^31 elements")),
            None if self.strict => Err(match self.kind(item) {
                Ok(kind) => PathStatus::on(SqlState::ArrayNotFound, ".size()", kind)
                    .in_strict_mode()
                    .into(),
                Err(e) => e,
            }),
            None => Ok(Item::int(1)),
        }
    }

    /// `CAST(x AS DOUBLE PRECISION)`. A number beyond its range is 22003 (`JsonPathMethods.kt:200-205`).
    fn cast_double(&mut self, item: Item) -> R<Item> {
        let n = self.numeric(item, ".double()")?;
        let mut meter = Meter::new();
        let d = n.to_f64(&mut meter);
        self.charge(meter)?;
        Num::double(d)
            .map(|n| self.num_item(n))
            .unwrap_or_else(|| Err(out_of_range()))
    }

    /// `CEILING(x)` and `FLOOR(x)`: an exact number keeps its type with scale 0 and precision
    /// max(p - s + 1, digits, 1), and a double stays a double (`JsonPathMethods.kt:298-305`).
    fn round(&mut self, item: Item, mode: Rounding, method: &'static str) -> R<Item> {
        let mut meter = Meter::new();
        let n = self.num(item, method, &mut meter);
        let r = n.and_then(|n| match n {
            Num::Int(_) | Num::BigInt(_) => Ok(n),
            Num::Double(d) => {
                let r = if mode == Rounding::Ceiling {
                    d.ceil()
                } else {
                    d.floor()
                };
                Num::double(r).ok_or_else(out_of_range)
            }
            Num::Dec(d) => {
                let r = d.set_scale(0, mode, &mut meter).ok_or_else(out_of_range)?;
                let p = d
                    .precision()
                    .saturating_sub(d.scale())
                    .saturating_add(1)
                    .max(r.digit_count(&mut meter))
                    .max(1);
                r.with_precision(p).map(Num::Dec).ok_or_else(out_of_range)
            }
        });
        self.charge(meter)?;
        let r = r?;
        self.num_item(r)
    }

    /// `ABS(x)`, keeping the type. The most negative INTEGER or BIGINT has no absolute value in its type
    /// (`JsonPathMethods.kt:308-314`).
    fn abs(&mut self, item: Item) -> R<Item> {
        let mut meter = Meter::new();
        let n = self.num(item, ".abs()", &mut meter);
        let r = n.and_then(|n| match n {
            Num::Int(v) => v.checked_abs().map(Num::Int).ok_or_else(out_of_range),
            Num::BigInt(v) => v.checked_abs().map(Num::BigInt).ok_or_else(out_of_range),
            Num::Double(v) => Ok(Num::Double(v.abs())),
            Num::Dec(d) => Ok(Num::Dec(d.abs(&mut meter))),
        });
        self.charge(meter)?;
        let r = r?;
        self.num_item(r)
    }

    /// `CAST(x AS INTEGER)` and `CAST(x AS BIGINT)`: a double truncates, and an exact number rounds half to even,
    /// as PartiQL's `CAST` does (`JsonPathMethods.kt:208-220`). The double is range-checked before any cast.
    fn cast_integer(&mut self, item: Item, int: bool) -> R<Item> {
        let n = self.numeric(item, if int { ".integer()" } else { ".bigint()" })?;
        let mut meter = Meter::new();
        let whole: Option<i128> = match n {
            Num::Int(v) => Some(i128::from(v)),
            Num::BigInt(v) => Some(i128::from(v)),
            // A truncated double in i64's range is exact, and so is its cast. Rust's cast saturates, so check first.
            #[allow(clippy::cast_possible_truncation)]
            Num::Double(d) => {
                let t = d.trunc();
                (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0)
                    .contains(&t)
                    .then(|| i128::from(t as i64))
            }
            Num::Dec(d) => d.round_to_i128(Rounding::HalfEven, &mut meter),
        };
        self.charge(meter)?;
        let item = match whole {
            Some(v) if int => i32::try_from(v).ok().map(Item::int),
            Some(v) => i64::try_from(v).ok().map(Item::bigint),
            None => None,
        };
        item.ok_or_else(out_of_range)
    }

    /// `CAST(x AS DECIMAL(p, s))`, PartiQL's DECIMAL(38, 0) with no precision. A double is first its shortest
    /// decimal, and the value rounds half up once, to the scale (`JsonPathMethods.kt:228-241`).
    fn cast_decimal(&mut self, item: Item, precision: Option<u8>, scale: Option<u8>) -> R<Item> {
        let n = self.numeric(item, ".decimal()")?;
        let (p, s) = match (precision, scale) {
            (None, _) => (DEFAULT_DECIMAL_PRECISION, 0),
            (Some(p), None) => (i64::from(p), 0),
            (Some(p), Some(s)) => (i64::from(p), i64::from(s)),
        };
        let mut meter = Meter::new();
        let r = exact(&n).and_then(|v| {
            let rounded = v.set_scale(s, Rounding::HalfUp, &mut meter)?;
            if rounded.digit_count(&mut meter) > p {
                return None;
            }
            rounded.with_precision(p)
        });
        self.charge(meter)?;
        let r = r.ok_or_else(out_of_range)?;
        self.num_item(Num::Dec(r))
    }

    /// `.number()`: DECIMAL with the precision max(digits, scale, 1) and the scale of the value, with a negative
    /// scale made 0. A double is first its shortest decimal (`JsonPathMethods.kt:251-256`).
    fn cast_number(&mut self, item: Item) -> R<Item> {
        let n = self.numeric(item, ".number()")?;
        let mut meter = Meter::new();
        let r = exact(&n).and_then(|v| {
            let v = if v.scale() < 0 {
                v.set_scale(0, Rounding::Down, &mut meter)?
            } else {
                v
            };
            let p = v.digit_count(&mut meter).max(v.scale()).max(1);
            v.with_precision(p)
        });
        self.charge(meter)?;
        let r = r.ok_or_else(out_of_range)?;
        self.num_item(Num::Dec(r))
    }

    /// `CAST(x AS BOOLEAN)`: a boolean, or `true` or `false` in any case after trimming spaces. Any other item is
    /// 2202V (`JsonPathMethods.kt:259-269`).
    fn cast_boolean(&mut self, item: Item) -> R<Item> {
        let mut meter = Meter::new();
        if let Val::Bool(b) = self.val(item, &mut meter)? {
            return Ok(Item::bool(b));
        }
        self.string_of(item, SqlState::NonBooleanItem, ".boolean()", |s| {
            let t = s.trim_matches(' ');
            let lower = if t.chars().nth(MAX_BOOLEAN_CHARS).is_some() {
                None
            } else {
                Some(t.to_lowercase())
            };
            match lower.as_deref() {
                Some("true") => Ok(Item::bool(true)),
                Some("false") => Ok(Item::bool(false)),
                Some("unknown") => Err(EvalError::not_supported(
                    "'unknown'.boolean() in an SQL/JSON path",
                )),
                _ => Err(PathStatus::new(
                    SqlState::InvalidCharacterValueForCast,
                    "the string is not a boolean",
                )
                .into()),
            }
        })
    }

    /// `.string()`: `CAST(x AS VARCHAR(ML))` with an unbounded ML (IL006), in SQL:2023's text (§6.13 GR 12). A
    /// string is itself, an exact number is its plain digits with its scale, a double is `0E0` or one digit, a
    /// point, digits and an exponent, and a boolean is `TRUE` or `FALSE`. Any other item is 2202X
    /// (`JsonPathMethods.kt:282-295`).
    fn cast_text(&mut self, item: Item) -> R<Item> {
        let mut meter = Meter::new();
        let text = match self.val(item, &mut meter)? {
            Val::Str(_) => return Ok(item),
            Val::Bool(true) => return Ok(Item::name(names::TRUE)),
            Val::Bool(false) => return Ok(Item::name(names::FALSE)),
            Val::Num(Num::Int(v)) => v.to_string(),
            Val::Num(Num::BigInt(v)) => v.to_string(),
            Val::Num(Num::Dec(d)) => {
                // Writing a `BigInt` in decimal costs about the square of its limb count.
                let limbs = u64::try_from(d.digit_count(&mut meter).div_euclid(19))
                    .unwrap_or(u64::MAX)
                    .saturating_add(1);
                meter.charge(limbs.saturating_mul(limbs).saturating_sub(1));
                d.to_string()
            }
            Val::Num(Num::Double(v)) => crate::write::approximate_literal(v)
                .ok_or_else(|| EvalError::internal("a double with no approximate literal"))?,
            _ => return Err(self.on(SqlState::NonStringItem, ".string()", item)),
        };
        self.charge(meter)?;
        self.tick_bytes(text.len())?;
        self.computed(Computed::Str(text.into_boxed_str()))
    }

    /// `CAST(x AS DATE)` from a string (§6.13 GR 14a, `JsonPathMethods.kt:317`).
    fn cast_date(&mut self, item: Item) -> R<Item> {
        let d = self.string_of(item, SqlState::NonDateItem, ".date()", |s| {
            text::parse_date(text::unquote(s, "DATE")).ok_or_else(invalid_datetime)
        })?;
        self.computed(Computed::Datetime(Datetime::Date(d)))
    }

    /// `.time()`, `.time_tz()`, `.timestamp()` and `.timestamp_tz()` (GR 11g.ii.6.C.XVI to XIX), as `CAST` from a
    /// string. A value with a time zone keeps its local fields when cast to a type without one (§6.13 GR 16c)
    /// (`JsonPathMethods.kt:325-350`).
    fn cast_datetime(&mut self, item: Item, kind: DatetimeKind, precision: Option<u8>) -> R<Item> {
        let (time, zoned, method, state) = match kind {
            DatetimeKind::Time => (true, false, ".time()", SqlState::NonTimeItem),
            DatetimeKind::TimeTz => (true, true, ".time_tz()", SqlState::NonTimeItem),
            DatetimeKind::Timestamp => (false, false, ".timestamp()", SqlState::NonTimestampItem),
            DatetimeKind::TimestampTz => {
                (false, true, ".timestamp_tz()", SqlState::NonTimestampItem)
            }
        };
        // SQL has no CAST from a number to a datetime, which GR XVII and XIX would need.
        let mut meter = Meter::new();
        let number = zoned && self.number(item, &mut meter)?.is_some();
        self.charge(meter)?;
        if number {
            return Err(EvalError::not_supported(if time {
                ".time_tz() on a number in an SQL/JSON path"
            } else {
                ".timestamp_tz() on a number in an SQL/JSON path"
            }));
        }
        let p = precision.unwrap_or(if time {
            DEFAULT_TIME_PRECISION
        } else {
            DEFAULT_TIMESTAMP_PRECISION
        });
        let no_zone = || {
            EvalError::not_supported(
                "a datetime string with no time zone cast to a type with one in an SQL/JSON path, which needs \
                 the session's time zone",
            )
        };
        let d = self.string_of(item, state, method, |s| {
            if time {
                let (mut t, offset) =
                    text::parse_time(text::unquote(s, "TIME")).ok_or_else(invalid_datetime)?;
                t.nanosecond = text::truncate_nanos(t.nanosecond, p);
                if !zoned {
                    return Ok(Datetime::Time {
                        time: t,
                        precision: p,
                    });
                }
                Ok(Datetime::TimeTz {
                    time: t,
                    offset_minutes: offset.ok_or_else(no_zone)?,
                    precision: p,
                })
            } else {
                let (date, mut t, offset) = text::parse_timestamp(text::unquote(s, "TIMESTAMP"))
                    .ok_or_else(invalid_datetime)?;
                t.nanosecond = text::truncate_nanos(t.nanosecond, p);
                if !zoned {
                    return Ok(Datetime::Timestamp {
                        date,
                        time: t,
                        precision: p,
                    });
                }
                Ok(Datetime::TimestampTz {
                    date,
                    time: t,
                    offset_minutes: offset.ok_or_else(no_zone)?,
                    precision: p,
                })
            }
        })?;
        self.computed(Computed::Datetime(d))
    }

    /// GR 11g.ii.6.C.VIII, `.keyvalue()`: one object `{"key": k, "value": v, "id": n}` per member, in stored order.
    /// A repeated key is no error, and each member is returned (IA072). The id is an INTEGER from 0, in the order
    /// the call first meets each object (`JsonPathMethods.kt:104-113`). Any other item is 2203C.
    fn key_value_into(&mut self, base: &[Item], out: &mut Buf) -> R<()> {
        for &item in base {
            if let Some(members) = self.key_value_members(item)? {
                let id = self.computed_id(item)?;
                for (name, value) in members {
                    self.key_value(out, Item::name(name), value, id)?;
                }
                continue;
            }
            let Some(obj) = self.container(item).filter(|c| c.is_object()) else {
                return Err(self.on(SqlState::ObjectNotFound, ".keyvalue()", item));
            };
            let id = self.view_id(item)?;
            for i in 0..obj.len() {
                let (key, value) = obj
                    .member(i)
                    .ok_or_else(|| EvalError::internal("a member past its object"))?;
                let key = self.key_item(item, key)?;
                let value = self.child(item, value)?;
                self.key_value(out, key, value, id)?;
            }
        }
        Ok(())
    }

    /// Adds one `.keyvalue()` result, which counts as [`KEYVALUE_COST`] items against the sequence cap.
    fn key_value(&mut self, out: &mut Buf, key: Item, value: Item, id: i32) -> R<()> {
        let max = self.limits.max_sequence_length();
        if out.len().saturating_add(1).saturating_mul(KEYVALUE_COST) > max {
            return Err(EvalError::limit(JsonLimit::PathSequenceLength, max as u64));
        }
        self.tick(1)?;
        let obj = self.computed(Computed::KeyValue {
            key,
            value,
            id,
            own_id: None,
        })?;
        self.push(out, obj)
    }

    /// The key item of a member of the object `parent`, at `span` in its node.
    fn key_item(&self, parent: Item, span: (usize, usize)) -> R<Item> {
        let (offset, _) = parent.span();
        let start = u32::try_from(span.0)
            .ok()
            .and_then(|s| offset.checked_add(s));
        let len = span
            .1
            .checked_sub(span.0)
            .and_then(|l| u32::try_from(l).ok());
        match (start, len) {
            (Some(s), Some(l)) => Ok(Item::key(parent.slot(), s, l)),
            _ => Err(EvalError::internal("a key outside its object")),
        }
    }

    fn new_id(&mut self) -> R<i32> {
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or_else(|| {
            EvalError::not_supported("more than 2^31 objects in one SQL/JSON path call")
        })?;
        Ok(id)
    }

    /// The id of an object of a tape. Its key is the address of the object's node, so one object reached twice,
    /// through any slot, gets one id, as PLK names an object by identity (`JsonPathMethods.kt:57`).
    fn view_id(&mut self, item: Item) -> R<i32> {
        let addr = self
            .view(item)
            .ok_or_else(|| EvalError::internal("a view of a tape that isn't bound"))?
            .as_bytes()
            .as_ptr() as usize;
        if let Some(id) = self.sx.ids.get(&addr) {
            return Ok(*id);
        }
        if self.sx.ids.len() == self.sx.ids.capacity() {
            let want = self.sx.ids.capacity().saturating_mul(2).max(4);
            self.check_arena(self.sx.arena.capacity(), self.sx.arena_bytes, want)?;
            let more = want.saturating_sub(self.sx.ids.len());
            if self.sx.ids.try_reserve(more).is_err() {
                return Err(self.arena_limit());
            }
            self.check_arena(
                self.sx.arena.capacity(),
                self.sx.arena_bytes,
                self.sx.ids.capacity(),
            )?;
        }
        let id = self.new_id()?;
        self.sx.ids.insert(addr, id);
        Ok(id)
    }

    /// The id of an object `.keyvalue()` made, kept in its arena entry. An entry freed at an arena mark takes its
    /// id with it, and the counter never reuses one.
    fn computed_id(&mut self, item: Item) -> R<i32> {
        let index = item
            .arena_index()
            .ok_or_else(|| EvalError::internal("an arena index past the arena"))?;
        if let Some(Computed::KeyValue {
            own_id: Some(id), ..
        }) = self.sx.arena.get(index)
        {
            return Ok(*id);
        }
        let id = self.new_id()?;
        match self.sx.arena.get_mut(index) {
            Some(Computed::KeyValue { own_id, .. }) => {
                *own_id = Some(id);
                Ok(id)
            }
            _ => Err(EvalError::internal("a .keyvalue() object that isn't one")),
        }
    }
}

/// PLK's `literal` on a string: trimmed of spaces, it must be a `<signed numeric literal>`, or it is 22018. One of
/// more than [`MAX_NUMBER_LENGTH`] characters is JSON_LIMIT_EXCEEDED, and one too large for DOUBLE PRECISION is
/// 22003.
fn numeric_string(s: &[u8], meter: &mut Meter) -> R<Num> {
    let t = trim_spaces(s);
    let text = std::str::from_utf8(t)
        .ok()
        .filter(|t| text::is_signed_numeric_literal(t))
        .ok_or_else(|| {
            EvalError::from(PathStatus::new(
                SqlState::InvalidCharacterValueForCast,
                "the string is not a numeric literal",
            ))
        })?;
    // The literal is ASCII, so its length in bytes is its length in UTF-16 units, which PLK counts.
    if text.len() > MAX_NUMBER_LENGTH {
        return Err(EvalError::limit(
            JsonLimit::NumberLength,
            MAX_NUMBER_LENGTH as u64,
        ));
    }
    num::literal(text, meter).map_err(|c| PathStatus::numeric(c).into())
}

/// The bytes without leading and trailing U+0020, as Kotlin's `trim(' ')`. A string can be 5,000,000 spaces, so
/// the scan reads 8 bytes at a time.
fn trim_spaces(s: &[u8]) -> &[u8] {
    const SPACES: &[u8] = b"        ";
    let mut start: usize = 0;
    while s.get(start..start.saturating_add(8)) == Some(SPACES) {
        start = start.saturating_add(8);
    }
    while s.get(start) == Some(&b' ') {
        start = start.saturating_add(1);
    }
    let mut end = s.len();
    while end >= start.saturating_add(8) && s.get(end.saturating_sub(8)..end) == Some(SPACES) {
        end = end.saturating_sub(8);
    }
    while end > start && s.get(end.saturating_sub(1)) == Some(&b' ') {
        end = end.saturating_sub(1);
    }
    s.get(start..end).unwrap_or_default()
}

fn as_str(s: &[u8]) -> R<&str> {
    std::str::from_utf8(s).map_err(|_| EvalError::internal("a string that isn't UTF-8"))
}

/// A number as an exact value, as `JsonPathItems.exact` gives it, with a double as its shortest decimal
/// (`NumberUtils.decimalOf`). Its declared precision doesn't matter to the callers, which count digits.
fn exact(n: &Num) -> Option<Dec> {
    match n {
        // 20 digits hold any i64.
        Num::Int(v) => Dec::from_i128(i128::from(*v), 0, 20),
        Num::BigInt(v) => Dec::from_i128(i128::from(*v), 0, 20),
        Num::Dec(d) => Some(d.clone()),
        Num::Double(d) => Dec::from_f64(*d),
    }
}

fn out_of_range() -> EvalError {
    PathStatus::numeric(crate::num::NumericCause::OutOfRange).into()
}

fn invalid_datetime() -> EvalError {
    PathStatus::new(
        SqlState::InvalidDatetimeFormat,
        "the string is not a valid datetime of the type",
    )
    .into()
}

// The name table must hold `TRUE` and `FALSE` where `names` says, and the member names where
// `KEY_VALUE_NAMES` says.
const _: () = assert!(KEY_VALUE_NAMES[0] == 11 && names::TRUE == 14 && names::FALSE == 15);

#[cfg(test)]
mod tests {
    use super::trim_spaces;

    #[test]
    fn trim_spaces_trims_only_spaces() {
        for (s, t) in [
            ("", ""),
            (" ", ""),
            ("a", "a"),
            ("  a b  ", "a b"),
            ("\ta ", "\ta"),
            ("         x", "x"),
            ("x                 ", "x"),
            ("                ", ""),
        ] {
            assert_eq!(trim_spaces(s.as_bytes()), t.as_bytes(), "{s:?}");
        }
        let long = format!("{}a{}", " ".repeat(1_001), " ".repeat(77));
        assert_eq!(trim_spaces(long.as_bytes()), b"a");
    }
}
