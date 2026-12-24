use crate::error::LexError;
use crate::lexer::{PartiqlLexer, Spanned, Token};
use crate::nesting::Nesting;
use partiql_common::syntax::location::ByteOffset;
use std::collections::VecDeque;

/// A [`Token`] and its associated `&str` slice; buffered from the lexer for parsing/matching.
pub(crate) type BufferedToken<'input> = (Spanned<Token<'input>, ByteOffset>, &'input str);

/// A minimal pratt-style parser base over [`Token`]s
pub(crate) struct TokenParser<'input, 'tracker> {
    lexer: PartiqlLexer<'input, 'tracker>,
    buffered: VecDeque<BufferedToken<'input>>,
    consumed_c: usize,
    /// Checked for each token as it is lexed, so before the preprocessor and the parser recurse.
    nesting: Nesting,
    /// A lexing error met while peeking ahead, kept until a [`consume`](Self::consume) reaches
    /// it, so that a look-ahead cannot drop it.
    error: Option<Spanned<LexError<'input>, ByteOffset>>,
}

const TOKEN_BUFFER_INIT_CAPACITY: usize = 20;

impl<'input, 'tracker> TokenParser<'input, 'tracker> {
    pub fn new(lexer: PartiqlLexer<'input, 'tracker>) -> Self {
        Self {
            lexer,
            buffered: VecDeque::with_capacity(TOKEN_BUFFER_INIT_CAPACITY),
            consumed_c: 0,
            nesting: Nesting::default(),
            error: None,
        }
    }

    /// Consume the least-recently buffered [`Token`], buffering one first if necessary.
    #[inline]
    pub fn consume(&mut self) -> Option<Result<(), Spanned<LexError<'input>, ByteOffset>>> {
        match self.buffer(1, true) {
            Some(Ok(())) => {
                self.consumed_c += 1;
                Some(Ok(()))
            }
            other => other,
        }
    }

    #[inline]
    /// Unconsume the most-recently consumed [`Token`]. Never buffers new tokens.
    pub fn unconsume(&mut self) {
        self.consumed_c = self.consumed_c.saturating_sub(1);
    }

    /// Unbuffer and return the least-recently consumed [`Token`]. Never buffers new tokens.
    #[inline]
    pub fn flush_first(&mut self) -> Option<BufferedToken<'input>> {
        self.consumed_c = self.consumed_c.saturating_sub(1);
        self.buffered.pop_front()
    }

    /// Unbuffer and return all consumed [`Token`]s. Never buffers new tokens.
    #[inline]
    pub fn flush(&mut self) -> Vec<BufferedToken<'input>> {
        self.flush_from(0)
    }

    /// The number of consumed [`Token`]s still buffered; a mark for [`flush_from`](Self::flush_from).
    #[inline]
    pub fn consumed(&self) -> usize {
        self.consumed_c
    }

    /// Unbuffer and return the consumed [`Token`]s after the first `mark`, which stay
    /// buffered. Never buffers new tokens.
    #[inline]
    pub fn flush_from(&mut self, mark: usize) -> Vec<BufferedToken<'input>> {
        debug_assert!(
            mark <= self.consumed_c,
            "mark {mark} past the consumed tokens"
        );
        let len = std::mem::replace(&mut self.consumed_c, mark);
        self.buffered.drain(mark..len).collect()
    }

    /// Unbuffer and return the most-recently consumed [`Token`]. Never buffers new tokens.
    #[inline]
    pub fn flush_last(&mut self) -> Option<BufferedToken<'input>> {
        let last = self.consumed_c.checked_sub(1)?;
        self.consumed_c = last;
        self.buffered.remove(last)
    }

    /// Rebuffer a [`flush_last`](Self::flush_last)ed [`Token`] as the most-recently consumed one.
    #[inline]
    pub fn unflush_last(&mut self, tok: BufferedToken<'input>) {
        self.buffered.insert(self.consumed_c, tok);
        self.consumed_c += 1;
    }

    /// Matches `target` against the least-recently buffered [`Token`], buffering one first if necessary.
    ///
    /// If there are no tokens to buffer or the match fails, returns [`Err`].
    #[inline]
    pub fn expect(
        &mut self,
        target: &Token<'_>,
    ) -> Result<(), Spanned<LexError<'input>, ByteOffset>> {
        match self.peek_n(0) {
            Some(((_, tok, _), _)) if target == tok => {
                self.consumed_c += 1;
                Ok(())
            }
            _ => Err((0.into(), LexError::Unknown, 0.into())),
        }
    }

    /// Returns a reference to the `i`th least-recently buffered [`Token`], buffering up to `i` [`Token`]s
    /// first if necessary.
    #[inline]
    pub fn peek_n(&mut self, i: usize) -> Option<&BufferedToken<'input>> {
        let _ = self.buffer(i + 1, false);
        self.get(i)
    }

    /// Returns a reference to the `i`th least-recently buffered [`Token`] or None if `i` [`Token`]s
    /// haven't been buffered.
    #[inline]
    fn get(&mut self, i: usize) -> Option<&BufferedToken<'input>> {
        self.buffered.get(self.consumed_c + i)
    }

    /// Buffer [`Token`]s until `upto` are buffered; if at least `upto` are already buffered,
    /// this is a no-op.
    ///
    /// A lexing error stops the buffering and is returned; it is also kept and returned again
    /// by later calls that need more tokens, until a call with `take_error` returns it.
    #[inline]
    fn buffer(
        &mut self,
        upto: usize,
        take_error: bool,
    ) -> Option<Result<(), Spanned<LexError<'input>, ByteOffset>>> {
        while upto > self.buffered.len() - self.consumed_c {
            if self.error.is_some() {
                return if take_error {
                    self.error.take().map(Err)
                } else {
                    self.error.clone().map(Err)
                };
            }
            let next = match self.lexer.next_internal()? {
                Ok((start, tok, end)) => match self.nesting.observe(&tok) {
                    Ok(()) => Ok((start, tok, end)),
                    Err(e) => Err((start, e, end)),
                },
                Err(e) => Err(e),
            };
            match next {
                Ok(tok) => self.buffered.push_back((tok, self.lexer.slice())),
                Err(e) => {
                    if !take_error {
                        self.error = Some(e.clone());
                    }
                    return Some(Err(e));
                }
            }
        }
        Some(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_common::syntax::line_offset_tracker::LineOffsetTracker;

    // A lexing error met while peeking is kept: the tokens before it are still consumed in
    // order, and the error is returned by the consume that reaches it, once.
    #[test]
    fn peek_past_error_keeps_it_for_consume() {
        let mut tracker = LineOffsetTracker::default();
        let mut parser = TokenParser::new(PartiqlLexer::new("a b # c", &mut tracker));
        assert!(parser.peek_n(0).is_some());
        assert!(parser.peek_n(1).is_some());
        // peeking past the error returns no token and does not drop the error
        assert!(parser.peek_n(2).is_none());
        assert!(parser.peek_n(3).is_none());
        assert!(matches!(parser.consume(), Some(Ok(()))));
        assert!(matches!(parser.consume(), Some(Ok(()))));
        assert!(matches!(
            parser.consume(),
            Some(Err((_, LexError::InvalidInput(_), _)))
        ));
        // returned once; the lexer then goes on after the bad input
        assert!(matches!(parser.consume(), Some(Ok(()))));
    }
}
