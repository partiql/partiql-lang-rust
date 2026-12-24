//! The fast path of the JSON text parser.
//!
//! Most texts are valid and inside every limit. For those, Jackson's read-ahead and chunk boundaries don't matter:
//! they only decide which error PLK reports, and where. So the fast path reads a text in one pass and either
//! builds its item or gives up. It gives up on any error, on any limit it can't prove is met, and on anything rare,
//! such as a lone surrogate or a key with an escape under unique keys. Then the exact path in `parse.rs` reads the
//! text again from its start, and reports PLK's error or builds the item.
//!
//! So the fast path must never accept a text that the exact path refuses, and must build the same item when both
//! accept. It may give up on a text that the exact path accepts: that only costs time. The golden file,
//! JSONTestSuite and the `fuzz_json_text` target compare the two paths on every text.
//!
//! `member.rs` checks the values it skips by the same rules, in `skip_value` and `skip_number`. When this file gets a
//! new reason to give up, add it there too, or a member read would accept a text the exact path refuses.
//!
//! What makes it fast:
//!
//! - A string body is scanned 8 bytes at a time for a quote, a backslash or a control character, with SWAR
//!   arithmetic on a `u64`. No UTF-16 units are counted: a string's UTF-16 length is at most its length in bytes,
//!   escapes included, so only a string longer in bytes than its limit is counted.
//! - A number's digits are read once, into a `u64` when they fit.
//! - The position is a local, which stays in a register, and the usual case of each step is tested first.
//!
//! It allows indexing and arithmetic for the reasons `parse.rs` gives. Every index is below the text's length,
//! after a check or from `find_stop`, which returns at most the length.

use super::*;

/// One in each byte.
const ONES: u64 = 0x0101_0101_0101_0101;
/// The high bit of each byte.
const HIGHS: u64 = 0x8080_8080_8080_8080;
/// `"` in each byte.
const QUOTES: u64 = 0x2222_2222_2222_2222;
/// `\` in each byte.
const BACKSLASHES: u64 = 0x5C5C_5C5C_5C5C_5C5C;
/// A space, the first character that isn't a control character, in each byte.
const SPACES: u64 = 0x2020_2020_2020_2020;

/// Sets the high bit of each byte of `w` that is `"`, `\` or a control character, below U+0020. The lowest set bit
/// is exact. Bits above it can be set by a borrow, so only the lowest one is used.
#[inline(always)]
fn string_stops(w: u64) -> u64 {
    let q = w ^ QUOTES;
    let b = w ^ BACKSLASHES;
    // A byte is zero, or below 0x20, exactly when subtracting borrows into its high bit while its own high bit is
    // clear. A byte of 0x80 or more never matches, since its high bit is set.
    ((q.wrapping_sub(ONES) & !q) | (b.wrapping_sub(ONES) & !b) | (w.wrapping_sub(SPACES) & !w))
        & HIGHS
}

#[inline(always)]
fn is_stop(b: u8) -> bool {
    b == b'"' || b == b'\\' || b < 0x20
}

/// The first `"`, `\` or control character in `s` from `p`, or `s.len()` if there is none.
#[inline(always)]
fn find_stop(s: &[u8], mut p: usize) -> usize {
    while let Some(w) = s.get(p..).and_then(<[u8]>::first_chunk::<8>) {
        let stops = string_stops(u64::from_le_bytes(*w));
        if stops != 0 {
            // The little-endian word's lowest bit is its first byte.
            return p + (stops.trailing_zeros() / 8) as usize;
        }
        p += 8;
    }
    while p < s.len() && !is_stop(s[p]) {
        p += 1;
    }
    p
}

#[inline(always)]
fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

/// The next byte at or after `pos` that isn't whitespace, with `pos` moved to it. `None` at the end of the text,
/// or at a control character that isn't whitespace.
#[inline(always)]
pub(super) fn skip_ws(s: &[u8], pos: &mut usize) -> Option<u8> {
    let b = *s.get(*pos)?;
    if b > b' ' {
        return Some(b);
    }
    skip_ws_slow(s, pos)
}

