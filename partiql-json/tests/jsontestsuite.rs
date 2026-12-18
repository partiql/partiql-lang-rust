//! JSONTestSuite's parsing tests (nst/JSONTestSuite, MIT), vendored in `tests/data/JSONTestSuite/`. Each file is
//! read as bytes through `parse_utf8`, with unique keys off, because the `y_object_duplicated_key*` files repeat
//! keys. Every `y_` file parses and every `n_` file fails. Every file, `i_` files included, gives PLK 1.9.0's
//! result, recorded in `plk-results.jsonl` by the golden generator.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use partiql_json::parse_utf8;
use serde_json::Value;

#[test]
fn every_file_gives_plks_result() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/JSONTestSuite");
    let results = fs::read_to_string(dir.join("plk-results.jsonl")).unwrap();
    let mut want = BTreeMap::new();
    for line in results.lines().skip(1) {
        let row: Value = serde_json::from_str(line).unwrap();
        want.insert(
            row["name"].as_str().unwrap().to_string(),
            row["result"].clone(),
        );
    }
    let mut files: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".json"))
        .collect();
    files.sort();
    assert_eq!(files.len(), want.len(), "a file without a recorded result");

    let mut failures = Vec::new();
    for name in &files {
        let bytes = fs::read(dir.join(name)).unwrap();
        let got = parse_utf8(&bytes, false);
        if name.starts_with("y_") && got.is_err() {
            failures.push(format!("{name}: must parse"));
        }
        if name.starts_with("n_") && got.is_ok() {
            failures.push(format!("{name}: must fail"));
        }
        let w = want[name].as_object().unwrap();
        if let Some(f) = common::compare(name, got, w, false) {
            failures.push(f);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
