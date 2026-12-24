//! One member of a JSON text, read without building the text's item.
//!
//! `JSON_VALUE(s, 'lax $.a.b')` needs one small value of the text, but the text must still be valid in full, because
//! invalid text goes to `ON ERROR`. So this reads the whole text in one pass, checks it as the fast path in
//! `fast.rs` does, and keeps only the value at the end of the member chain.
//!
//! It answers only when the parser followed by the path evaluator would give the same answer, and gives up with
//! `None` on everything else, which then takes that path from the start:
//!
//! - Every text the fast path gives up on, by the same rules: any error, a limit it can't prove is met, a lone
//!   surrogate. So this module never makes an error, and the exact path reports it, with its offset.
//! - A lax member step on an array, which unwraps it and can give several items.
//!
//! A repeated key takes the first member, as the evaluator's member step does. A key with an escape is compared after
//! it is decoded. Nothing recurses: the containers inside a skipped value are on a stack of flags.
//!
//! It allows indexing and arithmetic for the reasons `parse.rs` gives.

use partiql_json_item::MAX_TAPE_BYTES;

use super::fast::{exponent, skip_ws, string, value, Body};
use super::*;

/// The longest text, in bytes, that [`JsonTextParser::member`] reads. A tape takes at most 7 bytes for each byte of its
/// text, for `1.1`, and one for its version. So the tape of a text up to this length is under its cap, and the parser
/// can't refuse the text for its size.
const MAX_MEMBER_TEXT: usize = MAX_TAPE_BYTES / 8;

/// What a caller needs of the member's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Want {
    /// Only whether it is there.
    Existence,
    /// A scalar. An array or an object is only named.
    Scalar,
    /// Any item.
    Item,
}

/// The value at the end of a member chain.
#[derive(Debug)]
pub(crate) enum Member<'t> {
    /// A step found no member, or was on a scalar. In strict mode it may also have been on an array.
    Absent,
    /// It is there, and the caller wants no more.
    Present,
    /// An array or an object, for [`Want::Scalar`].
    Container,
    /// A string with no escape, which is a slice of the text.
    Str(&'t str),
    Item(JsonItem),
}

impl JsonTextParser {
    /// The value of the member chain `keys` of `text`, or `None` to give up. `keys` isn't empty.
    pub(crate) fn member<'t>(
        &mut self,
        text: &'t str,
        keys: &[Box<str>],
        strict: bool,
        want: Want,
    ) -> Option<Member<'t>> {
        let len = text.len();
        if len > MAX_MEMBER_TEXT || utf16::longer_than(text.as_bytes(), MAX_TEXT_LENGTH) {
            return None;
        }
        let found = match read(self, text, keys, strict, want) {
            Some(Found::Built) => self.builder.finish().ok().map(Member::Item),
            Some(Found::Absent) => Some(Member::Absent),
            Some(Found::Present) => Some(Member::Present),
            Some(Found::Container) => Some(Member::Container),
            Some(Found::Str(a, z)) => text.get(a..z).map(Member::Str),
            None => None,
        };
        self.clean_up();
        if len > KEPT_SCRATCH {
            self.builder = JsonBuilder::new();
        }
        found
    }
}

/// [`Member`], before the builder's item is taken.
enum Found {
    Absent,
    Present,
    Container,
    Str(usize, usize),
    /// The value is in the parser's builder.
    Built,
}

