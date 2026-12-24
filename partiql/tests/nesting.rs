//! A query nested up to the parser's limit, or with a chain of operators up to its limit, goes
//! through every pass of both engines on a small stack. One past either is a parse error.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_common::pretty::ToPretty;
use partiql_eval::eval::DEFAULT_MAX_GRAPH_BINDINGS;
use partiql_eval::plan::EvaluationMode;
use partiql_extension_ion::decode::{IonDecoderBuilder, IonDecoderConfig};
use partiql_extension_ion::Encoding;
use partiql_parser::{LexicalError, ParseError, Parser, MAX_CHAIN, MAX_NESTING};
use partiql_value::{bag, tuple, Bag, Value};

use crate::common::{compile, evaluate, lower, parse, CountingContext};

mod common;
mod vm_runner;

/// A form that nests: `prefix`, then `open` once per repetition, `middle`, `close` once per
/// repetition and `suffix`.
struct Form {
    /// The levels of nesting that each repetition of `open` adds.
    levels: usize,
    /// The levels around all the repetitions and inside them.
    others: usize,
    prefix: &'static str,
    open: &'static str,
    middle: &'static str,
    close: &'static str,
    suffix: &'static str,
}

const fn form(
    (levels, others): (usize, usize),
    prefix: &'static str,
    open: &'static str,
    middle: &'static str,
    close: &'static str,
    suffix: &'static str,
) -> Form {
    Form {
        levels,
        others,
        prefix,
        open,
        middle,
        close,
        suffix,
    }
}

const fn expr(levels: (usize, usize), open: &'static str, close: &'static str) -> Form {
    form(levels, "SELECT VALUE ", open, "x", close, " FROM g AS x")
}

const FORMS: &[Form] = &[
    // Constructors, parentheses and paths
    expr((1, 0), "[", "]"),
    expr((1, 0), "<<", ">>"),
    expr((1, 0), "{'a': ", "}"),
    expr((1, 0), "(", ")"),
    expr((1, 0), "(1, ", ")"),
    expr((2, 0), "(1 + ", ")"),
    expr((1, 1), "(", " + 1)"),
    expr((1, 0), "x[", "]"),
    expr((2, 0), "x[CAST(", " AS STRING)]"),
    // Function calls and special forms
    expr((1, 0), "ABS(", ")"),
    expr((1, 0), "COLL_SUM(", ")"),
    expr((1, 0), "CAST(", " AS INT)"),
    expr((1, 0), "TRIM(LEADING ' ' FROM ", ")"),
    expr((1, 0), "SUBSTRING(", " FROM 1 FOR 2)"),
    expr((2, 0), "POSITION('a' IN ", ")"),
    expr((1, 0), "OVERLAY(", " PLACING 'b' FROM 1)"),
    expr((1, 0), "EXTRACT(DAY FROM ", ")"),
    expr((1, 0), "JSON(", ")"),
    expr((1, 0), "JSON_VALUE(", ", '$')"),
    // CASE
    expr((1, 1), "CASE WHEN x = 1 THEN ", " ELSE 0 END"),
    expr((1, 1), "CASE WHEN x = 2 THEN 0 ELSE ", " END"),
    expr((1, 0), "CASE ", " WHEN 1 THEN 1 END"),
    // Operators
    expr((1, 0), "NOT ", ""),
    expr((1, 0), "- ", ""),
    expr((1, 0), "+ ", ""),
    expr((1, 0), "", " IS NULL"),
    expr((1, 0), "", " BETWEEN 1 AND 2"),
    expr(
        (11, 0),
        "(true OR true AND NOT 1 = 1 < 1 IN 1 || 1 + 1 * - ",
        ")",
    ),
    // Subqueries, set operations and joins
    expr((2, 0), "(SELECT VALUE ", " FROM g AS y)"),
    form(
        (2, 0),
        "SELECT * FROM ",
        "(SELECT * FROM ",
        "g AS x",
        ") AS x",
        "",
    ),
    form(
        (2, 0),
        "SELECT * FROM g AS x WHERE ",
        "EXISTS (SELECT * FROM g AS x WHERE ",
        "true",
        ")",
        "",
    ),
    form(
        (3, 1),
        "SELECT * FROM g AS x WHERE x IN ",
        "(SELECT VALUE y FROM g AS y WHERE y IN ",
        "g",
        ")",
        "",
    ),
    form(
        (3, 0),
        "",
        "(SELECT VALUE 1 OUTER UNION ALL ",
        "SELECT VALUE 2",
        ")",
        "",
    ),
    form(
        (2, 0),
        "SELECT 1 FROM ",
        "(g AS a CROSS JOIN ",
        "g AS b",
        ")",
        "",
    ),
    // Graph patterns
    form(
        (1, 3),
        "SELECT 1 FROM (g MATCH ",
        "(",
        "(a) -[e]-> (b)",
        ")",
        ")",
    ),
    form(
        (1, 3),
        "SELECT 1 FROM (g MATCH ",
        "(",
        "(a) -[e]-> (b)",
        "){1}",
        ")",
    ),
    form((1, 3), "SELECT 1 FROM (g MATCH (a:", "(A|", "B", ")", "))"),
    form((1, 3), "SELECT 1 FROM (g MATCH (a:", "!(", "B", ")", "))"),
    form(
        (1, 2),
        "SELECT 1 FROM (g MATCH (a) -/",
        "(",
        "A",
        ")",
        "/-> (b))",
    ),
    form(
        (2, 3),
        "SELECT 1 FROM (g MATCH (a WHERE ",
        "(true AND ",
        "true",
        ")",
        "))",
    ),
    form(
        (4, 2),
        "SELECT 1 FROM (g MATCH (a) WHERE ",
        "EXISTS (SELECT 1 FROM (g MATCH (b) WHERE ",
        "true",
        "))",
        ")",
    ),
];

