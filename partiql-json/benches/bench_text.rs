//! Benchmarks for the JSON text parser on rows of about 300 bytes, nested three levels.
//!
//! The rows come from a fixed seed, so every run parses the same texts. CI parses 10,000 rows. Set
//! `PARTIQL_JSON_BENCH_ROWS` for another count. serde_json's `from_str`, into `serde_json::Value` and into
//! `IgnoredAny`, runs as a reference only when `PARTIQL_JSON_BENCH_REFS` is set, so an update of serde_json can't
//! raise an alert.

use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use partiql_json::JsonTextParser;

const DEFAULT_ROWS: usize = 10_000;

/// SplitMix64, so the rows need no third-party generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn word(&mut self, len: usize) -> String {
        (0..len)
            .map(|_| char::from(b'a' + self.below(26) as u8))
            .collect()
    }
}

/// One row: an object with a nested object, which holds another, about 300 bytes. Each row has its own values,
/// and a few have an escape or a non-ASCII character in a string.
fn row(rng: &mut Rng) -> String {
    let id = rng.below(10_000_000);
    let name = format!("{} {}", rng.word(6), rng.word(8));
    let note = match rng.below(4) {
        0 => format!("{} \\\"quoted\\\" {}", rng.word(10), rng.word(12)),
        1 => format!("{} caf\u{e9} {}", rng.word(12), rng.word(10)),
        _ => format!("{} {} {}", rng.word(9), rng.word(7), rng.word(8)),
    };
    format!(
        concat!(
            r#"{{"id":{},"name":"{}","email":"{}@{}.com","active":{},"score":{}.{:02},"tags":["{}","{}","{}"],"#,
            r#""address":{{"street":"{} {} St","city":"{}","zip":"{:05}","#,
            r#""geo":{{"lat":{}.{:04},"lon":-{}.{:04}}}}},"note":"{}","balance":{:.3e}}}"#
        ),
        id,
        name,
        rng.word(8),
        rng.word(6),
        rng.below(2) == 0,
        rng.below(100),
        rng.below(100),
        rng.word(4),
        rng.word(5),
        rng.word(3),
        rng.below(10_000),
        rng.word(7),
        rng.word(9),
        rng.below(100_000),
        rng.below(90),
        rng.below(10_000),
        rng.below(180),
        rng.below(10_000),
        note,
        rng.below(1_000_000) as f64 * 1.5,
    )
}

fn rows(n: usize) -> Vec<String> {
    let mut rng = Rng(0x5eed_0001);
    (0..n).map(|_| row(&mut rng)).collect()
}

fn row_count() -> usize {
    match std::env::var("PARTIQL_JSON_BENCH_ROWS") {
        Ok(n) => match n.parse() {
            Ok(rows) if rows > 0 => rows,
            _ => panic!("PARTIQL_JSON_BENCH_ROWS is `{n}`, not a count above 0"),
        },
        Err(_) => DEFAULT_ROWS,
    }
}

fn bench_rows(c: &mut Criterion) {
    let rows = rows(row_count());
    let bytes: usize = rows.iter().map(String::len).sum();
    // The rows are what the benchmark says they are: JSON text of about 300 bytes on average.
    let mean = bytes / rows.len();
    assert!((250..=350).contains(&mean), "rows of {mean} bytes");
    let mut parser = JsonTextParser::new();
    for r in &rows {
        parser.parse(r, true).unwrap_or_else(|e| panic!("{r}: {e}"));
    }
    let mut group = c.benchmark_group("json_text_rows");
    group.sample_size(20);
    group.measurement_time(Duration::from_secs(10));
    group.throughput(Throughput::Bytes(bytes as u64));

    for unique_keys in [false, true] {
        let id = if unique_keys {
            "parse_unique_keys"
        } else {
            "parse"
        };
        group.bench_function(BenchmarkId::new(id, rows.len()), |b| {
            let mut parser = JsonTextParser::new();
            b.iter(|| {
                for r in &rows {
                    black_box(parser.parse(black_box(r), unique_keys).is_ok());
                }
            })
        });
    }

    // The same rows with their last brace gone, so each fails at its end: the fast path reads the row, and the exact
    // path reads it again for the error
    let invalid: Vec<&str> = rows.iter().map(|r| &r[..r.len() - 1]).collect();
    group.bench_function(BenchmarkId::new("parse_invalid", rows.len()), |b| {
        let mut parser = JsonTextParser::new();
        b.iter(|| {
            for r in &invalid {
                black_box(parser.parse(black_box(r), false).is_err());
            }
        })
    });

    if std::env::var_os("PARTIQL_JSON_BENCH_REFS").is_some() {
        group.bench_function(BenchmarkId::new("serde_json_value", rows.len()), |b| {
            b.iter(|| {
                for r in &rows {
                    black_box(serde_json::from_str::<serde_json::Value>(black_box(r)).is_ok());
                }
            })
        });
        group.bench_function(BenchmarkId::new("serde_json_ignored", rows.len()), |b| {
            b.iter(|| {
                for r in &rows {
                    black_box(serde_json::from_str::<serde::de::IgnoredAny>(black_box(r)).is_ok());
                }
            })
        });
    }
    group.finish();
}

criterion_group!(benches, bench_rows);
criterion_main!(benches);
