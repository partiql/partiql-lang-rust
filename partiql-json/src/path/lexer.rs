//! The lexer of the SQL/JSON path language: the lexer rules of PLK's `JsonPath.g4` (lines 191 to 289 at v1.9.0).
//!
//! logos matches the fixed tokens. Every token that can repeat a character class is scanned by a loop callback, as
//! `partiql-parser`'s lexer does for quoted text and numbers. logos compiles a regex loop into functions that call
//! each other once per byte, so without tail calls (a debug build) the stack grows with the token's length: a
//! whitespace run of 1,000 characters overflowed a 256 KB thread.
//!
//! Key words are not logos literals. With a literal `abs` and a one-character identifier start, logos would split
//! `absx` into `abs` and `x`. So a word is scanned whole and then classified, which is ANTLR's longest match.

use std::sync::LazyLock;

use logos::Logos;
use regex::Regex;

/// A token of the path language. The first 33 variants are the `<SQL/JSON key word>`s, in the order of
/// `JsonPath.g4`'s key word block (`ABS` to `WITH`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tok {
    Abs,
    Bigint,
    Boolean,
    Ceiling,
    Date,
    Datetime,
    Decimal,
    Double,
    Exists,
    False,
    Flag,
    Floor,
    Integer,
    Is,
    Keyvalue,
    Last,
    Lax,
    LikeRegex,
    Null,
    NumberKw,
    Size,
    Starts,
    Strict,
    StringKw,
    Time,
    TimeTz,
    Timestamp,
    TimestampTz,
    To,
    True,
    Type,
    Unknown,
    With,
    /// `!=`, the `<alternative not equals operator>`.
    AltNotEquals,
    /// `<>`.
    NotEquals,
    DoubleEquals,
    DoubleAmpersand,
    DoubleVerticalBar,
    LessThanOrEquals,
    GreaterThanOrEquals,
    LessThan,
    GreaterThan,
    ExclamationMark,
    AtSign,
    Asterisk,
    Comma,
    LeftBracket,
    RightBracket,
    LeftParen,
    RightParen,
    Minus,
    Plus,
    Percent,
    QuestionMark,
    Solidus,
    /// One of the other ECMAScript 5.1 punctuators (section 7.7), which the parser rejects.
    EcmaPunctuator,
    Number,
    HexNumber,
    /// A numeric literal followed by an identifier part or `\`. The token checks reject it.
    InvalidNumber,
    Period,
    String,
    NamedVariable,
    Dollar,
    Identifier,
    /// Not a token. The token checks reject it, and the lexer stops after it.
    Unrecognized,
}

/// The key words, in the order of [`Tok`].
const KEY_WORDS: [(&str, Tok); 33] = [
    ("abs", Tok::Abs),
    ("bigint", Tok::Bigint),
    ("boolean", Tok::Boolean),
    ("ceiling", Tok::Ceiling),
    ("date", Tok::Date),
    ("datetime", Tok::Datetime),
    ("decimal", Tok::Decimal),
    ("double", Tok::Double),
    ("exists", Tok::Exists),
    ("false", Tok::False),
    ("flag", Tok::Flag),
    ("floor", Tok::Floor),
    ("integer", Tok::Integer),
    ("is", Tok::Is),
    ("keyvalue", Tok::Keyvalue),
    ("last", Tok::Last),
    ("lax", Tok::Lax),
    ("like_regex", Tok::LikeRegex),
    ("null", Tok::Null),
    ("number", Tok::NumberKw),
    ("size", Tok::Size),
    ("starts", Tok::Starts),
    ("strict", Tok::Strict),
    ("string", Tok::StringKw),
    ("time", Tok::Time),
    ("time_tz", Tok::TimeTz),
    ("timestamp", Tok::Timestamp),
    ("timestamp_tz", Tok::TimestampTz),
    ("to", Tok::To),
    ("true", Tok::True),
    ("type", Tok::Type),
    ("unknown", Tok::Unknown),
    ("with", Tok::With),
];

