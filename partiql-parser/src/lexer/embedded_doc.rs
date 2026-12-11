use crate::error::LexError;
use crate::lexer::{bump_text_run, SpannedResult};
use logos::{Logos, Span};
use partiql_common::syntax::line_offset_tracker::LineOffsetTracker;
use partiql_common::syntax::location::ByteOffset;

/// An embedded Doc string (e.g. `[{a: 1}, {b: 2}]`) with [`ByteOffset`] span
/// relative to lexed source.
///
///  Note:
/// - The lexer parses the embedded Doc value enclosed in backticks.
/// - The returned string *does not* include the backticks
/// - The returned `ByteOffset` span *does* include the backticks
type EmbeddedDocStringResult<'input> = SpannedResult<&'input str, ByteOffset, LexError<'input>>;

/// Tokens used to parse Doc literals embedded in backticks (\`).
///
/// Embedded values are prefixed and suffixed with a matching odd number of backticks (e.g.,
/// `foo`, ```foo```, `````foo`````, etc.) in order to allow embedded backticks.
///
/// No token is a logos `skip` (a skipped token makes logos call its lexing function again from
/// inside the current call), and no token is a regex loop over bytes: [`EmbeddedDocLexer`]
/// passes over [`Text`](EmbeddedDocToken::Text) itself, and callbacks scan runs of text and of
/// backticks.
#[derive(Logos, Debug, Clone, PartialEq)]
enum EmbeddedDocToken {
    // Things that aren't newlines or backticks: a run of characters other than those and
    // `/*'"` (`[^/*'"`\r\n\u0085\u2028\u2029]+`, scanned by `bump_text_run`). `/`, `*`, `'`
    // and `"` mean nothing inside a doc and are not tokens here: each one is an error token that
    // `next_internal` passes over. They end a run only so that the tokens, and so the spans,
    // stay the same as with the skip regex this replaces.
    #[regex(r#"[^/*'"`\r\n\u0085\u2028\u2029]"#, |lex| bump_text_run(lex, b"/*'\"`"))]
    Text,

    // Skip newlines, but record their position.
    // For line break recommendations,
    //   see https://www.unicode.org/standard/reports/tr13/tr13-5.html
    #[regex(r"(([\r])?[\n])|\u0085|\u2028|\u2029")]
    Newline,

    // An embed open/close tag is a (greedily-captured) odd-number of backticks
    // (`` `(``)* ``, scanned by `odd_backticks_rest`)
    #[token("`", odd_backticks_rest)]
    Embed,
}

/// Bumps `lex`, which has matched one backtick, over the rest of the longest odd-length run of
/// backticks there, as the regex `` `(``)* `` would match it: for a run of even length, the last
/// backtick is left for the next token. A loop, not a regex, for the reason given at
/// [`bump_text_run`].
fn odd_backticks_rest<'s>(lex: &mut logos::Lexer<'s, EmbeddedDocToken>) {
    let more = backticks_rest(lex.remainder());
    lex.bump(more - more % 2);
}

/// The number of backticks at the start of `rest`.
pub(crate) fn backticks_rest(rest: &str) -> usize {
    rest.bytes().take_while(|&b| b == b'`').count()
}

/// A Lexer for Doc literals embedded in backticks (\`) that returns the parsed [`EmbeddedDocStringResult`]
///
/// Embedded values are prefixed and suffixed with a matching odd number of backticks (e.g.,
/// `foo`, ```foo```, `````foo`````, etc.) in order to allow embedded backticks.
pub struct EmbeddedDocLexer<'input, 'tracker> {
    /// Wrap a logos-generated lexer
    lexer: logos::Lexer<'input, EmbeddedDocToken>,
    tracker: &'tracker mut LineOffsetTracker,
}

impl<'input, 'tracker> EmbeddedDocLexer<'input, 'tracker> {
    /// Creates a new embedded Doc lexer over `input` text.
    #[inline]
    pub fn new(input: &'input str, tracker: &'tracker mut LineOffsetTracker) -> Self {
        EmbeddedDocLexer {
            lexer: EmbeddedDocToken::lexer(input),
            tracker,
        }
    }

    /// Parses a single embedded Doc value, quoted between backticks (`), and returns it
    fn next_internal(&mut self) -> Option<EmbeddedDocStringResult<'input>> {
        // Text before the opening backticks is skipped. `PartiqlLexer` always passes input that
        // starts at the opening backtick, so this loop runs only when `EmbeddedDocLexer` is
        // called directly on other input.
        let next_token = loop {
            match self.lexer.next() {
                Some(Ok(EmbeddedDocToken::Text)) => {}
                next => break next,
            }
        };
        match next_token {
            Some(Ok(EmbeddedDocToken::Embed)) => {
                let Span {
                    start: b_start,
                    end: b_end,
                } = self.lexer.span();
                let start_quote_len = b_end - b_start;
                loop {
                    let next_tok = self.lexer.next();
                    match next_tok {
                        Some(Ok(EmbeddedDocToken::Newline)) => {
                            // track the newline, and keep accumulating
                            self.tracker.record(self.lexer.span().end.into());
                        }
                        Some(Ok(EmbeddedDocToken::Embed)) => {
                            let Span {
                                start: e_start,
                                end: e_end,
                            } = self.lexer.span();
                            let end_quote_len = e_end - e_start;
                            if end_quote_len >= start_quote_len {
                                let backup = end_quote_len - start_quote_len;
                                let (str_start, str_end) =
                                    (b_start + start_quote_len, e_end - end_quote_len);
                                let doc_value = &self.lexer.source()[str_start..str_end];

                                return Some(Ok((
                                    b_start.into(),
                                    doc_value,
                                    (e_end - backup).into(),
                                )));
                            }
                        }
                        Some(_) => {
                            // just consume all other tokens
                        }
                        None => {
                            // TODO: lexing resumes right after the opening backticks, so a run of
                            // unterminated docs lexes in quadratic time; it should take time
                            // linear in the input's length.
                            let Span { end, .. } = self.lexer.span();
                            return Some(Err((
                                b_start.into(),
                                LexError::UnterminatedDocLiteral,
                                end.into(),
                            )));
                        }
                    }
                }
            }
            _ => None,
        }
    }
}

impl<'input> Iterator for EmbeddedDocLexer<'input, '_> {
    type Item = EmbeddedDocStringResult<'input>;

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        self.next_internal()
    }
}
