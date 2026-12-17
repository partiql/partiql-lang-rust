//! A port of PLK 1.9.0's `DatumJsonTest`
//! (`partiql-spi/src/test/kotlin/org/partiql/spi/value/DatumJsonTest.kt`), with its expected values copied.
//!
//! Dropped: `objectReadsEachMemberOnce` and `nullMembersAndElementsAreRejected`, which test Kotlin's `Field`
//! interface and null references, which the builder can't express. `typeHasCodeNameAndRoundTrips`,
//! `sqlNullOfTypeJson`, `scalarRejectsNullAndMissing`, `comparingJsonIsNotSupportedYet` and
//! `sqlNullOfTypeJsonStillComparesAsNull` test PartiQL types and values, which are not in this crate.

mod common;

use common::*;
use partiql_json_item::*;

/// `sqlJsonNullIsAValueNotSqlNull` (`:91-98`). The `Value` half is in `partiql-value`.
#[test]
fn sql_json_null_is_a_value_not_sql_null() {
    let null = build(|b| b.null());
    assert_eq!(JsonKind::Null, null.kind());
    assert_eq!(None, null.scalar());
}

/// `scalarAcceptsOnlyItsTypes` (`:112-123`), for the 11 scalar types, with PLK's samples.
#[test]
fn scalar_accepts_only_its_types() {
    type Case = (
        fn(&mut JsonBuilder) -> Result<(), BuildError>,
        fn(&JsonScalar<'_>) -> bool,
    );
    let cases: Vec<Case> = vec![
        (|b| b.string("x"), |s| *s == JsonScalar::String("x")),
        (|b| b.int(1), |s| *s == JsonScalar::Int(1)),
        (|b| b.bigint(1), |s| *s == JsonScalar::BigInt(1)),
        (
            // Datum.decimal(BigDecimal("10.5"), 3, 1)
            |b| b.decimal_i128_with_precision(105, 1, 3),
            |s| {
                matches!(s, JsonScalar::Decimal(d) if d.scale() == 1 && d.precision() == 3
                    && matches!(d, JsonDecimal::Small { mantissa: 105, .. }))
            },
        ),
        (|b| b.double(1e3), |s| *s == JsonScalar::Double(1e3)),
        (|b| b.bool(true), |s| *s == JsonScalar::Bool(true)),
        (|b| b.date(DATE), |s| *s == JsonScalar::Date(DATE)),
        (|b| b.time(TIME, None), |s| *s == JsonScalar::Time(TIME)),
        (
            |b| b.time(TIME, Some(OFFSET)),
            |s| *s == JsonScalar::TimeTz(TIME, OFFSET),
        ),
        (
            |b| b.timestamp(DATE, TIME, None),
            |s| *s == JsonScalar::Timestamp(DATE, TIME),
        ),
        (
            |b| b.timestamp(DATE, TIME, Some(OFFSET)),
            |s| *s == JsonScalar::TimestampTz(DATE, TIME, OFFSET),
        ),
    ];
    assert_eq!(11, cases.len());
    for (make, check) in cases {
        let item = build(make);
        assert_eq!(JsonKind::Scalar, item.kind());
        let s = item.scalar().expect("a scalar");
        assert!(check(&s), "{s:?}");
    }
}

/// `scalarRejectsInfinityAndNaN` (`:131-137`).
#[test]
fn scalar_rejects_infinity_and_nan() {
    for d in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut b = JsonBuilder::new();
        assert_eq!(Err(BuildError::NonFinite), b.double(d));
    }
    let max = build(|b| b.double(f64::MAX));
    assert_eq!(Some(JsonScalar::Double(f64::MAX)), max.scalar());
}

/// `objectKeepsOrderAndRepeatedKeys` (`:139-147`).
#[test]
fn object_keeps_order_and_repeated_keys() {
    let o = build(|b| {
        b.begin_object()?;
        b.key("a")?;
        b.int(1)?;
        b.key("b")?;
        b.null()?;
        b.key("a")?;
        b.int(2)?;
        b.end()
    });
    assert_eq!(JsonKind::Object, o.kind());
    let members: Vec<_> = o.members().collect();
    assert_eq!(
        vec!["a", "b", "a"],
        members.iter().map(|(k, _)| *k).collect::<Vec<_>>()
    );
    assert_eq!(Some(JsonScalar::Int(1)), members[0].1.scalar());
    assert_eq!(Some(JsonScalar::Int(2)), members[2].1.scalar());
}

