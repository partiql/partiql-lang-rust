#![no_main]
//! Casts arbitrary strings, numbers and datetimes to every `RETURNING` type. A cast must never panic, and its result must fit
//! the type.

use libfuzzer_sys::fuzz_target;
use partiql_json::cast::{json_value_cast, CastValue, SqlJsonType};
use partiql_json_item::{JsonBuilder, JsonDate, JsonTime};

const TODAY: JsonDate = JsonDate {
    year: 2026,
    month: 12,
    day: 17,
};

fn types(a: u32, b: u32) -> [SqlJsonType; 17] {
    let p = a % 39;
    [
        SqlJsonType::String,
        SqlJsonType::Char(a % 64),
        SqlJsonType::Varchar(Some(b % 64)),
        SqlJsonType::Varchar(None),
        SqlJsonType::TinyInt,
        SqlJsonType::SmallInt,
        SqlJsonType::Integer,
        SqlJsonType::BigInt,
        SqlJsonType::Decimal {
            precision: p,
            scale: b % (p + 1),
        },
        SqlJsonType::Real,
        SqlJsonType::Double,
        SqlJsonType::Boolean,
        SqlJsonType::Date,
        SqlJsonType::Time,
        SqlJsonType::TimeTz,
        SqlJsonType::Timestamp,
        SqlJsonType::TimestampTz,
    ]
}

fn check(v: &CastValue<'_>, ty: &SqlJsonType) {
    match (v, ty) {
        (CastValue::String(s), SqlJsonType::Char(n)) => assert_eq!(s.chars().count(), *n as usize),
        (CastValue::String(s), SqlJsonType::Varchar(Some(n))) => assert!(s.chars().count() <= *n as usize),
        (CastValue::Integer(i), SqlJsonType::TinyInt) => assert!(i8::try_from(*i).is_ok()),
        (CastValue::Integer(i), SqlJsonType::SmallInt) => assert!(i16::try_from(*i).is_ok()),
        (CastValue::Integer(i), SqlJsonType::Integer) => assert!(i32::try_from(*i).is_ok()),
        (CastValue::Decimal { unscaled, scale }, SqlJsonType::Decimal { precision, scale: s }) => {
            assert_eq!(scale, s);
            assert!(unscaled.unsigned_abs().to_string().len() <= *precision as usize);
            // PartiQL Rust's DECIMAL holds 96 bits: `MAX_DECIMAL_UNSCALED` in `src/cast/mod.rs`.
            assert!(unscaled.unsigned_abs() < 1u128 << 96);
        }
        (CastValue::Real(f), _) => assert!(f.is_finite() || f.is_nan()),
        _ => {}
    }
}

fuzz_target!(|data: &[u8]| {
    let (head, rest) = data.split_at(data.len().min(8));
    let mut h = [0u8; 8];
    h[..head.len()].copy_from_slice(head);
    let a = u32::from_le_bytes([h[0], h[1], h[2], h[3]]);
    let b = u32::from_le_bytes([h[4], h[5], h[6], h[7]]);
    let text = String::from_utf8_lossy(rest);
    let mut items = Vec::new();
    let mut builder = JsonBuilder::new();
    if builder.string(&text).is_ok() {
        items.push(builder.finish().expect("an item"));
    }
    // The first bytes as a datetime, of each type. The builder refuses one that doesn't exist.
    let date = JsonDate { year: (a % 10_000) as i16, month: h[4] % 13, day: h[5] % 32 };
    let time = JsonTime { hour: h[6] % 24, minute: h[7] % 60, second: h[4] % 60, nanosecond: a % 1_000_000_000 };
    let offset = (h[0] & 1 == 1).then_some((b % 1_681) as i16 - 840);
    for add in [
        |b: &mut JsonBuilder, d, _, _| b.date(d),
        |b: &mut JsonBuilder, _, t, o| b.time(t, o),
        |b: &mut JsonBuilder, d, t, o| b.timestamp(d, t, o),
    ] {
        let mut builder = JsonBuilder::new();
        if add(&mut builder, date, time, offset).is_ok() {
            items.push(builder.finish().expect("an item"));
        }
    }
    // The same bytes as JSON text, for numbers and other scalars.
    if let Ok(item) = partiql_json::parse_utf8(rest, false) {
        items.push(item);
    }
    for item in &items {
        let Some(v) = item.scalar() else { continue };
        for ty in types(a, b) {
            if let Ok(r) = json_value_cast(&v, &ty, TODAY) {
                check(&r, &ty);
            }
        }
    }
});
