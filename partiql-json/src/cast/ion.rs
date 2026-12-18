//! The reader of a number in a string, for a cast to a numeric type. PLK drops a `+` and leading zeros
//! (`normalize`, `JsonValueCast.kt:231-249`), then loads one Ion text value with `ion-element`
//! (`JsonValueCast.kt:215-228`). This reads the Ion text the same way, without `ion-rs`. The cast needs only
//! Ion's numbers and typed nulls, and a small reader keeps `ion-rs` out of the crate's dependencies and reads each
//! character once:
//!
//! - Space, tab, line feed and carriage return, `//` and `/* */` comments, and the Ion version marker `$ion_1_0`
//!   may come before and after the value.
//! - Annotations, as `a::`, `'a b'::` and `$1::`, are skipped. A keyword, a symbol ID outside the system table
//!   (`$1` to `$9`), and a bad escape in a quoted symbol are errors.
//! - The value is a typed null, an integer (decimal, `0x` hex or `0b` binary), a decimal with an optional `d`
//!   exponent, a float with an `e` exponent, `nan`, `+inf` or `-inf`. Underscores may separate digits.
//!
//! Anything else, valid Ion or not, is no number, which the cast reports as 22018, as in PLK. That covers, on
//! purpose, every other Ion type: strings, symbols, timestamps, blobs, clobs, lists, s-expressions and structs.
//! The reader doesn't recurse.

use std::borrow::Cow;

use super::exact::Exact;

/// A number read from a string.
#[derive(Debug, Clone)]
pub(crate) enum IonNumber {
    /// An Ion null of any type.
    Null,
    /// An integer of at most 127 bits, or a decimal.
    Exact(Exact<'static>),
    /// A hex or binary integer of more than 127 bits.
    Wide(Wide),
    /// A float. It may be infinite or NaN.
    Float(f64),
}

/// An integer of more than 127 bits: its 64 leading bits, whether any bit below them is set, and its bit count.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Wide {
    negative: bool,
    top: u64,
    sticky: bool,
    bits: u64,
}

impl Wide {
    /// The nearest double. The sticky bit sits below the 53 bits a double keeps, so it breaks a tie correctly.
    #[allow(clippy::cast_precision_loss)]
    pub(crate) fn to_f64(self) -> f64 {
        let m = (self.top | u64::from(self.sticky)) as f64;
        let k = i32::try_from(self.bits.saturating_sub(64)).unwrap_or(i32::MAX);
        let v = m * 2f64.powi(k);
        if self.negative {
            -v
        } else {
            v
        }
    }

    /// The nearest float.
    #[allow(clippy::cast_precision_loss)]
    pub(crate) fn to_f32(self) -> f32 {
        let m = (self.top | u64::from(self.sticky)) as f32;
        let k = i32::try_from(self.bits.saturating_sub(64)).unwrap_or(i32::MAX);
        let v = m * 2f32.powi(k);
        if self.negative {
            -v
        } else {
            v
        }
    }
}

/// Drops a `+` and leading zeros, as PLK's `normalize` does, so `'+007'` is `7`, `'-0'` is `0`, and also `'-'` is
/// `0`. A radix prefix in the first two or three characters keeps the string, without a leading `+`. Only ASCII
/// characters are tested, so byte offsets are PLK's character offsets.
pub(crate) fn normalize(s: &str) -> Cow<'_, str> {
    let b = s.as_bytes();
    let at = |i: usize| b.get(i).copied();
    let is_sign = |c: Option<u8>| matches!(c, Some(b'-' | b'+'));
    let is_radix = |c: Option<u8>| matches!(c, Some(b'x' | b'X' | b'b' | b'B'));
    if b.is_empty() {
        return Cow::Borrowed(s);
    }
    if is_radix(at(1)) || (is_sign(at(0)) && is_radix(at(2))) {
        return Cow::Borrowed(if at(0) == Some(b'+') {
            s.get(1..).unwrap_or("")
        } else {
            s
        });
    }
    let negative = at(0) == Some(b'-');
    let start = usize::from(is_sign(at(0)));
    let drop = start.saturating_add(
        b.get(start..)
            .unwrap_or(&[])
            .iter()
            .take_while(|c| **c == b'0')
            .count(),
    );
    if drop == b.len() {
        Cow::Borrowed("0")
    } else if drop == 0 || (drop == 1 && negative) {
        Cow::Borrowed(s)
    } else if negative {
        Cow::Owned(format!("-{}", s.get(drop..).unwrap_or("")))
    } else {
        Cow::Borrowed(s.get(drop..).unwrap_or(""))
    }
}

