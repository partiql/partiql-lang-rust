//! Reads a path string into the IR, in PLK's order (`JsonPathReader.kt:171-207`): lex, the token checks, parse,
//! the checker, the depth check, and last the parts that aren't supported yet. So the same path gets the same
//! first error, at the same position.

use std::collections::HashMap;
use std::sync::LazyLock;

use lalrpop_util::ParseError;
use partiql_json_item::{BuildError, JsonBuilder};
use regex::Regex;

use super::error::{PathError, PathLimit};
use super::ir::*;
use super::lexer::{lex, Lexeme, Tok};
use super::raw;
use super::{
    MAX_DECIMAL_PRECISION, MAX_DEPTH, MAX_FRACTIONAL_SECONDS_PRECISION, MAX_NESTING,
    MAX_NUMBER_LENGTH,
};

#[allow(clippy::all)]
#[allow(clippy::pedantic)]
#[allow(clippy::unwrap_used)]
#[allow(clippy::expect_used)]
#[allow(clippy::indexing_slicing)]
#[allow(clippy::arithmetic_side_effects)]
#[allow(clippy::cast_possible_truncation)]
#[allow(unused_variables)]
#[allow(unreachable_code)] // the parser's error type is `Infallible`
#[allow(unused_imports)]
#[allow(dead_code)]
#[allow(unused_extern_crates)]
#[allow(explicit_outlives_requirements)]
mod grammar {
    include!(concat!(env!("OUT_DIR"), "/json_path.rs"));
}

/// The most UTF-16 code units of the path an error message quotes (`JsonTextParser.kt:67`).
const MAX_PREVIEW_LENGTH: usize = 32;

/// Reads `text` into a path, with its named variables in the order of their first use.
pub(crate) fn read(text: &str) -> Result<JsonPath, PathError> {
    let tokens = lex(text);
    check_tokens(text, &tokens)?;
    let raw = parse(text, &tokens)?;
    let mut checker = Checker::new(text, &tokens);
    checker.literals.begin_array().map_err(build_error)?;
    let (root, _) = checker.wff(&raw.wff)?;
    let mode = raw.mode;
    drop(raw);
    if checker.too_deep {
        return Err(PathError::limit_exceeded(PathLimit::Depth, MAX_DEPTH));
    }
    // Only a path that passes every syntax rule and limit reports a part that isn't supported yet, so the error
    // doesn't depend on where in the path that part is (`JsonPathReader.kt:203-205`).
    if let Some(e) = checker.unsupported.take() {
        return Err(e);
    }
    checker.literals.end().map_err(build_error)?;
    let literals = checker.literals.finish().map_err(build_error)?;
    Ok(JsonPath {
        mode,
        root,
        variables: checker.variables.into_boxed_slice(),
        literals,
        source: text.into(),
    })
}

/// IA039: SQL:2023 §9.45 SR 2a leaves to the implementation whether lexical features of ECMAScript editions after
/// 5.1 are supported. PLK reports them as not supported, so a later version can accept them
/// (`JsonPathReader.kt:209-222`).
fn later_edition(feature: &str) -> PathError {
    PathError::not_supported(format!(
        "{feature} in an SQL/JSON path (a later ECMAScript edition than 5.1)"
    ))
}

#[allow(clippy::expect_used)] // constant patterns, covered by the tests
fn pattern(p: &str) -> Regex {
    Regex::new(p).expect("a valid pattern")
}

/// The later-edition numeric literals of `JsonPathReader.kt:229-240`, each with its description. PLK's separator
/// pattern starts with the look-ahead `(?=.*_)`, which the `regex` crate doesn't support, so that one is tested
/// with `contains('_')` first.
static LATER_NUMBERS: LazyLock<[(Regex, bool, &'static str); 3]> = LazyLock::new(|| {
    let digits = "[0-9](_?[0-9])*";
    let integer = "(0|[1-9](_?[0-9])*)";
    let hex = "0[xX][0-9a-fA-F](_?[0-9a-fA-F])*";
    let exponent = format!("([eE][+-]?{digits})?");
    [
        (
            pattern(r"\A(0[bB][01](_?[01])*|0[oO][0-7](_?[0-7])*)n?\z"),
            false,
            "a binary or octal numeric literal",
        ),
        (
            pattern(r"\A(0[xX][0-9a-fA-F]+|0|[1-9][0-9]*)n\z"),
            false,
            "a BigInt literal",
        ),
        (
            pattern(&format!(
                r"\A(({hex}|{integer})n?|{integer}\.({digits})?{exponent}|\.{digits}{exponent}|{integer}{exponent})\z"
            )),
            true,
            "a numeric separator",
        ),
    ]
});

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

fn check_number_length(text: &str) -> Result<(), PathError> {
    if utf16_len(text) > MAX_NUMBER_LENGTH {
        return Err(PathError::limit_exceeded(
            PathLimit::NumberLength,
            MAX_NUMBER_LENGTH,
        ));
    }
    Ok(())
}

fn slice<'a>(path: &'a str, t: &Lexeme) -> &'a str {
    path.get(t.start..t.end).unwrap_or_default()
}

