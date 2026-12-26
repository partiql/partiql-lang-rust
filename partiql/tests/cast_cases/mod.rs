//! The `CAST` cases both evaluators run: the tree-walking evaluator in `partiql/tests/cast.rs`
//! and the VM in `partiql-vm/tests/vm_tests.rs`, so that their two cast tables agree.
//!
//! Each `(cast, expected)`: the cast evaluates, in both modes, to what the expression
//! `expected` evaluates to; an `expected` of `MISSING` is a cast that fails, an error in strict
//! mode, except in [`NULL_AND_MISSING`], where it is the cast of MISSING.

pub type Cases = &'static [(&'static str, &'static str)];

/// Every group of cases, by name.
pub const ALL: [(&str, Cases); 8] = [
    ("numbers", NUMBERS),
    ("booleans", BOOLEANS),
    ("strings", STRINGS),
    ("datetimes", DATETIMES),
    ("text to datetimes", TEXT_TO_DATETIMES),
    ("null and missing", NULL_AND_MISSING),
    ("collections and structs", COLLECTIONS),
    ("any", ANY),
];

pub const NUMBERS: Cases = &[
    ("CAST(true AS INT)", "1"),
    ("CAST(false AS BIGINT)", "0"),
    ("CAST(1.5 AS INT)", "2"),
    ("CAST(-1.5 AS INT)", "-2"),
    ("CAST(`1.5e0` AS INT)", "2"),
    ("CAST(`-0.9e0` AS SMALLINT)", "-1"),
    ("CAST(32767 AS SMALLINT)", "32767"),
    ("CAST(32768 AS SMALLINT)", "MISSING"),
    ("CAST(2147483648 AS INTEGER)", "MISSING"),
    ("CAST(2147483648 AS BIGINT)", "2147483648"),
    ("CAST('01' AS INT)", "1"),
    ("CAST('-0x0A' AS INT)", "-10"),
    ("CAST('+0b10' AS INT4)", "2"),
    ("CAST(' 12 ' AS INT)", "12"),
    ("CAST('1_000' AS INT)", "1000"),
    ("CAST('2.5' AS INT)", "2"),
    ("CAST('2e10' AS INT)", "MISSING"),
    ("CAST('00xA' AS INT)", "MISSING"),
    ("CAST('hello' AS INT)", "MISSING"),
    ("CAST('' AS INT)", "MISSING"),
    ("CAST(5 AS DECIMAL)", "5."),
    // Without a precision and scale, DECIMAL and NUMERIC have scale 0.
    ("CAST('1.25' AS NUMERIC)", "1."),
    ("CAST(2.5 AS DECIMAL)", "3."),
    ("CAST(-2.5 AS DECIMAL)", "-3."),
    ("CAST(`2.5e0` AS DECIMAL)", "3."),
    ("CAST(true AS DEC)", "1."),
    ("CAST(2 AS DOUBLE PRECISION)", "`2e0`"),
    ("CAST('1.5' AS FLOAT)", "`1.5e0`"),
    ("CAST(1.5 AS REAL)", "`1.5e0`"),
    ("CAST(`1e300` AS REAL)", "MISSING"),
    ("CAST(`1e300` AS DOUBLE PRECISION)", "`1e300`"),
    // A huge exponent, and number text beyond the digits of a decimal, read as numbers.
    ("CAST('0d999999999999999999' AS INT)", "0"),
    ("CAST('0d-99999999' AS INT)", "0"),
    ("CAST('1d-99999999' AS INT)", "0"),
    ("CAST('1d30' AS INT)", "MISSING"),
    ("CAST('1d999999999999999999' AS INT)", "MISSING"),
    ("CAST('0.000000000000000000000000000001' AS INT)", "0"),
    (
        "CAST('3.14159265358979323846264338327950288' AS DOUBLE PRECISION)",
        "`3.141592653589793e0`",
    ),
    (
        "CAST('123456789012345678901234567890123456789' AS DOUBLE PRECISION)",
        "`1.2345678901234568e38`",
    ),
    ("CAST('1e400' AS DOUBLE PRECISION)", "MISSING"),
    ("CAST('1e400' AS INT)", "MISSING"),
    (
        "CAST(CAST(CAST('+inf' AS DOUBLE PRECISION) AS STRING) AS DOUBLE PRECISION)",
        "`+inf`",
    ),
    ("CAST(CAST('-inf' AS DOUBLE PRECISION) AS STRING)", "'-inf'"),
    // FLOAT is REAL.
    ("CAST(0.5 AS FLOAT)", "`0.5e0`"),
    ("CAST(`1e300` AS FLOAT)", "MISSING"),
    ("CAST([1] AS INT)", "MISSING"),
    ("CAST({'a': 1} AS INT)", "MISSING"),
    ("CAST(<<1>> AS INT)", "MISSING"),
    // DECIMAL and NUMERIC without a precision are DECIMAL(38, 0): a number is rounded to
    // scale 0 half away from zero, as the reference cast semantics round a decimal to its
    // scale. An integer type rounds half to even instead, as the conformance cases pin.
    ("CAST(1.25 AS DECIMAL)", "1."),
    ("CAST(1.5 AS DECIMAL)", "2."),
    ("CAST(0.5 AS NUMERIC)", "1."),
    ("CAST(0.5 AS INT)", "0"),
    // The decimal of both evaluators has 96 bits (about 28 digits).
    ("CAST('1d28' AS DECIMAL)", "10000000000000000000000000000."),
    ("CAST('1d29' AS DECIMAL)", "MISSING"),
    ("CAST(`1e29` AS DECIMAL)", "MISSING"),
    // Float text (an `e` exponent) reads as a float, which then converts as a float does:
    // `'2e10'` is not an INT because it is out of range, and is a BIGINT.
    ("CAST('2e1' AS INT)", "20"),
    ("CAST('2.5e0' AS BIGINT)", "2"),
    ("CAST('2e10' AS BIGINT)", "20000000000"),
    // Ion's `null` text reads as NULL for a number target, as `CAST(NULL AS INT)` is NULL.
    ("CAST('null' AS INT)", "NULL"),
    ("CAST(' null.int ' AS DECIMAL)", "NULL"),
    ("CAST('null' AS DOUBLE PRECISION)", "NULL"),
    ("CAST('null.foo' AS INT)", "MISSING"),
    // Hexadecimal or binary digits beyond a 128-bit integer read as the nearest float, as
    // decimal digits do.
    (
        "CAST('0x7FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF' AS DOUBLE PRECISION)",
        "`4.3556142965880123e40`",
    ),
    (
        concat!(
            "CAST('-0b1' || '0000000000000000000000000000000000000000000000000000000000000000'",
            " || '0000000000000000000000000000000000000000000000000000000000000000'",
            " AS DOUBLE PRECISION)",
        ),
        "`-3.402823669209385e38`",
    ),
    (
        "CAST('0x7FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF' AS INT)",
        "MISSING",
    ),
    ("CAST('\u{a0}1' AS INT)", "MISSING"),
    ("CAST(2147483648 AS INT)", "MISSING"),
    ("CAST('+0b10' AS INT)", "2"),
    // An Ion string literal is text.
    ("CAST(`\"100\"` AS INT)", "100"),
    ("CAST('1.5' AS REAL)", "`1.5e0`"),
    // Text that is no Ion number (with `''`, `'00xA'` and `'null.foo'` above).
    ("CAST('-' AS INT)", "MISSING"),
    ("CAST('+' AS INT)", "MISSING"),
    ("CAST('abc' AS INT)", "MISSING"),
    ("CAST('00b10' AS INT)", "MISSING"),
    ("CAST('0x' AS INT)", "MISSING"),
    ("CAST('1__0' AS INT)", "MISSING"),
    ("CAST('_1' AS INT)", "MISSING"),
    ("CAST('1_' AS INT)", "MISSING"),
    ("CAST('1.5.5' AS INT)", "MISSING"),
    ("CAST('1e' AS INT)", "MISSING"),
    ("CAST('1d+' AS INT)", "MISSING"),
    ("CAST('1 2' AS INT)", "MISSING"),
    ("CAST('.5' AS INT)", "MISSING"),
    ("CAST('123456A' AS INT)", "MISSING"),
    ("CAST('0x1G' AS INT)", "MISSING"),
    ("CAST('--1' AS INT)", "MISSING"),
    ("CAST('1e5d' AS INT)", "MISSING"),
];

