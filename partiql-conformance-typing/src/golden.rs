//! The golden records and their manifest: the format, the loader and its integrity checks.
//!
//! `data/` holds the reference typing results for the PartiQL typing cases, one JSON object per
//! line (`typed-plan/1`, described in the crate README):
//! - `suite.jsonl`: the typer suite;
//! - `fixtures/<group>.jsonl`: the fixture inputs, one file per input group;
//! - `MANIFEST.json`: the format id, the reference version, per-suite tallies, and each file's
//!   size, record count and SHA-256. It also lists the source schema files the records were
//!   planned against, with their SHA-256s, as provenance: those files are not here, and the
//!   shared catalogs stand in for them (see [`crate::catalog`]).
//!
//! A typer record also carries the case's own expected root type and asserted problems
//! (`expected`). The loader does not read them: the full comparison of the plan and its problems
//! covers them, and `tests/data.rs` checks that every record agrees with its own `expected`
//! (except a `custom` problem assertion, which names a check the reference ran in code).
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

impl Location {
    /// The location the reference parser gives the text `text[start..end]` of a parse-tree node:
    /// the line (from 1) and the character offset in it (from 1) of its first character, and its
    /// length in tokens, the hidden ones (whitespace, comments) between its first and last token
    /// included, as the reference counts it. `None` when the range is empty, out of bounds or
    /// not on character boundaries.
    ///
    /// The tokens are counted by the reference's lexical rules for the tokens a located node can
    /// hold: names, quoted names, numbers, strings, operators and punctuation (`<<` is two
    /// tokens, `<=` one), whitespace runs and comments; an Ion literal in backquotes counts as
    /// one token.
    pub fn of_node(text: &str, start: usize, end: usize) -> Option<Location> {
        let node = text.get(start..end).filter(|n| !n.is_empty())?;
        let before = &text[..start];
        let line = before.matches('\n').count() + 1;
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        let offset = before[line_start..].chars().count() + 1;
        Some(Location {
            line: line as u64,
            offset: offset as u64,
            length: reference_tokens(node) as u64,
        })
    }
}

