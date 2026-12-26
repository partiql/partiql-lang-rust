//! Finding out which row of its tables keeps a property graph from being built.
//!
//! [`find`] gives the error that a [`Materializer`](partiql_graph::materialize::Materializer) gives
//! for the rows of all tables, and after changes to the tables of a kept graph it reads only the
//! changed rows. It knows the errors that a change can bring to the tables that
//! [`super::graph_rows`] reads: a key that is NULL, MISSING or there twice, and an edge without its
//! vertex. For any other error it finds nothing, and the engine then reads all rows.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use partiql_graph::materialize::{
    row_error, ElementId, MaterializeError, RowError, TEXT_BYTES_PER_UNIT,
};
use partiql_logical::PropertyGraphDef;
use partiql_value::{GEdgeId, GElemRef, GNodeId, GraphTopology, Value};
use partiql_vm::source::field_matches;

use crate::catalog::{read_units, SnapshotCatalog};
use crate::interrupt;
use crate::row_codec::{decode_scalar, take_byte, Scalar, TAG_BAG, TAG_LIST, TAG_TUPLE};
use crate::session::graph_edits::{Became, Edits, Step};
use crate::session::graph_rows::{
    cost, read_row, size_of_value, Attribute, Column, Elements, Size, Source, Statement, TableRows,
    PART_ROWS,
};
use crate::session::property_graph::row_units;

/// The tables' first error.
pub(super) struct Found {
    pub(super) error: MaterializeError,
    /// A statement that has this many units left gets the error. One with fewer may reach the end
    /// of its budget first.
    pub(super) most: usize,
}

/// A graph as it was before the changes to its tables.
pub(super) struct Before<'a> {
    pub(super) topology: &'a GraphTopology,
    /// Its vertex tables and then its edge tables.
    pub(super) tables: &'a [Elements],
    /// What became of the rows of each table, by its name.
    pub(super) edits: &'a HashMap<String, Edits>,
}

