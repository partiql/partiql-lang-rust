//! The JSON text parser.
//!
//! A text first goes to the fast path in `fast.rs`, which builds the item of a valid text in one pass, or gives up.
//! A text it gives up on, which includes every text with an error, goes to the exact path in this file, which
//! reads it again from the start.
//!
//! The exact path works in two stages, as PLK does with Jackson. The lexer (`next_token` and the methods it calls)
//! follows Jackson 2.17.3's `ReaderBasedJsonParser.nextToken`, including what it reads ahead and where it reports
//! each error. The reader (`run`) follows PLK's `JsonTextParser.Reader`: it checks each token Jackson would return
//! and writes it to the builder. Nothing recurses: open containers are on an explicit stack.
//!
//! # Indexing and arithmetic
//!
//! This module allows `clippy::indexing_slicing` and `clippy::arithmetic_side_effects`, which the rest of the
//! crate denies. The scanner reads one byte at a time, and writing each read and each step as a checked call would
//! hide Jackson's control flow, which the module has to follow exactly. The invariants instead:
//!
//! - Every byte index is below the text's length: each read follows a check against `len` or against a chunk
//!   limit that is at most `len`, or reads a byte that an earlier check already proved is there.
//! - Every slice is between two positions the scanner reached, so it is in bounds and on character boundaries.
//! - Positions and counts are at most the text's length, 60,000,000 bytes, so no addition can overflow.
//!
//! `fast.rs`, and `member.rs`, which reads one member of a text for the query operators, keep the same invariants.
//! The golden file, JSONTestSuite and the random texts in `tests/data/plk-golden/README.md` run these paths with no
//! panic. `unwrap`, `expect` and truncating casts stay denied here.
#![allow(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

use std::str::from_utf8;

use partiql_json_item::{BuildError, JsonBuilder, JsonItem};

use crate::error::{InvalidTextReason as R, JsonError, JsonLimit};
use crate::ident;
use crate::keys::{KeySet, KeySets, IN_KEY_BUFFER};
use crate::utf16;
use crate::{
    MAX_DEPTH, MAX_KEY_LENGTH, MAX_NUMBER_LENGTH, MAX_NUMBER_PREVIEW_LENGTH, MAX_STRING_LENGTH,
    MAX_TEXT_LENGTH,
};

mod fast;
mod member;

pub(crate) use member::{Member, Want};

/// A text longer than this, in UTF-16 units, is read by Jackson from a `Reader`, in chunks
/// (`JsonFactory.createParser(String)`).
const CHUNKED_TEXT: usize = 0x8000;

/// The size, in UTF-16 units, of Jackson's chunks with a fresh buffer pool (`BufferRecycler.CHAR_BUFFER_LENGTHS`).
const CHUNK: usize = 4_000;

/// The TYPE of an out-of-range number, as PLK writes `PType.doublePrecision()`.
const DOUBLE_TYPE: &str = "DOUBLE";

/// The most bytes [`JsonTextParser`] keeps in its scratch buffers between texts. After a longer text, it also
/// drops its builder.
const KEPT_SCRATCH: usize = 1 << 20;

/// EXPERIMENTAL: parses JSON text into an SQL/JSON item. With `unique_keys`, as for `WITH UNIQUE KEYS`, a repeated
/// key in any object is [`JsonError::JsonDuplicateKey`].
///
/// See the [crate docs](crate) for the rules. To parse many texts, [`JsonTextParser`] reuses its buffers.
pub fn parse(text: &str, unique_keys: bool) -> Result<JsonItem, JsonError> {
    JsonTextParser::new().parse(text, unique_keys)
}

/// EXPERIMENTAL: parses JSON text given as UTF-8 bytes, as PLK parses a CLOB.
///
/// Bytes that are not UTF-8 are [`InvalidTextReason::NotUtf8`](crate::InvalidTextReason::NotUtf8), with no
/// offset, wherever they are. The bytes are decoded before they are parsed, so bad bytes win over an earlier
/// syntax error. As in PLK, more than 3 × [`MAX_TEXT_LENGTH`] bytes, or bad bytes after more than
/// [`MAX_TEXT_LENGTH`] UTF-16 units, are over the text limit.
pub fn parse_utf8(bytes: &[u8], unique_keys: bool) -> Result<JsonItem, JsonError> {
    JsonTextParser::new().parse_utf8(bytes, unique_keys)
}

/// EXPERIMENTAL: a JSON text parser that keeps its builder, key sets and buffers from one text to the next.
pub struct JsonTextParser {
    builder: JsonBuilder,
    frames: Vec<Frame>,
    keys: KeySets,
    /// The unescaped text of the string being read.
    scratch: String,
    /// The unescaped keys of the open objects, for keys with an escape. Each object's keys sit above its mark.
    key_buf: String,
    /// The digits of a long decimal, without its point.
    digits: String,
}

