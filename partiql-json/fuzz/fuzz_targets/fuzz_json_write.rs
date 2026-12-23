#![no_main]
//! An item built from fuzz bytes through `JsonBuilder`, written with a `max_len` from the same bytes.
//!
//! - `write` never panics, and never fails with an internal error. It fails only for an item that holds a
//!   datetime.
//! - The result is `None`, or a text of at most `max_len` UTF-16 units. A text parses, and writing what it
//!   parses to gives the same text again. The one exception is a DECIMAL whose plain text passes the parser's
//!   number-length limit.
//! - The limit is exact: with `max_len` set to the text's length, the same text comes back, and one unit less
//!   gives `None`.

use libfuzzer_sys::fuzz_target;
use partiql_json::{parse, write, InvalidTextReason, JsonError, JsonErrorCode, JsonLimit, MAX_NUMBER_LENGTH};
use partiql_json_item::{JsonBuilder, JsonDate, JsonItem, JsonKind, JsonScalar, JsonTime, JsonView};

/// Reads fuzz bytes in order, with zeros once they run out.
struct Bytes<'a>(&'a [u8]);

impl Bytes<'_> {
    fn u8(&mut self) -> u8 {
        match self.0.split_first() {
            Some((b, rest)) => {
                self.0 = rest;
                *b
            }
            None => 0,
        }
    }

    fn array<const N: usize>(&mut self) -> [u8; N] {
        let mut a = [0; N];
        for b in &mut a {
            *b = self.u8();
        }
        a
    }

    fn str(&mut self) -> String {
        let n = usize::from(self.u8() % 32);
        let raw: Vec<u8> = (0..n).map(|_| self.u8()).collect();
        String::from_utf8_lossy(&raw).into_owned()
    }

    fn date(&mut self) -> JsonDate {
        JsonDate {
            year: i16::from_le_bytes(self.array()) % 10_000,
            month: self.u8() % 13,
            day: self.u8() % 32,
        }
    }

    fn time(&mut self) -> JsonTime {
        JsonTime {
            hour: self.u8() % 25,
            minute: self.u8() % 61,
            second: self.u8() % 61,
            nanosecond: u32::from_le_bytes(self.array()) % 1_000_000_001,
        }
    }

    fn offset(&mut self) -> Option<i16> {
        let o = i16::from_le_bytes(self.array());
        (o % 2 == 0).then_some(o % 1_100)
    }
}

/// Builds an item from the bytes. A call the builder refuses leaves it as it was, so refusals are ignored.
fn build(b: &mut Bytes<'_>) -> Option<JsonItem> {
    let mut builder = JsonBuilder::with_limits(1 << 20, 255);
    let mut open = 0usize;
    while !b.0.is_empty() {
        // A refused call is part of the input, not a failure
        let _refused = match b.u8() % 14 {
            0 => builder.begin_array().is_ok().then(|| open += 1).is_some(),
            1 => builder.begin_object().is_ok().then(|| open += 1).is_some(),
            2 => builder.end().is_ok().then(|| open -= 1).is_some(),
            3 => builder.key(&b.str()).is_ok(),
            4 => builder.null().is_ok(),
            5 => builder.bool(b.u8() & 1 == 1).is_ok(),
            6 => builder.int(i32::from_le_bytes(b.array())).is_ok(),
            7 => builder.bigint(i64::from_le_bytes(b.array())).is_ok(),
            8 => {
                let m = i128::from_le_bytes(b.array());
                let scale = u16::from_le_bytes(b.array()) % 1_100;
                builder.decimal_i128(m, scale).is_ok()
            }
            9 => {
                let negative = b.u8() & 1 == 1;
                let n = usize::from(b.u8()) * 4 + 1;
                let digits: String = (0..n).map(|_| char::from(b'0' + b.u8() % 10)).collect();
                let scale = u16::from_le_bytes(b.array()) % 1_100;
                builder.decimal_digits(negative, &digits, scale).is_ok()
            }
            10 => builder.double(f64::from_le_bytes(b.array())).is_ok(),
            11 => builder.string(&b.str()).is_ok(),
            12 => builder.date(b.date()).is_ok(),
            _ => {
                let (d, t, o) = (b.date(), b.time(), b.offset());
                if b.u8() & 1 == 0 {
                    builder.time(t, o).is_ok()
                } else {
                    builder.timestamp(d, t, o).is_ok()
                }
            }
        };
    }
    // Close what is open. A key with no value gets a null.
    while open > 0 {
        if builder.end().is_err() {
            builder.null().ok()?;
            continue;
        }
        open -= 1;
    }
    builder.finish().ok()
}

/// Whether an item at any depth is a DECIMAL whose plain text is over the parser's limit.
fn has_long_decimal(v: JsonView<'_>) -> bool {
    match v.kind() {
        JsonKind::Array => v.elements().any(has_long_decimal),
        JsonKind::Object => v.members().any(|(_, e)| has_long_decimal(e)),
        _ => {
            matches!(v.scalar(), Some(JsonScalar::Decimal(_)))
                && write(v, usize::MAX)
                    .expect("writes")
                    .is_some_and(|t| units(&t) > MAX_NUMBER_LENGTH)
        }
    }
}

fn units(s: &str) -> usize {
    s.encode_utf16().count()
}

fuzz_target!(|data: &[u8]| {
    let mut b = Bytes(data);
    let max_len = usize::from(u16::from_le_bytes(b.array())) * 16;
    let Some(item) = build(&mut b) else {
        return;
    };
    match write(item.view(), max_len) {
        Ok(None) => {}
        Ok(Some(text)) => {
            let n = units(&text);
            assert!(n <= max_len, "{n} units for a limit of {max_len}");
            match parse(&text, false) {
                Ok(back) => {
                    let again = write(back.view(), usize::MAX)
                        .expect("writes")
                        .expect("no limit");
                    assert_eq!(again, text);
                }
                // A DECIMAL may have up to 1,000 digits and a scale up to 1,000, so its plain text, with a sign,
                // `0.` and leading zeros, can pass the parser's 1,000-character number limit. PLK's items allow
                // the same decimals.
                Err(JsonError::JsonLimitExceeded {
                    limit: JsonLimit::NumberLength,
                    ..
                }) => assert!(has_long_decimal(item.view()), "{text:?}"),
                Err(e) => panic!("{text:?}: {e}"),
            }
            assert_eq!(write(item.view(), n).expect("writes"), Some(text));
            if n > 0 {
                assert_eq!(write(item.view(), n - 1).expect("writes"), None);
            }
        }
        Err(e) => {
            assert_eq!(e.code(), JsonErrorCode::InvalidJsonText, "{e}");
            assert!(
                matches!(
                    e,
                    JsonError::InvalidJsonText {
                        reason: InvalidTextReason::DatetimeHasNoText,
                        offset: None,
                        ..
                    }
                ),
                "{e:?}"
            );
        }
    }
});