impl Form {
    /// The most repetitions within the limit.
    fn most(&self) -> usize {
        (MAX_NESTING - self.others) / self.levels
    }

    fn query(&self, n: usize) -> String {
        let (open, close) = (self.open.repeat(n), self.close.repeat(n));
        format!("{}{open}{}{close}{}", self.prefix, self.middle, self.suffix)
    }
}

/// Runs `f` on a 2 MiB stack, the default of a spawned thread. `wasm32-wasip1` has no threads,
/// and its stack is smaller.
fn on_small_stack(f: impl FnOnce() + Send + 'static) {
    if cfg!(target_family = "wasm") {
        return f();
    }
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(f)
        .expect("a thread")
        .join()
        .expect("the test body");
}

fn small_graph() -> Value {
    let text = r#"$graph::{
        nodes: [ { id: a, labels: ["A"] }, { id: b, labels: ["B"] } ],
        edges: [ { id: e, labels: ["A"], ends: (a -> b) } ] }"#;
    let reader = ion_rs_old::ReaderBuilder::new()
        .build(text)
        .expect("an Ion reader");
    IonDecoderBuilder::new(IonDecoderConfig::default().with_mode(Encoding::PartiqlEncodedAsIon))
        .build(reader)
        .expect("a decoder")
        .next()
        .expect("a value")
        .expect("a graph")
}

/// Prints `query`, and does what [`execute`] does.
fn run(query: &str) {
    let parsed = parse(query).unwrap_or_else(|e| panic!("{}: {query}", e.errors[0]));
    let copy = parsed.statements.clone();
    // The derived `Debug` takes more stack than any pass, and more than wasmtime gives
    if !cfg!(target_family = "wasm") {
        drop(format!("{copy:?}"));
    }
    for statement in &parsed.statements {
        let _ = statement.to_pretty_string(80);
    }
    execute(query);
}

