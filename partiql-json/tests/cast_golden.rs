//! The cast differential test: 13,442 casts of SQL/JSON scalars to `RETURNING` types, each with the answer of PLK
//! 1.9.0's own `JsonValueCast.cast` (`data/cast_golden.tsv`). `plk-oracle/README.md` says how the file is made.
//!
//! Where PLK throws an exception that is not a cast error, or returns a DECIMAL that PartiQL Rust can't hold,
//! `data/cast_differences.tsv` gives PLR's answer and the reason. PLK casts no string to a datetime type, and PLR
//! does, as RFC 0107 says (`strings_to_datetimes` has the values). Every other answer must be PLK's.

use std::collections::HashMap;

use partiql_json::cast::{json_value_cast, CastValue, SqlJsonType};
use partiql_json_item::{JsonBuilder, JsonDate, JsonItem, JsonTime};

/// The date a TIME takes when cast to a TIMESTAMP. The golden file writes it as `today`.
const TODAY: JsonDate = JsonDate {
    year: 2000,
    month: 2,
    day: 29,
};

fn hex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn num<T: std::str::FromStr>(s: &str) -> T
where
    T::Err: std::fmt::Debug,
{
    s.parse().expect("a number")
}

fn date(p: &[&str]) -> JsonDate {
    JsonDate {
        year: num(p[0]),
        month: num(p[1]),
        day: num(p[2]),
    }
}

fn time(p: &[&str]) -> JsonTime {
    JsonTime {
        hour: num(p[0]),
        minute: num(p[1]),
        second: num(p[2]),
        nanosecond: num(p[3]),
    }
}

/// An item holding the scalar written as in `PlkCastOracle.java`.
fn scalar(s: &str) -> JsonItem {
    let p: Vec<&str> = s.split(':').collect();
    let mut b = JsonBuilder::new();
    match p[0] {
        "s" => b.string(&String::from_utf8(hex(p[1])).expect("UTF-8")),
        "b" => b.bool(num(p[1])),
        "i" => b.int(num(p[1])),
        "l" => b.bigint(num(p[1])),
        "d" => {
            let (negative, digits) = match p[1].strip_prefix('-') {
                Some(d) => (true, d),
                None => (false, p[1]),
            };
            b.decimal_digits(negative, digits, num(p[2]))
        }
        "f" => b.double(f64::from_bits(u64::from_str_radix(p[1], 16).expect("bits"))),
        "date" => b.date(date(&p[1..])),
        "time" => b.time(time(&p[1..]), None),
        "timez" => b.time(time(&p[1..]), Some(num(p[5]))),
        "ts" => b.timestamp(date(&p[1..]), time(&p[4..]), None),
        "tsz" => b.timestamp(date(&p[1..]), time(&p[4..]), Some(num(p[8]))),
        _ => panic!("unknown scalar {s}"),
    }
    .expect("a valid scalar");
    b.finish().expect("an item")
}

fn ty(t: &str) -> SqlJsonType {
    let args = || -> Vec<u32> {
        t[t.find('(').expect("(") + 1..t.len() - 1]
            .split(',')
            .map(|a| num(a.trim()))
            .collect()
    };
    if t.starts_with("VARCHAR(") {
        return SqlJsonType::Varchar(Some(args()[0]).filter(|n| *n != i32::MAX as u32));
    }
    if t.starts_with("CHAR(") {
        return SqlJsonType::Char(args()[0]);
    }
    if t.starts_with("DECIMAL(") {
        let a = args();
        return SqlJsonType::Decimal {
            precision: a[0],
            scale: a[1],
        };
    }
    match t {
        "STRING" => SqlJsonType::String,
        "TINYINT" => SqlJsonType::TinyInt,
        "SMALLINT" => SqlJsonType::SmallInt,
        "INT" => SqlJsonType::Integer,
        "BIGINT" => SqlJsonType::BigInt,
        "REAL" => SqlJsonType::Real,
        "DOUBLE" => SqlJsonType::Double,
        "BOOL" => SqlJsonType::Boolean,
        "DATE" => SqlJsonType::Date,
        "TIME" => SqlJsonType::Time,
        "TIMEZ" => SqlJsonType::TimeTz,
        "TIMESTAMP" => SqlJsonType::Timestamp,
        "TIMESTAMPZ" => SqlJsonType::TimestampTz,
        _ => panic!("unknown type {t}"),
    }
}

