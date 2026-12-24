//! A path of member steps over JSON text is read in one pass, without the text's item. This runs the query operators
//! that way and through the parser and the evaluator, over the golden files, JSONTestSuite, the fuzz seeds and many
//! mutated texts, and every answer must be the same.

mod common;

use common::members::Ways;
use partiql_json::ops::{
    json_exists, JsonExistsOn, JsonOpSite, OpCx, OpScratch, SqlIn, UNUSED_DATE,
};
use partiql_json::path::ir::PathExpr;
use partiql_json::path::{compile, PathLimits};
use partiql_json::{MAX_DEPTH, MAX_KEY_LENGTH, MAX_STRING_LENGTH};
use serde_json::Value;

const SUITE: &str = include_str!("data/JSONTestSuite/test_parsing.jsonl");
const TEXTS: &str = include_str!("data/plk-golden/text-golden.jsonl");
const PATHS: [&str; 2] = [
    include_str!("data/eval_golden.tsv"),
    include_str!("data/methods_golden.tsv"),
];

fn site(path: &str) -> JsonOpSite {
    let p = compile(path, &[]).expect("a path");
    JsonOpSite::new(&p, &[], vec![]).expect("a site")
}

fn sites(paths: &[&str]) -> Vec<JsonOpSite> {
    paths
        .iter()
        .flat_map(|p| [site(&format!("lax {p}")), site(&format!("strict {p}"))])
        .collect()
}