pub const BOOLEANS: Cases = &[
    ("CAST(0 AS BOOL)", "false"),
    ("CAST(-3 AS BOOLEAN)", "true"),
    ("CAST(0.0 AS BOOL)", "false"),
    ("CAST(`2e0` AS BOOL)", "true"),
    ("CAST(' TRUE ' AS BOOL)", "true"),
    ("CAST(' TRUE ' AS BOOLEAN)", "true"),
    ("CAST('false' AS BOOL)", "false"),
    ("CAST('yes' AS BOOL)", "MISSING"),
    // Only Ion's white space is trimmed, as for numbers.
    ("CAST('\u{a0}true' AS BOOL)", "MISSING"),
    ("CAST('\ttrue\n' AS BOOL)", "true"),
    ("CAST(true AS BOOL)", "true"),
    // A float that is not 0 is true, NaN and the infinities too, as `NaN != 0` holds.
    ("CAST(`nan` AS BOOL)", "true"),
    ("CAST(`-inf` AS BOOL)", "true"),
    ("CAST(`-0e0` AS BOOL)", "false"),
    // Ion's `null` text is no boolean: only `true` and `false` are.
    ("CAST('null' AS BOOL)", "MISSING"),
];

pub const STRINGS: Cases = &[
    ("CAST(12 AS STRING)", "'12'"),
    ("CAST(1.25 AS STRING)", "'1.25'"),
    ("CAST(true AS STRING)", "'true'"),
    ("CAST('abc' AS VARCHAR(10))", "'abc'"),
    ("CAST('abc' AS VARCHAR(2))", "'ab'"),
    ("CAST(123 AS CHARACTER VARYING(2))", "'12'"),
    // Without a length, CHAR and VARCHAR have length 1.
    ("CAST('abc' AS VARCHAR)", "'a'"),
    ("CAST('abc' AS CHAR)", "'a'"),
    ("CAST('ab' AS CHAR(4))", "'ab  '"),
    ("CAST('abcd' AS CHARACTER(2))", "'ab'"),
    // A CHAR longer than 1048576 characters is not supported.
    ("CAST('a' AS CHAR(1048577))", "MISSING"),
    ("CAST('abc' AS VARCHAR(2147483647))", "'abc'"),
    ("CAST([1] AS STRING)", "MISSING"),
    // Text, `null` too, is kept as text.
    ("CAST('null' AS STRING)", "'null'"),
];

