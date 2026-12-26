use std::cell::Cell;
use std::sync::Arc;

// The `CAST` cases the legacy evaluator runs too.
#[path = "../../partiql/tests/cast_cases/mod.rs"]
mod cast_cases;
#[path = "../../partiql/tests/overlaps_cases/mod.rs"]
mod overlaps_cases;

mod hash_join;

use partiql_catalog::catalog::{MutableCatalog, PartiqlCatalog, TypeEnvEntry};
use partiql_common::catalog::EntryId;
use partiql_extension_ion::decode::{IonDecoderBuilder, IonDecoderConfig};
use partiql_extension_ion::Encoding;
use partiql_logical_planner::{LogicalPlanner, VarRefResolution};
use partiql_parser::Parser;
use partiql_types::{PartiqlShapeBuilder, StructConstraint, StructType};
use partiql_value::{Bag, BindingsName, List, Tuple, Value};
use partiql_vm::source::{
    field_matches, BufferStability, CatalogScans, DataSource, DataSourceHandle, DataSourceMetadata,
    PhysicalType, RegisterWriter, ScanLayout, ScanSource, ScanSourceType, ValueWriter,
};
use partiql_vm::value::{RegisterReader, RowShape, Shape, ValueType, ValueView, VmGraph};
use partiql_vm::EvaluationMode;
use partiql_vm::{
    CompilationCatalog, CompilationContext, ExecutionCatalog, ExecutionContext, ExecutionResult,
    PartiQLVM, PlanCompiler, QueryIterator,
};

use indexmap::IndexSet;
use rustc_hash::FxHashMap;

// =============================================================================
// Test Infrastructure
// =============================================================================

fn parse_ion(ion_text: &str) -> Value {
    let reader = ion_rs_old::ReaderBuilder::new()
        .build(ion_text)
        .expect("reading Ion text");
    let mut iter = IonDecoderBuilder::new(
        IonDecoderConfig::default().with_mode(Encoding::PartiqlEncodedAsIon),
    )
    .build(reader)
    .expect("building decoder");
    iter.next()
        .expect("expected a value")
        .expect("value decode failed")
}

fn ion_to_rows(ion_text: &str) -> Vec<Value> {
    // No text: an object without a row
    if ion_text.trim().is_empty() {
        return vec![];
    }
    let data = parse_ion(ion_text);
    match data {
        Value::List(l) => l.into_iter().collect(),
        Value::Bag(b) => b.into_iter().collect(),
        other => vec![other],
    }
}

// --- In-memory DataSource ---

enum SlotMapping {
    WholeValue(u16),
    Field {
        name: BindingsName<'static>,
        slot: u16,
    },
}

thread_local! {
    /// How many rows the sources of this thread have given.
    static ROWS_READ: Cell<usize> = const { Cell::new(0) };
}

struct InMemorySource {
    rows: Vec<Value>,
    cursor: usize,
    mappings: Vec<SlotMapping>,
}

impl InMemorySource {
    fn new(rows: Vec<Value>, layout: ScanLayout) -> Self {
        let mappings = layout
            .projections
            .iter()
            .map(|p| match &p.source.source_type {
                ScanSourceType::WholeValue => SlotMapping::WholeValue(p.target_slot),
                ScanSourceType::FieldPath(name) => SlotMapping::Field {
                    name: name.clone(),
                    slot: p.target_slot,
                },
                _ => SlotMapping::WholeValue(p.target_slot),
            })
            .collect();
        InMemorySource {
            rows,
            cursor: 0,
            mappings,
        }
    }
}

impl DataSource for InMemorySource {
    fn open(&mut self) -> partiql_vm::Result<()> {
        self.cursor = 0;
        Ok(())
    }

    fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> partiql_vm::Result<bool> {
        if self.cursor >= self.rows.len() {
            return Ok(false);
        }
        let row = &self.rows[self.cursor];
        self.cursor += 1;
        ROWS_READ.set(ROWS_READ.get() + 1);
        if matches!(row, Value::Null) {
            writer.mark_null_row();
        }

        for mapping in &self.mappings {
            match mapping {
                SlotMapping::WholeValue(slot) => {
                    write_value_to_slot(writer, *slot, row)?;
                }
                SlotMapping::Field { name, slot } => {
                    let field_value = match row {
                        Value::Tuple(t) => t
                            .pairs()
                            .find(|(k, _)| field_matches(name, k))
                            .map(|(_, v)| v.clone())
                            .unwrap_or(Value::Missing),
                        _ => Value::Missing,
                    };
                    write_value_to_slot(writer, *slot, &field_value)?;
                }
            }
        }
        Ok(true)
    }

    fn close(&mut self) -> partiql_vm::Result<()> {
        Ok(())
    }
}

fn write_value_to_slot(
    writer: &mut RegisterWriter<'_, '_>,
    slot: u16,
    value: &Value,
) -> partiql_vm::Result<()> {
    match value {
        Value::Null => writer.write_null(slot),
        Value::Missing => writer.write_missing(slot),
        Value::Boolean(b) => writer.write_bool(slot, *b),
        Value::Integer(i) => writer.write_i64(slot, *i),
        Value::Real(f) => writer.write_f64(slot, f.into_inner()),
        Value::Decimal(d) => writer.write_decimal(slot, **d),
        Value::String(s) => {
            let leaked: &'static str = Box::leak(s.clone().into_boxed_str());
            writer.write_str(slot, leaked)
        }
        Value::Tuple(t) => {
            let mut vw = writer.value_writer(slot)?;
            vw.step_in_tuple()?;
            for (key, val) in t.pairs() {
                let leaked: &'static str = Box::leak(key.to_string().into_boxed_str());
                vw.put_field_name(leaked)?;
                write_nested_value(&mut vw, val)?;
            }
            vw.step_out()?;
            vw.finish()
        }
        Value::List(l) => {
            let mut vw = writer.value_writer(slot)?;
            vw.step_in_list()?;
            for val in l.iter() {
                write_nested_value(&mut vw, val)?;
            }
            vw.step_out()?;
            vw.finish()
        }
        Value::Bag(b) => {
            let mut vw = writer.value_writer(slot)?;
            vw.step_in_bag()?;
            for val in b.iter() {
                write_nested_value(&mut vw, val)?;
            }
            vw.step_out()?;
            vw.finish()
        }
        Value::DateTime(dt) => match vm_date(dt) {
            Some(d) => writer.write_date(slot, d),
            None => writer.write_null(slot),
        },
        Value::Interval(i) => writer.write_interval(slot, **i),
        Value::Graph(g) => writer.write_graph(slot, vm_graph(g)?),
        _ => writer.write_null(slot),
    }
}

/// A `$graph::` value as the VM holds it.
fn vm_graph(graph: &partiql_value::Graph) -> partiql_vm::Result<Arc<VmGraph>> {
    match graph {
        partiql_value::Graph::Simple(g) => VmGraph::try_from_simple(g),
        _ => Err(partiql_vm::EngineError::NotImplemented),
    }
}

/// A `DATE` (`$date::...` in a table's Ion) as the VM holds it; other datetimes are not loaded.
fn vm_date(dt: &partiql_value::DateTime) -> Option<partiql_vm::value::Date> {
    match dt {
        partiql_value::DateTime::Date(d) => {
            partiql_vm::value::Date::from_ymd(d.year(), u8::from(d.month()), d.day())
        }
        _ => None,
    }
}

fn write_nested_value(vw: &mut ValueWriter<'_, '_>, value: &Value) -> partiql_vm::Result<()> {
    match value {
        Value::Null | Value::Missing => vw.put_null(),
        Value::Boolean(b) => vw.put_bool(*b),
        Value::Integer(i) => vw.put_i64(*i),
        Value::Real(f) => vw.put_f64(f.into_inner()),
        Value::Decimal(d) => vw.put_decimal(**d),
        Value::String(s) => {
            let leaked: &'static str = Box::leak(s.clone().into_boxed_str());
            vw.put_str(leaked)
        }
        Value::Tuple(t) => {
            vw.step_in_tuple()?;
            for (key, val) in t.pairs() {
                let leaked: &'static str = Box::leak(key.to_string().into_boxed_str());
                vw.put_field_name(leaked)?;
                write_nested_value(vw, val)?;
            }
            vw.step_out()
        }
        Value::List(l) => {
            vw.step_in_list()?;
            for val in l.iter() {
                write_nested_value(vw, val)?;
            }
            vw.step_out()
        }
        Value::Bag(b) => {
            vw.step_in_bag()?;
            for val in b.iter() {
                write_nested_value(vw, val)?;
            }
            vw.step_out()
        }
        Value::DateTime(dt) => match vm_date(dt) {
            Some(d) => vw.put_date(d),
            None => vw.put_null(),
        },
        Value::Interval(i) => vw.put_interval(**i),
        Value::Graph(g) => vw.put_graph(vm_graph(g)?),
        _ => vw.put_null(),
    }
}

// --- Catalogs ---

/// A table (its Ion text a list or bag) or a single value (with no row when it has no text).
struct SchemalessMetadata {
    collection: bool,
    /// The table is a list.
    ordered: bool,
}

impl DataSourceMetadata for SchemalessMetadata {
    fn buffer_stability(&self) -> BufferStability {
        BufferStability::UntilNext
    }

    fn resolve(&self, field: &BindingsName<'_>) -> Option<ScanSource> {
        Some(ScanSource::field(field, PhysicalType::Dynamic))
    }

    fn is_collection(&self) -> bool {
        self.collection
    }

    fn is_ordered(&self) -> bool {
        self.ordered
    }
}

struct TestCompilationCatalog {
    /// Each object's entry, whether it is a collection, and whether it is a list.
    tables: FxHashMap<String, (EntryId, bool, bool)>,
}

impl CompilationCatalog for TestCompilationCatalog {
    fn get_table(&self, path: &[BindingsName<'_>]) -> Option<DataSourceHandle> {
        if path.len() != 1 {
            return None;
        }
        let name = match &path[0] {
            BindingsName::CaseSensitive(s) => s.as_ref(),
            BindingsName::CaseInsensitive(s) => s.as_ref(),
            _ => return None,
        };
        self.tables
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, &(entry_id, collection, ordered))| {
                let metadata = SchemalessMetadata {
                    collection,
                    ordered,
                };
                DataSourceHandle::new(entry_id, Arc::new(metadata))
            })
    }
}

/// Stores Ion text (Send+Sync safe) and parses to Value on create().
struct TestExecutionCatalog {
    table_ion: FxHashMap<EntryId, String>,
    scan_mappings: FxHashMap<partiql_vm::source::ScanId, (EntryId, ScanLayout)>,
}

impl ExecutionCatalog for TestExecutionCatalog {
    fn prepare(&mut self, scans: &CatalogScans) {
        self.scan_mappings.clear();
        for (scan_id, entry_id, layout) in scans.iter() {
            self.scan_mappings
                .insert(scan_id, (entry_id, layout.clone()));
        }
    }

    fn create(
        &self,
        scan_id: partiql_vm::source::ScanId,
    ) -> partiql_vm::Result<Box<dyn DataSource>> {
        let (entry_id, layout) = self.scan_mappings.get(&scan_id).ok_or_else(|| {
            partiql_vm::EngineError::IllegalState(format!("ScanId {:?} not prepared", scan_id))
        })?;
        let ion_text = self.table_ion.get(entry_id).ok_or_else(|| {
            partiql_vm::EngineError::IllegalState(format!("EntryId {:?} not found", entry_id))
        })?;
        let rows = ion_to_rows(ion_text);
        Ok(Box::new(InMemorySource::new(rows, layout.clone())))
    }
}

// --- Result extraction ---

fn has_variant(value: &Value) -> bool {
    match value {
        Value::Variant(_) => true,
        Value::Tuple(tuple) => tuple.values().any(has_variant),
        Value::List(list) => list.iter().any(has_variant),
        Value::Bag(bag) => bag.iter().any(has_variant),
        _ => false,
    }
}

fn row_to_value(row: &RegisterReader<'_>, shape: &Shape) -> Value {
    match shape.row_shape() {
        RowShape::Struct(fields) => {
            let mut tuple = Tuple::new();
            for (name, value) in row.attributes(fields) {
                let reg_idx = match value {
                    RowShape::Register(idx, _) => *idx,
                    _ => continue,
                };
                if let Some(mut view) = row.get_value_view(reg_idx) {
                    tuple.insert(name, view_to_value(&mut view));
                }
            }
            Value::Tuple(Box::new(tuple))
        }
        RowShape::Register(idx, _) => {
            if let Some(mut view) = row.get_value_view(*idx) {
                view_to_value(&mut view)
            } else {
                Value::Missing
            }
        }
    }
}

