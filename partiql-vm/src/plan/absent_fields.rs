//! A field the source doesn't write reads as MISSING on every row, whatever the row before had. The
//! source is small enough to run under Miri.
use crate::catalog::{CatalogScans, CompilationCatalog, ExecutionCatalog};
use crate::expr::bindings_name_to_string;
use crate::plan::CompiledPlan;
use crate::source::{
    BufferStability, DataSource, DataSourceHandle, DataSourceMetadata, PhysicalType,
    RegisterWriter, ScanId, ScanLayout, ScanSource, ScanSourceType,
};
use crate::value::{
    Date, FieldShape, Offset, RegisterReader, RowShape, Time, Timestamp, ValueRef, ValueType,
    ValueView,
};
use crate::{
    CompilationContext, EvaluationMode, ExecutionContext, ExecutionResult, PartiQLVM, PlanCompiler,
};
use partiql_catalog::catalog::{MutableCatalog, PartiqlCatalog, TypeEnvEntry};
use partiql_common::catalog::{CatalogId, EntryId};
use partiql_logical_planner::{LogicalPlanner, VarRefResolution};
use partiql_types::{PartiqlShapeBuilder, StructConstraint, StructType};
use partiql_value::{list, tuple, BindingsName, Value};
use rustc_hash::FxHashMap;
use std::sync::Arc;

/// The fields each row has: `k` its number, `s` a string, `n` a number, `l` a list of a string, and
/// `j` a value of type JSON. Reading `past` writes one slot past the field's own.
const ROWS: [&[&str]; 4] = [&["k", "s", "n", "l", "j"], &["k"], &["k", "s"], &["k"]];

struct Rows {
    layout: ScanLayout,
    next: usize,
    /// The current row's text, which its registers borrow until the next row.
    text: Vec<Box<str>>,
}

impl Rows {
    fn text<'s>(&mut self, text: String) -> &'s str {
        self.text.push(text.into());
        let stored: &str = self.text.last().expect("just pushed");
        // SAFETY: the boxed text doesn't move when the `Vec` grows, and lives until the next row, as
        // `BufferStability::UntilNext` says. `next_row` passes the result only to its `writer`, in the
        // same call.
        unsafe { std::mem::transmute::<&str, &'s str>(stored) }
    }
}

impl DataSource for Rows {
    fn open(&mut self) -> crate::Result<()> {
        self.next = 0;
        Ok(())
    }

    fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> crate::Result<bool> {
        self.text.clear();
        let Some(fields) = ROWS.get(self.next) else {
            return Ok(false);
        };
        self.next += 1;
        for i in 0..self.layout.projections.len() {
            let projection = &self.layout.projections[i];
            let slot = projection.target_slot;
            let ScanSourceType::FieldPath(name) = projection.source.source_type.clone() else {
                panic!("only fields are read");
            };
            let name = bindings_name_to_string(&name);
            if name == "past" {
                writer.write_i64(slot + 1, 0)?;
            }
            if !fields.contains(&name.as_str()) {
                continue;
            }
            match name.as_str() {
                "k" => writer.write_i64(slot, self.next as i64)?,
                "n" => writer.write_i64(slot, 7)?,
                "s" => {
                    let text = self.text(format!("s{}", self.next));
                    writer.write_str(slot, text)?;
                }
                "l" => {
                    let text = self.text(format!("l{}", self.next));
                    let mut list = writer.value_writer(slot)?;
                    list.step_in_list()?;
                    list.put_str(text)?;
                    list.step_out()?;
                    list.finish()?;
                }
                _ => {
                    let item = partiql_json::parse(r#"["j"]"#, false).expect("JSON text");
                    writer.write_json(slot, &item)?;
                }
            }
        }
        Ok(true)
    }

    fn close(&mut self) -> crate::Result<()> {
        self.text.clear();
        Ok(())
    }
}

struct Table;

impl DataSourceMetadata for Table {
    fn buffer_stability(&self) -> BufferStability {
        BufferStability::UntilNext
    }

    fn resolve(&self, field: &BindingsName<'_>) -> Option<ScanSource> {
        Some(ScanSource::field(field, PhysicalType::Dynamic))
    }

    fn is_collection(&self) -> bool {
        true
    }
}

struct Names;

impl CompilationCatalog for Names {
    fn get_table(&self, _path: &[BindingsName<'_>]) -> Option<DataSourceHandle> {
        Some(DataSourceHandle::new(EntryId::from(0u64), Arc::new(Table)))
    }
}

#[derive(Default)]
struct Sources(FxHashMap<ScanId, ScanLayout>);

impl ExecutionCatalog for Sources {
    fn prepare(&mut self, scans: &CatalogScans) {
        for (id, _, layout) in scans.iter() {
            self.0.insert(id, layout.clone());
        }
    }

