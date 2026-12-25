use crate::error::LexError;
use crate::lexer::{backticks_rest, CommentLexer, EmbeddedDocLexer, InternalLexResult, LexResult};
use logos::{Logos, Span};
use partiql_common::syntax::line_offset_tracker::LineOffsetTracker;
use partiql_common::syntax::location::ByteOffset;
use std::borrow::Cow;
use std::fmt;
use std::fmt::Formatter;

/// A lexer from `PartiQL` text strings to [`Token`]s
pub(crate) struct PartiqlLexer<'input, 'tracker> {
    /// Wrap a logos-generated lexer
    lexer: logos::Lexer<'input, Token<'input>>,
    tracker: &'tracker mut LineOffsetTracker,
}

impl<'input, 'tracker> PartiqlLexer<'input, 'tracker> {
    /// Creates a new `PartiQL` lexer over `input` text.
    #[inline]
    pub fn new(input: &'input str, tracker: &'tracker mut LineOffsetTracker) -> Self {
        PartiqlLexer {
            lexer: Token::lexer(input),
            tracker,
        }
    }

    /// Creates an error token at the current lexer location
    #[inline]
    fn err_here(
        &self,
        err_ctor: fn(Cow<'input, str>) -> LexError<'input>,
    ) -> InternalLexResult<'input> {
        let region = self.lexer.slice();
        let Span { start, end } = self.lexer.span();
        Err((start.into(), err_ctor(region.into()), end.into()))
    }

    #[inline(always)]
    pub fn slice(&self) -> &'input str {
        self.lexer.slice()
    }

    /// Wraps a [`Token`] into a [`Token`] at the current position of the lexer.
    #[inline(always)]
    fn wrap(&mut self, token: Token<'input>) -> InternalLexResult<'input> {
        let Span { start, end } = self.lexer.span();
        Ok((start.into(), token, end.into()))
    }

    /// Advances the iterator and returns the next [`Token`] or [`None`] when input is exhausted.
    #[inline]
    pub(crate) fn next_internal(&mut self) -> Option<InternalLexResult<'input>> {
        'next_tok: loop {
            return match self.lexer.next() {
                None => None,
                Some(Ok(token)) => match token {
                    Token::Newline => {
                        self.tracker.record(self.lexer.span().end.into());
                        // Newlines shouldn't generate an externally visible token
                        continue 'next_tok;
                    }

                    Token::EmbeddedDocQuote => self.parse_embedded_doc(),
                    Token::EmptyEmbeddedDocQuote => self.parse_empty_embedded_doc(),

                    Token::CommentBlockStart => self.parse_block_comment(),

                    Token::Int(n) | Token::Real(n) => Some(self.wrap(number_token(n))),

                    _ => Some(self.wrap(token)),
                },
                Some(Err(_)) => Some(self.err_here(LexError::InvalidInput)),
            };
        }
    }

    /// Uses [`CommentLexer`] to parse a block comment
    fn parse_block_comment(&mut self) -> Option<InternalLexResult<'input>> {
        let embed = self.lexer.span();
        let remaining = &self.lexer.source()[embed.start..];
        let mut comment_tracker = LineOffsetTracker::default();
        let mut comment_lexer = CommentLexer::new(remaining, &mut comment_tracker).with_nesting();
        comment_lexer.next().map(|res| match res {
            Ok((s, comment, e)) => {
                let val_len = e - s;
                let val_start = embed.start.into(); // embed end is 1 past the starting '/*'
                let val_end = val_start + val_len;
                self.tracker.append(&comment_tracker, embed.start.into());
                self.lexer.bump(val_len.to_usize() - embed.len());
                Ok((val_start, Token::CommentBlock(comment), val_end))
            }
            Err((s, err, e)) => {
                // TODO: lexing resumes right after this `/*`, so a run of unterminated `/*`s lexes
                // in quadratic time; it should take time linear in the input's length.
                let offset: ByteOffset = embed.start.into();
                Err((s + offset, err, e + offset))
            }
        })
    }

    /// Uses [`EmbeddedDocLexer`] to parse an embedded doc value
    fn parse_embedded_doc(&mut self) -> Option<InternalLexResult<'input>> {
        let embed = self.lexer.span();
        let remaining = &self.lexer.source()[embed.start..];
        let mut doc_tracker = LineOffsetTracker::default();
        let mut doc_lexer = EmbeddedDocLexer::new(remaining, &mut doc_tracker);
        doc_lexer.next().map(|res| match res {
            Ok((s, doc, e)) => {
                let val_len = e - s;
                let val_start = embed.start.into(); // embed end is 1 past the starting '/*'
                let val_end = val_start + val_len;
                self.tracker.append(&doc_tracker, embed.start.into());
                self.lexer.bump(val_len.to_usize() - embed.len());
                Ok((val_start, Token::EmbeddedDoc(doc), val_end))
            }
            Err((s, err, e)) => {
                let offset: ByteOffset = embed.start.into();
                Err((s + offset, err, e + offset))
            }
        })
    }

    #[inline]
    fn parse_empty_embedded_doc(&mut self) -> Option<InternalLexResult<'input>> {
        let embed = self.lexer.span();
        let mid = embed.start + ((embed.end - embed.start) / 2);
        let doc = &self.lexer.source()[mid..mid];
        Some(self.wrap(Token::EmbeddedDoc(doc)))
    }
}

