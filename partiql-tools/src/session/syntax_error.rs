//! The text pqlite shows for syntax errors: where each one is, its source line with the spot
//! underlined, and what the parser found there.

use std::ops::Range;

use partiql_common::syntax::location::{BytePosition, Location};
use partiql_parser::{LexicalError, ParseError, ParserError};

use crate::common::parse_statements;
use crate::session::suggest::statement_form;

/// The most characters of a source line to show, and how many of them may come before the spot.
/// A longer line is cut, so that it stays on a screen and many errors on it stay short.
const SHOWN: usize = 120;
const SHOWN_BEFORE: usize = 60;
const CUT: &str = "...";

/// The most errors to show: the parser goes on after an error, and may find very many.
const MAX_ERRORS: usize = 10;

/// What ends a line, as in the parser's lexer.
const LINE_BREAKS: [char; 4] = ['\n', '\u{85}', '\u{2028}', '\u{2029}'];

/// The words that may follow a missing item, as in `SELECT a, FROM t` and `FROM t, JOIN u ON b`.
/// Quotes do not help there.
const CLAUSES: [&str; 9] = [
    "FROM",
    "WHERE",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "JOIN",
];

/// The words that make the word before them a clause too, as in `ORDER BY` and `LEFT JOIN`, if it
/// follows a comma. Elsewhere it may be a name, as in `t AS left JOIN u`.
const CLAUSE_ENDS: [&str; 3] = ["BY", "JOIN", "OUTER"];

/// The text of the first [`MAX_ERRORS`] errors in `error`, each starting with `Parse error:`.
pub(super) fn syntax_errors(error: &ParserError<'_>) -> String {
    let shown = error.errors.iter().take(MAX_ERRORS);
    let mut texts: Vec<String> = shown.map(|e| describe(error.text, e)).collect();
    // The hint parses the text again, so only the first error gets one
    let first = error.errors.first();
    if let Some(hint) =
        first.and_then(|e| form_hint(error.text, e).or_else(|| quote_hint(error.text, e)))
    {
        texts[0].push_str(&hint);
    }
    match error.errors.len().saturating_sub(MAX_ERRORS) {
        0 => {}
        1 => texts.push("... and 1 more error".to_string()),
        more => texts.push(format!("... and {more} more errors")),
    }
    texts.join("\n")
}

fn describe(text: &str, error: &ParseError<'_>) -> String {
    let (what, span) = match error {
        ParseError::UnexpectedToken(token) => {
            let span = bytes(&token.location);
            let source = text.get(span.clone()).unwrap_or(&token.inner.token);
            (format!("unexpected `{}`", first_line(source)), span)
        }
        ParseError::UnexpectedEndOfInput(at) => {
            let at = at.0.to_usize();
            ("unexpected end of input".to_string(), at..at)
        }
        ParseError::LexicalError(e) => {
            let what = match &e.inner {
                // An unclosed quote takes the rest of the input
                LexicalError::InvalidInput(input) => {
                    format!("invalid input `{}`", first_line(input))
                }
                other => {
                    let what = other.to_string();
                    what.trim_start_matches("Lexing error: ").to_string()
                }
            };
            (what, bytes(&e.location))
        }
        ParseError::SyntaxError(e) => (e.inner.clone(), bytes(&e.location)),
        // The others have no place in the source to show
        other => return format!("Parse error: {other}"),
    };
    let what = printable(&what);
    let Some((before, after)) = text.split_at_checked(span.start) else {
        return format!("Parse error: {what}");
    };
    // The parser's own line numbers miss the line breaks inside quotes
    let line = before.matches(LINE_BREAKS).count() + 1;
    let line_start = last_line(before);
    let column = line_start.chars().count() + 1;
    let source = printable(&format!("{line_start}{}", first_line(after)));
    let skipped = (column - 1).saturating_sub(SHOWN_BEFORE);
    let mut rest = source.chars().skip(skipped);
    let shown: String = rest.by_ref().take(SHOWN).collect();
    let before = if skipped > 0 { CUT } else { "" };
    let after = if rest.next().is_some() { CUT } else { "" };
    // Tabs stay tabs, so that the underline starts below its token. A character that takes two
    // columns still moves it to the left: that needs a table of widths
    let indent: String = before
        .chars()
        .chain(shown.chars())
        .take(before.len() + column - 1 - skipped)
        .map(|c| if c == '\t' { c } else { ' ' })
        .collect();
    let marked = first_line(text.get(span.clone()).unwrap_or_default());
    let width = marked.chars().count().clamp(1, SHOWN - SHOWN_BEFORE);
    let underline = "^".repeat(width);
    format!(
        "Parse error: line {line}, column {column}: {what}\n  {before}{shown}{after}\n  {indent}{underline}"
    )
}

