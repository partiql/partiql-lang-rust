#![no_main]
//! A path and a JSON text, split at the first NUL byte, through `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS`. A path
//! of member steps over text is read in one pass, without the text's item. The three operators must give the same
//! results and the same errors that way as through the parser and the evaluator. When the path isn't one of member
//! steps, `lax $.a` and `strict $.a.b` are tried on the text instead.

#[path = "../../tests/common/members.rs"]
mod members;

use std::cell::RefCell;

use libfuzzer_sys::fuzz_target;
use members::Ways;
use partiql_json::ops::JsonOpSite;
use partiql_json::path::ir::PathExpr;
use partiql_json::path::{compile, JsonPath, PathLimits};

thread_local! {
    /// Kept from one input to the next, as an engine keeps a site's buffers.
    static WAYS: RefCell<Ways> = RefCell::new(Ways::new());
}

fn check(path: &JsonPath, text: &str) {
    let site = JsonOpSite::new(path, &[], vec![]).expect("a site");
    let limits = PathLimits::default().with_max_steps(1_000_000);
    WAYS.with(|w| {
        let mut w = w.borrow_mut();
        w.check_warm(&site, text, limits);
        w.check(&site, text, limits.with_max_steps(text.len() as u64 % 16));
    });
}

fuzz_target!(|data: &[u8]| {
    let Some(split) = data.iter().position(|b| *b == 0) else {
        return;
    };
    let (path, text) = data.split_at(split);
    let (Ok(path), Ok(text)) = (std::str::from_utf8(path), std::str::from_utf8(&text[1..])) else {
        return;
    };
    match compile(path, &[]) {
        Ok(p) if matches!(p.root(), PathExpr::Member { .. }) => check(&p, text),
        _ => {
            for path in ["lax $.a", "strict $.a.b"] {
                check(&compile(path, &[]).expect("a path"), text);
            }
        }
    }
});
