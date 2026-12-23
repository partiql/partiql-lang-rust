//! The validator: one failing tape per rule, then every byte flipped and every truncation, then hostile tapes
//! through `from_trusted`.

mod common;

use std::collections::hash_map::DefaultHasher;
use std::hash::Hash;

use common::*;
use partiql_json_item::*;

fn stored(f: impl FnOnce(&mut JsonBuilder) -> Result<(), BuildError>) -> Vec<u8> {
    build(f).to_stored()
}

fn refused(tape: &[u8]) -> TapeError {
    let err = JsonView::validate(tape).expect_err("the tape is refused");
    assert!(JsonItem::from_stored(tape).is_err());
    err
}

fn invalid(tape: &[u8], position: usize) {
    match refused(tape) {
        TapeError::Invalid { position: p, .. } => assert_eq!(position, p, "{tape:?}"),
        e => panic!("{e:?}"),
    }
}

fn patch(mut tape: Vec<u8>, at: usize, bytes: &[u8]) -> Vec<u8> {
    tape[at..at + bytes.len()].copy_from_slice(bytes);
    tape
}

#[test]
fn version_and_size() {
    assert_eq!(
        TapeError::Version {
            position: 0,
            found: None
        },
        refused(&[])
    );
    assert_eq!(
        TapeError::Version {
            position: 0,
            found: Some(2)
        },
        refused(&[2, 0x01])
    );
    // A zeroed allocation, so the test touches only the first page.
    let mut big = vec![0u8; MAX_TAPE_BYTES + 1];
    big[0] = TAPE_VERSION;
    assert!(matches!(refused(&big), TapeError::TooLarge { .. }));
}

#[test]
fn tags_and_sizes() {
    invalid(&[1], 1); // no root
    invalid(&[1, 0x00], 1); // reserved tag
    invalid(&[1, 0x0F], 1); // unknown tag
    invalid(&[1, 0x12], 1);
    invalid(&[1, 0x04, 0, 0, 0], 1); // INT cut short
    invalid(&[1, 0x09, 3, 0, 0, 0, b'a'], 1); // STRING longer than the input
    invalid(&[1, 0x01, 0x01], 2); // bytes after the root
}

#[test]
fn text_is_utf8() {
    invalid(&[1, 0x09, 1, 0, 0, 0, 0xFF], 6);
    // {"\xFF": null}
    let obj = stored(|b| {
        b.begin_object()?;
        b.key("a")?;
        b.null()?;
        b.end()
    });
    invalid(&patch(obj, 14, &[0xFF]), 14);
    // A lone surrogate is not UTF-8 either.
    invalid(&[1, 0x09, 3, 0, 0, 0, 0xED, 0xA0, 0x80], 6);
}

#[test]
fn decimals() {
    let dec = stored(|b| b.decimal_i128(105, 1));
    // A mantissa of 10^38 has 39 digits.
    let ten38 = 10i128.pow(38);
    invalid(&patch(dec.clone(), 2, &ten38.to_le_bytes()), 2);
    invalid(&patch(dec.clone(), 2, &(-ten38).to_le_bytes()), 2);
    invalid(&patch(dec.clone(), 18, &1001u16.to_le_bytes()), 18); // scale
    invalid(&patch(dec.clone(), 20, &1001u16.to_le_bytes()), 20); // precision past the cap
    invalid(&patch(dec.clone(), 20, &2u16.to_le_bytes()), 20); // precision below the digits
    invalid(&dec[..21], 1); // cut short
    assert!(JsonView::validate(&patch(dec.clone(), 20, &1000u16.to_le_bytes())).is_ok());

    let digits = "1".repeat(39);
    let exact = stored(|b| b.decimal_digits(false, &digits, 0));
    invalid(&patch(exact.clone(), 2, &[2]), 2); // sign
    invalid(&patch(exact.clone(), 3, &1001u16.to_le_bytes()), 3); // scale
    invalid(&patch(exact.clone(), 5, &38u16.to_le_bytes()), 5); // precision below the digits
    invalid(&patch(exact.clone(), 5, &1001u16.to_le_bytes()), 5);
    invalid(&patch(exact.clone(), 9, b"0"), 9); // leading zero
    invalid(&patch(exact.clone(), 20, b"x"), 20); // not a digit

    // 38 digits must use DECIMAL.
    let mut short = exact.clone();
    short.pop();
    let short = patch(
        patch(short, 7, &38u16.to_le_bytes()),
        5,
        &38u16.to_le_bytes(),
    );
    invalid(&short, 7);
}