fn read(
    p: &mut JsonTextParser,
    text: &str,
    keys: &[Box<str>],
    strict: bool,
    want: Want,
) -> Option<Found> {
    let s = text.as_bytes();
    let mut pos = 0;
    let mut b = skip_ws(s, &mut pos)?;
    let mut objects = [false; MAX_DEPTH];
    // The objects open on the chain. Each is the value of the key before it.
    let mut open = 0;
    let mut found = Found::Absent;
    // Down the chain: `b` is the first byte of the value the next key is looked up in.
    for (i, key) in keys.iter().enumerate() {
        if b != b'{' {
            if b == b'[' && !strict {
                return None;
            }
            pos = skip_value(s, text, pos, b, open, &mut objects, &mut p.scratch)?;
            break;
        }
        if open >= MAX_DEPTH {
            return None;
        }
        open += 1;
        pos += 1;
        b = skip_ws(s, &mut pos)?;
        if b == b'}' {
            pos += 1;
            open -= 1;
            break;
        }
        if !find(
            s,
            text,
            &mut pos,
            &mut b,
            key,
            open,
            &mut objects,
            &mut p.scratch,
        )? {
            // The object is read to its end.
            open -= 1;
            break;
        }
        if i + 1 == keys.len() {
            (found, pos) = target(p, text, pos, b, open, want, &mut objects)?;
        }
    }
    // Back up: the rest of each open object.
    while open > 0 {
        while next_member(s, &mut pos)? {
            b = skip_ws(s, &mut pos)?;
            key_and_colon(s, text, &mut pos, &mut b, &mut p.scratch)?;
            pos = skip_value(s, text, pos, b, open, &mut objects, &mut p.scratch)?;
        }
        open -= 1;
    }
    // Only whitespace may follow the root value.
    (skip_ws(s, &mut pos).is_none() && pos == s.len()).then_some(found)
}

/// Reads the members of an object from the key at `b` up to the first one named `key`, and leaves `b` and `pos` on
/// its value. Returns false, with `pos` past the object's end, if there is none.
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(debug_assertions), inline(always))]
fn find(
    s: &[u8],
    text: &str,
    pos: &mut usize,
    b: &mut u8,
    key: &str,
    open: usize,
    objects: &mut [bool; MAX_DEPTH],
    scratch: &mut String,
) -> Option<bool> {
    loop {
        let is_key = match key_and_colon(s, text, pos, b, scratch)? {
            Body::Raw(a, z) => s[a..z] == *key.as_bytes(),
            Body::Scratch => scratch.as_str() == key,
        };
        if is_key {
            return Some(true);
        }
        *pos = skip_value(s, text, *pos, *b, open, objects, scratch)?;
        if !next_member(s, pos)? {
            return Some(false);
        }
        *b = skip_ws(s, pos)?;
    }
}

/// After a member: true past a comma, and false past the object's end.
#[cfg_attr(not(debug_assertions), inline(always))]
fn next_member(s: &[u8], pos: &mut usize) -> Option<bool> {
    let b = skip_ws(s, pos)?;
    *pos += 1;
    match b {
        b',' => Some(true),
        b'}' => Some(false),
        _ => None,
    }
}

/// Reads a key, which starts at `b`, and its colon, and leaves `b` and `pos` on the value's first byte.
#[cfg_attr(not(debug_assertions), inline(always))]
fn key_and_colon(
    s: &[u8],
    text: &str,
    pos: &mut usize,
    b: &mut u8,
    scratch: &mut String,
) -> Option<Body> {
    if *b != b'"' {
        return None;
    }
    let key = string(s, text, pos, MAX_KEY_LENGTH, scratch)?;
    if skip_ws(s, pos)? != b':' {
        return None;
    }
    *pos += 1;
    *b = skip_ws(s, pos)?;
    Some(key)
}

/// Reads the value at the end of the chain, inside `open` objects. Returns where it ends.
fn target(
    p: &mut JsonTextParser,
    text: &str,
    mut pos: usize,
    b: u8,
    open: usize,
    want: Want,
    objects: &mut [bool; MAX_DEPTH],
) -> Option<(Found, usize)> {
    let s = text.as_bytes();
    let found = match (want, b) {
        (Want::Existence, _) => Found::Present,
        (Want::Scalar, b'{' | b'[') => Found::Container,
        (_, b'"') => {
            let body = string(s, text, &mut pos, MAX_STRING_LENGTH, &mut p.scratch)?;
            if let Body::Raw(a, z) = body {
                return Some((Found::Str(a, z), pos));
            }
            // A later string can overwrite the scratch buffer, so the builder keeps a string with an escape.
            p.builder.string(&p.scratch).ok()?;
            return Some((Found::Built, pos));
        }
        _ => return Some((Found::Built, value(p, text, pos, b, MAX_DEPTH - open)?)),
    };
    let end = skip_value(s, text, pos, b, open, objects, &mut p.scratch)?;
    Some((found, end))
}

