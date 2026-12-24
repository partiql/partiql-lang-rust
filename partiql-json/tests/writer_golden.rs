//! Checks the writer against PLK 1.9.0's own `JsonTextWriter`, byte for byte:
//! - the `written` text of every success in `tests/data/plk-golden/text-golden.jsonl`;
//! - `tests/data/double_cases.tsv`: chosen doubles, with their bits;
//! - `tests/data/double_random.txt`: 100,000 doubles from random bits, then 10,000 from [2^50, 2^51), where ties
//!   occur. The bits come from SplitMix64 with seed 6, as in `tests/plk-oracle/PlkDoubleOracle.java`.
//!
//! `tests/plk-oracle/README.md` gives the steps to make the double files again.

mod common;

use partiql_json::{parse, parse_utf8, write};
use partiql_json_item::{JsonBuilder, JsonItem};
use serde_json::Value;

const GOLDEN: &str = include_str!("data/plk-golden/text-golden.jsonl");
const DOUBLE_CASES: &str = include_str!("data/double_cases.tsv");
const DOUBLE_RANDOM: &str = include_str!("data/double_random.txt");

fn written(item: &JsonItem) -> String {
    write(item.view(), usize::MAX).unwrap().unwrap()
}

/// The double's text, after checking that it reads back as the same double.
fn double_text(bits: u64) -> String {
    let mut b = JsonBuilder::new();
    b.double(f64::from_bits(bits)).unwrap();
    let item = b.finish().unwrap();
    let text = written(&item);
    let back = parse(&text, false).unwrap();
    assert_eq!(back.to_stored(), item.to_stored(), "{bits:016x} {text}");
    text
}

#[test]
fn every_golden_success_is_written_as_plk_writes_it() {
    let mut failures = Vec::new();
    let mut count = 0;
    for line in GOLDEN.lines().skip(1) {
        let case: Value = serde_json::from_str(line).unwrap();
        let result = &case["result"];
        if result["ok"] != true {
            continue;
        }
        count += 1;
        let parts = case["input"].as_array().unwrap();
        let unique = case["unique"].as_bool().unwrap();
        let item = if case["entry"] == "utf8" {
            parse_utf8(&common::input_bytes(parts), unique)
        } else {
            parse(&common::input_text(parts), unique)
        }
        .unwrap();
        let got = written(&item);
        let same = match result.get("written") {
            Some(w) => w.as_str() == Some(got.as_str()),
            None => {
                result["written_len"].as_u64() == Some(got.encode_utf16().count() as u64)
                    && result["written_fnv"].as_str() == Some(common::fnv(&got).as_str())
            }
        };
        if !same {
            let name = case["name"].as_str().unwrap();
            let want = match result.get("written") {
                Some(w) => format!("{w:.200}"),
                None => format!(
                    "{} units with hash {}",
                    result["written_len"], result["written_fnv"]
                ),
            };
            failures.push(format!("{name}: got {got:.200}, want {want}"));
        }
    }
    assert!(count >= 100, "{count}");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn chosen_doubles_are_written_as_plk_writes_them() {
    let mut failures = Vec::new();
    let mut count = 0;
    for line in DOUBLE_CASES.lines() {
        let (bits, want) = line.split_once('\t').unwrap();
        let bits = u64::from_str_radix(bits, 16).unwrap();
        count += 1;
        let got = double_text(bits);
        if got != want {
            failures.push(format!("{bits:016x}: got {got}, want {want}"));
        }
    }
    assert!(count > 4_000, "{count}");
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// SplitMix64, as `PlkDoubleOracle.java`.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

#[test]
fn random_doubles_are_written_as_plk_writes_them() {
    let mut lines = DOUBLE_RANDOM.lines();
    assert!(lines
        .next()
        .unwrap()
        .starts_with("# PlkDoubleOracle random: SplitMix64 seed 6, 100000"));
    let mut rng = SplitMix64(6);
    let mut bits = Vec::new();
    while bits.len() < 100_000 {
        let b = rng.next();
        if f64::from_bits(b).is_finite() {
            bits.push(b);
        }
    }
    for _ in 0..10_000 {
        bits.push((0x431 << 52) | (rng.next() & ((1 << 52) - 1)));
    }
    let wants: Vec<&str> = lines.collect();
    assert_eq!(wants.len(), bits.len());
    let mut failures = Vec::new();
    let mut ties = 0;
    for (b, want) in bits.iter().zip(wants) {
        let got = double_text(*b);
        if got != want {
            failures.push(format!("{b:016x}: got {got}, want {want}"));
        }
        // How many PLK breaks differently from Rust's `{:e}`, to show the tie rule is exercised.
        let rust = format!("{:e}", f64::from_bits(*b).abs());
        if digits(&rust) != digits(want) {
            ties += 1;
        }
    }
    assert!(
        failures.is_empty(),
        "{} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert!(ties > 0, "no tie in the random doubles");
}

/// The significant digits of a double's text, without trailing zeros.
fn digits(s: &str) -> String {
    let mantissa = s.split(['e', 'E']).next().unwrap();
    let d: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    d.trim_end_matches('0').to_string()
}
