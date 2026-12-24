use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::File;
use std::io::Write;
use std::iter::FromIterator;
use std::process::exit;
use std::{env, fs};

/// The most tests any list in the comparison report shows by name. A run that did not complete
/// can miss thousands of tests, and the report is posted as a PR comment, which has a size limit;
/// the rest of a list is a count that points at the two report files, which hold every name.
const MAX_LISTED: usize = 50;

#[derive(Serialize, Deserialize, Debug)]
struct CTSReport {
    commit_hash: String,
    passing: Vec<String>,
    failing: Vec<String>,
    ignored: Vec<String>,
}

/// Compares two conformance reports generated from [`generate_cts_report`], generating a comparison
/// report as markdown. The markdown report will contain the following:
/// - a table showing the number and percent of passing/failing tests in both reports
/// - number of tests passing in both reports
/// - number of tests failing in both reports
/// - number of tests passing in the first report but now fail in the second report (i.e. tests with
///   regressed behavior)
///   - also lists out these tests and gives a warning
/// - number of tests failing in the first report but now pass in the second report
///   - also lists out these tests
/// - number of tests passing in the first report but missing from the second report (removed,
///   renamed, not generated, e.g. after a test generation failure, or not run)
///   - also lists out up to [`MAX_LISTED`] of these tests and gives a warning
/// - the same for tests failing, and for tests ignored, in the first report
/// - number of tests that are new in the second report (in none of the first report's sets) and
///   fail there
///   - also lists out up to [`MAX_LISTED`] of these tests
/// - number of tests that are new in the second report and do not fail there. When the second commit adds no tests,
///   the first report is incomplete, and the numbers above say nothing about these tests
///   - also lists out up to [`MAX_LISTED`] of these tests and gives a warning
///
/// Every list is sorted and shows at most [`MAX_LISTED`] names, then a count of the rest.
///
/// Requires the 3 following arguments
/// 1. path to first conformance report (will most commonly refer to the target branch's report)
/// 2. path to second conformance report
/// 3. path to output comparison report
fn main() {
    let args: Vec<String> = env::args().collect();

    if args.len() != 4 {
        println!("Requires passing in 3 arguments to `generate_comparison_report`. Usage:");
        println!("    generate_comparison_report <path to first conformance report> <path to second conformance report> <output comparison report path>");
        exit(1);
    }
    let orig_path = &args[1];
    let new_path = &args[2];
    let output_comparison_report_path = &args[3];

    let orig_results = fs::read_to_string(orig_path).expect("read to string orig_results");
    let new_results = fs::read_to_string(new_path).expect("read to string new_results");

    let orig_report: CTSReport = serde_json::from_str(&orig_results).expect("from_str");
    let new_report: CTSReport = serde_json::from_str(&new_results).expect("from_str");

    let orig_failing: HashSet<String> = HashSet::from_iter(orig_report.failing);
    let new_failing: HashSet<String> = HashSet::from_iter(new_report.failing);

    let orig_passing: HashSet<String> = HashSet::from_iter(orig_report.passing);
    let new_passing: HashSet<String> = HashSet::from_iter(new_report.passing);

    let orig_ignored: HashSet<String> = HashSet::from_iter(orig_report.ignored);
    let new_ignored: HashSet<String> = HashSet::from_iter(new_report.ignored);

    let passing_in_both = orig_passing.intersection(&new_passing);
    let failing_in_both = orig_failing.intersection(&new_failing);
    let passing_orig_failing_new = sorted(orig_passing.intersection(&new_failing));
    let failure_orig_passing_new = sorted(orig_failing.intersection(&new_passing));
    let passing_orig_missing_new =
        missing_tests(&orig_passing, &new_passing, &new_failing, &new_ignored);
    let failing_orig_missing_new =
        missing_tests(&orig_failing, &new_passing, &new_failing, &new_ignored);
    let ignored_orig_missing_new =
        missing_tests(&orig_ignored, &new_passing, &new_failing, &new_ignored);
    let new_and_failing =
        new_failing_tests(&orig_passing, &orig_failing, &orig_ignored, &new_failing);
    let new_and_not_failing = new_not_failing_tests(
        &orig_passing,
        &orig_failing,
        &orig_ignored,
        &new_passing,
        &new_ignored,
    );

    let mut comparison_report_file =
        File::create(output_comparison_report_path).expect("File create");

    let num_orig_passing = orig_passing.len() as i32;
    let num_new_passing = new_passing.len() as i32;

    let num_orig_failing = orig_failing.len() as i32;
    let num_new_failing = new_failing.len() as i32;

    let num_orig_ignored = orig_ignored.len() as i32;
    let num_new_ignored = new_ignored.len() as i32;

    let total_orig = num_orig_passing + num_orig_failing + num_orig_ignored;
    let total_new = num_new_passing + num_new_failing + num_new_ignored;

    let orig_passing = percent(num_orig_passing, total_orig);
    let new_passing = percent(num_new_passing, total_new);

    comparison_report_file
        .write_all(
            format!(
                "### Conformance comparison report
| | Base ({}) | {} | +/- |
| --- | ---: | ---: | ---: |
| % Passing | {:.2}% | {:.2}% | {:.2}% |
| :white_check_mark: Passing | {} | {} | {} |
| :x: Failing | {} | {} | {} |
| :large_orange_diamond: Ignored | {} | {} | {} |
| Total Tests | {} | {} | {} |\n",
                orig_report.commit_hash,
                new_report.commit_hash,
                orig_passing,
                new_passing,
                new_passing - orig_passing,
                num_orig_passing,
                num_new_passing,
                num_new_passing - num_orig_passing,
                num_orig_failing,
                num_new_failing,
                num_new_failing - num_orig_failing,
                num_orig_ignored,
                num_new_ignored,
                num_new_ignored - num_orig_ignored,
                total_orig,
                total_new,
                total_new - total_orig
            )
            .as_bytes(),
        )
        .expect("write conformance report comparison table");

    comparison_report_file
        .write_all(
            format!(
                "\nNumber passing in both: {}\n
Number failing in both: {}\n
Number passing in Base ({}) but now fail: {}\n
Number failing in Base ({}) but now pass: {}\n
Number passing in Base ({}) but now missing: {}\n
Number failing in Base ({}) but now missing: {}\n
Number ignored in Base ({}) but now missing: {}\n
Number new in {} and failing: {}\n
Number new in {} and not failing: {}
",
                passing_in_both.count(),
                failing_in_both.count(),
                orig_report.commit_hash,
                passing_orig_failing_new.len(),
                orig_report.commit_hash,
                failure_orig_passing_new.len(),
                orig_report.commit_hash,
                passing_orig_missing_new.len(),
                orig_report.commit_hash,
                failing_orig_missing_new.len(),
                orig_report.commit_hash,
                ignored_orig_missing_new.len(),
                new_report.commit_hash,
                new_and_failing.len(),
                new_report.commit_hash,
                new_and_not_failing.len()
            )
            .as_bytes(),
        )
        .expect("Failure when writing to file");

    // The partiql-vm step of `.github/workflows/ci_build_test.yml` cuts these sections out of the
    // PR comment by matching their headings (":interrobang:", "previously failing but now pass",
    // "but are missing from", "are new in .. and fail"); keep the two in step. "but are missing
    // from" matches both the `missing_section`s and `unknown_in_base_section`, and cuts everything
    // after it.
    let mut sections = Vec::new();
    if !passing_orig_failing_new.is_empty() {
        sections.push(listed_section(
            ":interrobang: CONFORMANCE REPORT REGRESSION DETECTED :interrobang:. The following test(s) were previously passing but now fail:",
            &passing_orig_failing_new,
        ));
    }
    if !failure_orig_passing_new.is_empty() {
        sections.push(listed_section(
            "The following test(s) were previously failing but now pass. Before merging, confirm they are intended to pass:",
            &failure_orig_passing_new,
        ));
    }
    for (outcome, missing) in [
        ("passed", &passing_orig_missing_new),
        ("failed", &failing_orig_missing_new),
        ("were ignored", &ignored_orig_missing_new),
    ] {
        if !missing.is_empty() {
            sections.push(missing_section(
                outcome,
                &orig_report.commit_hash,
                &new_report.commit_hash,
                missing,
            ));
        }
    }
    if !new_and_not_failing.is_empty() {
        sections.push(unknown_in_base_section(
            &orig_report.commit_hash,
            &new_report.commit_hash,
            &new_and_not_failing,
        ));
    }
    for section in &sections {
        comparison_report_file
            .write_all(section.as_bytes())
            .expect("write comparison report section");
    }

    if !new_and_failing.is_empty() {
        comparison_report_file
            .write_all(new_failing_section(&new_report.commit_hash, &new_and_failing).as_bytes())
            .expect("write new_and_failing section");
    }
}

