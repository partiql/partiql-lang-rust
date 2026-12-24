//! Checks that the JSON baseline, `baselines/json/cases.tsv`, lists exactly the JSON cases in the
//! pinned partiql-tests: every case in `eval/primitives/json/` and
//! `fail/static-analysis/primitives/json.ion`, once per evaluation mode. When the submodule moves,
//! this test names the rows to add or remove. It also checks that the columns hold known values,
//! that each EvaluationFail case PLK passes records PLK's error code, that the notes agree with
//! the results, and that the totals match the README.
//!
//! It does not run PLR. The `legacy` and `vm` columns are the results when the file was made, and
//! the CI conformance comparison reports PLR's current results.

use ion_rs_old::element::reader::ElementReader;
use ion_rs_old::element::Element;
use ion_rs_old::{IonType, ReaderBuilder};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const DATA: &str = "partiql-tests/partiql-tests-data";
const EVAL_DIR: &str = "eval/primitives/json";
const FAIL_FILE: &str = "fail/static-analysis/primitives/json.ion";
const BASELINE: &str = "baselines/json/cases.tsv";
const HEADER: &str = "file\tname\tmode\tassert\tplk\tplk_code\tplk_phase\tlegacy\tvm\tnote";

/// The note of a case PLR must pass: PLK passes it for the reason the case tests.
const TARGET: &str = "target";

/// The note of a case PLK passes on its INTERNAL_ERROR for every `CAST(x AS JSON)`, at compile time.
const PLK_CAST_BUG: &str = "plk-cast-bug";

/// The notes of an EvaluationFail case that PLK's runner passes on an error the case does not test,
/// each with the PLK error codes it allows. These rows are not in the target.
const PLK_NOT_TARGET: &[(&str, &[&str])] = &[
    ("plk-refusal", &["FEATURE_NOT_SUPPORTED"]),
    (
        "plk-lacks-feature",
        &["UNEXPECTED_TOKEN", "FUNCTION_NOT_FOUND"],
    ),
    (PLK_CAST_BUG, &["INTERNAL_ERROR"]),
];

/// The `PError` codes PLK 1.9.0 raises on the EvaluationFail cases it passes.
const PLK_CODES: &[&str] = &[
    "FEATURE_NOT_SUPPORTED",
    "UNEXPECTED_TOKEN",
    "FUNCTION_NOT_FOUND",
    "INTERNAL_ERROR",
    "INVALID_JSON_TEXT",
    "FUNCTION_TYPE_MISMATCH",
    "JSON_DUPLICATE_KEY",
    "TYPE_UNEXPECTED",
    "NUMERIC_VALUE_OUT_OF_RANGE",
];

/// A case PLR passes without supporting what it tests.
const PLR_ACCIDENTAL: &str = "plr-accidental";

/// A case PLR passed only by accident and now fails, because PLR follows PLK 1.9.0, which also fails it. The owner
/// allows these drops as an exception to the rule that a change never drops an accidental pass.
const PLK_PARITY_DROP: &str = "plk-parity-drop";

/// A case PLR passes because it follows RFC 0107 where PLK 1.9.0 does not.
const PLR_RFC: &str = "plr-rfc";

/// The totals in the README. A PR that changes a row updates both.
const COUNTS: &[(&str, usize)] = &[
    ("rows", 479),
    ("plk pass", 225),
    ("note target", 200),
    ("note plk-refusal", 11),
    ("note plk-lacks-feature", 13),
    ("note plk-cast-bug", 1),
    ("note plr-accidental", 10),
    ("note plk-parity-drop", 19),
    ("note plr-rfc", 7),
    ("legacy pass", 217),
    ("vm pass", 217),
    ("code FEATURE_NOT_SUPPORTED compile", 10),
    ("code FEATURE_NOT_SUPPORTED runtime", 1),
    ("code UNEXPECTED_TOKEN compile", 10),
    ("code FUNCTION_NOT_FOUND compile", 3),
    ("code INTERNAL_ERROR compile", 1),
    ("code INVALID_JSON_TEXT runtime", 6),
    ("code FUNCTION_TYPE_MISMATCH runtime", 5),
    ("code JSON_DUPLICATE_KEY runtime", 2),
    ("code TYPE_UNEXPECTED runtime", 2),
    ("code NUMERIC_VALUE_OUT_OF_RANGE runtime", 1),
];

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
        // A directory or another kind of file would hold cases this misses
        .inspect(|f| assert!(f.ends_with(".ion"), "{EVAL_DIR}/{f} is not an Ion file"))
        .map(|f| format!("{EVAL_DIR}/{f}"))
        .collect();
    files.push(FAIL_FILE.to_string());

    let mut keys = vec![];
    for file in &files {
        collect(file, &read_elements(&root.join(DATA).join(file)), &mut keys);
    }
    keys
}

