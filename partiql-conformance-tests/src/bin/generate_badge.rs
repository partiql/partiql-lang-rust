use serde_json::{json, to_string_pretty, Value};
use std::env;
use std::fs::File;
use std::io::{BufReader, Write};
use std::process::exit;

/// Generates a [shields.io endpoint badge](https://shields.io/badges/endpoint-badge) JSON file
/// summarizing the pass rate of a conformance report produced by `generate_cts_report`.
///
/// Requires passing in the following arguments:
/// 1. Path to the conformance report
/// 2. Badge label (e.g. `conformance (legacy)`)
/// 3. Output badge JSON path
fn main() {
    let args: Vec<String> = env::args().collect();

    if args.len() != 4 {
        println!("Requires passing in 3 arguments to `generate_badge`. Usage:");
        println!(
            "    generate_badge <path to conformance report> <badge label> <output badge path>"
        );
        exit(1);
    }

    let report_file = &args[1];
    let label = &args[2];
    let output_file_name = &args[3];

    let file = File::open(report_file).expect("open");
    let report: Value = serde_json::from_reader(BufReader::new(file)).expect("from_reader");
    let count = |key: &str| report[key].as_array().map_or(0, Vec::len);

    let badge = badge(label, count("passing"), count("failing"));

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
        let b = badge("conformance (legacy)", 6240, 2800);
        assert_eq!(b["schemaVersion"], 1);
        assert_eq!(b["label"], "conformance (legacy)");
        assert_eq!(b["message"], "69.0% (6240/9040)");
        assert_eq!(b["color"], "yellow");
        assert_eq!(badge("x", 999, 1)["message"], "99.9% (999/1000)");
        assert_eq!(badge("x", 9999, 1)["message"], "99.9% (9999/10000)");
    }

    #[test]
    fn colors() {
        assert_eq!(badge("x", 1, 0)["color"], "brightgreen");
        assert_eq!(badge("x", 9, 1)["color"], "green");
        assert_eq!(badge("x", 3, 1)["color"], "yellowgreen");
        assert_eq!(badge("x", 1, 3)["color"], "orange");
        assert_eq!(badge("x", 1, 9)["color"], "red");
    }

    #[test]
    fn empty_report() {
        let b = badge("x", 0, 0);
        assert_eq!(b["message"], "no tests");
        assert_eq!(b["color"], "lightgrey");
    }
}
