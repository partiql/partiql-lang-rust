//! A port of PLK 1.9.0's `JsonPathReaderTest`
//! (`partiql-spi/src/test/kotlin/org/partiql/spi/internal/value/json/path/JsonPathReaderTest.kt`): each
//! production of SQL:2023 §9.46 and the lexical rules of §9.45, precedence, positions of syntax errors, the
//! deferred forms and the limits. The tables keep PLK's rows in PLK's order, so a diff against PLK's file shows
//! any drop.
//!
//! Adapted or dropped:
//! - "an interrupt stops reading a long path" is dropped. PLR has no cancellation, and the reader is linear in the
//!   path's length (see the linear-time tests below).
//! - "a plan-time error keeps the original" and "a limit or unsupported feature is a plan-time error" check JVM
//!   exception kinds. Every `PathError` is a compile-time error, so they check the code only.
//! - "every key word is in the key word block of the grammar" checks ANTLR token numbers. Its intent, that every
//!   key word ends an operand, is checked through the nesting rule instead.
//! - "a numeric literal at the length limit is read" with `0x` and 998 `f`s: that value has 1,203 decimal digits,
//!   past the 1,000 digits a DECIMAL item holds (`partiql_json_item::MAX_DECIMAL_DIGITS`). PLR reports
//!   JSON_LIMIT_EXCEEDED, and reads the largest hex literal that fits, 830 digits.
//! - The thread-stack tests run on 256 KB and 512 KB threads, as in PLK.

use partiql_json::path::{
    compile, JsonPath, PathError, PathErrorCode, PathLimit, MAX_DEPTH, MAX_NESTING,
};

fn read(path: &str) -> Result<JsonPath, PathError> {
    // The reader is `compile` with every variable bound, as PLK's `JsonPathReader.read` doesn't check SR 4.
    match compile(path, &[]) {
        Err(PathError::InvalidJsonPath { offset: None, .. }) => {
            let names: Vec<String> = variables_of(path);
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            compile(path, &names)
        }
        other => other,
    }
}

/// The variables a path uses, read by compiling it with a growing list of names.
fn variables_of(path: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    loop {
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        match compile(path, &refs) {
            Err(PathError::InvalidJsonPath {
                reason,
                offset: None,
                ..
            }) => {
                let name = reason
                    .strip_prefix("no PASSING argument is named ")
                    .unwrap_or_else(|| panic!("{path:?}: {reason}"))
                    .to_string();
                names.push(name);
            }
            _ => return names,
        }
    }
}

fn printed(path: &str) -> String {
    match read(path) {
        Ok(p) => p.to_sexp(),
        Err(e) => panic!("{path:?}: {e}"),
    }
}

fn syntax_error(path: &str) -> (String, u64) {
    match read(path) {
        Err(PathError::InvalidJsonPath {
            reason,
            offset: Some(o),
            ..
        }) => (reason, o),
        other => panic!(
            "{:?}: expected a syntax error, got {other:?}",
            path.chars().take(60).collect::<String>()
        ),
    }
}

fn message(path: &str) -> String {
    let (reason, offset) = syntax_error(path);
    format!("{reason} at character {} of the SQL/JSON path", offset + 1)
}

fn code(path: &str) -> PathErrorCode {
    match read(path) {
        Err(e) => e.code(),
        Ok(p) => panic!(
            "{:?}: expected an error, got {p:?}",
            path.chars().take(60).collect::<String>()
        ),
    }
}

/// Runs `f` on a thread with a stack of `kb` KB, and fails if it panics or overflows.
fn on_small_stack(kb: usize, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(kb * 1024)
        .spawn(f)
        .expect("a thread")
        .join()
        .expect("no panic");
}

