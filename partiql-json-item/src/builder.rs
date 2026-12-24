use std::ops::Range;
use std::sync::Arc;

use crate::error::{BuildError, TapeError};
use crate::item::JsonItem;
use crate::scalar::*;
use crate::tape::*;
use crate::validate::validate_node;
use crate::view::JsonView;
use crate::{
    MAX_DECIMAL_DIGITS, MAX_DECIMAL_PRECISION, MAX_DECIMAL_SCALE, MAX_DEPTH, MAX_TAPE_BYTES,
    TAPE_VERSION,
};

/// The bytes the buffer keeps after the tape's end, so a short string can be copied at a fixed size.
const SPARE: usize = 16;

/// The most bytes [`JsonBuilder::grow`] makes writable past what a write needs.
const GROW_STEP: usize = 1 << 20;

struct Frame {
    /// The container's first byte in the buffer.
    start: usize,
    is_object: bool,
    /// Where this container's offsets start in the builder's offset stack.
    offsets_base: usize,
    /// For an object, whether a key waits for its value.
    key_set: bool,
}

/// Builds one SQL/JSON item at a time. EXPERIMENTAL.
///
/// Write a scalar, or open an array or object with `begin_*`, write its parts, and close it with
/// [`end`](Self::end). In an object, each value follows its [`key`](Self::key). Then [`finish`](Self::finish)
/// returns the item and leaves the builder empty, so it can build the next row's item with the buffers it already
/// has.
///
/// No method panics. Each checks the size and depth caps before it writes, so the tape never passes the size cap.
/// A method that returns an error leaves the builder as it was. [`reset`](Self::reset) drops a partial item.
///
/// The methods a parser calls per node, and their private helpers, are inlined in optimized builds, so the builder's
/// length stays in a register across nodes. Builds with debug assertions only hint at inlining, since a caller that
/// recurses, such as the Ion decoder or the SQL/JSON path evaluator, would otherwise get frames large enough to
/// overflow its stack at the depth cap.
pub struct JsonBuilder {
    /// The tape is `buf[..len]`: the version byte, then the nodes written so far. The bytes after it are room to
    /// write into, and are never read.
    buf: Vec<u8>,
    /// The tape's length. It is apart from the `Vec`'s, so it can stay in a register while a caller that inlines
    /// the builder writes many nodes. A store of tape bytes could otherwise alias the `Vec`'s length, so each write
    /// would load the length the last one stored.
    len: usize,
    frames: Vec<Frame>,
    /// The offsets of the children of every open container, innermost last.
    offsets: Vec<u32>,
    /// Bytes the open containers' offset tables will take, counted against the cap before they are written.
    reserved: usize,
    root_done: bool,
    max_bytes: usize,
    max_depth: usize,
}

impl Default for JsonBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl JsonBuilder {
    /// A builder with the default caps, [`MAX_TAPE_BYTES`] and [`MAX_DEPTH`].
    pub fn new() -> Self {
        Self::with_limits(MAX_TAPE_BYTES, MAX_DEPTH)
    }

    /// A builder with smaller caps. Each is the smaller of the argument and the default.
    pub fn with_limits(max_bytes: usize, max_depth: usize) -> Self {
        JsonBuilder {
            buf: vec![TAPE_VERSION],
            len: 1,
            frames: Vec::new(),
            offsets: Vec::new(),
            reserved: 0,
            root_done: false,
            max_bytes: max_bytes.min(MAX_TAPE_BYTES),
            max_depth: max_depth.min(MAX_DEPTH),
        }
    }

    /// Drops any partial item. The buffers keep their capacity.
    pub fn reset(&mut self) {
        self.len = 1;
        self.frames.clear();
        self.offsets.clear();
        self.reserved = 0;
        self.root_done = false;
    }

