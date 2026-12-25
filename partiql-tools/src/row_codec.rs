//! Tagged-union row serialization and deserialization for pqlite.
//!
//! Wire format:
//!   ROW          = tagged_value
//!   tagged_value = tag(u8) payload
//!   payload(TAG_TUPLE) = field_count(u32 LE) (name_len(u32 LE) name_utf8 tagged_value){N}
//!   payload(TAG_LIST | TAG_BAG) = count(u32 LE) tagged_value{N}
//!   payload(TAG_JSON) = tape_len(u32 LE) stored_tape
//!
//! A stored tape is `partiql-json-item`'s: its version byte, then one node. The decoder
//! validates it, so a corrupt one is an error, never an item.
//!
//! All multi-byte VALUE bytes are little-endian. Row-id KEYS in LMDB stay
//! big-endian (encoded as `row_id.to_be_bytes()` under `heed::types::Bytes`)
//! so the B+tree's lexicographic order matches numeric order.

use partiql_graph::GraphWork;
use partiql_json_item::{JsonItem, JsonKind, JsonView, MAX_TAPE_BYTES, TAPE_VERSION};
use partiql_vm::value::{FieldName, RegisterReader, RowShape, ValueType, ValueView};
use std::cell::Cell;

/// Cap on `field_count` to bound `Vec::with_capacity` against a flipped byte.
pub const MAX_FIELDS_PER_ROW: u32 = 1024;

/// Cap on `name_len` (UTF-8 byte length) to bound allocations on corruption.
pub const MAX_NAME_LEN_BYTES: u32 = 1024 * 1024;
/// How many characters of a too-long name an error quotes.
const QUOTED_NAME_CHARS: usize = 64;

/// Cap on `bytes` payload length to bound allocations on corruption.
pub const MAX_BYTES_LEN: u32 = 1024 * 1024;

/// Cap on `string` payload length (UTF-8 bytes) to bound allocations on corruption.
pub const MAX_STRING_LEN: u32 = 1024 * 1024;

/// Cap on container nesting depth to bound stack use when decoding a
/// deeply nested (possibly adversarial) on-disk payload.
///
/// Safety invariant: the encoder rejects at a depth no deeper than the decoder
/// on every path (encode is the stricter side), so any row the encoder produces
/// is always decodable.
pub const MAX_RECURSION_DEPTH: u32 = 128;

/// Cap on a stored value of type JSON: its stored tape, version byte included, in bytes. It is
/// [`MAX_BYTES_LEN`], the cap on any other byte payload. A string inside the item is shorter
/// than the tape, so this also keeps it within [`MAX_STRING_LEN`].
///
/// A stored item also nests at most [`MAX_RECURSION_DEPTH`] arrays and objects, counted from
/// the item's own root. Both caps are smaller than the item's own (`partiql_json_item::MAX_TAPE_BYTES`
/// and `MAX_DEPTH`, 255), so a query can make an item that pqlite refuses to store, with an
/// error that names the cap. The decoder takes items up to those caps of their own, so the
/// encoder stays the stricter side.
///
/// Why these caps: they are the ones pqlite's other stored values have (1 MiB for strings and
/// bytes, 128 levels for containers). Only the encoder enforces them, and the decoder takes any
/// item up to the item's own caps, so they can be raised later without breaking stored files or
/// needing a new schema version.
pub const MAX_JSON_LEN: u32 = MAX_BYTES_LEN;

/// Cap on List/Bag element count to bound work when decoding a
/// (possibly adversarial) on-disk container payload. Graphs have their own limits, in
/// [`GraphLimits`].
pub const MAX_CONTAINER_ELEMENTS: u32 = 65_536;

/// The most nodes and the most edges a stored graph could have in schema version 2. A file
/// that stores a larger graph is stamped version 3, which an older pqlite refuses at open.
pub const V2_MAX_GRAPH_ELEMENTS: u32 = 65_536;

/// The schema version that first has values of type JSON (`TAG_JSON`).
pub(crate) const JSON_SCHEMA_VERSION: u32 = 4;

thread_local! {
    /// The schema version the rows this thread encoded since [`take_schema`] last read it need,
    /// or 0 if they need none past version 1. The encoder is a set of free functions over a
    /// byte buffer, so this records what one statement wrote without threading it through
    /// every one of them.
    static SCHEMA: Cell<u32> = const { Cell::new(0) };
}

/// The schema version the rows this thread encoded since the last call need (0 for none),
/// and resets it.
pub(crate) fn take_schema() -> u32 {
    SCHEMA.with(|w| w.replace(0))
}

/// Records that a value written needs schema `version`.
pub(crate) fn needs_schema(version: u32) {
    SCHEMA.with(|w| w.set(w.get().max(version)));
}

/// The default of `--max-graph-nodes`. PQLITE.md has the memory math behind the defaults.
pub const DEFAULT_MAX_GRAPH_NODES: u32 = 1 << 22;
/// The default of `--max-graph-edges`.
pub const DEFAULT_MAX_GRAPH_EDGES: u32 = 1 << 22;
/// The default of `--max-graph-bytes`, 128 MiB: an eighth of the database's 1 GiB map.
pub const DEFAULT_MAX_GRAPH_BYTES: u32 = 1 << 27;
/// The default of `--max-graph-bindings`, pqlite's own default budget for reading one stored
/// graph, as a store declares its default budget. The default for literal graphs in
/// `partiql-eval` stays 1,000,000. Decoding charges one unit per node, edge and payload value,
/// and each of those takes at least one byte, so a graph within the default byte cap always fits.
pub const DEFAULT_STORED_GRAPH_BINDINGS: usize = DEFAULT_MAX_GRAPH_BYTES as usize;
/// The default of `--max-query-budget`, the most the budget may be raised to: 4 times the
/// default budget.
pub const DEFAULT_MAX_QUERY_BUDGET: usize = 4 * DEFAULT_STORED_GRAPH_BINDINGS;

/// The most a graph may hold when pqlite stores it. Only the writer checks these: a reader takes
/// any graph the format holds, so a file never depends on the reader's caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphLimits {
    /// The most nodes (`--max-graph-nodes`).
    pub nodes: u32,
    /// The most edges (`--max-graph-edges`).
    pub edges: u32,
    /// The most bytes the graph takes in a row, its tag included (`--max-graph-bytes`).
    pub bytes: u32,
}

impl Default for GraphLimits {
    fn default() -> Self {
        GraphLimits {
            nodes: DEFAULT_MAX_GRAPH_NODES,
            edges: DEFAULT_MAX_GRAPH_EDGES,
            bytes: DEFAULT_MAX_GRAPH_BYTES,
        }
    }
}

/// How one statement writes graphs: the caps each graph must fit, and the budget each must fit
/// when it is read back, so that a graph stored with some settings reads with the same ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphWrite {
    /// The caps each graph must fit (`--max-graph-nodes`, `--max-graph-edges`,
    /// `--max-graph-bytes`).
    pub limits: GraphLimits,
    /// The most units decoding the graph may charge (`--max-graph-bindings`).
    pub budget: usize,
}

impl Default for GraphWrite {
    fn default() -> Self {
        GraphWrite {
            limits: GraphLimits::default(),
            budget: DEFAULT_STORED_GRAPH_BINDINGS,
        }
    }
}

/// How one statement reads stored graphs: its graph work budget, the work it has charged, and the
/// session's cache of decoded graphs.
///
/// Decoding a stored graph charges one unit per node, edge and payload value, before it reads each
/// one, and the statement's sum must fit the budget. A statement charges each stored graph once:
/// a scan that reads a table again, such as a join's inner side for each outer row, charges
/// nothing new for a graph it has already read. A stored graph is known by its database, table,
/// row and place in the row ([`RowOrigin`]), so a graph whose place is not known is charged each
/// time it is read. A graph read again is decoded within the units its first read charged, so
/// bytes that changed under the same place can never decode without a bound. A graph that
/// charged nothing (no nodes or edges) is not recorded, since charging it again costs nothing.
///
/// A cache hit charges the units the graph's decode charged, as a decode would, so `used()` is
/// the same with and without the cache. A hit whose units are more than the budget left is
/// treated as a miss: the decode then stops at the same unit it would without the cache.
#[derive(Debug)]
pub struct GraphRead {
    budget: usize,
    // The catalog that hands this to every scan is `Sync`
    state: std::sync::Mutex<ReadState>,
    cache: Option<std::sync::Arc<crate::graph_cache::GraphCache>>,
    /// [`GraphCache::now`](crate::graph_cache::GraphCache::now) before the statement used it.
    start: u64,
    build_threads: usize,
}

/// The statement has ended, so the indexes that its queries added to the kept graphs count now.
impl Drop for GraphRead {
    fn drop(&mut self) {
        if let Some(cache) = &self.cache {
            cache.count_indexes(self.start);
        }
    }
}

