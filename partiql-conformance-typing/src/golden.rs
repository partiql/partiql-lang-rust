//! The golden records and their manifest: the format, the loader and its integrity checks.
//!
//! `data/` holds the reference typing results for the PartiQL typing cases, one JSON object per
//! line (`typed-plan/1`, described in the crate README):
//! - `suite.jsonl`: the typer suite, each record with the case's expected root type and
//!   problems;
//! - `fixtures/<group>.jsonl`: the fixture inputs, one file per input group;
//! - `catalogs/**.ion`: the schemas the cases are planned against (see [`crate::catalog`]);
//! - `MANIFEST.json`: the format id, the reference version, per-suite tallies, and each file's
//!   size, record count and SHA-256.
//!
//! [`load`] checks all of it, so an edited, missing or unlisted file fails loudly.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value as J};

use crate::sha256;

/// Record format id.
pub const FORMAT: &str = "typed-plan/1";

/// The PartiQL version whose reference typing results the data holds.
pub const REFERENCE_VERSION: &str = "1.6.1";

/// The outcome names a manifest tallies, after `records`.
pub const STATUS_NAMES: [&str; 5] = [
    "planned",
    "plan_error",
    "parse_error",
    "exception",
    "exporter_error",
];

/// The fixture input groups, one data file each.
pub const FIXTURE_GROUPS: [&str; 5] =
    ["basics", "schema_inferencer", "subquery", "tpc_ds", "tpc_h"];

/// A loading or format error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

pub(crate) fn err(msg: impl Into<String>) -> Error {
    Error(msg.into())
}

/// `data/` of this crate.
pub fn data_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("data")
}

/// Which set a record belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Suite {
    /// The typer suite (`suite.jsonl`).
    Typer,
    /// The fixture inputs (`fixtures/*.jsonl`).
    Fixtures,
}

impl Suite {
    /// The name the records spell.
    pub fn name(self) -> &'static str {
        match self {
            Suite::Typer => "typer",
            Suite::Fixtures => "fixtures",
        }
    }
}

/// What planning a case produced in the reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// A plan and no error.
    Planned,
    /// A plan and at least one error.
    PlanError,
    /// The parser did not yield exactly one statement; no plan.
    ParseError,
    /// The reference planner threw; no plan.
    Exception,
    /// The generator could not write the plan; no plan.
    ExporterError,
}

impl Status {
    /// The status as the records spell it.
    pub fn name(self) -> &'static str {
        match self {
            Status::Planned => "planned",
            Status::PlanError => "plan_error",
            Status::ParseError => "parse_error",
            Status::Exception => "exception",
            Status::ExporterError => "exporter_error",
        }
    }

    fn parse(s: &str) -> Option<Status> {
        Some(match s {
            "planned" => Status::Planned,
            "plan_error" => Status::PlanError,
            "parse_error" => Status::ParseError,
            "exception" => Status::Exception,
            "exporter_error" => Status::ExporterError,
            _ => return None,
        })
    }

    /// Whether a record with this status carries a plan.
    pub fn has_plan(self) -> bool {
        matches!(self, Status::Planned | Status::PlanError)
    }
}

/// A problem's source location: line, offset in the line, and length (as the reference
/// reports them).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Location {
    pub line: u64,
    pub offset: u64,
    pub length: u64,
}

/// A problem reported by the reference parser or planner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// Error code name (e.g. `VAR_REF_NOT_FOUND`).
    pub code: String,
    /// `ERROR` or `WARNING`.
    pub severity: String,
    /// Error kind name (e.g. `SEMANTIC`); not compared (see [`crate::compare::problems`]).
    pub kind: String,
    /// Source location, when the problem has one.
    pub location: Option<Location>,
}

/// Which problems a typer case asserts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpectedProblems {
    /// Every listed problem is among the reported problems.
    Contains(Vec<Problem>),
    /// Every listed problem is among the reported warnings.
    WarningsContain(Vec<Problem>),
    /// A case-specific assertion that the data cannot express; only the full comparison of the
    /// reported problems applies.
    Custom,
}

/// What a typer case expects, as written in the case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expected {
    /// Index into the record's `types` of the expected root type, if the case gives one.
    pub root_type: Option<usize>,
    /// The asserted problems, if the case asserts on problems.
    pub problems: Option<ExpectedProblems>,
}

