//! PLK's numeric tests, ported, and property tests against an arbitrary-precision oracle.
//!
//! Expected values are copied from PLK 1.9.0's tests, or were computed by PLK's own operators with
//! `tests/plk-oracle/PlkNumberOracle.java`. A number renders as PLK's `JsonPathEvaluatorTest.render` writes it
//! (`JsonPathEvaluatorTest.kt:38-53`): `7`, `7L`, `3.500000000000d13,12` and `2.0e`.

use std::cmp::Ordering;

use num_bigint::BigInt;
use num_traits::{Signed, Zero};
use partiql_json_item::JsonBuilder;

use super::int::FORCE_BIG;
use super::*;

/// A path literal, typed as `JsonTextParser.kt:88-101` types a JSON number: DOUBLE with an exponent, DECIMAL with
/// a fraction, and otherwise INTEGER, BIGINT or DECIMAL by size. A leading `-` negates, as unary minus does.
fn lit(text: &str) -> Num {
    if let Some(rest) = text.strip_prefix('-') {
        return lit(rest).negate(&mut Meter::new()).expect("negates");
    }
    if text.contains(['e', 'E']) {
        return Num::double(text.parse().expect("a double")).expect("finite");
    }
    if let Some((int, frac)) = text.split_once('.') {
        let digits = format!("{int}{frac}");
        let u: BigInt = digits.parse().expect("digits");
        let precision = u.to_string().len() as i64;
        return Num::Dec(Dec::from_bigint(u, frac.len() as i64, precision).expect("a DECIMAL"));
    }
    if let Ok(v) = text.parse::<i32>() {
        return Num::Int(v);
    }
    if let Ok(v) = text.parse::<i64>() {
        return Num::BigInt(v);
    }
    let u: BigInt = text.parse().expect("digits");
    let precision = u.to_string().len() as i64;
    Num::Dec(Dec::from_bigint(u, 0, precision).expect("a DECIMAL"))
}

/// DECIMAL(p,s) of the plain digits `text`, as PLK's `Datum.decimal(BigDecimal(text), p, s)`.
fn dec(text: &str, p: i64, s: i64) -> Num {
    let (int, frac) = text.split_once('.').unwrap_or((text, ""));
    let u: BigInt = format!("{int}{frac}").parse().expect("digits");
    let d = Dec::from_bigint(u, frac.len() as i64, p.max(text.len() as i64)).expect("a DECIMAL");
    Num::Dec(d.fit(p, s, &mut Meter::new()).expect("fits"))
}

/// Java's `Double.toString` for the doubles these tests use: plain digits with at least one after the period.
fn render_double(v: f64) -> String {
    let s = format!("{v:?}");
    if s.contains('.') || s.contains('e') {
        s
    } else {
        format!("{s}.0")
    }
}

fn render(n: &Num) -> String {
    match n {
        Num::Int(v) => format!("{v}"),
        Num::BigInt(v) => format!("{v}L"),
        Num::Dec(d) => format!("{d}d{},{}", d.precision(), d.scale()),
        Num::Double(v) => format!("{}e", render_double(*v)),
    }
}

fn result(r: Result<Num, NumericCause>) -> String {
    match r {
        Ok(n) => render(&n),
        Err(e) => format!("error {}", e.sqlstate()),
    }
}

fn bin(op: BinaryOp, a: &Num, b: &Num) -> String {
    result(Num::binary(op, a, b, &mut Meter::new()))
}

use BinaryOp::{Add, Divide, Modulo, Multiply, Subtract};

/// The arithmetic rows of `JsonPathEvaluatorTest.kt:161-202`, in order, at the `Num` level. A path's operands
/// become the numbers they evaluate to. The rows that test unwrapping or a non-number operand belong to the
/// path evaluator's tests and are left out.
#[test]
fn plk_evaluator_arithmetic_rows() {
    let n = lit;
    let seven = bin(Multiply, &n("2"), &n("3"));
    assert_eq!(seven, "6");
    assert_eq!(bin(Add, &n("1"), &Num::Int(6)), "7"); // lax 1 + 2 * 3
    assert_eq!(bin(Divide, &n("7"), &n("2")), "3"); // PartiQL's integer division
    assert_eq!(bin(Divide, &n("7.0"), &n("2")), "3.500000000000d13,12"); // PartiQL's DECIMAL division scale
    assert_eq!(bin(Modulo, &n("7"), &n("3")), "1");
    assert_eq!(bin(Modulo, &n("-7"), &n("3")), "-1");
    assert_eq!(bin(Divide, &n("1"), &n("0")), "error 22012");
    assert_eq!(bin(Divide, &n("1.5"), &n("0")), "error 22012");
    assert_eq!(bin(Modulo, &n("1"), &n("0")), "error 22012");
    assert_eq!(bin(Add, &n("2147483647"), &n("1")), "error 22003"); // INTEGER overflow, as in PartiQL
    assert_eq!(bin(Add, &n("2147483648"), &n("1")), "2147483649L"); // a BIGINT literal plus an INTEGER
    assert_eq!(bin(Add, &n("2147483647"), &n("1")), "error 22003"); // lax $ + 1 on 2147483647
    assert_eq!(
        bin(Multiply, &n("9223372036854775807"), &n("2")),
        "error 22003"
    );
    assert_eq!(bin(Multiply, &n("1e308"), &n("2")), "error 22003");
    assert_eq!(bin(Add, &n("1"), &n("1.5")), "2.5d12,1");
    assert_eq!(bin(Add, &n("1"), &n("1e0")), "2.0e");
    assert_eq!(bin(Add, &n("1"), &n("2")), "3"); // lax $.a + $.b
    assert_eq!(bin(Multiply, &n("3"), &n("2")), "6"); // lax $.a * 2 on [3]
    let neg = |s: &str| result(lit(s).negate(&mut Meter::new()));
    assert_eq!(neg("3"), "-3");
    assert_eq!(neg("1"), "-1"); // lax -$[*] on [1,2.5,-3]
    assert_eq!(neg("2.5"), "-2.5d2,1");
    assert_eq!(neg("-3"), "3");
    // lax -$ on the JSON text -2147483648, which is an INTEGER.
    assert_eq!(
        result(Num::Int(i32::MIN).negate(&mut Meter::new())),
        "error 22003"
    );
    assert_eq!(render(&lit("-2147483648")), "-2147483648L"); // the literal 2147483648 is BIGINT
                                                             // The other integer boundaries, as PartiQL's own operators check them.
    let min_long = Num::BigInt(i64::MIN);
    assert_eq!(result(min_long.negate(&mut Meter::new())), "error 22003");
    assert_eq!(neg("9223372036854775807"), "-9223372036854775807L");
    let min_int = Num::Int(i32::MIN);
    assert_eq!(bin(Subtract, &min_int, &n("1")), "error 22003");
    assert_eq!(bin(Divide, &min_int, &n("-1")), "error 22003");
    assert_eq!(bin(Modulo, &min_int, &n("-1")), "0");
    assert_eq!(bin(Add, &n("9223372036854775807"), &n("1")), "error 22003");
    assert_eq!(bin(Divide, &min_long, &n("-1")), "error 22003");
    // Not in PLK's table: the BIGINT remainder, which panics in Rust too.
    assert_eq!(bin(Modulo, &min_long, &n("-1")), "0L");
    assert_eq!(bin(Modulo, &min_long, &Num::BigInt(-1)), "0L");
}