/// `text` as it is, and in each place a member read meets a text: as the value it reads, on the chain, before the
/// member and after it.
fn placed(text: &str) -> Vec<String> {
    vec![
        text.to_string(),
        format!(r#"{{"a":{{"b":{text}}}}}"#),
        format!(r#"{{"a":{text},"b":1}}"#),
        format!(r#"{{"z":{text},"a":{{"b":"x"}}}}"#),
        format!(r#"{{"a":{{"b":"x","c":{text}}},"a":{{"b":"y"}}}}"#),
        format!(r#"{{"a":{{"b":"x"}},"z":{text}}}"#),
        format!(r#"{{"a":{{"b":"x"}}}}{text}"#),
    ]
}

fn check_placed(text: &str, sites: &[JsonOpSite], ways: &mut Ways) {
    for text in placed(text) {
        for site in sites {
            ways.check(site, &text, PathLimits::default());
        }
    }
}

/// The inputs of a golden file of texts, those that are UTF-8.
fn golden_texts(file: &str) -> Vec<String> {
    file.lines()
        .skip(1)
        .filter_map(|line| {
            let case: Value = serde_json::from_str(line).unwrap();
            String::from_utf8(common::input_bytes(case["input"].as_array().unwrap())).ok()
        })
        .collect()
}

#[test]
fn json_test_suite_agrees() {
    let sites = sites(&["$.a", "$.a.b"]);
    let mut ways = Ways::new();
    let texts = golden_texts(SUITE);
    assert!(texts.len() > 280);
    for text in texts {
        check_placed(&text, &sites, &mut ways);
    }
}

#[test]
fn the_parsers_golden_texts_agree() {
    let sites = sites(&["$.a", "$.a.b"]);
    let mut ways = Ways::new();
    for text in golden_texts(TEXTS) {
        if text.len() < 4_000 {
            check_placed(&text, &sites, &mut ways);
        } else if text.len() < 200_000 {
            // Longer texts take long in a debug build. `texts_at_the_parsers_limits_agree` has them.
            ways.check(&sites[0], &text, PathLimits::default());
        }
    }
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(match chars.next() {
                Some('t') => '\t',
                Some('n') => '\n',
                Some('r') => '\r',
                Some(c) => c,
                None => panic!("a bare escape"),
            }),
            c => out.push(c),
        }
    }
    out
}

#[test]
fn the_evaluators_golden_paths_and_documents_agree() {
    let mut ways = Ways::new();
    let fixed = sites(&["$.a", "$.b.a", "$.zz"]);
    let mut paths = 0;
    let mut last = String::new();
    for line in PATHS.iter().flat_map(|f| f.lines()) {
        let mut parts = line.splitn(3, '\t').map(unescape);
        let (path, doc) = (parts.next().unwrap(), parts.next().unwrap());
        if doc != last {
            for site in &fixed {
                ways.check(site, &doc, PathLimits::default());
            }
            last.clone_from(&doc);
        }
        // A path with a variable needs a PASSING argument, which turns member reads off.
        if let Ok(p) = compile(&path, &[]) {
            paths += 1;
            // Member reads are off for a path with any other step, so a sample of those is enough.
            if !matches!(p.root(), PathExpr::Member { .. }) && paths % 8 != 0 {
                continue;
            }
            let site = JsonOpSite::new(&p, &[], vec![]).unwrap();
            ways.check(&site, &doc, PathLimits::default());
        }
    }
    assert!(paths > 20_000, "{paths}");
}

#[test]
fn the_fuzz_seeds_agree() {
    let mut ways = Ways::new();
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/fuzz/inputs/eval_seed");
    let mut count = 0;
    for file in std::fs::read_dir(dir).unwrap() {
        let bytes = std::fs::read(file.unwrap().path()).unwrap();
        let Some((path, doc)) = std::str::from_utf8(&bytes).unwrap().split_once('\0') else {
            continue;
        };
        if let Ok(p) = compile(path, &[]) {
            let site = JsonOpSite::new(&p, &[], vec![]).unwrap();
            ways.check(&site, doc, PathLimits::default());
            count += 1;
        }
    }
    assert!(count > 100, "{count}");
}

const BASES: &[&str] = &[
    r#"{"id":7,"a":{"n":1,"b":"v","b":"w","c":[1,{"b":2}]},"a":{"b":3},"z":[true,false,null,{}]}"#,
    r#"{"a":{"b":"a\n\u00e9\uD83D\uDE00","x":"\"\\\/"},"\u0061":1,"y":"\uD800"}"#,
    r#"{"\u0061":{"\u0062":-12.50,"b":1},"a":0,"n":[0,-0,1e5,-2.5E-3,2147483648]}"#,
    r#" { "z" : [ [ ] , { } ] , "a" : { "b" : { "c" : [ 1 , 2 ] } } } "#,
    r#"{"a":[{"b":1},{"b":2}],"b":1}"#,
    r#"[{"a":{"b":1}}]"#,
    r#"{"a":{"b":12345678901234567890123456789012345678,"q":123456789012345678901234567890123456789}}"#,
    r#"{"a":"s","b":{"a":null}}"#,
    "{\"\u{e9}\":\"\u{1F600}\",\"a\":{\"b\":\"caf\u{e9} \u{20ac}\"}}",
];

#[test]
fn mutated_texts_agree() {
    let sites = sites(&["$.a", "$.a.b", "$.b", "$.a.b.c", "$.\"\u{e9}\""]);
    let mut ways = Ways::new();
    let mut rng = common::mutate::Rng(0x5eed_f457);
    for base in BASES {
        for i in 0..1_000 {
            let mut text = base.to_string();
            for _ in 0..i % 4 {
                text = common::mutate::mutate(&mut rng, &text);
            }
            for site in &sites {
                ways.check_warm(site, &text, PathLimits::default());
            }
        }
    }
}

#[test]
fn low_path_limits_agree() {
    let sites = sites(&["$.a", "$.a.b", "$.zz"]);
    let mut ways = Ways::new();
    for text in BASES {
        for site in &sites {
            for n in 0..40 {
                ways.check(site, text, PathLimits::default().with_max_steps(n));
            }
            for n in [0, 1, 2] {
                ways.check(
                    site,
                    text,
                    PathLimits::default().with_max_sequence_length(n),
                );
            }
            for n in [0, 12, 47, 48, 95, 96, 144, 4096] {
                // New buffers: a buffer that already has room never reaches this limit.
                let mut ways = Ways::new();
                ways.check(site, text, PathLimits::default().with_max_sequence_bytes(n));
            }
        }
    }
    // The smallest texts, where the reader's bound on the evaluator's steps has the least room.
    for text in [
        "1",
        "{}",
        "[]",
        r#""""#,
        r#"{"":1}"#,
        r#"{"a":1}"#,
        r#"{"a":{}}"#,
        r#"{"a":{"b":1}}"#,
    ] {
        for site in &self::sites(&["$.a", "$.a.b", "$.a.b.c", "$.\"\""]) {
            for n in 0..12 {
                ways.check(site, text, PathLimits::default().with_max_steps(n));
            }
        }
    }
    // The most steps for each byte of text: many short keys, and many keys as long as the one asked for.
    for len in [1, 63, 64, 128] {
        let others: String = (0..50)
            .map(|i| format!(r#""{}":0,"#, ["b", "c", "d"][i % 3].repeat(len)))
            .collect();
        let key = "a".repeat(len);
        let text = format!(r#"{{{others}"{key}":1}}"#);
        for site in &self::sites(&[&format!("$.{key}")]) {
            for n in 0..400 {
                ways.check(site, &text, PathLimits::default().with_max_steps(n));
            }
        }
    }
    // A key of 64 bytes costs steps to compare.
    for len in [63, 64, 200] {
        let key = "k".repeat(len);
        let text = format!(r#"{{"{}":0,"{key}":1}}"#, "j".repeat(len));
        for site in &self::sites(&[&format!("$.{key}")]) {
            for n in 0..60 {
                ways.check(site, &text, PathLimits::default().with_max_steps(n));
            }
        }
    }
}

#[test]
fn a_member_read_does_not_change_what_a_later_row_gives() {
    // The first and last rows unwrap an array of 200 items, near the byte limit. Whether the last one fits depends on
    // the order of the buffers the evaluator kept, which the middle row's call changes.
    let wide = format!(r#"[{{"a":1}}{}]"#, ",{}".repeat(199));
    let site = site("lax $.a");
    let limits = PathLimits::default().with_max_sequence_bytes(4096);
    let cx = OpCx::new(limits, UNUSED_DATE);
    let [with, without] = [
        OpScratch::always_reading_members(),
        OpScratch::without_member_reads(),
    ]
    .map(|mut scratch| {
        [&wide, r#"{"a":1}"#, &wide].map(|text| {
            let input = SqlIn::String(text);
            json_exists(&site, JsonExistsOn::Unknown, input, &[], &mut scratch, &cx)
        })
    });
    assert_eq!(with, without);
}

#[test]
fn texts_at_the_parsers_limits_agree() {
    let sites = sites(&["$.a", "$.a.b"]);
    let mut ways = Ways::new();
    // Each placed text adds 0, 1 or 2 levels.
    for depth in MAX_DEPTH - 3..MAX_DEPTH + 2 {
        for (open, close) in [("[", "]"), (r#"{"a":"#, "}")] {
            let text = format!("{}1{}", open.repeat(depth), close.repeat(depth));
            check_placed(&text, &sites, &mut ways);
        }
    }
    for len in [MAX_KEY_LENGTH, MAX_KEY_LENGTH + 1] {
        for c in ["k", "\u{e9}", "\u{1F600}", "\\n"] {
            let units = if c == "\u{1F600}" { 2 } else { 1 };
            let text = format!(r#"{{"{}":1}}"#, c.repeat(len.div_ceil(units)));
            check_placed(&text, &sites[..1], &mut ways);
        }
    }
    for len in [MAX_STRING_LENGTH, MAX_STRING_LENGTH + 1] {
        let text = format!(r#"{{"a":"{}"}}"#, "x".repeat(len));
        ways.check(&sites[0], &text, PathLimits::default());
    }
}
