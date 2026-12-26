//! Runs a query on `partiql-vm`, with a value bound to `g` as a catalog object (a table when
//! it is a collection, else a single value), so the graph tests can check that both engines
//! give the same results, errors and graph work. The value conversions are those of the
//! conformance harness for the VM.

#![allow(dead_code)]

use indexmap::IndexSet;
use partiql_catalog::catalog::{MutableCatalog, PartiqlCatalog, TypeEnvEntry};
use partiql_common::catalog::{CatalogId, EntryId};
use partiql_logical_planner::{LogicalPlanner, VarRefResolution};
use partiql_types::{PartiqlShapeBuilder, StructConstraint, StructType};
use partiql_value::SimpleGraph;
use partiql_value::{Bag, BindingsName, List, Tuple, Value};
use partiql_vm::source::{
    field_matches, BufferStability, CatalogScans, DataSource, DataSourceHandle, DataSourceMetadata,
    PhysicalType, RegisterWriter, ScanId, ScanLayout, ScanSource, ScanSourceType, ValueWriter,
};
use partiql_vm::value::{
    GraphHandle, RegisterReader, RowShape, Shape, ValueType, ValueView, VmGraph,
};
use partiql_vm::{
    CompilationCatalog, CompilationContext, CompiledPlan, EngineError, EvaluationMode,
    ExecutionCatalog, ExecutionContext, ExecutionResult, PartiQLVM, PlanCompiler,
};
use std::cell::RefCell;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::rc::{Rc, Weak};
use std::sync::Arc;

/// What a VM run gives: its rows, or the message of its first error; and its graph work.
pub struct VmRun {
    pub result: Result<Value, String>,
    pub used: usize,
}

/// Runs `query` with `graph` bound to `g`, in strict or permissive mode, under `limit` units
/// of graph work. A query that does not compile is an error too.
pub fn run_vm(graph: &Value, strict: bool, limit: usize, query: &str) -> VmRun {
    let mut rows = vec![];
    let (outcome, used) = run_vm_rows(graph, strict, limit, query, &mut |row| rows.push(row));
    let result = outcome.map(|shape| match shape {
        Shape::Bag(_) => Value::from(Bag::from(rows)),
        Shape::List(_) => Value::from(List::from(rows)),
        Shape::Single(_) => rows.into_iter().next().unwrap_or(Value::Missing),
    });
    VmRun { result, used }
}

/// Runs `query` as [`run_vm`] does, and passes each row to `each` as it comes, so no second
/// copy of a large result is built. Gives the result's shape, or the first error, and the
/// graph work.
pub fn run_vm_rows(
    graph: &Value,
    strict: bool,
    limit: usize,
    query: &str,
    each: &mut dyn FnMut(Value),
) -> (Result<Shape, String>, usize) {
    let fail = |e: String| (Err(e), 0);

    let (compiled, catalog_id) = match compile(graph, strict, query) {
        Ok(compiled) => compiled,
        Err(e) => return fail(e),
    };
    let rows = match graph {
        Value::List(l) => l.iter().cloned().collect(),
        Value::Bag(b) => b.iter().cloned().collect(),
        other => vec![other.clone()],
    };
    let mut source = GraphSourceCatalog {
        rows: Rows(rows),
        scans: vec![],
    };
    source.prepare(&compiled.scans_for_catalog(catalog_id));
    let mut exec = ExecutionContext::new().with_max_graph_bindings(limit);
    exec.add_catalog(catalog_id, Box::new(source));
    let mut vm = match PartiQLVM::new(compiled, &exec) {
        Ok(vm) => vm,
        Err(e) => return fail(e.to_string()),
    };
    let shape = vm.shape().clone();
    let ExecutionResult::Query(mut iter) = vm.execute().expect("execute");
    let mut error = None;
    loop {
        // A panic, such as a graph store's, ends the query. It goes on to the test after that.
        let next = catch_unwind(AssertUnwindSafe(|| {
            iter.next().map(|r| r.map(|r| row_to_value(&r, &shape)))
        }));
        let next = next.unwrap_or_else(|panic| {
            let after = iter.next().map(|r| r.is_ok());
            assert_eq!(after, None, "the query went on after a panic");
            resume_unwind(panic)
        });
        let Some(row) = next else { break };
        match row {
            Ok(row) => each(row),
            Err(e) => {
                error = Some(e.to_string());
                break;
            }
        }
    }
    drop(iter);
    let result = match error {
        Some(e) => Err(e),
        None => Ok(shape),
    };
    (result, vm.graph_work_used())
}

