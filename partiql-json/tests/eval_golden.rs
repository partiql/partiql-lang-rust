//! The evaluator's differential tests: 20,000 random paths over random documents (`data/eval_golden.tsv`), 20,000
//! random item method paths (`data/methods_golden.tsv`), and 3,000 paths over strings the path computes
//! (`data/computed_golden.tsv`), each with PLK 1.9.0's answer. The answer is the rendered sequence, the SQLSTATE of a
//! status, the code and LIMIT of a fatal error, or `COMPILE` for a path PLK's reader refuses. `plk-oracle/README.md` says how the file is made. The
//! expected value of a mismatch is PLK's.

mod common;

use common::eval::{json, render_with, variables_of};
use partiql_json::path::{compile, EvalError, PathLimits, PathScratch};
use partiql_json::JsonError;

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
            other => panic!("bad escape {other:?}"),
        }
    }
    out
}

fn answer(path: &str, doc: &str, scratch: &mut PathScratch) -> String {
    // The oracle passes no arguments, so no golden path may name a variable
    assert_eq!(variables_of(path), Vec::<String>::new(), "{path:?}");
    let Ok(p) = compile(path, &[]) else {
        return "COMPILE".to_string();
    };
    let bound = p.bind(&[]).unwrap();
    let doc = json(doc);
    match p.evaluate(&bound, scratch, doc.view(), &[], &PathLimits::default()) {
        Ok(r) => {
            let items: Vec<String> = r.iter().map(|i| render_with(i, true)).collect();
            format!("OK\t({})", items.join(" "))
        }
        Err(EvalError::Status(s)) => format!("STATUS\t{}", s.state().code()),
        Err(EvalError::Fatal(JsonError::JsonLimitExceeded { limit, .. })) => {
            format!("FATAL\tJSON_LIMIT_EXCEEDED\t{}", limit.name())
        }
        Err(EvalError::Fatal(e)) => format!("FATAL\t{}\t-", e.code().name()),
        Err(e) => format!("OTHER\t{e}"),
    }
}

/// Runs every case of a golden file and reports the ones that differ from PLK.
fn check(text: &str, count: usize) {
    let mut scratch = PathScratch::new();
    let mut failures = Vec::new();
    let mut n = 0;
    for line in text.lines() {
        let mut parts = line.splitn(3, '\t');
        let path = unescape(parts.next().unwrap());
        let doc = unescape(parts.next().unwrap());
        let expected = unescape(parts.next().unwrap());
        n += 1;
        let got = answer(&path, &doc, &mut scratch);
        if got != expected {
            failures.push(format!(
                "{path}\n  over {doc}\n  PLK: {expected}\n  PLR: {got}"
            ));
        }
    }
    assert_eq!(n, count);
    assert!(
        failures.is_empty(),
        "{} of {n} cases differ:\n{}",
        failures.len(),
        failures
            .iter()
            .take(30)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn the_evaluator_matches_plk() {
    check(include_str!("data/eval_golden.tsv"), 20_000);
}

#[test]
fn the_item_methods_match_plk() {
    check(include_str!("data/methods_golden.tsv"), 20_000);
}

/// `starts with`, comparisons and item methods on strings the path computes: a `.keyvalue()` key, a `.type()` name and a
/// `.string()` result.
#[test]
fn computed_strings() {
    check(include_str!("data/computed_golden.tsv"), 3_000);
}