impl Tok {
    /// Whether the token is one of the 33 key words.
    pub(crate) fn is_key_word(self) -> bool {
        KEY_WORDS.iter().any(|(_, t)| *t == self)
    }

    /// The text of a key word.
    pub(crate) fn key_word_text(self) -> Option<&'static str> {
        KEY_WORDS.iter().find(|(_, t)| *t == self).map(|(s, _)| *s)
    }
}

/// A token and where it is: its byte range in the path, and the code point offset of its start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Lexeme {
    pub(crate) tok: Tok,
    pub(crate) start: usize,
    pub(crate) end: usize,
    /// The code point offset of `start`, which error positions use.
    pub(crate) offset: usize,
}

/// The tokens logos matches. A callback returns the token it scanned, so one rule can make several kinds.
// Several rules share one callback, which clippy reads as a repeated attribute.
#[allow(clippy::duplicated_attributes)]
#[derive(Logos, Debug, Clone, Copy, PartialEq, Eq)]
enum Raw {
    // Whitespace is a token, dropped by `Lexer`, not a logos skip: a skip makes logos call itself again.
    #[regex(r"[\t\x0B\x0C\u{A0}\u{FEFF}\p{Zs}\n\r\u{2028}\u{2029}]", whitespace)]
    Whitespace,

    #[token("!=", |_| Tok::AltNotEquals)]
    #[token("<>", |_| Tok::NotEquals)]
    #[token("==", |_| Tok::DoubleEquals)]
    #[token("&&", |_| Tok::DoubleAmpersand)]
    #[token("||", |_| Tok::DoubleVerticalBar)]
    #[token("<=", |_| Tok::LessThanOrEquals)]
    #[token(">=", |_| Tok::GreaterThanOrEquals)]
    #[token("<", |_| Tok::LessThan)]
    #[token(">", |_| Tok::GreaterThan)]
    #[token("!", |_| Tok::ExclamationMark)]
    #[token("@", |_| Tok::AtSign)]
    #[token("*", |_| Tok::Asterisk)]
    #[token(",", |_| Tok::Comma)]
    #[token("[", |_| Tok::LeftBracket)]
    #[token("]", |_| Tok::RightBracket)]
    #[token("(", |_| Tok::LeftParen)]
    #[token(")", |_| Tok::RightParen)]
    #[token("-", |_| Tok::Minus)]
    #[token("+", |_| Tok::Plus)]
    #[token("%", |_| Tok::Percent)]
    #[token("?", |_| Tok::QuestionMark)]
    #[token("/", |_| Tok::Solidus)]
    #[token(".", |_| Tok::Period)]
    // The other ECMAScript 5.1 punctuators, so that longest match splits text as ECMAScript does: `1--1` is `1`,
    // `--`, `1`.
    #[token("{", |_| Tok::EcmaPunctuator)]
    #[token("}", |_| Tok::EcmaPunctuator)]
    #[token(";", |_| Tok::EcmaPunctuator)]
    #[token(":", |_| Tok::EcmaPunctuator)]
    #[token("~", |_| Tok::EcmaPunctuator)]
    #[token("=", |_| Tok::EcmaPunctuator)]
    #[token("&", |_| Tok::EcmaPunctuator)]
    #[token("|", |_| Tok::EcmaPunctuator)]
    #[token("^", |_| Tok::EcmaPunctuator)]
    #[token("===", |_| Tok::EcmaPunctuator)]
    #[token("!==", |_| Tok::EcmaPunctuator)]
    #[token("++", |_| Tok::EcmaPunctuator)]
    #[token("--", |_| Tok::EcmaPunctuator)]
    #[token("<<", |_| Tok::EcmaPunctuator)]
    #[token(">>", |_| Tok::EcmaPunctuator)]
    #[token(">>>", |_| Tok::EcmaPunctuator)]
    #[token("+=", |_| Tok::EcmaPunctuator)]
    #[token("-=", |_| Tok::EcmaPunctuator)]
    #[token("*=", |_| Tok::EcmaPunctuator)]
    #[token("%=", |_| Tok::EcmaPunctuator)]
    #[token("/=", |_| Tok::EcmaPunctuator)]
    #[token("<<=", |_| Tok::EcmaPunctuator)]
    #[token(">>=", |_| Tok::EcmaPunctuator)]
    #[token(">>>=", |_| Tok::EcmaPunctuator)]
    #[token("&=", |_| Tok::EcmaPunctuator)]
    #[token("|=", |_| Tok::EcmaPunctuator)]
    #[token("^=", |_| Tok::EcmaPunctuator)]
    // A number's first digit, or `.` and the first digit after it. `number` scans the rest.
    #[regex("[0-9]", number)]
    #[regex(r"\.[0-9]", number)]
    #[token("\"", string)]
    #[token("'", string)]
    #[token("$", dollar)]
    #[token("\\", backslash)]
    #[regex(r"[\p{Lu}\p{Ll}\p{Lt}\p{Lm}\p{Lo}\p{Nl}_]", word)]
    Token(Tok),