#[derive(Debug, Default)]
struct ReadState {
    used: usize,
    /// How many times the statement has read a stored graph whose place is known.
    stored_reads: usize,
    /// The stored graphs this statement has claimed, by place: the units the first read charged,
    /// or `None` while that read is still decoding.
    charged: std::collections::HashMap<crate::graph_cache::GraphPlace, Option<usize>>,
}

/// What a statement has charged for one stored graph's place, as [`GraphRead::claim`] finds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Claim {
    /// The first read: it charges, and records its units with [`GraphRead::settle`].
    New,
    /// An earlier read charged these units; this one charges nothing and must fit them.
    Charged(usize),
    /// An earlier read of the place is still decoding, as a concurrent scan could be. This one
    /// charges nothing and must fit what the statement has left.
    Pending,
}

impl GraphRead {
    /// Reads graphs whose decodes charge at most `budget` units in all, with no cache.
    pub fn new(budget: usize) -> Self {
        GraphRead {
            budget,
            state: std::sync::Mutex::default(),
            cache: None,
            start: 0,
            build_threads: 1,
        }
    }

    /// The same, building property graphs on at most `threads` threads, which
    /// [`GraphSettings`](crate::session::GraphSettings) has bounded. It is 1 otherwise.
    pub(crate) fn with_build_threads(mut self, threads: usize) -> Self {
        self.build_threads = threads;
        self
    }

    /// The most threads that build a property graph.
    pub(crate) fn build_threads(&self) -> usize {
        self.build_threads
    }

    /// The same, finding and keeping decoded graphs in `cache`.
    pub fn with_cache(mut self, cache: std::sync::Arc<crate::graph_cache::GraphCache>) -> Self {
        self.start = cache.now();
        self.cache = Some(cache);
        self
    }

    /// The most units the statement's decodes may charge in all.
    pub fn budget(&self) -> usize {
        self.budget
    }

    /// The units the statement's decodes and cache hits have charged: its graph work.
    pub fn used(&self) -> usize {
        self.lock().used
    }

    pub(crate) fn cache(&self) -> Option<&crate::graph_cache::GraphCache> {
        self.cache.as_deref()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ReadState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Claims the graph at `place` for the statement, and returns what was charged for it
    /// before. The check and the claim are one step, so two scans that read the same graph at
    /// once cannot both charge it.
    pub(crate) fn claim(&self, place: &crate::graph_cache::GraphPlace) -> Claim {
        let mut state = self.lock();
        state.stored_reads += 1;
        match state.charged.get(place) {
            Some(Some(units)) => Claim::Charged(*units),
            Some(None) => Claim::Pending,
            None => {
                state.charged.insert(place.clone(), None);
                Claim::New
            }
        }
    }

    /// Records the units the first read of `place` charged, or forgets the place if the read
    /// failed or charged nothing. A failed read ends the statement with its error, so a place it
    /// forgets is never read again in that statement; its partial decode stays charged.
    pub(crate) fn settle(&self, place: &crate::graph_cache::GraphPlace, units: Option<usize>) {
        let mut state = self.lock();
        match units {
            Some(units) if units > 0 => {
                state.charged.insert(place.clone(), Some(units));
            }
            _ => {
                state.charged.remove(place);
            }
        }
    }

    /// How many times the statement has read a stored graph from a row of a table.
    pub(crate) fn stored_reads(&self) -> usize {
        self.lock().stored_reads
    }

    /// How many places the statement has recorded.
    #[cfg(test)]
    pub(crate) fn claimed(&self) -> usize {
        self.lock().charged.len()
    }

    /// What is left of the budget.
    pub(crate) fn left(&self) -> usize {
        self.budget.saturating_sub(self.used())
    }

    /// A budget for one decode: what the statement has left, or for a place an earlier read
    /// charged, the units that read charged.
    pub(crate) fn work(&self, claim: Claim) -> GraphWork {
        match claim {
            Claim::Charged(units) => GraphWork::new(units),
            Claim::New | Claim::Pending => GraphWork::new(self.left()),
        }
    }

    /// Whether a cache hit of `units` may be used, charging it for a first read. It takes the
    /// statement's lock; the cache calls it with its own lock released. A hit for a
    /// place an earlier read charged must fit those units, and charges nothing. If it does not
    /// fit, nothing is charged and the read decodes instead.
    pub(crate) fn admit_hit(&self, claim: Claim, units: usize) -> bool {
        match claim {
            Claim::Charged(charged) => units <= charged,
            Claim::Pending => units <= self.left(),
            Claim::New => self.charge_hit(units),
        }
    }

    /// Charges a hit of `units`, if they fit what is left, and returns whether they did. If not,
    /// nothing is charged.
    pub(crate) fn charge_hit(&self, units: usize) -> bool {
        let mut state = self.lock();
        let fits = units <= self.budget.saturating_sub(state.used);
        if fits {
            state.used += units;
        }
        fits
    }

    /// Adds what one decode charged to the statement's work.
    pub(crate) fn spent(&self, work: &GraphWork) {
        let mut state = self.lock();
        state.used = state.used.saturating_add(work.used());
    }
}

/// Where a row being decoded is stored: its database, table and row id, and the write count of its
/// table in the snapshot it was read from. With it, a stored graph in the row is charged once per
/// statement, and can be cached.
#[derive(Debug, Clone, Copy)]
pub struct RowOrigin<'a> {
    /// The open database's number ([`crate::storage::HeedDB::id`]).
    pub db: u64,
    pub table: &'a std::sync::Arc<str>,
    pub row: u64,
    /// See [`crate::storage::HeedDB::table_writes`].
    pub writes: u64,
}

impl RowOrigin<'_> {
    /// The place of the graph that starts at byte `offset` of this row.
    pub(crate) fn place(&self, offset: usize) -> crate::graph_cache::GraphPlace {
        crate::graph_cache::GraphPlace::new(
            self.db,
            std::sync::Arc::clone(self.table),
            self.row,
            offset,
        )
    }
}

impl Default for GraphRead {
    fn default() -> Self {
        GraphRead::new(DEFAULT_STORED_GRAPH_BINDINGS)
    }
}

// Tag taxonomy: scalars 0x00-0x07 and 0x0B-0x0D, containers 0x08-0x0A, graphs 0x0E, values
// of type JSON 0x0F.
// deserialize_row_into tells a container-rooted row from a scalar-rooted one
// by `is_container_tag`. Tags are never renumbered: rows stay readable.
pub const TAG_NULL: u8 = 0x00;
pub const TAG_MISSING: u8 = 0x01;
pub const TAG_BOOL: u8 = 0x02;
pub const TAG_INTEGER: u8 = 0x03;
pub const TAG_FLOAT: u8 = 0x04;
pub const TAG_DECIMAL: u8 = 0x05;
pub const TAG_STRING: u8 = 0x06;
pub const TAG_BYTES: u8 = 0x07;
pub const TAG_TUPLE: u8 = 0x08;
pub const TAG_LIST: u8 = 0x09;
pub const TAG_BAG: u8 = 0x0A;
/// payload = days since 1970-01-01 (i32 LE)
pub const TAG_DATE: u8 = 0x0B;
/// payload = micros since midnight (i64 LE) offset (i16 LE, i16::MIN for none) precision (u8)
pub const TAG_TIME: u8 = 0x0C;
/// payload = micros since 1970-01-01T00:00 (i64 LE) offset (i16 LE) precision (u8)
pub const TAG_TIMESTAMP: u8 = 0x0D;
/// payload = a graph: see `graph_codec`
pub const TAG_GRAPH: u8 = 0x0E;
/// payload = a value of type JSON (EXPERIMENTAL): tape length (u32 LE), then the stored tape
pub const TAG_JSON: u8 = 0x0F;

/// Whether a value's tag is a container's.
fn is_container_tag(tag: u8) -> bool {
    matches!(tag, TAG_TUPLE | TAG_LIST | TAG_BAG)
}

#[derive(Debug)]
pub enum SerializeError {
    /// Unsupported shape (dynamic field names) or a size/depth cap violation.
    /// The string identifies the offending field or top-level value.
    Unsupported(String),
}

impl std::fmt::Display for SerializeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SerializeError::Unsupported(m) => write!(f, "unsupported: {m}"),
        }
    }
}

impl std::error::Error for SerializeError {}

/// Serialize one VM row into `buf` as a tagged-union byte sequence. `buf`
/// is cleared on entry.
///
/// # Endianness invariant
///
/// Every multi-byte VALUE field is written `to_le_bytes()` and the symmetric
/// decoder reads `from_le_bytes()`. An LE/BE asymmetry compiles cleanly and
/// silently corrupts every persisted row.
///
/// Graphs must fit `graphs`. A caller that must know the schema version the row needs (to
/// stamp it) clears [`take_schema`] before encoding and reads it after, on the same thread.
pub fn serialize_row(
    row: &RegisterReader<'_>,
    row_shape: &RowShape,
    graphs: &GraphWrite,
    buf: &mut Vec<u8>,
) -> Result<(), SerializeError> {
    buf.clear();
    match row_shape {
        RowShape::Struct(fields) => write_tuple(row, fields, 0, graphs, buf),
        RowShape::Register(slot, _) => write_value_at_root(row, *slot, graphs, buf),
    }
}