/// A VM datetime as `partiql_value` has it, if it can: the `time` crate it is built on holds
/// the years -9999 to 9999.
fn date_to_value(date: partiql_vm::value::Date) -> Option<partiql_value::DateTime> {
    let (year, month, day) = date.ymd();
    let month = std::num::NonZeroU8::new(month)?;
    (-9999..=9999)
        .contains(&year)
        .then(|| partiql_value::DateTime::from_ymd(year, month, day))
}

fn time_to_value(time: partiql_vm::value::Time) -> partiql_value::DateTime {
    let (hour, minute, second, micros) = time.hms_micro();
    let (tz_hours, tz_minutes) = match time.offset().get() {
        Some(m) => (Some((m / 60) as i8), Some((m % 60) as i8)),
        None => (None, None),
    };
    partiql_value::DateTime::from_hms_nano_tz(
        hour,
        minute,
        second,
        micros * 1_000,
        tz_hours,
        tz_minutes,
    )
}

fn timestamp_to_value(ts: partiql_vm::value::Timestamp) -> Option<partiql_value::DateTime> {
    let (date, time) = ts.local();
    let (year, month, day) = date.ymd();
    let (hour, minute, second, micros) = time.hms_micro();
    let month = std::num::NonZeroU8::new(month)?;
    (-9999..=9999).contains(&year).then(|| {
        partiql_value::DateTime::from_ymdhms_nano_offset_minutes(
            year,
            month,
            day,
            hour,
            minute,
            second,
            micros * 1_000,
            ts.offset().get().map(i32::from),
        )
    })
}

fn view_to_value(view: &mut ValueView<'_>) -> Value {
    match view.get_type() {
        ValueType::Missing => Value::Missing,
        ValueType::Null => Value::Null,
        ValueType::Bool => Value::Boolean(view.get_bool().unwrap()),
        ValueType::Integer => Value::Integer(view.get_i64().unwrap()),
        ValueType::Float => Value::Real(ordered_float::OrderedFloat(view.get_f64().unwrap())),
        ValueType::Decimal => Value::Decimal(Box::new(view.get_decimal().unwrap())),
        ValueType::String => Value::String(Box::new(view.get_str().unwrap().to_string())),
        ValueType::Bytes => Value::Null,
        ValueType::Tuple => {
            let mut tuple = Tuple::new();
            if view.step_in().is_ok() {
                loop {
                    let key = view.get_field_name().unwrap_or("?").to_string();
                    let val = view_to_value(view);
                    tuple.insert(&key, val);
                    if !view.advance().unwrap_or(false) {
                        break;
                    }
                }
                let _ = view.step_out();
            }
            Value::Tuple(Box::new(tuple))
        }
        ValueType::List => {
            let mut items: Vec<Value> = Vec::new();
            if view.step_in().is_ok() {
                loop {
                    items.push(view_to_value(view));
                    if !view.advance().unwrap_or(false) {
                        break;
                    }
                }
                let _ = view.step_out();
            }
            Value::List(Box::new(List::from(items)))
        }
        ValueType::Bag => {
            let mut items: Vec<Value> = Vec::new();
            if view.step_in().is_ok() {
                loop {
                    items.push(view_to_value(view));
                    if !view.advance().unwrap_or(false) {
                        break;
                    }
                }
                let _ = view.step_out();
            }
            Value::Bag(Box::new(Bag::from(items)))
        }
        ValueType::Date => Value::DateTime(Box::new(
            date_to_value(view.get_date().unwrap()).expect("a date partiql-value holds"),
        )),
        ValueType::Time => Value::DateTime(Box::new(time_to_value(view.get_time().unwrap()))),
        ValueType::Timestamp => Value::DateTime(Box::new(
            timestamp_to_value(view.get_timestamp().unwrap())
                .expect("a timestamp partiql-value holds"),
        )),
        ValueType::Interval => Value::from(view.get_interval().unwrap()),
        ValueType::Variant => {
            use partiql_extension_ion::boxed_ion::BoxedIonType;
            use partiql_value::boxed_variant::DynBoxedVariantTypeFactory;
            let (bytes, _type_name) = view.get_variant().unwrap();
            let type_tag = BoxedIonType::default().to_dyn_type_tag();
            let variant =
                partiql_value::Variant::new(bytes.to_vec(), type_tag).expect("variant decode");
            Value::from(variant)
        }
        ValueType::Graph => {
            let graph = view.get_graph().unwrap();
            let graph = graph.as_value().expect("a graph value").to_simple();
            let graph = graph.expect("a graph partiql-value holds");
            Value::from(partiql_value::Graph::Simple(std::rc::Rc::new(graph)))
        }
        other => panic!("a value of type {other:?}"),
    }
}

// --- Main test harness ---

fn eval_vm(query: &str, tables: &[(&str, &str)]) -> Value {
    eval_vm_runs(query, tables, &[None]).pop().expect("one run")
}

/// Execute `query` once per entry of `runs` on the same VM, each run reading at most that
/// many rows (all when `None`).
fn eval_vm_runs(query: &str, tables: &[(&str, &str)], runs: &[Option<usize>]) -> Vec<Value> {
    eval_vm_mode(query, tables, runs, EvaluationMode::Permissive)
}

fn eval_vm_mode(
    query: &str,
    tables: &[(&str, &str)],
    runs: &[Option<usize>],
    mode: EvaluationMode,
) -> Vec<Value> {
    try_eval_vm_mode(query, tables, runs, mode)
        .into_iter()
        .map(|run| run.expect("row evaluation failed"))
        .collect()
}

/// As `eval_vm_mode`, with each run's first row error in place of its result.
fn try_eval_vm_mode(
    query: &str,
    tables: &[(&str, &str)],
    runs: &[Option<usize>],
    mode: EvaluationMode,
) -> Vec<Result<Value, partiql_vm::EngineError>> {
    let (mut vm, _) = start_vm(query, tables, mode, ExecutionContext::new());
    let shape = vm.shape().clone();

    let mut values = vec![];
    for take in runs {
        let (results, error) = read_rows(query, &mut vm, take.unwrap_or(usize::MAX));
        values.push(match error {
            Some(e) => Err(e),
            None => Ok(match &shape {
                Shape::Bag(_) => Value::Bag(Box::new(Bag::from(results))),
                Shape::List(_) => Value::List(Box::new(List::from(results))),
                Shape::Single(_) => results.into_iter().next().unwrap_or(Value::Missing),
            }),
        });
    }
    values
}

/// A VM for `query` over `tables`, and the text of its plan.
fn start_vm(
    query: &str,
    tables: &[(&str, &str)],
    mode: EvaluationMode,
    mut exec_context: ExecutionContext,
) -> (PartiQLVM, String) {
    // PartiqlCatalog for name resolution during lowering
    let mut catalog = PartiqlCatalog::default();
    for (name, _) in tables.iter() {
        let mut bld = PartiqlShapeBuilder::default();
        let data_type = bld.new_struct(StructType::new(IndexSet::from([StructConstraint::Open(
            true,
        )])));
        let entry = TypeEnvEntry::new(name, &[], data_type);
        catalog.add_type_entry(entry).expect("add type entry");
    }
    let shared_catalog = catalog.to_shared_catalog();

    // Compilation + execution catalogs
    let mut comp_tables = FxHashMap::default();
    let mut exec_ion = FxHashMap::default();

    for (idx, (name, ion_text)) in tables.iter().enumerate() {
        let entry_id = EntryId::from(idx as u64);
        let value = (!ion_text.trim().is_empty()).then(|| parse_ion(ion_text));
        let collection = matches!(value, Some(Value::List(_) | Value::Bag(_)));
        let ordered = matches!(value, Some(Value::List(_)));
        comp_tables.insert(name.to_string(), (entry_id, collection, ordered));
        exec_ion.insert(entry_id, ion_text.to_string());
    }

    let comp_catalog = Arc::new(TestCompilationCatalog {
        tables: comp_tables,
    });

    // Parse + Lower
    let parsed = Parser::default().parse(query).expect("parse failed");
    let planner = LogicalPlanner::with_var_resolution(&shared_catalog, VarRefResolution::Static);
    let logical = planner.lower(&parsed).expect("lower failed");

    // Compile
    let mut context = CompilationContext::new();
    let catalog_id = context.add_catalog("default", comp_catalog);
    let mut compiler = PlanCompiler::new(&context, mode);
    let compiled = compiler.compile(&logical).expect("compile failed");

    // Prepare execution catalog
    let catalog_scans = compiled.scans_for_catalog(catalog_id);
    let mut exec_catalog = TestExecutionCatalog {
        table_ion: exec_ion,
        scan_mappings: FxHashMap::default(),
    };
    exec_catalog.prepare(&catalog_scans);

    // Execute
    exec_context.add_catalog(catalog_id, Box::new(exec_catalog));

    let plan = compiled.to_string();
    let vm = PartiQLVM::new(compiled, &exec_context).expect("VM creation failed");
    (vm, plan)
}

/// Run `vm`, whose query is `query`, and read at most `take` rows, up to its first error.
fn read_rows(
    query: &str,
    vm: &mut PartiQLVM,
    take: usize,
) -> (Vec<Value>, Option<partiql_vm::EngineError>) {
    let shape = vm.shape().clone();
    let ExecutionResult::Query(mut iter) = vm.execute().expect("execute failed");

    let mut results: Vec<Value> = Vec::new();
    for _ in 0..take {
        let Some(row_result) = iter.next() else { break };
        match row_result {
            Ok(row) => {
                let value = row_to_value(&row, &shape);
                // A copy of the row is the same value, but an Ion variant can't be copied
                match row.to_value(shape.row_shape()) {
                    Ok(copy) => {
                        assert_eq!(copy, value, "a copy of a row of `{query}`");
                        // Equal numbers may differ in type or scale
                        let (copy, value) = (format!("{copy:?}"), format!("{value:?}"));
                        assert_eq!(copy, value, "a copy of a row of `{query}`");
                    }
                    Err(e) => {
                        assert!(e.to_string().contains("has an Ion value"), "{e}");
                        assert!(has_variant(&value), "no Ion variant in {value:?}: {e}");
                    }
                }
                results.push(value);
            }
            Err(e) => return (results, Some(e)),
        }
    }
    (results, None)
}

#[track_caller]
fn assert_vm_eval(query: &str, tables: &[(&str, &str)], expected_ion: &str) {
    let actual = eval_vm(query, tables);
    let expected = parse_ion(expected_ion);
    assert_eq!(
        expected, actual,
        "\n\nQuery: {query}\nExpected: {expected:?}\nActual:   {actual:?}\n"
    );
}

// =============================================================================
// Tests
// =============================================================================

#[test]
fn select_value_simple() {
    assert_vm_eval(
        "SELECT VALUE d.a FROM data AS d",
        &[("data", "[{a: 1}, {a: 2}, {a: 3}]")],
        "$bag::[1, 2, 3]",
    );
}

#[test]
fn select_value_arithmetic() {
    assert_vm_eval(
        "SELECT VALUE d.a + 1 FROM data AS d",
        &[("data", "[{a: 10}, {a: 20}]")],
        "$bag::[11, 21]",
    );
}

#[test]
fn select_value_with_filter() {
    assert_vm_eval(
        "SELECT VALUE d.a FROM data AS d WHERE d.a > 1",
        &[("data", "[{a: 1}, {a: 2}, {a: 3}]")],
        "$bag::[2, 3]",
    );
}

#[test]
fn select_value_nested_tuple() {
    assert_vm_eval(
        "SELECT VALUE {'x': d.a, 'y': d.b} FROM data AS d",
        &[("data", "[{a: 1, b: 10}, {a: 2, b: 20}]")],
        "$bag::[{x: 1, y: 10}, {x: 2, y: 20}]",
    );
}

#[test]
fn select_value_nested_list() {
    assert_vm_eval(
        "SELECT VALUE [d.a, d.b] FROM data AS d",
        &[("data", "[{a: 1, b: 2}]")],
        "$bag::[[1, 2]]",
    );
}

#[test]
fn select_value_mul() {
    assert_vm_eval(
        "SELECT VALUE d.a * d.b FROM data AS d",
        &[("data", "[{a: 3, b: 7}, {a: 2, b: 5}]")],
        "$bag::[21, 10]",
    );
}

#[test]
fn select_star() {
    assert_vm_eval(
        "SELECT * FROM data AS d",
        &[("data", "[{a: 1, b: 2}, {a: 3, b: 4}]")],
        "$bag::[{a: 1, b: 2}, {a: 3, b: 4}]",
    );
}

#[test]
fn select_named_columns() {
    assert_vm_eval(
        "SELECT d.a AS x, d.b AS y FROM data AS d",
        &[("data", "[{a: 1, b: 2}, {a: 3, b: 4}]")],
        "$bag::[{x: 1, y: 2}, {x: 3, y: 4}]",
    );
}

// `SchemalessMetadata` resolves every field, so these exercise scan pushdown:
// a binding used both as a whole and through a field must still load whole rows.