/// Checks the value that starts with `b` at `pos`, inside `open` containers, by the rules of the fast path. Returns
/// where it ends. When `fast.rs` gets a new reason to give up, it belongs here too. `objects` is room for its stack:
/// whether each container opened here is an object, outermost first.
#[allow(clippy::too_many_arguments)]
fn skip_value(
    s: &[u8],
    text: &str,
    mut pos: usize,
    mut b: u8,
    open: usize,
    objects: &mut [bool; MAX_DEPTH],
    scratch: &mut String,
) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_object = false;
    loop {
        // `b` is the first byte of a value, at `pos`.
        match b {
            b'"' => {
                string(s, text, &mut pos, MAX_STRING_LENGTH, scratch)?;
            }
            b'-' | b'0'..=b'9' => pos = skip_number(s, text, pos)?,
            b'{' | b'[' => {
                if open + depth >= MAX_DEPTH {
                    return None;
                }
                in_object = b == b'{';
                objects[depth] = in_object;
                depth += 1;
                pos += 1;
                b = skip_ws(s, &mut pos)?;
                if b != if in_object { b'}' } else { b']' } {
                    if in_object {
                        key_and_colon(s, text, &mut pos, &mut b, scratch)?;
                    }
                    continue;
                }
                pos += 1;
                depth -= 1;
                in_object = depth > 0 && objects[depth - 1];
            }
            b't' if s.get(pos..pos + 4) == Some(b"true") => pos += 4,
            b'f' if s.get(pos..pos + 5) == Some(b"false") => pos += 5,
            b'n' if s.get(pos..pos + 4) == Some(b"null") => pos += 4,
            _ => return None,
        }
        // After a value: a comma and the next value, or the ends of containers.
        loop {
            if depth == 0 {
                return Some(pos);
            }
            b = skip_ws(s, &mut pos)?;
            pos += 1;
            if b == b',' {
                b = skip_ws(s, &mut pos)?;
                if in_object {
                    key_and_colon(s, text, &mut pos, &mut b, scratch)?;
                }
                break;
            }
            if b != if in_object { b'}' } else { b']' } {
                return None;
            }
            depth -= 1;
            in_object = depth > 0 && objects[depth - 1];
        }
    }
}

/// Checks a number that starts at `start`, as `number` in `fast.rs` does, so change the two together. Returns where
/// it ends.
#[cfg_attr(not(debug_assertions), inline(always))]
fn skip_number(s: &[u8], text: &str, start: usize) -> Option<usize> {
    let int_start = start + usize::from(s[start] == b'-');
    let mut p = skip_digits(s, int_start);
    let mut digits = p - int_start;
    // No digit, or a leading zero.
    if digits == 0 || (s[int_start] == b'0' && digits > 1) {
        return None;
    }
    if s.get(p) == Some(&b'.') {
        let frac_start = p + 1;
        p = skip_digits(s, frac_start);
        if p == frac_start {
            return None;
        }
        digits += p - frac_start;
    }
    if s.get(p).is_some_and(|&e| e | 0x20 == b'e') {
        // The range check needs the number's value.
        return exponent(s, text, start, p + 1).map(|(_, end)| end);
    }
    // The fast path leaves longer numbers to the exact path.
    (digits <= MAX_I128_DIGITS).then_some(p)
}

