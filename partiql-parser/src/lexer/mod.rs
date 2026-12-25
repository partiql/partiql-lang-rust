use partiql_common::syntax::location::{ByteOffset, BytePosition, ToLocated};

use crate::error::{LexError, ParseError};

mod comment;
mod embedded_doc;
mod partiql;

pub use comment::*;
pub use embedded_doc::*;
pub use partiql::*;

/// A 3-tuple of (start, `Tok`, end) denoting a token and its start and end offsets.
pub type Spanned<Tok, Loc> = (Loc, Tok, Loc);
/// A [`Result`] of a [`Spanned`] token.
pub(crate) type SpannedResult<Tok, Loc, Broke> = Result<Spanned<Tok, Loc>, Spanned<Broke, Loc>>;

pub(crate) type InternalLexResult<'input> =
    SpannedResult<Token<'input>, ByteOffset, LexError<'input>>;
pub(crate) type LexResult<'input> =
    Result<Spanned<Token<'input>, ByteOffset>, ParseError<'input, BytePosition>>;

impl<'input> From<Spanned<LexError<'input>, ByteOffset>> for ParseError<'input, BytePosition> {
    fn from(res: Spanned<LexError<'input>, ByteOffset>) -> Self {
        let (start, cause, end) = res;
        ParseError::LexicalError(
            cause.to_located(BytePosition::from(start)..BytePosition::from(end)),
        )
    }
}

/// A lexer that wraps another lexer and skips comments.
pub(crate) struct CommentSkippingLexer<'input, L>
where
    L: Iterator<Item = LexResult<'input>>,
{
    lexer: L,
}

impl<'input, L> CommentSkippingLexer<'input, L>
where
    L: Iterator<Item = LexResult<'input>>,
{
    /// Creates a new `CommentSkippingLexer` wrapping `lexer`
    #[inline]
    pub fn new(lexer: L) -> Self {
        Self { lexer }
    }
}

impl<'input, L> Iterator for CommentSkippingLexer<'input, L>
where
    L: Iterator<Item = LexResult<'input>>,
{
    type Item = LexResult<'input>;

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        'next_tok: loop {
            let next = self.lexer.next();
            if matches!(
                next,
                Some(Ok((_, Token::CommentBlock(_) | Token::CommentLine(_), _)))
            ) {
                continue 'next_tok;
            }
            return next;
        }
    }
}

/// A lexer that wraps another lexer (after comments are skipped) and joins `IGNORE NULLS` and
/// `RESPECT NULLS`, a window function's null treatment, into one token each, and `IS LABELED`
/// and `IS NOT LABELED`, the graph labeled predicate, into one token each.
///
/// `IGNORE` and `RESPECT` are not reserved, so they lex as identifiers and
/// still name aliases and tables; joining them with `NULLS` here lets the grammar tell a null
/// treatment from an alias without more look-ahead. `ORDER BY ignore NULLS FIRST` sorts by a
/// column named `ignore`, so a `NULLS` followed by `FIRST` or `LAST` is not joined.
///
/// `LABELED` is not reserved either. Without the join, `SELECT x IS LABELED A FROM t` would
/// parse two ways: as a label test, or as `x IS LABELED` with the alias `A`. For the same
/// reason it joins `IS [NOT] DIRECTED`, `IS [NOT] SOURCE OF` and `IS [NOT] DESTINATION OF`;
/// `SOURCE` and `OF` are not keywords, so they join only when unquoted.
///
/// In a statement that starts with `CREATE PROPERTY GRAPH` or `DROP PROPERTY GRAPH` (SQL/PGQ
/// §11.19, §11.27), it also turns the words `DROP`, `KEY`, `REFERENCES`, `SOURCE`, `RESTRICT`,
/// `CASCADE`, `DEFAULT` and `ARE` into keyword tokens, each only in its keyword position, so
/// none of them is reserved and `SELECT x AS key` or `INSERT INTO source ...` still parse.
/// Only unquoted words join, only at the level of the element table lists (or of the statement,
/// for `DROP`), never inside a subquery or a property expression. A word is a name after `(`,
/// `,`, `AS`, `LABEL`, `REFERENCES`, `SOURCE` or `DESTINATION`. Elsewhere:
/// - `DROP` joins as the first word, before `PROPERTY GRAPH`;
/// - `KEY` joins before `(`; after `SOURCE` or `DESTINATION` only when `REFERENCES` follows the
///   column list, since `SOURCE key (id)` names a vertex table alias `key`;
/// - `REFERENCES` joins after the `)` of a key column list;
/// - `SOURCE` joins after an element table's name, alias or key;
/// - `DEFAULT` joins before `LABEL`, and `ARE` between `PROPERTIES` and `ALL`;
/// - `RESTRICT` and `CASCADE` join after the graph name of a `DROP`.
///
/// `DROP` joins as the first word of a statement before `TABLE` too, and `RESTRICT` and `CASCADE`
/// after the table's name. `IF` joins there after `TABLE` and before `EXISTS`, which then joins too, so
/// `DROP TABLE if` names a table. `DELETE` joins as the first word of a statement before `FROM`, and
/// `UPDATE` before a name. The first `SET` of an `UPDATE` that is not where the table's name or an
/// alias after `AS` goes joins.
///
/// For `JSON(text [FORMAT JSON] [WITH | WITHOUT UNIQUE [KEYS]])` (SQL:2023 §6.40) it joins an
/// unquoted `json` and the `(` after it into [`Token::JsonParen`], so `json`, `format`,
/// `unique` and `keys` stay names everywhere else. Directly inside that `(`, it joins
/// `FORMAT JSON` before `WITH`, `WITHOUT` or `)`, and `WITH | WITHOUT UNIQUE [KEYS]` before
/// `)`. Outside the operator nothing changes: `WITH unique AS (...)` is still a CTE. A `json (`
/// is not joined where a name and a column list or a parenthesized query follow it: after
/// `INSERT INTO`, before a CTE's column list, and in property graph DDL outside property
/// expressions. The lexer can't tell a `JSON(` that the grammar reads as a call, so
/// `JSON(SELECT format json)` joins `FORMAT JSON` and is a syntax error; write
/// `JSON(SELECT format AS json)`.
///
/// For `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` (SQL:2023 §6.28, §6.35 and §8.23) it joins an
/// unquoted name and the `(` after it into [`Token::JsonValueParen`], [`Token::JsonQueryParen`]
/// or [`Token::JsonExistsParen`], where `JSON(` may join. Directly inside that `(`, a `,` and a
/// string literal join into [`Token::JsonPath`] when `)` or a clause follows the literal, so
/// any other second argument leaves an ordinary call, as in PLK. After the path, it joins each
/// clause word where the clause may start:
/// - `PASSING` directly after the path;
/// - `RETURNING`, `DEFAULT`, `FORMAT JSON`, and the behaviors `ERROR`, `EMPTY ARRAY`,
///   `EMPTY OBJECT` and `UNKNOWN` before `ON`, only after a token that ends an operand or a
///   clause, so `DEFAULT error ON EMPTY` and `PASSING returning AS v` keep the names;
/// - `ON EMPTY` and `ON ERROR`;
/// - `WITH | WITHOUT ... WRAPPER` and `KEEP | OMIT QUOTES [ON SCALAR STRING]`, each a whole
///   clause.
///
/// Before the path, `FORMAT JSON` joins after an operand, as it does after a `PASSING` value.
pub(crate) struct KeywordJoinLexer<'input, L>
where
    L: Iterator<Item = LexResult<'input>>,
{
    lexer: L,
    buffered: std::collections::VecDeque<LexResult<'input>>,
    ddl: DdlContext,
    json: JsonContext,
}

/// Where the lexer is relative to the `JSON(...)` operators it has joined.
#[derive(Debug, Default)]
struct JsonContext {
    /// The bracket depth: each `(`, `[`, `{` and `<<`, and each joined operator `(`. A comma or a
    /// clause word joins only directly inside an operator, not inside a constructor.
    depth: usize,
    /// The number of open `<<`, so that the `>>` of a nested MAP type doesn't close one.
    bags: usize,
    /// The number of open map type angles, `MAP <`. A comma inside one is not the operator's.
    map_angles: usize,
    /// Whether the last token was `MAP`.
    after_map: bool,
    /// The depth just inside each open operator, innermost last, with its kind.
    open: Vec<(usize, JsonFrame)>,
    /// Whether the last token was `INTO`, so a table name comes next.
    after_into: bool,
    /// Whether the last token ends an operand or a clause, so a clause of a query operator may
    /// start next.
    after_operand: bool,
    /// Whether the last token was [`Token::JsonPath`].
    after_path: bool,
}

/// The kind of an open `JSON(...)` operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonFrame {
    /// `JSON(`.
    Parse,
    /// `JSON_VALUE(`, `JSON_QUERY(` or `JSON_EXISTS(`; `clauses` once its path is read.
    Query { clauses: bool },
    /// A `JSON_VALUE(`, `JSON_QUERY(` or `JSON_EXISTS(` whose first `,` did not join with a path: an
    /// ordinary call, where nothing more joins.
    Call,
}

