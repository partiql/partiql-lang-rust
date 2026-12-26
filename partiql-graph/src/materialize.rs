//! Building the pure property graph of a [`PropertyGraphDef`] from the rows of its element
//! tables (SQL/PGQ §9.5).
//!
//! The engine evaluates each element table's plan and gives the rows to a [`Materializer`], one
//! element table at a time. Each row becomes one vertex or one edge.
//!
//! # Keys
//!
//! Two keys are the same when their components are equal. Numbers compare by `PartiQL`'s `eqg`:
//! `1`, `1.0` and `1e0` are one key. Datetimes compare by their instant, so a date equals the
//! timestamp at its midnight, and a value without a time zone is taken as UTC, since a session
//! has no time zone. The engines' `=` does not do that yet: there a date never equals a
//! timestamp, nor a value with a time zone one without. A time never equals a date or a
//! timestamp.
//!
//! The standard only needs a key to identify a row. Here a key also makes the element's id, so
//! two rows of one element table with the same key are an error. An edge then matches at most one
//! vertex, and SQLSTATE 22G0K (more than one match) cannot occur.
//!
//! # Errors
//!
//! A message names the graph, the element table and the number of the row, and never holds data
//! of the row.

use partiql_common::quote::quoted_name;
use partiql_logical::{EdgeEndDef, ElementTableDef, PropertyGraphDef};
use partiql_value::{
    BindingsName, DateTime, EdgeDirection, GNodeId, Graph, List, SimpleGraph, TopologyBuilder,
    Tuple, Value,
};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use thiserror::Error;

/// The longest element id, in bytes. An id holds its row's whole key, so a limit keeps long key
/// strings from being copied into every id and edge end.
const MAX_ID_BYTES: usize = 4096;

/// The bytes of text and binary data that cost one unit of graph work. Below this, a value's own
/// unit covers it.
pub const TEXT_BYTES_PER_UNIT: usize = 64;

/// "Null value not allowed" (SQL:2023 Part 2 §24.1).
const NULL_NOT_ALLOWED: &str = "22004";
/// "Data exception", with no subclass.
const DATA_EXCEPTION: &str = "22000";
/// "Incomplete edge" (SQL/PGQ §13.1).
const INCOMPLETE_EDGE: &str = "22G0L";

/// Why a property graph cannot be built from its tables.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MaterializeError {
    /// The tables' data does not make a graph.
    #[error("{sqlstate}: {message}")]
    Data {
        sqlstate: &'static str,
        message: String,
    },
    /// The statement has no graph work left for the graph.
    #[error("the graph work limit was reached")]
    LimitExceeded,
    /// The engine gave rows that do not fit the definition.
    #[error("invalid property graph rows: {0}")]
    InvalidRows(&'static str),
}

/// The vertices of one vertex table.
#[derive(Default)]
struct Vertices {
    by_key: HashMap<List, GNodeId>,
    /// How many vertices the tables before it have. A table's rows are its vertices, in order.
    before: usize,
}

/// What is wrong with a row of an element table. Rows and their numbers start at 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowError {
    /// It has the key of the row `first`.
    SameKey { first: u64 },
    /// The `KEY` column at this position is NULL or MISSING.
    NoKey { column: usize },
    /// An edge matches no vertex at its source (0) or its destination (1), because the key there is
    /// NULL or MISSING, or not. `rows` counts the table's edges that match no vertex.
    NoVertex { end: usize, absent: bool, rows: u64 },
}

/// The error of the graph `def` for `row` of its element table `table`, the vertex tables first.
pub fn row_error(
    def: &PropertyGraphDef,
    table: usize,
    row: u64,
    error: RowError,
) -> MaterializeError {
    let Some(table) = table_at(def, table) else {
        return MaterializeError::InvalidRows("a row after the last table");
    };
    let name = table_name(table);
    let (sqlstate, message) = match error {
        RowError::SameKey { first } => {
            let message = format!(
                "rows {first} and {row} of {name} have the same KEY: element ids come from keys, \
                 so keys must be unique"
            );
            (DATA_EXCEPTION, message)
        }
        RowError::NoKey { column } => {
            let column = table
                .key
                .get(column)
                .map_or_else(String::new, |c| quoted_name(c));
            let message = format!("row {row} of {name} has a NULL or MISSING KEY column {column}");
            (NULL_NOT_ALLOWED, message)
        }
        RowError::NoVertex { end, absent, rows } => {
            let which = if end == 0 { "source" } else { "destination" };
            let end = table.ends.as_ref().and_then(|ends| ends.get(end));
            let vertices = end.and_then(|end| def.vertex_tables.get(end.vertex_table));
            let vertices = vertices.map_or_else(String::new, |t| quoted_name(&t.alias));
            let mut message = match absent {
                true => format!(
                    "row {row} of {name} has a NULL or MISSING {which} key, so it matches no row \
                     of vertex table {vertices}"
                ),
                false => format!(
                    "row {row} of {name} has a {which} key that matches no row of vertex table \
                     {vertices}"
                ),
            };
            if rows > 1 {
                let _ = write!(message, "; {rows} rows of the table match no vertex");
            }
            (INCOMPLETE_EDGE, message)
        }
    };
    data_error(def, sqlstate, message)
}

