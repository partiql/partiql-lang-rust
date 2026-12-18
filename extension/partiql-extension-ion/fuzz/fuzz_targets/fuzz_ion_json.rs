#![no_main]
//! Arbitrary Ion text after `$json::`, through the PartiQL-encoded decoder. It must give a value of type JSON or an
//! error, never a panic. A value of type JSON must write back and read back as the same value.

use ion_rs_old::element::writer::TextKind;
use libfuzzer_sys::fuzz_target;
use partiql_extension_ion::decode::{IonDecoderBuilder, IonDecoderConfig};
use partiql_extension_ion::encode::{IonEncoderBuilder, IonEncoderConfig};
use partiql_extension_ion::Encoding;
use partiql_value::Value;
use std::panic;
use std::sync::Once;

fn decode(text: &str) -> Option<Value> {
    let reader = ion_rs_old::ReaderBuilder::new().build(text).ok()?;
    let config = IonDecoderConfig::default().with_mode(Encoding::PartiqlEncodedAsIon);
    IonDecoderBuilder::new(config)
        .build(reader)
        .ok()?
        .next()?
        .ok()
}

fn encode(value: &Value) -> String {
    let mut buf = vec![];
    let mut writer = ion_rs_old::TextWriterBuilder::new(TextKind::Compact)
        .build(&mut buf)
        .expect("writer");
    let config = IonEncoderConfig::default().with_mode(Encoding::PartiqlEncodedAsIon);
    let mut encoder = IonEncoderBuilder::new(config)
        .build(&mut writer)
        .expect("encoder");
    encoder
        .write_value(value)
        .expect("a value of type JSON writes");
    drop(encoder);
    drop(writer);
    String::from_utf8(buf).expect("Ion text is UTF-8")
}

/// ion-rs 0.18's text reader panics on some input, before or while the decoder reads it: a decimal exponent past
/// `i64` (`text/parsers/decimal.rs:105`) and an escape past Unicode (`text/parsers/text_support.rs:175`). Its
/// `Decimal::scale()` overflows on an exponent of `i64::MIN`, a panic the decoder catches. libFuzzer's panic hook
/// aborts on every panic, so this hook lets a panic inside ion-rs 0.18 unwind quietly, and the target skips that
/// input. A panic anywhere else still aborts.
fn let_ion_rs_panics_unwind() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let fuzzer_hook = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            let in_ion_rs = info
                .location()
                .is_some_and(|l| l.file().contains("ion-rs-0.18"));
            if !in_ion_rs {
                fuzzer_hook(info);
            }
        }));
    });
}

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let_ion_rs_panics_unwind();
    let input = format!("$json::{text}");
    let Ok(Some(value)) = panic::catch_unwind(|| decode(&input)) else {
        return;
    };
    // ion-rs reads some broken text, such as `$json::]`, as the symbol `$json` with no annotation.
    let Value::Json(_) = &value else {
        return;
    };
    let written = encode(&value);
    // ion-rs 0.18's text writer leaves most control characters unescaped (`text/raw_text_writer.rs:424-441`), so
    // such a string doesn't read back. Its other writes escape what they must.
    if written.chars().any(|c| c.is_ascii_control()) {
        return;
    }
    assert_eq!(
        decode(&written).as_ref(),
        Some(&value),
        "written as {written}"
    );
});
