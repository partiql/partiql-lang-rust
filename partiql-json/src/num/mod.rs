//! The numbers of SQL/JSON scalars and PartiQL's operators on them, a port of PLK 1.9.0's
//! (`JsonPathEvaluator.kt:456-527` and the `Fn*` operators in `partiql-spi/.../function/builtins/`).
//!
//! - [`Num`] is INTEGER, BIGINT, DECIMAL or DOUBLE PRECISION. A DECIMAL is a [`Dec`], which keeps PLK's declared
//!   precision, because the precision and scale rules of each operator read it.
//! - [`Num::binary`] widens both operands to the wider type, INTEGER < BIGINT < DECIMAL < DOUBLE PRECISION, and runs
//!   that type's operator, as `JsonPathEvaluator.kt:478-527` does.
//! - [`Num::compare`] compares by exact value (SQL:2023 §8.2 GR 2), so the double `0.1e0` is above the decimal
//!   `0.1`.
//!
//! An operator never panics. Overflow is [`NumericCause::OutOfRange`] (SQLSTATE 22003) and division by zero is
//! [`NumericCause::DivisionByZero`] (22012). Rust panics on `i32::MIN / -1` and `i32::MIN % -1` where Kotlin
//! doesn't, so both are checked first: the quotient is out of range, and the remainder is 0, as in PLK.
//!
//! Each operation adds its cost to a [`Meter`]: one step per 64-bit limb of each linear `BigInt` operation, and the
//! product of the limb counts for a multiplication, division, remainder, parse or decimal print. The `i128` and
//! primitive paths cost nothing, as PLK's evaluator charges nothing for an operator.

use std::cmp::Ordering;
use std::fmt;

use num_bigint::{BigInt, Sign};
use partiql_json_item::{JsonDecimal, JsonScalar};

use crate::path::ir::BinaryOp;

mod cmp;
mod dec;
mod int;

#[cfg(test)]
mod tests;

pub use dec::{Dec, MAX_DEC_PRECISION, MAX_DEC_SCALE};

/// The DECIMAL type an INTEGER widens to (`DiadicOperator.kt:40`).
const INTEGER_PRECISION: i64 = 10;

/// The DECIMAL type a BIGINT widens to (`DiadicOperator.kt:42`).
const BIGINT_PRECISION: i64 = 19;

/// The work an operation did beyond constant time: one step per 64-bit limb of a linear `BigInt` operation, and
/// the product of the limb counts for a quadratic one, such as a multiplication. The path
/// evaluator adds it to its budget.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Meter {
    steps: u64,
}

impl Meter {
    /// A meter at zero.
    pub fn new() -> Meter {
        Meter::default()
    }

    /// The steps charged so far.
    pub fn steps(&self) -> u64 {
        self.steps
    }

    pub(crate) fn charge(&mut self, steps: u64) {
        self.steps = self.steps.saturating_add(steps);
    }
}

/// How a value is rounded to a smaller scale, as Java's `RoundingMode` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rounding {
    /// Toward zero.
    Down,
    /// Toward positive infinity.
    Ceiling,
    /// Toward negative infinity.
    Floor,
    /// To the nearer neighbor, and away from zero at a tie.
    HalfUp,
    /// To the nearer neighbor, and to the even one at a tie.
    HalfEven,
}

/// Why a numeric operation failed. Each is an SQL exception condition, which a path reports with its SQLSTATE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum NumericCause {
    /// Numeric value out of range, 22003.
    OutOfRange,
    /// Division by zero, 22012.
    DivisionByZero,
}

impl NumericCause {
    /// The SQLSTATE.
    pub fn sqlstate(&self) -> &'static str {
        match self {
            NumericCause::OutOfRange => "22003",
            NumericCause::DivisionByZero => "22012",
        }
    }
}

impl fmt::Display for NumericCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NumericCause::OutOfRange => f.write_str("a numeric value is out of range"),
            NumericCause::DivisionByZero => f.write_str("division by zero"),
        }
    }
}

impl std::error::Error for NumericCause {}

/// A scalar whose number this version can't read: a numeric type added to SQL/JSON items after it, or a DECIMAL
/// outside [`Dec`]'s bounds. The path evaluator reports it as not supported. A validated tape never holds the
/// second kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct UnsupportedNumber;

