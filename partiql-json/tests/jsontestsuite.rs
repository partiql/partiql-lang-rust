//! JSONTestSuite's parsing tests (nst/JSONTestSuite, MIT). `tests/data/JSONTestSuite/test_parsing.jsonl` holds each
//! file of its `test_parsing` directory, as bytes, with PLK 1.9.0's result, written by the golden generator. Each
//! file is read through `parse_utf8`, with unique keys off, because the `y_object_duplicated_key*` files repeat
//! keys. Every `y_` file parses and every `n_` file fails. Every file, `i_` files included, gives PLK's result, and a
//! file that is UTF-8 gives it on the exact path alone too.

mod common;

use partiql_json::{parse_utf8, JsonTextParser};
use serde_json::Value;

const SUITE: &str = include_str!("data/JSONTestSuite/test_parsing.jsonl");

#[test]
fn every_file_gives_plks_result() {
    let mut lines = SUITE.lines();
    let header: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    let mut failures = Vec::new();
    let mut count = 0;
    for line in lines {
        count += 1;
        let case: Value = serde_json::from_str(line).unwrap();
        let name = case["name"].as_str().unwrap();
        let bytes = common::input_bytes(case["input"].as_array().unwrap());
        let got = parse_utf8(&bytes, false);
        if name.starts_with("y_") && got.is_err() {
            failures.push(format!("{name}: must parse"));
        }
        if name.starts_with("n_") && got.is_ok() {
            failures.push(format!("{name}: must fail"));
        }
        let want = case["result"].as_object().unwrap();
        failures.extend(common::compare(name, got, want, false));
        if let Ok(text) = std::str::from_utf8(&bytes) {
            let exact = JsonTextParser::new().parse_without_fast_path(text, false);
            failures.extend(common::compare(
                &format!("{name} (exact path)"),
                exact,
                want,
                false,
            ));
        }
    }
    // The suite has 318 files: 95 `y_`, 188 `n_` and 35 `i_`.
    assert_eq!(count, 318);
    assert_eq!(count, header["cases"].as_u64().unwrap() as usize);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
