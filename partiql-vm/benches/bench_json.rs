//! Benches of `JSON(...)`, `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` in queries, on both engines
//! (EXPERIMENTAL). Each query counts over a table `t`, and each count is checked before it is timed. B4 and B7
//! count the rows that match, and a predicate that matches no row must count 0, so a broken path fails the check.
//!
//! | Bench | Query, over `t AS x` | What it measures |
//! |---|---|---|
//! | B0 | `COUNT(x.s)`, and `COUNT(x.j)` | The control: the scan and the count. Subtract it from the others |
//! | B1 | `COUNT(JSON(x.s))` | Parsing JSON text into a value of type JSON |
//! | B2 | `COUNT(JSON_VALUE(x.s, 'lax $.a.b'))` | A parse, a member chain and a string copy |
//! | B3 | `COUNT(JSON_VALUE(x.j, 'lax $.a.b'))` | The member chain on a value of type JSON, with no parse |
//! | B4 | `COUNT(*) ... WHERE JSON_EXISTS(x.s, 'lax $.a')` | A parse and one member |
//! | B5 | `COUNT(*) FROM t AS x, JSON_QUERY(JSON(x.s), 'lax $.items') AS i` | Iterating a 10-element array in `FROM` |
//! | B6 | B1 and B2 on texts of 1 MB | Large documents |
//! | B7 | `COUNT(*) ... WHERE JSON_EXISTS(x.s, 'lax $.xs ? (@ > 5)')` over 1,000-element arrays | A filter over a long array |
//!
//! `s` holds JSON text of about 330 bytes, nested three levels, and `j` the same documents as values of type JSON.
//! The rows come from a fixed formula, so every run reads the same texts.
//!
//! What each bench is sensitive to. The CI runner is shared, so a bench whose working set sits near a cache size can
//! jump between two speeds from run to run. These sizes keep away from that edge:
//! - B0 to B5 read 1,000 rows, about 330 KB of text, so the table and every buffer fit in a 1 MB L2 cache. They
//!   measure the CPU work per row, and a change in their time is a change in code.
//! - B6 reads 4 texts of 1 MB in order. That is past the L2 cache, but the parse is much slower than a sequential
//!   read from memory, so where the text sits matters little.
//! - B7 reads 100 rows of about 2 KB, and spends its time in the filter, not in memory.
//!
//! On an x86_64 host at a load below 4, three runs of the whole file differed by at most 10% per bench (B3 on the
//! VM), and most by under 3%. That is far inside the Benchmark workflow's 150% alert.
//!
//! Set `PARTIQL_JSON_BENCH_ROWS` for another row count in B0 to B5. A table larger than the L3 cache measures
//! memory latency as well, and its numbers are not comparable with the default's. 1,000,000 rows need about 14 GB
//! of memory, for both engines' copies of the table.
//!
//! The targets. On the VM, B1 and B2, each minus B0, aim for at most about 2,100 ns and 1,150 ns per row at 1,000,000
//! rows on a 2.5 GHz Xeon (Platinum 8259CL), single-threaded. When B2's one-pass read was added (#959), they took
//! about 1,530 ns and 670 ns there, measured the same way, with `PARTIQL_JSON_BENCH_ROWS=1000000`. At the default
//! 1,000 rows both are below the targets too. B2 reads a path of member steps over text in one pass, which checks the
//! text and builds only the member's value.

use std::borrow::Cow;
use std::hint::black_box;
use std::sync::Arc;

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use indexmap::IndexSet;
use partiql_catalog::catalog::{MutableCatalog, PartiqlCatalog, SharedCatalog, TypeEnvEntry};
use partiql_catalog::context::SystemContext;
use partiql_common::catalog::EntryId;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::eval::{BasicContext, EvalPlan};
use partiql_eval::plan::EvaluatorPlanner;
use partiql_json_item::JsonItem;
use partiql_logical_planner::{LogicalPlanner, VarRefResolution};
use partiql_parser::Parser;
use partiql_types::{PartiqlShapeBuilder, StructConstraint, StructType};
use partiql_value::{tuple, Bag, BindingsName, DateTime, Value};
use partiql_vm::source::{
    field_matches, BufferStability, CatalogScans, DataSource, DataSourceHandle, DataSourceMetadata,
    PhysicalType, RegisterWriter, ScanId, ScanLayout, ScanSource, ScanSourceType,
};
use partiql_vm::value::{FieldShape, RowShape};
use partiql_vm::{
    CompilationCatalog, CompilationContext, EvaluationMode, ExecutionCatalog, ExecutionContext,
    ExecutionResult, PartiQLVM, PlanCompiler,
};

