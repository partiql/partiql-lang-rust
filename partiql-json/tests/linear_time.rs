//! Adversarial texts parse in time linear in their size.
//!
//! Each test parses the same shape at two sizes, a quarter size and full size, and compares the time per byte.
//! A linear shape gives a ratio near 1, and a quadratic one gives 4, so the bound is 2.5. The ratio compares a shape
//! with itself, so it doesn't depend on how fast the machine is.
//!
//! Cargo runs a binary's tests on parallel threads, and timings taken while other tests compete for the CPU and
//! memory bandwidth are noise. So every test holds [`TIMING`] while it measures, and the two sizes are timed in
//! alternation, keeping the shortest of five runs of each. Load from other processes mostly slows both sizes alike,
//! and a check that still fails is measured again, up to three times.
//!
//! The full texts are 16 MB, under the text limit, in a release build and 4 MB in a debug build, which is about
//! 15 times slower.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use partiql_json::{parse, JsonErrorCode};

/// Held while a test measures, so the tests in this binary never time each other.
static TIMING: Mutex<()> = Mutex::new(());

/// The most the time per byte may grow from a quarter size to full size.
const MAX_RATIO: f64 = 2.5;

const RUNS: usize = 5;

/// How many times a check is measured before it fails.
const ATTEMPTS: usize = 3;

fn size() -> usize {
    if cfg!(debug_assertions) {
        4_000_000
    } else {
        16_000_000
    }
}

/// The shortest parse of each text, in seconds per byte. The texts are timed in turn, run by run.
fn times_per_byte(texts: [&str; 2], unique_keys: bool, must_parse: bool) -> [f64; 2] {
    let _guard = TIMING.lock().unwrap_or_else(|e| e.into_inner());
    let mut best = [Duration::MAX; 2];
    for _ in 0..RUNS {
        for (text, best) in texts.iter().zip(best.iter_mut()) {
            let start = Instant::now();
            let r = parse(text, unique_keys);
            *best = (*best).min(start.elapsed());
            if must_parse {
                r.unwrap_or_else(|e| panic!("{e}"));
            }
        }
    }
    let [a, b] = best;
    [
        a.as_secs_f64() / texts[0].len() as f64,
        b.as_secs_f64() / texts[1].len() as f64,
    ]
}

/// Checks that `shape` at full size costs at most [`MAX_RATIO`] times as much per byte as at a quarter size.
///
/// A burst of load from other processes can still land on one size's runs. So a failed check is measured again,
/// up to [`ATTEMPTS`] times. A shape that is really quadratic fails every attempt.
fn check(name: &str, shape: impl Fn(usize) -> String, unique_keys: bool, must_parse: bool) {
    let small = shape(size() / 4);
    let large = shape(size());
    let mut last = String::new();
    for _ in 0..ATTEMPTS {
        let [s, l] = times_per_byte([&small, &large], unique_keys, must_parse);
        if l <= s * MAX_RATIO {
            return;
        }
        last = format!(
            "{name}: {:.2} ns per byte at {} bytes, {:.2} at {} bytes",
            l * 1e9,
            large.len(),
            s * 1e9,
            small.len()
        );
    }
    panic!("{last}");
}

#[test]
fn ordinary_rows() {
    // An array of rows of about 300 bytes, nested 3 levels.
    let row = r#"{"id":12345,"name":"customer name here","tags":["a","b","c"],"addr":{"city":"Seattle","zip":"98109","geo":[47.6,-122.3]},"score":10.5,"ok":true,"note":"some text with \"escapes\" and \u00e9"}"#;
    check(
        "ordinary rows",
        |size| {
            let mut t = String::with_capacity(size + row.len());
            t.push('[');
            while t.len() + row.len() + 2 < size {
                t.push_str(row);
                t.push(',');
            }
            t.push_str("1]");
            t
        },
        true,
        true,
    );
}

