// Copyright Amazon.com, Inc. or its affiliates.

//! Provides the [`parse_partiql`] function to parse a `PartiQL` query.

mod parse_util;
mod parser_state;

use crate::error::{ParseError, UnexpectedTokenData};
use crate::lexer;
use crate::lexer::{CommentSkippingLexer, KeywordJoinLexer};
use crate::parse::parser_state::ParserState;
use crate::preprocessor::{PreprocessingPartiqlLexer, BUILT_INS};
use lalrpop_util as lpop;
use partiql_ast::ast;
use partiql_common::node::NodeIdGenerator;
use partiql_common::syntax::line_offset_tracker::LineOffsetTracker;
use partiql_common::syntax::location::{ByteOffset, BytePosition, ToLocated};
use partiql_common::syntax::metadata::LocationMap;

#[allow(clippy::just_underscores_and_digits)] // LALRPOP generates a lot of names like this
#[allow(clippy::all)]
#[allow(clippy::pedantic)]
#[allow(unused_variables)]
#[allow(dead_code)]
#[allow(unused_extern_crates)]
#[allow(explicit_outlives_requirements)]
mod grammar {
    include!(concat!(env!("OUT_DIR"), "/partiql.rs"));
}

type LalrpopError<'input> =
    lpop::ParseError<ByteOffset, lexer::Token<'input>, ParseError<'input, BytePosition>>;
type LalrpopResult<'input> = Result<ast::AstNode<ast::Statement>, LalrpopError<'input>>;
type LalrpopListResult<'input> = Result<Vec<ast::AstNode<ast::Statement>>, LalrpopError<'input>>;
type LalrpopErrorRecovery<'input> =
    lpop::ErrorRecovery<ByteOffset, lexer::Token<'input>, ParseError<'input, BytePosition>>;

#[derive(Debug, Clone)]
pub(crate) struct AstData {
    pub statements: Vec<ast::AstNode<ast::Statement>>,
    pub locations: LocationMap,
    pub offsets: LineOffsetTracker,
}

#[derive(Debug, Clone)]
pub(crate) struct ErrorData<'input> {
    pub errors: Vec<ParseError<'input, BytePosition>>,
    pub offsets: LineOffsetTracker,
}

pub(crate) type AstResult<'input> = Result<AstData, ErrorData<'input>>;

/// Parse `PartiQL` query text into an AST.
pub(crate) fn parse_partiql(s: &str) -> AstResult<'_> {
    parse_partiql_with_state(s, ParserState::default())
}

/// Parse a `;`-separated `PartiQL` script into a list of statement ASTs.
/// A trailing `;` is optional; an empty (or all-comment) script yields no
/// statements.
pub(crate) fn parse_partiql_statements(s: &str) -> AstResult<'_> {
    parse_partiql_statements_with_state(s, ParserState::default())
}

fn parse_partiql_with_state<'input, Id: NodeIdGenerator>(
    s: &'input str,
    mut state: ParserState<'input, Id>,
) -> AstResult<'input> {
    let mut offsets = LineOffsetTracker::default();
    let lexer = PreprocessingPartiqlLexer::new(s, &mut offsets, &BUILT_INS);
    let lexer = KeywordJoinLexer::new(CommentSkippingLexer::new(lexer));

    let result: LalrpopResult<'_> = grammar::StatementParser::new().parse(s, &mut state, lexer);

    let ParserState {
        locations, errors, ..
    } = state;

    let mut errors: Vec<_> = errors
        .into_iter()
        // TODO do something with error_recovery.dropped_tokens?
        .map(|e| ParseError::from(e.error))
        .collect();

    match (result, errors.is_empty()) {
        (Ok(_), false) => Err(ErrorData { errors, offsets }),
        (Err(e), true) => {
            let errors = vec![ParseError::from(e)];
            Err(ErrorData { errors, offsets })
        }
        (Err(e), false) => {
            errors.push(ParseError::from(e));
            Err(ErrorData { errors, offsets })
        }
        (Ok(stmt), true) => Ok(AstData {
            statements: vec![stmt],
            locations,
            offsets,
        }),
    }
}

fn parse_partiql_statements_with_state<'input, Id: NodeIdGenerator>(
    s: &'input str,
    mut state: ParserState<'input, Id>,
) -> AstResult<'input> {
    let mut offsets = LineOffsetTracker::default();
    let lexer = PreprocessingPartiqlLexer::new(s, &mut offsets, &BUILT_INS);
    let lexer = KeywordJoinLexer::new(CommentSkippingLexer::new(lexer));

    let result: LalrpopListResult<'_> =
        grammar::StatementListParser::new().parse(s, &mut state, lexer);

    let ParserState {
        locations, errors, ..
    } = state;

    let mut errors: Vec<_> = errors
        .into_iter()
        .map(|e| ParseError::from(e.error))
        .collect();

    match (result, errors.is_empty()) {
        (Ok(_), false) => Err(ErrorData { errors, offsets }),
        (Err(e), true) => {
            let errors = vec![ParseError::from(e)];
            Err(ErrorData { errors, offsets })
        }
        (Err(e), false) => {
            errors.push(ParseError::from(e));
            Err(ErrorData { errors, offsets })
        }
        (Ok(statements), true) => Ok(AstData {
            statements,
            locations,
            offsets,
        }),
    }
}

impl<'input> From<LalrpopErrorRecovery<'input>> for ParseError<'input, BytePosition> {
    fn from(error_recovery: LalrpopErrorRecovery<'input>) -> Self {
        // TODO do something with error_recovery.dropped_tokens?
        error_recovery.error.into()
    }
}