/// "error", for a query without `g` that fails on the VM. Checks that the VM runs the query, or refuses it because strict
/// mode does: the VM finds some of those errors as it compiles, as in `FROM NULL`.
#[track_caller]
pub fn error_of_run(strict: bool, query: &str) -> String {
    if let Err(e) = compile(&Value::Missing, strict, query) {
        assert!(e.starts_with("strict mode violation"), "{query}: {e}");
    }
    "error".to_string()
}

/// `query` as the VM runs it, and the catalog that has `g`. An error is one that the query has before it runs.
fn compile(graph: &Value, strict: bool, query: &str) -> Result<(CompiledPlan, CatalogId), String> {
    let mut catalog = PartiqlCatalog::default();
    let mut shapes = PartiqlShapeBuilder::default();
    let data_type = shapes.new_struct(StructType::new(IndexSet::from([StructConstraint::Open(
        true,
    )])));
    catalog
        .add_type_entry(TypeEnvEntry::new("g", &[], data_type))
        .expect("add g");
    let catalog = catalog.to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse(query)
        .map_err(|e| e.errors[0].to_string())?;
    let planner = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static);
    let logical = planner
        .lower(&parsed)
        .map_err(|e| e.errors[0].to_string())?;

    let mut context = CompilationContext::new();
    let collection = matches!(graph, Value::List(_) | Value::Bag(_));
    let catalog_id = context.add_catalog(
        "default",
        Arc::new(GraphCatalog {
            collection,
            ordered: matches!(graph, Value::List(_)),
        }),
    );
    let mode = match strict {
        true => EvaluationMode::Strict,
        false => EvaluationMode::Permissive,
    };
    let compiled = PlanCompiler::new(&context, mode)
        .compile(&logical)
        .map_err(|e| e.to_string())?;
    Ok((compiled, catalog_id))
}

/// Runs `query` on the VM, then `eval` (its run on `partiql-eval`), and checks that the VM
/// gives the rows `rows` reads from `eval`'s result, or fails when `eval` failed. Gives
/// `eval`'s result.
///
/// The VM runs first and keeps only a 64-bit hash of each row, so a test whose results are
/// large holds one engine's rows at a time, not both. Bags are equal whatever their order, and
/// equal values have equal hashes (`Value`'s `Hash` agrees with its `Eq`).
#[track_caller]
pub fn checked<R, E: std::fmt::Debug>(
    graph: &Value,
    strict: bool,
    limit: usize,
    query: &str,
    eval: impl FnOnce() -> Result<R, E>,
    rows: impl Fn(&R) -> &Value,
) -> Result<R, E> {
    let mut vm_rows = vec![];
    let (vm, _) = run_vm_rows(graph, strict, limit, query, &mut |row| {
        vm_rows.push(hash(&row))
    });
    let result = eval();
    match (&result, vm) {
        (Ok(result), Ok(shape)) => {
            let value = rows(result);
            let mut eval_rows: Vec<u64> = match value {
                Value::Bag(bag) => bag.iter().map(hash).collect(),
                Value::List(list) => list.iter().map(hash).collect(),
                other => vec![hash(other)],
            };
            if !matches!(shape, Shape::List(_)) {
                eval_rows.sort_unstable();
                vm_rows.sort_unstable();
            }
            if eval_rows != vm_rows {
                // Only when they differ: run the VM again, keeping its rows, to show them
                let vm = run_vm(graph, strict, limit, query).result;
                panic!(
                    "the VM's rows differ for `{query}` (strict: {strict}): {}",
                    row_diff(value, vm.as_ref().ok())
                );
            }
        }
        (Err(_), Err(_)) => {}
        (Ok(_), Err(e)) => panic!(
            "the engines disagree on `{query}` (strict: {strict}): partiql-eval succeeds, VM {e}"
        ),
        (Err(e), Ok(_)) => {
            panic!("the engines disagree on `{query}` (strict: {strict}): eval {e:?}, VM succeeds")
        }
    }
    result
}

/// What differs between `eval`'s rows and the VM's: their counts, and the first row of each
/// that the other does not have.
fn row_diff(eval: &Value, vm: Option<&Value>) -> String {
    let rows = |v: &Value| -> Vec<Value> {
        match v {
            Value::Bag(bag) => bag.iter().cloned().collect(),
            Value::List(list) => list.iter().cloned().collect(),
            other => vec![other.clone()],
        }
    };
    let Some(vm) = vm else {
        return "the VM failed when run again".to_string();
    };
    let (mut eval, mut vm) = (rows(eval), rows(vm));
    let counts = (eval.len(), vm.len());
    eval.sort();
    vm.sort();
    let only = |a: &[Value], b: &[Value]| {
        let mut b = b.to_vec();
        a.iter()
            .find(|row| match b.iter().position(|other| other == *row) {
                Some(i) => {
                    b.swap_remove(i);
                    false
                }
                None => true,
            })
            .cloned()
    };
    format!(
        "partiql-eval gives {} rows and the VM {}; first row only partiql-eval gives: {:?}; first row only the VM gives: {:?}",
        counts.0,
        counts.1,
        only(&eval, &vm),
        only(&vm, &eval)
    )
}