pub const DATETIMES: Cases = &[
    // A datetime (here from an Ion literal: the older planner does not lower datetime
    // literals) keeps the parts the target has; its text is ISO 8601, with its UTC
    // offset if it has one. An Ion timestamp with an offset is a TIMESTAMP WITH TIME ZONE,
    // one with the unknown offset `-00:00` or only a date a TIMESTAMP.
    (
        "CAST(`2020-01-02T03:04:05+01:00` AS STRING)",
        "'2020-01-02T03:04:05+01:00'",
    ),
    (
        "CAST(`2020-01-02T03:04:05Z` AS STRING)",
        "'2020-01-02T03:04:05Z'",
    ),
    (
        "CAST(`2020-01-02T03:04:05-00:00` AS STRING)",
        "'2020-01-02T03:04:05'",
    ),
    ("CAST(`2020-01-02T` AS STRING)", "'2020-01-02T00:00:00'"),
    (
        "CAST(`2020-01-02T03:04:05+01:00` AS VARCHAR(10))",
        "'2020-01-02'",
    ),
    (
        "CAST(CAST(`2020-01-02T03:04:05+01:00` AS DATE) AS STRING)",
        "'2020-01-02'",
    ),
    (
        "CAST(CAST(`2020-01-02T03:04:05-00:00` AS DATE) AS STRING)",
        "'2020-01-02'",
    ),
    (
        "CAST(CAST(`2020-01-02T03:04:05+01:00` AS TIME) AS STRING)",
        "'03:04:05'",
    ),
    (
        "CAST(CAST(`2020-01-02T03:04:05-00:00` AS TIME) AS STRING)",
        "'03:04:05'",
    ),
    (
        "CAST(CAST(`2020-01-02T03:04:05+01:00` AS TIMESTAMP) AS STRING)",
        "'2020-01-02T03:04:05'",
    ),
    (
        "CAST(CAST(`2020-01-02T03:04:05-00:00` AS TIMESTAMP WITH TIME ZONE) AS STRING)",
        "'2020-01-02T03:04:05Z'",
    ),
    (
        "CAST(CAST(`2020-01-02T03:04:05+01:00` AS TIMESTAMP WITH TIME ZONE) AS STRING)",
        "'2020-01-02T03:04:05+01:00'",
    ),
    // A date is the midnight that starts it.
    (
        "CAST(CAST(CAST(`2020-01-02T03:04:05Z` AS DATE) AS TIMESTAMP) AS STRING)",
        "'2020-01-02T00:00:00'",
    ),
    (
        "CAST(CAST(CAST(`2020-01-02T03:04:05Z` AS DATE) AS TIMESTAMP WITH TIME ZONE) AS STRING)",
        "'2020-01-02T00:00:00Z'",
    ),
    // A time has no date.
    (
        "CAST(CAST(`2020-01-02T03:04:05Z` AS TIME) AS DATE)",
        "MISSING",
    ),
    (
        "CAST(CAST(`2020-01-02T03:04:05Z` AS TIME) AS TIMESTAMP)",
        "MISSING",
    ),
    ("CAST(`2020-01-02T03:04:05Z` AS INT)", "MISSING"),
    ("CAST(`2020-01-02T03:04:05Z` AS BOOL)", "MISSING"),
    // Numbers do not convert to datetimes.
    ("CAST(1 AS DATE)", "MISSING"),
    ("CAST(true AS TIMESTAMP)", "MISSING"),
];

