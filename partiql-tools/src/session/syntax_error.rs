//! The text pqlite shows for syntax errors: where each one is, its source line with the spot
//! underlined, and what the parser found there.

use std::ops::Range;

use partiql_common::syntax::location::{BytePosition, LineAndColumn, Location};
use partiql_parser::{LexicalError, ParseError, ParserError};

use crate::common::parse_statements;

/// The most characters of a source line to show, and how many of them may come before the spot.
/// A longer line is cut, so that it stays on a screen and many errors on it stay short.
const SHOWN: usize = 120;
const SHOWN_BEFORE: usize = 60;
const CUT: &str = "...";

/// The text of every error in `error`, each starting with `Parse error:`.
pub(super) fn syntax_errors(error: &ParserError<'_>) -> String {
    let texts: Vec<String> = error.errors.iter().map(|e| describe(error, e)).collect();
    texts.join("\n")
}

fn describe(all: &ParserError<'_>, error: &ParseError<'_>) -> String {
    let text = all.text;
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
                other => other.to_string(),
            };
            (what, bytes(&e.location))
        }
        ParseError::SyntaxError(e) => (e.inner.clone(), bytes(&e.location)),
        // The others have no place in the source to show
        other => return format!("Parse error: {other}"),
    };
    let Ok(at) = all.offsets.at(text, span.start.into()) else {
        return format!("Parse error: {what}");
    };
    let at = LineAndColumn::from(at);
    let (line, column) = (at.line.get(), at.column.get());
    let source = text.lines().nth(line - 1).unwrap_or_default();
    let skipped = (column - 1).saturating_sub(SHOWN_BEFORE);
    let mut rest = source.chars().skip(skipped);
    let shown: String = rest.by_ref().take(SHOWN).collect();
    let before = if skipped > 0 { CUT } else { "" };
    let after = if rest.next().is_some() { CUT } else { "" };
    // Tabs stay tabs, so that the underline starts below its token
    let indent: String = before
        .chars()
        .chain(shown.chars())
        .take(before.len() + column - 1 - skipped)
        .map(|c| if c == '\t' { c } else { ' ' })
        .collect();
    let marked = first_line(text.get(span.clone()).unwrap_or_default());
    let width = marked.chars().count().clamp(1, SHOWN - SHOWN_BEFORE);
    let underline = "^".repeat(width);
    let mut out = format!(
        "Parse error: line {line}, column {column}: {what}\n  {before}{shown}{after}\n  {indent}{underline}"
    );
    if let Some(name) = keyword_as_name(text, error, &span) {
        out.push_str(&format!(
            "\n  `{name}` is a keyword. To use it as a name, put it in double quotes: \"{name}\""
        ));
    }
    out
}

/// The unexpected token at `span`, if it is a keyword and the parser takes a quoted name there.
fn keyword_as_name<'a>(
    text: &'a str,
    error: &ParseError<'_>,
    span: &Range<usize>,
) -> Option<&'a str> {
    let ParseError::UnexpectedToken(_) = error else {
        return None;
    };
    let word = text.get(span.clone())?;
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    if !word.starts_with(|c: char| c.is_ascii_alphabetic()) || !word.chars().all(is_word) {
        return None;
    }
    let quoted = format!("{}\"{word}\"", &text[..span.start]);
    let taken = match parse_statements(&quoted) {
        Ok(_) => true,
        Err(e) => !e.errors.iter().any(|e| starts_at(e, span.start)),
    };
    taken.then_some(word)
}

fn starts_at(error: &ParseError<'_>, at: usize) -> bool {
    matches!(error, ParseError::UnexpectedToken(token) if bytes(&token.location).start == at)
}

fn bytes(location: &Location<BytePosition>) -> Range<usize> {
    location.start.0.to_usize()..location.end.0.to_usize()
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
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
            "Parse error: line 1, column 10: Lexing error: unterminated comment\n  \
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
}