const VALID: &[(&str, &str)] = &[
    ("lax $", "(lax $)"),
    ("strict $", "(strict $)"),
    ("  strict\t$\n", "(strict $)"),
    ("lax $var", "(lax $var)"),
    ("lax $_1", "(lax $_1)"),
    ("lax $$", "(lax $$)"),
    ("lax $[last]", "(lax (elements $ last))"),
    ("lax $ ? (@ == 1)", "(lax (filter $ (== @ (integer 1))))"),
    ("lax ($)", "(lax $)"),
    ("lax (($.a))", "(lax (member $ \"a\"))"),
    ("lax null", "(lax null)"),
    ("lax true", "(lax (bool true))"),
    ("lax false", "(lax (bool false))"),
    ("lax 0", "(lax (integer 0))"),
    ("lax 2147483647", "(lax (integer 2147483647))"),
    ("lax 2147483648", "(lax (bigint 2147483648))"),
    ("lax 9223372036854775807", "(lax (bigint 9223372036854775807))"),
    ("lax 9223372036854775808", "(lax (decimal(19, 0) 9223372036854775808))"),
    ("lax 1.50", "(lax (decimal(3, 2) 1.50))"),
    ("lax 1.", "(lax (decimal(1, 0) 1))"),
    ("lax .5", "(lax (decimal(1, 1) 0.5))"),
    ("lax 0.5e1", "(lax (double 5.0))"),
    ("lax 1E-2", "(lax (double 0.01))"),
    ("lax 1e+2", "(lax (double 100.0))"),
    ("lax 0x1F", "(lax (integer 31))"),
    ("lax 0XfF", "(lax (integer 255))"),
    ("lax 0x7FFFFFFF", "(lax (integer 2147483647))"),
    ("lax 0x80000000", "(lax (bigint 2147483648))"),
    ("lax 0x7FFFFFFFFFFFFFFF", "(lax (bigint 9223372036854775807))"),
    ("lax 0x8000000000000000", "(lax (decimal(19, 0) 9223372036854775808))"),
    ("lax 0xFFFFFFFFFF", "(lax (bigint 1099511627775))"),
    ("lax \"a\"", "(lax (string \"a\"))"),
    ("lax 'a'", "(lax (string \"a\"))"),
    ("lax \"it's\"", "(lax (string \"it's\"))"),
    ("lax 'say \"hi\"'", "(lax (string \"say \\\"hi\\\"\"))"),
    ("lax \"\"", "(lax (string \"\"))"),
    ("lax \"\\\"\\'\\\\\"", "(lax (string \"\\\"'\\\\\"))"),
    ("lax \"\\b\\f\\n\\r\\t\\v\"", "(lax (string \"\\u0008\\u000c\\u000a\\u000d\\u0009\\u000b\"))"),
    ("lax \"\\0\"", "(lax (string \"\\u0000\"))"),
    ("lax \"\\x41\\u00e9\\u0042\"", "(lax (string \"A\u{E9}B\"))"),
    ("lax \"\\uD83D\\uDE00\"", "(lax (string \"\u{1F600}\"))"),
    ("lax \"\\a\\q\\$\"", "(lax (string \"aq$\"))"),
    ("lax \"a\\\nb\"", "(lax (string \"ab\"))"),
    ("lax \"a\\\r\nb\"", "(lax (string \"ab\"))"),
    ("lax \"a\\\rb\"", "(lax (string \"ab\"))"),
    ("lax \"a\\\u{2028}b\\\u{2029}c\"", "(lax (string \"abc\"))"),
    ("lax \"\u{E9}\u{1F600}\"", "(lax (string \"\u{E9}\u{1F600}\"))"),
    ("lax $.a", "(lax (member $ \"a\"))"),
    ("lax $.a.b", "(lax (member (member $ \"a\") \"b\"))"),
    ("lax $.\"a b\"", "(lax (member $ \"a b\"))"),
    ("lax $.'a.b'", "(lax (member $ \"a.b\"))"),
    ("lax $.\"\"", "(lax (member $ \"\"))"),
    ("lax $ . a", "(lax (member $ \"a\"))"),
    ("lax $.*", "(lax (member $ *))"),
    ("lax $._a1$b", "(lax (member $ \"_a1$b\"))"),
    ("lax $.\u{E9}t\u{E9}", "(lax (member $ \"\u{E9}t\u{E9}\"))"),
    ("lax $.\\u0061b", "(lax (member $ \"ab\"))"),
    ("lax $.n\\u0075ll", "(lax (member $ \"null\"))"),
    ("lax $\\u0061", "(lax $a)"),
    ("lax $$$", "(lax $$$)"),
    ("lax $.a\\u0062", "(lax (member $ \"ab\"))"),
    ("lax \\u0024.a", "(lax (member $ \"a\"))"),
    ("lax \\u0024x", "(lax $x)"),
    ("lax $.a\u{301}", "(lax (member $ \"a\u{301}\"))"),
    ("lax $.a\u{200C}b", "(lax (member $ \"a\u{200C}b\"))"),
    ("lax $.type", "(lax (member $ \"type\"))"),
    ("lax $.size.last.lax", "(lax (member (member (member $ \"size\") \"last\") \"lax\"))"),
    ("lax $.null.true.false", "(lax (member (member (member $ \"null\") \"true\") \"false\"))"),
    ("lax $.exists.is.unknown.starts.with.to.flag.like_regex", "(lax (member (member (member (member (member (member (member (member $ \"exists\") \"is\") \"unknown\") \"starts\") \"with\") \"to\") \"flag\") \"like_regex\"))"),
    ("lax $.datetime.decimal.number.string", "(lax (member (member (member (member $ \"datetime\") \"decimal\") \"number\") \"string\"))"),
    ("lax $.Type", "(lax (member $ \"Type\"))"),
    ("lax $.STRICT", "(lax (member $ \"STRICT\"))"),
    ("lax $[0]", "(lax (elements $ (integer 0)))"),
    ("lax $[*]", "(lax (elements $ *))"),
    ("lax $[ * ]", "(lax (elements $ *))"),
    ("lax $[0, 2 to 4, last]", "(lax (elements $ (integer 0) (to (integer 2) (integer 4)) last))"),
    ("lax $[last - 1 to last]", "(lax (elements $ (to (- last (integer 1)) last)))"),
    ("lax $[$i + 1]", "(lax (elements $ (+ $i (integer 1))))"),
    ("lax $[$.a[0]]", "(lax (elements $ (elements (member $ \"a\") (integer 0))))"),
    ("lax $[$[last]]", "(lax (elements $ (elements $ last)))"),
    ("lax $[1.5]", "(lax (elements $ (decimal(2, 1) 1.5)))"),
    ("lax $[0][1]", "(lax (elements (elements $ (integer 0)) (integer 1)))"),
    ("lax $.a[*].b", "(lax (member (elements (member $ \"a\") *) \"b\"))"),
    ("lax $[0 to\"a\"]", "(lax (elements $ (to (integer 0) (string \"a\"))))"),
    ("lax $.type()", "(lax (method $ type))"),
    ("lax $.size()", "(lax (method $ size))"),
    ("lax $.double()", "(lax (method $ double))"),
    ("lax $.ceiling()", "(lax (method $ ceiling))"),
    ("lax $.floor()", "(lax (method $ floor))"),
    ("lax $.abs()", "(lax (method $ abs))"),
    ("lax $.keyvalue()", "(lax (method $ keyvalue))"),
    ("lax $.bigint()", "(lax (method $ bigint))"),
    ("lax $.boolean()", "(lax (method $ boolean))"),
    ("lax $.date()", "(lax (method $ date))"),
    ("lax $.integer()", "(lax (method $ integer))"),
    ("lax $.number()", "(lax (method $ number))"),
    ("lax $.string()", "(lax (method $ string))"),
    ("lax $.decimal()", "(lax (method $ decimal()))"),
    ("lax $.decimal(5)", "(lax (method $ decimal(5)))"),
    ("lax $.decimal(5, 2)", "(lax (method $ decimal(5,2)))"),
    ("lax $.time()", "(lax (method $ time()))"),
    ("lax $.time(3)", "(lax (method $ time(3)))"),
    ("lax $.time_tz(0)", "(lax (method $ time_tz(0)))"),
    ("lax $.timestamp()", "(lax (method $ timestamp()))"),
    ("lax $.timestamp_tz(6)", "(lax (method $ timestamp_tz(6)))"),
    ("lax $.decimal(38, 38)", "(lax (method $ decimal(38,38)))"),
    ("lax $.decimal(1, 0)", "(lax (method $ decimal(1,0)))"),
    ("lax $.time(9)", "(lax (method $ time(9)))"),
    ("lax $ . size ( )", "(lax (method $ size))"),
    ("lax $.a.size().type()", "(lax (method (method (member $ \"a\") size) type))"),
    ("lax 1 + 2 * 3", "(lax (+ (integer 1) (* (integer 2) (integer 3))))"),
    ("lax (1 + 2) * 3", "(lax (* (+ (integer 1) (integer 2)) (integer 3)))"),
    ("lax 1 - 2 - 3", "(lax (- (- (integer 1) (integer 2)) (integer 3)))"),
    ("lax 8 / 4 / 2", "(lax (/ (/ (integer 8) (integer 4)) (integer 2)))"),
    ("lax 7 % 4 * 2", "(lax (* (% (integer 7) (integer 4)) (integer 2)))"),
    ("lax -1", "(lax (- (integer 1)))"),
    ("lax - - 1", "(lax (- (- (integer 1))))"),
    ("lax +$.a", "(lax (+ (member $ \"a\")))"),
    ("lax -$.a.b", "(lax (- (member (member $ \"a\") \"b\")))"),
    ("lax -$.a * 2", "(lax (* (- (member $ \"a\")) (integer 2)))"),
    ("lax 1 - -1", "(lax (- (integer 1) (- (integer 1))))"),
    ("lax 1-+1", "(lax (- (integer 1) (+ (integer 1))))"),
    ("lax $.a+1", "(lax (+ (member $ \"a\") (integer 1)))"),
    ("lax $.a-1", "(lax (- (member $ \"a\") (integer 1)))"),
    ("lax (1 + 2).abs()", "(lax (method (+ (integer 1) (integer 2)) abs))"),
    ("lax 1.5.abs()", "(lax (method (decimal(2, 1) 1.5) abs))"),
    ("lax 1..abs()", "(lax (method (decimal(1, 0) 1) abs))"),
    ("lax 1.e2", "(lax (double 100.0))"),
    ("lax $x.a", "(lax (member $x \"a\"))"),
    ("lax $ ? (@ > 1)", "(lax (filter $ (> @ (integer 1))))"),
    ("lax $?(@>1)", "(lax (filter $ (> @ (integer 1))))"),
    ("lax $ ? (@ == 1)", "(lax (filter $ (== @ (integer 1))))"),
    ("lax $ ? (@ != 1)", "(lax (filter $ (!= @ (integer 1))))"),
    ("lax $ ? (@ <> 1)", "(lax (filter $ (!= @ (integer 1))))"),
    ("lax $ ? (@ < 1)", "(lax (filter $ (< @ (integer 1))))"),
    ("lax $ ? (@ <= 1)", "(lax (filter $ (<= @ (integer 1))))"),
    ("lax $ ? (@ >= 1)", "(lax (filter $ (>= @ (integer 1))))"),
    ("lax $ ? (@.a + 1 == $.b * 2)", "(lax (filter $ (== (+ (member @ \"a\") (integer 1)) (* (member $ \"b\") (integer 2)))))"),
    ("lax $ ? (exists (@.a))", "(lax (filter $ (exists (member @ \"a\"))))"),
    ("lax $ ? (exists(@))", "(lax (filter $ (exists @)))"),
    ("lax $ ? (@ starts with \"ab\")", "(lax (filter $ (starts_with @ \"ab\")))"),
    ("lax $ ? (@ starts with $p)", "(lax (filter $ (starts_with @ $p)))"),
    ("lax $ ? ((@ > 1) is unknown)", "(lax (filter $ (is_unknown (> @ (integer 1)))))"),
    ("lax $ ? (!(@ > 1))", "(lax (filter $ (! (> @ (integer 1)))))"),
    ("lax $ ? (!exists(@.a))", "(lax (filter $ (! (exists (member @ \"a\")))))"),
    ("lax $ ? (@ > 1 && @ < 5)", "(lax (filter $ (&& (> @ (integer 1)) (< @ (integer 5)))))"),
    ("lax $ ? (@ < 1 || @ > 5)", "(lax (filter $ (|| (< @ (integer 1)) (> @ (integer 5)))))"),
    ("lax $ ? (@ == 1 || @ == 2 && @ == 3)", "(lax (filter $ (|| (== @ (integer 1)) (&& (== @ (integer 2)) (== @ (integer 3))))))"),
    ("lax $ ? ((@ == 1 || @ == 2) && @ == 3)", "(lax (filter $ (&& (|| (== @ (integer 1)) (== @ (integer 2))) (== @ (integer 3)))))"),
    ("lax $ ? (@ == 1 && @ == 2 && @ == 3)", "(lax (filter $ (&& (&& (== @ (integer 1)) (== @ (integer 2))) (== @ (integer 3)))))"),
    ("lax $ ? ((@ == 1))", "(lax (filter $ (== @ (integer 1))))"),
    ("lax $ ? (($.a) == 1)", "(lax (filter $ (== (member $ \"a\") (integer 1))))"),
    ("lax $ ? ((((@)) == 1))", "(lax (filter $ (== @ (integer 1))))"),
    ("lax $ ? (@ ? (@ > 1) == 2)", "(lax (filter $ (== (filter @ (> @ (integer 1))) (integer 2))))"),
    ("lax $.a ? (@.b == 1).c", "(lax (member (filter (member $ \"a\") (== (member @ \"b\") (integer 1))) \"c\"))"),
    ("lax $[*] ? (@[last] == 1)", "(lax (filter (elements $ *) (== (elements @ last) (integer 1))))"),
    ("lax $ ? (@.type() == \"number\")", "(lax (filter $ (== (method @ type) (string \"number\"))))"),
    ("lax $ ? (@ == null)", "(lax (filter $ (== @ null)))"),
    ("lax $ ? (true == @)", "(lax (filter $ (== (bool true) @)))"),
    ("lax $ ? (@.starts starts with \"a\")", "(lax (filter $ (starts_with (member @ \"starts\") \"a\")))"),
    ("lax $ ? (@ > 1) ? (@ < 5)", "(lax (filter (filter $ (> @ (integer 1))) (< @ (integer 5))))"),
    ("lax $.a ? (exists(@.b))[0]", "(lax (elements (filter (member $ \"a\") (exists (member @ \"b\"))) (integer 0)))"),
    ("lax $[$ ? (@ == last)]", "(lax (elements $ (filter $ (== @ last))))"),
    ("lax $[$.to to 1]", "(lax (elements $ (to (member $ \"to\") (integer 1))))"),
    ("lax $ ? (@.is == @.unknown)", "(lax (filter $ (== (member @ \"is\") (member @ \"unknown\"))))"),
];