impl fmt::Display for UnsupportedNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a numeric SQL/JSON scalar of a type this version doesn't read")
    }
}

impl std::error::Error for UnsupportedNumber {}

/// The number in an SQL/JSON scalar, with its PartiQL type. The variants are named as in
/// [`JsonScalar`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Num {
    /// INTEGER.
    Int(i32),
    /// The SQL type BIGINT, 64 bits. Not `num_bigint::BigInt`.
    BigInt(i64),
    /// DECIMAL(p,s).
    Dec(Dec),
    /// DOUBLE PRECISION. Finite, and never `-0.0`: build one with [`Num::double`]. A NaN built by hand still
    /// compares totally, above every number when its sign is positive and below when negative.
    Double(f64),
}

impl Num {
    /// A DOUBLE PRECISION, with `-0.0` as `0.0`, as PLK's `DatumDouble` stores it. `None` for a double that isn't
    /// finite, which no SQL/JSON scalar holds.
    pub fn double(v: f64) -> Option<Num> {
        v.is_finite().then(|| Num::Double(normal(v)))
    }

    /// The number in a scalar, or `Ok(None)` for a scalar that isn't a number. A DECIMAL keeps the precision the
    /// tape stores. A kind of scalar this version doesn't know is [`UnsupportedNumber`], so a new numeric type is
    /// never mistaken for a non-number.
    pub fn from_scalar(
        s: &JsonScalar<'_>,
        meter: &mut Meter,
    ) -> Result<Option<Num>, UnsupportedNumber> {
        match s {
            JsonScalar::Int(v) => Ok(Some(Num::Int(*v))),
            JsonScalar::BigInt(v) => Ok(Some(Num::BigInt(*v))),
            JsonScalar::Double(v) => Num::double(*v).map(Some).ok_or(UnsupportedNumber),
            JsonScalar::Decimal(d) => from_json_decimal(d, meter).map(|d| Some(Num::Dec(d))),
            JsonScalar::String(_)
            | JsonScalar::Bool(_)
            | JsonScalar::Date(_)
            | JsonScalar::Time(_)
            | JsonScalar::TimeTz(..)
            | JsonScalar::Timestamp(..)
            | JsonScalar::TimestampTz(..) => Ok(None),
            _ => Err(UnsupportedNumber),
        }
    }

    /// The number as DECIMAL: INTEGER as DECIMAL(10,0) and BIGINT as DECIMAL(19,0) (`JsonPathEvaluator.kt:520-524`).
    #[cfg(test)]
    pub(crate) fn to_dec(&self) -> Option<Dec> {
        match self {
            Num::Int(v) => Some(Dec::integer(i64::from(*v), INTEGER_PRECISION)),
            Num::BigInt(v) => Some(Dec::integer(*v, BIGINT_PRECISION)),
            Num::Dec(d) => Some(d.clone()),
            Num::Double(_) => None,
        }
    }

    /// The nearest double, as `BigDecimal.doubleValue()` gives it: correctly rounded, half to even. A DECIMAL beyond
    /// the range of a double is infinite.
    pub fn to_f64(&self, meter: &mut Meter) -> f64 {
        match self {
            Num::Int(v) => f64::from(*v),
            Num::BigInt(v) => *v as f64,
            Num::Dec(d) => cmp::dec_to_f64(d, meter),
            Num::Double(v) => *v,
        }
    }

    /// `+ - * / %` on two numbers, after widening both to the wider of their types (`JsonPathEvaluator.kt:478-500`).
    pub fn binary(op: BinaryOp, a: &Num, b: &Num, meter: &mut Meter) -> Result<Num, NumericCause> {
        use Num::{BigInt as Long, Dec as D, Double, Int};
        let int = |v: i32| Dec::integer(i64::from(v), INTEGER_PRECISION);
        let long = |v: i64| Dec::integer(v, BIGINT_PRECISION);
        match (a, b) {
            (Int(x), Int(y)) => int_op(op, *x, *y).map(Int),
            (Int(x), Long(y)) => int_op(op, i64::from(*x), *y).map(Long),
            (Long(x), Int(y)) => int_op(op, *x, i64::from(*y)).map(Long),
            (Long(x), Long(y)) => int_op(op, *x, *y).map(Long),
            (D(x), D(y)) => dec_op(op, x, y, meter),
            (D(x), Int(y)) => dec_op(op, x, &int(*y), meter),
            (D(x), Long(y)) => dec_op(op, x, &long(*y), meter),
            (Int(x), D(y)) => dec_op(op, &int(*x), y, meter),
            (Long(x), D(y)) => dec_op(op, &long(*x), y, meter),
            (Double(x), y) => double_op(op, *x, y.to_f64(meter)),
            (x, Double(y)) => double_op(op, x.to_f64(meter), *y),
        }
    }