/// The number in Ion text `s`, or `None` when `s` isn't exactly one Ion null or number.
pub(crate) fn read_number(s: &str) -> Option<IonNumber> {
    let mut r = Reader {
        s: s.as_bytes(),
        pos: 0,
    };
    let mut found = None;
    loop {
        r.skip_trivia()?;
        if r.peek().is_none() {
            return found;
        }
        match r.item()? {
            Item::VersionMarker => {}
            Item::Number(n) if found.is_none() => found = Some(n),
            Item::Number(_) => return None,
        }
    }
}

enum Item {
    VersionMarker,
    Number(IonNumber),
}

/// The type names of a typed null.
const NULL_TYPES: [&[u8]; 13] = [
    b"null",
    b"bool",
    b"int",
    b"float",
    b"decimal",
    b"timestamp",
    b"string",
    b"symbol",
    b"blob",
    b"clob",
    b"struct",
    b"list",
    b"sexp",
];

struct Reader<'s> {
    s: &'s [u8],
    pos: usize,
}

impl<'s> Reader<'s> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    fn peek_at(&self, k: usize) -> Option<u8> {
        self.s.get(self.pos.saturating_add(k)).copied()
    }

    fn bump(&mut self) {
        self.pos = self.pos.saturating_add(1);
    }

    fn rest(&self) -> &'s [u8] {
        self.s.get(self.pos..).unwrap_or(&[])
    }

    /// Skips whitespace and comments. `None` for a `/*` comment that doesn't end.
    fn skip_trivia(&mut self) -> Option<()> {
        loop {
            match (self.peek(), self.peek_at(1)) {
                (Some(b' ' | b'\t' | b'\n' | b'\r'), _) => self.bump(),
                (Some(b'/'), Some(b'/')) => {
                    while !matches!(self.peek(), None | Some(b'\n' | b'\r')) {
                        self.bump();
                    }
                }
                (Some(b'/'), Some(b'*')) => {
                    let rest = self.rest().get(2..)?;
                    let end = rest.windows(2).position(|w| w == b"*/")?;
                    self.pos = self.pos.saturating_add(end).saturating_add(4);
                }
                _ => return Some(()),
            }
        }
    }

    /// Whether `::` follows, after whitespace and comments. It consumes them only when it does.
    fn annotation_follows(&mut self) -> Option<bool> {
        let save = self.pos;
        self.skip_trivia()?;
        if self.peek() == Some(b':') && self.peek_at(1) == Some(b':') {
            self.pos = self.pos.saturating_add(2);
            Some(true)
        } else {
            self.pos = save;
            Some(false)
        }
    }

    /// One top-level value with its annotations.
    fn item(&mut self) -> Option<Item> {
        let mut annotated = false;
        loop {
            self.skip_trivia()?;
            match self.peek()? {
                c if is_ident_start(c) => {
                    let word = self.identifier();
                    if self.annotation_follows()? {
                        if !valid_annotation(word) {
                            return None;
                        }
                        annotated = true;
                        continue;
                    }
                    return self.word_value(word, annotated);
                }
                b'\'' => {
                    if self.rest().starts_with(b"'''") {
                        return None;
                    }
                    self.quoted_symbol()?;
                    if self.annotation_follows()? {
                        annotated = true;
                        continue;
                    }
                    // A symbol value.
                    return None;
                }
                b'-' | b'+' | b'0'..=b'9' => return self.number().map(Item::Number),
                _ => return None,
            }
        }
    }

    fn identifier(&mut self) -> &'s [u8] {
        let start = self.pos;
        while self.peek().is_some_and(is_ident_char) {
            self.bump();
        }
        self.s.get(start..self.pos).unwrap_or(&[])
    }

    /// A value that starts as an identifier: a typed null, `nan`, the version marker, or a symbol.
    fn word_value(&mut self, word: &[u8], annotated: bool) -> Option<Item> {
        match word {
            b"null" => {
                if self.peek() == Some(b'.') {
                    self.bump();
                    let ty = self.identifier();
                    if !NULL_TYPES.contains(&ty) {
                        return None;
                    }
                }
                Some(Item::Number(IonNumber::Null))
            }
            b"nan" => Some(Item::Number(IonNumber::Float(f64::NAN))),
            b"$ion_1_0" if !annotated => Some(Item::VersionMarker),
            _ => None,
        }
    }

    /// A quoted symbol, `'...'`, with its escapes checked. `None` when it is bad or doesn't end.
    fn quoted_symbol(&mut self) -> Option<()> {
        self.bump();
        loop {
            match self.peek()? {
                b'\'' => {
                    self.bump();
                    return Some(());
                }
                b'\\' => {
                    self.bump();
                    let hex = match self.peek()? {
                        b'a' | b'b' | b't' | b'n' | b'f' | b'r' | b'v' | b'?' | b'0' | b'\''
                        | b'"' | b'/' | b'\\' => 0,
                        b'x' => 2,
                        b'u' | b'U' => {
                            self.unicode_escape()?;
                            continue;
                        }
                        b'\n' => 0,
                        b'\r' => {
                            if self.peek_at(1) == Some(b'\n') {
                                self.bump();
                            }
                            0
                        }
                        _ => return None,
                    };
                    self.bump();
                    for _ in 0..hex {
                        if !self.peek()?.is_ascii_hexdigit() {
                            return None;
                        }
                        self.bump();
                    }
                }
                // A raw line break or control character isn't allowed in a quoted symbol.
                c if c < 0x20 && c != b'\t' => return None,
                _ => self.bump(),
            }
        }
    }

    /// `\\uHHHH` or `\\UHHHHHHHH`, at the `u` or `U`. A surrogate must be a high one escaped right before a low
    /// one, and `\\U` must be a code point.
    fn unicode_escape(&mut self) -> Option<()> {
        let c = self.hex_code()?;
        match c {
            0xD800..=0xDBFF => {
                if self.peek() != Some(b'\\') || self.peek_at(1) != Some(b'u') {
                    return None;
                }
                self.bump();
                matches!(self.hex_code()?, 0xDC00..=0xDFFF).then_some(())
            }
            0xDC00..=0xDFFF => None,
            c => (c <= 0x10FFFF).then_some(()),
        }
    }

    /// The code at `u` or `U`, then 4 or 8 hex digits.
    fn hex_code(&mut self) -> Option<u32> {
        let n = if self.peek()? == b'u' { 4 } else { 8 };
        self.bump();
        let mut v = 0u32;
        for _ in 0..n {
            let d = char::from(self.peek()?).to_digit(16)?;
            v = v.checked_mul(16)?.checked_add(d)?;
            self.bump();
        }
        Some(v)
    }

    /// A number, after an optional sign.
    fn number(&mut self) -> Option<IonNumber> {
        let mut negative = false;
        match self.peek() {
            Some(b'+') => {
                self.bump();
                return self.infinity(f64::INFINITY);
            }
            Some(b'-') => {
                self.bump();
                if self.peek() == Some(b'i') {
                    return self.infinity(f64::NEG_INFINITY);
                }
                negative = true;
            }
            _ => {}
        }
        if self.peek() == Some(b'0') {
            match self.peek_at(1) {
                Some(b'x' | b'X') => return self.radix(negative, 4),
                Some(b'b' | b'B') => return self.radix(negative, 1),
                _ => {}
            }
        }
        // The integer part: `0`, or digits that don't start with 0.
        let mut int = String::new();
        if self.peek() == Some(b'0') {
            self.bump();
            int.push('0');
            if self.peek().is_some_and(|c| c.is_ascii_digit() || c == b'_') {
                return None;
            }
        } else {
            self.digits(&mut int, u8::is_ascii_digit)?;
        }
        let mut frac = String::new();
        let mut decimal = false;
        if self.peek() == Some(b'.') {
            self.bump();
            decimal = true;
            if self.peek().is_some_and(|c| c.is_ascii_digit()) {
                self.digits(&mut frac, u8::is_ascii_digit)?;
            }
        }
        let mut exponent = None;
        let mut float = false;
        if let Some(c @ (b'e' | b'E' | b'd' | b'D')) = self.peek() {
            self.bump();
            float = matches!(c, b'e' | b'E');
            let mut e = String::new();
            if let Some(s @ (b'+' | b'-')) = self.peek() {
                if s == b'-' {
                    e.push('-');
                }
                self.bump();
            }
            self.digits(&mut e, u8::is_ascii_digit)?;
            exponent = Some(e);
        }
        self.end_of_number()?;
        if float {
            let text = format!(
                "{}{int}.{}e{}",
                if negative { "-" } else { "" },
                if frac.is_empty() { "0" } else { &frac },
                exponent.unwrap_or_default()
            );
            return text.parse::<f64>().ok().map(IonNumber::Float);
        }
        if !decimal && exponent.is_none() {
            return Exact::new(negative, Cow::Owned(int), 0).map(IonNumber::Exact);
        }
        // A decimal's scale, the fraction's length minus the exponent, must fit 32 bits, as in `BigDecimal`.
        let exp = match exponent {
            None => 0,
            Some(e) => parse_exponent(&e)?,
        };
        let frac_len = i64::try_from(frac.len()).ok()?;
        let scale = i32::try_from(frac_len.checked_sub(exp)?).ok()?;
        int.push_str(&frac);
        Exact::new(negative, Cow::Owned(int), 0)
            .map(|e| IonNumber::Exact(e.with_scale(i64::from(scale))))
    }

    /// `inf` after a sign.
    fn infinity(&mut self, v: f64) -> Option<IonNumber> {
        if self.identifier() != b"inf" {
            return None;
        }
        Some(IonNumber::Float(v))
    }

    /// The digits of a run, with an underscore allowed only between two digits. `None` for no digit or a bad
    /// underscore.
    fn digits(&mut self, out: &mut String, is_digit: fn(&u8) -> bool) -> Option<()> {
        if !self.peek().is_some_and(|c| is_digit(&c)) {
            return None;
        }
        loop {
            match self.peek() {
                Some(c) if is_digit(&c) => {
                    out.push(char::from(c));
                    self.bump();
                }
                Some(b'_') if self.peek_at(1).is_some_and(|c| is_digit(&c)) => self.bump(),
                Some(b'_') => return None,
                _ => return Some(()),
            }
        }
    }

    /// A hex or binary integer after its optional `-`: `0x` or `0b`, then digits of `bits` bits each.
    fn radix(&mut self, negative: bool, bits: u32) -> Option<IonNumber> {
        self.pos = self.pos.saturating_add(2);
        let mut digits = String::new();
        let is_digit: fn(&u8) -> bool = if bits == 4 {
            u8::is_ascii_hexdigit
        } else {
            |c| matches!(c, b'0' | b'1')
        };
        self.digits(&mut digits, is_digit)?;
        self.end_of_number()?;
        let values = digits
            .bytes()
            .map(|c| char::from(c).to_digit(16).unwrap_or(0))
            .skip_while(|d| *d == 0);
        let mut small = 0u128;
        let mut top = 0u64;
        let mut sticky = false;
        let mut count = 0u64;
        for d in values {
            if count <= 127 {
                small = small.checked_shl(bits)? | u128::from(d);
            }
            for i in (0..bits).rev() {
                let bit = (d >> i) & 1;
                if count < 64 {
                    top = (top << 1) | u64::from(bit);
                } else if bit == 1 {
                    sticky = true;
                }
                count = count.saturating_add(1);
            }
        }
        // The leading digit may have leading zero bits.
        let bit_len = if small != 0 && count <= 128 {
            128u64.saturating_sub(u64::from(small.leading_zeros()))
        } else {
            count.saturating_sub(u64::from(top.leading_zeros()))
        };
        if count <= 128 && bit_len <= 127 {
            let v = i128::try_from(small).ok()?;
            let e = Exact::from_i128(if negative { v.checked_neg()? } else { v });
            return Some(IonNumber::Exact(e));
        }
        // Shift the leading bits to the top of the 64.
        let lead = top.leading_zeros();
        let top = top.checked_shl(lead).unwrap_or(0);
        Some(IonNumber::Wide(Wide {
            negative,
            top,
            sticky,
            bits: bit_len,
        }))
    }

    /// A number must be followed by the end, whitespace or a comment.
    fn end_of_number(&self) -> Option<()> {
        match (self.peek(), self.peek_at(1)) {
            (None | Some(b' ' | b'\t' | b'\n' | b'\r'), _) => Some(()),
            (Some(b'/'), Some(b'/' | b'*')) => Some(()),
            _ => None,
        }
    }
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c == b'$'
}

fn is_ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$'
}

/// An identifier may annotate a value unless it is a keyword or a symbol ID outside the system symbol table.
fn valid_annotation(word: &[u8]) -> bool {
    if matches!(word, b"null" | b"true" | b"false" | b"nan") {
        return false;
    }
    match word.strip_prefix(b"$") {
        // Leading zeros are allowed: `$01` is `$1`.
        Some(id) if !id.is_empty() && id.iter().all(u8::is_ascii_digit) => {
            let id = id
                .iter()
                .skip_while(|c| **c == b'0')
                .copied()
                .collect::<Vec<u8>>();
            matches!(id.as_slice(), [b'1'..=b'9'])
        }
        _ => true,
    }
}

/// An exponent's digits as an `i64`, or `None` when it doesn't fit. Leading zeros are allowed.
fn parse_exponent(e: &str) -> Option<i64> {
    let (negative, digits) = match e.strip_prefix('-') {
        Some(d) => (true, d),
        None => (false, e),
    };
    let digits = digits.trim_start_matches('0');
    let v: i64 = if digits.is_empty() {
        0
    } else {
        digits.parse().ok()?
    };
    if negative {
        v.checked_neg()
    } else {
        Some(v)
    }
}