/// `part` as a percentage of `total`; 0 when `total` is 0 (a run with no tests), rather than NaN.
fn percent(part: i32, total: i32) -> f32 {
    if total == 0 {
        0.
    } else {
        part as f32 / total as f32 * 100.
    }
}

/// `names`, sorted, so the report lists them in the same order on every run.
fn sorted<'a>(names: impl Iterator<Item = &'a String>) -> Vec<&'a String> {
    let mut names: Vec<&String> = names.collect();
    names.sort();
    names
}

/// The tests that fail in `new_failing` and are in none of the first run's sets, sorted: tests
/// this run adds that fail, such as newly generated cases.
fn new_failing_tests<'a>(
    orig_passing: &HashSet<String>,
    orig_failing: &HashSet<String>,
    orig_ignored: &HashSet<String>,
    new_failing: &'a HashSet<String>,
) -> Vec<&'a String> {
    absent_from(new_failing, [orig_passing, orig_failing, orig_ignored])
}

/// The tests that pass or are ignored in the second run and are in none of the first run's sets,
/// sorted: tests this run adds, or tests the first run lacks.
fn new_not_failing_tests<'a>(
    orig_passing: &HashSet<String>,
    orig_failing: &HashSet<String>,
    orig_ignored: &HashSet<String>,
    new_passing: &'a HashSet<String>,
    new_ignored: &'a HashSet<String>,
) -> Vec<&'a String> {
    let orig = [orig_passing, orig_failing, orig_ignored];
    let mut tests = absent_from(new_passing, orig);
    tests.extend(absent_from(new_ignored, orig));
    tests.sort();
    tests
}