/// The comparison rows of `JsonPathEvaluatorTest.kt:217-229` that compare two numbers.
#[test]
fn plk_evaluator_comparison_rows() {
    let cmp = |a: &str, b: &str| lit(a).compare(&lit(b), &mut Meter::new());
    // lax $[*] ? (@ == 1.0) over [1,1.00,1e0,2] keeps the first three.
    assert_eq!(cmp("1", "1.0"), Ordering::Equal);
    assert_eq!(cmp("1.00", "1.0"), Ordering::Equal);
    assert_eq!(cmp("1e0", "1.0"), Ordering::Equal);
    assert_eq!(cmp("2", "1.0"), Ordering::Greater);
    // The double 0.1e0 is a little more than the exact 0.1.
    assert_eq!(cmp("0.1e0", "0.1"), Ordering::Greater);
    assert_eq!(cmp("0.1", "0.1e0"), Ordering::Less);
    // lax $ ? (@ - 0.1 == 0): the subtraction widens to DOUBLE.
    let diff =
        Num::binary(Subtract, &lit("0.1e0"), &lit("0.1"), &mut Meter::new()).expect("subtracts");
    assert_eq!(render(&diff), "0.0e");
    assert_eq!(diff.compare(&lit("0"), &mut Meter::new()), Ordering::Equal);
    // lax $[*] ? (@ < 2) and friends over [1,2,3].
    assert_eq!(cmp("1", "2"), Ordering::Less);
    assert_eq!(cmp("3", "2"), Ordering::Greater);
}

/// `FnDivideTest.kt`, in order. The NUMERIC rows are the DECIMAL rows again, because SQL/JSON has no NUMERIC.
#[test]
fn plk_fn_divide_test() {
    let cases = [
        // decimal scale is reduced to preserve integral digits
        (
            dec("100000.00", 10, 2),
            dec("310000.00", 38, 19),
            "0.32258064516d38,11",
        ),
        // scale reduction preserves capacity for a unit ratio
        (
            dec("100000.00", 10, 2),
            dec("100000.00", 38, 19),
            "1.00000000000d38,11",
        ),
        // uncapped precision and scale are unchanged
        (
            dec("10.00", 10, 2),
            dec("4.00", 10, 2),
            "2.5000000000000d23,13",
        ),
        // remaining scale preserves a 29-digit integral part
        (
            dec("99999999999999999999999999999", 29, 0),
            dec("1", 9, 0),
            "99999999999999999999999999999.000000000d38,9",
        ),
        // minimum scale preserves a 32-digit integral part
        (
            dec("99999999999999999999999999999999", 38, 0),
            dec("1.00", 10, 2),
            "99999999999999999999999999999999.000000d38,6",
        ),
        // scale and precision are both capped at maximum precision
        (
            dec("0.5", 38, 38),
            dec("1", 1, 0),
            "0.50000000000000000000000000000000000000d38,38",
        ),
        // scale is clamped for malformed input below maximum precision
        (dec("0", 1, 2), dec("1", 1, 0), "0.00000d5,5"),
        // scale is clamped for malformed input above maximum precision
        (
            dec("0", 1, 2),
            dec("1", 38, 0),
            "0.00000000000000000000000000000000000000d38,38",
        ),
    ];
    for (a, b, expected) in cases {
        let got = bin(Divide, &a, &b);
        assert_eq!(got, expected, "{} / {}", render(&a), render(&b));
        let Ok(Num::Dec(d)) = Num::binary(Divide, &a, &b, &mut Meter::new()) else {
            panic!("a DECIMAL")
        };
        assert!(d.scale() <= d.precision());
    }
    // divisionRejectsIntegralOverflowWithoutTruncation: DECIMAL(38,6) can't hold 33 integer digits.
    let a = dec("999999999999999999999999999999999", 38, 0);
    assert_eq!(bin(Divide, &a, &dec("1.00", 10, 2)), "error 22003");
}