/// The rows of B0 to B5 by default: about 330 KB of text, inside a 1 MB L2 cache.
const DEFAULT_ROWS: usize = 1_000;
/// The rows of B6, and the size of each text.
const LARGE_ROWS: usize = 4;
const LARGE_BYTES: usize = 1 << 20;
/// The rows of B7, and the length of each array.
const FILTER_ROWS: usize = 100;
const FILTER_LEN: usize = 1_000;

/// A document of about 330 bytes, three levels deep, with a 10-element array in `items`.
fn doc(i: usize) -> String {
    let items: Vec<String> = (0..10)
        .map(|k| format!(r#"{{"sku":"S{:04}","q":{}}}"#, (i + k) % 10_000, k))
        .collect();
    format!(
        r#"{{"id":{i},"name":"user {i}","active":true,"a":{{"b":"v{i}","n":{},"c":{{"d":[1,2]}}}},"items":[{}],"note":null}}"#,
        i % 1000,
        items.join(",")
    )
}

/// A document of at least `bytes` bytes: `a.b` first, then an array of [`doc`]s.
fn large_doc(i: usize, bytes: usize) -> String {
    let mut text = format!(r#"{{"a":{{"b":"large {i}"}},"rows":["#);
    let mut k = 0;
    while text.len() < bytes {
        if k > 0 {
            text.push(',');
        }
        text.push_str(&doc(i * 10_000 + k));
        k += 1;
    }
    text.push_str("]}");
    text
}

/// A document whose `xs` holds `len` items: `len - 1` integers from 0 to 5, then a 6. Only the last item passes
/// `@ > 5`, so the filter visits every item, and no item passes `@ > 6`.
fn filter_doc(i: usize, len: usize) -> String {
    let xs: Vec<String> = (0..len - 1).map(|k| ((i + k) % 6).to_string()).collect();
    format!(r#"{{"xs":[{},6]}}"#, xs.join(","))
}

/// One table: its texts, and the same documents parsed. The texts are leaked once, because the VM source hands
/// the VM a `&str` that must outlive the scan.
struct Table {
    texts: &'static [String],
    items: Vec<JsonItem>,
}

impl Table {
    fn new(texts: Vec<String>) -> Arc<Self> {
        let items = texts
            .iter()
            .map(|t| partiql_json::parse(t, false).expect("a generated document is valid"))
            .collect();
        Arc::new(Table {
            texts: Vec::leak(texts),
            items,
        })
    }

    fn len(&self) -> usize {
        self.texts.len()
    }

    /// The table as the legacy engine reads it: a bag of `{'s': ..., 'j': ...}`.
    fn to_value(&self) -> Value {
        let rows: Bag = self
            .texts
            .iter()
            .zip(&self.items)
            .map(|(s, j)| Value::from(tuple![("s", s.as_str()), ("j", j.clone())]))
            .collect();
        Value::from(rows)
    }
}

/// The rows of B0 to B5. A value that isn't a count of rows is an error, so a typo never times the default.
fn rows() -> usize {
    match std::env::var("PARTIQL_JSON_BENCH_ROWS") {
        Ok(n) => match n.parse() {
            Ok(rows) if rows > 0 => rows,
            _ => panic!("PARTIQL_JSON_BENCH_ROWS is `{n}`, not a count above 0"),
        },
        Err(_) => DEFAULT_ROWS,
    }
}

/// The type environment both planners see: `t` is a table of open structs.
fn catalog() -> PartiqlCatalog {
    let mut catalog = PartiqlCatalog::default();
    let mut shapes = PartiqlShapeBuilder::default();
    let row = shapes.new_struct(StructType::new(IndexSet::from([StructConstraint::Open(
        true,
    )])));
    catalog
        .add_type_entry(TypeEnvEntry::new("t", &[], row))
        .expect("a new entry");
    catalog
}

// ---------------------------------------------------------------- the legacy engine

/// A query planned on the legacy engine, with its context, which every run reuses.
struct Legacy {
    plan: EvalPlan,
    ctx: BasicContext<'static>,
}

impl Legacy {
    fn new(query: &str, table: &Table) -> Self {
        let catalog = catalog().to_shared_catalog();
        let parsed = Parser::default().parse(query).expect("the query parses");
        let logical = LogicalPlanner::new(&catalog as &dyn SharedCatalog)
            .lower(&parsed)
            .expect("the query lowers");
        let plan = EvaluatorPlanner::new(partiql_eval::plan::EvaluationMode::Permissive, &catalog)
            .compile(&logical)
            .expect("the query plans");
        let bindings = MapBindings::from(tuple![("t", table.to_value())]);
        let sys = SystemContext {
            now: DateTime::from_system_now_utc(),
        };
        Legacy {
            plan,
            ctx: BasicContext::new(bindings, sys),
        }
    }

    /// The `n` of the query's one row.
    fn run(&self) -> i64 {
        let out = self
            .plan
            .execute(&self.ctx)
            .unwrap_or_else(|e| panic!("the query fails: {:?}", e.errors));
        let Value::Bag(bag) = &out.result else {
            panic!("a count query returns a bag, not {}", out.result);
        };
        let Some(Value::Tuple(row)) = bag.iter().next() else {
            panic!("a count query returns one tuple");
        };
        match row.get(&BindingsName::CaseSensitive(Cow::Borrowed("n"))) {
            Some(Value::Integer(n)) => *n,
            other => panic!("the count is not an integer: {other:?}"),
        }
    }
}

// ---------------------------------------------------------------- the VM

struct Meta;

impl DataSourceMetadata for Meta {
    fn buffer_stability(&self) -> BufferStability {
        BufferStability::UntilClose
    }

    fn resolve(&self, field: &BindingsName<'_>) -> Option<ScanSource> {
        let ty = match field {
            f if field_matches(f, "s") => PhysicalType::Str,
            f if field_matches(f, "j") => PhysicalType::Dynamic,
            _ => return None,
        };
        Some(ScanSource::field(field, ty))
    }

    fn is_collection(&self) -> bool {
        true
    }

    fn is_ordered(&self) -> bool {
        false
    }
}

const ENTRY: u64 = 0;

struct VmCompilationCatalog;

impl CompilationCatalog for VmCompilationCatalog {
    fn get_table(&self, path: &[BindingsName<'_>]) -> Option<DataSourceHandle> {
        match path {
            [BindingsName::CaseSensitive(name) | BindingsName::CaseInsensitive(name)]
                if name.eq_ignore_ascii_case("t") =>
            {
                Some(DataSourceHandle::new(EntryId::from(ENTRY), Arc::new(Meta)))
            }
            _ => None,
        }
    }
}

struct VmExecutionCatalog {
    table: Arc<Table>,
    scans: Vec<(ScanId, ScanLayout)>,
}

impl ExecutionCatalog for VmExecutionCatalog {
    fn prepare(&mut self, scans: &CatalogScans) {
        self.scans = scans.iter().map(|(s, _, l)| (s, l.clone())).collect();
    }

    fn create(&self, scan: ScanId) -> partiql_vm::Result<Box<dyn DataSource>> {
        let (_, layout) = self
            .scans
            .iter()
            .find(|(s, _)| *s == scan)
            .expect("a prepared scan");
        let slots = layout
            .projections
            .iter()
            .map(|p| match &p.source.source_type {
                ScanSourceType::FieldPath(name) if field_matches(name, "s") => {
                    (p.target_slot, Column::S)
                }
                ScanSourceType::FieldPath(name) if field_matches(name, "j") => {
                    (p.target_slot, Column::J)
                }
                other => panic!("the benches read only s and j, not {other:?}"),
            })
            .collect();
        Ok(Box::new(Source {
            table: self.table.clone(),
            slots,
            row: 0,
        }))
    }
}

#[derive(Clone, Copy)]
enum Column {
    S,
    J,
}

struct Source {
    table: Arc<Table>,
    slots: Vec<(u16, Column)>,
    row: usize,
}

impl DataSource for Source {
    fn open(&mut self) -> partiql_vm::Result<()> {
        self.row = 0;
        Ok(())
    }

    fn next_row(&mut self, w: &mut RegisterWriter<'_, '_>) -> partiql_vm::Result<bool> {
        let r = self.row;
        if r >= self.table.len() {
            return Ok(false);
        }
        self.row += 1;
        for &(slot, column) in &self.slots {
            match column {
                Column::S => w.write_str(slot, self.table.texts[r].as_str())?,
                Column::J => w.write_json(slot, &self.table.items[r])?,
            }
        }
        Ok(true)
    }

    fn close(&mut self) -> partiql_vm::Result<()> {
        Ok(())
    }
}

/// A query compiled for the VM, which every run executes again.
struct Vm {
    vm: PartiQLVM,
    /// The register of the count, looked up once from the result shape.
    n: usize,
}

impl Vm {
    fn new(query: &str, table: &Arc<Table>) -> Self {
        let catalog = catalog().to_shared_catalog();
        let parsed = Parser::default().parse(query).expect("the query parses");
        let logical = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static)
            .lower(&parsed)
            .expect("the query lowers");
        let mut cctx = CompilationContext::new();
        let catalog_id = cctx.add_catalog("default", Arc::new(VmCompilationCatalog));
        let compiled = PlanCompiler::new(&cctx, EvaluationMode::Permissive)
            .compile(&logical)
            .expect("the query compiles");
        let mut exec = VmExecutionCatalog {
            table: table.clone(),
            scans: vec![],
        };
        exec.prepare(&compiled.scans_for_catalog(catalog_id));
        let mut ectx = ExecutionContext::new();
        ectx.add_catalog(catalog_id, Box::new(exec));
        let vm = PartiQLVM::new(compiled, &ectx).expect("a VM");
        let RowShape::Struct(fields) = vm.shape().row_shape() else {
            panic!("a count query returns a struct");
        };
        let [FieldShape {
            value: RowShape::Register(n, _),
            ..
        }] = fields.as_slice()
        else {
            panic!("a count query returns one field, in a register");
        };
        let n = *n;
        Vm { vm, n }
    }

    /// The `n` of the query's one row.
    fn run(&mut self) -> i64 {
        let n = self.n;
        let ExecutionResult::Query(mut rows) = self.vm.execute().expect("an execution");
        let row = rows.next().expect("one row").expect("the query runs");
        row.get_i64(n).expect("the count is an integer")
    }
}

// ---------------------------------------------------------------- the benches

/// Checks that `query` counts `expected` over `table` on both engines.
fn check(query: &str, table: &Arc<Table>, expected: i64) {
    assert_eq!(Legacy::new(query, table).run(), expected, "legacy: {query}");
    assert_eq!(Vm::new(query, table).run(), expected, "vm: {query}");
}

/// Benches `query` over `table` on both engines, after checking that each counts `expected`.
fn bench_query(c: &mut Criterion, group: &str, query: &str, table: &Arc<Table>, expected: i64) {
    let legacy = Legacy::new(query, table);
    let mut vm = Vm::new(query, table);
    assert_eq!(legacy.run(), expected, "legacy: {query}");
    assert_eq!(vm.run(), expected, "vm: {query}");

    let mut g = c.benchmark_group(group);
    g.throughput(Throughput::Elements(table.len() as u64));
    g.bench_function(BenchmarkId::new("legacy", table.len()), |b| {
        b.iter(|| black_box(legacy.run()))
    });
    g.bench_function(BenchmarkId::new("vm", table.len()), |b| {
        b.iter(|| black_box(vm.run()))
    });
    g.finish();
}

fn bench_json(c: &mut Criterion) {
    let table = Table::new((0..rows()).map(doc).collect());
    let n = table.len() as i64;
    let count = |f: &str| format!("SELECT COUNT({f}) AS n FROM t AS x");
    let matches =
        |p: &str| format!("SELECT COUNT(*) AS n FROM t AS x WHERE JSON_EXISTS(x.s, '{p}')");
    // A path that matches no row counts 0, so the B4 check can fail.
    check(&matches("lax $.zz"), &table, 0);
    for (group, query, expected) in [
        ("B0 text", count("x.s"), n),
        ("B0 json", count("x.j"), n),
        ("B1 parse", count("JSON(x.s)"), n),
        (
            "B2 member of text",
            count("JSON_VALUE(x.s, 'lax $.a.b')"),
            n,
        ),
        (
            "B3 member of json",
            count("JSON_VALUE(x.j, 'lax $.a.b')"),
            n,
        ),
        ("B4 exists", matches("lax $.a"), n),
        (
            "B5 iterate",
            "SELECT COUNT(*) AS n FROM t AS x, JSON_QUERY(JSON(x.s), 'lax $.items') AS i".into(),
            10 * n,
        ),
    ] {
        bench_query(c, group, &query, &table, expected);
    }
    // The texts stay: `Table::new` leaks them. This frees only the parsed items.
    drop(table);

    let large = Table::new((0..LARGE_ROWS).map(|i| large_doc(i, LARGE_BYTES)).collect());
    let n = large.len() as i64;
    bench_query(c, "B6 large parse", &count("JSON(x.s)"), &large, n);
    bench_query(
        c,
        "B6 large member",
        &count("JSON_VALUE(x.s, 'lax $.a.b')"),
        &large,
        n,
    );
    // As above, this frees the parsed items, not the texts.
    drop(large);

    let filter = Table::new(
        (0..FILTER_ROWS)
            .map(|i| filter_doc(i, FILTER_LEN))
            .collect(),
    );
    let n = filter.len() as i64;
    // No item passes `@ > 6`, so the B7 check can fail.
    check(&matches("lax $.xs ? (@ > 6)"), &filter, 0);
    bench_query(c, "B7 filter", &matches("lax $.xs ? (@ > 5)"), &filter, n);
}

criterion_group!(benches, bench_json);
criterion_main!(benches);