#[test]
fn select_star_with_where_keeps_all_fields() {
    assert_vm_eval(
        "SELECT * FROM data AS d WHERE d.a > 1",
        &[("data", "[{a: 1, b: 2}, {a: 3, b: 4, c: 5}]")],
        "$bag::[{a: 3, b: 4, c: 5}]",
    );
}

#[test]
fn whole_row_and_field_in_projection() {
    assert_vm_eval(
        "SELECT VALUE {'row': d, 'a': d.a} FROM data AS d",
        &[("data", "[{a: 1, b: 2}, {a: 3, b: 4}]")],
        "$bag::[{row: {a: 1, b: 2}, a: 1}, {row: {a: 3, b: 4}, a: 3}]",
    );
}

// Path steps after a pushed-down field navigate within that field.

#[test]
fn nested_path_after_pushdown() {
    assert_vm_eval(
        "SELECT VALUE d.a.b FROM data AS d",
        &[("data", "[{a: {b: 1, c: 2}}, {a: {b: 3, c: 4}}]")],
        "$bag::[1, 3]",
    );
}

#[test]
fn deep_nested_path_after_pushdown() {
    assert_vm_eval(
        "SELECT d.a.b.c AS x FROM data AS d WHERE d.a.b.c > 1",
        &[("data", "[{a: {b: {c: 1}}}, {a: {b: {c: 2, d: 0}}}]")],
        "$bag::[{x: 2}]",
    );
}

/// `k.k` reads field `k` of the GROUP BY key `k`, not the key itself.
#[test]
fn path_into_group_key_named_like_its_field() {
    assert_vm_eval(
        "SELECT k.k AS kk FROM data AS d GROUP BY d.k AS k",
        &[("data", "[{k: {k: 1}}]")],
        "$bag::[{kk: 1}]",
    );
}

/// Without GROUP BY the input is one group even when empty.
#[test]
fn aggregate_over_empty_input_is_one_row() {
    assert_vm_eval(
        "SELECT COUNT(*) AS c, SUM(d.a) AS s FROM data AS d",
        &[("data", "[]")],
        "$bag::[{c: 0, s: null}]",
    );
    assert_vm_eval(
        "SELECT COUNT(*) AS c FROM data AS d WHERE d.a > 1",
        &[("data", "[{a: 1}]")],
        "$bag::[{c: 0}]",
    );
}

#[test]
fn group_by_over_empty_input_has_no_groups() {
    assert_vm_eval(
        "SELECT k, COUNT(*) AS c FROM data AS d GROUP BY d.k AS k",
        &[("data", "[]")],
        "$bag::[]",
    );
}

/// NULL and MISSING group keys are one group, keyed NULL.
#[test]
fn group_by_missing_key_is_null() {
    assert_vm_eval(
        "SELECT k, COUNT(*) AS c FROM data AS d GROUP BY d.k AS k",
        &[("data", "[{k: null}, {x: 1}, {k: 2}]")],
        "$bag::[{k: null, c: 2}, {k: 2, c: 1}]",
    );
}

/// ORDER BY compares numbers by value across types, NaN first.
#[test]
fn order_by_numbers() {
    assert_vm_eval(
        "SELECT VALUE d.v FROM data AS d ORDER BY d.v",
        &[(
            "data",
            "[{v: 2.5e0}, {v: 1}, {v: nan}, {v: 3.0}, {v: -inf}, {v: +inf}, {v: 2}]",
        )],
        "[nan, -inf, 1, 2, 2.5e0, 3.0, +inf]",
    );
    assert_vm_eval(
        "SELECT VALUE d.v FROM data AS d ORDER BY d.v DESC",
        &[("data", "[{v: 1.5}, {v: 2e0}, {v: 1}]")],
        "[2e0, 1.5, 1]",
    );
}

/// NULLs nested in a collection sort with the outer ones: last for ASC, first for DESC.
#[test]
fn order_by_nested_nulls() {
    assert_vm_eval(
        "SELECT VALUE d.v FROM data AS d ORDER BY d.v",
        &[("data", "[{v: [1, null]}, {v: [1, 2]}]")],
        "[[1, 2], [1, null]]",
    );
    assert_vm_eval(
        "SELECT VALUE d.v FROM data AS d ORDER BY d.v DESC",
        &[("data", "[{v: [1, 2]}, {v: [1, null]}]")],
        "[[1, null], [1, 2]]",
    );
    assert_vm_eval(
        "SELECT VALUE d.v FROM data AS d ORDER BY d.v",
        &[("data", "[{v: {b: 1}}, {v: {a: 2}}, {v: {a: 1, b: 0}}]")],
        "[{a: 1, b: 0}, {a: 2}, {b: 1}]",
    );
}

/// With a LIMIT, the sorter of an ORDER BY is told how many rows are read.
#[test]
fn a_limit_reaches_the_sorter() {
    let query = "SELECT VALUE d.v FROM data AS d ORDER BY d.v";
    for (rest, limited) in [
        ("", false),
        (" OFFSET 1", false),
        (" LIMIT 2", true),
        (" LIMIT 2 OFFSET 1", true),
    ] {
        let (_, plan) = start_vm(
            &format!("{query}{rest}"),
            &[("data", "[{v: 1}]")],
            EvaluationMode::Permissive,
            ExecutionContext::new(),
        );
        let resets: Vec<_> = plan
            .lines()
            .filter(|line| line.contains("SorterReset"))
            .collect();
        assert_eq!(resets.len(), 1, "{plan}");
        assert_eq!(
            resets[0].contains("top: Some"),
            limited,
            "{rest}: {}",
            resets[0]
        );
    }
}

/// Ints and floats compare exactly: near 2^53, `as f64` would make the order intransitive
/// and `sort_by` panic.
#[test]
fn order_by_int_float_near_2_pow_53() {
    assert_vm_eval(
        "SELECT VALUE d.v FROM data AS d ORDER BY d.v",
        &[("data", "[{v: 9007199254740992e0}, {v: 9007199254740993}, {v: 9007199254740992e0}, {v: 9007199254740992e0}, {v: 9007199254740992e0}, {v: 9007199254740992e0}, {v: 9007199254740993}, {v: 9007199254740992}, {v: 9007199254740992}, {v: 9007199254740992}, {v: 9007199254740992e0}, {v: 9007199254740993}, {v: 9007199254740993}, {v: 9007199254740992}, {v: 9007199254740992e0}, {v: 9007199254740993}, {v: 9007199254740992e0}, {v: 9007199254740992}, {v: 9007199254740992}, {v: 9007199254740992}, {v: 9007199254740992e0}, {v: 9007199254740992e0}, {v: 9007199254740992}, {v: 9007199254740993}, {v: 9007199254740992}, {v: 9007199254740993}, {v: 9007199254740993}, {v: 9007199254740993}, {v: 9007199254740992e0}, {v: 9007199254740993}, {v: 9007199254740992}, {v: 9007199254740992}, {v: 9007199254740993}]")],
        "[9007199254740992e0, 9007199254740992e0, 9007199254740992e0, 9007199254740992e0, 9007199254740992e0, 9007199254740992, 9007199254740992, 9007199254740992, 9007199254740992e0, 9007199254740992, 9007199254740992e0, 9007199254740992e0, 9007199254740992, 9007199254740992, 9007199254740992, 9007199254740992e0, 9007199254740992e0, 9007199254740992, 9007199254740992, 9007199254740992e0, 9007199254740992, 9007199254740992, 9007199254740993, 9007199254740993, 9007199254740993, 9007199254740993, 9007199254740993, 9007199254740993, 9007199254740993, 9007199254740993, 9007199254740993, 9007199254740993, 9007199254740993]",
    );
}

/// Each run of a VM starts its sorters empty, even after a run that stopped early.
#[test]
fn rerun_starts_sorters_empty() {
    let query = "SELECT k, COUNT(*) AS c FROM data AS d GROUP BY d.k AS k ORDER BY k";
    let data = [("data", "[{k: \"b\"}, {k: \"a\"}, {k: \"b\"}]")];
    let expected = parse_ion("[{k: \"a\", c: 1}, {k: \"b\", c: 2}]");
    let runs = eval_vm_runs(query, &data, &[Some(1), None, None]);
    assert_eq!(runs[1..], [expected.clone(), expected]);
}

/// An uncorrelated subquery runs once per run of the VM, including after a run that stopped
/// early: each run evaluates it again rather than reading the previous run's freed rows.
#[test]
fn uncorrelated_subquery_reruns() {
    let query = "SELECT VALUE d.a || '!' FROM data AS d \
                 WHERE d.a IN (SELECT VALUE k.a || '' FROM keys AS k)";
    let data = [
        ("data", "[{a: \"x\"}, {a: \"y\"}, {a: \"z\"}]"),
        ("keys", "[{a: \"z\"}, {a: \"x\"}]"),
    ];
    let expected = parse_ion("$bag::[\"x!\", \"z!\"]");
    let runs = eval_vm_runs(query, &data, &[Some(1), None, None]);
    assert_eq!(runs[1..], [expected.clone(), expected]);
}

/// A correlated subquery runs for each row, reading the row's bindings.
#[test]
fn correlated_subquery() {
    assert_vm_eval(
        "SELECT d.a AS a, (SELECT VALUE k.b FROM keys AS k WHERE k.a = d.a) AS bs FROM data AS d",
        &[
            ("data", "[{a: 1}, {a: 2}]"),
            (
                "keys",
                "[{a: 1, b: \"p\"}, {a: 2, b: \"q\"}, {a: 1, b: \"r\"}]",
            ),
        ],
        "$bag::[{a: 1, bs: $bag::[\"p\", \"r\"]}, {a: 2, bs: $bag::[\"q\"]}]",
    );
}

/// Strict `SELECT *` of an Ion struct literal is the struct's fields, not the literal. A
/// value that is not a tuple becomes `{'_1': v}`, in strict mode too, as in the legacy
/// evaluator.
#[test]
fn strict_select_star() {
    let strict = |query| eval_vm_mode(query, &[], &[None], EvaluationMode::Strict);
    assert_eq!(
        strict("SELECT * FROM << `{a: \"hello\", b: 1}` >> x"),
        [parse_ion("$bag::[{a: \"hello\", b: 1}]")]
    );
    assert_eq!(
        strict("SELECT * FROM [TRUE, `1`] x"),
        [parse_ion("$bag::[{'_1': true}, {'_1': 1}]")]
    );
}

/// In strict mode, a key step that finds no value is an error. On NULL it finds NULL. That holds
/// for a field of a scanned row too, which permissive mode loads
/// without the row. An unquoted name matches any case, and a quoted one only its own.
#[test]
fn strict_key_steps() {
    let tables = [
        ("t", "[{a: 1, Name: \"x\", s: {b: 2}}, {a: null}]"),
        ("n", "[null, {a: 1}]"),
        ("v", "[{a: 1}, 5]"),
    ];
    let run = |query: &str, mode| {
        try_eval_vm_mode(query, &tables, &[None], mode)
            .pop()
            .expect("one run")
            .map_err(|e| e.to_string())
    };
    let modes = [EvaluationMode::Permissive, EvaluationMode::Strict];
    for (query, want) in [
        ("SELECT VALUE t.a FROM t", "$bag::[1, null]"),
        ("SELECT VALUE t.NAME FROM t WHERE t.a = 1", "$bag::[\"x\"]"),
        (
            "SELECT VALUE t.\"Name\" FROM t WHERE t.a = 1",
            "$bag::[\"x\"]",
        ),
        ("SELECT VALUE t.s.b FROM t WHERE t.a = 1", "$bag::[2]"),
        // A step on NULL is NULL, also when the row itself is NULL
        (
            "SELECT VALUE t.a.b FROM t WHERE t.a IS NULL",
            "$bag::[null]",
        ),
        ("SELECT VALUE r.a FROM [NULL] AS r", "$bag::[null]"),
        ("SELECT VALUE n.a FROM n", "$bag::[null, 1]"),
        ("SELECT VALUE n.a IS MISSING FROM n", "$bag::[false, false]"),
        // So is one on the NULL that pads an outer join's row
        (
            "SELECT VALUE r.a FROM <<1>> AS x LEFT JOIN t AS r ON x = 2",
            "$bag::[null]",
        ),
        (
            "SELECT VALUE r.nope FROM <<1>> AS x LEFT JOIN t AS r ON x = 2",
            "$bag::[null]",
        ),
    ] {
        for mode in modes {
            assert_eq!(run(query, mode), Ok(parse_ion(want)), "{query} ({mode:?})");
        }
    }
    for (query, want) in [
        ("SELECT VALUE t.s IS MISSING FROM t", "$bag::[false, true]"),
        ("SELECT VALUE t.s.b FROM t", "$bag::[2, $missing::null]"),
        (
            "SELECT VALUE t.a.b FROM t WHERE t.a = 1",
            "$bag::[$missing::null]",
        ),
        ("SELECT t.nope FROM t WHERE t.a = 1", "$bag::[{}]"),
        ("SELECT VALUE COUNT(t.s) FROM t", "$bag::[1]"),
        ("SELECT VALUE v.a FROM v", "$bag::[1, $missing::null]"),
        // The field is read where the row is no longer the scan's current one: after a sort, on the
        // inner side of a join, in a correlated subquery, and by a function
        (
            "SELECT VALUE t.s IS MISSING FROM t ORDER BY t.a NULLS LAST",
            "[false, true]",
        ),
        (
            "SELECT VALUE t.s IS MISSING FROM <<0>> AS x, t",
            "$bag::[false, true]",
        ),
        (
            "SELECT VALUE (SELECT VALUE t.s IS MISSING FROM <<0>> AS x) FROM t",
            "$bag::[$bag::[false], $bag::[true]]",
        ),
        (
            "SELECT VALUE UPPER(t.Name) FROM t",
            "$bag::[\"X\", $missing::null]",
        ),
        (
            "SELECT VALUE 'abc'.b IS MISSING FROM <<0>> AS x",
            "$bag::[true]",
        ),
        (
            "SELECT VALUE MISSING.b IS MISSING FROM <<0>> AS x",
            "$bag::[true]",
        ),
    ] {
        let [permissive, strict] = modes.map(|mode| run(query, mode));
        assert_eq!(permissive, Ok(parse_ion(want)), "{query}");
        let error = strict.expect_err(query);
        assert!(error.contains("found no value"), "{query}: {error}");
    }
}