/// `partiql-eval/.../PlusTest.kt`, with its comments' precision and scale.
#[test]
fn plk_plus_test() {
    // DEC(10, 0) + DEC(6, 5): P = 5 + MAX(10, 1) + 1 = 16, S = 5
    assert_eq!(bin(Add, &lit("1"), &lit("2.00000")), "3.00000d16,5");
    // DEC(2, 1) + DEC(6, 5): P = 5 + MAX(1, 1) + 1 = 7, S = 5
    assert_eq!(bin(Add, &lit("1.0"), &lit("2.00000")), "3.00000d7,5");
    // DEC(5, 4) + DEC(6, 5): P = 5 + MAX(1, 1) + 1 = 7, S = 5
    assert_eq!(bin(Add, &lit("1.0000"), &lit("2.00000")), "3.00000d7,5");
    // DEC(7, 4) + DEC(13, 7): P = 7 + MAX(3, 6) + 1 = 14, S = 7
    assert_eq!(
        bin(Add, &lit("234.0000"), &lit("456789.0000000")),
        "457023.0000000d14,7"
    );
}

/// `DivideTest.kt` in partiql-eval: the ratios of a DECIMAL(10,2) column to its group sum.
#[test]
fn plk_divide_test() {
    let sum = dec("310000.00", 38, 19);
    assert_eq!(
        bin(Divide, &dec("100000.00", 10, 2), &sum),
        "0.32258064516d38,11"
    );
    assert_eq!(
        bin(Divide, &dec("210000.00", 10, 2), &sum),
        "0.67741935484d38,11"
    );
    let hr = dec("50000.00", 38, 19);
    assert_eq!(
        bin(Divide, &dec("50000.00", 10, 2), &hr),
        "1.00000000000d38,11"
    );
}

/// Section 12.2 of the design: scale above precision in every formula, rounding at the edges, and `fit` against
/// PLK's results. Each expected value is PLK's.
#[test]
fn scale_above_precision_and_fit() {
    let five_hundredths = lit("0.05");
    assert_eq!(render(&five_hundredths), "0.05d1,2");
    assert_eq!(bin(Add, &five_hundredths, &lit("1")), "1.05d13,2");
    assert_eq!(bin(Subtract, &five_hundredths, &lit("1")), "-0.95d13,2");
    assert_eq!(
        bin(Multiply, &five_hundredths, &five_hundredths),
        "0.003d3,3"
    );
    // p = min(1 - 2, 10 - 0) + 2 = 1, and the scale is capped at it: 0.05 rounds to 0.1.
    assert_eq!(bin(Modulo, &five_hundredths, &lit("1")), "0.1d1,1");
    assert_eq!(bin(Divide, &lit("1"), &five_hundredths), "20.000000d18,6");
    // A zero and a one at scale 40 are valid DECIMAL(38,40).
    let zero40 = Num::Dec(Dec::from_i128(0, 40, 1).expect("valid"));
    let one40 = Num::Dec(Dec::from_i128(1, 40, 1).expect("valid"));
    assert_eq!(
        bin(Add, &zero40, &lit("0")),
        format!("0.{}d38,40", "0".repeat(40))
    );
    assert_eq!(
        bin(Add, &one40, &lit("0")),
        format!("0.{}1d38,40", "0".repeat(39))
    );
    assert_eq!(bin(Multiply, &one40, &one40), "0.000d3,3");
    // 38 nines plus one needs 39 digits.
    assert_eq!(bin(Add, &lit(&"9".repeat(38)), &lit("1")), "error 22003");
    assert_eq!(bin(Divide, &lit("1"), &lit("3")), "0");
    assert_eq!(
        bin(Divide, &dec("1", 1, 0), &dec("3", 1, 0)),
        "0.333333d7,6"
    );
    assert_eq!(
        bin(
            Modulo,
            &lit("-7.5"),
            &lit("2.0").negate(&mut Meter::new()).unwrap()
        ),
        "-1.5d2,1"
    );
    // Rounding to p digits carries: 9.96 to precision 2 is 10, which then needs scale 1 and three digits.
    assert_eq!(
        result(
            lit("9.96")
                .to_dec()
                .unwrap()
                .fit(2, 1, &mut Meter::new())
                .map(Num::Dec)
        ),
        "error 22003"
    );
    assert_eq!(
        result(
            lit("9.96")
                .to_dec()
                .unwrap()
                .fit(3, 1, &mut Meter::new())
                .map(Num::Dec)
        ),
        "10.0d3,1"
    );
    assert_eq!(
        result(
            lit("9.96")
                .to_dec()
                .unwrap()
                .fit(2, 0, &mut Meter::new())
                .map(Num::Dec)
        ),
        "10d2,0"
    );
    // Half up rounds away from zero, twice: 1.45 to 2 digits is 1.5, and then to scale 0 is 2.
    assert_eq!(
        result(
            lit("1.45")
                .to_dec()
                .unwrap()
                .fit(2, 0, &mut Meter::new())
                .map(Num::Dec)
        ),
        "2d2,0"
    );
    assert_eq!(
        result(
            lit("-1.5")
                .to_dec()
                .unwrap()
                .fit(2, 0, &mut Meter::new())
                .map(Num::Dec)
        ),
        "-2d2,0"
    );
    // A precision below 1 is out of range, as MathContext(0) leaves every value too long.
    assert_eq!(
        result(
            lit("1")
                .to_dec()
                .unwrap()
                .fit(0, 0, &mut Meter::new())
                .map(Num::Dec)
        ),
        "error 22003"
    );
}

