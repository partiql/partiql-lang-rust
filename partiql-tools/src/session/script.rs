//! Multi-statement script parsing.

use std::time::{Duration, Instant};

use partiql_ast::ast;
use partiql_parser::Parsed;

use crate::common::parse_statements;
use crate::highlight::{classify, Category};
use crate::session::debug::DebugFlags;
use crate::session::outcome::DebugCapture;
use crate::session::syntax_error::syntax_errors;

/// A parsed `;`-separated script, ready to run statement by statement via
/// `PqliteSession::run_statement`.
pub struct Script<'a> {
    parsed: Parsed<'a>,
    /// Time to parse the whole script; statements are not parsed separately.
    pub parse_time: Duration,
    /// `--debug ast` capture of the whole script, flushed before it runs.
    pub debug: DebugCapture,
}

impl Script<'_> {
    pub fn statements(&self) -> &[ast::AstNode<ast::Statement>] {
        &self.parsed.statements
    }

    /// The text of statement `index`, without its `;`. It has the comments that follow.
    pub fn text(&self, index: usize) -> &str {
        let statement = self.statements().get(index);
        let place = statement.and_then(|s| self.parsed.locations.get(&s.id));
        place
            .and_then(|at| {
                let (start, end) = (at.start.0.to_usize(), at.end.0.to_usize());
                self.parsed.text.get(start..end)
            })
            .unwrap_or_default()
            .trim_end()
    }
}

/// Parse a `;`-separated script with the PartiQL parser
/// (`Parser::parse_statements`), not by scanning for `;`, so a `;` inside a
/// string literal, quoted identifier, or comment never splits a statement. A
/// trailing `;` is optional; empty or all-comment input yields no statements.
/// A syntax error anywhere rejects the whole script, so no statement runs.
pub fn parse_script<'a>(
    text: &'a str,
    debug: &DebugFlags,
) -> Result<Script<'a>, Box<dyn std::error::Error>> {
    let parse_start = Instant::now();
    let parsed = parse_statements(text).map_err(|e| syntax_errors(&e))?;
    let parse_time = parse_start.elapsed();

    let mut capture = DebugCapture::default();
    if debug.ast {
        capture.ast = Some(format!("[AST] {parsed:?}"));
    }
    Ok(Script {
        parsed,
        parse_time,
        debug: capture,
    })
}

/// Splits `script` before and after each line that `is_command` accepts where a statement could start:
/// after a `;`, comments, or nothing. A `;` or a line inside a string, a comment or a statement does
/// not count. After a command with an unclosed quote the split is wrong, but no command takes one, so
/// a script stops there.
pub fn script_entries(script: &str, is_command: impl Fn(&str) -> bool) -> Vec<&str> {
    let (mut entries, mut start, mut between) = (vec![], 0, true);
    let (mut line_start, mut seen) = (0, 0);
    for token in classify(script) {
        // The rest of a command's line
        if token.span.start < start || token.category == Category::Comment {
            continue;
        }
        // Each byte is searched once, so that a script on one long line splits fast
        if let Some(i) = script[seen..token.span.start].rfind('\n') {
            line_start = seen + i + 1;
        }
        seen = token.span.start;
        let first = between && script[line_start..seen].trim().is_empty();
        let line = first.then(|| script[line_start..].split_inclusive('\n').next());
        match line.flatten().filter(|line| is_command(line)) {
            Some(line) => {
                entries.extend([&script[start..line_start], line]);
                start = line_start + line.len();
            }
            None => between = &script[token.span] == ";",
        }
    }
    entries.push(&script[start..]);
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(s: &str) -> usize {
        parse_script(s, &DebugFlags::default())
            .unwrap_or_else(|e| panic!("parse failed: {e}"))
            .statements()
            .len()
    }

    #[test]
    fn single_statement_with_and_without_trailing_semicolon() {
        assert_eq!(count("SELECT 1"), 1);
        assert_eq!(count("  SELECT 1 ;  "), 1);
    }

    #[test]
    fn multiple_statements() {
        assert_eq!(count("SELECT 1; SELECT 2;\nSELECT 3"), 3);
    }

    #[test]
    fn each_statement_has_its_text() {
        let text = " SELECT 'é;' ;\n\nSELECT 2 -- two\n; SELECT 3";
        let script = parse_script(text, &DebugFlags::default()).unwrap();
        let texts: Vec<_> = (0..4).map(|i| script.text(i)).collect();
        assert_eq!(texts, ["SELECT 'é;'", "SELECT 2 -- two", "SELECT 3", ""]);
    }

    #[test]
    fn semicolons_in_strings_identifiers_and_comments_do_not_split() {
        assert_eq!(
            count("SELECT 'a;b' FROM t; SELECT \"x;y\" FROM t -- c;d\n; /* e;f */ SELECT 3"),
            3
        );
    }

    #[test]
    fn empty_and_comment_only_input_yields_nothing() {
        assert_eq!(count(""), 0);
        assert_eq!(count("  \n "), 0);
        assert_eq!(count("-- nothing here\n"), 0);
    }

    #[test]
    fn a_script_splits_only_at_command_lines_between_statements() {
        let is_command = |line: &str| line.starts_with('.') || line.trim() == "exit";
        for (script, entries) in [
            (
                "SELECT 1\n;\n.budget 5\nSELECT '\n.x\n';SELECT 2",
                vec!["SELECT 1\n;\n", ".budget 5\n", "SELECT '\n.x\n';SELECT 2"],
            ),
            ("SELECT 1;\nexit\n", vec!["SELECT 1;\n", "exit\n", ""]),
            // Comments may come between, on the line of the `;` too
            (
                "SELECT 1; -- one\n/* two;\n */\n.budget 5\nexit",
                vec![
                    "SELECT 1; -- one\n/* two;\n */\n",
                    ".budget 5\n",
                    "",
                    "exit",
                    "",
                ],
            ),
            // Inside a string, a comment or a statement
            ("SELECT 'a;\n.b';", vec!["SELECT 'a;\n.b';"]),
            ("/* a;\n.b */", vec!["/* a;\n.b */"]),
            ("SELECT * FROM\nexit\n;", vec!["SELECT * FROM\nexit\n;"]),
            (".help", vec!["", ".help", ""]),
        ] {
            assert_eq!(script_entries(script, is_command), entries, "{script}");
        }
    }

    /// This takes minutes if each statement looks at its whole line.
    #[test]
    fn a_long_line_splits_fast() {
        let script = "SELECT 1; ".repeat(200_000) + "\n.budget";
        let entries = script_entries(&script, |line| line.starts_with('.'));
        assert_eq!(entries[1..], [".budget", ""]);
    }

    #[test]
    fn syntax_error_anywhere_rejects_the_script() {
        let err = parse_script("SELECT 1; SELECT FROM; SELECT 3", &DebugFlags::default())
            .err()
            .expect("must fail");
        assert!(err.to_string().starts_with("Parse error"), "got: {err}");
    }
}
