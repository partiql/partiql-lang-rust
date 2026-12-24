//! The builder's caps, its misuse errors, and reuse across rows.

mod common;

use common::*;
use partiql_json_item::*;

fn nested_arrays(b: &mut JsonBuilder, depth: usize) -> Result<(), BuildError> {
    for _ in 0..depth {
        b.begin_array()?;
    }
    for _ in 0..depth {
        b.end()?;
    }
    Ok(())
}

/// PLK accepts 255 levels and refuses 256 (`JsonTextParserTest.kt:249-251`).
#[test]
fn depth_255_builds_and_256_fails() {
    let item = build(|b| nested_arrays(b, MAX_DEPTH));
    assert!(JsonItem::from_stored(&item.to_stored()).is_ok());

    let mut b = JsonBuilder::new();
    for _ in 0..MAX_DEPTH {
        b.begin_array().expect("within the cap");
    }
    assert_eq!(Err(BuildError::Depth { max: MAX_DEPTH }), b.begin_array());
    assert_eq!(Err(BuildError::Depth { max: MAX_DEPTH }), b.begin_object());
    // The refused call left the builder as it was.
    for _ in 0..MAX_DEPTH {
        b.end().expect("open");
    }
    assert_eq!(item, b.finish().expect("complete"));
}

#[test]
fn item_checks_the_depth_that_is_left() {
    let deep = build(|b| nested_arrays(b, 200));
    let mut b = JsonBuilder::new();
    for _ in 0..55 {
        b.begin_array().expect("within the cap");
    }
    b.item(deep.view()).expect("55 + 200 is 255");
    b.reset();
    for _ in 0..100 {
        b.begin_array().expect("within the cap");
    }
    assert_eq!(
        Err(BuildError::Depth { max: MAX_DEPTH }),
        b.item(deep.view())
    );
}

#[test]
fn item_of_a_trusted_view_256_deep_fails() {
    // 256 nested empty arrays, built by hand, since the builder can't make them.
    let mut node = vec![0x10, 9, 0, 0, 0, 0, 0, 0, 0];
    for _ in 1..256 {
        let len = (node.len() + 13) as u32;
        let mut outer = vec![0x10];
        outer.extend_from_slice(&len.to_le_bytes());
        outer.extend_from_slice(&1u32.to_le_bytes());
        outer.extend_from_slice(&node);
        outer.extend_from_slice(&9u32.to_le_bytes());
        node = outer;
    }
    let mut b = JsonBuilder::new();
    assert_eq!(
        Err(BuildError::Depth { max: MAX_DEPTH }),
        b.item(JsonView::from_trusted(&node))
    );
    let mut stored = vec![TAPE_VERSION];
    stored.extend_from_slice(&node);
    assert!(matches!(
        JsonView::validate(&stored),
        Err(TapeError::Depth { max: 255, .. })
    ));
}

#[test]
fn the_size_cap_stops_the_write_that_would_pass_it() {
    let mut b = JsonBuilder::with_limits(64, MAX_DEPTH);
    b.begin_array().expect("10 bytes");
    let mut n = 0;
    let err = loop {
        match b.int(n) {
            Ok(()) => n += 1,
            Err(e) => break e,
        }
    };
    assert_eq!(BuildError::TapeSize { max: 64 }, err);
    // Each INT takes 5 bytes and 4 of table: 1 + 9 + 6 * 9 = 64.
    assert_eq!(6, n);
    // No partial item was written, and the table still fits.
    b.end().expect("the table was reserved");
    let item = b.finish().expect("complete");
    assert_eq!(64, item.to_stored().len());
    assert!(JsonItem::from_stored(&item.to_stored()).is_ok());

    let mut b = JsonBuilder::with_limits(16, MAX_DEPTH);
    assert_eq!(
        Err(BuildError::TapeSize { max: 16 }),
        b.string("0123456789abcdef")
    );
    b.begin_object().expect("10 bytes");
    assert_eq!(Err(BuildError::TapeSize { max: 16 }), b.key("ab"));
    b.reset();
    assert_eq!(
        Err(BuildError::TapeSize { max: 16 }),
        b.item(JsonView::from_trusted(&[0x01; 100]))
    );

    // Caps larger than the defaults are clamped to them.
    let mut b = JsonBuilder::with_limits(usize::MAX, 1_000);
    nested_arrays(&mut b, MAX_DEPTH).expect("255 levels");
    b.reset();
    for _ in 0..MAX_DEPTH {
        b.begin_array().expect("within the cap");
    }
    assert_eq!(Err(BuildError::Depth { max: MAX_DEPTH }), b.begin_array());
}

