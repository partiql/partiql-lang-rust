use serde_json::{json, to_string_pretty, Value};
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::process::exit;

/// Generates a [shields.io endpoint badge](https://shields.io/badges/endpoint-badge) JSON file
/// summarizing the pass rate of a conformance test run.
///
/// Reads the libtest JSON output of `cargo test` (as consumed by `generate_cts_report`) rather
/// than the conformance report, so that it can check that the run completed. If it did not (no
/// test suite ran, or a suite started but never finished, e.g. a compile failure or an abort), it
/// writes nothing and exits non-zero, so that a broken run never replaces a published badge.
///
/// Requires passing in the following arguments:
/// 1. Path to source cargo test run as json
/// 2. Badge label (e.g. `conformance (partiql-eval)`)
/// 3. Output badge JSON path
fn main() {
    let args: Vec<String> = env::args().collect();

    if args.len() != 4 {
        println!("Requires passing in 3 arguments to `generate_badge`. Usage:");
        println!(
            "    generate_badge <path to cargo test run as json> <badge label> <output badge path>"
        );
        exit(1);
    }

    let cargo_test_source_file = &args[1];
    let label = &args[2];
    let output_file_name = &args[3];

    let file = File::open(cargo_test_source_file).expect("open");
    let lines = BufReader::new(file)
        .lines()
        .map(|line| line.expect("Error reading line"));
    let counts = match count_tests(lines) {
        Ok(counts) => counts,
        Err(e) => {
            eprintln!("Not generating a badge for `{cargo_test_source_file}`: {e}");
            exit(1);
        }
    };

    let badge = badge(label, counts.passing, counts.failing);

    File::create(output_file_name)
        .expect("File create")
        .write_all(
            to_string_pretty(&badge)
                .expect("to_string_pretty")
                .as_bytes(),
        )
        .expect("Failure when writing to file")
}

#[derive(Debug, PartialEq, Eq)]
struct Counts {
    passing: usize,
    failing: usize,
}

/// Counts the passing and failing tests of a complete `cargo test` run, given its libtest JSON
/// output lines. Errors if the run is incomplete or empty.
fn count_tests(lines: impl IntoIterator<Item = String>) -> Result<Counts, String> {
    let mut counts = Counts {
        passing: 0,
        failing: 0,
    };
    let (mut suites_started, mut suites_finished) = (0usize, 0usize);
    for line in lines {
        let v: Value =
            serde_json::from_str(&line).map_err(|e| format!("invalid line `{line}`: {e}"))?;
        match (v["type"].as_str(), v["event"].as_str()) {
            (Some("suite"), Some("started")) => suites_started += 1,
            (Some("suite"), Some("ok" | "failed")) => suites_finished += 1,
            (Some("test"), Some("ok")) => counts.passing += 1,
            (Some("test"), Some("failed")) => counts.failing += 1,
            _ => {}
        }
    }
    if suites_started == 0 {
        return Err("no test suite ran".to_string());
    }
    if suites_finished != suites_started {
        return Err(format!(
            "{suites_started} test suite(s) started but {suites_finished} finished"
        ));
    }
    if counts.passing + counts.failing == 0 {
        return Err("no tests passed or failed".to_string());
    }
    Ok(counts)
}

/// Builds the badge for `passing` of `passing + failing` tests. Ignored tests are not counted.
fn badge(label: &str, passing: usize, failing: usize) -> Value {
    let total = passing + failing;
    // Rounded down so the badge never claims a higher rate than was achieved (e.g. 100%).
    let (message, color) = match (passing * 1000).checked_div(total) {
        // Unreachable from `main`, since `count_tests` rejects runs with no passing or failing tests; kept so that
        // `badge` is total rather than dividing by zero.
        None => ("no tests".to_string(), "lightgrey"),
        Some(tenths) => {
            let pct = format!("{}.{}%", tenths / 10, tenths % 10);
            (format!("{pct} ({passing}/{total})"), color(tenths))
        }
    };
    json!({
        "schemaVersion": 1,
        "label": label,
        "message": message,
        "color": color,
    })
}

