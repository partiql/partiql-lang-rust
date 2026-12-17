//! The tape layout, pinned byte by byte, and the canonical form.

mod common;

use common::*;
use partiql_json_item::*;

fn stored(f: impl FnOnce(&mut JsonBuilder) -> Result<(), BuildError>) -> Vec<u8> {
    build(f).to_stored()
}

#[test]
fn one_item_of_each_tag() {
    let v = TAPE_VERSION;
    assert_eq!(vec![v, 0x01], stored(|b| b.null()));
    assert_eq!(vec![v, 0x02], stored(|b| b.bool(false)));
    assert_eq!(vec![v, 0x03], stored(|b| b.bool(true)));
    assert_eq!(vec![v, 0x04, 0xFE, 0xFF, 0xFF, 0xFF], stored(|b| b.int(-2)));
    assert_eq!(
        vec![v, 0x05, 1, 0, 0, 0, 0, 0, 0, 0],
        stored(|b| b.bigint(1))
    );

    let mut dec = vec![v, 0x06];
    dec.extend_from_slice(&105i128.to_le_bytes());
    dec.extend_from_slice(&[1, 0, 3, 0]); // scale 1, precision 3
    assert_eq!(dec, stored(|b| b.decimal_i128(105, 1)));

    let digits = "1".repeat(39);
    let mut exact = vec![v, 0x07, 1, 2, 0, 39, 0, 39, 0]; // negative, scale 2, precision 39, 39 digits
    exact.extend_from_slice(digits.as_bytes());
    assert_eq!(exact, stored(|b| b.decimal_digits(true, &digits, 2)));

    let mut double = vec![v, 0x08];
    double.extend_from_slice(&1.5f64.to_bits().to_le_bytes());
    assert_eq!(double, stored(|b| b.double(1.5)));

    assert_eq!(
        vec![v, 0x09, 2, 0, 0, 0, b'a', b'b'],
        stored(|b| b.string("ab"))
    );
    assert_eq!(vec![v, 0x0A, 0xE8, 0x07, 1, 1], stored(|b| b.date(DATE)));
    assert_eq!(
        vec![v, 0x0B, 2, 30, 59, 1, 0, 0, 0],
        stored(|b| b.time(
            JsonTime {
                nanosecond: 1,
                ..TIME
            },
            None
        ))
    );
    assert_eq!(
        vec![v, 0x0C, 2, 30, 59, 0, 0, 0, 0, 0x20, 0xFE],
        stored(|b| b.time(TIME, Some(OFFSET)))
    );
    assert_eq!(
        vec![v, 0x0D, 0xE8, 0x07, 1, 1, 2, 30, 59, 0, 0, 0, 0],
        stored(|b| b.timestamp(DATE, TIME, None))
    );
    assert_eq!(
        vec![v, 0x0E, 0xE8, 0x07, 1, 1, 2, 30, 59, 0, 0, 0, 0, 0x20, 0xFE],
        stored(|b| b.timestamp(DATE, TIME, Some(OFFSET)))
    );

    // [true, null]: header, two elements, offsets 9 and 10.
    assert_eq!(
        vec![v, 0x10, 19, 0, 0, 0, 2, 0, 0, 0, 0x03, 0x01, 9, 0, 0, 0, 10, 0, 0, 0],
        stored(|b| {
            b.begin_array()?;
            b.bool(true)?;
            b.null()?;
            b.end()
        })
    );
    // {'a': null}: header, key length 1, "a", null, offset 9.
    assert_eq!(
        vec![v, 0x11, 19, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, b'a', 0x01, 9, 0, 0, 0],
        stored(|b| {
            b.begin_object()?;
            b.key("a")?;
            b.null()?;
            b.end()
        })
    );
}

#[test]
fn round_trip_through_stored() {
    for item in samples() {
        let bytes = item.to_stored();
        let back = JsonItem::from_stored(&bytes).expect("valid");
        assert_eq!(bytes, back.to_stored());
        assert_eq!(item, back);
        assert_eq!(item.view().as_bytes(), &bytes[1..]);
    }
}

#[test]
fn decimals_have_one_encoding() {
    assert_eq!(
        stored(|b| b.decimal_digits(false, "00105", 1)),
        stored(|b| b.decimal_i128(105, 1))
    );
    // 38 digits use DECIMAL, 39 use EXACT.
    let d38 = "9".repeat(38);
    assert_eq!(0x06, stored(|b| b.decimal_digits(false, &d38, 0))[1]);
    let d39 = "9".repeat(39);
    assert_eq!(0x07, stored(|b| b.decimal_digits(false, &d39, 0))[1]);
    // An i128 past 38 digits goes to EXACT too, and reads back with its digits.
    let min = build(|b| b.decimal_i128(i128::MIN, 0));
    assert_eq!(
        stored(|b| b.decimal_digits(true, &i128::MIN.unsigned_abs().to_string(), 0)),
        min.to_stored()
    );
    match min.scalar() {
        Some(JsonScalar::Decimal(JsonDecimal::Exact {
            negative: true,
            digits,
            precision: 39,
            ..
        })) => assert_eq!(i128::MIN.unsigned_abs().to_string(), digits),
        other => panic!("{other:?}"),
    }
}