#[test]
fn doubles() {
    let d = stored(|b| b.double(1.0));
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.0] {
        invalid(&patch(d.clone(), 2, &bad.to_bits().to_le_bytes()), 2);
    }
}

#[test]
fn datetimes() {
    let ts = stored(|b| b.timestamp(DATE, TIME, Some(OFFSET)));
    // year 2, month 4, day 5, hour 6, minute 7, second 8, nanosecond 9, offset 13.
    invalid(&patch(ts.clone(), 2, &10_000i16.to_le_bytes()), 2);
    invalid(&patch(ts.clone(), 4, &[13]), 2);
    invalid(&patch(ts.clone(), 4, &[0]), 2);
    invalid(&patch(patch(ts.clone(), 4, &[2]), 5, &[30]), 2); // February 30
    invalid(&patch(ts.clone(), 5, &[0]), 2);
    invalid(&patch(ts.clone(), 6, &[24]), 6);
    invalid(&patch(ts.clone(), 7, &[60]), 6);
    invalid(&patch(ts.clone(), 8, &[60]), 6);
    invalid(&patch(ts.clone(), 9, &1_000_000_000u32.to_le_bytes()), 6);
    invalid(&patch(ts.clone(), 13, &1081i16.to_le_bytes()), 13);
    invalid(&patch(ts.clone(), 13, &(-1081i16).to_le_bytes()), 13);
    let date = stored(|b| b.date(DATE));
    invalid(&patch(date, 4, &[0]), 2);
    let t = stored(|b| b.time(TIME, Some(0)));
    invalid(&patch(t.clone(), 2, &[24]), 2);
    invalid(&patch(t, 9, &1081i16.to_le_bytes()), 9);
}

#[test]
fn containers() {
    // [true, null]: L at 2, count at 6, elements at 10 and 11, offsets at 12 and 16.
    let arr = stored(|b| {
        b.begin_array()?;
        b.bool(true)?;
        b.null()?;
        b.end()
    });
    assert!(JsonView::validate(&arr).is_ok());
    invalid(&patch(arr.clone(), 2, &8u32.to_le_bytes()), 1); // L below the header
    invalid(&patch(arr.clone(), 2, &20u32.to_le_bytes()), 1); // L past the input
    invalid(&patch(arr.clone(), 6, &5u32.to_le_bytes()), 1); // the table doesn't fit
    invalid(&patch(arr.clone(), 12, &10u32.to_le_bytes()), 12); // the first offset is not 9
    invalid(&patch(arr.clone(), 16, &9u32.to_le_bytes()), 16); // an offset is not where the last child ended

    // A count of 1 with two elements: the last child doesn't end at the table.
    let one = patch(
        patch(arr.clone(), 6, &1u32.to_le_bytes()),
        2,
        &19u32.to_le_bytes(),
    );
    invalid(&one, 16);
    // A count of 3 with two elements and a table of 3.
    let mut three = patch(arr.clone(), 6, &3u32.to_le_bytes());
    three.extend_from_slice(&11u32.to_le_bytes());
    let three = patch(three, 2, &23u32.to_le_bytes());
    invalid(&three, 20);
    // A key that runs past its object.
    let obj = stored(|b| {
        b.begin_object()?;
        b.key("a")?;
        b.null()?;
        b.end()
    });
    invalid(&patch(obj, 10, &9u32.to_le_bytes()), 10);
}

