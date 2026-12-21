//! Decodes arbitrary bytes as a stored graph. Decoding must never panic, and a graph that
//! decodes must encode and decode back to an equal graph. The limits and the work budget must
//! hold at their boundaries: a graph decodes at its exact counts, bytes and work, and one less
//! of any refuses it, with the budget stopping at its limit plus one.
#![no_main]

use libfuzzer_sys::fuzz_target;
use partiql_tools::row_codec::{DeserializeError, GraphLimits, GraphRead};
use partiql_tools::test_support::{decode_graph_with, encode_graph};

fuzz_target!(|data: &[u8]| {
    // The tag first, so every input is a graph's bytes
    let mut bytes = Vec::with_capacity(data.len() + 1);
    bytes.push(partiql_tools::row_codec::TAG_GRAPH);
    bytes.extend_from_slice(data);
    let unlimited = GraphRead::new(GraphLimits::default(), usize::MAX);
    let Ok(graph) = decode_graph_with(&bytes, &unlimited) else {
        // A small budget never panics either
        let _ = decode_graph_with(&bytes, &GraphRead::new(GraphLimits::default(), 3));
        return;
    };
    let used = unlimited.used();
    assert!(used < bytes.len(), "every unit reads a byte");
    let encoded = encode_graph(&graph).expect("a decoded graph encodes");
    let again =
        decode_graph_with(&encoded, &GraphRead::default()).expect("an encoded graph decodes");
    assert_eq!(*again, *graph);

    let t = graph.topology();
    let exact = GraphLimits {
        nodes: t.node_count() as u32,
        edges: t.edge_count() as u32,
        bytes: bytes.len() as u32,
    };
    let read = GraphRead::new(exact, used);
    assert_eq!(
        *decode_graph_with(&bytes, &read).expect("fits exactly"),
        *graph
    );
    assert_eq!(read.used(), used);
    let mut tighter = vec![GraphLimits {
        bytes: exact.bytes - 1,
        ..exact
    }];
    if exact.nodes > 0 {
        tighter.push(GraphLimits {
            nodes: exact.nodes - 1,
            ..exact
        });
    }
    if exact.edges > 0 {
        tighter.push(GraphLimits {
            edges: exact.edges - 1,
            ..exact
        });
    }
    for limits in tighter {
        let err = decode_graph_with(&bytes, &GraphRead::new(limits, usize::MAX))
            .expect_err("one less refuses it");
        assert!(matches!(err, DeserializeError::GraphTooLarge(_)), "{err}");
    }
    if used > 0 {
        let read = GraphRead::new(exact, used - 1);
        let err = decode_graph_with(&bytes, &read).expect_err("one unit less");
        assert!(
            matches!(err, DeserializeError::GraphWorkExceeded(_)),
            "{err}"
        );
        assert_eq!(read.used(), used);
    }
});
