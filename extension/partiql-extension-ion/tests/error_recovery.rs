//! A value that fails to decode inside a container must not change how the rest of the stream reads. The decoder
//! reports the error for that top-level value, then reads the next top-level value from the top level.

use ion_rs_old::element::writer::ElementWriter;
use ion_rs_old::element::Element;
use ion_rs_old::IonWriter;
use partiql_extension_ion::decode::{IonDecodeError, IonDecoderBuilder, IonDecoderConfig};
use partiql_extension_ion::Encoding;
use partiql_value::{tuple, Value};
use std::mem::{discriminant, Discriminant};

/// Every top-level value of `ion`, decoded in `encoding`, from a text reader and from a binary reader. Both must
/// give the same values and the same kinds of error.
fn decode_all(ion: &str, encoding: Encoding) -> Vec<Result<Value, IonDecodeError>> {
    let decode = |reader| -> Vec<_> {
        IonDecoderBuilder::new(IonDecoderConfig::default().with_mode(encoding))
            .build(reader)
            .expect("decoder")
            .collect()
    };
    let text = decode(ion_rs_old::ReaderBuilder::new().build(ion).expect("reader"));

    let mut binary = vec![];
    {
        let mut writer = ion_rs_old::BinaryWriterBuilder::new()
            .build(&mut binary)
            .expect("writer");
        for element in Element::read_all(ion.as_bytes()).expect("valid Ion") {
            writer.write_element(&element).expect("write");
        }
        writer.flush().expect("flush");
    }
    let binary = decode(
        ion_rs_old::ReaderBuilder::new()
            .build(binary.as_slice())
            .expect("reader"),
    );
    // The two readers word some errors differently, so errors compare by kind.
    assert_eq!(
        shape(&text),
        shape(&binary),
        "text and binary Ion decode differently"
    );
    text
}

fn shape(
    results: &[Result<Value, IonDecodeError>],
) -> Vec<Result<&Value, Discriminant<IonDecodeError>>> {
    results
        .iter()
        .map(|r| r.as_ref().map_err(discriminant))
        .collect()
}

/// Asserts that `ion` decodes to an error, then to `rest`, and then ends.
#[track_caller]
fn assert_error_then(ion: &str, encoding: Encoding, rest: &[Value]) {
    let results = decode_all(ion, encoding);
    let (first, values) = results.split_first().expect("at least one result");
    assert!(
        first.is_err(),
        "{ion}: expected an error first, got {first:?}"
    );
    let values: Vec<_> = values
        .iter()
        .map(|r| r.clone().unwrap_or_else(|e| panic!("{ion}: {e}")))
        .collect();
    assert_eq!(values, rest, "{ion}");
}

fn after() -> Vec<Value> {
    vec![Value::from(2), Value::from(tuple![("k", 3)])]
}

#[test]
fn json_error_at_depth_1() {
    for bad in [
        "$json::[1, nan, 7, 8]",
        "$json::{a: 1, b: nan, c: 7}",
        "$json::[1, sym, 7]",
        "$json::[1, $json::2, 7]",
    ] {
        let ion = format!("{bad} 2 {{k: 3}}");
        assert_error_then(&ion, Encoding::PartiqlEncodedAsIon, &after());
    }
}

#[test]
fn json_error_at_depth_3() {
    for bad in [
        "$json::[[[1, nan, 7]], 8]",
        "$json::{a: [{b: nan, c: 7}], d: 8}",
        "$json::{a: [$date::{year: 2025, month: 13, day: 1}, 7]}",
    ] {
        let ion = format!("{bad} 2 {{k: 3}}");
        assert_error_then(&ion, Encoding::PartiqlEncodedAsIon, &after());
    }
}

#[test]
fn plain_ion_error_at_depth_1() {
    for encoding in [Encoding::Ion, Encoding::PartiqlEncodedAsIon] {
        for bad in [
            "[1, 99999999999999999999999, 7, 8]",
            "{a: 1, b: 99999999999999999999999, c: 7}",
            "[1, (a b), 7]",
            "{a: 1, b: $0, c: 7}",
        ] {
            let ion = format!("{bad} 2 {{k: 3}}");
            assert_error_then(&ion, encoding, &after());
        }
    }
}

#[test]
fn plain_ion_error_at_depth_3() {
    for encoding in [Encoding::Ion, Encoding::PartiqlEncodedAsIon] {
        for bad in [
            "[[[1, 99999999999999999999999, 7]], 8]",
            "{a: [{b: (a b), c: 7}], d: 8}",
        ] {
            let ion = format!("{bad} 2 {{k: 3}}");
            assert_error_then(&ion, encoding, &after());
        }
    }
}

#[test]
fn partiql_encoded_error_inside_container() {
    for bad in [
        // depth 1
        "$time::{hour: 1, minute: 2, bogus: 3}",
        "$interval_ym::{years: -1, months: 2}",
        "$bag::[1, (a b), 7]",
        // depth 3
        "{a: [$time::{hour: 1, minute: 2, bogus: 3}, 7], b: 8}",
        "$bag::[[$interval_dt::{days: 1, hours: sym}, 7], 8]",
        "$graph::{nodes: [{id: n1, labels: [\"a\", 1]}], edges: []}",
        // valid Ion of the wrong shape, which the decoder reports as an `IonReaderError`
        "$graph::{nodes: [{id: a}], edges: [{id: e, ends: ()}]}",
        "$graph::{nodes: [{id: a}], edges: [{id: e, ends: (a ->)}]}",
        "{a: [{b: $0}, 7], c: 8}",
        "[1, {$0: 2}, 7]",
    ] {
        let ion = format!("{bad} 2 {{k: 3}}");
        assert_error_then(&ion, Encoding::PartiqlEncodedAsIon, &after());
    }
}

