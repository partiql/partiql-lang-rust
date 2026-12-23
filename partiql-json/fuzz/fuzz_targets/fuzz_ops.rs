#![no_main]
//! A path and a JSON text, split at the first NUL byte, as in `fuzz_path_eval`, through `JSON_VALUE`, `JSON_QUERY`
//! and `JSON_EXISTS`. A hash of the input picks the options, and a value for each `PASSING` argument. Nothing may
//! panic, and no call may fail with INTERNAL_ERROR. A second call on the same scratch must give the first one's
//! answer.

use libfuzzer_sys::fuzz_target;
use partiql_json::cast::SqlJsonType;
use partiql_json::ops::{
    json_exists, json_query, json_value, IntWidth, JsonExistsOn, JsonOpSite, JsonQueryOn, JsonQueryOptions,
    JsonQuotes, JsonValueOptions, JsonWrapper, OpCx, OpScratch, PassingSpec, SqlIn,
};
use partiql_json::path::{compile, PathError, PathLimits};
use partiql_json::{JsonError, JsonErrorCode};
use partiql_json_item::{JsonDate, JsonTime};

const BUDGET: u64 = 100_000;

/// The most variables a path may name here.
const MAX_NAMES: usize = 16;

const DATE: JsonDate = JsonDate { year: 2026, month: 12, day: 17 };
const TIME: JsonTime = JsonTime { hour: 12, minute: 34, second: 56, nanosecond: 789_000_000 };

/// SplitMix64, seeded with an FNV-1a hash of the input.
struct Rng(u64);

impl Rng {
    fn new(data: &[u8]) -> Self {
        Rng(data.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
            (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
        }))
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[(self.next() % of.len() as u64) as usize]
    }

    fn flag(&mut self) -> bool {
        self.next() & 1 == 1
    }
}

const TEXT_TYPES: &[SqlJsonType] = &[
    SqlJsonType::String,
    SqlJsonType::Char(4),
    SqlJsonType::Varchar(Some(8)),
    SqlJsonType::Varchar(None),
];

const VALUE_TYPES: &[SqlJsonType] = &[
    SqlJsonType::String,
    SqlJsonType::Char(4),
    SqlJsonType::Varchar(Some(8)),
    SqlJsonType::Integer,
    SqlJsonType::BigInt,
    SqlJsonType::Decimal { precision: 10, scale: 2 },
    SqlJsonType::Double,
    SqlJsonType::Boolean,
    SqlJsonType::Date,
    SqlJsonType::Time,
    SqlJsonType::TimestampTz,
];

/// Runs `call` twice, and checks its answer.
fn check<T: std::fmt::Debug>(mut call: impl FnMut() -> Result<T, JsonError>) {
    let first = call();
    if let Err(e) = &first {
        assert_ne!(e.code(), JsonErrorCode::InternalError, "{e}");
    }
    let second = call();
    assert_eq!(format!("{first:?}"), format!("{second:?}"));
}

fuzz_target!(|data: &[u8]| {
    let Some(split) = data.iter().position(|b| *b == 0) else {
        return;
    };
    let (path, doc) = data.split_at(split);
    let (Ok(path), Ok(text)) = (std::str::from_utf8(path), std::str::from_utf8(&doc[1..])) else {
        return;
    };
    let mut names: Vec<String> = Vec::new();
    let compiled = loop {
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        match compile(path, &refs) {
            Err(PathError::InvalidJsonPath { reason, offset: None, .. }) if names.len() < MAX_NAMES => {
                let name = reason.strip_prefix("no PASSING argument is named ").expect("an unbound name");
                names.push(name.to_string());
            }
            Ok(p) => break p,
            Err(_) => return,
        }
    };
    let mut rng = Rng::new(data);
    let doc = partiql_json::parse(text, false).ok();
    let small = &text[..text.char_indices().nth(8).map_or(text.len(), |(i, _)| i)];
    let mut values = vec![
        SqlIn::Missing,
        SqlIn::Null,
        SqlIn::Bool(true),
        SqlIn::Int(2),
        SqlIn::Int(i64::MAX),
        SqlIn::Double(1.5e300),
        SqlIn::Double(f64::NAN),
        SqlIn::Decimal { mantissa: 125, scale: 2 },
        SqlIn::String(text),
        SqlIn::String(small),
        SqlIn::Date(DATE),
        SqlIn::Time(TIME, None),
        SqlIn::Time(TIME, Some(-480)),
        SqlIn::Timestamp(DATE, TIME, None),
        SqlIn::Timestamp(DATE, TIME, Some(60)),
        SqlIn::Other("BAG"),
    ];
    values.extend(doc.as_ref().map(|d| SqlIn::Json(d.view())));
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let (passing, specs): (Vec<SqlIn<'_>>, Vec<PassingSpec>) = refs
        .iter()
        .map(|_| {
            let value = rng.pick(&values);
            let format_json = matches!(value, SqlIn::String(_)) && rng.flag();
            let width = rng.pick(&[None, Some(IntWidth::BigInt)]);
            (value, PassingSpec::new(format_json, matches!(value, SqlIn::Json(_)), width))
        })
        .unzip();
    let site = JsonOpSite::new(&compiled, &refs, specs).expect("a site");
    let input = match &doc {
        Some(d) if rng.flag() => SqlIn::Json(d.view()),
        _ => SqlIn::String(text),
    };
    let cx = OpCx::new(PathLimits::default().with_max_steps(BUDGET), DATE);
    let mut scratch = OpScratch::new();

    let options = JsonValueOptions::new(rng.pick(VALUE_TYPES), rng.flag(), rng.flag());
    check(|| json_value(&site, &options, input, &passing, &mut scratch, &cx));

    const ON: &[JsonQueryOn] = &[JsonQueryOn::Null, JsonQueryOn::EmptyArray, JsonQueryOn::EmptyObject];
    let options = JsonQueryOptions::new(
        rng.flag().then(|| rng.pick(TEXT_TYPES)),
        rng.pick(&[JsonWrapper::Without, JsonWrapper::Conditional, JsonWrapper::Unconditional]),
        rng.pick(&[JsonQuotes::Keep, JsonQuotes::Omit]),
        rng.pick(ON),
        rng.pick(ON),
    );
    check(|| json_query(&site, &options, input, &passing, &mut scratch, &cx).map(|o| format!("{o:?}")));

    let on_error = rng.pick(&[JsonExistsOn::True, JsonExistsOn::False, JsonExistsOn::Unknown]);
    check(|| json_exists(&site, on_error, input, &passing, &mut scratch, &cx));
});