/// Plans `query` with both engines, and runs what they compile. The outcome does not matter
/// here: a form that an engine does not support is an error, and errors nest as deeply.
fn execute(query: &str) {
    let parsed = parse(query).unwrap_or_else(|e| panic!("{}: {query}", e.errors[0]));
    let g = match query.contains("MATCH") {
        true => small_graph(),
        false => Value::from(1),
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    if let Ok(lowered) = lower(&catalog, &parsed) {
        if let Ok(plan) = compile(EvaluationMode::Permissive, &catalog, lowered.clone()) {
            let ctx =
                CountingContext::new(tuple![("g", g.clone())].into(), DEFAULT_MAX_GRAPH_BINDINGS);
            let _ = plan.execute(&ctx);
        }
    }
    let _ = vm_runner::run_vm(&g, false, DEFAULT_MAX_GRAPH_BINDINGS, query);
}

#[test]
fn queries_nest_up_to_the_limit() {
    for form in FORMS {
        let query = form.query(form.most());
        on_small_stack(move || run(&query));
    }
}

#[test]
fn one_level_more_is_a_parse_error() {
    for form in FORMS {
        assert_too_large(form.query(form.most() + 1), &[LexicalError::NestingTooDeep]);
    }
}

/// Each rule of the grammar that can contain itself other than in a list, as the rule's name, and
/// a query's text before, in each repetition before, inside, in each repetition after, and after.
const RULES: &[(&str, [&str; 5])] = &[
    // Expressions
    ("ExprPrecedence13", ["", "NOT ", "a", "", ""]),
    ("ExprPrecedence04", ["", "+ ", "a", "", ""]),
    ("ExprPrecedence04", ["", "- ", "a", "", ""]),
    ("ExprPrecedence12", ["", "", "a", " IS NULL", ""]),
    ("ExprPrecedence12", ["", "", "a", " IS NOT NULL", ""]),
    ("ExprPrecedence12", ["", "", "a", " IS DATE", ""]),
    ("ExprPrecedence12", ["", "", "a", " IS NOT DATE", ""]),
    ("ExprPrecedence12", ["", "", "a", " IS MAP", ""]),
    ("ExprPrecedence12", ["", "", "a", " IS NOT MAP", ""]),
    ("ExprPrecedence12", ["", "", "a", " IS MAP<INT, INT>", ""]),
    ("ExprPrecedence12", ["", "", "a", " IS LABELED A", ""]),
    ("ExprPrecedence12", ["", "", "a", " IS NOT LABELED A", ""]),
    ("ExprPrecedence12", ["", "", "a", " IS DIRECTED", ""]),
    ("ExprPrecedence12", ["", "", "a", " IS NOT DIRECTED", ""]),
    ("ExprPrecedence12", ["", "", "a", " IS SOURCE OF b", ""]),
    ("ExprPrecedence12", ["", "", "a", " IS NOT SOURCE OF b", ""]),
    (
        "ExprPrecedence12",
        ["", "", "a", " IS DESTINATION OF b", ""],
    ),
    (
        "ExprPrecedence12",
        ["", "", "a", " IS NOT DESTINATION OF b", ""],
    ),
    ("ExprPrecedence09", ["", "", "a", " BETWEEN 1 AND 2", ""]),
    (
        "ExprPrecedence09",
        ["", "", "a", " NOT BETWEEN 1 AND 2", ""],
    ),
    ("ExprPrecedence09", ["", "", "a", " LIKE 'a'", ""]),
    (
        "ExprPrecedence09",
        ["", "", "a", " LIKE 'a' ESCAPE 'b'", ""],
    ),
    ("ExprPrecedence09", ["", "", "a", " NOT LIKE 'a'", ""]),
    ("ExprPrecedence09", ["", "", "a", " IN b", ""]),
    ("ExprPrecedence09", ["", "", "a", " NOT IN b", ""]),
    ("ExprPrecedence09", ["", "", "a", " OVERLAPS b", ""]),
    ("ExprPrecedence10", ["", "(1 < ", "a", ")", ""]),
    ("ExprPrecedence10", ["", "(1 > ", "a", ")", ""]),
    ("ExprPrecedence10", ["", "(1 <= ", "a", ")", ""]),
    ("ExprPrecedence10", ["", "(1 >= ", "a", ")", ""]),
    ("CaseExpr", ["", "CASE ", "a", " WHEN 1 THEN 1 END", ""]),
    (
        "ExprPairWhenThen",
        ["", "CASE WHEN ", "a", " THEN 1 END", ""],
    ),
    (
        "ExprPairWhenThen",
        ["", "CASE WHEN 1 THEN ", "a", " END", ""],
    ),
    (
        "ElseClause",
        ["", "CASE WHEN 1 THEN 1 ELSE ", "a", " END", ""],
    ),
    ("SubQuery", ["", "(", "a", ")", ""]),
    ("SubQuery", ["", "(SELECT VALUE ", "a", ")", ""]),
    ("SubQuery", ["", "(PIVOT ", "a", " AT b FROM c)", ""]),
    ("SubQuery", ["", "(PIVOT b AT ", "a", " FROM c)", ""]),
    ("SubQuery", ["", "(FROM a SELECT VALUE ", "b", ")", ""]),
    ("ValueRow", ["", "(VALUES (", "a", "))", ""]),
    ("ExprTermArrayBrackets", ["", "[", "a", "]", ""]),
    ("ExprTermArrayParens", ["", "(1, ", "a", ")", ""]),
    ("ExprTermBag", ["", "<<", "a", " >>", ""]),
    ("ExprTermTuple", ["", "{'a': ", "a", "}", ""]),
    ("ExprTermTuple", ["", "{", "a", ": 1}", ""]),
    ("ExprTermMap", ["", "MAP {1: ", "a", "}", ""]),
    ("PathStep", ["", "a[", "1", "]", ""]),
    ("FunctionCall", ["", "f(", "a", ")", ""]),
    ("FunctionCall", ["", "f(1, ", "a", ")", ""]),
    ("FunctionArgNamed", ["", "CAST(", "a", " AS INT)", ""]),
    ("FunctionCallArgs", ["", "f(SELECT VALUE ", "a", ")", ""]),
    (
        "WindowNameOrSpec",
        ["", "LAG(1) OVER (ORDER BY ", "a", ")", ""],
    ),
    (
        "WindowPartitionBy",
        ["", "LAG(1) OVER (PARTITION BY ", "a", " ORDER BY b)", ""],
    ),
    // SQL/JSON
    ("ExprTerm", ["", "JSON(", "a", ")", ""]),
    ("ExprTerm", ["", "JSON(", "a", ", 1)", ""]),
    ("JsonApiCommon", ["", "JSON_VALUE(", "a", ", '$')", ""]),
    ("JsonApiCommon", ["", "JSON_QUERY(", "a", ", '$')", ""]),
    ("JsonApiCommon", ["", "JSON_EXISTS(", "a", ", '$')", ""]),
    (
        "JsonPassing",
        ["", "JSON_VALUE(a, '$' PASSING ", "a", " AS b)", ""],
    ),
    (
        "JsonValueBehavior",
        ["", "JSON_VALUE(a, '$' DEFAULT ", "a", " ON EMPTY)", ""],
    ),
    // The clauses of a query
    (
        "FromClause",
        ["SELECT * FROM ", "(SELECT * FROM ", "a", ")", ""],
    ),
    (
        "TableUnpivot",
        ["SELECT * FROM ", "UNPIVOT (SELECT * FROM ", "a", ")", ""],
    ),
    ("WhereClause", ["", "(SELECT * FROM a WHERE ", "b", ")", ""]),
    ("GroupKey", ["", "(SELECT 1 FROM a GROUP BY ", "b", ")", ""]),
    (
        "HavingClause",
        ["", "(SELECT 1 FROM a GROUP BY b HAVING ", "c", ")", ""],
    ),
    (
        "OrderSortSpec",
        ["", "(SELECT 1 FROM a ORDER BY ", "b", ")", ""],
    ),
    ("LimitClause", ["", "(SELECT 1 FROM a LIMIT ", "b", ")", ""]),
    (
        "OffsetByClause",
        ["", "(SELECT 1 FROM a LIMIT 1 OFFSET ", "b", ")", ""],
    ),
    ("QuerySet", ["", "(SELECT 1 UNION ", "SELECT 1", ")", ""]),
    (
        "TableJoined",
        ["SELECT 1 FROM ", "(a CROSS JOIN ", "b", ")", ""],
    ),
    (
        "TableJoined",
        [
            "SELECT 1 FROM ",
            "(",
            "a CROSS JOIN b",
            " CROSS JOIN c)",
            "",
        ],
    ),
    (
        "JoinSpec",
        [
            "SELECT 1 FROM ",
            "a JOIN b ON EXISTS(SELECT 1 FROM ",
            "c",
            ")",
            "",
        ],
    ),
    // Graph patterns
    (
        "ParenGraphMatch",
        ["", "((g MATCH (a WHERE ", "b", ")))", ""],
    ),
    (
        "GraphTableColumnsClause",
        [
            "SELECT * FROM ",
            "GRAPH_TABLE(g MATCH (a) COLUMNS ((SELECT * FROM ",
            "b",
            ") AS c))",
            "",
        ],
    ),
    (
        "GraphParenthesizedPathPatternExpr",
        ["(g MATCH ", "(", "(a)", ")", ")"],
    ),
    (
        "GraphPathFactor",
        ["(g MATCH ", "(", "(a) -> (b)", "){1, 2}", ")"],
    ),
    (
        "GraphParenthesizedPathPatternWhereClause",
        ["", "(g MATCH ((a) WHERE ", "b", "))", ""],
    ),
    (
        "GraphVertexPattern",
        ["", "(g MATCH (a WHERE ", "b", "))", ""],
    ),
    (
        "GraphFullEdgePattern",
        ["", "(g MATCH <-[a WHERE ", "b", "]-)", ""],
    ),
    (
        "GraphFullEdgePattern",
        ["", "(g MATCH ~[a WHERE ", "b", "]~)", ""],
    ),
    (
        "GraphFullEdgePattern",
        ["", "(g MATCH -[a WHERE ", "b", "]->)", ""],
    ),
    (
        "GraphFullEdgePattern",
        ["", "(g MATCH <~[a WHERE ", "b", "]~)", ""],
    ),
    (
        "GraphFullEdgePattern",
        ["", "(g MATCH ~[a WHERE ", "b", "]~>)", ""],
    ),
    (
        "GraphFullEdgePattern",
        ["", "(g MATCH <-[a WHERE ", "b", "]->)", ""],
    ),
    (
        "GraphFullEdgePattern",
        ["", "(g MATCH -[a WHERE ", "b", "]-)", ""],
    ),
    (
        "GraphLabelPrimary",
        ["(g MATCH (a:", "(A | ", "B", ")", "))"],
    ),
    (
        "GraphLabelPrimary",
        ["(g MATCH (a:", "!(A & ", "B", ")", "))"],
    ),
    (
        "GraphSimplifiedPrimary",
        ["(g MATCH -/", "(A | ", "B", ")", "/->)"],
    ),
    (
        "GraphSimplifiedPrimary",
        ["(g MATCH -/", "~(A & ", "B", ")>", "/->)"],
    ),
    ("ExprTerm", ["", "ELEMENT_ID(", "a", ")", ""]),
    ("ExprTerm", ["", "PATH_LENGTH(", "a", ")", ""]),
    ("ExprTerm", ["", "SAME(a, ", "a", ")", ""]),
    // Types
    ("MapTypeName", ["CAST(a AS ", "MAP<INT, ", "INT", " >", ")"]),
    ("MapTypeName", ["CAST(a AS ", "MAP<", "INT", ", INT>", ")"]),
    (
        "MapTypeName",
        ["CAST(a AS ", "MAP<INT, MAP<INT, ", "INT", ">>", ")"],
    ),
    ("TypeNamePart", ["CAST(a AS ", "TIME(", "DATE", ")", ")"]),
];

/// Every rule that can contain itself is at least one level each time, whatever it is.
#[test]
fn every_rule_that_nests_has_the_limit() {
    for (rule, [prefix, open, middle, close, suffix]) in RULES {
        let query = |n| {
            let (open, close) = (open.repeat(n), close.repeat(n));
            format!("{prefix}{open}{middle}{close}{suffix}")
        };
        let once = query(1);
        assert!(parse(&once).is_ok(), "{rule}: {once}");
        let all: Vec<usize> = (0..=MAX_NESTING).collect();
        let most = all.partition_point(|&n| parse(&query(n)).is_ok()) - 1;
        let deepest = query(most);
        on_small_stack(move || run(&deepest));
        for n in [most + 1, MAX_NESTING + 1, 50 * MAX_NESTING] {
            // Nested joins are a chain too, and reach that limit first
            assert_too_large(
                query(n),
                &[LexicalError::NestingTooDeep, LexicalError::ChainTooLong],
            );
        }
    }
}

/// Checks that every way to parse `query` fails with one of `expected`.
fn assert_too_large(query: String, expected: &'static [LexicalError<'static>]) {
    on_small_stack(move || {
        let parser = Parser::default();
        for errors in [
            parser.parse(&query).expect_err(&query).errors,
            parser.parse_statements(&query).expect_err(&query).errors,
        ] {
            let [ParseError::LexicalError(error)] = &errors[..] else {
                panic!("{errors:?}: {query}");
            };
            assert!(expected.contains(&error.inner), "{}: {query}", error.inner);
        }
    });
}