#[inline(never)]
fn skip_ws_slow(s: &[u8], pos: &mut usize) -> Option<u8> {
    loop {
        let b = *s.get(*pos)?;
        if b > b' ' {
            return Some(b);
        }
        if !is_ws(b) {
            return None;
        }
        *pos += 1;
    }
}

/// Where a string's text is, after [`string`].
pub(super) enum Body {
    /// `start..end` of the text: the string has no escape.
    Raw(usize, usize),
    /// The scratch buffer holds its unescaped text.
    Scratch,
}

/// Builds the item of `text` in the parser's builder, or gives up with `None`. On `None` the builder, frames and
/// key sets hold a partial parse, which the caller clears.
pub(super) fn parse(p: &mut JsonTextParser, text: &str, unique_keys: bool) -> Option<()> {
    let s = text.as_bytes();
    let mut pos = 0;
    let b = skip_ws(s, &mut pos)?;
    pos = value_in(p, text, unique_keys, pos, b, MAX_DEPTH)?;
    // Only whitespace may follow the root value.
    (skip_ws(s, &mut pos).is_none() && pos == s.len()).then_some(())
}

/// Writes the value that starts with `b` at `pos` to the parser's builder, or gives up with `None`. The value may
/// nest `max_depth` levels. The parser must be clean. Returns where the value ends.
#[inline(never)]
pub(super) fn value(
    p: &mut JsonTextParser,
    text: &str,
    pos: usize,
    b: u8,
    max_depth: usize,
) -> Option<usize> {
    value_in(p, text, false, pos, b, max_depth)
}

/// [`value`], inlined in optimized builds, so [`parse`] is one function with a constant depth.
#[cfg_attr(not(debug_assertions), inline(always))]
fn value_in(
    p: &mut JsonTextParser,
    text: &str,
    unique_keys: bool,
    mut pos: usize,
    mut b: u8,
    max_depth: usize,
) -> Option<usize> {
    let s = text.as_bytes();
    let JsonTextParser {
        builder,
        frames,
        keys,
        scratch,
        ..
    } = p;
    // Whether the innermost open container is an object.
    let mut in_object = false;
    loop {
        // `b` is the first byte of a value, at `pos`.
        match b {
            b'{' | b'[' => {
                in_object = b == b'{';
                // The exact path's depth check, which is an error there.
                if frames.len() >= max_depth {
                    return None;
                }
                frames.push(Frame {
                    is_object: in_object,
                    count: 0,
                    keys: (in_object && unique_keys).then(|| keys.take()),
                    key_mark: 0,
                });
                if in_object {
                    builder.begin_object().ok()?;
                } else {
                    builder.begin_array().ok()?;
                }
                pos += 1;
                b = skip_ws(s, &mut pos)?;
                if b != if in_object { b'}' } else { b']' } {
                    if in_object {
                        b = member(
                            s,
                            text,
                            &mut pos,
                            b,
                            builder,
                            frames,
                            keys,
                            scratch,
                            unique_keys,
                        )?;
                    }
                    continue;
                }
                pos += 1;
                in_object = end(frames, keys, builder)?;
            }
            b'"' => {
                match string(s, text, &mut pos, MAX_STRING_LENGTH, scratch)? {
                    Body::Raw(a, z) => builder.string_in(text, a..z),
                    Body::Scratch => builder.string(scratch),
                }
                .ok()?;
            }
            b'-' | b'0'..=b'9' => pos = number(s, text, pos, builder)?,
            b't' => {
                if s.get(pos..pos + 4) != Some(b"true") {
                    return None;
                }
                pos += 4;
                builder.bool(true).ok()?;
            }
            b'f' => {
                if s.get(pos..pos + 5) != Some(b"false") {
                    return None;
                }
                pos += 5;
                builder.bool(false).ok()?;
            }
            b'n' => {
                if s.get(pos..pos + 4) != Some(b"null") {
                    return None;
                }
                pos += 4;
                builder.null().ok()?;
            }
            _ => return None,
        }
        // After a value: a comma and the next value, or the ends of containers.
        loop {
            if frames.is_empty() {
                return Some(pos);
            }
            b = skip_ws(s, &mut pos)?;
            if b == b',' {
                pos += 1;
                b = skip_ws(s, &mut pos)?;
                if in_object {
                    b = member(
                        s,
                        text,
                        &mut pos,
                        b,
                        builder,
                        frames,
                        keys,
                        scratch,
                        unique_keys,
                    )?;
                }
                break;
            }
            if b != if in_object { b'}' } else { b']' } {
                return None;
            }
            pos += 1;
            in_object = end(frames, keys, builder)?;
        }
    }
}