impl std::fmt::Debug for JsonTextParser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonTextParser").finish_non_exhaustive()
    }
}

impl Default for JsonTextParser {
    fn default() -> Self {
        Self::new()
    }
}

/// An open array or object.
struct Frame {
    is_object: bool,
    /// The elements or members read so far, Jackson's context index. After the first, a comma must come.
    count: usize,
    /// For an object with unique keys, its keys.
    keys: Option<KeySet>,
    /// The length of the key buffer when the object opened.
    key_mark: usize,
}

/// The most decimal digits that always fit an `i128`.
const MAX_I128_DIGITS: usize = 38;

/// Writes the exact number `v` × 10^-`scale`, with the type PLK's `numberOf` gives it: INTEGER or BIGINT when it is
/// written with no point and fits, else DECIMAL.
#[inline(always)]
fn exact_number(b: &mut JsonBuilder, v: i128, scale: Option<u16>) -> Result<(), BuildError> {
    match (scale, i32::try_from(v), i64::try_from(v)) {
        (None, Ok(i), _) => b.int(i),
        (None, Err(_), Ok(l)) => b.bigint(l),
        _ => b.decimal_i128(v, scale.unwrap_or(0)),
    }
}

/// A value token, lexed as far as Jackson lexes it before it returns it.
enum Value {
    /// `[` or `{`. The bool is true for an object.
    Start(bool),
    /// A string. Only its opening quote is read: the body is read when the reader asks for it.
    Str,
    Num(Num),
    True,
    False,
    Null,
}

/// A number, lexed in full: `start..end` of the text.
struct Num {
    start: usize,
    end: usize,
    neg: bool,
    dot: Option<usize>,
    exp: bool,
}

/// A key, read in full.
#[derive(Clone, Copy)]
struct Key {
    /// Where the key is in the text, or in the key buffer when `in_buf`.
    start: usize,
    len: usize,
    in_buf: bool,
    lone_surrogate: bool,
}

enum Token {
    /// A value, with where it starts.
    Value(usize, Value),
    /// A key, with its opening quote, and the value Jackson lexed after the colon, with where it starts.
    Key(usize, Key, usize, Value),
    /// `]` or `}`.
    End,
}

/// A string read in full: where its unescaped text is, and what the checks after it need.
struct Str {
    /// `start..end` of the text, when the string has no escape. Otherwise the unescaped text is in the scratch or
    /// key buffer, from `buf_start`.
    raw: Option<(usize, usize)>,
    buf_start: usize,
    units: usize,
    lone_surrogate: bool,
}

fn invalid_at(s: &[u8], reason: R, at: usize) -> JsonError {
    JsonError::invalid(reason, Some(utf16::units(&s[..at.min(s.len())]) as u64))
}

/// The byte length of the UTF-8 character that starts with `lead`.
#[inline]
fn char_len(lead: u8) -> usize {
    match lead {
        0..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        _ => 4,
    }
}

fn hex(b: u8) -> Option<u32> {
    (b as char).to_digit(16)
}

/// PLK's preview of a number for an error: the number, or its first 29 characters and "...".
fn number_preview(text: &str) -> String {
    if text.len() <= MAX_NUMBER_PREVIEW_LENGTH {
        text.to_string()
    } else {
        format!("{}...", &text[..MAX_NUMBER_PREVIEW_LENGTH - 3])
    }
}

impl JsonTextParser {
    /// A parser with empty buffers.
    pub fn new() -> Self {
        JsonTextParser {
            builder: JsonBuilder::new(),
            frames: Vec::new(),
            keys: KeySets::new(),
            scratch: String::new(),
            key_buf: String::new(),
            digits: String::new(),
        }
    }

    /// As [`parse`](crate::parse()).
    pub fn parse(&mut self, text: &str, unique_keys: bool) -> Result<JsonItem, JsonError> {
        self.parse_with(text, unique_keys, true)
    }

    /// As [`parse`](Self::parse), but always on the exact path, which the fast path must agree with. For tests and
    /// fuzz targets: it is slower, and not part of the API.
    #[doc(hidden)]
    pub fn parse_without_fast_path(
        &mut self,
        text: &str,
        unique_keys: bool,
    ) -> Result<JsonItem, JsonError> {
        self.parse_with(text, unique_keys, false)
    }