/// Each type's operators at the boundaries of section 6.2's table.
#[test]
fn operator_table_boundaries() {
    let (imax, imin) = (Num::Int(i32::MAX), Num::Int(i32::MIN));
    let (lmax, lmin) = (Num::BigInt(i64::MAX), Num::BigInt(i64::MIN));
    assert_eq!(bin(Add, &imax, &Num::Int(0)), "2147483647");
    assert_eq!(bin(Subtract, &imin, &Num::Int(0)), "-2147483648");
    assert_eq!(
        bin(Multiply, &Num::Int(46341), &Num::Int(46341)),
        "error 22003"
    );
    assert_eq!(
        bin(Multiply, &Num::Int(46340), &Num::Int(46340)),
        "2147395600"
    );
    assert_eq!(bin(Divide, &imin, &Num::Int(1)), "-2147483648");
    assert_eq!(bin(Modulo, &imin, &Num::Int(2)), "0");
    assert_eq!(bin(Add, &imax, &Num::BigInt(1)), "2147483648L");
    assert_eq!(bin(Subtract, &lmin, &Num::Int(1)), "error 22003");
    assert_eq!(bin(Multiply, &lmax, &Num::Int(-1)), "-9223372036854775807L");
    assert_eq!(bin(Multiply, &lmin, &Num::Int(-1)), "error 22003");
    assert_eq!(bin(Divide, &lmin, &Num::BigInt(0)), "error 22012");
    assert_eq!(bin(Modulo, &lmin, &Num::Int(0)), "error 22012");
    // DECIMAL by zero, at any scale.
    let zero = dec("0.000", 4, 3);
    assert_eq!(bin(Divide, &lit("1.5"), &zero), "error 22012");
    assert_eq!(bin(Modulo, &lit("1.5"), &zero), "error 22012");
    // DOUBLE: either zero divides by zero, and an infinite or NaN result is out of range.
    assert_eq!(bin(Divide, &lit("1e0"), &lit("0e0")), "error 22012");
    assert_eq!(bin(Modulo, &lit("1e0"), &lit("0e0")), "error 22012");
    assert_eq!(bin(Divide, &lit("1e0"), &lit("0")), "error 22012");
    assert_eq!(bin(Subtract, &lit("-1e308"), &lit("1e308")), "error 22003");
    assert_eq!(bin(Modulo, &lit("7.5e0"), &lit("-2e0")), "1.5e");
    assert_eq!(bin(Modulo, &lit("-7.5e0"), &lit("2e0")), "-1.5e");
    // -0.0 is stored as 0.0.
    assert_eq!(bin(Multiply, &lit("0e0"), &lit("-1")), "0.0e");
    assert_eq!(result(lit("0e0").negate(&mut Meter::new())), "0.0e");
    // A DECIMAL too large for a double widens to infinity, so the result is out of range.
    let huge = lit(&format!("1{}", "0".repeat(400)));
    assert_eq!(bin(Add, &huge, &lit("1e0")), "error 22003");
    assert_eq!(bin(Divide, &lit("1e0"), &huge), "0.0e");
}

/// The subscript rule: truncate toward zero, then clamp to `i64`.
#[test]
fn subscripts() {
    let idx = |n: Num| n.to_index(&mut Meter::new());
    assert_eq!(idx(lit("1.7")), 1);
    assert_eq!(idx(lit("-1.7")), -1);
    assert_eq!(idx(lit("1.7e0")), 1);
    assert_eq!(idx(lit("-0.5e0")), 0);
    assert_eq!(idx(lit("1e300")), i64::MAX);
    assert_eq!(idx(lit("-1e300")), i64::MIN);
    assert_eq!(idx(lit(&"9".repeat(30))), i64::MAX);
    assert_eq!(idx(lit("-99999999999999999999.9")), i64::MIN);
    assert_eq!(idx(lit("9223372036854775807.9")), i64::MAX);
    assert_eq!(idx(Num::Dec(Dec::from_i128(5, -3, 1).unwrap())), 5000);
    assert_eq!(idx(Num::Dec(Dec::from_i128(5, -30, 1).unwrap())), i64::MAX);
    // A zero at any scale is 0, as PLK truncates 0E+20.
    assert_eq!(idx(Num::Dec(Dec::from_i128(0, -30, 1).unwrap())), 0);
    assert_eq!(idx(Num::Dec(Dec::from_i128(0, 40, 1).unwrap())), 0);
}

/// Conversions to and from DOUBLE, with `NumberUtils.decimalOf`'s examples (`NumberUtils.kt:29-42`).
#[test]
fn double_conversions() {
    let of = |v: f64| {
        let d = Dec::from_f64(v).expect("finite");
        (d.to_string(), d.scale(), d.precision())
    };
    assert_eq!(of(1e23), ("100000000000000000000000".to_string(), -23, 1));
    assert_eq!(of(0.1), ("0.1".to_string(), 1, 1));
    assert_eq!(
        of(5.684341886080802e-14).0,
        "0.00000000000005684341886080802"
    );
    assert_eq!(of(0.0), ("0".to_string(), 0, 1));
    assert_eq!(of(-2.5), ("-2.5".to_string(), 1, 2));
    assert!(Dec::from_f64(f64::NAN).is_none());
    assert!(Dec::from_f64(f64::INFINITY).is_none());
    let to = |n: Num| n.to_f64(&mut Meter::new());
    assert_eq!(to(lit("0.1")), 0.1);
    assert_eq!(to(lit("2.5")), 2.5);
    assert_eq!(to(lit(&format!("0.{}1", "0".repeat(400)))), 0.0);
    assert_eq!(to(lit(&format!("1{}", "0".repeat(400)))), f64::INFINITY);
    assert_eq!(to(Num::BigInt(i64::MAX)), 9.223372036854776e18);
    // The nearest double of 1/3 at 40 digits.
    assert_eq!(to(lit(&format!("0.{}", "3".repeat(40)))), 1.0 / 3.0);
}