/// Encode each element of the bag in register `slot` as a row of its own, and hand it to `push`.
/// Returns false, with nothing encoded, if the value is not a bag. `graphs` is as in
/// [`serialize_row`].
pub(crate) fn serialize_bag_elements(
    row: &RegisterReader<'_>,
    slot: usize,
    graphs: &GraphWrite,
    buf: &mut Vec<u8>,
    mut push: impl FnMut(&[u8]),
) -> Result<bool, SerializeError> {
    let mut view = row.get_value_view(slot).expect("register slot from shape");
    if view.get_type() != ValueType::Bag {
        return Ok(false);
    }
    let unreadable = |e| SerializeError::Unsupported(format!("cannot read a bag: {e}"));
    let mut has_element = view.container_size().map_err(unreadable)? > 0;
    if has_element {
        view.step_in().map_err(unreadable)?;
    }
    while has_element {
        buf.clear();
        write_value_from_view(&mut view, None, 0, graphs, buf)?;
        push(buf);
        has_element = view.advance().map_err(unreadable)?;
    }
    Ok(true)
}

/// Encode a `_tables` catalog row: `{ name: [<elements>] }`, where `name` is a
/// PartiQL list of the (unescaped) path elements. Single-element today
/// (`["foo"]`); multi-element paths are the forward-compatible shape. `buf` is
/// cleared on entry. Hand-mirrors the wire format — no VM `RegisterReader` needed.
pub fn serialize_name_row(elements: &[&str], buf: &mut Vec<u8>) -> Result<(), SerializeError> {
    buf.clear();
    if elements.len() > MAX_CONTAINER_ELEMENTS as usize {
        return Err(SerializeError::Unsupported(format!(
            "name path has {} elements, exceeds MAX_CONTAINER_ELEMENTS ({})",
            elements.len(),
            MAX_CONTAINER_ELEMENTS
        )));
    }
    buf.push(TAG_TUPLE);
    buf.extend_from_slice(&1u32.to_le_bytes()); // field_count = 1
    buf.extend_from_slice(&4u32.to_le_bytes()); // name_len = 4
    buf.extend_from_slice(b"name");
    buf.push(TAG_LIST);
    buf.extend_from_slice(&(elements.len() as u32).to_le_bytes());
    for (i, el) in elements.iter().enumerate() {
        let bytes = el.as_bytes();
        if bytes.len() > MAX_STRING_LEN as usize {
            return Err(SerializeError::Unsupported(format!(
                "name element {i}: length {} exceeds MAX_STRING_LEN ({})",
                bytes.len(),
                MAX_STRING_LEN
            )));
        }
        buf.push(TAG_STRING);
        buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        buf.extend_from_slice(bytes);
    }
    Ok(())
}

fn write_value_at_root(
    row: &RegisterReader<'_>,
    slot: usize,
    graphs: &GraphWrite,
    buf: &mut Vec<u8>,
) -> Result<(), SerializeError> {
    // Top-level scalar rows land as a bare tag + payload with no tuple frame.
    // `field_name = None` selects the "top-level value" error prefix.
    write_value(row, slot, None, 0, graphs, buf)
}

/// Reject once container nesting would exceed the stack-bounding cap. Called at
/// each encoder entry that can recurse; the callee runs at `depth + 1`, so an
/// empty over-deep container (whose element loop never fires) is still caught by
/// the callee's own check.
#[inline]
pub(crate) fn check_encode_depth(depth: u32) -> Result<(), SerializeError> {
    if depth > MAX_RECURSION_DEPTH {
        return Err(SerializeError::Unsupported(format!(
            "nesting depth {depth} exceeds MAX_RECURSION_DEPTH ({MAX_RECURSION_DEPTH})"
        )));
    }
    Ok(())
}

fn write_tuple(
    row: &RegisterReader<'_>,
    fields: &[partiql_vm::value::FieldShape],
    depth: u32,
    graphs: &GraphWrite,
    buf: &mut Vec<u8>,
) -> Result<(), SerializeError> {
    check_encode_depth(depth)?;
    // Dynamic field names are not supported yet
    if let Some(col) = fields
        .iter()
        .position(|field| matches!(field.name, FieldName::Register(_)))
    {
        return Err(SerializeError::Unsupported(format!(
            "field {col}: dynamic field names are not supported yet"
        )));
    }
    // Capped on the shape, so a row's MISSING attributes don't decide whether it is stored
    if fields.len() > MAX_FIELDS_PER_ROW as usize {
        return Err(SerializeError::Unsupported(format!(
            "tuple has {} fields, exceeds MAX_FIELDS_PER_ROW ({})",
            fields.len(),
            MAX_FIELDS_PER_ROW
        )));
    }
    // The row's attributes: none whose value is MISSING
    let attributes: Vec<_> = row.attributes(fields).collect();
    buf.push(TAG_TUPLE);
    // Safe: the cap above bounds attributes.len() to MAX_FIELDS_PER_ROW (u32).
    let field_count: u32 = attributes.len() as u32;
    buf.extend_from_slice(&field_count.to_le_bytes());
    for (name, value) in attributes {
        if name.len() > MAX_NAME_LEN_BYTES as usize {
            let start: String = name.chars().take(QUOTED_NAME_CHARS).collect();
            return Err(SerializeError::Unsupported(format!(
                "field {start:?}…: name length {} bytes exceeds MAX_NAME_LEN_BYTES ({})",
                name.len(),
                MAX_NAME_LEN_BYTES
            )));
        }
        // Safe: the cap above bounds name.len() to MAX_NAME_LEN_BYTES (u32).
        let name_len: u32 = name.len() as u32;
        buf.extend_from_slice(&name_len.to_le_bytes());
        buf.extend_from_slice(name.as_bytes());
        match value {
            // depth + 1: the field value is one frame below this tuple. This keeps
            // the encoder at or ahead of the decoder's per-frame count (encoder is
            // the stricter side), so any row the encoder accepts is decodable.
            RowShape::Register(idx, _) => {
                write_value(row, *idx, Some(name), depth + 1, graphs, buf)?
            }
            RowShape::Struct(nested_fields) => {
                write_tuple(row, nested_fields, depth + 1, graphs, buf)?
            }
        }
    }
    Ok(())
}

/// Thin wrapper over the recursive core: fetch the register's view and
/// delegate. Every value — scalar or container — reached through a
/// register/view flows through [`write_value_from_view`], the sole encoder
/// path for such values (static `RowShape::Struct` tuples are emitted by
/// [`write_tuple`] instead).
fn write_value(
    row: &RegisterReader<'_>,
    slot: usize,
    field_name: Option<&str>,
    depth: u32,
    graphs: &GraphWrite,
    buf: &mut Vec<u8>,
) -> Result<(), SerializeError> {
    let mut view = row.get_value_view(slot).expect("register slot from shape");
    write_value_from_view(&mut view, field_name, depth, graphs, buf)
}