/// The hint for a statement of another database's form, see [`statement_form`].
fn form_hint(text: &str, error: &ParseError<'_>) -> Option<String> {
    let ParseError::UnexpectedToken(token) = error else {
        return None;
    };
    let span = bytes(&token.location);
    let form = statement_form(text.get(..span.start)?, text.get(span)?)?;
    Some(format!("\n  {}", printable(&form)))
}

/// The hint to quote the unexpected token, if it is a keyword and the parser takes a quoted name
/// there.
fn quote_hint(text: &str, error: &ParseError<'_>) -> Option<String> {
    let ParseError::UnexpectedToken(token) = error else {
        return None;
    };
    let span = bytes(&token.location);
    let word = text.get(span.clone())?;
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    if !word.starts_with(|c: char| c.is_ascii_alphabetic()) || !word.chars().all(is_word) {
        return None;
    }
    let rest = &text[span.end..];
    let next_word = rest.split_whitespace().next().unwrap_or_default();
    let is_in = |words: &[&str], word: &str| words.iter().any(|w| word.eq_ignore_ascii_case(w));
    let after_comma = text[..span.start].trim_end().ends_with(',');
    if is_in(&CLAUSES, word) || (after_comma && is_in(&CLAUSE_ENDS, next_word)) {
        return None;
    }
    // The quoted name must fit, and so must what comes right after it: in `SELECT 1 SELECT 2` a
    // `;` is missing, not quotes. A single statement is parsed by the same grammar rule as each
    // statement of a script.
    let quoted = format!("{}\"{word}\"{rest}", &text[..span.start]);
    let next = quoted.len() - rest.trim_start().len();
    let fits = match parse_statements(&quoted) {
        Ok(_) => true,
        Err(e) => !e.errors.iter().any(|e| starts_by(e, next)),
    };
    let case = match word.contains(|c: char| c.is_ascii_uppercase()) {
        true => ". A quoted name matches only that exact case",
        false => "",
    };
    fits.then(|| {
        format!(
            "\n  `{word}` is a keyword. To use it as a name, put it in double quotes: \"{word}\"{case}"
        )
    })
}

/// Whether the parser failed at or before `at`.
fn starts_by(error: &ParseError<'_>, at: usize) -> bool {
    let start = match error {
        ParseError::UnexpectedToken(token) => bytes(&token.location).start,
        ParseError::UnexpectedEndOfInput(end) => end.0.to_usize(),
        ParseError::SyntaxError(e) => bytes(&e.location).start,
        ParseError::LexicalError(e) => bytes(&e.location).start,
        ParseError::Unknown(at) => at.0.to_usize(),
        _ => return false,
    };
    start <= at
}

fn bytes(location: &Location<BytePosition>) -> Range<usize> {
    location.start.0.to_usize()..location.end.0.to_usize()
}

fn first_line(text: &str) -> &str {
    let line = text.split(LINE_BREAKS).next().unwrap_or_default();
    line.strip_suffix('\r').unwrap_or(line)
}

fn last_line(text: &str) -> &str {
    text.rsplit(LINE_BREAKS).next().unwrap_or_default()
}

