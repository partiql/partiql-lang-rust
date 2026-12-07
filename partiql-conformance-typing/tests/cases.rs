//! The shared typing cases and catalogs of `partiql-tests` load whole, their types read as
//! written, and the verdict holds a typer to each kind of assertion.

use std::fs;
use std::path::{Path, PathBuf};

use ion_rs::Element;
use partiql_catalog::typed::TypedCatalog;
use partiql_conformance_typing::ir::canonical_shape;
use partiql_conformance_typing::typing::{
    self, canonical, check_version, load_cases, load_catalogs, shape, type_matches, typing_root,
    verdict, Assertion, Case, Typed,
};
use partiql_types::{PartiqlShape, Static};
use serde_json::json;

fn ty(ion: &str) -> serde_json::Value {
    canonical(&Element::read_one(ion).expect("ion"), "test").expect("reads")
}

#[test]
fn loads_every_case_and_catalog() {
    let root = typing_root();
    check_version(&root).expect("format version");
    let cases = load_cases(&root).expect("cases load");
    assert_eq!(cases.len(), 256);
    let fails = cases
        .iter()
        .filter(|c| c.assertion == Assertion::Fail)
        .count();
    assert!(fails > 0, "no TypeCheckFail case");
    let cats = load_catalogs(&root).expect("catalogs load");
    let names: Vec<(&str, usize)> = cats.iter().map(|c| (c.name(), c.tables().len())).collect();
    assert_eq!(
        names,
        [
            ("aggregations", 4),
            ("aws", 4),
            ("b", 5),
            ("db", 2),
            ("examples", 2),
            ("pql", 13),
            ("subqueries", 2),
            ("tpc_ds", 25)
        ]
    );
}

/// Every catalog table type reads to a shape whose canonical form is the type as written, so the
/// two readings of the format (catalog shapes, expected types) agree.
#[test]
fn catalog_shapes_are_the_types_as_written() {
    fn ion_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for f in fs::read_dir(dir).expect("read_dir") {
            let p = f.expect("entry").path();
            if p.is_dir() {
                ion_files(&p, out);
            } else if p.extension().is_some_and(|e| e == "ion") {
                out.push(p);
            }
        }
    }
    let mut files = Vec::new();
    ion_files(&typing_root().join("catalogs"), &mut files);
    let mut n = 0;
    for p in files {
        let doc = Element::read_all(fs::read(&p).expect("read")).expect("ion");
        for c in doc.elements() {
            let tables = c.as_struct().and_then(|s| s.get("tables")).expect("tables");
            for t in tables.as_sequence().expect("list").elements() {
                let t = t.as_struct().and_then(|s| s.get("type")).expect("type");
                let got = canonical_shape(&shape(t, "table").expect("shape"));
                let want = canonical(t, "table").expect("canonical");
                assert!(
                    type_matches(&want, &got),
                    "{}: {want} vs {got}",
                    p.display()
                );
                n += 1;
            }
        }
    }
    assert_eq!(n, 57);
}

