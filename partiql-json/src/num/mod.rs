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
//! Each operation adds its cost to a [`Meter`]: one step per 64-bit limb of each `BigInt` operation it runs. The
//! `i128` and primitive paths cost nothing, as PLK's evaluator charges nothing for an operator.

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

/// The work an operation did beyond constant time: one step per 64-bit limb of each `BigInt` operation. The path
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

/// The number in an SQL/JSON scalar, with its PartiQL type.
#[derive(Debug, Clone)]
pub enum Num {
    /// INTEGER.
    Int(i32),
    /// BIGINT.
    BigInt(i64),
    /// DECIMAL(p,s).
    Dec(Dec),
    /// DOUBLE PRECISION. Finite, and never `-0.0`: build one with [`Num::double`].
    Double(f64),
}

/// The widening order of `JsonPathEvaluator.kt:503-506`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Int,
    BigInt,
    Dec,
    Double,
}

impl Num {
    /// A DOUBLE PRECISION, with `-0.0` as `0.0`, as PLK's `DatumDouble` stores it. `None` for a double that isn't
    /// finite, which no SQL/JSON scalar holds.
    pub fn double(v: f64) -> Option<Num> {
        v.is_finite().then(|| Num::Double(normal(v)))
    }

    /// The number in a scalar, or `None` for a scalar that isn't a number. A DECIMAL keeps the precision the tape
    /// stores.
    pub fn from_scalar(s: &JsonScalar<'_>, meter: &mut Meter) -> Option<Num> {
        match s {
            JsonScalar::Int(v) => Some(Num::Int(*v)),
            JsonScalar::BigInt(v) => Some(Num::BigInt(*v)),
            JsonScalar::Double(v) => Num::double(*v),
            JsonScalar::Decimal(d) => Some(Num::Dec(from_json_decimal(d, meter)?)),
            _ => None,
        }
    }

    fn rank(&self) -> Rank {
        match self {
            Num::Int(_) => Rank::Int,
            Num::BigInt(_) => Rank::BigInt,
            Num::Dec(_) => Rank::Dec,
            Num::Double(_) => Rank::Double,
        }
    }

    fn to_i64(&self) -> Option<i64> {
        match self {
            Num::Int(v) => Some(i64::from(*v)),
            Num::BigInt(v) => Some(*v),
            _ => None,
        }
    }

    /// The number as DECIMAL: INTEGER as DECIMAL(10,0) and BIGINT as DECIMAL(19,0) (`JsonPathEvaluator.kt:520-524`).
    fn to_dec(&self) -> Option<Dec> {
        match self {
            Num::Int(v) => Dec::from_i128(i128::from(*v), 0, INTEGER_PRECISION),
            Num::BigInt(v) => Dec::from_i128(i128::from(*v), 0, BIGINT_PRECISION),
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
        match a.rank().max(b.rank()) {
            Rank::Int => match (a, b) {
                (Num::Int(x), Num::Int(y)) => int_op(op, *x, *y).map(Num::Int),
                _ => Err(NumericCause::OutOfRange),
            },
            Rank::BigInt => match (a.to_i64(), b.to_i64()) {
                (Some(x), Some(y)) => int_op(op, x, y).map(Num::BigInt),
                _ => Err(NumericCause::OutOfRange),
            },
            Rank::Dec => match (a.to_dec(), b.to_dec()) {
                (Some(x), Some(y)) => {
                    let r = match op {
                        BinaryOp::Add => x.add(&y, meter),
                        BinaryOp::Subtract => x.sub(&y, meter),
                        BinaryOp::Multiply => x.mul(&y, meter),
                        BinaryOp::Divide => x.div(&y, meter),
                        BinaryOp::Modulo => x.rem(&y, meter),
                    };
                    r.map(Num::Dec)
                }
                _ => Err(NumericCause::OutOfRange),
            },
            Rank::Double => double_op(op, a.to_f64(meter), b.to_f64(meter)),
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
        match (self, other) {
            (Num::Double(x), Num::Double(y)) => x.partial_cmp(y).unwrap_or(Ordering::Equal),
            (Num::Double(x), Num::Dec(d)) => cmp::cmp_double_dec(*x, d, meter),
            (Num::Dec(d), Num::Double(y)) => cmp::cmp_double_dec(*y, d, meter).reverse(),
            (Num::Double(x), n) => cmp::cmp_double_int(*x, n.to_i64().unwrap_or(0), meter),
            (n, Num::Double(y)) => {
                cmp::cmp_double_int(*y, n.to_i64().unwrap_or(0), meter).reverse()
            }
            (Num::Dec(a), b) | (b, Num::Dec(a)) if matches!(b, Num::Int(_) | Num::BigInt(_)) => {
                let o = b
                    .to_dec()
                    .map_or(Ordering::Equal, |b| cmp::cmp_dec(a, &b, meter));
                if matches!(self, Num::Dec(_)) {
                    o
                } else {
                    o.reverse()
                }
            }
            (Num::Dec(a), Num::Dec(b)) => cmp::cmp_dec(a, b, meter),
            (a, b) => a.to_i64().cmp(&b.to_i64()),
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
    /// The decimal of a finite double: the fewest significant digits that read back as `v`, and of two with that
    /// many, the nearer (`NumberUtils.kt:44-60`). Trailing zeros are stripped, so `1e23` is `1E+23`, with scale
    /// -23 and precision 1. `None` for a double that isn't finite.
    pub fn from_f64(v: f64) -> Option<Dec> {
        cmp::f64_to_dec(v)
    }
}

fn normal(v: f64) -> f64 {
    if v == 0.0 {
        0.0
    } else {
        v
    }
}

fn from_json_decimal(d: &JsonDecimal<'_>, meter: &mut Meter) -> Option<Dec> {
    match d {
        JsonDecimal::Small {
            mantissa,
            scale,
            precision,
            ..
        } => Dec::from_i128(*mantissa, i64::from(*scale), i64::from(*precision)),
        JsonDecimal::Exact {
            negative,
            digits,
            scale,
            precision,
            ..
        } => {
            // About 19 digits per limb.
            meter.charge(u64::try_from(digits.len().div_ceil(19)).unwrap_or(u64::MAX));
            let magnitude = BigInt::parse_bytes(digits.as_bytes(), 10)?;
            let sign = if *negative { Sign::Minus } else { Sign::Plus };
            let v = BigInt::from_biguint(sign, magnitude.into_parts().1);
            Dec::from_bigint(v, i64::from(*scale), i64::from(*precision))
        }
        _ => None,
    }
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