impl JsonContext {
    /// Records `tok`, the token just returned.
    fn observe(&mut self, tok: &Token<'_>) {
        let after_map = self.after_map;
        self.after_map = matches!(tok, Token::Map);
        self.after_into = matches!(tok, Token::Into);
        self.after_path = matches!(tok, Token::JsonPath(_));
        self.after_operand = ends_operand(tok);
        match tok {
            Token::OpenParen | Token::OpenSquare | Token::OpenCurly => self.depth += 1,
            Token::OpenDblAngle => {
                self.depth += 1;
                self.bags += 1;
            }
            Token::CloseSquare | Token::CloseCurly => self.depth = self.depth.saturating_sub(1),
            // A `<` right after `MAP` opens a map type's angle, as the preprocessor counts them.
            Token::LessThan if after_map => self.map_angles += 1,
            Token::GreaterThan => self.map_angles = self.map_angles.saturating_sub(1),
            // `>>` closes two open map angles, as in `MAP<k, MAP<k2, v>>`, before it closes a bag.
            Token::CloseDblAngle => {
                if self.map_angles >= 2 {
                    self.map_angles -= 2;
                } else {
                    self.map_angles = 0;
                    if self.bags > 0 {
                        self.bags -= 1;
                        self.depth = self.depth.saturating_sub(1);
                    }
                }
            }
            Token::JsonParen(_) => {
                self.depth += 1;
                self.open.push((self.depth, JsonFrame::Parse));
            }
            Token::JsonValueParen(_) | Token::JsonQueryParen(_) | Token::JsonExistsParen(_) => {
                self.depth += 1;
                self.open
                    .push((self.depth, JsonFrame::Query { clauses: false }));
            }
            Token::JsonPath(_) => {
                if let Some((_, JsonFrame::Query { clauses })) = self.open.last_mut() {
                    *clauses = true;
                }
            }
            Token::Comma => {
                if let Some((d, frame @ JsonFrame::Query { clauses: false })) = self.open.last_mut()
                {
                    if *d == self.depth && self.map_angles == 0 {
                        *frame = JsonFrame::Call;
                    }
                }
            }
            Token::CloseParen => {
                if self.open.last().map(|(d, _)| *d) == Some(self.depth) {
                    self.open.pop();
                }
                self.depth = self.depth.saturating_sub(1);
            }
            _ => {}
        }
    }

    /// Whether the next token is directly inside a `JSON(`, not nested in another `(`.
    fn in_operator(&self) -> bool {
        self.depth > 0 && self.open.last() == Some(&(self.depth, JsonFrame::Parse))
    }

    /// Whether the next token is directly inside a `JSON_VALUE(`, `JSON_QUERY(` or
    /// `JSON_EXISTS(`, and whether its path has been read.
    fn in_query_operator(&self) -> Option<bool> {
        match self.open.last() {
            Some((d, JsonFrame::Query { clauses })) if self.depth > 0 && *d == self.depth => {
                Some(*clauses)
            }
            _ => None,
        }
    }
}

/// The joined `(` token of a query operator named `id`, if it names one.
fn query_operator_paren(id: &str) -> Option<Token<'_>> {
    if id.eq_ignore_ascii_case("json_value") {
        Some(Token::JsonValueParen(id))
    } else if id.eq_ignore_ascii_case("json_query") {
        Some(Token::JsonQueryParen(id))
    } else if id.eq_ignore_ascii_case("json_exists") {
        Some(Token::JsonExistsParen(id))
    } else {
        None
    }
}

/// Whether `tok` can end an operand or a clause of a query operator, so that the words of the
/// next clause may follow it: a name, a literal, a closing bracket, a type word, or a joined
/// clause. `>` is not one: as a comparison an operand follows it, so `PASSING a > default AS v`
/// keeps the name.
pub(crate) fn ends_operand(tok: &Token<'_>) -> bool {
    matches!(
        tok,
        Token::UnquotedIdent(_)
            | Token::QuotedIdent(_)
            | Token::Int(_)
            | Token::Real(_)
            | Token::ExpReal(_)
            | Token::String(_)
            | Token::EmbeddedDocQuote
            | Token::EmptyEmbeddedDocQuote
            | Token::CloseParen
            | Token::CloseSquare
            | Token::CloseCurly
            | Token::CloseDblAngle
            | Token::End
            | Token::Null
            | Token::Missing
            | Token::True
            | Token::False
            | Token::Date
            | Token::Time
            | Token::Timestamp
            | Token::Zone
            | Token::Any(_)
            | Token::JsonPath(_)
            | Token::FormatJson
            | Token::OnEmpty
            | Token::OnError
            | Token::WithoutWrapper
            | Token::WithConditionalWrapper
            | Token::WithUnconditionalWrapper
            | Token::KeepQuotes
            | Token::OmitQuotes
    )
}

/// The statement being lexed, if it is one that has keywords in certain positions only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DdlMode {
    Create,
    Drop,
    /// `DELETE FROM`, until its first word is a token.
    Delete,
    /// `UPDATE`, until its `SET` is a token.
    Update,
}

/// The last token at depth 0 or 1 of a DDL statement, as far as the keyword positions care.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DdlPrev {
    OpenParen,
    CloseParen,
    Comma,
    As,
    /// `LABEL`, before a label name.
    Label,
    /// `DEFAULT`, before `LABEL`.
    Default,
    /// The `LABEL` of `DEFAULT LABEL`, which no name follows.
    DefaultLabel,
    References,
    Source,
    Destination,
    Graph,
    /// `TABLE` or `IF EXISTS`, before the name of a table to drop.
    Table,
    /// The `IF` of `IF EXISTS`.
    If,
    Properties,
    /// `UPDATE`, before the table's name.
    Update,
    Other,
}

impl DdlPrev {
    fn of(tok: &Token<'_>) -> Self {
        match tok {
            Token::Comma => DdlPrev::Comma,
            Token::As => DdlPrev::As,
            Token::Label(_) => DdlPrev::Label,
            Token::Default => DdlPrev::Default,
            Token::References => DdlPrev::References,
            Token::Source => DdlPrev::Source,
            Token::Destination(_) => DdlPrev::Destination,
            Token::Graph => DdlPrev::Graph,
            Token::Table | Token::Exists => DdlPrev::Table,
            Token::If => DdlPrev::If,
            Token::Properties(_) => DdlPrev::Properties,
            Token::Update => DdlPrev::Update,
            _ => DdlPrev::Other,
        }
    }

    /// Whether a name, not a keyword, comes next: the start of an element table, an alias, a
    /// label name or the vertex table alias of an edge end.
    fn is_name_position(prev: Option<Self>) -> bool {
        matches!(
            prev,
            None | Some(
                DdlPrev::OpenParen
                    | DdlPrev::Comma
                    | DdlPrev::As
                    | DdlPrev::Label
                    | DdlPrev::References
                    | DdlPrev::Source
                    | DdlPrev::Destination
            )
        )
    }
}

/// Where the lexer is in a statement, for the words that are keywords only in
/// `CREATE PROPERTY GRAPH`, `DROP PROPERTY GRAPH`, `DROP TABLE`, `DELETE FROM` and `UPDATE`.
#[derive(Debug)]
struct DdlContext {
    /// Whether the next token starts a statement.
    at_start: bool,
    mode: Option<DdlMode>,
    /// The parenthesis depth inside a DDL statement. The element tables are at depth 1;
    /// subqueries and property expressions are deeper, and nothing changes there.
    depth: usize,
    /// The last token at depth 0 or 1, or `None` at the start of the statement.
    prev: Option<DdlPrev>,
}

impl Default for DdlContext {
    fn default() -> Self {
        Self {
            at_start: true,
            mode: None,
            depth: 0,
            prev: None,
        }
    }
}

impl DdlContext {
    /// Records `tok`, the token just returned.
    fn observe(&mut self, tok: &Token<'_>) {
        if self.mode.is_none() {
            if matches!(tok, Token::Semicolon) {
                self.at_start = true;
            }
            return;
        }
        match tok {
            Token::Semicolon if self.depth == 0 => *self = DdlContext::default(),
            Token::Delete | Token::Set => {
                *self = DdlContext {
                    at_start: false,
                    ..DdlContext::default()
                }
            }
            Token::OpenParen
            | Token::JsonParen(_)
            | Token::JsonValueParen(_)
            | Token::JsonQueryParen(_)
            | Token::JsonExistsParen(_) => {
                self.depth += 1;
                if self.depth == 1 {
                    self.prev = Some(DdlPrev::OpenParen);
                }
            }
            Token::CloseParen => {
                self.depth = self.depth.saturating_sub(1);
                if self.depth <= 1 {
                    self.prev = Some(DdlPrev::CloseParen);
                }
            }
            _ if self.depth <= 1 => {
                self.prev = Some(match (self.prev, DdlPrev::of(tok)) {
                    (Some(DdlPrev::Default), DdlPrev::Label) => DdlPrev::DefaultLabel,
                    // A label name may be a non-reserved keyword, as in `LABEL destination`;
                    // it is a name, so the word after it is not in a name position.
                    (Some(DdlPrev::Label), _) => DdlPrev::Other,
                    (_, prev) => prev,
                })
            }
            _ => {}
        }
    }
}

