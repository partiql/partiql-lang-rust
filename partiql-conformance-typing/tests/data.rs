//! The data loads whole and matches its manifest, and the shared catalogs, as the records are
//! planned against them, agree with the types the reference gave their tables.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use partiql_catalog::typed::{Name, Session, TypedCatalog};
use partiql_conformance_typing::golden::{self, Golden, Status, Suite};
use partiql_conformance_typing::{catalog, compare, ir};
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
        // A typer record carries the case's own expectations, which are not read.
        assert_eq!(
            r.raw.get("expected").is_some(),
            r.suite == Suite::Typer,
            "{}",
            r.id
        );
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
            ("pql", 12),
            ("subqueries", 2),
            ("tpc_ds", 25)
        ]
    );
    assert_eq!(names.iter().map(|(_, n)| n).sum::<usize>(), 54);
}

/// The shared catalogs hold every source schema the manifest lists but one, `pql`
/// `main.closed_ordered_duplicates_struct`: partiql-tests leaves it out because the format does
/// not distinguish ordered from unordered closed rows (a known gap, not an equivalence; see
/// README).
#[test]
fn shared_tables_are_the_manifest_schemas_but_one() {
    let g = golden();
    let cats = catalog::load().expect("catalogs load");
    // A table as `<catalog>/<namespace levels>/<name>`.
    let loaded: BTreeSet<String> = cats
        .iter()
        .flat_map(|c| {
            c.tables().iter().map(move |t| {
                let parts: Vec<&str> = t.name().parts().collect();
                format!("{}/{}", c.name(), parts.join("/"))
            })
        })
        .collect();
    // A manifest schema path is `catalogs/default/<catalog>/..` or `catalogs/<catalog>/..`.
    let listed: BTreeSet<String> = g
        .manifest
        .catalogs
        .iter()
        .map(|(p, _)| {
            let p = p.strip_prefix("catalogs/").expect("catalogs/ path");
            let p = p.strip_prefix("default/").unwrap_or(p);
            p.strip_suffix(".ion").expect(".ion path").to_string()
        })
        .collect();
    // No two manifest paths name the same table once `default/` is stripped.
    assert_eq!(listed.len(), g.manifest.catalogs.len());
    let extra: Vec<&String> = loaded.difference(&listed).collect();
    assert!(extra.is_empty(), "{extra:?}");
    let missing: Vec<&String> = listed.difference(&loaded).collect();
    assert_eq!(missing, ["pql/main/closed_ordered_duplicates_struct"]);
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

/// Every table a reference plan scans has, in the shared catalogs with the source column names
/// restored, the type the reference gave it.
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

/// A metas-free copy of a canonical type, as a typer record's `expected` root type is written.
fn without_metas(t: J) -> J {
    match t {
        J::Object(o) => J::Object(
            o.into_iter()
                .filter(|(k, _)| k != "metas")
                .map(|(k, v)| (k, without_metas(v)))
                .collect(),
        ),
        J::Array(a) => J::Array(a.into_iter().map(without_metas).collect()),
        other => other,
    }
}

/// Every typer record agrees with its own `expected` field: the plan's root type is the
/// expected root type, and each asserted problem is a distinct one of the record's problems, on
/// code, severity, kind and location. A `custom` problem assertion names a check the reference
/// ran in code, and is not checked. The whole-plan comparison holds a typer to the plan and
/// problems, so this keeps a regenerated record from contradicting its case.
#[test]
fn typer_records_agree_with_their_expectations() {
    let g = golden();
    let (mut roots, mut asserted, mut custom) = (0, 0, 0);
    for r in &g.typer {
        let Some(e) = r.raw.get("expected").filter(|e| !e.is_null()) else {
            continue;
        };
        if let Some(i) = e["root_type"].as_u64() {
            let want = without_metas(
                ir::canonical_record_type(r.types(), i as usize).expect("expected type"),
            );
            let plan = ir::build_plan(r)
                .or_else(|_| ir::build_plan_substituting(r).map(|(p, _)| p))
                .unwrap_or_else(|e| panic!("{}: expected root type but no plan: {e:?}", r.id));
            let got = compare::root_type(&plan)
                .map(|t| without_metas(ir::canonical_shape(t)))
                .unwrap_or_else(|| panic!("{}: plan has no root type", r.id));
            assert_eq!(want, got, "{}: root type", r.id);
            roots += 1;
        }
        let listed = e["problems"]["problems"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        // Each asserted problem is a distinct one of the record's problems (matched problems are
        // used up), on code, severity, kind and location. Not on `properties`: a case writes
        // them in its own form (a function id as written, no candidates).
        let k = |p: &J| [&p["code"], &p["severity"], &p["kind"], &p["location"]].map(J::clone);
        let mut have: Vec<&J> = r.raw["problems"]
            .as_array()
            .expect("problems")
            .iter()
            .collect();
        for p in listed {
            let i = have.iter().position(|q| k(q) == k(p)).unwrap_or_else(|| {
                panic!(
                    "{}: asserted problem {p} not among the record's problems",
                    r.id
                )
            });
            have.swap_remove(i);
            asserted += 1;
        }
        if e["problems"]["assert"] == "custom" {
            custom += 1;
        }
    }
    // The data is pinned by its manifest, so the counts are exact.
    assert_eq!(roots, 334, "expected root types checked");
    assert_eq!(asserted, 48, "asserted problems checked");
    println!(
        "{roots} expected root types and {asserted} asserted problems agree; \
         {custom} custom assertions are not checked"
    );
}