/// Maps a pass rate in tenths of a percent to a shields.io color.
fn color(tenths: usize) -> &'static str {
    match tenths {
        1000 => "brightgreen",
        900.. => "green",
        750.. => "yellowgreen",
        500.. => "yellow",
        250.. => "orange",
        _ => "red",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|l| l.to_string()).collect()
    }

    const STARTED: &str = r#"{ "type": "suite", "event": "started", "test_count": 3 }"#;
    const PASS: &str = r#"{ "type": "test", "name": "a", "event": "ok" }"#;
    const FAIL: &str = r#"{ "type": "test", "name": "b", "event": "failed", "stdout": "" }"#;
    const IGNORE: &str = r#"{ "type": "test", "name": "c", "event": "ignored" }"#;
    const TEST_STARTED: &str = r#"{ "type": "test", "event": "started", "name": "a" }"#;
    const FINISHED: &str = r#"{ "type": "suite", "event": "failed", "passed": 1, "failed": 1 }"#;

    #[test]
    fn counts_complete_run() {
        let run = lines(&[
            STARTED,
            TEST_STARTED,
            PASS,
            FAIL,
            IGNORE,
            FINISHED,
            STARTED,
            PASS,
            r#"{ "type": "suite", "event": "ok" }"#,
        ]);
        assert_eq!(
            count_tests(run),
            Ok(Counts {
                passing: 2,
                failing: 1
            })
        );
    }

    #[test]
    fn rejects_incomplete_runs() {
        let err = |s: &str| Err(s.to_string());
        // Compile failure: nothing on stdout.
        assert_eq!(count_tests(lines(&[])), err("no test suite ran"));
        // Abort partway through a suite.
        assert_eq!(
            count_tests(lines(&[STARTED, PASS, FAIL])),
            err("1 test suite(s) started but 0 finished")
        );
        // A later suite aborted.
        assert_eq!(
            count_tests(lines(&[STARTED, PASS, FINISHED, STARTED, PASS])),
            err("2 test suite(s) started but 1 finished")
        );
        // Every test filtered out or ignored.
        assert_eq!(
            count_tests(lines(&[STARTED, IGNORE, FINISHED])),
            err("no tests passed or failed")
        );
        // Not libtest JSON.
        assert!(count_tests(lines(&["error: could not compile"]))
            .unwrap_err()
            .starts_with("invalid line `error: could not compile`"));
    }

    #[test]
    fn rate_is_rounded_down() {
        let b = badge("conformance (partiql-eval)", 6240, 2800);
        assert_eq!(b["schemaVersion"], 1);
        assert_eq!(b["label"], "conformance (partiql-eval)");
        assert_eq!(b["message"], "69.0% (6240/9040)");
        assert_eq!(b["color"], "yellow");
        assert_eq!(badge("x", 999, 1)["message"], "99.9% (999/1000)");
        assert_eq!(badge("x", 9999, 1)["message"], "99.9% (9999/10000)");
    }

    #[test]
    fn color_boundaries() {
        let color_of = |passing| badge("x", passing, 1000 - passing)["color"].clone();
        assert_eq!(color_of(1000), "brightgreen");
        assert_eq!(color_of(999), "green");
        assert_eq!(color_of(900), "green");
        assert_eq!(color_of(899), "yellowgreen");
        assert_eq!(color_of(750), "yellowgreen");
        assert_eq!(color_of(749), "yellow");
        assert_eq!(color_of(500), "yellow");
        assert_eq!(color_of(499), "orange");
        assert_eq!(color_of(250), "orange");
        assert_eq!(color_of(249), "red");
        assert_eq!(color_of(0), "red");
    }

    #[test]
    fn empty_badge() {
        let b = badge("x", 0, 0);
        assert_eq!(b["message"], "no tests");
        assert_eq!(b["color"], "lightgrey");
    }
}