/// Arithmetic on a value that is not a number is MISSING, or an error in strict mode. On a datetime
/// or an INTERVAL it is an error in both modes, as the VM has no such arithmetic.
#[test]
fn arithmetic_on_a_value_that_is_not_a_number() {
    let run = |expr: &str, mode| {
        let query = format!("SELECT VALUE {expr} FROM <<0>> AS z");
        try_eval_vm_mode(&query, &[], &[None], mode)
            .pop()
            .expect("one run")
            .map_err(|e| e.to_string())
    };
    let modes = [EvaluationMode::Permissive, EvaluationMode::Strict];
    for operand in ["'a'", "true", "[1]", "{'a': 1}", "JSON('1')", "`\"a\"`"] {
        for expr in [
            format!("{operand} + 1"),
            format!("1 - {operand}"),
            format!("{operand} * 2.5"),
            format!("{operand} / 2e0"),
            format!("{operand} % 2"),
            format!("{operand} ^ 2"),
            format!("2 ^ {operand}"),
            format!("+({operand})"),
            format!("-({operand})"),
            format!("NULL + {operand}"),
            format!("{operand} * MISSING"),
            format!("NULL ^ {operand}"),
        ] {
            let [permissive, strict] = modes.map(|mode| run(&expr, mode));
            assert_eq!(
                permissive,
                Ok(parse_ion("$bag::[$missing::null]")),
                "{expr}"
            );
            let error = strict.expect_err(&expr);
            assert!(
                error.contains("arithmetic takes numbers"),
                "{expr}: {error}"
            );
        }
    }
    for mode in modes {
        for (expr, want) in [
            ("NULL + 1", "null"),
            ("NULL - MISSING", "$missing::null"),
            ("DATE '2024-01-02' + NULL", "null"),
            ("NULL ^ 2", "null"),
            ("+NULL", "null"),
            ("+1.50", "1.50"),
            ("+`5`", "5"),
        ] {
            let want = parse_ion(&format!("$bag::[{want}]"));
            assert_eq!(run(expr, mode), Ok(want), "{expr} ({mode:?})");
        }
        for expr in [
            "DATE '2024-01-02' + INTERVAL '1' DAY",
            "INTERVAL '2' DAY / 0",
            "INTERVAL '2' DAY * 2",
            "-(INTERVAL '2' DAY)",
            "DATE '2024-01-02' - DATE '2024-01-01'",
        ] {
            assert!(run(expr, mode).is_err(), "{expr} ({mode:?})");
        }
    }
}

/// In strict mode, a LIMIT or OFFSET count that is not a non-negative integer is an error
/// (permissive mode ignores it).
#[test]
fn strict_limit_offset_counts() {
    // An unknown count is no count, in strict mode too
    let rows = eval_vm_mode(
        "SELECT VALUE x FROM <<1, 2>> x LIMIT NULL OFFSET MISSING",
        &[],
        &[None],
        EvaluationMode::Strict,
    );
    assert_eq!(rows, [parse_ion("$bag::[1, 2]")]);
    for query in [
        "SELECT VALUE x FROM <<1, 2>> x LIMIT 'a'",
        "SELECT VALUE x FROM <<1, 2>> x OFFSET 2.5",
        "SELECT VALUE x FROM <<1, 2>> x OFFSET 1 - 2",
    ] {
        let err = strict_error(query);
        assert!(err.contains("non-negative integer"), "{query}: {err}");
        assert_eq!(
            query.ends_with("1 - 2"),
            err.contains("not a negative INT"),
            "{query}: {err}"
        );
    }
}

/// The first error, which may follow rows (a set operator's right operand fails after its left's
/// rows).
fn first_error(rows: &mut QueryIterator<'_>) -> Option<partiql_vm::EngineError> {
    while let Some(row) = rows.next() {
        if let Err(e) = row {
            return Some(e);
        }
    }
    None
}

/// The error a query (over no tables) raises in strict mode.
fn strict_error(query: &str) -> String {
    let parsed = Parser::default().parse(query).expect("parse failed");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let planner = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static);
    let logical = planner.lower(&parsed).expect("lower failed");
    let context = CompilationContext::new();
    let compiled = PlanCompiler::new(&context, EvaluationMode::Strict)
        .compile(&logical)
        .expect("compile failed");
    let mut vm = PartiQLVM::new(compiled, &ExecutionContext::new()).expect("VM creation failed");
    let ExecutionResult::Query(mut iter) = vm.execute().expect("execute failed");
    format!("{:?}", first_error(&mut iter))
}

/// The error a query (over no tables) raises in `mode`, when compiled or when run.
fn error_in(query: &str, mode: EvaluationMode) -> String {
    let parsed = Parser::default().parse(query).expect("parse failed");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let planner = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static);
    let logical = planner.lower(&parsed).expect("lower failed");
    let context = CompilationContext::new();
    let compiled = match PlanCompiler::new(&context, mode).compile(&logical) {
        Ok(compiled) => compiled,
        Err(err) => return format!("compile: {err:?}"),
    };
    let mut vm = PartiQLVM::new(compiled, &ExecutionContext::new()).expect("VM creation failed");
    let ExecutionResult::Query(mut iter) = vm.execute().expect("execute failed");
    format!("{:?}", first_error(&mut iter))
}

/// In strict mode, an aggregate (SQL or `COLL_*`) over an input it can't take, or a
/// `COLL_*` function of a value that is no collection, is an error (permissive mode gives
/// MISSING).
#[test]
fn strict_aggregate_inputs() {
    for query in [
        "SELECT SUM(x) AS s FROM <<1, 'a'>> x",
        "SELECT VALUE ANY(x) FROM <<true, 5>> x",
        "SELECT VALUE COLL_SUM(<<1, 'a'>>) FROM <<0>> d",
        "SELECT VALUE COLL_COUNT('x') FROM <<0>> d",
    ] {
        let err = strict_error(query);
        assert!(err.contains("TypeError"), "{query}: {err}");
    }
}

/// In strict mode, EXTRACT of a value that is no datetime, or whose type has no such field (the
/// time zone of a timestamp without one), is an error (permissive mode gives MISSING).
#[test]
fn strict_extract_of_no_datetime() {
    for (query, name) in [
        ("EXTRACT(YEAR FROM 1)", "no datetime: INT\""),
        ("EXTRACT(HOUR FROM 'a')", "no datetime: STRING\""),
    ] {
        let err = strict_error(query);
        assert!(err.contains(name), "{query}: {err}");
    }
    for query in [
        "EXTRACT(TIMEZONE_HOUR FROM `2000T`)",
        "EXTRACT(TIMEZONE_MINUTE FROM `2000-01-01T00:00-00:00`)",
    ] {
        let err = strict_error(query);
        assert!(err.contains("without it: TIMESTAMP\""), "{query}: {err}");
    }
    assert_eq!(strict_error("EXTRACT(YEAR FROM `2000T`)"), "None");
}

/// In strict mode, comparing values of types that don't compare is an error (permissive mode
/// gives MISSING).
#[test]
fn strict_comparison_of_incomparable_types() {
    for (query, types) in [
        ("1 < 'a'", "INT and STRING"),
        ("[1] >= 1", "LIST and INT"),
        ("'a' BETWEEN 1 AND 2", "STRING and INT"),
        // An Ion value is named by the type of the value it holds
        ("`\"x\"` < 1", "STRING and INT"),
        ("1 < `\"x\"`", "INT and STRING"),
        (
            "SELECT VALUE 1 FROM <<`\"x\"`>> AS t WHERE t >= 1",
            "STRING and INT",
        ),
        (
            "SELECT VALUE 1 FROM <<`[1]`>> AS t WHERE 1 = 1 AND 1.5 >= t",
            "DECIMAL and LIST",
        ),
    ] {
        let err = strict_error(query);
        assert!(err.contains("don't compare"), "{query}: {err}");
        assert!(err.contains(types), "{query}: {err}");
    }
}

/// NULL and MISSING are one value in a collection, as in PartiQL Kotlin. GROUP BY, DISTINCT and UNION keep
/// the first, and INTERSECT the right side's.
#[test]
fn null_and_missing_in_a_collection_are_one_value() {
    let t = "<<{'k': [MISSING]}, {'k': [NULL]}, {'k': [MISSING]}>> AS t";
    let u = "<<{'k': <<1, NULL>>}, {'k': <<MISSING, 1>>}>> AS u";
    for (query, expected) in [
        ("[NULL] = [MISSING]".to_string(), "true"),
        ("[NULL] <> [MISSING]".to_string(), "false"),
        ("[NULL] IN <<[MISSING]>>".to_string(), "true"),
        ("<<NULL, 1>> = <<1, MISSING>>".to_string(), "true"),
        ("{'a': [NULL]} = {'a': [MISSING]}".to_string(), "true"),
        ("NULLIF([NULL], [MISSING])".to_string(), "NULL"),
        // They are still elements, and an attribute that is MISSING is not there
        ("[NULL] = [NULL, MISSING]".to_string(), "false"),
        ("[MISSING] = []".to_string(), "false"),
        ("{'a': NULL} = {'a': MISSING}".to_string(), "false"),
        ("{'a': NULL} = {}".to_string(), "false"),
        (
            format!("SELECT t.k AS k, COUNT(*) AS c FROM {t} GROUP BY t.k"),
            "<<{ 'k': [MISSING], 'c': 3 }>>",
        ),
        (
            format!("SELECT DISTINCT VALUE u.k FROM {u}"),
            "<<<<1, NULL>>>>",
        ),
        // A column that is MISSING is an absent attribute
        (
            "SELECT DISTINCT v[0] AS a, v[1] AS b FROM [[NULL, MISSING], [MISSING, NULL], \
             [MISSING, MISSING], [NULL, NULL], [NULL, MISSING], [MISSING, MISSING]] AS v"
                .to_string(),
            "<<{ 'a': NULL }, { 'b': NULL }, {}, { 'a': NULL, 'b': NULL }>>",
        ),
        (
            format!("SELECT VALUE COUNT(DISTINCT t.k) FROM {t}"),
            "<<1>>",
        ),
        (
            "<<[NULL]>> OUTER UNION <<[MISSING]>>".to_string(),
            "<<[NULL]>>",
        ),
        (
            "<<[NULL]>> OUTER INTERSECT <<[MISSING]>>".to_string(),
            "<<[MISSING]>>",
        ),
        (
            "<<[NULL], [2]>> OUTER EXCEPT <<[MISSING]>>".to_string(),
            "<<[2]>>",
        ),
        ("<<NULL>> OUTER UNION <<MISSING>>".to_string(), "<<NULL>>"),
        ("<<MISSING>> OUTER EXCEPT <<NULL>>".to_string(), "<<>>"),
        // A MISSING that is itself an element stays one
        (
            "<<NULL>> OUTER INTERSECT <<MISSING>>".to_string(),
            "<<MISSING>>",
        ),
        ("<<MISSING>> OUTER EXCEPT <<1>>".to_string(), "<<MISSING>>"),
        (
            "<<NULL>> OUTER UNION ALL <<MISSING>>".to_string(),
            "<<NULL, MISSING>>",
        ),
    ] {
        for mode in [EvaluationMode::Permissive, EvaluationMode::Strict] {
            let value = eval_vm_mode(&query, &[], &[None], mode)
                .pop()
                .expect("one run");
            assert_eq!(format!("{value:?}"), expected, "{query}");
        }
    }
}