/// Rejects the tokens that the lexer makes only to report them, and nesting beyond [`MAX_NESTING`], before the
/// parser runs (`JsonPathReader.kt:246-285`).
fn check_tokens(path: &str, tokens: &[Lexeme]) -> Result<(), PathError> {
    let mut depth = 0usize;
    let mut prefix_run = 0usize;
    for (i, t) in tokens.iter().enumerate() {
        match t.tok {
            Tok::Unrecognized => {
                let c = slice(path, t);
                if c == "\"" || c == "'" {
                    return Err(PathError::syntax(
                        "An unterminated string literal starts",
                        t.offset,
                    ));
                }
                if c == "\\" && path.get(t.start..).is_some_and(|r| r.starts_with("\\u{")) {
                    return Err(later_edition("a \\u{...} escape in an identifier"));
                }
                return Err(PathError::syntax(
                    format!("Unexpected character {}", quote(c)),
                    t.offset,
                ));
            }
            Tok::InvalidNumber => {
                let text = slice(path, t);
                // Before the patterns, as in PLK.
                check_number_length(text)?;
                for (form, needs_separator, feature) in LATER_NUMBERS.iter() {
                    if (!*needs_separator || text.contains('_')) && form.is_match(text) {
                        return Err(later_edition(feature));
                    }
                }
                return Err(PathError::syntax(
                    format!(
                        "A numeric literal can't be followed by a letter or digit, as in {},",
                        quote(text)
                    ),
                    t.offset,
                ));
            }
            Tok::LeftParen | Tok::LeftBracket => depth = depth.saturating_add(1),
            Tok::RightParen | Tok::RightBracket => depth = depth.saturating_sub(1),
            _ => {}
        }
        // A "+", "-" or "!" is a prefix operator unless it follows the end of an operand. The mode is not one.
        let is_op = matches!(t.tok, Tok::Plus | Tok::Minus | Tok::ExclamationMark);
        let prefix = is_op
            && match i.checked_sub(1) {
                None | Some(0) => true,
                Some(p) => {
                    let before = p.checked_sub(1).and_then(|b| tokens.get(b));
                    tokens.get(p).is_none_or(|prev| !ends_operand(prev, before))
                }
            };
        prefix_run = if prefix {
            prefix_run.saturating_add(1)
        } else {
            0
        };
        if depth.saturating_add(prefix_run) > MAX_NESTING {
            return Err(PathError::limit_exceeded(PathLimit::Nesting, MAX_NESTING));
        }
    }
    Ok(())
}

/// Whether `t`, after `before`, ends an operand, so a `+` or `-` after it is binary (`JsonPathReader.kt:288-297`).
fn ends_operand(t: &Lexeme, before: Option<&Lexeme>) -> bool {
    match t.tok {
        Tok::RightParen
        | Tok::RightBracket
        | Tok::Number
        | Tok::HexNumber
        | Tok::String
        | Tok::Dollar
        | Tok::NamedVariable
        | Tok::AtSign
        | Tok::Identifier => true,
        // "*" ends an operand in ".*" (and "[*]", though "]" follows it); otherwise it is multiplication.
        Tok::Asterisk => before.is_some_and(|b| b.tok == Tok::Period),
        // A key word ends an operand when it is a key name, a literal or "last". "to" comes before an operand.
        Tok::To => false,
        other => other.is_key_word(),
    }
}

/// Runs the grammar. Its errors are PLK's messages (`JsonPathReader.kt:345-359`).
fn parse(path: &str, tokens: &[Lexeme]) -> Result<raw::RawPath, PathError> {
    let input = tokens
        .iter()
        .enumerate()
        .map(|(i, t)| Ok::<_, std::convert::Infallible>((i, t.tok, i.saturating_add(1))));
    grammar::PathParser::new()
        .parse(input)
        .map_err(|e| match e {
            ParseError::UnrecognizedToken {
                token: (i, _, _), ..
            }
            | ParseError::ExtraToken { token: (i, _, _) }
            | ParseError::InvalidToken { location: i } => match tokens.get(i) {
                Some(t) => {
                    PathError::syntax(format!("Unexpected {}", quote(slice(path, t))), t.offset)
                }
                None => ends_unexpectedly(path),
            },
            ParseError::UnrecognizedEof { .. } => ends_unexpectedly(path),
            ParseError::User { error } => match error {},
        })
}

fn ends_unexpectedly(path: &str) -> PathError {
    PathError::syntax("The path ends unexpectedly", path.chars().count())
}

/// Characters a message escapes as `\uXXXX`: ISO controls and the categories PLK lists (`JsonPathReader.kt:387-390`).
static NOT_PRINTABLE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"\A[\p{Cc}\p{Cf}\p{Cn}\p{Zl}\p{Zp}]\z"));

/// Quotes a piece of the path for an error message, as `JsonPathReader.kt:369-385` does. A message may reach a
/// host's logs, so it keeps a preview of at most 32 UTF-16 code units, and escapes `'`, `\` and characters that
/// aren't printable. PLK walks UTF-16 units, so a character outside the BMP prints as two surrogate escapes, as
/// here.
pub(crate) fn quote(s: &str) -> String {
    let units: Vec<u16> = if utf16_len(s) <= MAX_PREVIEW_LENGTH {
        s.encode_utf16().collect()
    } else {
        let mut u: Vec<u16> = s
            .encode_utf16()
            .take(MAX_PREVIEW_LENGTH.saturating_sub(3))
            .collect();
        u.extend("...".encode_utf16());
        u
    };
    let mut out = String::from("'");
    let mut buf = [0u8; 4];
    for u in units {
        match char::from_u32(u32::from(u)) {
            Some(c @ ('\'' | '\\')) => {
                out.push('\\');
                out.push(c);
            }
            Some(c) if !NOT_PRINTABLE.is_match(c.encode_utf8(&mut buf)) => out.push(c),
            // A surrogate unit, or a character that isn't printable.
            _ => out.push_str(&format!("\\u{u:04X}")),
        }
    }
    out.push('\'');
    out
}