/// `text` with each control character but a tab replaced, so that none reaches the terminal.
fn printable(text: &str) -> String {
    let safe = |c: char| c == '\t' || !c.is_control();
    let shown = |c| {
        if safe(c) {
            c
        } else {
            char::REPLACEMENT_CHARACTER
        }
    };
    text.chars().map(shown).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn errors(text: &str) -> String {
        syntax_errors(&parse_statements(text).expect_err(text))
    }

    #[test]
    fn a_keyword_as_a_name_needs_quotes() {
        assert_eq!(
            errors("CREATE TABLE tables AS (SELECT 1 AS a)"),
            "Parse error: line 1, column 14: unexpected `tables`\n  \
             CREATE TABLE tables AS (SELECT 1 AS a)\n               \
             ^^^^^^\n  \
             `tables` is a keyword. To use it as a name, put it in double quotes: \"tables\""
        );
        assert!(errors("SELECT 1 AS order FROM t").contains("quotes: \"order\""));
        for name in ["left", "right", "full", "inner", "group"] {
            let error = errors(&format!("SELECT 1 AS {name} FROM t"));
            assert!(error.contains(&format!("quotes: \"{name}\"")), "{error}");
        }
        // An alias before a join
        for (name, join) in [("left", "JOIN"), ("order", "JOIN"), ("full", "OUTER JOIN")] {
            let error = errors(&format!("SELECT * FROM t AS {name} {join} u ON TRUE"));
            assert!(error.contains(&format!("quotes: \"{name}\"")), "{error}");
        }
        // A later error is another mistake
        assert!(errors("SELECT 1 AS order; SELECT 1 AS order").contains("quotes: \"order\""));
        assert!(parse_statements("CREATE TABLE \"tables\" AS (SELECT 1 AS a)").is_ok());
    }

    /// No hint where a quoted name does not fit either, or for a token that is not a keyword.
    #[test]
    fn only_a_keyword_where_a_name_fits_gets_the_hint() {
        for (text, token) in [
            ("CREATE TABLE t AS SELECT 1", "SELECT"),
            ("SELECT * FROM a AY a", "a"),
            ("SELECT 1 AS 'x'", "'x'"),
            ("SELECT 1 2", "2"),
            ("SELECT (1", ""),
            ("SELECT FROM", "FROM"),
            ("SELECT a, from t", "from"),
            ("SELECT a, ORDER BY a", "ORDER"),
            ("SELECT * FROM t, LEFT JOIN u ON TRUE", "LEFT"),
            ("SELECT * FROM t, full outer JOIN u ON TRUE", "full"),
            ("SELECT * FROM t, CROSS JOIN u", "CROSS"),
            ("SELECT * FROM t, join u ON TRUE", "join"),
            ("SELECT * FROM t WHERE LEFT JOIN u ON TRUE", "LEFT"),
            ("SELECT * FROM t, GROUP BY a", "GROUP"),
            ("SELECT 1 SELECT 2", "SELECT"),
            // What follows fails in the lexer, and in a check of the grammar
            ("SELECT 1 AS order 'abc", "order"),
            ("SELECT order(a) IGNORE NULLS OVER (w)", "order"),
            ("SELECT * FROM t CREATE TABLE u", "CREATE"),
        ] {
            let error = errors(text);
            assert!(error.contains(token), "{error}");
            assert!(!error.contains("is a keyword"), "{error}");
        }
    }

    /// The position is in the whole script, and tabs and characters of several bytes keep the
    /// underline below its token.
    #[test]
    fn the_underline_is_below_the_token() {
        assert_eq!(
            errors("SELECT 1;\r\nSELECT\t'\u{e9}' FROM t WHERE )\r\nLIMIT 1"),
            "Parse error: line 2, column 25: unexpected `)`\n  \
             SELECT\t'\u{e9}' FROM t WHERE )\n        \t                 ^"
        );
    }

    /// A line break inside quotes counts, and so does each one the lexer knows.
    #[test]
    fn the_line_shown_is_the_one_named() {
        let below = "  FROM t WHERE )\n               ^";
        for (text, line) in [
            ("SELECT 'a\nb'\nFROM t WHERE )", 3),
            ("SELECT \"a\r\nb\"\r\nFROM t WHERE )", 3),
            ("SELECT 1\u{2028}FROM t WHERE )", 2),
            ("SELECT 1\u{2029}FROM t WHERE )", 2),
            ("SELECT 1\u{85}FROM t WHERE )", 2),
        ] {
            let want = format!("Parse error: line {line}, column 14: unexpected `)`\n{below}");
            assert_eq!(errors(text), want, "{text:?}");
        }
        assert_eq!(
            errors("SELECT 'a\nb' FROM t WHERE )"),
            "Parse error: line 2, column 17: unexpected `)`\n  \
             b' FROM t WHERE )\n                  ^"
        );
    }

    /// A control character in the source is not sent to the terminal.
    #[test]
    fn control_characters_are_replaced() {
        assert_eq!(
            errors("SELECT '\u{1b}]0;x\u{7}' )"),
            "Parse error: line 1, column 17: unexpected `)`\n  \
             SELECT '\u{fffd}]0;x\u{fffd}' )\n                  ^"
        );
        let error = errors("SELECT 1 AS '\u{1b}[2J'");
        assert!(
            error.contains("`'\u{fffd}[2J'`") && !error.contains('\u{1b}'),
            "{error}"
        );
    }

    /// A quoted name is read in its exact case, unlike a bare one.
    #[test]
    fn the_hint_tells_that_quotes_keep_the_case() {
        let error = errors("CREATE TABLE Tables");
        assert!(
            error.ends_with("quotes: \"Tables\". A quoted name matches only that exact case"),
            "{error}"
        );
    }

    #[test]
    fn end_of_input_is_after_the_last_token() {
        assert_eq!(
            errors("SELECT *\nFROM foo\nWHERE\n"),
            "Parse error: line 3, column 6: unexpected end of input\n  WHERE\n       ^"
        );
    }

    #[test]
    fn lexical_errors_show_one_line() {
        assert_eq!(
            errors("SELECT 'abc\nFROM t"),
            "Parse error: line 1, column 8: invalid input `'abc`\n  SELECT 'abc\n         ^^^^"
        );
        assert_eq!(
            errors("SELECT 1 /* open"),
            "Parse error: line 1, column 10: unterminated comment\n  \
             SELECT 1 /* open\n           ^^^^^^^"
        );
    }

    #[test]
    fn a_long_line_is_cut_around_the_token() {
        let ones = "1, ".repeat(100);
        let error = errors(&format!("SELECT {ones})) FROM t WHERE {ones}"));
        let lines: Vec<&str> = error.lines().collect();
        assert_eq!(lines[0], "Parse error: line 1, column 308: unexpected `)`");
        assert_eq!(lines[1].len(), "  ".len() + SHOWN + 2 * CUT.len());
        assert!(
            lines[1].starts_with("  ...1, ") && lines[1].ends_with("..."),
            "{error}"
        );
        assert_eq!(lines[1].find(')'), lines[2].find('^'), "{error}");
    }

    #[test]
    fn every_error_is_shown() {
        let error = errors("SELECT (1 +) FROM t WHERE (2 *)");
        assert_eq!(error.matches("Parse error: line 1").count(), 2, "{error}");
    }

    #[test]
    fn many_errors_are_cut() {
        let error = |n: usize| errors(&format!("SELECT {}1", "(1 +), ".repeat(n)));
        let one_more = error(MAX_ERRORS + 1);
        assert_eq!(one_more.matches("Parse error:").count(), MAX_ERRORS);
        assert!(one_more.ends_with("\n... and 1 more error"), "{one_more}");
        assert!(error(MAX_ERRORS + 5).ends_with("\n... and 5 more errors"));
        assert!(!error(MAX_ERRORS).contains("more error"));
    }
}