/// Encode the value the cursor currently points at, recursing into containers.
/// This is the ONE recursive core: scalars, runtime tuples (`{...}` literals),
/// lists, and bags all pass through here. `field_name` is used only to build an
/// error-message prefix on a cap violation.
pub(crate) fn write_value_from_view(
    view: &mut ValueView<'_>,
    field_name: Option<&str>,
    depth: u32,
    graphs: &GraphWrite,
    buf: &mut Vec<u8>,
) -> Result<(), SerializeError> {
    check_encode_depth(depth)?;
    crate::graph_codec::value_written();
    match view.get_type() {
        // The row format has no tag for an interval; storing one is refused, not approximated.
        ValueType::Interval => {
            let prefix = location(field_name);
            return Err(SerializeError::Unsupported(format!(
                "{prefix}: an interval value cannot be stored"
            )));
        }
        ValueType::Graph => {
            let handle = view
                .get_graph()
                .map_err(|e| SerializeError::Unsupported(format!("graph view: {e}")))?;
            let graph = handle.as_value().ok_or_else(|| {
                SerializeError::Unsupported(format!(
                    "{}: a graph from an external store cannot be stored",
                    location(field_name)
                ))
            })?;
            crate::graph_codec::write_graph(graph, field_name, depth, graphs, buf)?;
        }
        ValueType::Null => {
            buf.push(TAG_NULL);
        }
        ValueType::Missing => {
            buf.push(TAG_MISSING);
        }
        ValueType::Bool => {
            buf.push(TAG_BOOL);
            let b = view.get_bool().expect("bool view");
            buf.push(if b { 0x01 } else { 0x00 });
        }
        ValueType::Integer => {
            buf.push(TAG_INTEGER);
            buf.extend_from_slice(&view.get_i64().expect("i64 view").to_le_bytes());
        }
        ValueType::Float => {
            buf.push(TAG_FLOAT);
            buf.extend_from_slice(&view.get_f64().expect("f64 view").to_le_bytes());
        }
        ValueType::Decimal => {
            buf.push(TAG_DECIMAL);
            let d = view.get_decimal().expect("decimal view");
            // rust_decimal: scale() is u32 in 0..=28; the i32 cast is lossless.
            let scale_i32: i32 = d.scale() as i32;
            buf.extend_from_slice(&scale_i32.to_le_bytes());
            buf.extend_from_slice(&d.mantissa().to_le_bytes());
        }
        ValueType::String => {
            buf.push(TAG_STRING);
            let s = view.get_str().expect("string view");
            let sb = s.as_bytes();
            if sb.len() > MAX_STRING_LEN as usize {
                let prefix = location(field_name);
                return Err(SerializeError::Unsupported(format!(
                    "{prefix}: string length {} bytes exceeds MAX_STRING_LEN ({})",
                    sb.len(),
                    MAX_STRING_LEN
                )));
            }
            // Safe: the cap above bounds sb.len() to MAX_STRING_LEN (u32).
            let str_len: u32 = sb.len() as u32;
            buf.extend_from_slice(&str_len.to_le_bytes());
            buf.extend_from_slice(sb);
        }
        ValueType::Bytes => {
            buf.push(TAG_BYTES);
            let b = view.get_bytes().expect("bytes view");
            if b.len() > MAX_BYTES_LEN as usize {
                let prefix = location(field_name);
                return Err(SerializeError::Unsupported(format!(
                    "{prefix}: bytes length {} exceeds MAX_BYTES_LEN ({})",
                    b.len(),
                    MAX_BYTES_LEN
                )));
            }
            // Safe: the cap above bounds b.len() to MAX_BYTES_LEN (u32).
            let byte_len: u32 = b.len() as u32;
            buf.extend_from_slice(&byte_len.to_le_bytes());
            buf.extend_from_slice(b);
        }
        ValueType::Date => {
            buf.push(TAG_DATE);
            let d = view.get_date().expect("date view");
            buf.extend_from_slice(&d.days().to_le_bytes());
        }
        ValueType::Time => {
            buf.push(TAG_TIME);
            let t = view.get_time().expect("time view");
            write_micros_offset_precision(t.micros(), t.offset(), t.precision(), buf);
        }
        ValueType::Timestamp => {
            buf.push(TAG_TIMESTAMP);
            let t = view.get_timestamp().expect("timestamp view");
            write_micros_offset_precision(t.micros(), t.offset(), t.precision(), buf);
        }
        ValueType::Tuple => write_tuple_via_view(view, depth + 1, graphs, buf)?,
        ValueType::List => {
            write_list_or_bag_via_view(view, TAG_LIST, "list", depth + 1, graphs, buf)?
        }
        ValueType::Bag => write_list_or_bag_via_view(view, TAG_BAG, "bag", depth + 1, graphs, buf)?,
        ValueType::Variant => {
            let prefix = location(field_name);
            return Err(SerializeError::Unsupported(format!(
                "{prefix}: an Ion literal (variant) value cannot be stored yet"
            )));
        }
        ValueType::Json => {
            let item = view
                .get_json()
                .map_err(|e| SerializeError::Unsupported(format!("JSON view: {e}")))?;
            write_json(&item, field_name, buf)?;
        }
        // A type a newer VM adds, which the row format has no tag for
        _ => {
            let prefix = location(field_name);
            return Err(SerializeError::Unsupported(format!(
                "{prefix}: a value of this type cannot be stored"
            )));
        }
    }
    Ok(())
}

/// Write a value of type JSON within the stored caps, [`MAX_JSON_LEN`] and
/// [`MAX_RECURSION_DEPTH`]. The item's depth is its own: it does not add to the depth of the row
/// around it, since the decoder reads the tape without recursing. The caps are checked on the
/// item in place, and its node is copied into the row once.
fn write_json(
    item: &JsonItem,
    field_name: Option<&str>,
    buf: &mut Vec<u8>,
) -> Result<(), SerializeError> {
    let refuse = |why: String| {
        SerializeError::Unsupported(format!(
            "{}: a value of type JSON cannot be stored: {why}",
            location(field_name)
        ))
    };
    let view = item.view();
    let node = view.as_bytes();
    // The stored tape is the version byte and the node
    if node.len() + 1 > MAX_JSON_LEN as usize {
        return Err(refuse(format!("it takes more than {MAX_JSON_LEN} bytes")));
    }
    if json_depth(view) > MAX_RECURSION_DEPTH as usize {
        return Err(refuse(format!(
            "its arrays and objects nest more than {MAX_RECURSION_DEPTH} levels deep"
        )));
    }
    needs_schema(JSON_SCHEMA_VERSION);
    buf.push(TAG_JSON);
    // Safe: the check above bounds the tape to MAX_JSON_LEN (u32).
    buf.extend_from_slice(&((node.len() + 1) as u32).to_le_bytes());
    buf.push(TAPE_VERSION);
    buf.extend_from_slice(node);
    Ok(())
}

/// How many arrays and objects `item` nests, as `JsonBuilder` counts them: a scalar is 0 and
/// `[]` is 1. It keeps its own stack, so depth costs no call stack.
fn json_depth(item: JsonView<'_>) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(item, 0usize)];
    while let Some((v, depth)) = stack.pop() {
        let inner = depth + 1;
        match v.kind() {
            JsonKind::Array => stack.extend(v.elements().map(|e| (e, inner))),
            JsonKind::Object => stack.extend(v.members().map(|(_, m)| (m, inner))),
            _ => continue,
        }
        deepest = deepest.max(inner);
    }
    deepest
}

/// Where a value that cannot be stored is, for an error: `field 'g'` or `top-level value`.
pub(crate) fn location(field_name: Option<&str>) -> String {
    match field_name {
        Some(name) => format!("field '{name}'"),
        None => "top-level value".to_string(),
    }
}

/// A time's or timestamp's payload.
fn write_micros_offset_precision(
    micros: i64,
    offset: partiql_vm::value::Offset,
    precision: u8,
    buf: &mut Vec<u8>,
) {
    buf.extend_from_slice(&micros.to_le_bytes());
    buf.extend_from_slice(&offset.to_bits().to_le_bytes());
    buf.push(precision);
}

/// Encode a runtime tuple (`{...}` literal) reached as `ValueType::Tuple` in a
/// view — distinct from the static `RowShape::Struct` path in [`write_tuple`].
///
/// The count is backpatched after writing the fields: one uniform strategy
/// across all three container kinds, deferring the count to avoid a scratch
/// allocation. A pre-`step_in` count is not reliably available here — a nested
/// tuple's view carries the parent's context, and List/Bag expose no length
/// before stepping in — so we count while writing rather than special-case.
fn write_tuple_via_view(
    view: &mut ValueView<'_>,
    depth: u32,
    graphs: &GraphWrite,
    buf: &mut Vec<u8>,
) -> Result<(), SerializeError> {
    check_encode_depth(depth)?;
    buf.push(TAG_TUPLE);
    // Reserve the field-count slot; backpatched after the fields are written.
    let count_pos = buf.len();
    buf.extend_from_slice(&0u32.to_le_bytes());
    let mut count: u32 = 0;
    // `step_in` fails on an empty tuple; the empty case leaves count 0 with no
    // fields, matching the wire format for a static empty struct.
    if view.step_in().is_ok() {
        loop {
            if count >= MAX_FIELDS_PER_ROW {
                return Err(SerializeError::Unsupported(format!(
                    "tuple has more than MAX_FIELDS_PER_ROW ({MAX_FIELDS_PER_ROW}) fields"
                )));
            }
            let name: &str = view
                .get_field_name()
                .map_err(|e| SerializeError::Unsupported(format!("tuple get_field_name: {e}")))?;
            if name.len() > MAX_NAME_LEN_BYTES as usize {
                return Err(SerializeError::Unsupported(format!(
                    "field '{name}': name length {} bytes exceeds MAX_NAME_LEN_BYTES ({})",
                    name.len(),
                    MAX_NAME_LEN_BYTES
                )));
            }
            // Safe: cap above bounds name length to u32.
            buf.extend_from_slice(&(name.len() as u32).to_le_bytes());
            buf.extend_from_slice(name.as_bytes());
            write_value_from_view(view, Some(name), depth, graphs, buf)?;
            count += 1;
            let has_next = view
                .advance()
                .map_err(|e| SerializeError::Unsupported(format!("tuple advance: {e}")))?;
            if !has_next {
                break;
            }
        }
        view.step_out()
            .map_err(|e| SerializeError::Unsupported(format!("tuple step_out: {e}")))?;
    }
    buf[count_pos..count_pos + 4].copy_from_slice(&count.to_le_bytes());
    Ok(())
}