/// A `;` in brackets starts no new count, and brackets that don't match are a parse error at any
/// length.
#[test]
fn malformed_brackets_are_a_parse_error() {
    for name in ["SUBSTRING", "TRIM", "CAST", "POSITION", "COUNT", "EXTRACT"] {
        let query = format!("{name}(;").repeat(MAX_NESTING + 1);
        on_small_stack(move || {
            let parser = Parser::default();
            for errors in [
                parser.parse(&query).expect_err(&query).errors,
                parser.parse_statements(&query).expect_err(&query).errors,
            ] {
                // The parser reports each `;` too
                let too_deep = errors.iter().any(|error| {
                    matches!(error, ParseError::LexicalError(e) if e.inner == LexicalError::NestingTooDeep)
                });
                assert!(too_deep, "{query}");
            }
        });
    }
    for middle in [
        "]", "}", ">>", "END", "CASE)", "SELECT)", "MAP<)", "MAP<];", "MAP<>>",
    ] {
        let query = format!("SUBSTRING({middle}").repeat(10 * MAX_NESTING);
        on_small_stack(move || {
            let parser = Parser::default();
            assert!(parser.parse(&query).is_err());
            assert!(parser.parse_statements(&query).is_err());
        });
    }
}

/// Each statement has its own count.
#[test]
fn statements_are_counted_alone() {
    let nested = format!(
        "{}1{}",
        "[".repeat(MAX_NESTING - 1),
        "]".repeat(MAX_NESTING - 1)
    );
    let chain = format!("1{}", " + 1".repeat(MAX_CHAIN));
    let query = format!("SELECT 1 + {nested}; {nested}; {chain}; {chain}");
    on_small_stack(move || {
        assert!(Parser::default().parse_statements(&query).is_ok());
    });
}

