//! The JSON text writer: an SQL/JSON item as JSON text, as PLK's `JsonTextWriter`
//! (`partiql-spi/src/main/kotlin/org/partiql/spi/internal/value/json/JsonTextWriter.kt:34-121`).

use partiql_json_item::{Elements, JsonDecimal, JsonKind, JsonScalar, JsonView, Members};

use crate::error::{InvalidTextReason, JsonError};

/// EXPERIMENTAL: writes `item` as JSON text, or returns `Ok(None)` once the text is longer than `max_len` UTF-16
/// code units.
///
/// SQL:2023 §9.43 leaves the text to the implementation (UV097), and requires only that it parses back to an
/// equivalent item (IW149). The text is PLK's:
///
/// - **Compact.** No whitespace. Members are in stored order, repeated keys included.
/// - **Strings** escape `"`, `\` and the characters below U+0020 (`\b \f \n \r \t`, others as `\u00xx`), and keep
///   every other character as it is.
/// - **Numbers** read back as the same kind. INTEGER and BIGINT are plain digits. A DECIMAL is plain digits with its
///   scale, such as `10.50`, never with an exponent. A DOUBLE PRECISION always has an exponent, as SQL's
///   approximate literal: `1.0E3`, `-1.5E-7`, and `0E0` for zero. Its digits are the fewest that read back, and
///   of two equally near, the one whose last digit is even.
/// - **A datetime**, at any depth, has no JSON text. It is [`JsonError::InvalidJsonText`] with no offset, and no
///   partial text is returned (§9.43, General Rule 2). If the text passes `max_len` before the datetime, the
///   result is `Ok(None)`, as in PLK.
///
/// The writer keeps its own stack, so depth costs no call stack. It computes each string's and number's length
/// before it appends it, so a string that grows six times with escapes is not written past `max_len`.
pub fn write(item: JsonView<'_>, max_len: usize) -> Result<Option<String>, JsonError> {
    let mut out = Out {
        text: String::new(),
        len: 0,
        max: max_len,
    };
    let mut stack: Vec<Frame<'_>> = Vec::new();
    let mut next = Some(item);
    loop {
        if let Some(v) = next {
            let fits = match v.kind() {
                JsonKind::Array => {
                    stack.push(Frame::Array(v.elements(), true));
                    out.ascii("[")
                }
                JsonKind::Object => {
                    stack.push(Frame::Object(v.members(), true));
                    out.ascii("{")
                }
                JsonKind::Scalar => match v.scalar() {
                    Some(s) => out.scalar(&s)?,
                    None => return Err(internal("a scalar node with no scalar")),
                },
                JsonKind::Null => out.ascii("null"),
                // A kind a later release adds, which can only be a bug here.
                _ => return Err(internal("an item of an unknown kind")),
            };
            if !fits {
                return Ok(None);
            }
        }
        let Some(frame) = stack.last_mut() else {
            break;
        };
        next = match frame.next(&mut out) {
            Step::OverLimit => return Ok(None),
            Step::Item(v) => Some(v),
            Step::End => None,
        };
        if next.is_none() {
            let close = if matches!(frame, Frame::Object(..)) {
                "}"
            } else {
                "]"
            };
            stack.pop();
            if !out.ascii(close) {
                return Ok(None);
            }
        }
    }
    Ok(Some(out.text))
}

/// A state the writer can't reach on a valid item, which can only be a bug.
fn internal(what: &str) -> JsonError {
    JsonError::Internal {
        detail: format!("the JSON text writer met {what}"),
    }
}

/// An open array or object, and whether nothing of it has been written yet.
enum Frame<'a> {
    Array(Elements<'a>, bool),
    Object(Members<'a>, bool),
}

/// What an open array or object gives next.
enum Step<'a> {
    /// Its next item, after the separator and, for a member, its key.
    Item(JsonView<'a>),
    /// Its end.
    End,
    /// The text passed the limit.
    OverLimit,
}

impl<'a> Frame<'a> {
    /// Writes the separator and, for a member, its key, and returns the item to write after them.
    fn next(&mut self, out: &mut Out) -> Step<'a> {
        match self {
            Frame::Array(elements, first) => {
                let Some(e) = elements.next() else {
                    return Step::End;
                };
                if !std::mem::replace(first, false) && !out.ascii(",") {
                    return Step::OverLimit;
                }
                Step::Item(e)
            }
            Frame::Object(members, first) => {
                let Some((k, v)) = members.next() else {
                    return Step::End;
                };
                if !std::mem::replace(first, false) && !out.ascii(",") {
                    return Step::OverLimit;
                }
                if !out.string(k) || !out.ascii(":") {
                    return Step::OverLimit;
                }
                Step::Item(v)
            }
        }
    }
}