fn build_error(e: BuildError) -> PathError {
    match e {
        // A literal whose value has more digits than a DECIMAL holds: only a hex literal of more than 830 digits.
        BuildError::DecimalSize { .. } => {
            PathError::limit_exceeded(PathLimit::NumberLength, MAX_NUMBER_LENGTH)
        }
        BuildError::TapeSize { max } => PathError::limit_exceeded(PathLimit::TapeSize, max),
        // The literal tape is one array of scalars, built in order, and a DOUBLE literal is finite, so no other
        // error can happen.
        _ => PathError::Internal {
            reason: "the literal tape refused a literal",
        },
    }
}

/// The letters of ECMAScript 5.1 §7.6, `UnicodeLetter`.
static LETTER: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"\A[\p{Lu}\p{Ll}\p{Lt}\p{Lm}\p{Lo}\p{Nl}]\z"));

/// The other identifier parts: `UnicodeCombiningMark`, `UnicodeDigit` and `UnicodeConnectorPunctuation`.
static PART_ONLY: LazyLock<Regex> = LazyLock::new(|| pattern(r"\A[\p{Mn}\p{Mc}\p{Nd}\p{Pc}]\z"));

/// Whether the code point `c` may start an identifier (`first`) or be part of one, as `JsonPathReader.kt:719-731`
/// checks: a letter, `$` or `_` first, and then also Mn, Mc, Nd, Pc, U+200C and U+200D. A surrogate is neither.
fn is_identifier_char(c: u32, first: bool) -> bool {
    if c == u32::from('$') || c == u32::from('_') {
        return true;
    }
    let Some(ch) = char::from_u32(c) else {
        return false;
    };
    if ch.is_ascii() {
        return ch.is_ascii_alphabetic() || (!first && ch.is_ascii_digit());
    }
    let mut buf = [0u8; 4];
    let s = ch.encode_utf8(&mut buf);
    let letter = LETTER.is_match(s);
    if letter || first {
        return letter;
    }
    PART_ONLY.is_match(s) || c == 0x200C || c == 0x200D
}

/// The value of `\uXXXX` at the start of `s`. The lexer only makes escapes of four hex digits.
fn escape_value(s: &str) -> Option<u32> {
    s.get(2..6).and_then(|h| u32::from_str_radix(h, 16).ok())
}

/// Checks the depth of a new node: if its subtree is deeper than [`MAX_DEPTH`], it is replaced with a leaf, and
/// the path fails the depth check after the checker is done. So the IR the checker holds is never deeper than
/// `MAX_DEPTH + 1`, and dropping it can't overflow the stack.
const TOO_DEEP: usize = MAX_DEPTH.saturating_add(1);

struct Checker<'a> {
    path: &'a str,
    tokens: &'a [Lexeme],
    variables: Vec<Box<str>>,
    slots: HashMap<Box<str>, u32>,
    literals: JsonBuilder,
    literal_count: u32,
    /// How many `<JSON path predicate>`s enclose the current node (SR 5).
    predicates: u32,
    /// How many `<JSON subscript>`s enclose the current node (SR 6).
    subscripts: u32,
    /// The first part of the path that isn't supported yet, raised after the whole path is checked.
    unsupported: Option<PathError>,
    too_deep: bool,
}

type Checked<T> = Result<(T, usize), PathError>;

impl<'a> Checker<'a> {
    fn new(path: &'a str, tokens: &'a [Lexeme]) -> Self {
        Checker {
            path,
            tokens,
            variables: Vec::new(),
            slots: HashMap::new(),
            literals: JsonBuilder::new(),
            literal_count: 0,
            predicates: 0,
            subscripts: 0,
            unsupported: None,
            too_deep: false,
        }
    }

    /// A token's kind, text and code point offset. Every index in the raw tree comes from a location the grammar
    /// gave, so it is in range. An index out of range would be a reader bug, and reads as an empty token.
    fn token(&self, i: usize) -> (Tok, &'a str, usize) {
        match self.tokens.get(i) {
            Some(t) => (t.tok, slice(self.path, t), t.offset),
            None => (Tok::Unrecognized, "", 0),
        }
    }

    fn unsupported(&mut self, feature: &str) {
        if self.unsupported.is_none() {
            self.unsupported = Some(PathError::not_supported(feature));
        }
    }

    /// The depth of a node over children as deep as `child`, and the node or, past the limit, a leaf.
    fn expr(&mut self, e: PathExpr, child: usize) -> (PathExpr, usize) {
        let d = child.saturating_add(1);
        if d > MAX_DEPTH {
            self.too_deep = true;
            (PathExpr::Context, TOO_DEEP)
        } else {
            (e, d)
        }
    }

    fn pred(&mut self, p: PathPredicate, child: usize) -> (PathPredicate, usize) {
        let d = child.saturating_add(1);
        if d > MAX_DEPTH {
            self.too_deep = true;
            (PathPredicate::Exists(PathExpr::Context), TOO_DEEP)
        } else {
            (p, d)
        }
    }

    // The check recurses once per level of `(`, `[`, filter and prefix operator, up to MAX_NESTING levels. Each
    // function on that path only dispatches and keeps few locals, and the rest of its work is in a helper that
    // returns before the next level starts. A debug build gives every local its own stack slot, so the helpers are
    // `inline(never)` there, which keeps a deep path well under a 512 KB thread stack. Optimized builds inline as
    // the compiler chooses.

