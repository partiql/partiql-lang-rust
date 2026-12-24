//! Reads the libtest JSON output of a conformance test run. `generate_cts_report` and `generate_badge` both include this
//! module, so that they agree on which runs are complete.

use serde_json::Value;

/// The names of the tests of a complete run, by outcome.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct TestRun {
    pub passing: Vec<String>,
    pub failing: Vec<String>,
    // `generate_badge` does not count ignored tests.
    #[allow(dead_code)]
    pub ignored: Vec<String>,
}

/// Reads a `cargo test` run from its libtest JSON output lines. Errors if the run is incomplete (no test suite ran, or a
/// suite started but never finished, e.g. a compile failure or an abort) or if no test passed or failed.
pub fn read_test_run(lines: impl IntoIterator<Item = String>) -> Result<TestRun, String> {
    let mut run = TestRun::default();
    let (mut suites_started, mut suites_finished) = (0usize, 0usize);
    for line in lines {
        let v: Value =
            serde_json::from_str(&line).map_err(|e| format!("invalid line `{line}`: {e}"))?;
        let tests = match (v["type"].as_str(), v["event"].as_str()) {
            (Some("suite"), Some("started")) => {
                suites_started += 1;
                continue;
            }
            (Some("suite"), Some("ok" | "failed")) => {
                suites_finished += 1;
                continue;
            }
            (Some("test"), Some("ok")) => &mut run.passing,
            (Some("test"), Some("failed")) => &mut run.failing,
            (Some("test"), Some("ignored")) => &mut run.ignored,
            _ => continue,
        };
        let name = v["name"]
            .as_str()
            .ok_or_else(|| format!("no test name in line `{line}`"))?;
        tests.push(name.to_string());
    }
    if suites_started == 0 {
        return Err("no test suite ran".to_string());
    }
    if suites_finished != suites_started {
        return Err(format!(
            "{suites_started} test suite(s) started but {suites_finished} finished"
        ));
    }
    if run.passing.is_empty() && run.failing.is_empty() {
        return Err("no tests passed or failed".to_string());
    }
    Ok(run)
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
    fn reads_complete_run() {
        let run = lines(&[
            STARTED,
            TEST_STARTED,
            PASS,
            FAIL,
            IGNORE,
            FINISHED,
            STARTED,
            r#"{ "type": "test", "name": "d", "event": "ok" }"#,
            r#"{ "type": "suite", "event": "ok" }"#,
        ]);
        assert_eq!(
            read_test_run(run),
            Ok(TestRun {
                passing: lines(&["a", "d"]),
                failing: lines(&["b"]),
                ignored: lines(&["c"]),
            })
        );
    }

    #[test]
    fn rejects_incomplete_runs() {
        let err = |s: &str| Err(s.to_string());
        // Compile failure: nothing on stdout.
        assert_eq!(read_test_run(lines(&[])), err("no test suite ran"));
        // Abort partway through a suite.
        assert_eq!(
            read_test_run(lines(&[STARTED, PASS, FAIL])),
            err("1 test suite(s) started but 0 finished")
        );
        // A later suite aborted.
        assert_eq!(
            read_test_run(lines(&[STARTED, PASS, FINISHED, STARTED, PASS])),
            err("2 test suite(s) started but 1 finished")
        );
        // No tests, e.g. compiled out by the feature list.
        assert_eq!(
            read_test_run(lines(&[STARTED, FINISHED])),
            err("no tests passed or failed")
        );
        // Every test filtered out or ignored.
        assert_eq!(
            read_test_run(lines(&[STARTED, IGNORE, FINISHED])),
            err("no tests passed or failed")
        );
        // Not libtest JSON.
        assert!(read_test_run(lines(&["error: could not compile"]))
            .unwrap_err()
            .starts_with("invalid line `error: could not compile`"));
    }
}
