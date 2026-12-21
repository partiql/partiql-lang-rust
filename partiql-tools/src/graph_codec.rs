//! The row format of a graph value, `TAG_GRAPH`.
//!
//! ```text
//! payload(TAG_GRAPH) = node_count(u32) edge_count(u32) label_count(u32)
//!                      label{label_count} node{node_count} edge{edge_count}
//! label = name_len(u32) name_utf8
//! node  = id_len(u32) id_utf8 label_ref_count(u32) label_ref(u32){N} has_payload(u8) [tagged_value]
//! edge  = node direction(u8: 0 directed, 1 undirected) from(u32) to(u32)
//! ```
//!
//! Every count is checked against its cap when writing and when reading, and every position
//! against its count. Labels and endpoints are positions, so nothing derived (index, order) is
//! read from disk: decoding builds the graph with `GraphBuilder`, which rejects duplicate ids
//! and builds the index again. Errors name positions and limits, never ids or payloads.

use crate::row_codec::{
    check_encode_depth, decode_scalar_payload, location, take_array, take_byte, take_str,
    write_value_from_view, DeserializeError, Scalar, SerializeError, MAX_CONTAINER_ELEMENTS,
    MAX_FIELDS_PER_ROW, MAX_NAME_LEN_BYTES, MAX_RECURSION_DEPTH, MAX_STRING_LEN, TAG_BAG,
    TAG_GRAPH, TAG_LIST, TAG_TUPLE,
};
use crate::session::value::{date_to_value, time_to_value, timestamp_to_value};
use partiql_value::{
    Bag, EdgeDirection, GEdgeId, GElemRef, GLabelId, GNodeId, Graph, GraphBuilder, List, Tuple,
    Value,
};
use partiql_vm::value::VmGraph;
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

thread_local! {
    /// Whether this thread has encoded a graph since [`take_graph_written`] last read it. The
    /// encoder is a set of free functions over a byte buffer, so this records what one
    /// statement wrote without threading a flag through every one of them.
    static GRAPH_WRITTEN: Cell<bool> = const { Cell::new(false) };
}

/// Whether this thread encoded a graph since the last call, and resets it.
pub(crate) fn take_graph_written() -> bool {
    GRAPH_WRITTEN.with(|w| w.replace(false))
}

const DIRECTED: u8 = 0;
const UNDIRECTED: u8 = 1;

/// The fewest bytes a node takes: an empty id, no labels, no payload.
const MIN_NODE_BYTES: u64 = 4 + 4 + 1;
/// The fewest bytes an edge takes: a node's, plus its direction and two endpoints.
const MIN_EDGE_BYTES: u64 = MIN_NODE_BYTES + 1 + 4 + 4;
/// The fewest bytes a label takes: an empty name.
const MIN_LABEL_BYTES: u64 = 4;