/// Text to a datetime: SQL:2023 part 2, 6.13 GR 14, 16, 18 and 19.
pub const TEXT_TO_DATETIMES: Cases = &[
    ("CAST(CAST('2020-02-29' AS DATE) AS STRING)", "'2020-02-29'"),
    (
        "CAST(CAST('  2020-02-29 ' AS DATE) AS STRING)",
        "'2020-02-29'",
    ),
    (
        "CAST('2020-02-29' AS DATE) < CAST('2020-03-01' AS DATE)",
        "TRUE",
    ),
    ("CAST(CAST('03:04:05' AS TIME) AS STRING)", "'03:04:05'"),
    (
        "CAST(CAST(' 03:04:05.120 ' AS TIME) AS STRING)",
        "'03:04:05.12'",
    ),
    (
        "CAST(CAST('2020-01-02 03:04:05.12' AS TIMESTAMP) AS STRING)",
        "'2020-01-02T03:04:05.12'",
    ),
    (
        "CAST(CAST('2020-01-02 03:04:05.12+01:30' AS TIMESTAMP WITH TIME ZONE) AS STRING)",
        "'2020-01-02T03:04:05.12+01:30'",
    ),
    // A target without a time zone keeps the local time.
    (
        "CAST(CAST('03:04:05+01:00' AS TIME) AS STRING)",
        "'03:04:05'",
    ),
    (
        "CAST(CAST('2020-01-02 03:04:05-01:00' AS TIMESTAMP) AS STRING)",
        "'2020-01-02T03:04:05'",
    ),
    // Text without an offset is in UTC.
    (
        "CAST(CAST('2020-01-02 03:04:05' AS TIMESTAMP WITH TIME ZONE) AS STRING)",
        "'2020-01-02T03:04:05Z'",
    ),
    // `T` and `Z`, as a cast to text writes them.
    (
        "CAST(CAST('2020-01-02T03:04:05Z' AS TIMESTAMP WITH TIME ZONE) AS STRING)",
        "'2020-01-02T03:04:05Z'",
    ),
    (
        "CAST(CAST('2020-01-02T03:04:05Z' AS TIMESTAMP) AS STRING)",
        "'2020-01-02T03:04:05'",
    ),
    ("CAST(CAST('03:04:05Z' AS TIME) AS STRING)", "'03:04:05'"),
    // The years are 1 to 9999, and `-00:00` is an offset, as in SQL. A literal has neither rule.
    ("CAST(CAST('0001-01-01' AS DATE) AS STRING)", "'0001-01-01'"),
    ("CAST('0000-01-01' AS DATE)", "MISSING"),
    ("CAST('0000-12-31 23:59:59' AS TIMESTAMP)", "MISSING"),
    (
        "CAST(CAST('2020-01-02 03:04:05-00:00' AS TIMESTAMP WITH TIME ZONE) AS STRING)",
        "'2020-01-02T03:04:05Z'",
    ),
    (
        "CAST(CAST('10:00:00-00:00' AS TIME) AS STRING)",
        "'10:00:00'",
    ),
    // Text that is not a date, or not one of the calendar
    ("CAST('' AS DATE)", "MISSING"),
    ("CAST('abc' AS DATE)", "MISSING"),
    ("CAST('2023-02-29' AS DATE)", "MISSING"),
    ("CAST('2023-13-01' AS DATE)", "MISSING"),
    ("CAST('2023-1-1' AS DATE)", "MISSING"),
    ("CAST('02020-01-01' AS DATE)", "MISSING"),
    ("CAST('2020-01-02\t' AS DATE)", "MISSING"),
    ("CAST('2020-01-02 03:04:05' AS DATE)", "MISSING"),
    ("CAST('DATE ''2020-01-02''' AS DATE)", "MISSING"),
    ("CAST('24:00:00' AS TIME)", "MISSING"),
    ("CAST('03:60:00' AS TIME)", "MISSING"),
    ("CAST('03:04:60' AS TIME)", "MISSING"),
    ("CAST('03:04' AS TIME)", "MISSING"),
    ("CAST('03:04:05.' AS TIME)", "MISSING"),
    ("CAST('03:04:05+18:01' AS TIME)", "MISSING"),
    ("CAST('03:04:05z' AS TIME)", "MISSING"),
    ("CAST('2020-01-02 03:04:05' AS TIME)", "MISSING"),
    ("CAST('2020-01-02' AS TIMESTAMP)", "MISSING"),
    ("CAST('2020-01-02 ' AS TIMESTAMP)", "MISSING"),
    ("CAST('2020-01-02  03:04:05' AS TIMESTAMP)", "MISSING"),
    ("CAST('2020-01-02t03:04:05' AS TIMESTAMP)", "MISSING"),
    ("CAST('2020-02-30 03:04:05' AS TIMESTAMP)", "MISSING"),
    ("CAST('2020-01-0\u{e9} 3:04:05' AS TIMESTAMP)", "MISSING"),
];