    fn wff(&mut self, w: &raw::Wff) -> Checked<PathExpr> {
        // Most wffs are one accessor with no operator. They skip the two frames between.
        let m = &w.first;
        if w.rest.is_empty() && m.rest.is_empty() && m.first.prefix.is_empty() {
            return self.accessor(&m.first.accessor);
        }
        self.wff_with_operators(w)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn wff_with_operators(&mut self, w: &raw::Wff) -> Checked<PathExpr> {
        let first = self.multiplicative(&w.first)?;
        if w.rest.is_empty() {
            return Ok(first);
        }
        self.additive_rest(first, &w.rest)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn additive_rest(
        &mut self,
        (mut e, mut d): (PathExpr, usize),
        rest: &[(BinaryOp, raw::Multiplicative)],
    ) -> Checked<PathExpr> {
        for (op, m) in rest {
            let (r, rd) = self.multiplicative(m)?;
            (e, d) = self.binary(*op, e, r, d.max(rd));
        }
        Ok((e, d))
    }

    fn multiplicative(&mut self, m: &raw::Multiplicative) -> Checked<PathExpr> {
        let first = self.unary(&m.first)?;
        if m.rest.is_empty() {
            return Ok(first);
        }
        self.multiplicative_rest(first, &m.rest)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn multiplicative_rest(
        &mut self,
        (mut e, mut d): (PathExpr, usize),
        rest: &[(BinaryOp, raw::Unary)],
    ) -> Checked<PathExpr> {
        for (op, u) in rest {
            let (r, rd) = self.unary(u)?;
            (e, d) = self.binary(*op, e, r, d.max(rd));
        }
        Ok((e, d))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn binary(
        &mut self,
        op: BinaryOp,
        left: PathExpr,
        right: PathExpr,
        child: usize,
    ) -> (PathExpr, usize) {
        let node = PathExpr::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
        };
        self.expr(node, child)
    }

    fn unary(&mut self, u: &raw::Unary) -> Checked<PathExpr> {
        let operand = self.accessor(&u.accessor)?;
        if u.prefix.is_empty() {
            return Ok(operand);
        }
        Ok(self.prefix(operand, &u.prefix))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn prefix(&mut self, (mut e, mut d): (PathExpr, usize), ops: &[UnaryOp]) -> (PathExpr, usize) {
        for op in ops.iter().rev() {
            let node = PathExpr::Unary {
                op: *op,
                operand: Box::new(e),
            };
            (e, d) = self.expr(node, d);
        }
        (e, d)
    }

    fn accessor(&mut self, a: &raw::Accessor) -> Checked<PathExpr> {
        let mut e = self.primary(&a.primary)?;
        for step in &a.steps {
            e = self.step(e, step)?;
        }
        Ok(e)
    }

    /// One accessor step over `base`. The two that recurse, subscripts and filters, have their own helpers.
    fn step(&mut self, base: (PathExpr, usize), step: &raw::Step) -> Checked<PathExpr> {
        match step {
            raw::Step::ArrayAccessor(subs) => self.elements(base, subs),
            raw::Step::Filter(p) => self.filter(base, p),
            other => self.simple_step(base, other),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn simple_step(&mut self, (e, d): (PathExpr, usize), step: &raw::Step) -> Checked<PathExpr> {
        let base = Box::new(e);
        let node = match step {
            raw::Step::MemberKey(k) => {
                let key = self.key_name(*k)?;
                PathExpr::Member { base, key }
            }
            raw::Step::MemberString(s) => {
                let key = self.string(*s)?.into_boxed_str();
                PathExpr::Member { base, key }
            }
            raw::Step::WildcardMember => PathExpr::WildcardMember { base },
            raw::Step::WildcardArray => PathExpr::WildcardElements { base },
            raw::Step::Method(m) => {
                let method = self.method(m)?;
                PathExpr::Method { base, method }
            }
            // `step` sends these to their own helpers, so this only keeps the match whole.
            raw::Step::ArrayAccessor(subs) => return self.elements((*base, d), subs),
            raw::Step::Filter(p) => return self.filter((*base, d), p),
        };
        Ok(self.expr(node, d))
    }

    fn elements(
        &mut self,
        (e, d): (PathExpr, usize),
        subs: &[raw::Subscript],
    ) -> Checked<PathExpr> {
        let mut subscripts = Vec::with_capacity(subs.len());
        let mut max = d;
        for s in subs {
            let (sub, sd) = self.subscript(s)?;
            max = max.max(sd);
            subscripts.push(sub);
        }
        Ok(self.elements_node(e, subscripts, max))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn elements_node(
        &mut self,
        e: PathExpr,
        subscripts: Vec<Subscript>,
        child: usize,
    ) -> (PathExpr, usize) {
        let node = PathExpr::Elements {
            base: Box::new(e),
            subscripts: subscripts.into_boxed_slice(),
        };
        self.expr(node, child)
    }

    fn filter(&mut self, (e, d): (PathExpr, usize), p: &raw::Predicate) -> Checked<PathExpr> {
        self.predicates = self.predicates.saturating_add(1);
        let checked = self.predicate(p);
        self.predicates = self.predicates.saturating_sub(1);
        let (predicate, pd) = checked?;
        let node = PathExpr::Filter {
            base: Box::new(e),
            predicate: Box::new(predicate),
        };
        Ok(self.expr(node, d.max(pd)))
    }

    fn subscript(&mut self, s: &raw::Subscript) -> Checked<Subscript> {
        self.subscripts = self.subscripts.saturating_add(1);
        let from = self.wff(&s.from);
        let to = match &s.to {
            Some(t) if from.is_ok() => Some(self.wff(t)),
            _ => None,
        };
        self.subscripts = self.subscripts.saturating_sub(1);
        self.subscript_of(from, to)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subscript_of(
        &mut self,
        from: Checked<PathExpr>,
        to: Option<Checked<PathExpr>>,
    ) -> Checked<Subscript> {
        let (from, fd) = from?;
        let (to, td) = match to {
            Some(t) => {
                let (e, d) = t?;
                (Some(e), d)
            }
            None => (None, 0),
        };
        Ok(self.subscript_node(Subscript { from, to }, fd, td))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn subscript_node(&mut self, sub: Subscript, fd: usize, td: usize) -> (Subscript, usize) {
        let d = fd.max(td).saturating_add(1);
        if d > MAX_DEPTH {
            self.too_deep = true;
            let leaf = Subscript {
                from: PathExpr::Context,
                to: None,
            };
            return (leaf, TOO_DEEP);
        }
        (sub, d)
    }

    fn primary(&mut self, p: &raw::Primary) -> Checked<PathExpr> {
        // Parentheses leave no node.
        if let raw::Primary::Parenthesized(w) = p {
            return self.wff(w);
        }
        self.leaf(p)
    }

    /// A primary that isn't in parentheses: a literal, a variable or a context item.
    #[cfg_attr(debug_assertions, inline(never))]
    fn leaf(&mut self, p: &raw::Primary) -> Checked<PathExpr> {
        let e = match p {
            raw::Primary::Literal(kind, t) => PathExpr::Literal(self.literal(*kind, *t)?),
            raw::Primary::Dollar => PathExpr::Context,
            raw::Primary::NamedVariable(t) => PathExpr::Variable(self.variable(*t)?),
            raw::Primary::AtSign(t) => {
                if self.predicates == 0 {
                    let (_, _, at) = self.token(*t);
                    return Err(PathError::syntax("'@' is allowed only inside a filter", at));
                }
                PathExpr::Current
            }
            raw::Primary::Last(t) => {
                if self.subscripts == 0 {
                    let (_, _, at) = self.token(*t);
                    return Err(PathError::syntax(
                        "'last' is allowed only inside an array subscript",
                        at,
                    ));
                }
                PathExpr::Last
            }
            // `primary` takes these, so this only keeps the match whole.
            raw::Primary::Parenthesized(w) => return self.wff(w),
        };
        Ok((e, 1))
    }

    fn literal(&mut self, kind: raw::LiteralKind, t: usize) -> Result<LiteralRef, PathError> {
        let (_, text, at) = self.token(t);
        match kind {
            raw::LiteralKind::Null => self.literals.null(),
            raw::LiteralKind::True => self.literals.bool(true),
            raw::LiteralKind::False => self.literals.bool(false),
            raw::LiteralKind::String => {
                let s = self.string(t)?;
                self.literals.string(&s)
            }
            raw::LiteralKind::Number => self.number(text, at)?,
            raw::LiteralKind::HexNumber => self.hex(text)?,
        }
        .map_err(build_error)?;
        let r = LiteralRef(self.literal_count);
        self.literal_count = self.literal_count.saturating_add(1);
        Ok(r)
    }

    /// §9.45 GR 1a: a numeric literal is typed as `JSON(...)` types a JSON number (`JsonTextParser.kt:88-101`):
    /// DOUBLE PRECISION with an exponent, DECIMAL with a fraction, and otherwise INTEGER, BIGINT or DECIMAL by
    /// size. An approximate literal too large for DOUBLE PRECISION is a syntax error (SQL:2023 §5.3 SR 30).
    fn number(&mut self, text: &str, at: usize) -> Result<Result<(), BuildError>, PathError> {
        check_number_length(text)?;
        if text.contains(['e', 'E']) {
            let d: f64 = text.parse().unwrap_or(f64::INFINITY);
            if d.is_infinite() {
                return Err(PathError::syntax(
                    format!(
                        "The numeric literal {} is out of range for DOUBLE PRECISION",
                        quote(text)
                    ),
                    at,
                ));
            }
            return Ok(self.literals.double(d));
        }
        if let Some((int, frac)) = text.split_once('.') {
            let digits = format!("{int}{frac}");
            return Ok(self.decimal(&digits, frac.len()));
        }
        Ok(self.integer(text))
    }

    /// A DECIMAL whose declared precision is its digit count, as `BigDecimal.precision()` is.
    fn decimal(&mut self, digits: &str, scale: usize) -> Result<(), BuildError> {
        let significant = digits.trim_start_matches('0').len().max(1);
        let (Ok(scale), Ok(precision)) = (u16::try_from(scale), u16::try_from(significant)) else {
            return Err(BuildError::DecimalSize {
                what: "digit count",
                max: MAX_NUMBER_LENGTH,
            });
        };
        self.literals
            .decimal_digits_with_precision(false, digits, scale, precision)
    }

    /// An unsigned integer as INTEGER, BIGINT or DECIMAL by size (`JsonTextParser.integerOf`).
    fn integer(&mut self, digits: &str) -> Result<(), BuildError> {
        match digits.parse::<u64>() {
            Ok(v) => match (i32::try_from(v), i64::try_from(v)) {
                (Ok(i), _) => self.literals.int(i),
                (_, Ok(b)) => self.literals.bigint(b),
                _ => self.decimal(digits, 0),
            },
            Err(_) => self.decimal(digits, 0),
        }
    }

    /// T840: a hex literal is the integer its digits write, typed as an integer literal of that size. The `0x`
    /// counts toward the length limit.
    fn hex(&mut self, text: &str) -> Result<Result<(), BuildError>, PathError> {
        check_number_length(text)?;
        let hex = text.get(2..).unwrap_or_default();
        Ok(self.integer(&hex_to_decimal(hex)))
    }

    /// `keyName`: an identifier, or a key word as written (§9.45 SR 2d).
    fn key_name(&mut self, t: usize) -> Result<Box<str>, PathError> {
        let (tok, text, at) = self.token(t);
        if tok == Tok::Identifier {
            return Ok(self.identifier(text, at)?.into_boxed_str());
        }
        Ok(tok.key_word_text().unwrap_or(text).into())
    }

    /// A named variable's slot. `$name` and `\u0024name` are both written with an identifier after the dollar sign,
    /// so `$1` is a syntax error and `$$` is the variable named `$` (`JsonPathReader.kt:549-558`).
    fn variable(&mut self, t: usize) -> Result<VarSlot, PathError> {
        let (_, text, at) = self.token(t);
        let prefix = if text.starts_with('$') { 1 } else { 6 };
        let name = self.identifier(
            text.get(prefix..).unwrap_or_default(),
            at.saturating_add(prefix),
        )?;
        if let Some(&slot) = self.slots.get(name.as_str()) {
            return Ok(VarSlot(slot));
        }
        let slot = u32::try_from(self.variables.len()).unwrap_or(u32::MAX);
        let name: Box<str> = name.into_boxed_str();
        self.slots.insert(name.clone(), slot);
        self.variables.push(name);
        Ok(VarSlot(slot))
    }

    /// Decodes the `\uXXXX` escapes of an identifier, and checks each character as ECMAScript 5.1 §7.6 does
    /// (`JsonPathReader.kt:693-717`). A letter outside the BMP is allowed only from edition 6 on.
    fn identifier(&mut self, text: &str, position: usize) -> Result<String, PathError> {
        let mut out = String::with_capacity(text.len());
        let mut i = 0usize;
        while let Some(rest) = text.get(i..).filter(|r| !r.is_empty()) {
            let from = i;
            let c = if rest.starts_with('\\') {
                i = i.saturating_add(6);
                escape_value(rest).unwrap_or(u32::MAX)
            } else {
                let ch = rest.chars().next().unwrap_or('\0');
                i = i.saturating_add(ch.len_utf8());
                u32::from(ch)
            };
            let first = out.is_empty();
            if !is_identifier_char(c, first) {
                let what = if first { "start" } else { "be part of" };
                // The offset is counted only here, so reading a long identifier stays linear.
                let at = position.saturating_add(text.get(..from).map_or(0, |s| s.chars().count()));
                return Err(PathError::syntax(
                    format!("The character U+{c:04X} can't {what} an identifier"),
                    at,
                ));
            }
            if c > 0xFFFF {
                return Err(later_edition(
                    "a character outside the Basic Multilingual Plane in an identifier",
                ));
            }
            // Not a surrogate, or `is_identifier_char` would have refused it.
            out.push(char::from_u32(c).unwrap_or('\u{FFFD}'));
        }
        Ok(out)
    }

    /// Decodes a string literal as ECMAScript 5.1 §7.8.4 does (`JsonPathReader.kt:740-790`).
    fn string(&mut self, t: usize) -> Result<String, PathError> {
        let (_, text, start) = self.token(t);
        let body = text
            .get(1..text.len().saturating_sub(1))
            .unwrap_or_default();
        let mut out = Utf16Builder::with_capacity(body.len());
        let mut i = 0usize;
        while let Some(rest) = body.get(i..).filter(|r| !r.is_empty()) {
            let ch = rest.chars().next().unwrap_or('\0');
            if ch == '\u{2028}' || ch == '\u{2029}' {
                return Err(later_edition("a raw U+2028 or U+2029 in a string literal"));
            }
            if ch != '\\' {
                out.push(ch);
                i = i.saturating_add(ch.len_utf8());
                continue;
            }
            // The offset is counted only when an error needs it, so reading a long string stays linear.
            let backslash = i;
            let at = || {
                start
                    .saturating_add(1)
                    .saturating_add(body.get(..backslash).map_or(0, |s| s.chars().count()))
            };
            let Some(e) = rest.get(1..).and_then(|r| r.chars().next()) else {
                return Err(PathError::syntax(
                    "An unterminated string literal starts",
                    start,
                ));
            };
            i = i.saturating_add(1).saturating_add(e.len_utf8());
            match e {
                '\'' | '"' | '\\' => out.push(e),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{C}'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'v' => out.push('\u{B}'),
                '0' => {
                    if body.as_bytes().get(i).is_some_and(u8::is_ascii_digit) {
                        return Err(PathError::syntax(
                            "The escape \\0 can't be followed by a digit",
                            at(),
                        ));
                    }
                    out.push('\0');
                }
                'x' => {
                    let v = hex_digits(body, i, 2).ok_or_else(|| {
                        PathError::syntax("The escape \\x needs 2 hex digits", at())
                    })?;
                    out.push_unit(v);
                    i = i.saturating_add(2);
                }
                'u' => {
                    if body.as_bytes().get(i) == Some(&b'{') {
                        return Err(later_edition("a \\u{...} escape in a string literal"));
                    }
                    let v = hex_digits(body, i, 4).ok_or_else(|| {
                        PathError::syntax("The escape \\u needs 4 hex digits", at())
                    })?;
                    out.push_unit(v);
                    i = i.saturating_add(4);
                }
                // A line continuation, "\" CR LF.
                '\r' => {
                    if body.as_bytes().get(i) == Some(&b'\n') {
                        i = i.saturating_add(1);
                    }
                }
                '\n' | '\u{2028}' | '\u{2029}' => {}
                '1'..='9' => {
                    return Err(PathError::syntax(
                        format!("The escape \\{e} isn't allowed"),
                        at(),
                    ))
                }
                // A non-escape character stands for itself.
                _ => out.push(e),
            }
        }
        // As `checkSurrogates`, after the whole literal decodes (`JsonPathReader.kt:789`).
        out.finish().ok_or_else(|| {
            PathError::not_supported("a lone surrogate in an SQL/JSON path string literal")
        })
    }

    /// `<precision>`, `<scale>`, `<time precision>` and `<timestamp precision>` are SQL `<unsigned integer>`s, in the
    /// range the SQL type they name allows (`JsonPathReader.kt:602-611`). The token is read as a `u64`, so a large
    /// one can't wrap into range.
    fn unsigned_integer(&self, t: usize, lo: u8, hi: u8) -> Result<u8, PathError> {
        let (_, text, at) = self.token(t);
        if !text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(PathError::syntax(
                format!("Expected an unsigned integer, not {},", quote(text)),
                at,
            ));
        }
        match text.parse::<u64>().ok().and_then(|n| u8::try_from(n).ok()) {
            Some(n) if (lo..=hi).contains(&n) => Ok(n),
            _ => Err(PathError::syntax(
                format!(
                    "Expected an integer from {lo} to {hi}, not {},",
                    quote(text)
                ),
                at,
            )),
        }
    }

    fn method(&mut self, m: &raw::Method) -> Result<ItemMethod, PathError> {
        Ok(match m {
            raw::Method::NoArgs(m) => *m,
            raw::Method::Datetime => {
                self.unsupported("the .datetime() item method in an SQL/JSON path");
                // A stand-in, so the rest of the path is still checked.
                ItemMethod::Type
            }
            raw::Method::Decimal { precision, scale } => {
                let precision = precision
                    .map(|p| self.unsigned_integer(p, 1, MAX_DECIMAL_PRECISION))
                    .transpose()?;
                let scale = match (scale, precision) {
                    (Some(s), Some(p)) => Some(self.unsigned_integer(*s, 0, p)?),
                    _ => None,
                };
                ItemMethod::Decimal { precision, scale }
            }
            raw::Method::DatetimePrecision { kind, precision } => {
                let precision = precision
                    .map(|p| self.unsigned_integer(p, 0, MAX_FRACTIONAL_SECONDS_PRECISION))
                    .transpose()?;
                ItemMethod::DatetimeWithPrecision {
                    kind: *kind,
                    precision,
                }
            }
        })
    }

    fn predicate(&mut self, p: &raw::Predicate) -> Checked<PathPredicate> {
        let first = self.conjunction(&p.first)?;
        if p.rest.is_empty() {
            return Ok(first);
        }
        self.disjunction_rest(first, &p.rest)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn disjunction_rest(
        &mut self,
        (mut q, mut d): (PathPredicate, usize),
        rest: &[raw::Conjunction],
    ) -> Checked<PathPredicate> {
        for c in rest {
            let (r, rd) = self.conjunction(c)?;
            (q, d) = self.pred(PathPredicate::Or(Box::new(q), Box::new(r)), d.max(rd));
        }
        Ok((q, d))
    }

    fn conjunction(&mut self, c: &raw::Conjunction) -> Checked<PathPredicate> {
        let first = self.negation(&c.first)?;
        if c.rest.is_empty() {
            return Ok(first);
        }
        self.conjunction_rest(first, &c.rest)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn conjunction_rest(
        &mut self,
        (mut q, mut d): (PathPredicate, usize),
        rest: &[raw::Negation],
    ) -> Checked<PathPredicate> {
        for n in rest {
            let (r, rd) = self.negation(n)?;
            (q, d) = self.pred(PathPredicate::And(Box::new(q), Box::new(r)), d.max(rd));
        }
        Ok((q, d))
    }

    fn negation(&mut self, n: &raw::Negation) -> Checked<PathPredicate> {
        match n {
            raw::Negation::Not(dp) => {
                let checked = self.delimited(dp)?;
                Ok(self.wrap(checked, |q| PathPredicate::Not(Box::new(q))))
            }
            raw::Negation::Primary(pp) => self.predicate_primary(pp),
        }
    }

    /// `node` over a checked predicate.
    #[cfg_attr(debug_assertions, inline(never))]
    fn wrap(
        &mut self,
        (q, d): (PathPredicate, usize),
        node: impl FnOnce(PathPredicate) -> PathPredicate,
    ) -> (PathPredicate, usize) {
        self.pred(node(q), d)
    }

    fn delimited(&mut self, dp: &raw::Delimited) -> Checked<PathPredicate> {
        match dp {
            raw::Delimited::Exists(w) => {
                let checked = self.wff(w)?;
                Ok(self.exists(checked))
            }
            raw::Delimited::Parenthesized(p) => self.predicate(p),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn exists(&mut self, (e, d): (PathExpr, usize)) -> (PathPredicate, usize) {
        self.pred(PathPredicate::Exists(e), d)
    }

    fn predicate_primary(&mut self, pp: &raw::PredicatePrimary) -> Checked<PathPredicate> {
        match pp {
            raw::PredicatePrimary::Delimited(dp) => self.delimited(dp),
            raw::PredicatePrimary::Unknown(p) => {
                let checked = self.predicate(p)?;
                Ok(self.wrap(checked, |q| PathPredicate::IsUnknown(Box::new(q))))
            }
            other => self.predicate_over_operands(other),
        }
    }

    /// A predicate over one or two operands: a comparison, `like_regex` or `starts with`.
    #[cfg_attr(debug_assertions, inline(never))]
    fn predicate_over_operands(&mut self, pp: &raw::PredicatePrimary) -> Checked<PathPredicate> {
        match pp {
            raw::PredicatePrimary::Comparison(l, op, r) => {
                let (left, ld) = self.wff(l)?;
                let (right, rd) = self.wff(r)?;
                let node = PathPredicate::Comparison {
                    op: *op,
                    left,
                    right,
                };
                Ok(self.pred(node, ld.max(rd)))
            }
            raw::PredicatePrimary::LikeRegex(w) => {
                self.unsupported("like_regex in an SQL/JSON path");
                // A stand-in, so the rest of the path is still checked.
                let checked = self.wff(w)?;
                Ok(self.exists(checked))
            }
            raw::PredicatePrimary::StartsWith(w, i) => {
                let (whole, d) = self.wff(w)?;
                let initial = if self.token(*i).0 == Tok::String {
                    StartsWithInitial::Text(self.string(*i)?.into_boxed_str())
                } else {
                    StartsWithInitial::Variable(self.variable(*i)?)
                };
                Ok(self.pred(PathPredicate::StartsWith { whole, initial }, d))
            }
            // `predicate_primary` takes these, so this only keeps the match whole.
            raw::PredicatePrimary::Delimited(dp) => self.delimited(dp),
            raw::PredicatePrimary::Unknown(p) => {
                let checked = self.predicate(p)?;
                Ok(self.wrap(checked, |q| PathPredicate::IsUnknown(Box::new(q))))
            }
        }
    }
}

/// The value of `n` hex digits of `s` at byte `from`.
fn hex_digits(s: &str, from: usize, n: usize) -> Option<u16> {
    let digits = s.get(from..from.checked_add(n)?)?;
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(digits, 16).ok()
}

/// The decimal digits of the unsigned integer that the hex digits `hex` write. It works in limbs of 10^18, 15 hex
/// digits at a time, so a literal at the 1,000-character limit takes a few thousand steps.
fn hex_to_decimal(hex: &str) -> String {
    const BASE: u128 = 1_000_000_000_000_000_000; // 10^18
    let hex = hex.trim_start_matches('0');
    // Little-endian limbs of 10^18.
    let mut limbs: Vec<u64> = Vec::new();
    let bytes = hex.as_bytes();
    let head = bytes.len() % 15;
    let chunks = std::iter::once(bytes.get(..head).unwrap_or_default())
        .filter(|c| !c.is_empty())
        .chain(bytes.get(head..).unwrap_or_default().chunks(15));
    for chunk in chunks {
        let shift = u32::try_from(chunk.len().saturating_mul(4)).unwrap_or(60);
        let value = chunk.iter().fold(0u128, |acc, b| {
            let d = char::from(*b).to_digit(16).map_or(0, u128::from);
            (acc << 4) | d
        });
        let mut carry = value;
        for limb in &mut limbs {
            let v = (u128::from(*limb) << shift).saturating_add(carry);
            *limb = u64::try_from(v % BASE).unwrap_or(0);
            carry = v / BASE;
        }
        while carry > 0 {
            limbs.push(u64::try_from(carry % BASE).unwrap_or(0));
            carry /= BASE;
        }
    }
    let mut out = String::new();
    for (i, limb) in limbs.iter().rev().enumerate() {
        if i == 0 {
            out.push_str(&limb.to_string());
        } else {
            out.push_str(&format!("{limb:018}"));
        }
    }
    if out.is_empty() {
        out.push('0');
    }
    out
}

/// A string built from characters and UTF-16 code units, as PLK's `StringBuilder` is. Two `\u` escapes that form a
/// surrogate pair make one character. A lone surrogate is recorded, because a Rust `String` can't hold one.
struct Utf16Builder {
    out: String,
    pending_high: Option<u16>,
    lone: bool,
}

impl Utf16Builder {
    fn with_capacity(n: usize) -> Self {
        Utf16Builder {
            out: String::with_capacity(n),
            pending_high: None,
            lone: false,
        }
    }

    fn push(&mut self, c: char) {
        if self.pending_high.take().is_some() {
            self.lone = true;
        }
        self.out.push(c);
    }

    fn push_unit(&mut self, u: u16) {
        match u {
            0xD800..=0xDBFF => {
                if self.pending_high.replace(u).is_some() {
                    self.lone = true;
                }
            }
            0xDC00..=0xDFFF => match self.pending_high.take() {
                Some(h) => {
                    let c = 0x10000u32
                        .saturating_add((u32::from(h).saturating_sub(0xD800)) << 10)
                        .saturating_add(u32::from(u).saturating_sub(0xDC00));
                    self.out.push(char::from_u32(c).unwrap_or('\u{FFFD}'));
                }
                None => self.lone = true,
            },
            _ => self.push(char::from_u32(u32::from(u)).unwrap_or('\u{FFFD}')),
        }
    }

    /// The string, or `None` if it has a lone surrogate.
    fn finish(self) -> Option<String> {
        if self.lone || self.pending_high.is_some() {
            None
        } else {
            Some(self.out)
        }
    }
}
