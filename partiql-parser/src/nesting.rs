// Copyright Amazon.com, Inc. or its affiliates.

//! Measures how deeply a `PartiQL` query nests and how long its chains of operators are, from
//! its tokens, before anything recurses on it.

use crate::error::LexError;
use crate::lexer::{ends_operand, Token};

/// The most levels a query may nest. These are levels: an open bracket of any kind, an open
/// `CASE`, an open `MAP<`, a `SELECT`, `PIVOT` or `MATCH` in brackets, and an operator, `IS`
/// included, whose right operand is open. A deeper query is a parse error,
/// [`LexicalError::NestingTooDeep`](crate::LexicalError::NestingTooDeep).
///
/// The passes over a query recurse per level, so the limit bounds the stack they use. A chain
/// such as `a + b + c` or `a AND b AND c` is one level however long it is, as the right operand
/// of each operator ends at the next one. [`MAX_CHAIN`] limits its length.
///
/// A later version may raise this limit. That is not a breaking change.
pub const MAX_NESTING: usize = 200;

/// The longest chain of operators, such as the `AND`s of `a AND b AND c` or the `UNION`s of
/// `q UNION r UNION s`. A longer one is a parse error,
/// [`LexicalError::ChainTooLong`](crate::LexicalError::ChainTooLong).
///
/// A chain is a tree as deep as the chain is long: the first operator is in the left operand of
/// the second, and so on. The limit is on the stack that the passes over that tree use. An
/// operator counts as 1, a `UNION` as 6, and a `JOIN`, a comma in `FROM`, an `INTERSECT` and an
/// `EXCEPT` as 24, so at most 256 joins fit. Each level of nesting around a chain or in its operands
/// counts as 24 too, so a chain in brackets is shorter, as is one of joins with a comparison in
/// `ON`.
///
/// A later version may raise this limit or count an operator as less. That is not a breaking
/// change.
pub const MAX_CHAIN: usize = 6_144;

/// What a join or a set operator other than `UNION` counts as in a chain: the passes over a
/// query use more stack for one than for an operator of an expression.
const HEAVY: usize = 24;

/// What a `UNION` counts as in a chain, for the same reason.
const UNION: usize = 6;

/// What a level of nesting counts as in a chain, for the same reason.
const NESTED: usize = 24;

// `error.rs` and the doc of `MAX_CHAIN` name the limits these give
const _: () = assert!(UNION == 6 && HEAVY == 24);

/// What opened a level of nesting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    /// The outermost level, which is always open.
    Statement,
    Paren,
    /// `[`, and the graph edge brackets such as `-[`. Any token that starts with `]` closes it,
    /// as the lexer reads `a[1]-2` with the token `]-`.
    Square,
    Curly,
    Bag,
    Case,
    /// A query or a graph match in brackets, which ends where the brackets do.
    Query,
    /// An operator whose right operand is open.
    Operator(Precedence),
}

/// How tightly an operator binds, the tightest first, as the grammar has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Precedence {
    Sign,
    Power,
    Product,
    Sum,
    Concat,
    /// `IN`, `LIKE`, `BETWEEN` and `OVERLAPS`.
    Range,
    Order,
    Equality,
    Is,
    Not,
    And,
    Or,
    /// `MAP<`, whose arguments are its right operand up to the `>`.
    MapType,
    Join,
    /// `UNION`, and [`SetOp`](Self::SetOp) for the other set operators, with which it chains.
    Union,
    SetOp,
}

#[derive(Debug, Clone, Copy)]
struct Open {
    level: Level,
    /// The chain in what this level continues: an operator's left operand, or the `x` of `x[1]`.
    before: usize,
    /// The longest chain in the parts of this level that have ended.
    inside: usize,
    /// What this operator counts as in a chain.
    links: usize,
    /// Whether the query of this level is in its `FROM`, where a comma is a join.
    from: bool,
    /// Whether the next `AND` is the one of this `BETWEEN`.
    between: bool,
}

impl Open {
    fn new(level: Level) -> Self {
        Open {
            level,
            before: 0,
            inside: 0,
            links: 0,
            from: false,
            between: false,
        }
    }
}