/// The element table at a position, the vertex tables first.
fn table_at(def: &PropertyGraphDef, table: usize) -> Option<&ElementTableDef> {
    match table.checked_sub(def.vertex_tables.len()) {
        None => def.vertex_tables.get(table),
        Some(edges) => def.edge_tables.get(edges),
    }
}

/// `table` in a message, such as `vertex table "person"`.
fn table_name(table: &ElementTableDef) -> String {
    let kind = match table.ends {
        None => "vertex",
        Some(_) => "edge",
    };
    format!("{kind} table {}", quoted_name(&table.alias))
}

fn data_error(def: &PropertyGraphDef, sqlstate: &'static str, message: String) -> MaterializeError {
    let (BindingsName::CaseSensitive(name) | BindingsName::CaseInsensitive(name)) = &def.name
    else {
        return MaterializeError::InvalidRows("the graph has no name");
    };
    MaterializeError::Data {
        sqlstate,
        message: format!("property graph {}: {message}", quoted_name(name)),
    }
}

/// Builds one property graph from the rows of its element tables. Feed it the rows of
/// [`Materializer::current`] with [`Materializer::row`] and end each table with
/// [`Materializer::end_table`], until there is no current table.
pub struct Materializer<'a> {
    def: &'a PropertyGraphDef,
    /// Spends units of the statement's graph work, and returns whether it had them.
    charge: &'a dyn Fn(usize) -> bool,
    /// It gets every element's id, which are distinct, since aliases and keys are.
    topology: TopologyBuilder,
    /// One for each element.
    payloads: Vec<Option<Value>>,
    /// The vertex tables so far.
    vertices: Vec<Vertices>,
    /// The keys of the current edge table, with the number of each one's row.
    edges: HashMap<List, u64>,
    /// The first edge of the current table that matches no vertex, and what is wrong with it.
    unmatched: Option<(u64, RowError)>,
    /// The current table's position, the vertex tables first.
    table: usize,
    /// The number of rows of the current table so far.
    row: u64,
}

impl std::fmt::Debug for Materializer<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Materializer")
            .field("table", &self.table)
            .field("row", &self.row)
            .finish_non_exhaustive()
    }
}

impl<'a> Materializer<'a> {
    /// `charge` spends the statement's graph work and returns whether it had the units. Each
    /// vertex and edge costs two units, one for its properties' tuple. Each property value costs
    /// one, nested values included, and so do each attribute that `EXCEPT` leaves out and each
    /// full 64 bytes of text of an element: its strings, attribute names and ids.
    pub fn new(def: &'a PropertyGraphDef, charge: &'a dyn Fn(usize) -> bool) -> Self {
        let mut materializer = Materializer {
            def,
            charge,
            topology: TopologyBuilder::new(),
            payloads: vec![],
            vertices: vec![],
            edges: HashMap::new(),
            unmatched: None,
            table: 0,
            row: 0,
        };
        materializer.start_table();
        materializer
    }

    /// Makes room for the elements of the current table, if there is one.
    fn start_table(&mut self) {
        let Some(table) = self.current() else {
            return;
        };
        self.topology.table(&table.labels);
        if self.table < self.def.vertex_tables.len() {
            self.vertices.push(Vertices {
                by_key: HashMap::new(),
                before: self.topology.node_count(),
            });
        }
    }