impl<'input> Iterator for PartiqlLexer<'input, '_> {
    type Item = LexResult<'input>;

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        self.next_internal()
            .map(|res| res.map_err(std::convert::Into::into))
    }
}

/// Called after the lexer matches the opening quote (`'`, `"` or `@"`); scans the rest of the
/// token and returns the raw text between the quotes. Inside, a doubled quote is an escaped
/// quote and every other character stands for itself; the first quote not followed by another
/// closes the token. So the token is `'([^']|'')*'` (or its `"` form), matched greedily as a
/// logos regex would; an unterminated one is an error spanning to the end of the input.
///
/// A loop, not a regex: logos compiles a regex loop such as `([^']|'')*` into functions that
/// call each other once per byte, and without tail calls (a debug build) the stack then grows
/// with the token's length (a string literal of some 40,000 characters overflowed a 2 MiB
/// thread stack).
fn quoted_rest<'input>(lex: &mut logos::Lexer<'input, Token<'input>>) -> Option<&'input str> {
    // The callback runs right after the opening, so the slice is exactly it; its last byte is
    // the quote.
    let open = lex.slice().len();
    let quote = lex.slice().as_bytes()[open - 1];
    let rest = lex.remainder().as_bytes();
    let mut i = 0;
    loop {
        // `quote` is ASCII, so it never matches a byte inside a multi-byte character, and every
        // bump below ends on a character boundary.
        let Some(at) = rest[i..].iter().position(|&b| b == quote) else {
            lex.bump(rest.len());
            return None;
        };
        let at = i + at;
        if rest.get(at + 1) == Some(&quote) {
            i = at + 2;
        } else {
            lex.bump(at + 1);
            let slice = lex.slice();
            return Some(&slice[open..slice.len() - 1]);
        }
    }
}

/// Scans the rest of a number literal, of which the lexer has matched the first digit, or a `.`
/// and the first digit after it, and returns the whole literal: the longest match of `[0-9]+`,
/// `[0-9]+\.[0-9]*` or `\.[0-9]+`, with an exponent `[eE][-+]?[0-9]+` if one follows, as a
/// logos regex would match them. [`number_token`] then tells which of the three it is.
///
/// A loop, not a regex, for the reason given at [`quoted_rest`]: `[0-9]+` can be followed by
/// a `.` or an exponent, so logos compiles it into functions that call each other once per
/// digit (a number of some 10,000 digits overflowed a 2 MiB thread stack in a debug build).
///
/// It returns the text, not the [`Token`]: logos lets a callback return the token itself only
/// for a variant without a field (as [`backticks`] does), and `Int`, `Real` and `ExpReal` each
/// carry their text.
fn number_rest<'input>(lex: &mut logos::Lexer<'input, Token<'input>>) -> &'input str {
    let rest = lex.remainder().as_bytes();
    let digits = |from: usize| {
        rest[from..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count()
    };
    let mut end = digits(0);
    if !lex.slice().starts_with('.') && rest.get(end) == Some(&b'.') {
        end += 1 + digits(end + 1);
    }
    if matches!(rest.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(rest.get(end + 1), Some(b'+' | b'-')));
        let exponent = digits(end + 1 + sign);
        if exponent > 0 {
            end += 1 + sign + exponent;
        }
    }
    // Every byte scanned is ASCII, so the bump ends on a character boundary.
    lex.bump(end);
    lex.slice()
}

/// The [`Token`] for a number literal scanned by [`number_rest`]: an `ExpReal` if it has an
/// exponent, else a `Real` if it has a `.`, else an `Int`.
fn number_token(n: &str) -> Token<'_> {
    if n.contains(['e', 'E']) {
        Token::ExpReal(n)
    } else if n.contains('.') {
        Token::Real(n)
    } else {
        Token::Int(n)
    }
}

/// Scans the rest of a run of backticks, of which the lexer has matched the first, and returns
/// [`Token::EmbeddedDocQuote`] for a run of odd length and [`Token::EmptyEmbeddedDocQuote`] for
/// one of even length, as the regexes `` `(``)* `` and `(``)+` would match the run. A loop, not
/// a regex, for the reason given at [`quoted_rest`].
fn backticks<'input>(lex: &mut logos::Lexer<'input, Token<'input>>) -> Token<'input> {
    let more = backticks_rest(lex.remainder());
    lex.bump(more);
    let run = 1 + more;
    if run % 2 == 1 {
        Token::EmbeddedDocQuote
    } else {
        Token::EmptyEmbeddedDocQuote
    }
}

