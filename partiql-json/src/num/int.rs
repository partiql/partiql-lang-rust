//! The unscaled value of a DECIMAL: an `i128`, or a `BigInt` when it doesn't fit.
//!
//! Every operation takes the `i128` path when both operands fit and the result can't overflow, and falls back to
//! `BigInt` otherwise. A `BigInt` addition, subtraction or comparison charges the [`Meter`] one step per 64-bit limb
//! of its operands. A multiplication, division or remainder charges the product of the two limb counts, the cost of
//! the schoolbook method.

// `BigInt` arithmetic can't overflow. Its only panic is division by zero, and every division here has a nonzero
// divisor: a power of ten, or a divisor the caller checked.
#![allow(clippy::arithmetic_side_effects)]

use std::cmp::Ordering;
use std::sync::Arc;

use num_bigint::BigInt;
use num_traits::{Signed, ToPrimitive, Zero};

use super::{Meter, Rounding};

/// 10^0 to 10^38, every power of ten an `i128` holds.
// A const block can't use `get`, and the loop stays in bounds.
#[allow(clippy::indexing_slicing)]
const POW10: [i128; 39] = {
    let mut t = [1i128; 39];
    let mut i = 1;
    while i < 39 {
        t[i] = t[i - 1] * 10;
        i += 1;
    }
    t
};

/// 10^k as an `i128`, for k up to 38.
fn pow10_small(k: u64) -> Option<i128> {
    usize::try_from(k).ok().and_then(|k| POW10.get(k).copied())
}

