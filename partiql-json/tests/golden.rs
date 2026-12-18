//! Checks every case of the golden file, `tests/data/plk-golden/text-golden.jsonl`, which PLK 1.9.0's own
//! `JsonTextParser` produced. See `tests/data/plk-golden/README.md`.

mod common;

use partiql_json::{parse, parse_utf8};
use serde_json::Value;

const GOLDEN: &str = include_str!("data/plk-golden/text-golden.jsonl");

/// Cases whose OFFSET doesn't match PLK yet. Code and REASON must always match.
const OFFSET_MISMATCHES: &[&str] = &[];

fn input_text(parts: &[Value]) -> String {
    let mut s = String::new();
    for p in parts {
        let t = p["text"].as_str().expect("a text part");
        let n = p.get("repeat").and_then(Value::as_u64).unwrap_or(1) as usize;
        s.push_str(&t.repeat(n));
    }
    s
}

fn input_bytes(parts: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in parts {
        let n = p.get("repeat").and_then(Value::as_u64).unwrap_or(1) as usize;
        let chunk: Vec<u8> = match (p.get("text"), p.get("hex")) {
            (Some(t), _) => t.as_str().unwrap().as_bytes().to_vec(),
            (_, Some(h)) => {
                let h = h.as_str().unwrap();
                (0..h.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap())
                    .collect()
            }
            _ => panic!("a part with no text or bytes"),
        };
        for _ in 0..n {
            out.extend_from_slice(&chunk);
        }
    }
    out
}

#[test]
fn every_golden_case_matches_plk() {
    let mut lines = GOLDEN.lines();
    let header: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    let mut failures = Vec::new();
    let mut count = 0;
    for line in lines {
        count += 1;
        let case: Value = serde_json::from_str(line).unwrap();
        let name = case["name"].as_str().unwrap();
        let unique = case["unique"].as_bool().unwrap();
        let parts = case["input"].as_array().unwrap();
        let got = if case["entry"] == "utf8" {
            parse_utf8(&input_bytes(parts), unique)
        } else {
            parse(&input_text(parts), unique)
        };
        let want = case["result"].as_object().unwrap();
        let skip_offset = OFFSET_MISMATCHES.contains(&name);
        if let Some(f) = common::compare(name, got, want, skip_offset) {
            failures.push(f);
        }
    }
    assert_eq!(count, header["cases"].as_u64().unwrap() as usize);
    assert!(
        failures.is_empty(),
        "{} of {count} cases differ from PLK:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