/// The text so far, and its length in UTF-16 code units.
struct Out {
    text: String,
    len: usize,
    max: usize,
}

impl Out {
    /// Whether `n` more units stay within the limit. If so, they are counted.
    fn reserve(&mut self, n: usize) -> bool {
        match self.len.checked_add(n) {
            Some(len) if len <= self.max => {
                self.len = len;
                true
            }
            _ => false,
        }
    }

    /// Appends ASCII text, or returns false if it would pass the limit.
    fn ascii(&mut self, s: &str) -> bool {
        if !self.reserve(s.len()) {
            return false;
        }
        self.text.push_str(s);
        true
    }

    fn scalar(&mut self, s: &JsonScalar<'_>) -> Result<bool, JsonError> {
        Ok(match s {
            JsonScalar::String(v) => self.string(v),
            JsonScalar::Bool(true) => self.ascii("true"),
            JsonScalar::Bool(false) => self.ascii("false"),
            JsonScalar::Int(v) => self.ascii(&v.to_string()),
            JsonScalar::BigInt(v) => self.ascii(&v.to_string()),
            JsonScalar::Decimal(d) => self.decimal(d)?,
            JsonScalar::Double(v) => match approximate_literal(*v) {
                Some(text) => self.ascii(&text),
                None => return Err(internal("a double with no approximate literal")),
            },
            JsonScalar::Date(_)
            | JsonScalar::Time(_)
            | JsonScalar::TimeTz(..)
            | JsonScalar::Timestamp(..)
            | JsonScalar::TimestampTz(..) => {
                return Err(JsonError::invalid(
                    InvalidTextReason::DatetimeHasNoText,
                    None,
                ))
            }
            _ => return Err(internal("a scalar of an unknown kind")),
        })
    }

    /// `BigDecimal.toPlainString()`: the digits with a point before the last `scale` of them, and zeros after
    /// `0.` when there are fewer digits than the scale.
    fn decimal(&mut self, d: &JsonDecimal<'_>) -> Result<bool, JsonError> {
        let small;
        let (negative, digits, scale) = match d {
            JsonDecimal::Small {
                mantissa, scale, ..
            } => {
                small = mantissa.unsigned_abs().to_string();
                (*mantissa < 0, small.as_str(), *scale)
            }
            JsonDecimal::Exact {
                negative,
                digits,
                scale,
                ..
            } => (*negative, *digits, *scale),
            _ => return Err(internal("a decimal of an unknown kind")),
        };
        let scale = usize::from(scale);
        let sign = usize::from(negative);
        // `0.` and the zeros, or the point.
        let extra = match digits.len().checked_sub(scale) {
            _ if scale == 0 => 0,
            Some(int) if int > 0 => 1,
            _ => scale.saturating_sub(digits.len()).saturating_add(2),
        };
        let total = sign.saturating_add(extra).saturating_add(digits.len());
        if !self.reserve(total) {
            return Ok(false);
        }
        if negative {
            self.text.push('-');
        }
        match digits.len().checked_sub(scale) {
            _ if scale == 0 => self.text.push_str(digits),
            Some(int) if int > 0 => {
                // `int` is below the digit count, and the digits are ASCII, so this can only fail on a bug.
                let Some((a, b)) = digits.split_at_checked(int) else {
                    return Err(internal("decimal digits that are not ASCII"));
                };
                self.text.push_str(a);
                self.text.push('.');
                self.text.push_str(b);
            }
            _ => {
                self.text.push_str("0.");
                for _ in digits.len()..scale {
                    self.text.push('0');
                }
                self.text.push_str(digits);
            }
        }
        Ok(true)
    }