/// Encode a List or Bag reached in a view. `tag` and `kind` differentiate the
/// two; the body is identical (ordered elements, no field names).
///
/// The count is backpatched after writing the elements: `ValueView` gives no
/// pre-`step_in` length for List/Bag, and deferring avoids a scratch allocation.
fn write_list_or_bag_via_view(
    view: &mut ValueView<'_>,
    tag: u8,
    kind: &'static str,
    depth: u32,
    graphs: &GraphWrite,
    buf: &mut Vec<u8>,
) -> Result<(), SerializeError> {
    check_encode_depth(depth)?;
    buf.push(tag);
    // Reserve the element-count slot; backpatched after the elements are
    // written so we never allocate a scratch buffer to pre-count.
    let count_pos = buf.len();
    buf.extend_from_slice(&0u32.to_le_bytes());
    let mut count: u32 = 0;
    // `step_in` errors on an empty container; an empty list/bag is legal and
    // simply has count 0.
    if view.step_in().is_ok() {
        loop {
            if count >= MAX_CONTAINER_ELEMENTS {
                return Err(SerializeError::Unsupported(format!(
                    "{kind} has more than MAX_CONTAINER_ELEMENTS ({MAX_CONTAINER_ELEMENTS}) elements"
                )));
            }
            write_value_from_view(view, None, depth, graphs, buf)?;
            count += 1;
            let has_next = view
                .advance()
                .map_err(|e| SerializeError::Unsupported(format!("{kind} advance: {e}")))?;
            if !has_next {
                break;
            }
        }
        view.step_out()
            .map_err(|e| SerializeError::Unsupported(format!("{kind} step_out: {e}")))?;
    }
    buf[count_pos..count_pos + 4].copy_from_slice(&count.to_le_bytes());
    Ok(())
}

#[derive(Debug)]
pub enum DeserializeError {
    Truncated,
    UnknownTag(u8),
    InvalidUtf8,
    NameTooLong(u32),
    FieldCountTooLarge(u32),
    InvalidBool(u8),
    BytesTooLong(u32),
    StringTooLong(u32),
    ElementCountTooLarge(u32),
    DepthExceeded(u32),
    /// Reserved tag or `ValueWriter` failure; symmetric to encoder rejection.
    Unsupported(String),
    /// A stored graph that does not decode: why, naming positions and limits only.
    CorruptGraph(String),
    /// Decoding one stored graph passed the budget: its limit.
    GraphWorkExceeded(usize),
    /// A stored graph the statement had already read needs more units than its first read
    /// charged: its bytes changed while the statement was reading it.
    StoredGraphChanged,
    /// A stored value of type JSON whose tape is longer than an item's own cap,
    /// `partiql_json_item::MAX_TAPE_BYTES`.
    JsonTooLong(u32),
    /// A stored value of type JSON whose tape does not validate: why, naming a byte position
    /// only.
    CorruptJson(String),
}

impl std::fmt::Display for DeserializeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeserializeError::Truncated => write!(f, "truncated row payload"),
            DeserializeError::UnknownTag(t) => write!(f, "unknown tag byte: 0x{t:02x}"),
            DeserializeError::InvalidUtf8 => write!(f, "field name is not valid UTF-8"),
            DeserializeError::NameTooLong(n) => {
                write!(
                    f,
                    "field name length {n} exceeds MAX_NAME_LEN_BYTES ({MAX_NAME_LEN_BYTES})"
                )
            }
            DeserializeError::FieldCountTooLarge(n) => {
                write!(
                    f,
                    "tuple field count {n} exceeds MAX_FIELDS_PER_ROW ({MAX_FIELDS_PER_ROW})"
                )
            }
            DeserializeError::InvalidBool(b) => write!(f, "invalid bool payload: 0x{b:02x}"),
            DeserializeError::BytesTooLong(len) => {
                write!(
                    f,
                    "bytes length {len} exceeds MAX_BYTES_LEN ({MAX_BYTES_LEN})"
                )
            }
            DeserializeError::StringTooLong(len) => {
                write!(
                    f,
                    "string length {len} exceeds MAX_STRING_LEN ({MAX_STRING_LEN})"
                )
            }
            DeserializeError::ElementCountTooLarge(n) => {
                write!(
                    f,
                    "container element count {n} exceeds MAX_CONTAINER_ELEMENTS ({MAX_CONTAINER_ELEMENTS})"
                )
            }
            DeserializeError::DepthExceeded(d) => {
                write!(
                    f,
                    "nesting depth {d} exceeds MAX_RECURSION_DEPTH ({MAX_RECURSION_DEPTH})"
                )
            }
            DeserializeError::Unsupported(m) => write!(f, "unsupported: {m}"),
            DeserializeError::CorruptGraph(m) => write!(f, "stored graph is corrupt: {m}"),
            DeserializeError::JsonTooLong(len) => write!(
                f,
                "a value of type JSON of {len} bytes exceeds MAX_TAPE_BYTES ({MAX_TAPE_BYTES})"
            ),
            DeserializeError::CorruptJson(m) => {
                write!(f, "stored value of type JSON is corrupt: {m}")
            }
            // The text of the budget error of graph matching, `max_graph_bindings`
            DeserializeError::GraphWorkExceeded(limit) => write!(
                f,
                "the statement's stored-graph reads passed the limit of {limit} units of graph work \
                 (--max-graph-bindings)"
            ),
            DeserializeError::StoredGraphChanged => write!(
                f,
                "a stored graph changed while the statement was reading it; run the statement again"
            ),
        }
    }
}

impl std::error::Error for DeserializeError {}

/// Decode a scalar-rooted row directly into `target_slot` via `RegisterWriter`.
///
/// # Safety
///
/// Same contract as [`deserialize_row_into`]: `bytes` must outlive every
/// arena reset that touches `target_slot`. Reachable only when the row's
/// first byte is a scalar tag (not `is_container_tag`); container roots use the
/// `ValueWriter` frame-stack path in `deserialize_row_into`.
unsafe fn decode_top_scalar_into(
    bytes: &[u8],
    writer: &mut partiql_vm::source::RegisterWriter<'_, '_>,
    target_slot: u16,
) -> Result<(), DeserializeError> {
    let mut cursor = 0usize;
    let tag = take_byte(bytes, &mut cursor)?;
    // Safety: see this fn's # Safety block; contract is delegated to the helper.
    let scalar = unsafe { decode_scalar_payload(tag, bytes, &mut cursor)? };
    match scalar {
        Scalar::Null => writer.write_null(target_slot).map_err(io_err)?,
        Scalar::Missing => writer.write_missing(target_slot).map_err(io_err)?,
        Scalar::Bool(v) => writer.write_bool(target_slot, v).map_err(io_err)?,
        Scalar::I64(v) => writer.write_i64(target_slot, v).map_err(io_err)?,
        Scalar::F64(v) => writer.write_f64(target_slot, v).map_err(io_err)?,
        Scalar::Decimal(d) => writer.write_decimal(target_slot, d).map_err(io_err)?,
        Scalar::Str(s) => writer.write_str(target_slot, s).map_err(io_err)?,
        Scalar::Bytes(b) => writer.write_bytes(target_slot, b).map_err(io_err)?,
        Scalar::Date(d) => writer.write_date(target_slot, d).map_err(io_err)?,
        Scalar::Time(t) => writer.write_time(target_slot, t).map_err(io_err)?,
        Scalar::Timestamp(t) => writer.write_timestamp(target_slot, t).map_err(io_err)?,
        Scalar::Json(item) => writer.write_json(target_slot, &item).map_err(io_err)?,
    }
    if cursor != bytes.len() {
        return Err(DeserializeError::Unsupported(format!(
            "trailing bytes after scalar-root row: {} of {} consumed",
            cursor,
            bytes.len()
        )));
    }
    Ok(())
}