#[test]
fn the_error_names_the_limit_and_the_position() {
    let query = format!(
        "SELECT VALUE\n{}1{}",
        "[".repeat(MAX_NESTING + 9),
        "]".repeat(MAX_NESTING + 9)
    );
    let error = parse(&query).expect_err("nested too deeply");
    let at = 13 + MAX_NESTING;
    assert_eq!(
        error.errors[0].to_string(),
        format!(
            "The query nests more than {MAX_NESTING} levels deep at `(b{at}..b{})`",
            at + 1
        )
    );
}

/// Only what is open at once counts: not siblings, and not the operators of a chain.
#[test]
fn wide_queries_are_not_nested() {
    let n = MAX_NESTING * 2;
    for query in [
        format!(
            "[{}1]",
            "[1], (2), {'a': 3}, <<4>>, ABS(1), CASE WHEN true THEN 1 END, -1, ".repeat(n)
        ),
        format!("SELECT VALUE x{} FROM g AS x", ".a[1]".repeat(n)),
        format!("[1{}]", ", 1 - 1 + -1, NOT true".repeat(n)),
        "[1]; ".repeat(n),
    ] {
        on_small_stack(move || {
            let parsed = Parser::default().parse_statements(&query);
            assert!(parsed.is_ok(), "{query}");
        });
    }
}