impl<'input, L> KeywordJoinLexer<'input, L>
where
    L: Iterator<Item = LexResult<'input>>,
{
    /// Creates a new `KeywordJoinLexer` wrapping `lexer`
    #[inline]
    pub fn new(lexer: L) -> Self {
        Self {
            lexer,
            buffered: std::collections::VecDeque::with_capacity(4),
            ddl: DdlContext::default(),
            json: JsonContext::default(),
        }
    }

    /// Whether the `i`th upcoming item is `tok`, compared by variant.
    fn peek_is(&mut self, i: usize, tok: fn(&Token<'input>) -> bool) -> bool {
        matches!(self.peek(i), Some(Ok((_, t, _))) if tok(t))
    }

    /// The text of the `i`th upcoming item when it is an unquoted identifier.
    fn peek_word(&mut self, i: usize) -> Option<&'input str> {
        match self.peek(i) {
            Some(Ok((_, Token::UnquotedIdent(id), _))) => Some(id),
            _ => None,
        }
    }

    /// At the start of a statement, enters DDL mode for `CREATE PROPERTY GRAPH`,
    /// `DROP PROPERTY GRAPH`, `DROP TABLE`, `DELETE FROM` and `UPDATE` with a name.
    fn begin_statement(&mut self) {
        if self.peek(0).is_none() {
            return;
        }
        self.ddl.at_start = false;
        let first = |w: &str, word: Option<&str>| word.is_some_and(|f| f.eq_ignore_ascii_case(w));
        let word = self.peek_word(0);
        if first("delete", word) && self.peek_is(1, |t| matches!(t, Token::From)) {
            self.ddl.mode = Some(DdlMode::Delete);
            return;
        }
        let name = |t: &Token<'_>| matches!(t, Token::UnquotedIdent(_) | Token::QuotedIdent(_));
        if first("update", word) && self.peek_is(1, name) {
            self.ddl.mode = Some(DdlMode::Update);
            return;
        }
        if first("drop", word) && self.peek_is(1, |t| matches!(t, Token::Table)) {
            self.ddl.mode = Some(DdlMode::Drop);
            return;
        }
        let property_graph = self.peek_is(1, |t| matches!(t, Token::Property(_)))
            && self.peek_is(2, |t| matches!(t, Token::Graph));
        if !property_graph {
            return;
        }
        if self.peek_is(0, |t| matches!(t, Token::Create)) {
            self.ddl.mode = Some(DdlMode::Create);
        } else if first("drop", word) {
            self.ddl.mode = Some(DdlMode::Drop);
        }
    }

    /// The DDL keyword the next item is, when it is an unquoted word in its keyword position.
    /// The type's documentation lists the positions.
    fn ddl_keyword(&mut self) -> Option<Token<'input>> {
        let mode = self.ddl.mode?;
        let word = self.peek_word(0)?;
        let is = |w: &str| word.eq_ignore_ascii_case(w);
        let prev = self.ddl.prev;
        let name_position = DdlPrev::is_name_position(prev);
        match (mode, self.ddl.depth) {
            (DdlMode::Delete, 0) => (prev.is_none() && is("delete")).then_some(Token::Delete),
            (DdlMode::Update, 0) => match prev {
                None => is("update").then_some(Token::Update),
                // The table's name, or its alias
                Some(DdlPrev::Update | DdlPrev::As) => None,
                Some(_) => is("set").then_some(Token::Set),
            },
            (DdlMode::Drop, 0) => match prev {
                None => is("drop").then_some(Token::Drop),
                Some(DdlPrev::Table) if is("if") => self
                    .peek_word(1)
                    .is_some_and(|w| w.eq_ignore_ascii_case("exists"))
                    .then_some(Token::If),
                Some(DdlPrev::If) => is("exists").then_some(Token::Exists),
                // The name of what is dropped
                Some(DdlPrev::Graph | DdlPrev::Table) => None,
                Some(_) if is("restrict") => Some(Token::Restrict),
                Some(_) => is("cascade").then_some(Token::Cascade),
            },
            (DdlMode::Create, 1) => {
                if is("key") && self.peek_is(1, |t| matches!(t, Token::OpenParen)) {
                    match prev {
                        // `SOURCE KEY (a) REFERENCES v` or `SOURCE key (a)`, an alias `key`
                        Some(DdlPrev::Source | DdlPrev::Destination) => {
                            self.references_after_list().then_some(Token::Key)
                        }
                        _ if name_position => None,
                        _ => Some(Token::Key),
                    }
                } else if is("references") && prev == Some(DdlPrev::CloseParen) {
                    Some(Token::References)
                } else if is("source") && !name_position {
                    Some(Token::Source)
                } else if is("default")
                    && !name_position
                    && self.peek_is(1, |t| matches!(t, Token::Label(_)))
                {
                    Some(Token::Default)
                } else if is("are")
                    && prev == Some(DdlPrev::Properties)
                    && self.peek_is(1, |t| matches!(t, Token::All))
                {
                    Some(Token::Are)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// With `key ( ... )` next, whether the word after the `)` is `REFERENCES`. A column list
    /// holds only names and commas, so the scan stops at the first other token.
    fn references_after_list(&mut self) -> bool {
        let mut i = 2;
        loop {
            match self.peek(i) {
                Some(Ok((
                    _,
                    Token::UnquotedIdent(_) | Token::QuotedIdent(_) | Token::Comma,
                    _,
                ))) => i += 1,
                Some(Ok((_, Token::CloseParen, _))) => {
                    return self
                        .peek_word(i + 1)
                        .is_some_and(|w| w.eq_ignore_ascii_case("references"))
                }
                _ => return false,
            }
        }
    }

    /// The `i`th upcoming item, reading it from the wrapped lexer if needed.
    fn peek(&mut self, i: usize) -> Option<&LexResult<'input>> {
        while self.buffered.len() <= i {
            let next = self.lexer.next()?;
            self.buffered.push_back(next);
        }
        self.buffered.get(i)
    }
}

impl<'input, L> KeywordJoinLexer<'input, L>
where
    L: Iterator<Item = LexResult<'input>>,
{
    /// With an `IS` next: `IS [NOT] LABELED`, `IS [NOT] DIRECTED`, `IS [NOT] SOURCE OF` or
    /// `IS [NOT] DESTINATION OF` as one token, else the `IS` alone.
    fn join_is_labeled(&mut self) -> Option<LexResult<'input>> {
        let not = matches!(self.peek(1), Some(Ok((_, Token::Not, _))));
        let at = if not { 2 } else { 1 };
        let ident = |item: Option<&LexResult<'input>>, word: &str| matches!(item, Some(Ok((_, Token::UnquotedIdent(id), _))) if id.eq_ignore_ascii_case(word));
        // The keyword after `IS` or `IS NOT`, and whether `OF` must follow it.
        let joined = match self.peek(at) {
            Some(Ok((_, Token::Labeled(_), _))) => Some((
                if not {
                    Token::IsNotLabeled
                } else {
                    Token::IsLabeled
                },
                false,
            )),
            Some(Ok((_, Token::Directed(_), _))) => Some((
                if not {
                    Token::IsNotDirected
                } else {
                    Token::IsDirected
                },
                false,
            )),
            Some(Ok((_, Token::Destination(_), _))) => Some((
                if not {
                    Token::IsNotDestinationOf
                } else {
                    Token::IsDestinationOf
                },
                true,
            )),
            item if ident(item, "source") => Some((
                if not {
                    Token::IsNotSourceOf
                } else {
                    Token::IsSourceOf
                },
                true,
            )),
            _ => None,
        };
        let (joined, of) = match joined {
            Some(j) => j,
            None => return self.buffered.pop_front(),
        };
        if of && !ident(self.peek(at + 1), "of") {
            return self.buffered.pop_front();
        }
        let count = at + 1 + usize::from(of);
        let start = match self.buffered.pop_front() {
            Some(Ok((start, _, _))) => start,
            other => return other,
        };
        let mut end = start;
        for _ in 1..count {
            match self.buffered.pop_front() {
                Some(Ok((_, _, e))) => end = e,
                other => return other,
            }
        }
        Some(Ok((start, joined, end)))
    }
}

impl<'input, L> KeywordJoinLexer<'input, L>
where
    L: Iterator<Item = LexResult<'input>>,
{
    /// The words of `JSON(...)` next, as one token, when they are in their keyword position.
    /// The type's documentation lists the positions.
    fn join_json(&mut self) -> Option<LexResult<'input>> {
        // Most tokens are none of these; decide that with one look.
        let candidate = match self.peek(0) {
            Some(Ok((_, Token::UnquotedIdent(id), _))) => {
                id.eq_ignore_ascii_case("json") || id.eq_ignore_ascii_case("format")
            }
            Some(Ok((_, Token::With | Token::Without, _))) => self.json.in_operator(),
            _ => false,
        };
        if !candidate {
            return None;
        }
        let is_word =
            |word: Option<&str>, w: &str| word.is_some_and(|word| word.eq_ignore_ascii_case(w));
        let close = |t: &Token<'input>| matches!(t, Token::CloseParen);
        let (joined, count) = match self.peek_word(0) {
            Some(word) if word.eq_ignore_ascii_case("json") => {
                if !self.peek_is(1, |t| matches!(t, Token::OpenParen)) || !self.json_paren_allowed()
                {
                    return None;
                }
                (Token::JsonParen(word), 2)
            }
            Some(word) if word.eq_ignore_ascii_case("format") => {
                let joins = self.json.in_operator()
                    && is_word(self.peek_word(1), "json")
                    && self.peek_is(2, |t| {
                        matches!(t, Token::With | Token::Without | Token::CloseParen)
                    });
                if !joins {
                    return None;
                }
                (Token::FormatJson, 2)
            }
            Some(_) => return None,
            None => {
                let joined = match self.peek(0) {
                    Some(Ok((_, Token::With, _))) => Token::WithUniqueKeys,
                    Some(Ok((_, Token::Without, _))) => Token::WithoutUniqueKeys,
                    _ => return None,
                };
                if !self.json.in_operator() || !is_word(self.peek_word(1), "unique") {
                    return None;
                }
                let count = if self.peek_is(2, close) {
                    2
                } else if is_word(self.peek_word(2), "keys") && self.peek_is(3, close) {
                    3
                } else {
                    return None;
                };
                (joined, count)
            }
        };
        let start = match self.buffered.pop_front() {
            Some(Ok((start, _, _))) => start,
            other => return other,
        };
        let mut end = start;
        for _ in 1..count {
            match self.buffered.pop_front() {
                Some(Ok((_, _, e))) => end = e,
                other => return other,
            }
        }
        Some(Ok((start, joined, end)))
    }

    /// The words of `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` next, as one token, when they
    /// are in their keyword position. The type's documentation lists the positions.
    fn join_json_query(&mut self) -> Option<LexResult<'input>> {
        let (joined, count) = match self.peek(0) {
            Some(Ok((_, Token::UnquotedIdent(id), _))) => {
                let id: &'input str = id;
                if let Some(joined) = query_operator_paren(id) {
                    if !self.peek_is(1, |t| matches!(t, Token::OpenParen))
                        || !self.json_paren_allowed()
                    {
                        return None;
                    }
                    (joined, 2)
                } else {
                    self.query_clause_word(id)?
                }
            }
            Some(Ok((_, Token::Comma, _))) => {
                if self.json.in_query_operator() != Some(false) {
                    return None;
                }
                let path = match self.peek(1) {
                    Some(Ok((_, Token::String(s), _))) => *s,
                    _ => return None,
                };
                if !self.clause_starts(2) {
                    return None;
                }
                (Token::JsonPath(path), 2)
            }
            Some(Ok((_, Token::On, _))) => {
                if self.json.in_query_operator() != Some(true) {
                    return None;
                }
                match self.peek_word(1) {
                    Some(w) if w.eq_ignore_ascii_case("empty") => (Token::OnEmpty, 2),
                    Some(w) if w.eq_ignore_ascii_case("error") => (Token::OnError, 2),
                    _ => return None,
                }
            }
            Some(Ok((_, Token::With | Token::Without, _))) => {
                if self.json.in_query_operator() != Some(true) {
                    return None;
                }
                self.wrapper_clause()?
            }
            Some(Ok((_, Token::Keep, _))) => {
                if self.json.in_query_operator() != Some(true) {
                    return None;
                }
                self.quotes_clause(Token::KeepQuotes)?
            }
            _ => return None,
        };
        self.take_joined(joined, count)
    }

    /// The clause word `id`, the next item, as a token with the number of items it takes, when
    /// it is in its keyword position inside a query operator.
    fn query_clause_word(&mut self, id: &'input str) -> Option<(Token<'input>, usize)> {
        let clauses = self.json.in_query_operator()?;
        let is = |w: &str| id.eq_ignore_ascii_case(w);
        let next_is = |this: &mut Self, i: usize, w: &str| {
            this.peek_word(i)
                .is_some_and(|word| word.eq_ignore_ascii_case(w))
        };
        let operand = self.json.after_operand;
        if is("format") {
            return (operand && next_is(self, 1, "json")).then_some((Token::FormatJson, 2));
        }
        if !clauses {
            return None;
        }
        if is("passing") {
            return self.json.after_path.then_some((Token::Passing, 1));
        }
        if is("omit") {
            return self.quotes_clause(Token::OmitQuotes);
        }
        if !operand {
            return None;
        }
        let before_on = |this: &mut Self, i: usize, words: &[&str]| {
            this.peek_is(i, |t| matches!(t, Token::On))
                && words.iter().any(|w| next_is(this, i + 1, w))
        };
        if is("returning") {
            Some((Token::Returning, 1))
        } else if is("default") {
            Some((Token::Default, 1))
        } else if is("error") {
            before_on(self, 1, &["empty", "error"]).then_some((Token::JsonError, 1))
        } else if is("unknown") {
            before_on(self, 1, &["error"]).then_some((Token::JsonUnknown, 1))
        } else if is("empty") {
            let joined = if next_is(self, 1, "array") {
                Token::JsonEmptyArray
            } else if next_is(self, 1, "object") {
                Token::JsonEmptyObject
            } else {
                return None;
            };
            before_on(self, 2, &["empty", "error"]).then_some((joined, 2))
        } else {
            None
        }
    }

    /// Whether the `i`th upcoming item can start a clause of a query operator, or is its `)`.
    fn clause_starts(&mut self, i: usize) -> bool {
        match self.peek(i) {
            Some(Ok((
                _,
                Token::CloseParen
                | Token::Null
                | Token::True
                | Token::False
                | Token::With
                | Token::Without
                | Token::Keep,
                _,
            ))) => true,
            Some(Ok((_, Token::UnquotedIdent(w), _))) => [
                "passing",
                "returning",
                "default",
                "error",
                "empty",
                "unknown",
                "omit",
            ]
            .iter()
            .any(|k| w.eq_ignore_ascii_case(k)),
            _ => false,
        }
    }

    /// With `WITH` or `WITHOUT` next, `WITHOUT [ARRAY] WRAPPER` or
    /// `WITH [CONDITIONAL | UNCONDITIONAL] [ARRAY] WRAPPER` as a token and its item count.
    fn wrapper_clause(&mut self) -> Option<(Token<'input>, usize)> {
        let with = matches!(self.peek(0), Some(Ok((_, Token::With, _))));
        let word = |this: &mut Self, i: usize, w: &str| {
            this.peek_word(i)
                .is_some_and(|word| word.eq_ignore_ascii_case(w))
        };
        let mut i = 1;
        let mut joined = if with {
            Token::WithUnconditionalWrapper
        } else {
            Token::WithoutWrapper
        };
        if with && word(self, i, "conditional") {
            joined = Token::WithConditionalWrapper;
            i += 1;
        } else if with && word(self, i, "unconditional") {
            i += 1;
        }
        if word(self, i, "array") {
            i += 1;
        }
        word(self, i, "wrapper").then_some((joined, i + 1))
    }

    /// With `KEEP` or `omit` next, `KEEP | OMIT QUOTES [ON SCALAR STRING]` as `joined` and its
    /// item count.
    fn quotes_clause(&mut self, joined: Token<'input>) -> Option<(Token<'input>, usize)> {
        let word = |this: &mut Self, i: usize, w: &str| {
            this.peek_word(i)
                .is_some_and(|word| word.eq_ignore_ascii_case(w))
        };
        if !word(self, 1, "quotes") {
            return None;
        }
        let scalar = self.peek_is(2, |t| matches!(t, Token::On))
            && word(self, 3, "scalar")
            && word(self, 4, "string");
        Some((joined, if scalar { 5 } else { 2 }))
    }

    /// The next `count` items as one `joined` token, spanning them.
    fn take_joined(&mut self, joined: Token<'input>, count: usize) -> Option<LexResult<'input>> {
        let start = match self.buffered.pop_front() {
            Some(Ok((start, _, end))) => (start, end),
            other => return other,
        };
        let (start, mut end) = start;
        for _ in 1..count {
            match self.buffered.pop_front() {
                Some(Ok((_, _, e))) => end = e,
                other => return other,
            }
        }
        Some(Ok((start, joined, end)))
    }

    /// The grammar rules for `CREATE TABLE` and `INSERT INTO` point here: a new rule that puts a
    /// name before `(` needs a case below.
    ///
    /// With `json (` next, whether it may be `JSON(`: not where a table name comes next
    /// (`INSERT INTO json (SELECT ...)`), not where a CTE name with a column list does
    /// (`WITH json (a, b) AS (...)`), and not in property graph DDL outside a property
    /// expression, where `REFERENCES json (id)` names a vertex table and its columns.
    fn json_paren_allowed(&mut self) -> bool {
        if self.json.after_into || (self.ddl.mode.is_some() && self.ddl.depth <= 1) {
            return false;
        }
        !self.cte_column_list()
    }

    /// With `json (` next, whether a CTE column list follows: names and commas, `)`, `AS`
    /// and `(`. `SELECT json(a) AS (` can't be valid, so nothing else matches.
    fn cte_column_list(&mut self) -> bool {
        let mut i = 2;
        loop {
            match self.peek(i) {
                Some(Ok((
                    _,
                    Token::UnquotedIdent(_) | Token::QuotedIdent(_) | Token::Comma,
                    _,
                ))) => i += 1,
                Some(Ok((_, Token::CloseParen, _))) => {
                    return i > 2
                        && self.peek_is(i + 1, |t| matches!(t, Token::As))
                        && self.peek_is(i + 2, |t| matches!(t, Token::OpenParen))
                }
                _ => return false,
            }
        }
    }
}