#[test]
fn depth() {
    let mut b = JsonBuilder::new();
    for _ in 0..MAX_DEPTH {
        b.begin_array().expect("open");
    }
    for _ in 0..MAX_DEPTH {
        b.end().expect("close");
    }
    let deep = b.finish().expect("255 levels").to_stored();
    assert!(JsonView::validate(&deep).is_ok());
}

/// Lengths and counts near `u32::MAX`, which must be refused without wrapping on any target.
#[test]
fn lengths_near_u32_max() {
    let max = u32::MAX.to_le_bytes();
    let tapes: Vec<Vec<u8>> = vec![
        [&[1, 0x10][..], &max, &max].concat(),
        [&[1, 0x11][..], &max, &max].concat(),
        [&[1, 0x10][..], &max, &[0, 0, 0, 0x40]].concat(),
        [&[1, 0x10][..], &13u32.to_le_bytes(), &max, &[0; 4]].concat(),
        [&[1, 0x09][..], &max, b"abc"].concat(),
        [&[1, 0x09][..], &(u32::MAX - 4).to_le_bytes()].concat(),
        [&[1, 0x07, 0, 0, 0, 0, 0][..], &u16::MAX.to_le_bytes()].concat(),
        // An object whose key length is u32::MAX.
        [
            &[1, 0x11][..],
            &18u32.to_le_bytes(),
            &1u32.to_le_bytes(),
            &max,
            &[0x01],
            &9u32.to_le_bytes(),
        ]
        .concat(),
    ];
    for t in &tapes {
        assert!(JsonView::validate(t).is_err(), "{t:?}");
        poke(JsonView::from_trusted(&t[1..]));
    }
}

/// Every accessor, `Display`, `==`, `Hash` and `item` on a view of any bytes. None may panic, and the iterators
/// stay within the input.
fn poke(v: JsonView<'_>) {
    let n = v.as_bytes().len();
    let _ = v.kind();
    let _ = v.scalar();
    let _ = v.len();
    let _ = v.is_empty();
    for i in 0..4 {
        if let Some(e) = v.get(i) {
            assert!(e.as_bytes().len() < n);
            let _ = e.to_string();
        }
    }
    let _ = v.get(usize::MAX);
    let elements = v.elements();
    assert!(elements.size_hint().1.is_some_and(|m| m <= n));
    let elements: Vec<_> = elements.collect();
    assert!(elements.len() <= n);
    let members = v.members();
    assert!(members.size_hint().1.is_some_and(|m| m <= n));
    assert!(members.count() <= n);
    let _ = v.to_string();
    assert!(v == JsonView::from_trusted(v.as_bytes()));
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    let mut b = JsonBuilder::new();
    if b.item(v).is_ok() {
        let item = b.finish().expect("an item that validated");
        assert!(JsonItem::from_stored(&item.to_stored()).is_ok());
    }
}

/// A stored tape that validates must give an item that behaves.
fn check_valid(t: &[u8]) {
    if JsonView::validate(t).is_ok() {
        let item = JsonItem::from_stored(t).expect("validated");
        assert_eq!(t, &item.to_stored()[..]);
        assert_eq!(item, item.clone());
        poke(item.view());
    }
}

#[test]
fn every_byte_flipped_and_every_truncation() {
    for item in samples() {
        let tape = item.to_stored();
        for i in 0..tape.len() {
            for v in [0x00, 0x7F, 0x80, 0xFF] {
                let mut t = tape.clone();
                t[i] = v;
                check_valid(&t);
                poke(JsonView::from_trusted(&t[1..]));
            }
        }
        for len in 0..tape.len() {
            let t = &tape[..len];
            assert!(JsonView::validate(t).is_err(), "a cut tape validated");
            poke(JsonView::from_trusted(t.get(1..).unwrap_or(&[])));
        }
    }
}