/// `arrayKeepsOrder` (`:161-166`).
#[test]
fn array_keeps_order() {
    let a = build(|b| {
        b.begin_array()?;
        b.int(1)?;
        b.null()?;
        b.begin_object()?;
        b.end()?;
        b.end()
    });
    assert_eq!(JsonKind::Array, a.kind());
    assert_eq!(
        vec![JsonKind::Scalar, JsonKind::Null, JsonKind::Object],
        a.elements().map(|e| e.kind()).collect::<Vec<_>>()
    );
}

/// `partsMustBeItemsBuiltByTheFactories` (`:168-179`), as tapes the validator refuses: a part with an unknown
/// tag, a part whose length is wrong, and a part that is not an item.
#[test]
fn parts_must_be_items() {
    // [1], then the element's tag replaced by an unknown one.
    let good = build(|b| {
        b.begin_array()?;
        b.int(1)?;
        b.end()
    })
    .to_stored();
    assert!(JsonView::validate(&good).is_ok());

    let mut unknown_tag = good.clone();
    unknown_tag[10] = 0x0F;
    assert!(JsonView::validate(&unknown_tag).is_err());

    let mut bad_length = good.clone();
    bad_length[2] += 1;
    assert!(JsonView::validate(&bad_length).is_err());

    // The reserved tag 0x00 is not an item.
    let mut not_an_item = good.clone();
    not_an_item[10] = 0x00;
    assert!(JsonView::validate(&not_an_item).is_err());

    // A member value that is a bare key length, not a node.
    let obj = build(|b| {
        b.begin_object()?;
        b.key("a")?;
        b.null()?;
        b.end()
    })
    .to_stored();
    let mut cut = obj.clone();
    cut.remove(15);
    assert!(JsonView::validate(&cut).is_err());
}

/// `accessorsOfTheWrongKindThrow` (`:188-203`), where PLK's `InvalidOperationException` is `None` or nothing.
#[test]
fn accessors_of_the_wrong_kind_return_none() {
    let items = [
        (JsonKind::Null, build(|b| b.null())),
        (JsonKind::Scalar, build(|b| b.int(1))),
        (
            JsonKind::Array,
            build(|b| {
                b.begin_array()?;
                b.end()
            }),
        ),
        (
            JsonKind::Object,
            build(|b| {
                b.begin_object()?;
                b.end()
            }),
        ),
    ];
    for (kind, v) in &items {
        assert_eq!(*kind, v.kind());
        if *kind != JsonKind::Scalar {
            assert!(v.scalar().is_none(), "scalar on {kind:?}");
        }
        if *kind != JsonKind::Array {
            assert_eq!(0, v.elements().count(), "elements on {kind:?}");
            assert!(v.get(0).is_none(), "get on {kind:?}");
        }
        if *kind != JsonKind::Object {
            assert_eq!(0, v.members().count(), "members on {kind:?}");
        }
        let container = matches!(kind, JsonKind::Array | JsonKind::Object);
        assert_eq!(container, v.len().is_some(), "len on {kind:?}");
    }
}

/// A PLR snapshot for the object of `DatumToStringTest.testDatumJsonToString`
/// (`partiql-spi/src/test/kotlin/org/partiql/spi/value/DatumToStringTest.kt:338-347`) and for SQL/JSON null.
/// PLK prints its own `DatumJson{...}` form, so the text is PLR's, not copied.
#[test]
fn display_of_the_to_string_test_items() {
    let item = build(|b| {
        b.begin_object()?;
        b.key("a")?;
        b.begin_array()?;
        b.int(1)?;
        b.null()?;
        b.end()?;
        b.key("a")?;
        b.string("x")?;
        b.end()
    });
    assert_eq!(r#"$json::{'a': [1, null], 'a': "x"}"#, item.to_string());
    assert_eq!("$json::null", build(|b| b.null()).to_string());
}