/// Decode one row of the tagged-union wire format into `writer`'s `target_slot`.
///
/// # Safety
///
/// `bytes` must outlive every arena reset that touches `target_slot`'s
/// register. In practice the caller (a `DataSource::next_row`
/// implementation) must hold the backing row buffer for the duration
/// of the scan. Violating this precondition causes use-after-free of
/// the string and byte slices written into the engine's arena via the
/// lifetime extensions inside `decode_scalar_payload` and `decode_tagged_into`.
///
/// String UTF-8 validity is checked inline by `take_str` as each
/// string is read; no pre-pass is required.
///
/// Decoding a stored graph charges `graphs`' budget. `origin` is where the row is stored, if
/// known, so that its graphs are charged once per statement and can be cached.
pub unsafe fn deserialize_row_into(
    bytes: &[u8],
    writer: &mut partiql_vm::source::RegisterWriter<'_, '_>,
    target_slot: u16,
    graphs: &GraphRead,
    origin: Option<RowOrigin<'_>>,
) -> Result<(), DeserializeError> {
    if bytes.is_empty() {
        return Err(DeserializeError::Truncated);
    }
    // Container-rooted rows use the ValueWriter frame-stack path. Scalar-rooted
    // rows write straight to the register (a bare scalar has no frame for
    // ValueWriter::put_*).
    if bytes[0] == TAG_GRAPH {
        let mut cursor = 1usize;
        let graph = crate::graph_codec::read_graph(bytes, &mut cursor, 0, graphs, origin)?;
        if cursor != bytes.len() {
            return Err(DeserializeError::Unsupported(format!(
                "trailing bytes after row decode: {} of {} consumed",
                cursor,
                bytes.len()
            )));
        }
        writer
            .write_graph(target_slot, graph)
            .map_err(|e| DeserializeError::Unsupported(format!("write_graph: {e}")))?;
    } else if is_container_tag(bytes[0]) {
        let mut cursor = 0usize;
        let mut vw = writer.value_writer(target_slot).map_err(|e| {
            DeserializeError::Unsupported(format!("value_writer({target_slot}): {e}"))
        })?;
        decode_tagged_into(&mut vw, bytes, &mut cursor, 0, graphs, origin)?;
        if cursor != bytes.len() {
            return Err(DeserializeError::Unsupported(format!(
                "trailing bytes after row decode: {} of {} consumed",
                cursor,
                bytes.len()
            )));
        }
        vw.finish()
            .map_err(|e| DeserializeError::Unsupported(format!("finish: {e}")))?;
    } else {
        // Safety: same contract as this function's # Safety block.
        unsafe { decode_top_scalar_into(bytes, writer, target_slot)? };
    }
    Ok(())
}

/// A decoded scalar value. `Str`/`Bytes` borrow from the source buffer.
pub(crate) enum Scalar<'a> {
    Null,
    Missing,
    Bool(bool),
    I64(i64),
    F64(f64),
    Decimal(rust_decimal::Decimal),
    Str(&'a str),
    Bytes(&'a [u8]),
    Date(partiql_vm::value::Date),
    Time(partiql_vm::value::Time),
    Timestamp(partiql_vm::value::Timestamp),
    /// A value of type JSON, validated and copied out of the row.
    Json(JsonItem),
}

/// [`decode_scalar`] for a value that is written into the engine's arena.
///
/// # Safety
///
/// The `Str`/`Bytes` variants carry borrows extended to an unbounded arena
/// lifetime. See [`deserialize_row_into`]'s `# Safety` block: `bytes` must
/// outlive every arena reset that touches the register the value is written
/// into.
#[inline]
pub(crate) unsafe fn decode_scalar_payload<'a>(
    tag: u8,
    bytes: &[u8],
    cursor: &mut usize,
) -> Result<Scalar<'a>, DeserializeError> {
    Ok(match decode_scalar(tag, bytes, cursor)? {
        // Safety: see `deserialize_row_into`'s # Safety block.
        Scalar::Str(s) => Scalar::Str(unsafe { extend_to_arena_lifetime(s) }),
        // Safety: see `deserialize_row_into`'s # Safety block.
        Scalar::Bytes(b) => Scalar::Bytes(unsafe { extend_bytes_to_arena_lifetime(b) }),
        Scalar::Null => Scalar::Null,
        Scalar::Missing => Scalar::Missing,
        Scalar::Bool(v) => Scalar::Bool(v),
        Scalar::I64(v) => Scalar::I64(v),
        Scalar::F64(v) => Scalar::F64(v),
        Scalar::Decimal(v) => Scalar::Decimal(v),
        Scalar::Date(v) => Scalar::Date(v),
        Scalar::Time(v) => Scalar::Time(v),
        Scalar::Timestamp(v) => Scalar::Timestamp(v),
        Scalar::Json(v) => Scalar::Json(v),
    })
}

/// Decode the payload for a single scalar `tag`, advancing `cursor`. The
/// single source of truth for scalar reads, shared by the register-root path
/// (`decode_top_scalar_into`), the `ValueWriter` frame path
/// (`decode_tagged_into`) and the rows of a property graph: they must decode
/// byte-identically forever, so the reads live here once. An unknown scalar
/// tag yields `UnknownTag`.
#[inline]
pub(crate) fn decode_scalar<'b>(
    tag: u8,
    bytes: &'b [u8],
    cursor: &mut usize,
) -> Result<Scalar<'b>, DeserializeError> {
    let scalar = match tag {
        TAG_NULL => Scalar::Null,
        TAG_MISSING => Scalar::Missing,
        TAG_BOOL => {
            let b = take_byte(bytes, cursor)?;
            match b {
                0x00 => Scalar::Bool(false),
                0x01 => Scalar::Bool(true),
                _ => return Err(DeserializeError::InvalidBool(b)),
            }
        }
        TAG_INTEGER => Scalar::I64(i64::from_le_bytes(take_array::<8>(bytes, cursor)?)),
        TAG_FLOAT => Scalar::F64(f64::from_le_bytes(take_array::<8>(bytes, cursor)?)),
        TAG_DECIMAL => {
            let scale = i32::from_le_bytes(take_array::<4>(bytes, cursor)?);
            let mantissa = i128::from_le_bytes(take_array::<16>(bytes, cursor)?);
            let scale_u32 = u32::try_from(scale).map_err(|_| {
                DeserializeError::Unsupported(format!("negative decimal scale {scale}"))
            })?;
            let d = rust_decimal::Decimal::try_from_i128_with_scale(mantissa, scale_u32)
                .map_err(|e| DeserializeError::Unsupported(format!("invalid decimal: {e}")))?;
            Scalar::Decimal(d)
        }
        TAG_STRING => {
            let len = u32::from_le_bytes(take_array::<4>(bytes, cursor)?);
            if len > MAX_STRING_LEN {
                return Err(DeserializeError::StringTooLong(len));
            }
            Scalar::Str(take_str(bytes, cursor, len)?)
        }
        TAG_BYTES => {
            let len = u32::from_le_bytes(take_array::<4>(bytes, cursor)?);
            if len > MAX_BYTES_LEN {
                return Err(DeserializeError::BytesTooLong(len));
            }
            Scalar::Bytes(take_bytes(bytes, cursor, len)?)
        }
        TAG_DATE => {
            let days = i32::from_le_bytes(take_array::<4>(bytes, cursor)?);
            Scalar::Date(
                partiql_vm::value::Date::from_days(days)
                    .ok_or_else(|| DeserializeError::Unsupported(format!("invalid date {days}")))?,
            )
        }
        TAG_TIME => {
            let (micros, offset, precision) = take_micros_offset_precision(bytes, cursor)?;
            Scalar::Time(
                partiql_vm::value::Time::from_parts(micros, offset, precision).ok_or_else(
                    || DeserializeError::Unsupported(format!("invalid time {micros}")),
                )?,
            )
        }
        TAG_TIMESTAMP => {
            let (micros, offset, precision) = take_micros_offset_precision(bytes, cursor)?;
            Scalar::Timestamp(
                partiql_vm::value::Timestamp::from_parts(micros, offset, precision).ok_or_else(
                    || DeserializeError::Unsupported(format!("invalid timestamp {micros}")),
                )?,
            )
        }
        TAG_JSON => {
            let len = u32::from_le_bytes(take_array::<4>(bytes, cursor)?);
            // The item's own cap, not the encoder's smaller MAX_JSON_LEN, so a later pqlite may
            // store larger items in the same schema version
            if len as usize > MAX_TAPE_BYTES {
                return Err(DeserializeError::JsonTooLong(len));
            }
            let stored = take_bytes(bytes, cursor, len)?;
            // Validated in one pass; the depth may be up to the item's own cap, past the
            // encoder's, so the decoder stays the more lenient side
            let item = JsonItem::from_stored(stored)
                .map_err(|e| DeserializeError::CorruptJson(e.to_string()))?;
            Scalar::Json(item)
        }
        t => return Err(DeserializeError::UnknownTag(t)),
    };
    Ok(scalar)
}

/// A time's or timestamp's payload.
fn take_micros_offset_precision(
    bytes: &[u8],
    cursor: &mut usize,
) -> Result<(i64, partiql_vm::value::Offset, u8), DeserializeError> {
    let micros = i64::from_le_bytes(take_array::<8>(bytes, cursor)?);
    let bits = i16::from_le_bytes(take_array::<2>(bytes, cursor)?);
    let offset = partiql_vm::value::Offset::from_bits(bits)
        .ok_or_else(|| DeserializeError::Unsupported(format!("invalid offset {bits}")))?;
    let precision = take_byte(bytes, cursor)?;
    Ok((micros, offset, precision))
}