/// An array header with `count` elements, the given payload and the given offsets.
fn array(payload: &[u8], offsets: &[u32]) -> Vec<u8> {
    let len = (9 + payload.len() + 4 * offsets.len()) as u32;
    let mut node = vec![0x10];
    node.extend_from_slice(&len.to_le_bytes());
    node.extend_from_slice(&(offsets.len() as u32).to_le_bytes());
    node.extend_from_slice(payload);
    for o in offsets {
        node.extend_from_slice(&o.to_le_bytes());
    }
    node
}

#[test]
fn hostile_trusted_tapes() {
    // A container whose offset is 0, which points at its own header.
    let self_ref = array(&[0x01], &[0]);
    assert!(JsonView::from_trusted(&self_ref).get(0).is_none());
    poke(JsonView::from_trusted(&self_ref));

    // Two offsets to the same child at each of 255 levels. Only `get` reads them, one at a time.
    let mut node = vec![0x01];
    for _ in 0..255 {
        node = array(&node, &[9, 9]);
    }
    let v = JsonView::from_trusted(&node);
    poke(v);
    let mut cur = v;
    for _ in 0..255 {
        assert_eq!(Some(2), cur.len());
        let a = cur.get(0).expect("child");
        assert_eq!(a.as_bytes(), cur.get(1).expect("child").as_bytes());
        cur = a;
    }
    assert_eq!(JsonKind::Null, cur.kind());
    // A whole-item walk reads one child per level, since the next starts where the payload ends.
    assert_eq!(255 * 2 + "$json::null".len(), v.to_string().len());

    // A count of u32::MAX in a node of a few bytes.
    let mut huge = array(&[0x01], &[9]);
    huge[5..9].copy_from_slice(&u32::MAX.to_le_bytes());
    poke(JsonView::from_trusted(&huge));
    // A large count whose table fits, but with no elements.
    let empty = array(&[], &[9; 1000]);
    let v = JsonView::from_trusted(&empty);
    assert_eq!(Some(1000), v.len());
    assert_eq!(Some(0), v.elements().size_hint().1);
    assert_eq!(0, v.elements().count());
    poke(v);

    // An EXACT node whose digits are UTF-8 but not ASCII digits, with scale 1.
    // It has 39 digit bytes, so that only the ASCII rule refuses it.
    let digits = format!("{}é", "1".repeat(37));
    let mut exact = vec![0x07, 0, 1, 0, 39, 0, 39, 0];
    exact.extend_from_slice(digits.as_bytes());
    let v = JsonView::from_trusted(&exact);
    assert_eq!(None, v.scalar());
    poke(v);

    // A DECIMAL with scale 0xFFFF, which would print 65,534 zeros.
    let mut dec = vec![0x06];
    dec.extend_from_slice(&1i128.to_le_bytes());
    dec.extend_from_slice(&[0xFF, 0xFF, 1, 0]);
    let v = JsonView::from_trusted(&dec);
    assert_eq!(None, v.scalar());
    assert!(v.to_string().len() < 32);
    // Out-of-range fields in the other scalars.
    let nan = [&[0x08][..], &f64::NAN.to_bits().to_le_bytes()].concat();
    let neg_zero = [&[0x08][..], &(-0.0f64).to_bits().to_le_bytes()].concat();
    for bad in [
        &nan[..],
        &neg_zero,
        &[0x0A, 0, 0, 13, 1],
        &[0x0B, 24, 0, 0, 0, 0, 0, 0],
    ] {
        assert_eq!(None, JsonView::from_trusted(bad).scalar(), "{bad:?}");
    }

    // Found by `fuzz_trusted`: an EXACT node whose digits hold a multibyte character, which made `Display` split it.
    poke(JsonView::from_trusted(include_bytes!(
        "inputs/trusted-exact-non-ascii-digits"
    )));

    // Nesting past 255 stops every walk at the depth cap.
    let mut deep = vec![0x01];
    for _ in 0..1000 {
        deep = array(&deep, &[9]);
    }
    poke(JsonView::from_trusted(&deep));
}