#[test]
fn errors_in_a_row() {
    let ion = "$json::[nan] [99999999999999999999999] 2 $json::{a: [nan]} {k: 3}";
    let results = decode_all(ion, Encoding::PartiqlEncodedAsIon);
    let oks: Vec<_> = results.iter().map(Result::is_ok).collect();
    assert_eq!(oks, [false, false, true, false, true]);
    assert_eq!(results[2], Ok(Value::from(2)));
    assert_eq!(results[4], Ok(Value::from(tuple![("k", 3)])));
}

#[test]
fn error_in_the_last_value_ends_the_stream() {
    let results = decode_all("2 $json::{a: [1, nan, 7]}", Encoding::PartiqlEncodedAsIon);
    assert_eq!(results.len(), 2, "{results:?}");
    assert_eq!(results[0], Ok(Value::from(2)));
    assert!(results[1].is_err());
}

#[test]
fn top_level_scalar_error_is_unchanged() {
    assert_error_then("$0 2 {k: 3}", Encoding::Ion, &after());
    assert_error_then("99999999999999999999999 2 {k: 3}", Encoding::Ion, &after());
    assert_error_then(
        "$json::nan 2 {k: 3}",
        Encoding::PartiqlEncodedAsIon,
        &after(),
    );
}

/// The Ion reader returns the same error on every later call, so an error from the reader ends the stream.
#[test]
fn reader_error_ends_the_stream() {
    for encoding in [Encoding::Ion, Encoding::PartiqlEncodedAsIon] {
        for ion in [
            "1 ] 2",
            "1 {a: 2 3",
            "1 [2, ,] 3",
            "1 {a: } 3",
            "1 $json::[2, ,] 3",
        ] {
            let reader = ion_rs_old::ReaderBuilder::new().build(ion).expect("reader");
            let results: Vec<_> =
                IonDecoderBuilder::new(IonDecoderConfig::default().with_mode(encoding))
                    .build(reader)
                    .expect("decoder")
                    .take(10)
                    .collect();
            assert_eq!(results.len(), 2, "{ion}: {results:?}");
            assert_eq!(results[0], Ok(Value::from(1)), "{ion}");
            assert!(
                matches!(results[1], Err(IonDecodeError::IonReaderError(_))),
                "{ion}: {results:?}"
            );
        }
    }
}

/// When the rest of the failed container is not valid Ion, stepping out of it fails. That error comes next, and then
/// the stream ends.
#[test]
fn bad_ion_after_a_decode_error_ends_the_stream() {
    for (encoding, ion) in [
        (Encoding::Ion, "[99999999999999999999999, ,] 2"),
        (Encoding::PartiqlEncodedAsIon, "$json::[nan, ,] 2"),
        (
            Encoding::PartiqlEncodedAsIon,
            "{a: [$json::[nan], {b: ]}} 2",
        ),
    ] {
        let reader = ion_rs_old::ReaderBuilder::new().build(ion).expect("reader");
        let results: Vec<_> =
            IonDecoderBuilder::new(IonDecoderConfig::default().with_mode(encoding))
                .build(reader)
                .expect("decoder")
                .take(10)
                .collect();
        assert_eq!(results.len(), 2, "{ion}: {results:?}");
        assert!(
            !matches!(results[0], Err(IonDecodeError::IonReaderError(_))) && results[0].is_err(),
            "{ion}: {results:?}"
        );
        assert!(
            matches!(results[1], Err(IonDecodeError::IonReaderError(_))),
            "{ion}: {results:?}"
        );
    }
}

/// The decoder reports some valid Ion of the wrong shape as an `IonReaderError`. The reader is fine, so decoding goes
/// on with the next top-level value.
#[test]
fn reader_error_for_valid_ion_recovers() {
    for (encoding, bad) in [
        (
            Encoding::PartiqlEncodedAsIon,
            "$graph::{nodes: [{id: a}], edges: [{id: e, ends: ()}]}",
        ),
        (Encoding::Ion, "{a: [{b: $0}, 7], c: 8}"),
        (Encoding::Ion, "$0"),
    ] {
        let ion = format!("{bad} 2 {{k: 3}}");
        let results = decode_all(&ion, encoding);
        assert!(
            matches!(results[0], Err(IonDecodeError::IonReaderError(_))),
            "{ion}: {results:?}"
        );
        assert_eq!(
            results[1..],
            after().into_iter().map(Ok).collect::<Vec<_>>(),
            "{ion}"
        );
    }
}

#[test]
fn ended_stream_stays_ended() {
    for ion in ["1", "1 ] 2", "[99999999999999999999999, ,] 2"] {
        let reader = ion_rs_old::ReaderBuilder::new().build(ion).expect("reader");
        let mut iter = IonDecoderBuilder::new(IonDecoderConfig::default())
            .build(reader)
            .expect("decoder");
        while iter.next().is_some() {}
        for _ in 0..3 {
            assert!(iter.next().is_none(), "{ion}");
        }
    }
}