/// One golden record.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    /// `Provider/NNN` for a typer case, `group/name` for a fixture input.
    pub id: String,
    /// The set it belongs to.
    pub suite: Suite,
    /// The session's current catalog.
    pub catalog: String,
    /// The session's current namespace within that catalog.
    pub namespace: Vec<String>,
    /// The statement that was planned.
    pub sql: String,
    /// The reference outcome.
    pub status: Status,
    /// Reported problems, in report order.
    pub problems: Vec<Problem>,
    /// The case's own expectations (typer cases only).
    pub expected: Option<Expected>,
    /// The record as read, for the plan builder and the comparator.
    pub raw: J,
}

impl Record {
    /// The record's `types` table.
    pub fn types(&self) -> &[J] {
        self.raw
            .get("types")
            .and_then(J::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

pub(crate) fn field<'a>(o: &'a Map<String, J>, k: &str, what: &str) -> Result<&'a J, Error> {
    o.get(k)
        .ok_or_else(|| err(format!("{what}: missing `{k}`")))
}

pub(crate) fn as_str<'a>(v: &'a J, what: &str) -> Result<&'a str, Error> {
    v.as_str()
        .ok_or_else(|| err(format!("{what}: not a string")))
}

pub(crate) fn as_count(v: &J, what: &str) -> Result<usize, Error> {
    v.as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| err(format!("{what}: not a count")))
}

pub(crate) fn as_obj<'a>(v: &'a J, what: &str) -> Result<&'a Map<String, J>, Error> {
    v.as_object()
        .ok_or_else(|| err(format!("{what}: not an object")))
}

fn as_arr<'a>(v: &'a J, what: &str) -> Result<&'a Vec<J>, Error> {
    v.as_array()
        .ok_or_else(|| err(format!("{what}: not an array")))
}

/// Parses one reported or expected problem.
pub fn parse_problem(v: &J) -> Result<Problem, Error> {
    let o = as_obj(v, "problem")?;
    let location = match field(o, "location", "problem")? {
        J::Null => None,
        l => {
            let l = as_obj(l, "location")?;
            let n = |k| -> Result<u64, Error> {
                field(l, k, "location")?
                    .as_u64()
                    .ok_or_else(|| err(format!("location {k}: not a count")))
            };
            Some(Location {
                line: n("line")?,
                offset: n("offset")?,
                length: n("length")?,
            })
        }
    };
    Ok(Problem {
        code: as_str(field(o, "code", "problem")?, "code")?.to_string(),
        severity: as_str(field(o, "severity", "problem")?, "severity")?.to_string(),
        kind: as_str(field(o, "kind", "problem")?, "kind")?.to_string(),
        location,
    })
}

fn problems(v: &J, what: &str) -> Result<Vec<Problem>, Error> {
    as_arr(v, what)?.iter().map(parse_problem).collect()
}

fn expected(v: &J, what: &str, n_types: usize) -> Result<Expected, Error> {
    let o = as_obj(v, what)?;
    let root_type = match field(o, "root_type", what)? {
        J::Null => None,
        t => {
            let i = as_count(t, what)?;
            if i >= n_types {
                return Err(err(format!("{what}: root type {i} out of range")));
            }
            Some(i)
        }
    };
    let problems = match field(o, "problems", what)? {
        J::Null => None,
        p => {
            let p = as_obj(p, what)?;
            let listed = problems(field(p, "problems", what)?, what)?;
            let fld = as_str(field(p, "field", what)?, what)?;
            Some(match (fld, as_str(field(p, "assert", what)?, what)?) {
                ("problemHandler", "contains") => ExpectedProblems::Contains(listed),
                ("warnings", "contains") => {
                    if let Some(p) = listed.iter().find(|p| p.severity != "WARNING") {
                        return Err(err(format!(
                            "{what}: warnings assertion lists a {} problem",
                            p.severity
                        )));
                    }
                    ExpectedProblems::WarningsContain(listed)
                }
                ("problemHandler", "custom") if listed.is_empty() => ExpectedProblems::Custom,
                (f, a) => return Err(err(format!("{what}: problem assertion {f}/{a}"))),
            })
        }
    };
    Ok(Expected {
        root_type,
        problems,
    })
}