#[cfg(test)]
thread_local! {
    /// Whether [`find`] leaves all errors to the engine on this thread.
    pub(super) static FIND_NOTHING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// How many errors it found on this thread.
    pub(super) static FOUND: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The first error of the tables of `def`, for `statement`. `rows` has the rows of
/// `before` that changed and then the added ones, or all rows if there is no graph before.
pub(super) fn find(
    def: &PropertyGraphDef,
    rows: &SnapshotCatalog,
    before: Option<&Before<'_>>,
    statement: Statement<'_>,
) -> Option<Found> {
    #[cfg(test)]
    if FIND_NOTHING.get() {
        return None;
    }
    let mut finder = Finder {
        def,
        topology: before.map(|before| before.topology),
        vertices: Vec::with_capacity(def.vertex_tables.len()),
        work: Work::default(),
        left: statement.left,
    };
    // What the graph took before bounds what the rows take that did not change
    let (units, needed) = before.map_or((0, 0), |before| cost(before.tables));
    (finder.work.units, finder.work.largest) = (units, needed);
    let all_new = || Edits {
        changed: vec![],
        end: 0,
    };
    let (mut nodes, mut edges) = (0, 0);
    let tables = def.vertex_tables.iter().chain(&def.edge_tables);
    for (at, table) in tables.enumerate() {
        let table = TableRows::new(table, rows, statement)?;
        let new = finder.read(&table)?;
        let elements = |rows: &Edits, elements: &Elements| {
            let changed = new.iter().take(rows.count(Became::Changed));
            (elements.before(rows)?).edits(rows, changed.map(Option::is_some))
        };
        let (count, edits) = match before {
            None => (0, all_new()),
            Some(before) => {
                let of_table = before.tables.get(at)?;
                let edits = elements(before.edits.get(&table.name)?, of_table)?;
                (of_table.count, edits)
            }
        };
        let is_vertex = at < def.vertex_tables.len();
        let first = match is_vertex {
            true => &mut nodes,
            false => &mut edges,
        };
        let start = *first;
        *first += count;
        let of_table = Table {
            steps: edits.steps(count)?.collect(),
            start,
            changed: edits.count(Became::Changed) + edits.count(Became::New),
            // A row that a filter drops has no number and no error
            new: new.into_iter().flatten().collect(),
        };
        let error = match is_vertex {
            true => finder.vertex_table(of_table)?,
            false => finder.edge_table(&table, &of_table)?,
        };
        if let Some((row, error)) = error {
            let error = row_error(def, at, row, error);
            let most = finder.work.units.saturating_add(finder.work.largest);
            #[cfg(test)]
            FOUND.set(FOUND.get() + 1);
            return Some(Found { error, most });
        }
    }
    None
}

/// At least the units that the rows so far take, and the most that one of them needs beside.
#[derive(Default)]
struct Work {
    units: usize,
    largest: usize,
}

/// The id of the element that a row or an edge's end names.
enum Id {
    Text(String),
    /// A column is NULL or MISSING.
    Absent(usize),
    /// No element can have such a key.
    NoElement,
}

struct NewRow {
    key: Id,
    /// Those of the source and the destination, for an edge.
    ends: Vec<Id>,
}

/// The rows of an element table.
struct Table {
    /// What became of the rows that it had.
    steps: Vec<Step>,
    /// The position in the graph before of its first element.
    start: usize,
    /// How many of `new` are of changed rows, which come first.
    changed: usize,
    new: Vec<NewRow>,
}

/// A row as the table has it now.
enum Row<'a> {
    /// It has the element at this position of the graph before.
    Kept(usize),
    New(&'a NewRow),
}

impl Table {
    /// Calls `visit` with each row, in order, and its number, until it gives an error.
    fn rows<'a>(
        &'a self,
        mut visit: impl FnMut(u64, Row<'a>) -> Option<Option<RowError>>,
    ) -> Option<Option<(u64, RowError)>> {
        let (changed, added) = self.new.split_at_checked(self.changed)?;
        let mut changed = changed.iter();
        let mut number = 0;
        let mut visit = |row| {
            number += 1;
            if number % PART_ROWS as u64 == 0 && interrupt::requested() {
                return None;
            }
            Some(visit(number, row)?.map(|error| (number, error)))
        };
        for step in &self.steps {
            match step {
                Step::Kept(rows) => {
                    for at in rows.clone() {
                        if let Some(error) = visit(Row::Kept(self.start + at))? {
                            return Some(Some(error));
                        }
                    }
                }
                Step::Changed(_) | Step::New => {
                    if let Some(error) = visit(Row::New(changed.next()?))? {
                        return Some(Some(error));
                    }
                }
                Step::Gone(_) => {}
            }
        }
        for row in added {
            if let Some(error) = visit(Row::New(row))? {
                return Some(Some(error));
            }
        }
        Some(None)
    }
}

/// The keys of a table's new rows. A key that is there twice is the key of one of them.
struct Keys<'a>(HashMap<&'a str, u64>);

impl<'a> Keys<'a> {
    fn new(rows: &'a [NewRow]) -> Self {
        let text = |row: &'a NewRow| match &row.key {
            Id::Text(id) => Some((id.as_str(), 0)),
            Id::Absent(_) | Id::NoElement => None,
        };
        Keys(rows.iter().filter_map(text).collect())
    }

    /// What is wrong with the key of the row `number`, whose element has `id`.
    fn see(&mut self, number: u64, id: &str) -> Option<RowError> {
        let first = self.0.get_mut(id)?;
        match *first {
            0 => {
                *first = number;
                None
            }
            first => Some(RowError::SameKey { first }),
        }
    }

    /// As [`Self::see`], for a new row.
    fn see_new(&mut self, number: u64, key: &Id) -> Option<Option<RowError>> {
        match key {
            Id::Text(id) => Some(self.see(number, id)),
            Id::Absent(column) => Some(Some(RowError::NoKey { column: *column })),
            // Its error names the type
            Id::NoElement => None,
        }
    }
}