/// Chains that count one per operator: the first operand, what repeats, and the value.
fn expression_chains(links: usize) -> [(&'static str, &'static str, Value); 5] {
    [
        ("x = 1", " AND x = 1", true.into()),
        ("x = 2", " OR x = 2", false.into()),
        ("x", " + 1", (1 + links as i64).into()),
        ("x", " - 1", (1 - links as i64).into()),
        ("'a'", " || 'a'", "a".repeat(links + 1).into()),
    ]
}

/// A chain of operators is not nested: 6,000 of them plan and run on both engines.
#[test]
fn long_chains_run() {
    on_small_stack(|| {
        const LINKS: usize = 6_000;
        for (first, next, expected) in expression_chains(LINKS) {
            let chain = next.repeat(LINKS);
            assert_result(
                &format!("SELECT VALUE {first}{chain} FROM g AS x"),
                bag![expected],
            );
        }
        // A filter of comparisons compiles in its own pass
        for (next, expected) in [
            (" AND x = 1", bag![1]),
            (" AND x < 2", bag![1]),
            (" AND x > 1", bag![]),
        ] {
            let chain = next.repeat(LINKS);
            assert_result(
                &format!("SELECT VALUE x FROM g AS x WHERE x = 1{chain}"),
                expected.clone(),
            );
            assert_result(
                &format!("SELECT VALUE x FROM g AS x JOIN g AS y ON y = 1{chain}"),
                expected,
            );
        }
        // A graph match has its own passes over its WHERE
        for (first, next) in [
            ("ELEMENT_ID(a) = 'a'", " AND ELEMENT_ID(a) <> 'b'"),
            ("a IS LABELED A", " OR a IS LABELED A"),
            ("a.x", " + 1"),
        ] {
            let chain = next.repeat(LINKS);
            execute(&format!("SELECT 1 FROM (g MATCH (a WHERE {first}{chain}))"));
            execute(&format!("SELECT 1 FROM (g MATCH (a) WHERE {first}{chain})"));
        }
        for (op, links, rows) in [
            ("OUTER UNION ALL", LINKS / 6, LINKS / 6 + 1),
            ("OUTER UNION", LINKS / 6, 1),
            (
                "OUTER UNION ALL SELECT VALUE x FROM g AS x OUTER UNION",
                LINKS / 12,
                1,
            ),
            ("OUTER INTERSECT", LINKS / 24, 1),
            ("OUTER EXCEPT ALL", LINKS / 24, 0),
        ] {
            let chain = format!(" {op} SELECT VALUE x FROM g AS x").repeat(links);
            assert_result(
                &format!("SELECT VALUE x FROM g AS x{chain}"),
                vec![Value::from(1); rows].into(),
            );
        }
        for join in [", g AS y", " CROSS JOIN g AS y", " JOIN g AS y ON x = 1"] {
            let joins = join.repeat(LINKS / 24);
            assert_result(&format!("SELECT VALUE x FROM g AS x{joins}"), bag![1]);
        }
    });
}