/// Parses one JSON Lines record.
pub fn parse_record(line: &str) -> Result<Record, Error> {
    let raw: J = serde_json::from_str(line).map_err(|e| err(format!("record: {e}")))?;
    let o = as_obj(&raw, "record")?;
    let id = as_str(field(o, "id", "record")?, "id")?.to_string();
    let what = format!("record {id}");
    let suite = match as_str(field(o, "suite", &what)?, &what)? {
        "typer" => Suite::Typer,
        "fixtures" => Suite::Fixtures,
        s => return Err(err(format!("{what}: suite {s}"))),
    };
    let status = as_str(field(o, "status", &what)?, &what)?;
    let status = Status::parse(status).ok_or_else(|| err(format!("{what}: status {status}")))?;
    let has_plan = !field(o, "plan", &what)?.is_null();
    if has_plan != status.has_plan() {
        return Err(err(format!(
            "{what}: status {} with plan present = {has_plan}",
            status.name()
        )));
    }
    let session = as_obj(field(o, "session", &what)?, &what)?;
    let catalog = as_str(field(session, "catalog", &what)?, &what)?.to_string();
    let namespace = as_arr(field(session, "path", &what)?, &what)?
        .iter()
        .map(|p| as_str(p, &what).map(str::to_string))
        .collect::<Result<_, _>>()?;
    let n_types = as_arr(field(o, "types", &what)?, &what)?.len();
    let expected = match (suite, o.get("expected")) {
        (Suite::Typer, Some(e)) => Some(expected(e, &what, n_types)?),
        (Suite::Fixtures, None) => None,
        (Suite::Typer, None) => return Err(err(format!("{what}: missing `expected`"))),
        (Suite::Fixtures, Some(_)) => {
            return Err(err(format!("{what}: `expected` is for typer cases only")))
        }
    };
    Ok(Record {
        suite,
        catalog,
        namespace,
        sql: as_str(field(o, "sql", &what)?, &what)?.to_string(),
        status,
        problems: problems(field(o, "problems", &what)?, &what)?,
        expected,
        id,
        raw,
    })
}

/// One data file listed in the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestFile {
    /// Path relative to `data/`.
    pub path: String,
    /// Number of records.
    pub records: usize,
    /// Size in bytes.
    pub bytes: u64,
    /// SHA-256 of the file.
    pub sha256: String,
}

/// `MANIFEST.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Typer suite: `records` and the count of each of [`STATUS_NAMES`].
    pub suite_totals: BTreeMap<String, usize>,
    /// Typer suite: records per case provider (the part of the id before `/`).
    pub providers: BTreeMap<String, usize>,
    /// Fixture inputs: `records` and the count of each of [`STATUS_NAMES`].
    pub fixture_totals: BTreeMap<String, usize>,
    /// Fixture inputs: the same tally per group.
    pub groups: BTreeMap<String, BTreeMap<String, usize>>,
    /// Every catalog file (path relative to `data/`, SHA-256).
    pub catalogs: Vec<(String, String)>,
    /// Every data file.
    pub files: Vec<ManifestFile>,
}

fn tally(v: &J, what: &str) -> Result<BTreeMap<String, usize>, Error> {
    as_obj(v, what)?
        .iter()
        .map(|(k, n)| Ok((k.clone(), as_count(n, &format!("{what}.{k}"))?)))
        .collect()
}

/// Parses `MANIFEST.json` text.
pub fn parse_manifest(text: &str) -> Result<Manifest, Error> {
    let v: J = serde_json::from_str(text).map_err(|e| err(format!("MANIFEST.json: {e}")))?;
    let o = as_obj(&v, "MANIFEST.json")?;
    let format = as_str(field(o, "format", "manifest")?, "format")?;
    if format != FORMAT {
        return Err(err(format!(
            "MANIFEST.json: format {format}, want {FORMAT}"
        )));
    }
    let reference = as_obj(field(o, "reference", "manifest")?, "reference")?;
    let version = as_str(field(reference, "partiql", "reference")?, "partiql")?;
    if version != REFERENCE_VERSION {
        return Err(err(format!(
            "MANIFEST.json: reference version {version}, want {REFERENCE_VERSION}"
        )));
    }
    let suite = as_obj(field(o, "suite", "manifest")?, "suite")?;
    let fixtures = as_obj(field(o, "fixtures", "manifest")?, "fixtures")?;
    let mut groups = BTreeMap::new();
    for (g, t) in as_obj(field(fixtures, "groups", "fixtures")?, "groups")? {
        groups.insert(g.clone(), tally(t, g)?);
    }
    let catalogs = as_arr(field(o, "catalogs", "manifest")?, "catalogs")?
        .iter()
        .map(|c| {
            let c = as_obj(c, "catalog")?;
            Ok((
                as_str(field(c, "path", "catalog")?, "path")?.to_string(),
                as_str(field(c, "sha256", "catalog")?, "sha256")?.to_string(),
            ))
        })
        .collect::<Result<_, Error>>()?;
    let files = as_arr(field(o, "files", "manifest")?, "files")?
        .iter()
        .map(|f| {
            let f = as_obj(f, "file")?;
            Ok(ManifestFile {
                path: as_str(field(f, "path", "file")?, "path")?.to_string(),
                records: as_count(field(f, "records", "file")?, "records")?,
                bytes: as_count(field(f, "bytes", "file")?, "bytes")? as u64,
                sha256: as_str(field(f, "sha256", "file")?, "sha256")?.to_string(),
            })
        })
        .collect::<Result<_, Error>>()?;
    Ok(Manifest {
        suite_totals: tally(field(suite, "totals", "suite")?, "suite totals")?,
        providers: tally(field(suite, "providers", "suite")?, "providers")?,
        fixture_totals: tally(field(fixtures, "totals", "fixtures")?, "fixture totals")?,
        groups,
        catalogs,
        files,
    })
}