#[test]
fn implementation_defined_defaults_are_not_compared() {
    let int = |p: u64, s: u64| json!({"code": "DECIMAL", "precision": p, "scale": s});
    let bare = ty("{type: decimal, precision: 38, scale: 0, unspecified: [precision, scale]}");
    assert!(type_matches(&bare, &int(38, 0)));
    assert!(type_matches(&bare, &int(10, 0)));
    // Scale 0 is the SQL default: still compared.
    assert!(!type_matches(&bare, &int(38, 2)));
    let explicit = ty("{type: decimal, precision: 38, scale: 0}");
    assert!(!type_matches(&explicit, &int(10, 0)));
    let varchar = ty("{type: varchar, length: 1, unspecified: [length]}");
    assert!(type_matches(
        &varchar,
        &json!({"code": "VARCHAR", "length": 50})
    ));
    assert!(!type_matches(&varchar, &json!({"code": "STRING"})));
    // A CHAR length of 1 is the SQL default: compared.
    let char1 = ty("{type: char, length: 1, unspecified: [length]}");
    assert!(!type_matches(&char1, &json!({"code": "CHAR", "length": 2})));
    let ts = ty("{type: timestamp, precision: 6, unspecified: [precision]}");
    assert!(!type_matches(
        &ts,
        &json!({"code": "TIMESTAMP", "precision": 3})
    ));
    // TIME and TIME WITH TIME ZONE precision 0 is the SQL default: compared.
    let time = ty("{type: time, precision: 0, unspecified: [precision]}");
    assert!(!type_matches(
        &time,
        &json!({"code": "TIME", "precision": 3})
    ));
    let time_tz = ty("{type: time_tz, precision: 0, unspecified: [precision]}");
    assert!(!type_matches(
        &time_tz,
        &json!({"code": "TIMEZ", "precision": 3})
    ));
    // An interval's leading precision 2 and fractional seconds precision 6 are SQL defaults:
    // compared.
    let day = ty("{type: interval, qualifier: day, precision: 2, unspecified: [precision]}");
    assert!(type_matches(
        &day,
        &ty("{type: interval, qualifier: day, precision: 2}")
    ));
    assert!(!type_matches(
        &day,
        &ty("{type: interval, qualifier: day, precision: 3}")
    ));
    let second = ty(
        "{type: interval, qualifier: second, precision: 2, fractional_precision: 6, \
         unspecified: [fractional_precision]}",
    );
    assert!(!type_matches(
        &second,
        &ty("{type: interval, qualifier: second, precision: 2, fractional_precision: 3}")
    ));
    // Unspecified-parameter flags of the produced type are not compared.
    assert!(type_matches(
        &bare,
        &json!({"code": "DECIMAL", "precision": 38, "scale": 0,
                "metas": {"UNSPECIFIED_PRECISION": true}})
    ));
    // Nested and positional: a row's fields keep their order and names.
    let row = ty(r#"{type: row, fields: [{name: "a", type: integer}, {name: "b", type: string}]}"#);
    let got = |a: &str, b: &str| json!({"code": "ROW", "fields": [[a, {"code": "INTEGER"}], [b, {"code": "STRING"}]]});
    assert!(type_matches(&row, &got("a", "b")));
    assert!(!type_matches(&row, &got("b", "a")));
    assert!(!type_matches(&ty("dynamic"), &json!({"code": "INTEGER"})));
    // Nullability and an absent-able row field are not part of a type in the format.
    assert!(type_matches(
        &ty("integer"),
        &json!({"code": "INTEGER", "not_nullable": true})
    ));
    let optional = json!({"code": "ROW", "fields": [["a", {"code": "INTEGER"}, "optional"], ["b", {"code": "STRING"}]]});
    assert!(type_matches(&row, &optional));
    assert!(!type_matches(
        &row,
        &json!({"code": "ROW", "fields": [["a", {"code": "INTEGER"}, "x"], ["b", {"code": "STRING"}]]})
    ));
}

#[test]
fn malformed_types_are_errors() {
    for ion in [
        "int",
        "{type: decimal, precision: 3}",
        "{type: decimal, precision: 3, scale: 0, length: 1}",
        "{type: decimal, precision: 3, scale: 0, unspecified: [length]}",
        "{type: decimal, precision: 3, scale: 0, unspecified: [precision, precision]}",
        "{type: interval, qualifier: day, precision: 2, fractional_precision: 0}",
        "{type: interval, qualifier: second, precision: 2}",
        "{type: bag}",
        "x::integer",
        "\"integer\"",
    ] {
        let e = Element::read_one(ion).expect("ion");
        assert!(canonical(&e, "test").is_err(), "{ion} reads");
    }
    let mut deep = "integer".to_string();
    for _ in 0..32 {
        deep = format!("{{type: bag, element: {deep}}}");
    }
    assert!(canonical(&Element::read_one(deep.as_str()).expect("ion"), "t").is_err());
    // A table type has no unspecified parameter, and float, interval and variant are not read.
    for ion in [
        "{type: decimal, precision: 38, scale: 0, unspecified: [precision]}",
        "{type: float, precision: 10}",
        "{type: variant, encoding: \"ion\"}",
    ] {
        let e = Element::read_one(ion).expect("ion");
        assert!(shape(&e, "test").is_err(), "{ion} reads as a table type");
    }
}

fn case(assertion: Assertion) -> Case {
    Case {
        name: "t/x".to_string(),
        file: "t.ion".to_string(),
        statement: "1".to_string(),
        catalog: "pql".to_string(),
        path: vec![],
        assertion,
    }
}

fn checked(root: Option<PartiqlShape>, errors: &[&str]) -> Typed {
    Typed::Checked {
        root,
        errors: errors.iter().map(|s| s.to_string()).collect(),
    }
}

#[test]
fn the_verdict_holds_each_assertion() {
    let int = Some(PartiqlShape::of(Static::Int32));
    let success = case(Assertion::Success(ty("integer")));
    assert!(verdict(&success, &checked(int.clone(), &[])).is_ok());
    assert!(verdict(&success, &checked(Some(PartiqlShape::Dynamic), &[])).is_err());
    assert!(verdict(&success, &checked(None, &[])).is_err());
    assert!(verdict(&success, &checked(int.clone(), &["E"])).is_err());
    let fail = case(Assertion::Fail);
    assert!(verdict(&fail, &checked(None, &["E"])).is_ok());
    assert!(verdict(&fail, &checked(int, &[])).is_err());
    // A statement the typer cannot handle fails every case, a failing one included.
    let unsupported = Typed::Unsupported("x".to_string());
    assert!(verdict(&success, &unsupported).is_err());
    assert!(verdict(&fail, &unsupported).is_err());
}

/// Every recorded success type rejects a produced type of another kind: the comparison cannot
/// accept everything.
#[test]
fn every_expected_type_rejects_another() {
    let cases = load_cases(&typing_root()).expect("cases load");
    let mut n = 0;
    for c in &cases {
        if let Assertion::Success(want) = &c.assertion {
            let other = if want["code"] == "BOOL" {
                PartiqlShape::of(Static::Int32)
            } else {
                PartiqlShape::of(Static::Bool)
            };
            assert!(
                verdict(c, &checked(Some(other), &[])).is_err(),
                "{}",
                c.name
            );
            n += 1;
        }
    }
    assert!(n > 200, "{n}");
}

/// A scratch copy of `partiql-tests-typing`, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "partiql-conformance-typing-shared-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        copy(&typing_root(), &dir);
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("mkdir");
    for e in fs::read_dir(from).expect("read_dir") {
        let e = e.expect("entry");
        let p = e.path();
        if p.is_dir() {
            copy(&p, &to.join(e.file_name()));
        } else {
            fs::copy(&p, to.join(e.file_name())).expect("copy");
        }
    }
}

