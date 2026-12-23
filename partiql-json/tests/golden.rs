//! Checks every case of the golden file, `tests/data/plk-golden/text-golden.jsonl`, which PLK 1.9.0's own
//! `JsonTextParser` produced. See `tests/data/plk-golden/README.md`. Each case that is
//! UTF-8 runs twice: through `parse` or `parse_utf8`, which takes the fast path when it can, and through the exact path alone, which must match PLK by itself.

mod common;

use partiql_json::{parse, parse_utf8, JsonTextParser};
use serde_json::Value;

const GOLDEN: &str = include_str!("data/plk-golden/text-golden.jsonl");

/// Cases whose OFFSET doesn't match PLK yet. Code and REASON must always match.
const OFFSET_MISMATCHES: &[&str] = &[];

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
        let want = case["result"].as_object().unwrap();
        let skip_offset = OFFSET_MISMATCHES.contains(&name);
        if case["entry"] == "utf8" {
            let bytes = common::input_bytes(parts);
            let got = parse_utf8(&bytes, unique);
            failures.extend(common::compare(name, got, want, skip_offset));
            if let Ok(text) = std::str::from_utf8(&bytes) {
                let exact = JsonTextParser::new().parse_without_fast_path(text, unique);
                let exact_name = format!("{name} (exact path)");
                failures.extend(common::compare(&exact_name, exact, want, skip_offset));
            }
        } else {
            let text = common::input_text(parts);
            let got = parse(&text, unique);
            failures.extend(common::compare(name, got, want, skip_offset));
            let exact = JsonTextParser::new().parse_without_fast_path(&text, unique);
            let exact_name = format!("{name} (exact path)");
            failures.extend(common::compare(&exact_name, exact, want, skip_offset));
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
