//! The data loads whole, matches its manifest, and the fixture catalogs agree with the types
//! the reference gave their tables.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use partiql_catalog::typed::{Name, Session, TypedCatalog};
use partiql_conformance_typing::golden::{self, Golden, Status, Suite};
use partiql_conformance_typing::{catalog, ir};
use serde_json::Value as J;

fn golden() -> Golden {
    golden::load().expect("data loads")
}

#[test]
fn loads_every_case() {
    let g = golden();
    assert_eq!(g.typer.len(), 351);
    assert_eq!(g.fixtures.len(), 412);
    assert_eq!(g.manifest.catalogs.len(), 55);
    assert_eq!(g.manifest.providers.values().sum::<usize>(), 351);
    let groups: Vec<(&str, usize)> = g
        .manifest
        .groups
        .iter()
        .map(|(k, t)| (k.as_str(), t["records"]))
        .collect();
    assert_eq!(
        groups,
        [
            ("basics", 197),
            ("schema_inferencer", 91),
            ("subquery", 4),
            ("tpc_ds", 99),
            ("tpc_h", 21)
        ]
    );
    for r in g.typer.iter().chain(&g.fixtures) {
        // Planned, or a problem or note that says why not (a fixture block that is not one
        // statement has a note and no problem).
        assert!(
            r.status == Status::Planned || !r.problems.is_empty() || r.raw["note"].is_string(),
            "{}: {} without a problem",
            r.id,
            r.status.name()
        );
        assert_eq!(r.expected.is_some(), r.suite == Suite::Typer, "{}", r.id);
    }
}

#[test]
fn loads_every_catalog() {
    let cats = catalog::load().expect("catalogs load");
    let names: Vec<(&str, usize)> = cats.iter().map(|c| (c.name(), c.tables().len())).collect();
    assert_eq!(
        names,
        [
            ("aggregations", 4),
            ("aws", 4),
            ("b", 5),
            ("db", 2),
            ("pql", 13),
            ("subqueries", 2),
            ("tpc_ds", 25)
        ]
    );
    assert_eq!(names.iter().map(|(_, n)| n).sum::<usize>(), 55);
}

fn tables(n: &J, out: &mut Vec<(Vec<String>, usize)>) {
    if n["k"] == "RexTable" {
        let parts = n["a"]["table"]
            .as_array()
            .expect("table parts")
            .iter()
            .map(|p| p.as_str().expect("part").to_string())
            .collect();
        out.push((parts, n["t"].as_u64().expect("type") as usize));
    }
    for c in n["c"].as_array().into_iter().flatten() {
        tables(&c[1], out);
    }
}

/// Every table a reference plan scans has, in the loaded catalog, the type the reference gave
/// it: the loader follows the reference's schema rules.
#[test]
fn catalogs_agree_with_the_reference_table_types() {
    let g = golden();
    let cats = catalog::load().expect("catalogs load");
    let session = Session::empty();
    let mut checked = BTreeSet::new();
    for r in g.typer.iter().chain(&g.fixtures) {
        let mut found = Vec::new();
        tables(&r.raw["plan"], &mut found);
        for (parts, t) in found {
            // The reference names a table without its catalog: the session's catalog if it
            // has the table, otherwise one of the catalogs that do (`b.b` is in two).
            let name = Name::of(parts.clone()).expect("non-empty");
            let holders: Vec<_> = cats
                .iter()
                .filter(|c| c.get_table(&session, &name).is_some())
                .collect();
            let candidates: Vec<_> = match holders.iter().find(|c| c.name() == r.catalog) {
                Some(c) => vec![*c],
                None => holders,
            };
            let want = ir::canonical_record_type(r.types(), t).expect("type");
            let schemas: Vec<(&str, J)> = candidates
                .iter()
                .map(|c| {
                    let table = c.get_table(&session, &name).expect("held");
                    (c.name(), ir::canonical_shape(table.schema()))
                })
                .collect();
            let Some((cat, _)) = schemas.iter().find(|(_, s)| *s == want) else {
                panic!("{}: table {parts:?}: reference {want} vs {schemas:?}", r.id);
            };
            checked.insert((cat.to_string(), parts));
        }
    }
    // Most tables are scanned somewhere; the check covers them all.
    assert!(checked.len() >= 40, "only {} tables checked", checked.len());
}

/// A scratch copy of `data/`, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!(
            "partiql-conformance-typing-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        copy(&golden::data_root(), &dir);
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

fn fails(root: &Path, needle: &str) {
    match golden::load_from(root) {
        Ok(_) => panic!("loaded; expected an error containing {needle:?}"),
        Err(e) => assert!(e.0.contains(needle), "{e}"),
    }
}

#[test]
fn loader_rejects_edited_missing_or_unlisted_data() {
    let s = Scratch::new("edit");
    let f = s.0.join("fixtures/subquery.jsonl");
    let mut text = fs::read_to_string(&f).expect("read");
    text = text.replacen("\"planned\"", "\"plan_error\"", 1);
    fs::write(&f, &text).expect("write");
    fails(&s.0, "size or SHA-256 differs");

    let s = Scratch::new("catalog");
    let c = s.0.join("catalogs/default/pql/numbers.ion");
    let mut bytes = fs::read(&c).expect("read");
    bytes.push(b'\n');
    fs::write(&c, bytes).expect("write");
    fails(&s.0, "catalogs/default/pql/numbers.ion: SHA-256 differs");

    let s = Scratch::new("missing");
    fs::remove_file(s.0.join("fixtures/tpc_h.jsonl")).expect("rm");
    fails(&s.0, "missing [\"fixtures/tpc_h.jsonl\"]");

    let s = Scratch::new("unlisted");
    fs::write(s.0.join("fixtures/extra.jsonl"), "").expect("write");
    fails(&s.0, "unlisted [\"fixtures/extra.jsonl\"]");

    let s = Scratch::new("tally");
    let m = s.0.join("MANIFEST.json");
    let text = fs::read_to_string(&m).expect("read");
    fs::write(
        &m,
        text.replacen("\"TestProvider\": 67", "\"TestProvider\": 66", 1),
    )
    .expect("write");
    fails(&s.0, "typer tallies");

    let s = Scratch::new("format");
    let m = s.0.join("MANIFEST.json");
    let text = fs::read_to_string(&m).expect("read");
    fs::write(&m, text.replacen("typed-plan/1", "typed-plan/2", 1)).expect("write");
    fails(&s.0, "format typed-plan/2");
}