    /// Unary minus. It keeps the type, and a DECIMAL keeps its precision and scale. The most negative INTEGER or
    /// BIGINT has no negation in its type (`JsonPathEvaluator.kt:462-469`).
    pub fn negate(&self, meter: &mut Meter) -> Result<Num, NumericCause> {
        match self {
            Num::Int(v) => v
                .checked_neg()
                .map(Num::Int)
                .ok_or(NumericCause::OutOfRange),
            Num::BigInt(v) => v
                .checked_neg()
                .map(Num::BigInt)
                .ok_or(NumericCause::OutOfRange),
            Num::Dec(d) => Ok(Num::Dec(d.negate(meter))),
            Num::Double(v) => Ok(Num::Double(normal(-v))),
        }
    }

    /// Compares two numbers by exact value (SQL:2023 §8.2 GR 2, `JsonPathEvaluator.kt:554`). PLK converts both to
    /// `BigDecimal`, a double exactly. This port compares without converting where it can: integers as `i64`, a
    /// double with an integer below 2^53 as `f64`, and a double with a decimal by magnitude, then by the decimal's
    /// nearest double, before any `BigInt` work.
    pub fn compare(&self, other: &Num, meter: &mut Meter) -> Ordering {
        use Num::{BigInt as Long, Dec as D, Double, Int};
        let long = |v: &i32| i64::from(*v);
        match (self, other) {
            (Int(a), Int(b)) => a.cmp(b),
            (Int(a), Long(b)) => long(a).cmp(b),
            (Long(a), Int(b)) => a.cmp(&long(b)),
            (Long(a), Long(b)) => a.cmp(b),
            (Double(x), Double(y)) => cmp::cmp_doubles(*x, *y),
            (Double(x), D(d)) => cmp::cmp_double_dec(*x, d, meter),
            (D(d), Double(y)) => cmp::cmp_double_dec(*y, d, meter).reverse(),
            (Double(x), Int(i)) => cmp::cmp_double_int(*x, long(i), meter),
            (Double(x), Long(i)) => cmp::cmp_double_int(*x, *i, meter),
            (Int(i), Double(y)) => cmp::cmp_double_int(*y, long(i), meter).reverse(),
            (Long(i), Double(y)) => cmp::cmp_double_int(*y, *i, meter).reverse(),
            (D(a), D(b)) => cmp::cmp_dec(a, b, meter),
            (D(a), Int(i)) => cmp::cmp_dec(a, &Dec::integer(long(i), INTEGER_PRECISION), meter),
            (D(a), Long(i)) => cmp::cmp_dec(a, &Dec::integer(*i, BIGINT_PRECISION), meter),
            (Int(i), D(b)) => cmp::cmp_dec(&Dec::integer(long(i), INTEGER_PRECISION), b, meter),
            (Long(i), D(b)) => cmp::cmp_dec(&Dec::integer(*i, BIGINT_PRECISION), b, meter),
        }
    }

    /// A subscript's index: the value truncated toward zero (IA073), then clamped to `i64`
    /// (`JsonPathEvaluator.kt:304-313`). For a double, Rust's saturating cast is that clamp.
    pub fn to_index(&self, meter: &mut Meter) -> i64 {
        match self {
            Num::Int(v) => i64::from(*v),
            Num::BigInt(v) => *v,
            Num::Dec(d) => cmp::dec_to_index(d, meter),
            // The saturating cast is the clamp the subscript rule wants.
            #[allow(clippy::cast_possible_truncation)]
            Num::Double(v) => v.trunc() as i64,
        }
    }
}

impl Dec {
    /// An integer as DECIMAL(`precision`,0), as INTEGER and BIGINT widen. `precision` is 10 or 19, which holds
    /// every value of the type.
    fn integer(v: i64, precision: i64) -> Dec {
        Dec {
            unscaled: int::Int::from_i128(i128::from(v)),
            scale: 0,
            precision,
        }
    }

