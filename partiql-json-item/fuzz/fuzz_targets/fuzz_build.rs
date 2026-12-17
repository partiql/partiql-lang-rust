#![no_main]
//! A byte script of builder calls. Each call either works or returns a `BuildError`, and `finish` gives an item
//! that validates. Nothing may panic.

use libfuzzer_sys::fuzz_target;
use partiql_json_item::{JsonBuilder, JsonDate, JsonItem, JsonTime, JsonView};

struct Script<'a>(&'a [u8]);

impl Script<'_> {
    fn take<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0u8; N];
        let n = N.min(self.0.len());
        out[..n].copy_from_slice(&self.0[..n]);
        self.0 = &self.0[n..];
        out
    }

    fn byte(&mut self) -> u8 {
        self.take::<1>()[0]
    }

    fn bytes(&mut self) -> &[u8] {
        let n = usize::from(self.byte()).min(self.0.len());
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        head
    }

    fn date(&mut self) -> JsonDate {
        let [y0, y1, month, day] = self.take::<4>();
        JsonDate {
            year: i16::from_le_bytes([y0, y1]),
            month,
            day,
        }
    }

    fn time(&mut self) -> JsonTime {
        let [hour, minute, second, n0, n1, n2, n3] = self.take::<7>();
        JsonTime {
            hour,
            minute,
            second,
            nanosecond: u32::from_le_bytes([n0, n1, n2, n3]),
        }
    }

    fn offset(&mut self) -> Option<i16> {
        let [flag, o0, o1] = self.take::<3>();
        (flag & 1 == 1).then(|| i16::from_le_bytes([o0, o1]))
    }
}

fn check(item: &JsonItem) {
    let stored = item.to_stored();
    assert!(JsonView::validate(&stored).is_ok(), "the builder made a bad tape");
    assert_eq!(item, &JsonItem::from_stored(&stored).expect("valid"));
    let _ = item.to_string();
}

fuzz_target!(|data: &[u8]| {
    let mut s = Script(data);
    let [size, depth] = s.take::<2>();
    let mut b = JsonBuilder::with_limits(usize::from(size) * 64 + 1, usize::from(depth));
    let mut last: Option<JsonItem> = None;
    while !s.0.is_empty() {
        let _ = match s.byte() % 20 {
            0 => b.null(),
            1 => b.bool(s.byte() & 1 == 1),
            2 => b.int(i32::from_le_bytes(s.take())),
            3 => b.bigint(i64::from_le_bytes(s.take())),
            4 => b.decimal_i128(i128::from_le_bytes(s.take()), u16::from_le_bytes(s.take())),
            5 => {
                let neg = s.byte() & 1 == 1;
                let scale = u16::from_le_bytes(s.take());
                let digits: String = s.bytes().iter().map(|d| char::from(b'0' + d % 11)).collect();
                b.decimal_digits(neg, &digits, scale)
            }
            6 => b.double(f64::from_le_bytes(s.take())),
            7 => {
                let text = String::from_utf8_lossy(s.bytes()).into_owned();
                b.string(&text)
            }
            8 => b.date(s.date()),
            9 => {
                let (t, o) = (s.time(), s.offset());
                b.time(t, o)
            }
            10 => {
                let (d, t, o) = (s.date(), s.time(), s.offset());
                b.timestamp(d, t, o)
            }
            11 => b.begin_array(),
            12 => b.begin_object(),
            13 => {
                let k = String::from_utf8_lossy(s.bytes()).into_owned();
                b.key(&k)
            }
            14 => b.end(),
            15 => {
                let bytes = s.bytes().to_vec();
                b.item(JsonView::from_trusted(&bytes))
            }
            16 => match &last {
                Some(item) => b.item(item.view()),
                None => b.null(),
            },
            17 => {
                if let Ok(item) = b.finish() {
                    check(&item);
                    last = Some(item);
                }
                Ok(())
            }
            18 => {
                b.reset();
                Ok(())
            }
            _ => {
                let m = i128::from_le_bytes(s.take());
                let scale = u16::from_le_bytes(s.take());
                b.decimal_i128_with_precision(m, scale, u16::from_le_bytes(s.take()))
            }
        };
    }
    if let Ok(item) = b.finish() {
        check(&item);
    }
});
