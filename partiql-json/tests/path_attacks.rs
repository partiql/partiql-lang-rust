//! In a release build, a path call that uses the whole default budget, `DEFAULT_MAX_JSON_STEPS`, stops on each
//! attack document: a key scan, a long string compare, and a filter that compares every pair of a large array. Each
//! must stop with JSON_LIMIT_EXCEEDED, LIMIT `path evaluation steps`. Each call takes well under a second on a laptop, but a
//! shared CI runner can be several times slower, so the time bound is a loose 10 seconds by default, there only to
//! catch a budget that stopped bounding the work. Set `PARTIQL_JSON_ATTACK_MAX_MS` for a tighter bound. A debug
//! build is too slow to time, so the tests run only with `cargo test --release`.

use std::time::{Duration, Instant};

use partiql_json::path::{compile, EvalError, PathLimits, PathScratch, DEFAULT_MAX_JSON_STEPS};
use partiql_json::{JsonError, JsonLimit};
use partiql_json_item::{JsonBuilder, JsonItem};

/// The time bound: `PARTIQL_JSON_ATTACK_MAX_MS` milliseconds if it is set, else 10 seconds.
fn max_time() -> Duration {
    match std::env::var("PARTIQL_JSON_ATTACK_MAX_MS") {
        Ok(ms) => Duration::from_millis(ms.parse().unwrap_or_else(|_| {
            panic!("PARTIQL_JSON_ATTACK_MAX_MS is a number of milliseconds, got {ms:?}")
        })),
        Err(_) => Duration::from_secs(10),
    }
}

fn stops_in_time(path: &str, doc: &JsonItem) -> Duration {
    let p = compile(path, &[]).unwrap();
    let bound = p.bind(&[]).unwrap();
    let mut scratch = PathScratch::new();
    let limits = PathLimits::default();
    assert_eq!(limits.max_steps(), DEFAULT_MAX_JSON_STEPS);
    let start = Instant::now();
    let r = p.evaluate(&bound, &mut scratch, doc.view(), &[], &limits);
    let took = start.elapsed();
    match r {
        Err(EvalError::Fatal(JsonError::JsonLimitExceeded {
            limit: JsonLimit::PathSteps,
            ..
        })) => {}
        Ok(r) => panic!("{path:.60}: finished in {} steps", r.steps()),
        Err(e) => panic!("{path:.60}: {e}"),
    }
    println!("{:.60}: {took:?}", path);
    assert!(took < max_time(), "{path:.60}: {took:?}");
    took
}

#[test]
#[cfg_attr(debug_assertions, ignore = "times a release build")]
fn a_key_scan_stops_at_the_budget() {
    // An object of 3,000,000 members, read 2^22 times by a member step that finds none of them. The JSON text
    // would pass the text limit, so the tape is built directly.
    let mut b = JsonBuilder::new();
    b.begin_object().unwrap();
    for i in 0..3_000_000u32 {
        b.key(&format!("k{i:07}")).unwrap();
        b.int(0).unwrap();
    }
    b.end().unwrap();
    let doc = b.finish().unwrap();
    stops_in_time(&format!("lax ${}.zzz", "[0,0]".repeat(22)), &doc);
}

#[test]
#[cfg_attr(debug_assertions, ignore = "times a release build")]
fn a_long_string_compare_stops_at_the_budget() {
    // 4,096 by 4,096 compares of two 5,000,000-character strings: 8.4 * 10^13 bytes without the per-byte charge.
    let s = "a".repeat(5_000_000);
    let doc = partiql_json::parse(&format!("\"{s}\""), false).unwrap();
    let grow = "[0,0]".repeat(12);
    stops_in_time(&format!("lax ${grow} ? (@ == ${grow})"), &doc);
    // 8,192 tests of a 1,000,000-byte prefix.
    let prefix = "a".repeat(1_000_000);
    stops_in_time(
        &format!("lax ${grow}[0,0] ? (@ starts with \"{prefix}\")"),
        &doc,
    );
}

#[test]
#[cfg_attr(debug_assertions, ignore = "times a release build")]
fn a_pairwise_filter_stops_at_the_budget() {
    // 10^8 pairs, each about one step: this measures the cost of a step.
    let ints = (0..10_000)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let doc = partiql_json::parse(&format!("[{ints}]"), false).unwrap();
    let took = stops_in_time("lax $[*] ? (@ == $[*])", &doc);
    println!(
        "about {:.1} ns per step",
        took.as_nanos() as f64 / DEFAULT_MAX_JSON_STEPS as f64
    );
    // Doubles against decimals, the exact comparison's slowest common pair.
    let mixed = (0..10_000)
        .map(|i| {
            if i % 2 == 0 {
                format!("{i}.5e0")
            } else {
                format!("{i}.25")
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    let doc = partiql_json::parse(&format!("[{mixed}]"), false).unwrap();
    stops_in_time("lax $[*] ? (@ == $[*])", &doc);
}

#[test]
#[cfg_attr(debug_assertions, ignore = "times a release build")]
fn item_methods_on_long_strings_stop_at_the_budget() {
    // 4,096 by 4,096 conversions of a 5,000,000-character string, each read in full: by its trim, its pattern or
    // its lowercasing. Each costs one step per 64 bytes it reads.
    let padded = format!("{}1", " ".repeat(4_999_999));
    let doc = partiql_json::parse(&format!("\"{padded}\""), false).unwrap();
    let grow = "[0,0]".repeat(12);
    for method in ["double()", "number()", "boolean()", "date()", "timestamp()"] {
        stops_in_time(&format!("lax ${grow} ? (exists (${grow}.{method}))"), &doc);
    }
    // `.string()` of a 1,000-digit number makes a new string each time.
    let big = format!("1{}", "0".repeat(999));
    let doc = partiql_json::parse(&big, false).unwrap();
    stops_in_time(&format!("lax ${grow} ? (exists (${grow}.string()))"), &doc);
}