    /// The decimal of a finite double: the fewest significant digits that read back as `v`, and of two with that
    /// many, the nearer (`NumberUtils.kt:44-60`). Trailing zeros are stripped, so `1e23` is `1E+23`, with scale
    /// -23 and precision 1. `None` for a double that isn't finite.
    pub fn from_f64(v: f64) -> Option<Dec> {
        cmp::f64_to_dec(v)
    }
}

/// The number a `<signed numeric literal>` writes, typed as PLK's `JsonTextParser.numberOf` types it
/// (`JsonTextParser.kt:88-101`): DOUBLE PRECISION with an exponent, DECIMAL with a point, and otherwise INTEGER,
/// BIGINT or DECIMAL by size. An exact number keeps every digit, and its precision is its digit count.
///
/// `text` is a signed numeric literal of at most [`MAX_NUMBER_LENGTH`](crate::MAX_NUMBER_LENGTH) characters, such
/// as `-1.5`, `+7`, `.5`, `5.` or `1e3`, which the caller checked. An approximate literal too large for DOUBLE
/// PRECISION is [`NumericCause::OutOfRange`], and one too close to zero is `0.0`.
pub(crate) fn literal(text: &str, meter: &mut Meter) -> Result<Num, NumericCause> {
    if text.contains(['e', 'E']) {
        // Rust's parser accepts a sign, `5.` and `.5`, and rounds correctly, as Java's `toDouble` does.
        let d: f64 = text.parse().map_err(|_| NumericCause::OutOfRange)?;
        return Num::double(d).ok_or(NumericCause::OutOfRange);
    }
    let (negative, unsigned) = match text.as_bytes().first() {
        Some(b'-') => (true, text.get(1..).unwrap_or("")),
        Some(b'+') => (false, text.get(1..).unwrap_or("")),
        _ => (false, text),
    };
    // About 19 digits per limb, and parsing costs about the square of the limb count.
    let limbs = u64::try_from(unsigned.len().div_ceil(19)).unwrap_or(u64::MAX);
    meter.charge(limbs.saturating_mul(limbs));
    if let Some((int, frac)) = unsigned.split_once('.') {
        let digits = format!("{int}{frac}");
        let scale = i64::try_from(frac.len()).map_err(|_| NumericCause::OutOfRange)?;
        let significant = digits.trim_start_matches('0').len().max(1);
        let precision = i64::try_from(significant).map_err(|_| NumericCause::OutOfRange)?;
        return Dec::from_digits(negative, &digits, scale, precision)
            .map(Num::Dec)
            .ok_or(NumericCause::OutOfRange);
    }
    // `integerOf`: INTEGER below 2^31 in magnitude, BIGINT below 2^63, and DECIMAL beyond.
    if let Ok(v) = text.parse::<i64>() {
        return Ok(match i32::try_from(v) {
            Ok(i) => Num::Int(i),
            Err(_) => Num::BigInt(v),
        });
    }
    let significant = unsigned.trim_start_matches('0').len().max(1);
    let precision = i64::try_from(significant).map_err(|_| NumericCause::OutOfRange)?;
    Dec::from_digits(negative, unsigned, 0, precision)
        .map(Num::Dec)
        .ok_or(NumericCause::OutOfRange)
}

fn normal(v: f64) -> f64 {
    if v == 0.0 {
        0.0
    } else {
        v
    }
}

fn from_json_decimal(d: &JsonDecimal<'_>, meter: &mut Meter) -> Result<Dec, UnsupportedNumber> {
    match d {
        JsonDecimal::Small {
            mantissa,
            scale,
            precision,
            ..
        } => Dec::from_i128(*mantissa, i64::from(*scale), i64::from(*precision))
            .ok_or(UnsupportedNumber),
        JsonDecimal::Exact {
            negative,
            digits,
            scale,
            precision,
            ..
        } => {
            // About 19 digits per limb, and parsing costs about the square of the limb count.
            let n = u64::try_from(digits.len().div_ceil(19)).unwrap_or(u64::MAX);
            meter.charge(n.saturating_mul(n));
            let magnitude = BigInt::parse_bytes(digits.as_bytes(), 10).ok_or(UnsupportedNumber)?;
            let sign = if *negative { Sign::Minus } else { Sign::Plus };
            let v = BigInt::from_biguint(sign, magnitude.into_parts().1);
            Dec::from_bigint(v, i64::from(*scale), i64::from(*precision)).ok_or(UnsupportedNumber)
        }
        _ => Err(UnsupportedNumber),
    }
}