/// Closes the innermost container. Returns whether the one around it, if any, is an object.
#[inline(always)]
fn end(frames: &mut Vec<Frame>, keys: &mut KeySets, builder: &mut JsonBuilder) -> Option<bool> {
    if let Some(set) = frames.pop()?.keys {
        keys.give_back(set);
    }
    builder.end().ok()?;
    Some(frames.last().is_some_and(|f| f.is_object))
}

/// Reads a member's key, which starts at `b`, and its colon, and writes the key. Returns the first byte of the
/// value, with `pos` on it.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn member(
    s: &[u8],
    text: &str,
    pos: &mut usize,
    b: u8,
    builder: &mut JsonBuilder,
    frames: &mut [Frame],
    keys: &mut KeySets,
    scratch: &mut String,
    unique_keys: bool,
) -> Option<u8> {
    if b != b'"' {
        return None;
    }
    match string(s, text, pos, MAX_KEY_LENGTH, scratch)? {
        Body::Raw(a, z) => {
            if unique_keys {
                check_unique(s, a, z, frames, keys)?;
            }
            builder.key_in(text, a..z).ok()?;
        }
        // Keys with escapes are rare. Under unique keys the exact path checks them.
        Body::Scratch if unique_keys => return None,
        Body::Scratch => builder.key(scratch).ok()?,
    }
    // Most texts have no whitespace around the colon.
    if let Some(&[b':', v]) = s.get(*pos..*pos + 2) {
        if v > b' ' {
            *pos += 1;
            return Some(v);
        }
    }
    if skip_ws(s, pos)? != b':' {
        return None;
    }
    *pos += 1;
    skip_ws(s, pos)
}

/// Adds the key at `a..z` of the text to the innermost object's set. `None` if it is a repeat.
#[inline(never)]
fn check_unique(s: &[u8], a: usize, z: usize, frames: &mut [Frame], keys: &KeySets) -> Option<()> {
    let k = &s[a..z];
    let set = frames.last_mut()?.keys.as_mut()?;
    let (start, len) = (u32::try_from(a).ok()?, u32::try_from(z - a).ok()?);
    let new = set.insert(keys.hash(k), start, len, k, |st, len| {
        // u32 to usize never truncates on the targets PLR supports.
        &s[st as usize..st as usize + len as usize]
    })?;
    new.then_some(())
}

/// Reads a string whose opening quote is at `pos`, and leaves `pos` past its closing quote. A string with an
/// escape is unescaped into `scratch`. `None` for a control character, a bad or lone surrogate escape, or a string
/// over `max` UTF-16 units.
#[inline(always)]
pub(super) fn string(
    s: &[u8],
    text: &str,
    pos: &mut usize,
    max: usize,
    scratch: &mut String,
) -> Option<Body> {
    let start = *pos + 1;
    let p = find_stop(s, start);
    if s.get(p) == Some(&b'"') {
        *pos = p + 1;
        // A string's UTF-16 length is at most its byte length.
        if p - start > max && utf16::units(&s[start..p]) > max {
            return None;
        }
        return Some(Body::Raw(start, p));
    }
    escaped(s, text, pos, start, p, max, scratch)
}