/// A hash of `value`, the same for equal values.
fn hash(value: &Value) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// A catalog with one object, `g`.
struct GraphCatalog {
    collection: bool,
    ordered: bool,
}

struct Metadata {
    collection: bool,
    ordered: bool,
}

impl DataSourceMetadata for Metadata {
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

impl CompilationCatalog for GraphCatalog {
    fn get_table(&self, path: &[BindingsName<'_>]) -> Option<DataSourceHandle> {
        let named_g = match path {
            [BindingsName::CaseInsensitive(name)] => name.eq_ignore_ascii_case("g"),
            [BindingsName::CaseSensitive(name)] => name == "g",
            _ => false,
        };
        named_g.then(|| {
            DataSourceHandle::new(
                EntryId::from(0u64),
                Arc::new(Metadata {
                    collection: self.collection,
                    ordered: self.ordered,
                }),
            )
        })
    }
}

struct GraphSourceCatalog {
    rows: Rows,
    scans: Vec<(ScanId, ScanLayout)>,
}

/// The rows of `g`. A catalog must be `Send + Sync`, and a `partiql_value` graph is not.
struct Rows(Vec<Value>);

// SAFETY: a test runs its VM on the thread that made the rows, and never shares the catalog.
unsafe impl Send for Rows {}
// SAFETY: as above.
unsafe impl Sync for Rows {}

impl ExecutionCatalog for GraphSourceCatalog {
    fn prepare(&mut self, scans: &CatalogScans) {
        self.scans = scans
            .iter()
            .map(|(scan, _, layout)| (scan, layout.clone()))
            .collect();
    }

