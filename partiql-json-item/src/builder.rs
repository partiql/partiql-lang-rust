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
/// No method panics. Each checks the size and depth caps before it writes, so the buffer never passes the size cap.
/// A method that returns an error leaves the builder as it was. [`reset`](Self::reset) drops a partial item.
pub struct JsonBuilder {
    /// The version byte, then the nodes written so far.
    buf: Vec<u8>,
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
        self.buf.truncate(1);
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
        let item = JsonItem::from_valid_stored(Arc::from(&self.buf[..]));
        self.reset();
        Ok(item)
    }

    /// Checks that a value of `size` bytes may come next and fits under the cap, then records it in its parent.
    /// Nothing is written until every check passes.
    fn start_value(&mut self, size: usize) -> Result<(), BuildError> {
        let in_array = self.value_allowed()?;
        // A value in an array also adds its offset to the array's table.
        let table = if in_array { 4 } else { 0 };
        self.make_room(size, table)?;
        if in_array {
            let start = self.frames.last().map_or(0, |f| f.start);
            self.offsets.push((self.buf.len() - start) as u32);
            self.reserved += 4;
        }
        Ok(())
    }

    /// Checks that a value may come next, and says whether it goes in an array.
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
    fn make_room(&mut self, size: usize, table: usize) -> Result<(), BuildError> {
        let total = self
            .buf
            .len()
            .checked_add(self.reserved)
            .and_then(|n| n.checked_add(size))
            .and_then(|n| n.checked_add(table))
            .filter(|&n| n <= self.max_bytes)
            .ok_or(BuildError::TapeSize {
                max: self.max_bytes,
            })?;
        if self.buf.capacity() < total {
            // Grow by doubling, but never past the cap.
            let target = total.max(self.buf.capacity().saturating_mul(2).min(self.max_bytes));
            self.buf.reserve_exact(target - self.buf.len());
        }
        Ok(())
    }

    /// Marks the value just written as complete.
    fn end_value(&mut self) {
        match self.frames.last_mut() {
            None => self.root_done = true,
            Some(f) => f.key_set = false,
        }
    }

    fn scalar(&mut self, parts: &[&[u8]]) -> Result<(), BuildError> {
        let size = parts.iter().map(|p| p.len()).sum();
        self.start_value(size)?;
        for p in parts {
            self.buf.extend_from_slice(p);
        }
        self.end_value();
        Ok(())
    }

    /// SQL/JSON null.
    pub fn null(&mut self) -> Result<(), BuildError> {
        self.scalar(&[&[TAG_NULL]])
    }

    pub fn bool(&mut self, v: bool) -> Result<(), BuildError> {
        self.scalar(&[&[if v { TAG_TRUE } else { TAG_FALSE }]])
    }

    /// An INTEGER.
    pub fn int(&mut self, v: i32) -> Result<(), BuildError> {
        self.scalar(&[&[TAG_INT], &v.to_le_bytes()])
    }

    /// A BIGINT.
    pub fn bigint(&mut self, v: i64) -> Result<(), BuildError> {
        self.scalar(&[&[TAG_BIGINT], &v.to_le_bytes()])
    }

    /// A DECIMAL of `mantissa` times 10 to the power of `-scale`. Its precision is its digit count.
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
    pub fn double(&mut self, v: f64) -> Result<(), BuildError> {
        if !v.is_finite() {
            return Err(BuildError::NonFinite);
        }
        let v = if v == 0.0 { 0.0 } else { v };
        self.scalar(&[&[TAG_DOUBLE], &v.to_bits().to_le_bytes()])
    }

    /// A string.
    pub fn string(&mut self, v: &str) -> Result<(), BuildError> {
        let len = u32::try_from(v.len()).map_err(|_| BuildError::TapeSize {
            max: self.max_bytes,
        })?;
        self.scalar(&[&[TAG_STRING], &len.to_le_bytes(), v.as_bytes()])
    }

    /// A DATE.
    pub fn date(&mut self, d: JsonDate) -> Result<(), BuildError> {
        check_date(&d).map_err(BuildError::Datetime)?;
        self.scalar(&[&[TAG_DATE], &date_bytes(&d)])
    }

    /// A TIME, or a TIME WITH TIME ZONE when `offset`, in minutes, is set.
    pub fn time(&mut self, t: JsonTime, offset: Option<i16>) -> Result<(), BuildError> {
        check_time(&t).map_err(BuildError::Datetime)?;
        match offset {
            None => self.scalar(&[&[TAG_TIME], &time_bytes(&t)]),
            Some(o) => {
                check_offset(o).map_err(BuildError::Datetime)?;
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
        check_date(&d).map_err(BuildError::Datetime)?;
        check_time(&t).map_err(BuildError::Datetime)?;
        match offset {
            None => self.scalar(&[&[TAG_TIMESTAMP], &date_bytes(&d), &time_bytes(&t)]),
            Some(o) => {
                check_offset(o).map_err(BuildError::Datetime)?;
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
    pub fn begin_array(&mut self) -> Result<(), BuildError> {
        self.begin(TAG_ARRAY)
    }

    /// Opens an object. Write a [`key`](Self::key) and a value for each member, then call [`end`](Self::end).
    pub fn begin_object(&mut self) -> Result<(), BuildError> {
        self.begin(TAG_OBJECT)
    }

    fn begin(&mut self, tag: u8) -> Result<(), BuildError> {
        if self.frames.len() >= self.max_depth {
            return Err(BuildError::Depth {
                max: self.max_depth,
            });
        }
        self.start_value(CONTAINER_HEADER)?;
        let start = self.buf.len();
        self.buf.push(tag);
        self.buf.extend_from_slice(&[0; CONTAINER_HEADER - 1]);
        self.frames.push(Frame {
            start,
            is_object: tag == TAG_OBJECT,
            offsets_base: self.offsets.len(),
            key_set: false,
        });
        Ok(())
    }

    /// The key of the next member of the open object.
    pub fn key(&mut self, k: &str) -> Result<(), BuildError> {
        match self.frames.last() {
            Some(f) if f.is_object && !f.key_set => {}
            Some(f) if f.is_object => {
                return Err(BuildError::Misuse(
                    "a key needs a value before the next key",
                ))
            }
            _ => return Err(BuildError::Misuse("a key is only allowed in an object")),
        }
        let len = u32::try_from(k.len()).map_err(|_| BuildError::TapeSize {
            max: self.max_bytes,
        })?;
        // The member's offset goes in the object's table.
        self.make_room(4 + k.len(), 4)?;
        let Some(f) = self.frames.last_mut() else {
            return Err(BuildError::Misuse("a key is only allowed in an object"));
        };
        f.key_set = true;
        self.offsets.push((self.buf.len() - f.start) as u32);
        self.reserved += 4;
        self.buf.extend_from_slice(&len.to_le_bytes());
        self.buf.extend_from_slice(k.as_bytes());
        Ok(())
    }

    /// Closes the innermost open array or object.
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
        for o in &self.offsets[f.offsets_base..] {
            self.buf.extend_from_slice(&o.to_le_bytes());
        }
        self.offsets.truncate(f.offsets_base);
        // Below the cap, so the length and count fit a u32.
        let len = (self.buf.len() - f.start) as u32;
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
            .buf
            .len()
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