#[test]
fn zeros_have_no_sign() {
    // -0.0 as a decimal is mantissa 0, scale 1, precision 1.
    assert_eq!(
        stored(|b| b.decimal_i128(0, 1)),
        stored(|b| b.decimal_digits(true, "00", 1))
    );
    assert_eq!(stored(|b| b.double(0.0)), stored(|b| b.double(-0.0)));
    assert_eq!(
        Some(JsonScalar::Double(0.0)),
        build(|b| b.double(-0.0)).scalar()
    );
    assert!(!matches!(
        build(|b| b.decimal_digits(true, "0", 1)).scalar(),
        Some(JsonScalar::Decimal(d)) if d.is_negative()
    ));
}

#[test]
fn precision_is_stored() {
    let p12 = build(|b| b.decimal_i128_with_precision(25, 1, 12));
    assert!(matches!(p12.scalar(), Some(JsonScalar::Decimal(d)) if d.precision() == 12));
    let p998 = build(|b| b.decimal_digits_with_precision(false, "1", 998, 998));
    assert!(matches!(p998.scalar(), Some(JsonScalar::Decimal(d)) if d.precision() == 998));
    let exact = build(|b| b.decimal_digits_with_precision(false, &"1".repeat(40), 500, 500));
    assert!(matches!(exact.scalar(), Some(JsonScalar::Decimal(d)) if d.precision() == 500));
    // The default is the digit count, as PLK types JSON text (`JsonTextParser.kt:99`), so 0.05 is DECIMAL(1,2).
    // PLK's Ion reader declares the larger of the digit count and the scale, which it passes explicitly.
    let text = build(|b| b.decimal_i128(5, 2));
    assert!(
        matches!(text.scalar(), Some(JsonScalar::Decimal(d)) if d.precision() == 1 && d.scale() == 2)
    );
    let ion = build(|b| b.decimal_i128_with_precision(5, 2, 2));
    assert!(matches!(ion.scalar(), Some(JsonScalar::Decimal(d)) if d.precision() == 2));
    // The precision can't be below the digit count, or above the cap.
    let mut b = JsonBuilder::new();
    assert!(matches!(
        b.decimal_i128_with_precision(105, 1, 2),
        Err(BuildError::Misuse(_))
    ));
    assert!(matches!(
        b.decimal_i128_with_precision(105, 1, 1_001),
        Err(BuildError::DecimalSize {
            what: "precision",
            ..
        })
    ));
    assert!(matches!(
        b.decimal_i128_with_precision(0, 0, 0),
        Err(BuildError::Misuse(_))
    ));
}

#[test]
fn sub_items_are_tapes_on_their_own() {
    let item = every_tag();
    let nested = item
        .members()
        .find(|(k, _)| *k == "nested")
        .map(|(_, v)| v)
        .expect("nested");
    let inner = nested.members().next().expect("a").1;
    let elem = inner.get(1).expect("element 1");
    assert_eq!(JsonKind::Object, elem.kind());
    for sub in [nested, inner, elem] {
        let s = sub.to_stored();
        let back = JsonItem::from_stored(&s).expect("a sub-item validates on its own");
        assert_eq!(sub, back);
        assert_eq!(sub.view().as_bytes(), back.view().as_bytes());
    }
}

#[test]
fn get_and_elements_agree() {
    let item = samples().pop().expect("every tag");
    let bools = item.members().nth(1).expect("bools").1;
    assert_eq!(Some(2), bools.len());
    let by_get: Vec<_> = (0..2).map(|i| bools.get(i).expect("in range")).collect();
    let by_iter: Vec<_> = bools.elements().collect();
    assert_eq!(by_get, by_iter);
    assert!(bools.get(2).is_none());
}

#[test]
fn display() {
    assert_eq!(
        "$json::{'null': null, 'bools': [false, true], 'int': -7, 'bigint': 1099511627776, \
         'dec': -10.5, 'exact': NINES.999, 'double': 1.5e0, \
         'string': \"héllo\", 'date': $date::{year: 2024, month: 1, day: 1}, \
         'time': $time::{hour: 2, minute: 30, second: 59., offset: null}, \
         'timetz': $time::{hour: 2, minute: 30, second: 59., offset: -480}, \
         'ts': $timestamp::{year: 2024, month: 1, day: 1, hour: 2, minute: 30, second: 59., offset: null}, \
         'tstz': $timestamp::{year: 2024, month: 1, day: 1, hour: 2, minute: 30, second: 59., offset: -480}, \
         'nested': {'a': [[], {}], 'a': 2}}"
            .replace("NINES", &"9".repeat(37)),
        every_tag().to_string()
    );
    let small = |m: i128, s: u16| build(|b| b.decimal_i128(m, s)).to_string();
    assert_eq!("$json::5.", small(5, 0));
    assert_eq!("$json::0.05", small(5, 2));
    assert_eq!("$json::0.0", small(0, 1));
    let t = JsonTime {
        nanosecond: 500_000_000,
        ..TIME
    };
    assert_eq!(
        "$json::$time::{hour: 2, minute: 30, second: 59.5, offset: null}",
        build(|b| b.time(t, None)).to_string()
    );
    assert_eq!(
        r#"$json::{'it''s': "a\"b\\c\n\u0001"}"#.replace("''", "\\'"),
        build(|b| {
            b.begin_object()?;
            b.key("it's")?;
            b.string("a\"b\\c\n\u{1}")?;
            b.end()
        })
        .to_string()
    );
    assert_eq!("$json::1e300", build(|b| b.double(1e300)).to_string());
}