/// The rest of [`string`], from `p`, the first stop, which isn't the closing quote.
#[inline(never)]
fn escaped(
    s: &[u8],
    text: &str,
    pos: &mut usize,
    start: usize,
    mut p: usize,
    max: usize,
    out: &mut String,
) -> Option<Body> {
    out.clear();
    let mut seg = start;
    loop {
        // `p` is at a stop, or the end of the text.
        match s.get(p) {
            Some(b'"') => break,
            Some(b'\\') => {}
            _ => return None,
        }
        out.push_str(&text[seg..p]);
        // The escaped character and the escape's length.
        let (ch, n) = match *s.get(p + 1)? {
            b'"' => ('"', 2),
            b'\\' => ('\\', 2),
            b'/' => ('/', 2),
            b'b' => ('\u{8}', 2),
            b'f' => ('\u{c}', 2),
            b'n' => ('\n', 2),
            b'r' => ('\r', 2),
            b't' => ('\t', 2),
            b'u' => match hex4(s, p + 2)? {
                hi @ 0xD800..=0xDBFF => {
                    // Only a high surrogate followed at once by an escaped low one.
                    if s.get(p + 6..p + 8) != Some(b"\\u") {
                        return None;
                    }
                    let lo = hex4(s, p + 8)?;
                    if !(0xDC00..=0xDFFF).contains(&lo) {
                        return None;
                    }
                    (
                        char::from_u32(0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00))?,
                        12,
                    )
                }
                // A lone low surrogate is not a char.
                v => (char::from_u32(v)?, 6),
            },
            _ => return None,
        };
        p += n;
        out.push(ch);
        seg = p;
        p = find_stop(s, p);
    }
    out.push_str(&text[seg..p]);
    *pos = p + 1;
    // Each escape is at least as long in the text as in UTF-16, so the text's bytes bound the length.
    if p - start > max && out.encode_utf16().count() > max {
        return None;
    }
    Some(Body::Scratch)
}

/// Reads and writes a number that starts at `start`, as `number_value` in `parse.rs` writes it. Returns where it
/// ends.
#[inline(always)]
fn number(s: &[u8], text: &str, start: usize, builder: &mut JsonBuilder) -> Option<usize> {
    let neg = s[start] == b'-';
    let int_start = start + usize::from(neg);
    let mut p = int_start;
    let mut acc = 0u64;
    while let Some(&d) = s.get(p) {
        if !d.is_ascii_digit() {
            break;
        }
        acc = acc.wrapping_mul(10).wrapping_add(u64::from(d - b'0'));
        p += 1;
    }
    let int_len = p - int_start;
    // No digit, or a leading zero.
    if int_len == 0 || (s[int_start] == b'0' && int_len > 1) {
        return None;
    }
    let mut frac_len = 0;
    if s.get(p) == Some(&b'.') {
        p += 1;
        let frac_start = p;
        while let Some(&d) = s.get(p) {
            if !d.is_ascii_digit() {
                break;
            }
            acc = acc.wrapping_mul(10).wrapping_add(u64::from(d - b'0'));
            p += 1;
        }
        frac_len = p - frac_start;
        if frac_len == 0 {
            return None;
        }
    }
    if s.get(p).is_some_and(|&e| e | 0x20 == b'e') {
        return double(s, text, start, p + 1, builder);
    }
    let digits = int_len + frac_len;
    let abs = if digits <= 19 {
        // At most 19 digits fit a u64.
        i128::from(acc)
    } else if digits <= MAX_I128_DIGITS {
        s[int_start..p]
            .iter()
            .filter(|d| d.is_ascii_digit())
            .fold(0i128, |acc, d| acc * 10 + i128::from(d - b'0'))
    } else {
        return None;
    };
    let v = if neg { -abs } else { abs };
    let scale = match frac_len {
        0 => None,
        n => Some(u16::try_from(n).ok()?),
    };
    exact_number(builder, v, scale).ok()?;
    Some(p)
}

/// The longest number with an exponent the fast path reads. A double needs at most 24 characters, such as
/// `-2.2250738585072014E-308`. A longer number takes the exact path, which checks the length limit.
const MAX_FAST_DOUBLE_LENGTH: usize = 32;

/// The rest of a number with an exponent, from `p`, past the `e`.
#[inline(never)]
fn double(
    s: &[u8],
    text: &str,
    start: usize,
    p: usize,
    builder: &mut JsonBuilder,
) -> Option<usize> {
    let (d, end) = exponent(s, text, start, p)?;
    builder.double(d).ok()?;
    Some(end)
}