#[test]
fn decimal_caps() {
    let mut b = JsonBuilder::new();
    b.decimal_digits(false, &"1".repeat(MAX_DECIMAL_DIGITS), 0)
        .expect("1000 digits");
    b.reset();
    assert_eq!(
        Err(BuildError::DecimalSize {
            what: "digit count",
            max: 1000
        }),
        b.decimal_digits(false, &"1".repeat(MAX_DECIMAL_DIGITS + 1), 0)
    );
    // Leading zeros don't count.
    b.decimal_digits(false, &format!("{}1", "0".repeat(5000)), 0)
        .expect("one digit");
    b.reset();
    b.decimal_i128(1, MAX_DECIMAL_SCALE as u16)
        .expect("scale 1000");
    b.reset();
    assert_eq!(
        Err(BuildError::DecimalSize {
            what: "scale",
            max: 1000
        }),
        b.decimal_i128(1, MAX_DECIMAL_SCALE as u16 + 1)
    );
    assert!(matches!(
        b.decimal_digits(false, "1x", 0),
        Err(BuildError::Misuse(_))
    ));
    assert!(matches!(
        b.decimal_digits(false, "", 0),
        Err(BuildError::Misuse(_))
    ));
}

#[test]
fn datetime_checks() {
    let mut b = JsonBuilder::new();
    let bad_dates = [
        JsonDate {
            month: 2,
            day: 30,
            ..DATE
        },
        JsonDate {
            year: 2023,
            month: 2,
            day: 29,
        },
        JsonDate { month: 13, ..DATE },
        JsonDate { day: 0, ..DATE },
        JsonDate {
            year: 10_000,
            ..DATE
        },
        JsonDate {
            year: -10_000,
            ..DATE
        },
    ];
    for d in bad_dates {
        let error = b.date(d).expect_err("a bad date");
        match d.year {
            -9_999..=9_999 => assert!(matches!(error, BuildError::Datetime(_)), "{d:?}"),
            _ => assert!(matches!(error, BuildError::DatetimeRange(_)), "{d:?}"),
        }
    }
    for d in [
        JsonDate {
            month: 2,
            day: 29,
            ..DATE
        },
        JsonDate {
            year: -9999,
            month: 12,
            day: 31,
        },
        JsonDate {
            year: 2000,
            month: 2,
            day: 29,
        },
    ] {
        b.date(d).expect("a real date");
        b.reset();
    }
    let bad_times = [
        JsonTime { hour: 24, ..TIME },
        JsonTime { minute: 60, ..TIME },
        JsonTime { second: 60, ..TIME },
        JsonTime {
            nanosecond: 1_000_000_000,
            ..TIME
        },
    ];
    for t in bad_times {
        assert!(
            matches!(b.time(t, None), Err(BuildError::Datetime(_))),
            "{t:?}"
        );
        assert!(matches!(
            b.timestamp(DATE, t, None),
            Err(BuildError::Datetime(_))
        ));
    }
    b.time(TIME, Some(1080)).expect("+18:00");
    b.reset();
    b.time(TIME, Some(-1080)).expect("-18:00");
    b.reset();
    for o in [1081, -1081, i16::MIN] {
        assert!(matches!(
            b.time(TIME, Some(o)),
            Err(BuildError::DatetimeRange(_))
        ));
        assert!(matches!(
            b.timestamp(DATE, TIME, Some(o)),
            Err(BuildError::DatetimeRange(_))
        ));
    }
}

#[test]
fn misuse_is_an_error() {
    // `setup` must work, and then `call` must fail with `Misuse(reason)`.
    type Step = fn(&mut JsonBuilder) -> Result<(), BuildError>;
    let misuse = |setup: Step, call: Step, reason: &'static str| {
        let mut b = JsonBuilder::new();
        setup(&mut b).expect("setup");
        assert_eq!(Err(BuildError::Misuse(reason)), call(&mut b), "{reason}");
    };
    let none: Step = |_| Ok(());
    let object: Step = |b| b.begin_object();
    let array: Step = |b| b.begin_array();
    let object_key: Step = |b| {
        b.begin_object()?;
        b.key("a")
    };
    let root: Step = |b| b.null();
    let needs_key = "a value in an object needs a key first";
    misuse(object, |b| b.int(1), needs_key);
    misuse(object, |b| b.begin_array(), needs_key);
    // A misplaced item is refused before its bytes are read, so even bad bytes give Misuse.
    misuse(
        object,
        |b| b.item(JsonView::from_trusted(&[0xFF; 8])),
        needs_key,
    );
    let key_outside = "a key is only allowed in an object";
    misuse(none, |b| b.key("a"), key_outside);
    misuse(array, |b| b.key("a"), key_outside);
    misuse(
        object_key,
        |b| b.key("b"),
        "a key needs a value before the next key",
    );
    misuse(object_key, |b| b.end(), "a key has no value");
    misuse(none, |b| b.end(), "no array or object is open");
    misuse(root, |b| b.end(), "no array or object is open");
    misuse(root, |b| b.null(), "the item already has a value");
    misuse(root, |b| b.begin_object(), "the item already has a value");
    // Finish with an open container, or with no value.
    misuse(
        array,
        |b| b.finish().map(|_| ()),
        "an array or object is still open",
    );
    misuse(none, |b| b.finish().map(|_| ()), "the item has no value");
}