/// Each rule of the grammar that makes a chain parses at its limit, and is an error with one link
/// more.
#[test]
fn chains_end_at_their_limit() {
    const UNIONS: usize = MAX_CHAIN / 6;
    const JOINS: usize = MAX_CHAIN / 24;
    for (first, next, most) in [
        ("a", " OR a", MAX_CHAIN),
        ("a", " AND a", MAX_CHAIN),
        ("a", " = a", MAX_CHAIN),
        ("a", " != a", MAX_CHAIN),
        ("a", " <> a", MAX_CHAIN),
        ("a", " || a", MAX_CHAIN),
        ("a", " & a", MAX_CHAIN),
        ("a", " + a", MAX_CHAIN),
        ("a", " - a", MAX_CHAIN),
        ("a", " * a", MAX_CHAIN),
        ("a", " / a", MAX_CHAIN),
        ("a", " % a", MAX_CHAIN),
        ("a", " ^ a", MAX_CHAIN),
        ("SELECT 1", " UNION SELECT 1", UNIONS),
        ("SELECT 1", " OUTER UNION ALL SELECT 1", UNIONS),
        ("SELECT 1", " EXCEPT SELECT 1", JOINS),
        ("SELECT 1", " INTERSECT SELECT 1", JOINS),
        ("SELECT 1 FROM g", ", g", JOINS),
        ("SELECT 1 FROM g", ", LATERAL g", JOINS),
        ("SELECT 1 FROM g", " CROSS JOIN g", JOINS),
        ("SELECT 1 FROM g", " CROSS LATERAL g", JOINS),
        ("SELECT 1 FROM g", " NATURAL JOIN g", JOINS),
        ("SELECT 1 FROM g", " JOIN g ON true", JOINS),
        ("SELECT 1 FROM g", " LEFT LATERAL g ON true", JOINS),
        ("SELECT 1 FROM g", " JOIN LATERAL g ON true", JOINS),
        ("SELECT 1 FROM g", " JOIN g USING (g.a)", JOINS),
    ] {
        let query = |links| format!("{first}{}", next.repeat(links));
        let longest = query(most);
        on_small_stack(move || drop(parse(&longest).expect("at the limit")));
        assert_too_large(query(most + 1), &[LexicalError::ChainTooLong]);
    }
}

#[test]
fn longer_chains_are_a_parse_error() {
    for links in [MAX_CHAIN + 1, 10_000, 100_000] {
        for (first, next, _) in expression_chains(links) {
            let query = format!("SELECT VALUE {first}{} FROM g AS x", next.repeat(links));
            assert_too_large(query, &[LexicalError::ChainTooLong]);
        }
        for next in [
            ", g AS y",
            " JOIN g AS y ON x = 1",
            " UNION SELECT VALUE x FROM g AS x",
            " OUTER UNION ALL SELECT VALUE x FROM g AS x",
            " EXCEPT SELECT VALUE x FROM g AS x",
        ] {
            let query = format!("SELECT VALUE x FROM g AS x{}", next.repeat(links));
            assert_too_large(query, &[LexicalError::ChainTooLong]);
        }
    }
}