#[cfg_attr(not(debug_assertions), inline(always))]
fn skip_digits(s: &[u8], mut p: usize) -> usize {
    while s.get(p).is_some_and(u8::is_ascii_digit) {
        p += 1;
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(text: &str, keys: &[&str], strict: bool, want: Want) -> Option<String> {
        let keys: Vec<Box<str>> = keys.iter().map(|k| (*k).into()).collect();
        let mut p = JsonTextParser::new();
        let m = p.member(text, &keys, strict, want)?;
        Some(match m {
            Member::Absent => "absent".into(),
            Member::Present => "present".into(),
            Member::Container => "container".into(),
            Member::Str(s) => format!("str {s}"),
            Member::Item(i) => format!(
                "item {}",
                crate::write(i.view(), usize::MAX).unwrap().unwrap()
            ),
        })
    }

    /// The differential tests still pass if the reader gives up on every text, so this checks that it answers the
    /// texts it is for.
    #[test]
    fn it_answers_member_chains_over_valid_text() {
        let doc = r#" {"x":[1,{"a":2}],"a":{"b":"v","b":"w","c":[1.5,-2e3],"n":-7,"\u0065":"\n"},"a":1,"t":[true,false,null,{}]} "#;
        for (keys, want, expected) in [
            (&["a", "b"][..], Want::Scalar, "str v"),
            (&["a", "b"], Want::Existence, "present"),
            (&["a", "c"], Want::Scalar, "container"),
            (&["a", "c"], Want::Item, "item [1.5,-2.0E3]"),
            (&["a", "n"], Want::Scalar, "item -7"),
            (&["a", "e"], Want::Scalar, r#"item "\n""#),
            (&["a", "zz"], Want::Scalar, "absent"),
            (&["a", "b", "c"], Want::Scalar, "absent"),
            (&["zz"], Want::Item, "absent"),
        ] {
            for strict in [false, true] {
                let got = member(doc, keys, strict, want);
                assert_eq!(got.as_deref(), Some(expected), "{keys:?} {want:?} {strict}");
            }
        }
        // A step on an array: lax unwraps it, which this leaves to the evaluator.
        for (text, keys) in [("[]", &["a"][..]), (r#"{"a":[{"b":1}]}"#, &["a", "b"])] {
            assert_eq!(member(text, keys, false, Want::Item), None);
            assert_eq!(
                member(text, keys, true, Want::Item).as_deref(),
                Some("absent")
            );
        }
        assert_eq!(
            member("12", &["a"], false, Want::Item).as_deref(),
            Some("absent")
        );
        assert_eq!(
            member("{}", &["a"], false, Want::Item).as_deref(),
            Some("absent")
        );
    }

    #[test]
    fn it_gives_up_on_bad_text_wherever_it_is() {
        for bad in [
            r#"{"a":1}}"#,
            r#"{"a":1,}"#,
            r#"{"a":1"#,
            r#"{"a":1,"b":01}"#,
            r#"{"a":1,"b":1e400}"#,
            r#"{"a":1,"b":123456789012345678901234567890123456789}"#,
            r#"{"a":1,"b":"\uD800"}"#,
            r#"{"b":tru,"a":1}"#,
            r#"{"b":[1,{"c":2],"a":1}"#,
            r#"{"a":1} x"#,
            r#"{"a" 1}"#,
            "",
        ] {
            for want in [Want::Existence, Want::Scalar, Want::Item] {
                assert_eq!(member(bad, &["a"], false, want), None, "{bad}");
            }
        }
    }

    #[test]
    fn it_counts_the_chain_in_the_nesting_limit() {
        // `depth` levels in all: the root, the object `a` and the arrays in `b`, or beside it.
        let doc = |depth: usize, key: &str| {
            let (open, close) = ("[".repeat(depth - 2), "]".repeat(depth - 2));
            format!(r#"{{"a":{{"{key}":{open}{close}}}}}"#)
        };
        for (key, expected) in [("b", "present"), ("c", "absent")] {
            let (ok, deep) = (doc(MAX_DEPTH, key), doc(MAX_DEPTH + 1, key));
            let got = member(&ok, &["a", "b"], false, Want::Existence);
            assert_eq!(got.as_deref(), Some(expected));
            assert_eq!(member(&deep, &["a", "b"], false, Want::Existence), None);
            assert!(member(&ok, &["a", "b"], false, Want::Item).is_some());
            assert_eq!(member(&deep, &["a", "b"], false, Want::Item), None);
        }
    }
}