    // Anything else is one code point of `UNRECOGNIZED`, as `JsonPath.g4:289`'s `.` is. With this rule logos never
    // makes an error token, whose span would end wherever its state machine stopped.
    #[regex(r"(?s:.)", priority = 0)]
    Unrecognized,
}

/// `IdentifierPart` of ECMAScript 5.1 section 7.6, as `JsonPath.g4:300` has it.
const PART: &str =
    r"\p{Lu}\p{Ll}\p{Lt}\p{Lm}\p{Lo}\p{Nl}_$\p{Mn}\p{Mc}\p{Nd}\p{Pc}\u{200C}\u{200D}";

/// The rest of an identifier: identifier parts and `\uXXXX` escapes. The `regex` crate has no backtracking and no
/// recursion, so a long identifier is scanned in linear time and constant stack.
static IDENTIFIER_REST: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)] // a constant pattern, covered by every test
    Regex::new(&format!(r"\A(?:[{PART}]|\\u[0-9a-fA-F]{{4}})*")).expect("a valid pattern")
});

/// The identifier parts and backslashes after a numeric literal, which make it `INVALID_NUMBER`.
static AFTER_NUMBER: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)] // a constant pattern, covered by every test
    Regex::new(&format!(r"\A[{PART}\\]*")).expect("a valid pattern")
});

/// Whether `c` is `JsonPath.g4:286`'s whitespace: ECMAScript 5.1 `WhiteSpace` (7.2) and `LineTerminator` (7.3).
fn is_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\u{B}'
            | '\u{C}'
            | '\n'
            | '\r'
            | '\u{A0}'
            | '\u{FEFF}'
            | '\u{2028}'
            | '\u{2029}'
            // The Zs category: U+0020, U+00A0, U+1680, U+2000 to U+200A, U+202F, U+205F and U+3000.
            | ' '
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

fn whitespace(lex: &mut logos::Lexer<'_, Raw>) {
    let n: usize = lex
        .remainder()
        .chars()
        .take_while(|&c| is_whitespace(c))
        .map(char::len_utf8)
        .sum();
    lex.bump(n);
}

