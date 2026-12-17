//! Checks that the JSON baseline, `baselines/json/cases.tsv`, lists exactly the JSON cases in the
//! pinned partiql-tests: every case in `eval/primitives/json/` and
//! `fail/static-analysis/primitives/json.ion`, once per evaluation mode. When the submodule moves,
//! this test names the rows to add or remove. It also checks that the columns hold known values,
//! and that each EvaluationFail case PLK passes records PLK's error code.

use ion_rs_old::element::reader::ElementReader;
use ion_rs_old::element::Element;
use ion_rs_old::{IonType, ReaderBuilder};
use std::collections::BTreeSet;
use std::path::Path;

const DATA: &str = "partiql-tests/partiql-tests-data";
const EVAL_DIR: &str = "eval/primitives/json";
const FAIL_FILE: &str = "fail/static-analysis/primitives/json.ion";
const BASELINE: &str = "baselines/json/cases.tsv";
const HEADER: &str = "file\tname\tmode\tassert\tplk\tplk_code\tplk_phase\tlegacy\tvm\tnote";

/// The reason behind a PLK pass. `target` is a case PLR must pass. The others are EvaluationFail
/// cases that PLK's runner passes on a compile-time error, so they are not in the target.
const PLK_NOTES: &[&str] = &["target", "plk-refusal", "plk-lacks-feature", "plk-cast-bug"];

/// A case PLR passes today without supporting JSON.
const PLR_ACCIDENTAL: &str = "plr-accidental";

/// The key of a row: file, case name, mode and assertion.
type Key = (String, String, String, String);

fn read_elements(path: &Path) -> Vec<Element> {
    let buf = std::fs::read(path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    let mut reader = ReaderBuilder::new()
        .build(buf.as_slice())
        .expect("an Ion reader");
    reader
        .read_all_elements()
        .unwrap_or_else(|e| panic!("parsing {}: {e}", path.display()))
}

fn text(e: &Element) -> String {
    e.as_text().expect("a string or symbol").to_string()
}

fn assert_kind(result: &str) -> &'static str {
    match result {
        "EvaluationSuccess" => "success",
        "EvaluationFail" => "fail",
        "StaticAnalysisFail" => "static-fail",
        other => panic!("unexpected assertion result {other}"),
    }
}

fn mode_name(mode: &str) -> &'static str {
    match mode {
        "EvalModeCoerce" => "permissive",
        "EvalModeError" => "strict",
        other => panic!("unexpected evalMode {other}"),
    }
}

/// Adds a key per case and mode, walking namespaces (annotated lists) and skipping `envs` and
/// `equiv_class` structs.
fn collect(file: &str, elements: &[Element], keys: &mut Vec<Key>) {
    for e in elements {
        match e.ion_type() {
            IonType::List => {
                let list: Vec<Element> = e.as_sequence().unwrap().elements().cloned().collect();
                collect(file, &list, keys);
            }
            IonType::Struct
                if e.annotations().contains("envs") || e.annotations().contains("equiv_class") => {}
            IonType::Struct => {
                let case = e.as_struct().unwrap();
                let name = text(case.get("name").expect("a case name"));
                let assert = case.get("assert").expect("an assert field");
                let asserts: Vec<Element> = match assert.ion_type() {
                    IonType::List => assert.as_sequence().unwrap().elements().cloned().collect(),
                    _ => vec![assert.clone()],
                };
                for a in &asserts {
                    let a = a.as_struct().expect("an assert struct");
                    let result = assert_kind(&text(a.get("result").expect("a result")));
                    let modes: Vec<String> = match a.get("evalMode") {
                        None => vec!["-".to_string()],
                        Some(m) if m.ion_type() == IonType::List => m
                            .as_sequence()
                            .unwrap()
                            .elements()
                            .map(|m| mode_name(&text(m)).to_string())
                            .collect(),
                        Some(m) => vec![mode_name(&text(m)).to_string()],
                    };
                    for mode in modes {
                        keys.push((file.into(), name.clone(), mode, result.into()));
                    }
                }
            }
            other => panic!("unexpected {other:?} in {file}"),
        }
    }
}