    /// Appends a string in quotes with PLK's escapes, or returns false if it would pass the limit.
    fn string(&mut self, s: &str) -> bool {
        let mut n: usize = 2;
        for c in s.chars() {
            let w = match c {
                '"' | '\\' | '\u{8}' | '\u{c}' | '\n' | '\r' | '\t' => 2,
                c if c < ' ' => 6,
                c => c.len_utf16(),
            };
            n = n.saturating_add(w);
        }
        if !self.reserve(n) {
            return false;
        }
        self.text.reserve(n);
        self.text.push('"');
        for c in s.chars() {
            match c {
                '"' => self.text.push_str("\\\""),
                '\\' => self.text.push_str("\\\\"),
                '\u{8}' => self.text.push_str("\\b"),
                '\u{c}' => self.text.push_str("\\f"),
                '\n' => self.text.push_str("\\n"),
                '\r' => self.text.push_str("\\r"),
                '\t' => self.text.push_str("\\t"),
                c if c < ' ' => {
                    self.text.push_str("\\u00");
                    let b = u32::from(c);
                    self.text.push(hex_digit(b >> 4));
                    self.text.push(hex_digit(b & 0xf));
                }
                c => self.text.push(c),
            }
        }
        self.text.push('"');
        true
    }
}

/// A lower-case hex digit, as Java's `%04x`.
fn hex_digit(d: u32) -> char {
    char::from_digit(d, 16).unwrap_or('0')
}

/// A finite double as SQL:2023's approximate numeric literal (§6.13, General Rule 12b), as PLK's
/// `NumberUtils.approximateLiteral` (`partiql-spi/src/main/kotlin/org/partiql/spi/utils/NumberUtils.kt:87-97`):
/// `0E0` for zero of either sign, else one digit, a point, at least one more digit and an exponent, such as
/// `1.0E23` and `-1.5E-7`.
///
/// The digits are PLK's `decimalOf`: the fewest that read back as the double and, of two with that many, the
/// nearer to its exact value, then the one whose last digit is even (`NumberUtils.kt:44-61`). Rust's `{:e}` gives
/// the fewest and the nearer, but breaks an exact tie upward, so [`even_at_tie`] applies PLK's rule.
///
/// Returns `None` for NaN and the infinities, which an item never holds, and if any step fails, which can only be a
/// bug. The writer turns `None` into an internal error, so it never returns text that isn't JSON.
pub(crate) fn approximate_literal(x: f64) -> Option<String> {
    if x == 0.0 {
        return Some("0E0".to_string());
    }
    if !x.is_finite() {
        return None;
    }
    let sign = if x < 0.0 { "-" } else { "" };
    let (digits, exponent) = shortest(x.abs())?;
    let (head, tail) = digits.split_at_checked(1)?;
    let tail = if tail.is_empty() { "0" } else { tail };
    Some(format!("{sign}{head}.{tail}E{exponent}"))
}

/// PLK's digits and decimal exponent for a positive finite double: `(d, e)` means `0.d × 10^(e + 1)`, that is
/// `d[0].d[1..] × 10^e`. `d` has no trailing zero.
fn shortest(x: f64) -> Option<(String, i32)> {
    // This and its caller allocate a few short strings per double. Write the digits into the output
    // buffer if a query that writes many doubles shows it
    let text = format!("{x:e}");
    let (mantissa, exponent) = text.split_once('e')?;
    let exponent: i32 = exponent.parse().ok()?;
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let n = u32::try_from(digits.len()).ok()?;
    let u: u64 = digits.parse().ok()?;
    // `u × 10^k` is the decimal.
    let k = exponent.checked_sub(i32::try_from(n).ok()?.checked_sub(1)?)?;
    let (mut u, mut k) = even_at_tie(x, u, k).unwrap_or((u, k));
    while u != 0 && u.checked_rem(10) == Some(0) {
        u /= 10;
        k = k.checked_add(1)?;
    }
    let digits = u.to_string();
    let exponent = k.checked_add(i32::try_from(digits.len()).ok()?.checked_sub(1)?)?;
    Some((digits, exponent))
}

/// At an exact tie, the even neighbor. `u × 10^k` is Rust's shortest decimal for `x`. If `u` is odd, `x` is
/// exactly halfway between `u` and `u ± 1` (times `10^k`), and that neighbor also reads back as `x`, PLK picks the
/// neighbor, whose last digit is even. Returns it as `(u ± 1, k)`, or `None` to keep `u`.
///
/// Such a tie needs `x`'s exact value to have one more significant digit than `u`, ending in 5, so it is tested
/// exactly in integers: `x = m × 2^q`, and the midpoint is `(2u ± 1) × 5 × 10^(k - 1)`.
fn even_at_tie(x: f64, u: u64, k: i32) -> Option<(u64, i32)> {
    if u & 1 == 0 {
        return None;
    }
    let (m, q) = decompose(x);
    let mid = |t: u64| exact_eq(m, q, t, k.checked_sub(1)?).then_some(());
    let up = u.checked_mul(10)?.checked_add(5)?;
    let down = u.checked_mul(10)?.checked_sub(5)?;
    let neighbor = if mid(up).is_some() {
        u.checked_add(1)?
    } else if mid(down).is_some() {
        u.checked_sub(1)?
    } else {
        return None;
    };
    let back: f64 = format!("{neighbor}e{k}").parse().ok()?;
    (back == x).then_some((neighbor, k))
}