    fn parse_with(
        &mut self,
        text: &str,
        unique_keys: bool,
        try_fast: bool,
    ) -> Result<JsonItem, JsonError> {
        let bytes = text.as_bytes();
        if utf16::longer_than(bytes, MAX_TEXT_LENGTH) {
            return Err(JsonError::limit(JsonLimit::TextLength));
        }
        // The fast path builds the item of a valid text, or gives up. Then the exact path reads it again.
        let result = if try_fast && fast::parse(self, text, unique_keys).is_some() {
            self.builder.finish().map_err(JsonError::from_build)
        } else {
            self.clean_up();
            self.parse_exact(text, unique_keys)
        };
        self.clean_up();
        if bytes.len() > KEPT_SCRATCH {
            // The builder keeps its buffer, which can be 6.5 times the text. Don't keep a large one.
            self.builder = JsonBuilder::new();
        }
        result
    }

    /// The exact path. The text must be within the text limit, and the parser clean.
    fn parse_exact(&mut self, text: &str, unique_keys: bool) -> Result<JsonItem, JsonError> {
        let bytes = text.as_bytes();
        let mut run = Run {
            text,
            s: bytes,
            pos: 0,
            unique_keys,
            chunked: utf16::longer_than(bytes, CHUNKED_TEXT),
            cursor: (0, 0),
            p: self,
        };
        run.run()
            .and_then(|()| run.p.builder.finish().map_err(JsonError::from_build))
    }

    /// As [`parse_utf8`](crate::parse_utf8()).
    pub fn parse_utf8(&mut self, bytes: &[u8], unique_keys: bool) -> Result<JsonItem, JsonError> {
        if bytes.len() > 3 * MAX_TEXT_LENGTH {
            return Err(JsonError::limit(JsonLimit::TextLength));
        }
        match from_utf8(bytes) {
            Ok(text) => self.parse(text, unique_keys),
            // PLK decodes into a buffer of MAX_TEXT_LENGTH + 1 units, so a valid prefix longer than the limit
            // overflows it before the decoder reaches the bad bytes.
            Err(e) if utf16::units(&bytes[..e.valid_up_to()]) > MAX_TEXT_LENGTH => {
                Err(JsonError::limit(JsonLimit::TextLength))
            }
            Err(_) => Err(JsonError::invalid(R::NotUtf8, None)),
        }
    }

    /// Leaves the parser ready for the next text, whether this one parsed or not.
    fn clean_up(&mut self) {
        self.builder.reset();
        while let Some(f) = self.frames.pop() {
            if let Some(set) = f.keys {
                self.keys.give_back(set);
            }
        }
        for buf in [&mut self.scratch, &mut self.key_buf, &mut self.digits] {
            buf.clear();
            buf.shrink_to(KEPT_SCRATCH);
        }
    }
}

/// One parse of one text.
struct Run<'p, 't> {
    p: &'p mut JsonTextParser,
    text: &'t str,
    s: &'t [u8],
    /// The next byte to read: Jackson's input pointer.
    pos: usize,
    unique_keys: bool,
    /// Whether Jackson would read this text in chunks.
    chunked: bool,
    /// A byte position and its UTF-16 offset, which only moves forward, to find chunk boundaries cheaply.
    cursor: (usize, usize),
}

impl Run<'_, '_> {
    fn err(&self, reason: R, at: usize) -> JsonError {
        invalid_at(self.s, reason, at)
    }

    fn ends_early(&self) -> JsonError {
        self.err(R::EndsEarly, self.s.len())
    }

    /// The UTF-16 unit at `at`, as Jackson sees it, or `None` for the first unit of a character outside the BMP,
    /// a surrogate, which is never part of a word.
    fn unit_at(&self, at: usize) -> Option<char> {
        let n = char_len(self.s[at]);
        let c = self.text.get(at..at + n)?.chars().next()?;
        (u32::from(c) <= 0xFFFF).then_some(c)
    }

    fn is_word_start(&self, at: usize) -> bool {
        self.unit_at(at).is_some_and(ident::is_start)
    }

    fn is_word_part(&self, at: usize) -> bool {
        self.unit_at(at).is_some_and(ident::is_part)
    }

    // ------------------------------------------------------------------------------------------------ the reader

    /// PLK's `Reader.read`: reads tokens until the root value is complete, then lexes one more.
    fn run(&mut self) -> Result<(), JsonError> {
        loop {
            let Some(token) = self.next_token()? else {
                // Only an empty or all-whitespace text gets here. PLK's offset is -1, which it drops.
                return Err(JsonError::invalid(R::EndsEarly, None));
            };
            let done = match token {
                Token::End => self.close()?,
                Token::Key(quote, key, at, value) => {
                    self.check_key(quote, key)?;
                    self.value(at, value)?
                }
                Token::Value(at, value) => self.value(at, value)?,
            };
            if done {
                break;
            }
        }
        match self.next_token()? {
            None => Ok(()),
            Some(Token::Value(at, _)) | Some(Token::Key(at, ..)) => Err(self.err(R::MoreText, at)),
            // A close at the root is an error inside `next_token`.
            Some(Token::End) => Err(JsonError::Internal {
                detail: "a close token at the root".to_string(),
            }),
        }
    }