fn cases_in_tests(root: &Path) -> Vec<Key> {
    let mut files: Vec<String> = std::fs::read_dir(root.join(DATA).join(EVAL_DIR))
        .expect("the JSON eval directory; is the partiql-tests submodule checked out?")
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|f| f.ends_with(".ion"))
        .map(|f| format!("{EVAL_DIR}/{f}"))
        .collect();
    files.push(FAIL_FILE.to_string());

    let mut keys = vec![];
    for file in &files {
        collect(file, &read_elements(&root.join(DATA).join(file)), &mut keys);
    }
    keys
}

fn check_row(cols: &[&str]) -> Result<(), String> {
    let [_, _, _, assert, plk, code, phase, legacy, vm, note] = cols else {
        return Err(format!("expected 10 columns, got {}", cols.len()));
    };
    let is = |v: &str, allowed: &[&str], col: &str| {
        if allowed.contains(&v) {
            Ok(())
        } else {
            Err(format!("{col} is `{v}`, expected one of {allowed:?}"))
        }
    };
    is(plk, &["pass", "fail", "not-run"], "plk")?;
    is(legacy, &["pass", "fail"], "legacy")?;
    is(vm, &["pass", "fail"], "vm")?;
    is(phase, &["-", "compile", "runtime"], "plk_phase")?;
    // PLK's runner passes an EvaluationFail case on any error, so each such pass records the error.
    let needs_code = *assert == "fail" && *plk == "pass";
    if needs_code == (*code == "-" || *phase == "-") {
        return Err(format!(
            "plk_code and plk_phase must be set exactly when PLK passes an EvaluationFail case, got `{code}` and `{phase}`"
        ));
    }

    let notes: Vec<&str> = match *note {
        "-" => vec![],
        n => n.split(',').collect(),
    };
    for n in &notes {
        is(n, PLK_NOTES, "note").or_else(|_| is(n, &[PLR_ACCIDENTAL], "note"))?;
    }
    // Each PLK pass has one reason: the target, or one of the compile-time errors that PLK's runner
    // also counts as a pass.
    let plk_notes = notes.iter().filter(|n| PLK_NOTES.contains(n)).count();
    if (*plk == "pass") != (plk_notes == 1) {
        return Err(format!(
            "a PLK pass needs one of {PLK_NOTES:?}, and only a PLK pass has one"
        ));
    }
    if notes.iter().any(|n| PLK_NOTES[1..].contains(n))
        && !(*assert == "fail" && *phase == "compile")
    {
        return Err(
            "a plk-* note is only for an EvaluationFail case PLK refuses at compile time".into(),
        );
    }
    if notes.contains(&PLR_ACCIDENTAL) && *legacy != "pass" && *vm != "pass" {
        return Err(format!("{PLR_ACCIDENTAL} is only for a case PLR passes"));
    }
    Ok(())
}

#[test]
fn json_baseline_lists_every_json_case() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let tsv = std::fs::read_to_string(root.join(BASELINE)).expect("the JSON baseline");
    let mut lines = tsv.lines();
    assert_eq!(lines.next(), Some(HEADER), "the header of {BASELINE}");

    let mut listed = BTreeSet::new();
    let mut errors = vec![];
    for (i, line) in lines.enumerate() {
        let cols: Vec<&str> = line.split('\t').collect();
        if let Err(e) = check_row(&cols) {
            errors.push(format!("line {}: {e}", i + 2));
            continue;
        }
        let key: Key = (
            cols[0].into(),
            cols[1].into(),
            cols[2].into(),
            cols[3].into(),
        );
        if !listed.insert(key.clone()) {
            errors.push(format!("line {}: duplicate row {key:?}", i + 2));
        }
    }

    let mut expected = BTreeSet::new();
    for key in cases_in_tests(root) {
        if !expected.insert(key.clone()) {
            errors.push(format!("partiql-tests has the same case twice: {key:?}"));
        }
    }
    for key in expected.difference(&listed) {
        errors.push(format!("missing from {BASELINE}: {key:?}"));
    }
    for key in listed.difference(&expected) {
        errors.push(format!("not in partiql-tests: {key:?}"));
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}