impl<'input> From<LalrpopError<'input>> for ParseError<'input, BytePosition> {
    #[inline]
    fn from(error: LalrpopError<'input>) -> Self {
        match error {
            // TODO do something with UnrecognizedToken.expected
            lalrpop_util::ParseError::UnrecognizedToken {
                token: (start, token, end),
                expected: _,
            } => ParseError::UnexpectedToken(
                UnexpectedTokenData {
                    token: token.to_string().into(),
                }
                .to_located(start.into()..end.into()),
            ),

            lalrpop_util::ParseError::InvalidToken { location } => {
                ParseError::Unknown(location.into())
            }

            // TODO do something with UnrecognizedEof.expected
            lalrpop_util::ParseError::UnrecognizedEof {
                location,
                expected: _,
            } => ParseError::UnexpectedEndOfInput(location.into()),

            lalrpop_util::ParseError::ExtraToken {
                token: (start, token, end),
            } => ParseError::UnexpectedToken(
                UnexpectedTokenData {
                    token: token.to_string().into(),
                }
                .to_located(start.into()..end.into()),
            ),

            lalrpop_util::ParseError::User { error } => error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse_partiql(s: &str) -> AstResult<'_> {
        super::parse_partiql(s)
    }

    macro_rules! parse {
        ($q:expr) => {{
            let res = parse_partiql($q);
            println!("{:#?}", res);
            match res {
                Ok(data) => data.statements.into_iter().next().unwrap(),
                _ => panic!("{:?}", res),
            }
        }};
    }

    /// Parses `q`, a bare expression, and returns that expression.
    fn parse_expr(q: &str) -> ast::Expr {
        match parse!(q).node {
            ast::Statement::Query(ast::TopLevelQuery { query, .. }) => match query.node.set.node {
                ast::QuerySet::Expr(e) => *e,
                other => panic!("{q}: not a bare expression: {other:?}"),
            },
            other => panic!("{q}: not a query: {other:?}"),
        }
    }

    /// The Debug text of the statement parsed from `q`, without its node ids, so that two
    /// parses can be compared.
    fn shape(q: &str) -> String {
        without_ids(&format!("{:?}", parse!(q)))
    }

    /// `debug`, the Debug text of a tree, without its node ids.
    fn without_ids(debug: &str) -> String {
        let mut out = String::with_capacity(debug.len());
        let mut rest = debug;
        while let Some(i) = rest.find("NodeId(") {
            out.push_str(&rest[..i + "NodeId(".len()]);
            rest = rest[i + "NodeId(".len()..].trim_start_matches(|c: char| c.is_ascii_digit());
        }
        out.push_str(rest);
        out
    }

    /// Asserts that `q` pretty-prints to text that parses back to the same tree.
    fn assert_round_trip(q: &str) {
        use partiql_common::pretty::ToPretty;
        let printed = parse!(q).to_pretty_string(80).unwrap();
        assert_eq!(shape(&printed), shape(q), "{q} -> {printed}");
    }

    /// Parses `q`, a bare literal, and returns that literal.
    fn parse_lit(q: &str) -> ast::Lit {
        match parse_expr(q) {
            ast::Expr::Lit(l) => l.node,
            other => panic!("{q}: not a literal: {other:?}"),
        }
    }
    mod list_kinds {
        use super::*;

        fn kind(q: &str) -> ast::ListKind {
            match parse_expr(q) {
                ast::Expr::List(l) => l.node.kind,
                ast::Expr::Lit(l) => match l.node {
                    ast::Lit::ListLit(l) => l.node.kind,
                    other => panic!("{q}: not a list: {other:?}"),
                },
                other => panic!("{q}: not a list: {other:?}"),
            }
        }

        // A list keeps whether it is written as an array or a row, literal or not.
        #[test]
        fn arrays_and_rows() {
            for q in ["[x, 1]", "[1, 'x']", "[]", "[x]", "[(1, 2)]"] {
                assert_eq!(kind(q), ast::ListKind::Array, "{q}");
                assert_round_trip(q);
            }
            for q in ["(x, 1)", "(1, 'x')", "(x,)", "(1,)", "([1], 2)"] {
                assert_eq!(kind(q), ast::ListKind::Row, "{q}");
                assert_round_trip(q);
            }
            // A value in parentheses is no list.
            assert!(matches!(parse_expr("(x)"), ast::Expr::VarRef(_)));
        }

        // The one-element list made of `x IN (e)` is the array `[e]`; a list written on the
        // right of IN keeps its form.
        #[test]
        fn in_rhs() {
            for (q, expected) in [
                ("x IN (y)", ast::ListKind::Array),
                ("x IN (y, z)", ast::ListKind::Row),
                ("x IN [y, z]", ast::ListKind::Array),
            ] {
                let ast::Expr::In(i) = parse_expr(q) else {
                    panic!("{q}");
                };
                let ast::Expr::List(l) = &*i.node.rhs else {
                    panic!("{q}");
                };
                assert_eq!(l.node.kind, expected, "{q}");
                assert_round_trip(q);
            }
        }
    }

    mod literals {
        use super::*;

        // An integer literal that does not fit in `i64` is an exact decimal; one beyond the
        // range of a decimal is still an error.
        #[test]
        fn integer_beyond_i64() {
            use std::str::FromStr;
            let dec = |s: &str| ast::Lit::DecimalLit(rust_decimal::Decimal::from_str(s).unwrap());
            assert_eq!(
                parse_lit("9223372036854775807"),
                ast::Lit::Int64Lit(i64::MAX)
            );
            for digits in [
                "9223372036854775808",
                "9223372036854775809",
                "79228162514264337593543950335",
            ] {
                assert_eq!(parse_lit(digits), dec(digits), "{digits}");
            }
            // A minus sign directly before 9223372036854775808 makes i64::MIN, a BIGINT: the
            // sign is folded into the integer literal.
            assert_eq!(
                parse_lit("-9223372036854775808"),
                ast::Lit::Int64Lit(i64::MIN)
            );
            assert_eq!(
                parse_lit("- 9223372036854775808"),
                ast::Lit::Int64Lit(i64::MIN)
            );
            // Otherwise the minus sign stays a unary operator over the literal.
            for (query, inner) in [
                ("-9223372036854775808.", dec("9223372036854775808")),
                ("-9223372036854775808.0", dec("9223372036854775808.0")),
            ] {
                match parse_expr(query) {
                    ast::Expr::UniOp(u) => {
                        assert_eq!(u.node.kind, ast::UniOpKind::Neg, "{query}");
                        assert!(
                            matches!(*u.node.expr, ast::Expr::Lit(ref l) if l.node == inner),
                            "{query}"
                        );
                    }
                    other => panic!("{query}: {other:?}"),
                }
            }
            match parse_expr("-9223372036854775809") {
                ast::Expr::UniOp(u) => {
                    assert_eq!(u.node.kind, ast::UniOpKind::Neg);
                    assert!(
                        matches!(*u.node.expr, ast::Expr::Lit(ref l) if l.node == dec("9223372036854775809"))
                    );
                }
                other => panic!("{other:?}"),
            }
            parse!(
                "SELECT da FROM t WHERE da BETWEEN -9223372036854775809 AND 9223372036854775808"
            );
            assert!(parse_partiql("79228162514264337593543950336").is_err());
        }

        // A literal with an exponent is an approximate numeric, as in SQL, including values
        // beyond the range of a decimal.
        #[test]
        fn exponent_is_double() {
            // smaller than the smallest subnormal: rounds to zero
            assert_eq!(parse_lit("1e-400"), ast::Lit::DoubleLit(0.0));
            for (text, value) in [
                ("17e2", 1700.0),
                ("1.317e-3", 1.317e-3),
                ("1234.5e-03", 1.2345),
                (".5E1", 5.0),
                ("1.7976931348623157E308", f64::MAX),
                ("3.4028235E38", 3.4028235E38),
                ("4.9E-324", 4.9E-324),
            ] {
                assert_eq!(parse_lit(text), ast::Lit::DoubleLit(value), "{text}");
            }
            parse!("ABS(-1.7976931348623157E308)");
            // The pretty-printed literal parses back to the same value.
            for text in ["17e2", "1.7976931348623157E308", "4.9E-324", "0.5e0"] {
                use partiql_common::pretty::ToPretty;
                let printed = parse_lit(text).to_pretty_string(80).unwrap();
                assert_eq!(parse_lit(&printed), parse_lit(text), "{text} -> {printed}");
            }
            // Beyond the finite range of `f64`.
            assert!(parse_partiql("1e309").is_err());
            assert!(parse_partiql("-1.8E308").is_err());
        }

        // A backslash in a string stands for itself, as in SQL; only
        // `''` is an escape, and stands for one `'`.
        #[test]
        fn string_backslash() {
            let string = |q: &str| match parse_expr(q) {
                ast::Expr::Lit(l) => match l.node {
                    ast::Lit::CharStringLit(s) => s,
                    other => panic!("{q}: {other:?}"),
                },
                other => panic!("{q}: {other:?}"),
            };
            // A string ending in a backslash followed later by another quote: a lexing error
            // before, as `\'` kept the string open.
            for query in [
                r"SELECT 'C:\dir\' AS p FROM t",
                r"SELECT REPLACE(t.c, '\', '/') AS v FROM T AS t",
                r"SELECT TRIM(BOTH '\' FROM t.c) AS v FROM T AS t",
                r"SELECT POSITION('\' IN t.c) AS v FROM T AS t",
                r"SELECT {'k\': t.c} AS v FROM T AS t",
                r"SELECT 'a\''' || t.c AS v FROM T AS t",
                r"SELECT t.c AS c FROM T AS t WHERE t.c IN ('a\', 'b')",
                r"SELECT ['a\', t.c] AS v FROM T AS t",
                r"SELECT split(c, '\') FROM T",
                r"SELECT '\' AS v FROM T",
            ] {
                parse!(query);
            }
            // A later quote in a line comment no longer continues the string: this is a query
            // over `t`, where it was a single string.
            let stmt = format!("{:?}", parse!(r"SELECT '\' FROM t --'"));
            assert!(stmt.contains(r#"CharStringLit("\\")"#), "{stmt}");
            assert!(stmt.contains("from: Some(AstNode"), "{stmt}");
            // Escaping a quote as `\'` no longer keeps the literal open, so the rest of the
            // text is a live condition: one literal before, now `name = 'x\' OR 1 = 1`.
            let stmt = format!(
                "{:?}",
                parse!(r"SELECT * FROM t WHERE name = 'x\' OR 1=1 --'")
            );
            assert!(stmt.contains("kind: Or"), "{stmt}");
            // A backslash is kept as written, and `''` is one `'`; these literals parsed
            // before as well.
            for (query, value) in [
                (r"'\'", r"\"),
                (r"'it''s \'", r"it's \"),
                (r"'a\'''", r"a\'"),
                (r"'\\'", r"\\"),
                (r"'a\nb\tc\u0041'", r"a\nb\tc\u0041"),
                (r"'C:\dir\'", r"C:\dir\"),
                ("''''", "'"),
                ("'a'''", "a'"),
                ("'''a'", "'a"),
                ("''", ""),
            ] {
                assert_eq!(string(query), value, "{query}");
            }
            // `\'` no longer escapes a quote: the string ends at the quote, and what follows
            // is an unterminated string, which is an error wherever it is.
            assert!(parse_partiql(r"'it\'s'").is_err());
            assert!(parse_partiql(r"'\''").is_err());
            assert!(parse_partiql(r"SELECT 'O\'Brien' AS v FROM t").is_err());
        }

        // A string that ends in a backslash as an EXCLUDE step prints as a quoted identifier
        // that parses back, now that a backslash stands for itself in both.
        #[test]
        fn exclude_string_step_with_backslash() {
            use partiql_common::pretty::ToPretty;
            let q = r"SELECT * EXCLUDE t['a\'] FROM t AS t";
            let printed = parse!(q).to_pretty_string(80).unwrap();
            assert_eq!(printed, r#"SELECT * EXCLUDE t."a\" FROM t AS t"#);
            parse!(&printed);
        }

        // As in SQL, `''` inside a single-quoted literal stands for one `'`, wherever the
        // literal appears: https://github.com/partiql/partiql-lang-rust/issues/679 and
        // https://github.com/partiql/partiql-lang-rust/issues/731
        #[test]
        fn string_doubled_quote() {
            // a string literal
            for (query, value) in [
                ("'it''s'", "it's"),
                ("'a''b''c'", "a'b'c"),
                ("''''", "'"),
                ("''''''", "''"),
                ("'a'''", "a'"),
                ("'''a'", "'a"),
            ] {
                assert_eq!(
                    parse_lit(query),
                    ast::Lit::CharStringLit(value.into()),
                    "{query}"
                );
            }
            // a struct key
            let ast::Lit::StructLit(s) = parse_lit("{'it''s': 1}") else {
                panic!("not a struct");
            };
            assert_eq!(s.node.fields[0].first, "it's");
            // a typed literal and both forms of an interval literal
            assert!(matches!(parse_lit("DATE 'it''s'"), ast::Lit::TypedLit(s, _) if s == "it's"));
            for query in ["INTERVAL '1''2' DAY", "INTERVAL + '1''2' DAY"] {
                assert!(
                    matches!(parse_lit(query), ast::Lit::TypedLit(s, _) if s == "1'2"),
                    "{query}"
                );
            }
            let stmt = format!("{:?}", parse!("INTERVAL - '1''2' DAY"));
            assert!(stmt.contains(r#"TypedLit("1'2""#), "{stmt}");
            // a path step and an EXCLUDE step
            let stmt = format!("{:?}", parse!("SELECT x.'it''s' FROM t AS x"));
            assert!(stmt.contains(r#"value: "it's""#), "{stmt}");
            let stmt = format!("{:?}", parse!("SELECT * EXCLUDE t['it''s'] FROM t AS t"));
            assert!(stmt.contains(r#"value: "it's""#), "{stmt}");
        }

        // A string with a quote in it prints with the quote doubled, and parses back.
        #[test]
        fn string_doubled_quote_round_trip() {
            use partiql_common::pretty::ToPretty;
            let printed = parse!("SELECT 'it''s' AS v FROM t")
                .to_pretty_string(80)
                .unwrap();
            assert_eq!(printed, "SELECT 'it''s' AS v FROM t");
            for q in [
                "SELECT 'it''s', 'a''b''c', '''', 'a''' FROM t",
                "SELECT {'it''s': 1} FROM t",
                "SELECT DATE 'it''s' FROM t",
                "SELECT INTERVAL '1''2' DAY FROM t",
                "SELECT * EXCLUDE t['it''s'] FROM t AS t",
                "SELECT x.'it''s', 'z' FROM t AS x",
            ] {
                assert_round_trip(q);
            }
        }

        // A path step written as a string that is not an identifier prints as that string,
        // so that its text stays one step; one that is an identifier still prints bare.
        #[test]
        fn string_path_step_round_trip() {
            use partiql_common::pretty::ToPretty;
            for (q, printed) in [
                (
                    "SELECT x.'it''s' FROM t AS x",
                    "SELECT x.'it''s' FROM t AS x",
                ),
                ("SELECT x.'a b' FROM t AS x", "SELECT x.'a b' FROM t AS x"),
                (
                    "SELECT x.'b, ''c'' AS q' FROM t AS x",
                    "SELECT x.'b, ''c'' AS q' FROM t AS x",
                ),
                (
                    "SELECT x.'a FROM u --' FROM t AS x",
                    "SELECT x.'a FROM u --' FROM t AS x",
                ),
                ("SELECT x.'a' FROM t AS x", "SELECT x.a FROM t AS x"),
                (
                    "SELECT x.a.\"B\" FROM t AS x",
                    "SELECT x.a.\"B\" FROM t AS x",
                ),
                // the edges of the identifier form
                ("SELECT x.'$' FROM t AS x", "SELECT x.$ FROM t AS x"),
                ("SELECT x.'_a1' FROM t AS x", "SELECT x._a1 FROM t AS x"),
                ("SELECT x.'1a' FROM t AS x", "SELECT x.'1a' FROM t AS x"),
                (
                    "SELECT x.'\u{e9}' FROM t AS x",
                    "SELECT x.'\u{e9}' FROM t AS x",
                ),
                ("SELECT x.'' FROM t AS x", "SELECT x.'' FROM t AS x"),
            ] {
                assert_eq!(parse!(q).to_pretty_string(80).unwrap(), printed, "{q}");
                assert_round_trip(q);
            }
        }

        // A lexing error right after an identifier is reported, not dropped by the look-ahead
        // for a special form such as `TRIM(`, which used to end the input there silently.
        #[test]
        fn lex_error_after_identifier() {
            for query in [
                "SELECT a ' FROM t",
                r#"SELECT a " FROM t"#,
                "SELECT t.a ' FROM t",
                "SELECT trim ' FROM t",
                // inside a special form, where the error used to surface as an unexpected end
                // of input
                "SELECT TRIM(BOTH ' FROM t)",
                "SELECT SUBSTRING(a FROM 1 ') FROM t",
            ] {
                let errors = parse_partiql(query).unwrap_err().errors;
                assert!(
                    matches!(errors.as_slice(), [ParseError::LexicalError(_)]),
                    "{query}: {errors:?}"
                );
            }
        }

        #[test]
        fn null() {
            parse!("NULL");
        }

        #[test]
        fn missing() {
            parse!("MISSING");
        }

        #[test]
        fn true_() {
            parse!("TRUE");
        }

        #[test]
        fn false_() {
            parse!("FALSE");
        }

        #[test]
        fn string() {
            parse!("'foo'");
            parse!("'embe''ded'");
        }

        #[test]
        fn numeric() {
            parse!("42");
            parse!("7.");
            parse!(".00125");
            parse!("5.5");
            parse!("17e2");
            parse!("1.317e-3");
            parse!("3141.59265e-03");
        }

        #[test]
        fn time() {
            parse!("time '22:12'");
            parse!("time(10) '22:12'");
            parse!("time WITH TIME ZONE '22:12'");
            parse!("time WITHOUT TIME ZONE '22:12'");
            parse!("time(10) WITH TIME ZONE '22:12'");
            parse!("time(10) WITHOUT TIME ZONE '22:12'");
            parse!("time (10) WITH TIME ZONE '22:12'");
            parse!("time (10) WITHOUT TIME ZONE '22:12'");
        }

        #[test]
        fn ion() {
            parse!(r#" `[{'a':1, 'b':1}, {'a':2}, "foo"]` "#);
            parse!(
                r#" ```[{'a':1, 'b':1}, {'a':2}, "foo", 'a`b', "a`b", '''`s''', {{"a`b"}}]``` "#
            );
            parse!(
                r#" `{'a':1, // comment ' "
                      'b':1} ` "#
            );
            parse!(
                r#" `{'a' // comment ' "
                       :1, /* 
                               comment 
                              */
                      'b':1} ` "#
            );
        }
    }

    mod interval {
        use super::*;
        use ast::DatetimeField::*;
        use ast::IntervalQualifier::{Range, Single};

        fn single(
            field: ast::DatetimeField,
            p: Option<u32>,
            s: Option<u32>,
        ) -> ast::IntervalQualifier {
            Single {
                field,
                precision: p,
                fractional_precision: s,
            }
        }

        fn range(
            start: ast::DatetimeField,
            p: Option<u32>,
            end: ast::DatetimeField,
            s: Option<u32>,
        ) -> ast::IntervalQualifier {
            Range {
                start,
                start_precision: p,
                end,
                end_fractional_precision: s,
            }
        }

        // `INTERVAL <string> <qualifier>`
        #[test]
        fn interval_literal() {
            for (query, text, qualifier) in [
                ("INTERVAL '10' YEAR", "10", single(Year, None, None)),
                ("interval '-3' month", "-3", single(Month, None, None)),
                ("INTERVAL '5' DAY", "5", single(Day, None, None)),
                ("INTERVAL '8' HOUR", "8", single(Hour, None, None)),
                ("INTERVAL '45' MINUTE", "45", single(Minute, None, None)),
                (
                    "INTERVAL '10.234' SECOND",
                    "10.234",
                    single(Second, None, None),
                ),
                ("INTERVAL '10' YEAR (2)", "10", single(Year, Some(2), None)),
                (
                    "INTERVAL '10.234' SECOND (2, 3)",
                    "10.234",
                    single(Second, Some(2), Some(3)),
                ),
                (
                    "INTERVAL '10-3' YEAR TO MONTH",
                    "10-3",
                    range(Year, None, Month, None),
                ),
                (
                    "INTERVAL '10-3' YEAR (2) TO MONTH",
                    "10-3",
                    range(Year, Some(2), Month, None),
                ),
                (
                    "INTERVAL '10 3' DAY TO HOUR",
                    "10 3",
                    range(Day, None, Hour, None),
                ),
                (
                    "INTERVAL '10 3:4' DAY TO MINUTE",
                    "10 3:4",
                    range(Day, None, Minute, None),
                ),
                (
                    "INTERVAL '10 3:4:5.678' DAY TO SECOND",
                    "10 3:4:5.678",
                    range(Day, None, Second, None),
                ),
                (
                    "INTERVAL '2 3:4:5.000006' DAY (2) TO SECOND (6)",
                    "2 3:4:5.000006",
                    range(Day, Some(2), Second, Some(6)),
                ),
                (
                    "INTERVAL '10:30' HOUR TO MINUTE",
                    "10:30",
                    range(Hour, None, Minute, None),
                ),
                (
                    "INTERVAL '3:4.567' MINUTE (2) TO SECOND (3)",
                    "3:4.567",
                    range(Minute, Some(2), Second, Some(3)),
                ),
            ] {
                match parse_expr(query) {
                    ast::Expr::Lit(l) => assert_eq!(
                        l.node,
                        ast::Lit::TypedLit(text.to_string(), ast::Type::IntervalType(qualifier)),
                        "{query}"
                    ),
                    other => panic!("{query}: {other:?}"),
                }
            }
            parse!("SELECT INTERVAL '10' YEAR AS i FROM T");
            parse!("SELECT INTERVAL '1' DAY d FROM T");
            parse!("SELECT t.a + INTERVAL '1-6' YEAR TO MONTH FROM t WHERE t.b > INTERVAL '5' DAY");
        }

        // `INTERVAL <qualifier>` as a type
        #[test]
        fn interval_type() {
            let cast_type = |q: &str| match parse_expr(q) {
                ast::Expr::Call(c) => match &c.node.args[1].node {
                    ast::CallArg::NamedType(t) => t.ty.clone(),
                    other => panic!("{q}: {other:?}"),
                },
                other => panic!("{q}: {other:?}"),
            };
            for (query, qualifier) in [
                ("CAST(t.a AS INTERVAL YEAR)", single(Year, None, None)),
                (
                    "CAST(t.a AS INTERVAL MONTH (2))",
                    single(Month, Some(2), None),
                ),
                (
                    "CAST(t.a AS INTERVAL SECOND (2, 3))",
                    single(Second, Some(2), Some(3)),
                ),
                (
                    "CAST(t.a AS INTERVAL YEAR TO MONTH)",
                    range(Year, None, Month, None),
                ),
                (
                    "CAST(t.a AS INTERVAL DAY TO SECOND (9))",
                    range(Day, None, Second, Some(9)),
                ),
                (
                    "CAST(t.a AS interval hour(2) to second(3))",
                    range(Hour, Some(2), Second, Some(3)),
                ),
            ] {
                assert_eq!(
                    cast_type(query),
                    ast::Type::IntervalType(qualifier),
                    "{query}"
                );
            }
        }

        // Malformed qualifiers are errors: a missing or unknown field, SECOND as a range start,
        // a precision where none is allowed or too many, and a precision beyond 32 bits.
        #[test]
        fn interval_errors() {
            for query in [
                "INTERVAL '1' WEEK",
                "INTERVAL '1'",
                "INTERVAL '1' MONTH (2, 3)",
                "INTERVAL '1' SECOND TO MINUTE",
                "INTERVAL '1' YEAR TO MONTH (2)",
                "INTERVAL '1' DAY (2, 3) TO HOUR",
                "INTERVAL '1' DAY TO SECOND (2, 3)",
                "INTERVAL '1' DAY (99999999999)",
                "CAST(t.a AS INTERVAL fortnight)",
            ] {
                assert!(parse_partiql(query).is_err(), "{query}");
            }
        }

        // A precision beyond 32 bits is an error that gives the maximum, 9.
        #[test]
        fn interval_precision_error_message() {
            for query in [
                "INTERVAL '1' DAY(3000000000)",
                "INTERVAL '1' SECOND(2, 2147483648)",
                "CAST(x AS INTERVAL DAY(99999999999) TO HOUR)",
            ] {
                let errors = format!("{:?}", parse_partiql(query).unwrap_err().errors);
                assert!(
                    errors.contains("an interval precision must be at most 9"),
                    "{query}: {errors}"
                );
            }
        }

        // `INTERVAL` is reserved; `TO` is non-reserved and still names
        // a variable, also inside special forms and as a named argument.
        #[test]
        fn interval_keywords() {
            for query in [
                "to",
                "SELECT to, t.to FROM t",
                "SELECT CAST(t.to AS INT) FROM t",
                "SELECT COUNT(DISTINCT t.to) FROM t",
                "SELECT SUBSTRING(t.to FROM 2) FROM t",
                "SELECT TRIM(LEADING 'a' FROM t.to) FROM t",
                "SELECT f(to: 1) FROM t",
                // an interval literal after the first token of a special form's argument
                "SELECT CAST(t.a + INTERVAL '1' DAY AS STRING) FROM t",
                "SELECT CAST(-INTERVAL '1' DAY AS STRING) FROM t",
                "SELECT COUNT(DISTINCT t.d + INTERVAL '1' DAY) FROM t",
                r#"SELECT "interval" FROM t"#,
            ] {
                parse!(query);
            }
            for query in ["SELECT interval FROM t", "interval - '1'"] {
                assert!(parse_partiql(query).is_err(), "{query}");
            }
        }

        // A minus sign before the string applies to the literal: `INTERVAL -'1' DAY` is
        // `-(INTERVAL '1' DAY)`, the same as a minus sign before INTERVAL; a plus sign is
        // dropped.
        #[test]
        fn interval_signed() {
            match parse_expr("INTERVAL -'1' DAY") {
                ast::Expr::UniOp(u) => {
                    assert_eq!(u.node.kind, ast::UniOpKind::Neg);
                    assert!(
                        matches!(*u.node.expr, ast::Expr::Lit(ref l) if matches!(l.node, ast::Lit::TypedLit(_, ast::Type::IntervalType(_)))),
                        "{u:?}"
                    );
                }
                other => panic!("{other:?}"),
            }
            assert_eq!(
                shape("INTERVAL + '1-2' YEAR TO MONTH"),
                shape("INTERVAL '1-2' YEAR TO MONTH")
            );
            // the minus sign is then the same as one before INTERVAL
            assert_eq!(shape("INTERVAL -'1' DAY"), shape("-INTERVAL '1' DAY"));
            parse!("SELECT INTERVAL -'1' DAY AS d FROM t");
        }

        // Precisions in their allowed ranges: a leading field precision 1 to 9 and a
        // fractional seconds precision 0 to 9, for a single field and a range alike.
        #[test]
        fn interval_precision_bounds() {
            for query in [
                "INTERVAL '1' DAY(0)",
                "INTERVAL '1' SECOND(0)",
                "INTERVAL '1' YEAR(0) TO MONTH",
                "INTERVAL '1' DAY(10) TO HOUR",
                "INTERVAL '1' DAY TO SECOND(10)",
                "INTERVAL '1' DAY(3000000000)",
                "INTERVAL '1' SECOND(2, 3000000000)",
                "CAST(x AS INTERVAL DAY(0))",
                "INTERVAL '1' DAY(10)",
                "INTERVAL '1' DAY(12)",
                "INTERVAL '1' SECOND(10)",
                "INTERVAL '1' SECOND(2, 10)",
                "INTERVAL '1' SECOND(2, 100)",
                "INTERVAL '1' SECOND(2147483647, 2147483647)",
                "CAST(x AS INTERVAL YEAR(10))",
            ] {
                assert!(parse_partiql(query).is_err(), "{query}");
            }
            for query in [
                "INTERVAL '1' DAY(1)",
                "INTERVAL '1' DAY(9)",
                "INTERVAL '1' SECOND(1, 0)",
                "INTERVAL '1' SECOND(9, 9)",
                "INTERVAL '1' YEAR(1) TO MONTH",
                "INTERVAL '1' DAY(9) TO HOUR",
                "INTERVAL '1' DAY TO SECOND(0)",
                "INTERVAL '1' DAY TO SECOND(9)",
            ] {
                parse!(query);
            }
        }

        // `TO` and `INTERVAL` are keywords, so they no longer name an alias, a table or an
        // EXCLUDE path step unless quoted; these parsed before. `INTERVAL` is also no longer a
        // path step in an expression, nor a type name by itself.
        #[test]
        fn interval_keywords_as_names_need_quotes() {
            for (bare, quoted) in [
                ("SELECT a AS to FROM t", r#"SELECT a AS "to" FROM t"#),
                ("SELECT a to FROM t", r#"SELECT a "to" FROM t"#),
                ("SELECT a FROM t AS to", r#"SELECT a FROM t AS "to""#),
                (
                    "SELECT a FROM t AS x AT to",
                    r#"SELECT a FROM t AS x AT "to""#,
                ),
                (
                    "SELECT * EXCLUDE t.to FROM t",
                    r#"SELECT * EXCLUDE t."to" FROM t"#,
                ),
                (
                    "SELECT x FROM t GROUP BY x GROUP AS to",
                    r#"SELECT x FROM t GROUP BY x GROUP AS "to""#,
                ),
                ("CREATE TABLE to", r#"CREATE TABLE "to""#),
                ("SELECT t.interval FROM t", r#"SELECT t."interval" FROM t"#),
                ("CAST(x AS INTERVAL)", r#"CAST(x AS "INTERVAL")"#),
            ] {
                assert!(parse_partiql(bare).is_err(), "{bare}");
                parse!(quoted);
            }
        }

        // A lexing error right after TO is reported, not dropped.
        #[test]
        fn to_lex_error_after() {
            assert!(parse_partiql("SELECT t.to\u{20ac} FROM t").is_err());
        }

        // INTERVAL and OVERLAPS together: intervals as period bounds, and TO and OVERLAPS as
        // names in one query.
        #[test]
        fn interval_with_overlaps() {
            let q = "(t.a, t.a + INTERVAL '1' DAY) OVERLAPS (t.b, INTERVAL '2:30' HOUR TO MINUTE)";
            match parse_expr(q) {
                ast::Expr::Overlaps(o) => {
                    assert!(matches!(*o.node.lhs, ast::Expr::List(_)), "{q}");
                }
                other => panic!("{q}: {other:?}"),
            }
            assert_round_trip(q);
            assert_round_trip("SELECT to, overlaps, f(to: 1, overlaps: 2) FROM t");
            let q = "(x, INTERVAL -'1' DAY) OVERLAPS (y, z) AND t.to";
            match parse_expr(q) {
                ast::Expr::BinOp(b) => {
                    assert_eq!(b.node.kind, ast::BinOpKind::And, "{q}");
                    assert!(matches!(*b.node.lhs, ast::Expr::Overlaps(_)), "{q}");
                }
                other => panic!("{q}: {other:?}"),
            }
            assert_round_trip(q);
        }

        // `TO`, like the other non-reserved keywords, may name a function argument.
        #[test]
        fn to_argument_name() {
            for query in ["f(to: 1)", "f(simple: 1, to: 2)"] {
                parse!(query);
            }
        }

        // The pretty-printed literal and type parse back to the same AST.
        #[test]
        fn interval_pretty_round_trip() {
            use partiql_common::pretty::ToPretty;
            for (text, expected) in [
                ("INTERVAL '10' YEAR(2)", "INTERVAL '10' YEAR(2)"),
                (
                    "INTERVAL '10.234' SECOND(2, 3)",
                    "INTERVAL '10.234' SECOND(2, 3)",
                ),
                (
                    "INTERVAL '2 3:4:5.000006' DAY(2) TO SECOND(6)",
                    "INTERVAL '2 3:4:5.000006' DAY(2) TO SECOND(6)",
                ),
                (
                    "INTERVAL '10-3' YEAR TO MONTH",
                    "INTERVAL '10-3' YEAR TO MONTH",
                ),
                // parses: the field order is checked when planning (partiql-irgen), not here
                ("INTERVAL '1' MONTH TO YEAR", "INTERVAL '1' MONTH TO YEAR"),
                ("INTERVAL -'1' DAY", "-INTERVAL '1' DAY"),
                (
                    "CAST(t.a AS INTERVAL DAY(2) TO SECOND(3))",
                    r#"CAST(t.a, "AS":INTERVAL DAY(2) TO SECOND(3))"#,
                ),
            ] {
                let printed = parse!(text).to_pretty_string(80).unwrap();
                assert_eq!(printed, expected, "{text}");
                assert_eq!(shape(&printed), shape(text), "{text}");
            }
        }

        // A hand-built qualifier the parser does not make prints as text that parses to the
        // qualifier it means (a `SECOND` with only a fractional precision gets the default
        // leading precision, 2) or, if no text means it, fails to parse.
        #[test]
        fn hand_built_interval_qualifier_prints() {
            use partiql_common::pretty::ToPretty;
            let print = |q: ast::IntervalQualifier| {
                format!("INTERVAL '1' {}", q.to_pretty_string(80).unwrap())
            };
            let printed = print(ast::IntervalQualifier::Single {
                field: ast::DatetimeField::Second,
                precision: None,
                fractional_precision: Some(3),
            });
            assert_eq!(shape(&printed), shape("INTERVAL '1' SECOND(2, 3)"));
            for q in [
                ast::IntervalQualifier::Single {
                    field: ast::DatetimeField::Day,
                    precision: None,
                    fractional_precision: Some(3),
                },
                ast::IntervalQualifier::Range {
                    start: ast::DatetimeField::Day,
                    start_precision: None,
                    end: ast::DatetimeField::Hour,
                    end_fractional_precision: Some(3),
                },
            ] {
                let printed = print(q);
                let res = parse_partiql(&printed);
                assert!(res.is_err(), "{printed}");
            }
        }

        // A type argument of a call pretty-prints (it panicked in `todo!` before) and parses back.
        #[test]
        fn type_argument_pretty_round_trip() {
            use partiql_common::pretty::ToPretty;
            for text in [
                "CAST(x AS DATE)",
                "CAST(x AS VARCHAR(5))",
                "CAST(x AS TIME WITH TIME ZONE)",
            ] {
                let printed = parse!(text).to_pretty_string(80).unwrap();
                assert_eq!(shape(&printed), shape(text), "{text} -> {printed}");
            }
        }
    }

    mod overlaps {
        use super::*;

        fn bin(q: &str) -> ast::BinOp {
            match parse_expr(q) {
                ast::Expr::BinOp(b) => b.node,
                other => panic!("{q}: {other:?}"),
            }
        }

        /// The `Overlaps` node parsed from `q`.
        fn ovl(q: &str) -> ast::Overlaps {
            match parse_expr(q) {
                ast::Expr::Overlaps(o) => o.node,
                other => panic!("{q}: {other:?}"),
            }
        }

        fn is_ovl(e: &ast::Expr) -> bool {
            matches!(e, ast::Expr::Overlaps(_))
        }

        // `<period> OVERLAPS <period>`
        #[test]
        fn overlaps() {
            for query in [
                "(DATE '2023-01-01', DATE '2023-01-10') OVERLAPS (DATE '2023-01-05', DATE '2023-01-15')",
                "(TIME '10:00:00', TIME '12:00:00') OVERLAPS (TIME '11:00:00', TIME '13:00:00')",
                "(t.a, t.b) overlaps (t.c, t.d)",
                "[DATE '2023-01-01', DATE '2023-01-10'] OVERLAPS <<DATE '2023-01-05', DATE '2023-01-15'>>",
            ] {
                ovl(query);
            }
            // binds tighter than `AND` and `=`, looser than `||`
            let b = bin("(a, b) OVERLAPS (c, d) AND x");
            assert_eq!(b.kind, ast::BinOpKind::And);
            assert!(is_ovl(&b.lhs));
            let b = bin("(a, b) OVERLAPS (c, d) = TRUE");
            assert_eq!(b.kind, ast::BinOpKind::Eq);
            let b = ovl("a || b OVERLAPS c || d");
            assert!(
                matches!(*b.lhs, ast::Expr::BinOp(ref l) if l.node.kind == ast::BinOpKind::Concat)
            );
            assert!(
                matches!(*b.rhs, ast::Expr::BinOp(ref r) if r.node.kind == ast::BinOpKind::Concat)
            );
            // left-associative
            let b = ovl("a OVERLAPS b OVERLAPS c");
            assert!(is_ovl(&b.lhs));
            for query in [
                "SELECT (DATE '2023-01-01', DATE '2023-01-10') OVERLAPS (DATE '2023-01-05', DATE '2023-01-15') FROM T",
                "SELECT * FROM T WHERE (T.a, T.b) OVERLAPS (T.c, T.d) AND T.e",
                "SELECT (T.col_date, T.col_date) OVERLAPS (DATE '2023-01-01', DATE '2023-12-31') FROM T_INTERVALS as T",
            ] {
                parse!(query);
            }
            // `OVERLAPS` is non-reserved: it still names a variable.
            parse!("SELECT overlaps FROM t");
            parse!("(overlaps, b) OVERLAPS (c, overlaps)");
            parse!("SELECT CAST(t.overlaps AS INT), COUNT(DISTINCT t.overlaps) FROM t");
            parse!("SELECT f(overlaps: 1) FROM t");
            assert!(parse_partiql("(a, b) OVERLAPS").is_err());
        }

        // Comparisons and `IS` keep their own levels, looser than OVERLAPS, so these trees
        // nest OVERLAPS inside them.
        #[test]
        fn overlaps_precedence_vs_comparisons() {
            // `x = ((a, b) OVERLAPS (c, d))`
            let b = bin("x = (a, b) OVERLAPS (c, d)");
            assert_eq!(b.kind, ast::BinOpKind::Eq);
            assert!(is_ovl(&b.rhs));
            // `x IS (NULL OVERLAPS y)`
            let b = bin("x IS NULL OVERLAPS y");
            assert_eq!(b.kind, ast::BinOpKind::Is);
            assert!(is_ovl(&b.rhs));
            // `(p AND ((a, b) OVERLAPS (c, d))) OR q`
            let b = bin("p AND (a, b) OVERLAPS (c, d) OR q");
            assert_eq!(b.kind, ast::BinOpKind::Or);
            match *b.lhs {
                ast::Expr::BinOp(ref l) => {
                    assert_eq!(l.node.kind, ast::BinOpKind::And);
                    assert!(is_ovl(&l.node.rhs));
                }
                ref other => panic!("{other:?}"),
            }
        }

        // `OVERLAPS` is a keyword, so it no longer names an alias, a table or an EXCLUDE path
        // step unless quoted; these parsed before.
        #[test]
        fn overlaps_as_name_needs_quotes() {
            for (bare, quoted) in [
                (
                    "SELECT x AS overlaps FROM t",
                    r#"SELECT x AS "overlaps" FROM t"#,
                ),
                ("SELECT x overlaps FROM t", r#"SELECT x "overlaps" FROM t"#),
                (
                    "SELECT * FROM t AS overlaps",
                    r#"SELECT * FROM t AS "overlaps""#,
                ),
                (
                    "SELECT * FROM t AS x AT overlaps",
                    r#"SELECT * FROM t AS x AT "overlaps""#,
                ),
                (
                    "SELECT * EXCLUDE t.overlaps FROM t AS t",
                    r#"SELECT * EXCLUDE t."overlaps" FROM t AS t"#,
                ),
                (
                    "SELECT x FROM t GROUP BY x GROUP AS overlaps",
                    r#"SELECT x FROM t GROUP BY x GROUP AS "overlaps""#,
                ),
                ("CREATE TABLE overlaps", r#"CREATE TABLE "overlaps""#),
                (
                    "INSERT INTO overlaps SELECT * FROM t",
                    r#"INSERT INTO "overlaps" SELECT * FROM t"#,
                ),
            ] {
                assert!(parse_partiql(bare).is_err(), "{bare}");
                parse!(quoted);
            }
        }

        // A lexing error right after OVERLAPS is reported, not dropped.
        #[test]
        fn overlaps_lex_error_after() {
            assert!(parse_partiql("a OVERLAPS\u{20ac} b").is_err());
            assert!(parse_partiql("SELECT t.overlaps\u{20ac} FROM t").is_err());
        }

        // `overlaps` as a function name and OVERLAPS inside a special form still parse.
        #[test]
        fn overlaps_in_calls() {
            match parse_expr("overlaps(1, 2)") {
                ast::Expr::Call(c) => assert_eq!(c.node.func_name.value, "overlaps"),
                other => panic!("{other:?}"),
            }
            match parse_expr("CAST((a, b) OVERLAPS (c, d) AS BOOL)") {
                ast::Expr::Call(c) => match &c.node.args[0].node {
                    ast::CallArg::Positional(e) => assert!(is_ovl(e), "{e:?}"),
                    other => panic!("{other:?}"),
                },
                other => panic!("{other:?}"),
            }
        }

        // A lexing error right after a function argument's name, or after another name the
        // special-form preprocessor peeks past, is reported rather than dropped (issue #766).
        #[test]
        fn lex_error_after_argument_name_is_reported() {
            for query in [
                "f(any\u{20ac}: 1)",
                "f(foo\u{20ac}: 1)",
                "SELECT a\u{20ac} FROM t",
            ] {
                assert!(parse_partiql(query).is_err(), "{query}");
            }
        }

        // Any non-reserved keyword may name a function argument, as an identifier may.
        #[test]
        fn non_reserved_keyword_argument_name() {
            for query in ["f(overlaps: 1)", "f(any: 1)", "f(simple: 1, overlaps: 2)"] {
                parse!(query);
            }
        }

        #[test]
        fn distinct_pretty_round_trip() {
            assert_round_trip("SELECT DISTINCT a, b FROM t");
            assert_round_trip("SELECT DISTINCT * FROM t");
            assert_round_trip("SELECT DISTINCT VALUE a FROM t");
            assert_round_trip("SELECT ALL a FROM t");
        }

        // The pretty-printed predicate parses back to the same operator.
        #[test]
        fn overlaps_pretty_round_trip() {
            for q in [
                "(a, b) OVERLAPS (c, d)",
                "(DATE '2023-01-01', x) OVERLAPS [y, z]",
                "(a, b) OVERLAPS (c, d) OVERLAPS (e, f)",
                "x = (a, b) OVERLAPS (c, d)",
            ] {
                assert_round_trip(q);
            }
        }
    }

    mod window {
        use super::*;

        fn window(q: &str) -> ast::WindowCall {
            match parse_expr(q) {
                ast::Expr::WindowCall(w) => w.node,
                other => panic!("{q}: {other:?}"),
            }
        }

        fn spec(w: &ast::WindowCall) -> &ast::WindowSpec {
            match &w.window {
                ast::WindowNameOrSpec::Spec(s) => &s.node,
                other => panic!("{other:?}"),
            }
        }

        // `<window function> OVER (...)`
        #[test]
        fn window_function() {
            for (query, name, args, partitions, order_keys) in [
                ("ROW_NUMBER() OVER (ORDER BY a)", "ROW_NUMBER", 0, 0, 1),
                ("rank() over (order by a desc)", "rank", 0, 0, 1),
                (
                    "DENSE_RANK() OVER (PARTITION BY b ORDER BY a)",
                    "DENSE_RANK",
                    0,
                    1,
                    1,
                ),
                (
                    "PERCENT_RANK() OVER (PARTITION BY b, t.c)",
                    "PERCENT_RANK",
                    0,
                    2,
                    0,
                ),
                ("CUME_DIST() OVER ()", "CUME_DIST", 0, 0, 0),
                ("LAG(a) OVER (ORDER BY a)", "LAG", 1, 0, 1),
                ("LEAD(a, 1) OVER (ORDER BY a)", "LEAD", 2, 0, 1),
                ("LAG(a, 2, NULL) OVER (ORDER BY a, b, c)", "LAG", 3, 0, 3),
                (
                    "RANK() OVER (PARTITION BY a ORDER BY b ASC, c DESC)",
                    "RANK",
                    0,
                    1,
                    2,
                ),
            ] {
                let w = window(query);
                assert_eq!(w.call.func_name().value, name, "{query}");
                assert_eq!(w.call.args().len(), args, "{query}");
                assert_eq!(w.null_treatment, None, "{query}");
                let s = spec(&w);
                assert_eq!(s.existing_name, None, "{query}");
                assert_eq!(s.partition_by.len(), partitions, "{query}");
                assert_eq!(
                    s.order_by.as_ref().map_or(0, |o| o.node.sort_specs.len()),
                    order_keys,
                    "{query}"
                );
            }
            for (query, treatment) in [
                (
                    "LAG(a, 1) IGNORE NULLS OVER (ORDER BY a)",
                    ast::NullTreatment::IgnoreNulls,
                ),
                (
                    "LEAD(a, 1) RESPECT NULLS OVER (ORDER BY a)",
                    ast::NullTreatment::RespectNulls,
                ),
            ] {
                assert_eq!(window(query).null_treatment, Some(treatment), "{query}");
            }
            // a window name, and an existing window name in a specification
            let w = window("ROW_NUMBER() OVER w");
            assert!(matches!(w.window, ast::WindowNameOrSpec::Name(ref n) if n.value == "w"));
            let w = window("ROW_NUMBER() OVER (w ORDER BY a)");
            assert_eq!(
                spec(&w).existing_name.as_ref().map(|n| n.value.as_str()),
                Some("w")
            );
            for query in [
                "SELECT a, ROW_NUMBER() OVER (PARTITION BY b ORDER BY a) FROM T",
                "SELECT a, COUNT(*), ROW_NUMBER() OVER (ORDER BY COUNT(*)) FROM T GROUP BY a",
                "SELECT a, LEAD(a, 2, FALSE) OVER (ORDER BY a) AS l FROM T",
                "WITH cte1 AS (SELECT a, b FROM SIMPLE_T) SELECT ROW_NUMBER() OVER (ORDER BY a) AS rn, COUNT(*) AS cnt, a FROM cte1 GROUP BY a",
            ] {
                parse!(query);
            }
        }

        // The forms the parser checks before OVER (see `WindowCall`); each input fails with the
        // error named beside it. Any other call is accepted (`any_call_before_over`).
        #[test]
        fn window_function_errors() {
            // The full message of each of the three reasons.
            const NO_ARGS: &str = "invalid window function call: RANK, DENSE_RANK, PERCENT_RANK, CUME_DIST and ROW_NUMBER take no arguments";
            const LEAD_LAG: &str = "invalid window function call: LEAD and LAG take (<expr> [, <non-negative integer offset> [, <default>]])";
            const NULLS: &str = "invalid window function call: RESPECT NULLS and IGNORE NULLS follow only LEAD, LAG, FIRST_VALUE, LAST_VALUE and NTH_VALUE";
            const PRESERVE: &str = "ORDER BY PRESERVE is not allowed in a window specification";
            let error = |q: &str| {
                let errors = parse_partiql(q).unwrap_err().errors;
                match errors.as_slice() {
                    [ParseError::SyntaxError(e)] => e.inner.clone(),
                    [ParseError::UnexpectedEndOfInput(_)] => "end of input".to_string(),
                    other => panic!("{q}: {other:?}"),
                }
            };
            for (query, expected) in [
                ("RANK(a) OVER (ORDER BY a)", NO_ARGS),
                ("ROW_NUMBER() IGNORE NULLS OVER (ORDER BY a)", NULLS),
                // a null treatment follows neither an aggregation call nor another function
                ("SUM(a) IGNORE NULLS OVER (ORDER BY a)", NULLS),
                ("foo(a) RESPECT NULLS OVER (ORDER BY a)", NULLS),
                (r#""LAG"(a) IGNORE NULLS OVER (ORDER BY a)"#, NULLS),
                ("LAG() OVER (ORDER BY a)", LEAD_LAG),
                ("LAG(a, b) OVER (ORDER BY a)", LEAD_LAG),
                ("LAG(a, 1, 2, 3) OVER (ORDER BY a)", LEAD_LAG),
                // the offset must be a non-negative integer literal, also when a minus sign
                // folds into the literal, and an integer beyond i64 (a decimal) is not one
                ("LAG(a, -1) OVER (ORDER BY a)", LEAD_LAG),
                ("LAG(a, -9223372036854775808) OVER (ORDER BY a)", LEAD_LAG),
                (
                    "LEAD(a, - 9223372036854775808, 0) OVER (ORDER BY a)",
                    LEAD_LAG,
                ),
                ("LAG(a, 1.5) OVER (ORDER BY a)", LEAD_LAG),
                ("LAG(a, 99999999999999999999) OVER (ORDER BY a)", LEAD_LAG),
                // beyond the range of a decimal, the literal itself is the error
                (
                    "LAG(a, 79228162514264337593543950336) OVER (ORDER BY a)",
                    "invalid literal",
                ),
                ("ROW_NUMBER() OVER (ORDER BY PRESERVE)", PRESERVE),
                ("ROW_NUMBER() OVER (ORDER BY a", "end of input"),
                ("ROW_NUMBER() OVER", "end of input"),
            ] {
                let got = error(query);
                assert!(got.starts_with(expected), "{query}: {got}");
            }
            // the largest offset and offset 0 are accepted
            parse!("LAG(a, 9223372036854775807) OVER (ORDER BY a)");
            parse!("LEAD(a, 0, a) OVER (ORDER BY a)");
        }

        // Any call may stand before OVER, an aggregation call too; which names are window
        // functions is left to planning (issue #783). A null treatment follows only LEAD, LAG,
        // FIRST_VALUE, LAST_VALUE and NTH_VALUE.
        #[test]
        fn any_call_before_over() {
            for query in [
                "SUM(a) OVER (ORDER BY b)",
                "COUNT(*) OVER (PARTITION BY a)",
                "COUNT(DISTINCT a) OVER (PARTITION BY b)",
                "AVG(a) OVER w",
                "MIN(a) OVER (ORDER BY b)",
                "MAX(a) OVER (ORDER BY b)",
                "NTILE(4) OVER (ORDER BY a)",
                "FIRST_VALUE(a) OVER (ORDER BY b)",
                "LAST_VALUE(a) IGNORE NULLS OVER (ORDER BY b)",
                "NTH_VALUE(a, 2) RESPECT NULLS OVER (ORDER BY b)",
                "foo(a) OVER (ORDER BY a)",
                r#""LAG"(a, b) OVER (ORDER BY a)"#,
                "SELECT SUM(t.a) OVER (PARTITION BY t.b ORDER BY t.c) AS s FROM t",
            ] {
                if !query.starts_with("SELECT") {
                    let w = window(query);
                    let is_agg = matches!(w.call, ast::WindowFunction::CallAgg(_));
                    let name = w.call.func_name().value.to_ascii_uppercase();
                    assert_eq!(
                        is_agg,
                        matches!(name.as_str(), "SUM" | "COUNT" | "AVG" | "MIN" | "MAX"),
                        "{query}"
                    );
                }
                assert_round_trip(query);
            }
        }

        // The parser does not check where a window call appears or how a window spec combines
        // an existing window name with PARTITION BY: SQL:2023 6.10 SR 2 and 7.15 rule out each
        // of these, and planning is to reject them (lowering does not support window
        // functions yet). This test records what parses today, not intended semantics.
        #[test]
        fn window_positions_not_checked() {
            for query in [
                "SELECT a FROM t WHERE RANK() OVER (ORDER BY a) > 1",
                "SELECT a FROM t GROUP BY RANK() OVER (ORDER BY a)",
                "SELECT RANK() OVER (PARTITION BY ROW_NUMBER() OVER (ORDER BY b) ORDER BY a) FROM t",
                "SELECT RANK() OVER (w PARTITION BY b ORDER BY a) FROM t",
                "SELECT LAG(LAG(a) OVER (ORDER BY a)) OVER (ORDER BY a) FROM t",
                "SELECT SUM(RANK() OVER (ORDER BY a)) FROM t",
                "SELECT COUNT(DISTINCT RANK() OVER (ORDER BY a)) FROM t",
                "SELECT COUNT(DISTINCT LAG(a) RESPECT NULLS OVER (ORDER BY a)) FROM t",
            ] {
                parse!(query);
            }
        }

        // `OVER`, `PARTITION`, `IGNORE` and `RESPECT` are non-reserved: they still name variables.
        #[test]
        fn window_non_reserved() {
            for query in [
                "SELECT over, partition, ignore, respect FROM t",
                "SELECT t.over FROM t",
                "lag(over, 1) OVER (PARTITION BY partition ORDER BY respect)",
                "SELECT CAST(t.over AS INT), COUNT(DISTINCT t.partition) FROM t",
                "SELECT TRIM(LEADING ' ' FROM t.partition), SUBSTRING(t.over FROM 1) FROM t",
                "SELECT f(over: 1) FROM t",
                // and a window call inside a special form (CAST, SUBSTRING)
                "SELECT CAST(LAG(a) OVER (ORDER BY a) AS STRING) FROM t",
                "SELECT SUBSTRING(x FROM ROW_NUMBER() OVER (ORDER BY a)) FROM t",
                // with a null treatment, whose NULLS used to stop the special-form rewrite
                "SELECT CAST(LAG(a) IGNORE NULLS OVER (ORDER BY a) AS STRING) FROM t",
                "SELECT SUBSTRING(x FROM LAG(a) IGNORE NULLS OVER w) FROM t",
            ] {
                parse!(query);
            }
        }

        // `IGNORE` and `RESPECT` are not reserved: they
        // name aliases, tables and path steps, which parsed before; only `IGNORE NULLS` and
        // `RESPECT NULLS` (not followed by FIRST or LAST) are a null treatment.
        #[test]
        fn ignore_respect_as_names() {
            for query in [
                "SELECT a AS ignore FROM t",
                "SELECT a ignore, b respect FROM t",
                "SELECT x FROM t AS ignore AT respect",
                "SELECT * EXCLUDE t.ignore FROM t",
                "CREATE TABLE respect",
                "SELECT f(ignore: 1) FROM t",
                "SELECT x FROM t ORDER BY ignore NULLS FIRST, respect NULLS LAST",
                r#"SELECT LAG(a) "ignore" FROM t"#,
            ] {
                parse!(query);
            }
            let stmt = format!("{:?}", parse!("SELECT a AS ignore FROM t"));
            assert!(stmt.contains(r#"value: "ignore""#), "{stmt}");
            // The null treatment still parses, in any case and with a comment in between.
            for (query, treatment) in [
                (
                    "LAG(a) ignore nulls OVER (ORDER BY a)",
                    ast::NullTreatment::IgnoreNulls,
                ),
                (
                    "LEAD(a) Respect /* c */ NULLS OVER (ORDER BY a)",
                    ast::NullTreatment::RespectNulls,
                ),
            ] {
                assert_eq!(window(query).null_treatment, Some(treatment), "{query}");
            }
        }

        // `OVER` and `PARTITION` are non-reserved keywords: they no longer name an
        // alias, a table or an EXCLUDE path step unless quoted; these parsed before.
        #[test]
        fn over_partition_as_names_need_quotes() {
            for (bare, quoted) in [
                ("SELECT x AS over FROM t", r#"SELECT x AS "over" FROM t"#),
                (
                    "SELECT x FROM t AS partition",
                    r#"SELECT x FROM t AS "partition""#,
                ),
                (
                    "SELECT * EXCLUDE t.over FROM t",
                    r#"SELECT * EXCLUDE t."over" FROM t"#,
                ),
                ("CREATE TABLE over", r#"CREATE TABLE "over""#),
            ] {
                assert!(parse_partiql(bare).is_err(), "{bare}");
                parse!(quoted);
            }
        }

        // A lexing error right after OVER or PARTITION is reported, not dropped.
        #[test]
        fn over_lex_error_after() {
            assert!(parse_partiql("SELECT t.over\u{20ac} FROM t").is_err());
            assert!(parse_partiql("SELECT t.partition\u{20ac} FROM t").is_err());
        }

        // PARTITION BY takes any expression, not only column references.
        #[test]
        fn partition_by_expressions() {
            let w = window("RANK() OVER (PARTITION BY a + 1, f(b) ORDER BY c)");
            assert_eq!(spec(&w).partition_by.len(), 2);
        }

        // The pretty-printed window function parses back to the same structure.
        #[test]
        fn window_pretty_round_trip() {
            use partiql_common::pretty::ToPretty;
            for query in [
                "LAG(a, 1) IGNORE NULLS OVER (PARTITION BY b ORDER BY a DESC)",
                "ROW_NUMBER() OVER w",
                "RANK() OVER ()",
            ] {
                let printed = parse_expr(query).to_pretty_string(80).unwrap();
                assert_eq!(printed, query);
                let reprinted = parse_expr(&printed).to_pretty_string(80).unwrap();
                assert_eq!(reprinted, printed);
            }
        }

        // Window functions next to INTERVAL, OVERLAPS, TO and a string ending in a backslash:
        // each parses and pretty-prints back to the same tree.
        #[test]
        fn window_with_other_new_syntax() {
            for q in [
                "SELECT LAG(t.d, 1, t.d - INTERVAL '1' DAY) OVER (PARTITION BY t.k ORDER BY t.d) FROM t",
                r#"SELECT ROW_NUMBER() OVER (ORDER BY t.a) AS "to" FROM t"#,
                "SELECT RANK() OVER (PARTITION BY (t.a, t.b) OVERLAPS (t.c, t.d)) FROM t",
                r"SELECT LEAD(t.p, 1, '\') IGNORE NULLS OVER (PARTITION BY t.over ORDER BY t.to) FROM t",
            ] {
                assert_round_trip(q);
            }
            match parse_expr("LAG(x) OVER (ORDER BY y) OVERLAPS (a, b)") {
                ast::Expr::Overlaps(o) => {
                    assert!(matches!(*o.node.lhs, ast::Expr::WindowCall(_)), "{o:?}")
                }
                other => panic!("{other:?}"),
            }
        }
    }
    mod map_and_type_tests {
        use super::*;

        /// `t` written out in full: each word of a custom type with its parameter values, and
        /// a map's key and value types, so that a test sees every part of the type.
        fn type_text(t: &ast::Type) -> String {
            let param = |p: &ast::CustomTypeParam| match p {
                ast::CustomTypeParam::Lit(ast::Lit::Int64Lit(n)) => n.to_string(),
                ast::CustomTypeParam::Type(t) => type_text(t),
                other => format!("{other:?}"),
            };
            match t {
                ast::Type::CustomType(c) => c
                    .parts
                    .iter()
                    .map(|p| match p {
                        ast::CustomTypePart::Name(n) => n.value.clone(),
                        ast::CustomTypePart::Parameterized(n, args) => format!(
                            "{}({})",
                            n.value,
                            args.iter().map(param).collect::<Vec<_>>().join(", ")
                        ),
                        other => format!("{other:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
                ast::Type::MapType(k, v) => format!("MAP<{}, {}>", type_text(k), type_text(v)),
                other => format!("{other:?}"),
            }
        }

        // `MAP { <key>: <value>, ... }`
        #[test]
        fn map_constructor() {
            for (query, len) in [
                ("MAP {'a': 1, 'b': 2, 'c': 3}", 3),
                ("MAP {1.1: 'x', 2.2: 'y'}", 2),
                ("MAP {T.col_string: T.col_int32}", 1),
                ("MAP {T.col_int32 + 1: T.col_string}", 1),
                ("MAP {}", 0),
                ("map {'a': 1,}", 1),
            ] {
                match parse_expr(query) {
                    ast::Expr::Map(m) => assert_eq!(m.node.entries.len(), len, "{query}"),
                    other => panic!("{query}: {other:?}"),
                }
            }
            parse!("SELECT size(MAP {'a': 1, 'b': 2, 'c': 3}) FROM T_ALL_TYPES AS T");
            parse!("SELECT k, v FROM UNPIVOT MAP {'a': 1, 'b': 2} AS v AT k");
            // MAP is now a reserved keyword.
            assert!(parse_partiql("SELECT map FROM t").is_err());
            parse!(r#"SELECT "map", map_keys(m) FROM t"#);
        }

        // `<expr> IS [NOT] <type>`
        #[test]
        fn is_type() {
            for (query, not, ty) in [
                ("t1 IS DATE", false, "DATE"),
                ("t1 IS NOT DATE", true, "DATE"),
                ("t1 IS TIME", false, "TIME"),
                ("t1 IS NOT TIME", true, "TIME"),
                ("t1 IS TIMESTAMP", false, "TIMESTAMP"),
                ("t1 IS NOT TIMESTAMP", true, "TIMESTAMP"),
                ("t1 IS TIME WITH TIME ZONE", false, "TIME WITH TIME ZONE"),
                (
                    "t1 IS TIMESTAMP(3) WITHOUT TIME ZONE",
                    false,
                    "TIMESTAMP(3) WITHOUT TIME ZONE",
                ),
                ("t1 IS MAP<STRING, INT>", false, "MAP<STRING, INT>"),
                (
                    "t1 IS NOT MAP<STRING, MAP<STRING, INT>>",
                    true,
                    "MAP<STRING, MAP<STRING, INT>>",
                ),
            ] {
                match parse_expr(query) {
                    ast::Expr::IsType(i) => {
                        assert_eq!(type_text(&i.node.ty), ty, "{query}");
                        assert_eq!(i.node.not, not, "{query}");
                    }
                    other => panic!("{query}: {other:?}"),
                }
            }
            // The other `IS` forms are unchanged: `IS <expr>`, or its NOT.
            for query in [
                "t1 IS NULL",
                "t1 IS NOT MISSING",
                "t1 IS DATE '2023-01-01'",
                "t1 IS INT",
            ] {
                let e = match parse_expr(query) {
                    ast::Expr::UniOp(u) if u.node.kind == ast::UniOpKind::Not => *u.node.expr,
                    e => e,
                };
                assert!(
                    matches!(&e, ast::Expr::BinOp(b) if b.node.kind == ast::BinOpKind::Is),
                    "{query}: {e:?}"
                );
            }
            parse!("SELECT T.col_map_str_key IS MAP<STRING, INT> FROM T_ALL_TYPES AS T");
            // Only datetime and map types; other keyword sequences are not types.
            for query in [
                "x IS ZONE",
                "x IS WITH TIME ZONE",
                "x IS DATE DATE",
                "x IS DATE(3)",
            ] {
                assert!(parse_partiql(query).is_err(), "{query}");
            }
            parse!("SELECT * FROM t WHERE t.a IS DATE AND t.b IS NOT TIMESTAMP OR t.c IS NULL");
        }

        // `MAP<k, v>`, `CHARACTER VARYING [(n)]` and `DOUBLE PRECISION` as `CAST` targets
        #[test]
        fn cast_type_names() {
            let cast_type = |q: &str| match parse_expr(q) {
                ast::Expr::Call(c) => match &c.node.args[1].node {
                    ast::CallArg::NamedType(t) => t.ty.clone(),
                    other => panic!("{q}: {other:?}"),
                },
                other => panic!("{q}: {other:?}"),
            };
            let words = type_text;
            for (query, expected) in [
                (
                    "CAST('abc' AS character varying(5))",
                    "CharacterVaryingType(Some(5))",
                ),
                (
                    "CAST('abc' AS CHAR VARYING(5))",
                    "CharacterVaryingType(Some(5))",
                ),
            ] {
                assert_eq!(words(&cast_type(query)), expected, "{query}");
            }
            match cast_type("CAST(x AS MAP<STRING, ANY>)") {
                ast::Type::MapType(k, v) => {
                    assert_eq!(words(&k), "STRING");
                    assert_eq!(words(&v), "ANY");
                }
                other => panic!("{other:?}"),
            }
            match cast_type("CAST(x AS MAP<VARCHAR(3), MAP<STRING, BIGINT>>)") {
                ast::Type::MapType(k, v) => {
                    assert_eq!(words(&k), "CharacterVaryingType(Some(3))");
                    assert!(matches!(*v, ast::Type::MapType(_, _)));
                }
                other => panic!("{other:?}"),
            }
            parse!("SELECT CAST(T.col_map_str_key AS MAP<STRING, BIGINT>) FROM T_ALL_TYPES AS T");
            parse!("SELECT CAST(x AS MAP /* c */ <STRING, INT>) FROM t");
            // A missing comma between arguments is still reported as such.
            let err = format!("{:?}", parse_partiql("SELECT foo(a b) FROM t"));
            assert!(err.contains("UNQUOTED_IDENT"), "{err}");
            // CAST with a type pretty-prints (it panicked before).
            {
                use partiql_common::pretty::ToPretty;
                for query in [
                    "CAST(x AS MAP<STRING, INT>)",
                    "CAST(x AS CHARACTER VARYING(5))",
                    "CAST(x AS DATE)",
                ] {
                    let printed = parse!(query).to_pretty_string(80).unwrap();
                    assert!(printed.contains("AS"), "{query}: {printed}");
                }
            }
            // Other pairs of words are not types.
            assert!(parse_partiql("CAST(1 AS DOUBLE VARYING)").is_err());
            assert!(parse_partiql("CAST(1 AS DOUBLE PRECISION(3))").is_err());
            assert!(parse_partiql("CAST(x AS CHAR VARYING(5, 6))").is_err());
            assert!(parse_partiql("CAST(x AS CHARACTER VARYING(DATE))").is_err());
            assert!(parse_partiql("CAST(1 AS MAP<STRING>)").is_err());
        }

        // The type forms: two-word names, MAP key and value types, time precisions.
        #[test]
        fn type_forms() {
            let cast_type = |q: &str| match parse_expr(q) {
                ast::Expr::Call(c) => match &c.node.args[1].node {
                    ast::CallArg::NamedType(t) => t.ty.clone(),
                    other => panic!("{q}: {other:?}"),
                },
                other => panic!("{q}: {other:?}"),
            };
            // The two-word names without a length are the existing `Type` variants.
            assert_eq!(
                cast_type("CAST(1 AS DOUBLE PRECISION)"),
                ast::Type::DoublePrecisionType
            );
            assert_eq!(
                cast_type("CAST('a' AS CHARACTER VARYING)"),
                ast::Type::CharacterVaryingType(None)
            );
            assert_eq!(
                cast_type("CAST('a' AS char varying)"),
                ast::Type::CharacterVaryingType(None)
            );
            // A map's key and value types are any type name a CAST target may be, with any
            // parameters; which key types are valid is left to planning.
            let named = |value: &str, case| {
                ast::Type::CustomType(ast::CustomType {
                    parts: vec![ast::CustomTypePart::Name(ast::SymbolPrimitive {
                        value: value.to_string(),
                        case,
                    })],
                })
            };
            let ci = || ast::CaseSensitivity::CaseInsensitive;
            let map = |k, v| ast::Type::MapType(Box::new(k), Box::new(v));
            assert_eq!(
                cast_type("CAST(x AS MAP<STRING, DYNAMIC>)"),
                map(named("STRING", ci()), named("DYNAMIC", ci()))
            );
            assert_eq!(
                cast_type("CAST(x AS MAP<INT, BAG>)"),
                map(named("INT", ci()), named("BAG", ci()))
            );
            assert_eq!(
                cast_type(r#"CAST(x AS MAP<"s", foo>)"#),
                map(
                    named("s", ast::CaseSensitivity::CaseSensitive),
                    named("foo", ci())
                )
            );
            for query in [
                "CAST(x AS MAP<BAG, DYNAMIC>)",
                "CAST(x AS MAP<INT(3), DECIMAL(3, 4)>)",
                "x IS MAP<STRING, TIME(10)>",
                "x IS MAP<STRING, DYNAMIC>",
            ] {
                parse!(query);
            }
            assert_round_trip(r#"CAST(x AS MAP<"s", MAP<BAG, DYNAMIC>>)"#);
            // Still a type: one key and one value type, each a type name, not a literal or an
            // expression.
            for query in [
                "CAST(x AS MAP<STRING>)",
                "CAST(x AS MAP<, INT>)",
                "CAST(x AS MAP<INT, 1>)",
                "CAST(x AS MAP<INT, a + b>)",
                "CAST(x AS MAP<INT, INT, INT>)",
            ] {
                assert!(parse_partiql(query).is_err(), "{query}");
            }
            for query in [
                "CAST(x AS MAP<VARCHAR(3), DECIMAL(5, 2)>)",
                "CAST(x AS MAP<string, any>)",
                "CAST(x AS MAP<INT, CHARACTER VARYING(3)>)",
                "CAST(x AS MAP<DATE, TIME(3) WITH TIME ZONE>)",
                "CAST(x AS MAP<BIGINT, MAP<SYMBOL, DOUBLE PRECISION>>)",
                // an INTERVAL type, as a key or a value
                "CAST(x AS MAP<STRING, INTERVAL DAY>)",
                "CAST(x AS MAP<INTERVAL YEAR TO MONTH, INTERVAL DAY(2) TO SECOND(3)>)",
                "x IS MAP<STRING, INTERVAL HOUR>",
            ] {
                parse!(query);
            }
            assert_round_trip(
                "CAST(x AS MAP<INTERVAL YEAR TO MONTH, INTERVAL DAY(2) TO SECOND(3)>)",
            );
            // also inside a nested map that closes with `>>`
            parse!("CAST(x AS MAP<INT, MAP<INT, INTERVAL DAY TO HOUR>>)");
            // the value type is the interval type, not a custom type
            match parse_expr("CAST(x AS MAP<STRING, INTERVAL DAY>)") {
                ast::Expr::Call(c) => match &c.node.args[1].node {
                    ast::CallArg::NamedType(t) => assert!(
                        matches!(&t.ty, ast::Type::MapType(_, v) if matches!(**v, ast::Type::IntervalType(_))),
                        "{t:?}"
                    ),
                    other => panic!("{other:?}"),
                },
                other => panic!("{other:?}"),
            }
            // A time precision is 0 to 9.
            for query in ["x IS TIME(10)", "x IS TIMESTAMP(12) WITH TIME ZONE"] {
                assert!(parse_partiql(query).is_err(), "{query}");
            }
            parse!("x IS TIME(0)");
            parse!("x IS TIMESTAMP(9) WITHOUT TIME ZONE");
            // Two words that are not a type in a named argument are an unexpected token, as
            // before, not a type error.
            let err = format!("{:?}", parse_partiql("foo(x: a b)"));
            assert!(err.contains("UnexpectedToken"), "{err}");
            assert!(!err.contains("unknown type"), "{err}");
        }

        // `IS NOT <type>` is one node, `IsType` with `not` set, so it pretty-prints and
        // parses back inside other predicates.
        #[test]
        fn is_not_type_round_trip() {
            use partiql_common::pretty::ToPretty;
            for query in [
                "x IS NOT DATE IS NULL",
                "NOT x IS NOT MAP<STRING, INT>",
                "x IS DATE IS NOT NULL",
            ] {
                let printed = parse!(query).to_pretty_string(80).unwrap();
                assert_eq!(shape(&printed), shape(query), "{query} -> {printed}");
            }
        }

        // Known limits: `IS <type>` makes `IsType` only for DATE, TIME, TIMESTAMP and MAP; other
        // types keep the `IS <expr>` tree, and two words after `IS` are a type and an alias.
        #[test]
        fn is_type_partial() {
            for query in ["x IS INT", "x IS STRING", "x IS DECIMAL(5, 2)"] {
                match parse_expr(query) {
                    ast::Expr::BinOp(b) => assert_eq!(b.node.kind, ast::BinOpKind::Is, "{query}"),
                    other => panic!("{query}: {other:?}"),
                }
            }
            let stmt = format!("{:?}", parse!("SELECT x IS DOUBLE PRECISION FROM t"));
            assert!(stmt.contains(r#"value: "PRECISION""#), "{stmt}");
        }

        // A bare `MAP` after `IS` (no key and value types) keeps the tree it had before MAP was
        // reserved: `IS <expr>` with the name MAP, as for `x IS INT`; `IS NOT MAP` is its NOT.
        #[test]
        fn is_bare_map() {
            let is_map = |e: &ast::Expr| match e {
                ast::Expr::BinOp(b) => {
                    b.node.kind == ast::BinOpKind::Is
                        && matches!(&*b.node.rhs, ast::Expr::VarRef(v)
                            if v.node.name.value.eq_ignore_ascii_case("MAP")
                                && v.node.name.case == ast::CaseSensitivity::CaseInsensitive)
                }
                _ => false,
            };
            for query in ["x IS MAP", "NULL IS MAP", "MISSING IS MAP", "t.m IS map"] {
                let e = parse_expr(query);
                assert!(is_map(&e), "{query}: {e:?}");
                assert_round_trip(query);
            }
            match parse_expr("x IS NOT MAP") {
                ast::Expr::UniOp(u) => {
                    assert_eq!(u.node.kind, ast::UniOpKind::Not);
                    assert!(is_map(&u.node.expr), "{u:?}");
                }
                other => panic!("{other:?}"),
            }
            assert_round_trip("x IS NOT MAP");
            parse!("SELECT my_map IS MAP AND x IS NOT MAP FROM t");
            // with key and value types it is still a type test
            assert!(matches!(
                parse_expr("x IS MAP<INT, INT>"),
                ast::Expr::IsType(_)
            ));
        }

        // Known limits, pinned so that they keep failing closed:
        // - an unparenthesized `IS` as CAST's first argument is an error for every `IS` form
        //   (`CAST(x IS NULL AS BOOL)` too, as before this change); parenthesized, it parses;
        // - when `>>` closes the last open `MAP<`, the special-form preprocessor counts only one
        //   `>`, so a `>>>` that also closes an outer `<<` is an error.
        #[test]
        fn cast_known_limits() {
            for query in [
                "CAST(x IS DATE AS BOOL)",
                "CAST(x IS MAP<INT, INT> AS BOOL)",
                "CAST(x IS NULL AS BOOL)",
                "CAST(<<x IS MAP<INT,INT>>> AS BAG)",
                "CAST(x AS MAP<INT,INT>>1)",
            ] {
                assert!(parse_partiql(query).is_err(), "{query}");
            }
            for query in [
                "CAST((x IS DATE) AS BOOL)",
                "CAST((x IS MAP<INT, INT>) AS BOOL)",
                "CAST(<<(x IS MAP<INT, INT>)>> AS BAG)",
            ] {
                assert_round_trip(query);
            }
        }

        // MAP is reserved: `map` needs quotes wherever it names something.
        // These parsed before.
        #[test]
        fn map_as_name_needs_quotes() {
            for (bare, quoted) in [
                ("SELECT map FROM t", r#"SELECT "map" FROM t"#),
                ("SELECT t.map FROM t", r#"SELECT t."map" FROM t"#),
                ("SELECT map(1) FROM t", r#"SELECT "map"(1) FROM t"#),
                ("SELECT * FROM map", r#"SELECT * FROM "map""#),
                ("SELECT x AS map FROM t", r#"SELECT x AS "map" FROM t"#),
                // also as the name of a function argument
                (
                    "SELECT f(map: t.m) FROM t",
                    r#"SELECT f("map": t.m) FROM t"#,
                ),
            ] {
                assert!(parse_partiql(bare).is_err(), "{bare}");
                parse!(quoted);
            }
            // The map builtins name their map parameter `container`, which needs no quotes.
            parse!("SELECT map_keys(container: t.m), map_get(container: t.m, key: 'k') FROM t");
        }

        // `&` is an operator at the level of `||`
        #[test]
        fn bitwise_and() {
            let bin = |q: &str| match parse_expr(q) {
                ast::Expr::BinOp(b) => b.node,
                other => panic!("{q}: {other:?}"),
            };
            let b = bin("t1 & t1");
            assert_eq!(b.kind, ast::BinOpKind::Ampersand);
            // left-associative with `||`, binds looser than `+` and tighter than `=`
            let b = bin("a || b & c");
            assert_eq!(b.kind, ast::BinOpKind::Ampersand);
            assert!(
                matches!(*b.lhs, ast::Expr::BinOp(ref l) if l.node.kind == ast::BinOpKind::Concat)
            );
            let b = bin("a + 1 & 3");
            assert_eq!(b.kind, ast::BinOpKind::Ampersand);
            let b = bin("a & 3 = 1");
            assert_eq!(b.kind, ast::BinOpKind::Eq);
            parse!("SELECT b & b FROM T");
            parse!("SELECT b & 3 FROM T");
        }
    }

    mod char_string_types {
        use super::*;
        use ast::Type::{CharacterType, CharacterVaryingType};

        /// The type of `CAST(... AS <type>)`, the named type argument `AS`.
        fn cast_type(q: &str) -> ast::Type {
            match parse_expr(q) {
                ast::Expr::Call(c) => match &c.node.args[1].node {
                    ast::CallArg::NamedType(t) => t.ty.clone(),
                    other => panic!("{q}: not a type: {other:?}"),
                },
                other => panic!("{q}: {other:?}"),
            }
        }

        // Every spelling of a character string type, with or without a length, is one `Type`
        // with the length, in every position the parser builds a type.
        #[test]
        fn one_shape_for_every_spelling() {
            for (ty, expected) in [
                ("VARCHAR", CharacterVaryingType(None)),
                ("varchar(3)", CharacterVaryingType(Some(3))),
                ("CHAR VARYING", CharacterVaryingType(None)),
                ("CHAR VARYING(3)", CharacterVaryingType(Some(3))),
                ("CHARACTER VARYING", CharacterVaryingType(None)),
                ("character varying(3)", CharacterVaryingType(Some(3))),
                ("CHAR", CharacterType(None)),
                ("CHAR(2)", CharacterType(Some(2))),
                ("CHARACTER", CharacterType(None)),
                ("Character(2)", CharacterType(Some(2))),
                (
                    "VARCHAR(2147483647)",
                    CharacterVaryingType(Some(2147483647)),
                ),
            ] {
                // a CAST target
                assert_eq!(
                    cast_type(&format!("CAST(x AS {ty})")),
                    expected,
                    "CAST {ty}"
                );
                // a MAP key and value type
                assert_eq!(
                    cast_type(&format!("CAST(x AS MAP<{ty}, {ty}>)")),
                    ast::Type::MapType(Box::new(expected.clone()), Box::new(expected.clone())),
                    "MAP {ty}"
                );
            }
        }

        // A length is one unsigned integer up to 2147483647, in every position.
        #[test]
        fn length_errors() {
            for ty in [
                "VARCHAR(4294967296)",
                "VARCHAR(2147483648)",
                "VARCHAR(3, 4)",
                "VARCHAR(a)",
                "VARCHAR(1.5)",
                "CHAR(2147483648)",
                "CHARACTER VARYING(2147483648)",
                "CHAR VARYING(2147483648)",
            ] {
                for q in [
                    format!("CAST(x AS {ty})"),
                    format!("CAST(x AS MAP<STRING, {ty}>)"),
                ] {
                    let errors = format!("{:?}", parse_partiql(&q).unwrap_err().errors);
                    // in a MAP type, a parameter that is a name is a syntax error first
                    if ty == "VARCHAR(a)" && q.contains("MAP") {
                        continue;
                    }
                    assert!(
                        errors.contains(
                            "a character string length must be an unsigned integer up to 2147483647"
                        ),
                        "{q}: {errors}"
                    );
                }
            }
        }

        // The printer writes the one shape back as `CHAR [(n)]` or `CHARACTER VARYING [(n)]`,
        // which parses to the same tree.
        #[test]
        fn round_trip() {
            use partiql_common::pretty::ToPretty;
            for (q, printed) in [
                (
                    "CAST(x AS CHARACTER VARYING(3))",
                    r#"CAST(x, "AS":CHARACTER VARYING(3))"#,
                ),
                ("CAST(x AS char)", r#"CAST(x, "AS":CHAR)"#),
                (
                    "CAST(x AS MAP<CHAR VARYING, CHARACTER(2)>)",
                    r#"CAST(x, "AS":MAP<CHARACTER VARYING, CHAR(2)>)"#,
                ),
            ] {
                assert_eq!(parse!(q).to_pretty_string(80).unwrap(), printed, "{q}");
                assert_round_trip(q);
            }
        }

        // A length of 0 is of the form, so it parses, in every position; planning rejects it.
        #[test]
        fn zero_length_parses() {
            assert_eq!(
                cast_type("CAST(x AS VARCHAR(0))"),
                CharacterVaryingType(Some(0))
            );
            assert_eq!(
                cast_type("CAST(x AS CHAR VARYING(0))"),
                CharacterVaryingType(Some(0))
            );
            match cast_type("CAST(x AS MAP<CHAR(0), INT>)") {
                ast::Type::MapType(k, _) => assert_eq!(*k, CharacterType(Some(0))),
                other => panic!("{other:?}"),
            }
            for q in [
                "x IS VARCHAR(0)",
                "x IS NOT CHAR(0)",
                "TRY_CAST(x AS CHARACTER(0))",
                "CAN_CAST(x AS VARCHAR(0))",
                "CAN_LOSSLESS_CAST(x AS CHAR VARYING(0))",
                "CAST(x AS MAP<STRING, VARCHAR(0)>)",
                "CAST(x AS MAP<STRING, MAP<CHAR(0), INT>>)",
                "f(t: VARCHAR(0))",
            ] {
                assert!(parse_partiql(q).is_ok(), "{q}");
            }
        }

        // The CAST special form keeps the spelling of `AS` and of the name CAST, so `as` in
        // any case and a quoted `"CAST"` make the same type, and the same length errors.
        #[test]
        fn any_spelling_of_cast_and_as() {
            for q in [
                "cast(x as varchar(3))",
                "Cast(x As VarChar(3))",
                r#""CAST"(x AS VARCHAR(3))"#,
                r#"cast(x, "as": varchar(3))"#,
                // a parenthesized target too
                "CAST(x AS (VARCHAR(3)))",
            ] {
                assert_eq!(cast_type(q), CharacterVaryingType(Some(3)), "{q}");
            }
            for q in [
                "cast(x as varchar(2147483648))",
                "cast(x as varchar(a))",
                r#""CAST"(x AS VARCHAR(2147483648))"#,
            ] {
                let errors = format!("{:?}", parse_partiql(q).unwrap_err().errors);
                assert!(
                    errors.contains(
                        "a character string length must be an unsigned integer up to 2147483647"
                    ),
                    "{q}: {errors}"
                );
            }
        }

        // The printed type parses back to the same tree in every position a named type
        // argument may take, not only as a CAST target.
        #[test]
        fn round_trip_outside_cast() {
            for q in [
                r#"f(x, "to": CHAR VARYING(3))"#,
                r#"f(x, "to": CHARACTER VARYING)"#,
                "cast(x as CHAR VARYING(3))",
                "SELECT CAST(x AS MAP<VARCHAR, CHAR VARYING(3)>) FROM t",
            ] {
                assert_round_trip(q);
            }
        }

        // After IS, a character string type has the same shape: an `IsType`, as for the other
        // types IS tests (`x IS VARCHAR(3)` was `IS <expr>` with a call `varchar(3)`).
        #[test]
        fn is_char_string_type() {
            for (q, not, ty) in [
                ("x IS VARCHAR", false, CharacterVaryingType(None)),
                ("x IS varchar(3)", false, CharacterVaryingType(Some(3))),
                ("x IS NOT CHAR(2)", true, CharacterType(Some(2))),
                ("x IS CHARACTER", false, CharacterType(None)),
                (
                    "x IS MAP<VARCHAR(3), CHAR>",
                    false,
                    ast::Type::MapType(
                        Box::new(CharacterVaryingType(Some(3))),
                        Box::new(CharacterType(None)),
                    ),
                ),
            ] {
                match parse_expr(q) {
                    ast::Expr::IsType(i) => {
                        assert_eq!(i.node.ty, ty, "{q}");
                        assert_eq!(i.node.not, not, "{q}");
                    }
                    other => panic!("{q}: {other:?}"),
                }
                assert_round_trip(q);
            }
            let errors = format!(
                "{:?}",
                parse_partiql("x IS VARCHAR(2147483648)")
                    .unwrap_err()
                    .errors
            );
            assert!(
                errors.contains(
                    "a character string length must be an unsigned integer up to 2147483647"
                ),
                "{errors}"
            );
            // a quoted name is still `IS <expr>`
            assert!(matches!(
                parse_expr(r#"x IS "VARCHAR""#),
                ast::Expr::BinOp(_)
            ));
        }

        // The other cast forms (CAN_CAST, CAN_LOSSLESS_CAST, TRY_CAST) take the target the same
        // way as CAST.
        #[test]
        fn other_cast_forms() {
            for q in [
                "CAN_CAST(x AS VARCHAR(3))",
                "can_lossless_cast(x as varchar(3))",
                "TRY_CAST(x AS CHAR VARYING(3))",
            ] {
                assert_eq!(cast_type(q), CharacterVaryingType(Some(3)), "{q}");
            }
            for q in [
                "CAN_CAST(x AS VARCHAR(2147483648))",
                "TRY_CAST(x AS CHAR(2147483648))",
            ] {
                let errors = format!("{:?}", parse_partiql(q).unwrap_err().errors);
                assert!(
                    errors.contains(
                        "a character string length must be an unsigned integer up to 2147483647"
                    ),
                    "{q}: {errors}"
                );
            }
        }

        // A negative length is the same length error in every position.
        #[test]
        fn negative_length() {
            for q in [
                "CAST(x AS VARCHAR(-1))",
                "CAST(x AS MAP<STRING, VARCHAR(-1)>)",
                "CAST(x AS CHAR VARYING(-1))",
                "CAST(x AS MAP<CHARACTER VARYING(-3), INT>)",
            ] {
                let errors = format!("{:?}", parse_partiql(q).unwrap_err().errors);
                assert!(
                    errors.contains(
                        "a character string length must be an unsigned integer up to 2147483647"
                    ),
                    "{q}: {errors}"
                );
            }
        }

        // A length error is located at the type, not at the whole call or expression, in every
        // position.
        #[test]
        fn length_error_location() {
            for (q, at) in [
                (
                    "CAST(some_long_operand AS VARCHAR(2147483648))",
                    "VARCHAR(2147483648)",
                ),
                (
                    "some_long_operand IS NOT VARCHAR(2147483648)",
                    "VARCHAR(2147483648)",
                ),
                (
                    r#"f(some_long_operand, "to": VARCHAR(2147483648))"#,
                    "VARCHAR(2147483648)",
                ),
                (
                    "CAST(some_long_operand AS MAP<STRING, VARCHAR(2147483648)>)",
                    "VARCHAR(2147483648)",
                ),
                (
                    "CAST(some_long_operand AS CHAR VARYING(2147483648))",
                    "CHAR VARYING(2147483648)",
                ),
            ] {
                let err = parse_partiql(q).unwrap_err();
                let loc = match err.errors.as_slice() {
                    [ParseError::SyntaxError(e)] => e.location.clone(),
                    other => panic!("{q}: {other:?}"),
                };
                let (start, end) = (loc.start.0 .0 as usize, loc.end.0 .0 as usize);
                assert_eq!(&q[start..end], at, "{q}: {loc:?}");
            }
        }

        #[test]
        fn named_argument_of_any_call() {
            let named_type = |q: &str| match parse_expr(q) {
                ast::Expr::Call(c) => match &c.node.args[1].node {
                    ast::CallArg::NamedType(t) => t.ty.clone(),
                    other => panic!("{q}: not a type: {other:?}"),
                },
                other => panic!("{q}: {other:?}"),
            };
            for (q, ty) in [
                (r#"f(x, "to": VARCHAR(3))"#, CharacterVaryingType(Some(3))),
                (r#"f(x, "to": char(2))"#, CharacterType(Some(2))),
                (r#"f(x, "to": varchar)"#, CharacterVaryingType(None)),
                ("f(x, to: CHARACTER)", CharacterType(None)),
                (
                    r#"f(x, "to": CHAR VARYING(3))"#,
                    CharacterVaryingType(Some(3)),
                ),
            ] {
                assert_eq!(named_type(q), ty, "{q}");
                assert_round_trip(q);
            }
            let errors = format!(
                "{:?}",
                parse_partiql(r#"f(x, "to": VARCHAR(2147483648))"#)
                    .unwrap_err()
                    .errors
            );
            assert!(
                errors.contains(
                    "a character string length must be an unsigned integer up to 2147483647"
                ),
                "{errors}"
            );
            // a quoted name stays an expression
            match parse_expr(r#"f(x, "to": "VARCHAR")"#) {
                ast::Expr::Call(c) => {
                    assert!(matches!(&c.node.args[1].node, ast::CallArg::Named(_)))
                }
                other => panic!("{other:?}"),
            }
        }

        // The operands of the special forms that the preprocessor writes as named arguments
        // (`COUNT(DISTINCT x)` is `COUNT("DISTINCT": x)`, `TRIM(BOTH FROM x)`,
        // `SUBSTRING(s FROM x)`, ...) are values, not types: a variable named `char` or
        // `varchar` there stays an expression.
        #[test]
        fn special_form_operands_stay_expressions() {
            for q in [
                "SELECT COUNT(DISTINCT char) FROM t",
                "SELECT SUM(ALL varchar) FROM t",
                "TRIM(BOTH FROM varchar)",
                "TRIM(LEADING char FROM s)",
                "POSITION('a' IN char)",
                "SUBSTRING(s FROM char(2))",
                "SUBSTRING(s FROM 1 FOR varchar)",
                "OVERLAY(s PLACING varchar FROM 1 FOR 2)",
                "EXTRACT(YEAR FROM varchar)",
                // the preprocessor also rewrites names that contain a special form's name
                "checksum_agg(DISTINCT varchar)",
                "rtrim(BOTH FROM char)",
                "substring_index(s FROM varchar)",
                // and argument names its specifiers match without anchors
                "trim(leadingx varchar from s)",
                "overlay(s placing_ varchar from 1)",
            ] {
                let tree = format!("{:?}", parse!(q));
                assert!(!tree.contains("NamedType"), "{q}: {tree}");
            }
            // a named argument the user writes in such a call is converted as in any call
            for q in [r#"trim(x, "to": varchar)"#, r#"count(x, "to": char(2))"#] {
                let tree = format!("{:?}", parse!(q));
                assert!(tree.contains("NamedType"), "{q}: {tree}");
            }
            // a cast form's target is still a type
            assert_eq!(
                cast_type("CAST(char AS VARCHAR(3))"),
                CharacterVaryingType(Some(3))
            );
            assert_eq!(
                cast_type("try_cast(x as varchar(3))"),
                CharacterVaryingType(Some(3))
            );
        }

        // A negative parameter: a quoted name is a user-defined name, so its message is the
        // generic one, as for any other type name; a non-character two-word pair reports the `-`.
        #[test]
        fn negative_parameter_messages() {
            for (q, msg) in [
                (
                    r#"CAST(x AS MAP<"VARCHAR"(-1), INT>)"#,
                    "a parameter of the type `VARCHAR` must not be negative",
                ),
                (
                    "CAST(x AS MAP<DECIMAL(-1), INT>)",
                    "a parameter of the type `DECIMAL` must not be negative",
                ),
            ] {
                let errors = format!("{:?}", parse_partiql(q).unwrap_err().errors);
                assert!(errors.contains(msg), "{q}: {errors}");
            }
            let q = "CAST(x AS DOUBLE PRECISION(-1))";
            let err = parse_partiql(q).unwrap_err();
            match err.errors.as_slice() {
                [ParseError::UnexpectedToken(t)] => {
                    let (start, end) =
                        (t.location.start.0 .0 as usize, t.location.end.0 .0 as usize);
                    assert_eq!(&q[start..end], "-", "{t:?}");
                }
                other => panic!("{q}: {other:?}"),
            }
        }

        // A quoted name is a user-defined name, not a character string type; other calls and
        // names are not types either.
        #[test]
        fn other_names_are_unchanged() {
            match parse_expr(r#"CAST(x AS "VARCHAR")"#) {
                ast::Expr::Call(c) => assert!(
                    matches!(&c.node.args[1].node, ast::CallArg::Named(_)),
                    "{c:?}"
                ),
                other => panic!("{other:?}"),
            }
            // as a positional argument or outside a call, the names are not types
            for q in [
                "varchar(3)",
                "SELECT varchar, char(1) FROM t",
                "f(x, varchar(3))",
            ] {
                let tree = format!("{:?}", parse!(q));
                assert!(!tree.contains("CharacterVaryingType"), "{q}: {tree}");
                assert!(!tree.contains("CharacterType"), "{q}: {tree}");
            }
            assert_eq!(
                cast_type("CAST(x AS MAP<\"VARCHAR\", INT>)"),
                ast::Type::MapType(
                    Box::new(ast::Type::CustomType(ast::CustomType {
                        parts: vec![ast::CustomTypePart::Name(ast::SymbolPrimitive {
                            value: "VARCHAR".to_string(),
                            case: ast::CaseSensitivity::CaseSensitive,
                        })],
                    })),
                    Box::new(ast::Type::CustomType(ast::CustomType {
                        parts: vec![ast::CustomTypePart::Name(ast::SymbolPrimitive {
                            value: "INT".to_string(),
                            case: ast::CaseSensitivity::CaseInsensitive,
                        })],
                    })),
                )
            );
        }
    }

    mod non_literal_values {
        use super::*;

        // Inside a quoted identifier `""` is an escaped `"`, as in SQL.
        #[test]
        fn quoted_identifier_escaped_quote() {
            let var = |q: &str| match parse_expr(q) {
                ast::Expr::VarRef(v) => v.node.name,
                other => panic!("{q}: {other:?}"),
            };
            for (query, value) in [
                (r#""a""b""#, r#"a"b"#),
                (r#""""""#, r#"""#),
                (r#""a""""#, r#"a""#),
                (r#""""a""#, r#""a"#),
                (r#""p""q`r""#, r#"p"q`r"#),
                (r#""e""),f""#, r#"e"),f"#),
                (r#""""#, ""),
                // a backslash stands for itself
                (r#""a\b""#, r#"a\b"#),
                (r#""a\""#, r#"a\"#),
                (r#""\\""#, r#"\\"#),
            ] {
                let name = var(query);
                assert_eq!(name.value, value, "{query}");
                assert_eq!(name.case, ast::CaseSensitivity::CaseSensitive, "{query}");
            }
            match parse_expr(r#"@"a""b""#) {
                ast::Expr::VarRef(v) => {
                    assert_eq!(v.node.name.value, r#"a"b"#);
                    assert_eq!(v.node.qualifier, ast::ScopeQualifier::Qualified);
                }
                other => panic!("{other:?}"),
            }
            // In every identifier position: path steps, aliases, FROM, GROUP BY, WITH, EXCLUDE.
            for query in [
                r#"SELECT t."a""b" AS "p""q`r" FROM T_QUOTED_FIELDS AS t"#,
                r#"SELECT "t""1`2"."a""b" FROM T_QUOTED_FIELDS AS "t""1`2""#,
                r#"SELECT "k""1`2" FROM T AS t GROUP BY t."a""b" AS "k""1`2""#,
                r#"WITH "w""1`2" AS (SELECT t."a""b" FROM T AS t) SELECT * FROM "w""1`2""#,
                r#"SELECT * EXCLUDE t."s""t"."u""v" FROM T AS t"#,
                r#"SELECT "x""1`" FROM T AS E INNER JOIN E."array" AS "x""1`" ON true"#,
                r#"SELECT VALUE contains(p."e""),f", 'x') FROM payload AS p"#,
            ] {
                let stmt = format!("{:?}", parse!(query));
                assert!(stmt.contains(r#"\""#), "{query}: {stmt}");
                assert!(!stmt.contains(r#"\"\""#), "{query}: {stmt}");
            }
            // The pretty-printed identifier escapes its quotes again.
            {
                use partiql_common::pretty::ToPretty;
                let printed = parse!(r#"SELECT t."a""b" AS "p""q" FROM t"#)
                    .to_pretty_string(80)
                    .unwrap();
                assert!(printed.contains(r#""a""b""#), "{printed}");
                assert!(printed.contains(r#""p""q""#), "{printed}");
                parse!(&printed);
            }
            // The names land in their exact positions.
            for (query, expected) in [
                (
                    r#"SELECT t."a""b" AS "p""q`r" FROM T AS t"#,
                    [
                        r#"value: "a\"b", case: CaseSensitive"#,
                        r#"as_alias: Some(SymbolPrimitive { value: "p\"q`r", case: CaseSensitive })"#,
                    ],
                ),
                (
                    r#"SELECT "t""1`2".x FROM T AS "t""1`2""#,
                    [
                        r#"name: SymbolPrimitive { value: "t\"1`2", case: CaseSensitive }"#,
                        r#"as_alias: Some(SymbolPrimitive { value: "t\"1`2", case: CaseSensitive })"#,
                    ],
                ),
            ] {
                let stmt = format!("{:?}", parse!(query));
                for e in expected {
                    assert!(stmt.contains(e), "{query}: expected {e} in {stmt}");
                }
            }
            // Two quoted identifiers separated by a space are still an identifier and its alias.
            let stmt = format!("{:?}", parse!(r#"SELECT "a" "b" FROM t"#));
            assert!(
                stmt.contains(r#"as_alias: Some(SymbolPrimitive { value: "b""#),
                "{stmt}"
            );
            // `\"` no longer escapes a quote: the identifier ends at the backslash's quote, so a
            // name quoted that way can end early (the CHANGELOG warns about this).
            let stmt = format!("{:?}", parse!(r#"SELECT "x\" FROM secret --" FROM t"#));
            assert!(
                stmt.contains(r#"value: "x\\", case: CaseSensitive"#),
                "{stmt}"
            );
            assert!(stmt.contains(r#"value: "secret""#), "{stmt}");
            // An unterminated identifier is still an error.
            assert!(parse_partiql(r#"SELECT "a"""#).is_err());
        }

        #[test]
        fn identifier() {
            parse!("id");
            parse!(r#""quoted_id""#);
        }
        // `@` qualifies a variable: it names the binding before a table of the name
        #[test]
        fn at_identifier() {
            for (query, qualifier, case) in [
                ("id", "Unqualified", "CaseInsensitive"),
                ("@id", "Qualified", "CaseInsensitive"),
                (r#"@"Id""#, "Qualified", "CaseSensitive"),
                ("@id.a", "Qualified", "CaseInsensitive"),
            ] {
                let stmt = format!("{:?}", parse!(query));
                assert!(
                    stmt.contains(&format!("qualifier: {qualifier} ")),
                    "{query}: {stmt}"
                );
                assert!(stmt.contains(&format!("case: {case} ")), "{query}: {stmt}");
            }
        }

        // A pretty-printed decimal or negated literal parses back to the same tree, so a
        // print-and-reparse never turns a decimal into an integer.
        #[test]
        fn numeric_literal_round_trip() {
            for q in [
                "-9223372036854775808.",
                "-(9223372036854775808)",
                "-9223372036854775808",
                "9223372036854775808",
                "-9223372036854775809",
                "7.",
                "-7.",
                "SELECT {'a': -9223372036854775808.} FROM t",
                "-9223372036854775808. - 1",
                // a negated negative literal, and a path on a numeric literal
                "SELECT -(-9223372036854775808) AS x FROM t",
                "- -7",
                "-(-9223372036854775808.)",
                "SELECT (-9223372036854775808).a FROM t",
                "(-9223372036854775808)[0]",
                "SELECT (7).a FROM t",
                "(-7).a",
                "(7.).a",
            ] {
                assert_round_trip(q);
            }
        }

        // A graph-pattern name keeps its quoting when pretty-printed: case-sensitive names
        // print quoted, so case, spaces and quotes survive the round trip.
        #[test]
        fn graph_name_quoting_round_trip() {
            for q in [
                r#"SELECT * FROM (g MATCH ("X":"L"))"#,
                r#"SELECT * FROM (g MATCH ("a b":L))"#,
                r#"SELECT * FROM (g MATCH (a) -["e f":"L M"]-> (b))"#,
                "SELECT * FROM (g MATCH (x:L))",
            ] {
                assert_round_trip(q);
            }
        }

        // A graph-pattern name containing `"` pretty-prints quoted, so it parses back.
        #[test]
        fn graph_name_with_quote_round_trip() {
            use partiql_common::pretty::ToPretty;
            for (query, name) in [
                (r#"SELECT * FROM (g MATCH (x:"a""b"))"#, r#""a""b""#),
                (r#"SELECT * FROM (g MATCH ("x""y":L))"#, r#""x""y""#),
                (
                    r#"SELECT * FROM (g MATCH (a) -[e:"a""b"]-> (b))"#,
                    r#""a""b""#,
                ),
            ] {
                let printed = parse!(query).to_pretty_string(80).unwrap();
                assert!(printed.contains(name), "{query} -> {printed}");
                let reprinted = parse!(&printed).to_pretty_string(80).unwrap();
                assert_eq!(reprinted, printed, "{query}");
            }
        }

        #[test]
        fn array() {
            parse!(r"[]");
            parse!(r#"[1, 'moo', "some variable", [], 'a', MISSING]"#);
            // In the interest of compatibility to SQL, PartiQL also allows array constructors to be
            // denoted with parentheses instead of brackets, when there are at least two elements in the array
            parse!(r#"(1, 'moo', "some variable", [], 'a', MISSING)"#);
        }
        #[test]
        fn bag() {
            parse!(r"<<>>");
            parse!(r"<<1>>");
            parse!(r"<<1,2>>");
            parse!(r"<<1, <<>>, 'boo', some_variable, 'a'>>");
        }
        #[test]
        fn tuple() {
            parse!(r"{}");
            parse!(r"{a_variable: 1, 'cow': 'moo', 'a': NULL}");
        }
    }

    mod expr {
        use super::*;

        #[test]
        fn or_simple() {
            parse!(r"TRUE OR FALSE");
        }

        #[test]
        fn or() {
            parse!(r"t1.super OR test(t2.name, t1.name)");
        }

        #[test]
        fn and_simple() {
            parse!(r"TRUE and FALSE");
        }

        #[test]
        fn and() {
            parse!(r"test(t2.name, t1.name) AND t1.id = t2.id");
        }

        #[test]
        fn or_and() {
            parse!(r"t1.super OR test(t2.name, t1.name) AND t1.id = t2.id");
        }

        #[test]
        fn infix() {
            parse!(r"1 + -2 * +3 % 4^5 / 6 - 7  <= 3.14 AND 'foo' || 'bar' LIKE '%oba%'");
        }

        #[test]
        fn expr_in() {
            parse!(r"a in (1,2,3,4)");
            parse!(r"a in [1,2,3,4]");
        }

        /// The right side of `IN`, parenthesized and alone, is a list of it (spanning the
        /// parentheses), unless it is a query or already a collection; without the parentheses
        /// it is the collection itself.
        #[test]
        fn expr_in_parenthesized_value_is_a_list() {
            /// Whether the right side of the `IN` (or `NOT IN`) of `q` is a list made of the
            /// parenthesized value: a list of one, spanning from the `(` after `IN`.
            fn wrapped(q: &str) -> bool {
                let parsed = parse_partiql(q).unwrap();
                let ast::Statement::Query(top) = &parsed.statements[0].node else {
                    panic!("{q}")
                };
                let ast::QuerySet::Expr(e) = &top.query.node.set.node else {
                    panic!("{q}")
                };
                let i = match &**e {
                    ast::Expr::In(i) => i,
                    ast::Expr::UniOp(u) => match &*u.node.expr {
                        ast::Expr::In(i) => i,
                        other => panic!("{q}: {other:?}"),
                    },
                    other => panic!("{q}: {other:?}"),
                };
                let ast::Expr::List(l) = &*i.node.rhs else {
                    return false;
                };
                let at = q.find("IN").unwrap();
                let paren = at + q[at..].find('(').unwrap();
                let loc = parsed.locations.get(&l.id).expect("located");
                l.node.values.len() == 1
                    && loc.start.0.to_usize() == paren
                    && loc.end.0.to_usize() == q.rfind(')').unwrap() + 1
            }
            for q in [
                "t1 IN ( true )",
                "t1 IN (t2)",
                "t1 IN ((t2))",
                "t1 IN (t2.a)",
                "t1 IN ({'a': 1})",
                "t1 IN (1 + 2)",
                "t1 IN (-1)",
                "t1 NOT IN (t2)",
                // A row is no array; an embedded document and an operation are values.
                "t1 IN ((1, 2))",
                "t1 IN ((t2, 3))",
                "t1 IN (`[1, 2]`)",
                "t1 IN ([1, 2] || [3])",
            ] {
                assert!(wrapped(q), "{q}");
            }
            for q in [
                "t1 IN (SELECT a FROM t)",
                "t1 IN ([1, 2])",
                "t1 IN ([t2])",
                "t1 IN (<<1>>)",
                "t1 IN (<<t2>>)",
                // Inner parentheses only group: the value is still an array or a bag.
                "t1 IN (([1, 2]))",
                "t1 IN ((<<1>>))",
                "t1 IN (1, 2)",
                "t1 IN ((1, 2), (3, 4))",
                "t1 IN (t2) || ')'",
                "t1 IN (t2).a",
                // Text that opens and closes with parentheses, but is an operation.
                "t1 IN (t2) || (t3)",
                "t1 IN (t2) || f(t3)",
                "t1 IN (t2) + (1)",
                "t1 IN ((g MATCH (n)))",
            ] {
                assert!(!wrapped(q), "{q}");
            }
            // Without parentheses, the value is the right side itself.
            for q in [
                "t1 IN true",
                "t1 IN t2",
                "t1 IN {}",
                "t1 IN []",
                "t1 IN <<>>",
            ] {
                match parse_expr(q) {
                    ast::Expr::In(i) => assert!(!matches!(*i.node.rhs, ast::Expr::List(_)), "{q}"),
                    other => panic!("{q}: {other:?}"),
                }
            }
        }

        #[test]
        fn expr_between() {
            parse!(r"a between 2 and 3");
        }
    }

    mod pathexpr {
        use super::*;

        #[test]
        fn nested() {
            parse!(r"a.b");
            parse!(r#"a.b.c['item']."d"[5].e['s'].f[1+2]"#);
            parse!(r"a.b.*");
            parse!(r"a.b[*]");
            parse!(r"@a.b[*]");
            parse!(r#"@"a".b[*]"#);
            parse!(r"tables.items[*].product.*.nest");
            parse!(r#"a.b.c['item']."d"[5].e['s'].f[1+2]"#);
        }

        #[test]
        fn tuple() {
            parse!(r"{'a':1 , 'data': 2}.a");
            parse!(r"{'a':1 , 'data': 2}.'a'");
            parse!(r#"{'A':1 , 'data': 2}."A""#);
            parse!(r"{'A':1 , 'data': 2}['a']");
            parse!(r"{'attr': 1, 'b':2}[v || w]");
            parse!(r"{'a':1, 'b':2}.*");
        }

        #[test]
        fn array() {
            parse!(r"[1,2,3][0]");
            parse!(r"[1,2,3][1 + 1]");
            parse!(r"[1,2,3][*]");
        }

        #[test]
        fn query() {
            parse!(r"(SELECT a FROM t).a");
            parse!(r"(SELECT a FROM t).'a'");
            parse!(r#"(SELECT a FROM t)."a""#);
            parse!(r"(SELECT a FROM t)['a']");
            parse!(r"(SELECT a FROM t).*");
            parse!(r"(SELECT a FROM t)[*]");
        }

        #[test]
        fn function_call() {
            parse!(r"foo(x, y).a");
            parse!(r"foo(x, y).*");
            parse!(r"foo(x, y)[*]");
            parse!(r"foo(x, y)[5]");
            parse!(r"foo(x, y).a.*");
            parse!(r"foo(x, y)[*].*.b[5]");
        }

        #[test]
        fn test_pathexpr_struct() {
            let res = parse!(r#"a.b.c['item']."d"[5].e['s'].f[1+2]"#);

            if let ast::AstNode {
                node:
                    ast::Statement::Query(ast::TopLevelQuery {
                        query:
                            ast::AstNode {
                                node:
                                    ast::Query {
                                        set:
                                            ast::AstNode {
                                                node: ast::QuerySet::Expr(ref e),
                                                ..
                                            },
                                        ..
                                    },
                                ..
                            },
                        ..
                    }),
                ..
            } = res
            {
                if let ast::Expr::Path(p) = &**e {
                    assert_eq!(9, p.node.steps.len());
                } else {
                    panic!("PathExpr test failed!");
                }
            } else {
                panic!("PathExpr test failed!");
            }
        }

        #[test]
        #[should_panic]
        fn erroneous() {
            parse!(r"a.b.['item']");
            parse!(r"a.b.{'a': 1, 'b': 2}.a");
            parse!(r"a.b.[1, 2, 3][2]");
            parse!(r"a.b.[*]");
        }
    }

    mod sfw {
        use super::*;

        #[test]
        fn selectstar() {
            parse!("SELECT *");
        }

        #[test]
        fn select1() {
            parse!("SELECT g");
        }

        #[test]
        fn select_list() {
            parse!("SELECT g, k as ck, h");
        }

        #[test]
        fn fun_call() {
            parse!(r"fun_call('bar', 1,2,3,4,5,'foo')");
        }

        #[test]
        fn select3() {
            parse!("SELECT g, k, function('2') as fn_result");
        }

        #[test]
        fn group() {
            parse!("SELECT g FROM data GROUP BY a");
        }

        #[test]
        fn group_complex() {
            parse!("SELECT g FROM data GROUP BY a AS x, b + c AS y, foo(d) AS z GROUP AS g");
        }

        #[test]
        fn order_by() {
            parse!(r"SELECT a FROM tb ORDER BY PRESERVE");
            parse!(r"SELECT a FROM tb ORDER BY rk1");
            parse!(r"SELECT a FROM tb ORDER BY rk1 ASC, rk2 DESC");
        }

        #[test]
        fn where_simple() {
            parse!(r"SELECT a FROM tb WHERE hk = 1");
        }

        #[test]
        fn where_boolean() {
            parse!(r"SELECT a FROM tb WHERE t1.super OR test(t2.name, t1.name) AND t1.id = t2.id");
        }

        #[test]
        fn limit() {
            parse!(r"SELECT * FROM a LIMIT 10");
        }

        #[test]
        fn offset() {
            parse!(r"SELECT * FROM a OFFSET 10");
        }

        #[test]
        fn limit_offset() {
            parse!(r"SELECT * FROM a LIMIT 10 OFFSET 2");
        }

        #[test]
        fn complex() {
            let q = r"
            SELECT (
                SELECT numRec, data
                FROM delta_full_transactions.deltas delta0,
                (
                    SELECT u.id, review, rindex
                    FROM delta1.data as u CROSS JOIN UNPIVOT u.reviews as review AT rindex
                ) as data,
                delta2.numRec as numRec
            )
            AS deltas FROM SOURCE_VIEW_DELTA_FULL_TRANSACTIONS delta_full_transactions
            ";
            parse!(q);
        }

        #[test]
        fn select_with_case() {
            parse!(r"SELECT a WHERE CASE WHEN x <> 0 THEN y/x > 1.5 ELSE false END");
            parse!(
                r"SELECT a,
                    CASE WHEN a=1 THEN 'one'
                         WHEN a=2 THEN 'two'
                         ELSE 'other'
                    END
                    FROM test"
            );

            parse!(
                r#"SELECT VALUE
                    {
                        'locationType': R.LocationType,
                        'Location': (
                            CASE WHEN id IS NOT NULL THEN
                                (SELECT VALUE (CASE WHEN R.LocationType = 'z' THEN n ELSE d END)
                                FROM R.Scope AS scope WHERE scope.name = id)
                            ELSE
                                (SELECT VALUE (CASE WHEN R.LocationType = 'z' THEN n ELSE d END)
                                FROM R.Scope AS scope WHERE scope.name = someZone)
                            END
                        ),
                        'marketType' : MarketInfo.marketType,
                    }
                    FROM UNPIVOT R.returnValueMap.success AS "list" AT symb"#
            );
        }

        #[test]
        fn select_with_cross_join_and_at() {
            parse!(r"SELECT * FROM a AS a CROSS JOIN c AS c AT q");
        }

        #[test]
        fn select_with_at_and_cross_join_and_at() {
            parse!(r"SELECT * FROM a AS a AT b CROSS JOIN c AS c AT q");
        }

        #[test]
        fn multiline_with_comments() {
            parse!(
                r"SELECT * FROM hr.employees               -- T1
                                  UNION
                                  SELECT title FROM engineering.employees  -- T2"
            );
        }
    }

    mod set_ops {
        use super::*;
        use partiql_common::node::NullIdGenerator;

        impl<'input> ParserState<'input, NullIdGenerator> {
            pub(crate) fn new_null_id() -> ParserState<'input, NullIdGenerator> {
                ParserState::with_id_gen(NullIdGenerator::default())
            }
        }

        fn parse_partiql_null_id(s: &str) -> AstResult<'_> {
            super::parse_partiql_with_state(s, ParserState::new_null_id())
        }

        // parse partiql query with all AST nodes having an id of `0` for ease of comparison regardless
        //   of parse order
        macro_rules! parse_null_id {
            ($q:expr) => {{
                let res = parse_partiql_null_id($q);
                println!("{:#?}", res);
                match res {
                    Ok(data) => data.statements.into_iter().next().unwrap(),
                    _ => panic!("{:?}", res),
                }
            }};
        }

        #[test]
        fn set_ops() {
            parse!(
                r"(SELECT * FROM a LIMIT 10 OFFSET 2) UNION SELECT * FROM b INTERSECT c EXCEPT SELECT * FROM d"
            );
        }

        #[test]
        fn union_prec() {
            let l = parse_null_id!(r"a union b union c");
            let r = parse_null_id!(r"(a union b) union c");
            assert_eq!(l, r);
        }

        // TODO: will need to fix set op precedence after parse (parser was changed to support `OUTER UNION/INTERSECT/EXCEPT`
        #[test]
        #[ignore]
        fn intersec_prec() {
            let l = parse_null_id!(r"a union b intersect c");
            let r = parse_null_id!(r"a union (b intersect c)");
            assert_eq!(l, r);
        }

        #[test]
        fn limit() {
            let l = parse_null_id!(
                r"SELECT a FROM b UNION SELECT x FROM y ORDER BY a LIMIT 10 OFFSET 5"
            );
            let r = parse_null_id!(
                r"(SELECT a FROM b UNION SELECT x FROM y) ORDER BY a LIMIT 10 OFFSET 5"
            );
            assert_eq!(l, r);
            let r2 = parse_null_id!(
                r"SELECT a FROM b UNION (SELECT x FROM y ORDER BY a LIMIT 10 OFFSET 5)"
            );
            assert_ne!(l, r2);
            assert_ne!(r, r2);
        }

        #[test]
        fn complex_set() {
            parse_null_id!(
                r"(SELECT a1 FROM b1 ORDER BY c1 LIMIT d1 OFFSET e1)
                   OUTER UNION ALL
                   (SELECT a2 FROM b2 ORDER BY c2 LIMIT d2 OFFSET e2)
                   ORDER BY c3 LIMIT d3 OFFSET e3"
            );
            parse_null_id!(
                r"(SELECT a1 FROM b1 ORDER BY c1 LIMIT d1 OFFSET e1)
                   OUTER INTERSECT ALL
                   (SELECT a2 FROM b2 ORDER BY c2 LIMIT d2 OFFSET e2)
                   ORDER BY c3 LIMIT d3 OFFSET e3"
            );
            parse_null_id!(
                r"(SELECT a1 FROM b1 ORDER BY c1 LIMIT d1 OFFSET e1)
                   OUTER EXCEPT ALL
                   (SELECT a2 FROM b2 ORDER BY c2 LIMIT d2 OFFSET e2)
                   ORDER BY c3 LIMIT d3 OFFSET e3"
            );
            parse_null_id!(
                r"(
                       (SELECT a1 FROM b1 ORDER BY c1 LIMIT d1 OFFSET e1)
                       UNION DISTINCT
                       (SELECT a2 FROM b2 ORDER BY c2 LIMIT d2 OFFSET e2)
                   )
                   OUTER UNION ALL
                   (SELECT a3 FROM b3 ORDER BY c3 LIMIT d3 OFFSET e3)
                   ORDER BY c4 LIMIT d4 OFFSET e4"
            );
        }
    }

    mod case_expr {
        use super::*;

        #[test]
        fn searched_case() {
            parse!(r"CASE WHEN TRUE THEN 2 END");
            parse!(r"CASE WHEN id IS 1 THEN 2 WHEN titanId IS 2 THEN 3 ELSE 1 END");
            parse!(r"CASE hello WHEN id IS NOT NULL THEN (SELECT * FROM data) ELSE 1 END");
        }

        #[test]
        #[should_panic]
        fn searched_case_failure() {
            parse!(r"CASE hello WHEN id IS NOT NULL THEN SELECT * FROM data ELSE 1 END");
        }
    }

    mod nonuniform {
        use super::*;

        #[test]
        fn position() {
            parse!(r"position('oB' in 'FooBar')");
        }

        #[test]
        fn substring() {
            parse!(r"substring('FooBar' from 2 for 3)");
            parse!(r"substring('FooBar' from 2)");
            parse!(r"substring('FooBar' for 3)");
        }

        #[test]
        fn trim() {
            parse!(r"trim(LEADING 'Foo' from 'FooBar')");
            parse!(r"trim(leading from '   Bar')");
            parse!(r"trim(TrAiLiNg 'Bar' from 'FooBar')");
            parse!(r"trim(TRAILING from 'Bar   ')");
            parse!(r"trim(BOTH 'Foo' from 'FooBarBar')");
            parse!(r"trim(botH from '   Bar   ')");
            parse!(r"trim(from '   Bar   ')");
        }

        #[test]
        fn cast() {
            parse!(r"CAST(9 AS b)");
            parse!(r"CAST(a AS VARCHAR)");
            parse!(r"CAST(a AS VARCHAR(20))");
            parse!(r"CAST(a AS TIME)");
            parse!(r"CAST(a AS TIME(20))");
            parse!(r"CAST( TRUE AS INTEGER)");
            parse!(r"CAST( (4 in (1,2,3,4)) AS INTEGER)");
            parse!(r"CAST(a AS TIME WITH TIME ZONE)");
            parse!(r"CAST(a AS TIME WITH TIME ZONE)");
            parse!(r"CAST(a AS TIME(20) WITH TIME ZONE)");
        }

        #[test]
        fn extract() {
            parse!(r"extract(day from a)");
            parse!(r"extract(hour from a)");
            parse!(r"extract(minute from a)");
            parse!(r"extract(second from a)");
        }

        #[test]
        fn agg() {
            parse!(r"count(a)");
            parse!(r"count(distinct a)");
            parse!(r"count(all a)");
            parse!(r"count(*)");
        }

        #[test]
        fn composed() {
            parse!(
                r"cast(trim(LEADING 'Foo' from substring('BarFooBar' from 4 for 6)) AS VARCHAR(20))"
            );
        }

        /// The value of the first argument of the call `q`, a scalar or an aggregation call,
        /// as its Debug text without node ids, or the parse errors if `q` does not parse.
        fn first_arg_shape(q: &str) -> String {
            arg_shape(q, None)
        }

        /// The value of the argument of the call `q` named `name` (any case), or of its first
        /// argument without `name`, as [`first_arg_shape`] gives it.
        fn arg_shape(q: &str, name: Option<&str>) -> String {
            let stmt = match parse_partiql(q) {
                Ok(data) => data.statements.into_iter().next().unwrap().node,
                Err(e) => return format!("{:?}", e.errors),
            };
            let ast::Statement::Query(ast::TopLevelQuery { query, .. }) = stmt else {
                return format!("not a query: {stmt:?}");
            };
            let args = match query.node.set.node {
                ast::QuerySet::Expr(e) => match *e {
                    ast::Expr::Call(c) => c.node.args,
                    ast::Expr::CallAgg(c) => c.node.args,
                    other => return format!("not a call: {other:?}"),
                },
                other => return format!("not a bare expression: {other:?}"),
            };
            let arg = match name {
                None => args.into_iter().next().map(|a| a.node),
                Some(name) => args.into_iter().map(|a| a.node).find(|a| {
                    matches!(a, ast::CallArg::Named(ast::CallArgNamed { name: n, .. })
                        if n.value.eq_ignore_ascii_case(name))
                }),
            };
            match arg {
                Some(ast::CallArg::Positional(e)) => without_ids(&format!("{e:?}")),
                Some(ast::CallArg::Named(ast::CallArgNamed { value, .. })) => {
                    without_ids(&format!("{value:?}"))
                }
                other => format!("the argument is not a value: {other:?}"),
            }
        }

        // A special form (or an aggregation call) as the first argument of a call parses as it
        // does on its own, also where the call is itself a special form that the argument does
        // not complete, such as an aggregation call without `ALL` or `DISTINCT`.
        #[test]
        fn special_form_as_first_argument() {
            let forms = [
                "CAST(x AS INT)",
                "CAST(x AS NUMERIC(12, 2))",
                "CAST(x AS VARCHAR(3))",
                "TRIM(x)",
                "TRIM(LEADING 'a' FROM x)",
                "TRIM(FROM x)",
                "SUBSTRING(x FROM 2 FOR 3)",
                "SUBSTRING(x, 2, 3)",
                "EXTRACT(YEAR FROM x)",
                "POSITION('a' IN x)",
                "OVERLAY('hello' PLACING 'XX' FROM 2)",
                "CASE WHEN x THEN 1 ELSE 0 END",
                "COUNT(a)",
                "COUNT(*)",
                "COUNT(DISTINCT a)",
                "SUM(ALL CAST(a AS INT))",
                "COUNT(DISTINCT SUM(ALL CAST(a AS INT)))",
                "UPPER(CAST(x AS STRING))",
            ];
            let calls = [
                "SUM({})",
                "COUNT({})",
                "AVG({})",
                "MAX(ALL {})",
                "MIN(DISTINCT {})",
                "ABS({})",
                "TRIM({})",
                "SUBSTRING({}, 1, 2)",
                "POSITION({} IN 'a')",
            ];
            let mut wrong = vec![];
            for form in forms {
                let expected = without_ids(&format!("{:?}", parse_expr(form)));
                for call in calls {
                    let q = call.replace("{}", form);
                    if first_arg_shape(&q) != expected {
                        wrong.push(q);
                    }
                }
            }
            // not read yet, for other reasons: after ALL or DISTINCT, or before POSITION's IN, an
            // argument that is itself a special form its arguments do not complete, or that has
            // a keyword in it
            let not_yet = [
                "MAX(ALL SUBSTRING(x, 2, 3))",
                "MIN(DISTINCT SUBSTRING(x, 2, 3))",
                "POSITION(SUBSTRING(x, 2, 3) IN 'a')",
                "MAX(ALL CASE WHEN x THEN 1 ELSE 0 END)",
                "MIN(DISTINCT CASE WHEN x THEN 1 ELSE 0 END)",
                "POSITION(CASE WHEN x THEN 1 ELSE 0 END IN 'a')",
                "POSITION(COUNT(a) IN 'a')",
                "POSITION(COUNT(*) IN 'a')",
            ];
            assert_eq!(wrong, not_yet, "argument not parsed as on its own");
        }

        // Inputs that parsed before, to the trees of their text, still do, among them a special
        // form whose last operand has a call followed by a keyword, a sole subquery argument,
        // and a nested special form with a keyword in an operand. Each argument is compared with
        // its value parsed on its own.
        #[test]
        fn special_forms_that_parsed_before() {
            // (call, argument, the argument's value as it parses on its own); the argument is
            // named, or without a name the first one
            let cases = [
                (
                    "TRIM(BOTH ' ' FROM MAX(n) || CASE WHEN b THEN 'x' END)",
                    Some("from"),
                    "MAX(n) || CASE WHEN b THEN 'x' END",
                ),
                (
                    "TRIM(LEADING 'a' FROM SUM(x) AND y)",
                    Some("from"),
                    "SUM(x) AND y",
                ),
                (
                    "TRIM(FROM MAX(x) || CASE WHEN y THEN 'a' END)",
                    Some("from"),
                    "MAX(x) || CASE WHEN y THEN 'a' END",
                ),
                (
                    "SUBSTRING(s FROM 1 FOR COUNT(x) + CASE WHEN b THEN 1 END)",
                    Some("for"),
                    "COUNT(x) + CASE WHEN b THEN 1 END",
                ),
                (
                    "POSITION('a' IN MAX(d) || CASE WHEN b THEN 'x' END)",
                    Some("in"),
                    "MAX(d) || CASE WHEN b THEN 'x' END",
                ),
                (
                    "SUM(DISTINCT COUNT(x) + CASE WHEN b THEN 1 END)",
                    Some("distinct"),
                    "COUNT(x) + CASE WHEN b THEN 1 END",
                ),
                (
                    "TRIM(SUBSTRING(a AND b FROM 2))",
                    None,
                    r#"SUBSTRING(a AND b, "FROM": 2)"#,
                ),
                (
                    "SUBSTRING(SUBSTRING(a LIKE b FROM 1 FOR 2), 1, 2)",
                    None,
                    r#"SUBSTRING(a LIKE b, "FROM": 1, "FOR": 2)"#,
                ),
                (
                    "TRIM(TRIM(a OR b FROM y))",
                    None,
                    r#"TRIM(a OR b, "FROM": y)"#,
                ),
            ];
            let mut wrong = vec![];
            for (q, name, value) in cases {
                let expected = without_ids(&format!("{:?}", parse_expr(value)));
                if arg_shape(q, name) != expected {
                    wrong.push(q);
                }
            }
            assert!(wrong.is_empty(), "parsed differently: {wrong:#?}");
            for q in [
                "TRIM(SELECT x FROM t WHERE y)",
                "SELECT UPPER(TRIM(SELECT n FROM t WHERE id = 1)) FROM u",
                "TRIM(SELECT x FROM t AS u)",
                "SUBSTRING(SELECT x FROM t WHERE y)",
            ] {
                parse!(q);
            }
        }

        // Known misreading, pinned so that a fix shows up here: a `POSITION` that no pattern
        // of the preprocessor matches is a call with one argument, an `IN` test. Each input is
        // compared with the same text under a name that is no special form, `POSITIOM`.
        #[test]
        fn unmatched_position_is_read_as_an_in_test() {
            for q in [
                "POSITION('a' IN SUBSTRING(s, 2, 3))",
                "POSITION(COUNT(a) IN 'a')",
                "POSITION(COUNT(*) IN 'a')",
                "POSITION(MAX(a) IN 'a')",
                "POSITION(SUM(x + 1) IN 'a')",
                "POSITION(SUBSTRING(x, 2, 3) IN 'a')",
                "POSITION(CASE WHEN x THEN 1 ELSE 0 END IN 'a')",
            ] {
                let plain = q.replacen("POSITION", "POSITIOM", 1);
                assert_eq!(
                    shape(q),
                    shape(&plain).replacen("POSITIOM", "POSITION", 1),
                    "{q}"
                );
                assert!(
                    shape(q).contains("node: Positional(In("),
                    "{q}: {}",
                    shape(q)
                );
            }
        }

        // Known gap, pinned so that a fix shows up here: an aggregation call without `ALL` or
        // `DISTINCT` followed by more operands of a special form leaves the form's `(`/`)`
        // count off, and the statement is a syntax error.
        #[test]
        fn aggregation_call_before_more_operands_is_an_error() {
            for q in [
                "CAST(COUNT(a) AS INT)",
                "CAST(COUNT(*) AS INT)",
                "CAST(SUM(x) AS DECIMAL(7, 2))",
                "SUBSTRING(MAX(x) FROM 1)",
                "SUBSTRING(MAX(x) FROM 1 FOR 2)",
            ] {
                assert!(parse_partiql(q).is_err(), "{q}: {}", shape(q));
            }
        }

        // An aggregation call as an aggregation call's argument is accepted by the parser,
        // as any expression is; the parser does not judge whether it is valid there.
        #[test]
        fn nested_aggregation_call() {
            for (q, inner) in [
                ("SELECT SUM(COUNT(a)) AS s FROM t GROUP BY b", "COUNT(a)"),
                (
                    "SELECT SUM(COUNT(DISTINCT a)) AS s FROM t",
                    "COUNT(DISTINCT a)",
                ),
                ("SELECT AVG(MAX(DISTINCT a)) FROM t", "MAX(DISTINCT a)"),
            ] {
                // the outer call's one argument is the inner call, as it parses on its own
                let inner = without_ids(&format!("{:?}", parse_expr(inner)));
                let q = shape(q);
                assert!(q.contains(&format!("node: Positional({inner})")), "{q}");
            }
        }

        // Many special forms nested in one argument of a special form are preprocessed in
        // linear time, here a list of 20,000 of them (a list, as a chain of 20,000 operators
        // nests that deep).
        #[test]
        fn many_special_forms_in_one_argument() {
            // Time against the same statement with plain calls of as many tokens, so that the
            // bound holds in debug and release builds and on a slow host alike; the shortest of
            // three runs each, so that a stall while tests run in parallel does not count.
            fn time(q: &str) -> std::time::Duration {
                (0..3)
                    .map(|_| {
                        let start = std::time::Instant::now();
                        assert!(parse_partiql(q).is_ok(), "{q:.40}");
                        start.elapsed()
                    })
                    .min()
                    .unwrap()
            }
            let list = |item: &str| format!("[{}]", vec![item; 20_000].join(", "));
            let (casts, calls) = (list("CAST(a AS INT)"), list("f(a, b)"));
            for (q, plain) in [
                ("CAST({} AS INT)", "g({}, b)"),
                ("SUM(CAST({} AS INT))", "SUM(g({}, b))"),
                ("TRIM(FROM {})", "g({})"),
            ] {
                let elapsed = time(&q.replace("{}", &casts));
                let baseline = time(&plain.replace("{}", &calls));
                // Linear preprocessing takes 1.5 to 2.5 times the baseline; quadratic, 75 or more.
                assert!(
                    elapsed < baseline * 20,
                    "{q}: {elapsed:?}, baseline {baseline:?}"
                );
            }
        }
    }

    /// In the future, the following identifiers may be converted into reserved keywords. In that case,
    /// the following tests will need to be modified.
    mod non_reserved_keywords {
        use super::*;

        #[test]
        fn projection_list_trim_spec() {
            parse!(r"SELECT leading FROM t");
            parse!(r"SELECT leading, a FROM t");
            parse!(r"SELECT leading + trailing, b FROM t");
            parse!(r"SELECT both + leading + trailing, a, b, c FROM t");
        }

        #[test]
        fn from_source_trim_spec() {
            parse!(r"SELECT leading, trailing, both FROM leading, trailing, both");
        }

        #[test]
        fn complex_trim() {
            parse!(
                r"SELECT leading + trim(leading leading FROM '  hello world'), both FROM leading, trailing, both"
            );
        }

        #[test]
        fn user_public_domain() {
            parse!(r"SELECT user, puBlIC, DOMAIN FROM USER, pUbLIc, domain");
            parse!(r"USER");
            parse!(r"pUbLIC");
            parse!(r"domain");
        }
    }

    mod graph {
        use super::*;

        /// The correlation name of a `GRAPH_TABLE`, with or without `AS`.
        #[test]
        fn graph_table_correlation_name() {
            fn alias(q: &str) -> Option<String> {
                let parsed = parse_partiql(q).expect("parse");
                let ast::Statement::Query(query) = &parsed.statements[0].node else {
                    panic!("a query");
                };
                let ast::QuerySet::Select(select) = &query.query.node.set.node else {
                    panic!("a SELECT");
                };
                let from = select.node.from.as_ref().expect("FROM");
                let ast::FromSource::FromLet(from_let) = &from.node.source else {
                    panic!("one FROM item");
                };
                assert_eq!(from_let.node.kind, ast::FromLetKind::GraphTable);
                from_let.node.as_alias.as_ref().map(|a| a.value.clone())
            }
            let q = "SELECT r.a FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x.a AS a))";
            assert_eq!(alias(&format!("{q} AS r")), Some("r".to_string()));
            assert_eq!(alias(&format!("{q} r")), Some("r".to_string()));
            assert_eq!(alias(q), None);
            assert!(parse_partiql(&format!("{q} AS r AT i")).is_err());
            parse!(
                r#"SELECT r.a FROM GRAPH_TABLE (g MATCH (x) ONE ROW PER MATCH COLUMNS (x.a AS a)) AS r, t"#
            );
        }

        /// The element call that `q`, a bare expression, parses to.
        fn element_call(q: &str) -> ast::GraphElementCall {
            match parse_expr(q) {
                ast::Expr::GraphElementCall(call) => call.node,
                other => panic!("{q}: not an element call: {other:?}"),
            }
        }

        #[track_caller]
        fn syntax_error(q: &str, message: &str) {
            let err = parse_partiql(q).expect_err("a syntax error");
            let text = format!("{err:?}");
            assert!(text.contains(message), "{q}: {text}");
        }

        /// `ELEMENT_ID`, `SAME`, `ALL_DIFFERENT` and `PROPERTY_EXISTS` (SQL/PGQ §6.6, §8.5,
        /// §8.6, §8.8) take expressions, which the graph analysis pass checks.
        #[test]
        fn element_functions() {
            let call = element_call("ELEMENT_ID(x)");
            assert_eq!(call.func, ast::GraphElementFn::ElementId);
            assert_eq!(call.args.len(), 1);
            let call = element_call("ELEMENT_ID(x.id)");
            assert!(matches!(*call.args[0], ast::Expr::Path(_)));

            assert_eq!(element_call("SAME(x, y)").func, ast::GraphElementFn::Same);
            assert_eq!(element_call("SAME(x, e, y)").args.len(), 3);
            assert_eq!(
                element_call("all_different(a, b, c)").func,
                ast::GraphElementFn::AllDifferent
            );

            let call = element_call("PROPERTY_EXISTS(x, name)");
            let ast::GraphElementFn::PropertyExists(name) = call.func else {
                panic!("PROPERTY_EXISTS");
            };
            assert_eq!(name.value, "name");
            assert_eq!(name.case, ast::CaseSensitivity::CaseInsensitive);
            let ast::GraphElementFn::PropertyExists(name) =
                element_call(r#"PROPERTY_EXISTS(x, "Name")"#).func
            else {
                panic!("PROPERTY_EXISTS");
            };
            assert_eq!(name.value, "Name");
            assert_eq!(name.case, ast::CaseSensitivity::CaseSensitive);

            for q in [
                "SELECT ELEMENT_ID(x) AS id FROM t",
                "SELECT SAME(x, y), ALL_DIFFERENT(x, e, y) FROM t WHERE PROPERTY_EXISTS(x, \"p\")",
            ] {
                assert_round_trip(q);
            }
        }

        /// `PATH_LENGTH` (SQL/PGQ §6.10) takes one expression, which the graph analysis pass
        /// checks names a path variable.
        #[test]
        fn path_length() {
            let call = element_call("PATH_LENGTH(p)");
            assert_eq!(call.func, ast::GraphElementFn::PathLength);
            assert_eq!(call.args.len(), 1);
            assert!(matches!(*call.args[0], ast::Expr::VarRef(_)));
            assert_eq!(
                element_call("path_length(p.x)").func,
                ast::GraphElementFn::PathLength
            );
            assert_round_trip(
                "SELECT r.n FROM GRAPH_TABLE (g MATCH p = TRAIL (a) -[e]-> {0,5} (b) COLUMNS (PATH_LENGTH(p) AS n)) AS r",
            );
            syntax_error("PATH_LENGTH()", r#"token: ")""#);
            syntax_error("PATH_LENGTH(p, q)", r#"token: ",""#);
        }

        /// `SAME` and `ALL_DIFFERENT` take two or more element variables (§8.5, §8.6).
        #[test]
        fn element_functions_need_arguments() {
            syntax_error("SAME()", "SAME needs at least two element variables");
            syntax_error("SAME(x)", "SAME needs at least two element variables");
            syntax_error(
                "ALL_DIFFERENT(x)",
                "ALL_DIFFERENT needs at least two element variables",
            );
            syntax_error("ELEMENT_ID()", r#"token: ")""#);
            syntax_error("ELEMENT_ID(x, y)", r#"token: ",""#);
            syntax_error("PROPERTY_EXISTS(x)", r#"token: ")""#);
            syntax_error("PROPERTY_EXISTS(x, 'p')", r#"token: "<p:STRING>""#);
        }

        /// `x IS [NOT] LABELED <label expression>` (§8.3), with the label expression of a
        /// pattern.
        #[test]
        fn is_labeled() {
            let call = element_call("x IS LABELED Person");
            let ast::GraphElementFn::IsLabeled { label, not } = call.func else {
                panic!("IS LABELED");
            };
            assert!(!not);
            assert!(matches!(label.node, ast::GraphMatchLabel::Name(_)));
            assert!(matches!(&*call.args[0], ast::Expr::VarRef(_)));

            let ast::GraphElementFn::IsLabeled { label, not } =
                element_call("x is not labeled (A & !B) | %").func
            else {
                panic!("IS NOT LABELED");
            };
            assert!(not);
            assert!(matches!(label.node, ast::GraphMatchLabel::Disjunction(_)));
            assert!(matches!(
                element_call("x IS LABELED !%").func,
                ast::GraphElementFn::IsLabeled { label, .. }
                    if matches!(label.node, ast::GraphMatchLabel::Negated(_))
            ));

            // A comment between the words, and a label that is not an alias.
            assert_eq!(shape("x IS /* c */ LABELED A"), shape("x IS LABELED A"));
            assert_eq!(
                shape("x IS NOT -- c\n LABELED A"),
                shape("x IS NOT LABELED A")
            );
            assert_eq!(
                shape("SELECT x IS LABELED A FROM t"),
                shape("SELECT (x IS LABELED A) FROM t")
            );
            assert_eq!(
                shape("SELECT x IS LABELED A AS a FROM t"),
                shape("SELECT (x IS LABELED A) AS a FROM t")
            );
            assert_eq!(
                shape("SELECT * FROM t WHERE x IS LABELED A AND y IS NOT LABELED B"),
                shape("SELECT * FROM t WHERE (x IS LABELED A) AND (y IS NOT LABELED B)")
            );

            // IS LABELED binds as the other IS tests do.
            assert_eq!(shape("NOT x IS LABELED A"), shape("NOT (x IS LABELED A)"));
            assert_eq!(
                shape("x IS LABELED A IS NULL"),
                shape("(x IS LABELED A) IS NULL")
            );

            for q in [
                "SELECT x IS LABELED Person AS p FROM t",
                "SELECT * FROM t WHERE x IS NOT LABELED (A & !B) | % AND y IS LABELED \"Q\"",
            ] {
                assert_round_trip(q);
            }
        }

        /// `e IS [NOT] DIRECTED` (§8.2), and `v IS [NOT] SOURCE OF e` and
        /// `v IS [NOT] DESTINATION OF e` (§8.4).
        #[test]
        fn edge_predicates() {
            let directed = element_call("e IS DIRECTED");
            assert_eq!(
                directed.func,
                ast::GraphElementFn::IsDirected { not: false }
            );
            assert_eq!(directed.args.len(), 1);
            assert_eq!(
                element_call("e is not directed").func,
                ast::GraphElementFn::IsDirected { not: true }
            );
            for (q, func) in [
                (
                    "v IS SOURCE OF e",
                    ast::GraphElementFn::IsSourceOf { not: false },
                ),
                (
                    "v IS NOT SOURCE OF e",
                    ast::GraphElementFn::IsSourceOf { not: true },
                ),
                (
                    "v is destination of e",
                    ast::GraphElementFn::IsDestinationOf { not: false },
                ),
                (
                    "v IS NOT DESTINATION OF e",
                    ast::GraphElementFn::IsDestinationOf { not: true },
                ),
            ] {
                let call = element_call(q);
                assert_eq!(call.func, func, "{q}");
                assert_eq!(call.args.len(), 2, "{q}");
            }
            // A comment between the words, and no alias.
            assert_eq!(
                shape("v IS /* c */ SOURCE -- c\n OF e"),
                shape("v IS SOURCE OF e")
            );
            assert_eq!(
                shape("e IS NOT /* c */ DIRECTED"),
                shape("e IS NOT DIRECTED")
            );
            assert_eq!(
                shape("SELECT e IS DIRECTED FROM t"),
                shape("SELECT (e IS DIRECTED) FROM t")
            );
            assert_eq!(
                shape("SELECT * FROM t WHERE v IS SOURCE OF e AND w IS DESTINATION OF e"),
                shape("SELECT * FROM t WHERE (v IS SOURCE OF e) AND (w IS DESTINATION OF e)")
            );
            for q in [
                "SELECT e IS DIRECTED AS d, v IS NOT SOURCE OF e AS s FROM t",
                "SELECT * FROM t WHERE e IS NOT DIRECTED AND v IS DESTINATION OF e",
            ] {
                assert_round_trip(q);
            }
            // SOURCE and OF join only as unquoted words, and only together.
            assert!(!matches!(
                parse_expr("v IS source"),
                ast::Expr::GraphElementCall(_)
            ));
            assert!(!matches!(
                parse_expr(r#"v IS "SOURCE""#),
                ast::Expr::GraphElementCall(_)
            ));
            parse!("SELECT source, of, destination FROM t");
            parse!("SELECT * FROM (g MATCH (x:DIRECTED))");
            // A label named DIRECTED in an element pattern needs the colon form now.
            syntax_error(
                "SELECT * FROM (g MATCH (x IS DIRECTED))",
                r#"token: "IS DIRECTED""#,
            );
        }

        /// The joins leave every other `IS` alone.
        #[test]
        fn is_without_labeled() {
            for q in [
                "x IS NOT NULL",
                "x IS NOT MISSING",
                "x IS NOT INT",
                "x IS NOT MAP",
                "x IS NULL",
            ] {
                assert!(
                    !matches!(parse_expr(q), ast::Expr::GraphElementCall(_)),
                    "{q}"
                );
            }
            parse!("SELECT labeled, directed, x.labeled FROM t");
            parse!("SELECT x IS labeled_count FROM t");
            parse!(r#"SELECT x IS "LABELED" FROM t"#);
            parse!("SELECT lag(x) IGNORE NULLS OVER (ORDER BY y) FROM t");
            assert!(parse_partiql("SELECT * FROM t WHERE x IS").is_err());
            assert!(parse_partiql("SELECT * FROM t WHERE x IS NOT").is_err());
            assert!(parse_partiql("SELECT x IS LABELED FROM t").is_err());
            assert!(parse_partiql("SELECT x IS NOT LABELED FROM t").is_err());
            // A label named LABELED in an element pattern needs the colon form now.
            syntax_error(
                "SELECT * FROM (g MATCH (x IS LABELED))",
                r#"token: "IS LABELED""#,
            );
            syntax_error(
                "SELECT * FROM (g MATCH (x IS NOT LABELED))",
                r#"token: "IS NOT LABELED""#,
            );
            parse!("SELECT * FROM (g MATCH (x:LABELED))");
            parse!("SELECT * FROM (g MATCH (x IS Person))");
        }

        #[test]
        fn no_labels() {
            parse!(r#"SELECT 1 FROM GRAPH_TABLE (my_graph MATCH ())"#);

            parse!(r#"SELECT 1 FROM GRAPH_TABLE (my_graph MATCH ()) WHERE contains_value('1')"#);

            parse!(
                r#"SELECT x.info AS info FROM GRAPH_TABLE (my_graph MATCH (x)) WHERE x.name LIKE 'foo'"#
            );
            parse!(r#"SELECT 1 FROM GRAPH_TABLE (g MATCH -[]->) "#);
        }

        #[test]
        fn lone_match_expr() {
            parse!(r#"(MyGraph MATCH (x))"#);
            parse!(r#"(MyGraph MATCH (x), (y) )"#);
            parse!(r#"(MyGraph MATCH (x), -[u]-> )"#);
        }

        #[test]
        fn labelled_nodes() {
            parse!(r#"SELECT x AS target FROM (my_graph MATCH (x:Label) WHERE x.has_data = true)"#);
        }

        #[test]
        fn edges() {
            parse!(r#"SELECT a,b FROM (g MATCH (a:A) -[e:E]-> (b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A) -> (b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A) ~[e:E]~ (b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A) ~ (b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A) <-[e:E]- (b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A) <- (b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A) ~[e:E]~> (b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A) ~> (b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A) <~[e:E]~ (b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A) <~ (b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A) <-[e:E]-> (b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A) <-> (b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A) -[e:E]- (b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A) - (b:B))"#);
        }

        #[test]
        fn quantifiers() {
            parse!(r#"SELECT a,b FROM (g MATCH (a:A)-[:edge]->*(b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A)<-[:edge]-+(b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A)~[:edge]~{5,}(b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A)-[e:edge]-{2,6}(b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A)->*(b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A)<-+(b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A)~{5,}(b:B))"#);
            parse!(r#"SELECT a,b FROM (g MATCH (a:A)-{2,6}(b:B))"#);
        }

        #[test]
        fn patterns() {
            parse!(
                r#"SELECT the_a.name AS src, the_b.name AS dest FROM (my_graph MATCH (the_a:a) -[the_y:y]-> (the_b:b) WHERE the_y.score > 10)"#
            );
            parse!(r#""SELECT a,b FROM (g MATCH (a)-[:has]->()-[:contains]->(b))""#);
            parse!(
                r#"SELECT a,b FROM GRAPH_TABLE (g MATCH (a) -[:has]-> (x), (x)-[:contains]->(b))"#
            );
        }

        #[test]
        fn path_var() {
            parse!(r#"SELECT a,b FROM GRAPH_TABLE (g MATCH p = (a:A) -[e:E]-> (b:B))"#);
        }

        #[test]
        fn paranthesized() {
            parse!(
                r#"SELECT a,b FROM GRAPH_TABLE (g MATCH ((a:A)-[e:Edge]->(b:A) WHERE a.owner=b.owner){2,5})"#
            );
            parse!(
                r#"SELECT a,b FROM GRAPH_TABLE (g MATCH pathVar = (a:A)(()-[e:Edge]->()){1,3}(b:B))"#
            );
            parse!(r#"SELECT a,b FROM GRAPH_TABLE (g MATCH pathVar = (a:A)(-[e:Edge]->)*(b:B))"#);
        }

        #[test]
        fn filters() {
            parse!(
                r#"SELECT u as banCandidate
                   FROM (g MATCH
                            (p:Post Where p.isFlagged = true)
                            <-[:createdPost]-
                            (u:User WHERE u.isBanned = false AND u.karma < 20)
                            -[:createdComment]->
                            (c:Comment WHERE c.isFlagged = true)
                          WHERE p.title LIKE '%considered harmful%')"#
            );
            parse!(
                r#"SELECT u as banCandidate
                   FROM (g MATCH
                            (p:Post Where p.isFlagged = true)
                            <-[:createdPost]-
                            (u:User WHERE u.isBanned = false AND u.karma < 20)
                            -[:createdComment]->
                            (c:Comment WHERE c.isFlagged = true)
                         )
                   WHERE p.title LIKE '%considered harmful%'"#
            );
        }

        #[test]
        fn path_mode() {
            parse!(
                r#"SELECT p FROM (g MATCH p = TRAIL (a WHERE a.owner='Dave') -[t:Transfer]-> * (b WHERE b.owner='Aretha'))"#
            );
            parse!(
                r#"SELECT p FROM (g MATCH p = SIMPLE (a WHERE a.owner='Dave') -[t:Transfer]-> * (b WHERE b.owner='Aretha'))"#
            );
            parse!(
                r#"SELECT p FROM (g MATCH p = ACYCLIC (a WHERE a.owner='Dave') -[t:Transfer]-> * (b WHERE b.owner='Aretha'))"#
            );
        }

        #[test]
        fn search_prefix() {
            parse!(
                r#"SELECT p FROM (g MATCH p = ANY SHORTEST (a WHERE a.owner='Dave') -[t:Transfer]-> * (b WHERE b.owner='Aretha'))"#
            );
            parse!(
                r#"SELECT p FROM (g MATCH p = ALL SHORTEST (a WHERE a.owner='Dave') -[t:Transfer]-> * (b WHERE b.owner='Aretha'))"#
            );
            parse!(
                r#"SELECT p FROM (g MATCH p = ANY (a WHERE a.owner='Dave') -[t:Transfer]-> * (b WHERE b.owner='Aretha'))"#
            );
            parse!(
                r#"SELECT p FROM (g MATCH p = ANY 5 (a WHERE a.owner='Dave') -[t:Transfer]-> * (b WHERE b.owner='Aretha'))"#
            );
            parse!(
                r#"SELECT p FROM (g MATCH p = SHORTEST 5 (a WHERE a.owner='Dave') -[t:Transfer]-> * (b WHERE b.owner='Aretha'))"#
            );
            parse!(
                r#"SELECT p FROM (g MATCH p = SHORTEST 5 GROUP (a WHERE a.owner='Dave') -[t:Transfer]-> * (b WHERE b.owner='Aretha'))"#
            );
        }

        /// Asserts that `q` fails with one syntax error, `message`, located at `at`, the only
        /// occurrence of that text in `q`.
        #[track_caller]
        fn syntax_error_at(q: &str, message: &str, at: &str) {
            let err = parse_partiql(q).expect_err("a syntax error");
            let [ParseError::SyntaxError(located)] = err.errors.as_slice() else {
                panic!("{q}: {:?}", err.errors);
            };
            assert_eq!(located.inner, message, "{q}");
            let start = q.find(at).expect("the error text");
            assert_eq!(q.rfind(at), Some(start), "{q}: `{at}` is not unique");
            let location = &located.location;
            assert_eq!(
                (location.start.0.to_usize(), location.end.0.to_usize()),
                (start, start + at.len()),
                "{q}"
            );
        }

        /// The Debug text of the statement parsed from `q`.
        fn debug(q: &str) -> String {
            format!("{:?}", parse!(q))
        }

        fn quantified(quantifier: &str) -> String {
            format!("SELECT * FROM (g MATCH (a)-[e]->{quantifier}(b))")
        }

        fn prefixed(prefix: &str) -> String {
            format!("SELECT * FROM (g MATCH {prefix} (a)-[e]->(b))")
        }

        /// SQL/PGQ 10.7: `{k}` is `{k,k}`; an upper bound must be at least 1 and at least the
        /// lower bound, which defaults to 0; the largest bound here is `u32::MAX`.
        #[test]
        fn quantifier_bounds() {
            for (quantifier, bounds) in [
                ("{1}", "lower: 1, upper: Some(1)"),
                ("{007}", "lower: 7, upper: Some(7)"),
                ("{4294967295}", "lower: 4294967295, upper: Some(4294967295)"),
                ("{0,}", "lower: 0, upper: None"),
                ("{,}", "lower: 0, upper: None"),
                ("{,1}", "lower: 0, upper: Some(1)"),
                ("{0,1}", "lower: 0, upper: Some(1)"),
                ("{2,2}", "lower: 2, upper: Some(2)"),
                ("{4294967295,}", "lower: 4294967295, upper: None"),
                ("{1,4294967295}", "lower: 1, upper: Some(4294967295)"),
            ] {
                let q = quantified(quantifier);
                assert!(debug(&q).contains(bounds), "{q}: {}", debug(&q));
            }

            let fixed = "a fixed graph quantifier must be at least 1";
            let upper = "a graph quantifier's upper bound must be at least 1";
            let order = "a graph quantifier's lower bound must not be greater than its upper bound";
            let range = "a graph quantifier bound must be at most 4294967295";
            syntax_error_at(&quantified("{0}"), fixed, "{0}");
            syntax_error_at(&quantified("{00}"), fixed, "{00}");
            syntax_error_at(&quantified("{,0}"), upper, "{,0}");
            syntax_error_at(&quantified("{0,0}"), upper, "{0,0}");
            syntax_error_at(&quantified("{3,1}"), order, "{3,1}");
            syntax_error_at(&quantified("{4294967296}"), range, "4294967296");
            syntax_error_at(&quantified("{99999999999}"), range, "99999999999");
            syntax_error_at(&quantified("{99999999999,}"), range, "99999999999");
            syntax_error_at(&quantified("{,99999999999}"), range, "99999999999");
            syntax_error_at(&quantified("{1,99999999999}"), range, "99999999999");
            // A parenthesized path pattern takes the same quantifiers.
            syntax_error_at(
                "SELECT * FROM (g MATCH (a)((x)-[e]->(y)){0}(b))",
                fixed,
                "{0}",
            );
        }

        /// SQL/PGQ 10.5 SR 2b: the number of paths or groups, when written as a literal, is
        /// positive; the largest here is `u32::MAX`.
        #[test]
        fn search_prefix_counts() {
            for (prefix, parsed) in [
                ("ANY 1", "AnyK(1)"),
                ("ANY 4294967295", "AnyK(4294967295)"),
                ("SHORTEST 1", "ShortestK(1)"),
                ("SHORTEST 2 TRAIL", "ShortestK(2)"),
                ("SHORTEST 1 GROUP", "ShortestKGroup(Some(1))"),
                ("SHORTEST 3 GROUPS", "ShortestKGroup(Some(3))"),
                ("SHORTEST GROUP", "ShortestKGroup(None)"),
                (
                    "SHORTEST 4294967295 GROUP",
                    "ShortestKGroup(Some(4294967295))",
                ),
            ] {
                let q = prefixed(prefix);
                assert!(debug(&q).contains(parsed), "{q}: {}", debug(&q));
            }

            let zero = "the number of paths or groups must be at least 1";
            let range = "the number of paths or groups must be at most 4294967295";
            syntax_error_at(&prefixed("ANY 0"), zero, "0");
            syntax_error_at(&prefixed("SHORTEST 0"), zero, "0");
            syntax_error_at(&prefixed("SHORTEST 0 GROUP"), zero, "0");
            syntax_error_at(&prefixed("SHORTEST 00 TRAIL GROUPS"), zero, "00");
            syntax_error_at(&prefixed("ANY 99999999999"), range, "99999999999");
            syntax_error_at(&prefixed("SHORTEST 4294967296"), range, "4294967296");
            syntax_error_at(&prefixed("SHORTEST 4294967296 GROUPS"), range, "4294967296");
        }

        /// No bound or count, however long, makes the parser panic: each one parses or is a
        /// syntax error, as an exact integer check predicts.
        #[test]
        fn literal_bounds_never_panic() {
            // A fixed seed keeps the test deterministic (xorshift64).
            let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
            let mut next = move || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed
            };
            let mut numbers = vec![
                "0".to_string(),
                "1".to_string(),
                u32::MAX.to_string(),
                (u64::from(u32::MAX) + 1).to_string(),
                u64::MAX.to_string(),
                "0".repeat(40),
                format!("{}1", "0".repeat(40)),
                "9".repeat(40),
            ];
            for _ in 0..300 {
                let len = 1 + (next() % 24) as usize;
                let digits = (0..len)
                    .map(|_| char::from(b'0' + (next() % 10) as u8))
                    .collect::<String>();
                numbers.push(digits);
            }
            let value = |n: &str| n.parse::<u128>().ok();
            let fits = |n: &str| value(n).is_some_and(|v| v <= u128::from(u32::MAX));
            let positive = |n: &str| fits(n) && value(n) != Some(0);
            for (i, n) in numbers.iter().enumerate() {
                let m = &numbers[(i * 7 + 3) % numbers.len()];
                let cases = [
                    (quantified(&format!("{{{n}}}")), positive(n)),
                    (quantified(&format!("{{{n},}}")), fits(n)),
                    (quantified(&format!("{{,{n}}}")), positive(n)),
                    (
                        quantified(&format!("{{{m},{n}}}")),
                        fits(m) && positive(n) && value(m) <= value(n),
                    ),
                    (prefixed(&format!("ANY {n}")), positive(n)),
                    (prefixed(&format!("SHORTEST {n}")), positive(n)),
                    (prefixed(&format!("SHORTEST {n} GROUP")), positive(n)),
                    (prefixed(&format!("SHORTEST {n} GROUPS")), positive(n)),
                ];
                for (q, ok) in cases {
                    let parsed = std::panic::catch_unwind(|| parse_partiql(&q).is_ok());
                    assert_eq!(parsed.ok(), Some(ok), "{q}");
                }
            }
        }

        #[test]
        fn match_and_join() {
            parse!(
                r#"SELECT a,b,c, t1.x as x, t2.y as y FROM GRAPH_TABLE (g MATCH (a) -> (b), (a) -> (c)), table1 as t1, table2 as t2"#
            );
            parse!(
                r#"SELECT a,b,c, t1.x as x, t2.y as y FROM table1 as t1, table2 as t2, GRAPH_TABLE (g MATCH (a) -> (b), (a) -> (c))"#
            );
        }

        #[test]
        fn union() {
            parse!(r#"(MyGraph MATCH (x)) UNION SELECT * FROM tbl1"#);
            parse!(r#"SELECT * FROM tbl1 UNION (MyGraph MATCH (x))"#);
        }

        #[test]
        fn etc() {
            parse!("SELECT * FROM (g MATCH ALL SHORTEST ( (x)-[e]->*(y) ))");
            parse!("SELECT * FROM (g MATCH ALL SHORTEST ( TRAIL (x)-[e]->*(y) ))");
        }
    }

    mod errors {
        use super::*;
        use crate::error::{LexError, UnexpectedToken, UnexpectedTokenData};
        use partiql_common::syntax::location::{Located, Location};
        use std::borrow::Cow;

        #[test]
        fn eof() {
            let res = parse_partiql(r"SELECT");
            assert!(res.is_err());
            let err_data = res.unwrap_err();
            assert_eq!(1, err_data.errors.len());
            assert_eq!(
                err_data.errors[0],
                ParseError::UnexpectedEndOfInput(BytePosition::from(6))
            );
        }

        #[test]
        fn unterminated_ion_unicode() {
            let q = r"/`܋";
            let res = parse_partiql(q);
            assert!(res.is_err());
            let err_data = res.unwrap_err();
            assert_eq!(2, err_data.errors.len());
            assert_eq!(
                err_data.errors[0],
                ParseError::UnexpectedToken(UnexpectedToken {
                    inner: UnexpectedTokenData {
                        token: Cow::from("/")
                    },
                    location: Location {
                        start: BytePosition::from(0),
                        end: BytePosition::from(1),
                    },
                })
            );
            assert_eq!(
                err_data.errors[1],
                ParseError::LexicalError(Located {
                    inner: LexError::UnterminatedDocLiteral,
                    location: Location {
                        start: BytePosition::from(1),
                        end: BytePosition::from(4),
                    },
                })
            );
        }
    }

    mod ddl {
        use super::*;

        // `CREATE TABLE <name>` with no `AS (...)` clause is valid; the CtasClause
        // is optional (`<as_query:CtasClause?>`) and leaves `as_query` as `None`.
        #[test]
        fn create_table_plain() {
            parse!(r"CREATE TABLE my_table");
        }

        // CTAS over the upstream table-function layout: a function-call FROM source
        // (`mem(5, 2)`) with alias `m` and a qualified projection `m.a`.
        #[test]
        fn create_table_as_select() {
            parse!(r"CREATE TABLE new_table AS (SELECT m.a FROM mem(5, 2) m)");
        }

        // The parenthesized query is the full `TopLevelQuery` rule, so WHERE,
        // ORDER BY, and LIMIT are all accepted inside `AS (...)`.
        #[test]
        fn create_table_as_complex() {
            parse!(
                r"CREATE TABLE summary AS (SELECT m.a FROM mem(5, 2) m WHERE m.a > 1 ORDER BY m.a DESC LIMIT 10)"
            );
        }

        // CTAS source is a `TopLevelQuery`, so it may carry a `WITH` (CTE) clause,
        // per the SQL specification.
        #[test]
        fn create_table_as_with_cte() {
            parse!(
                r"CREATE TABLE t AS (WITH q AS (SELECT m.a FROM mem(2, 1) m) SELECT q.a FROM q)"
            );
        }

        // Negative: a missing closing parenthesis must fail gracefully (Err), not panic.
        #[test]
        fn create_table_as_missing_close_paren() {
            let res = parse_partiql(r"CREATE TABLE foo AS (SELECT 1");
            assert!(res.is_err());
        }

        // Negative: a missing table identifier must fail gracefully (Err), not panic.
        #[test]
        fn create_table_missing_identifier() {
            let res = parse_partiql(r"CREATE TABLE");
            assert!(res.is_err());
        }
    }

    mod property_graph_ddl {
        use super::*;
        use partiql_common::pretty::ToPretty;

        /// The `DdlOp` of the statement parsed from `q`.
        fn ddl(q: &str) -> ast::DdlOp {
            match parse!(q).node {
                ast::Statement::Ddl(op) => op,
                other => panic!("{q}: not DDL: {other:?}"),
            }
        }

        fn create(q: &str) -> ast::CreatePropertyGraph {
            match ddl(q) {
                ast::DdlOp::CreatePropertyGraph(c) => c,
                other => panic!("{q}: not CREATE PROPERTY GRAPH: {other:?}"),
            }
        }

        fn drop_graph(q: &str) -> ast::DropPropertyGraph {
            match ddl(q) {
                ast::DdlOp::DropPropertyGraph(d) => d,
                other => panic!("{q}: not DROP PROPERTY GRAPH: {other:?}"),
            }
        }

        fn names(v: &[ast::SymbolPrimitive]) -> Vec<&str> {
            v.iter().map(|s| s.value.as_str()).collect()
        }

        /// Asserts that `q` pretty-prints, at several widths, to text that parses back to the
        /// same tree, up to node ids.
        fn round_trip(q: &str) {
            let original = shape(q);
            for width in [200, 80, 40, 10] {
                let printed = parse!(q).to_pretty_string(width).unwrap();
                assert_eq!(shape(&printed), original, "{q} -> {printed}");
            }
        }

        const SHOP: &str = "CREATE PROPERTY GRAPH shop \
            VERTEX TABLES ( \
              customers KEY (id) LABEL Customer PROPERTIES ARE ALL COLUMNS EXCEPT (card), \
              orders KEY (id) LABEL Purchase PROPERTIES (id, placed_at, total), \
              (SELECT o.id AS order_id, i.sku, i.qty FROM orders AS o, o.items AS i) AS item \
                KEY (order_id, sku) LABEL Item \
            ) \
            EDGE TABLES ( \
              orders AS placed KEY (id) \
                SOURCE KEY (customer_id) REFERENCES customers (id) \
                DESTINATION KEY (id) REFERENCES orders (id) LABEL Placed NO PROPERTIES, \
              (SELECT o.id AS order_id, i.sku FROM orders AS o, o.items AS i) AS contains \
                KEY (order_id, sku) \
                SOURCE KEY (order_id) REFERENCES orders (id) \
                DESTINATION KEY (order_id, sku) REFERENCES item (order_id, sku) LABEL Contains \
            )";

        // The design's example uses every element table form but derived names.
        #[test]
        fn shop_example() {
            let c = create(SHOP);
            assert_eq!(c.name.value, "shop");
            assert_eq!(c.vertex_tables.len(), 3);
            assert_eq!(c.edge_tables.len(), 2);

            let customers = &c.vertex_tables[0].node;
            assert!(
                matches!(&customers.source, ast::ElementTableSource::Table(t) if t.value == "customers")
            );
            assert_eq!(names(customers.key.as_ref().unwrap()), ["id"]);
            match &customers.labels {
                Some(ast::ElementLabels::Labels(labels)) => {
                    assert_eq!(labels.len(), 1);
                    assert_eq!(labels[0].label.as_ref().unwrap().value, "Customer");
                    assert!(matches!(&labels[0].properties,
                        Some(ast::ElementProperties::AllColumns { except }) if names(except) == ["card"]));
                }
                other => panic!("{other:?}"),
            }

            let item = &c.vertex_tables[2].node;
            assert!(matches!(item.source, ast::ElementTableSource::Subquery(_)));
            assert_eq!(item.alias.as_ref().unwrap().value, "item");
            assert_eq!(names(item.key.as_ref().unwrap()), ["order_id", "sku"]);

            let placed = &c.edge_tables[0].node;
            assert_eq!(placed.alias.as_ref().unwrap().value, "placed");
            let ends = placed.ends.as_ref().unwrap();
            assert_eq!(names(ends.source.key.as_ref().unwrap()), ["customer_id"]);
            assert_eq!(ends.source.alias.value, "customers");
            assert_eq!(names(ends.source.columns.as_ref().unwrap()), ["id"]);
            assert_eq!(ends.destination.alias.value, "orders");
            match &placed.labels {
                Some(ast::ElementLabels::Labels(labels)) => assert!(matches!(
                    labels[0].properties,
                    Some(ast::ElementProperties::NoProperties)
                )),
                other => panic!("{other:?}"),
            }
            round_trip(SHOP);
        }

        // §11.19 Format, one alternative at a time.
        #[test]
        fn format_alternatives_round_trip() {
            for q in [
                // G921: no content
                "CREATE PROPERTY GRAPH g",
                // vertex tables only, every properties form
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p)",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p AS q KEY (a, b))",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) NO PROPERTIES)",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) PROPERTIES ALL COLUMNS)",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) PROPERTIES ALL COLUMNS EXCEPT (a, b))",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) PROPERTIES (name, p.age + 1 AS next_age))",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) LABEL Person)",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) DEFAULT LABEL)",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) DEFAULT LABEL PROPERTIES (name))",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) LABEL A NO PROPERTIES LABEL B PROPERTIES (x) DEFAULT LABEL)",
                // edges, with and without key clauses and referenced columns
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id)) EDGE TABLES \
                    (k KEY (id) SOURCE KEY (src) REFERENCES p (id) DESTINATION KEY (dst) REFERENCES p (id))",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id)) EDGE TABLES \
                    (k SOURCE p DESTINATION p LABEL Knows PROPERTIES (since))",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id)) EDGE TABLES \
                    (k SOURCE p (id) DESTINATION KEY (dst) REFERENCES p)",
                // quoted names stay case-sensitive
                r#"CREATE PROPERTY GRAPH "G" VERTEX TABLES ("P" AS "Q" KEY ("Id") LABEL "L" PROPERTIES ("x" AS "Y"))"#,
                // a subquery element table
                "CREATE PROPERTY GRAPH g VERTEX TABLES ((SELECT VALUE x FROM t AS x WHERE x.a > 1) AS v KEY (a))",
            ] {
                round_trip(q);
            }
        }

        // `NODE` and `RELATIONSHIP` mean `VERTEX` and `EDGE`, and `ARE` is noise.
        #[test]
        fn synonyms_and_are() {
            let canonical = shape(
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) PROPERTIES ALL COLUMNS) \
                 EDGE TABLES (k KEY (id) SOURCE p DESTINATION p)",
            );
            for q in [
                "CREATE PROPERTY GRAPH g NODE TABLES (p KEY (id) PROPERTIES ARE ALL COLUMNS) \
                 RELATIONSHIP TABLES (k KEY (id) SOURCE p DESTINATION p)",
                "create property graph g vertex tables (p key (id) properties are all columns) \
                 edge tables (k key (id) source p destination p)",
            ] {
                assert_eq!(shape(q), canonical, "{q}");
            }
        }

        #[test]
        fn empty_graph() {
            let c = create("CREATE PROPERTY GRAPH g");
            assert!(c.vertex_tables.is_empty() && c.edge_tables.is_empty());
        }

        // §11.27. The behavior is optional in the grammar so that lowering can ask for it.
        #[test]
        fn drop_property_graph() {
            assert_eq!(
                drop_graph("DROP PROPERTY GRAPH g RESTRICT").behavior,
                Some(ast::DropBehavior::Restrict)
            );
            assert_eq!(
                drop_graph("drop property graph g cascade").behavior,
                Some(ast::DropBehavior::Cascade)
            );
            assert_eq!(drop_graph("DROP PROPERTY GRAPH g").behavior, None);
            // the graph name may be one of the words
            assert_eq!(
                drop_graph("DROP PROPERTY GRAPH restrict RESTRICT")
                    .name
                    .value,
                "restrict"
            );
            assert_eq!(drop_graph("DROP PROPERTY GRAPH cascade").behavior, None);
            for q in [
                "DROP PROPERTY GRAPH g RESTRICT",
                "DROP PROPERTY GRAPH g CASCADE",
                "DROP PROPERTY GRAPH g",
                r#"DROP PROPERTY GRAPH "Restrict" RESTRICT"#,
            ] {
                round_trip(q);
            }
        }

        #[test]
        fn drop_table() {
            for (q, name, if_exists, behavior) in [
                ("DROP TABLE t", "t", false, None),
                (
                    "drop table t restrict",
                    "t",
                    false,
                    Some(ast::DropBehavior::Restrict),
                ),
                (
                    "DROP TABLE t CASCADE",
                    "t",
                    false,
                    Some(ast::DropBehavior::Cascade),
                ),
                ("DROP TABLE restrict", "restrict", false, None),
                (
                    "DROP TABLE drop RESTRICT",
                    "drop",
                    false,
                    Some(ast::DropBehavior::Restrict),
                ),
                (r#"DROP TABLE "My t""#, "My t", false, None),
                ("DROP TABLE IF EXISTS t", "t", true, None),
                (
                    "drop table if exists t restrict",
                    "t",
                    true,
                    Some(ast::DropBehavior::Restrict),
                ),
                // Words of the statement that name a table
                ("DROP TABLE if", "if", false, None),
                ("DROP TABLE exists", "exists", false, None),
                (
                    "DROP TABLE if RESTRICT",
                    "if",
                    false,
                    Some(ast::DropBehavior::Restrict),
                ),
                ("DROP TABLE IF EXISTS if", "if", true, None),
                ("DROP TABLE IF EXISTS restrict", "restrict", true, None),
            ] {
                let ast::Statement::Ddl(ast::DdlOp::DropTable(drop)) = parse!(q).node else {
                    panic!("{q}");
                };
                assert_eq!(
                    (
                        drop.table_name.value.as_str(),
                        drop.if_exists,
                        drop.behavior
                    ),
                    (name, if_exists, behavior)
                );
                round_trip(q);
            }
            for q in [
                "DROP TABLE",
                "DROP TABLE IF EXISTS",
                "DROP TABLE IF t",
                "DROP TABLE IF NOT EXISTS t",
                "DROP TABLE t IF EXISTS",
                r#"DROP TABLE "IF" EXISTS t"#,
                "DROP TABLE t, u",
                "DROP TABLE s.t",
                "DROP TABLE t RESTRICT CASCADE",
                "DROP t",
            ] {
                assert!(parse_partiql(q).is_err(), "{q}");
            }
            let script = "DROP TABLE t; SELECT if, exists FROM drop; DROP TABLE IF EXISTS u";
            let parsed = super::super::parse_partiql_statements(script);
            assert_eq!(parsed.expect("a script").statements.len(), 3);
        }

        // The eight words are not reserved: outside the two statements they are names.
        #[test]
        fn words_stay_names_outside_the_ddl() {
            for q in [
                "SELECT t.key, t.source, t.default, t.drop, t.references, t.restrict, t.cascade, t.are FROM t",
                "SELECT x AS key FROM t AS source",
                "SELECT key, source, default, drop FROM t",
                "SELECT x AS key FROM drop AS references",
                "INSERT INTO source SELECT x AS key FROM t",
                "CREATE TABLE key",
                "CREATE TABLE source AS (SELECT t.key FROM t)",
                "SELECT * FROM t WHERE v IS SOURCE OF e",
                "SELECT * FROM t WHERE v IS NOT SOURCE OF e",
                "SELECT drop FROM t",
            ] {
                parse!(q);
                round_trip(q);
            }
            // `DROP` is not a statement on its own
            assert!(parse_partiql("DROP t").is_err());
        }

        // Inside the DDL, the words are names in name positions and in expressions.
        #[test]
        fn words_as_names_inside_the_ddl() {
            let c = create(
                "CREATE PROPERTY GRAPH g VERTEX TABLES ( \
                   key KEY (key) LABEL source PROPERTIES (key.key AS k, key.source, key.default AS drop), \
                   references AS default KEY (id) LABEL default \
                 ) EDGE TABLES ( \
                   source AS restrict KEY (source) \
                     SOURCE KEY (source) REFERENCES key (key) \
                     DESTINATION key (key) \
                     DEFAULT LABEL PROPERTIES ARE ALL COLUMNS EXCEPT (are, cascade) \
                 )",
            );
            // a label name that is a non-reserved keyword is a name, and the words after it
            // are in keyword positions
            for q in [
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) LABEL destination DEFAULT LABEL)",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) LABEL label DEFAULT LABEL)",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) LABEL properties PROPERTIES ARE ALL COLUMNS)",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) DEFAULT LABEL PROPERTIES ARE ALL COLUMNS LABEL source)",
            ] {
                round_trip(q);
            }
            let key = &c.vertex_tables[0].node;
            assert!(matches!(&key.source, ast::ElementTableSource::Table(t) if t.value == "key"));
            assert_eq!(names(key.key.as_ref().unwrap()), ["key"]);
            match &key.labels {
                Some(ast::ElementLabels::Labels(labels)) => {
                    assert_eq!(labels[0].label.as_ref().unwrap().value, "source");
                    match &labels[0].properties {
                        Some(ast::ElementProperties::List(props)) => {
                            assert_eq!(props.len(), 3);
                            assert_eq!(props[2].name.as_ref().unwrap().value, "drop");
                        }
                        other => panic!("{other:?}"),
                    }
                }
                other => panic!("{other:?}"),
            }
            let references = &c.vertex_tables[1].node;
            assert!(
                matches!(&references.source, ast::ElementTableSource::Table(t) if t.value == "references")
            );
            assert_eq!(references.alias.as_ref().unwrap().value, "default");

            let source = &c.edge_tables[0].node;
            assert!(
                matches!(&source.source, ast::ElementTableSource::Table(t) if t.value == "source")
            );
            assert_eq!(source.alias.as_ref().unwrap().value, "restrict");
            let ends = source.ends.as_ref().unwrap();
            assert_eq!(names(ends.source.key.as_ref().unwrap()), ["source"]);
            assert_eq!(ends.source.alias.value, "key");
            // `DESTINATION key (key)`: a vertex alias `key` with referenced columns, no KEY clause
            assert_eq!(ends.destination.key, None);
            assert_eq!(ends.destination.alias.value, "key");
            assert_eq!(names(ends.destination.columns.as_ref().unwrap()), ["key"]);
        }

        // A quoted word is always a name.
        #[test]
        fn quoted_words_are_names() {
            let c = create(
                r#"CREATE PROPERTY GRAPH g VERTEX TABLES ("key" KEY ("key") LABEL "default")"#,
            );
            let t = &c.vertex_tables[0].node;
            assert!(matches!(&t.source, ast::ElementTableSource::Table(n) if n.value == "key"));
            assert!(
                parse_partiql(r#"CREATE PROPERTY GRAPH g VERTEX TABLES (p "KEY" (id))"#).is_err()
            );
            assert!(parse_partiql(r#"DROP PROPERTY GRAPH g "RESTRICT""#).is_err());
        }

        // The DDL mode ends with its statement.
        #[test]
        fn statement_lists() {
            let statements = super::super::parse_partiql_statements(
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id)); \
                 SELECT x AS key FROM source; \
                 DROP PROPERTY GRAPH g RESTRICT; \
                 INSERT INTO source SELECT t.default FROM t",
            )
            .unwrap_or_else(|e| panic!("{e:?}"));
            assert_eq!(statements.statements.len(), 4);
        }

        // A visitor reaches the property expressions and the element subqueries.
        #[test]
        fn visitor_reaches_expressions() {
            use partiql_ast::visit::{Traverse, Visit, Visitor};
            #[derive(Default)]
            struct Refs(Vec<String>);
            impl<'ast> Visitor<'ast> for Refs {
                fn enter_var_ref(&mut self, v: &'ast ast::VarRef) -> Traverse {
                    self.0.push(v.name.value.clone());
                    Traverse::Continue
                }
            }
            let stmt = parse!(
                "CREATE PROPERTY GRAPH g VERTEX TABLES ( \
                   p KEY (id) LABEL L PROPERTIES (a, b + 1 AS c), \
                   (SELECT VALUE x FROM t AS x) AS v KEY (id) PROPERTIES (d) \
                 )"
            );
            let mut refs = Refs::default();
            stmt.visit(&mut refs);
            assert_eq!(refs.0, ["a", "b", "x", "t", "d"]);
        }

        #[test]
        fn syntax_errors() {
            for q in [
                "CREATE PROPERTY GRAPH g VERTEX TABLES ()",
                "CREATE PROPERTY GRAPH g EDGE TABLES (k KEY (id) SOURCE p DESTINATION p)",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY ())",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) SOURCE p)",
                // §11.19 Format: a vertex table has no ends, and an edge table has both
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) SOURCE KEY (a) REFERENCES p (id) DESTINATION KEY (b) REFERENCES p (id))",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) SOURCE p DESTINATION p)",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id)) EDGE TABLES (k KEY (id))",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id)) EDGE TABLES (k KEY (id) SOURCE p)",
                "CREATE PROPERTY GRAPH g VERTEX TABLES ((SELECT * FROM t) KEY (id))",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p PROPERTIES ALL COLUMNS EXCEPT ())",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p PROPERTIES ())",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p LABEL)",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) SOURCE KEY (a) p DESTINATION p)",
                "CREATE PROPERTY GRAPH",
                "DROP PROPERTY GRAPH g RESTRICT CASCADE",
                "DROP PROPERTY GRAPH",
                "DROP GRAPH g",
            ] {
                assert!(parse_partiql(q).is_err(), "{q}");
            }
        }
    }

    mod dml {
        use super::*;

        // `INSERT INTO <name> <query>` lands as `Statement::Dml` with a
        // `DmlOp::Insert`; the target is a `VarRef` and the source is `Expr::Query`.
        #[test]
        fn insert_into_select() {
            let stmt = parse!(r"INSERT INTO foo SELECT m.a FROM mem(5, 2) m");
            match stmt.node {
                ast::Statement::Dml(ast::Dml {
                    op: ast::DmlOp::Insert(insert),
                    ..
                }) => {
                    assert!(matches!(*insert.target, ast::Expr::VarRef(_)));
                    assert!(matches!(*insert.values, ast::Expr::Query(_)));
                }
                other => panic!("expected Dml(Insert), got {other:?}"),
            }
        }

        // The source is the full `Query` rule, so ORDER BY / LIMIT are accepted.
        #[test]
        fn insert_into_select_complex() {
            parse!(
                r"INSERT INTO summary SELECT m.a FROM mem(5, 2) m WHERE m.a > 1 ORDER BY m.a DESC LIMIT 10"
            );
        }

        // A quoted target identifier is accepted (SymbolPrimitive covers it).
        #[test]
        fn insert_into_quoted_target() {
            parse!(r#"INSERT INTO "my table" SELECT m.a FROM mem(2, 1) m"#);
        }

        // VALUES is a keyword-initial query source, so it is a valid INSERT source.
        #[test]
        fn insert_into_values() {
            parse!(r"INSERT INTO foo VALUES (1), (2)");
        }

        // Negative: `INSERT INTO` alone (no target, no source) must fail gracefully.
        #[test]
        fn insert_missing_target_and_source() {
            assert!(parse_partiql(r"INSERT INTO").is_err());
        }

        // Negative: `INTO` is required after `INSERT`.
        #[test]
        fn insert_missing_into() {
            assert!(parse_partiql(r"INSERT foo SELECT 1").is_err());
        }

        // Negative: a target with no source query must fail gracefully.
        #[test]
        fn insert_missing_source() {
            assert!(parse_partiql(r"INSERT INTO foo").is_err());
        }

        fn dml(q: &str) -> ast::Dml {
            match parse!(q).node {
                ast::Statement::Dml(dml) => dml,
                other => panic!("{q}: not DML: {other:?}"),
            }
        }

        fn target(dml: &ast::Dml) -> &ast::FromLet {
            match &dml.from_clause {
                Some(ast::FromClause {
                    source: ast::FromSource::FromLet(target),
                }) => &target.node,
                other => panic!("not a table: {other:?}"),
            }
        }

        fn alias(dml: &ast::Dml) -> Option<&str> {
            target(dml).as_alias.as_ref().map(|a| a.value.as_str())
        }

        #[test]
        fn delete_forms() {
            for (q, name, has_where) in [
                ("DELETE FROM t", None, false),
                ("delete from t WHERE a = 2", None, true),
                ("DELETE FROM t AS x WHERE x.a = 2", Some("x"), true),
                ("DELETE FROM t x", Some("x"), false),
                ("DELETE FROM \"My t\" WHERE a = 2", None, true),
                ("DELETE FROM update", None, false),
                ("DELETE FROM t delete", Some("delete"), false),
            ] {
                let dml = dml(q);
                assert!(matches!(dml.op, ast::DmlOp::Delete(_)), "{q}");
                assert!(matches!(*target(&dml).expr, ast::Expr::VarRef(_)), "{q}");
                assert_eq!(alias(&dml), name, "{q}");
                assert_eq!(dml.where_clause.is_some(), has_where, "{q}");
            }
            // A qualified name parses, as in partiql-lang-kotlin
            let dml = dml(r#"DELETE FROM "CaT1".schema1."TBL_1" WHERE a = 2"#);
            assert!(matches!(*target(&dml).expr, ast::Expr::Path(_)));
        }

        #[test]
        fn update_forms() {
            for (q, name, sets, has_where) in [
                ("UPDATE t SET x = 1", None, 1, false),
                ("update t set x = 1, y = x WHERE a = 2", None, 2, true),
                ("UPDATE t AS a SET x = a.y", Some("a"), 1, false),
                ("UPDATE t a SET x = a.y", Some("a"), 1, false),
                (
                    "UPDATE t SET x.y.z = 1, x['y'].z[0].\"a\".b = 2",
                    None,
                    2,
                    false,
                ),
                ("UPDATE set SET set = set", None, 1, false),
                ("UPDATE t AS set SET x = 1", Some("set"), 1, false),
                (
                    "UPDATE t SET x = (SELECT set FROM update AS set)",
                    None,
                    1,
                    false,
                ),
                // A table name before `(` is not `JSON(`, but the value is
                ("UPDATE json SET x = JSON('1')", None, 1, false),
            ] {
                let dml = dml(q);
                let ast::DmlOp::Set(set) = &dml.op else {
                    panic!("{q}: {:?}", dml.op);
                };
                assert_eq!(set.assignments.len(), sets, "{q}");
                assert_eq!(alias(&dml), name, "{q}");
                assert_eq!(dml.where_clause.is_some(), has_where, "{q}");
            }
        }

        /// The statements partiql-lang-kotlin's parser refuses, and forms of SQL it does not have.
        #[test]
        fn bad_deletes_and_updates() {
            for q in [
                "UPDATE SET x = 1 WHERE a = 2",
                "UPDATE t SET x = 1 WHERE",
                "UPDATE t WHERE a = 2",
                "UPDATE t SET",
                "UPDATE t SET x",
                "UPDATE t SET x = 1,",
                "UPDATE t SET x[1 + 2] = 0",
                "UPDATE t SET x['a' || 'b'] = 0",
                "UPDATE t SET x[-1] = 0",
                "UPDATE t SET x[*] = 0",
                "UPDATE t SET x.* = 0",
                "UPDATE t SET 1 = 0",
                "UPDATE t SET 'a' = 0",
                "UPDATE t SET {'a': 1}.a = 0",
                "UPDATE t SET (x, y) = (1, 2)",
                "UPDATE t, u SET x = 1",
                "UPDATE t SET x = 1 RETURNING x",
                "DELETE t",
                "DELETE FROM",
                "DELETE FROM WHERE a = 2",
                "DELETE FROM t WHERE",
                "DELETE FROM t, u",
                "DELETE FROM t WHERE a = 1 RETURNING a",
            ] {
                assert!(parse_partiql(q).is_err(), "{q}");
            }
        }

        /// `DELETE`, `UPDATE` and `SET` are keywords only in the two statements.
        #[test]
        fn delete_update_and_set_stay_names() {
            for q in [
                "SELECT delete, update, set FROM delete AS update, set",
                "INSERT INTO update SELECT set FROM delete",
                "CREATE TABLE set",
                "delete",
                "update.set",
                "UPDATE t SET delete = update, update = delete WHERE set = 1",
            ] {
                assert!(parse_partiql(q).is_ok(), "{q}");
            }
            let script = "UPDATE t SET a = 1; DELETE FROM t; UPDATE set SET set = 1; set";
            let parsed = super::super::parse_partiql_statements(script);
            assert_eq!(parsed.expect("a script").statements.len(), 4);
        }

        // `INSERT`/`INTO` are reserved keywords, so they can no longer be used as
        // bare identifiers. This documents the intended reservation.
        #[test]
        fn insert_into_are_reserved_keywords() {
            assert!(parse_partiql(r"SELECT insert FROM t").is_err());
            assert!(parse_partiql(r"SELECT into FROM t").is_err());
        }
    }

    mod statement_list {
        use super::*;

        fn statements(s: &str) -> usize {
            super::super::parse_partiql_statements(s)
                .unwrap_or_else(|e| panic!("{e:?}"))
                .statements
                .len()
        }

        #[test]
        fn multiple_statements() {
            assert_eq!(statements("CREATE TABLE a; SELECT b FROM a"), 2);
        }

        #[test]
        fn trailing_semicolon_is_optional() {
            assert_eq!(statements("CREATE TABLE a; SELECT b FROM a;"), 2);
            assert_eq!(statements("CREATE TABLE a"), 1);
            assert_eq!(statements("CREATE TABLE a;"), 1);
        }

        #[test]
        fn empty_and_comment_only_yield_no_statements() {
            assert_eq!(statements(""), 0);
            assert_eq!(statements("   \n  "), 0);
            assert_eq!(statements("-- just a comment\n"), 0);
        }

        #[test]
        fn comments_between_statements_are_skipped() {
            assert_eq!(statements("CREATE TABLE a; -- make a\nSELECT b FROM a"), 2);
        }

        // The single-statement `parse` entry still rejects `;`-separated input,
        // so callers opt into multi-statement explicitly via `parse_statements`.
        #[test]
        fn single_statement_parse_still_rejects_multi() {
            assert!(parse_partiql("CREATE TABLE a; SELECT b FROM a").is_err());
        }

        // A malformed statement anywhere in the list fails the whole parse.
        #[test]
        fn malformed_statement_in_list_errors() {
            assert!(super::super::parse_partiql_statements("CREATE TABLE a; SELECT FROM").is_err());
        }

        // Empty statements are rejected (no `;;`, leading `;`, or lone `;`),
        // unlike the prior string splitter which silently dropped empty chunks.
        #[test]
        fn empty_statements_are_rejected() {
            assert!(
                super::super::parse_partiql_statements("CREATE TABLE a;; SELECT b FROM a").is_err()
            );
            assert!(super::super::parse_partiql_statements("; CREATE TABLE a").is_err());
            assert!(super::super::parse_partiql_statements(";").is_err());
        }
    }

    // `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` (SQL:2023 §6.28, §6.35 and §8.23), ported from
    // PLK's `PartiQLParserJsonQueryOperatorTests`, and the words staying names.
    mod json_query_operators {
        use super::*;

        /// The query operator parsed from `q`.
        fn json_op(q: &str) -> ast::JsonExpr {
            match parse_expr(q) {
                ast::Expr::Json(j) => j.node,
                other => panic!("{q}: not a JSON operator: {other:?}"),
            }
        }

        fn json_value(q: &str) -> ast::JsonValue {
            match json_op(q) {
                ast::JsonExpr::Value(v) => v,
                other => panic!("{q}: {other:?}"),
            }
        }

        fn json_query(q: &str) -> ast::JsonQuery {
            match json_op(q) {
                ast::JsonExpr::Query(v) => v,
                other => panic!("{q}: {other:?}"),
            }
        }

        fn json_exists(q: &str) -> ast::JsonExists {
            match json_op(q) {
                ast::JsonExpr::Exists(v) => v,
                other => panic!("{q}: {other:?}"),
            }
        }

        fn is_var(e: &ast::Expr, name: &str) -> bool {
            matches!(e, ast::Expr::VarRef(v) if v.node.name.value == name)
        }

        fn is_int(e: &ast::Expr, n: i64) -> bool {
            matches!(e, ast::Expr::Lit(l) if l.node == ast::Lit::Int64Lit(n))
        }

        #[test]
        fn json_value_forms() {
            let v = json_value("JSON_VALUE(p, 'lax $.a')");
            assert!(is_var(&v.common.input, "p"));
            assert_eq!(v.common.path, "lax $.a");
            assert!(!v.common.input_format_json && v.common.passing.is_empty());
            assert!(v.returning.is_none() && v.on_empty.is_none() && v.on_error.is_none());

            let v = json_value(
                "json_value(p FORMAT JSON, 'lax $.a[$i]' PASSING 1 AS i RETURNING INT DEFAULT 0 ON EMPTY NULL ON ERROR)",
            );
            assert!(v.common.input_format_json);
            assert_eq!(v.common.path, "lax $.a[$i]");
            let [arg] = v.common.passing.as_slice() else {
                panic!("{v:?}");
            };
            assert!(is_int(&arg.value, 1) && !arg.format_json && arg.name.value == "i");
            assert!(v.returning.is_some());
            assert!(
                matches!(&v.on_empty, Some(ast::JsonValueBehavior::Default(e)) if is_int(e, 0))
            );
            assert_eq!(v.on_error, Some(ast::JsonValueBehavior::Null));
        }

        #[test]
        fn json_query_with_every_clause() {
            let q = json_query(
                "JSON_QUERY(p, 'lax $.a' PASSING p FORMAT JSON AS \"Q\" RETURNING STRING FORMAT JSON \
                 OMIT QUOTES ON SCALAR STRING EMPTY ARRAY ON EMPTY EMPTY OBJECT ON ERROR)",
            );
            let [arg] = q.common.passing.as_slice() else {
                panic!("{q:?}");
            };
            assert!(arg.format_json && arg.name.value == "Q");
            assert_eq!(arg.name.case, ast::CaseSensitivity::CaseSensitive);
            assert!(q.returning.is_some() && q.returning_format_json);
            assert_eq!(q.wrapper, None);
            assert_eq!(q.quotes, Some(ast::JsonQuotes::Omit));
            assert_eq!(q.on_empty, Some(ast::JsonQueryBehavior::EmptyArray));
            assert_eq!(q.on_error, Some(ast::JsonQueryBehavior::EmptyObject));
        }

        #[test]
        fn json_query_wrappers() {
            use ast::JsonWrapper as W;
            for (clause, wrapper) in [
                ("WITHOUT WRAPPER", W::Without),
                ("WITHOUT ARRAY WRAPPER", W::Without),
                ("WITH WRAPPER", W::Unconditional),
                ("WITH ARRAY WRAPPER", W::Unconditional),
                ("WITH UNCONDITIONAL ARRAY WRAPPER", W::Unconditional),
                ("WITH UNCONDITIONAL WRAPPER", W::Unconditional),
                ("WITH CONDITIONAL WRAPPER", W::Conditional),
                ("with conditional array wrapper", W::Conditional),
            ] {
                let q = json_query(&format!("JSON_QUERY(p, 'lax $' {clause})"));
                assert_eq!(q.wrapper, Some(wrapper), "{clause}");
            }
            let q = json_query("JSON_QUERY(p, 'lax $' WITHOUT WRAPPER KEEP QUOTES)");
            assert_eq!(q.quotes, Some(ast::JsonQuotes::Keep));
        }

        #[test]
        fn json_exists_forms() {
            use ast::JsonExistsBehavior as B;
            assert_eq!(json_exists("JSON_EXISTS(p, 'lax $.a')").on_error, None);
            for (clause, behavior) in [
                ("TRUE", B::True),
                ("FALSE", B::False),
                ("UNKNOWN", B::Unknown),
                ("ERROR", B::Error),
            ] {
                let e = json_exists(&format!("JSON_EXISTS(p, 'lax $' {clause} ON ERROR)"));
                assert_eq!(e.on_error, Some(behavior), "{clause}");
            }
        }

        // The path literal's escapes are decoded, as for any string literal.
        #[test]
        fn the_path_is_unescaped() {
            let e = json_exists(r#"JSON_EXISTS(p, 'lax $.a ? (@ == "it''s")' UNKNOWN ON ERROR)"#);
            assert_eq!(e.common.path, r#"lax $.a ? (@ == "it's")"#);
        }

        // The operator spans its name to its `)`.
        #[test]
        fn location() {
            let q = "JSON_VALUE(p, 'lax $' NULL ON ERROR)";
            let parsed = parse_partiql(q).unwrap();
            let ast::Statement::Query(top) = &parsed.statements[0].node else {
                panic!("{q}");
            };
            let ast::QuerySet::Expr(e) = &top.query.node.set.node else {
                panic!("{q}");
            };
            let ast::Expr::Json(j) = e.as_ref() else {
                panic!("{q}: {e:?}");
            };
            let loc = parsed.locations.get(&j.id).expect("a location");
            assert_eq!((loc.start.0.to_usize(), loc.end.0.to_usize()), (0, q.len()));
        }

        // The words after the path stay names where an expression or a name goes.
        #[test]
        fn clause_words_in_expressions() {
            let v = json_value(
                "JSON_VALUE(error, 'lax $' PASSING passing AS returning, empty || error AS default \
                 DEFAULT error ON EMPTY DEFAULT unknown ON ERROR)",
            );
            assert!(is_var(&v.common.input, "error"));
            assert!(is_var(&v.common.passing[0].value, "passing"));
            assert_eq!(v.common.passing[0].name.value, "returning");
            assert_eq!(v.common.passing[1].name.value, "default");
            assert!(
                matches!(&v.on_empty, Some(ast::JsonValueBehavior::Default(e)) if is_var(e, "error"))
            );
            assert!(
                matches!(&v.on_error, Some(ast::JsonValueBehavior::Default(e)) if is_var(e, "unknown"))
            );
            let v = json_value(
                "JSON_VALUE(p, 'lax $' DEFAULT x || 'y' ON EMPTY DEFAULT NULL ON ERROR)",
            );
            assert!(
                matches!(&v.on_empty, Some(ast::JsonValueBehavior::Default(e)) if matches!(**e, ast::Expr::BinOp(_)))
            );
            assert!(
                matches!(&v.on_error, Some(ast::JsonValueBehavior::Default(e)) if matches!(**e, ast::Expr::Lit(_)))
            );
            let v = json_value(
                "JSON_VALUE(p, 'lax $' PASSING a > returning AS v, b > default AS w, c >= error AS x)",
            );
            assert_eq!(v.common.passing.len(), 3);
            assert!(matches!(&*v.common.passing[0].value, ast::Expr::BinOp(_)));
            assert!(matches!(&*v.common.passing[1].value, ast::Expr::BinOp(_)));
            // A comma inside a constructor is not the operator's.
            for q in [
                "JSON_VALUE([1, 2], 'lax $[0]')",
                "JSON_QUERY({'a': 1, 'b': 2}, 'lax $.a')",
                "JSON_EXISTS(<<1, 2>>, 'lax $')",
                "JSON_EXISTS(f(1, 2), 'lax $')",
                "JSON_VALUE(p, 'lax $' PASSING [1, 2] AS v, {'a': 1, 'b': [3, 4]} AS w, <<5, 6>> AS x)",
                "JSON_VALUE(p, 'lax $' RETURNING DECIMAL(5, 2) DEFAULT [1, 2] ON EMPTY)",
                // `>>` closing a nested MAP type opened no `<<`.
                "JSON_VALUE(<<p>>, 'lax $' RETURNING MAP<STRING, MAP<STRING, INT>> NULL ON EMPTY)",
                "JSON_EXISTS(<<CAST(x AS MAP<INT, MAP<INT, INT>>), 2>>, 'lax $')",
                "JSON_EXISTS(<<CAST(x AS MAP<INT, MAP<INT, INT>>), 'a'>>, 'lax $')",
                "JSON_VALUE(<<x IS MAP<INT, MAP<INT, INT>>, 1>>, 'lax $')",
                "JSON_VALUE(<<CAST(m AS MAP<INT, INT>), 1>>, 'lax $')",
                // A map type's comma outside any bracket is not the operator's either.
                "JSON_VALUE(x IS MAP<INT, INT>, 'lax $')",
                "JSON_EXISTS(x IS MAP<INT, MAP<INT, INT>>, 'lax $')",
                "JSON_QUERY(x IS NOT MAP<INT, INT>, 'lax $' WITH WRAPPER)",
            ] {
                let common = match json_op(q) {
                    ast::JsonExpr::Value(v) => v.common,
                    ast::JsonExpr::Query(v) => v.common,
                    ast::JsonExpr::Exists(v) => v.common,
                    other => panic!("{q}: {other:?}"),
                };
                assert!(common.path.starts_with("lax $"), "{q}: {}", common.path);
                // The input is the whole first argument, not a part cut at its comma
                let input = &q[q.find('(').unwrap() + 1..q.find(", 'lax $").unwrap()];
                assert_eq!(*common.input, parse_expr(input), "{q}");
            }
            // The `>` that closes a map type closes it: a later comma counts, so this is a call.
            for q in [
                "JSON_VALUE(x IS MAP<INT, INT>, b, 'x')",
                "JSON_VALUE(x IS MAP<INT, MAP<INT, INT>>, b, 'x')",
            ] {
                assert!(matches!(parse_expr(q), ast::Expr::Call(_)), "{q}");
            }
            // `CASE ... END` ends an operand, so `FORMAT JSON` may follow it.
            let q = json_query("JSON_QUERY(CASE WHEN b THEN x ELSE y END FORMAT JSON, 'lax $')");
            assert!(q.common.input_format_json);
            let v = json_value(
                "JSON_VALUE(p, 'lax $' PASSING CASE WHEN b THEN x END FORMAT JSON AS v)",
            );
            assert!(v.common.passing[0].format_json);
            let q = json_query("JSON_QUERY(format, 'lax $' PASSING omit AS quotes)");
            assert!(is_var(&q.common.input, "format"));
            assert!(is_var(&q.common.passing[0].value, "omit"));
        }

        // The `RETURNING` type is any cast target.
        #[test]
        fn returning_types() {
            for ty in [
                "INT",
                "DECIMAL(5, 2)",
                "VARCHAR(10)",
                "CHAR VARYING(3)",
                "DOUBLE PRECISION",
                "TIME(3)",
                "TIME WITH TIME ZONE",
                "TIMESTAMP WITH TIME ZONE",
                "TIMESTAMP(6) WITHOUT TIME ZONE",
                "DATE",
                "STRING",
                "JSON",
                "CLOB(5)",
                "INTERVAL DAY",
                "BAG",
            ] {
                let v = json_value(&format!(
                    "JSON_VALUE(p, 'lax $' RETURNING {ty} NULL ON EMPTY)"
                ));
                assert!(v.returning.is_some(), "{ty}");
                assert_eq!(v.on_empty, Some(ast::JsonValueBehavior::Null), "{ty}");
            }
            let q = json_query("JSON_QUERY(p, 'lax $' RETURNING VARCHAR(10) KEEP QUOTES)");
            assert!(q.returning.is_some() && !q.returning_format_json);
            let q = json_query(
                "JSON_QUERY(p, 'lax $' RETURNING TIMESTAMP WITH TIME ZONE WITH WRAPPER)",
            );
            assert_eq!(q.wrapper, Some(ast::JsonWrapper::Unconditional));
        }

        // PLK's printsBackToTheSameAst.
        #[test]
        fn round_trip() {
            for q in [
                r#"JSON_VALUE(p, 'lax $.a' PASSING 1 AS i, 'x' FORMAT JSON AS "S" RETURNING DECIMAL(5, 2) DEFAULT 1.5 ON EMPTY ERROR ON ERROR)"#,
                "JSON_QUERY(p, 'strict $.a' WITH CONDITIONAL ARRAY WRAPPER NULL ON EMPTY EMPTY ARRAY ON ERROR)",
                "JSON_QUERY(p, 'lax $.a' RETURNING VARCHAR(10) KEEP QUOTES)",
                r#"JSON_EXISTS(p, 'lax $.a ? (@ == "it''s")' UNKNOWN ON ERROR)"#,
                "JSON_VALUE(p, 'lax $' NULL ON EMPTY DEFAULT -1 ON ERROR)",
                "JSON_VALUE(p, 'lax $' ERROR ON EMPTY NULL ON ERROR)",
                "JSON_VALUE(p, 'lax $' DEFAULT x || 'y' ON EMPTY DEFAULT NULL ON ERROR)",
                "JSON_QUERY(p, 'lax $' WITHOUT WRAPPER OMIT QUOTES ON SCALAR STRING ERROR ON EMPTY EMPTY OBJECT ON ERROR)",
                "JSON_QUERY(p, 'lax $' WITH UNCONDITIONAL ARRAY WRAPPER EMPTY OBJECT ON EMPTY NULL ON ERROR)",
                "JSON_QUERY(p, 'lax $' PASSING x AS a, y FORMAT JSON AS b RETURNING CLOB(5) EMPTY ARRAY ON EMPTY ERROR ON ERROR)",
                "JSON_QUERY(p FORMAT JSON, 'lax $' RETURNING STRING FORMAT JSON)",
                "JSON_VALUE(p, 'lax $' RETURNING TIMESTAMP WITH TIME ZONE)",
                "JSON_VALUE(p, 'lax $' RETURNING CHAR VARYING(3))",
                "JSON_EXISTS(p, 'lax $' TRUE ON ERROR)",
                "JSON_EXISTS(p, 'lax $' FALSE ON ERROR)",
                "JSON_EXISTS(p, 'lax $' ERROR ON ERROR)",
                "JSON_EXISTS(p, 'lax $' PASSING 1 AS a)",
                "JSON_EXISTS(JSON_QUERY(p, 'lax $.a'), 'lax $.b' PASSING JSON_VALUE(q, 'lax $') AS v)",
                "json_value(p, x)",
                r#""json_value"(p, 'lax $')"#,
                "JSON_EXISTS(p, 'lax $', 1)",
            ] {
                assert_round_trip(q);
            }
        }

        // A call that hand-built code gives an unquoted operator name and a literal second
        // argument prints the name quoted, so it reads back as the call.
        #[test]
        fn a_shadowed_call_prints_quoted() {
            use partiql_common::pretty::ToPretty;
            let mut expr = parse_expr(r#""JSON_EXISTS"(p, 'lax $')"#);
            let ast::Expr::Call(c) = &mut expr else {
                panic!("{expr:?}");
            };
            c.node.func_name.case = ast::CaseSensitivity::CaseInsensitive;
            let printed = expr.to_pretty_string(80).unwrap();
            assert_eq!(printed, r#""json_exists"(p, 'lax $')"#);
            assert!(matches!(parse_expr(&printed), ast::Expr::Call(_)));
            // With a third argument the call can't read as the operator, so the name stays unquoted.
            let printed = parse_expr("JSON_EXISTS(p, 'lax $', 1)")
                .to_pretty_string(80)
                .unwrap();
            assert_eq!(printed, "JSON_EXISTS(p, 'lax $', 1)");
        }

        // PLK's theNewWordsAreStillNames, with every word.
        #[test]
        fn the_words_are_still_names() {
            for name in [
                "json_value",
                "json_query",
                "json_exists",
                "passing",
                "returning",
                "wrapper",
                "conditional",
                "unconditional",
                "omit",
                "quotes",
                "scalar",
                "empty",
                "error",
                "object",
                "array",
                "unknown",
                "default",
            ] {
                assert!(is_var(&parse_expr(name), name), "{name}");
            }
            for q in [
                "SELECT t.error, t.empty AS object FROM t AS passing",
                "SELECT 1 AS returning, 2 AS wrapper, 3 AS quotes FROM t AS omit",
                "SELECT json_value.a FROM json_value",
                "INSERT INTO json_value (SELECT * FROM t)",
                "WITH json_query (a) AS (SELECT a FROM t) SELECT * FROM json_query",
                "SELECT x FROM t WHERE x.error IS NULL",
                "SELECT * FROM a JOIN b ON empty",
                "SELECT * FROM a JOIN b ON error",
            ] {
                parse!(q);
            }
        }

        // PLK's anotherShapeIsAnOrdinaryCall.
        #[test]
        fn another_shape_is_an_ordinary_call() {
            for q in [
                "JSON_VALUE(p, x)",
                "JSON_VALUE(p)",
                "JSON_QUERY()",
                "JSON_EXISTS(p, 'lax $', 1)",
                "JSON_EXISTS(p, 1, 'lax $')",
                "JSON_VALUE(a, b, 'x')",
                "JSON_EXISTS(p, 'a', 'b')",
                "JSON_VALUE(p, 'lax ' || '$.a')",
                "json_exists('{}', CAST('lax $' AS STRING))",
                r#""json_value"(p, 'lax $')"#,
                "JSON_QUERY(SELECT a FROM t)",
            ] {
                assert!(matches!(parse_expr(q), ast::Expr::Call(_)), "{q}");
            }
        }

        // PLK's malformedOperatorsAreSyntaxErrors.
        #[test]
        fn malformed_operators_are_syntax_errors() {
            for q in [
                "JSON_VALUE(p, 'lax $' NULL ON ERROR NULL ON EMPTY)",
                "JSON_VALUE(p, 'lax $' EMPTY ARRAY ON EMPTY)",
                "JSON_QUERY(p, 'lax $' WITH WRAPPER OMIT QUOTES)",
                "JSON_QUERY(p, 'lax $' WITH CONDITIONAL WRAPPER KEEP QUOTES)",
                "JSON_QUERY(p, 'lax $' OMIT QUOTES WITH WRAPPER)",
                "JSON_QUERY(p, 'lax $' DEFAULT 1 ON EMPTY)",
                "JSON_EXISTS(p, 'lax $' NULL ON ERROR)",
                "JSON_EXISTS(p, 'lax $' TRUE ON EMPTY)",
                "JSON_VALUE(p, 'lax $' PASSING 1)",
                "JSON_VALUE(p, 'lax $' RETURNING)",
                "JSON_VALUE(p, 'lax $' DEFAULT ON EMPTY)",
                "JSON_VALUE(p, 'lax $' error)",
                "JSON_QUERY(p, 'lax $' WITH WRAPPER WITH WRAPPER)",
                "JSON_QUERY(p, 'lax $' RETURNING STRING FORMAT JSON FORMAT JSON)",
                "JSON_EXISTS(p, 'lax $' PASSING 1 AS a AS b)",
                "JSON_VALUE(p, 'lax $'",
            ] {
                let err = parse_partiql(q).expect_err(q);
                assert!(
                    err.errors.iter().all(|e| matches!(
                        e,
                        ParseError::UnexpectedToken(_)
                            | ParseError::UnexpectedEndOfInput(_)
                            | ParseError::SyntaxError(_)
                    )),
                    "{q}: {:?}",
                    err.errors
                );
            }
        }

        // The quotes clause after a WITH wrapper is located at the quotes clause.
        #[test]
        fn quotes_after_a_with_wrapper_is_located() {
            let q = "JSON_QUERY(p, 'lax $' WITH WRAPPER OMIT QUOTES)";
            let err = parse_partiql(q).expect_err(q);
            let at = q.find("OMIT").unwrap();
            assert!(
                matches!(err.errors.as_slice(), [ParseError::UnexpectedToken(t)]
                    if t.location.start.0.to_usize() == at),
                "{:?}",
                err.errors
            );
        }

        // Nested operators join at each level, and inside special forms.
        #[test]
        fn nesting() {
            let v = json_value(
                "JSON_VALUE(JSON_QUERY(p, 'lax $.a' WITH WRAPPER), 'lax $[0]' \
                 PASSING JSON_EXISTS(q, 'lax $' TRUE ON ERROR) AS b RETURNING BOOLEAN NULL ON EMPTY)",
            );
            assert!(matches!(&*v.common.input, ast::Expr::Json(_)));
            assert!(matches!(&*v.common.passing[0].value, ast::Expr::Json(_)));
            for q in [
                "CAST(JSON_VALUE(p, 'lax $' RETURNING INT) AS STRING)",
                "SUBSTRING(JSON_QUERY(p, 'lax $' OMIT QUOTES) FROM 1)",
                "SELECT JSON_VALUE(t.doc, 'lax $.a' DEFAULT 'none' ON EMPTY) AS a FROM t WHERE JSON_EXISTS(t.doc, 'lax $.a')",
                "JSON(JSON_QUERY(p, 'lax $') WITH UNIQUE KEYS)",
                "JSON_QUERY(JSON(p WITH UNIQUE), 'lax $')",
                "JSON_VALUE((SELECT VALUE x FROM t), 'lax $')",
                "JSON_VALUE(p, 'lax $' DEFAULT (SELECT VALUE 1 FROM t AS u JOIN v ON error) ON EMPTY)",
            ] {
                let printed = format!("{:?}", parse!(q));
                assert!(printed.contains("Json"), "{q}");
            }
        }
    }

    // `JSON(text [FORMAT JSON] [WITH | WITHOUT UNIQUE [KEYS]])` (SQL:2023 §6.40), ported from
    // PLK's `PartiQLParserJsonParseTests`, and the words staying names.
    mod json {
        use super::*;

        /// The `JSON(...)` operator parsed from `q`.
        fn json_parse(q: &str) -> ast::JsonParse {
            match parse_expr(q) {
                ast::Expr::Json(j) => match j.node {
                    ast::JsonExpr::Parse(p) => p,
                    other => panic!("{q}: {other:?}"),
                },
                other => panic!("{q}: not JSON(...): {other:?}"),
            }
        }

        /// The ordinary call parsed from `q`.
        fn call(q: &str) -> ast::Call {
            match parse_expr(q) {
                ast::Expr::Call(c) => c.node,
                other => panic!("{q}: not a call: {other:?}"),
            }
        }

        fn is_text(e: &ast::Expr, text: &str) -> bool {
            matches!(e, ast::Expr::Lit(l) if matches!(&l.node, ast::Lit::CharStringLit(s) if s == text))
        }

        fn is_var(e: &ast::Expr, name: &str) -> bool {
            matches!(e, ast::Expr::VarRef(v) if v.node.name.value == name)
        }

        #[test]
        fn json_parse_forms() {
            for (q, unique_keys) in [
                ("JSON('{}')", false),
                ("json('{}')", false),
                ("Json('{}')", false),
                ("JSON('{}' FORMAT JSON)", false),
                ("JSON('{}' WITH UNIQUE KEYS)", true),
                ("JSON('{}' WITH UNIQUE)", true),
                ("JSON('{}' WITHOUT UNIQUE KEYS)", false),
                ("JSON('{}' WITHOUT UNIQUE)", false),
                ("JSON('{}' FORMAT JSON WITH UNIQUE KEYS)", true),
                ("JSON('{}' FORMAT JSON WITHOUT UNIQUE KEYS)", false),
                ("json('{}' format json with unique keys)", true),
                (
                    "JSON /* a comment */ ('{}' WITH /* another */ UNIQUE)",
                    true,
                ),
            ] {
                let p = json_parse(q);
                assert!(is_text(&p.input, "{}"), "{q}: {p:?}");
                assert_eq!(p.unique_keys, unique_keys, "{q}");
            }
        }

        // The operator spans `JSON` to its `)`.
        #[test]
        fn json_parse_location() {
            let q = "JSON('{}' WITH UNIQUE KEYS)";
            let parsed = parse_partiql(q).unwrap();
            let ast::Statement::Query(top) = &parsed.statements[0].node else {
                panic!("{q}");
            };
            let ast::QuerySet::Expr(e) = &top.query.node.set.node else {
                panic!("{q}");
            };
            let ast::Expr::Json(j) = e.as_ref() else {
                panic!("{q}: {e:?}");
            };
            let loc = parsed.locations.get(&j.id).expect("a location");
            assert_eq!((loc.start.0.to_usize(), loc.end.0.to_usize()), (0, q.len()));
        }

        #[test]
        fn a_path_step_directly_after_json() {
            match parse_expr("JSON('{}').customer") {
                ast::Expr::Path(p) => {
                    assert!(matches!(*p.node.root, ast::Expr::Json(_)));
                    assert_eq!(p.node.steps.len(), 1);
                }
                other => panic!("{other:?}"),
            }
        }

        // The operator's input is any expression; the joined words are its only clauses.
        #[test]
        fn hard_inputs() {
            let p = json_parse("JSON(x IS TIME WITH UNIQUE KEYS)");
            assert!(p.unique_keys && matches!(*p.input, ast::Expr::IsType(_)));
            let p = json_parse("JSON(x IS DATE WITHOUT UNIQUE)");
            assert!(!p.unique_keys && matches!(*p.input, ast::Expr::IsType(_)));
            // `WITH TIME ZONE` is the type's, not a uniqueness clause.
            let p = json_parse("JSON(x IS TIME WITH TIME ZONE)");
            assert!(!p.unique_keys && matches!(*p.input, ast::Expr::IsType(_)));
            let p = json_parse("JSON(JSON('1') WITH UNIQUE)");
            assert!(p.unique_keys);
            assert!(matches!(&*p.input, ast::Expr::Json(j)
                if matches!(&j.node, ast::JsonExpr::Parse(i) if !i.unique_keys)));
            let p = json_parse("JSON(JSON('1' WITH UNIQUE))");
            assert!(!p.unique_keys);
            assert!(matches!(&*p.input, ast::Expr::Json(j)
                if matches!(&j.node, ast::JsonExpr::Parse(i) if i.unique_keys)));
            for q in [
                "JSON((x) WITH UNIQUE)",
                "JSON(x || 'a' FORMAT JSON WITH UNIQUE KEYS)",
                "JSON(f(x, JSON(y WITH UNIQUE)) WITH UNIQUE)",
                "JSON((SELECT VALUE x FROM t) WITH UNIQUE)",
                "JSON([1, 2] WITH UNIQUE)",
            ] {
                assert!(json_parse(q).unique_keys, "{q}");
            }
        }

        // The preprocessor rewrites these forms before the words are joined.
        #[test]
        fn inside_special_forms() {
            for q in [
                "CAST(JSON('{}' WITH UNIQUE KEYS) AS STRING)",
                "SUBSTRING(JSON('\"ab\"' WITHOUT UNIQUE) FROM 1)",
                "SUBSTRING(JSON('\"ab\"') FROM 1 FOR JSON('1' WITH UNIQUE))",
                "TRIM(LEADING 'a' FROM JSON('{}' FORMAT JSON))",
                "TRIM(JSON('{}' WITH UNIQUE))",
                "POSITION(JSON('1') IN JSON('2' WITH UNIQUE))",
                "EXTRACT(YEAR FROM JSON('1' WITH UNIQUE KEYS))",
                "OVERLAY(JSON('1' WITH UNIQUE) PLACING 'x' FROM 1)",
                "SELECT COUNT(DISTINCT JSON(t.a WITH UNIQUE)) FROM t",
                "SELECT JSON(t.a FORMAT JSON) AS j FROM t WHERE JSON(t.b WITH UNIQUE) IS NOT NULL",
            ] {
                let printed = format!("{:?}", parse!(q));
                assert!(printed.contains("JsonParse"), "{q}");
                if q.contains(" WITH UNIQUE") {
                    assert!(printed.contains("unique_keys: true"), "{q}");
                }
            }
        }

        // Any other shape is an ordinary call of a function named `json`, as in PLK.
        #[test]
        fn another_shape_is_an_ordinary_call() {
            for (q, args) in [
                ("JSON()", 0),
                ("JSON('{}', '{}')", 2),
                ("json(a, b, c)", 3),
                ("json(a, b: 1)", 2),
                ("JSON(*)", 1),
                ("JSON(SELECT a FROM t)", 1),
                (r#""json"('{}')"#, 1),
                (r#""JSON"('{}' || 'x')"#, 1),
            ] {
                let c = call(q);
                assert!(c.func_name.value.eq_ignore_ascii_case("json"), "{q}");
                assert_eq!(c.args.len(), args, "{q}");
            }
            assert_eq!(
                call(r#""json"('{}')"#).func_name.case,
                ast::CaseSensitivity::CaseSensitive
            );
            assert_eq!(call("Json()").func_name.value, "Json");
        }

        #[test]
        fn malformed_json_parse_is_a_syntax_error() {
            for q in [
                "JSON('{}' FORMAT)",
                "JSON('{}' WITH KEYS)",
                "JSON('{}' UNIQUE KEYS)",
                "JSON('{}' FORMAT JSON FORMAT JSON)",
                "JSON('{}' WITH UNIQUE KEYS FORMAT JSON)",
                "JSON('{}' WITH UNIQUE KEYS KEYS)",
                "JSON('{}' WITH UNIQUE WITH UNIQUE)",
                "JSON('{}', '{}' WITH UNIQUE)",
                "JSON(a: 1)",
                // as for any function that is not an aggregate
                "JSON(DISTINCT x)",
                "JSON(ALL x)",
                "JSON(FORMAT JSON)",
                "JSON(WITH UNIQUE)",
                "JSON('{}'",
            ] {
                assert!(parse_partiql(q).is_err(), "{q}");
            }
        }

        // `json`, `format`, `unique` and `keys` are not keywords.
        #[test]
        fn the_words_are_still_names() {
            for name in ["json", "format", "unique", "keys", "JSON", "Keys"] {
                assert!(is_var(&parse_expr(name), name), "{name}");
            }
            for q in [
                "SELECT t.json, t.format, t.unique, t.keys FROM t",
                "SELECT 1 AS json, 2 AS format, 3 AS unique, 4 AS keys FROM t",
                "SELECT json.a FROM json",
                "SELECT \"JSON\" FROM t",
                "SELECT VALUE keys FROM t AS keys",
                "SELECT json FROM t AS json AT format BY unique",
                "SELECT x FROM t AS x, x.json AS keys",
                "SELECT * EXCLUDE t.json, t.format, t.unique, t.keys FROM t",
                "SELECT json, COUNT(*) FROM t GROUP BY json GROUP AS format ORDER BY keys",
                "SELECT RANK() OVER json FROM t",
                "SELECT RANK() OVER (json ORDER BY format) FROM t",
                "SELECT json(x) AS json FROM json",
                "SELECT x FROM (g MATCH (x:json)-[e:format]->(y:unique|keys))",
                "SELECT x FROM (g MATCH (x) WHERE x IS LABELED json)",
                "TRIM(LEADING json FROM format)",
                "TRIM(json)",
                "SUBSTRING(json FROM 1 FOR 2)",
                "POSITION(json IN format)",
                "EXTRACT(YEAR FROM json)",
                "CAST(json AS STRING)",
                "CAST(x AS JSON)",
                "CREATE TABLE json",
                "CREATE TABLE format AS (SELECT * FROM t)",
                "INSERT INTO json SELECT * FROM t",
                "INSERT INTO json (SELECT * FROM t)",
                "INSERT INTO keys << {'a': 1} >>",
                "WITH json AS (SELECT a FROM t) SELECT * FROM json",
                "WITH json (a, b) AS (SELECT a, b FROM t) SELECT * FROM json",
                "WITH x AS (SELECT a FROM t), json (a) AS (SELECT a FROM x) SELECT * FROM json",
                "WITH RECURSIVE json (n) AS (SELECT 1 AS n FROM t) SELECT * FROM json",
                "WITH unique AS (SELECT a FROM t) SELECT * FROM unique",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (json KEY (id) LABEL format PROPERTIES (unique, keys)) \
                    EDGE TABLES (keys SOURCE KEY (src) REFERENCES json (id) DESTINATION json (id))",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (p KEY (id) PROPERTIES (json(p.doc) AS doc))",
            ] {
                parse!(q);
            }
        }

        // Outside the operator, `format json` is a name and an alias, and `WITH unique` starts
        // a CTE.
        #[test]
        fn the_words_keep_their_meaning_outside_json() {
            let printed = format!("{:?}", parse!("SELECT format json FROM t"));
            assert!(printed.contains("\"format\"") && printed.contains("as_alias: Some"));
            assert!(!printed.contains("JsonParse"));
            let printed = format!(
                "{:?}",
                parse!("WITH unique AS (SELECT a FROM t) SELECT * FROM unique")
            );
            assert!(printed.contains("query_name: SymbolPrimitive { value: \"unique\""));
            // A CTE column list or an INSERT source is not `JSON(`.
            for q in [
                "WITH json (a) AS (SELECT a FROM t) SELECT * FROM json",
                "INSERT INTO json (SELECT * FROM t)",
            ] {
                assert!(!format!("{:?}", parse!(q)).contains("JsonParse"), "{q}");
            }
        }

        #[test]
        fn round_trip() {
            for q in [
                "JSON('{}')",
                "JSON('{}' WITH UNIQUE KEYS)",
                "JSON('{}' FORMAT JSON WITHOUT UNIQUE)",
                "JSON(JSON('1' WITH UNIQUE)).a",
                "SELECT JSON(t.a) AS json FROM t AS json",
                "json()",
                "json(a, b)",
                r#""json"('{}')"#,
            ] {
                assert_round_trip(q);
            }
        }

        // `json(` before `OVER` is never a window call; a quoted name still is.
        #[test]
        fn a_json_window_call_needs_quotes() {
            assert!(parse_partiql("SELECT json(a, b) OVER w FROM t").is_err());
            assert!(matches!(
                parse_expr(r#""json"(a, b) OVER w"#),
                ast::Expr::WindowCall(_)
            ));
        }

        // A window call or an aggregate named `json`, built in code with an unquoted name,
        // prints `"json"`, which reads back as that call.
        #[test]
        fn a_json_window_or_aggregate_call_prints_quoted() {
            use partiql_common::pretty::ToPretty;
            let mut window = parse_expr(r#""json"(a, b) OVER w"#);
            let ast::Expr::WindowCall(w) = &mut window else {
                panic!("{window:?}");
            };
            let ast::WindowFunction::Call(call) = &mut w.node.call else {
                panic!("{w:?}");
            };
            call.node.func_name.case = ast::CaseSensitivity::CaseInsensitive;
            let mut agg = parse_expr("COUNT(a)");
            let ast::Expr::CallAgg(c) = &mut agg else {
                panic!("{agg:?}");
            };
            c.node.func_name.value = "JSON".into();
            for (expr, expected) in [(window, r#""json"(a, b) OVER w"#), (agg, r#""json"(a)"#)] {
                let printed = expr.to_pretty_string(80).unwrap();
                assert_eq!(printed, expected);
                parse!(&printed);
            }
        }

        // The lexer joins `FORMAT JSON` directly inside any `JSON(`, even one that reads as a
        // call; inside another `(` it does not.
        #[test]
        fn format_json_inside_a_json_call() {
            assert!(parse_partiql("JSON(SELECT format json)").is_err());
            parse!("JSON(SELECT format AS json)");
            let p = json_parse("JSON((SELECT format json FROM t) WITH UNIQUE)");
            assert!(p.unique_keys && matches!(*p.input, ast::Expr::Query(_)));
        }

        // A one-argument call of a function named `json` prints its name quoted, so that it
        // reads back as a call, not as the operator.
        #[test]
        fn a_one_argument_json_call_prints_quoted() {
            use partiql_common::pretty::ToPretty;
            let printed = parse!("JSON(SELECT a FROM t)")
                .to_pretty_string(80)
                .unwrap();
            assert!(printed.starts_with("\"json\"("), "{printed}");
            assert!(
                !format!("{:?}", parse!(&printed)).contains("JsonParse"),
                "{printed}"
            );
        }
    }
}
