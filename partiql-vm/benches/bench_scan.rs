//! Scans of a table whose source loads fields by name, in both modes: one field of ten, a filter and a sum over
//! three, a GROUP BY and a nested loop join.

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use partiql_catalog::catalog::{MutableCatalog, PartiqlCatalog, TypeEnvEntry};
use partiql_common::catalog::EntryId;
use partiql_logical_planner::{LogicalPlanner, VarRefResolution};
use partiql_types::{PartiqlShapeBuilder, StructConstraint, StructType};
use partiql_value::BindingsName;
use partiql_vm::source::{
    field_matches, BufferStability, CatalogScans, DataSource, DataSourceHandle, DataSourceMetadata,
    PhysicalType, RegisterWriter, ScanId, ScanLayout, ScanSource, ScanSourceType,
};
use partiql_vm::{
    CompilationCatalog, CompilationContext, EvaluationMode, ExecutionCatalog, ExecutionContext,
    ExecutionResult, PartiQLVM, PlanCompiler, Result,
};
use std::collections::HashMap;
use std::sync::Arc;

const FIELDS: [&str; 10] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];

/// `rows` rows of [`FIELDS`], where field `f` of row `r` is `(r * (f + 1)) % 1000`.
struct Numbers {
    rows: i64,
    next: i64,
    /// Each register to fill, with its field.
    fields: Vec<(u16, i64)>,
}

impl DataSource for Numbers {
    fn open(&mut self) -> Result<()> {
        self.next = 0;
        Ok(())
    }

    fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> Result<bool> {
        if self.next == self.rows {
            return Ok(false);
        }
        for (slot, field) in &self.fields {
            writer.write_i64(*slot, self.next * (field + 1) % 1000)?;
        }
        self.next += 1;
        Ok(true)
    }

    fn close(&mut self) -> Result<()> {
        Ok(())
    }
}

struct ByName;

impl DataSourceMetadata for ByName {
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
        Some(DataSourceHandle::new(EntryId::from(0u64), Arc::new(ByName)))
    }
}

struct Tables {
    rows: i64,
    layouts: HashMap<ScanId, ScanLayout>,
}

impl ExecutionCatalog for Tables {
    fn prepare(&mut self, scans: &CatalogScans) {
        for (id, _, layout) in scans.iter() {
            self.layouts.insert(id, layout.clone());
        }
    }

    fn create(&self, id: ScanId) -> Result<Box<dyn DataSource>> {
        let field = |name: &BindingsName<'_>| {
            FIELDS
                .iter()
                .position(|f| field_matches(name, f))
                .expect("a field") as i64
        };
        let fields = self.layouts[&id]
            .projections
            .iter()
            .map(|p| match &p.source.source_type {
                ScanSourceType::FieldPath(name) => (p.target_slot, field(name)),
                other => panic!("a scan of {other:?}"),
            })
            .collect();
        Ok(Box::new(Numbers {
            rows: self.rows,
            next: 0,
            fields,
        }))
    }
}

/// A VM ready to run `query` over a table `t` of `rows` rows.
fn vm(query: &str, rows: i64, mode: EvaluationMode) -> PartiQLVM {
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
    let logical = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static)
        .lower(&parsed)
        .expect("lower");
    let mut context = CompilationContext::new();
    let id = context.add_catalog("default", Arc::new(Names));
    let compiled = PlanCompiler::new(&context, mode)
        .compile(&logical)
        .expect("compile");
    let mut tables = Tables {
        rows,
        layouts: HashMap::new(),
    };
    tables.prepare(&compiled.scans_for_catalog(id));
    let mut execution = ExecutionContext::new();
    execution.add_catalog(id, Box::new(tables));
    PartiQLVM::new(compiled, &execution).expect("a VM")
}

fn bench_scan(c: &mut Criterion) {
    let cases = [
        ("one_field", 100_000, "SELECT COUNT(t.d) AS n FROM t"),
        (
            "filter_sum",
            100_000,
            "SELECT SUM(t.b + t.c) AS s FROM t WHERE t.a < 900",
        ),
        (
            "group_by",
            100_000,
            "SELECT t.a AS g, SUM(t.b) AS s FROM t GROUP BY t.a",
        ),
        ("order_by", 100_000, "SELECT t.a, t.b FROM t ORDER BY t.c"),
        (
            "join",
            500,
            "SELECT COUNT(*) AS n FROM t AS x, t AS y WHERE x.a = y.b",
        ),
    ];
    let mut group = c.benchmark_group("scan");
    group.sample_size(20);
    for (name, rows, query) in cases {
        group.throughput(Throughput::Elements(rows as u64));
        for (mode_name, mode) in [
            ("permissive", EvaluationMode::Permissive),
            ("strict", EvaluationMode::Strict),
        ] {
            let mut vm = vm(query, rows, mode);
            group.bench_function(BenchmarkId::new(name, mode_name), |b| {
                b.iter(|| {
                    let ExecutionResult::Query(mut rows) = vm.execute().expect("execute");
                    let mut n = 0;
                    while let Some(row) = rows.next() {
                        row.expect("a row");
                        n += 1;
                    }
                    n
                });
            });
        }
    }
    group.finish();
}

criterion_group!(benches, bench_scan);
criterion_main!(benches);