fn render_date(d: JsonDate, from_time: bool) -> String {
    if from_time && d == TODAY {
        return "today".to_string();
    }
    format!("{}:{}:{}", d.year, d.month, d.day)
}

fn render_time(t: JsonTime) -> String {
    format!("{}:{}:{}:{}", t.hour, t.minute, t.second, t.nanosecond)
}

/// PLR's answer, written as the oracle writes PLK's.
pub fn answer(s: &str, t: &str) -> String {
    let item = scalar(s);
    let v = item.scalar().expect("a scalar");
    let from_time = s.starts_with("time");
    match json_value_cast(&v, &ty(t), TODAY) {
        Err(e) => format!("E:{}", e.code().name()),
        Ok(CastValue::Null) => "NULL".to_string(),
        Ok(CastValue::String(s)) => format!("s:{}", to_hex(s.as_bytes())),
        Ok(CastValue::Boolean(b)) => format!("b:{b}"),
        Ok(CastValue::Integer(i)) => format!("n:{i}"),
        Ok(CastValue::Decimal { unscaled, scale }) => format!("d:{unscaled}:{scale}"),
        Ok(CastValue::Real(f)) if f.is_nan() => "r:nan".to_string(),
        Ok(CastValue::Real(f)) => format!("r:{:x}", f.to_bits()),
        Ok(CastValue::Double(f)) if f.is_nan() => "f:nan".to_string(),
        Ok(CastValue::Double(f)) => format!("f:{:x}", f.to_bits()),
        Ok(CastValue::Date(d)) => format!("date:{}", render_date(d, false)),
        Ok(CastValue::Time(t)) => format!("time:{}", render_time(t)),
        Ok(CastValue::TimeTz(t, o)) => format!("timez:{}:{o}", render_time(t)),
        Ok(CastValue::Timestamp(d, t)) => {
            format!("ts:{}:{}", render_date(d, from_time), render_time(t))
        }
        Ok(CastValue::TimestampTz(d, t, o)) => {
            format!("tsz:{}:{}:{o}", render_date(d, from_time), render_time(t))
        }
        Ok(other) => panic!("a new kind of value: {other:?}"),
    }
}

/// `scalar <tab> type` to PLR's answer and the reason it differs.
fn differences() -> HashMap<(String, String), (String, String)> {
    include_str!("data/cast_differences.tsv")
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            assert_eq!(f.len(), 4, "{l}");
            (
                (f[0].to_string(), f[1].to_string()),
                (f[2].to_string(), f[3].to_string()),
            )
        })
        .collect()
}

#[test]
fn casts_as_plk() {
    let differences = differences();
    let mut used = 0;
    let mut failures = Vec::new();
    let mut lines = 0;
    for line in include_str!("data/cast_golden.tsv").lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let (s, t, plk) = (f[0], f[1], f[2]);
        lines += 1;
        if s.starts_with("s:") && (t == "DATE" || t.starts_with("TIME")) {
            assert_eq!(plk, "E:UNDEFINED_CAST", "{s} {t}");
            assert_ne!(answer(s, t), plk, "{s} {t}");
            continue;
        }
        let expected = match differences.get(&(s.to_string(), t.to_string())) {
            Some((plr, reason)) => {
                used += 1;
                assert_ne!(
                    plr, plk,
                    "{s} {t}: cast_differences.tsv says PLR differs from PLK ({reason}), but PLK now gives the same"
                );
                plr.as_str()
            }
            None => {
                assert!(
                    !plk.starts_with("CRASH") && !plk.starts_with("HANG"),
                    "{s} {t}: PLK gives {plk}, and cast_differences.tsv has no answer"
                );
                plk
            }
        };
        let got = answer(s, t);
        if got != expected {
            failures.push(format!("{s}\t{t}\texpected {expected}\tgot {got}"));
        }
    }
    assert_eq!(lines, 13_442);
    assert!(
        failures.is_empty(),
        "{} of {lines} casts differ:\n{}",
        failures.len(),
        failures
            .iter()
            .take(60)
            .map(|f| f.chars().take(300).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert_eq!(
        used,
        differences.len(),
        "every difference is in the golden file"
    );
}
