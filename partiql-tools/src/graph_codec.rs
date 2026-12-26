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
//! Label counts and the fixed caps (labels per element, id and name lengths) are checked when
//! writing and when reading, and every position against its count. The node, edge and byte caps
//! are the writer's settings ([`GraphLimits`]). A reader takes any node and edge count the bytes
//! can hold, so a file never depends on the reader's caps, and reserves room for no more
//! elements than the budget can still admit. Labels and endpoints are positions, so nothing
//! derived (index, order) is read from disk: decoding builds the graph with `GraphBuilder`,
//! which rejects duplicate ids and builds the index again. Errors name positions and limits,
//! never ids or payloads.
//!
//! Reading charges one unit per node, edge and payload value, before it reads each one, against
//! the statement's budget, and a statement charges each stored graph once ([`GraphRead`]). Every
//! unit reads at least one byte, so a graph's units are fewer than its bytes. The writer counts
//! the same units and refuses a graph that needs more than its budget, so a graph it stores
//! reads back with the same settings when a statement reads it alone.

use crate::graph_cache::{CachedGraph, GraphKey, GraphPlace};
use crate::row_codec::{
    check_encode_depth, decode_scalar_payload, location, needs_schema, take_array, take_byte,
    take_str, write_value_from_view, Claim, DeserializeError, GraphRead, GraphWrite, RowOrigin,
    Scalar, SerializeError, MAX_CONTAINER_ELEMENTS, MAX_FIELDS_PER_ROW, MAX_NAME_LEN_BYTES,
    MAX_RECURSION_DEPTH, MAX_STRING_LEN, TAG_BAG, TAG_GRAPH, TAG_LIST, TAG_TUPLE,
    V2_MAX_GRAPH_ELEMENTS,
};
use crate::session::value::{date_to_value, time_to_value, timestamp_to_value};
use partiql_graph::GraphWork;
use partiql_value::{
    Bag, EdgeDirection, GEdgeId, GElemRef, GLabelId, GNodeId, Graph, GraphBuilder, GraphTopology,
    List, SimpleGraph, Tuple, Value,
};
use partiql_vm::value::{PayloadValue, VmGraph};
use partiql_vm::EngineError;
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

/// The schema version that first has graph columns.
pub(crate) const GRAPHS_SCHEMA_VERSION: u32 = 2;
/// The schema version that first has graphs past [`V2_MAX_GRAPH_ELEMENTS`] nodes or edges.
pub(crate) const LARGE_GRAPHS_SCHEMA_VERSION: u32 = 3;

thread_local! {
    /// The decode units this thread has encoded: one per value through `write_value_from_view`
    /// and one per graph element. Its change while a graph is written is what decoding that
    /// graph charges. A counter, not an argument, for the same reason as `row_codec`'s `SCHEMA`.
    static UNITS_WRITTEN: Cell<usize> = const { Cell::new(0) };
}

/// Counts `n` decode units encoded.
fn units_written(n: usize) {
    UNITS_WRITTEN.with(|v| v.set(v.get().wrapping_add(n)));
}

/// Counts one value encoded; `write_value_from_view` calls it for every value.
pub(crate) fn value_written() {
    units_written(1);
}

fn units_so_far() -> usize {
    UNITS_WRITTEN.with(|v| v.get())
}

const DIRECTED: u8 = 0;
const UNDIRECTED: u8 = 1;

/// The bytes of a graph's header: its node, edge and label counts.
pub(crate) const GRAPH_HEADER_BYTES: usize = 12;

/// The fewest bytes a node takes: an empty id, no labels, no payload.
const MIN_NODE_BYTES: u64 = 4 + 4 + 1;
/// The fewest bytes an edge takes: a node's, plus its direction and two endpoints.
const MIN_EDGE_BYTES: u64 = MIN_NODE_BYTES + 1 + 4 + 4;
/// The fewest bytes a label takes: an empty name.
const MIN_LABEL_BYTES: u64 = 4;