/// Write `graph`, the value of field `field_name` (or a top-level value), at `depth`. Its
/// payloads are one level deeper.
pub(crate) fn write_graph(
    graph: &VmGraph,
    field_name: Option<&str>,
    depth: u32,
    buf: &mut Vec<u8>,
) -> Result<(), SerializeError> {
    check_encode_depth(depth)?;
    let t = graph.topology();
    let too_large = |what: String, limit: u32| {
        SerializeError::Unsupported(format!(
            "{}: a graph with {what} cannot be stored; the limit is {limit}",
            location(field_name)
        ))
    };
    // `what` describes `n` things: `{n} nodes`, `an element id of {n} bytes`
    let count = |n: usize, what: &dyn Fn(usize) -> String, limit: u32| {
        u32::try_from(n)
            .ok()
            .filter(|&n| n <= limit)
            .ok_or_else(|| too_large(what(n), limit))
    };
    GRAPH_WRITTEN.with(|w| w.set(true));
    let nodes = count(
        t.node_count(),
        &|n| format!("{n} nodes"),
        MAX_CONTAINER_ELEMENTS,
    )?;
    let edges = count(
        t.edge_count(),
        &|n| format!("{n} edges"),
        MAX_CONTAINER_ELEMENTS,
    )?;
    let labels = count(
        t.label_count(),
        &|n| format!("{n} labels"),
        MAX_CONTAINER_ELEMENTS,
    )?;
    buf.push(TAG_GRAPH);
    for n in [nodes, edges, labels] {
        buf.extend_from_slice(&n.to_le_bytes());
    }
    for l in 0..labels {
        let name = t.label_name(GLabelId::new(l)).unwrap_or_default();
        let len = count(
            name.len(),
            &|n| format!("a label name of {n} bytes"),
            MAX_NAME_LEN_BYTES,
        )?;
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(name.as_bytes());
    }
    let elem = |i: usize| match u32::try_from(i) {
        Ok(i) if i < nodes => GElemRef::Node(GNodeId::new(i)),
        // `i` is below nodes + edges, both within u32
        _ => GElemRef::Edge(GEdgeId::new((i - nodes as usize) as u32)),
    };
    graph.visit_payloads(|i, payload| {
        let elem = elem(i);
        let id = t.id(elem).unwrap_or_default();
        let id_len = count(
            id.len(),
            &|n| format!("an element id of {n} bytes"),
            MAX_STRING_LEN,
        )?;
        buf.extend_from_slice(&id_len.to_le_bytes());
        buf.extend_from_slice(id.as_bytes());
        let elem_labels = t.labels(elem);
        let n = count(
            elem_labels.len(),
            &|n| format!("an element with {n} labels"),
            MAX_FIELDS_PER_ROW,
        )?;
        buf.extend_from_slice(&n.to_le_bytes());
        for l in elem_labels {
            // A label position is below the label count, which fits a u32
            buf.extend_from_slice(&(l.index() as u32).to_le_bytes());
        }
        match payload {
            None => buf.push(0),
            Some(view) => {
                buf.push(1);
                // A payload's errors name the graph's field
                write_value_from_view(view, field_name, depth + 1, buf)?;
            }
        }
        if let GElemRef::Edge(e) = elem {
            let ends = t.ends(e).ok_or_else(|| {
                SerializeError::Unsupported("a graph edge has no ends".to_string())
            })?;
            buf.push(match ends.direction {
                EdgeDirection::Directed => DIRECTED,
                EdgeDirection::Undirected => UNDIRECTED,
                _ => {
                    return Err(SerializeError::Unsupported(
                        "a graph edge direction cannot be stored".to_string(),
                    ))
                }
            });
            for end in [ends.from, ends.to] {
                buf.extend_from_slice(&(end.index() as u32).to_le_bytes());
            }
        }
        Ok(())
    })
}

/// The error for a stored graph that does not decode.
fn corrupt(why: String) -> DeserializeError {
    DeserializeError::CorruptGraph(why)
}

fn take_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, DeserializeError> {
    Ok(u32::from_le_bytes(take_array::<4>(bytes, cursor)?))
}

/// A count of `what`, within `limit` and with at least `min_bytes` each left to read.
fn take_count(
    bytes: &[u8],
    cursor: &mut usize,
    what: &str,
    limit: u32,
    min_bytes: u64,
) -> Result<usize, DeserializeError> {
    let n = take_u32(bytes, cursor)?;
    if n > limit {
        return Err(corrupt(format!("it has {n} {what}; the limit is {limit}")));
    }
    let left = bytes.len().saturating_sub(*cursor) as u64;
    if u64::from(n) * min_bytes > left {
        return Err(DeserializeError::Truncated);
    }
    Ok(n as usize)
}