/// The vertices of a table.
struct Vertices {
    /// Where those that did not change are in the graph before, in order.
    kept: Vec<Range<usize>>,
    /// The ids of the others.
    new: HashSet<String>,
}

impl Vertices {
    fn has_kept(&self, node: usize) -> bool {
        let after = self.kept.partition_point(|nodes| nodes.end <= node);
        self.kept
            .get(after)
            .is_some_and(|nodes| nodes.contains(&node))
    }
}

struct Finder<'a> {
    def: &'a PropertyGraphDef,
    topology: Option<&'a GraphTopology>,
    /// The vertex tables so far.
    vertices: Vec<Vertices>,
    work: Work,
    left: usize,
}

impl Finder<'_> {
    fn node_id(&self, node: usize) -> Option<&str> {
        let node = GNodeId::new(u32::try_from(node).ok()?);
        self.topology?.id(GElemRef::Node(node))
    }

    /// The keys and ends of the rows at hand of `table`. `None` for one that a filter drops.
    fn read(&mut self, table: &TableRows<'_>) -> Option<Vec<Option<NewRow>>> {
        let def = table.def;
        let mut ids = Ids {
            own: ElementId::new(&def.alias),
            ends: Vec::with_capacity(2),
        };
        for of in table.ends.iter().flatten() {
            let of = self.def.vertex_tables.get(*of)?;
            ids.ends.push(ElementId::new(&of.alias));
        }
        // How often the engine can count a row's values: in the row and for each column
        let ends = def.ends.iter().flatten();
        let columns = def.key.len() + ends.map(|end| end.key.len()).sum::<usize>();
        let copies = 2 + columns + def.properties.len();
        let aliases = self.def.vertex_tables.iter().chain([def]);
        let aliases = aliases.map(|table| 6 * table.alias.len()).max()?;

        let mut new = Vec::with_capacity(table.rows.len());
        let mut attributes = vec![];
        match &table.source {
            Source::Columns(columns) => {
                for (at, row) in table.rows.rows(0..table.rows.len()).enumerate() {
                    if at % PART_ROWS == 0 && interrupt::requested() {
                        return None;
                    }
                    let size = read_row(row, &mut attributes)?;
                    let part = |name: &Column<'_>| stored_part(row, &attributes, name);
                    let ends = columns.ends.iter().flatten();
                    let ends = ends.map(|(key, _)| key.iter().map(part));
                    new.push(Some(ids.of_row(columns.key.iter().map(part), ends)?));
                    self.count(row, copies, aliases, size)?;
                }
            }
            Source::Query {
                query, room, now, ..
            } => {
                let mut stored = table.rows.rows(0..table.rows.len());
                let all = (table.rows, 0..table.rows.len());
                query.run(&table.name, all, now, *room, |values| {
                    let row = stored.next()?;
                    let mut size = Size::default();
                    if query.stored_row {
                        size.add(read_row(row, &mut attributes)?);
                    }
                    let values = values.as_deref();
                    for value in values.into_iter().flatten() {
                        size.add(size_of_value(value)?);
                    }
                    new.push(match values {
                        None => None,
                        Some(values) => {
                            let (key, mut rest) =
                                values.get(1..)?.split_at_checked(def.key.len())?;
                            let mut ends = Vec::with_capacity(2);
                            for end in def.ends.iter().flatten() {
                                let (key, after) = rest.split_at_checked(end.key.len())?;
                                let ordered = end.key_order.iter();
                                ends.push(ordered.map(|at| key.get(*at).and_then(value_part)));
                                rest = after;
                            }
                            Some(ids.of_row(key.iter().map(value_part), ends.into_iter())?)
                        }
                    });
                    self.count(row, copies, aliases, size)
                })?;
            }
        }
        Some(new)
    }

    /// Counts the work of `row`, whose values and columns have `size` in all.
    fn count(&mut self, row: &[u8], copies: usize, aliases: usize, size: Size) -> Option<()> {
        // The text of ids has the tables' aliases, and up to 6 bytes for one of a key
        let ids = 3 * (aliases + 6 * size.text + 32 * size.values);
        let text = (copies * size.text + ids) / TEXT_BYTES_PER_UNIT;
        let units = read_units(row) + copies * size.values + text + 1;
        self.work.units = self.work.units.saturating_add(units);
        let copied = row_units(copies * size.copied());
        self.work.largest = self.work.largest.max(copied);
        (self.work.units.saturating_add(self.work.largest) <= self.left).then_some(())
    }

    /// The first error of a vertex table, whose vertices the edge tables then find.
    fn vertex_table(&mut self, table: Table) -> Option<Option<(u64, RowError)>> {
        let mut keys = Keys::new(&table.new);
        let error = table.rows(|number, row| match row {
            // Without new keys, no two rows can have one
            Row::Kept(_) if keys.0.is_empty() => Some(None),
            Row::Kept(node) => Some(keys.see(number, self.node_id(node)?)),
            Row::New(row) => keys.see_new(number, &row.key),
        })?;
        let kept = table.steps.iter().filter_map(|step| match step {
            Step::Kept(rows) => Some(table.start + rows.start..table.start + rows.end),
            Step::Changed(_) | Step::New | Step::Gone(_) => None,
        });
        let kept = kept.collect();
        let new = table.new.into_iter().filter_map(|row| match row.key {
            Id::Text(id) => Some(id),
            Id::Absent(_) | Id::NoElement => None,
        });
        let new = new.collect();
        self.vertices.push(Vertices { kept, new });
        Some(error)
    }

    /// The first error of an edge table: a bad key in front of the first edge without a vertex, or
    /// that edge.
    fn edge_table(&self, rows: &TableRows<'_>, table: &Table) -> Option<Option<(u64, RowError)>> {
        let ends = rows.ends?;
        let of = |end: usize| self.vertices.get(*ends.get(end)?);
        let missing = [
            self.missing(table, 0, of(0)?)?,
            self.missing(table, 1, of(1)?)?,
        ];
        let topology = self.topology;
        let mut keys = Keys::new(&table.new);
        let mut unmatched: Option<(u64, usize, bool)> = None;
        let mut count = 0;
        let error = table.rows(|number, row| {
            // The end without a vertex, and whether its key is NULL or MISSING
            let no_vertex = match &row {
                Row::New(row) => {
                    let mut ends = row.ends.iter().enumerate();
                    ends.find_map(|(end, id)| match id {
                        Id::Text(id) => missing[end].contains(id.as_str()).then_some((end, false)),
                        Id::Absent(_) => Some((end, true)),
                        Id::NoElement => Some((end, false)),
                    })
                }
                Row::Kept(edge) => {
                    let edge = GEdgeId::new(u32::try_from(*edge).ok()?);
                    let before = topology?.ends(edge)?;
                    let mut lost = None;
                    for (end, node) in [before.from, before.to].into_iter().enumerate() {
                        let vertices = of(end)?;
                        if lost.is_none()
                            && !vertices.has_kept(node.index())
                            && !vertices.new.contains(self.node_id(node.index())?)
                        {
                            lost = Some((end, false));
                        }
                    }
                    lost
                }
            };
            if let Some((end, absent)) = no_vertex {
                count += 1;
                unmatched = unmatched.or(Some((number, end, absent)));
            }
            if unmatched.is_some() {
                // The other rows only count
                return Some(None);
            }
            match row {
                Row::Kept(_) if keys.0.is_empty() => Some(None),
                Row::Kept(edge) => {
                    let edge = GEdgeId::new(u32::try_from(edge).ok()?);
                    Some(keys.see(number, topology?.id(GElemRef::Edge(edge))?))
                }
                Row::New(row) => keys.see_new(number, &row.key),
            }
        })?;
        let rows = count;
        let unmatched =
            unmatched.map(|(row, end, absent)| (row, RowError::NoVertex { end, absent, rows }));
        Some(error.or(unmatched))
    }

    /// The ids that new edges have at `end`, 0 or 1, and none of `vertices` has.
    fn missing<'b>(
        &self,
        table: &'b Table,
        end: usize,
        vertices: &Vertices,
    ) -> Option<HashSet<&'b str>> {
        let mut missing = HashSet::new();
        for row in &table.new {
            if let Id::Text(id) = row.ends.get(end)? {
                if !vertices.new.contains(id) {
                    missing.insert(id.as_str());
                }
            }
        }
        for node in vertices.kept.iter().cloned().flatten() {
            if missing.is_empty() {
                break;
            }
            missing.remove(self.node_id(node)?);
        }
        Some(missing)
    }
}

