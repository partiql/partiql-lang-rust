//! An exact number as decimal digits and an exponent, and the two roundings the cast uses. Nothing here costs more
//! than the number of digits, whatever the exponent.

use std::borrow::Cow;

/// The most digits a rounded result may have: 38 fit `u128`, and no target holds more.
const MAX_ROUNDED_DIGITS: i128 = 38;

/// How a rounding breaks a tie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rounding {
    /// `RoundingMode.HALF_UP`: away from zero.
    HalfUp,
    /// `RoundingMode.HALF_EVEN`: to the even neighbor.
    HalfEven,
}

/// `digits` times 10^`exp`, negative when `negative` is set. `digits` are ASCII decimal digits with no leading
/// zero, and `0` for zero. A zero is never negative.
#[derive(Debug, Clone)]
pub(crate) struct Exact<'a> {
    negative: bool,
    digits: Cow<'a, str>,
    exp: i64,
}

impl<'a> Exact<'a> {
    /// `None` when `digits` is empty or holds a character that isn't a digit. Leading zeros are dropped.
    pub(crate) fn new(negative: bool, digits: Cow<'a, str>, exp: i64) -> Option<Exact<'a>> {
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let digits = match digits {
            Cow::Borrowed(d) => Cow::Borrowed(match d.trim_start_matches('0') {
                "" => "0",
                t => t,
            }),
            Cow::Owned(d) => match d.trim_start_matches('0') {
                "" => Cow::Borrowed("0"),
                t if t.len() == d.len() => Cow::Owned(d),
                t => Cow::Owned(t.to_string()),
            },
        };
        let negative = negative && digits != "0";
        Some(Exact {
            negative,
            digits,
            exp,
        })
    }

    pub(crate) fn from_i128(v: i128) -> Exact<'static> {
        Exact {
            negative: v < 0,
            digits: Cow::Owned(v.unsigned_abs().to_string()),
            exp: 0,
        }
    }

    /// The same digits at 10^-`scale`.
    pub(crate) fn with_scale(self, scale: i64) -> Exact<'a> {
        Exact {
            exp: scale.saturating_neg(),
            ..self
        }
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.digits == "0"
    }

    pub(crate) fn is_negative(&self) -> bool {
        self.negative
    }

    pub(crate) fn digits(&self) -> &str {
        &self.digits
    }

    /// The scale, the digits after the point: minus the exponent.
    pub(crate) fn scale(&self) -> i64 {
        self.exp.saturating_neg()
    }

    /// The value rounded to `scale` digits after the point, as its unscaled value: `BigDecimal.setScale`. `None`
    /// when the result has more than 38 digits, which is known before any digit is read.
    pub(crate) fn round(&self, scale: i64, rounding: Rounding) -> Option<i128> {
        if self.is_zero() {
            return Some(0);
        }
        let len = i128::try_from(self.digits.len()).ok()?;
        // The number of digits left of the rounding point.
        let kept = len
            .checked_add(i128::from(self.exp))?
            .checked_add(i128::from(scale))?;
        if kept > MAX_ROUNDED_DIGITS {
            return None;
        }
        let digits = self.digits.as_bytes();
        let (mut unscaled, first, rest) = if kept <= 0 {
            // Every digit is right of the point. Only at `kept == 0` can the first one round up.
            let first = if kept == 0 {
                digits.first().copied()
            } else {
                None
            };
            let rest = if kept == 0 {
                digits.get(1..).unwrap_or(&[])
            } else {
                &[][..]
            };
            (0u128, first, rest)
        } else {
            let k = usize::try_from(kept).ok()?;
            let mut u = 0u128;
            for i in 0..k {
                let d = digits.get(i).map_or(0, |b| b.saturating_sub(b'0'));
                u = u.checked_mul(10)?.checked_add(u128::from(d))?;
            }
            (
                u,
                digits.get(k).copied(),
                digits.get(k.saturating_add(1)..).unwrap_or(&[]),
            )
        };
        if let Some(first) = first {
            let rest_nonzero = || rest.iter().any(|b| *b != b'0');
            let up = match rounding {
                Rounding::HalfUp => first >= b'5',
                Rounding::HalfEven => {
                    first > b'5' || (first == b'5' && (rest_nonzero() || unscaled % 2 == 1))
                }
            };
            if up {
                unscaled = unscaled.checked_add(1)?;
            }
        }
        let v = i128::try_from(unscaled).ok()?;
        Some(if self.negative { v.checked_neg()? } else { v })
    }

    /// The nearest double, as `BigDecimal.doubleValue()`: correctly rounded, and infinite beyond the range of a
    /// double. Rust's parser rounds correctly and saturates a huge exponent, in time linear in the digits.
    pub(crate) fn to_f64(&self) -> f64 {
        let v = self.text().parse::<f64>().unwrap_or(f64::NAN);
        if self.negative {
            -v
        } else {
            v
        }
    }

    /// The nearest float, as `BigDecimal.floatValue()`: rounded once, from the exact value.
    pub(crate) fn to_f32(&self) -> f32 {
        let v = self.text().parse::<f32>().unwrap_or(f32::NAN);
        if self.negative {
            -v
        } else {
            v
        }
    }

    fn text(&self) -> String {
        format!("{}e{}", self.digits, self.exp)
    }
}