/// Read the graph whose tag was just read, at `depth`.
pub(crate) fn read_graph(
    bytes: &[u8],
    cursor: &mut usize,
    depth: u32,
) -> Result<Arc<VmGraph>, DeserializeError> {
    if depth > MAX_RECURSION_DEPTH {
        return Err(DeserializeError::DepthExceeded(depth));
    }
    let nodes = take_u32(bytes, cursor)?;
    let edges = take_u32(bytes, cursor)?;
    for (n, what) in [(nodes, "nodes"), (edges, "edges")] {
        if n > MAX_CONTAINER_ELEMENTS {
            return Err(corrupt(format!(
                "it has {n} {what}; the limit is {MAX_CONTAINER_ELEMENTS}"
            )));
        }
    }
    let label_count = take_count(
        bytes,
        cursor,
        "labels",
        MAX_CONTAINER_ELEMENTS,
        MIN_LABEL_BYTES,
    )?;
    let left = bytes.len().saturating_sub(*cursor) as u64;
    if u64::from(nodes) * MIN_NODE_BYTES + u64::from(edges) * MIN_EDGE_BYTES > left {
        return Err(DeserializeError::Truncated);
    }
    let (nodes, edges) = (nodes as usize, edges as usize);

    let mut labels: Vec<String> = Vec::with_capacity(label_count);
    let mut seen: HashMap<&str, usize> = HashMap::with_capacity(label_count);
    for i in 0..label_count {
        let len = take_u32(bytes, cursor)?;
        if len > MAX_NAME_LEN_BYTES {
            return Err(DeserializeError::NameTooLong(len));
        }
        let name = take_str(bytes, cursor, len)?;
        if let Some(first) = seen.insert(name, i) {
            return Err(corrupt(format!(
                "labels {first} and {i} have the same name"
            )));
        }
        labels.push(name.to_string());
    }
    drop(seen);

    let mut ids: HashMap<&str, (bool, usize)> = HashMap::with_capacity(nodes + edges);
    let mut builder = GraphBuilder::new();
    let name = |(is_edge, i): (bool, usize)| match is_edge {
        true => format!("edge {i}"),
        false => format!("node {i}"),
    };
    let mut node_ids: Vec<&str> = Vec::with_capacity(nodes);
    for i in 0..nodes + edges {
        let at = if i < nodes {
            (false, i)
        } else {
            (true, i - nodes)
        };
        let id_len = take_u32(bytes, cursor)?;
        if id_len > MAX_STRING_LEN {
            return Err(DeserializeError::StringTooLong(id_len));
        }
        let id = take_str(bytes, cursor, id_len)?;
        if let Some(first) = ids.insert(id, at) {
            return Err(corrupt(format!(
                "{} and {} have the same id",
                name(first),
                name(at)
            )));
        }
        let n = take_count(
            bytes,
            cursor,
            "labels on one element",
            MAX_FIELDS_PER_ROW,
            4,
        )?;
        let mut elem_labels = Vec::with_capacity(n);
        for _ in 0..n {
            let l = take_u32(bytes, cursor)? as usize;
            let label = labels.get(l).ok_or_else(|| {
                corrupt(format!(
                    "{} names label position {l}, but the graph has {label_count} labels",
                    name(at)
                ))
            })?;
            elem_labels.push(label.as_str());
        }
        let payload = match take_byte(bytes, cursor)? {
            0 => None,
            1 => Some(read_payload(bytes, cursor, depth + 1)?),
            b => return Err(corrupt(format!("{} has payload flag 0x{b:02x}", name(at)))),
        };
        if !at.0 {
            node_ids.push(id);
            builder = builder.node(id, elem_labels, payload);
            continue;
        }
        let direction = match take_byte(bytes, cursor)? {
            DIRECTED => EdgeDirection::Directed,
            UNDIRECTED => EdgeDirection::Undirected,
            b => return Err(corrupt(format!("{} has direction 0x{b:02x}", name(at)))),
        };
        let mut end = || -> Result<&str, DeserializeError> {
            let p = take_u32(bytes, cursor)?;
            node_ids.get(p as usize).copied().ok_or_else(|| {
                corrupt(format!(
                    "{} names node position {p}, but the graph has {nodes} nodes",
                    name(at)
                ))
            })
        };
        let (from, to) = (end()?, end()?);
        builder = builder.edge(id, from, to, elem_labels, payload, direction);
    }
    // The checks above find what `build` would name by id
    let graph = builder
        .build()
        .map_err(|_| corrupt("its elements do not make a graph".into()))?;
    VmGraph::try_from_simple(&graph).map_err(|e| corrupt(e.to_string()))
}