/// A path or a larger expression that is a GROUP BY key reads the key, in every clause after GROUP BY and as a part of
/// an expression. The values are those of PartiQL Kotlin 1.9.0, but for the last query.
#[test]
fn a_group_by_key_is_read_in_every_clause() {
    let both = [EvaluationMode::Permissive, EvaluationMode::Strict];
    let run = |query: &str, mode| {
        let mut runs = try_eval_vm_mode(query, &[], &[None], mode);
        runs.pop().expect("one run").map(|v| format!("{v:?}"))
    };
    for (select, keys, expected) in [
        ("SELECT VALUE v.k", "v.k", "<<NULL, 1>>"),
        ("SELECT VALUE v.k + 1", "v.k + 1", "<<NULL, 2>>"),
        ("SELECT VALUE v.k + 1 + 1", "v.k + 1", "<<NULL, 3>>"),
        ("SELECT VALUE v.k + v.j", "v.k, v.j", "<<NULL, 6>>"),
        ("SELECT VALUE COUNT(*)", "v.k HAVING v.k = 1", "<<1>>"),
        ("SELECT VALUE COUNT(*)", "v.k HAVING v.k IS MISSING", "<<>>"),
        ("SELECT VALUE v.k", "v.k ORDER BY v.k", "[1, NULL]"),
        (
            "SELECT VALUE v.k",
            "v.k AS x ORDER BY v.k DESC",
            "[NULL, 1]",
        ),
        // PartiQL Kotlin finds no such group
        ("SELECT VALUE x", "v.k AS x HAVING v.k = 1", "<<1>>"),
    ] {
        let query = format!(
            "{select} FROM <<{{'k': NULL, 'j': 5}}, {{'k': 1, 'j': 5}}>> AS v GROUP BY {keys}"
        );
        for mode in both {
            let strict = matches!(mode, EvaluationMode::Strict);
            let value = run(&query, mode).expect("a result");
            assert_eq!(value, expected, "{query}, strict {strict}");
        }
    }
    // The key `v.k` is NULL where `v` has no `k`, and the second key reads the first
    let query =
        "SELECT VALUE v.k IS MISSING FROM <<{'k': 1}, {}>> AS v GROUP BY v.k, v.k IS MISSING";
    let value = run(query, EvaluationMode::Permissive).expect("a result");
    assert_eq!(value, "<<false, false>>");
    assert!(run(query, EvaluationMode::Strict).is_err());
}

/// In strict mode, an operand of OUTER UNION, INTERSECT or EXCEPT that is no collection
/// (NULL and MISSING too) is an error (permissive mode makes it a bag: RFC-0007).
#[test]
fn strict_set_operator_operands() {
    for query in [
        "1 OUTER UNION << 2 >>",
        "<< 1 >> OUTER INTERSECT {'a': 1}",
        "NULL OUTER EXCEPT << 1 >>",
        "<< 1 >> OUTER UNION ALL MISSING",
    ] {
        let err = strict_error(query);
        assert!(
            err.contains("require collection operands"),
            "{query}: {err}"
        );
    }
}

/// A correlated subquery reruns cleanly after a run that stopped early, mid-way through the
/// outer rows.
#[test]
fn correlated_subquery_reruns() {
    let query = "SELECT d.a AS a, (SELECT VALUE k.b || '!' FROM keys AS k WHERE k.a = d.a) AS bs \
                 FROM data AS d ORDER BY d.a";
    let data = [
        ("data", "[{a: 1}, {a: 2}, {a: 3}]"),
        (
            "keys",
            "[{a: 1, b: \"p\"}, {a: 2, b: \"q\"}, {a: 1, b: \"r\"}]",
        ),
    ];
    let expected = parse_ion(
        "[{a: 1, bs: $bag::[\"p!\", \"r!\"]}, {a: 2, bs: $bag::[\"q!\"]}, {a: 3, bs: $bag::[]}]",
    );
    let runs = eval_vm_runs(query, &data, &[Some(1), None, None]);
    assert_eq!(runs[1..], [expected.clone(), expected]);
}

/// A subquery's code is emitted once however often it is read, so a FULL JOIN (which emits
/// its sides twice) of FROM subqueries, nested, stays small. Inlined, this one outgrew the
/// program size limit.
#[test]
fn subqueries_under_full_joins_compile_once() {
    let mut q = "<<1, 2>>".to_string();
    for i in 0..9 {
        q = format!("(SELECT VALUE a{i} FROM {q} a{i} FULL JOIN {q} b{i} ON a{i} = b{i})");
    }
    assert_vm_eval(&format!("SELECT VALUE x FROM {q} x"), &[], "$bag::[1, 2]");
}

/// A hash join reads its other side in two ways, and here that side is all the other joins.
#[test]
fn a_chain_of_joins_compiles_once() {
    let source = |i: usize| format!("<<{{'k': 1}}>> AS t{i}");
    let mut rights = source(0);
    let mut nested = [source(20), source(20)];
    for i in 1..=20 {
        rights += &format!(" RIGHT JOIN {} ON t{}.k = t{i}.k", source(i), i - 1);
        let (left, right) = (20 - i, 21 - i);
        for (chain, join) in nested.iter_mut().zip(["LEFT JOIN", "JOIN"]) {
            let on = format!("t{left}.k = t{right}.k");
            *chain = format!("({} {join} {chain} ON {on})", source(left));
        }
    }
    for chain in [rights].iter().chain(&nested) {
        assert_vm_eval(&format!("SELECT VALUE t0.k FROM {chain}"), &[], "$bag::[1]");
    }
}

/// `depth` FROM subqueries nested in one another.
fn nested_from_subqueries(depth: usize) -> String {
    let mut from = "<<1>> t0".to_string();
    for i in 1..=depth {
        from = format!("(SELECT VALUE t{} FROM {from}) t{i}", i - 1);
    }
    format!("SELECT VALUE t{depth} FROM {from}")
}

/// Subqueries nest up to a limit, within the stack of a test thread; past it, compiling
/// fails rather than overflowing the stack.
#[test]
fn subquery_nesting_limit() {
    assert_vm_eval(&nested_from_subqueries(32), &[], "$bag::[1]");

    let query = nested_from_subqueries(33);
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = Parser::default().parse(&query).expect("parse failed");
    let planner = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static);
    let logical = planner.lower(&parsed).expect("lower failed");
    let context = CompilationContext::new();
    match PlanCompiler::new(&context, EvaluationMode::Permissive).compile(&logical) {
        Err(err) => assert!(format!("{err:?}").contains("subquery nesting"), "{err:?}"),
        Ok(_) => panic!("33 levels compiled"),
    }
}

/// GROUP BY tells collection keys apart.
#[test]
fn group_by_collection_keys() {
    assert_vm_eval(
        "SELECT k, COUNT(*) AS c FROM data AS d GROUP BY d.k AS k",
        &[(
            "data",
            "[{k: [1]}, {k: [2]}, {k: [1]}, {k: {a: 1}}, {k: {a: 2}}, {k: {a: 1}}]",
        )],
        "$bag::[{k: [1], c: 2}, {k: [2], c: 1}, {k: {a: 1}, c: 2}, {k: {a: 2}, c: 1}]",
    );
}

#[test]
fn filter_false_returns_empty() {
    assert_vm_eval(
        "SELECT VALUE d.a FROM data AS d WHERE 1 > 2",
        &[("data", "[{a: 1}, {a: 2}]")],
        "$bag::[]",
    );
}

#[test]
fn filter_true_returns_all() {
    assert_vm_eval(
        "SELECT VALUE d.a FROM data AS d WHERE 2 > 1",
        &[("data", "[{a: 10}, {a: 20}]")],
        "$bag::[10, 20]",
    );
}

#[test]
fn expr_query_literal() {
    assert_vm_eval("1 + 2", &[], "3");
}

#[test]
fn expr_query_string_concat() {
    assert_vm_eval("'hello' || ' ' || 'world'", &[], "'hello world'");
}

#[test]
fn complex_nested_construction() {
    assert_vm_eval(
        "SELECT VALUE {'a': d.a + 1, 'b': {'c': [d.b * 100]}} FROM data AS d WHERE 2 > 1",
        &[("data", "[{a: 0, b: 100}]")],
        "$bag::[{a: 1, b: {c: [10000]}}]",
    );
}

#[test]
fn multiple_rows_with_filter() {
    assert_vm_eval(
        "SELECT VALUE d.name FROM people AS d WHERE d.age >= 21",
        &[(
            "people",
            "[{name: \"alice\", age: 30}, {name: \"bob\", age: 17}, {name: \"carol\", age: 25}]",
        )],
        "$bag::[\"alice\", \"carol\"]",
    );
}

#[test]
fn limit_basic() {
    assert_vm_eval(
        "SELECT VALUE d.a FROM data AS d LIMIT 2",
        &[("data", "[{a: 10}, {a: 20}, {a: 30}, {a: 40}]")],
        "$bag::[10, 20]",
    );
}

#[test]
fn limit_zero() {
    assert_vm_eval(
        "SELECT VALUE d.a FROM data AS d LIMIT 0",
        &[("data", "[{a: 1}, {a: 2}, {a: 3}]")],
        "$bag::[]",
    );
}

#[test]
fn limit_exceeds_rows() {
    assert_vm_eval(
        "SELECT VALUE d.a FROM data AS d LIMIT 100",
        &[("data", "[{a: 1}, {a: 2}]")],
        "$bag::[1, 2]",
    );
}

#[test]
fn limit_with_filter() {
    assert_vm_eval(
        "SELECT VALUE d.a FROM data AS d WHERE d.a > 2 LIMIT 2",
        &[("data", "[{a: 1}, {a: 2}, {a: 3}, {a: 4}, {a: 5}]")],
        "$bag::[3, 4]",
    );
}

#[test]
fn limit_with_true_filter() {
    assert_vm_eval(
        "SELECT VALUE d.a FROM data AS d WHERE 1 = 1 LIMIT 2",
        &[("data", "[{a: 10}, {a: 20}, {a: 30}]")],
        "$bag::[10, 20]",
    );
}

/// The row bank holds both the ingested row and the per-field temporaries
/// computed from it. When temporaries accumulate enough to force the bank to
/// grow, the row must not move — later fields still read it.
#[test]
fn wide_row_crossing_row_bank() {
    let s = "x".repeat(400);
    let n = 48;
    let pairs: Vec<String> = (0..n).map(|i| format!("'k{i}': d.s || 'y'")).collect();
    let query = format!("SELECT VALUE {{{}}} FROM data AS d", pairs.join(", "));
    let expected: Vec<String> = (0..n).map(|i| format!("k{i}: \"{s}y\"")).collect();
    assert_vm_eval(
        &query,
        &[("data", &format!("[{{s: \"{s}\"}}]"))],
        &format!("$bag::[{{{}}}]", expected.join(", ")),
    );
}

// --- Catalog objects named in expressions ---

/// A table named in an expression of a query with FROM (outside its FROM sources) is the
/// collection of its rows, wherever the expression is: SELECT, WHERE, ORDER BY, a subquery.
#[test]
fn global_table_in_query_with_from() {
    let tables = [("t", "[{a: 1}, {a: 2}, {a: 3}]"), ("u", "[{b: 2}]")];
    assert_vm_eval(
        "SELECT u.b, COLL_COUNT(t) AS n FROM u WHERE COLL_COUNT(t) > 2",
        &tables,
        "$bag::[{b: 2, n: 3}]",
    );
    assert_vm_eval(
        "SELECT VALUE COLL_COUNT(t) FROM t AS x ORDER BY x.a",
        &tables,
        "[3, 3, 3]",
    );
    // In a correlated subquery, and named twice in one expression
    assert_vm_eval(
        "SELECT VALUE (SELECT VALUE COLL_COUNT(t) + COLL_COUNT(T) + y FROM [x.a] AS y) FROM t AS x",
        &tables,
        "$bag::[$bag::[7], $bag::[8], $bag::[9]]",
    );
}

/// Catalog objects inside a FROM source's expression: tables in a bag constructor, a path
/// into a single value.
#[test]
fn global_in_from_expression() {
    let tables = [
        ("numbers", "[1, 2, 3]"),
        ("hr", "{employees: [{name: \"ann\"}, {name: \"bob\"}]}"),
        ("i", "7"),
    ];
    assert_vm_eval(
        "SELECT VALUE COLL_COUNT(v) FROM <<numbers, numbers>> AS v",
        &tables,
        "$bag::[3, 3]",
    );
    assert_vm_eval(
        "SELECT VALUE e.name FROM hr.employees AS e",
        &tables,
        "$bag::[\"ann\", \"bob\"]",
    );
    assert_vm_eval(
        "SELECT VALUE x FROM << -1, i, 100 >> AS x WHERE x BETWEEN 0 AND i",
        &tables,
        "$bag::[7]",
    );
}

