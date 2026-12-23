#![no_main]
//! A path and a JSON text, split at the first NUL byte. The path is compiled with each variable bound to the
//! document, and run with a budget of 1,000,000 steps. Nothing may panic. A call fails only with a status or with
//! JSON_LIMIT_EXCEEDED or FEATURE_NOT_SUPPORTED, never INTERNAL_ERROR, and a result never uses more than its budget.
//! Run it with `-timeout=1`, so a call that takes more than a second is a failure too.

use libfuzzer_sys::fuzz_target;
use partiql_json::path::{compile, EvalError, PassingValue, PathError, PathLimits, PathScratch};
use partiql_json::JsonErrorCode;

const BUDGET: u64 = 1_000_000;

fuzz_target!(|data: &[u8]| {
    let Some(split) = data.iter().position(|b| *b == 0) else {
        return;
    };
    let (path, doc) = data.split_at(split);
    let (Ok(path), Ok(doc)) = (std::str::from_utf8(path), std::str::from_utf8(&doc[1..])) else {
        return;
    };
    let Ok(doc) = partiql_json::parse(doc, false) else {
        return;
    };
    let mut names: Vec<String> = Vec::new();
    let compiled = loop {
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        match compile(path, &refs) {
            Err(PathError::InvalidJsonPath { reason, offset: None, .. }) if names.len() < 100 => {
                let Some(name) = reason.strip_prefix("no PASSING argument is named ") else {
                    return;
                };
                names.push(name.to_string());
            }
            Ok(p) => break p,
            Err(_) => return,
        }
    };
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let bound = compiled.bind(&refs).expect("binds");
    let values = vec![PassingValue::Json(doc.view()); compiled.variables().len()];
    let limits = PathLimits::default().with_max_steps(BUDGET);
    let mut scratch = PathScratch::new();
    // Twice on one scratch: a warm scratch must give the same answer.
    let mut first = None;
    for _ in 0..2 {
        let answer = match compiled.evaluate(&bound, &mut scratch, doc.view(), &values, &limits) {
            Ok(r) => {
                assert!(r.steps() <= BUDGET);
                // Every item resolves, so no item is dropped.
                assert_eq!(r.iter().count(), r.len());
                format!("ok {} {}", r.len(), r.steps())
            }
            Err(EvalError::Status(s)) => format!("status {}", s.state()),
            Err(EvalError::Fatal(e)) => {
                assert!(
                    matches!(e.code(), JsonErrorCode::JsonLimitExceeded | JsonErrorCode::FeatureNotSupported),
                    "{e}"
                );
                format!("fatal {e}")
            }
            Err(e) => panic!("{e}"),
        };
        match &first {
            None => first = Some(answer),
            Some(a) => assert_eq!(a, &answer),
        }
    }
});