/// 10^k as a `BigInt`.
pub(crate) fn pow10_big(k: u64, meter: &mut Meter) -> BigInt {
    match pow10_small(k) {
        Some(p) => BigInt::from(p),
        None => {
            // 10^k has about k / 19 limbs, and squaring up to it costs about the square of that.
            let n = k / 19 + 1;
            meter.charge(n.saturating_mul(n));
            // A u32 exponent covers every scale a Dec can have.
            BigInt::from(10u8).pow(u32::try_from(k).unwrap_or(u32::MAX))
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Makes every operation on this thread take the `BigInt` path, so a test can check both paths agree.
    pub(crate) static FORCE_BIG: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn force_big() -> bool {
    FORCE_BIG.with(std::cell::Cell::get)
}

#[cfg(not(test))]
#[inline(always)]
fn force_big() -> bool {
    false
}

/// An integer of any size. `Big` holds only values outside `i128`, except under `FORCE_BIG` in tests.
#[derive(Clone, Debug)]
pub(crate) enum Int {
    Small(i128),
    Big(Arc<BigInt>),
}

pub(crate) fn limbs(v: &BigInt) -> u64 {
    v.bits().div_ceil(64).max(1)
}

impl Int {
    pub(crate) const ZERO: Int = Int::Small(0);

    pub(crate) fn from_i128(v: i128) -> Int {
        if force_big() {
            Int::Big(Arc::new(BigInt::from(v)))
        } else {
            Int::Small(v)
        }
    }

    pub(crate) fn from_big(v: BigInt) -> Int {
        match v.to_i128() {
            Some(s) if !force_big() => Int::Small(s),
            _ => Int::Big(Arc::new(v)),
        }
    }

    /// The value as a `BigInt`, charging for a copy of a big one.
    pub(crate) fn to_big(&self, meter: &mut Meter) -> BigInt {
        match self {
            Int::Small(v) => BigInt::from(*v),
            Int::Big(b) => {
                meter.charge(limbs(b));
                BigInt::clone(b)
            }
        }
    }

    pub(crate) fn to_i128(&self) -> Option<i128> {
        match self {
            Int::Small(v) => Some(*v),
            Int::Big(b) => b.to_i128(),
        }
    }

    pub(crate) fn is_zero(&self) -> bool {
        match self {
            Int::Small(v) => *v == 0,
            Int::Big(b) => b.is_zero(),
        }
    }

    pub(crate) fn signum(&self) -> i32 {
        match self {
            Int::Small(v) => v.signum() as i32,
            Int::Big(b) => {
                if b.is_negative() {
                    -1
                } else if b.is_zero() {
                    0
                } else {
                    1
                }
            }
        }
    }

    /// The number of decimal digits of the magnitude. Zero has one, as `BigDecimal.precision()` counts it.
    pub(crate) fn digits(&self, meter: &mut Meter) -> u64 {
        match self {
            Int::Small(v) => {
                let m = v.unsigned_abs();
                // Every u128 has at most 39 digits, and 10^38 is the last power below 2^127.
                let below = POW10.iter().take_while(|p| p.unsigned_abs() <= m).count();
                u64::try_from(below.max(1)).unwrap_or(u64::MAX)
            }
            Int::Big(b) => {
                meter.charge(limbs(b));
                // An estimate from the bit length: 2^(bits-1) <= m < 2^bits, so the count is near
                // (bits - 1) * log10(2) + 1. Comparisons with powers of ten then make it exact.
                let m = b.magnitude();
                let bits = b.bits();
                let mut d = bits.saturating_sub(1).saturating_mul(30_103) / 100_000 + 1;
                while d > 1 && m < pow10_big(d - 1, meter).magnitude() {
                    d -= 1;
                }
                while m >= pow10_big(d, meter).magnitude() {
                    d += 1;
                }
                d
            }
        }
    }

    pub(crate) fn neg(&self, meter: &mut Meter) -> Int {
        if let Int::Small(v) = self {
            if let Some(n) = v.checked_neg().filter(|_| !force_big()) {
                return Int::Small(n);
            }
        }
        Int::from_big(-self.to_big(meter))
    }

    pub(crate) fn add(&self, other: &Int, meter: &mut Meter) -> Int {
        if let (Int::Small(a), Int::Small(b)) = (self, other) {
            if let Some(r) = a.checked_add(*b).filter(|_| !force_big()) {
                return Int::Small(r);
            }
        }
        Int::from_big(self.to_big(meter) + other.to_big(meter))
    }

    pub(crate) fn sub(&self, other: &Int, meter: &mut Meter) -> Int {
        if let (Int::Small(a), Int::Small(b)) = (self, other) {
            if let Some(r) = a.checked_sub(*b).filter(|_| !force_big()) {
                return Int::Small(r);
            }
        }
        Int::from_big(self.to_big(meter) - other.to_big(meter))
    }

    pub(crate) fn mul(&self, other: &Int, meter: &mut Meter) -> Int {
        if let (Int::Small(a), Int::Small(b)) = (self, other) {
            if let Some(r) = a.checked_mul(*b).filter(|_| !force_big()) {
                return Int::Small(r);
            }
        }
        let (a, b) = (self.to_big(meter), other.to_big(meter));
        meter.charge(limbs(&a).saturating_mul(limbs(&b)));
        Int::from_big(a * b)
    }

    /// The value times 10^k.
    pub(crate) fn mul_pow10(&self, k: u64, meter: &mut Meter) -> Int {
        if k == 0 || self.is_zero() {
            return self.clone();
        }
        if let (Int::Small(a), Some(p)) = (self, pow10_small(k)) {
            if let Some(r) = a.checked_mul(p).filter(|_| !force_big()) {
                return Int::Small(r);
            }
        }
        let p = pow10_big(k, meter);
        let v = self.to_big(meter);
        meter.charge(limbs(&v).saturating_mul(limbs(&p)));
        Int::from_big(v * p)
    }

    /// The value divided by 10^k, rounded half up: to the nearer integer, and away from zero at a tie.
    pub(crate) fn div_pow10_half_up(&self, k: u64, meter: &mut Meter) -> Int {
        if k == 0 || self.is_zero() {
            return self.clone();
        }
        match self {
            Int::Small(a) if !force_big() => {
                // |a| < 2^127 < 5 * 10^38, so dividing by 10^39 or more rounds to zero.
                match pow10_small(k) {
                    Some(p) => Int::Small(div_half_up_i128(*a, p)),
                    None => Int::ZERO,
                }
            }
            _ => {
                // A value with d digits is below 10^d, so dividing by 10^(d+1) or more rounds to zero.
                if k > self.digits(meter) {
                    return Int::from_i128(0);
                }
                let p = pow10_big(k, meter);
                div_half_up_big(&self.to_big(meter), &p, meter)
            }
        }
    }

    /// The value divided by 10^k, rounded toward zero.
    pub(crate) fn div_pow10_down(&self, k: u64, meter: &mut Meter) -> Int {
        if k == 0 || self.is_zero() {
            return self.clone();
        }
        match self {
            Int::Small(a) if !force_big() => match pow10_small(k) {
                Some(p) => Int::Small(a / p),
                None => Int::ZERO,
            },
            _ => {
                if k > self.digits(meter) {
                    return Int::from_i128(0);
                }
                let p = pow10_big(k, meter);
                let v = self.to_big(meter);
                meter.charge(limbs(&v).saturating_mul(limbs(&p)));
                Int::from_big(v / p)
            }
        }
    }

    /// The value divided by 10^k, rounded with `mode`, as `BigDecimal.setScale` rounds.
    pub(crate) fn div_pow10_round(&self, k: u64, mode: Rounding, meter: &mut Meter) -> Int {
        if k == 0 || self.is_zero() {
            return self.clone();
        }
        let sign = self.signum();
        if let Int::Small(a) = self {
            if !force_big() {
                return Int::Small(match pow10_small(k) {
                    Some(p) => {
                        let (q, r) = (a / p, a % p);
                        // |r| < p <= 10^38, so 2|r| fits a u128, and |q| < 2^127 / 10, so q ± 1 fits too.
                        let twice = r.unsigned_abs().saturating_mul(2);
                        q + round_step(
                            mode,
                            r.signum() as i32,
                            twice.cmp(&p.unsigned_abs()),
                            q % 2 != 0,
                        )
                    }
                    // |a| < 2^127 < 10^39 / 2, so the quotient is below one half.
                    None => round_step(mode, sign, Ordering::Less, false),
                });
            }
        }
        // A value with d digits is below 10^d, so for k > d the quotient is below one tenth.
        if k > self.digits(meter) {
            return Int::from_i128(round_step(mode, sign, Ordering::Less, false));
        }
        let p = pow10_big(k, meter);
        let v = self.to_big(meter);
        meter.charge(limbs(&v).saturating_mul(limbs(&p)));
        let (q, r) = (&v / &p, &v % &p);
        let twice: BigInt = r.abs() * 2u8;
        let odd = q.bit(0);
        let r_sign = if r.is_negative() {
            -1
        } else if r.is_zero() {
            0
        } else {
            1
        };
        let step = round_step(mode, r_sign, twice.cmp(&p), odd);
        Int::from_big(q + step)
    }

    /// The quotient rounded half up. `other` is not zero.
    pub(crate) fn div_half_up(&self, other: &Int, meter: &mut Meter) -> Int {
        if let (Int::Small(a), Int::Small(b)) = (self, other) {
            if *b != 0 && !force_big() {
                let (q, r) = (
                    a.unsigned_abs() / b.unsigned_abs(),
                    a.unsigned_abs() % b.unsigned_abs(),
                );
                // Round up when 2r >= |b|, written so that it can't overflow.
                let q = if r >= b.unsigned_abs() - r { q + 1 } else { q };
                let negative = (*a < 0) != (*b < 0);
                return signed_u128(q, negative);
            }
        }
        div_half_up_big(&self.to_big(meter), &other.to_big(meter), meter)
    }

    /// The remainder of truncating division, with the sign of `self`, as Java's `BigDecimal.remainder`. `other` is
    /// not zero.
    pub(crate) fn rem(&self, other: &Int, meter: &mut Meter) -> Int {
        if let (Int::Small(a), Int::Small(b)) = (self, other) {
            if *b != 0 && !force_big() {
                // `i128::MIN % -1` overflows in Rust, but its remainder is 0.
                return Int::Small(a.checked_rem(*b).unwrap_or(0));
            }
        }
        let (a, b) = (self.to_big(meter), other.to_big(meter));
        meter.charge(limbs(&a).saturating_mul(limbs(&b)));
        if b.is_zero() {
            return Int::from_i128(0);
        }
        // `BigInt`'s `%` truncates, so the remainder has the sign of the dividend.
        Int::from_big(a % b)
    }

    pub(crate) fn cmp(&self, other: &Int, meter: &mut Meter) -> Ordering {
        match (self, other) {
            (Int::Small(a), Int::Small(b)) => a.cmp(b),
            _ => {
                let (a, b) = (self.to_big(meter), other.to_big(meter));
                a.cmp(&b)
            }
        }
    }
}

fn signed_u128(q: u128, negative: bool) -> Int {
    let big = || {
        let b = BigInt::from(q);
        if negative {
            -b
        } else {
            b
        }
    };
    match i128::try_from(q) {
        Ok(v) if negative => Int::Small(-v),
        Ok(v) => Int::Small(v),
        // Only 2^127, as -2^127.
        Err(_) if negative && q == i128::MIN.unsigned_abs() => Int::Small(i128::MIN),
        Err(_) => Int::from_big(big()),
    }
}

/// What rounding adds to a quotient truncated toward zero: -1, 0 or 1. `r_sign` is the sign of the remainder,
/// `half` compares twice the remainder's magnitude with the divisor, and `odd` says whether the quotient is odd.
fn round_step(mode: Rounding, r_sign: i32, half: Ordering, odd: bool) -> i128 {
    if r_sign == 0 {
        return 0;
    }
    let away = i128::from(r_sign);
    match mode {
        Rounding::Down => 0,
        Rounding::Ceiling => i128::from(r_sign > 0),
        Rounding::Floor => -i128::from(r_sign < 0),
        Rounding::HalfUp if half != Ordering::Less => away,
        Rounding::HalfEven if half == Ordering::Greater || (half == Ordering::Equal && odd) => away,
        Rounding::HalfUp | Rounding::HalfEven => 0,
    }
}

/// `a / p` rounded half up, for `p > 0`.
fn div_half_up_i128(a: i128, p: i128) -> i128 {
    let (q, r) = (a / p, a % p);
    // |r| < p, so 2|r| can't overflow. Here |q| < 2^127 / 10, so q ± 1 can't either.
    if r.unsigned_abs() >= p.unsigned_abs() - r.unsigned_abs() {
        q + a.signum()
    } else {
        q
    }
}

fn div_half_up_big(a: &BigInt, b: &BigInt, meter: &mut Meter) -> Int {
    meter.charge(limbs(a).saturating_mul(limbs(b)));
    if b.is_zero() {
        return Int::from_i128(0);
    }
    let (q, r) = (a / b, a % b);
    let r2: BigInt = r.abs() * 2u8;
    if r2 >= b.abs() {
        let negative = a.is_negative() != b.is_negative();
        Int::from_big(if negative { q - 1u8 } else { q + 1u8 })
    } else {
        Int::from_big(q)
    }
}