/// The digits of `v`, where zero has one: `BigDecimal.precision()`.
pub(crate) fn digit_count(v: u128) -> u64 {
    let mut n = 1u64;
    let mut v = v / 10;
    while v > 0 {
        n = n.saturating_add(1);
        v /= 10;
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exact(s: &str, exp: i64) -> Exact<'static> {
        let (neg, d) = match s.strip_prefix('-') {
            Some(d) => (true, d),
            None => (false, s),
        };
        Exact::new(neg, Cow::Owned(d.to_string()), exp).expect("digits")
    }

    #[test]
    fn rounds_as_big_decimal() {
        let r = |s: &str, exp: i64, scale: i64, m: Rounding| exact(s, exp).round(scale, m);
        assert_eq!(r("15", -1, 0, Rounding::HalfEven), Some(2));
        assert_eq!(r("25", -1, 0, Rounding::HalfEven), Some(2));
        assert_eq!(r("25", -1, 0, Rounding::HalfUp), Some(3));
        assert_eq!(r("-25", -1, 0, Rounding::HalfUp), Some(-3));
        assert_eq!(r("251", -2, 0, Rounding::HalfEven), Some(3));
        assert_eq!(r("5", -1, 0, Rounding::HalfEven), Some(0));
        assert_eq!(r("5", -1, 0, Rounding::HalfUp), Some(1));
        assert_eq!(r("4", -1, 0, Rounding::HalfUp), Some(0));
        assert_eq!(r("9", -2, 0, Rounding::HalfUp), Some(0));
        assert_eq!(r("99995", -3, 2, Rounding::HalfUp), Some(10000));
        assert_eq!(r("1", 3, 2, Rounding::HalfUp), Some(100_000));
        assert_eq!(r("0", 999_999_999, 0, Rounding::HalfUp), Some(0));
        assert_eq!(r("1", 999_999_999, 0, Rounding::HalfUp), None);
        assert_eq!(r("1", -999_999_999, 0, Rounding::HalfUp), Some(0));
        assert_eq!(r("1", i64::MAX, i64::MAX, Rounding::HalfUp), None);
        assert_eq!(
            r(&"9".repeat(38), 0, 0, Rounding::HalfUp),
            Some(10i128.pow(38) - 1)
        );
        assert_eq!(r(&"9".repeat(39), 0, 0, Rounding::HalfUp), None);
        assert_eq!(
            r(&"9".repeat(39), -1, 0, Rounding::HalfUp),
            Some(10i128.pow(38))
        );
    }

    #[test]
    fn counts_digits() {
        assert_eq!(digit_count(0), 1);
        assert_eq!(digit_count(9), 1);
        assert_eq!(digit_count(10), 2);
        assert_eq!(digit_count(u128::MAX), 39);
    }
}