/// A single value named in a pipeline's expressions: a WHERE, a projection, a GROUP BY key
/// and an aggregate's argument, an operand of a set operator.
#[test]
fn global_value_in_pipeline() {
    let tables = [("i", "2"), ("d", "[1, 2, 3, 4]")];
    assert_vm_eval(
        "SELECT VALUE x * i FROM d AS x WHERE x > i",
        &tables,
        "$bag::[6, 8]",
    );
    assert_vm_eval(
        "SELECT k, SUM(x + i) AS s FROM d AS x GROUP BY x > i AS k",
        &tables,
        "$bag::[{k: false, s: 7}, {k: true, s: 11}]",
    );
    assert_vm_eval(
        "SELECT VALUE x FROM d AS x WHERE x < i OUTER UNION ALL SELECT VALUE i FROM [0] AS y",
        &tables,
        "$bag::[1, 2]",
    );
}

/// A FROM binding that the planner resolves a name to hides a global of the same name; one
/// named before the binding (an earlier ON) is the global.
#[test]
fn global_shadowed_by_a_later_binding() {
    assert_vm_eval(
        "SELECT VALUE [a, b, d] FROM [1, 3] AS a INNER JOIN [1, 2, 3] AS b ON b < d \
         LEFT JOIN [1.1, 2.1] AS d ON b < d AND a <= d",
        &[("d", "2")],
        "$bag::[[1, 1, 1.1], [1, 1, 2.1], [3, 1, null]]",
    );
}

/// A nested single value, read whole and through paths, for every row.
#[test]
fn global_nested_value() {
    let tables = [
        ("hr", "{boss: \"ann\", deep: {xs: [{a: 1}, {a: 2}]}}"),
        ("d", "[1, 2]"),
    ];
    assert_vm_eval(
        "SELECT VALUE [x, hr.deep.xs, hr.boss] FROM d AS x",
        &tables,
        "$bag::[[1, [{a: 1}, {a: 2}], \"ann\"], [2, [{a: 1}, {a: 2}], \"ann\"]]",
    );
    assert_vm_eval(
        "SELECT VALUE y.a FROM hr.deep.xs AS y",
        &tables,
        "$bag::[1, 2]",
    );
}

/// A single value whose source has no row is MISSING.
#[test]
fn global_value_without_a_row() {
    assert_vm_eval("[i, 1]", &[("i", "")], "[$missing::null, 1]");
    assert_vm_eval(
        "SELECT VALUE x FROM << i, 1 >> AS x",
        &[("i", "")],
        "$bag::[$missing::null, 1]",
    );
}

/// Globals in LIMIT, in outer joins' ON, in a LIKE pattern and ESCAPE, and in subqueries two
/// levels deep.
#[test]
fn global_in_other_clauses() {
    let tables = [
        ("n", "2"),
        ("s", "\"h%\""),
        ("e", "\"!\""),
        ("t", "[{a: 1}, {a: 2}, {a: 3}]"),
    ];
    assert_vm_eval(
        "SELECT VALUE x.a FROM t AS x LIMIT n",
        &tables,
        "$bag::[1, 2]",
    );
    assert_vm_eval(
        "SELECT VALUE [x, y] FROM [1, 2] AS x LEFT JOIN [2] AS y ON x = n",
        &tables,
        "$bag::[[1, null], [2, 2]]",
    );
    assert_vm_eval(
        "SELECT VALUE [x, y] FROM [1] AS x FULL JOIN [2] AS y ON y = n AND x = n",
        &tables,
        "$bag::[[1, null], [null, 2]]",
    );
    assert_vm_eval(
        "SELECT VALUE [w LIKE s, w LIKE 'h!%' ESCAPE e] FROM ['hi', 'h%'] AS w",
        &tables,
        "$bag::[[true, false], [true, true]]",
    );
    assert_vm_eval(
        "SELECT VALUE (SELECT VALUE (SELECT VALUE COLL_COUNT(t) * n + x + y FROM [0] AS z) \
         FROM [10] AS y) FROM [100] AS x",
        &tables,
        "$bag::[$bag::[$bag::[116]]]",
    );
}

/// A string read from a global stays valid for every row that reads it, across many rows.
#[test]
fn global_string_across_rows() {
    let s = "x".repeat(1000);
    let rows: Vec<String> = (0..300).map(|i| format!("\"{i}\"")).collect();
    let expected: Vec<String> = (0..300)
        .map(|i: usize| (1000 + i.to_string().len()).to_string())
        .collect();
    assert_vm_eval(
        "SELECT VALUE CHAR_LENGTH(s || r) FROM d AS r",
        &[
            ("s", &format!("\"{s}\"")),
            ("d", &format!("[{}]", rows.join(", "))),
        ],
        &format!("$bag::[{}]", expected.join(", ")),
    );
}

/// Each run of a VM reads its globals again: a run that stops early leaves none half read.
#[test]
fn global_across_runs() {
    let tables = [
        ("t", "[{a: 1}, {a: 2}, {a: 3}]"),
        ("u", "[{b: 10}, {b: 20}]"),
        ("i", "5"),
    ];
    let runs = eval_vm_runs(
        "SELECT VALUE COLL_COUNT(t) + x.b + i FROM u AS x",
        &tables,
        &[None, Some(0), Some(1), None],
    );
    let expected = ["$bag::[18, 28]", "$bag::[]", "$bag::[18]", "$bag::[18, 28]"];
    for (run, expected) in runs.into_iter().zip(expected) {
        assert_eq!(parse_ion(expected), run);
    }
}

/// `x IN (e)`: a value written alone in parentheses is a list of that value, so `1 IN (d.arr)`
/// tests 1 against the array itself and `1 IN d.arr` against its elements.
#[test]
fn in_a_parenthesized_value() {
    let data = [("data", "[{n: 1, arr: [1, 2]}]")];
    for (query, expected) in [
        ("SELECT VALUE d.n IN (1) FROM data AS d", "$bag::[true]"),
        (
            "SELECT VALUE d.n NOT IN (1) FROM data AS d",
            "$bag::[false]",
        ),
        ("SELECT VALUE d.n IN (2) FROM data AS d", "$bag::[false]"),
        ("SELECT VALUE 1 IN (d.arr) FROM data AS d", "$bag::[false]"),
        ("SELECT VALUE 1 IN d.arr FROM data AS d", "$bag::[true]"),
        (
            "SELECT VALUE [1, 2] IN (d.arr) FROM data AS d",
            "$bag::[true]",
        ),
        ("SELECT VALUE 1 IN (NULL) FROM data AS d", "$bag::[null]"),
        ("SELECT VALUE 1 IN (MISSING) FROM data AS d", "$bag::[null]"),
    ] {
        assert_vm_eval(query, &data, expected);
    }
}