    /// The element table whose rows come next, or `None` when every table has ended.
    pub fn current(&self) -> Option<&'a ElementTableDef> {
        table_at(self.def, self.table)
    }

    /// The number of columns of a row of `table`.
    pub fn columns(table: &ElementTableDef) -> usize {
        let ends = table.ends.iter().flatten();
        1 + table.key.len() + ends.map(|e| e.key.len()).sum::<usize>() + table.properties.len()
    }

    /// Adds the element of the current table's next row, which has the columns that
    /// [`ElementTableDef`] lists.
    pub fn row(&mut self, columns: Vec<Value>) -> Result<(), MaterializeError> {
        let Some(table) = self.current() else {
            return Err(MaterializeError::InvalidRows("a row after the last table"));
        };
        if columns.len() != Self::columns(table) {
            return Err(MaterializeError::InvalidRows("a row with other columns"));
        }
        self.row += 1;
        let mut columns = columns.into_iter();
        let whole_row = columns.next();
        let key: Vec<Value> = columns.by_ref().take(table.key.len()).collect();

        let mut ends: [Option<GNodeId>; 2] = [None, None];
        for (i, end) in table.ends.iter().flatten().enumerate() {
            let end_key: Vec<Value> = columns.by_ref().take(end.key.len()).collect();
            match self.find_vertex(end, end_key) {
                Ok(vertex) => ends[i] = Some(vertex),
                Err(why) => {
                    self.edge_unmatched(i, matches!(why, NoVertex::Absent));
                    return Ok(());
                }
            }
        }
        if self.unmatched.is_some() {
            // The table fails; its other rows are read only to count the edges with no vertex
            return Ok(());
        }

        let Some(Value::Tuple(whole_row)) = whole_row else {
            let (row, name) = (self.row, table_name(table));
            let message = format!("row {row} of {name} is not a tuple, so it has no columns");
            return Err(data_error(self.def, DATA_EXCEPTION, message));
        };
        let (key, id) = self.element_key(table, key)?;
        let (payload, left_out) = payload(table, *whole_row, columns);
        let end_ids = ends
            .iter()
            .flatten()
            .filter_map(|end| self.topology.node_id(*end));
        let ends_text: usize = end_ids.map(str::len).sum();
        let mut cost = ElementCost::new(id.len() + ends_text, left_out);
        if !cost.add_tuple(&payload) {
            let (row, name) = (self.row, table_name(table));
            let message =
                format!("row {row} of {name} has an Ion value, which a graph cannot hold");
            return Err(data_error(self.def, DATA_EXCEPTION, message));
        }
        if !(self.charge)(cost.units()) {
            return Err(MaterializeError::LimitExceeded);
        }

        let first = match ends {
            [Some(source), Some(target)] => {
                // §9.5 GR 6)b)iii)3)A)
                let direction = EdgeDirection::Directed;
                let added = self.topology.edge(&id, source, target, direction);
                added.map_err(|_| too_large())?;
                match self.edges.entry(key) {
                    Entry::Occupied(first) => Some(*first.get()),
                    Entry::Vacant(new) => {
                        new.insert(self.row);
                        None
                    }
                }
            }
            _ => {
                let Some(Vertices { by_key, before }) = self.vertices.get_mut(self.table) else {
                    return Err(MaterializeError::InvalidRows("an edge table without ends"));
                };
                let vertex = self.topology.node(&id).map_err(|_| too_large())?;
                match by_key.entry(key) {
                    Entry::Occupied(first) => Some((first.get().index() - *before) as u64 + 1),
                    Entry::Vacant(new) => {
                        new.insert(vertex);
                        None
                    }
                }
            }
        };
        self.payloads.push(Some(Value::from(payload)));
        match first {
            None => Ok(()),
            Some(first) => {
                let error = RowError::SameKey { first };
                Err(row_error(self.def, self.table, self.row, error))
            }
        }
    }

    /// The canonical key and the id of the current row.
    fn element_key(
        &self,
        table: &ElementTableDef,
        key: Vec<Value>,
    ) -> Result<(List, String), MaterializeError> {
        let refuse = |what: String| {
            let (row, table) = (self.row, table_name(table));
            let message = format!("row {row} of {table} has a {what}");
            Err(data_error(self.def, DATA_EXCEPTION, message))
        };
        let mut id = ElementId::new(&table.alias);
        let mut canonical = Vec::with_capacity(key.len());
        for (column, (value, name)) in key.into_iter().zip(&table.key).enumerate() {
            if !id.part(|id| write_id_part(id, &value)) {
                let what =
                    format!("KEY that makes an element id of more than {MAX_ID_BYTES} bytes");
                return refuse(what);
            }
            match key_part(value) {
                KeyPart::Key(value) => canonical.push(value),
                KeyPart::Absent => {
                    let error = RowError::NoKey { column };
                    return Err(row_error(self.def, self.table, self.row, error));
                }
                KeyPart::Refused(ty) => {
                    let name = quoted_name(name);
                    let what =
                        format!("KEY column {name} of type {ty}; a key column holds a scalar");
                    return refuse(what);
                }
            }
        }
        id.end();
        Ok((List::from(canonical), id.text))
    }

    /// The vertex that an edge's `end` references, or how its key fails to match one.
    fn find_vertex(&self, end: &EdgeEndDef, key: Vec<Value>) -> Result<GNodeId, NoVertex> {
        let mut parts = Vec::with_capacity(key.len());
        for value in key {
            match key_part(value) {
                KeyPart::Key(value) => parts.push(Some(value)),
                // Tested before the lookup, since the lookup's equality has NULL equal NULL.
                // NULL is equal to nothing here (§9.5 GR 6)b)i)), and neither is MISSING.
                KeyPart::Absent => return Err(NoVertex::Absent),
                // no vertex has such a key
                KeyPart::Refused(_) => return Err(NoVertex::NoMatch),
            }
        }
        // in the order of the vertex table's KEY
        let key: Vec<Value> = end
            .key_order
            .iter()
            .filter_map(|&i| parts.get_mut(i)?.take())
            .collect();
        self.vertices
            .get(end.vertex_table)
            .and_then(|vertices| vertices.by_key.get(&List::from(key)))
            .copied()
            .ok_or(NoVertex::NoMatch)
    }

    /// Records that the current row, an edge, has no vertex at its source (0) or destination (1).
    fn edge_unmatched(&mut self, end: usize, absent: bool) {
        if let Some((_, RowError::NoVertex { rows, .. })) = &mut self.unmatched {
            *rows += 1;
            return;
        }
        let rows = 1;
        self.unmatched = Some((self.row, RowError::NoVertex { end, absent, rows }));
    }

    /// Ends the current table. An edge that matches no vertex is an error (§9.5 GR 6)b)ii)),
    /// which names the first such row and counts them all.
    pub fn end_table(&mut self) -> Result<(), MaterializeError> {
        if let Some((row, error)) = self.unmatched.take() {
            return Err(row_error(self.def, self.table, row, error));
        }
        self.edges.clear();
        self.row = 0;
        self.table += 1;
        self.start_table();
        Ok(())
    }

    /// The graph, once every table has ended.
    pub fn finish(self) -> Result<SimpleGraph, MaterializeError> {
        if self.current().is_some() {
            return Err(MaterializeError::InvalidRows("a table has not ended"));
        }
        // An id is its table's alias and its key, so with these and `row`'s check of the keys no
        // two elements have one id, which the builder does not check
        if !has_distinct_aliases(self.def) {
            return Err(MaterializeError::InvalidRows("two tables with one alias"));
        }
        // What is left is a graph too large for a graph value. The builder's own error is not
        // repeated, since it can hold an id, which holds data.
        let topology = self.topology.build().map_err(|_| too_large())?;
        SimpleGraph::try_from_parts(topology, self.payloads.into_boxed_slice())
            .map_err(|_| MaterializeError::InvalidRows("a row without an element"))
    }
}