/// A DECIMAL read from a tape keeps the precision the tape stores.
#[test]
fn from_tape() {
    let mut b = JsonBuilder::new();
    b.begin_array().unwrap();
    b.decimal_i128_with_precision(25, 1, 12).unwrap();
    b.decimal_digits_with_precision(true, &"7".repeat(45), 3, 50)
        .unwrap();
    b.int(3).unwrap();
    b.string("3").unwrap();
    b.bigint(-7).unwrap();
    b.double(-0.0).unwrap();
    b.double(2.5).unwrap();
    b.bool(true).unwrap();
    b.end().unwrap();
    let item = b.finish().unwrap();
    let view = item.view();
    let num = |i: usize, m: &mut Meter| {
        Num::from_scalar(&view.get(i).unwrap().scalar().unwrap(), m).expect("a known scalar")
    };
    let mut meter = Meter::new();
    assert_eq!(render(&num(0, &mut meter).unwrap()), "2.5d12,1");
    assert_eq!(meter.steps(), 0);
    let exact = num(1, &mut meter).unwrap();
    assert_eq!(render(&exact), format!("-{}.777d50,3", "7".repeat(42)));
    assert!(meter.steps() > 0, "parsing 45 digits charges limbs");
    assert_eq!(render(&num(2, &mut meter).unwrap()), "3");
    assert!(num(3, &mut meter).is_none());
    assert_eq!(render(&num(4, &mut meter).unwrap()), "-7L");
    assert_eq!(render(&num(5, &mut meter).unwrap()), "0.0e");
    assert_eq!(render(&num(6, &mut meter).unwrap()), "2.5e");
    assert!(num(7, &mut meter).is_none());
}

/// Each arm of `from_scalar`, on scalars built directly, so a `-0.0` reaches it too.
#[test]
fn from_scalar_arms() {
    use partiql_json_item::{JsonDate, JsonTime};
    let mut m = Meter::new();
    let mut read = |s: JsonScalar<'_>| Num::from_scalar(&s, &mut m).map(|n| n.map(|n| render(&n)));
    assert_eq!(read(JsonScalar::Int(-1)), Ok(Some("-1".to_string())));
    assert_eq!(
        read(JsonScalar::BigInt(i64::MIN)),
        Ok(Some("-9223372036854775808L".to_string()))
    );
    assert_eq!(read(JsonScalar::Double(-0.0)), Ok(Some("0.0e".to_string())));
    assert_eq!(read(JsonScalar::Double(f64::NAN)), Err(UnsupportedNumber));
    let date = JsonDate {
        year: 2026,
        month: 12,
        day: 17,
    };
    let time = JsonTime {
        hour: 1,
        minute: 2,
        second: 3,
        nanosecond: 0,
    };
    for s in [
        JsonScalar::String("1"),
        JsonScalar::Bool(false),
        JsonScalar::Date(date),
        JsonScalar::Time(time),
        JsonScalar::TimeTz(time, 60),
        JsonScalar::Timestamp(date, time),
        JsonScalar::TimestampTz(date, time, -60),
    ] {
        assert_eq!(read(s), Ok(None), "{s:?}");
    }
}

/// The `i128` paths charge nothing. A `BigInt` operation charges a step per limb.
#[test]
fn meter_charges_bigint_limbs() {
    let mut m = Meter::new();
    Num::binary(Multiply, &lit("1.5"), &lit("2.25"), &mut m).unwrap();
    assert_eq!(m.steps(), 0, "the i128 path is free");
    let big = lit(&"7".repeat(300));
    Num::binary(Add, &big, &big, &mut m).unwrap_err();
    let one_add = m.steps();
    assert!(
        one_add >= 2 * 16,
        "two 300-digit operands are 16 limbs each, got {one_add}"
    );
    // A multiplication charges the product of the limb counts: 16 by 16 limbs is at least 256 steps.
    let mut m = Meter::new();
    Num::binary(Multiply, &big, &big, &mut m).unwrap_err();
    assert!(m.steps() >= 256, "got {}", m.steps());
    let mut m = Meter::new();
    lit("0.1e0").compare(&lit("0.2"), &mut m);
    lit("1e300").compare(&lit("0.2"), &mut m);
    assert_eq!(
        m.steps(),
        0,
        "a double and a decimal with different nearest doubles need no BigInt"
    );
    // 0.1 rounds to the double 0.1e0, so only the exact comparison tells them apart.
    lit("0.1e0").compare(&lit("0.1"), &mut m);
    assert!(m.steps() > 0);
}

/// A splitmix64 generator, so the property tests need no dependency and repeat exactly.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len() as u64) as usize]
    }

    fn digits(&mut self, n: u64) -> BigInt {
        let mut s = String::new();
        for i in 0..n {
            let d = self.below(10);
            s.push(char::from(b'0' + if i == 0 { d.max(1) } else { d } as u8));
        }
        s.parse().unwrap()
    }

    fn dec(&mut self) -> Dec {
        let n = *self.pick(&[1u64, 2, 3, 9, 18, 19, 20, 37, 38, 39, 40, 50, 77]);
        let mut u = match self.below(6) {
            0 => BigInt::zero(),
            1 => BigInt::from(10u8).pow(n as u32) - 1u8,
            2 => BigInt::from(10u8).pow(n as u32 - 1),
            _ => self.digits(n),
        };
        if self.below(2) == 0 {
            u = -u;
        }
        // Arithmetic can make a negative scale: 1E+2 has scale -2
        let scale = *self.pick(&[
            0i64,
            0,
            1,
            2,
            5,
            n as i64,
            n as i64 + 2,
            38,
            40,
            -1,
            -5,
            -40,
        ]);
        let digits = if u.is_zero() { 1 } else { n as i64 };
        let precision = digits + *self.pick(&[0i64, 0, 1, 3, 10]);
        Dec::from_bigint(u, scale, precision).unwrap()
    }

    fn num(&mut self) -> Num {
        match self.below(10) {
            0 => Num::Int(self.next() as i32 >> self.below(32)),
            1 => Num::BigInt(self.next() as i64 >> self.below(64)),
            2 => Num::double(f64::from_bits(self.next())).unwrap_or(Num::Double(1.5)),
            3 => {
                // A double near a decimal, so the comparison reaches its exact path.
                let d = self.dec();
                Num::double(Num::Dec(d).to_f64(&mut Meter::new())).unwrap_or(Num::Double(0.0))
            }
            _ => Num::Dec(self.dec()),
        }
    }
}