fn edit(path: &Path, from: &str, to: &str) {
    let text = fs::read_to_string(path).expect("read");
    assert!(text.contains(from), "{from:?} not in {}", path.display());
    fs::write(path, text.replacen(from, to, 1)).expect("write");
}

#[test]
fn loaders_reject_drift() {
    let s = Scratch::new("version");
    edit(
        &s.0.join("typing-schema.isl"),
        "typing_format_version: 1",
        "typing_format_version: 2",
    );
    assert!(check_version(&s.0).is_err());

    let s = Scratch::new("field");
    edit(
        &s.0.join("cases/examples/basics.ion"),
        "statement:",
        "mode: strict, statement:",
    );
    assert!(load_cases(&s.0).is_err());

    let s = Scratch::new("twice");
    let f = s.0.join("cases/examples/basics.ion");
    let text = fs::read_to_string(&f).expect("read");
    fs::write(&f, format!("{text}\n{text}")).expect("write");
    let e = load_cases(&s.0).unwrap_err();
    assert!(e.0.contains("given twice"), "{e}");

    // A name whose ledger id would not read back from a ledger line is an error.
    for bad in ["# project two columns", "project two columns:"] {
        let s = Scratch::new("ledger-id");
        edit(
            &s.0.join("cases/examples/basics.ion"),
            "\"typing example: project two columns\"",
            &format!("\"{bad}\""),
        );
        let e = load_cases(&s.0).unwrap_err();
        assert!(e.0.contains("reads back"), "{bad}: {e}");
    }

    let s = Scratch::new("table");
    edit(
        &s.0.join("catalogs/examples.ion"),
        "path:",
        "ambiguous: false, path:",
    );
    assert!(
        load_catalogs(&s.0).is_ok(),
        "the validator, not the runner, checks the marker"
    );
    edit(
        &s.0.join("catalogs/examples.ion"),
        "path:",
        "kind: table, path:",
    );
    assert!(load_catalogs(&s.0).is_err());
}

#[test]
fn ledger_ids_are_one_token() {
    assert_eq!(
        typing::ledger_id("a/b: SELECT\n  x  is int"),
        "a/b:_SELECT_x_is_int"
    );
}