/// Whether no two element tables of `def` have one alias. Two that do could give two elements one
/// id, so they make no graph.
pub fn has_distinct_aliases(def: &PropertyGraphDef) -> bool {
    let mut aliases = HashSet::new();
    let mut tables = def.vertex_tables.iter().chain(&def.edge_tables);
    tables.all(|table| aliases.insert(&table.alias))
}

/// The error of a graph past a limit of graph values.
fn too_large() -> MaterializeError {
    MaterializeError::Data {
        sqlstate: DATA_EXCEPTION,
        message: "a property graph has more elements or text than a graph value can hold"
            .to_string(),
    }
}

/// How an edge's key fails to match a vertex.
enum NoVertex {
    /// A component is NULL or MISSING.
    Absent,
    NoMatch,
}

/// A key component, as keys compare it.
enum KeyPart {
    /// Equal to another by [`List`]'s equality exactly when the components are the same.
    Key(Value),
    /// NULL or MISSING.
    Absent,
    /// A value of this type, which no key can have.
    Refused(&'static str),
}

fn key_part(value: Value) -> KeyPart {
    KeyPart::Refused(match value {
        Value::Null | Value::Missing => return KeyPart::Absent,
        Value::Real(f) if !f.is_finite() => "FLOAT that is not finite",
        Value::Boolean(_)
        | Value::Integer(_)
        | Value::Real(_)
        | Value::Decimal(_)
        | Value::String(_)
        | Value::Blob(_) => return KeyPart::Key(value),
        Value::DateTime(d) => return KeyPart::Key(Value::from(canonical_datetime(*d))),
        Value::Interval(_) => "INTERVAL",
        Value::List(_) => "LIST",
        Value::Bag(_) => "BAG",
        Value::Tuple(_) => "TUPLE",
        Value::Graph(_) => "GRAPH",
        Value::Variant(_) => "ION",
        Value::Json(_) => "JSON",
        _ => "OTHER",
    })
}

/// `d` as a value with a time zone: a time as one, anything else as a timestamp. Those compare
/// in UTC, so a datetime key is an instant, whatever its type. `=` is narrower today: it is
/// false for a DATE and a TIMESTAMP.
fn canonical_datetime(d: DateTime) -> DateTime {
    match d {
        DateTime::Date(d) => DateTime::TimestampWithTz(d.midnight().assume_utc()),
        DateTime::Timestamp(ts) => DateTime::TimestampWithTz(ts.assume_utc()),
        DateTime::Time(t) => {
            let (h, m, s, nanos) = t.as_hms_nano();
            DateTime::from_hms_nano_tz(h, m, s, nanos, Some(0), None)
        }
        with_zone => with_zone,
    }
}

/// The properties of the element of a row of `table`: `declared` are the values of its declared
/// properties. A property whose value is MISSING is left out, so it reads as MISSING; one whose
/// value is NULL stays. Also the number of attributes that `EXCEPT` leaves out.
fn payload(
    table: &ElementTableDef,
    row: Tuple,
    declared: impl Iterator<Item = Value>,
) -> (Tuple, usize) {
    let mut left_out = 0;
    let mut payload = Tuple::new();
    let is_named = |name: &BindingsName<'_>, attr: &str| match name {
        BindingsName::CaseSensitive(n) => n == attr,
        BindingsName::CaseInsensitive(n) => unicase::eq(n.as_ref(), attr),
        _ => false,
    };
    if !table.all_columns.is_empty() {
        for (attr, value) in row.into_pairs() {
            let excepted = |except: &Vec<_>| except.iter().any(|name| is_named(name, &attr));
            if table.all_columns.iter().all(excepted) {
                left_out += 1;
            } else if value != Value::Missing {
                payload.insert(&attr, value);
            }
        }
    }
    for (name, value) in table.properties.iter().zip(declared) {
        if value != Value::Missing {
            payload.insert(name, value);
        }
    }
    (payload, left_out)
}

/// The graph work an element costs, as [`Materializer::new`] has it.
#[derive(Debug, Clone, Copy)]
pub struct ElementCost {
    values: usize,
    /// Bytes of text and binary data.
    text: usize,
}