/// An exact rational: `num / den`, with `den > 0`.
fn exact(n: &Num) -> (BigInt, BigInt) {
    match n {
        Num::Int(v) => (BigInt::from(*v), BigInt::from(1u8)),
        Num::BigInt(v) => (BigInt::from(*v), BigInt::from(1u8)),
        Num::Dec(d) => {
            let p = BigInt::from(10u8).pow(d.scale().unsigned_abs() as u32);
            if d.scale() >= 0 {
                (d.unscaled(), p)
            } else {
                (d.unscaled() * p, BigInt::from(1u8))
            }
        }
        Num::Double(v) => {
            let bits = v.abs().to_bits();
            let (m, e) = if bits >> 52 == 0 {
                (bits & ((1 << 52) - 1), -1074i64)
            } else {
                (
                    (bits & ((1 << 52) - 1)) | (1 << 52),
                    (bits >> 52) as i64 - 1075,
                )
            };
            let m = if *v < 0.0 {
                -BigInt::from(m)
            } else {
                BigInt::from(m)
            };
            if e >= 0 {
                (m << e as usize, BigInt::from(1u8))
            } else {
                (m, BigInt::from(1u8) << (-e) as usize)
            }
        }
    }
}

/// `num / den` rounded half up, for `den > 0`.
fn round_half_up(num: &BigInt, den: &BigInt) -> BigInt {
    let q = num.abs() / den;
    let r = num.abs() % den;
    let q = if r * 2u8 >= *den { q + 1u8 } else { q };
    if num.is_negative() {
        -q
    } else {
        q
    }
}

fn digit_count(v: &BigInt) -> i64 {
    v.abs().to_string().len() as i64
}

/// `Datum.decimal(value, p, s)` read literally from `Datum.java` and `BigDecimal`'s documentation, on an exact
/// rational: `round(new MathContext(p))` keeps p significant digits half up, then `setScale(s, HALF_UP)`.
fn oracle_fit(num: &BigInt, den: &BigInt, p: i64, s: i64) -> Option<(BigInt, i64)> {
    if num.is_zero() {
        return Some((BigInt::zero(), s));
    }
    // The exponent x with 10^(x-1) <= |v| < 10^x, by search.
    let mut x = digit_count(num) - digit_count(den);
    let ten = BigInt::from(10u8);
    let pow = |k: i64| ten.pow(k.unsigned_abs() as u32);
    let at_least = |k: i64| {
        // |v| >= 10^k
        if k >= 0 {
            num.abs() >= den * pow(k)
        } else {
            num.abs() * pow(k) >= *den
        }
    };
    while at_least(x) {
        x += 1;
    }
    while !at_least(x - 1) {
        x -= 1;
    }
    // Keep p significant digits: the value at scale p - x, half up. A carry to 10^p moves one place.
    let at_scale = |e: i64| {
        if e >= 0 {
            round_half_up(&(num * pow(e)), den)
        } else {
            round_half_up(num, &(den * pow(e)))
        }
    };
    let mut e = p - x;
    let mut u = at_scale(e);
    if digit_count(&u) > p {
        e -= 1;
        u = at_scale(e);
    }
    // Then set the scale to s, half up, on the rounded value.
    let u = if s >= e {
        u * pow(s - e)
    } else {
        round_half_up(&u, &pow(e - s))
    };
    (digit_count(&u) <= p || u.is_zero()).then_some((u, s))
}