    /// Returns the item and leaves the builder empty for the next one. It copies the buffer once.
    pub fn finish(&mut self) -> Result<JsonItem, BuildError> {
        if !self.frames.is_empty() {
            return Err(BuildError::Misuse("an array or object is still open"));
        }
        if !self.root_done {
            return Err(BuildError::Misuse("the item has no value"));
        }
        let item = JsonItem::from_valid_stored(Arc::from(&self.buf[..self.len]));
        self.reset();
        Ok(item)
    }

    /// Checks that a value of `size` bytes may come next and fits under the cap, then records it in its parent.
    /// Nothing is written until every check passes.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn start_value(&mut self, size: usize) -> Result<(), BuildError> {
        let in_array = self.value_allowed()?;
        // A value in an array also adds its offset to the array's table.
        let table = if in_array { 4 } else { 0 };
        self.make_room(size, table)?;
        if in_array {
            let start = self.frames.last().map_or(0, |f| f.start);
            self.offsets.push((self.len - start) as u32);
            self.reserved += 4;
        }
        Ok(())
    }

    /// Checks that a value may come next, and says whether it goes in an array.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn value_allowed(&self) -> Result<bool, BuildError> {
        match self.frames.last() {
            None if self.root_done => Err(BuildError::Misuse("the item already has a value")),
            None => Ok(false),
            Some(f) if f.is_object && !f.key_set => {
                Err(BuildError::Misuse("a value in an object needs a key first"))
            }
            Some(f) => Ok(!f.is_object),
        }
    }

    /// Checks that `size` more bytes, and `table` more reserved bytes, fit under the cap, and grows the buffer.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn make_room(&mut self, size: usize, table: usize) -> Result<(), BuildError> {
        // The cap is far below usize::MAX, so a saturated sum is over it.
        let total = self
            .len
            .saturating_add(self.reserved)
            .saturating_add(size)
            .saturating_add(table);
        if total > self.max_bytes {
            return Err(BuildError::TapeSize {
                max: self.max_bytes,
            });
        }
        // Under the cap, so this can't overflow.
        let room = self.len + size + SPARE;
        if self.buf.len() < room {
            self.grow(room);
        }
        Ok(())
    }

    /// Makes at least `room` bytes writable. The capacity doubles, but never past the cap and its spare bytes, so
    /// growth is amortized. The writable bytes are zero-filled, which commits their pages, so they grow by at most
    /// [`GROW_STEP`] past `room`: a tape that just passes half the cap doesn't commit the whole cap.
    #[cold]
    #[inline(never)]
    fn grow(&mut self, room: usize) {
        if self.buf.capacity() < room {
            let target = room.max(
                self.buf
                    .capacity()
                    .saturating_mul(2)
                    .min(self.max_bytes + SPARE),
            );
            self.buf.reserve_exact(target - self.buf.len());
        }
        let len = self.buf.len();
        let writable = room
            .max(len.saturating_mul(2).min(len + GROW_STEP))
            .min(self.buf.capacity());
        self.buf.resize(writable, 0);
    }

    /// Appends `bytes`, after `make_room` made room for them.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn put(&mut self, bytes: &[u8]) {
        let end = self.len + bytes.len();
        self.buf[self.len..end].copy_from_slice(bytes);
        self.len = end;
    }

    /// Marks the value just written as complete.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn end_value(&mut self) {
        match self.frames.last_mut() {
            None => self.root_done = true,
            Some(f) => f.key_set = false,
        }
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn scalar(&mut self, parts: &[&[u8]]) -> Result<(), BuildError> {
        let size = parts.iter().map(|p| p.len()).sum();
        self.start_value(size)?;
        for p in parts {
            self.put(p);
        }
        self.end_value();
        Ok(())
    }

    /// SQL/JSON null.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn null(&mut self) -> Result<(), BuildError> {
        self.scalar(&[&[TAG_NULL]])
    }

    /// A BOOLEAN.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn bool(&mut self, v: bool) -> Result<(), BuildError> {
        self.scalar(&[&[if v { TAG_TRUE } else { TAG_FALSE }]])
    }

    /// An INTEGER.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn int(&mut self, v: i32) -> Result<(), BuildError> {
        self.scalar(&[&[TAG_INT], &v.to_le_bytes()])
    }

    /// A BIGINT.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn bigint(&mut self, v: i64) -> Result<(), BuildError> {
        self.scalar(&[&[TAG_BIGINT], &v.to_le_bytes()])
    }

    /// A DECIMAL of `mantissa` times 10 to the power of `-scale`. Its precision is its digit count.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn decimal_i128(&mut self, mantissa: i128, scale: u16) -> Result<(), BuildError> {
        self.decimal_u128(mantissa < 0, mantissa.unsigned_abs(), scale, None)
    }

    /// As [`decimal_i128`](Self::decimal_i128), with a declared precision, which must be at least the digit count
    /// (zero has one digit) and at most [`MAX_DECIMAL_PRECISION`].
    pub fn decimal_i128_with_precision(
        &mut self,
        mantissa: i128,
        scale: u16,
        precision: u16,
    ) -> Result<(), BuildError> {
        self.decimal_u128(
            mantissa < 0,
            mantissa.unsigned_abs(),
            scale,
            Some(precision),
        )
    }

    /// A DECIMAL whose unscaled value is the ASCII digits `digits`, which may have leading zeros. Its precision is
    /// its digit count without them. A zero has no sign.
    pub fn decimal_digits(
        &mut self,
        negative: bool,
        digits: &str,
        scale: u16,
    ) -> Result<(), BuildError> {
        self.decimal_str(negative, digits, scale, None)
    }

    /// As [`decimal_digits`](Self::decimal_digits), with a declared precision, which must be at least the digit
    /// count without leading zeros (zero has one digit) and at most [`MAX_DECIMAL_PRECISION`].
    pub fn decimal_digits_with_precision(
        &mut self,
        negative: bool,
        digits: &str,
        scale: u16,
        precision: u16,
    ) -> Result<(), BuildError> {
        self.decimal_str(negative, digits, scale, Some(precision))
    }

    fn decimal_str(
        &mut self,
        negative: bool,
        digits: &str,
        scale: u16,
        precision: Option<u16>,
    ) -> Result<(), BuildError> {
        check_scale(scale)?;
        if digits.is_empty() || !digits.bytes().all(|d| d.is_ascii_digit()) {
            return Err(BuildError::Misuse("decimal digits must be ASCII 0 to 9"));
        }
        let digits = digits.trim_start_matches('0');
        if digits.len() > MAX_DECIMAL_DIGITS {
            return Err(BuildError::DecimalSize {
                what: "digit count",
                max: MAX_DECIMAL_DIGITS,
            });
        }
        if digits.len() <= 38 {
            // At most 38 digits fit a u128 with room to spare.
            let v = digits
                .bytes()
                .fold(0u128, |acc, d| acc * 10 + u128::from(d - b'0'));
            return self.decimal_u128(negative, v, scale, precision);
        }
        let precision = check_precision(precision, digits.len())?;
        self.exact(negative, digits, scale, precision)
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn decimal_u128(
        &mut self,
        negative: bool,
        abs: u128,
        scale: u16,
        precision: Option<u16>,
    ) -> Result<(), BuildError> {
        check_scale(scale)?;
        let digits = digit_count(abs);
        let precision = check_precision(precision, digits)?;
        if abs >= TEN_POW_38 {
            // 39 digits: only an i128 near its limits reaches here.
            return self.exact(negative, &abs.to_string(), scale, precision);
        }
        // Below 10^38, so it fits an i128 either way. A zero has no sign.
        let mantissa = if negative {
            -(abs as i128)
        } else {
            abs as i128
        };
        self.scalar(&[
            &[TAG_DECIMAL],
            &mantissa.to_le_bytes(),
            &scale.to_le_bytes(),
            &precision.to_le_bytes(),
        ])
    }

    /// An EXACT node. `digits` has 39 to 1,000 digits and no leading zero.
    fn exact(
        &mut self,
        negative: bool,
        digits: &str,
        scale: u16,
        precision: u16,
    ) -> Result<(), BuildError> {
        // At most 1,000 digits, so the count fits a u16.
        let n = digits.len() as u16;
        self.scalar(&[
            &[TAG_EXACT, u8::from(negative)],
            &scale.to_le_bytes(),
            &precision.to_le_bytes(),
            &n.to_le_bytes(),
            digits.as_bytes(),
        ])
    }

    /// A DOUBLE PRECISION. NaN and the infinities are refused, and `-0.0` is stored as `0.0`, as PLK's
    /// `DatumDouble` does (`partiql-spi/src/main/java/org/partiql/spi/value/DatumDouble.java:15-20`).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn double(&mut self, v: f64) -> Result<(), BuildError> {
        if !v.is_finite() {
            return Err(BuildError::NonFinite);
        }
        let v = if v == 0.0 { 0.0 } else { v };
        self.scalar(&[&[TAG_DOUBLE], &v.to_bits().to_le_bytes()])
    }

    /// A string.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn string(&mut self, v: &str) -> Result<(), BuildError> {
        self.string_in(v, 0..v.len())
    }

    /// A string, `&text[range]`. It may read the bytes of `text` after `range`, to copy a short string in one
    /// move. A range out of bounds or off a character boundary is a misuse.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn string_in(&mut self, text: &str, range: Range<usize>) -> Result<(), BuildError> {
        let len = self.str_len(text, &range)?;
        self.start_value(5 + range.len())?;
        let l = len.to_le_bytes();
        self.put(&[TAG_STRING, l[0], l[1], l[2], l[3]]);
        self.push_from(text.as_bytes(), range);
        self.end_value();
        Ok(())
    }

    /// The length of `&text[range]` as a `u32`, after checking the range.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn str_len(&self, text: &str, range: &Range<usize>) -> Result<u32, BuildError> {
        if text.get(range.clone()).is_none() {
            return Err(BuildError::Misuse(
                "a string range out of bounds or off a character boundary",
            ));
        }
        u32::try_from(range.len()).map_err(|_| BuildError::TapeSize {
            max: self.max_bytes,
        })
    }

    /// Appends `bytes[range]`, which must be in bounds, after `make_room` made room for it. Up to [`SPARE`] bytes
    /// take one copy of that fixed size, into the buffer's spare bytes, when `bytes` has that many from the start.
    /// A copy of a variable length costs a call and a branch on the length, which is most of what a short string
    /// costs.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn push_from(&mut self, bytes: &[u8], range: Range<usize>) {
        if range.len() <= SPARE {
            if let Some(chunk) = bytes
                .get(range.start..)
                .and_then(<[u8]>::first_chunk::<SPARE>)
            {
                self.buf[self.len..self.len + SPARE].copy_from_slice(chunk);
                self.len += range.len();
                return;
            }
        }
        self.put(&bytes[range]);
    }

    /// A DATE.
    pub fn date(&mut self, d: JsonDate) -> Result<(), BuildError> {
        check_date(&d).map_err(|why| date_error(&d, why))?;
        self.scalar(&[&[TAG_DATE], &date_bytes(&d)])
    }

    /// A TIME, or a TIME WITH TIME ZONE when `offset`, in minutes, is set.
    pub fn time(&mut self, t: JsonTime, offset: Option<i16>) -> Result<(), BuildError> {
        check_time(&t).map_err(BuildError::Datetime)?;
        match offset {
            None => self.scalar(&[&[TAG_TIME], &time_bytes(&t)]),
            Some(o) => {
                check_offset(o).map_err(BuildError::DatetimeRange)?;
                self.scalar(&[&[TAG_TIME_TZ], &time_bytes(&t), &o.to_le_bytes()])
            }
        }
    }

    /// A TIMESTAMP, or a TIMESTAMP WITH TIME ZONE when `offset`, in minutes, is set.
    pub fn timestamp(
        &mut self,
        d: JsonDate,
        t: JsonTime,
        offset: Option<i16>,
    ) -> Result<(), BuildError> {
        check_date(&d).map_err(|why| date_error(&d, why))?;
        check_time(&t).map_err(BuildError::Datetime)?;
        match offset {
            None => self.scalar(&[&[TAG_TIMESTAMP], &date_bytes(&d), &time_bytes(&t)]),
            Some(o) => {
                check_offset(o).map_err(BuildError::DatetimeRange)?;
                self.scalar(&[
                    &[TAG_TIMESTAMP_TZ],
                    &date_bytes(&d),
                    &time_bytes(&t),
                    &o.to_le_bytes(),
                ])
            }
        }
    }

    /// Opens an array. Write its elements, then call [`end`](Self::end).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn begin_array(&mut self) -> Result<(), BuildError> {
        self.begin(TAG_ARRAY)
    }

    /// Opens an object. Write a [`key`](Self::key) and a value for each member, then call [`end`](Self::end).
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn begin_object(&mut self) -> Result<(), BuildError> {
        self.begin(TAG_OBJECT)
    }

    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    fn begin(&mut self, tag: u8) -> Result<(), BuildError> {
        if self.frames.len() >= self.max_depth {
            // A call out of order is a misuse at any depth.
            self.value_allowed()?;
            return Err(BuildError::Depth {
                max: self.max_depth,
            });
        }
        self.start_value(CONTAINER_HEADER)?;
        let start = self.len;
        // The length and count are written when the container ends.
        let mut header = [0; CONTAINER_HEADER];
        header[0] = tag;
        self.put(&header);
        self.frames.push(Frame {
            start,
            is_object: tag == TAG_OBJECT,
            offsets_base: self.offsets.len(),
            key_set: false,
        });
        Ok(())
    }

    /// The key of the next member of the open object.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn key(&mut self, k: &str) -> Result<(), BuildError> {
        self.key_in(k, 0..k.len())
    }

    /// The key `&text[range]` of the next member of the open object. As with [`string_in`](Self::string_in), it
    /// may read the bytes of `text` after `range`.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn key_in(&mut self, text: &str, range: Range<usize>) -> Result<(), BuildError> {
        match self.frames.last() {
            Some(f) if f.is_object && !f.key_set => {}
            Some(f) if f.is_object => {
                return Err(BuildError::Misuse(
                    "a key needs a value before the next key",
                ))
            }
            _ => return Err(BuildError::Misuse("a key is only allowed in an object")),
        }
        let len = self.str_len(text, &range)?;
        // The member's offset goes in the object's table.
        self.make_room(4 + range.len(), 4)?;
        let Some(f) = self.frames.last_mut() else {
            return Err(BuildError::Misuse("a key is only allowed in an object"));
        };
        f.key_set = true;
        self.offsets.push((self.len - f.start) as u32);
        self.reserved += 4;
        self.put(&len.to_le_bytes());
        self.push_from(text.as_bytes(), range);
        Ok(())
    }

    /// Closes the innermost open array or object.
    #[cfg_attr(not(debug_assertions), inline(always))]
    #[cfg_attr(debug_assertions, inline)]
    pub fn end(&mut self) -> Result<(), BuildError> {
        match self.frames.last() {
            None => return Err(BuildError::Misuse("no array or object is open")),
            Some(f) if f.key_set => return Err(BuildError::Misuse("a key has no value")),
            Some(_) => {}
        }
        let Some(f) = self.frames.pop() else {
            return Err(BuildError::Misuse("no array or object is open"));
        };
        let count = self.offsets.len() - f.offsets_base;
        // The table's bytes were reserved as each child started, so they fit.
        self.reserved -= 4 * count;
        // The table was counted against the cap, but the buffer may not have room for it yet.
        let at = self.len;
        let end = at + 4 * count;
        if self.buf.len() < end + SPARE {
            self.grow(end + SPARE);
        }
        for (i, o) in self.offsets[f.offsets_base..].iter().enumerate() {
            let p = at + 4 * i;
            self.buf[p..p + 4].copy_from_slice(&o.to_le_bytes());
        }
        self.len = end;
        self.offsets.truncate(f.offsets_base);
        // Below the cap, so the length and count fit a u32.
        let len = (self.len - f.start) as u32;
        self.buf[f.start + 1..f.start + 5].copy_from_slice(&len.to_le_bytes());
        self.buf[f.start + 5..f.start + 9].copy_from_slice(&(count as u32).to_le_bytes());
        self.end_value();
        Ok(())
    }

    /// Copies an item from a view. It validates the bytes as it copies them, with the depth that is left, so a view
    /// from [`JsonView::from_trusted`] is as checked as any other.
    pub fn item(&mut self, v: JsonView<'_>) -> Result<(), BuildError> {
        let bytes = v.as_bytes();
        // Cheap checks first, so a call in the wrong order or a view over the cap is refused before it is read.
        let in_array = self.value_allowed()?;
        let fits = self
            .len
            .checked_add(self.reserved)
            .and_then(|n| n.checked_add(bytes.len()))
            .and_then(|n| n.checked_add(if in_array { 4 } else { 0 }))
            .is_some_and(|n| n <= self.max_bytes);
        if !fits {
            return Err(BuildError::TapeSize {
                max: self.max_bytes,
            });
        }
        let depth_left = self.max_depth - self.frames.len();
        validate_node(bytes, depth_left).map_err(|e| match e {
            TapeError::Depth { .. } => BuildError::Depth {
                max: self.max_depth,
            },
            e => BuildError::Tape(e),
        })?;
        self.scalar(&[bytes])
    }
}