const INVALID: &[(&str, u64)] = &[
    ("$", 0),
    ("", 0),
    ("LAX $", 0),
    ("Strict $", 0),
    ("lax", 3),
    ("lax $ $", 6),
    ("lax strict $", 4),
    ("lax @", 4),
    ("lax @.a", 4),
    ("lax last", 4),
    ("lax $.a[0] + last", 13),
    ("lax $ ? (@ == last)", 14),
    ("lax $[(@)]", 7),
    ("lax $ /* c */", 7),
    ("lax $ // c", 7),
    ("lax $;", 5),
    ("lax $.a = 1", 8),
    ("lax $.a === 1", 8),
    ("lax $.a ** 2", 9),
    ("lax $.**", 8),
    ("lax $.a{1}", 7),
    ("lax #", 4),
    ("lax $.a ~ 1", 8),
    ("lax 1--1", 5),
    ("lax --1", 4),
    ("lax $[1++1]", 7),
    ("lax $ ? (@ === 1)", 11),
    ("lax $ ? (@ !== 1)", 11),
    ("lax $ ? (@ << 1)", 11),
    ("lax $ ? (@ >>= 1)", 11),
    ("lax $ ? (@ <<= 1)", 11),
    ("lax $.a -= 1", 8),
    ("lax 01", 4),
    ("lax 01n", 4),
    ("lax 0b", 4),
    ("lax 00.5", 4),
    ("lax 1e", 4),
    ("lax 1e+", 4),
    ("lax 1x", 4),
    ("lax 0b12", 4),
    ("lax 0o9", 4),
    ("lax 0bad", 4),
    ("lax 1_", 4),
    ("lax 1__0", 4),
    ("lax 0_1", 4),
    ("lax 1_e2", 4),
    ("lax 0x", 4),
    ("lax 0xg", 4),
    ("lax 3in", 4),
    ("lax $[3to 5]", 6),
    ("lax 1\\u0061", 4),
    ("lax 1e400", 4),
    ("lax -1e400", 5),
    ("lax Infinity", 4),
    ("lax NaN", 4),
    ("lax \"abc", 4),
    ("lax 'abc", 4),
    ("lax \"a\nb\"", 4),
    ("lax \"\\1\"", 5),
    ("lax \"ab\\9\"", 7),
    ("lax \"\\01\"", 5),
    ("lax \"\\x4\"", 5),
    ("lax \"\\xZZ\"", 5),
    ("lax \"\\u12\"", 5),
    ("lax \"a\" \"b\"", 8),
    ("lax `a`", 4),
    ("lax $.1a", 5),
    ("lax $.5", 5),
    ("lax $.\\uD800", 6),
    ("lax $.\\u0041\\uD800", 12),
    ("lax $.-a", 6),
    ("lax $.\\u0031", 6),
    ("lax $.a\\u002D", 7),
    ("lax $.\\u0024a", 6),
    ("lax $.\\u004", 6),
    ("lax $.\u{1F600}", 6),
    ("lax $a\\u0020", 6),
    ("lax a", 4),
    ("lax $1", 5),
    ("lax $\\u0031", 5),
    ("lax $ a", 6),
    ("lax n\\u0075ll", 4),
    ("lax $.t\\u0079pe()", 15),
    ("lax 1.abs()", 4),
    ("lax $.a b", 8),
    ("lax $.", 6),
    ("lax $..a", 6),
    ("lax $.[0]", 6),
    ("lax .a", 4),
    ("lax $[]", 6),
    ("lax $[0,]", 8),
    ("lax $[,0]", 6),
    ("lax $[0 to]", 10),
    ("lax $[0 to 1 to 2]", 13),
    ("lax $[*, 0]", 7),
    ("lax $[0", 7),
    ("lax $.*.*.", 10),
    ("lax $[\"a\":1]", 9),
    ("lax $.type(1)", 11),
    ("lax $.size(", 11),
    ("lax $.decimal(1.5)", 14),
    ("lax $.decimal(1e2)", 14),
    ("lax $.decimal(-1)", 14),
    ("lax $.decimal(,2)", 14),
    ("lax $.decimal(1,)", 16),
    ("lax $.decimal(1, 2, 3)", 18),
    ("lax $.decimal(99999999999)", 14),
    ("lax $.decimal(0)", 14),
    ("lax $.decimal(39)", 14),
    ("lax $.decimal(5, 6)", 17),
    ("lax $.decimal(5, 0x1)", 17),
    ("lax $.time(10)", 11),
    ("lax $.timestamp_tz(10)", 19),
    ("lax $.time($p)", 11),
    ("lax $.time(1.)", 11),
    ("lax $.time(.5)", 11),
    ("lax $.timestamp(1, 2)", 17),
    ("lax $.datetime($p)", 15),
    ("lax $.ceiling(1)", 14),
    ("lax $.foo()", 9),
    ("lax $.Abs()", 9),
    ("lax $ ? @ > 1", 8),
    ("lax $ ? ()", 9),
    ("lax $ (@ > 1)", 6),
    ("lax $ ? (@)", 10),
    ("lax $ ? (1)", 10),
    ("lax $ ? (@.a)", 12),
    ("lax $ ? (true)", 13),
    ("lax $ ? (@ == 1 == 2)", 16),
    ("lax $ ? (@ < 1 < 2)", 15),
    ("lax $ ? (!@ == 1)", 10),
    ("lax $ ? (! @.a > 1)", 11),
    ("lax $ ? (@ = 1)", 11),
    ("lax $ ? (@ & @)", 11),
    ("lax $ ? (@ | @)", 11),
    ("lax $ ? (@ == 1 and @ == 2)", 16),
    ("lax $ ? (@ starts with 1)", 23),
    ("lax $ ? (@ starts with @)", 23),
    ("lax $ ? (@ starts with \"a\" + \"b\")", 27),
    ("lax $ ? (@ starts \"a\")", 18),
    ("lax $ ? (@ > 1 is unknown)", 15),
    ("lax $ ? ((@ > 1) is known)", 20),
    ("lax $ ? ((@ > 1) is not unknown)", 20),
    ("lax $ ? (exists @)", 16),
    ("lax $ ? (exists (@ > 1))", 19),
    ("lax $ ? (@ like_regex $p)", 22),
    ("lax $ ? (@ like_regex \"a\" flag)", 30),
    ("lax $ ? (@ > 1) == 1", 16),
    ("lax $ == 1", 6),
    ("lax $ && $", 6),
    ("lax !$", 4),
    ("lax exists($)", 4),
    ("lax $ ? (EXISTS(@))", 9),
];