/// PLK's operators, from the rules in `FnPlus.kt`, `FnTimes.kt`, `FnDivide.kt` and `FnModulo.kt` and exact rational
/// arithmetic.
fn oracle_dec(op: BinaryOp, a: &Dec, b: &Dec) -> Result<String, &'static str> {
    let (p1, s1, p2, s2) = (a.precision(), a.scale(), b.precision(), b.scale());
    let (na, da) = exact(&Num::Dec(a.clone()));
    let (nb, db) = exact(&Num::Dec(b.clone()));
    let ((p, s), (num, den)) = match op {
        Add | Subtract => {
            let p = s1.max(s2) + (p1 - s1).max(p2 - s2) + 1;
            let sign = if op == Add { 1 } else { -1 };
            (
                (p.min(38), s1.max(s2).min(p)),
                (&na * &db + sign * &nb * &da, &da * &db),
            )
        }
        Multiply => {
            let p = p1 + p2 + 1;
            (((p).min(38), (s1 + s2).min(p)), (&na * &nb, &da * &db))
        }
        Modulo => {
            if nb.is_zero() {
                return Err("22012");
            }
            let p = (p1 - s1).min(p2 - s2) + s1.max(s2);
            // The truncated quotient, then a - q * b.
            let q = (&na * &db) / (&nb * &da);
            (
                (p.min(38), s1.max(s2).min(p)),
                (&na * &db - q * &nb * &da, &da * &db),
            )
        }
        Divide => {
            if nb.is_zero() {
                return Err("22012");
            }
            let s = 6.max(s1 + p2 + 1);
            let p = p1 - s1 + s2 + s;
            let cp = p.min(38);
            let remaining = 38 - (p - s);
            let scale = if p <= 38 {
                s
            } else if remaining >= 6 {
                s.min(remaining)
            } else {
                6
            }
            .min(cp);
            // a.divide(b, scale, HALF_UP), then Datum.decimal.
            let (mut num, mut den) = (&na * &db, &da * &nb);
            if den.is_negative() {
                num = -num;
                den = -den;
            }
            // The scale is negative where an operand's is
            let shift = BigInt::from(10u8).pow(scale.unsigned_abs() as u32);
            let one = BigInt::from(1u8);
            if scale >= 0 {
                let q = round_half_up(&(num * &shift), &den);
                ((cp, scale), (q, shift))
            } else {
                let q = round_half_up(&num, &(den * &shift));
                ((cp, scale), (q * shift, one))
            }
        }
    };
    // Negative scales can give a type of no digits, which holds no value
    if p < 1 {
        return Err("22003");
    }
    match oracle_fit(&num, &den, p, s) {
        Some((u, s)) => Ok(format!("{u}:{s}:{p}")),
        None => Err("22003"),
    }
}

fn compact(r: &Result<Num, NumericCause>) -> String {
    match r {
        Ok(Num::Dec(d)) => format!("{}:{}:{}", d.unscaled(), d.scale(), d.precision()),
        Ok(n) => render(n),
        Err(e) => e.sqlstate().to_string(),
    }
}

const OPS: [BinaryOp; 5] = [Add, Subtract, Multiply, Divide, Modulo];

/// DECIMAL arithmetic against an exact rational oracle that rounds as `Datum.decimal` does.
#[test]
fn decimal_ops_match_rational_oracle() {
    let mut rng = Rng(1);
    for _ in 0..20_000 {
        let (a, b) = (rng.dec(), rng.dec());
        let op = *rng.pick(&OPS);
        let got = compact(&Num::binary(
            op,
            &Num::Dec(a.clone()),
            &Num::Dec(b.clone()),
            &mut Meter::new(),
        ));
        let want = match oracle_dec(op, &a, &b) {
            Ok(s) => s,
            Err(s) => s.to_string(),
        };
        assert_eq!(got, want, "{a:?} {op:?} {b:?}");
    }
}

/// Comparison against exact rational cross-multiplication, over every pair of types.
#[test]
fn compare_matches_rational_oracle() {
    let mut rng = Rng(2);
    for _ in 0..50_000 {
        let (a, b) = (rng.num(), rng.num());
        let (na, da) = exact(&a);
        let (nb, db) = exact(&b);
        let want = (na * db).cmp(&(nb * da));
        assert_eq!(a.compare(&b, &mut Meter::new()), want, "{a:?} vs {b:?}");
        assert_eq!(
            b.compare(&a, &mut Meter::new()),
            want.reverse(),
            "{b:?} vs {a:?}"
        );
    }
}

/// The `i128` paths and the `BigInt` paths give the same results, on every operator and comparison.
#[test]
fn i128_path_equals_bigint_path() {
    let mut rng = Rng(3);
    for _ in 0..20_000 {
        let (a, b) = (rng.num(), rng.num());
        let op = *rng.pick(&OPS);
        let fast = compact(&Num::binary(op, &a, &b, &mut Meter::new()));
        let fast_cmp = a.compare(&b, &mut Meter::new());
        let fast_index = a.to_index(&mut Meter::new());
        FORCE_BIG.with(|f| f.set(true));
        // Rebuild the operands so they hold BigInts too.
        let big = |n: &Num| match n {
            Num::Dec(d) => {
                Num::Dec(Dec::from_bigint(d.unscaled(), d.scale(), d.precision()).unwrap())
            }
            n => n.clone(),
        };
        let (ba, bb) = (big(&a), big(&b));
        let slow = compact(&Num::binary(op, &ba, &bb, &mut Meter::new()));
        let slow_cmp = ba.compare(&bb, &mut Meter::new());
        let slow_index = ba.to_index(&mut Meter::new());
        FORCE_BIG.with(|f| f.set(false));
        assert_eq!(fast, slow, "{a:?} {op:?} {b:?}");
        assert_eq!(fast_cmp, slow_cmp, "{a:?} vs {b:?}");
        assert_eq!(fast_index, slow_index, "{a:?}");
    }
}

/// `NumberUtils.decimalOf`, ported literally (`NumberUtils.kt:44-60`): for p from 1 to 17, the exact value rounded
/// down and up to p digits, the ones that read back, the nearer, then the one with an even last digit.
fn decimal_of_port(value: f64) -> (BigInt, i64) {
    if value == 0.0 {
        return (BigInt::zero(), 0);
    }
    let (num, den) = exact(&Num::Double(value.abs()));
    // The exact value as a decimal: den is a power of two, so num * 5^k / 10^k.
    let k = den.bits() as i64 - 1;
    let exact_u = num * BigInt::from(5u8).pow(k as u32);
    let exact_s = k;
    let n = digit_count(&exact_u);
    let ten = BigInt::from(10u8);
    for p in 1..=17i64 {
        let drop = (n - p).max(0);
        let pow = ten.pow(drop as u32);
        let below = &exact_u / &pow;
        let above = if (&exact_u % &pow).is_zero() {
            below.clone()
        } else {
            &below + 1u8
        };
        let scale = exact_s - drop;
        let mut fits: Vec<BigInt> = [below, above]
            .into_iter()
            .filter(|u| format!("{u}e{}", -scale).parse::<f64>().unwrap() == value.abs())
            .collect();
        if fits.is_empty() {
            continue;
        }
        let distance = |u: &BigInt| (u * &pow - &exact_u).abs();
        fits.sort_by(|x, y| {
            distance(x)
                .cmp(&distance(y))
                .then((x % 2u8).cmp(&(y % 2u8)))
        });
        let (mut u, mut s) = (fits.swap_remove(0), scale);
        while !u.is_zero() && (&u % 10u8).is_zero() {
            u /= 10u8;
            s -= 1;
        }
        if value < 0.0 {
            u = -u;
        }
        return (u, s);
    }
    unreachable!("17 significant digits always read back")
}

