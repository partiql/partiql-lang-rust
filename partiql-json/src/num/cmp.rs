//! Exact comparison of numbers, and conversions between DECIMAL and DOUBLE PRECISION.

// `BigInt` arithmetic can't overflow, and nothing here divides.
#![allow(clippy::arithmetic_side_effects)]

use std::cmp::Ordering;

use num_bigint::BigInt;

use super::dec::Dec;
use super::int::{limbs, pow10_big, Int};
use super::Meter;

/// 2^53: every integer of smaller magnitude is a double exactly.
const EXACT_DOUBLE_INT: u64 = 1 << 53;

/// 10^0 to 10^22, every power of ten a double holds exactly.
const POW10_F64: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

/// log2(10).
const LOG2_10: f64 = std::f64::consts::LOG2_10;

/// Compares two decimals by value. Scale and precision don't matter: `1.0` equals `1`.
pub(crate) fn cmp_dec(a: &Dec, b: &Dec, meter: &mut Meter) -> Ordering {
    let (sa, sb) = (a.signum(), b.signum());
    if sa != sb || sa == 0 {
        return sa.cmp(&sb);
    }
    // A nonzero value with adjusted exponent x is in [10^(x-1), 10^x), so different exponents decide.
    let (xa, xb) = (a.adjusted(meter), b.adjusted(meter));
    if xa != xb {
        let by_magnitude = xa.cmp(&xb);
        return if sa < 0 {
            by_magnitude.reverse()
        } else {
            by_magnitude
        };
    }
    // The same exponent, so aligning the scales multiplies by at most the difference of the digit counts.
    let scale = a.scale.max(b.scale);
    let ua = a
        .unscaled
        .mul_pow10(scale.saturating_sub(a.scale).unsigned_abs(), meter);
    let ub = b
        .unscaled
        .mul_pow10(scale.saturating_sub(b.scale).unsigned_abs(), meter);
    ua.cmp(&ub, meter)
}

/// Two doubles by value. A NaN, which no SQL/JSON item holds, orders by `f64::total_cmp`, so the order stays total.
pub(crate) fn cmp_doubles(x: f64, y: f64) -> Ordering {
    x.partial_cmp(&y).unwrap_or_else(|| x.total_cmp(&y))
}

/// Where a NaN orders against any number: above with a positive sign, below with a negative one.
fn nan_order(x: f64) -> Ordering {
    if x.is_sign_negative() {
        Ordering::Less
    } else {
        Ordering::Greater
    }
}

/// A finite nonzero double's magnitude as `mantissa * 2^exponent`.
fn decompose(x: f64) -> (u64, i64) {
    let bits = x.abs().to_bits();
    let field = i64::try_from(bits >> 52).unwrap_or(0);
    let fraction = bits & ((1u64 << 52) - 1);
    if field == 0 {
        // Subnormal: no hidden bit.
        (fraction, -1074)
    } else {
        (fraction | (1u64 << 52), field - 1075)
    }
}

