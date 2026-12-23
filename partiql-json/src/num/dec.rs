//! DECIMAL: an exact number with a declared precision, and PLK's operators on it.

use std::fmt;

use num_bigint::{BigInt, Sign};

use super::int::Int;
use super::{Meter, NumericCause, Rounding};

/// The largest declared precision a [`Dec`] may have. It is far above the tape's cap of 1,000
/// ([`partiql_json_item::MAX_DECIMAL_PRECISION`]), so every value a path reads or computes fits, and it keeps every
/// precision and scale formula far from `i64` overflow.
pub const MAX_DEC_PRECISION: i64 = 1 << 16;

/// The largest scale, in magnitude, a [`Dec`] may have. A product's scale can reach the sum of two precisions, so
/// this is more than twice [`MAX_DEC_PRECISION`].
pub const MAX_DEC_SCALE: i64 = 1 << 18;

/// The precision cap of PartiQL's DECIMAL operators (`FnPlus.kt:122`).
const MAX_RESULT_PRECISION: i64 = 38;

/// The least scale of a DECIMAL quotient (`FnDivide.kt:116`).
const MIN_DIVIDE_SCALE: i64 = 6;

/// An exact number: an unscaled value times 10 to the power of minus the scale, with PLK's declared precision.
///
/// The declared precision is `p` in DECIMAL(p,s). It is at least the digit count of the unscaled value, where zero
/// has one digit, and it is not always equal to it: `1 + 1.5` is DECIMAL(12,1) (`JsonPathEvaluatorTest.kt:175`).
/// It feeds the precision and scale rules of the next operator, so a `Dec` keeps it.
///
/// The scale may exceed the precision, as in DECIMAL(1,2) for `0.05`, and may be negative, as for the decimal of
/// the double `1e23`. The unscaled value is an `i128`, or a shared `BigInt` when it doesn't fit, so a clone is
/// cheap.
#[derive(Clone, Debug)]
pub struct Dec {
    pub(crate) unscaled: Int,
    pub(crate) scale: i64,
    pub(crate) precision: i64,
}

impl Dec {
    /// A decimal of `unscaled` times 10^-`scale`, with declared precision `precision`. `None` when the precision is
    /// below 1, below the digit count of `unscaled`, or above [`MAX_DEC_PRECISION`], or the scale is beyond
    /// [`MAX_DEC_SCALE`].
    pub fn from_i128(unscaled: i128, scale: i64, precision: i64) -> Option<Dec> {
        Dec::checked(Int::from_i128(unscaled), scale, precision)
    }

    /// As [`from_i128`](Self::from_i128), for an unscaled value of any size written as the ASCII digits `digits`,
    /// which may have leading zeros. `None` also for an empty string or a character that isn't a digit.
    pub fn from_digits(negative: bool, digits: &str, scale: i64, precision: i64) -> Option<Dec> {
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        // Check the length before parsing, which takes more than linear time. All zeros is zero, one digit.
        let digits = match digits.trim_start_matches('0') {
            "" => "0",
            d => d,
        };
        if i64::try_from(digits.len()).map_or(true, |n| n > precision.min(MAX_DEC_PRECISION)) {
            return None;
        }
        let magnitude = BigInt::parse_bytes(digits.as_bytes(), 10)?;
        let sign = if negative { Sign::Minus } else { Sign::Plus };
        Dec::from_bigint(
            BigInt::from_biguint(sign, magnitude.into_parts().1),
            scale,
            precision,
        )
    }

    /// As [`from_i128`](Self::from_i128), for an unscaled value of any size.
    pub(crate) fn from_bigint(unscaled: BigInt, scale: i64, precision: i64) -> Option<Dec> {
        Dec::checked(Int::from_big(unscaled), scale, precision)
    }