/// `Dec::from_f64` equals the literal port of `decimalOf` on random doubles, every power of two and its neighbors,
/// and the ties that Rust's shortest formatting breaks the other way. Set `PLR_DECIMAL_OF_CASES` for more random
/// doubles; the design's 1,000,000 take about 20 seconds in a release build.
#[test]
fn decimal_of_matches_literal_port() {
    let cases: usize = std::env::var("PLR_DECIMAL_OF_CASES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);
    let mut rng = Rng(4);
    let mut doubles: Vec<f64> = vec![
        // PLK's examples, and three ties where the nearer even digit wins.
        1e23,
        0.1,
        "5.6843418860808015e-14".parse().unwrap(),
        f64::from_bits(0x4303_21f3_5876_a26a),
        f64::from_bits(0x42d5_4c92_280a_7ca8),
        f64::from_bits(0x430b_81f6_5292_b9e2),
        f64::MAX,
        f64::MIN_POSITIVE,
        5e-324,
    ];
    for e in (-1074i64..=1023).step_by(7) {
        let bits = if e >= -1022 {
            ((e + 1023) as u64) << 52
        } else {
            1u64 << (e + 1074)
        };
        doubles.extend([
            f64::from_bits(bits),
            f64::from_bits(bits + 1),
            f64::from_bits(bits - 1),
        ]);
    }
    while doubles.len() < cases {
        let v = f64::from_bits(rng.next());
        if v.is_finite() {
            doubles.push(v);
        }
    }
    for v in doubles {
        let d = Dec::from_f64(v).unwrap();
        let (u, s) = decimal_of_port(v);
        assert_eq!((d.unscaled(), d.scale()), (u.clone(), s), "{v:e}");
        assert_eq!(d.precision(), digit_count(&u), "{v:e}");
    }
}

/// The digit count at every power of ten up to 3,000 digits, on both paths: `BigDecimal.precision()`.
#[test]
fn digit_counts_at_powers_of_ten() {
    for force in [false, true] {
        FORCE_BIG.with(|f| f.set(force));
        let mut p = BigInt::from(1u8);
        for k in 1..=3000u64 {
            let below = &p - 1u8;
            p *= 10u8;
            for (v, digits) in [
                (below, (k - 1).max(1)),
                (p.clone() / 10u8, k),
                (&p - 1u8, k),
            ] {
                let d = Dec::from_bigint(-v.clone(), 0, 3001).unwrap();
                assert_eq!(d.digits(), digits, "{v} (BigInt path forced: {force})");
            }
        }
        FORCE_BIG.with(|f| f.set(false));
    }
}

/// A NaN can only be built by hand, and it still compares totally: above every number with a positive sign, below
/// with a negative one, so a sort never sees an inconsistent order.
#[test]
fn hand_built_nan_compares_totally() {
    let nan = Num::Double(f64::NAN);
    let neg_nan = Num::Double(-f64::NAN);
    let others = [
        lit("1"),
        lit("9223372036854775807"),
        lit("2.5"),
        lit("1e308"),
        lit(&"9".repeat(60)),
    ];
    for n in &others {
        assert_eq!(nan.compare(n, &mut Meter::new()), Ordering::Greater);
        assert_eq!(n.compare(&nan, &mut Meter::new()), Ordering::Less);
        assert_eq!(neg_nan.compare(n, &mut Meter::new()), Ordering::Less);
        assert_eq!(n.compare(&neg_nan, &mut Meter::new()), Ordering::Greater);
    }
    assert_eq!(nan.compare(&nan, &mut Meter::new()), Ordering::Equal);
    // A hand-built -0.0 equals 0.
    assert_eq!(
        Num::Double(-0.0).compare(&lit("0"), &mut Meter::new()),
        Ordering::Equal
    );
    assert_eq!(
        Num::Double(-0.0).compare(&lit("0e0"), &mut Meter::new()),
        Ordering::Equal
    );
}

/// The shared `BigInt` is behind an `Arc`, so numbers can cross threads.
#[test]
fn numbers_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Num>();
    assert_send_sync::<Dec>();
    assert_send_sync::<Meter>();
    assert_send_sync::<NumericCause>();
}

/// `from_digits` reads leading zeros and rejects anything that isn't a digit.
#[test]
fn from_digits() {
    let d = Dec::from_digits(true, "000150", 2, 3).unwrap();
    assert_eq!(
        (d.to_string(), d.unscaled_string(), d.precision()),
        ("-1.50".to_string(), "-150".to_string(), 3)
    );
    assert!(Dec::from_digits(false, "", 0, 1).is_none());
    assert!(Dec::from_digits(false, "1a", 0, 2).is_none());
    assert!(Dec::from_digits(false, "+1", 0, 2).is_none());
    assert!(
        Dec::from_digits(false, "123", 0, 2).is_none(),
        "the precision is below the digit count"
    );
}