/// Scans the longest numeric literal of `JsonPath.g4:257-266`, of which logos matched the first digit or `.` and
/// the first digit, then any identifier parts or `\` after it. If any follow, the token is `INVALID_NUMBER`.
///
/// The longest literal is also the start of the longest `INVALID_NUMBER`. A shorter literal followed by identifier
/// parts can reach past it only through the same characters, because the characters a literal adds and an
/// identifier part can't take (`.`, `+`, `-`) end the run. When nothing follows, a tie goes to `NUMBER`, which
/// `JsonPath.g4` defines first.
fn number(lex: &mut logos::Lexer<'_, Raw>) -> Tok {
    let matched = lex.slice().as_bytes();
    let rest = lex.remainder().as_bytes();
    let digits = |from: usize| {
        rest.get(from..)
            .map_or(0, |r| r.iter().take_while(|b| b.is_ascii_digit()).count())
    };
    let hex_digits = |from: usize| {
        rest.get(from..).map_or(0, |r| {
            r.iter().take_while(|b| b.is_ascii_hexdigit()).count()
        })
    };
    let exponent = |at: usize| -> usize {
        if !matches!(rest.get(at), Some(b'e' | b'E')) {
            return 0;
        }
        let sign = usize::from(matches!(rest.get(at.saturating_add(1)), Some(b'+' | b'-')));
        let n = digits(at.saturating_add(1).saturating_add(sign));
        if n == 0 {
            0
        } else {
            1usize.saturating_add(sign).saturating_add(n)
        }
    };
    let mut end; // bytes of `rest` that the literal takes
    let mut tok = Tok::Number;
    if matched.first() == Some(&b'.') {
        // `.` DIGIT+ EXPONENT?
        end = digits(0);
        end = end.saturating_add(exponent(end));
    } else if matched == b"0" && matches!(rest.first(), Some(b'x' | b'X')) && hex_digits(1) > 0 {
        end = 1usize.saturating_add(hex_digits(1));
        tok = Tok::HexNumber;
    } else {
        // DECIMAL_INTEGER: `0`, or a nonzero digit and digits.
        end = if matched == b"0" { 0 } else { digits(0) };
        if rest.get(end) == Some(&b'.') {
            end = end.saturating_add(1);
            end = end.saturating_add(digits(end));
        }
        end = end.saturating_add(exponent(end));
    }
    // Every byte so far is ASCII, so `end` is a character boundary.
    let after = lex
        .remainder()
        .get(end..)
        .and_then(|r| AFTER_NUMBER.find(r))
        .map_or(0, |m| m.end());
    if after > 0 {
        tok = Tok::InvalidNumber;
    }
    lex.bump(end.saturating_add(after));
    tok
}

/// Scans a string literal, of which logos matched the opening quote, to its closing quote, as
/// `JsonPath.g4:272-275` does: a `\` takes the next character, or a CR LF pair, so an escaped line terminator stays
/// inside. A raw CR or LF, or the end of the path, ends the scan with no token, and the quote is `UNRECOGNIZED`.
fn string(lex: &mut logos::Lexer<'_, Raw>) -> Tok {
    let quote = lex.slice().as_bytes().first().copied();
    let rest = lex.remainder();
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while let Some(&b) = bytes.get(i) {
        match b {
            b'\n' | b'\r' => return Tok::Unrecognized,
            b'\\' => {
                let next = i.saturating_add(1);
                let Some(c) = rest.get(next..).and_then(|r| r.chars().next()) else {
                    return Tok::Unrecognized;
                };
                i = next.saturating_add(c.len_utf8());
                if c == '\r' && bytes.get(i) == Some(&b'\n') {
                    i = i.saturating_add(1);
                }
            }
            _ if Some(b) == quote => {
                lex.bump(i.saturating_add(1));
                return Tok::String;
            }
            // Bytes of a multi-byte character are never ASCII, so they can't match the cases above.
            _ => i = i.saturating_add(1),
        }
    }
    Tok::Unrecognized
}

/// Scans the identifier parts and escapes after `$` or `\u0024`. With none, the token is `DOLLAR`
/// (`JsonPath.g4:279-280`).
fn variable_rest(lex: &mut logos::Lexer<'_, Raw>) -> Tok {
    let n = IDENTIFIER_REST.find(lex.remainder()).map_or(0, |m| m.end());
    lex.bump(n);
    if n == 0 {
        Tok::Dollar
    } else {
        Tok::NamedVariable
    }
}

fn dollar(lex: &mut logos::Lexer<'_, Raw>) -> Tok {
    variable_rest(lex)
}