/// A graph payload, as `partiql_value` has it.
fn read_payload(bytes: &[u8], cursor: &mut usize, depth: u32) -> Result<Value, DeserializeError> {
    if depth > MAX_RECURSION_DEPTH {
        return Err(DeserializeError::DepthExceeded(depth));
    }
    let tag = take_byte(bytes, cursor)?;
    Ok(match tag {
        TAG_TUPLE => {
            let n = take_count(bytes, cursor, "fields", MAX_FIELDS_PER_ROW, 5)?;
            let mut tuple = Tuple::new();
            for _ in 0..n {
                let len = take_u32(bytes, cursor)?;
                if len > MAX_NAME_LEN_BYTES {
                    return Err(DeserializeError::NameTooLong(len));
                }
                let name = take_str(bytes, cursor, len)?.to_string();
                let value = read_payload(bytes, cursor, depth + 1)?;
                tuple.insert(&name, value);
            }
            Value::from(tuple)
        }
        TAG_LIST | TAG_BAG => {
            let n = take_count(bytes, cursor, "elements", MAX_CONTAINER_ELEMENTS, 1)?;
            let mut items = Vec::with_capacity(n);
            for _ in 0..n {
                items.push(read_payload(bytes, cursor, depth + 1)?);
            }
            match tag {
                TAG_LIST => Value::from(List::from(items)),
                _ => Value::from(Bag::from(items)),
            }
        }
        TAG_GRAPH => {
            let graph = read_graph(bytes, cursor, depth)?;
            let graph = graph.to_simple().map_err(|e| corrupt(e.to_string()))?;
            Value::from(Graph::Simple(Rc::new(graph)))
        }
        _ => {
            // Safety: the scalar's text and bytes are copied out below, before `bytes` can go.
            let scalar = unsafe { decode_scalar_payload(tag, bytes, cursor)? };
            let out_of_range = || corrupt("a payload has a datetime out of range".into());
            match scalar {
                Scalar::Null => Value::Null,
                Scalar::Missing => Value::Missing,
                Scalar::Bool(b) => Value::from(b),
                Scalar::I64(n) => Value::from(n),
                Scalar::F64(f) => Value::from(f),
                Scalar::Decimal(d) => Value::from(d),
                Scalar::Str(s) => Value::from(s.to_string()),
                Scalar::Bytes(b) => Value::Blob(Box::new(b.to_vec())),
                Scalar::Date(d) => Value::from(date_to_value(d).ok_or_else(out_of_range)?),
                Scalar::Time(t) => Value::from(time_to_value(t)),
                Scalar::Timestamp(t) => {
                    Value::from(timestamp_to_value(t).ok_or_else(out_of_range)?)
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_value::{bag, list, tuple, DateTime, SimpleGraph};

    fn vm(g: &SimpleGraph) -> Arc<VmGraph> {
        VmGraph::try_from_simple(g).expect("a VM graph")
    }

    fn encode(g: &VmGraph) -> Vec<u8> {
        let mut buf = vec![];
        write_graph(g, Some("g"), 0, &mut buf).expect("encodes");
        buf
    }

    fn decode(buf: &[u8]) -> Result<Arc<VmGraph>, DeserializeError> {
        assert_eq!(buf.first(), Some(&TAG_GRAPH));
        let mut cursor = 1;
        let g = read_graph(buf, &mut cursor, 0)?;
        assert_eq!(cursor, buf.len(), "the whole graph is read");
        Ok(g)
    }

    /// A graph with every kind of payload, labels shared between elements, both edge kinds and
    /// a self-loop.
    fn sample() -> SimpleGraph {
        let inner = GraphBuilder::new()
            .node("x", ["In"], Some(Value::from(1)))
            .build()
            .unwrap();
        GraphBuilder::new()
            .node(
                "a",
                ["P", "Q"],
                Some(Value::from(tuple![("w", bag![1, 2.5])])),
            )
            .node("b", ["P"], Some(Value::Null))
            .node("c", [] as [&str; 0], Some(Value::Missing))
            .node("d", [] as [&str; 0], None)
            .node(
                "e e",
                [] as [&str; 0],
                Some(Value::from(list![
                    Value::from("s"),
                    Value::Blob(Box::new(vec![0, 1])),
                    Value::from(DateTime::from_ymd(2026, 12.try_into().unwrap(), 20)),
                    Value::from(DateTime::from_hms_nano_tz(
                        1,
                        2,
                        3,
                        4_000,
                        Some(1),
                        Some(30)
                    )),
                    Value::from(Graph::from(inner)),
                ])),
            )
            .edge(
                "k",
                "a",
                "b",
                ["K"],
                Some(Value::from(true)),
                EdgeDirection::Directed,
            )
            .edge("u", "c", "a", ["K", "Q"], None, EdgeDirection::Undirected)
            .edge(
                "s",
                "d",
                "d",
                [] as [&str; 0],
                None,
                EdgeDirection::Directed,
            )
            .build()
            .unwrap()
    }

    #[test]
    fn graphs_round_trip() {
        for g in [GraphBuilder::new().build().unwrap(), sample()] {
            let g = vm(&g);
            let back = decode(&encode(&g)).expect("decodes");
            assert_eq!(back, g);
        }
    }

    /// Writing past a cap names the field, the count and the limit, never an id.
    #[test]
    fn graphs_past_a_cap_are_not_stored() {
        let many = (0..=MAX_CONTAINER_ELEMENTS)
            .fold(GraphBuilder::new(), |b, i| {
                b.node(format!("n{i}"), [] as [&str; 0], None)
            })
            .build()
            .unwrap();
        let labels: Vec<String> = (0..=MAX_FIELDS_PER_ROW).map(|i| format!("L{i}")).collect();
        let labeled = GraphBuilder::new().node("a", labels, None).build().unwrap();
        let long_id = GraphBuilder::new()
            .node(
                "x".repeat(MAX_STRING_LEN as usize + 1),
                [] as [&str; 0],
                None,
            )
            .build()
            .unwrap();
        for (g, message) in [
            (
                many,
                "field 'g': a graph with 65537 nodes cannot be stored; the limit is 65536",
            ),
            (
                labeled,
                "field 'g': a graph with an element with 1025 labels cannot be stored; the limit is 1024",
            ),
            (
                long_id,
                "field 'g': a graph with an element id of 1048577 bytes cannot be stored; the limit is 1048576",
            ),
        ] {
            let mut buf = vec![];
            let err = write_graph(&vm(&g), Some("g"), 0, &mut buf).expect_err(message);
            assert!(err.to_string().contains(message), "{err}");
        }
    }

    /// The decoder checks every count, position and flag, and names positions.
    #[test]
    fn corrupt_graphs_are_errors() {
        let two = GraphBuilder::new()
            .node("a", ["L"], None)
            .node("b", [] as [&str; 0], None)
            .edge(
                "e",
                "a",
                "b",
                [] as [&str; 0],
                None,
                EdgeDirection::Directed,
            )
            .build()
            .unwrap();
        let bytes = encode(&vm(&two));
        // TAG, 3 counts, the label "L", node a: id, 1 label at position 0, no payload
        let label_table = 1 + 12 + 4 + 1;
        let node_a = label_table + 4 + 1 + 4 + 4;
        let node_b = node_a + 1 + 4 + 1 + 4;
        let edge_e = node_b + 1;
        let edge_from = edge_e + 4 + 1 + 4 + 1 + 1;
        let patch = |at: usize, with: &[u8]| {
            let mut b = bytes.clone();
            b[at..at + with.len()].copy_from_slice(with);
            b
        };
        for (bad, message) in [
            (
                patch(node_a - 4, &7u32.to_le_bytes()),
                "node 0 names label position 7, but the graph has 1 labels",
            ),
            (
                patch(edge_from, &9u32.to_le_bytes()),
                "edge 0 names node position 9, but the graph has 2 nodes",
            ),
            (patch(node_a, &[2]), "node 0 has payload flag 0x02"),
            (
                patch(edge_e + 4 + 1 + 4 + 1, &[5]),
                "edge 0 has direction 0x05",
            ),
            // Node b's id byte, after a's flag and b's id length
            (
                patch(node_a + 1 + 4, b"a"),
                "node 0 and node 1 have the same id",
            ),
            (
                patch(1, &70_000u32.to_le_bytes()),
                "it has 70000 nodes; the limit is 65536",
            ),
        ] {
            let err = decode(&bad).expect_err(message);
            assert_eq!(
                err.to_string(),
                format!("stored graph is corrupt: {message}")
            );
        }
        // A count that the bytes left cannot hold fails before any allocation
        let err = decode(&patch(1, &60_000u32.to_le_bytes())).expect_err("too few bytes");
        assert!(matches!(err, DeserializeError::Truncated), "{err}");
    }

    /// Every truncation and every one-byte flip of a small graph decodes to an error or a
    /// graph, never a panic.
    #[test]
    fn damaged_bytes_never_panic() {
        let bytes = encode(&vm(&sample()));
        for len in 1..bytes.len() {
            let mut cursor = 1;
            assert!(
                read_graph(&bytes[..len], &mut cursor, 0).is_err(),
                "length {len}"
            );
        }
        for at in 1..bytes.len() {
            for flip in [0x01, 0x80, 0xff] {
                let mut b = bytes.clone();
                b[at] ^= flip;
                let mut cursor = 1;
                let _ = read_graph(&b, &mut cursor, 0);
            }
        }
    }
}