    fn create(&self, scan_id: ScanId) -> partiql_vm::Result<Box<dyn DataSource>> {
        let layout = self
            .scans
            .iter()
            .find(|(id, _)| *id == scan_id)
            .map(|(_, layout)| layout.clone())
            .ok_or_else(|| EngineError::IllegalState("scan not prepared".into()))?;
        Ok(Box::new(InMemorySource::new(self.rows.0.clone(), layout)))
    }
}

// --- Value conversions, as in the conformance harness for the VM ---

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
        ValueType::Float => Value::from(view.get_f64().unwrap()),
        ValueType::Decimal => Value::Decimal(Box::new(view.get_decimal().unwrap())),
        ValueType::Json => Value::from(view.get_json().unwrap()),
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

// =============================================================================
// In-Memory DataSource
// =============================================================================

enum SlotMapping {
    WholeValue(u16),
    Field {
        name: BindingsName<'static>,
        slot: u16,
    },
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
        Value::Real(f) => writer.write_f64(slot, f64::from(*f)),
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
        Value::DateTime(dt) => match datetime_to_vm(dt) {
            Some(VmDateTime::Date(d)) => writer.write_date(slot, d),
            Some(VmDateTime::Time(t)) => writer.write_time(slot, t),
            Some(VmDateTime::Timestamp(t)) => writer.write_timestamp(slot, t),
            None => Err(unsupported_datetime(dt)),
        },
        Value::Interval(i) => writer.write_interval(slot, **i),
        Value::Graph(g) => writer.write_graph(slot, vm_graph(g)?),
        _ => writer.write_null(slot),
    }
}

thread_local! {
    /// The VM graph of each graph value this thread converted that is still alive.
    static VM_GRAPHS: RefCell<Vec<(Weak<SimpleGraph>, Arc<VmGraph>)>> = const { RefCell::new(vec![]) };
}

/// A `partiql_value` graph as the VM holds it, sharing its topology. One graph value gives the
/// same VM graph on every run, so what the VM keeps with it, such as its seed indexes, lasts
/// as long as the value, as `partiql-eval`'s does with the value itself.
fn vm_graph(graph: &partiql_value::Graph) -> partiql_vm::Result<GraphHandle> {
    let g = match graph {
        partiql_value::Graph::Simple(g) => g,
        partiql_value::Graph::Store(store) => return Ok(GraphHandle::from(store.clone())),
        _ => return Err(EngineError::NotImplemented),
    };
    VM_GRAPHS.with(|graphs| {
        let mut graphs = graphs.borrow_mut();
        graphs.retain(|(value, _)| value.strong_count() > 0);
        // A held `Weak` keeps the allocation, so no other graph value takes its address
        if let Some((_, vm)) = graphs
            .iter()
            .find(|(value, _)| value.as_ptr() == Rc::as_ptr(g))
        {
            return Ok(GraphHandle::from(Arc::clone(vm)));
        }
        let vm = VmGraph::try_from_simple(g)?;
        graphs.push((Rc::downgrade(g), Arc::clone(&vm)));
        Ok(GraphHandle::from(vm))
    })
}

/// A `partiql_value` datetime written into the VM, its fraction of a second rounded to
/// microseconds; `None` for one the VM can't hold (an offset with seconds).
enum VmDateTime {
    Date(partiql_vm::value::Date),
    Time(partiql_vm::value::Time),
    Timestamp(partiql_vm::value::Timestamp),
}

/// A timestamp whose fraction rounds to microseconds, but not past year 9999, `partiql_value`'s
/// last, so that the value converts back.
fn until_9999(
    date: partiql_vm::value::Date,
    hms: (u8, u8, u8),
    nanos: u32,
    offset: partiql_vm::value::Offset,
    precision: u8,
) -> Option<partiql_vm::value::Timestamp> {
    use partiql_vm::value::Timestamp;
    let rounded = Timestamp::from_local_nano(date, hms, nanos, offset, precision)?;
    match rounded.local().0.ymd().0 > 9999 {
        true => Timestamp::from_local_nano(date, hms, nanos / 1_000 * 1_000, offset, precision),
        false => Some(rounded),
    }
}

fn datetime_to_vm(value: &partiql_value::DateTime) -> Option<VmDateTime> {
    use partiql_value::DateTime as D;
    use partiql_vm::value::{Date, Offset, Time, MAX_PRECISION};
    let precision = |nanos: u32| if nanos == 0 { 0 } else { MAX_PRECISION };
    Some(match value {
        D::Date(d) => VmDateTime::Date(Date::from_ymd(d.year(), u8::from(d.month()), d.day())?),
        D::Time(t) | D::TimeWithTz(t, _) => {
            let offset = match value {
                D::TimeWithTz(_, o) if o.seconds_past_minute() == 0 => {
                    Offset::minutes(i32::from(o.whole_minutes()))?
                }
                D::TimeWithTz(..) => return None,
                _ => Offset::NONE,
            };
            let nanos = t.nanosecond();
            VmDateTime::Time(Time::from_hms_nano(
                t.hour(),
                t.minute(),
                t.second(),
                nanos,
                offset,
                precision(nanos),
            )?)
        }
        D::Timestamp(ts) => {
            let date = Date::from_ymd(ts.year(), u8::from(ts.month()), ts.day())?;
            let nanos = ts.nanosecond();
            VmDateTime::Timestamp(until_9999(
                date,
                (ts.hour(), ts.minute(), ts.second()),
                nanos,
                Offset::NONE,
                precision(nanos),
            )?)
        }
        D::TimestampWithTz(ts) => {
            let o = ts.offset();
            if o.seconds_past_minute() != 0 {
                return None;
            }
            let offset = Offset::minutes(i32::from(o.whole_minutes()))?;
            let date = Date::from_ymd(ts.year(), u8::from(ts.month()), ts.day())?;
            let nanos = ts.nanosecond();
            VmDateTime::Timestamp(until_9999(
                date,
                (ts.hour(), ts.minute(), ts.second()),
                nanos,
                offset,
                precision(nanos),
            )?)
        }
        _ => return None,
    })
}

/// A datetime the VM can't hold (an offset with seconds).
fn unsupported_datetime(dt: &partiql_value::DateTime) -> EngineError {
    EngineError::TypeError(format!("a datetime the VM can't hold: {dt:?}"))
}

fn write_nested_value(vw: &mut ValueWriter<'_, '_>, value: &Value) -> partiql_vm::Result<()> {
    match value {
        Value::Null | Value::Missing => vw.put_null(),
        Value::Boolean(b) => vw.put_bool(*b),
        Value::Integer(i) => vw.put_i64(*i),
        Value::Real(f) => vw.put_f64(f64::from(*f)),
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
        Value::DateTime(dt) => match datetime_to_vm(dt) {
            Some(VmDateTime::Date(d)) => vw.put_date(d),
            Some(VmDateTime::Time(t)) => vw.put_time(t),
            Some(VmDateTime::Timestamp(t)) => vw.put_timestamp(t),
            None => Err(unsupported_datetime(dt)),
        },
        Value::Interval(i) => vw.put_interval(**i),
        Value::Graph(g) => vw.put_graph(vm_graph(g)?),
        _ => vw.put_null(),
    }
}

// =============================================================================
// Catalog Implementations
// =============================================================================