/// `string_in` and `key_in` read past their range to copy a short string at a fixed size. They must write what
/// `string` and `key` write, for every range, near the text's end too.
#[test]
fn string_in_and_key_in_write_what_string_and_key_write() {
    let text = "ab\u{e9}cdefghijklmnopqrstuvwxyz0123456789\u{1F600}";
    let ends: Vec<usize> = (0..=text.len())
        .filter(|&i| text.is_char_boundary(i))
        .collect();
    for &start in &ends {
        for &end in ends.iter().filter(|&&e| e >= start) {
            let v = &text[start..end];
            assert_eq!(
                build(|b| b.string(v)),
                build(|b| b.string_in(text, start..end)),
                "{v:?}"
            );
            let member = |b: &mut JsonBuilder, in_text: bool| {
                b.begin_object()?;
                if in_text {
                    b.key_in(text, start..end)?;
                } else {
                    b.key(v)?;
                }
                b.null()?;
                b.end()
            };
            assert_eq!(
                build(|b| member(b, false)),
                build(|b| member(b, true)),
                "{v:?}"
            );
        }
    }
}

#[test]
fn a_string_range_must_be_in_bounds_and_on_character_boundaries() {
    let reason = "a string range out of bounds or off a character boundary";
    let text = "a\u{e9}b";
    // Past the end, inside `\u{e9}`, backwards, and ending inside `\u{e9}`.
    for (start, end) in [(0, 5), (2, 3), (3, 2), (0, 2)] {
        let range = start..end;
        let mut b = JsonBuilder::new();
        assert_eq!(
            Err(BuildError::Misuse(reason)),
            b.string_in(text, range.clone()),
            "{range:?}"
        );
        b.begin_object().expect("open");
        assert_eq!(
            Err(BuildError::Misuse(reason)),
            b.key_in(text, range.clone()),
            "{range:?}"
        );
        // The refused calls left the builder as it was.
        b.key("k").expect("a key");
        b.int(1).expect("a value");
        b.end().expect("close");
        assert_eq!(
            build(|b| {
                b.begin_object()?;
                b.key("k")?;
                b.int(1)?;
                b.end()
            }),
            b.finish().expect("complete")
        );
    }
}

#[test]
fn a_string_at_the_size_cap_fits_with_text_after_it() {
    // The version byte, the 5-byte header and 10 bytes make 16. The text after the range doesn't count.
    let text = "0123456789 and more text after the string";
    let mut b = JsonBuilder::with_limits(16, MAX_DEPTH);
    b.string_in(text, 0..10).expect("16 bytes");
    let item = b.finish().expect("complete");
    assert_eq!(build(|b| b.string("0123456789")), item);
    assert_eq!(
        Err(BuildError::TapeSize { max: 16 }),
        b.string_in(text, 0..11)
    );
}

#[test]
fn the_builder_is_reused_across_rows() {
    let mut b = JsonBuilder::new();
    let mut items = Vec::new();
    for row in 0..3 {
        b.begin_object().expect("open");
        b.key("row").expect("key");
        b.int(row).expect("value");
        b.end().expect("close");
        items.push(b.finish().expect("complete"));
    }
    for (row, item) in items.iter().enumerate() {
        let (k, v) = item.members().next().expect("one member");
        assert_eq!("row", k);
        assert_eq!(Some(JsonScalar::Int(row as i32)), v.scalar());
    }
    // An error mid-row, then reset, then a clean row.
    b.begin_array().expect("open");
    assert!(b.double(f64::NAN).is_err());
    b.reset();
    b.int(7).expect("a fresh row");
    assert_eq!(build(|b| b.int(7)), b.finish().expect("complete"));
}