/// `x = m × 2^q` with `m` odd, for a positive finite double.
fn decompose(x: f64) -> (u64, i32) {
    let bits = x.to_bits();
    let biased = i32::try_from((bits >> 52) & 0x7ff).unwrap_or(0);
    let fraction = bits & ((1u64 << 52) - 1);
    let (mut m, mut q) = if biased == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1u64 << 52), biased.saturating_sub(1075))
    };
    if m != 0 {
        let z = m.trailing_zeros();
        m >>= z;
        q = q.saturating_add(i32::try_from(z).unwrap_or(0));
    }
    (m, q)
}

/// Whether `m × 2^q == t × 10^j`, in integers. Both sides are moved to `m × 2^a × 5^b == t × 2^c × 5^d` with
/// non-negative powers. When they are equal, both fit in `u128`, as each side is at most `2^53 × 5^22` or
/// `10^18 × 5^22`, so an overflow means they differ.
fn exact_eq(m: u64, q: i32, t: u64, j: i32) -> bool {
    // m × 2^q = t × 2^j × 5^j, so m × 2^(q - j) = t × 5^j.
    let Some(two) = q.checked_sub(j) else {
        return false;
    };
    let side = |v: u64, twos: i32, fives: i32| -> Option<u128> {
        let mut r = u128::from(v);
        for _ in 0..twos.max(0) {
            r = r.checked_mul(2)?;
        }
        for _ in 0..fives.max(0) {
            r = r.checked_mul(5)?;
        }
        Some(r)
    };
    let (Some(minus_j), Some(minus_two)) = (j.checked_neg(), two.checked_neg()) else {
        return false;
    };
    match (side(m, two, minus_j), side(t, minus_two, j)) {
        (Some(l), Some(r)) => l == r,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lit(x: f64) -> String {
        approximate_literal(x).unwrap()
    }

    /// 2^50 + 0.25.
    const TIE: f64 = 1125899906842624.0 + 0.25;

    #[test]
    fn ties_go_to_the_even_digit() {
        // 2^50 + 0.25: Rust's `{:e}` gives ...243, PLK ...242.
        assert_eq!(format!("{:e}", TIE), "1.1258999068426243e15");
        assert_eq!(lit(TIE), "1.1258999068426242E15");
        assert_eq!(lit(-TIE), "-1.1258999068426242E15");
    }

    #[test]
    fn literals() {
        assert_eq!(lit(0.0), "0E0");
        assert_eq!(lit(-0.0), "0E0");
        assert_eq!(lit(1e3), "1.0E3");
        assert_eq!(lit(1e23), "1.0E23");
        assert_eq!(lit(-1.5e-7), "-1.5E-7");
        assert_eq!(lit(5.684341886080802e-14), "5.684341886080802E-14");
        assert_eq!(lit(f64::MIN_POSITIVE * f64::EPSILON), "5.0E-324");
        assert_eq!(lit(f64::MAX), "1.7976931348623157E308");
    }

    #[test]
    fn non_finite_doubles_have_no_literal() {
        assert_eq!(approximate_literal(f64::NAN), None);
        assert_eq!(approximate_literal(f64::INFINITY), None);
        assert_eq!(approximate_literal(f64::NEG_INFINITY), None);
    }

    #[test]
    fn exact_equality() {
        // 2^50 + 0.25 = 4503599627370497 × 2^-2 = 11258999068426242.5 × 10^-1 = 112589990684262425 × 10^-2.
        assert!(exact_eq(4503599627370497, -2, 112589990684262425, -2));
        assert!(!exact_eq(4503599627370497, -2, 112589990684262415, -2));
        assert!(exact_eq(3, 0, 3, 0));
        assert!(exact_eq(5, 1, 1, 1));
        assert!(!exact_eq(1, -1074, 5, -324));
    }
}
