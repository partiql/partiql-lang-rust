//! Benches of the SQL/JSON path reader and evaluator, single-threaded. The documents are parsed to tapes before
//! the timer starts, and each call reuses one warm `PathScratch`.
//!
//! | Bench | Path | What it measures |
//! |---|---|---|
//! | P0 | Compile `lax $.a.b`, and a 200-character path | Compile time, once per query |
//! | P1 | `lax $.a.b` | One member chain |
//! | P2 | `strict $.a.b` | The strict checks |
//! | P3 | `lax $.items[*].sku` over 10-element arrays | Array steps and unwrapping |
//! | P4 | `lax $.xs ? (@ > 5)` over 1,000-element arrays, of integers, and of doubles against a decimal literal | Filters, comparison, and the cost of a step |
//! | P4 members | `lax $.xs ? (@.a.b.c.d.e.f.g.h == 1)` over 100-element arrays | A long member chain in a filter, run per element |
//! | P5 | `lax $.a.n * 2 + 1`, over INTEGER and over DECIMAL | Arithmetic |
//! | P6 | `lax $.a.n.double()`, `lax $.a.b.string()`, `lax $.o.keyvalue()` over 20-member objects, and `.date()` in a filter | Item methods and the arena |
//!
//! P1 to P3 and P5 run on a working set that fits in cache (1,000 documents of about 300 bytes) and on a larger
//! one (100,000 documents). Each reports time per document.

use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use partiql_json::path::{compile, JsonPath, PathLimits, PathScratch};
use partiql_json_item::JsonItem;

const SMALL: usize = 1_000;
const LARGE: usize = 100_000;

/// A document of about 300 bytes, three levels deep, with a 10-element array.
fn doc(i: usize, decimal: bool) -> String {
    let n = if decimal {
        format!("{}.25", i % 1000)
    } else {
        (i % 1000).to_string()
    };
    let items: Vec<String> = (0..10)
        .map(|k| format!(r#"{{"sku":"S{:04}","q":{}}}"#, (i + k) % 10_000, k))
        .collect();
    format!(
        r#"{{"id":{i},"name":"user {i}","active":true,"a":{{"b":"v{i}","n":{n},"c":{{"d":[1,2]}}}},"items":[{}],"note":null}}"#,
        items.join(",")
    )
}

fn docs(n: usize, decimal: bool) -> Vec<JsonItem> {
    (0..n)
        .map(|i| partiql_json::parse(&doc(i, decimal), false).unwrap())
        .collect()
}

fn run_all(path: &JsonPath, docs: &[JsonItem], scratch: &mut PathScratch) -> usize {
    let bound = path.bind(&[]).unwrap();
    let limits = PathLimits::default();
    let mut total = 0;
    for d in docs {
        let r = path
            .evaluate(&bound, scratch, d.view(), &[], &limits)
            .unwrap();
        total += r.len();
    }
    total
}

fn bench_compile(c: &mut Criterion) {
    let mut g = c.benchmark_group("P0 compile");
    let long = format!(
        "lax $.items[*] ? (@.sku starts with \"S1\" && @.q > 3 || exists (@.x[last])).sku{}",
        ".a".repeat(60)
    );
    for (name, p) in [("lax $.a.b", "lax $.a.b".to_string()), ("200 chars", long)] {
        g.bench_function(name, |b| b.iter(|| compile(black_box(&p), &[]).unwrap()));
    }
    g.finish();
}

fn bench_paths(c: &mut Criterion) {
    let ints = (docs(SMALL, false), docs(LARGE, false));
    let decs = (docs(SMALL, true), docs(LARGE, true));
    let cases = [
        ("P1", "lax $.a.b", false),
        ("P2", "strict $.a.b", false),
        ("P3", "lax $.items[*].sku", false),
        ("P5 integer", "lax $.a.n * 2 + 1", false),
        ("P5 decimal", "lax $.a.n * 2 + 1", true),
    ];
    for (name, path, decimal) in cases {
        let p = compile(path, &[]).unwrap();
        let (small, large) = if decimal { &decs } else { &ints };
        let mut g = c.benchmark_group(name);
        let mut scratch = PathScratch::new();
        for (set, docs) in [("cached", small), ("large", large)] {
            g.throughput(Throughput::Elements(docs.len() as u64));
            g.bench_with_input(BenchmarkId::new(path, set), docs, |b, docs| {
                b.iter(|| run_all(&p, docs, &mut scratch))
            });
        }
        g.finish();
    }
}

fn bench_filter(c: &mut Criterion) {
    let ints = format!(
        "{{\"xs\":[{}]}}",
        (0..1000)
            .map(|i| (i % 10).to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    let doubles = format!(
        "{{\"xs\":[{}]}}",
        (0..1000)
            .map(|i| format!("{}.5e0", i % 10))
            .collect::<Vec<_>>()
            .join(",")
    );
    let member = r#"{"a":{"b":{"c":{"d":{"e":{"f":{"g":{"h":1}}}}}}}}"#;
    let members = format!("{{\"xs\":[{}]}}", vec![member; 100].join(","));
    let mut g = c.benchmark_group("P4");
    let mut scratch = PathScratch::new();
    for (name, text, path, items) in [
        ("integers", ints, "lax $.xs ? (@ > 5)", 1000),
        ("doubles", doubles, "lax $.xs ? (@ > 5.25)", 1000),
        (
            "members",
            members,
            "lax $.xs ? (@.a.b.c.d.e.f.g.h == 1)",
            100,
        ),
    ] {
        let docs: Vec<JsonItem> = (0..100)
            .map(|_| partiql_json::parse(&text, false).unwrap())
            .collect();
        let p = compile(path, &[]).unwrap();
        // Per item, a filter visit and a pair, and the member steps. The throughput is in items.
        g.throughput(Throughput::Elements(100 * items));
        g.bench_function(name, |b| b.iter(|| run_all(&p, &docs, &mut scratch)));
    }
    g.finish();
}

fn bench_methods(c: &mut Criterion) {
    let decs = docs(SMALL, true);
    let objects: Vec<JsonItem> = (0..SMALL)
        .map(|i| {
            let members: Vec<String> = (0..20).map(|k| format!(r#""m{k}":{}"#, i + k)).collect();
            partiql_json::parse(&format!(r#"{{"o":{{{}}}}}"#, members.join(",")), false).unwrap()
        })
        .collect();
    let dates: Vec<JsonItem> = (0..100)
        .map(|i| {
            let xs: Vec<String> = (0..100)
                .map(|k| format!(r#""2024-{:02}-{:02}""#, (i + k) % 12 + 1, k % 28 + 1))
                .collect();
            partiql_json::parse(&format!(r#"{{"xs":[{}]}}"#, xs.join(",")), false).unwrap()
        })
        .collect();
    let mut g = c.benchmark_group("P6");
    let mut scratch = PathScratch::new();
    for (name, path, docs) in [
        ("double", "lax $.a.n.double()", &decs),
        ("string", "lax $.a.n.string()", &decs),
        ("keyvalue", "lax $.o.keyvalue()", &objects),
        (
            "date filter",
            "lax $.xs ? (@.date() > \"2024-06-30\".date())",
            &dates,
        ),
    ] {
        let p = compile(path, &[]).unwrap();
        g.throughput(Throughput::Elements(docs.len() as u64));
        g.bench_with_input(BenchmarkId::new(name, path), docs, |b, docs| {
            b.iter(|| run_all(&p, docs, &mut scratch))
        });
    }
    g.finish();
}

criterion_group!(
    benches,
    bench_compile,
    bench_paths,
    bench_filter,
    bench_methods
);
criterion_main!(benches);