pub const NULL_AND_MISSING: Cases = &[
    ("CAST(NULL AS INT)", "NULL"),
    ("CAST(NULL AS VARCHAR(3))", "NULL"),
    ("CAST(NULL AS ANY)", "NULL"),
    ("CAST(NULL AS DATE)", "NULL"),
    ("CAST(NULL AS TIMESTAMP WITH TIME ZONE)", "NULL"),
    ("CAST(MISSING AS INT)", "MISSING"),
    ("CAST(MISSING AS STRING)", "MISSING"),
    ("CAST(MISSING AS TIME)", "MISSING"),
];

pub const COLLECTIONS: Cases = &[
    ("CAST([1, 2] AS BAG)", "<<1, 2>>"),
    ("CAST(<<1>> AS LIST)", "[1]"),
    ("CAST([1, 2] AS LIST)", "[1, 2]"),
    ("CAST({'a': 1} AS STRUCT)", "{'a': 1}"),
    ("CAST({'a': 1} AS TUPLE)", "{'a': 1}"),
    ("CAST([1] AS STRUCT)", "MISSING"),
    ("CAST({'a': 1} AS BAG)", "MISSING"),
    ("CAST('a' AS LIST)", "MISSING"),
];

pub const ANY: Cases = &[
    // A SQL SELECT subquery operand is coerced to its single value.
    ("CAST((SELECT a FROM <<{'a': '7'}>>) AS INT)", "7"),
    ("CAST(1 AS ANY)", "1"),
    ("CAST('a' AS ANY)", "'a'"),
    ("CAST([1] AS ANY)", "[1]"),
];