/// The DECIMAL operators.
fn dec_op(op: BinaryOp, x: &Dec, y: &Dec, meter: &mut Meter) -> Result<Num, NumericCause> {
    let r = match op {
        BinaryOp::Add => x.add(y, meter),
        BinaryOp::Subtract => x.sub(y, meter),
        BinaryOp::Multiply => x.mul(y, meter),
        BinaryOp::Divide => x.div(y, meter),
        BinaryOp::Modulo => x.rem(y, meter),
    };
    r.map(Num::Dec)
}

/// The integer operators of `FnPlus.kt:54-65`, `FnMinus.kt:58-69`, `FnTimes.kt:47-71`, `FnDivide.kt:47-71` and
/// `FnModulo.kt:42-64`, for INTEGER and BIGINT.
fn int_op<T: CheckedInt>(op: BinaryOp, x: T, y: T) -> Result<T, NumericCause> {
    match op {
        BinaryOp::Add => x.checked_add(y).ok_or(NumericCause::OutOfRange),
        BinaryOp::Subtract => x.checked_sub(y).ok_or(NumericCause::OutOfRange),
        BinaryOp::Multiply => x.checked_mul(y).ok_or(NumericCause::OutOfRange),
        BinaryOp::Divide => {
            if y.is_zero() {
                return Err(NumericCause::DivisionByZero);
            }
            // Only MIN / -1 overflows.
            x.checked_div(y).ok_or(NumericCause::OutOfRange)
        }
        BinaryOp::Modulo => {
            if y.is_zero() {
                return Err(NumericCause::DivisionByZero);
            }
            // MIN % -1 overflows in Rust, and is 0 in Kotlin.
            Ok(x.checked_rem(y).unwrap_or_else(T::zero))
        }
    }
}

trait CheckedInt: Copy {
    fn checked_add(self, y: Self) -> Option<Self>;
    fn checked_sub(self, y: Self) -> Option<Self>;
    fn checked_mul(self, y: Self) -> Option<Self>;
    fn checked_div(self, y: Self) -> Option<Self>;
    fn checked_rem(self, y: Self) -> Option<Self>;
    fn is_zero(self) -> bool;
    fn zero() -> Self;
}

macro_rules! checked_int {
    ($t:ty) => {
        impl CheckedInt for $t {
            fn checked_add(self, y: Self) -> Option<Self> {
                <$t>::checked_add(self, y)
            }
            fn checked_sub(self, y: Self) -> Option<Self> {
                <$t>::checked_sub(self, y)
            }
            fn checked_mul(self, y: Self) -> Option<Self> {
                <$t>::checked_mul(self, y)
            }
            fn checked_div(self, y: Self) -> Option<Self> {
                <$t>::checked_div(self, y)
            }
            fn checked_rem(self, y: Self) -> Option<Self> {
                <$t>::checked_rem(self, y)
            }
            fn is_zero(self) -> bool {
                self == 0
            }
            fn zero() -> Self {
                0
            }
        }
    };
}

checked_int!(i32);
checked_int!(i64);

/// The DOUBLE PRECISION operators. A zero divisor of either sign is division by zero (`FnDivide.kt:141`,
/// `FnModulo.kt:118`), and a result that isn't finite is out of range (`JsonPathEvaluator.kt:497-499`). Rust's `%`
/// truncates, as Kotlin's does.
// IEEE arithmetic doesn't panic or wrap.
#[allow(clippy::arithmetic_side_effects)]
fn double_op(op: BinaryOp, x: f64, y: f64) -> Result<Num, NumericCause> {
    let r = match op {
        BinaryOp::Add => x + y,
        BinaryOp::Subtract => x - y,
        BinaryOp::Multiply => x * y,
        BinaryOp::Divide | BinaryOp::Modulo if y == 0.0 => {
            return Err(NumericCause::DivisionByZero)
        }
        BinaryOp::Divide => x / y,
        BinaryOp::Modulo => x % y,
    };
    Num::double(r).ok_or(NumericCause::OutOfRange)
}