/// Write `graph`, the value of field `field_name` (or a top-level value), at `depth`, within
/// `graphs`' caps and budget. Its payloads are one level deeper.
pub(crate) fn write_graph(
    graph: &VmGraph,
    field_name: Option<&str>,
    depth: u32,
    graphs: &GraphWrite,
    buf: &mut Vec<u8>,
) -> Result<(), SerializeError> {
    check_encode_depth(depth)?;
    let limits = &graphs.limits;
    let units_before = units_so_far();
    let t = graph.topology();
    let refuse =
        |why: &str| SerializeError::Unsupported(format!("{}: {why}", location(field_name)));
    // `setting` is the option that raises `limit`, if one does
    let too_large = |what: String, limit: u32, setting: Option<&str>| {
        let raise = setting.map_or(String::new(), |s| format!(" ({s})"));
        refuse(&format!(
            "{what} cannot be stored; the limit is {limit}{raise}"
        ))
    };
    // `what` describes `n` things: `a graph with {n} nodes`, `a graph element id of {n} bytes`
    let count = |n: usize, what: &dyn Fn(usize) -> String, limit: u32, setting: Option<&str>| {
        u32::try_from(n)
            .ok()
            .filter(|&n| n <= limit)
            .ok_or_else(|| too_large(what(n), limit, setting))
    };
    needs_schema(GRAPHS_SCHEMA_VERSION);
    let nodes = count(
        t.node_count(),
        &|n| format!("a graph with {n} nodes"),
        limits.nodes,
        Some("--max-graph-nodes"),
    )?;
    let edges = count(
        t.edge_count(),
        &|n| format!("a graph with {n} edges"),
        limits.edges,
        Some("--max-graph-edges"),
    )?;
    let labels = count(
        t.label_count(),
        &|n| format!("a graph with {n} labels"),
        MAX_CONTAINER_ELEMENTS,
        None,
    )?;
    units_written(nodes as usize + edges as usize);
    if nodes > V2_MAX_GRAPH_ELEMENTS || edges > V2_MAX_GRAPH_ELEMENTS {
        needs_schema(LARGE_GRAPHS_SCHEMA_VERSION);
    }
    // Checked after the label table and after each element, so a graph past the limit stops
    // within one element of it
    let start = buf.len();
    let fits = |buf: &Vec<u8>| match buf.len() - start <= limits.bytes as usize {
        true => Ok(()),
        false => Err(refuse(&format!(
            "a graph of more than {} bytes cannot be stored (--max-graph-bytes)",
            limits.bytes
        ))),
    };
    buf.push(TAG_GRAPH);
    for n in [nodes, edges, labels] {
        buf.extend_from_slice(&n.to_le_bytes());
    }
    for l in 0..labels {
        let name = t
            .label_name(GLabelId::new(l))
            // Defensive: every label of a built topology has a name
            .ok_or_else(|| refuse("a graph label has no name"))?;
        let len = count(
            name.len(),
            &|n| format!("a graph label name of {n} bytes"),
            MAX_NAME_LEN_BYTES,
            None,
        )?;
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(name.as_bytes());
    }
    fits(buf)?;
    let elem = |i: usize| match u32::try_from(i) {
        Ok(i) if i < nodes => GElemRef::Node(GNodeId::new(i)),
        // `i` is below nodes + edges, both within u32
        _ => GElemRef::Edge(GEdgeId::new((i - nodes as usize) as u32)),
    };
    let mut visited = 0usize;
    graph.visit_payloads(|i, payload| {
        visited += 1;
        let elem = elem(i);
        // Defensive: every element of a built topology has an id
        let id = t
            .id(elem)
            .ok_or_else(|| refuse("a graph element has no id"))?;
        let id_len = count(
            id.len(),
            &|n| format!("a graph element id of {n} bytes"),
            MAX_STRING_LEN,
            None,
        )?;
        buf.extend_from_slice(&id_len.to_le_bytes());
        buf.extend_from_slice(id.as_bytes());
        let elem_labels = t.labels(elem);
        let n = count(
            elem_labels.len(),
            &|n| format!("a graph element with {n} labels"),
            MAX_FIELDS_PER_ROW,
            None,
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
                write_value_from_view(view, field_name, depth + 1, graphs, buf)?;
            }
        }
        if let GElemRef::Edge(e) = elem {
            let ends = t
                .ends(e)
                .ok_or_else(|| refuse("a graph edge has no ends"))?;
            buf.push(match ends.direction {
                EdgeDirection::Directed => DIRECTED,
                EdgeDirection::Undirected => UNDIRECTED,
            });
            for end in [ends.from, ends.to] {
                buf.extend_from_slice(&(end.index() as u32).to_le_bytes());
            }
        }
        fits(buf)
    })?;
    // Defensive: a VM graph has one payload per element. The counts were written first, so a
    // reader expects exactly that many elements.
    if visited != nodes as usize + edges as usize {
        return Err(refuse("a graph's payloads do not match its elements"));
    }
    // What decoding it charges: one unit per element and per payload value, nested graphs'
    // included. A nested graph checks its own, which is never more than its outer graph's.
    let units = units_so_far().wrapping_sub(units_before);
    if units > graphs.budget {
        return Err(refuse(&format!(
            "reading this graph back takes {units} units of graph work, more than the {} \
             of --max-graph-bindings; raise it to store the graph",
            graphs.budget
        )));
    }
    Ok(())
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

/// Spends one unit of the statement's graph work, before reading what it pays for.
fn charge(work: &GraphWork) -> Result<(), DeserializeError> {
    match work.charge(1) {
        true => Ok(()),
        false => Err(DeserializeError::GraphWorkExceeded(work.limit())),
    }
}

/// Read the graph whose tag was just read, at `depth`, as a VM graph, charging its decode to the
/// statement's budget (see [`GraphRead`]). With `origin`, the row's place, a graph the statement
/// has charged is not charged again and is decoded within the units it charged, and with the
/// table's write count the decoded graph is found in and kept in the cache.
pub(crate) fn read_graph(
    bytes: &[u8],
    cursor: &mut usize,
    depth: u32,
    graphs: &GraphRead,
    origin: Option<RowOrigin<'_>>,
) -> Result<Arc<VmGraph>, DeserializeError> {
    let start = *cursor;
    let place = origin.map(|o| o.place(start));
    // What the statement charged for this place before; claiming it here makes the check and
    // the claim one step. A graph with no place is a first read every time.
    let claim = place.as_ref().map_or(Claim::New, |p| graphs.claim(p));
    let read = read_claimed(bytes, cursor, depth, graphs, origin, place.clone(), claim);
    if let (Some(place), Claim::New) = (&place, claim) {
        graphs.settle(place, read.as_ref().ok().map(|(_, units)| *units));
    }
    read.map(|(graph, _)| graph)
}

/// [`read_graph`] once the place is claimed: the graph and the units its first read charged.
fn read_claimed(
    bytes: &[u8],
    cursor: &mut usize,
    depth: u32,
    graphs: &GraphRead,
    origin: Option<RowOrigin<'_>>,
    place: Option<GraphPlace>,
    claim: Claim,
) -> Result<(Arc<VmGraph>, usize), DeserializeError> {
    let start = *cursor;
    let key = place
        .zip(origin)
        .map(|(place, origin)| GraphKey::new(place, origin.writes));
    if let (Some(key), Some(cache)) = (&key, graphs.cache()) {
        let stored = bytes.get(start..).unwrap_or_default();
        // A hit that does not fit is a miss, counted as one, so the decode stops where it would
        // without the cache
        if let Some(hit) = cache.get(key, stored, |units| graphs.admit_hit(claim, units)) {
            *cursor = start + hit.stored_bytes;
            return Ok((hit.graph, hit.units));
        }
    }
    let work = graphs.work(claim);
    let graph = read_vm_graph(bytes, cursor, depth, &work);
    if claim == Claim::New {
        graphs.spent(&work);
    }
    let graph = graph.map_err(|e| match (e, claim) {
        // Past what an earlier read of the same place charged: the bytes changed, which no
        // budget can fix
        (DeserializeError::GraphWorkExceeded(_), Claim::Charged(_)) => {
            DeserializeError::StoredGraphChanged
        }
        // The statement's budget, not what was left of it
        (DeserializeError::GraphWorkExceeded(_), _) => {
            DeserializeError::GraphWorkExceeded(graphs.budget())
        }
        (e, _) => e,
    })?;
    if let (Some(key), Some(cache)) = (key, graphs.cache()) {
        let cached = CachedGraph {
            graph: Arc::clone(&graph),
            units: work.used(),
            stored_bytes: *cursor - start,
        };
        cache.insert(key, &bytes[start..*cursor], cached);
    }
    Ok((graph, work.used()))
}