/// The 33 `<SQL/JSON key word>`s of SQL:2023 §9.45.
const KEY_WORDS: &[&str] = &[
    "abs",
    "bigint",
    "boolean",
    "ceiling",
    "date",
    "datetime",
    "decimal",
    "double",
    "exists",
    "false",
    "flag",
    "floor",
    "integer",
    "is",
    "keyvalue",
    "last",
    "lax",
    "like_regex",
    "null",
    "number",
    "size",
    "starts",
    "strict",
    "string",
    "time",
    "time_tz",
    "timestamp",
    "timestamp_tz",
    "to",
    "true",
    "type",
    "unknown",
    "with",
];

#[test]
fn reads_a_valid_path() {
    for (path, expected) in VALID {
        assert_eq!(printed(path), *expected, "{path:?}");
    }
}

#[test]
fn rejects_an_invalid_path_at_its_position() {
    let mut failures = Vec::new();
    for (path, position) in INVALID {
        match read(path) {
            Err(PathError::InvalidJsonPath {
                offset: Some(o), ..
            }) if o == *position => {}
            other => failures.push(format!("{path:?}: expected {position}, got {other:?}")),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_syntax_error_message_names_the_1_based_character() {
    assert_eq!(
        message("lax $.a]"),
        "Unexpected ']' at character 8 of the SQL/JSON path"
    );
    assert_eq!(
        message("lax $."),
        "The path ends unexpectedly at character 7 of the SQL/JSON path"
    );
}

#[test]
fn positions_count_code_points_not_utf16_units() {
    // U+1F600 is two UTF-16 units but one character.
    assert_eq!(syntax_error("lax $.\"\u{1F600}\" ]").1, 10);
    assert_eq!(syntax_error("lax \"\u{1F600}\\9\"").1, 6);
}

/// The FEATURE_NAME of a FEATURE_NOT_SUPPORTED path.
fn feature(path: &str) -> String {
    match read(path) {
        Err(PathError::FeatureNotSupported { feature, .. }) => feature.to_string(),
        other => panic!("{path:?}: {other:?}"),
    }
}

const LIKE_REGEX: &str = "like_regex in an SQL/JSON path";
const DATETIME: &str = "the .datetime() item method in an SQL/JSON path";

#[test]
fn like_regex_and_datetime_parse_but_are_not_supported_yet() {
    for (path, name) in [
        ("lax $ ? (@ like_regex \"a.*\")", LIKE_REGEX),
        ("lax $ ? (@ like_regex \"a\" flag \"i\")", LIKE_REGEX),
        ("lax $.datetime()", DATETIME),
        ("lax $.datetime(\"YYYY-MM-DD\")", DATETIME),
        // The first of two is reported
        ("lax $.datetime() ? (@ like_regex \"a\")", DATETIME),
        ("lax $ ? (@ like_regex \"a\").datetime()", LIKE_REGEX),
    ] {
        assert_eq!(feature(path), name, "{path:?}");
    }
}

/// Each feature's name, and paths that use it.
const LATER_FEATURES: &[(&str, &[&str])] = &[
    (
        "a binary or octal numeric literal",
        &["lax 0b101", "lax 0B1", "lax 0o17", "lax 0O7"],
    ),
    ("a BigInt literal", &["lax 10n", "lax 0n", "lax 0xFFn"]),
    (
        "a numeric separator",
        &[
            "lax 1_000",
            "lax 1_0.5",
            "lax 1.5_1",
            "lax 1e1_0",
            "lax .5_1",
            "lax 0x1_F",
            "lax $[1_0]",
        ],
    ),
    (
        "a \\u{...} escape in a string literal",
        &["lax \"\\u{41}\"", "lax '\\u{1F600}'"],
    ),
    (
        "a raw U+2028 or U+2029 in a string literal",
        &["lax \"a\u{2028}b\"", "lax 'a\u{2029}b'"],
    ),
    (
        "a \\u{...} escape in an identifier",
        &["lax $.\\u{61}", "lax $.a\\u{62}"],
    ),
    (
        "a character outside the Basic Multilingual Plane in an identifier",
        &["lax $.a\u{1D400}", "lax $.\u{1D400}", "lax $\u{1D400}"],
    ),
];

/// IA039: lexical features of ECMAScript editions after 5.1, by the names PLK gives them.
#[test]
fn lexical_features_of_later_ecmascript_editions_are_not_supported_yet() {
    for (name, paths) in LATER_FEATURES {
        for path in *paths {
            assert_eq!(
                feature(path),
                format!("{name} in an SQL/JSON path (a later ECMAScript edition than 5.1)"),
                "{path:?}"
            );
        }
    }
}

#[test]
fn a_lone_surrogate_in_a_string_literal_is_not_supported_yet_as_in_json_text() {
    for path in [
        "lax \"\\uD800\"",
        "lax $.\"a\\uDC00\"",
        "lax \"\\uDE00\\uD83D\"",
    ] {
        assert_eq!(
            feature(path),
            "a lone surrogate in an SQL/JSON path string literal",
            "{path:?}"
        );
    }
}

#[test]
fn a_syntax_error_anywhere_wins_over_a_deferred_form() {
    assert_eq!(syntax_error("lax $.datetime() + last").1, 19);
    assert_eq!(syntax_error("lax $ ? (@ like_regex \"a\") + @").1, 29);
    let deep = format!("lax $.datetime(){}", ".a".repeat(MAX_DEPTH));
    assert_eq!(code(&deep), PathErrorCode::JsonLimitExceeded);
}

#[test]
fn a_deferred_form_is_still_a_syntax_error_when_the_rest_is_invalid() {
    syntax_error("lax $ ? (@ like_regex 1)");
    syntax_error("lax $.datetime(1)");
}

/// §9.45 SR 2d: there are no reserved words, so each `<SQL/JSON key word>` is also a key name.
#[test]
fn every_key_word_is_a_key_name_after_a_period() {
    for k in KEY_WORDS {
        assert_eq!(
            printed(&format!("lax $.{k}.{k}")),
            format!("(lax (member (member $ \"{k}\") \"{k}\"))")
        );
        assert_eq!(
            printed(&format!("strict $ ? (@.{k} == 1)")),
            format!("(strict (filter $ (== (member @ \"{k}\") (integer 1))))")
        );
    }
}

#[test]
fn every_key_word_but_to_ends_an_operand() {
    // PLK's `endsOperand` treats a key word as the end of an operand, so the first "-" after one is binary and
    // only the 64 after it count toward the nesting limit. "to" comes before an operand, so PLK counts the first
    // "-" after it too, even as the key name in `$.to`.
    for k in KEY_WORDS {
        let path = format!("lax $.{k}{} 1", " -".repeat(MAX_NESTING + 1));
        if *k == "to" {
            assert_eq!(code(&path), PathErrorCode::JsonLimitExceeded, "{path}");
        } else {
            assert!(read(&path).is_ok(), "{path}");
        }
    }
}

#[test]
fn collects_the_named_variables() {
    let p = compile(
        "lax $x[$y] ? (@ starts with $z && @ == $x)",
        &["z", "y", "x"],
    )
    .expect("compiles");
    let vars: Vec<&str> = p.variables().iter().map(|v| &**v).collect();
    assert_eq!(vars, ["x", "y", "z"]);
    assert!(compile("lax $.a", &[])
        .expect("compiles")
        .variables()
        .is_empty());
}

#[test]
fn nesting_up_to_the_limit_is_accepted_on_a_512_kb_thread_stack() {
    let n = MAX_NESTING;
    on_small_stack(512, move || {
        printed(&format!("lax {}${}", "(".repeat(n), ")".repeat(n)));
        printed(&format!("lax {}1", "- ".repeat(n)));
        printed(&format!("lax ${}{}", "[$".repeat(n), "]".repeat(n)));
        printed(&format!(
            "lax ${}{}",
            " ? (exists(@".repeat(n / 2),
            "))".repeat(n / 2)
        ));
        printed(&format!(
            "lax $ ? ({}@ == 1{}",
            "!(".repeat(n - 2),
            ")".repeat(n - 1)
        ));
    });
}

#[test]
fn nesting_beyond_the_limit_is_a_limit_error_not_a_stack_overflow() {
    let n = MAX_NESTING + 1;
    let limit = |path: &str| match read(path) {
        Err(PathError::JsonLimitExceeded { limit, max, .. }) => {
            assert_eq!((limit, max), (PathLimit::Nesting, 64), "{}", &path[..20]);
        }
        other => panic!("{}: {other:?}", &path[..20]),
    };
    // A "-" after a multiplication "*" is a prefix operator, so it counts.
    limit(&format!("lax 1 * {}1", "- ".repeat(n)));
    // So is a "-" after "to", which comes before an operand.
    limit(&format!("lax $[1 to {}1]", "- ".repeat(n - 1)));
    limit(&format!("lax {}${}", "(".repeat(n), ")".repeat(n)));
    limit(&format!("lax {}1", "- ".repeat(n)));
    limit(&format!("lax ${}{}", "[$".repeat(n), "]".repeat(n)));
    limit(&format!(
        "lax $ ? ({}@ == 1{}",
        "!(".repeat(n),
        ")".repeat(n + 1)
    ));
    // Unbalanced input is still rejected without overflowing the stack.
    limit(&format!("lax {}", "(".repeat(100_000)));
}

#[test]
fn a_long_chain_is_a_depth_error_not_a_stack_overflow() {
    // At the limit, reading and printing the path fit a 256 KB stack.
    on_small_stack(256, || {
        printed(&format!("lax ${}", ".a".repeat(MAX_DEPTH - 1)));
        printed(&format!("lax 1{}", " + 1".repeat((MAX_DEPTH - 1) / 2)));
    });
    let depth = |path: &str| match read(path) {
        Err(PathError::JsonLimitExceeded { limit, max, .. }) => {
            assert_eq!((limit, max), (PathLimit::Depth, 256));
        }
        other => panic!("{}: {other:?}", &path[..20]),
    };
    depth(&format!("lax ${}", ".a".repeat(MAX_DEPTH)));
    on_small_stack(256, move || {
        depth(&format!("lax 1{}", " + 1".repeat(100_000)))
    });
}

#[test]
fn an_error_message_quotes_only_an_escaped_preview_of_the_path() {
    let m = message(&format!("lax $ \"{}\"", "x".repeat(400_000)));
    assert!(m.len() < 200, "{}", &m[..200]);
    assert_eq!(
        message("lax \u{1}"),
        "Unexpected character '\\u0001' at character 5 of the SQL/JSON path"
    );
    assert_eq!(
        message("lax $ 'a'"),
        "Unexpected '\\'a\\'' at character 7 of the SQL/JSON path"
    );
}

#[test]
fn a_limit_or_unsupported_feature_is_a_compile_error() {
    assert_eq!(
        code(&format!("lax {}", "(".repeat(100))),
        PathErrorCode::JsonLimitExceeded
    );
    assert_eq!(
        code(&format!("lax {}", "1".repeat(1_001))),
        PathErrorCode::JsonLimitExceeded
    );
    assert_eq!(
        code("lax $ ? (@ like_regex \"a\")"),
        PathErrorCode::FeatureNotSupported
    );
    assert_eq!(code("lax 0b1"), PathErrorCode::FeatureNotSupported);
}

#[test]
fn a_long_identifier_or_string_is_read_in_linear_time() {
    let n = 400_000;
    let start = std::time::Instant::now();
    printed(&format!("lax $.{}", "a".repeat(n)));
    printed(&format!("lax \"{}\"", "\\n".repeat(n)));
    assert!(start.elapsed().as_secs() < 30);
}

#[test]
fn a_numeric_literal_at_the_length_limit_is_read() {
    let n = partiql_json::path::MAX_NUMBER_LENGTH;
    assert!(printed(&format!("lax {}", "1".repeat(n))).starts_with("(lax (decimal(1000, 0) 111"));
    // PLK reads `0x` and 998 `f`s as a DECIMAL of 1,203 digits, which a DECIMAL item can't hold (see the header).
    assert_eq!(
        code(&format!("lax 0x{}", "f".repeat(n - 2))),
        PathErrorCode::JsonLimitExceeded
    );
    assert!(printed(&format!("lax 0x{}", "f".repeat(830))).starts_with("(lax (decimal(1000, 0) "));
    assert_eq!(
        code(&format!("lax 0x{}", "f".repeat(831))),
        PathErrorCode::JsonLimitExceeded
    );
}

#[test]
fn a_long_numeric_literal_with_separators_is_a_limit_error_not_a_stack_overflow() {
    on_small_stack(512, || {
        match read(&format!("lax 1{}", "_1".repeat(100_000))) {
            Err(e) => {
                assert_eq!(e.code(), PathErrorCode::JsonLimitExceeded);
                assert_eq!(e.limit().map(PathLimit::name), Some("path number length"));
            }
            Ok(p) => panic!("{p:?}"),
        }
    });
    assert_eq!(
        code(&format!("lax 1{}", "_1".repeat(500))),
        PathErrorCode::JsonLimitExceeded
    );
}

#[test]
fn a_numeric_literal_too_long_for_the_json_text_limit_is_a_limit_error() {
    assert_eq!(
        code(&format!("lax {}", "1".repeat(1_001))),
        PathErrorCode::JsonLimitExceeded
    );
    assert_eq!(
        code(&format!("lax 0x{}", "f".repeat(1_000))),
        PathErrorCode::JsonLimitExceeded
    );
}
