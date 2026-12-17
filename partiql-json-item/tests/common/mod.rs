#![allow(dead_code)]

use partiql_json_item::{BuildError, JsonBuilder, JsonDate, JsonItem, JsonTime};

/// Builds one item with a fresh builder.
pub fn build(f: impl FnOnce(&mut JsonBuilder) -> Result<(), BuildError>) -> JsonItem {
    let mut b = JsonBuilder::new();
    f(&mut b).expect("build");
    b.finish().expect("finish")
}

pub const DATE: JsonDate = JsonDate {
    year: 2024,
    month: 1,
    day: 1,
};

pub const TIME: JsonTime = JsonTime {
    hour: 2,
    minute: 30,
    second: 59,
    nanosecond: 0,
};

/// -08:00, in minutes.
pub const OFFSET: i16 = -480;

/// An item that holds every tag, nested objects and a repeated key.
pub fn every_tag() -> JsonItem {
    build(|b| {
        b.begin_object()?;
        b.key("null")?;
        b.null()?;
        b.key("bools")?;
        b.begin_array()?;
        b.bool(false)?;
        b.bool(true)?;
        b.end()?;
        b.key("int")?;
        b.int(-7)?;
        b.key("bigint")?;
        b.bigint(1 << 40)?;
        b.key("dec")?;
        b.decimal_i128(-105, 1)?;
        b.key("exact")?;
        b.decimal_digits(false, &"9".repeat(40), 3)?;
        b.key("double")?;
        b.double(1.5)?;
        b.key("string")?;
        b.string("héllo")?;
        b.key("date")?;
        b.date(DATE)?;
        b.key("time")?;
        b.time(TIME, None)?;
        b.key("timetz")?;
        b.time(TIME, Some(OFFSET))?;
        b.key("ts")?;
        b.timestamp(DATE, TIME, None)?;
        b.key("tstz")?;
        b.timestamp(DATE, TIME, Some(OFFSET))?;
        b.key("nested")?;
        b.begin_object()?;
        b.key("a")?;
        b.begin_array()?;
        b.begin_array()?;
        b.end()?;
        b.begin_object()?;
        b.end()?;
        b.end()?;
        b.key("a")?;
        b.int(2)?;
        b.end()?;
        b.end()
    })
}

/// Small items of each shape, for tests that try every byte.
pub fn samples() -> Vec<JsonItem> {
    vec![
        build(|b| b.null()),
        build(|b| b.int(1)),
        build(|b| b.decimal_i128(105, 1)),
        build(|b| b.decimal_digits(true, &"1".repeat(39), 0)),
        build(|b| b.double(-2.5)),
        build(|b| b.string("ab")),
        build(|b| b.timestamp(DATE, TIME, Some(OFFSET))),
        build(|b| {
            b.begin_array()?;
            b.int(1)?;
            b.begin_object()?;
            b.key("k")?;
            b.string("v")?;
            b.key("k")?;
            b.begin_array()?;
            b.end()?;
            b.end()?;
            b.null()?;
            b.end()
        }),
        every_tag(),
    ]
}
