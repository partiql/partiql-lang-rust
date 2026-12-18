//! The numeric differential test: 26,961 operations on numbers at the type boundaries and at random, each with PLK
//! 1.9.0's answer (`data/num_golden.tsv`). An answer is a number with its type, precision and scale, an SQLSTATE,
//! or the sign of a comparison. `plk-oracle/README.md` says how the file is made. The expected value of a mismatch
//! is PLK's.

use std::cmp::Ordering;

use partiql_json::num::{Dec, Meter, Num};
use partiql_json::path::ir::BinaryOp;

/// `i:<int>`, `l:<long>`, `d:<unscaled>:<scale>:<precision>` or `f:<hex of the bits>`.
fn parse(s: &str) -> Num {
    let mut parts = s.split(':');
    let kind = parts.next().expect("a kind");
    let first = parts.next().expect("a value");
    match kind {
        "i" => Num::Int(first.parse().expect("an INTEGER")),
        "l" => Num::BigInt(first.parse().expect("a BIGINT")),
        "d" => {
            let (negative, digits) = match first.strip_prefix('-') {
                Some(d) => (true, d),
                None => (false, first),
            };
            let scale = parts.next().expect("a scale").parse().expect("a scale");
            let precision = parts
                .next()
                .expect("a precision")
                .parse()
                .expect("a precision");
            Num::Dec(Dec::from_digits(negative, digits, scale, precision).expect("a valid DECIMAL"))
        }
        "f" => {
            let bits = u64::from_str_radix(first, 16).expect("double bits");
            Num::double(f64::from_bits(bits)).expect("a finite double")
        }
        _ => panic!("unknown number {s}"),
    }
}

fn render(n: &Num) -> String {
    match n {
        Num::Int(v) => format!("i:{v}"),
        Num::BigInt(v) => format!("l:{v}"),
        Num::Dec(d) => format!("d:{}:{}:{}", d.unscaled_string(), d.scale(), d.precision()),
        Num::Double(v) => format!("f:{:x}", v.to_bits()),
        _ => panic!("a new kind of number: {n:?}"),
    }
}

fn answer(op: &str, a: &Num, b: Option<Num>, meter: &mut Meter) -> String {
    let binary = |o: BinaryOp, meter: &mut Meter| match Num::binary(
        o,
        a,
        b.as_ref().expect("a second operand"),
        meter,
    ) {
        Ok(n) => render(&n),
        Err(e) => format!("E:{}", e.sqlstate()),
    };
    match op {
        "add" => binary(BinaryOp::Add, meter),
        "sub" => binary(BinaryOp::Subtract, meter),
        "mul" => binary(BinaryOp::Multiply, meter),
        "div" => binary(BinaryOp::Divide, meter),
        "mod" => binary(BinaryOp::Modulo, meter),
        "neg" => match a.negate(meter) {
            Ok(n) => render(&n),
            Err(e) => format!("E:{}", e.sqlstate()),
        },
        "cmp" => match a.compare(b.as_ref().expect("a second operand"), meter) {
            Ordering::Less => "-1".to_string(),
            Ordering::Equal => "0".to_string(),
            Ordering::Greater => "1".to_string(),
        },
        "dbl" => format!("f:{:x}", a.to_f64(meter).to_bits()),
        "dec" => {
            let Num::Double(v) = a else {
                panic!("dec takes a double")
            };
            let d = Dec::from_f64(*v).expect("a finite double");
            format!("d:{}:{}:{}", d.unscaled_string(), d.scale(), d.precision())
        }
        "idx" => format!("l:{}", a.to_index(meter)),
        _ => panic!("unknown op {op}"),
    }
}

#[test]
fn plk_numeric_golden() {
    let golden = include_str!("data/num_golden.tsv");
    let mut failures = Vec::new();
    let mut count = 0;
    for line in golden.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        let [op, a, b, expected] = fields[..] else {
            panic!("bad line {line}")
        };
        let b = (b != "-").then(|| parse(b));
        let got = answer(op, &parse(a), b, &mut Meter::new());
        if got != expected {
            failures.push(format!("{line}\n  got {got}"));
        }
        count += 1;
    }
    assert_eq!(count, 26_961);
    assert!(
        failures.is_empty(),
        "{} of {count} differ from PLK, first ones:\n{}",
        failures.len(),
        failures[..failures.len().min(20)].join("\n")
    );
}