/// The value of a number with an exponent, and where it ends. `p` is past its `e`.
pub(super) fn exponent(s: &[u8], text: &str, start: usize, mut p: usize) -> Option<(f64, usize)> {
    if matches!(s.get(p), Some(b'-' | b'+')) {
        p += 1;
    }
    let exp_start = p;
    while s.get(p).is_some_and(u8::is_ascii_digit) {
        p += 1;
    }
    // No exponent digit, or a number that may be over a length limit.
    if p == exp_start || p - start > MAX_FAST_DOUBLE_LENGTH {
        return None;
    }
    let d: f64 = text[start..p].parse().ok()?;
    d.is_finite().then_some((d, p))
}

/// The value of the 4 hex digits at `at`.
#[inline]
fn hex4(s: &[u8], at: usize) -> Option<u32> {
    let mut v = 0;
    for &b in s.get(at..at + 4)? {
        v = v * 16 + hex(b)?;
    }
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every agreement test still passes if the fast path gives up on every text, so this checks that it takes the
    /// texts it is for, and gives up on the cases it leaves to the exact path.
    #[test]
    fn the_fast_path_takes_valid_text_and_gives_up_on_rare_cases() {
        let takes = [
            r#"{"id":1234567,"name":"ab cd","active":true,"score":12.34,"tags":["a","bc",""],"geo":{"lat":1.5,"lon":-0.25}}"#,
            r#"[0,-0,2147483648,-2.5e-3,0.001,null,false,"a\n\u00e9\uD83D\uDE00"]"#,
            "  {\n\t\"a\" : [ 1 , 2 ] ,\r\n \"b\" : { } }  ",
            "\"caf\u{e9}\"",
            "12",
            // The i128 arm: 20 to 38 digits.
            "[12345678901234567890,-1234567890123456789012345678901234.5678]",
            // Escapes past the first 8-byte word, and a string of several words.
            r#"["abcdefghijklmnop\tqrstuvwxyz\u0041\"","0123456789abcdefghijklmnopqrstuvwxyz"]"#,
        ];
        for unique_keys in [false, true] {
            for text in takes {
                let mut p = JsonTextParser::new();
                assert!(
                    parse(&mut p, text, unique_keys).is_some(),
                    "{text:?}, unique keys {unique_keys}"
                );
            }
        }
        // An escaped key is taken with unique keys off, and left to the exact path with them on.
        let mut p = JsonTextParser::new();
        assert!(parse(&mut p, r#"{"long key \u0041 past a word":1}"#, false).is_some());
        let gives_up = [
            (r#""\uD800""#, false),
            ("123456789012345678901234567890123456789", false),
            ("1e400", false),
            (r#"{"\u0061":1}"#, true),
            (r#"{"a":1,"a":2}"#, true),
            ("[1,]", false),
            ("", false),
        ];
        for (text, unique_keys) in gives_up {
            let mut p = JsonTextParser::new();
            assert!(
                parse(&mut p, text, unique_keys).is_none(),
                "{text:?}, unique keys {unique_keys}"
            );
        }
    }

    /// The byte scan that `find_stop` must agree with.
    fn naive(s: &[u8], p: usize) -> usize {
        (p..s.len()).find(|&i| is_stop(s[i])).unwrap_or(s.len())
    }

    #[test]
    fn find_stop_matches_a_byte_scan() {
        // Every byte value at every position of a 17-byte string, so both the word loop and the tail see it.
        for at in 0..17 {
            for b in 0..=255u8 {
                let mut s = vec![b'a'; 17];
                s[at] = b;
                for from in 0..s.len() {
                    assert_eq!(
                        find_stop(&s, from),
                        naive(&s, from),
                        "{b:#x} at {at} from {from}"
                    );
                }
            }
        }
        // Stops in every pair of positions, among bytes next to the stops' values, which a borrow could confuse.
        for (i, j) in (0..8).flat_map(|i| (0..8).map(move |j| (i, j))) {
            let mut s = [0x7Fu8, 0x80, 0xFF, 0x21, 0x23, 0x5B, 0x5D, 0x1F];
            s[i] = b'"';
            s[j] = 0x00;
            assert_eq!(find_stop(&s, 0), naive(&s, 0));
        }
    }
}