fn decode_tagged_into(
    vw: &mut partiql_vm::source::ValueWriter<'_, '_>,
    bytes: &[u8],
    cursor: &mut usize,
    depth: u32,
    graphs: &GraphRead,
    origin: Option<RowOrigin<'_>>,
) -> Result<(), DeserializeError> {
    if depth > MAX_RECURSION_DEPTH {
        return Err(DeserializeError::DepthExceeded(depth));
    }
    let tag = take_byte(bytes, cursor)?;
    match tag {
        TAG_TUPLE => {
            let field_count = u32::from_le_bytes(take_array::<4>(bytes, cursor)?);
            if field_count > MAX_FIELDS_PER_ROW {
                return Err(DeserializeError::FieldCountTooLarge(field_count));
            }
            vw.step_in_tuple().map_err(io_err)?;
            for _ in 0..field_count {
                let name_len = u32::from_le_bytes(take_array::<4>(bytes, cursor)?);
                if name_len > MAX_NAME_LEN_BYTES {
                    return Err(DeserializeError::NameTooLong(name_len));
                }
                let name = take_str(bytes, cursor, name_len)?;
                // Safety: see `deserialize_row_into`'s # Safety block.
                let name_ext: &str = unsafe { extend_to_arena_lifetime(name) };
                vw.put_field_name(name_ext).map_err(io_err)?;
                decode_tagged_into(vw, bytes, cursor, depth + 1, graphs, origin)?;
            }
            vw.step_out().map_err(io_err)?;
        }
        // List and bag share an identical wire layout and decode loop; only the
        // frame kind differs, mirroring the unified `write_list_or_bag_via_view`
        // on the encode side.
        TAG_LIST | TAG_BAG => {
            let count = u32::from_le_bytes(take_array::<4>(bytes, cursor)?);
            if count > MAX_CONTAINER_ELEMENTS {
                return Err(DeserializeError::ElementCountTooLarge(count));
            }
            if tag == TAG_LIST {
                vw.step_in_list().map_err(io_err)?;
            } else {
                vw.step_in_bag().map_err(io_err)?;
            }
            for _ in 0..count {
                decode_tagged_into(vw, bytes, cursor, depth + 1, graphs, origin)?;
            }
            vw.step_out().map_err(io_err)?;
        }
        TAG_GRAPH => {
            let graph = crate::graph_codec::read_graph(bytes, cursor, depth, graphs, origin)?;
            vw.put_graph(graph).map_err(io_err)?;
        }
        _ => {
            // Safety: decode_tagged_into is only reached from deserialize_row_into,
            // which upholds the # Safety contract; delegated to the helper.
            let scalar = unsafe { decode_scalar_payload(tag, bytes, cursor)? };
            match scalar {
                Scalar::Null => vw.put_null().map_err(io_err)?,
                Scalar::Missing => vw.put_missing().map_err(io_err)?,
                Scalar::Bool(v) => vw.put_bool(v).map_err(io_err)?,
                Scalar::I64(v) => vw.put_i64(v).map_err(io_err)?,
                Scalar::F64(v) => vw.put_f64(v).map_err(io_err)?,
                Scalar::Decimal(d) => vw.put_decimal(d).map_err(io_err)?,
                Scalar::Str(s) => vw.put_str(s).map_err(io_err)?,
                Scalar::Bytes(b) => vw.put_bytes(b).map_err(io_err)?,
                Scalar::Date(d) => vw.put_date(d).map_err(io_err)?,
                Scalar::Time(t) => vw.put_time(t).map_err(io_err)?,
                Scalar::Timestamp(t) => vw.put_timestamp(t).map_err(io_err)?,
                Scalar::Json(item) => vw.put_json(&item).map_err(io_err)?,
            }
        }
    }
    Ok(())
}

#[inline]
pub(crate) fn take_byte(bytes: &[u8], cursor: &mut usize) -> Result<u8, DeserializeError> {
    let b = *bytes.get(*cursor).ok_or(DeserializeError::Truncated)?;
    *cursor += 1;
    Ok(b)
}

#[inline]
pub(crate) fn take_array<const N: usize>(
    bytes: &[u8],
    cursor: &mut usize,
) -> Result<[u8; N], DeserializeError> {
    let end = cursor.checked_add(N).ok_or(DeserializeError::Truncated)?;
    let slice = bytes.get(*cursor..end).ok_or(DeserializeError::Truncated)?;
    let arr = <[u8; N]>::try_from(slice).expect("slice is exactly N bytes");
    *cursor = end;
    Ok(arr)
}

#[inline]
pub(crate) fn take_str<'b>(
    bytes: &'b [u8],
    cursor: &mut usize,
    len: u32,
) -> Result<&'b str, DeserializeError> {
    let len = len as usize;
    let end = cursor.checked_add(len).ok_or(DeserializeError::Truncated)?;
    let slice = bytes.get(*cursor..end).ok_or(DeserializeError::Truncated)?;
    let s = std::str::from_utf8(slice).map_err(|_| DeserializeError::InvalidUtf8)?;
    *cursor = end;
    Ok(s)
}

#[inline]
fn take_bytes<'b>(
    bytes: &'b [u8],
    cursor: &mut usize,
    len: u32,
) -> Result<&'b [u8], DeserializeError> {
    let end = cursor
        .checked_add(len as usize)
        .ok_or(DeserializeError::Truncated)?;
    let slice = bytes.get(*cursor..end).ok_or(DeserializeError::Truncated)?;
    *cursor = end;
    Ok(slice)
}

/// Extends `s`'s lifetime to match the arena's. Caller must ensure the
/// backing buffer outlives every arena reset that touches the register
/// the string is written into — see [`deserialize_row_into`]'s
/// `# Safety` contract for the call-site invariant.
///
/// The output lifetime `'out` is unrelated to the input lifetime to
/// permit the arena-lifetime borrow `put_str` / `put_field_name` require.
///
/// # Safety
///
/// See [`deserialize_row_into`].
#[inline]
unsafe fn extend_to_arena_lifetime<'out>(s: &str) -> &'out str {
    // SAFETY: caller upholds the precondition documented on
    // deserialize_row_into.
    unsafe { &*(s as *const str) }
}

/// Extends `b`'s lifetime to match the arena's. Sibling of
/// [`extend_to_arena_lifetime`] for `&[u8]`: the caller must uphold the same
/// backing-buffer-outlives-arena-reset invariant.
///
/// The output lifetime `'out` is unrelated to the input lifetime to permit
/// the arena-lifetime borrow `put_bytes` requires.
///
/// # Safety
///
/// See [`deserialize_row_into`].
#[inline]
unsafe fn extend_bytes_to_arena_lifetime<'out>(b: &[u8]) -> &'out [u8] {
    // SAFETY: caller upholds the precondition documented on
    // deserialize_row_into.
    unsafe { &*(b as *const [u8]) }
}

#[inline]
fn io_err(e: partiql_vm::EngineError) -> DeserializeError {
    DeserializeError::Unsupported(format!("writer error: {e}"))
}

// `RegisterWriter::new` and `ValueRef` are `pub(crate)` in `partiql-eval`, so
// round-trip unit tests must run as integration tests. Tests below cover the
// byte-reader helpers and the `DeserializeError` surface.
#[cfg(test)]
mod deserialize_tests {
    use super::*;

    #[test]
    fn take_byte_advances_cursor_on_success() {
        let mut cursor = 0usize;
        let b = take_byte(&[0x42, 0xAA], &mut cursor).unwrap();
        assert_eq!(b, 0x42);
        assert_eq!(cursor, 1);
    }

    #[test]
    fn take_byte_truncated_on_empty() {
        let mut cursor = 0usize;
        let res = take_byte(&[], &mut cursor);
        assert!(matches!(res, Err(DeserializeError::Truncated)));
        assert_eq!(cursor, 0, "cursor must not advance on error");
    }

    #[test]
    fn take_array_reads_le_i64() {
        // 42 as little-endian i64
        let bytes = 42i64.to_le_bytes();
        let mut cursor = 0usize;
        let arr = take_array::<8>(&bytes, &mut cursor).unwrap();
        assert_eq!(i64::from_le_bytes(arr), 42);
        assert_eq!(cursor, 8);
    }

    #[test]
    fn take_array_truncated_when_short() {
        let bytes = [0x01, 0x02, 0x03];
        let mut cursor = 0usize;
        let res = take_array::<8>(&bytes, &mut cursor);
        assert!(matches!(res, Err(DeserializeError::Truncated)));
    }

    #[test]
    fn take_str_returns_utf8_slice() {
        let bytes = b"hello";
        let mut cursor = 0usize;
        let s = take_str(bytes, &mut cursor, 5).unwrap();
        assert_eq!(s, "hello");
        assert_eq!(cursor, 5);
    }