// As in SQL, `''` inside a string literal is one `'`:
// https://github.com/partiql/partiql-lang-rust/issues/679
#[test]
fn string_literal_doubled_quote() {
    for (query, expected) in [
        (
            "SELECT VALUE 'it''s' FROM << 1 >> AS x",
            r#"$bag::["it's"]"#,
        ),
        (
            "SELECT VALUE 'a''b''c' FROM << 1 >> AS x",
            r#"$bag::["a'b'c"]"#,
        ),
        ("SELECT VALUE '''' FROM << 1 >> AS x", r#"$bag::["'"]"#),
        (
            "SELECT VALUE {'it''s': 1} FROM << 1 >> AS x",
            r#"$bag::[{"it's": 1}]"#,
        ),
    ] {
        assert_vm_eval(query, &[], expected);
    }
}

// A path step written with `''` names the key with one `'`. (EXCLUDE is not lowered for the
// VM yet; the typed planner's tests cover an EXCLUDE step.)
#[test]
fn string_step_doubled_quote() {
    assert_vm_eval(
        "SELECT VALUE x.'it''s' FROM data AS x",
        &[("data", r#"[{"it's": 1}]"#)],
        "$bag::[1]",
    );
}

/// `CAST`: the cases the legacy evaluator also runs (`partiql/tests/cast.rs`), in both modes
/// (see `cast_cases`).
#[test]
fn cast_cases() {
    for (group, cases) in cast_cases::ALL {
        for (cast, expected) in cases {
            // An Ion literal in `expected` is compared as the value it holds.
            let want = partiql_value::datum::DatumLower::into_lower(eval_vm(expected, &[]))
                .expect("the expected value");
            assert_eq!(eval_vm(cast, &[]), want, "{group}: `{cast}`");
            if want == Value::Missing && cases != cast_cases::NULL_AND_MISSING {
                let err = strict_error(cast);
                assert!(err.contains("CAST to"), "{group}: `{cast}` (strict): {err}");
            } else {
                let strict = eval_vm_mode(cast, &[], &[None], EvaluationMode::Strict);
                assert_eq!(strict, [want], "{group}: `{cast}` (strict)");
            }
        }
    }
}

/// `OVERLAPS`: the cases the legacy evaluator also runs (`partiql/tests/overlaps.rs`), in both
/// modes (see `overlaps_cases`).
#[test]
fn overlaps_cases() {
    for (group, cases) in overlaps_cases::VALUES {
        for (query, expected) in cases {
            let want = eval_vm(expected, &[]);
            assert_eq!(eval_vm(query, &[]), want, "{group}: `{query}`");
            let strict = eval_vm_mode(query, &[], &[None], EvaluationMode::Strict);
            assert_eq!(strict, [want], "{group}: `{query}` (strict)");
        }
    }
    for (query, _) in overlaps_cases::DATA_ERRORS {
        assert_eq!(eval_vm(query, &[]), Value::Missing, "`{query}`");
        let err = strict_error(query);
        assert!(err.contains("OVERLAPS: "), "`{query}` (strict): {err}");
    }
    for (query, message) in overlaps_cases::MESSAGES {
        let err = strict_error(query);
        assert!(err.contains(message), "`{query}` (strict): {err}");
    }
}

/// Below a microsecond the VM's datetimes round, so its results differ from the tree-walking
/// evaluator's (see `overlaps_cases::SUB_MICROSECOND`, which `partiql/tests/overlaps.rs` runs
/// too).
#[test]
fn overlaps_sub_microsecond_results() {
    for (query, _tree_walking, vm) in overlaps_cases::SUB_MICROSECOND {
        let want = eval_vm(vm, &[]);
        assert_eq!(eval_vm(query, &[]), want, "`{query}`");
        let strict = eval_vm_mode(query, &[], &[None], EvaluationMode::Strict);
        assert_eq!(strict, [want], "`{query}` (strict)");
    }
    // The same query as the tree-walking evaluator's `a_period_keeps_its_nanoseconds`. Here
    // every value is at the same microsecond (the interval's 2 ns dropped, the literals' 1 ns
    // and 3 ns rounded away), so the starts are equal and the ends known: true, as there, but
    // for another reason.
    assert_eq!(
        eval_vm(
            "(TIMESTAMP '2023-01-01 00:00:00', INTERVAL '0.000000002' SECOND(2, 9)) OVERLAPS (TIMESTAMP '2023-01-01 00:00:00.000000001', TIMESTAMP '2023-01-01 00:00:00.000000003')",
            &[]
        ),
        Value::Boolean(true)
    );
}

/// `OVERLAPS` over the rows of a table, whose fields the VM reads by name, intervals among them.
#[test]
fn overlaps_over_rows() {
    assert_vm_eval(
        "SELECT t.id AS id FROM t WHERE (t.s, t.e) OVERLAPS (DATE '2023-01-15', INTERVAL '10' DAY)",
        &[(
            "t",
            r#"[{id: 1, s: $date::2023-01-01, e: $date::2023-01-31},
                {id: 2, s: $date::2023-02-01, e: $interval_dt::{days: 1}},
                {id: 3, s: null, e: $date::2023-01-20},
                {id: 4, s: $date::2023-01-24, e: $interval_ym::{sign: "-", months: 1}}]"#,
        )],
        "$bag::[{id: 1}, {id: 3}, {id: 4}]",
    );
}

/// An interval literal's value, as the legacy evaluator has it.
#[test]
fn interval_literals() {
    use partiql_value::Interval;
    assert_eq!(
        eval_vm("INTERVAL '-1-2' YEAR TO MONTH", &[]),
        Value::from(Interval::from_months(-14))
    );
    assert_eq!(
        eval_vm("[INTERVAL '1 02:03:04.5' DAY TO SECOND]", &[]),
        Value::from(partiql_value::List::from(vec![Value::from(
            Interval::from_nanos(((26 * 60 + 3) * 60 + 4) * 1_000_000_000 + 500_000_000).unwrap()
        )]))
    );
    assert_eq!(
        eval_vm("INTERVAL '1' DAY < INTERVAL '25' HOUR", &[]),
        Value::Boolean(true)
    );
    assert_eq!(
        eval_vm("INTERVAL '1' DAY < INTERVAL '1' MONTH", &[]),
        Value::Missing
    );
    assert_eq!(
        eval_vm("INTERVAL '1' YEAR = INTERVAL '12' MONTH", &[]),
        Value::Boolean(true)
    );
}

/// Intervals as keys: DISTINCT (the eqg key and its hash) and ORDER BY (the total order, year-
/// month intervals before day-time ones), as in `partiql/tests/overlaps.rs`.
#[test]
fn interval_keys() {
    assert_eq!(
        eval_vm(
            "SELECT DISTINCT VALUE t FROM << {'i': INTERVAL '1' YEAR}, {'i': INTERVAL '12' MONTH}, {'i': INTERVAL '1' DAY} >> AS t",
            &[]
        ),
        eval_vm("<< {'i': INTERVAL '1' YEAR}, {'i': INTERVAL '1' DAY} >>", &[])
    );
    assert_eq!(
        eval_vm(
            "SELECT DISTINCT VALUE i FROM << INTERVAL '24' HOUR, INTERVAL '1' DAY, INTERVAL '0' DAY, INTERVAL '0' MONTH >> AS i",
            &[]
        ),
        eval_vm("<< INTERVAL '1' DAY, INTERVAL '0' DAY, INTERVAL '0' MONTH >>", &[])
    );
    assert_eq!(
        eval_vm(
            "SELECT VALUE i FROM << INTERVAL '1' DAY, INTERVAL '1' YEAR, INTERVAL '2' HOUR, INTERVAL '-1' MONTH >> AS i ORDER BY i",
            &[]
        ),
        eval_vm(
            "[INTERVAL '-1' MONTH, INTERVAL '1' YEAR, INTERVAL '2' HOUR, INTERVAL '1' DAY]",
            &[]
        )
    );
}

/// A VM datetime holds microseconds, so nanoseconds are rounded before a cast (the legacy
/// evaluator keeps them).
#[test]
fn a_datetime_is_cast_with_microseconds() {
    assert_eq!(
        eval_vm("CAST(`2017-01-02T03:04:05.123456789+01:00` AS STRING)", &[]),
        Value::from("2017-01-02T03:04:05.123457+01:00")
    );
}

/// `CAST` of a field of each row.
#[test]
fn cast_over_rows() {
    assert_vm_eval(
        "SELECT CAST(t.a AS INT) AS a FROM t",
        &[("t", "[{a: \"1\"}, {a: 2.5}, {a: null}]")],
        "$bag::[{a: 1}, {a: 2}, {a: null}]",
    );
}

/// In strict mode, a value that does not convert is an error.
#[test]
fn strict_cast_errors() {
    for query in [
        (
            "CAST('hello' AS INT)",
            "CAST to INT: the text 'hello' is not a number",
        ),
        (
            "CAST(32768 AS SMALLINT)",
            "CAST to SMALLINT: the number is out of the range of the type",
        ),
        (
            "CAST([1] AS STRING)",
            "CAST to STRING: a list does not convert",
        ),
        (
            "CAST('yes' AS BOOL)",
            "CAST to BOOL: the text does not convert",
        ),
        // An Ion integer beyond the VM's 96-bit decimal stays undecoded and has no cast.
        (
            "CAST(`170141183460469231731687303715884105727` AS DOUBLE PRECISION)",
            "CAST to DOUBLE PRECISION: the Ion literal has no VM value",
        ),
    ] {
        let (query, message) = query;
        let err = strict_error(query);
        assert!(err.contains(message), "{query}: {err}");
    }
}

/// There is no cast to NULL or MISSING: the query does not compile, in either mode.
#[test]
fn no_cast_to_null_or_missing() {
    for query in ["CAST(NULL AS NULL)", "CAST(1 AS MISSING)"] {
        for mode in [EvaluationMode::Permissive, EvaluationMode::Strict] {
            let parsed = Parser::default().parse(query).expect("parse failed");
            let catalog = PartiqlCatalog::default().to_shared_catalog();
            let planner = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static);
            let logical = planner.lower(&parsed).expect("lower failed");
            let context = CompilationContext::new();
            let Err(err) = PlanCompiler::new(&context, mode).compile(&logical) else {
                panic!("{query} compiles");
            };
            assert!(
                format!("{err:?}").contains("no cast to"),
                "{query}: {err:?}"
            );
        }
    }
}

// --- AT ---

/// `AT` over a catalog table: each row's position when the table is a list, MISSING when it is
/// a bag.
#[test]
fn at_over_a_table() {
    let tables = [("l", "[{a: 5}, {a: 6}]"), ("b", "$bag::[{a: 5}]")];
    assert_vm_eval(
        "SELECT VALUE [i, r.a] FROM l AS r AT i",
        &tables,
        "$bag::[[0, 5], [1, 6]]",
    );
    assert_vm_eval(
        "SELECT VALUE [i, r.a] FROM b AS r AT i",
        &tables,
        "$bag::[[$missing::null, 5]]",
    );
    // SELECT * of a table's rows and their positions
    assert_vm_eval(
        "SELECT * FROM l AS r AT i",
        &tables,
        "$bag::[{a: 5, _1: 0}, {a: 6, _1: 1}]",
    );
    // The position of each run's rows starts again from 0
    let runs = eval_vm_runs("SELECT VALUE i FROM l AS r AT i", &tables, &[Some(1), None]);
    assert_eq!(runs, [parse_ion("$bag::[0]"), parse_ion("$bag::[0, 1]")]);
}

/// In strict mode, `AT` over a collection that is no list is an error.
#[test]
fn strict_at_over_no_list() {
    for query in [
        "SELECT VALUE i FROM <<1, 2>> AS v AT i",
        "SELECT VALUE i FROM (SELECT VALUE w FROM [1] AS w) AS v AT i",
    ] {
        let err = strict_error(query);
        assert!(err.contains("AT requires a list"), "{query}: {err}");
    }
    assert_eq!(strict_error("SELECT VALUE i FROM [1, 2] AS v AT i"), "None");
    assert_eq!(strict_error("SELECT VALUE i FROM [] AS v AT i"), "None");
    // The source's type decides, not its rows: an empty bag, or a subquery's rows, fail too
    for query in [
        "SELECT VALUE i FROM <<>> AS v AT i",
        "SELECT VALUE i FROM (SELECT VALUE w FROM [1] AS w WHERE false) AS v AT i",
    ] {
        let err = strict_error(query);
        assert!(err.contains("AT requires a list"), "{query}: {err}");
    }
    // A scan that never opens (under an empty outer loop) does not fail
    assert_eq!(
        strict_error("SELECT VALUE i FROM [] AS x, <<1>> AS v AT i"),
        "None"
    );
}

/// In strict mode, an index that finds no element is an error, each cause its own: a position
/// outside the list, an index that is no integer, a base that is no list. On NULL it finds MISSING.
#[test]
fn strict_index_without_element() {
    for (query, message) in [
        (
            "[1, 2, 3][3]",
            "index 3 is out of range for a list of 3 elements",
        ),
        (
            "[1, 2, 3][-1]",
            "index -1 is out of range for a list of 3 elements",
        ),
        ("[1][9223372036854775807]", "out of range"),
        (
            "[1][9223372036854775808]",
            "index 9223372036854775808 is out of range",
        ),
        ("[1, 2, 3][1.0]", "an index must be an integer, not DECIMAL"),
        ("<<1, 2>>[0]", "cannot index BAG"),
        ("{'a': 1}[0]", "cannot index STRUCT"),
        ("MISSING[0]", "cannot index MISSING"),
        ("[1, 2, 3][NULL]", "an index must be an integer, not NULL"),
        (
            "[1, 2, 3][MISSING]",
            "an index must be an integer, not MISSING",
        ),
        ("<<1>>[NULL]", "cannot index BAG"),
    ] {
        let err = strict_error(query);
        assert!(err.contains(message), "{query}: {err}");
    }
    for query in ["[1, 2, 3][2]", "NULL[0]", "CAST(NULL AS LIST)[0]"] {
        assert_eq!(strict_error(query), "None", "{query}");
    }
}

/// An index that is NULL or MISSING finds no element, and a huge position is outside the list.
#[test]
fn index_of_absent_values() {
    assert_vm_eval(
        "[[1, 2, 3][NULL], [1, 2, 3][MISSING], <<1>>[NULL], NULL[NULL], MISSING[NULL], \
         [1][9223372036854775807]]",
        &[],
        "[$missing::null, $missing::null, $missing::null, $missing::null, $missing::null, $missing::null]",
    );
}

// =============================================================================
// `IS [NOT] DATE | TIME | TIMESTAMP`, typed datetime literals and `&`
// =============================================================================

/// `query` (over no tables) gives the Ion `expected` in permissive and in strict mode.
#[track_caller]
fn assert_vm_both(query: &str, expected: &str) {
    let expected = parse_ion(expected);
    for mode in [EvaluationMode::Permissive, EvaluationMode::Strict] {
        let actual = eval_vm_mode(query, &[], &[None], mode)
            .pop()
            .expect("one run");
        assert_eq!(expected, actual, "{query}");
    }
}

/// A TIME or TIMESTAMP with a time zone is a TIME or a TIMESTAMP, and so is a literal with an
/// offset and no WITH TIME ZONE.
#[test]
fn is_datetime_type() {
    for query in [
        "DATE '2021-02-28' IS DATE",
        "TIME '12:30:45' IS TIME",
        "TIME WITHOUT TIME ZONE '12:30:45' IS TIME",
        "TIME WITH TIME ZONE '12:30:45+05:00' IS TIME",
        "TIME '12:30:45+05:00' IS TIME",
        "TIME (3) '12:30:45.123' IS TIME",
        "TIMESTAMP '2021-02-28 12:30:45' IS TIMESTAMP",
        "TIMESTAMP '2021-02-28 12:30:45+05:00' IS TIMESTAMP WITHOUT TIME ZONE",
        "TIMESTAMP (3) WITH TIME ZONE '2021-02-28 12:30:45.123+05:00' IS TIMESTAMP",
        "[1, 2] IS NOT DATE",
        "<<1, 2>> IS NOT TIME",
    ] {
        assert_vm_both(query, "true");
    }
    for query in [
        "DATE '2021-02-28' IS NOT DATE",
        "TIME '12:30:45' IS DATE",
        "TIMESTAMP WITH TIME ZONE '2021-02-28 12:30:45+05:00' IS DATE",
        "TIME WITH TIME ZONE '12:30:45+05:00' IS NOT TIME",
        "DATE '2021-02-28' IS TIME",
        "TIMESTAMP '2021-02-28 12:30:45' IS TIME",
        "TIME WITH TIME ZONE '12:30:45+05:00' IS TIMESTAMP",
        "'2021-02-28' IS DATE",
        "123045 IS TIME",
        "{'a': 1} IS TIMESTAMP",
    ] {
        assert_vm_both(query, "false");
    }
}

/// NULL gives NULL for IS and IS NOT; MISSING gives MISSING for IS, and NULL for IS NOT, which
/// is NOT (.. IS ..).
#[test]
fn is_datetime_type_of_unknowns() {
    for ty in ["DATE", "TIME", "TIMESTAMP"] {
        assert_vm_both(&format!("NULL IS {ty}"), "null");
        assert_vm_both(&format!("NULL IS NOT {ty}"), "null");
        assert_vm_both(&format!("MISSING IS {ty}"), "$missing::null");
        assert_vm_both(&format!("MISSING IS NOT {ty}"), "null");
        assert_vm_eval(&format!("{{'a': 1}}.b IS {ty}"), &[], "$missing::null");
        assert_vm_eval(&format!("{{'a': 1}}.b IS NOT {ty}"), &[], "null");
    }
}

#[test]
fn datetime_literal_with_an_offset_has_a_time_zone() {
    let value = eval_vm("TIME '12:30:45+05:00'", &[]);
    let expected = partiql_value::DateTime::from_hms_nano_tz(12, 30, 45, 0, Some(5), Some(0));
    assert_eq!(value, Value::DateTime(Box::new(expected)));
    assert_vm_both(
        "TIME '12:30:45+05:00' = TIME WITH TIME ZONE '12:30:45+05:00'",
        "true",
    );
}

#[test]
fn bitwise_and() {
    assert_vm_both("5 & 3", "1");
    // An Ion operand is the value it decodes to.
    assert_vm_both("`5` & 3", "1");
    assert_vm_both("-1 & 12", "12");
    // An unknown operand makes the result unknown, MISSING over NULL; the same cases as the
    // tree-walking evaluator's test.
    for (query, expected) in [
        ("NULL & 3", "null"),
        ("3 & NULL", "null"),
        ("MISSING & 3", "$missing::null"),
        ("3 & MISSING", "$missing::null"),
        ("NULL & MISSING", "$missing::null"),
    ] {
        assert_vm_both(query, expected);
    }
    assert_vm_eval("'a' & 3", &[], "$missing::null");
    let err = strict_error("'a' & 3");
    assert!(err.contains("`&` expects integer operands"), "{err}");
    // A value that is no number beside NULL or MISSING is a type mismatch too, as in the
    // tree-walking evaluator: MISSING, or in strict mode an error.
    for query in ["NULL & 'a'", "MISSING & 'a'", "'a' & NULL"] {
        assert_vm_eval(query, &[], "$missing::null");
        let err = strict_error(query);
        assert!(
            err.contains("`&` expects integer operands"),
            "{query}: {err}"
        );
    }
    // The coercion of other numbers to BIGINT is not implemented: an error in strict mode,
    // MISSING in permissive mode, as in the tree-walking evaluator.
    for query in [
        "1.5 & 3",
        "3 & 2e0",
        "99999999999999999999 & 1",
        "`1.5` & 3",
    ] {
        let err = strict_error(query);
        assert!(
            err.contains("UnsupportedExpr") && err.contains("DECIMAL"),
            "{query}: {err}"
        );
        assert_vm_eval(query, &[], "$missing::null");
    }
}

/// An Ion value is tested as the value it decodes to.
#[test]
fn is_datetime_type_of_ion_values() {
    assert_vm_both("`2021-02-28T12:30:45Z` IS TIMESTAMP", "true");
    assert_vm_both("`2021-02-28T12:30:45Z` IS NOT TIMESTAMP", "false");
    assert_vm_both("`2021-02-28T12:30:45Z` IS DATE", "false");
    assert_vm_both("`null` IS TIME", "null");
    assert_vm_both("`{a: 2021-02-28T}` IS TIMESTAMP", "false");
    assert_vm_both("`[2021-02-28T]` IS NOT TIMESTAMP", "true");
    // Unlike partiql-eval, which gives false, partiql-vm takes an Ion literal of one value only:
    // a stream of several is an invalid literal, in both modes.
    for mode in [EvaluationMode::Strict, EvaluationMode::Permissive] {
        let err = error_in("`1 2` IS DATE", mode);
        assert!(err.contains("InvalidIon"), "{err}");
    }
}

/// A datetime literal's precision is the number of digits its fraction has, so EXTRACT(SECOND)
/// has that scale.
#[test]
fn datetime_literal_second_scale() {
    for (query, expected) in [
        ("EXTRACT(SECOND FROM TIME '01:23:45.678')", "45.678"),
        ("EXTRACT(SECOND FROM TIME '01:23:45.5')", "45.5"),
        ("EXTRACT(SECOND FROM TIME '01:23:45')", "45"),
        (
            "EXTRACT(SECOND FROM TIMESTAMP '2021-02-28 01:23:45.123456')",
            "45.123456",
        ),
    ] {
        match eval_vm(query, &[]) {
            Value::Decimal(d) => assert_eq!(d.to_string(), expected, "{query}"),
            other => panic!("{query}: {other:?}"),
        }
    }
}

// =============================================================================
// Graph values
// =============================================================================

/// Two graphs with the same elements, added in different orders, and payloads of kinds a
/// graph compares: absent, a nested bag, a tuple holding NULL, and a number.
const GRAPHS: &str = r#"[
    {n: 1, g: $graph::{ nodes: [ { id: a, labels: ["A"], payload: { w: $bag::[1, 2] } },
                                 { id: b, labels: [] } ],
                        edges: [ { id: e, labels: ["E"], ends: (a -> b), payload: 1 } ] }},
    {n: 2, g: $graph::{ nodes: [ { id: b, labels: [] },
                                 { id: a, labels: ["A"], payload: { w: $bag::[2, 1.0] } } ],
                        edges: [ { id: e, labels: ["E"], ends: (a -> b), payload: 1e0 } ] }},
    {n: 3, g: $graph::{ nodes: [ { id: a, labels: [] } ], edges: [] }},
    {n: 4, g: $graph::{ nodes: [ { id: a, labels: [], payload: { x: null } } ], edges: [] }}
]"#;