/// Compares a double with a decimal by exact value, as PLK does with `BigDecimal(double)` (`JsonPathItems.kt:29`).
///
/// Most pairs need no `BigInt`: the magnitudes decide when the decimal's exponent and the double's are far apart,
/// and otherwise the decimal's nearest double decides unless it equals `x`. Rounding to the nearest double is
/// monotonic, so a different double orders the pair the same way. Only an equal one needs the exact comparison.
pub(crate) fn cmp_double_dec(x: f64, d: &Dec, meter: &mut Meter) -> Ordering {
    if x.is_nan() {
        return nan_order(x);
    }
    let sx = if x > 0.0 {
        1
    } else if x < 0.0 {
        -1
    } else {
        0
    };
    let sd = d.signum();
    if sx != sd || sx == 0 {
        return sx.cmp(&sd);
    }
    if x.is_infinite() {
        return if sx > 0 {
            Ordering::Greater
        } else {
            Ordering::Less
        };
    }
    let flip = |o: Ordering| if sx < 0 { o.reverse() } else { o };
    // The common case first: a small decimal's nearest double takes one division, and a different double orders
    // the pair.
    if let Some(nearest) = small_dec_to_f64(d) {
        if nearest != x {
            return cmp_doubles(x, nearest);
        }
    }
    // |x| is in [2^b, 2^(b+1)) and |d| in [10^(a-1), 10^a). A margin of 1 covers the rounding of the products.
    let b = x.abs().log2().floor();
    let a = d.adjusted(meter) as f64;
    if (a - 1.0) * LOG2_10 > b + 2.0 {
        return flip(Ordering::Less);
    }
    if a * LOG2_10 < b - 1.0 {
        return flip(Ordering::Greater);
    }
    let nearest = dec_to_f64(d, meter);
    if nearest != x {
        return cmp_doubles(x, nearest);
    }
    // |x| = m * 2^e and |d| = |u| * 10^-s: compare m * 2^max(e,0) * 10^max(s,0) with |u| * 2^max(-e,0) * 10^max(-s,0).
    let (m, e) = decompose(x);
    let (s, u) = (d.scale, d.unscaled.to_big(meter));
    let mut left = BigInt::from(m) << e.max(0).unsigned_abs();
    let mut right = BigInt::from(u.magnitude().clone()) << (-e).max(0).unsigned_abs();
    let p = pow10_big(s.unsigned_abs(), meter);
    if s > 0 {
        meter.charge(limbs(&left).saturating_mul(limbs(&p)));
        left *= p;
    } else {
        meter.charge(limbs(&right).saturating_mul(limbs(&p)));
        right *= p;
    }
    meter.charge(limbs(&left).saturating_add(limbs(&right)));
    flip(left.cmp(&right))
}

/// Compares a double with an integer by exact value.
pub(crate) fn cmp_double_int(x: f64, i: i64, meter: &mut Meter) -> Ordering {
    if x.is_nan() {
        return nan_order(x);
    }
    if i.unsigned_abs() <= EXACT_DOUBLE_INT {
        // `i` is a double exactly, so the double comparison is exact.
        return x.partial_cmp(&(i as f64)).unwrap_or(Ordering::Equal);
    }
    let d = Dec {
        unscaled: Int::from_i128(i128::from(i)),
        scale: 0,
        precision: 19,
    };
    cmp_double_dec(x, &d, meter)
}

/// The double nearest the decimal, as `BigDecimal.doubleValue()`: correctly rounded, half to even, and infinite
/// beyond the range of a double.
pub(crate) fn dec_to_f64(d: &Dec, meter: &mut Meter) -> f64 {
    if let Some(v) = small_dec_to_f64(d) {
        return v;
    }
    // Rust's parser rounds correctly, as Java's `Double.parseDouble` does.
    let u = d.unscaled.to_big(meter);
    // Writing a BigInt in decimal costs about the square of its limb count.
    meter.charge(limbs(&u).saturating_mul(limbs(&u)));
    let text = format!("{u}e{}", d.scale.saturating_neg());
    text.parse::<f64>().unwrap_or(f64::NAN)
}

/// The double nearest a decimal whose unscaled value and power of ten are exact doubles, by one correctly rounded
/// operation. `None` for any other decimal.
fn small_dec_to_f64(d: &Dec) -> Option<f64> {
    let u = d.unscaled.to_i128()?;
    if u.unsigned_abs() >= u128::from(EXACT_DOUBLE_INT) {
        return None;
    }
    let v = u as f64;
    let power = usize::try_from(d.scale.unsigned_abs())
        .ok()
        .and_then(|k| POW10_F64.get(k))?;
    Some(if d.scale >= 0 { v / power } else { v * power })
}

