#![no_main]
//! Any string as a path, with the variables it names bound. `compile` must not panic, and may only fail with a
//! compile-time code. A path that compiles must print, and must compile again from its serialized form.

use libfuzzer_sys::fuzz_target;
use partiql_json::path::{compile, JsonPath, PathError, PathErrorCode};

fuzz_target!(|data: &[u8]| {
    let Ok(path) = std::str::from_utf8(data) else {
        return;
    };
    // Bind each variable the path names, one at a time, as the operators do with PASSING.
    let mut names: Vec<String> = Vec::new();
    let result = loop {
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        match compile(path, &refs) {
            Err(PathError::InvalidJsonPath { reason, offset: None, .. }) if names.len() < 10_000 => {
                let name = reason
                    .strip_prefix("no PASSING argument is named ")
                    .expect("an unbound variable");
                names.push(name.to_string());
            }
            other => break other,
        }
    };
    match result {
        Ok(p) => {
            let _ = p.to_sexp();
            let refs: Vec<&str> = names.iter().map(String::as_str).collect();
            p.bind(&refs).expect("binds");
            let json = serde_json::to_string(&p).expect("serializes");
            let back: JsonPath = serde_json::from_str(&json).expect("compiles again");
            assert_eq!(back.to_sexp(), p.to_sexp());
        }
        Err(e) => {
            assert!(matches!(
                e.code(),
                PathErrorCode::InvalidJsonPath | PathErrorCode::JsonLimitExceeded | PathErrorCode::FeatureNotSupported
            ));
            if let Some(o) = e.offset() {
                assert!(o <= path.chars().count() as u64, "{e}");
            }
        }
    }
});