#[test]
fn the_chain_error_names_the_limit_and_the_position() {
    let query = format!("1{}", "+1".repeat(MAX_CHAIN + 9));
    let error = parse(&query).expect_err("a long chain");
    let at = 1 + 2 * MAX_CHAIN;
    assert_eq!(
        error.errors[0].to_string(),
        format!(
            "The query has a chain past the limit ({MAX_CHAIN} operators, {} `UNION`s, or {} joins, \
             `INTERSECT`s or `EXCEPT`s, and fewer where it nests) at `(b{at}..b{})`",
            MAX_CHAIN / 6,
            MAX_CHAIN / 24,
            at + 1
        )
    );
}

/// The levels around a chain add to it, so both limits together fit on the stack too.
#[test]
fn chains_run_at_the_nesting_limit() {
    for (levels, open, first, next, close) in [
        (1, "ABS(", "x", " + 1", ")"),
        (1, "NOT ", "(x = 1", " OR x = 1", ""),
        (
            2,
            "EXISTS (SELECT 1 FROM g AS x WHERE ",
            "x = 1",
            " AND x = 1",
            ")",
        ),
    ] {
        let n = (MAX_NESTING - 4) / levels;
        let (open, tail) = (open.repeat(n), close.repeat(n));
        let tail = if close.is_empty() { ")" } else { &tail };
        let query = |links| {
            let chain = next.repeat(links);
            format!("SELECT VALUE {open}{first}{chain}{tail} FROM g AS x")
        };
        let all: Vec<usize> = (1..=MAX_CHAIN).collect();
        let links = all.partition_point(|&links| parse(&query(links)).is_ok());
        assert!(links > MAX_CHAIN / 5, "{links}");
        let query = query(links);
        on_small_stack(move || execute(&query));
    }
}

/// Steps of a path, items and branches are side by side in the query, so nothing limits them.
#[test]
fn long_lists_run() {
    const N: usize = 10_000;
    for (first, next, last) in [
        ("x", ".a", ""),
        ("x", "[1]['a']", ""),
        ("x", "[CAST(x AS STRING)]", ""),
        ("[1", ", x", "]"),
        ("x IN (1", ", x", ")"),
        ("CASE", " WHEN x = 2 THEN 1", " END"),
    ] {
        let query = format!("SELECT VALUE {first}{}{last} FROM g AS x", next.repeat(N));
        on_small_stack(move || run(&query));
    }
}

/// Checks the result of `query` on both engines.
fn assert_result(query: &str, expected: Bag) {
    let g = Value::from(1);
    let expected = Value::from(expected);
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parse(query).expect("parses")).expect("lowers");
    let plan = compile(EvaluationMode::Permissive, &catalog, lowered).expect("plans");
    let evaluated = evaluate(plan, tuple![("g", g.clone())].into()).expect("runs");
    assert_eq!(evaluated.result, expected);
    let vm = vm_runner::run_vm(&g, false, DEFAULT_MAX_GRAPH_BINDINGS, query);
    assert_eq!(vm.result, Ok(expected));
}

/// A clone handles a chain in a loop, and is the same tree.
#[test]
fn long_chains_clone() {
    for (links, first, next) in [
        (6_000, "x", " + 1"),
        (1_000, "SELECT 1 AS a", " UNION ALL SELECT 1 AS a"),
    ] {
        let long = format!("{first}{}", next.repeat(links));
        on_small_stack(move || drop(parse(&long).expect("parses").statements.clone()));
        let short = format!("{first}{}", next.repeat(3));
        let parsed = parse(&short).expect("parses");
        assert_eq!(parsed.statements, parsed.statements.clone());
    }
}

/// Neither engine runs `UNION` without `OUTER` yet, but a long chain of it plans.
#[test]
fn long_union_chains_plan() {
    let query = format!("SELECT 1 AS a{}", " UNION ALL SELECT 1 AS a".repeat(1_000));
    on_small_stack(move || {
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        assert!(lower(&catalog, &parse(&query).expect("parses")).is_ok());
    });
}