    /// Writes a value token. Returns whether it completed the root value.
    fn value(&mut self, at: usize, value: Value) -> Result<bool, JsonError> {
        let r = match value {
            Value::Start(is_object) => {
                if self.p.frames.len() >= MAX_DEPTH {
                    return Err(JsonError::limit(JsonLimit::NestingDepth));
                }
                let keys = (is_object && self.unique_keys).then(|| self.p.keys.take());
                self.p.frames.push(Frame {
                    is_object,
                    count: 0,
                    keys,
                    key_mark: self.p.key_buf.len(),
                });
                let r = if is_object {
                    self.p.builder.begin_object()
                } else {
                    self.p.builder.begin_array()
                };
                r.map_err(JsonError::from_build)?;
                return Ok(false);
            }
            Value::Str => return self.string_value(at).map(|()| self.p.frames.is_empty()),
            Value::Num(n) => return self.number_value(n).map(|()| self.p.frames.is_empty()),
            Value::True => self.p.builder.bool(true),
            Value::False => self.p.builder.bool(false),
            Value::Null => self.p.builder.null(),
        };
        r.map_err(JsonError::from_build)?;
        Ok(self.p.frames.is_empty())
    }

    /// Closes the innermost container. Returns whether it was the root.
    fn close(&mut self) -> Result<bool, JsonError> {
        if let Some(f) = self.p.frames.pop() {
            if let Some(set) = f.keys {
                self.p.keys.give_back(set);
            }
            self.p.key_buf.truncate(f.key_mark);
        }
        self.p.builder.end().map_err(JsonError::from_build)?;
        Ok(self.p.frames.is_empty())
    }

    /// PLK's checks on a key, in its order, after Jackson has lexed the start of the member's value: a lone
    /// surrogate, then a repeat. Jackson already checked the length.
    fn check_key(&mut self, quote: usize, key: Key) -> Result<(), JsonError> {
        if key.lone_surrogate {
            return Err(lone_surrogate());
        }
        let p = &mut *self.p;
        let s = self.s;
        let kb = p.key_buf.as_bytes();
        let bytes_of = |start: usize, len: usize, in_buf: bool| {
            if in_buf {
                &kb[start..start + len]
            } else {
                &s[start..start + len]
            }
        };
        let k = bytes_of(key.start, key.len, key.in_buf);
        if let Some(set) = p.frames.last_mut().and_then(|f| f.keys.as_mut()) {
            // The text is at most 60,000,000 bytes, so a start fits in 31 bits, and a key is at most 150,000.
            let (Ok(start), Ok(len)) = (u32::try_from(key.start), u32::try_from(key.len)) else {
                return Err(JsonError::Internal {
                    detail: "a key position over u32".to_string(),
                });
            };
            let start = start | if key.in_buf { IN_KEY_BUFFER } else { 0 };
            let new = set.insert(p.keys.hash(k), start, len, k, |st, len| {
                let in_buf = st & IN_KEY_BUFFER != 0;
                // u32 to usize never truncates on the targets PLR supports, which are 32 bits or more.
                let (st, len) = ((st & !IN_KEY_BUFFER) as usize, len as usize);
                bytes_of(st, len, in_buf)
            });
            // A full key set can only be a bug. Fail closed: never accept a key that wasn't checked.
            let Some(new) = new else {
                return Err(JsonError::Internal {
                    detail: "a key set with no empty slot".to_string(),
                });
            };
            if !new {
                return Err(JsonError::JsonDuplicateKey {
                    offset: utf16::units(&s[..quote]) as u64,
                });
            }
        }
        let k = if key.in_buf {
            &p.key_buf[key.start..key.start + key.len]
        } else {
            &self.text[key.start..key.start + key.len]
        };
        p.builder.key(k).map_err(JsonError::from_build)
    }

    /// Reads a string's body, then PLK's checks: the length, then a lone surrogate.
    fn string_value(&mut self, at: usize) -> Result<(), JsonError> {
        self.p.scratch.clear();
        let st = self.read_string(at + 1, false)?;
        if st.units > MAX_STRING_LENGTH {
            return Err(JsonError::limit(JsonLimit::StringLength));
        }
        if st.lone_surrogate {
            return Err(lone_surrogate());
        }
        let v = match st.raw {
            Some((a, b)) => &self.text[a..b],
            None => &self.p.scratch[st.buf_start..],
        };
        self.p.builder.string(v).map_err(JsonError::from_build)
    }

