//! A string with a huge exponent fails or rounds to zero at once, for every numeric type. PLK's time grows with the
//! exponent, so `'1d99999999'` cast to INT runs for minutes (partiql/partiql-lang-kotlin#2073).

use std::time::{Duration, Instant};

use partiql_json::cast::{json_value_cast, CastError, CastValue, SqlJsonType};
use partiql_json_item::{JsonBuilder, JsonDate};

const TODAY: JsonDate = JsonDate {
    year: 2026,
    month: 12,
    day: 17,
};

const TYPES: [SqlJsonType; 7] = [
    SqlJsonType::TinyInt,
    SqlJsonType::SmallInt,
    SqlJsonType::Integer,
    SqlJsonType::BigInt,
    SqlJsonType::Decimal {
        precision: 38,
        scale: 28,
    },
    SqlJsonType::Real,
    SqlJsonType::Double,
];

/// The fastest of three casts, so a slow scheduler doesn't fail the test.
fn time(s: &str, ty: SqlJsonType) -> (Result<String, CastError>, Duration) {
    let mut b = JsonBuilder::new();
    b.string(s).expect("a string");
    let item = b.finish().expect("an item");
    let v = item.scalar().expect("a scalar");
    let mut best = Duration::MAX;
    let mut out = None;
    for _ in 0..3 {
        let start = Instant::now();
        let r = json_value_cast(&v, &ty, TODAY);
        best = best.min(start.elapsed());
        out = Some(r.map(|v| format!("{v:?}")));
    }
    (out.expect("a result"), best)
}

#[test]
fn a_huge_exponent_is_fast() {
    // PLK takes seconds to minutes (partiql/partiql-lang-kotlin#2073). A loose limit catches that, and doesn't
    // fail on a slow or loaded machine.
    let limit = Duration::from_secs(1);
    for s in [
        "1d99999999",
        "1d999999999",
        "-1d999999999",
        "1d2147483647",
        "1d-2147483647",
        "1e-999999999",
        "1d-999999999",
        "1d-2147483649",
        "1e99999999999999999999",
        "9.99999d999999999",
    ] {
        for ty in TYPES {
            let (r, took) = time(s, ty);
            assert!(took < limit, "{s} to {ty:?} took {took:?}: {r:?}");
        }
    }
}

#[test]
fn a_huge_exponent_is_out_of_range_or_zero() {
    for ty in &TYPES[..5] {
        assert_eq!(
            time("1d999999999", *ty).0,
            Err(CastError::OutOfRange),
            "{ty:?}"
        );
        assert_eq!(
            time("-1d2147483647", *ty).0,
            Err(CastError::OutOfRange),
            "{ty:?}"
        );
    }
    assert_eq!(
        time("1d999999999", SqlJsonType::Real).0,
        Err(CastError::OutOfRange)
    );
    // PLK has no range check for DOUBLE PRECISION, so the result is infinite.
    assert_eq!(
        time("1d999999999", SqlJsonType::Double).0,
        Ok(format!("{:?}", CastValue::Double(f64::INFINITY)))
    );
    assert_eq!(
        time("1d-999999999", SqlJsonType::Integer).0,
        Ok(format!("{:?}", CastValue::Integer(0)))
    );
    // A scale beyond 32 bits is no Ion decimal, as in PLK.
    assert_eq!(
        time("1d-2147483649", SqlJsonType::Integer).0,
        Err(CastError::InvalidCharValue)
    );
}