/// How many ids and node ids to reserve room for: no more elements than the budget can still
/// admit. A graph with more fails on its first unit past the budget, so a header cannot make a
/// low budget allocate much. Both grow as elements are read.
fn reservation(nodes: usize, edges: usize, work: &GraphWork) -> (usize, usize) {
    let admit = work.limit().saturating_sub(work.used());
    let ids = nodes.saturating_add(edges).min(admit);
    (ids, ids.min(nodes))
}

#[cfg(test)]
thread_local! {
    /// The capacity the last decode on this thread reserved for its id map and node ids, so a
    /// test can check what a header made it allocate.
    static RESERVED: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

/// Read the graph whose tag was just read, at `depth`. Each payload becomes a VM value as soon as
/// it is read, so there is never a second graph. A graph in a payload is a `partiql_value` graph
/// until its payload is read.
fn read_vm_graph(
    bytes: &[u8],
    cursor: &mut usize,
    depth: u32,
    work: &GraphWork,
) -> Result<Arc<VmGraph>, DeserializeError> {
    // The first payload that the VM cannot hold. An error in the bytes comes before it, wherever
    // that is. No row has such a payload today: a row's own types are the VM's.
    let mut refused = None;
    let (topology, payloads) = read_elements(bytes, cursor, depth, work, |value, at| {
        PayloadValue::try_from(value).unwrap_or_else(|why| {
            let why = || EngineError::TypeError(format!("{}'s payload {why}", element_name(at)));
            refused.get_or_insert_with(why);
            PayloadValue::MISSING
        })
    })?;
    match refused {
        Some(why) => Err(corrupt(why.to_string())),
        None => VmGraph::try_from_payloads(topology, payloads.into_vec())
            .map_err(|e| corrupt(e.to_string())),
    }
}

/// As [`read_vm_graph`], for a graph in a payload.
fn read_simple_graph(
    bytes: &[u8],
    cursor: &mut usize,
    depth: u32,
    work: &GraphWork,
) -> Result<SimpleGraph, DeserializeError> {
    let (topology, payloads) = read_elements(bytes, cursor, depth, work, |value, _| value)?;
    SimpleGraph::try_from_parts(topology, payloads).map_err(|e| corrupt(e.to_string()))
}

/// What errors call an element: whether it is an edge, and its position.
fn element_name((is_edge, i): (bool, usize)) -> String {
    match is_edge {
        true => format!("edge {i}"),
        false => format!("node {i}"),
    }
}

/// The topology and the payloads of the graph whose tag was just read, at `depth`. `payload`
/// makes each payload of its value and its element, as [`element_name`] takes it.
#[allow(clippy::type_complexity)]
fn read_elements<P>(
    bytes: &[u8],
    cursor: &mut usize,
    depth: u32,
    work: &GraphWork,
    mut payload: impl FnMut(Value, (bool, usize)) -> P,
) -> Result<(Arc<GraphTopology>, Box<[Option<P>]>), DeserializeError> {
    if depth > MAX_RECURSION_DEPTH {
        return Err(DeserializeError::DepthExceeded(depth));
    }
    let start = *cursor;
    let nodes = take_u32(bytes, cursor)?;
    let edges = take_u32(bytes, cursor)?;
    let label_count = take_count(
        bytes,
        cursor,
        "labels",
        MAX_CONTAINER_ELEMENTS,
        MIN_LABEL_BYTES,
    )?;
    // The fewest bytes these counts take, which the bytes left must hold before anything is
    // allocated for them
    let least = (*cursor - start) as u64
        + label_count as u64 * MIN_LABEL_BYTES
        + u64::from(nodes) * MIN_NODE_BYTES
        + u64::from(edges) * MIN_EDGE_BYTES;
    if least > bytes.len().saturating_sub(start) as u64 {
        return Err(DeserializeError::Truncated);
    }
    // Both fit in `usize`: each takes at least one byte of `bytes`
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

    let (reserve_ids, reserve_nodes) = reservation(nodes, edges, work);
    let mut ids: HashMap<&str, (bool, usize)> = HashMap::with_capacity(reserve_ids);
    let mut builder = GraphBuilder::with_payload_type();
    let mut node_ids: Vec<&str> = Vec::with_capacity(reserve_nodes);
    #[cfg(test)]
    RESERVED.with(|r| r.set((ids.capacity(), node_ids.capacity())));
    for i in 0..nodes + edges {
        let at = if i < nodes {
            (false, i)
        } else {
            (true, i - nodes)
        };
        charge(work)?;
        let id_len = take_u32(bytes, cursor)?;
        if id_len > MAX_STRING_LEN {
            return Err(DeserializeError::StringTooLong(id_len));
        }
        let id = take_str(bytes, cursor, id_len)?;
        if let Some(first) = ids.insert(id, at) {
            return Err(corrupt(format!(
                "{} and {} have the same id",
                element_name(first),
                element_name(at)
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
                    "{} names label position {l}; the label count is {label_count}",
                    element_name(at)
                ))
            })?;
            elem_labels.push(label.as_str());
        }
        let payload = match take_byte(bytes, cursor)? {
            0 => None,
            1 => Some(payload(read_payload(bytes, cursor, depth + 1, work)?, at)),
            b => {
                return Err(corrupt(format!(
                    "{} has payload flag 0x{b:02x}",
                    element_name(at)
                )))
            }
        };
        if !at.0 {
            node_ids.push(id);
            builder = builder.node(id, elem_labels, payload);
            continue;
        }
        let direction = match take_byte(bytes, cursor)? {
            DIRECTED => EdgeDirection::Directed,
            UNDIRECTED => EdgeDirection::Undirected,
            b => {
                return Err(corrupt(format!(
                    "{} has direction 0x{b:02x}",
                    element_name(at)
                )))
            }
        };
        let mut end = || -> Result<&str, DeserializeError> {
            let p = take_u32(bytes, cursor)?;
            node_ids.get(p as usize).copied().ok_or_else(|| {
                corrupt(format!(
                    "{} names node position {p}; the node count is {nodes}",
                    element_name(at)
                ))
            })
        };
        let (from, to) = (end()?, end()?);
        builder = builder.edge(id, from, to, elem_labels, payload, direction);
    }
    // The checks above find what `build` would name by id
    builder
        .build_parts()
        .map_err(|_| corrupt("its elements do not make a graph".into()))
}