    /// PLK's `numberOf`: the length in characters, then the type of the literal written the same way.
    fn number_value(&mut self, n: Num) -> Result<(), JsonError> {
        let text = &self.text[n.start..n.end];
        if text.len() > MAX_NUMBER_LENGTH {
            return Err(JsonError::limit(JsonLimit::NumberLength));
        }
        let b = &mut self.p.builder;
        if n.exp {
            let d: f64 = text.parse().map_err(|_| JsonError::Internal {
                detail: format!(
                    "the lexer passed a number that doesn't parse: {}",
                    number_preview(text)
                ),
            })?;
            if d.is_infinite() {
                return Err(JsonError::NumericValueOutOfRange {
                    value: number_preview(text),
                    ty: DOUBLE_TYPE,
                });
            }
            // An underflow is 0, and the builder stores -0.0 as 0.0.
            return b.double(d).map_err(JsonError::from_build);
        }
        let digits_start = n.start + usize::from(n.neg);
        let (int, frac) = match n.dot {
            Some(dot) => (&self.s[digits_start..dot], &self.s[dot + 1..n.end]),
            None => (&self.s[digits_start..n.end], &b""[..]),
        };
        // At most 998 digits after the point, so the scale fits.
        let scale = u16::try_from(frac.len()).map_err(|_| JsonError::Internal {
            detail: "a decimal scale over u16".to_string(),
        })?;
        let r = if int.len() + frac.len() <= MAX_I128_DIGITS {
            let abs = int
                .iter()
                .chain(frac)
                .fold(0i128, |acc, d| acc * 10 + i128::from(d - b'0'));
            let v = if n.neg { -abs } else { abs };
            exact_number(b, v, n.dot.map(|_| scale))
        } else {
            let digits = &mut self.p.digits;
            digits.clear();
            digits.push_str(&self.text[digits_start..digits_start + int.len()]);
            digits.push_str(&self.text[n.end - frac.len()..n.end]);
            b.decimal_digits(n.neg, digits, scale)
        };
        r.map_err(JsonError::from_build)
    }

    // ------------------------------------------------------------------------------------------------ the lexer