/// A scanned graph reads back as the graph it was made from.
#[test]
fn graph_values_scan_and_read_back() {
    let actual = eval_vm("SELECT VALUE t.g FROM data AS t", &[("data", GRAPHS)]);
    let expected = parse_ion(GRAPHS);
    let Value::List(expected) = expected else {
        panic!("a list")
    };
    let expected: Vec<Value> = expected
        .iter()
        .map(|row| match row {
            Value::Tuple(t) => t
                .get(&BindingsName::CaseSensitive("g".into()))
                .cloned()
                .unwrap(),
            _ => panic!("a row"),
        })
        .collect();
    assert_eq!(actual, Value::Bag(Box::new(Bag::from(expected))));
}

/// DISTINCT and GROUP BY see two graphs built from the same data as one value, whatever the
/// order of their elements, and the nested bag `[1, 2]` equal to `[2, 1.0]`.
#[test]
fn graph_values_are_keys_by_structure() {
    let count = |query: &str| match eval_vm(query, &[("data", GRAPHS)]) {
        Value::Bag(b) => b.len(),
        other => panic!("a bag, not {other:?}"),
    };
    assert_eq!(count("SELECT DISTINCT VALUE t.g FROM data AS t"), 3);
    assert_vm_eval(
        "SELECT VALUE COUNT(*) FROM data AS t GROUP BY t.g",
        &[("data", GRAPHS)],
        "$bag::[2, 1, 1]",
    );
}

/// `=` compares graphs structurally; an absent payload differs from a present one.
#[test]
fn graph_values_compare_with_equals() {
    assert_vm_eval(
        "SELECT VALUE [t.n, u.n] FROM data AS t, data AS u WHERE t.g = u.g AND t.n < u.n",
        &[("data", GRAPHS)],
        "$bag::[[1, 2]]",
    );
}

/// ORDER BY ranks graphs after bags, and orders graphs by node count first. A graph survives
/// the sorter's copy into its own bank.
#[test]
fn graph_values_sort() {
    let actual = eval_vm(
        "SELECT VALUE t.n FROM data AS t ORDER BY t.g, t.n",
        &[("data", GRAPHS)],
    );
    // One node before two; the one-node graphs by payload, absent first
    assert_eq!(actual, parse_ion("[3, 4, 1, 2]"));
    assert_vm_eval(
        "SELECT VALUE [v = 1, v = <<1>>, v = t.g] \
         FROM data AS t, << t.g, `x`, <<1>>, 1 >> AS v WHERE t.n = 3 ORDER BY v",
        &[("data", GRAPHS)],
        // 1, then the Ion symbol (read as a string), then the bag, then the graph
        "[[true, false, false], [false, false, false], [false, true, false], \
          [false, false, true]]",
    );
}

/// The graph of each row of `GRAPHS`, by `n`.
fn graph_of(n: i64) -> Value {
    let Value::List(rows) = parse_ion(GRAPHS) else {
        panic!("a list")
    };
    let key = |name: &str| BindingsName::CaseSensitive(name.to_string().into());
    rows.iter()
        .find_map(|row| match row {
            Value::Tuple(t) if t.get(&key("n")) == Some(&Value::from(n)) => {
                t.get(&key("g")).cloned()
            }
            _ => None,
        })
        .expect("a row with that n")
}

fn bag_of(items: Vec<Value>) -> Value {
    Value::Bag(Box::new(Bag::from(items)))
}

/// A graph read in a correlated subquery outlives the inner scan's row, and is the right
/// graph.
#[test]
fn graph_values_in_subqueries() {
    let actual = eval_vm(
        "SELECT VALUE [t.n, (SELECT VALUE u.g FROM data AS u WHERE u.n = t.n)] FROM data AS t",
        &[("data", GRAPHS)],
    );
    let expected = (1..=4)
        .map(|n| Value::from(List::from(vec![Value::from(n), bag_of(vec![graph_of(n)])])))
        .collect();
    assert_eq!(actual, bag_of(expected));
    assert_vm_eval(
        "SELECT VALUE COLL_COUNT(SELECT VALUE u.g FROM data AS u) FROM data AS t WHERE t.n = 1",
        &[("data", GRAPHS)],
        "$bag::[4]",
    );
}

/// MIN and MAX keep a graph, over a whole table and per group. One-node graphs sort before
/// two-node ones, and of the two one-node graphs the absent payload sorts first.
#[test]
fn graph_values_in_min_and_max() {
    let actual = eval_vm(
        "SELECT VALUE [MIN(t.g), MAX(t.g)] FROM data AS t",
        &[("data", GRAPHS)],
    );
    let pair = |a: i64, b: i64| Value::from(List::from(vec![graph_of(a), graph_of(b)]));
    assert_eq!(actual, bag_of(vec![pair(3, 1)]));
    let actual = eval_vm(
        "SELECT VALUE [MIN(t.g), MAX(t.g)] FROM data AS t GROUP BY t.n < 3 AS small",
        &[("data", GRAPHS)],
    );
    // Graphs 1 and 2 are equal, so either is the group's MIN and MAX
    assert_eq!(actual, bag_of(vec![pair(1, 1), pair(3, 4)]));
}

/// `=` with NULL or MISSING is NULL. `<` between graphs is MISSING in permissive
/// mode and an error in strict mode, since graphs have no order for `<`. A graph nested in a
/// list compares structurally under `=` and `DISTINCT`.
#[test]
fn graph_value_comparison_edge_cases() {
    assert_vm_eval(
        "SELECT VALUE [t.g = NULL, t.g = MISSING, t.g IS MISSING] FROM data AS t WHERE t.n = 1",
        &[("data", GRAPHS)],
        "$bag::[[null, null, false]]",
    );
    let lt = "SELECT VALUE t.g < u.g FROM data AS t, data AS u WHERE t.n = 3 AND u.n = 1";
    assert_vm_eval(lt, &[("data", GRAPHS)], "$bag::[$missing::null]");
    let strict = try_eval_vm_mode(lt, &[("data", GRAPHS)], &[None], EvaluationMode::Strict);
    assert!(
        matches!(
            &strict[..],
            [Err(partiql_vm::EngineError::TypeError(msg))]
                if msg == "Lt of values that don't compare: GRAPH and GRAPH"
        ),
        "{strict:?}"
    );
    assert_vm_eval(
        "SELECT VALUE [t.n, u.n] FROM data AS t, data AS u \
         WHERE [t.g] = [u.g] AND t.n < u.n",
        &[("data", GRAPHS)],
        "$bag::[[1, 2]]",
    );
    let distinct = eval_vm(
        "SELECT DISTINCT VALUE [t.g] FROM data AS t",
        &[("data", GRAPHS)],
    );
    let Value::Bag(distinct) = distinct else {
        panic!("a bag")
    };
    assert_eq!(distinct.len(), 3);
}

// =============================================================================
// Graph matching
// =============================================================================

/// Three people: `a` knows `b` and `c`, `b` knows `c`. Edge `e3` has no payload.
const PEOPLE: &str = r#"$graph::{
    nodes: [ { id: a, labels: ["Person"], payload: { name: "Ann", age: 30 } },
             { id: b, labels: ["Person"], payload: { name: "Bob", age: 40 } },
             { id: c, labels: ["Robot"], payload: { name: "C3" } } ],
    edges: [ { id: e1, labels: ["Knows"], payload: { w: 1 }, ends: (a -> b) },
             { id: e2, labels: ["Knows"], payload: { w: 2 }, ends: (a -> c) },
             { id: e3, labels: ["Knows"], ends: (b -> c) } ] }"#;

#[test]
fn graph_table_columns() {
    assert_vm_eval(
        "SELECT r.x, r.y FROM GRAPH_TABLE (g MATCH (a)-[e]->(b) COLUMNS (a.name AS x, b.name AS y)) AS r",
        &[("g", PEOPLE)],
        "$bag::[{x: \"Ann\", y: \"Bob\"}, {x: \"Ann\", y: \"C3\"}, {x: \"Bob\", y: \"C3\"}]",
    );
}

#[test]
fn graph_table_where_and_functions() {
    assert_vm_eval(
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (a:Person WHERE a.age > 35)-[e]->(b) \
         COLUMNS (ELEMENT_ID(e) AS id, b IS LABELED Robot AS robot, e.w AS w)) AS r",
        &[("g", PEOPLE)],
        "$bag::[{id: \"e3\", robot: true}]",
    );
}

#[test]
fn graph_table_group_aggregates() {
    assert_vm_eval(
        "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (a WHERE a.name = 'Ann')-[e]->{1,2}(b) \
         COLUMNS (b.name AS b, COUNT(e.w) AS n, SUM(e.w) AS s)) AS r",
        &[("g", PEOPLE)],
        "$bag::[{b: \"Bob\", n: 1, s: 1}, {b: \"C3\", n: 1, s: 2}, {b: \"C3\", n: 1, s: 1}]",
    );
}