    fn checked(unscaled: Int, scale: i64, precision: i64) -> Option<Dec> {
        if !(1..=MAX_DEC_PRECISION).contains(&precision)
            || !(-MAX_DEC_SCALE..=MAX_DEC_SCALE).contains(&scale)
        {
            return None;
        }
        // The digit count is bounded by the precision check only after it is counted, so charge nothing here: a
        // constructor's caller already paid to build the value.
        let digits = unscaled.digits(&mut Meter::new());
        if i64::try_from(digits).map_or(true, |d| d > precision) {
            return None;
        }
        Some(Dec {
            unscaled,
            scale,
            precision,
        })
    }

    /// The number of digits after the decimal point. Negative for a value with zeros left of it, as `1E+23`.
    pub fn scale(&self) -> i64 {
        self.scale
    }

    /// The declared precision.
    pub fn precision(&self) -> i64 {
        self.precision
    }

    /// -1, 0 or 1, as the value is negative, zero or positive.
    pub fn signum(&self) -> i32 {
        self.unscaled.signum()
    }

    /// Whether the value is zero, at any scale.
    pub fn is_zero(&self) -> bool {
        self.unscaled.is_zero()
    }

    /// The unscaled value, when it fits an `i128`.
    pub fn unscaled_i128(&self) -> Option<i128> {
        self.unscaled.to_i128()
    }

    /// The unscaled value in decimal digits, with a `-` when it is negative. Like `Display`, it charges no
    /// [`Meter`]: a value past `i128` takes time quadratic in its digits.
    pub fn unscaled_string(&self) -> String {
        self.unscaled.to_big(&mut Meter::new()).to_string()
    }

    /// The unscaled value.
    #[cfg(test)]
    pub(crate) fn unscaled(&self) -> BigInt {
        self.unscaled.to_big(&mut Meter::new())
    }

    /// A DECIMAL node's fields, read from a tape the validator checked: at most 38 digits, and a precision of at
    /// least the digit count. The path evaluator reads them without counting the digits again.
    pub(crate) fn from_tape(mantissa: i128, scale: u16, precision: u16) -> Dec {
        Dec {
            unscaled: Int::from_i128(mantissa),
            scale: i64::from(scale),
            precision: i64::from(precision),
        }
    }

    /// The bytes the value holds outside the `Dec` itself: none for an `i128`, and the limbs and header of a
    /// `BigInt`. The path evaluator counts them against its arena cap.
    pub(crate) fn heap_bytes(&self) -> usize {
        match &self.unscaled {
            Int::Small(_) => 0,
            Int::Big(b) => usize::try_from(super::int::limbs(b))
                .unwrap_or(usize::MAX)
                .saturating_mul(8)
                .saturating_add(32),
        }
    }

    /// The number of digits of the unscaled value, where zero has one: `BigDecimal.precision()`.
    pub fn digits(&self) -> u64 {
        self.unscaled.digits(&mut Meter::new())
    }

    /// This value as DECIMAL(`precision`, `scale`), as PLK's `Datum.decimal(value, precision, scale)` makes it
    /// (`Datum.java:678-685`): rounded to `precision` significant digits, half up, then set to `scale`, half up.
    /// Rounding twice is PLK's behavior. More than `precision` digits after that is
    /// [`NumericCause::OutOfRange`], as is a precision or scale beyond the limits of [`Dec`].
    pub fn fit(&self, precision: i64, scale: i64, meter: &mut Meter) -> Result<Dec, NumericCause> {
        if precision > MAX_DEC_PRECISION {
            return Err(NumericCause::OutOfRange);
        }
        fit(self.unscaled.clone(), self.scale, precision, scale, meter)
    }

    /// The same value with the opposite sign, keeping its precision and scale (`JsonPathEvaluator.kt:468`).
    pub fn negate(&self, meter: &mut Meter) -> Dec {
        Dec {
            unscaled: self.unscaled.neg(meter),
            scale: self.scale,
            precision: self.precision,
        }
    }