/// The nesting and the chains at the last token recorded.
#[derive(Debug)]
pub(crate) struct Nesting {
    /// The open levels, innermost last. The first is [`Level::Statement`].
    open: Vec<Open>,
    /// The longest chain in the operand that ends at the last token.
    chain: usize,
    /// The longest chain so far.
    longest: usize,
    last: Last,
}

/// What the last token was, comments aside.
#[derive(Debug, Clone, Copy, Default)]
struct Last {
    /// Whether it ends an operand, so that a `-` after it is binary.
    operand: bool,
    /// Whether it is `MAP`, so that a `<` after it opens a type.
    map: bool,
    /// Whether it is a `JOIN` or a comma, so that a `LATERAL` after it is of the same join.
    join: bool,
}

impl Default for Nesting {
    fn default() -> Self {
        Nesting {
            open: vec![Open::new(Level::Statement)],
            chain: 0,
            longest: 0,
            last: Last::default(),
        }
    }
}

impl Nesting {
    /// Records the next token of the query. Fails at the token that takes the query past
    /// [`MAX_NESTING`] or [`MAX_CHAIN`].
    pub(crate) fn observe(&mut self, tok: &Token<'_>) -> Result<(), LexError<'static>> {
        self.record(tok);
        if self.depth() > MAX_NESTING {
            Err(LexError::NestingTooDeep)
        } else if self.longest > MAX_CHAIN {
            Err(LexError::ChainTooLong)
        } else {
            Ok(())
        }
    }

    fn depth(&self) -> usize {
        self.open.len() - 1
    }

    fn record(&mut self, tok: &Token<'_>) {
        let last = std::mem::take(&mut self.last);
        match tok {
            Token::OpenParen => self.open(Level::Paren),
            Token::OpenSquare
            | Token::MinusLeftBracket
            | Token::TildeLeftBracket
            | Token::LeftArrowBracket
            | Token::LeftArrowTildeBracket => self.open(Level::Square),
            Token::OpenCurly => self.open(Level::Curly),
            Token::OpenDblAngle => self.open(Level::Bag),
            Token::Case => self.open(Level::Case),
            Token::CloseParen => self.close(Level::Paren),
            Token::CloseSquare
            | Token::RightBracketMinus
            | Token::RightBracketTilde
            | Token::BracketRightArrow
            | Token::BracketTildeRightArrow => self.close(Level::Square),
            Token::CloseCurly => self.close(Level::Curly),
            // The end of a bag, or of both types in `MAP<INT, MAP<INT, INT>>`
            Token::CloseDblAngle => {
                if self.end_map_type() {
                    self.end_map_type();
                } else {
                    self.close(Level::Bag);
                }
            }
            Token::End => self.close(Level::Case),
            Token::Select | Token::Pivot | Token::Match => {
                self.end_part(Precedence::Join);
                // `SELECT .. UNION SELECT ..` is two queries side by side
                if !matches!(
                    self.innermost().level,
                    Level::Statement | Level::Query | Level::Operator(_)
                ) {
                    self.open(Level::Query);
                }
            }
            Token::From => self.end_part(Precedence::Join).from = true,
            Token::Where | Token::Group | Token::Having => {
                self.end_part(Precedence::Join).from = false;
            }
            Token::Order | Token::Limit | Token::Offset => {
                let query = self.end_part(Precedence::Join);
                query.from = false;
                // It is of the whole union, so the next one is not in the same chain
                if query.level == Level::Operator(Precedence::Union) {
                    query.level = Level::Operator(Precedence::SetOp);
                }
            }
            // In a bracket it is an error, and ends nothing
            Token::Semicolon => {
                if self.end_part(Precedence::SetOp).level == Level::Statement {
                    *self = Self::default();
                }
            }
            Token::Comma => {
                self.end_operands(|open| open <= Precedence::Or);
                let around = self.innermost();
                if around.from || around.level == Level::Operator(Precedence::Join) {
                    self.chain(Precedence::Join, HEAVY);
                } else {
                    self.end_part(Precedence::Or);
                }
                self.last.join = true;
            }
            // What follows is beside what precedes, not in an operand of it
            Token::Colon | Token::When | Token::Then | Token::Else | Token::On => {
                self.end_part(Precedence::Or);
            }
            Token::Join => {
                self.chain(Precedence::Join, HEAVY);
                self.last.join = true;
            }
            Token::Lateral if last.join => {}
            Token::Lateral => self.chain(Precedence::Join, HEAVY),
            Token::Union => {
                let before = self.end_part(Precedence::Join).level;
                let links = match before {
                    Level::Operator(Precedence::SetOp) => HEAVY,
                    _ => UNION,
                };
                self.set_operator(Precedence::Union, links);
            }
            // This counts the `EXCEPT` of `EXPORT ALL SINGLETONS EXCEPT (a)` too, of which a graph
            // table has only one
            Token::Except | Token::Intersect => self.set_operator(Precedence::SetOp, HEAVY),
            Token::Or => self.chain(Precedence::Or, 1),
            Token::And => {
                self.end_operands(|open| open < Precedence::Range);
                if self.innermost().between {
                    self.end_part(Precedence::Concat).between = false;
                } else {
                    self.chain(Precedence::And, 1);
                }
            }
            // `x NOT IN y`: the operator is `IN`
            Token::Not if last.operand => {}
            Token::Not => self.open_operator(Precedence::Not, 1),
            Token::Is => self.nest(Precedence::Is),
            Token::Equal | Token::EqualEqual | Token::BangEqual | Token::LessGreater => {
                self.chain(Precedence::Equality, 1);
            }
            Token::Map => self.last.map = true,
            Token::LessThan if last.map => self.open_operator(Precedence::MapType, 1),
            Token::GreaterThan if self.end_map_type() => {}
            Token::LessThan | Token::LessEqual | Token::GreaterThan | Token::GreaterEqual => {
                self.chain(Precedence::Order, 1);
            }
            Token::In | Token::Like | Token::Overlaps(_) => self.nest(Precedence::Range),
            Token::Between => {
                self.nest(Precedence::Range);
                self.innermost().between = true;
            }
            Token::DblPipe | Token::Ampersand => self.chain(Precedence::Concat, 1),
            Token::Plus | Token::Minus if last.operand => self.chain(Precedence::Sum, 1),
            Token::Plus | Token::Minus => self.open_operator(Precedence::Sign, 1),
            // `SELECT *` and `COUNT(*)`
            Token::Star if !last.operand => {}
            Token::Star | Token::Slash | Token::Percent => self.chain(Precedence::Product, 1),
            Token::Caret => self.chain(Precedence::Power, 1),
            Token::CommentBlock(_) | Token::CommentLine(_) => self.last = last,
            // The other names, which the lexer does not need to know as operands
            Token::UnquotedAtIdentifier(_)
            | Token::QuotedAtIdentifier(_)
            | Token::Simple(_)
            | Token::Over(_)
            | Token::Partition(_)
            | Token::To(_) => self.last.operand = true,
            _ => self.last.operand = ends_operand(tok),
        }
    }

    fn innermost(&mut self) -> &mut Open {
        self.open.last_mut().expect("the statement")
    }

    fn open(&mut self, level: Level) {
        let before = std::mem::take(&mut self.chain);
        self.open.push(Open {
            before,
            ..Open::new(level)
        });
    }

    /// Ends the innermost `level` and what is open in it. A token that closes nothing is left
    /// for the parser to report.
    fn close(&mut self, level: Level) {
        self.end_part(Precedence::SetOp);
        for level in [Level::Query, level] {
            if self.innermost().level == level {
                self.end_innermost();
            }
        }
        self.last.operand = true;
    }

    /// Ends the innermost open `MAP<` of this level, if there is one.
    fn end_map_type(&mut self) -> bool {
        let mut operators = self.open.iter().rev().map_while(|open| match open.level {
            Level::Operator(precedence) => Some(precedence),
            _ => None,
        });
        if !operators.any(|open| open == Precedence::MapType) {
            return false;
        }
        self.end_part(Precedence::Or);
        self.end_innermost();
        self.last.operand = true;
        true
    }

    /// An operator that the passes over a query handle in a loop when it repeats: the right
    /// operand of the one before it ends.
    fn chain(&mut self, precedence: Precedence, links: usize) {
        self.end_operands(|open| open <= precedence);
        self.open_operator(precedence, links);
    }

    fn set_operator(&mut self, precedence: Precedence, links: usize) {
        self.end_part(Precedence::Join);
        // `SELECT a FROM t UNION SELECT b FROM t`: all of the first query is the left operand
        self.chain = self.chain.max(std::mem::take(&mut self.innermost().inside));
        self.end_operands(|_| true);
        self.open_operator(precedence, links);
    }

    /// An operator that nests when it repeats, as in `a IS NULL IS NULL`.
    fn nest(&mut self, precedence: Precedence) {
        self.end_operands(|open| open < precedence);
        self.open_operator(precedence, 1);
    }

    fn open_operator(&mut self, precedence: Precedence, links: usize) {
        let before = std::mem::take(&mut self.chain);
        self.record_chain(before + links);
        self.open.push(Open {
            before,
            links,
            ..Open::new(Level::Operator(precedence))
        });
    }

    /// Ends a clause or an item of a list, with its operators that bind as tightly as `loosest`
    /// or tighter. Returns the level around it.
    fn end_part(&mut self, loosest: Precedence) -> &mut Open {
        self.end_operands(|open| open <= loosest);
        let chain = std::mem::take(&mut self.chain);
        let around = self.innermost();
        around.inside = around.inside.max(chain);
        around
    }

    /// Ends the right operands of the innermost operators, up to one that `ends` is false for.
    fn end_operands(&mut self, ends: impl Fn(Precedence) -> bool) {
        while let Level::Operator(precedence) = self.innermost().level {
            if !ends(precedence) {
                break;
            }
            self.end_innermost();
        }
    }

    /// Ends the innermost level: it is an operand of what comes next.
    fn end_innermost(&mut self) {
        let level = self.open.pop().expect("a level");
        self.chain = match self.chain.max(level.inside) {
            0 => level.before + level.links,
            inside => (level.before + level.links).max(inside + NESTED),
        };
        self.record_chain(self.chain);
    }

    /// Records a chain at this level, which every open level adds to.
    fn record_chain(&mut self, chain: usize) {
        if chain > 0 {
            self.longest = self.longest.max(chain + NESTED * self.depth());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::PartiqlLexer;
    use partiql_common::syntax::line_offset_tracker::LineOffsetTracker;

    /// The deepest level and the longest chain of `query`.
    fn measure(query: &str) -> (usize, usize) {
        let mut offsets = LineOffsetTracker::default();
        let mut lexer = PartiqlLexer::new(query, &mut offsets);
        let mut nesting = Nesting::default();
        let mut deepest = 0;
        while let Some(token) = lexer.next_internal() {
            let (_, token, _) = token.expect("a token");
            nesting.record(&token);
            deepest = deepest.max(nesting.depth());
        }
        nesting.end_part(Precedence::SetOp);
        assert_eq!(nesting.depth(), 0, "`{query}` closes every level");
        (deepest, nesting.longest)
    }

    #[test]
    fn levels() {
        for (query, expected) in [
            ("a", 0),
            ("[1, [2], {'a': <<(3)>>}]", 4),
            ("[1], [2], (3)", 1),
            ("a[1]-2 + b[3]", 2),
            (
                "(g MATCH (a)-[e]->(b)<-[f]-(c)~[h]~(d)<~[i]~(j)~[k]~>(l))",
                3,
            ),
            ("CASE WHEN a THEN CASE b WHEN c THEN (1) END END", 3),
            // `SELECT` is a level in brackets, once for the queries side by side in them
            ("SELECT 1", 0),
            ("(SELECT 1 UNION SELECT 2)", 3),
            ("(SELECT (SELECT 1) FROM a)", 4),
            ("(SELECT * FROM (SELECT * FROM a))", 4),
            ("SELECT * FROM a WHERE COUNT(*) = 1", 1),
            // An operator is a level until its right operand ends
            ("1 + 2 - 3", 1),
            ("1 + 2 * 3 - 4 * 5", 2),
            ("a = 1 AND b = 2 AND c = 3 OR d < 4", 2),
            ("a OR b AND NOT c = d < e IN f || g + h * i ^ -j", 11),
            ("a - -b", 2),
            ("NOT /* c */ NOT - a", 3),
            ("a NOT IN b AND c NOT LIKE d", 2),
            ("a IS NOT NULL AND b IS NULL", 2),
            ("a IS NULL IS NULL", 2),
            ("a BETWEEN 1 AND 2 AND b BETWEEN 3 AND 4", 2),
            ("a BETWEEN 1 AND 2 BETWEEN 3 AND 4 AND b", 2),
            ("[-a, -b, NOT c, NOT d]", 2),
            ("SELECT 1 FROM a JOIN b ON NOT c JOIN d ON NOT e", 2),
            ("a JOIN (b JOIN (c JOIN d))", 5),
            // Types
            ("CAST(a AS MAP<INT, MAP<INT, MAP<INT, INT> > >)", 4),
            ("<<CAST(a AS MAP<INT, MAP<INT, INT>>), 1>>", 4),
            ("a IS MAP<INT, INT> AND b IS MAP<INT, INT>", 3),
            // The brackets of a string or a comment are not the query's
            ("('((' /* (( */)", 1),
        ] {
            assert_eq!(measure(query).0, expected, "`{query}`");
        }
    }
    #[test]
    fn chains() {
        for (query, expected) in [
            ("a", 0),
            ("a + b", 1),
            ("a + b - c * d", 1 + NESTED),
            ("a * b + c", 2),
            ("a * b * c + d + e", 4),
            ("a = b AND c = d AND e = f", 1 + NESTED + 1),
            ("a = b AND c = d AND e = f AND g AND h", 1 + NESTED + 3),
            // Items side by side do not add up
            ("a IN (b, c) OR a IN (b, c)", 1 + NESTED),
            ("a[1][2][3] + b", 1),
            ("SELECT a, b, c FROM d", 0),
            // An operand adds to the chain it is in
            ("- - a", 1 + NESTED),
            ("a IS NULL IS NULL", 1 + NESTED),
            ("NOT NOT (a + b)", 1 + 3 * NESTED),
            ("(a + b) + c", 1 + NESTED + 1),
            ("a + (b + c)", 1 + 2 * NESTED),
            ("[a + b, c][1] + d", 1 + NESTED + 1),
            ("CASE WHEN a THEN b ELSE c + d END", 1 + NESTED),
            ("CAST(a AS MAP<INT, MAP<INT, INT> >)", 1 + 2 * NESTED),
            // Joins
            ("SELECT * FROM a, b, c", 2 * HEAVY),
            (
                "SELECT * FROM a, b JOIN c ON d + e LEFT CROSS JOIN f",
                3 * HEAVY,
            ),
            ("SELECT * FROM a JOIN f(b, c) ON d", HEAVY),
            ("SELECT * FROM a, LATERAL b JOIN LATERAL c", 2 * HEAVY),
            ("SELECT * FROM a CROSS LATERAL b LEFT LATERAL c", 2 * HEAVY),
            (
                "SELECT * FROM (SELECT b, c FROM d, e) f, a",
                2 * HEAVY + 2 * NESTED,
            ),
            ("SELECT * FROM a, b GROUP BY c, d, e ORDER BY f, g", HEAVY),
            // Set operators
            ("a UNION b OUTER UNION ALL c", 2 * UNION),
            (
                "SELECT a FROM b, c UNION SELECT d UNION SELECT e",
                HEAVY + 2 * UNION,
            ),
            ("SELECT a UNION SELECT b FROM c, d", HEAVY + NESTED),
            ("a UNION b EXCEPT c UNION d", UNION + 2 * HEAVY),
            ("a UNION b LIMIT 1 UNION c", UNION + HEAVY),
            ("a INTERSECT b", HEAVY),
        ] {
            assert_eq!(measure(query).1, expected, "`{query}`");
        }
    }
}