/// A graph payload, as `partiql_value` has it. Each value in it, containers included, charges
/// one unit.
fn read_payload(
    bytes: &[u8],
    cursor: &mut usize,
    depth: u32,
    work: &GraphWork,
) -> Result<Value, DeserializeError> {
    if depth > MAX_RECURSION_DEPTH {
        return Err(DeserializeError::DepthExceeded(depth));
    }
    charge(work)?;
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
                let value = read_payload(bytes, cursor, depth + 1, work)?;
                tuple.insert(&name, value);
            }
            Value::from(tuple)
        }
        TAG_LIST | TAG_BAG => {
            let n = take_count(bytes, cursor, "elements", MAX_CONTAINER_ELEMENTS, 1)?;
            let mut items = Vec::with_capacity(n);
            for _ in 0..n {
                items.push(read_payload(bytes, cursor, depth + 1, work)?);
            }
            match tag {
                TAG_LIST => Value::from(List::from(items)),
                _ => Value::from(Bag::from(items)),
            }
        }
        TAG_GRAPH => Value::from(Graph::Simple(Rc::new(read_simple_graph(
            bytes, cursor, depth, work,
        )?))),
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
                Scalar::Json(item) => Value::from(item),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph_cache::GraphCache;
    use crate::row_codec::{take_schema, GraphLimits, DEFAULT_STORED_GRAPH_BINDINGS};
    use partiql_value::{bag, list, tuple, DateTime};

    fn vm(g: &SimpleGraph) -> Arc<VmGraph> {
        VmGraph::try_from_simple(g).expect("a VM graph")
    }

    /// No cap but the format's, and no budget.
    const UNLIMITED: GraphWrite = GraphWrite {
        limits: GraphLimits {
            nodes: u32::MAX,
            edges: u32::MAX,
            bytes: u32::MAX,
        },
        budget: usize::MAX,
    };

    fn write(g: &VmGraph, graphs: &GraphWrite) -> Result<Vec<u8>, SerializeError> {
        let mut buf = vec![];
        write_graph(g, Some("g"), 0, graphs, &mut buf)?;
        Ok(buf)
    }

    /// Caps of `nodes`, `edges` and `bytes`, and no budget.
    fn caps(nodes: u32, edges: u32, bytes: u32) -> GraphWrite {
        GraphWrite {
            limits: GraphLimits {
                nodes,
                edges,
                bytes,
            },
            budget: usize::MAX,
        }
    }

    fn encode(g: &VmGraph) -> Vec<u8> {
        write(g, &GraphWrite::default()).expect("encodes")
    }

    fn read(buf: &[u8], graphs: &GraphRead) -> Result<Arc<VmGraph>, DeserializeError> {
        assert_eq!(buf.first(), Some(&TAG_GRAPH));
        let mut cursor = 1;
        let g = read_graph(buf, &mut cursor, 0, graphs, None)?;
        assert_eq!(cursor, buf.len(), "the whole graph is read");
        Ok(g)
    }

    fn decode(buf: &[u8]) -> Result<Arc<VmGraph>, DeserializeError> {
        read(buf, &GraphRead::default())
    }

    /// `n` nodes and `n` edges, each with a payload, the edges in a ring.
    fn ring(n: u32) -> SimpleGraph {
        let b = (0..n).fold(GraphBuilder::new(), |b, i| {
            b.node(
                format!("n{i}"),
                ["N"],
                Some(Value::from(tuple![("i", i as i64)])),
            )
        });
        (0..n)
            .fold(b, |b, i| {
                b.edge(
                    format!("e{i}"),
                    format!("n{i}"),
                    format!("n{}", (i + 1) % n),
                    ["E"],
                    Some(Value::from(i as i64)),
                    EdgeDirection::Directed,
                )
            })
            .build()
            .unwrap()
    }

    /// What decoding `sample()` charges: 5 nodes, 3 edges, and payload values: a's tuple, bag and
    /// 2 numbers (4), b's NULL (1), c's MISSING (1), the list of "e e" with 4 scalars and a graph
    /// (6) whose one node has a payload (2), and k's boolean (1).
    const SAMPLE_UNITS: usize = 5 + 3 + 4 + 1 + 1 + 6 + 2 + 1;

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

    /// A graph past 65,536 nodes and edges round-trips, and needs schema version 3; a smaller
    /// one needs 2.
    #[test]
    fn graphs_past_65536_elements_round_trip() {
        take_schema();
        let small = vm(&ring(V2_MAX_GRAPH_ELEMENTS));
        assert_eq!(*decode(&encode(&small)).expect("decodes"), *small);
        assert_eq!(take_schema(), GRAPHS_SCHEMA_VERSION);
        let large = vm(&ring(V2_MAX_GRAPH_ELEMENTS + 1));
        assert_eq!(*decode(&encode(&large)).expect("decodes"), *large);
        assert_eq!(take_schema(), LARGE_GRAPHS_SCHEMA_VERSION);
        assert_eq!(take_schema(), 0, "taking resets it");
    }

    /// The node, edge and byte caps hold on write at their boundaries, and the error names the
    /// setting that raises them.
    #[test]
    fn write_caps_hold_at_their_boundaries() {
        let g = vm(&ring(3));
        let bytes = encode(&g).len() as u32;
        assert_eq!(
            write(&g, &caps(3, 3, bytes)).expect("fits").len() as u32,
            bytes
        );
        for (graphs, message) in [
            (
                caps(2, 3, bytes),
                "field 'g': a graph with 3 nodes cannot be stored; the limit is 2 \
                 (--max-graph-nodes)"
                    .to_string(),
            ),
            (
                caps(3, 2, bytes),
                "field 'g': a graph with 3 edges cannot be stored; the limit is 2 \
                 (--max-graph-edges)"
                    .to_string(),
            ),
            (
                caps(3, 3, bytes - 1),
                format!(
                    "field 'g': a graph of more than {} bytes cannot be stored \
                     (--max-graph-bytes)",
                    bytes - 1
                ),
            ),
        ] {
            let err = write(&g, &graphs).expect_err(&message);
            assert_eq!(err.to_string(), format!("unsupported: {message}"));
        }
        // A nested graph has the same caps, and counts toward its outer graph's bytes
        let outer = GraphBuilder::new()
            .node(
                "a",
                [] as [&str; 0],
                Some(Value::from(Graph::from(ring(3)))),
            )
            .build()
            .unwrap();
        let outer = vm(&outer);
        let err = write(&outer, &caps(2, u32::MAX, u32::MAX)).expect_err("inner");
        assert!(err.to_string().contains("a graph with 3 nodes"), "{err}");
        let outer_bytes = encode(&outer).len() as u32;
        assert!(outer_bytes > bytes);
        let err = write(&outer, &caps(u32::MAX, u32::MAX, outer_bytes - 1)).expect_err("bytes");
        assert!(err.to_string().contains("--max-graph-bytes"), "{err}");
    }

    /// The writer counts what decoding will charge, and refuses a graph that needs more than its
    /// budget, so a graph it stores reads back with the same budget.
    #[test]
    fn writes_refuse_graphs_past_the_budget() {
        let g = vm(&sample());
        let fits = GraphWrite {
            budget: SAMPLE_UNITS,
            ..UNLIMITED
        };
        let buf = write(&g, &fits).expect("exactly enough");
        let graphs = GraphRead::new(SAMPLE_UNITS);
        read(&buf, &graphs).expect("reads back with the same budget");
        assert_eq!(graphs.used(), SAMPLE_UNITS);
        let over = GraphWrite {
            budget: SAMPLE_UNITS - 1,
            ..UNLIMITED
        };
        let err = write(&g, &over).expect_err("one unit short");
        assert_eq!(
            err.to_string(),
            "unsupported: field 'g': reading this graph back takes 23 units of graph work, more \
             than the 22 of --max-graph-bindings; raise it to store the graph"
        );
    }

    /// A reader takes any graph the format holds, whatever caps wrote it: a nested graph larger
    /// than its outer graph, and graphs past the default caps.
    #[test]
    fn reads_take_any_graph_the_format_holds() {
        let outer = GraphBuilder::new()
            .node(
                "a",
                [] as [&str; 0],
                Some(Value::from(Graph::from(ring(3)))),
            )
            .build()
            .unwrap();
        let outer = vm(&outer);
        assert_eq!(*decode(&encode(&outer)).expect("decodes"), *outer);
        // 1 node, its payload graph (1), and that graph's 3 nodes, 3 edges and 9 payload values:
        // a tuple and a number per node, a number per edge
        let graphs = GraphRead::new(usize::MAX);
        read(&encode(&outer), &graphs).expect("decodes");
        assert_eq!(graphs.used(), 1 + 1 + 3 + 3 + 9);
        let g = vm(&ring(5));
        let buf = write(&g, &caps(u32::MAX, u32::MAX, u32::MAX)).expect("encodes");
        assert_eq!(*decode(&buf).expect("no reader caps"), *g);
    }

    /// A header that claims more than the bytes left is refused before anything is allocated
    /// for it, at any count the format holds.
    #[test]
    fn oversized_headers_are_refused_early() {
        let buf = encode(&vm(&ring(3)));
        let patch = |nodes: u32, edges: u32| {
            let mut b = buf.clone();
            b[1..5].copy_from_slice(&nodes.to_le_bytes());
            b[5..9].copy_from_slice(&edges.to_le_bytes());
            b
        };
        for (nodes, edges) in [
            (u32::MAX, 3),
            (3, u32::MAX),
            (u32::MAX, u32::MAX),
            (100_000_000, 0),
        ] {
            let graphs = GraphRead::new(usize::MAX);
            let err = read(&patch(nodes, edges), &graphs).expect_err("truncated");
            assert!(matches!(err, DeserializeError::Truncated), "{err}");
            assert_eq!(graphs.used(), 0, "nothing decoded");
        }
    }

    /// Decoding charges one unit per node, edge and payload value, before it reads each one,
    /// and stops at the first unit past the budget. `used()` sums what every decode charged, and
    /// the sum must fit the budget.
    #[test]
    fn decoding_charges_the_work_budget() {
        let buf = encode(&vm(&sample()));
        let graphs = GraphRead::new(usize::MAX);
        read(&buf, &graphs).expect("decodes");
        assert_eq!(graphs.used(), SAMPLE_UNITS);
        // Exactly enough
        let graphs = GraphRead::new(SAMPLE_UNITS);
        read(&buf, &graphs).expect("fits");
        assert_eq!(graphs.used(), SAMPLE_UNITS);
        for limit in [0, 1, 10, SAMPLE_UNITS - 1] {
            // The same stop point on every run
            for _ in 0..2 {
                let graphs = GraphRead::new(limit);
                let err = read(&buf, &graphs).expect_err("past the limit");
                assert!(
                    matches!(err, DeserializeError::GraphWorkExceeded(l) if l == limit),
                    "{err}"
                );
                assert_eq!(graphs.used(), limit + 1);
            }
        }
        let err = read(&buf, &GraphRead::new(10)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "the statement's stored-graph reads passed the limit of 10 units of graph work \
             (--max-graph-bindings)"
        );
        // The statement's decodes share the budget: a graph whose place is not known is charged
        // on each read
        let graphs = GraphRead::new(3 * SAMPLE_UNITS);
        for _ in 0..3 {
            read(&buf, &graphs).expect("fits what is left");
        }
        assert_eq!(graphs.used(), 3 * SAMPLE_UNITS);
        let err = read(&buf, &graphs).expect_err("nothing left");
        assert!(
            matches!(err, DeserializeError::GraphWorkExceeded(l) if l == 3 * SAMPLE_UNITS),
            "the statement's budget, not what was left: {err}"
        );
        assert_eq!(graphs.used(), 3 * SAMPLE_UNITS + 1);
        // The default budget fits the default byte cap, since every unit reads a byte
        assert!(SAMPLE_UNITS < buf.len());
        assert_eq!(
            DEFAULT_STORED_GRAPH_BINDINGS,
            GraphLimits::default().bytes as usize
        );
    }

    /// A header that claims as many nodes as its bytes allow reserves nothing for them past the
    /// budget: at budget 0 it fails on the first unit. 2^20 nodes keep the buffer at 9 MiB; a
    /// count near `u32::MAX / MIN_NODE_BYTES` takes the same path.
    #[test]
    fn a_large_header_reserves_only_what_the_budget_admits() {
        let nodes: u32 = 1 << 20;
        let mut buf = vec![TAG_GRAPH];
        buf.extend_from_slice(&nodes.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        // Filler, so the header passes the bytes-left check
        buf.resize(
            1 + GRAPH_HEADER_BYTES + nodes as usize * MIN_NODE_BYTES as usize,
            0,
        );
        // What the decode itself reserved: nothing at budget 0, and at most what a budget of 10
        // admits, never room for the header's 2^20 nodes
        RESERVED.with(|r| r.set((usize::MAX, usize::MAX)));
        let mut cursor = 1;
        let err = read_graph(&buf, &mut cursor, 0, &GraphRead::new(0), None).unwrap_err();
        assert!(
            matches!(err, DeserializeError::GraphWorkExceeded(0)),
            "{err}"
        );
        assert_eq!(
            RESERVED.with(Cell::get),
            (0, 0),
            "budget 0 reserves nothing"
        );
        let mut cursor = 1;
        read_graph(&buf, &mut cursor, 0, &GraphRead::new(10), None).unwrap_err();
        let (ids, node_ids) = RESERVED.with(Cell::get);
        assert!(
            ids < 64 && node_ids == 10,
            "reserved {ids} ids and {node_ids} node ids"
        );
        // The reservation itself, at the largest count a header can pass
        let most = (u32::MAX as u64 / MIN_NODE_BYTES) as usize;
        assert_eq!(reservation(most, most, &GraphWork::new(0)), (0, 0));
        let work = GraphWork::new(100);
        assert!(work.charge(40));
        assert_eq!(reservation(most, most, &work), (60, 60));
        assert_eq!(reservation(10, 5, &work), (15, 10));
        assert_eq!(
            reservation(most, 0, &GraphWork::new(usize::MAX)),
            (most, most)
        );
    }

    /// Reads `buf`'s graph as stored at row `row` of table `t` with the write count `writes`.
    fn read_at(
        buf: &[u8],
        graphs: &GraphRead,
        row: u64,
        writes: u64,
    ) -> Result<Arc<VmGraph>, DeserializeError> {
        let table: Arc<str> = Arc::from("t");
        let origin = RowOrigin {
            db: 1,
            table: &table,
            row,
            writes,
        };
        let mut cursor = 1;
        let g = read_graph(buf, &mut cursor, 0, graphs, Some(origin))?;
        assert_eq!(
            cursor,
            buf.len(),
            "the whole graph is read, or skipped on a hit"
        );
        Ok(g)
    }

    /// Reads in one statement, each a row and its table's write count. A statement charges each stored graph
    /// once, and `used()` and the stop point are the same with and without the cache.
    fn statement(
        buf: &[u8],
        budget: usize,
        cache: Option<&Arc<GraphCache>>,
        reads: &[(u64, u64)],
    ) -> (usize, Option<usize>) {
        let mut graphs = GraphRead::new(budget);
        if let Some(cache) = cache {
            graphs = graphs.with_cache(Arc::clone(cache));
        }
        let failed = reads.iter().position(|&(row, writes)| {
            read_at(buf, &graphs, row, writes)
                .map(|g| assert_eq!(*g, *vm(&sample())))
                .is_err()
        });
        (graphs.used(), failed)
    }

    /// A rescan charges nothing new, and a cache hit charges what the decode did.
    #[test]
    fn statements_charge_each_stored_graph_once() {
        let buf = encode(&vm(&sample()));
        let cache = Arc::new(GraphCache::new(1 << 20));
        // A join's inner side: rows 0 and 1, read again for each of 3 outer rows
        let join: Vec<(u64, u64)> = (0..3).flat_map(|_| [(0, 7), (1, 7)]).collect();
        for budget in [
            usize::MAX,
            2 * SAMPLE_UNITS,
            2 * SAMPLE_UNITS - 1,
            SAMPLE_UNITS,
            3,
        ] {
            let without = statement(&buf, budget, None, &join);
            let cold = statement(&buf, budget, Some(&cache), &join);
            let warm = statement(&buf, budget, Some(&cache), &join);
            assert_eq!(cold, without, "budget {budget}");
            assert_eq!(warm, without, "budget {budget}, from the cache");
        }
        let fits = statement(&buf, 2 * SAMPLE_UNITS, None, &join);
        assert_eq!(
            fits,
            (2 * SAMPLE_UNITS, None),
            "two graphs, each charged once"
        );
        let short = statement(&buf, 2 * SAMPLE_UNITS - 1, None, &join);
        assert_eq!(
            short,
            (2 * SAMPLE_UNITS, Some(1)),
            "stops at the second graph"
        );
        // A hit whose units are more than what is left is a miss, with the decode's stop point
        let (hits, misses) = cache.hits_and_misses();
        assert_eq!(
            statement(&buf, SAMPLE_UNITS - 1, Some(&cache), &[(0, 7)]),
            (SAMPLE_UNITS, Some(0))
        );
        assert_eq!(
            cache.hits_and_misses(),
            (hits, misses + 1),
            "found, but too large: counted as the miss it is"
        );
        // A newer snapshot of the same place is charged once, as a write from another process
        // between a join's rescans must not charge again, and is cached apart
        assert_eq!(
            statement(&buf, usize::MAX, Some(&cache), &[(0, 7), (0, 8)]),
            (SAMPLE_UNITS, None)
        );
        let (hits, _) = cache.hits_and_misses();
        assert_eq!(
            statement(&buf, usize::MAX, Some(&cache), &[(0, 7)]),
            (SAMPLE_UNITS, None)
        );
        assert_eq!(
            cache.hits_and_misses().0,
            hits,
            "an older snapshot is not found"
        );
        assert_eq!(cache.len(), 1, "and not kept: only snapshot 8's graph");
    }

    /// A row rewritten between a statement's reads, here a bigger graph under the same place in a
    /// newer snapshot, decodes within the units its first read charged, so it fails rather than
    /// decoding without a bound. The same bytes again still read, charging nothing.
    #[test]
    fn a_rewritten_place_decodes_within_its_first_charge() {
        let small = encode(&vm(&sample()));
        let big = encode(&vm(&ring(50)));
        for cache in [None, Some(Arc::new(GraphCache::new(1 << 20)))] {
            let mut graphs = GraphRead::new(usize::MAX);
            if let Some(cache) = &cache {
                graphs = graphs.with_cache(Arc::clone(cache));
            }
            read_at(&small, &graphs, 0, 7).expect("first read");
            read_at(&small, &graphs, 0, 7).expect("a rescan of the same bytes");
            assert_eq!(graphs.used(), SAMPLE_UNITS);
            let err = read_at(&big, &graphs, 0, 8).expect_err("the row was rewritten");
            assert!(matches!(err, DeserializeError::StoredGraphChanged), "{err}");
            assert_eq!(
                err.to_string(),
                "a stored graph changed while the statement was reading it; run the statement again"
            );
            assert_eq!(
                graphs.used(),
                SAMPLE_UNITS,
                "a claimed place charges nothing new"
            );
        }

        // The rewritten graph is already cached, so the read finds it: the hit must fit the first
        // charge too, and is refused rather than returned
        let cache = Arc::new(GraphCache::new(1 << 20));
        let other = GraphRead::new(usize::MAX).with_cache(Arc::clone(&cache));
        read_at(&big, &other, 0, 8).expect("another statement caches the big graph");
        let graphs = GraphRead::new(usize::MAX).with_cache(Arc::clone(&cache));
        read_at(&small, &graphs, 0, 7).expect("first read, at the older snapshot");
        let (hits, misses) = cache.hits_and_misses();
        let err = read_at(&big, &graphs, 0, 8).expect_err("the cached big graph is refused");
        assert!(matches!(err, DeserializeError::StoredGraphChanged), "{err}");
        assert_eq!(
            cache.hits_and_misses(),
            (hits, misses + 1),
            "a refused hit is a miss"
        );
        assert_eq!(graphs.used(), SAMPLE_UNITS);
    }

    /// A place whose first read is still decoding, as a concurrent scan could see it, is read
    /// within what the statement has left and charges nothing; its hits fit the same bound.
    #[test]
    fn a_pending_place_reads_within_what_is_left() {
        let buf = encode(&vm(&sample()));
        let place = GraphPlace::new(1, Arc::from("t"), 0, 1);
        let graphs = GraphRead::new(SAMPLE_UNITS);
        assert_eq!(graphs.claim(&place), Claim::New);
        assert_eq!(
            graphs.claim(&place),
            Claim::Pending,
            "the first read has not settled"
        );
        assert_eq!(graphs.work(Claim::Pending).limit(), SAMPLE_UNITS);
        assert!(graphs.admit_hit(Claim::Pending, SAMPLE_UNITS));
        assert!(!graphs.admit_hit(Claim::Pending, SAMPLE_UNITS + 1));
        assert_eq!(graphs.used(), 0, "a pending hit charges nothing");
        // A read that finds the place pending decodes and charges nothing
        read_at(&buf, &graphs, 0, 0).expect("pending read");
        assert_eq!(graphs.used(), 0);
        graphs.settle(&place, Some(SAMPLE_UNITS));
        assert_eq!(graphs.claim(&place), Claim::Charged(SAMPLE_UNITS));
        assert!(graphs.admit_hit(Claim::Charged(SAMPLE_UNITS), SAMPLE_UNITS));
        assert!(!graphs.admit_hit(Claim::Charged(SAMPLE_UNITS), SAMPLE_UNITS + 1));
    }

    /// A graph that charges nothing (no nodes or edges) is not recorded, so a table of many empty
    /// graphs cannot grow what a statement keeps; reading it again still charges nothing.
    #[test]
    fn empty_graphs_are_not_recorded() {
        let empty = encode(&vm(&ring(0)));
        let graphs = GraphRead::new(0);
        for row in 0..1000 {
            read_at(&empty, &graphs, row, 0).expect("an empty graph needs no units");
        }
        assert_eq!((graphs.used(), graphs.claimed()), (0, 0));
        let buf = encode(&vm(&sample()));
        let graphs = GraphRead::new(usize::MAX);
        read_at(&buf, &graphs, 0, 0).expect("decodes");
        read_at(&buf, &graphs, 1, 0).expect("decodes");
        assert_eq!(graphs.claimed(), 2, "graphs that charge are recorded");
        read_at(&buf, &graphs, 0, 0).expect("again");
        assert_eq!(graphs.claimed(), 2);
    }

    /// A hit returns the cached graph and skips its bytes, and a cache of 0 bytes keeps none.
    #[test]
    fn hits_skip_the_decode() {
        let buf = encode(&vm(&sample()));
        let cache = Arc::new(GraphCache::new(1 << 20));
        let graphs = GraphRead::new(usize::MAX).with_cache(Arc::clone(&cache));
        let first = read_at(&buf, &graphs, 0, 1).expect("decodes");
        let graphs = GraphRead::new(usize::MAX).with_cache(Arc::clone(&cache));
        let again = read_at(&buf, &graphs, 0, 1).expect("hit");
        assert!(Arc::ptr_eq(&first, &again), "the cached graph");
        assert_eq!(graphs.used(), SAMPLE_UNITS);
        assert_eq!(cache.hits_and_misses(), (1, 1));
        // A graph in a tuple field is known by where it starts in the row
        let field = 3;
        let mut row = vec![0u8; field];
        row.extend_from_slice(&buf);
        let table: Arc<str> = Arc::from("t");
        let origin = RowOrigin {
            db: 1,
            table: &table,
            row: 0,
            writes: 1,
        };
        let mut cursor = field + 1;
        read_graph(&row, &mut cursor, 0, &graphs, Some(origin)).expect("decodes");
        assert_eq!(cursor, row.len());
        assert_eq!(cache.len(), 2, "another place in the row");

        let off = Arc::new(GraphCache::new(0));
        let graphs = GraphRead::new(usize::MAX).with_cache(Arc::clone(&off));
        read_at(&buf, &graphs, 0, 1).expect("decodes");
        assert!(off.is_empty());
    }

    /// Writing past a fixed cap names the field, the count and the limit, never an id.
    #[test]
    fn graphs_past_a_cap_are_not_stored() {
        let no_labels = [] as [&str; 0];
        // 65 elements of up to 1,024 labels each give 65,537 distinct labels
        let many_labels = (0..65u32)
            .fold(GraphBuilder::new(), |b, i| {
                let labels: Vec<String> = (0..MAX_FIELDS_PER_ROW)
                    .map(|l| format!("L{}", i * MAX_FIELDS_PER_ROW + l))
                    .take(if i == 64 {
                        1
                    } else {
                        MAX_FIELDS_PER_ROW as usize
                    })
                    .collect();
                b.node(format!("n{i}"), labels, None)
            })
            .build()
            .unwrap();
        let labels: Vec<String> = (0..=MAX_FIELDS_PER_ROW).map(|i| format!("L{i}")).collect();
        let labeled = GraphBuilder::new().node("a", labels, None).build().unwrap();
        let long_id = GraphBuilder::new()
            .node("x".repeat(MAX_STRING_LEN as usize + 1), no_labels, None)
            .build()
            .unwrap();
        let long_label = GraphBuilder::new()
            .node("a", ["x".repeat(MAX_NAME_LEN_BYTES as usize + 1)], None)
            .build()
            .unwrap();
        // A payload's lists count from the graph's own level, plus one
        let deep = GraphBuilder::new()
            .node("a", no_labels, Some(nested(MAX_RECURSION_DEPTH)))
            .build()
            .unwrap();
        for (g, message) in [
            (
                many_labels,
                "a graph with 65537 labels cannot be stored; the limit is 65536",
            ),
            (
                labeled,
                "a graph element with 1025 labels cannot be stored; the limit is 1024",
            ),
            (
                long_id,
                "a graph element id of 1048577 bytes cannot be stored; the limit is 1048576",
            ),
            (
                long_label,
                "a graph label name of 1048577 bytes cannot be stored; the limit is 1048576",
            ),
            (deep, "nesting depth 129 exceeds MAX_RECURSION_DEPTH (128)"),
        ] {
            let err = write(&vm(&g), &GraphWrite::default()).expect_err(message);
            assert!(err.to_string().contains(message), "{err}");
        }
        // One list less fits
        let fits = GraphBuilder::new()
            .node("a", no_labels, Some(nested(MAX_RECURSION_DEPTH - 1)))
            .build()
            .unwrap();
        let fits = vm(&fits);
        assert_eq!(*decode(&encode(&fits)).expect("decodes"), *fits);
    }

    /// A value inside `lists` nested lists.
    fn nested(lists: u32) -> Value {
        (0..lists).fold(Value::from(1), |v, _| Value::from(list![v]))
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
        let label_table = 1 + GRAPH_HEADER_BYTES + 4 + 1;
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
                "node 0 names label position 7; the label count is 1",
            ),
            (
                patch(edge_from, &9u32.to_le_bytes()),
                "edge 0 names node position 9; the node count is 2",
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
        ] {
            let err = decode(&bad).expect_err(message);
            assert_eq!(
                err.to_string(),
                format!("stored graph is corrupt: {message}")
            );
        }
        // Counts past their caps
        let over = |at: usize, n: u32, message: &str| {
            let err = decode(&patch(at, &n.to_le_bytes())).expect_err(message);
            assert_eq!(
                err.to_string(),
                format!("stored graph is corrupt: {message}")
            );
        };
        over(9, 70_000, "it has 70000 labels; the limit is 65536");
        over(
            node_a - 8,
            2_000,
            "it has 2000 labels on one element; the limit is 1024",
        );
        // Two labels with one name
        let two_labels = GraphBuilder::new()
            .node("a", ["L", "M"], None)
            .build()
            .unwrap();
        let mut b = encode(&vm(&two_labels));
        let m = b.iter().rposition(|&c| c == b'M').expect("label M");
        b[m] = b'L';
        let err = decode(&b).expect_err("duplicate labels");
        assert_eq!(
            err.to_string(),
            "stored graph is corrupt: labels 0 and 1 have the same name"
        );
        // A graph read one level deeper has a payload one level too deep
        let deep = GraphBuilder::new()
            .node("a", [] as [&str; 0], Some(nested(MAX_RECURSION_DEPTH - 1)))
            .build()
            .unwrap();
        let deep = encode(&vm(&deep));
        let mut cursor = 1;
        assert!(matches!(
            read_graph(&deep, &mut cursor, 1, &GraphRead::default(), None),
            Err(DeserializeError::DepthExceeded(129))
        ));
        // A count that the bytes left cannot hold fails before any allocation
        let err = decode(&patch(1, &60_000u32.to_le_bytes())).expect_err("too few bytes");
        assert!(matches!(err, DeserializeError::Truncated), "{err}");
    }

    /// The fuzz target's seed inputs: stored graphs without their tag byte.
    fn fuzz_seeds() -> Vec<(&'static str, Vec<u8>)> {
        let empty = GraphBuilder::new().build().unwrap();
        [("empty", empty), ("sample", sample())]
            .into_iter()
            .map(|(name, g)| (name, encode(&vm(&g))[1..].to_vec()))
            .collect()
    }

    fn fuzz_seed_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/inputs/seed")
    }

    /// Writes the fuzz seeds again after a format change:
    /// `cargo test -p partiql-tools --lib write_fuzz_seeds -- --ignored`.
    #[test]
    #[ignore]
    fn write_fuzz_seeds() {
        std::fs::create_dir_all(fuzz_seed_dir()).unwrap();
        for (name, bytes) in fuzz_seeds() {
            std::fs::write(fuzz_seed_dir().join(name), bytes).unwrap();
        }
    }

    /// The committed fuzz seeds are this format's graphs.
    #[test]
    fn fuzz_seeds_are_current() {
        for (name, bytes) in fuzz_seeds() {
            let committed = std::fs::read(fuzz_seed_dir().join(name)).expect(name);
            assert_eq!(committed, bytes, "{name}: run write_fuzz_seeds");
        }
    }

    /// Every truncation and every one-byte flip of a small graph decodes to an error or a
    /// graph, never a panic.
    #[test]
    fn damaged_bytes_never_panic() {
        let bytes = encode(&vm(&sample()));
        for len in 1..bytes.len() {
            let mut cursor = 1;
            assert!(
                read_graph(&bytes[..len], &mut cursor, 0, &GraphRead::default(), None).is_err(),
                "length {len}"
            );
        }
        for at in 1..bytes.len() {
            for flip in [0x01, 0x80, 0xff] {
                let mut b = bytes.clone();
                b[at] ^= flip;
                let mut cursor = 1;
                let _ = read_graph(&b, &mut cursor, 0, &GraphRead::default(), None);
            }
        }
    }
}