/// The value of a key's column.
enum KeyPart<'a> {
    Integer(i64),
    String(&'a str),
    /// NULL or MISSING.
    Absent,
    /// No element can have it.
    Never,
}

/// The value of the attribute `name` of `row`. `None` for one that the ids here cannot tell from
/// others, such as a DECIMAL, which can be the same key as an INTEGER.
fn stored_part<'a>(
    row: &'a [u8],
    attributes: &[Attribute<'_>],
    name: &Column<'_>,
) -> Option<KeyPart<'a>> {
    let found = attributes.iter().find(|a| field_matches(name, a.name));
    let Some(mut at) = found.filter(|a| a.size.is_some()).map(|a| a.at) else {
        return Some(KeyPart::Absent);
    };
    match take_byte(row, &mut at).ok()? {
        TAG_LIST | TAG_BAG | TAG_TUPLE => Some(KeyPart::Never),
        tag => match decode_scalar(tag, row, &mut at).ok()? {
            Scalar::I64(i) => Some(KeyPart::Integer(i)),
            Scalar::Str(s) => Some(KeyPart::String(s)),
            Scalar::Null => Some(KeyPart::Absent),
            _ => None,
        },
    }
}

/// As [`stored_part`], for a value that a query gave.
fn value_part(value: &Value) -> Option<KeyPart<'_>> {
    match value {
        Value::Integer(i) => Some(KeyPart::Integer(*i)),
        Value::String(s) => Some(KeyPart::String(s)),
        Value::Null | Value::Missing => Some(KeyPart::Absent),
        Value::List(_) | Value::Bag(_) | Value::Tuple(_) => Some(KeyPart::Never),
        _ => None,
    }
}