    fn create(&self, id: ScanId) -> crate::Result<Box<dyn DataSource>> {
        Ok(Box::new(Rows {
            layout: self.0[&id].clone(),
            next: 0,
            text: vec![],
        }))
    }
}

/// A value as text. `-` is MISSING.
fn text(view: &mut ValueView<'_>) -> String {
    match view.get_type() {
        ValueType::Missing => "-".to_string(),
        ValueType::Integer => view.get_i64().expect("an integer").to_string(),
        ValueType::Decimal => view
            .get_decimal()
            .expect("a decimal")
            .normalize()
            .to_string(),
        ValueType::Bool => view.get_bool().expect("a boolean").to_string(),
        ValueType::String => view.get_str().expect("a string").to_string(),
        ValueType::Json => view.get_json().expect("JSON").to_string(),
        ValueType::List => {
            view.step_in().expect("a list");
            let element = text(view);
            view.step_out().expect("a list");
            format!("[{element}]")
        }
        other => format!("{other:?}"),
    }
}

/// The rows of `query` over the table `t`, each as its columns' texts.
fn run(query: &str) -> Vec<String> {
    try_run(query, EvaluationMode::Permissive).expect("rows")
}

pub(super) fn compile(query: &str, mode: EvaluationMode) -> (CompiledPlan, CatalogId) {
    let mut catalog = PartiqlCatalog::default();
    let mut shapes = PartiqlShapeBuilder::default();
    let open = shapes.new_struct(StructType::new(
        [StructConstraint::Open(true)].into_iter().collect(),
    ));
    catalog
        .add_type_entry(TypeEnvEntry::new("t", &[], open))
        .expect("t");
    let catalog = catalog.to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse(query)
        .expect("parse");
    let planner = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static);
    let logical = planner.lower(&parsed).expect("lower");
    let mut context = CompilationContext::new();
    let id = context.add_catalog("default", Arc::new(Names));
    let compiled = PlanCompiler::new(&context, mode)
        .compile(&logical)
        .expect("compile");
    (compiled, id)
}

/// A VM for `query` over the table `t`.
fn vm(query: &str, mode: EvaluationMode) -> PartiQLVM {
    let (compiled, id) = compile(query, mode);
    let mut sources = Sources::default();
    sources.prepare(&compiled.scans_for_catalog(id));
    let mut execution = ExecutionContext::new();
    execution.add_catalog(id, Box::new(sources));
    PartiQLVM::new(compiled, &execution).expect("VM")
}

fn try_run(query: &str, mode: EvaluationMode) -> crate::Result<Vec<String>> {
    let mut vm = vm(query, mode);
    let RowShape::Struct(fields) = vm.shape().row_shape().clone() else {
        panic!("rows of columns");
    };
    let ExecutionResult::Query(mut rows) = vm.execute().expect("execute");
    let mut out = vec![];
    while let Some(row) = rows.next() {
        let row = row?;
        let columns: Vec<String> = fields
            .iter()
            .map(|FieldShape { value, .. }| match value {
                RowShape::Register(r, _) => row
                    .get_value_view(*r)
                    .map_or_else(|| "-".to_string(), |mut view| text(&mut view)),
                other => format!("{other:?}"),
            })
            .collect();
        out.push(columns.join(" "));
    }
    Ok(out)
}

#[test]
fn an_absent_field_is_missing() {
    let rows = run("SELECT t.k, t.s, t.n, t.l, t.j FROM t");
    assert_eq!(
        rows,
        [
            r#"1 s1 7 [l1] $json::["j"]"#,
            "2 - - - -",
            "3 s3 - - -",
            "4 - - - -"
        ]
    );
}

/// The row's text is freed before the next row, so a column that copies it must be written again for each row.
#[test]
fn a_column_copies_the_text_of_its_own_row_or_a_constant() {
    assert_eq!(
        run("SELECT CASE WHEN t.k <> 3 THEN t.s ELSE 'none' END AS c, t.s FROM t"),
        ["s1 s1", "- -", "none s3", "- -"]
    );
    // Every row has `t.k`, so strict mode reads all of them, and each needs a text of its own
    let query = "SELECT t.k, CAST(t.k AS STRING) AS c, CASE WHEN t.k = 3 THEN 'none' ELSE 'some' END AS d FROM t";
    assert_eq!(
        try_run(query, EvaluationMode::Strict).expect("rows"),
        ["1 1 some", "2 2 some", "3 3 none", "4 4 some"]
    );
    // Row 2 has no `t.s`
    assert!(try_run("SELECT t.s FROM t", EvaluationMode::Strict).is_err());
}

/// With one group and nothing that needs the rows again, each row is aggregated before the next one replaces its text.
#[test]
fn aggregates_without_group_by_keep_no_rows() {
    let keeps_rows = |query: &str| {
        let (compiled, _) = compile(query, EvaluationMode::Permissive);
        compiled.to_string().contains("SorterInsert")
    };
    let query = "SELECT COUNT(*) AS c, COUNT(t.s) AS s, SUM(t.k) AS k, AVG(t.k) AS a, \
                 ANY(t.s = 's1') AS y, EVERY(t.k > 0) AS e FROM t";
    assert!(!keeps_rows(query));
    assert_eq!(run(query), ["4 2 10 2.5 true true"]);
    for query in [
        "SELECT SUM(t.k) AS s, COUNT(DISTINCT t.s) AS d FROM t",
        "SELECT SUM(t.k) AS s, MAX(t.s) AS m FROM t",
        "SELECT SUM(t.k) AS s FROM t GROUP BY t.s",
        "SELECT SUM(t.k) AS s FROM t GROUP BY t.s GROUP AS g",
    ] {
        assert!(keeps_rows(query), "{query}");
    }
    // The largest string is not the last row's, whose text is the only one left
    assert_eq!(run("SELECT SUM(t.k) AS s, MAX(t.s) AS m FROM t"), ["10 s3"]);
}

/// Copies of rows keep their values after the next row, and after the VM is dropped.
#[test]
fn copied_rows_keep_their_values() {
    let mut vm = vm(
        "SELECT t.k, t.s, t.l, t.j FROM t",
        EvaluationMode::Permissive,
    );
    let shape = vm.shape().row_shape().clone();
    let ExecutionResult::Query(mut rows) = vm.execute().expect("execute");
    let mut copies = vec![];
    while let Some(row) = rows.next() {
        let row = row.expect("a row");
        copies.push(row.to_value(&shape).expect("a value"));
        let no_such = RowShape::Register(99, PhysicalType::Dynamic);
        let err = row.to_value(&no_such).expect_err("no such register");
        assert!(
            matches!(err, crate::EngineError::IllegalState(_)),
            "{err:?}"
        );
    }
    drop(rows);
    drop(vm);
    let json = partiql_json::parse(r#"["j"]"#, false).expect("JSON text");
    assert_eq!(
        copies,
        [
            tuple![
                ("k", 1),
                ("s", "s1"),
                ("l", list!["l1"]),
                ("j", Value::from(json))
            ],
            tuple![("k", 2)],
            tuple![("k", 3), ("s", "s3")],
            tuple![("k", 4)],
        ]
        .map(Value::from)
    );
}

/// A row with a value that a copy cannot hold, at any depth, is an error that names it.
#[test]
fn a_row_that_can_not_be_copied_is_an_error() {
    let date = Date::from_ymd(10_000, 1, 1).expect("a date");
    let midnight = Time::from_hms_micro(0, 0, 0, 0, Offset::NONE, 0).expect("a time");
    let timestamp = Timestamp::from_local(date, midnight, Offset::NONE, 0).expect("a timestamp");
    let variant = [ValueRef::Variant(b"a::1", "ion")];
    for (value, expected) in [
        (ValueRef::Date(date), "the row has a date outside the years"),
        (
            ValueRef::Timestamp(timestamp),
            "the row has a timestamp outside the years",
        ),
        (variant[0], "the row has an Ion value"),
        (ValueRef::List(&variant), "the row has an Ion value"),
        (
            ValueRef::Json(&[0xff]),
            "the row has a value of type JSON that cannot be copied",
        ),
    ] {
        let shape = RowShape::Register(0, PhysicalType::Dynamic);
        let err = RegisterReader::new(&[value])
            .to_value(&shape)
            .expect_err(expected);
        assert!(
            matches!(&err, crate::EngineError::TypeError(m) if m.starts_with(expected)),
            "{err:?}"
        );
    }
}

#[test]
fn a_source_can_not_write_past_its_fields() {
    let err = try_run("SELECT t.k, t.past FROM t", EvaluationMode::Permissive)
        .expect_err("a stray write");
    assert!(
        matches!(err, crate::EngineError::SlotOutOfBounds(_)),
        "{err:?}"
    );
}

// Miri needs minutes for these, and the test above reads every kind of value
#[test]
#[cfg_attr(miri, ignore)]
fn an_absent_field_is_missing_where_rows_are_kept() {
    // A sort and a GROUP BY copy the fields, and a nested loop reads the inner side again
    assert_eq!(
        run("SELECT t.k, t.s FROM t ORDER BY t.k DESC"),
        ["4 -", "3 s3", "2 -", "1 s1"]
    );
    assert_eq!(
        run("SELECT COUNT(*) AS c, COUNT(t.s) AS n FROM t GROUP BY t.s ORDER BY c, n"),
        ["1 1", "1 1", "2 0"]
    );
    assert_eq!(
        run("SELECT x.k, y.s FROM t AS x LEFT JOIN t AS y ON y.k = x.k + 1"),
        ["1 -", "2 s3", "3 -", "4 -"]
    );
}

#[test]
#[cfg_attr(miri, ignore)]
fn a_strict_join_finds_a_field_absent_from_any_row() {
    let strict = |query: &str| try_run(query, EvaluationMode::Strict);
    // Only the first rows of `t` have all the fields, so a later row of either side is the first to lack one
    for on in [
        "x.k = y.k",
        "x.s = y.k",
        "x.k = y.s",
        "x.s = y.s",
        "z.s = x.k",
    ] {
        let query = format!("SELECT x.k, y.k FROM t AS x, t AS y, t AS z WHERE {on} AND z.k = 1");
        let (left, right) = on.split_once(" = ").expect("two sides");
        let absent = [left, right].iter().any(|field| field.ends_with(".s"));
        assert_eq!(strict(&query).is_err(), absent, "{query}");
    }
    // A row an outer join makes up has no fields to lack: reading them is no error
    assert_eq!(
        strict("SELECT x.k, y.k AS yk FROM t AS x LEFT JOIN t AS y ON y.k = x.k + 2")
            .expect("rows"),
        ["1 3", "2 4", "3 -", "4 -"]
    );
    assert!(strict("SELECT x.k, y.s FROM t AS x LEFT JOIN t AS y ON y.k = x.k + 1").is_err());
}

/// A filter that lets a row through still finds the fields the query reads after it absent from that row.
#[test]
#[cfg_attr(miri, ignore)]
fn a_strict_filter_does_not_hide_an_absent_field() {
    // Rows 1 and 3 have `s`; only row 1 has `n`
    for (query, expected) in [
        (
            "SELECT t.s FROM t WHERE t.k <> 2 AND t.k <> 4",
            Ok(&["s1", "s3"][..]),
        ),
        (
            "SELECT t.s FROM t WHERE t.k <> 2 AND t.k < 4",
            Ok(&["s1", "s3"][..]),
        ),
        ("SELECT t.s FROM t WHERE t.k = 1", Ok(&["s1"][..])),
        (
            "SELECT t.s FROM t WHERE t.k >= 1",
            Err("path step `.s` found no value"),
        ),
        (
            "SELECT t.s FROM t WHERE t.k = 2",
            Err("path step `.s` found no value"),
        ),
        ("SELECT t.s, t.n FROM t WHERE t.k = 1", Ok(&["s1 7"][..])),
        (
            "SELECT t.s, t.n FROM t WHERE t.k = 3",
            Err("path step `.n` found no value"),
        ),
        (
            "SELECT t.n, t.s FROM t WHERE t.k > 1 AND t.k < 4",
            Err("path step `.n` found no value"),
        ),
        // The absent field is read by a comparison: only a row that an earlier one refuses may lack it
        (
            "SELECT t.k FROM t WHERE t.k = 1 AND t.n = 7",
            Ok(&["1"][..]),
        ),
        (
            "SELECT t.k FROM t WHERE t.k >= 1 AND t.n = 7",
            Err("path step `.n` found no value"),
        ),
        (
            "SELECT t.k FROM t WHERE t.n = 7",
            Err("path step `.n` found no value"),
        ),
    ] {
        match (try_run(query, EvaluationMode::Strict), expected) {
            (Ok(rows), Ok(expected)) => assert_eq!(rows, expected, "{query}"),
            (Err(crate::EngineError::TypeError(m)), Err(expected)) if m.starts_with(expected) => {}
            (rows, expected) => panic!("{query} gives {rows:?}, not {expected:?}"),
        }
    }
}