/// Checks one row, and returns the totals it adds to.
fn check_row(cols: &[&str]) -> Result<Vec<String>, String> {
    let [file, _, _, assert, plk, code, phase, legacy, vm, note] = cols else {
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
    // PLK's runner does not run `fail/`, and runs everything else.
    if (*plk == "not-run") != file.starts_with("fail/") {
        return Err("plk is `not-run` exactly for a case in `fail/`".into());
    }
    // PLK's runner passes an EvaluationFail case on any error, so each such pass records the error.
    let needs_code = *assert == "fail" && *plk == "pass";
    if needs_code != (*code != "-") || needs_code != (*phase != "-") {
        return Err(format!(
            "plk_code and plk_phase must be set exactly when PLK passes an EvaluationFail case, got `{code}` and `{phase}`"
        ));
    }
    if needs_code {
        is(code, PLK_CODES, "plk_code")?;
    }

    let notes: Vec<&str> = match *note {
        "-" => vec![],
        n => n.split(',').collect(),
    };
    let not_target = |n: &str| PLK_NOT_TARGET.iter().find(|(name, _)| *name == n);
    for n in &notes {
        if *n != TARGET
            && *n != PLR_ACCIDENTAL
            && *n != PLK_PARITY_DROP
            && *n != PLR_RFC
            && not_target(n).is_none()
        {
            return Err(format!("unknown note `{n}`"));
        }
    }
    // Each PLK pass has one reason: the target, or an error the case does not test.
    let plk_notes: Vec<&str> = notes
        .iter()
        .copied()
        .filter(|n| *n == TARGET || not_target(n).is_some())
        .collect();
    if (*plk == "pass") != (plk_notes.len() == 1) {
        return Err(
            "a PLK pass needs exactly one of `target` and the plk-* notes, and only a PLK pass has one"
                .into(),
        );
    }
    if let Some((name, codes)) = plk_notes.first().and_then(|n| not_target(n)) {
        if *assert != "fail" || !codes.contains(code) {
            return Err(format!(
                "`{name}` is for an EvaluationFail case PLK passes with one of {codes:?}"
            ));
        }
    }
    // A target row passes for the reason it tests, so its error is none of PLK's refusals
    let refusal = PLK_NOT_TARGET
        .iter()
        .find(|(_, codes)| codes.contains(code));
    if let Some((name, _)) = refusal.filter(|_| notes.contains(&TARGET)) {
        return Err(format!(
            "`{TARGET}` has the error {code}, which is `{name}`"
        ));
    }
    if notes.contains(&PLK_CAST_BUG) && *phase != "compile" {
        return Err(format!("`{PLK_CAST_BUG}` is raised at compile time"));
    }
    // A PLR pass is either a target row or an accidental pass.
    let plr_pass = *legacy == "pass" || *vm == "pass";
    let accidental = notes.contains(&PLR_ACCIDENTAL);
    if accidental && !plr_pass {
        return Err(format!("`{PLR_ACCIDENTAL}` is only for a case PLR passes"));
    }
    if notes.contains(&PLK_PARITY_DROP) && (plr_pass || *plk == "pass") {
        return Err(format!(
            "`{PLK_PARITY_DROP}` is only for a case that neither PLR nor PLK passes"
        ));
    }
    let rfc = notes.contains(&PLR_RFC);
    if rfc && !(*legacy == "pass" && *vm == "pass") {
        return Err(format!("`{PLR_RFC}` is only for a case both engines pass"));
    }
    if plr_pass && !accidental && !rfc && !notes.contains(&TARGET) {
        return Err(format!(
            "a case PLR passes needs `{TARGET}`, `{PLR_ACCIDENTAL}` or `{PLR_RFC}`"
        ));
    }

    let mut totals = vec!["rows".to_string()];
    let flags = [(*plk, "plk"), (*legacy, "legacy"), (*vm, "vm")];
    totals.extend(
        flags
            .iter()
            .filter(|(v, _)| *v == "pass")
            .map(|(_, c)| format!("{c} pass")),
    );
    totals.extend(notes.iter().map(|n| format!("note {n}")));
    if needs_code {
        totals.push(format!("code {code} {phase}"));
    }
    Ok(totals)
}

#[test]
fn json_baseline_lists_every_json_case() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let tsv = std::fs::read_to_string(root.join(BASELINE)).expect("the JSON baseline");
    let mut lines = tsv.lines();
    assert_eq!(lines.next(), Some(HEADER), "the header of {BASELINE}");

    let mut listed = BTreeSet::new();
    let mut totals: BTreeMap<String, usize> = BTreeMap::new();
    let mut errors = vec![];
    for (i, line) in lines.enumerate() {
        let cols: Vec<&str> = line.split('\t').collect();
        // A row that is not valid is still listed, so it is not reported as missing too
        if let [file, name, mode, assert, ..] = cols[..] {
            let key: Key = (file.into(), name.into(), mode.into(), assert.into());
            if !listed.insert(key.clone()) {
                errors.push(format!("line {}: duplicate row {key:?}", i + 2));
            }
        }
        match check_row(&cols) {
            Ok(t) => t
                .into_iter()
                .for_each(|t| *totals.entry(t).or_default() += 1),
            Err(e) => errors.push(format!("line {}: {e}", i + 2)),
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
    let expected_totals: BTreeMap<String, usize> =
        COUNTS.iter().map(|(k, n)| (k.to_string(), *n)).collect();
    if errors.is_empty() && totals != expected_totals {
        errors.push(format!(
            "the totals differ from COUNTS and the README: {totals:#?}"
        ));
    }
    assert!(errors.is_empty(), "{}", errors.join("\n"));
}