/// The decimal of a finite double: the fewest significant digits that read back as `x`, and of two with that many,
/// the nearer, as PLK's `NumberUtils.decimalOf` (`NumberUtils.kt:44-60`). Trailing zeros are stripped, so `1e23`
/// is `1E+23`, with scale -23. Its precision is its digit count. `None` for a double that isn't finite.
///
/// Rust's `{:e}` gives the shortest digits that read back, and the nearest when several do.
pub(crate) fn f64_to_dec(x: f64) -> Option<Dec> {
    if !x.is_finite() {
        return None;
    }
    if x == 0.0 {
        return Dec::from_i128(0, 0, 1);
    }
    let text = format!("{:e}", x.abs());
    let (mantissa, exponent) = text.split_once('e')?;
    let exponent: i64 = exponent.parse().ok()?;
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let fraction = i64::try_from(digits.len()).ok()?.checked_sub(1)?;
    let mut u: i128 = digits.parse().ok()?;
    let scale = fraction.checked_sub(exponent)?;
    if u % 2 == 1 {
        u = even_at_tie(x.abs(), u, scale);
    }
    if x < 0.0 {
        u = -u;
    }
    // A tie can move to a neighbor that ends in 0, which BigDecimal's stripTrailingZeros then drops.
    let (mut u, mut scale) = (u, scale);
    while u != 0 && u % 10 == 0 {
        u /= 10;
        scale = scale.checked_sub(1)?;
    }
    let precision = i64::try_from(Int::Small(u).digits(&mut Meter::new())).ok()?;
    Dec::from_i128(u, scale, precision)
}

/// `{:e}` picks the nearest of the shortest decimals, but at an exact tie between two, PLK picks the one whose last
/// digit is even (`NumberUtils.kt:55`), and Rust may not. So when the odd `u` times 10^-`scale` is exactly halfway
/// between `x` and a neighbor that also reads back as `x`, this returns the neighbor.
fn even_at_tie(x: f64, u: i128, scale: i64) -> i128 {
    // x = m * 2^e. A tie is 2x * 10^scale = 2u ± 1, so compare 2m * 2^max(e,0) * 10^max(scale,0) with
    // (2u ± 1) * 2^max(-e,0) * 10^max(-scale,0).
    let (m, e) = decompose(x);
    let mut meter = Meter::new();
    let mut left = BigInt::from(m) << (e.max(0).unsigned_abs() + 1);
    let mut unit = BigInt::from(1u8) << (-e).max(0).unsigned_abs();
    if scale > 0 {
        left *= pow10_big(scale.unsigned_abs(), &mut meter);
    } else {
        unit *= pow10_big(scale.unsigned_abs(), &mut meter);
    }
    let twice = BigInt::from(u) * 2u8;
    for (neighbor, side) in [(u - 1, &twice - 1u8), (u + 1, &twice + 1u8)] {
        if left == side * &unit {
            let text = format!("{neighbor}e{}", -scale);
            if text.parse::<f64>().ok() == Some(x) {
                return neighbor;
            }
        }
    }
    u
}

/// The value truncated toward zero and clamped to `i64`, as a subscript is (`JsonPathEvaluator.kt:304-313`).
pub(crate) fn dec_to_index(d: &Dec, meter: &mut Meter) -> i64 {
    // A zero counts one digit, so a zero at a large negative scale would look too large for i64.
    if d.is_zero() {
        return 0;
    }
    let clamp = |sign: i32| if sign < 0 { i64::MIN } else { i64::MAX };
    let whole = if d.scale >= 0 {
        d.unscaled.div_pow10_down(d.scale.unsigned_abs(), meter)
    } else {
        // A value of 20 or more integer digits is beyond i64 whatever they are.
        if d.adjusted(meter) > 19 {
            return clamp(d.signum());
        }
        d.unscaled.mul_pow10(d.scale.unsigned_abs(), meter)
    };
    match whole.to_i128() {
        Some(v) => i64::try_from(v).unwrap_or_else(|_| clamp(whole.signum())),
        None => clamp(whole.signum()),
    }
}