impl ElementCost {
    /// The cost before the properties: `ids` is the bytes of the element's id and of the ids of an
    /// edge's ends, and `left_out` the number of attributes that `EXCEPT` leaves out.
    pub fn new(ids: usize, left_out: usize) -> Self {
        ElementCost {
            values: 1 + left_out,
            text: ids,
        }
    }

    /// Adds `values` values, nested ones included, that have `text` bytes of text, binary data and
    /// attribute names. The tuple of the properties is a value too.
    pub fn add_values(&mut self, values: usize, text: usize) {
        self.values += values;
        self.text += text;
    }

    /// The units of graph work.
    pub fn units(&self) -> usize {
        self.values + self.text / TEXT_BYTES_PER_UNIT
    }

    /// Adds a tuple and what it holds; false if that has an Ion value.
    fn add_tuple(&mut self, tuple: &Tuple) -> bool {
        self.values += 1;
        tuple.pairs().all(|(name, value)| {
            self.text += name.len();
            self.add(value)
        })
    }

    /// Adds a value and the values nested in it; false if there is an Ion value.
    fn add(&mut self, value: &Value) -> bool {
        match value {
            Value::Tuple(tuple) => return self.add_tuple(tuple),
            Value::List(list) => {
                self.values += 1;
                return list.iter().all(|v| self.add(v));
            }
            Value::Bag(bag) => {
                self.values += 1;
                return bag.iter().all(|v| self.add(v));
            }
            Value::Graph(graph) => match &**graph {
                Graph::Simple(graph) => {
                    self.values += 1 + graph.payloads().len();
                    return graph.payloads().iter().flatten().all(|v| self.add(v));
                }
                _ => return false,
            },
            Value::Variant(_) => return false,
            Value::String(s) => self.text += s.len(),
            Value::Blob(b) => self.text += b.len(),
            Value::Json(j) => self.text += j.view().as_bytes().len(),
            _ => {}
        }
        self.values += 1;
        true
    }
}

/// The text of an element's id, `["alias",key,...]`, where each key component is Ion text.
#[derive(Debug, Clone)]
pub struct ElementId {
    text: String,
    /// The bytes before the key.
    start: usize,
}

impl ElementId {
    /// The start of the ids of the element table `alias`.
    pub fn new(alias: &str) -> Self {
        let mut text = String::from("[");
        write_text(&mut text, alias);
        let start = text.len();
        ElementId { text, start }
    }

    /// Removes the key, for the next row of the table.
    pub fn clear(&mut self) {
        self.text.truncate(self.start);
    }

    /// Adds a key component that is an integer. False if the id is too long, which is an error.
    #[must_use]
    pub fn integer(&mut self, value: i64) -> bool {
        self.part(|id| write_id_part(id, &Value::Integer(value)))
    }

    /// Adds a key component that is a string. False if the id is too long, which is an error.
    #[must_use]
    pub fn string(&mut self, value: &str) -> bool {
        self.part(|id| write_text(id, value))
    }

    fn part(&mut self, write: impl FnOnce(&mut String)) -> bool {
        self.text.push(',');
        write(&mut self.text);
        self.text.len() <= MAX_ID_BYTES
    }

    /// The whole id, after its last key component.
    pub fn end(&mut self) -> &str {
        self.text.push(']');
        &self.text
    }
}

/// Writes `value` as Ion text into an element id. `value` is a key component; one that no key
/// can have is an error before its id is used.
fn write_id_part(id: &mut String, value: &Value) {
    // Writing to a `String` cannot fail
    let _ = match value {
        Value::Boolean(b) => write!(id, "{b}"),
        Value::Integer(i) => write!(id, "{i}"),
        Value::Decimal(d) => write!(id, "{d}"),
        Value::Real(f) => write!(id, "{:e}", f.0),
        Value::String(s) => {
            write_text(id, s);
            Ok(())
        }
        Value::Blob(b) => {
            write_blob(id, b);
            Ok(())
        }
        Value::DateTime(d) => write_datetime(id, d),
        _ => Ok(()),
    };
}

/// Writes `text` into an element id as an Ion string. It may stop once the id is longer than
/// [`MAX_ID_BYTES`], since such an id is an error.
fn write_text(id: &mut String, text: &str) {
    id.push('"');
    let plain = |b: u8| matches!(b, b' '..=b'~') && b != b'"' && b != b'\\';
    if text.len() <= MAX_ID_BYTES && text.bytes().all(plain) {
        id.push_str(text);
        id.push('"');
        return;
    }
    for c in text.chars() {
        // Past the limit the id is refused, so the rest is not needed
        if id.len() > MAX_ID_BYTES {
            return;
        }
        match c {
            '"' | '\\' => id.extend(['\\', c]),
            c if c.is_control() => {
                let _ = write!(id, "\\u{:04x}", u32::from(c));
            }
            c => id.push(c),
        }
    }
    id.push('"');
}

/// `bytes` as an Ion blob, which is base64.
fn write_blob(id: &mut String, bytes: &[u8]) {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    id.push_str("{{");
    for chunk in bytes.chunks(3) {
        if id.len() > MAX_ID_BYTES {
            return;
        }
        let byte = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        for i in 0..4 {
            id.push(match i <= chunk.len() {
                true => char::from(DIGITS[(bits >> (18 - 6 * i)) as usize & 63]),
                false => '=',
            });
        }
    }
    id.push_str("}}");
}