/// The start of the ids of a table's elements, and of those that its edges name.
struct Ids {
    own: ElementId,
    ends: Vec<ElementId>,
}

impl Ids {
    fn of_row<'a, K: Iterator<Item = Option<KeyPart<'a>>>>(
        &mut self,
        key: impl Iterator<Item = Option<KeyPart<'a>>>,
        ends: impl Iterator<Item = K>,
    ) -> Option<NewRow> {
        let ends = self.ends.iter_mut().zip(ends);
        Some(NewRow {
            key: id_of(&mut self.own, key)?,
            ends: ends
                .map(|(id, key)| id_of(id, key))
                .collect::<Option<_>>()?,
        })
    }
}

/// The id with the key `parts`. `None` if one of them is, or if the error depends on their order.
fn id_of<'a>(id: &mut ElementId, parts: impl Iterator<Item = Option<KeyPart<'a>>>) -> Option<Id> {
    id.clear();
    let (mut absent, mut no_element) = (None, false);
    for (at, part) in parts.enumerate() {
        let fits = match part? {
            KeyPart::Integer(i) => id.integer(i),
            KeyPart::String(s) => id.string(s),
            KeyPart::Absent => {
                absent = absent.or(Some(at));
                true
            }
            KeyPart::Never => false,
        };
        no_element |= !fits;
    }
    match absent {
        // Which of the two is the error depends on the order of the columns, and an id can be too
        // long already
        Some(_) if no_element || !id.integer(0) => None,
        Some(at) => Some(Id::Absent(at)),
        None if no_element => Some(Id::NoElement),
        None => Some(Id::Text(id.end().to_string())),
    }
}
