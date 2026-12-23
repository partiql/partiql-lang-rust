//! The reader's differential test: 50,000 paths, PLK's test paths and mutations of them, each with PLK 1.9.0's
//! answer (`data/reader_golden.tsv`). The answer is the printed IR, or the error's code, REASON and OFFSET, or its
//! code and LIMIT. `plk-oracle/README.md` says how the file is made. The expected value of a mismatch is PLK's.

use partiql_json::path::{compile, JsonPath, PathError};

/// Compiles `path` with every variable it uses bound, as PLK's `JsonPathReader.read` doesn't check SR 4.
fn read(path: &str) -> Result<JsonPath, PathError> {
    let mut names: Vec<String> = Vec::new();
    // Each round binds one more variable, and a path has fewer variables than characters
    for _ in 0..=path.len() {
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        match compile(path, &refs) {
            Err(PathError::InvalidJsonPath {
                reason,
                offset: None,
                ..
            }) => {
                let name = reason
                    .strip_prefix("no PASSING argument is named ")
                    .unwrap_or_else(|| panic!("{path:?}: {reason}"));
                names.push(name.to_string());
            }
            other => return other,
        }
    }
    panic!("{path:?} names no new variable");
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('u') => {
                let hex: String = chars.by_ref().skip(1).take_while(|c| *c != '}').collect();
                out.push(
                    char::from_u32(u32::from_str_radix(&hex, 16).expect("hex")).expect("a char"),
                );
            }
            other => panic!("bad escape {other:?}"),
        }
    }
    out
}

fn answer(path: &str) -> String {
    match read(path) {
        Ok(p) => format!("OK\t{}", p.to_sexp()),
        Err(PathError::InvalidJsonPath {
            reason,
            offset: Some(o),
            ..
        }) => format!("SYNTAX\t{o}\t{reason}"),
        Err(e) => format!(
            "ERROR\t{}\t{}",
            e.code().name(),
            e.limit().map_or("-", |l| l.name())
        ),
    }
}

#[test]
fn every_path_gets_plks_answer() {
    let file = format!(
        "{}/tests/data/reader_golden.tsv",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(file).expect("the golden file");
    let mut failures = Vec::new();
    let mut count = 0;
    for line in text.lines() {
        let (path, expected) = line.split_once('\t').expect("a tab");
        let (path, expected) = (unescape(path), unescape(expected));
        count += 1;
        let actual = answer(&path);
        if actual != expected {
            failures.push(format!("{path:?}\n  PLK: {expected:?}\n  PLR: {actual:?}"));
        }
    }
    assert_eq!(count, 50_000);
    assert!(
        failures.is_empty(),
        "{} of {count} differ:\n{}",
        failures.len(),
        failures
            .iter()
            .take(40)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
