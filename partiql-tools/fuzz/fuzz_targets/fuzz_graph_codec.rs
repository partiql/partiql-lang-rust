//! Decodes arbitrary bytes as a stored graph. Decoding must never panic, and a graph that
//! decodes must encode and decode back to an equal graph.
#![no_main]

use libfuzzer_sys::fuzz_target;
use partiql_tools::test_support::{decode_graph, encode_graph};

fuzz_target!(|data: &[u8]| {
    // The tag first, so every input is a graph's bytes
    let mut bytes = Vec::with_capacity(data.len() + 1);
    bytes.push(partiql_tools::row_codec::TAG_GRAPH);
    bytes.extend_from_slice(data);
    if let Ok(graph) = decode_graph(&bytes) {
        let encoded = encode_graph(&graph).expect("a decoded graph encodes");
        let again = decode_graph(&encoded).expect("an encoded graph decodes");
        assert_eq!(*again, *graph);
    }
});