/// The names of `names` that are in none of `others`, sorted: the one rule behind the missing and
/// new-and-failing lists.
fn absent_from<'a>(names: &'a HashSet<String>, others: [&HashSet<String>; 3]) -> Vec<&'a String> {
    sorted(
        names
            .iter()
            .filter(|t| others.iter().all(|o| !o.contains(*t))),
    )
}

/// The tests of `orig` (the base run's passing, failing or ignored tests) that are in none of
/// the new run's sets (removed, renamed, not generated, or not run), sorted. A test that now fails
/// is not missing: it shows as a regression or among the tests failing in both. A test that is now
/// ignored is not missing either: it still exists, and the table's Ignored row counts it (the test
/// generator marks no test ignored, so a change there stands out).
fn missing_tests<'a>(
    orig: &'a HashSet<String>,
    new_passing: &HashSet<String>,
    new_failing: &HashSet<String>,
    new_ignored: &HashSet<String>,
) -> Vec<&'a String> {
    absent_from(orig, [new_passing, new_failing, new_ignored])
}

/// The report section listing `missing` tests, which `outcome` ("passed", "failed" or "were
/// ignored") in the base run, at most [`MAX_LISTED`] of them by name. The partiql-vm step of
/// `.github/workflows/ci_build_test.yml` cuts this section out of the PR comment by matching
/// "but are missing from"; keep the two in step.
fn missing_section(
    outcome: &str,
    orig_commit: &str,
    new_commit: &str,
    missing: &[&String],
) -> String {
    listed_section(
        &format!(":warning: The following test(s) {outcome} in Base ({orig_commit}) but are missing from {new_commit} (removed, renamed, not generated, or not run). Before merging, confirm they are meant to be gone:"),
        missing,
    )
}

/// The report section listing tests of `new_commit` that the base report does not have and that do not fail, at most
/// [`MAX_LISTED`] of them by name. The partiql-vm step of `.github/workflows/ci_build_test.yml` cuts this section out
/// of the PR comment by matching "but are missing from"; keep the two in step.
fn unknown_in_base_section(orig_commit: &str, new_commit: &str, new: &[&String]) -> String {
    listed_section(
        &format!(":warning: The following test(s) are in {new_commit} but are missing from Base ({orig_commit}). If this change does not add them, the Base report is incomplete and a regression in them does not show here:"),
        new,
    )
}

/// The report section listing tests that are new in `new_commit` and fail, at most
/// [`MAX_LISTED`] of them by name. The partiql-vm step of `.github/workflows/ci_build_test.yml`
/// cuts this section out of the PR comment by matching "are new in .. and fail"; keep the two in
/// step.
fn new_failing_section(new_commit: &str, new: &[&String]) -> String {
    listed_section(
        &format!("The following test(s) are new in {new_commit} and fail. Before merging, confirm they are expected to fail:"),
        new,
    )
}

