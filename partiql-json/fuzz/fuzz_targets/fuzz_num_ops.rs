#![no_main]
//! Two numbers from the input bytes, then every operator, unary minus, the comparison, the conversions and `fit`.
//! None may panic. A DECIMAL result keeps at most 38 digits within its declared precision, and the comparison is
//! antisymmetric.

use std::cmp::Ordering;

use libfuzzer_sys::fuzz_target;
use num_bigint::BigUint;
use partiql_json::num::{Dec, Meter, Num};
use partiql_json::path::ir::BinaryOp;

/// Reads one number: a tag byte, then its bytes. A DECIMAL takes a length, that many bytes of magnitude, a scale
/// and a precision slack.
fn num(data: &mut &[u8]) -> Option<Num> {
    let (&tag, rest) = data.split_first()?;
    *data = rest;
    let mut take = |n: usize| -> Option<Vec<u8>> {
        if data.len() < n {
            return None;
        }
        let (head, tail) = data.split_at(n);
        *data = tail;
        Some(head.to_vec())
    };
    match tag % 4 {
        0 => Some(Num::Int(i32::from_le_bytes(take(4)?.try_into().ok()?))),
        1 => Some(Num::BigInt(i64::from_le_bytes(take(8)?.try_into().ok()?))),
        2 => Num::double(f64::from_le_bytes(take(8)?.try_into().ok()?)),
        _ => {
            let len = usize::from(take(1)?[0] % 64);
            let magnitude = take(len)?;
            let meta = take(3)?;
            let unscaled = BigUint::from_bytes_le(&magnitude).to_string();
            let scale = i64::from(i16::from_le_bytes([meta[1], meta[0] >> 1])) % 1200;
            let precision = unscaled.len() as i64 + i64::from(meta[2] % 8);
            Dec::from_digits(meta[0] & 1 == 1, &unscaled, scale, precision).map(Num::Dec)
        }
    }
}

fn check(r: &Num) {
    if let Num::Dec(d) = r {
        assert!(d.precision() <= 38, "{d:?}");
        assert!(d.digits() as i64 <= d.precision(), "{d:?}");
    }
    if let Num::Double(v) = r {
        assert!(v.is_finite() && (*v != 0.0 || v.is_sign_positive()));
    }
}

fuzz_target!(|data: &[u8]| {
    let mut data = data;
    let (Some(a), Some(b)) = (num(&mut data), num(&mut data)) else {
        return;
    };
    let mut meter = Meter::new();
    for op in [
        BinaryOp::Add,
        BinaryOp::Subtract,
        BinaryOp::Multiply,
        BinaryOp::Divide,
        BinaryOp::Modulo,
    ] {
        if let Ok(r) = Num::binary(op, &a, &b, &mut meter) {
            check(&r);
        }
    }
    let _ = a.negate(&mut meter);
    let ab = a.compare(&b, &mut meter);
    assert_eq!(ab, b.compare(&a, &mut meter).reverse());
    assert_eq!(a.compare(&a, &mut meter), Ordering::Equal);
    // A subscript truncates toward zero, so it is 0 or has the sign of the number.
    let index = a.to_index(&mut meter);
    let sign = a.compare(&Num::Int(0), &mut meter);
    assert!(index == 0 || index.cmp(&0) == sign, "{a:?} gives {index}");
    let f = a.to_f64(&mut meter);
    if let Some(d) = Dec::from_f64(f) {
        // The shortest decimal reads back as the same double.
        assert_eq!(Num::Dec(d.clone()).to_f64(&mut meter), f);
        let _ = d.fit(38, 6, &mut meter);
    }
    if let Num::Dec(d) = &a {
        let _ = d.fit(38, 10, &mut meter);
        let _ = d.to_string();
    }
});