/// Regular files under `dir` (recursively), as `/`-joined paths relative to `base`, sorted.
/// Symlinks and non-UTF-8 names are errors.
pub(crate) fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), Error> {
    let rd = fs::read_dir(dir).map_err(|e| err(format!("read_dir {}: {e}", dir.display())))?;
    for entry in rd {
        let entry = entry.map_err(|e| err(format!("read_dir {}: {e}", dir.display())))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| err(format!("stat {}: {e}", path.display())))?;
        if meta.file_type().is_symlink() {
            return Err(err(format!("symlink in data: {}", path.display())));
        }
        if meta.is_dir() {
            walk(base, &path, out)?;
        } else {
            let rel = path
                .strip_prefix(base)
                .map_err(|_| err(format!("{} outside {}", path.display(), base.display())))?;
            let parts: Option<Vec<&str>> =
                rel.components().map(|c| c.as_os_str().to_str()).collect();
            let parts = parts.ok_or_else(|| err(format!("name not UTF-8: {}", path.display())))?;
            out.push(parts.join("/"));
        }
    }
    out.sort();
    Ok(())
}

fn empty_tally() -> BTreeMap<String, usize> {
    std::iter::once("records")
        .chain(STATUS_NAMES)
        .map(|s| (s.to_string(), 0))
        .collect()
}

fn count(t: &mut BTreeMap<String, usize>, status: Status) {
    *t.entry("records".into()).or_default() += 1;
    *t.entry(status.name().into()).or_default() += 1;
}

/// The loaded data.
#[derive(Debug, Clone)]
pub struct Golden {
    pub manifest: Manifest,
    /// The typer suite, in file order.
    pub typer: Vec<Record>,
    /// The fixture inputs, in manifest file order.
    pub fixtures: Vec<Record>,
}

impl Golden {
    /// The records of `suite`.
    pub fn records(&self, suite: Suite) -> &[Record] {
        match suite {
            Suite::Typer => &self.typer,
            Suite::Fixtures => &self.fixtures,
        }
    }
}

/// [`load_from`] of [`data_root`].
pub fn load() -> Result<Golden, Error> {
    load_from(&data_root())
}