/// A heading and a collapsed list of `names`, at most [`MAX_LISTED`] of them, then a count of
/// the rest.
fn listed_section(heading: &str, names: &[&String]) -> String {
    let mut section = format!("\n{heading}\n<details><summary>Click here to see</summary>\n\n");
    for test_name in names.iter().take(MAX_LISTED) {
        let _ = writeln!(section, "- {test_name}");
    }
    if names.len() > MAX_LISTED {
        let _ = writeln!(
            section,
            "- and {} more (every name is in the two conformance report JSON files compared here)",
            names.len() - MAX_LISTED
        );
    }
    section.push_str("\n</details>");
    section
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn renamed_test_is_missing() {
        let orig = set(&["a::kept", "a::old_name"]);
        let missing = missing_tests(
            &orig,
            &set(&["a::kept", "a::new_name"]),
            &set(&[]),
            &set(&[]),
        );
        assert_eq!(missing, vec!["a::old_name"]);
    }

    #[test]
    fn now_failing_or_ignored_test_is_not_missing() {
        let orig = set(&["a::fails_now", "a::ignored_now"]);
        let missing = missing_tests(
            &orig,
            &set(&[]),
            &set(&["a::fails_now"]),
            &set(&["a::ignored_now"]),
        );
        assert!(missing.is_empty());
    }

    #[test]
    fn failing_test_that_vanished_is_missing() {
        let orig_failing = set(&["a::failed_gone", "a::failed_still"]);
        let missing = missing_tests(
            &orig_failing,
            &set(&[]),
            &set(&["a::failed_still"]),
            &set(&[]),
        );
        assert_eq!(missing, vec!["a::failed_gone"]);
        let names = [String::from("a::failed_gone")];
        let section = missing_section("failed", "base", "new", &names.iter().collect::<Vec<_>>());
        assert!(section.contains("failed in Base (base) but are missing from new"));
    }

    #[test]
    fn percent_of_an_empty_run_is_zero() {
        assert_eq!(percent(0, 0), 0.);
        assert_eq!(percent(1, 4), 25.);
    }

    #[test]
    fn sorted_orders_names() {
        let names = set(&["b", "a", "c"]);
        assert_eq!(sorted(names.iter()), vec!["a", "b", "c"]);
    }

    #[test]
    fn new_failing_test_is_listed() {
        let new = set(&[
            "a::added_fails",
            "a::old_fails",
            "a::was_passing",
            "a::was_ignored",
        ]);
        let listed = new_failing_tests(
            &set(&["a::was_passing"]),
            &set(&["a::old_fails"]),
            &set(&["a::was_ignored"]),
            &new,
        );
        assert_eq!(listed, vec!["a::added_fails"]);
    }

    #[test]
    fn new_failing_section_counts_the_rest() {
        let names: Vec<String> = (0..MAX_LISTED + 2).map(|i| format!("t{i:03}")).collect();
        let new: Vec<&String> = names.iter().collect();
        let section = new_failing_section("head", &new);
        assert!(section.starts_with("\nThe following test(s) are new in head and fail."));
        assert_eq!(section.matches("\n- t").count(), MAX_LISTED);
        assert!(section.contains("\n- and 2 more (every name is in"));
    }

    #[test]
    fn new_not_failing_tests_are_listed() {
        let (orig_passing, orig_failing, orig_ignored) = (
            set(&["a::was_passing"]),
            set(&["a::was_failing"]),
            set(&["a::was_ignored"]),
        );
        let new_passing = set(&["a::b_added_passes", "a::was_passing", "a::was_failing"]);
        let new_ignored = set(&["a::a_added_ignored", "a::was_ignored"]);
        let listed = new_not_failing_tests(
            &orig_passing,
            &orig_failing,
            &orig_ignored,
            &new_passing,
            &new_ignored,
        );
        assert_eq!(listed, vec!["a::a_added_ignored", "a::b_added_passes"]);
    }

    // The heading must keep matching the workflow's `/but are missing from/` sed.
    #[test]
    fn unknown_in_base_section_warns() {
        let names = [String::from("a::graph")];
        let section = unknown_in_base_section("base", "head", &names.iter().collect::<Vec<_>>());
        assert!(
            section.starts_with(
                "\n:warning: The following test(s) are in head but are missing from Base (base)."
            ),
            "{section}"
        );
        assert!(section.contains("\n- a::graph\n"), "{section}");
    }

    #[test]
    fn missing_tests_are_sorted() {
        let orig = set(&["b", "c", "a"]);
        let missing = missing_tests(&orig, &set(&[]), &set(&[]), &set(&[]));
        assert_eq!(missing, vec!["a", "b", "c"]);
    }

    #[test]
    fn section_lists_up_to_the_cap() {
        let names: Vec<String> = (0..MAX_LISTED).map(|i| format!("t{i:03}")).collect();
        let missing: Vec<&String> = names.iter().collect();
        let section = missing_section("passed", "base", "new", &missing);
        assert_eq!(section.matches("\n- t").count(), MAX_LISTED);
        assert!(!section.contains("- and"));
        assert!(section.contains("passed in Base (base) but are missing from new"));
    }

    #[test]
    fn section_over_the_cap_counts_the_rest() {
        let names: Vec<String> = (0..MAX_LISTED + 7).map(|i| format!("t{i:03}")).collect();
        let missing: Vec<&String> = names.iter().collect();
        let section = missing_section("passed", "base", "new", &missing);
        assert_eq!(section.matches("\n- t").count(), MAX_LISTED);
        assert!(section.contains("\n- and 7 more (every name is in"));
        assert!(section.ends_with("</details>"));
    }
}
