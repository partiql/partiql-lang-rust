use serde_json::{json, to_string_pretty, Value};
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::process::exit;

#[path = "../test_run.rs"]
mod test_run;
use test_run::read_test_run;

/// Generates a [shields.io endpoint badge](https://shields.io/badges/endpoint-badge) JSON file
/// summarizing the pass rate of a conformance test run.
///
/// Reads the libtest JSON output of `cargo test` (as consumed by `generate_cts_report`) rather
/// than the conformance report, so that it can check that the run completed. If [`read_test_run`]
/// rejects the run as incomplete, it writes nothing and exits non-zero, so that a broken run never
/// replaces a published badge.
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
    let run = match read_test_run(lines) {
        Ok(run) => run,
        Err(e) => {
            eprintln!("Not generating a badge for `{cargo_test_source_file}`: {e}");
            exit(1);
        }
    };

    let badge = badge(label, run.passing.len(), run.failing.len());

    File::create(output_file_name)
        .expect("File create")
        .write_all(
            to_string_pretty(&badge)
                .expect("to_string_pretty")
                .as_bytes(),
        )
        .expect("Failure when writing to file")
}

/// Builds the badge for `passing` of `passing + failing` tests. Ignored tests are not counted.
fn badge(label: &str, passing: usize, failing: usize) -> Value {
    let total = passing + failing;
    // Rounded down so the badge never claims a higher rate than was achieved (e.g. 100%).
    let (message, color) = match (passing * 1000).checked_div(total) {
        // Unreachable from `main`, since `read_test_run` rejects runs with no passing or failing tests; kept so that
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
