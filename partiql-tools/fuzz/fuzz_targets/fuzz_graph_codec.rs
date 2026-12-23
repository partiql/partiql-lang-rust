//! Decodes arbitrary bytes as a stored graph. Decoding must never panic, and a graph that
//! decodes must encode and decode back to an equal graph. The work budget must hold at its
//! boundary: a graph decodes at exactly its units and stops at the limit plus one below that,
//! and the writer counts the same units as the reader charges.
#![no_main]

use libfuzzer_sys::fuzz_target;
use partiql_tools::row_codec::{DeserializeError, GraphLimits, GraphRead, GraphWrite};
use partiql_tools::test_support::{decode_graph_with, encode_graph_with};

fuzz_target!(|data: &[u8]| {
    // The tag first, so every input is a graph's bytes
    let mut bytes = Vec::with_capacity(data.len() + 1);
    bytes.push(partiql_tools::row_codec::TAG_GRAPH);
    bytes.extend_from_slice(data);
    let unlimited = GraphRead::new(usize::MAX);
    let Ok(graph) = decode_graph_with(&bytes, &unlimited) else {
        // A small budget never panics either
        let _ = decode_graph_with(&bytes, &GraphRead::new(3));
        return;
    };
    let units = unlimited.used();
    assert!(units < bytes.len(), "every unit reads a byte");

    // The writer counts what the reader charges: exactly enough stores it, one less refuses
    let caps = GraphLimits {
        nodes: u32::MAX,
        edges: u32::MAX,
        bytes: u32::MAX,
    };
    let exact = GraphWrite {
        limits: caps,
        budget: units,
    };
    let encoded = encode_graph_with(&graph, &exact).expect("a decoded graph encodes");
    if units > 0 {
        let short = GraphWrite {
            budget: units - 1,
            ..exact
        };
        encode_graph_with(&graph, &short).expect_err("one unit short");
    }
    let read = GraphRead::new(units);
    let again = decode_graph_with(&encoded, &read).expect("an encoded graph decodes");
    assert_eq!(*again, *graph);
    assert_eq!(read.used(), units);

    if units > 0 {
        let read = GraphRead::new(units - 1);
        let err = decode_graph_with(&bytes, &read).expect_err("one unit less");
        assert!(
            matches!(err, DeserializeError::GraphWorkExceeded(_)),
            "{err}"
        );
        assert_eq!(read.used(), units, "stops at the limit plus one");
    }
});