/// Loads every record under `root` after checking it against `MANIFEST.json`: the exact set of
/// data and catalog files, their sizes, SHA-256s and record counts, the tallies, each record's
/// set and group against its file, and unique ids.
pub fn load_from(root: &Path) -> Result<Golden, Error> {
    let text = fs::read_to_string(root.join("MANIFEST.json")).map_err(|e| {
        err(format!(
            "read {}: {e}",
            root.join("MANIFEST.json").display()
        ))
    })?;
    let manifest = parse_manifest(&text)?;
    let mut on_disk = Vec::new();
    walk(root, root, &mut on_disk)?;
    let on_disk: BTreeSet<String> = on_disk
        .into_iter()
        .filter(|f| f != "MANIFEST.json")
        .collect();
    let mut listed = BTreeSet::new();
    for p in manifest
        .files
        .iter()
        .map(|f| &f.path)
        .chain(manifest.catalogs.iter().map(|(p, _)| p))
    {
        if !listed.insert(p.clone()) {
            return Err(err(format!("manifest lists {p} twice")));
        }
    }
    if on_disk != listed {
        let extra: Vec<_> = on_disk.difference(&listed).collect();
        let missing: Vec<_> = listed.difference(&on_disk).collect();
        return Err(err(format!(
            "data files differ from the manifest: unlisted {extra:?}, missing {missing:?}"
        )));
    }
    for (p, sha) in &manifest.catalogs {
        if !p.starts_with("catalogs/") || !p.ends_with(".ion") {
            return Err(err(format!("catalog {p}: not catalogs/**.ion")));
        }
        let bytes = fs::read(root.join(p)).map_err(|e| err(format!("read {p}: {e}")))?;
        if sha256::hex(&bytes) != *sha {
            return Err(err(format!("{p}: SHA-256 differs from the manifest")));
        }
    }
    let mut typer = Vec::new();
    let mut fixtures = Vec::new();
    let mut suite_totals = empty_tally();
    let mut providers: BTreeMap<String, usize> = BTreeMap::new();
    let mut fixture_totals = empty_tally();
    // Every listed group is tallied, even an empty one.
    let mut groups: BTreeMap<String, BTreeMap<String, usize>> = manifest
        .files
        .iter()
        .filter_map(|f| f.path.strip_prefix("fixtures/")?.strip_suffix(".jsonl"))
        .map(|g| (g.to_string(), empty_tally()))
        .collect();
    let mut ids = BTreeSet::new();
    for f in &manifest.files {
        // `f.path` is one of the walked names, so it stays under `root`.
        let bytes =
            fs::read(root.join(&f.path)).map_err(|e| err(format!("read {}: {e}", f.path)))?;
        if bytes.len() as u64 != f.bytes || sha256::hex(&bytes) != f.sha256 {
            return Err(err(format!(
                "{}: size or SHA-256 differs from the manifest",
                f.path
            )));
        }
        let text = String::from_utf8(bytes).map_err(|_| err(format!("{}: not UTF-8", f.path)))?;
        let group = match f.path.as_str() {
            "suite.jsonl" => None,
            p => match p
                .strip_prefix("fixtures/")
                .and_then(|g| g.strip_suffix(".jsonl"))
            {
                Some(g) if FIXTURE_GROUPS.contains(&g) => Some(g),
                _ => return Err(err(format!("{p}: not a known data file"))),
            },
        };
        let mut n = 0;
        for (i, line) in text.lines().enumerate() {
            let at = format!("{}:{}", f.path, i + 1);
            let r = parse_record(line).map_err(|e| err(format!("{at}: {e}")))?;
            let (prefix, _) =
                r.id.split_once('/')
                    .ok_or_else(|| err(format!("{at}: id {} has no `/`", r.id)))?;
            match group {
                None if r.suite == Suite::Typer => {
                    count(&mut suite_totals, r.status);
                    *providers.entry(prefix.to_string()).or_default() += 1;
                }
                Some(g) if r.suite == Suite::Fixtures && prefix == g => {
                    count(&mut fixture_totals, r.status);
                    count(
                        groups.entry(g.to_string()).or_insert_with(empty_tally),
                        r.status,
                    );
                }
                _ => return Err(err(format!("{at}: record {} does not belong here", r.id))),
            }
            if !ids.insert((r.suite, r.id.clone())) {
                return Err(err(format!("{at}: duplicate id {}", r.id)));
            }
            match r.suite {
                Suite::Typer => typer.push(r),
                Suite::Fixtures => fixtures.push(r),
            }
            n += 1;
        }
        if n != f.records {
            return Err(err(format!(
                "{}: {n} records, manifest says {}",
                f.path, f.records
            )));
        }
    }
    if suite_totals != manifest.suite_totals || providers != manifest.providers {
        return Err(err(format!(
            "typer tallies {suite_totals:?} / {providers:?} differ from the manifest"
        )));
    }
    if fixture_totals != manifest.fixture_totals || groups != manifest.groups {
        return Err(err(format!(
            "fixture tallies {fixture_totals:?} / {groups:?} differ from the manifest"
        )));
    }
    Ok(Golden {
        manifest,
        typer,
        fixtures,
    })
}

/// Checks the files under `root/catalogs` against the manifest: the exact set of catalog files
/// and each one's SHA-256.
pub fn check_catalogs(root: &Path) -> Result<(), Error> {
    let text = fs::read_to_string(root.join("MANIFEST.json")).map_err(|e| {
        err(format!(
            "read {}: {e}",
            root.join("MANIFEST.json").display()
        ))
    })?;
    let manifest = parse_manifest(&text)?;
    let mut on_disk = Vec::new();
    walk(root, &root.join("catalogs"), &mut on_disk)?;
    let listed: Vec<String> = {
        let mut v: Vec<String> = manifest.catalogs.iter().map(|(p, _)| p.clone()).collect();
        v.sort();
        v
    };
    if on_disk != listed {
        return Err(err("catalog files differ from the manifest"));
    }
    for (p, sha) in &manifest.catalogs {
        let bytes = fs::read(root.join(p)).map_err(|e| err(format!("read {p}: {e}")))?;
        if sha256::hex(&bytes) != *sha {
            return Err(err(format!("{p}: SHA-256 differs from the manifest")));
        }
    }
    Ok(())
}