    /// The same value at scale `scale`, as `BigDecimal.setScale(scale, mode)` gives it: exact when the scale grows,
    /// and rounded with `mode` when it shrinks. Its declared precision is its digit count, as
    /// `BigDecimal.precision()` counts it. `None` for a scale beyond [`MAX_DEC_SCALE`] or a result of more than
    /// [`MAX_DEC_PRECISION`] digits.
    pub(crate) fn set_scale(&self, scale: i64, mode: Rounding, meter: &mut Meter) -> Option<Dec> {
        if !(-MAX_DEC_SCALE..=MAX_DEC_SCALE).contains(&scale) {
            return None;
        }
        let u = if scale >= self.scale {
            let k = scale.saturating_sub(self.scale).unsigned_abs();
            // Growing the scale adds k digits to a nonzero value, so check the length before multiplying.
            let digits = self.unscaled.digits(meter);
            if !self.is_zero() && digits.saturating_add(k) > MAX_DEC_PRECISION.unsigned_abs() {
                return None;
            }
            self.unscaled.mul_pow10(k, meter)
        } else {
            let k = self.scale.saturating_sub(scale).unsigned_abs();
            self.unscaled.div_pow10_round(k, mode, meter)
        };
        let precision = i64::try_from(u.digits(meter)).ok()?;
        Dec::checked(u, scale, precision)
    }

    /// The same value with declared precision `precision`. `None` when it is below the digit count or outside 1 to
    /// [`MAX_DEC_PRECISION`].
    pub(crate) fn with_precision(&self, precision: i64) -> Option<Dec> {
        Dec::checked(self.unscaled.clone(), self.scale, precision)
    }

    /// The absolute value, keeping the precision and scale.
    pub(crate) fn abs(&self, meter: &mut Meter) -> Dec {
        if self.signum() < 0 {
            self.negate(meter)
        } else {
            self.clone()
        }
    }

    /// The value rounded to an integer with `mode`, when that fits an `i128`. It divides once and counts no digits,
    /// so `.integer()` on an ordinary DECIMAL costs one `i128` division.
    pub(crate) fn round_to_i128(&self, mode: Rounding, meter: &mut Meter) -> Option<i128> {
        if self.scale >= 0 {
            return self
                .unscaled
                .div_pow10_round(self.scale.unsigned_abs(), mode, meter)
                .to_i128();
        }
        // A value of more than 39 integer digits is beyond i128 whatever they are.
        if self.adjusted(meter) > 39 {
            return None;
        }
        self.unscaled
            .mul_pow10(self.scale.unsigned_abs(), meter)
            .to_i128()
    }

    /// The number of digits of the unscaled value, where zero has one, charging `meter` for a big one.
    pub(crate) fn digit_count(&self, meter: &mut Meter) -> i64 {
        i64::try_from(self.unscaled.digits(meter)).unwrap_or(i64::MAX)
    }

    /// The value with its unscaled value at `scale`, which is at least the value's own scale. Exact.
    fn aligned(&self, scale: i64, meter: &mut Meter) -> Int {
        let k = u64::try_from(scale.saturating_sub(self.scale)).unwrap_or(0);
        self.unscaled.mul_pow10(k, meter)
    }

    /// The digit count minus the scale: a nonzero value is at least 10^(a-1) and below 10^a in magnitude.
    pub(crate) fn adjusted(&self, meter: &mut Meter) -> i64 {
        let digits = i64::try_from(self.unscaled.digits(meter)).unwrap_or(i64::MAX);
        digits.saturating_sub(self.scale)
    }

    /// `+` on two DECIMALs (`FnPlus.kt:99-125`).
    pub(crate) fn add(&self, other: &Dec, meter: &mut Meter) -> Result<Dec, NumericCause> {
        let (p, s) = plus_precision_scale(self, other);
        let scale = self.scale.max(other.scale);
        let sum = self
            .aligned(scale, meter)
            .add(&other.aligned(scale, meter), meter);
        fit(sum, scale, p, s, meter)
    }

    /// `-` on two DECIMALs (`FnMinus.kt:157-165`). Its precision and scale rule is that of `+`.
    pub(crate) fn sub(&self, other: &Dec, meter: &mut Meter) -> Result<Dec, NumericCause> {
        let (p, s) = plus_precision_scale(self, other);
        let scale = self.scale.max(other.scale);
        let diff = self
            .aligned(scale, meter)
            .sub(&other.aligned(scale, meter), meter);
        fit(diff, scale, p, s, meter)
    }

