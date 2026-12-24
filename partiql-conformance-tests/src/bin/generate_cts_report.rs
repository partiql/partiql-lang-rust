use serde_json::{json, to_string_pretty};
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::process::exit;

#[path = "../test_run.rs"]
mod test_run;
use test_run::read_test_run;

/// Generates a conformance report detailing the passing and failing tests due to a conformance test
/// run.
///
/// If [`read_test_run`] rejects the run as incomplete, it writes nothing and exits non-zero. A report of a partial run
/// lacks tests, and a comparison with it can miss a regression.
///
/// Requires passing in the following arguments:
/// 1. Path to source cargo test run as json
/// 2. Commit hash for the test run (will be included in the generated conformance report)
/// 3. Output conformance report path
fn main() {
    let args: Vec<String> = env::args().collect();

    if args.len() != 4 {
        println!("Requires passing in 3 arguments to `generate_cts_report`. Usage:");
        println!("    generate_cts_report <path to cargo test run as json> <commit hash of cargo test run> <output report path>");
        exit(1);
    }

    let cargo_test_source_file = &args[1];
    let commit_hash = &args[2];
    let output_file_name = &args[3];

    let file = File::open(cargo_test_source_file).expect("open");
    let lines = BufReader::new(file)
        .lines()
        .map(|line| line.expect("Error reading line"));
    let run = match read_test_run(lines) {
        Ok(run) => run,
        Err(e) => {
            eprintln!("Not generating a report for `{cargo_test_source_file}`: {e}");
            exit(1);
        }
    };

    let report_as_json = json!({
        "commit_hash": commit_hash,
        "passing": run.passing,
        "failing": run.failing,
        "ignored": run.ignored
    });

    File::create(output_file_name)
        .expect("File create")
        .write_all(
            to_string_pretty(&report_as_json)
                .expect("to_string_pretty")
                .as_bytes(),
        )
        .expect("Failure when writing to file")
}