#[test]
fn a_wide_object_then_many_small_objects_with_unique_keys() {
    // One object with about a third of the text in keys, then small objects. Each small object reuses a pooled
    // key set, and the wide object's large set is not pooled, so each small object costs its own size.
    check(
        "wide then small",
        |size| {
            let n = size / 30;
            let mut t = String::from("[{");
            for i in 0..n {
                if i > 0 {
                    t.push(',');
                }
                t.push_str(&format!("\"k{i}\":0"));
            }
            t.push('}');
            while t.len() < size {
                t.push_str(",{\"a\":1,\"b\":2}");
            }
            t.push(']');
            t
        },
        true,
        true,
    );
}

#[test]
fn a_wide_object_of_escaped_keys_with_unique_keys() {
    check(
        "escaped keys",
        |size| {
            let mut t = String::from("{");
            let mut i = 0;
            while t.len() < size {
                if i > 0 {
                    t.push(',');
                }
                t.push_str(&format!("\"\\u0041{i}\":0"));
                i += 1;
            }
            t.push('}');
            t
        },
        true,
        true,
    );
}

#[test]
fn levels_254_deep_around_a_wide_array() {
    check(
        "254 levels",
        |size| {
            let mut t = "[".repeat(254);
            t.push('1');
            while t.len() < size {
                t.push_str(",1");
            }
            t.push_str(&"]".repeat(254));
            t
        },
        false,
        true,
    );
}

#[test]
fn many_39_digit_numbers() {
    let n = "123456789012345678901234567890123456789";
    check(
        "39-digit numbers",
        |size| {
            let mut t = String::from("[");
            t.push_str(n);
            while t.len() < size {
                t.push(',');
                t.push_str(n);
            }
            t.push(']');
            t
        },
        false,
        true,
    );
}

/// Checks that `long` fails with `code` in about the time `short` does: the error comes before the rest of the text
/// is read. A full read would cost thousands of times as much. The bound is generous, because both times are a few
/// microseconds.
fn check_stops_at_once(short: &str, long: &str, code: JsonErrorCode) {
    /// Runs of each text. One takes microseconds.
    const STOP_RUNS: usize = 50;
    /// The most the time may grow, and the timer noise allowed on top.
    const STOP_RATIO: u32 = 20;
    const STOP_NOISE: Duration = Duration::from_micros(200);
    let _guard = TIMING.lock().unwrap_or_else(|e| e.into_inner());
    let mut last = String::new();
    for _ in 0..ATTEMPTS {
        let mut best = [Duration::MAX; 2];
        for _ in 0..STOP_RUNS {
            for (text, best) in [short, long].iter().zip(best.iter_mut()) {
                let start = Instant::now();
                let e = parse(text, false).unwrap_err();
                *best = (*best).min(start.elapsed());
                assert_eq!(e.code(), code);
            }
        }
        let [s, l] = best;
        if l <= s * STOP_RATIO + STOP_NOISE {
            return;
        }
        last = format!("{s:?} for {} bytes, {l:?} for {}", short.len(), long.len());
    }
    panic!("{last}");
}

#[test]
fn long_invalid_words() {
    // Jackson's error stops 256 characters into a bad word, so a long word costs no more than a short one.
    let word = |n| format!("[{}]", "a".repeat(n));
    check_stops_at_once(&word(1_000), &word(size()), JsonErrorCode::InvalidJsonText);
}

#[test]
fn repeated_maximum_length_keys() {
    // Objects of one 50,000-unit key each, the same key in every object, with unique keys: each key is hashed
    // once and compared only within its own object.
    let key = "k".repeat(partiql_json::MAX_KEY_LENGTH);
    check(
        "long keys",
        |size| {
            let mut t = String::from("[");
            while t.len() < size {
                if t.len() > 1 {
                    t.push(',');
                }
                t.push_str(&format!("{{\"{key}\":1}}"));
            }
            t.push(']');
            t
        },
        true,
        true,
    );
}

#[test]
fn deep_nesting_past_the_limit_stops_at_once() {
    // The depth check fires at the 256th `[`, before the rest of the text is read
    let open = |n| "[".repeat(n);
    check_stops_at_once(
        &open(1_000),
        &open(size()),
        JsonErrorCode::JsonLimitExceeded,
    );
}