    /// `*` on two DECIMALs (`FnTimes.kt:88-104`): p = p1 + p2 + 1 and s = s1 + s2, then capped.
    pub(crate) fn mul(&self, other: &Dec, meter: &mut Meter) -> Result<Dec, NumericCause> {
        let p = self
            .precision
            .saturating_add(other.precision)
            .saturating_add(1);
        let s = self.scale.saturating_add(other.scale);
        let (p, s) = cap(p, s);
        let product = self.unscaled.mul(&other.unscaled, meter);
        fit(product, self.scale.saturating_add(other.scale), p, s, meter)
    }

    /// `/` on two DECIMALs (`FnDivide.kt:84-124`): the quotient at the result's scale, half up, then [`Dec::fit`].
    pub(crate) fn div(&self, other: &Dec, meter: &mut Meter) -> Result<Dec, NumericCause> {
        if other.is_zero() {
            return Err(NumericCause::DivisionByZero);
        }
        let (p, s) = divide_precision_scale(self, other);
        // a / b at scale s is u1 * 10^(s2 - s1 + s) / u2.
        let k = other.scale.saturating_sub(self.scale).saturating_add(s);
        let magnitude = k.unsigned_abs();
        let quotient = if k >= 0 {
            self.unscaled
                .mul_pow10(magnitude, meter)
                .div_half_up(&other.unscaled, meter)
        } else {
            let divisor = other.unscaled.mul_pow10(magnitude, meter);
            self.unscaled.div_half_up(&divisor, meter)
        };
        fit(quotient, s, p, s, meter)
    }

    /// `%` on two DECIMALs (`FnModulo.kt:79-103`): the remainder of truncating division, with the sign of the
    /// dividend, as `BigDecimal.remainder`.
    pub(crate) fn rem(&self, other: &Dec, meter: &mut Meter) -> Result<Dec, NumericCause> {
        if other.is_zero() {
            return Err(NumericCause::DivisionByZero);
        }
        let (p1, s1, p2, s2) = (self.precision, self.scale, other.precision, other.scale);
        let p = p1
            .saturating_sub(s1)
            .min(p2.saturating_sub(s2))
            .saturating_add(s1.max(s2));
        let (p, s) = cap(p, s1.max(s2));
        let scale = s1.max(s2);
        let r = self
            .aligned(scale, meter)
            .rem(&other.aligned(scale, meter), meter);
        fit(r, scale, p, s, meter)
    }
}

/// The precision capped at 38, and the scale at the uncapped precision, as the `+`, `-`, `*` and `%` rules do
/// (`FnPlus.kt:122-124`).
fn cap(p: i64, s: i64) -> (i64, i64) {
    (p.min(MAX_RESULT_PRECISION), s.min(p))
}

/// p = max(s1, s2) + max(p1 - s1, p2 - s2) + 1 and s = max(s1, s2), then capped (`FnPlus.kt:117-125`).
fn plus_precision_scale(a: &Dec, b: &Dec) -> (i64, i64) {
    let (p1, s1, p2, s2) = (a.precision, a.scale, b.precision, b.scale);
    let p = s1
        .max(s2)
        .saturating_add(p1.saturating_sub(s1).max(p2.saturating_sub(s2)))
        .saturating_add(1);
    cap(p, s1.max(s2))
}

/// `FnDivide.kt:110-124`. With s = max(6, s1 + p2 + 1) and p = p1 - s1 + s2 + s: if p is at most 38 the scale is
/// s. Otherwise the precision is 38, and the scale is min(s, 38 - (p - s)) when that is at least 6, and 6 when it
/// isn't. Last, the scale is capped at the capped precision.
fn divide_precision_scale(a: &Dec, b: &Dec) -> (i64, i64) {
    let (p1, s1, p2, s2) = (a.precision, a.scale, b.precision, b.scale);
    let s = MIN_DIVIDE_SCALE.max(s1.saturating_add(p2).saturating_add(1));
    let p = p1.saturating_sub(s1).saturating_add(s2).saturating_add(s);
    let capped = p.min(MAX_RESULT_PRECISION);
    let remaining = MAX_RESULT_PRECISION.saturating_sub(p.saturating_sub(s));
    let scale = if p <= MAX_RESULT_PRECISION {
        s
    } else if remaining >= MIN_DIVIDE_SCALE {
        s.min(remaining)
    } else {
        MIN_DIVIDE_SCALE
    };
    (capped, scale.min(capped))
}