impl<'input, L> Iterator for KeywordJoinLexer<'input, L>
where
    L: Iterator<Item = LexResult<'input>>,
{
    type Item = LexResult<'input>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.ddl.at_start {
            self.begin_statement();
        }
        let item = match self.ddl_keyword() {
            Some(keyword) => match self.buffered.pop_front() {
                Some(Ok((start, _, end))) => Some(Ok((start, keyword, end))),
                other => other,
            },
            None => self.next_joined(),
        };
        if let Some(Ok((_, tok, _))) = &item {
            self.ddl.observe(tok);
            self.json.observe(tok);
        }
        item
    }
}

impl<'input, L> KeywordJoinLexer<'input, L>
where
    L: Iterator<Item = LexResult<'input>>,
{
    /// The next item, with `IS [NOT] ...` and `IGNORE | RESPECT NULLS` joined.
    fn next_joined(&mut self) -> Option<LexResult<'input>> {
        if let Some(joined) = self.join_json_query() {
            return Some(joined);
        }
        if let Some(joined) = self.join_json() {
            return Some(joined);
        }
        if matches!(self.peek(0), Some(Ok((_, Token::Is, _)))) {
            return self.join_is_labeled();
        }
        let joined = match self.peek(0) {
            Some(Ok((_, Token::UnquotedIdent(id), _))) if id.eq_ignore_ascii_case("ignore") => {
                Token::IgnoreNulls
            }
            Some(Ok((_, Token::UnquotedIdent(id), _))) if id.eq_ignore_ascii_case("respect") => {
                Token::RespectNulls
            }
            _ => return self.buffered.pop_front().or_else(|| self.lexer.next()),
        };
        let nulls = matches!(self.peek(1), Some(Ok((_, Token::Nulls, _))));
        let ordering = matches!(self.peek(2), Some(Ok((_, Token::First | Token::Last, _))));
        if !nulls || ordering {
            return self.buffered.pop_front();
        }
        let start = match self.buffered.pop_front() {
            Some(Ok((start, _, _))) => start,
            other => return other,
        };
        match self.buffered.pop_front() {
            Some(Ok((_, _, end))) => Some(Ok((start, joined, end))),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use partiql_common::syntax::line_offset_tracker::{LineOffsetError, LineOffsetTracker};
    use partiql_common::syntax::location::{
        CharOffset, LineAndCharPosition, LineAndColumn, LineOffset, Located, Location,
    };

    use itertools::Itertools;

    #[test]
    fn display() -> Result<(), ParseError<'static, BytePosition>> {
        let symbols =
            "( [ { } ] ) << >> ; , < > <= >= != <> = == - + * ? % / ^ . || : --foo /*block*/";
        let graph_symbols =
            "|+| <- ~ -> <~ ~> <-[ ]- ~[ ]~ -[ ]-> <~[ ]~> <-> <-/ /- ~/ /~ -/ /-> <~/ /~>";
        let primitives = r#"unquoted_ident "quoted_ident" @unquoted_atident @"quoted_atident""#;
        let keywords =
            "WiTH Where Value uSiNg Unpivot UNION True Select right Preserve pivoT Outer Order Or \
             On Offset Nulls Null Not Natural Missing Limit Like Left Lateral Last Join \
             Intersect Is Inner In Having Group From For Full First False Except Escape Desc \
             Cross Table Time Timestamp Date By Between At As And Asc All Values Case When Then Else End \
             Match";
        let nonreserved_kw = "Any Simple Acyclic Bindings Bound Destination \
            Different Directed Edge Edges Elements label Labeled Node Paths Properties Property \
            PROPERTY_GRAPH_CaTalOg PROPERTY_GRAPH_NaMe PROPERTY_GRAPH_SchEma Relationship Relationships \
            Shortest Singletons Step Tables Trail Vertex Walk";
        let symbols = symbols.split(' ');
        let graph_symbols = graph_symbols.split(' ');
        let primitives = primitives.split(' ');
        let nonreserved_kws = nonreserved_kw.split(' ');
        let keywords = keywords.split(' ');

        let text = symbols
            .chain(graph_symbols)
            .chain(primitives)
            .chain(keywords)
            .chain(nonreserved_kws)
            .join("\n");
        let s = text.as_str();

        let mut offset_tracker = LineOffsetTracker::default();
        let lexer = PartiqlLexer::new(s, &mut offset_tracker);
        let toks: Vec<_> = lexer.collect::<Result<_, _>>().unwrap();

        let toks = toks.into_iter().map(|(_s, t, _e)| t.to_string()).join("\n");
        insta::assert_snapshot!(toks);

        Ok(())
    }

    #[test]
    fn ion_simple() {
        let ion_value = r"    `{'input':1,  'b':1}`--comment ";

        let mut offset_tracker = LineOffsetTracker::default();
        let ion_lexer = EmbeddedDocLexer::new(ion_value.trim(), &mut offset_tracker);
        assert_eq!(ion_lexer.into_iter().count(), 1);
        assert_eq!(offset_tracker.num_lines(), 1);

        let mut offset_tracker = LineOffsetTracker::default();
        let mut lexer = PartiqlLexer::new(ion_value, &mut offset_tracker);

        let tok = lexer.next().unwrap().unwrap();
        assert_matches!(tok, (ByteOffset(4), Token::EmbeddedDoc(ion_str), ByteOffset(25)) if ion_str == "{'input':1,  'b':1}");
        let tok = lexer.next().unwrap().unwrap();
        assert!(
            matches!(tok, (ByteOffset(25), Token::CommentLine(cmt_str), ByteOffset(35)) if cmt_str == "--comment ")
        );
    }

    #[test]
    fn ion() {
        let embedded_ion_doc = r#" `{'input' // comment ' "
                       :1, /* 
                               comment 
                              */
                      'b':1}` "#;
        let mut offset_tracker = LineOffsetTracker::default();
        let mut lexer = PartiqlLexer::new(embedded_ion_doc, &mut offset_tracker);

        let next_tok = lexer.next();
        let tok = next_tok.unwrap().unwrap();
        assert_matches!(tok, (ByteOffset(1), Token::EmbeddedDoc(ion_str), ByteOffset(159)) if ion_str == embedded_ion_doc.trim().trim_matches('`'));
        assert_eq!(offset_tracker.num_lines(), 5);
    }

    #[test]
    fn ion_5_backticks() {
        let embedded_ion_doc = r#" `````{'input' // comment ' "
                       :1, /*
                               comment
                              */
                      'b':1}````` "#;
        let mut offset_tracker = LineOffsetTracker::default();
        let mut lexer = PartiqlLexer::new(embedded_ion_doc, &mut offset_tracker);

        let next_tok = lexer.next();
        let tok = next_tok.unwrap().unwrap();
        assert_matches!(tok, (ByteOffset(1), Token::EmbeddedDoc(ion_str), ByteOffset(165)) if ion_str == embedded_ion_doc.trim().trim_matches('`'));
        assert_eq!(offset_tracker.num_lines(), 5);
    }

    #[test]
    fn empty_doc() {
        let embedded_empty_doc = r#" `````` "#;
        let mut offset_tracker = LineOffsetTracker::default();
        let mut lexer = PartiqlLexer::new(embedded_empty_doc, &mut offset_tracker);

        let next_tok = lexer.next();
        let tok = next_tok.unwrap().unwrap();
        assert_matches!(tok, (ByteOffset(1), Token::EmbeddedDoc(empty_str), ByteOffset(7)) if empty_str.is_empty());
    }

    #[test]
    fn nested_comments() {
        let comments = r#"/*  
                                    /*  / * * * /
                                    /*  ' " ''' ` 
                                    */  text
                                    */  1 2 3 4 5 6,7,8,9 10.112^5
                                    */"#;

        // track nested comments
        let mut offset_tracker = LineOffsetTracker::default();
        let nested_lex = CommentLexer::new(comments, &mut offset_tracker).with_nesting();
        let count = nested_lex.into_iter().count();
        assert_eq!(count, 1);
        assert_eq!(offset_tracker.num_lines(), 6);

        // don't track nested comments
        let mut offset_tracker = LineOffsetTracker::default();
        let nonnested_lex = CommentLexer::new(comments, &mut offset_tracker);
        let toks: Result<Vec<_>, Spanned<LexError<'_>, ByteOffset>> = nonnested_lex.collect();
        assert!(toks.is_err());
        let error = toks.unwrap_err();
        assert_matches!(
            error,
            (
                ByteOffset(187),
                LexError::UnterminatedComment,
                ByteOffset(189)
            )
        );
        assert_eq!(error.1.to_string(), "Lexing error: unterminated comment");
    }

    #[test]
    fn select() -> Result<(), ParseError<'static, BytePosition>> {
        let query = r#"SELECT g
            FROM "data"
            GROUP BY a"#;
        let mut offset_tracker = LineOffsetTracker::default();
        let lexer = PartiqlLexer::new(query, &mut offset_tracker);
        let toks: Vec<_> = lexer.collect::<Result<_, _>>()?;

        let mut pre_offset_tracker = LineOffsetTracker::default();
        let pre_lexer = PartiqlLexer::new(query, &mut pre_offset_tracker);
        let pre_toks: Vec<_> = pre_lexer.collect::<Result<_, _>>()?;

        let expected_toks = vec![
            Token::Select,
            Token::UnquotedIdent("g"),
            Token::From,
            Token::QuotedIdent("data"),
            Token::Group,
            Token::By,
            Token::UnquotedIdent("a"),
        ];
        assert_eq!(
            expected_toks,
            toks.into_iter().map(|(_s, t, _e)| t).collect::<Vec<_>>()
        );
        assert_eq!(
            expected_toks,
            pre_toks
                .into_iter()
                .map(|(_s, t, _e)| t)
                .collect::<Vec<_>>()
        );

        assert_eq!(offset_tracker.num_lines(), 3);
        assert_eq!(
            LineAndColumn::from(offset_tracker.at(query, 0.into()).unwrap()),
            LineAndColumn::new(1, 1).unwrap()
        );
        assert_eq!(
            LineAndColumn::from(offset_tracker.at(query, 1.into()).unwrap()),
            LineAndColumn::new(1, 2).unwrap()
        );
        assert_eq!(
            LineAndColumn::from(offset_tracker.at(query, 9.into()).unwrap()),
            LineAndColumn::new(2, 1).unwrap()
        );
        assert_eq!(
            LineAndColumn::from(offset_tracker.at(query, 19.into()).unwrap()),
            LineAndColumn::new(2, 11).unwrap()
        );

        let offset_r_a = query.rfind('a').unwrap();
        let offset_r_n = query.rfind('\n').unwrap();
        assert_eq!(
            LineAndColumn::from(
                offset_tracker
                    .at(query, BytePosition::from(query.len() - 1))
                    .unwrap()
            ),
            LineAndColumn::new(3, offset_r_a - offset_r_n).unwrap()
        );

        Ok(())
    }

    // A quoted identifier is `"` ( `""` | any other character )* `"`; the token keeps the raw
    // text between the outer quotes, so `""` stays doubled and a backslash stands for itself.
    #[test]
    fn quoted_identifier_tokens() -> Result<(), ParseError<'static, BytePosition>> {
        let query = r#""a""b" @"c""d" "" """" "x\" "e""""#;
        let mut offset_tracker = LineOffsetTracker::default();
        let lexer = PartiqlLexer::new(query, &mut offset_tracker);
        let toks: Vec<_> = lexer.collect::<Result<_, _>>()?;
        assert_eq!(
            vec![
                Token::QuotedIdent(r#"a""b"#),
                Token::QuotedAtIdentifier(r#"c""d"#),
                Token::QuotedIdent(""),
                Token::QuotedIdent(r#""""#),
                Token::QuotedIdent(r"x\"),
                Token::QuotedIdent(r#"e"""#),
            ],
            toks.into_iter().map(|(_s, t, _e)| t).collect::<Vec<_>>()
        );
        // unterminated
        let mut offset_tracker = LineOffsetTracker::default();
        let lexer = PartiqlLexer::new(r#""a"""#, &mut offset_tracker);
        assert!(lexer.collect::<Result<Vec<_>, _>>().is_err());
        Ok(())
    }

    #[test]
    fn select_unicode() -> Result<(), ParseError<'static, BytePosition>> {
        let query = "\u{2028}SELECT \"🐈\"\r\nFROM \"❤\u{211D}\"\u{2029}\u{0085}GROUP BY \"🧸\"";
        let mut offset_tracker = LineOffsetTracker::default();
        let lexer = PartiqlLexer::new(query, &mut offset_tracker);
        let toks: Vec<_> = lexer.collect::<Result<_, _>>()?;

        assert_eq!(
            vec![
                Token::Select,
                Token::QuotedIdent("🐈"),
                Token::From,
                Token::QuotedIdent("❤ℝ"),
                Token::Group,
                Token::By,
                Token::QuotedIdent("🧸")
            ],
            toks.into_iter().map(|(_s, t, _e)| t).collect::<Vec<_>>()
        );

        assert_eq!(offset_tracker.num_lines(), 5);
        assert_eq!(
            LineAndColumn::from(offset_tracker.at(query, 0.into()).unwrap()),
            LineAndColumn::new(1, 1).unwrap()
        );

        let offset_s = query.find('S').unwrap();
        assert_eq!(
            LineAndColumn::from(offset_tracker.at(query, offset_s.into()).unwrap()),
            LineAndColumn::new(2, 1).unwrap()
        );

        let offset_f = query.find('F').unwrap();
        assert_eq!(
            LineAndColumn::from(offset_tracker.at(query, offset_f.into()).unwrap()),
            LineAndColumn::new(3, 1).unwrap()
        );

        let offset_g = query.find('G').unwrap();
        assert_eq!(
            LineAndColumn::from(offset_tracker.at(query, offset_g.into()).unwrap()),
            LineAndColumn::new(5, 1).unwrap()
        );

        Ok(())
    }

    #[test]
    fn offset_overflow() {
        let query = "\u{2028}SELECT \"🐈\"\r\nFROM \"❤\u{211D}\"\u{2029}\u{0085}GROUP BY x";
        let mut offset_tracker = LineOffsetTracker::default();
        let lexer = PartiqlLexer::new(query, &mut offset_tracker);
        lexer.count();

        let last = offset_tracker.at(query, ByteOffset(query.len() as u32).into());
        assert_matches!(
            last,
            Ok(LineAndCharPosition {
                line: LineOffset(4),
                char: CharOffset(10)
            })
        );

        let overflow = offset_tracker.at(query, ByteOffset(1 + query.len() as u32).into());
        assert_matches!(overflow, Err(LineOffsetError::EndOfInput));
    }

    #[test]
    fn offset_into_codepoint() {
        let query = "\u{2028}SELECT \"🐈\"\r\nFROM \"❤\u{211D}\"\u{2029}\u{0085}GROUP BY \"🧸\"";
        let mut offset_tracker = LineOffsetTracker::default();
        let lexer = PartiqlLexer::new(query, &mut offset_tracker);
        lexer.count();

        assert_eq!(
            offset_tracker.at(query, ByteOffset(1).into()),
            Err(LineOffsetError::InsideUnicodeCodepoint)
        );
    }

    #[test]
    fn select_comment_line() -> Result<(), ParseError<'static, BytePosition>> {
        let query = "SELECT --comment\n@g from @\"foo\"";
        let mut offset_tracker = LineOffsetTracker::default();
        let lexer = PartiqlLexer::new(query, &mut offset_tracker);
        let toks: Vec<_> = lexer.collect::<Result<_, _>>()?;

        assert_eq!(
            vec![
                Token::Select,
                Token::CommentLine("--comment"),
                Token::UnquotedAtIdentifier("g"),
                Token::From,
                Token::QuotedAtIdentifier("foo"),
            ],
            toks.into_iter().map(|(_s, t, _e)| t).collect::<Vec<_>>()
        );
        assert_eq!(offset_tracker.num_lines(), 2);
        Ok(())
    }

    #[test]
    fn select_comment_block() -> Result<(), ParseError<'static, BytePosition>> {
        let query = "SELECT /*comment*/ g";
        let mut offset_tracker = LineOffsetTracker::default();
        let lexer = PartiqlLexer::new(query, &mut offset_tracker);
        let toks: Vec<_> = lexer.collect::<Result<_, _>>()?;

        assert_eq!(
            vec![
                Token::Select,
                Token::CommentBlock("/*comment*/"),
                Token::UnquotedIdent("g"),
            ],
            toks.into_iter().map(|(_s, t, _e)| t).collect::<Vec<_>>()
        );
        assert_eq!(offset_tracker.num_lines(), 1);
        Ok(())
    }

    /// In the future, the following identifiers may be converted into reserved keywords. In that case,
    /// the following test will need to be modified.
    #[test]
    fn select_non_reserved_keywords() -> Result<(), ParseError<'static, BytePosition>> {
        let query = "SELECT BoTh, DOMAIN, leading, TRailing, USER\nfrom @\"foo\"";
        let mut offset_tracker = LineOffsetTracker::default();
        let lexer = PartiqlLexer::new(query, &mut offset_tracker);
        let toks: Vec<_> = lexer.collect::<Result<_, _>>()?;

        assert_eq!(
            vec![
                Token::Select,
                Token::UnquotedIdent("BoTh"),
                Token::Comma,
                Token::UnquotedIdent("DOMAIN"),
                Token::Comma,
                Token::UnquotedIdent("leading"),
                Token::Comma,
                Token::UnquotedIdent("TRailing"),
                Token::Comma,
                Token::UnquotedIdent("USER"),
                Token::From,
                Token::QuotedAtIdentifier("foo"),
            ],
            toks.into_iter().map(|(_s, t, _e)| t).collect::<Vec<_>>()
        );
        assert_eq!(offset_tracker.num_lines(), 2);
        Ok(())
    }

    #[test]
    fn err_invalid_input() {
        let query = "SELECT # FROM data GROUP BY a";
        let mut offset_tracker = LineOffsetTracker::default();
        let toks: Result<Vec<_>, _> = PartiqlLexer::new(query, &mut offset_tracker).collect();
        assert!(toks.is_err());
        let error = toks.unwrap_err();
        assert_eq!(
            error.to_string(),
            r"Lexing error: invalid input `#` at `(b7..b8)`"
        );
        assert_matches!(error,
            ParseError::LexicalError(Located {
                inner: LexError::InvalidInput(s),
                location: Location{start: BytePosition(ByteOffset(7)), end: BytePosition(ByteOffset(8))}
            }) if s == "#");
        assert_eq!(offset_tracker.num_lines(), 1);
        assert_eq!(
            LineAndColumn::from(offset_tracker.at(query, 7.into()).unwrap()),
            LineAndColumn::new(1, 8).unwrap()
        );
    }

    #[test]
    fn unterminated_ion() {
        let query = r#" ` "fooo` "#;
        let mut offset_tracker = LineOffsetTracker::default();
        let toks: Result<Vec<_>, _> = PartiqlLexer::new(query, &mut offset_tracker).collect();
        // ion is not eagerly parsed, so unterminated ion does not cause a lex/parse error
        assert!(toks.is_ok());
    }

    #[test]
    fn err_unterminated_comment() {
        let query = r" /*12345678";
        let mut offset_tracker = LineOffsetTracker::default();
        let toks: Result<Vec<_>, _> = PartiqlLexer::new(query, &mut offset_tracker).collect();
        assert!(toks.is_err());
        let error = toks.unwrap_err();
        assert_matches!(
            error,
            ParseError::LexicalError(Located {
                inner: LexError::UnterminatedComment,
                location: Location {
                    start: BytePosition(ByteOffset(1)),
                    end: BytePosition(ByteOffset(11))
                }
            })
        );
        assert_eq!(
            error.to_string(),
            "Lexing error: unterminated comment at `(b1..b11)`"
        );
        assert_eq!(
            LineAndColumn::from(offset_tracker.at(query, BytePosition::from(1)).unwrap()),
            LineAndColumn::new(1, 2).unwrap()
        );
    }

    /// Lexes `text` on a thread with a 2 MiB stack (Rust's default for spawned threads), so that
    /// the result does not depend on the test runner's stack size (`RUST_MIN_STACK`).
    fn lex_on_small_stack(text: String) -> Vec<String> {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let mut tracker = LineOffsetTracker::default();
                PartiqlLexer::new(&text, &mut tracker)
                    .map(|t| match t {
                        Ok((s, tok, e)) => format!("{s:?}..{e:?} {}", tok_len(&tok)),
                        Err(e) => format!("error {e}"),
                    })
                    .collect()
            })
            .expect("spawn")
            .join()
            .expect("lexer thread")
    }

    fn tok_len(tok: &Token<'_>) -> String {
        match tok {
            Token::String(s) => format!("String({})", s.len()),
            Token::QuotedIdent(s) => format!("QuotedIdent({})", s.len()),
            Token::QuotedAtIdentifier(s) => format!("QuotedAtIdentifier({})", s.len()),
            t => t.to_string(),
        }
    }

    /// A long quoted token (string literal or quoted identifier) lexes on a 2 MiB stack in a
    /// debug build: the lexer's stack use does not grow with the token's length.
    #[test]
    fn long_quoted_tokens_lex_on_a_small_stack() {
        const N: usize = 60_000;
        let a = "a".repeat(N);
        let span = |len: usize, tok: &str| format!("ByteOffset(0)..ByteOffset({len}) {tok}({N})");
        let cases = [
            (format!("'{a}'"), span(N + 2, "String")),
            (format!("'{}'", "''".repeat(N / 2)), span(N + 2, "String")),
            (
                format!("'{}'", "\u{e9}".repeat(N / 2)),
                span(N + 2, "String"),
            ),
            (format!("\"{a}\""), span(N + 2, "QuotedIdent")),
            (
                format!("\"{}\"", "\"\"".repeat(N / 2)),
                span(N + 2, "QuotedIdent"),
            ),
            (format!("@\"{a}\""), span(N + 3, "QuotedAtIdentifier")),
        ];
        for (text, expected) in cases {
            assert_eq!(lex_on_small_stack(text), [expected]);
        }
        // Unterminated: one error spanning to the end of the input.
        for (text, len) in [
            (format!("'{a}"), N + 1),
            (format!("\"{a}"), N + 1),
            (format!("@\"{a}"), N + 2),
        ] {
            let toks = lex_on_small_stack(text);
            assert_eq!(toks.len(), 1);
            let tok = &toks[0];
            let shown = || format!("{}...{}", &tok[..60], &tok[tok.len() - 40..]);
            assert!(
                tok.starts_with("error Lexing error: invalid input"),
                "{}",
                shown()
            );
            assert!(tok.ends_with(&format!("at `(b0..b{len})`")), "{}", shown());
        }
    }

    /// A 60,000-character string literal parses on a 2 MiB stack in a debug build.
    #[test]
    fn long_string_literal_parses_on_a_small_stack() {
        let text = format!("SELECT '{}' AS x FROM t", "a".repeat(60_000));
        let ok = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || crate::Parser::default().parse(&text).is_ok())
            .expect("spawn")
            .join()
            .expect("parser thread");
        assert!(ok);
    }

    /// Lexes `text` on a thread with a 2 MiB stack, like `lex_on_small_stack`, and summarizes
    /// each result as `start..end Token`, with long payloads shown by their length, plus the
    /// number of lines the lexer recorded.
    fn lex_summary_on_small_stack(text: String) -> (Vec<String>, usize) {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let mut tracker = LineOffsetTracker::default();
                let toks = PartiqlLexer::new(&text, &mut tracker)
                    .map(|t| match t {
                        Ok((ByteOffset(s), tok, ByteOffset(e))) => {
                            format!("{s}..{e} {}", tok_summary(&tok))
                        }
                        Err(ParseError::LexicalError(l)) => {
                            format!("{}..{} {:?}", l.location.start, l.location.end, l.inner)
                        }
                        Err(e) => format!("unexpected {e:?}"),
                    })
                    .collect();
                (toks, tracker.num_lines())
            })
            .expect("spawn")
            .join()
            .expect("lexer thread")
    }

    fn tok_summary(tok: &Token<'_>) -> String {
        match tok {
            Token::Int(s) => format!("Int({})", s.len()),
            Token::Real(s) => format!("Real({})", s.len()),
            Token::ExpReal(s) => format!("ExpReal({})", s.len()),
            Token::CommentBlock(s) => format!("CommentBlock({})", s.len()),
            Token::EmbeddedDoc(s) => format!("EmbeddedDoc({})", s.len()),
            Token::UnquotedIdent(s) => format!("UnquotedIdent({})", s.len()),
            t => t.to_string(),
        }
    }

    /// Asserts that each `(text, tokens)` case lexes, on a 2 MiB stack, to `tokens` on one line.
    fn assert_lexes_on_small_stack(cases: Vec<(String, Vec<String>)>) {
        for (text, expected) in cases {
            let head = text.chars().take(12).collect::<String>();
            assert_eq!(
                lex_summary_on_small_stack(text),
                (expected, 1),
                "input starting {head:?}"
            );
        }
    }

    const LONG: usize = 60_000;

    /// A long number literal (integer, decimal or exponent form) lexes on a 2 MiB stack in a
    /// debug build: the lexer's stack use does not grow with the number's length.
    #[test]
    fn long_number_literals_lex_on_a_small_stack() {
        const N: usize = LONG;
        let d = "1".repeat(N);
        let t = |s: &[&str]| s.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let cases = vec![
            (d.clone(), t(&[&format!("0..{N} Int({N})")])),
            (
                format!("{d}.{d}"),
                t(&[&format!("0..{} Real({})", 2 * N + 1, 2 * N + 1)]),
            ),
            (
                format!(".{d}"),
                t(&[&format!("0..{} Real({})", N + 1, N + 1)]),
            ),
            (
                format!("{d}."),
                t(&[&format!("0..{} Real({})", N + 1, N + 1)]),
            ),
            (
                format!("{d}e{d}"),
                t(&[&format!("0..{} ExpReal({})", 2 * N + 1, 2 * N + 1)]),
            ),
            (
                format!("{d}.{d}E-{d}"),
                t(&[&format!("0..{} ExpReal({})", 3 * N + 3, 3 * N + 3)]),
            ),
            (
                format!(".{d}e+{d}"),
                t(&[&format!("0..{} ExpReal({})", 2 * N + 3, 2 * N + 3)]),
            ),
            (
                format!("1e{d}"),
                t(&[&format!("0..{} ExpReal({})", N + 2, N + 2)]),
            ),
            // An exponent marker without digits is not part of the number.
            (
                format!("{d}e"),
                t(&[
                    &format!("0..{N} Int({N})"),
                    &format!("{N}..{} UnquotedIdent(1)", N + 1),
                ]),
            ),
            (
                format!("{d}.e+"),
                t(&[
                    &format!("0..{} Real({})", N + 1, N + 1),
                    &format!("{}..{} UnquotedIdent(1)", N + 1, N + 2),
                    &format!("{}..{} +", N + 2, N + 3),
                ]),
            ),
            (
                format!("{d}.{d}.{d}"),
                t(&[
                    &format!("0..{} Real({})", 2 * N + 1, 2 * N + 1),
                    &format!("{}..{} Real({})", 2 * N + 1, 3 * N + 2, N + 1),
                ]),
            ),
            // A multi-byte character right after the digits.
            (
                format!("{d}\u{e9}"),
                t(&[
                    &format!("0..{N} Int({N})"),
                    &format!("b{N}..b{} InvalidInput(\"\u{e9}\")", N + 2),
                ]),
            ),
            (
                format!("\u{e9}{d}"),
                t(&[
                    "b0..b2 InvalidInput(\"\u{e9}\")",
                    &format!("2..{} Int({N})", N + 2),
                ]),
            ),
        ];
        assert_lexes_on_small_stack(cases);
    }

    /// A long block comment lexes on a 2 MiB stack in a debug build: the lexer's stack use does
    /// not grow with the comment's length, its nesting depth or the characters in it.
    #[test]
    fn long_block_comments_lex_on_a_small_stack() {
        const N: usize = LONG;
        let t = |s: &[&str]| s.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let comment = |body: String| {
            let len = body.len() + 4;
            (
                format!("/*{body}*/"),
                t(&[&format!("0..{len} CommentBlock({len})")]),
            )
        };
        let cases = vec![
            comment("a".repeat(N)),
            comment("\u{e9}".repeat(N)),
            comment("*".repeat(N)),
            comment("/a".repeat(N)),
            comment("a*".repeat(N)),
            comment(format!("{}{}", "/*".repeat(N), "*/".repeat(N))),
            (
                format!("x /*{}*/ y", "\u{e9}a".repeat(N)),
                t(&[
                    "0..1 UnquotedIdent(1)",
                    &format!("2..{} CommentBlock({})", 3 * N + 6, 3 * N + 4),
                    &format!("{}..{} UnquotedIdent(1)", 3 * N + 7, 3 * N + 8),
                ]),
            ),
            // Unterminated: the error spans to the end of the input, and lexing resumes after
            // the opening `/*`, as for a short comment.
            (
                format!("/*{}", "a".repeat(N)),
                t(&[
                    &format!("b0..b{} UnterminatedComment", N + 2),
                    &format!("2..{} UnquotedIdent({N})", N + 2),
                ]),
            ),
        ];
        assert_lexes_on_small_stack(cases);
        // Newlines inside the comment are recorded.
        for nl in ["\n", "\r\n", "\u{2028}", "\u{85}"] {
            let body = format!("a{nl}").repeat(N);
            let len = body.len() + 4;
            assert_eq!(
                lex_summary_on_small_stack(format!("/*{body}*/")),
                (vec![format!("0..{len} CommentBlock({len})")], N + 1),
                "newline {nl:?}"
            );
        }
    }

    /// A long embedded doc (backtick literal) lexes on a 2 MiB stack in a debug build: the
    /// lexer's stack use does not grow with the doc's length or with a run of backticks.
    #[test]
    fn long_embedded_docs_lex_on_a_small_stack() {
        const N: usize = LONG;
        let t = |s: &[&str]| s.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        let a = "a".repeat(N);
        let ticks = |k: usize| "`".repeat(k);
        let doc = |text: String, len: usize, value: usize| {
            (text, t(&[&format!("0..{len} EmbeddedDoc({value})")]))
        };
        let cases = vec![
            doc(format!("`{a}`"), N + 2, N),
            doc(format!("`{}`", "\u{e9}".repeat(N)), 2 * N + 2, 2 * N),
            doc(format!("`{}`", "'\"/*".repeat(N)), 4 * N + 2, 4 * N),
            // Backticks inside a doc fenced by a longer run of backticks.
            doc(format!("```{a}`{a}```"), 2 * N + 7, 2 * N + 1),
            doc(format!("```{a}``{a}```"), 2 * N + 8, 2 * N + 2),
            // Long fences.
            doc(
                format!("{}a{}", ticks(2 * N + 1), ticks(2 * N + 1)),
                4 * N + 3,
                1,
            ),
            // An even run of backticks is an empty doc.
            doc(ticks(2 * N), 2 * N, 0),
            doc(format!("`{}`", "``".repeat(N)), 2 * N + 2, 0),
            (
                format!("SELECT `{a}` FROM t"),
                t(&[
                    "0..6 SELECT",
                    &format!("7..{} EmbeddedDoc({N})", N + 9),
                    &format!("{}..{} FROM", N + 10, N + 14),
                    &format!("{}..{} UnquotedIdent(1)", N + 15, N + 16),
                ]),
            ),
            // Unterminated: the error spans to the end of the input, and lexing resumes after
            // the opening backtick, as for a short doc.
            (
                format!("`{a}"),
                t(&[
                    &format!("b0..b{} UnterminatedDocLiteral", N + 1),
                    &format!("1..{} UnquotedIdent({N})", N + 1),
                ]),
            ),
            (
                ticks(2 * N + 1),
                t(&[&format!("b0..b{} UnterminatedDocLiteral", 2 * N + 1)]),
            ),
        ];
        assert_lexes_on_small_stack(cases);
        // Newlines inside the doc are recorded.
        for nl in ["\n", "\r\n", "\u{2028}", "\u{85}"] {
            let body = format!("a{nl}").repeat(N);
            let len = body.len() + 2;
            assert_eq!(
                lex_summary_on_small_stack(format!("`{body}`")),
                (vec![format!("0..{len} EmbeddedDoc({})", len - 2)], N + 1),
                "newline {nl:?}"
            );
        }
    }

    /// A query with a long number, block comment and embedded doc parses on a 2 MiB stack in a
    /// debug build.
    #[test]
    fn long_number_comment_and_doc_parse_on_a_small_stack() {
        let z = "0".repeat(LONG);
        let text = format!(
            "SELECT {z}7 AS w, 1.{z}5 AS v, {z}1.{z}5e3 AS x, `{}` AS y /* {} */ FROM t",
            "a".repeat(LONG),
            "a".repeat(LONG)
        );
        let errors = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                crate::Parser::default()
                    .parse(&text)
                    .err()
                    .map(|e| format!("{:?}", e.errors))
            })
            .expect("spawn")
            .join()
            .expect("parser thread");
        assert_eq!(errors, None);
    }

    #[test]
    fn unterminated_ion_comment() {
        let query = r" `/*12345678`";
        let mut offset_tracker = LineOffsetTracker::default();
        let ion_lexer = EmbeddedDocLexer::new(query, &mut offset_tracker);
        let toks: Result<Vec<_>, Spanned<LexError<'_>, ByteOffset>> = ion_lexer.collect();
        // ion is not eagerly parsed, so unterminated ion does not cause a lex/parse error
        assert!(toks.is_ok());
    }
}