    /// Skips whitespace and returns where the next character starts, past it, or `None` at the end of the text.
    /// A `/` is a comment, which is an error, and a control character other than whitespace is not JSON text.
    fn skip_ws(&mut self) -> Result<Option<usize>, JsonError> {
        let s = self.s;
        while self.pos < s.len() {
            let b = s[self.pos];
            if b > b' ' {
                if b == b'/' {
                    return Err(self.err(R::Comment, self.pos));
                }
                let at = self.pos;
                self.pos += char_len(b);
                return Ok(Some(at));
            }
            self.pos += 1;
            if !matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                return Err(self.err(R::NotJson, self.pos));
            }
        }
        Ok(None)
    }

    /// As [`skip_ws`](Self::skip_ws), where the text must go on.
    fn skip_ws_more(&mut self) -> Result<usize, JsonError> {
        self.skip_ws()?.ok_or_else(|| self.ends_early())
    }

    /// Jackson's `nextToken`, for the tokens PLK's reader asks for.
    fn next_token(&mut self) -> Result<Option<Token>, JsonError> {
        let Some(mut at) = self.skip_ws()? else {
            if self.p.frames.is_empty() {
                return Ok(None);
            }
            return Err(self.ends_early());
        };
        let c = self.s[at];
        if c == b']' || c == b'}' {
            return match self.p.frames.last() {
                Some(f) if f.is_object == (c == b'}') => Ok(Some(Token::End)),
                _ => Err(self.err(R::UnexpectedCharacter, at)),
            };
        }
        let Some(f) = self.p.frames.last_mut() else {
            let value = self.lex_value(at)?;
            return Ok(Some(Token::Value(at, value)));
        };
        let (count, is_object) = (f.count, f.is_object);
        f.count += 1;
        if count > 0 {
            if c != b',' {
                return Err(self.err(R::UnexpectedCharacter, at));
            }
            at = self.skip_ws_more()?;
        }
        if !is_object {
            let value = self.lex_value(at)?;
            return Ok(Some(Token::Value(at, value)));
        }
        if self.s[at] != b'"' {
            return Err(self.err(R::KeyNotAString, at));
        }
        let quote = at;
        let st = self.read_string(at + 1, true)?;
        if st.units > MAX_KEY_LENGTH {
            // Jackson's own check, when the key ends (`CharsToNameCanonicalizer.findSymbol`).
            return Err(JsonError::limit(JsonLimit::KeyLength));
        }
        let key = match st.raw {
            Some((a, b)) => Key {
                start: a,
                len: b - a,
                in_buf: false,
                lone_surrogate: st.lone_surrogate,
            },
            None => Key {
                start: st.buf_start,
                len: self.p.key_buf.len() - st.buf_start,
                in_buf: true,
                lone_surrogate: st.lone_surrogate,
            },
        };
        let colon = self.skip_ws_more()?;
        if self.s[colon] != b':' {
            return Err(self.err(R::UnexpectedCharacter, colon));
        }
        let at = self.skip_ws_more()?;
        let value = self.lex_value(at)?;
        Ok(Some(Token::Key(quote, key, at, value)))
    }

    /// Lexes a value that starts at `at`, as far as Jackson does before it returns the token. `pos` is past the
    /// first character.
    fn lex_value(&mut self, at: usize) -> Result<Value, JsonError> {
        Ok(match self.s[at] {
            b'"' => Value::Str,
            b'[' => Value::Start(false),
            b'{' => Value::Start(true),
            b't' => {
                self.word(b"true", at)?;
                Value::True
            }
            b'f' => {
                self.word(b"false", at)?;
                Value::False
            }
            b'n' => {
                self.word(b"null", at)?;
                Value::Null
            }
            b'-' => Value::Num(self.number(at, true)?),
            b'0'..=b'9' => Value::Num(self.number(at, false)?),
            b'+' => {
                if self.pos >= self.s.len() {
                    return Err(self.ends_early());
                }
                let c = self.pos;
                self.pos += char_len(self.s[c]);
                return Err(self.invalid_number_start(c, false, at));
            }
            b'N' => {
                self.word(b"NaN", at)?;
                return Err(self.err(R::InvalidNumber, self.pos));
            }
            b'I' => {
                self.word(b"Infinity", at)?;
                return Err(self.err(R::InvalidNumber, self.pos));
            }
            _ if self.is_word_start(at) => return Err(self.bad_word(at)),
            _ => return Err(self.err(R::UnexpectedCharacter, at)),
        })
    }

    /// Matches the rest of `word`, whose characters from `start` to `pos` are already matched. After a complete
    /// word, Jackson tests the next character only if it is at least `0` and not `]` or `}`.
    fn word(&mut self, word: &[u8], start: usize) -> Result<(), JsonError> {
        let matched = self.pos - start;
        for &w in &word[matched..] {
            if self.pos >= self.s.len() || self.s[self.pos] != w {
                return Err(self.bad_word(start));
            }
            self.pos += 1;
        }
        if let Some(&b) = self.s.get(self.pos) {
            if b >= b'0' && b != b']' && b != b'}' && self.is_word_part(self.pos) {
                return Err(self.bad_word(start));
            }
        }
        Ok(())
    }

    /// Jackson's `_reportInvalidToken`: the error is at the end of the run of identifier characters from `pos`,
    /// at most 256 characters from `start`.
    fn bad_word(&mut self, start: usize) -> JsonError {
        let mut count = self.text[start..self.pos].chars().count();
        while self.pos < self.s.len() && count < 256 && self.is_word_part(self.pos) {
            self.pos += char_len(self.s[self.pos]);
            count += 1;
        }
        self.err(R::UnexpectedCharacter, self.pos)
    }

    /// Jackson's `_handleInvalidNumberStart`: a sign followed by `c`, which isn't a digit, at `c_at`. `pos` is past
    /// `c`. `start` is the sign.
    fn invalid_number_start(&mut self, c_at: usize, neg: bool, start: usize) -> JsonError {
        if self.s[c_at] != b'I' {
            return self.err(R::InvalidNumber, c_at);
        }
        if self.pos >= self.s.len() {
            return self.ends_early();
        }
        let d_at = self.pos;
        let d = self.s[d_at];
        self.pos += char_len(d);
        let word: &[u8] = match (d, neg) {
            (b'N', true) => b"-INF",
            (b'N', false) => b"+INF",
            (b'n', true) => b"-Infinity",
            (b'n', false) => b"+Infinity",
            _ => return self.err(R::InvalidNumber, d_at),
        };
        match self.word(word, start) {
            Err(e) => e,
            Ok(()) => self.err(R::InvalidNumber, self.pos),
        }
    }

    /// The end of the Jackson buffer that holds the byte at `at`, which starts a number.
    ///
    /// The cursor only moves forward, so `at` must never be before the last call's `at`. It isn't: only
    /// [`number`](Self::number) calls this, once per number, and the scanner lexes numbers in text order. The slow
    /// path rereads a number from its start but doesn't call this again. An `at` before the cursor would make the
    /// slice below panic, so a change that lexes numbers out of order must reset the cursor first.
    fn chunk_limit(&mut self, at: usize) -> usize {
        if !self.chunked {
            return self.s.len();
        }
        let (b, u) = self.cursor;
        let unit = u + utf16::units(&self.s[b..at]);
        self.cursor = (at, unit);
        // A number is ASCII, so its bytes and units agree until the boundary.
        (at + (unit / CHUNK + 1) * CHUNK - unit).min(self.s.len())
    }

    /// Jackson's check that a root value is followed by whitespace.
    fn root_space(&self, at: usize) -> Result<(), JsonError> {
        if self.p.frames.is_empty() && !matches!(self.s[at], b' ' | b'\t' | b'\n' | b'\r') {
            return Err(self.err(R::UnexpectedCharacter, at));
        }
        Ok(())
    }

    /// Jackson's number length check, on its own count of digits.
    fn jackson_length(digits: i64) -> Result<(), JsonError> {
        if digits > MAX_NUMBER_LENGTH as i64 {
            return Err(JsonError::limit(JsonLimit::NumberLength));
        }
        Ok(())
    }

    /// Jackson's `_parseUnsignedNumber`, `_parseSignedNumber` and `_parseFloat`: the fast path, which reads a number
    /// that ends inside its buffer and has no leading zero. Anything else takes the slow path, from the start.
    fn number(&mut self, start: usize, neg: bool) -> Result<Num, JsonError> {
        let s = self.s;
        let lim = self.chunk_limit(start);
        let first = if neg {
            let p = start + 1;
            if p >= lim {
                return self.slow_number(start, neg);
            }
            let c = s[p];
            if !c.is_ascii_digit() {
                self.pos = p + char_len(c);
                if c == b'.' {
                    // A leading point is not a number: Jackson treats it as an odd value.
                    return Err(self.err(R::UnexpectedCharacter, p));
                }
                return Err(self.invalid_number_start(p, neg, start));
            }
            p
        } else {
            start
        };
        if s[first] == b'0' {
            return self.slow_number(start, neg);
        }
        let mut q = first + 1;
        let mut int_len = 1i64;
        let mut c = loop {
            if q >= lim {
                return self.slow_number(start, neg);
            }
            let c = s[q];
            q += 1;
            if !c.is_ascii_digit() {
                break c;
            }
            int_len += 1;
        };
        // The character just after the integer digits. Jackson reports a bad fraction or exponent there.
        let after_int = q - 1;
        let (mut dot, mut exp) = (None, false);
        let (mut frac_len, mut exp_len) = (0i64, 0i64);
        let mut ptr = q;
        if c == b'.' {
            dot = Some(after_int);
            loop {
                if ptr >= lim {
                    return self.slow_number(start, neg);
                }
                c = s[ptr];
                ptr += 1;
                if !c.is_ascii_digit() {
                    break;
                }
                frac_len += 1;
            }
            if frac_len == 0 {
                return Err(self.err(R::InvalidNumber, after_int));
            }
        }
        if c | 0x20 == b'e' {
            exp = true;
            if ptr >= lim {
                return self.slow_number(start, neg);
            }
            c = s[ptr];
            ptr += 1;
            if c == b'-' || c == b'+' {
                if ptr >= lim {
                    return self.slow_number(start, neg);
                }
                c = s[ptr];
                ptr += 1;
            }
            while c.is_ascii_digit() {
                exp_len += 1;
                if ptr >= lim {
                    return self.slow_number(start, neg);
                }
                c = s[ptr];
                ptr += 1;
            }
            if exp_len == 0 {
                return Err(self.err(R::InvalidNumber, after_int));
            }
        }
        let end = ptr - 1;
        self.root_space(end)?;
        Self::jackson_length(int_len + frac_len + exp_len)?;
        self.pos = end;
        Ok(Num {
            start,
            end,
            neg,
            dot,
            exp,
        })
    }

    /// Jackson's `_parseNumber2`, the slow path, which reads from the number's start to wherever it ends.
    fn slow_number(&mut self, start: usize, neg: bool) -> Result<Num, JsonError> {
        let s = self.s;
        let len = s.len();
        let mut p = start + usize::from(neg);
        if p >= len {
            return Err(self.ends_early());
        }
        let mut c = s[p];
        p += 1;
        if c == b'0' && p < len && s[p].is_ascii_digit() {
            return Err(self.err(R::InvalidNumber, p));
        }
        let mut int_len = 0i64;
        let mut eof = false;
        while c.is_ascii_digit() {
            int_len += 1;
            if p >= len {
                eof = true;
                c = 0;
                break;
            }
            c = s[p];
            p += 1;
        }
        if int_len == 0 {
            // Only after a sign at the end of a buffer.
            let c_at = p - 1;
            self.pos = c_at + char_len(c);
            return Err(self.invalid_number_start(c_at, neg, start));
        }
        // Jackson counts a part it didn't see as -1.
        let (mut frac_len, mut exp_len) = (-1i64, -1i64);
        let mut dot = None;
        if c == b'.' {
            dot = Some(p - 1);
            frac_len = 0;
            loop {
                if p >= len {
                    eof = true;
                    break;
                }
                c = s[p];
                p += 1;
                if !c.is_ascii_digit() {
                    break;
                }
                frac_len += 1;
            }
            if frac_len == 0 {
                return Err(self.err(R::InvalidNumber, p - 1));
            }
        }
        let mut exp = false;
        if !eof && c | 0x20 == b'e' {
            exp = true;
            exp_len = 0;
            if p >= len {
                return Err(self.ends_early());
            }
            c = s[p];
            p += 1;
            if c == b'-' || c == b'+' {
                if p >= len {
                    return Err(self.ends_early());
                }
                c = s[p];
                p += 1;
            }
            while c.is_ascii_digit() {
                exp_len += 1;
                if p >= len {
                    eof = true;
                    break;
                }
                c = s[p];
                p += 1;
            }
            if exp_len == 0 {
                return Err(self.err(R::InvalidNumber, p - 1));
            }
        }
        let end = if eof { len } else { p - 1 };
        if !eof {
            self.root_space(end)?;
        }
        let digits = if frac_len < 0 && exp_len < 0 {
            int_len
        } else {
            int_len + frac_len + exp_len
        };
        Self::jackson_length(digits)?;
        self.pos = end;
        Ok(Num {
            start,
            end,
            neg,
            dot,
            exp,
        })
    }

    /// Reads a string's body from `start`, past its opening quote, to its closing quote, in Jackson's order of
    /// errors. A key goes to the key buffer, a value to the scratch buffer, but only if it has an escape.
    fn read_string(&mut self, start: usize, key: bool) -> Result<Str, JsonError> {
        let s = self.s;
        let text = self.text;
        let len = s.len();
        let out = if key {
            &mut self.p.key_buf
        } else {
            &mut self.p.scratch
        };
        let buf_start = out.len();
        let mut p = start;
        let mut seg = start;
        let mut units = 0usize;
        let mut escaped = false;
        let mut high: Option<u32> = None;
        let mut lone = false;
        loop {
            while p < len {
                let b = s[p];
                if b == b'"' || b == b'\\' || b < 0x20 {
                    break;
                }
                units += utf16::lead_units(b);
                p += 1;
            }
            if p > seg && high.take().is_some() {
                lone = true;
            }
            if p >= len {
                return Err(invalid_at(s, R::EndsEarly, len));
            }
            let b = s[p];
            if b == b'"' {
                if high.is_some() {
                    lone = true;
                }
                self.pos = p + 1;
                let raw = if escaped {
                    out.push_str(&text[seg..p]);
                    None
                } else {
                    Some((start, p))
                };
                return Ok(Str {
                    raw,
                    buf_start,
                    units,
                    lone_surrogate: lone,
                });
            }
            if b < 0x20 {
                return Err(invalid_at(s, R::ControlCharacter, p));
            }
            escaped = true;
            out.push_str(&text[seg..p]);
            p += 1;
            if p >= len {
                return Err(invalid_at(s, R::EndsEarly, len));
            }
            let simple = match s[p] {
                b'"' => Some('"'),
                b'\\' => Some('\\'),
                b'/' => Some('/'),
                b'b' => Some('\u{8}'),
                b'f' => Some('\u{c}'),
                b'n' => Some('\n'),
                b'r' => Some('\r'),
                b't' => Some('\t'),
                b'u' => None,
                _ => return Err(invalid_at(s, R::InvalidEscape, p)),
            };
            units += 1;
            if let Some(ch) = simple {
                if high.take().is_some() {
                    lone = true;
                }
                out.push(ch);
                p += 1;
            } else {
                let mut v = 0u32;
                for q in p + 1..p + 5 {
                    if q >= len {
                        return Err(invalid_at(s, R::EndsEarly, len));
                    }
                    let Some(d) = hex(s[q]) else {
                        return Err(invalid_at(s, R::UnexpectedCharacter, q));
                    };
                    v = v * 16 + d;
                }
                p += 5;
                match v {
                    0xD800..=0xDBFF => {
                        if high.replace(v).is_some() {
                            lone = true;
                        }
                    }
                    0xDC00..=0xDFFF => match high.take() {
                        Some(h) => {
                            let cp = 0x10000 + ((h - 0xD800) << 10) + (v - 0xDC00);
                            match char::from_u32(cp) {
                                Some(ch) => out.push(ch),
                                None => lone = true,
                            }
                        }
                        None => lone = true,
                    },
                    _ => {
                        if high.take().is_some() {
                            lone = true;
                        }
                        // Not a surrogate, so always a char.
                        match char::from_u32(v) {
                            Some(ch) => out.push(ch),
                            None => lone = true,
                        }
                    }
                }
            }
            seg = p;
        }
    }
}

fn lone_surrogate() -> JsonError {
    JsonError::FeatureNotSupported {
        feature: "a lone surrogate in JSON text",
    }
}