    #[test]
    fn take_str_invalid_utf8_returns_invalid_utf8() {
        // 0xFF is not valid UTF-8 leading byte.
        let bytes = [0xFFu8];
        let mut cursor = 0usize;
        let res = take_str(&bytes, &mut cursor, 1);
        assert!(matches!(res, Err(DeserializeError::InvalidUtf8)));
    }

    #[test]
    fn take_str_truncated_when_shorter_than_len() {
        let bytes = b"hi";
        let mut cursor = 0usize;
        let res = take_str(bytes, &mut cursor, 10);
        assert!(matches!(res, Err(DeserializeError::Truncated)));
    }

    #[test]
    fn display_renders_each_variant() {
        assert_eq!(
            format!("{}", DeserializeError::Truncated),
            "truncated row payload"
        );
        assert_eq!(
            format!("{}", DeserializeError::UnknownTag(0xFE)),
            "unknown tag byte: 0xfe"
        );
        assert_eq!(
            format!("{}", DeserializeError::InvalidUtf8),
            "field name is not valid UTF-8"
        );
        assert!(
            format!("{}", DeserializeError::NameTooLong(99)).starts_with("field name length 99")
        );
        assert!(format!("{}", DeserializeError::FieldCountTooLarge(2048))
            .starts_with("tuple field count 2048"));
        assert_eq!(
            format!("{}", DeserializeError::InvalidBool(0x7F)),
            "invalid bool payload: 0x7f"
        );
        assert_eq!(
            format!("{}", DeserializeError::BytesTooLong(3000)),
            "bytes length 3000 exceeds MAX_BYTES_LEN (1048576)"
        );
        assert_eq!(
            format!("{}", DeserializeError::StringTooLong(4096)),
            "string length 4096 exceeds MAX_STRING_LEN (1048576)"
        );
        assert_eq!(
            format!("{}", DeserializeError::ElementCountTooLarge(99999)),
            "container element count 99999 exceeds MAX_CONTAINER_ELEMENTS (65536)"
        );
        assert_eq!(
            format!("{}", DeserializeError::DepthExceeded(200)),
            "nesting depth 200 exceeds MAX_RECURSION_DEPTH (128)"
        );
        assert_eq!(
            format!("{}", DeserializeError::Unsupported("x".to_string())),
            "unsupported: x"
        );
    }
}

#[cfg(test)]
mod json_tag_tests {
    use super::*;
    use partiql_json_item::{JsonBuilder, MAX_DEPTH};

    /// A `TAG_JSON` payload of `stored`, with its length.
    fn payload(stored: &[u8]) -> Vec<u8> {
        let mut bytes = (stored.len() as u32).to_le_bytes().to_vec();
        bytes.extend_from_slice(stored);
        bytes
    }

    fn decode(bytes: &[u8]) -> Result<JsonItem, DeserializeError> {
        let mut cursor = 0usize;
        // Safety: the item is copied out, and nothing borrows `bytes`
        match unsafe { decode_scalar_payload(TAG_JSON, bytes, &mut cursor)? } {
            Scalar::Json(item) => {
                assert_eq!(cursor, bytes.len());
                Ok(item)
            }
            _ => panic!("not an item"),
        }
    }

    #[test]
    fn a_stored_tape_round_trips() {
        let mut b = JsonBuilder::new();
        b.begin_array().unwrap();
        b.int(1).unwrap();
        b.null().unwrap();
        b.end().unwrap();
        let item = b.finish().unwrap();
        let mut buf = Vec::new();
        take_schema();
        write_json(&item, Some("j"), &mut buf).unwrap();
        assert_eq!(take_schema(), JSON_SCHEMA_VERSION);
        assert_eq!(buf[0], TAG_JSON);
        assert_eq!(decode(&buf[1..]).unwrap(), item);
    }

    /// A corrupt payload is an error that names a byte position, never an item or a panic.
    #[test]
    fn corrupt_payloads_are_errors() {
        // SQL/JSON null, then a stray byte
        let err = decode(&payload(&[TAPE_VERSION, 0x01, 0x01])).unwrap_err();
        assert!(matches!(err, DeserializeError::CorruptJson(_)), "{err}");
        assert!(
            err.to_string()
                .starts_with("stored value of type JSON is corrupt: invalid tape at byte"),
            "{err}"
        );
        let err = decode(&payload(&[TAPE_VERSION + 1, 0x01])).unwrap_err();
        assert!(matches!(err, DeserializeError::CorruptJson(_)), "{err}");
        let err = decode(&payload(&[])).unwrap_err();
        assert!(matches!(err, DeserializeError::CorruptJson(_)), "{err}");
        // The length says more than the row holds
        let mut short = payload(&[TAPE_VERSION, 0x01]);
        short.pop();
        assert!(matches!(decode(&short), Err(DeserializeError::Truncated)));
        // Past the item's own cap; the encoder's smaller cap is not checked here
        let err = decode(&(MAX_TAPE_BYTES as u32 + 1).to_le_bytes()).unwrap_err();
        assert!(matches!(err, DeserializeError::JsonTooLong(_)));
        assert_eq!(
            err.to_string(),
            "a value of type JSON of 268435457 bytes exceeds MAX_TAPE_BYTES (268435456)"
        );
        // Past the encoder's cap but within the item's, a valid tape reads
        let big = "x".repeat(MAX_JSON_LEN as usize);
        let mut b = JsonBuilder::new();
        b.string(&big).unwrap();
        let item = b.finish().unwrap();
        assert_eq!(decode(&payload(&item.to_stored())).unwrap(), item);
    }

    /// The decoder is the more lenient side: it reads an item deeper than the encoder stores.
    #[test]
    fn the_encoder_is_stricter_than_the_decoder() {
        let nested = |n: usize| {
            let mut b = JsonBuilder::new();
            for _ in 0..n {
                b.begin_array().unwrap();
            }
            for _ in 0..n {
                b.end().unwrap();
            }
            b.finish().unwrap()
        };
        let mut buf = Vec::new();
        write_json(&nested(MAX_RECURSION_DEPTH as usize), None, &mut buf).unwrap();
        let err = write_json(&nested(MAX_RECURSION_DEPTH as usize + 1), None, &mut buf)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("top-level value: a value of type JSON cannot be stored: its arrays"),
            "{err}"
        );
        let deep = nested(MAX_DEPTH);
        assert_eq!(decode(&payload(&deep.to_stored())).unwrap(), deep);
    }
}

#[cfg(test)]
mod name_row_tests {
    use super::*;

    #[test]
    fn serialize_name_row_single_element_exact_bytes() {
        let mut buf = Vec::new();
        serialize_name_row(&["foo"], &mut buf).unwrap();
        let expected: Vec<u8> = vec![
            TAG_TUPLE, 0x01, 0x00, 0x00, 0x00, // field_count = 1
            0x04, 0x00, 0x00, 0x00, // name_len = 4
            b'n', b'a', b'm', b'e', TAG_LIST, 0x01, 0x00, 0x00, 0x00, // element_count = 1
            TAG_STRING, 0x03, 0x00, 0x00, 0x00, // str_len = 3
            b'f', b'o', b'o',
        ];
        assert_eq!(buf, expected);
    }

    #[test]
    fn serialize_name_row_multi_element_forward_compat() {
        let mut buf = Vec::new();
        serialize_name_row(&["a", "bb"], &mut buf).unwrap();
        let expected: Vec<u8> = vec![
            TAG_TUPLE, 0x01, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, b'n', b'a', b'm', b'e',
            TAG_LIST, 0x02, 0x00, 0x00, 0x00, TAG_STRING, 0x01, 0x00, 0x00, 0x00, b'a', TAG_STRING,
            0x02, 0x00, 0x00, 0x00, b'b', b'b',
        ];
        assert_eq!(buf, expected);
    }

    #[test]
    fn serialize_name_row_clears_buf_on_entry() {
        let mut buf = vec![0xFF, 0xFF];
        serialize_name_row(&["x"], &mut buf).unwrap();
        assert_eq!(buf[0], TAG_TUPLE, "buf must be cleared before writing");
    }

    #[test]
    fn serialize_name_row_empty_elements_is_empty_list() {
        let mut buf = Vec::new();
        serialize_name_row(&[], &mut buf).unwrap();
        // { name: [] } — TAG_TUPLE, field_count=1, name_len=4, "name", TAG_LIST, count=0.
        let expected: Vec<u8> = vec![
            TAG_TUPLE, 0x01, 0x00, 0x00, 0x00, // field_count = 1
            0x04, 0x00, 0x00, 0x00, // name_len = 4
            b'n', b'a', b'm', b'e', TAG_LIST, 0x00, 0x00, 0x00, 0x00, // element_count = 0
        ];
        assert_eq!(buf, expected);
    }
}