/// `Datum.decimal(value, p, s)` for the value `unscaled` times 10^-`scale` (`Datum.java:678-685`):
/// 1. round to `p` significant digits, half up (`BigDecimal.round(new MathContext(p))`);
/// 2. set the scale to `s`, half up;
/// 3. more than `p` digits is out of range.
///
/// A precision below 1 is out of range: `MathContext(0)` doesn't round, and then any value has too many digits.
pub(crate) fn fit(
    unscaled: Int,
    scale: i64,
    p: i64,
    s: i64,
    meter: &mut Meter,
) -> Result<Dec, NumericCause> {
    if p < 1 || !(-MAX_DEC_SCALE..=MAX_DEC_SCALE).contains(&s) {
        return Err(NumericCause::OutOfRange);
    }
    let digits = |u: &Int, meter: &mut Meter| i64::try_from(u.digits(meter)).unwrap_or(i64::MAX);
    let (mut u, mut e) = (unscaled, scale);
    // 1. Round to p significant digits. A carry can make p + 1 digits, as 9.96 to 2 digits is 10.0, and then
    // BigDecimal drops the last digit, a zero, so that 10.0 is 10.
    let d = digits(&u, meter);
    if d > p {
        let drop = d.saturating_sub(p);
        u = u.div_pow10_round(drop.unsigned_abs(), Rounding::HalfUp, meter);
        e = e.saturating_sub(drop);
        if digits(&u, meter) > p {
            u = u.div_pow10_round(1, Rounding::Down, meter);
            e = e.saturating_sub(1);
        }
    }
    // 2. Set the scale to s. Growing it adds exactly s - e digits, so a value that would end up too long is out
    // of range before the multiplication is done.
    if s >= e {
        let k = s.saturating_sub(e);
        if !u.is_zero() && digits(&u, meter).saturating_add(k) > p {
            return Err(NumericCause::OutOfRange);
        }
        u = u.mul_pow10(k.unsigned_abs(), meter);
    } else {
        u = u.div_pow10_round(e.saturating_sub(s).unsigned_abs(), Rounding::HalfUp, meter);
    }
    // 3. Rounding up in step 2 can add a digit: 9.96 at precision 2 and scale 1 is 10.0.
    if digits(&u, meter) > p {
        return Err(NumericCause::OutOfRange);
    }
    Ok(Dec {
        unscaled: u,
        scale: s,
        precision: p,
    })
}

/// The value in plain digits with its scale, as `BigDecimal.toPlainString()`: `1.50`, `-0.05`, `100` for `1E+2`.
/// It charges no [`Meter`]. The path evaluator prints a number through a metered function instead.
impl fmt::Display for Dec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // An `i128` prints without building a `BigInt`.
        let digits = match self.unscaled.to_i128() {
            Some(v) => v.unsigned_abs().to_string(),
            None => self
                .unscaled
                .to_big(&mut Meter::new())
                .magnitude()
                .to_string(),
        };
        if self.signum() < 0 {
            f.write_str("-")?;
        }
        if self.scale <= 0 {
            f.write_str(&digits)?;
            if !self.is_zero() {
                for _ in 0..self.scale.unsigned_abs() {
                    f.write_str("0")?;
                }
            }
            return Ok(());
        }
        let scale = usize::try_from(self.scale).unwrap_or(usize::MAX);
        if digits.len() > scale {
            let (int, frac) = digits.split_at(digits.len().saturating_sub(scale));
            write!(f, "{int}.{frac}")
        } else {
            f.write_str("0.")?;
            for _ in digits.len()..scale {
                f.write_str("0")?;
            }
            f.write_str(&digits)
        }
    }
}