fn check_scale(scale: u16) -> Result<(), BuildError> {
    if usize::from(scale) > MAX_DECIMAL_SCALE {
        return Err(BuildError::DecimalSize {
            what: "scale",
            max: MAX_DECIMAL_SCALE,
        });
    }
    Ok(())
}

/// The declared precision, or the digit count when none is given.
fn check_precision(precision: Option<u16>, digits: usize) -> Result<u16, BuildError> {
    let p = match precision {
        None => digits,
        Some(p) => usize::from(p),
    };
    if p > MAX_DECIMAL_PRECISION {
        return Err(BuildError::DecimalSize {
            what: "precision",
            max: MAX_DECIMAL_PRECISION,
        });
    }
    if p < digits {
        return Err(BuildError::Misuse(
            "a decimal precision is less than its digit count",
        ));
    }
    Ok(p as u16)
}

fn date_bytes(d: &JsonDate) -> [u8; 4] {
    let y = d.year.to_le_bytes();
    [y[0], y[1], d.month, d.day]
}

fn time_bytes(t: &JsonTime) -> [u8; 7] {
    let n = t.nanosecond.to_le_bytes();
    [t.hour, t.minute, t.second, n[0], n[1], n[2], n[3]]
}

/// The error of a date `check_date` refused for `why`.
fn date_error(d: &JsonDate, why: &'static str) -> BuildError {
    if (crate::MIN_YEAR..=crate::MAX_YEAR).contains(&d.year) {
        BuildError::Datetime(why)
    } else {
        BuildError::DatetimeRange(why)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_commits_at_most_a_step_past_the_tape() {
        let mut b = JsonBuilder::new();
        b.begin_array().expect("open");
        let s = "x".repeat(1000);
        // About 30 MB of tape, in strings of 1,005 bytes and their offsets.
        let mut growths = 0;
        for _ in 0..30_000 {
            let before = b.buf.capacity();
            b.string(&s).expect("under the cap");
            growths += usize::from(b.buf.capacity() != before);
            assert!(b.buf.len() <= b.len + 1005 + GROW_STEP + SPARE);
        }
        // The capacity still doubles.
        assert!(growths <= 32, "{growths}");
        b.end().expect("close");
        assert!(b.buf.len() <= b.len + GROW_STEP + SPARE);
        let item = b.finish().expect("complete");
        assert_eq!(item.len(), Some(30_000));
    }
}