/// A `\` starts a variable, whose `$` is written `\u0024`, or an identifier that starts with an escape, or
/// nothing.
fn backslash(lex: &mut logos::Lexer<'_, Raw>) -> Tok {
    let rest = lex.remainder().as_bytes();
    if rest.starts_with(b"u0024") {
        // `NAMED_VARIABLE` and `DOLLAR` come before `IDENTIFIER` in `JsonPath.g4`, so they win the tie.
        lex.bump(5);
        return variable_rest(lex);
    }
    let escape = rest.first() == Some(&b'u')
        && rest
            .get(1..5)
            .is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit));
    if !escape {
        return Tok::Unrecognized;
    }
    lex.bump(5);
    word(lex)
}

/// Scans the rest of a word and classifies it: a key word if the text is one, else `IDENTIFIER`. An escaped key
/// word, such as `null`, is an identifier.
fn word(lex: &mut logos::Lexer<'_, Raw>) -> Tok {
    let n = IDENTIFIER_REST.find(lex.remainder()).map_or(0, |m| m.end());
    lex.bump(n);
    let text = lex.slice();
    KEY_WORDS
        .iter()
        .find(|(k, _)| *k == text)
        .map_or(Tok::Identifier, |(_, t)| *t)
}

/// Lexes `path` into its tokens, without whitespace. It stops after the first `UNRECOGNIZED` token, because the
/// token checks reject it, so nothing after it can change the error. Going on would rescan to the end of the line
/// at every later quote.
pub(crate) fn lex(path: &str) -> Vec<Lexeme> {
    let mut out = Vec::new();
    let mut lexer = Raw::lexer(path);
    // The code point offset of `at`, counted as the lexer goes.
    let mut at = 0usize;
    let mut offset = 0usize;
    while let Some(raw) = lexer.next() {
        let span = lexer.span();
        offset = offset.saturating_add(path.get(at..span.start).map_or(0, |s| s.chars().count()));
        at = span.start;
        let tok = match raw {
            Ok(Raw::Whitespace) => continue,
            Ok(Raw::Token(t)) => t,
            Ok(Raw::Unrecognized) | Err(()) => Tok::Unrecognized,
        };
        let end = if tok == Tok::Unrecognized {
            // One code point, whatever the callback consumed.
            span.start.saturating_add(
                path.get(span.start..)
                    .and_then(|s| s.chars().next())
                    .map_or(1, char::len_utf8),
            )
        } else {
            span.end
        };
        out.push(Lexeme {
            tok,
            start: span.start,
            end,
            offset,
        });
        if tok == Tok::Unrecognized {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(path: &str) -> Vec<Tok> {
        lex(path).iter().map(|l| l.tok).collect()
    }

    /// One sample of every token kind.
    fn samples() -> Vec<(&'static str, Tok)> {
        let mut v: Vec<(&str, Tok)> = KEY_WORDS.to_vec();
        v.extend([
            ("!=", Tok::AltNotEquals),
            ("<>", Tok::NotEquals),
            ("==", Tok::DoubleEquals),
            ("&&", Tok::DoubleAmpersand),
            ("||", Tok::DoubleVerticalBar),
            ("<=", Tok::LessThanOrEquals),
            (">=", Tok::GreaterThanOrEquals),
            ("<", Tok::LessThan),
            (">", Tok::GreaterThan),
            ("!", Tok::ExclamationMark),
            ("@", Tok::AtSign),
            ("*", Tok::Asterisk),
            (",", Tok::Comma),
            ("[", Tok::LeftBracket),
            ("]", Tok::RightBracket),
            ("(", Tok::LeftParen),
            (")", Tok::RightParen),
            ("-", Tok::Minus),
            ("+", Tok::Plus),
            ("%", Tok::Percent),
            ("?", Tok::QuestionMark),
            ("/", Tok::Solidus),
            (".", Tok::Period),
            ("1", Tok::Number),
            ("0", Tok::Number),
            ("1.", Tok::Number),
            ("1.5e-3", Tok::Number),
            (".5", Tok::Number),
            ("0x1F", Tok::HexNumber),
            ("01", Tok::InvalidNumber),
            ("1e", Tok::InvalidNumber),
            ("0x1g", Tok::InvalidNumber),
            ("1\\", Tok::InvalidNumber),
            ("\"a\\\"b\"", Tok::String),
            ("'a\\\r\nb'", Tok::String),
            ("$a", Tok::NamedVariable),
            ("$$", Tok::NamedVariable),
            ("\\u0024a", Tok::NamedVariable),
            ("$\\u0061", Tok::NamedVariable),
            ("$", Tok::Dollar),
            ("\\u0024", Tok::Dollar),
            ("a", Tok::Identifier),
            ("absx", Tok::Identifier),
            ("_a$1", Tok::Identifier),
            ("\\u0061b", Tok::Identifier),
            ("n\\u0075ll", Tok::Identifier),
            ("\u{e9}t\u{e9}", Tok::Identifier),
        ]);
        for p in [
            "{", "}", ";", ":", "~", "=", "&", "|", "^", "===", "!==", "++", "--", "<<", ">>",
            ">>>", "+=", "-=", "*=", "%=", "/=", "<<=", ">>=", ">>>=", "&=", "|=", "^=",
        ] {
            v.push((p, Tok::EcmaPunctuator));
        }
        v
    }

    #[test]
    fn every_token_kind_lexes_at_the_start_middle_and_end() {
        for (text, tok) in samples() {
            assert_eq!(kinds(text), [tok], "{text:?} alone");
            assert_eq!(
                kinds(&format!("{text} @")),
                [tok, Tok::AtSign],
                "{text:?} at the start"
            );
            assert_eq!(
                kinds(&format!("@ {text} @")),
                [Tok::AtSign, tok, Tok::AtSign],
                "{text:?} in the middle"
            );
            assert_eq!(
                kinds(&format!("@ {text}")),
                [Tok::AtSign, tok],
                "{text:?} at the end"
            );
        }
    }

    #[test]
    fn the_lexer_stops_after_the_first_unrecognized_token() {
        for text in [
            "#",
            "`",
            "\\",
            "\\u004",
            "\"a",
            "'a\nb'",
            "\u{1F600}",
            "\u{0}",
        ] {
            assert_eq!(kinds(text).last(), Some(&Tok::Unrecognized), "{text:?}");
            assert_eq!(
                kinds(&format!("@ {text} @")),
                [Tok::AtSign, Tok::Unrecognized],
                "{text:?}"
            );
            // An unrecognized token is one code point.
            let l = lex(text);
            let u = l.last().map(|l| &text[l.start..l.end]);
            assert_eq!(u.map(|u| u.chars().count()), Some(1), "{text:?}");
        }
    }

    #[test]
    fn longest_match_splits_text_as_ecmascript_does() {
        use Tok::*;
        assert_eq!(kinds("1--1"), [Number, EcmaPunctuator, Number]);
        assert_eq!(kinds("$.5"), [Dollar, Number]);
        assert_eq!(
            kinds("1..abs()"),
            [Number, Period, Abs, LeftParen, RightParen]
        );
        assert_eq!(kinds("3to"), [InvalidNumber]);
        assert_eq!(kinds("1e+x"), [InvalidNumber, Plus, Identifier]);
        assert_eq!(kinds("1.5e+5x"), [InvalidNumber]);
        assert_eq!(kinds("00.5"), [InvalidNumber, Number]);
        assert_eq!(kinds("!==="), [EcmaPunctuator, EcmaPunctuator]);
    }

    #[test]
    fn offsets_count_code_points() {
        let l = lex("lax \u{1F600}\u{3000}$ @");
        // `lax`, then the unrecognized U+1F600 at code point 4, where the lexer stops.
        assert_eq!(l.iter().map(|l| l.offset).collect::<Vec<_>>(), [0, 4]);
        let l = lex("\u{e9}\u{e9} \u{3000}$");
        assert_eq!(l.iter().map(|l| l.offset).collect::<Vec<_>>(), [0, 4]);
    }
}