/// `d` as an Ion timestamp, or a time, which Ion does not have, as `$time::"..."`.
fn write_datetime(id: &mut String, d: &DateTime) -> std::fmt::Result {
    // The offset in minutes, or `None` for a value without a time zone
    let (date, time, offset) = match d {
        DateTime::Date(d) => (Some(*d), None, None),
        DateTime::Time(t) => (None, Some(*t), None),
        DateTime::TimeWithTz(t, o) => (None, Some(*t), Some(o.whole_minutes())),
        DateTime::Timestamp(ts) => (Some(ts.date()), Some(ts.time()), None),
        DateTime::TimestampWithTz(ts) => {
            let offset = ts.offset().whole_minutes();
            (Some(ts.date()), Some(ts.time()), Some(offset))
        }
        _ => return Ok(()),
    };
    if let Some(date) = date {
        let (year, month, day) = date.to_calendar_date();
        write!(id, "{year:04}-{:02}-{day:02}", u8::from(month))?;
    }
    let Some(time) = time else {
        return Ok(());
    };
    id.push_str(match date {
        Some(_) => "T",
        None => "$time::\"",
    });
    let (h, m, s, nanos) = time.as_hms_nano();
    write!(id, "{h:02}:{m:02}:{s:02}")?;
    if nanos > 0 {
        let fraction = format!("{nanos:09}");
        write!(id, ".{}", fraction.trim_end_matches('0'))?;
    }
    match offset {
        Some(o) => {
            let sign = if o < 0 { '-' } else { '+' };
            write!(id, "{sign}{:02}:{:02}", o.abs() / 60, o.abs() % 60)?;
        }
        // Ion's form of a timestamp whose offset is not known
        None if date.is_some() => id.push_str("-00:00"),
        None => {}
    }
    if date.is_none() {
        id.push('"');
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_logical::LogicalPlan;
    use partiql_value::GraphBuilder;
    use partiql_value::{list, tuple};
    use std::cell::Cell;
    use std::rc::Rc;

    /// Data that no message may repeat.
    const SECRET: &str = "sentinel-7f3a";

    fn strings(names: &[&str]) -> Vec<String> {
        names.iter().map(ToString::to_string).collect()
    }

    fn table(alias: &str, key: &[&str], properties: &[&str]) -> ElementTableDef {
        let mut table = ElementTableDef::new(alias.to_string(), LogicalPlan::new());
        table.key = strings(key);
        table.labels = vec![alias.to_string()];
        table.properties = strings(properties);
        table
    }

    /// Vertices `v` with KEY `key` and property `p`, and edges `e` with KEY `k` between them.
    /// `key_order` is that of both ends.
    fn graph_of(key: &[&str], key_order: &[usize]) -> PropertyGraphDef {
        let end = || EdgeEndDef::new(strings(&vec!["r"; key.len()]), 0, key_order.to_vec());
        let mut e = table("e", &["k"], &[]);
        e.ends = Some([end(), end()]);
        let mut def = PropertyGraphDef::new(BindingsName::CaseInsensitive("g".into()));
        def.vertex_tables = vec![table("v", key, &["p"])];
        def.edge_tables = vec![e];
        def
    }

    fn row(columns: impl IntoIterator<Item = Value>) -> Vec<Value> {
        let whole = Value::from(tuple![("a", 1)]);
        std::iter::once(whole).chain(columns).collect()
    }

    /// Builds `def` from the rows of each table, with `budget` units.
    fn build_with(
        def: &PropertyGraphDef,
        tables: Vec<Vec<Vec<Value>>>,
        budget: usize,
    ) -> Result<(SimpleGraph, usize), MaterializeError> {
        let left = Cell::new(budget);
        let charge = |units: usize| match left.get().checked_sub(units) {
            Some(rest) => {
                left.set(rest);
                true
            }
            None => false,
        };
        let mut m = Materializer::new(def, &charge);
        for rows in tables {
            assert!(m.current().is_some());
            for row in rows {
                m.row(row)?;
            }
            m.end_table()?;
        }
        Ok((m.finish()?, budget - left.get()))
    }

    /// Whether an edge whose ends have the key `edge` finds the vertex with the key `vertex`.
    fn joins(vertex: Value, edge: Value) -> bool {
        let def = graph_of(&["id"], &[0]);
        let vertices = vec![row([vertex, Value::Missing])];
        let edges = vec![row([1.into(), edge.clone(), edge])];
        match build_with(&def, vec![vertices, edges], 1000) {
            Ok(_) => true,
            Err(MaterializeError::Data { sqlstate, .. }) if sqlstate == INCOMPLETE_EDGE => false,
            Err(e) => panic!("{e}"),
        }
    }

    fn decimal(text: &str) -> Value {
        Value::Decimal(Box::new(text.parse().unwrap()))
    }

    fn time(h: u8, offset: Option<i8>) -> Value {
        match offset {
            Some(_) => DateTime::from_hms_nano_tz(h, 0, 0, 0, offset, None).into(),
            None => DateTime::from_hms(h, 0, 0).into(),
        }
    }

    #[test]
    fn numbers_join_across_types() {
        for (a, b) in [
            (Value::from(1), decimal("1.0")),
            (Value::from(1), Value::from(1e0)),
            (decimal("1.0"), Value::from(1e0)),
            (Value::from(0.1), decimal("0.1")),
            (Value::from(1e300), Value::from(1e300)),
        ] {
            assert!(joins(a.clone(), b.clone()), "{a:?} {b:?}");
            assert!(joins(b.clone(), a.clone()), "{b:?} {a:?}");
        }
        assert!(!joins(Value::from(1), Value::from("1")));
        assert!(!joins(Value::from(1), Value::from(true)));
        assert!(!joins(Value::from(1e300), Value::from(1)));
    }

    #[test]
    fn datetimes_join_by_instant() {
        assert!(joins(time(10, Some(1)), time(9, Some(0))));
        assert!(joins(time(10, None), time(10, Some(0))));
        assert!(!joins(time(10, None), time(10, Some(1))));
        let date = Value::from(DateTime::from_ymd(2024, 2.try_into().unwrap(), 29));
        let midnight = Value::from(DateTime::from_ymdhms_nano_offset_minutes(
            2024,
            2.try_into().unwrap(),
            29,
            1,
            0,
            0,
            0,
            Some(60),
        ));
        assert!(joins(date.clone(), midnight.clone()));
        assert!(joins(midnight, date.clone()));
        assert!(!joins(date, time(0, None)));
    }

    #[test]
    fn an_edge_table_without_ends_is_an_error() {
        let mut def = graph_of(&["id"], &[0]);
        def.edge_tables[0].ends = None;
        let built = build_with(&def, vec![vec![], vec![row([1.into()])]], 1000);
        assert!(matches!(built, Err(MaterializeError::InvalidRows(_))));
    }

    #[test]
    fn tables_with_one_alias_are_an_error() {
        let mut def = graph_of(&["id"], &[0]);
        def.edge_tables = vec![];
        def.vertex_tables.push(table("V", &["id"], &["p"]));
        let one = || vec![row([1.into(), Value::Missing])];
        // aliases differ by case, as the ids do
        assert!(build_with(&def, vec![one(), one()], 1000).is_ok());
        def.vertex_tables[1].alias = "v".into();
        assert_eq!(
            build_with(&def, vec![one(), one()], 1000).unwrap_err(),
            MaterializeError::InvalidRows("two tables with one alias")
        );
    }

    #[test]
    fn a_repeated_key_of_a_later_table_names_its_own_rows() {
        let mut def = graph_of(&["id"], &[0]);
        def.vertex_tables.push(table("w", &["id"], &["p"]));
        let rows = |keys: &[i64]| {
            let keys = keys.iter().map(|k| row([(*k).into(), Value::Missing]));
            keys.collect::<Vec<_>>()
        };
        let error = build_with(&def, vec![rows(&[1, 2, 3]), rows(&[7, 1, 7])], 1000).unwrap_err();
        assert_eq!(
            error.to_string(),
            "22000: property graph \"g\": rows 1 and 3 of vertex table \"w\" have the same KEY: \
             element ids come from keys, so keys must be unique"
        );
    }

    #[test]
    fn equals_the_graph_built_by_hand() {
        // the edges name the second KEY column first
        let mut def = graph_of(&["a", "b"], &[1, 0]);
        def.vertex_tables[0].all_columns =
            vec![vec![BindingsName::CaseInsensitive("Hidden".into())]];
        let mut first = row(["x".into(), 1.into(), 7.into()]);
        first[0] = Value::from(tuple![("seen", 1), ("hidden", 2), ("none", Value::Null)]);
        let mut second = row(["x".into(), 2.into(), Value::Missing]);
        second[0] = Value::from(tuple![]);
        let edge = row([true.into(), 1.into(), "x".into(), decimal("2"), "x".into()]);
        let (graph, _) = build_with(&def, vec![vec![first, second], vec![edge]], 1000).unwrap();

        let payload = tuple![("seen", 1), ("none", Value::Null), ("p", 7)];
        let expected = GraphBuilder::new()
            .node(r#"["v","x",1]"#, ["v"], Some(Value::from(payload)))
            .node(r#"["v","x",2]"#, ["v"], Some(Value::from(tuple![])))
            .edge(
                r#"["e",true]"#,
                r#"["v","x",1]"#,
                r#"["v","x",2]"#,
                ["e"],
                Some(Value::from(tuple![])),
                EdgeDirection::Directed,
            )
            .build()
            .unwrap();
        let value = |g| Value::Graph(Box::new(Graph::Simple(Rc::new(g))));
        assert_eq!(value(graph), value(expected));
    }

    /// The error of building vertices and edges from these key columns.
    fn error_of(vertices: Vec<Vec<Value>>, edges: Vec<Vec<Value>>) -> String {
        let def = graph_of(&["id"], &[0]);
        let vertices = vertices.into_iter().map(row).collect();
        let edges = edges.into_iter().map(row).collect();
        let error = build_with(&def, vec![vertices, edges], 100_000).unwrap_err();
        let error = error.to_string();
        assert!(!error.contains(SECRET), "{error}");
        error
    }

    #[test]
    fn data_errors_name_the_row_and_no_data() {
        let v = |key: Value| vec![key, Value::from(SECRET)];
        let e = |k: Value, s: Value, d: Value| vec![k, s, d];
        let is = |error: String, expected: &str| assert_eq!(error, expected);

        for absent in [Value::Null, Value::Missing] {
            is(
                error_of(vec![v(SECRET.into()), v(absent.clone())], vec![]),
                "22004: property graph \"g\": row 2 of vertex table \"v\" has a NULL or MISSING KEY \
                 column \"id\"",
            );
            is(
                error_of(
                    vec![v(1.into())],
                    vec![e(absent.clone(), 1.into(), 1.into())],
                ),
                "22004: property graph \"g\": row 1 of edge table \"e\" has a NULL or MISSING KEY \
                 column \"k\"",
            );
            is(
                error_of(vec![v(1.into())], vec![e(1.into(), 1.into(), absent)]),
                "22G0L: property graph \"g\": row 1 of edge table \"e\" has a NULL or MISSING \
                 destination key, so it matches no row of vertex table \"v\"",
            );
        }
        is(
            error_of(
                vec![v(1.into())],
                vec![
                    e(1.into(), 1.into(), 1.into()),
                    e(2.into(), SECRET.into(), 1.into()),
                    // the source fails, so the row counts once
                    e(3.into(), 8.into(), 9.into()),
                ],
            ),
            "22G0L: property graph \"g\": row 2 of edge table \"e\" has a source key that matches no \
             row of vertex table \"v\"; 2 rows of the table match no vertex",
        );
        is(
            error_of(vec![v(1.into()), v(2.into()), v(1e0.into())], vec![]),
            "22000: property graph \"g\": rows 1 and 3 of vertex table \"v\" have the same KEY: \
             element ids come from keys, so keys must be unique",
        );
        is(
            error_of(vec![v(Value::from(list![SECRET]))], vec![]),
            "22000: property graph \"g\": row 1 of vertex table \"v\" has a KEY column \"id\" of type \
             LIST; a key column holds a scalar",
        );
        is(
            error_of(vec![v(f64::NAN.into())], vec![]),
            "22000: property graph \"g\": row 1 of vertex table \"v\" has a KEY column \"id\" of type \
             FLOAT that is not finite; a key column holds a scalar",
        );
        is(
            error_of(vec![v(SECRET.repeat(MAX_ID_BYTES).into())], vec![]),
            "22000: property graph \"g\": row 1 of vertex table \"v\" has a KEY that makes an \
             element id of more than 4096 bytes",
        );
    }

    #[test]
    fn a_row_that_is_not_a_tuple_is_an_error() {
        let def = graph_of(&["id"], &[0]);
        let vertex = vec![SECRET.into(), 1.into(), 2.into()];
        let error = build_with(&def, vec![vec![vertex], vec![]], 100).unwrap_err();
        assert_eq!(
            error.to_string(),
            "22000: property graph \"g\": row 1 of vertex table \"v\" is not a tuple, so it has no \
             columns"
        );
    }

    #[test]
    fn elements_values_and_text_cost_units() {
        let def = graph_of(&["id"], &[0]);
        let vertex = |p: Value| vec![vec![row([1.into(), p])], vec![]];
        let cost = |p: Value| build_with(&def, vertex(p), 1000).unwrap().1;
        // the vertex and its payload tuple
        assert_eq!(cost(Value::Missing), 2);
        assert_eq!(cost(Value::from(1)), 3);
        assert_eq!(cost(Value::from(list![1, 2])), 5);
        assert_eq!(cost(Value::from("x".repeat(640))), 13);
        assert_eq!(
            build_with(&def, vertex(1.into()), 2).unwrap_err(),
            MaterializeError::LimitExceeded
        );
    }

    #[test]
    fn ids_are_ion_text() {
        let id = |value: Value| {
            let mut id = String::new();
            write_id_part(&mut id, &value);
            id
        };
        assert_eq!(id("a\"\\\n\u{e9}".into()), "\"a\\\"\\\\\\u000a\u{e9}\"");
        assert_eq!(id(Value::Blob(Box::new(b"abcd".to_vec()))), "{{YWJjZA==}}");
        assert_eq!(id(decimal("1.50")), "1.50");
        assert_eq!(id(0.5.into()), "5e-1");
        assert_eq!(id(time(9, None)), "$time::\"09:00:00\"");
        assert_eq!(id(time(9, Some(-5))), "$time::\"09:00:00-05:00\"");
        let date = DateTime::from_ymd(2024, 2.try_into().unwrap(), 9);
        assert_eq!(id(date.into()), "2024-02-09");
        let ts = DateTime::from_ymdhms_nano_offset_minutes(
            2024,
            2.try_into().unwrap(),
            9,
            1,
            2,
            3,
            0,
            None,
        );
        assert_eq!(id(ts.into()), "2024-02-09T01:02:03-00:00");
    }
}