/// Tokens that the lexer can generate.
#[derive(Logos, Debug, Clone, PartialEq, Eq, PartialOrd, Hash)]
// TODO make pub(crate) ?
// Skip whitespace
#[logos(skip r"[ \t\f]+")]
#[non_exhaustive]
pub enum Token<'input> {
    // Skip newlines, but record their position.
    // For line break recommendations,
    //   see https://www.unicode.org/standard/reports/tr13/tr13-5.html
    #[regex(r"([\r]?[\n])|\u{0085}|\u{2028}|\u{2029}")]
    Newline,

    #[regex(r"--[^\n]*", |lex| lex.slice())]
    CommentLine(&'input str),
    #[token("/*")]
    CommentBlockStart,
    CommentBlock(&'input str),

    // Brackets
    #[token("[")]
    OpenSquare,
    #[token("]")]
    CloseSquare,
    #[token("{")]
    OpenCurly,
    #[token("}")]
    CloseCurly,
    #[token("(")]
    OpenParen,
    #[token(")")]
    CloseParen,
    #[token("<<")]
    OpenDblAngle,
    #[token(">>")]
    CloseDblAngle,

    // Symbols
    #[token(",")]
    Comma,
    #[token(";")]
    Semicolon,
    #[token(":")]
    Colon,
    #[token("==")]
    EqualEqual,
    #[token("!=")]
    BangEqual,
    #[token("<>")]
    LessGreater,
    #[token("<=")]
    LessEqual,
    #[token(">=")]
    GreaterEqual,
    #[token("=")]
    Equal,
    #[token("<")]
    LessThan,
    #[token(">")]
    GreaterThan,
    #[token("-")]
    Minus,
    #[token("+")]
    Plus,
    #[token("*")]
    Star,
    #[token("%")]
    Percent,
    #[token("/")]
    Slash,
    #[token("^")]
    Caret,
    #[token(".")]
    Period,
    #[token("||")]
    DblPipe,
    #[token("|")]
    Pipe,
    #[token("&")]
    Ampersand,
    #[token("!")]
    Bang,
    #[token("?")]
    QuestionMark,

    // Graph Symbols
    #[token("|+|")]
    PipePlusPipe,
    #[token("<-")]
    LeftArrow,
    #[token("~")]
    Tilde,
    #[token("->")]
    RightArrow,
    #[token("<~")]
    LeftArrowTilde,
    #[token("~>")]
    TildeRightArrow,
    #[token("<-[")]
    LeftArrowBracket,
    #[token("]-")]
    RightBracketMinus,
    #[token("~[")]
    TildeLeftBracket,
    #[token("]~")]
    RightBracketTilde,
    #[token("-[")]
    MinusLeftBracket,
    #[token("]->")]
    BracketRightArrow,
    #[token("<~[")]
    LeftArrowTildeBracket,
    #[token("]~>")]
    BracketTildeRightArrow,
    #[token("<->")]
    LeftMinusRight,
    #[token("<-/")]
    LeftArrowSlash,
    #[token("/-")]
    RightSlashMinus,
    #[token("~/")]
    TildeLeftSlash,
    #[token("/~")]
    RightSlashTilde,
    #[token("-/")]
    MinusLeftSlash,
    #[token("/->")]
    SlashRightArrow,
    #[token("<~/")]
    LeftArrowTildeSlash,
    #[token("/~>")]
    SlashTildeRightArrow,

    // unquoted identifiers
    #[regex("[a-zA-Z_$][a-zA-Z0-9_$]*", |lex| lex.slice())]
    UnquotedIdent(&'input str),

    // quoted identifiers (quoted with double quotes)
    // As in SQL, a `""` inside the quotes is an escaped `"` and every other character, a
    // backslash included, stands for itself. The
    // token keeps the raw text between the outer quotes; the parser unescapes it.
    // see quoted_rest
    #[token("\"", quoted_rest)]
    QuotedIdent(&'input str),

    // unquoted @identifiers
    #[regex("@[a-zA-Z_$][a-zA-Z0-9_$]*", |lex| &lex.slice()[1..])]
    UnquotedAtIdentifier(&'input str),

    // quoted @identifiers (quoted with double quotes)
    // see quoted_rest
    #[token("@\"", quoted_rest)]
    QuotedAtIdentifier(&'input str),

    // Number literals: `Int` is `[0-9]+`, `Real` is `[0-9]+\.[0-9]*` or `\.[0-9]+`, and
    // `ExpReal` is either form of `Real`, or an `Int`, followed by `[eE][-+]?[0-9]+`. The lexer
    // matches only a number's first digit (or `.` and first digit), `number_rest` scans the
    // rest, and `PartiqlLexer` then names the token by its text (`number_token`); a callback
    // cannot pick the variant itself, because these variants carry a field. So the raw logos
    // lexer (`Token::lexer`) yields `Int` or `Real` for every number, an exponent form included;
    // use `PartiqlLexer`, not `Token::lexer`, to lex numbers.
    #[regex("[0-9]", number_rest)]
    Int(&'input str),

    ExpReal(&'input str),

    #[regex("\\.[0-9]", number_rest)]
    Real(&'input str),

    // strings are single-quoted in SQL/PartiQL; `''` is an escaped `'` and every other
    // character, a backslash included, stands for itself (as in SQL)
    // see quoted_rest
    #[token("'", quoted_rest)]
    String(&'input str),

    // An embed open/close tag is a (greedily-captured) odd-number of backticks
    // (`` `(``)* ``, scanned by `backticks`)
    #[token("`", backticks)]
    EmbeddedDocQuote,
    // An empty embedded doc is a (greedily-captured) even-number of backticks
    // (`(``)+`, scanned by `backticks`)
    EmptyEmbeddedDocQuote,
    EmbeddedDoc(&'input str),

    // Keywords
    #[regex("(?i:All)")]
    All,
    #[regex("(?i:Asc)")]
    Asc,
    #[regex("(?i:And)")]
    And,
    #[regex("(?i:Any)", |lex| lex.slice())]
    Any(&'input str),
    #[regex("(?i:As)")]
    As,
    #[regex("(?i:At)")]
    At,
    #[regex("(?i:Between)")]
    Between,
    #[regex("(?i:By)")]
    By,
    #[regex("(?i:Case)")]
    Case,
    #[regex("(?i:Columns)")]
    Columns,
    #[regex("(?i:Create)")]
    Create,
    #[regex("(?i:Cross)")]
    Cross,
    #[regex("(?i:Cycle)")]
    Cycle,
    #[regex("(?i:Date)")]
    Date,
    #[regex("(?i:Desc)")]
    Desc,
    #[regex("(?i:Distinct)")]
    Distinct,
    #[regex("(?i:Element)")]
    Element,
    #[regex("(?i:Else)")]
    Else,
    #[regex("(?i:End)")]
    End,
    #[regex("(?i:Escape)")]
    Escape,
    #[regex("(?i:Except)")]
    Except,
    #[regex("(?i:Exclude)")]
    Exclude,
    #[regex("(?i:Export)")]
    Export,
    #[regex("(?i:False)")]
    False,
    #[regex("(?i:First)")]
    First,
    #[regex("(?i:For)")]
    For,
    #[regex("(?i:Full)")]
    Full,
    #[regex("(?i:From)")]
    From,
    #[regex("(?i:Group)")]
    Group,
    #[regex("(?i:Groups)")]
    Groups,
    #[regex("(?i:Having)")]
    Having,
    #[regex("(?i:In)")]
    In,
    #[regex("(?i:Inner)")]
    Inner,
    #[regex("(?i:Insert)")]
    Insert,
    #[regex("(?i:Into)")]
    Into,
    #[regex("(?i:Is)")]
    Is,
    #[regex("(?i:Intersect)")]
    Intersect,
    #[regex("(?i:Join)")]
    Join,
    #[regex("(?i:Keep)")]
    Keep,
    #[regex("(?i:Last)")]
    Last,
    #[regex("(?i:Lateral)")]
    Lateral,
    #[regex("(?i:Left)")]
    Left,
    #[regex("(?i:Like)")]
    Like,
    #[regex("(?i:Map)")]
    Map,
    #[regex("(?i:Limit)")]
    Limit,
    #[regex("(?i:Match)")]
    Match,
    #[regex("(?i:Missing)")]
    Missing,
    #[regex("(?i:Natural)")]
    Natural,
    #[regex("(?i:No)")]
    No,
    #[regex("(?i:Not)")]
    Not,
    #[regex("(?i:Null)")]
    Null,
    #[regex("(?i:Nulls)")]
    Nulls,
    #[regex("(?i:Offset)")]
    Offset,
    #[regex("(?i:On)")]
    On,
    #[regex("(?i:One)")]
    One,
    #[regex("(?i:Or)")]
    Or,
    #[regex("(?i:Order)")]
    Order,
    #[regex("(?i:Outer)")]
    Outer,
    #[regex("(?i:Path)")]
    Path,
    #[regex("(?i:Partial)")]
    Partial,
    #[regex("(?i:Per)")]
    Per,
    #[regex("(?i:Pivot)")]
    Pivot,
    #[regex("(?i:Preserve)")]
    Preserve,
    #[regex("(?i:Recursive)")]
    Recursive,
    #[regex("(?i:REPEATABLE)")]
    Repeatable,
    #[regex("(?i:Right)")]
    Right,
    #[regex("(?i:Row)")]
    Row,
    #[regex("(?i:Select)")]
    Select,
    #[regex("(?i:Search)")]
    Search,
    #[regex("(?i:Table)")]
    Table,
    #[regex("(?i:Time)")]
    Time,
    #[regex("(?i:Timestamp)")]
    Timestamp,
    #[regex("(?i:Simple)", |lex| lex.slice())]
    Simple(&'input str),
    #[regex("(?i:Then)")]
    Then,
    // `OVER` and `PARTITION` are non-reserved: they may still name variables
    #[regex("(?i:Over)", |lex| lex.slice())]
    Over(&'input str),
    #[regex("(?i:Partition)", |lex| lex.slice())]
    Partition(&'input str),
    // `IGNORE NULLS` and `RESPECT NULLS`, a window function's null treatment. `IGNORE` and
    // `RESPECT` lex as identifiers; [`crate::lexer::KeywordJoinLexer`] joins one with a
    // following `NULLS` into these tokens.
    IgnoreNulls,
    RespectNulls,
    // `IS LABELED` and `IS NOT LABELED`, the labeled predicate (SQL/PGQ §8.3). `LABELED` is not
    // reserved; [`crate::lexer::KeywordJoinLexer`] joins it with the `IS` (and `NOT`) before
    // it, so that `x IS LABELED A` is not read as `x IS LABELED` with the alias `A`.
    IsLabeled,
    IsNotLabeled,
    // `IS [NOT] DIRECTED`, `IS [NOT] SOURCE OF` and `IS [NOT] DESTINATION OF`, the directed and
    // source/destination predicates (SQL/PGQ §8.2, §8.4), joined as `IS LABELED` is.
    IsDirected,
    IsNotDirected,
    IsSourceOf,
    IsNotSourceOf,
    IsDestinationOf,
    IsNotDestinationOf,
    // The words of `CREATE PROPERTY GRAPH` and `DROP PROPERTY GRAPH` (SQL/PGQ §11.19, §11.27)
    // that are not otherwise keywords. They lex as identifiers, so they still name tables,
    // aliases and attributes; [`crate::lexer::KeywordJoinLexer`] turns one into its token only
    // in its keyword position inside those two statements.
    Drop,
    Key,
    References,
    Source,
    Restrict,
    Cascade,
    Default,
    Are,
    // The words of `DROP TABLE IF EXISTS`, in the same way.
    If,
    Exists,
    // The words of `DELETE FROM` and `UPDATE ... SET` (SQL:2023 §14.9, §14.14). They lex as
    // identifiers too, and [`crate::lexer::KeywordJoinLexer`] turns them into tokens only in those
    // statements.
    Delete,
    Update,
    Set,
    // The words of `JSON(text [FORMAT JSON] [WITH | WITHOUT UNIQUE [KEYS]])` (SQL:2023 §6.40).
    // `json`, `format`, `unique` and `keys` lex as identifiers, so they still name variables,
    // tables and aliases; [`crate::lexer::KeywordJoinLexer`] joins them into these tokens only
    // where the operator needs them. `JsonParen` is an unquoted `json` and the `(` after it,
    // and holds the word as written.
    JsonParen(&'input str),
    FormatJson,
    WithUniqueKeys,
    WithoutUniqueKeys,
    // The words of `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` (SQL:2023 §6.28, §6.35 and §8.23).
    // They lex as identifiers too, and [`crate::lexer::KeywordJoinLexer`] joins them only inside
    // the operators. `JsonValueParen`, `JsonQueryParen` and `JsonExistsParen` are the name and the
    // `(` after it, and hold the name as written. `JsonPath` is the `,` and the string literal
    // path after the input, and holds the literal's text as `String` does. `OnEmpty` and `OnError`
    // are `ON EMPTY` and `ON ERROR`; the wrapper and quotes tokens are each a whole clause.
    JsonValueParen(&'input str),
    JsonQueryParen(&'input str),
    JsonExistsParen(&'input str),
    JsonPath(&'input str),
    Passing,
    Returning,
    JsonError,
    JsonEmptyArray,
    JsonEmptyObject,
    JsonUnknown,
    OnEmpty,
    OnError,
    WithoutWrapper,
    WithConditionalWrapper,
    WithUnconditionalWrapper,
    KeepQuotes,
    OmitQuotes,
    // `INTERVAL` is reserved: `INTERVAL -'1' DAY` must not read as a
    // subtraction from a variable named `interval`
    #[regex("(?i:Interval)")]
    Interval,
    // `TO` is non-reserved: it may still name a variable
    #[regex("(?i:To)", |lex| lex.slice())]
    To(&'input str),
    // `OVERLAPS` is non-reserved: it may still name a variable
    #[regex("(?i:Overlaps)", |lex| lex.slice())]
    Overlaps(&'input str),
    #[regex("(?i:True)")]
    True,
    #[regex("(?i:Union)")]
    Union,
    #[regex("(?i:Unpivot)")]
    Unpivot,
    #[regex("(?i:Using)")]
    Using,
    #[regex("(?i:Value)")]
    Value,
    #[regex("(?i:Values)")]
    Values,
    #[regex("(?i:When)")]
    When,
    #[regex("(?i:Where)")]
    Where,
    #[regex("(?i:With)")]
    With,
    #[regex("(?i:Without)")]
    Without,
    #[regex("(?i:Zone)")]
    Zone,

    // Graph Keywords; reserved
    #[regex("(?i:ALL_DIFFERENT)")]
    AllDifferent,
    #[regex("(?i:BINDING_COUNT)")]
    BindingCount,
    #[regex("(?i:ELEMENT_ID)")]
    ElementId,
    #[regex("(?i:ELEMENT_NUMBER)")]
    ElementNumber,
    #[regex("(?i:GRAPH)")]
    Graph,
    #[regex("(?i:GRAPH_TABLE)")]
    GraphTable,
    #[regex("(?i:MATCHNUM)")]
    MatchNum,
    #[regex("(?i:PATH_LENGTH)")]
    PathLength,
    #[regex("(?i:PATH_NAME)")]
    PathName,
    #[regex("(?i:PROPERTY_EXISTS)")]
    PropertyExists,
    #[regex("(?i:SAME)")]
    Same,

    // Graph Keywords; non-reserved
    // Note: non-reserved keywords carry their input text for usage as variable references, etc.
    #[regex("(?i:ACYCLIC)", |lex| lex.slice())]
    Acyclic(&'input str),
    #[regex("(?i:BINDINGS)", |lex| lex.slice())]
    Bindings(&'input str),
    #[regex("(?i:BOUND)", |lex| lex.slice())]
    Bound(&'input str),
    #[regex("(?i:DESTINATION)", |lex| lex.slice())]
    Destination(&'input str),
    #[regex("(?i:DIFFERENT)", |lex| lex.slice())]
    Different(&'input str),
    #[regex("(?i:DIRECTED)", |lex| lex.slice())]
    Directed(&'input str),
    #[regex("(?i:EDGE)", |lex| lex.slice())]
    Edge(&'input str),
    #[regex("(?i:EDGES)", |lex| lex.slice())]
    Edges(&'input str),
    #[regex("(?i:ELEMENTS)", |lex| lex.slice())]
    Elements(&'input str),
    #[regex("(?i:LABEL)", |lex| lex.slice())]
    Label(&'input str),
    #[regex("(?i:LABELED)", |lex| lex.slice())]
    Labeled(&'input str),
    #[regex("(?i:NODE)", |lex| lex.slice())]
    Node(&'input str),
    #[regex("(?i:PATHS)", |lex| lex.slice())]
    Paths(&'input str),
    #[regex("(?i:PROPERTIES)", |lex| lex.slice())]
    Properties(&'input str),
    #[regex("(?i:PROPERTY)", |lex| lex.slice())]
    Property(&'input str),
    #[regex("(?i:PROPERTY_GRAPH_CATALOG)", |lex| lex.slice())]
    PropertyGraphCatalog(&'input str),
    #[regex("(?i:PROPERTY_GRAPH_NAME)", |lex| lex.slice())]
    PropertyGraphName(&'input str),
    #[regex("(?i:PROPERTY_GRAPH_SCHEMA)", |lex| lex.slice())]
    PropertyGraphSchema(&'input str),
    #[regex("(?i:RELATIONSHIP)", |lex| lex.slice())]
    Relationship(&'input str),
    #[regex("(?i:RELATIONSHIPS)", |lex| lex.slice())]
    Relationships(&'input str),
    #[regex("(?i:SHORTEST)", |lex| lex.slice())]
    Shortest(&'input str),
    #[regex("(?i:SINGLETONS)", |lex| lex.slice())]
    Singletons(&'input str),
    #[regex("(?i:STEP)", |lex| lex.slice())]
    Step(&'input str),
    #[regex("(?i:TABLES)", |lex| lex.slice())]
    Tables(&'input str),
    #[regex("(?i:TRAIL)", |lex| lex.slice())]
    Trail(&'input str),
    #[regex("(?i:VERTEX)", |lex| lex.slice())]
    Vertex(&'input str),
    #[regex("(?i:WALK)", |lex| lex.slice())]
    Walk(&'input str),
}

impl Token<'_> {
    #[inline]
    pub fn is_var_non_reserved(&self) -> bool {
        matches!(
            self,
            Token::Any(_)
                | Token::Simple(_)
                | Token::To(_)
                | Token::Overlaps(_)
                | Token::Over(_)
                | Token::Partition(_)
        ) || self.is_graph_non_reserved()
    }

    #[inline]
    pub fn is_fn_non_reserved(&self) -> bool {
        // `TO`, `OVERLAPS`, `OVER` and `PARTITION` are left out: they name no special form
        matches!(self, Token::Any(_) | Token::Simple(_)) || self.is_graph_non_reserved()
    }

    #[inline]
    pub fn is_graph_reserved(&self) -> bool {
        matches!(
            self,
            Token::AllDifferent
                | Token::BindingCount
                | Token::ElementId
                | Token::ElementNumber
                | Token::Graph
                | Token::GraphTable
                | Token::MatchNum
                | Token::PathLength
                | Token::PathName
                | Token::PropertyExists
                | Token::Same
        )
    }

    #[inline]
    pub fn is_graph_non_reserved(&self) -> bool {
        matches!(
            self,
            Token::Acyclic(_)
                | Token::Bindings(_)
                | Token::Bound(_)
                | Token::Destination(_)
                | Token::Different(_)
                | Token::Directed(_)
                | Token::Edge(_)
                | Token::Edges(_)
                | Token::Elements(_)
                | Token::Label(_)
                | Token::Labeled(_)
                | Token::Node(_)
                | Token::Paths(_)
                | Token::Properties(_)
                | Token::Property(_)
                | Token::PropertyGraphCatalog(_)
                | Token::PropertyGraphName(_)
                | Token::PropertyGraphSchema(_)
                | Token::Relationship(_)
                | Token::Relationships(_)
                | Token::Shortest(_)
                | Token::Singletons(_)
                | Token::Step(_)
                | Token::Tables(_)
                | Token::Trail(_)
                | Token::Vertex(_)
                | Token::Walk(_)
        )
    }

    pub fn is_keyword(&self) -> bool {
        matches!(
            self,
            Token::Acyclic(_)
                | Token::All
                | Token::Asc
                | Token::And
                | Token::Any(_)
                | Token::As
                | Token::At
                | Token::Between
                | Token::By
                | Token::Case
                | Token::Create
                | Token::Cross
                | Token::Cycle
                | Token::Date
                | Token::Desc
                | Token::Distinct
                | Token::Element
                | Token::Escape
                | Token::Except
                | Token::First
                | Token::For
                | Token::Full
                | Token::From
                | Token::Group
                | Token::Groups
                | Token::Having
                | Token::In
                | Token::Inner
                | Token::Insert
                | Token::Into
                | Token::Is
                | Token::Intersect
                | Token::Join
                | Token::Keep
                | Token::Last
                | Token::Lateral
                | Token::Left
                | Token::Like
                | Token::Limit
                | Token::Map
                | Token::Match
                | Token::Missing
                | Token::Natural
                | Token::Not
                | Token::Null
                | Token::Offset
                | Token::On
                | Token::Or
                | Token::Order
                | Token::Outer
                | Token::Path
                | Token::Partial
                | Token::Pivot
                | Token::Preserve
                | Token::Right
                | Token::Recursive
                | Token::Repeatable
                | Token::Search
                | Token::Select
                | Token::Table
                | Token::Time
                | Token::Timestamp
                | Token::Simple(_)
                | Token::Shortest(_)
                | Token::Then
                | Token::Trail(_)
                | Token::Union
                | Token::Unpivot
                | Token::Using
                | Token::Value
                | Token::Values
                | Token::Where
                | Token::With
        ) || self.is_graph_reserved()
            || self.is_graph_non_reserved()
    }
}

impl fmt::Display for Token<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Token::Newline => write!(f, "\\n"),
            Token::CommentLine(_) => write!(f, "--"),
            Token::CommentBlockStart => write!(f, "/*"),
            Token::CommentBlock(_) => write!(f, "/**/"),
            Token::OpenSquare => write!(f, "["),
            Token::CloseSquare => write!(f, "]"),
            Token::OpenCurly => write!(f, "{{"),
            Token::CloseCurly => write!(f, "}}"),
            Token::OpenParen => write!(f, "("),
            Token::CloseParen => write!(f, ")"),
            Token::OpenDblAngle => write!(f, "<<"),
            Token::CloseDblAngle => write!(f, ">>"),
            Token::Comma => write!(f, ","),
            Token::Semicolon => write!(f, ";"),
            Token::Colon => write!(f, ":"),
            Token::EqualEqual => write!(f, "=="),
            Token::BangEqual => write!(f, "!="),
            Token::LessGreater => write!(f, "<>"),
            Token::LessEqual => write!(f, "<="),
            Token::GreaterEqual => write!(f, ">="),
            Token::Equal => write!(f, "="),
            Token::LessThan => write!(f, "<"),
            Token::GreaterThan => write!(f, ">"),
            Token::Minus => write!(f, "-"),
            Token::Plus => write!(f, "+"),
            Token::Star => write!(f, "*"),
            Token::Percent => write!(f, "%"),
            Token::Slash => write!(f, "/"),
            Token::Caret => write!(f, "^"),
            Token::Period => write!(f, "."),
            Token::DblPipe => write!(f, "||"),
            Token::Pipe => write!(f, "|"),
            Token::Ampersand => write!(f, "&"),
            Token::Bang => write!(f, "!"),
            Token::QuestionMark => write!(f, "?"),
            // graph symbols
            Token::PipePlusPipe => write!(f, "|+|"),
            Token::LeftArrow => write!(f, "<-"),
            Token::Tilde => write!(f, "~"),
            Token::RightArrow => write!(f, "->"),
            Token::LeftArrowTilde => write!(f, "<~"),
            Token::TildeRightArrow => write!(f, "~>"),
            Token::LeftArrowBracket => write!(f, "<-["),
            Token::RightBracketMinus => write!(f, "]-"),
            Token::TildeLeftBracket => write!(f, "~["),
            Token::RightBracketTilde => write!(f, "]~"),
            Token::MinusLeftBracket => write!(f, "-["),
            Token::BracketRightArrow => write!(f, "]->"),
            Token::LeftArrowTildeBracket => write!(f, "<~["),
            Token::BracketTildeRightArrow => write!(f, "]~>"),
            Token::LeftMinusRight => write!(f, "<->"),
            Token::LeftArrowSlash => write!(f, "<-/"),
            Token::RightSlashMinus => write!(f, "/-"),
            Token::TildeLeftSlash => write!(f, "~/"),
            Token::RightSlashTilde => write!(f, "/~"),
            Token::MinusLeftSlash => write!(f, "-/"),
            Token::SlashRightArrow => write!(f, "/->"),
            Token::LeftArrowTildeSlash => write!(f, "<~/"),
            Token::SlashTildeRightArrow => write!(f, "/~>"),

            // other
            Token::UnquotedIdent(id) => write!(f, "<{id}:UNQUOTED_IDENT>"),
            Token::QuotedIdent(id) => write!(f, "<{id}:QUOTED_IDENT>"),
            Token::UnquotedAtIdentifier(id) => write!(f, "<{id}:UNQUOTED_ATIDENT>"),
            Token::QuotedAtIdentifier(id) => write!(f, "<{id}:QUOTED_ATIDENT>"),
            Token::Int(txt) => write!(f, "<{txt}:INT>"),
            Token::ExpReal(txt) => write!(f, "<{txt}:REAL>"),
            Token::Real(txt) => write!(f, "<{txt}:REAL>"),
            Token::String(txt) => write!(f, "<{txt}:STRING>"),
            Token::EmbeddedDocQuote => write!(f, "<DOC>"),
            Token::EmbeddedDoc(txt) => write!(f, "<```{txt}```:DOC>"),
            Token::IgnoreNulls => write!(f, "IGNORE NULLS"),
            Token::RespectNulls => write!(f, "RESPECT NULLS"),
            Token::IsLabeled => write!(f, "IS LABELED"),
            Token::IsNotLabeled => write!(f, "IS NOT LABELED"),
            Token::IsDirected => write!(f, "IS DIRECTED"),
            Token::IsNotDirected => write!(f, "IS NOT DIRECTED"),
            Token::IsSourceOf => write!(f, "IS SOURCE OF"),
            Token::IsNotSourceOf => write!(f, "IS NOT SOURCE OF"),
            Token::IsDestinationOf => write!(f, "IS DESTINATION OF"),
            Token::IsNotDestinationOf => write!(f, "IS NOT DESTINATION OF"),
            Token::JsonParen(_) => write!(f, "JSON("),
            Token::FormatJson => write!(f, "FORMAT JSON"),
            Token::WithUniqueKeys => write!(f, "WITH UNIQUE KEYS"),
            Token::WithoutUniqueKeys => write!(f, "WITHOUT UNIQUE KEYS"),
            Token::JsonValueParen(_) => write!(f, "JSON_VALUE("),
            Token::JsonQueryParen(_) => write!(f, "JSON_QUERY("),
            Token::JsonExistsParen(_) => write!(f, "JSON_EXISTS("),
            Token::JsonPath(txt) => write!(f, ", <{txt}:STRING>"),
            Token::Passing => write!(f, "PASSING"),
            Token::Returning => write!(f, "RETURNING"),
            Token::JsonError => write!(f, "ERROR"),
            Token::JsonEmptyArray => write!(f, "EMPTY ARRAY"),
            Token::JsonEmptyObject => write!(f, "EMPTY OBJECT"),
            Token::JsonUnknown => write!(f, "UNKNOWN"),
            Token::OnEmpty => write!(f, "ON EMPTY"),
            Token::OnError => write!(f, "ON ERROR"),
            Token::WithoutWrapper => write!(f, "WITHOUT WRAPPER"),
            Token::WithConditionalWrapper => write!(f, "WITH CONDITIONAL WRAPPER"),
            Token::WithUnconditionalWrapper => write!(f, "WITH UNCONDITIONAL WRAPPER"),
            Token::KeepQuotes => write!(f, "KEEP QUOTES"),
            Token::OmitQuotes => write!(f, "OMIT QUOTES"),
            Token::EmptyEmbeddedDocQuote => write!(f, "<``:DOC>"),
            // keywords
            _ => {
                write!(f, "{}", format!("{self:?}").to_uppercase())
            }
        }
    }
}