/// The number of tokens of `text` by the reference's lexical rules (see [`Location::of_node`]).
fn reference_tokens(text: &str) -> usize {
    const BASIC: &[char] = &['+', '*', '=', '-', '/'];
    const SPECIAL: &[char] = &['~', '@', '#', '%', '^', '?', '|', '!', '&'];
    let c: Vec<char> = text.chars().collect();
    let at = |i: usize| c.get(i).copied();
    // The end of a quoted run opened at `i` by `q`, a doubled `q` standing for itself.
    let quoted = |mut i: usize, q: char| {
        i += 1;
        while i < c.len() {
            if c[i] == q {
                if at(i + 1) == Some(q) {
                    i += 2;
                    continue;
                }
                return i + 1;
            }
            i += 1;
        }
        i
    };
    let digits = |mut i: usize| {
        while at(i).is_some_and(|d| d.is_ascii_digit()) {
            i += 1;
        }
        i
    };
    let (mut i, mut n) = (0, 0);
    while i < c.len() {
        let ch = c[i];
        i = if matches!(ch, ' ' | '\r' | '\n' | '\t') {
            let mut j = i;
            while at(j).is_some_and(|w| matches!(w, ' ' | '\r' | '\n' | '\t')) {
                j += 1;
            }
            j
        } else if ch == '-' && at(i + 1) == Some('-') {
            let mut j = i;
            while at(j).is_some_and(|w| w != '\r' && w != '\n') {
                j += 1;
            }
            if at(j) == Some('\r') {
                j += 1;
            }
            if at(j) == Some('\n') {
                j += 1;
            }
            j
        } else if ch == '/' && at(i + 1) == Some('*') {
            let mut j = i + 2;
            while j < c.len() && !(c[j] == '*' && at(j + 1) == Some('/')) {
                j += 1;
            }
            (j + 2).min(c.len())
        } else if ch == '\'' || ch == '"' {
            quoted(i, ch)
        } else if ch == '`' {
            // An Ion literal has no escaped backquote.
            c[i + 1..]
                .iter()
                .position(|&b| b == '`')
                .map_or(c.len(), |k| i + k + 2)
        } else if ch.is_ascii_alphabetic() || ch == '$' || ch == '_' {
            let mut j = i;
            while at(j).is_some_and(|w| w.is_ascii_alphanumeric() || w == '$' || w == '_') {
                j += 1;
            }
            j
        } else if ch.is_ascii_digit()
            || (ch == '.' && at(i + 1).is_some_and(|d| d.is_ascii_digit()))
        {
            let mut j = digits(i);
            if at(j) == Some('.') {
                j = digits(j + 1);
            }
            if at(j).is_some_and(|e| e == 'e' || e == 'E') {
                let k = if at(j + 1).is_some_and(|s| s == '+' || s == '-') {
                    j + 2
                } else {
                    j + 1
                };
                if at(k).is_some_and(|d| d.is_ascii_digit()) {
                    j = digits(k);
                }
            }
            j
        } else if (ch == '<' || ch == '>') && at(i + 1) == Some('=') {
            i + 2
        } else if BASIC.contains(&ch) || SPECIAL.contains(&ch) {
            // An operator: the longest run of operator characters (not starting a comment) that
            // holds a special character, or of two or more basic ones ending in `*`, `/` or `=`.
            let mut j = i;
            let mut special = false;
            while let Some(o) = at(j) {
                let starts_comment =
                    (o == '-' && at(j + 1) == Some('-')) || (o == '/' && at(j + 1) == Some('*'));
                let breaks = (o == '|' && at(j + 1) == Some('!'))
                    || ((o == '!' || o == '&') && at(j + 1) == Some('%'));
                if starts_comment || breaks || !(BASIC.contains(&o) || SPECIAL.contains(&o)) {
                    break;
                }
                special |= SPECIAL.contains(&o);
                j += 1;
            }
            if special {
                j
            } else {
                (i + 2..=j)
                    .rev()
                    .find(|&k| matches!(c[k - 1], '*' | '/' | '='))
                    .unwrap_or(i + 1)
            }
        } else {
            i + 1
        };
        n += 1;
    }
    n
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
    // Only checked to be a list here: the plan builder reads the types from `raw`.
    as_arr(field(o, "types", &what)?, &what)?;
    Ok(Record {
        suite,
        catalog,
        namespace,
        sql: as_str(field(o, "sql", &what)?, &what)?.to_string(),
        status,
        problems: problems(field(o, "problems", &what)?, &what)?,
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
    /// Every source schema file the records were planned against (path, SHA-256): provenance
    /// only, the files are not in `data/`.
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

/// Loads every record under `root` after checking it against `MANIFEST.json` (except its
/// `catalogs` list, which is provenance only): the exact set of data files, their sizes,
/// SHA-256s and record counts, the tallies, each record's set and group against its file, and
/// unique ids.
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
    for p in manifest.files.iter().map(|f| &f.path) {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The located problems of the records: each node's text, found in the record's statement
    /// from `from` to the end of `to`, has the location the record gives its problem.
    #[test]
    fn node_locations_are_the_references() {
        let g = load().expect("data loads");
        let all: Vec<&Record> = g.typer.iter().chain(&g.fixtures).collect();
        let record = |id: &str| *all.iter().find(|r| r.id == id).expect(id);
        let sql = |id: &str| record(id).sql.clone();
        // The record's located problems, in report order.
        let located = |id: &str| -> Vec<Location> {
            record(id)
                .problems
                .iter()
                .filter_map(|p| p.location)
                .collect()
        };
        let at = |text: &str, from: &str, skip: usize, to: &str| {
            let start = text.match_indices(from).nth(skip).expect(from).0;
            let end = start + text[start..].find(to).expect(to) + to.len();
            Location::of_node(text, start, end)
        };
        let q066 = sql("TestProvider/066");
        let q44 = sql("tpc_ds/query44");
        let map = sql("mapCases/000");
        let got = [
            vec![at(&q066, "LAG", 0, "t.a\n    )")],
            vec![
                at(&q44, "Rank()", 0, "ASC)"),
                at(&q44, "Rank()", 1, "DESC)"),
            ],
            vec![at(&map, "MAP", 0, "}")],
        ];
        let want = ["TestProvider/066", "tpc_ds/query44", "mapCases/000"].map(located);
        for (got, want) in got.iter().zip(&want) {
            let want: Vec<Option<Location>> = want.iter().copied().map(Some).collect();
            assert_eq!(got, &want);
        }
        // As written when checked by hand against the records.
        assert_eq!(
            want[0],
            [Location {
                line: 2,
                offset: 5,
                length: 38
            }]
        );
    }

    #[test]
    fn tokens_are_counted_by_the_references_rules() {
        let n = reference_tokens;
        assert_eq!(n("<<1>>"), 5);
        assert_eq!(n("a <= b"), 5);
        assert_eq!(n("a <> b"), 6);
        assert_eq!(n("a || b != c"), 9);
        assert_eq!(n("x -- note\ny"), 4);
        assert_eq!(n("x /* a */ y"), 5);
        assert_eq!(n("1.5e3 + .5"), 5);
        assert_eq!(n("'it''s' \"a\"\"b\""), 3);
        assert_eq!(n("a-b"), 3);
        assert_eq!(n("a*=b"), 3);
        assert_eq!(n("é"), 1);
        assert_eq!(n("`1``2`"), 2);
        assert_eq!(Location::of_node("ab", 1, 1), None);
        assert_eq!(Location::of_node("ab", 1, 3), None);
        assert_eq!(
            Location::of_node("é\nxy z", 4, 7),
            Some(Location {
                line: 2,
                offset: 2,
                length: 3
            })
        );
    }
}
