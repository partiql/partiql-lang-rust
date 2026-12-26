//! Building a property graph straight from the stored rows of its tables, on several threads.
//!
//! [`build`] makes the graph that [`super::property_graph`] makes by running each element table's
//! query and giving its rows to a [`partiql_graph::materialize::Materializer`], and counts the
//! same graph work. It takes only the graphs that most definitions and tables are: each row of an
//! element table comes from one row of a stored table, and each key is an INTEGER or a STRING. It
//! reads the values out of the stored rows if the element table is a table by name and each
//! property is one of its columns. If not, [`RowQuery`] has the engine make them, on the same
//! threads. It returns `None` for any other graph, for one whose data is an error, for one past the
//! budget, and after a Ctrl-C. The caller then builds the graph the other way, which also finds the
//! error and its text. So this reports no error but a bug, a panic of one of its threads, and what
//! a statement returns cannot depend on the number of threads.
//!
//! The threads read the copies that the statement made of its tables in one read transaction, so
//! all of them see one state of the tables. None of them uses the database.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::iter::repeat;
use std::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use partiql_graph::materialize::{has_distinct_aliases, ElementCost, ElementId};
use partiql_logical::{
    BindingsOp, EdgeEndDef, ElementTableDef, PathComponent, PropertyGraphDef, ValueExpr, VarRefType,
};
use partiql_value::{
    BindingsName, DateTime, EdgeDirection, EdgeEnds, ElementIds, GEdgeId, GElemRef, GNodeId,
    GraphTopology, TopologyBuilder, Value,
};
use partiql_vm::source::field_matches;
use partiql_vm::value::{PayloadValue, VmGraph};
use smallvec::SmallVec;

use crate::catalog::{canonical_name, read_units, RowBlock, SnapshotCatalog};
use crate::interrupt;
use crate::row_codec::{
    decode_scalar, take_array, take_byte, take_str, GraphRead, Scalar, MAX_CONTAINER_ELEMENTS,
    MAX_FIELDS_PER_ROW, MAX_NAME_LEN_BYTES, MAX_RECURSION_DEPTH, TAG_BAG, TAG_GRAPH, TAG_LIST,
    TAG_MISSING, TAG_TUPLE,
};
use crate::session::graph_edits::{Became, Before, Costs, Edits, Step};
use crate::session::graph_queries::RowQuery;
use crate::session::property_graph::{row_units, ROW_BYTES_PER_UNIT};
use crate::session::value::{date_to_value, time_to_value, timestamp_to_value, VALUE_BYTES};
use crate::session::QUERY_STACK;

/// The rows that a thread takes at a time. A table of fewer is read on the caller's thread.
pub(super) const PART_ROWS: usize = 8192;
/// A thread adds its graph work to the count that all share when it has this much.
const SHARED_UNITS: usize = 4096;

/// A graph and the graph work it took, as `BuildCost` has them.
pub(super) struct Built {
    pub(super) graph: Arc<VmGraph>,
    pub(super) units: usize,
    pub(super) needed: usize,
    /// Each vertex table and then each edge table, for [`update`].
    pub(super) tables: Vec<Elements>,
    /// Whether it can depend on the date.
    pub(super) reads_today: bool,
}

/// The elements of an element table in a kept graph.
#[derive(Debug, Default)]
pub(crate) struct Elements {
    /// How many there are. They follow those of the table before.
    pub(super) count: usize,
    /// How many rows the table has. A row that a filter drops has no element.
    rows: usize,
    /// The graph work that the rows took.
    units: usize,
    /// The units that had to be left at the first of them.
    needed: usize,
    /// The units of each row. `None` if they do not fit in there.
    costs: Option<Costs>,
    /// Their ids, by their position in the table, once an [`update`] has read them.
    ids: Option<IdSet>,
}

impl Elements {
    /// Adds a part, whose rows follow those here.
    fn add(&mut self, part: &Part) {
        self.count += part.ids.len();
        self.rows += part.rows;
        self.needed = self.needed.max(self.units + part.needed);
        self.units += part.units;
        self.costs = (self.costs.take().zip(part.costs.as_ref()))
            .and_then(|(mut costs, more)| costs.append(more).map(|()| costs));
    }

    pub(crate) fn forget_ids(&mut self) {
        self.ids = None;
    }

    fn without_ids(&self) -> Self {
        Elements {
            costs: self.costs.clone(),
            ids: None,
            ..*self
        }
    }

    /// All that it knows but the ids.
    #[cfg(test)]
    pub(super) fn costs(&self) -> impl std::fmt::Debug + '_ {
        (
            self.count,
            self.rows,
            self.units,
            self.needed,
            self.costs.as_ref().map(Costs::all),
        )
    }

    /// The memory that its ids and costs take.
    pub(crate) fn heap_bytes(&self) -> usize {
        let costs = self.costs.as_ref().map_or(0, Costs::heap_bytes);
        costs + self.ids.as_ref().map_or(0, IdSet::heap_bytes)
    }
}

/// The units of `tables` and those that had to be left at the first row, as [`Built`] has them.
pub(super) fn cost(tables: &[Elements]) -> (usize, usize) {
    tables.iter().fold((0, 0), |(units, needed), table| {
        (units + table.units, needed.max(units + table.needed))
    })
}

/// The size of a value: the values in it, itself included, and its bytes of text, binary data and
/// attribute names.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Size {
    pub(super) values: usize,
    pub(super) text: usize,
}

impl Size {
    pub(super) fn add(&mut self, other: Size) {
        self.values += other.values;
        self.text += other.text;
    }

    /// The bytes that copying the value out of the engine counts.
    pub(super) fn copied(self) -> usize {
        self.values * VALUE_BYTES + self.text
    }
}

/// What a column of the row query reads: an attribute of the row, by the name in the definition.
pub(super) type Column<'a> = &'a BindingsName<'static>;

/// An element table whose rows come one by one from those of a stored table.
pub(super) struct TableRows<'a> {
    pub(super) def: &'a ElementTableDef,
    /// The stored table.
    pub(super) name: String,
    pub(super) rows: &'a Arc<RowBlock>,
    /// The vertex tables of an edge table's source and destination.
    pub(super) ends: Option<[usize; 2]>,
    pub(super) source: Source<'a>,
}

/// Where a [`TableRows`] finds the values of an element.
pub(super) enum Source<'a> {
    Columns(Plain<'a>),
    Query {
        query: RowQuery,
        /// The most bytes that a row of it can take.
        room: usize,
        now: &'a DateTime,
        /// Whether it can read the date.
        reads_today: bool,
    },
}

/// The date and the budget of the statement that builds a graph.
#[derive(Clone, Copy)]
pub(super) struct Statement<'a> {
    pub(super) now: &'a DateTime,
    /// The units of graph work that it has left.
    pub(super) left: usize,
    pub(super) threads: usize,
}

impl<'a> Statement<'a> {
    pub(super) fn new(now: &'a DateTime, graphs: &GraphRead) -> Self {
        Statement {
            now,
            left: graphs.left(),
            threads: graphs.build_threads(),
        }
    }
}

impl<'a> TableRows<'a> {
    pub(super) fn new(
        def: &'a ElementTableDef,
        catalog: &'a SnapshotCatalog,
        statement: Statement<'a>,
    ) -> Option<Self> {
        let ends = def
            .ends
            .as_ref()
            .map(|ends| ends.each_ref().map(|end| end.vertex_table));
        if let Some(plain) = Plain::new(def, catalog) {
            return Some(TableRows {
                def,
                name: plain.name.clone(),
                rows: plain.rows,
                ends,
                source: Source::Columns(plain),
            });
        }
        let query = RowQuery::new(def)?;
        let name = canonical_name(&query.table)?;
        let rows = catalog.rows(&name)?;
        Some(TableRows {
            def,
            rows,
            ends,
            source: Source::Query {
                room: statement.left.saturating_mul(ROW_BYTES_PER_UNIT),
                now: statement.now,
                reads_today: query.reads_today(&name, statement.now)?,
                query,
            },
            name,
        })
    }

    fn reads_today(&self) -> bool {
        match self.source {
            Source::Columns(_) => false,
            Source::Query { reads_today, .. } => reads_today,
        }
    }

    /// The ids of the source and of the destination vertex table. `None` for a vertex table.
    fn end_ids(&self, def: &PropertyGraphDef) -> Option<Vec<ElementId>> {
        let id = |table: &usize| Some(ElementId::new(&def.vertex_tables.get(*table)?.alias));
        self.ends.as_ref()?.iter().map(id).collect()
    }
}

/// An element table that is a table, with only columns of it for keys and properties.
pub(super) struct Plain<'a> {
    pub(super) def: &'a ElementTableDef,
    pub(super) name: String,
    pub(super) rows: &'a Arc<RowBlock>,
    pub(super) key: Vec<Column<'a>>,
    /// The columns of the source and the destination key, in the order of the vertex table's
    /// `KEY`, and the position of the vertex table.
    pub(super) ends: Option<[(Vec<Column<'a>>, usize); 2]>,
    pub(super) properties: Vec<(Arc<str>, Column<'a>)>,
}

impl<'a> Plain<'a> {
    pub(super) fn new(def: &'a ElementTableDef, catalog: &'a SnapshotCatalog) -> Option<Self> {
        let [BindingsOp::Scan(scan), BindingsOp::Project(project), BindingsOp::Sink] =
            def.rows.operators().as_slice()
        else {
            return None;
        };
        let ValueExpr::DBRef(table) = &scan.expr else {
            return None;
        };
        let [table] = table.path.as_slice() else {
            return None;
        };
        if scan.at_key.is_some() {
            return None;
        }
        let is_row = |expr: &ValueExpr| match expr {
            ValueExpr::VarRef(BindingsName::CaseInsensitive(name), VarRefType::Local) => {
                **name == scan.as_key
            }
            _ => false,
        };
        // The columns that `ElementTableDef` lists, in its order
        let mut exprs = project.exprs.iter().map(|(_, expr)| expr);
        if !is_row(exprs.next()?) {
            return None;
        }
        let mut columns = exprs.map(|expr| match expr {
            ValueExpr::Path(row, steps) if is_row(row) => match steps.as_slice() {
                [PathComponent::Key(name)] => Some(name),
                _ => None,
            },
            _ => None,
        });
        let mut take = |n: usize| -> Option<Vec<Column<'a>>> {
            (0..n).map(|_| columns.next().flatten()).collect()
        };
        let key = take(def.key.len())?;
        let ends = match &def.ends {
            None => None,
            Some([source, target]) => {
                let mut end = |end: &EdgeEndDef| {
                    let columns = take(end.key.len())?;
                    let ordered = end.key_order.iter().map(|at| columns.get(*at).copied());
                    Some((ordered.collect::<Option<_>>()?, end.vertex_table))
                };
                Some([end(source)?, end(target)?])
            }
        };
        let properties = take(def.properties.len())?;
        let names = def.properties.iter().map(|name| Arc::from(name.as_str()));
        let properties = names.zip(properties).collect();
        let name = canonical_name(table)?;
        Some(Plain {
            def,
            rows: catalog.rows(&name)?,
            name,
            key,
            ends,
            properties,
        })
    }
}

/// An attribute of a row.
pub(super) struct Attribute<'a> {
    pub(super) name: &'a str,
    /// Where its value starts in the row.
    pub(super) at: usize,
    /// `None` if it is MISSING.
    pub(super) size: Option<Size>,
}

/// The size of the value at `cursor`, which moves past it. `None` for what [`build`] leaves to
/// the engine: a graph, a value the engine would not read, and a value that has no PartiQL value.
fn measure(row: &[u8], cursor: &mut usize, depth: u32) -> Option<Size> {
    if depth > MAX_RECURSION_DEPTH {
        return None;
    }
    let mut size = Size { values: 1, text: 0 };
    let tag = take_byte(row, cursor).ok()?;
    match tag {
        TAG_TUPLE => {
            for _ in 0..take_count(row, cursor, MAX_FIELDS_PER_ROW)? {
                size.text += take_name(row, cursor)?.len();
                size.add(measure(row, cursor, depth + 1)?);
            }
        }
        TAG_LIST | TAG_BAG => {
            for _ in 0..take_count(row, cursor, MAX_CONTAINER_ELEMENTS)? {
                size.add(measure(row, cursor, depth + 1)?);
            }
        }
        TAG_GRAPH => return None,
        _ => match decode_scalar(tag, row, cursor).ok()? {
            Scalar::Str(s) => size.text += s.len(),
            Scalar::Bytes(b) => size.text += b.len(),
            Scalar::Json(json) => size.text += json.view().as_bytes().len(),
            Scalar::Date(d) if date_to_value(d).is_none() => return None,
            Scalar::Timestamp(t) if timestamp_to_value(t).is_none() => return None,
            _ => {}
        },
    }
    Some(size)
}

fn take_count(row: &[u8], cursor: &mut usize, most: u32) -> Option<u32> {
    let count = u32::from_le_bytes(take_array(row, cursor).ok()?);
    (count <= most).then_some(count)
}

fn take_name<'a>(row: &'a [u8], cursor: &mut usize) -> Option<&'a str> {
    let len = take_count(row, cursor, MAX_NAME_LEN_BYTES)?;
    take_str(row, cursor, len).ok()
}

/// Reads the attributes of `row` into `attributes` and returns the row's size. `None` as in
/// [`measure`], and for a row that is not a tuple.
pub(super) fn read_row<'a>(row: &'a [u8], attributes: &mut Vec<Attribute<'a>>) -> Option<Size> {
    attributes.clear();
    let cursor = &mut 0;
    if take_byte(row, cursor).ok()? != TAG_TUPLE {
        return None;
    }
    let mut size = Size { values: 1, text: 0 };
    for _ in 0..take_count(row, cursor, MAX_FIELDS_PER_ROW)? {
        let name = take_name(row, cursor)?;
        let at = *cursor;
        let of_value = measure(row, cursor, 1)?;
        size.text += name.len();
        size.add(of_value);
        attributes.push(Attribute {
            name,
            at,
            size: (row[at] != TAG_MISSING).then_some(of_value),
        });
    }
    (*cursor == row.len()).then_some(size)
}

/// The names of attributes, each kept once. A row has few, in about the same places as the row
/// before it.
#[derive(Default)]
struct Names(Vec<Arc<str>>);

impl Names {
    /// `name`, which is likely the one at `at`.
    fn get(&mut self, at: usize, name: &str) -> Arc<str> {
        /// The most names that are kept. A table has more only if its rows are used as maps.
        const MOST: usize = 256;
        let likely = self.0.get(at).filter(|kept| ***kept == *name);
        let kept = likely.or_else(|| self.0.iter().find(|kept| ***kept == *name));
        if let Some(kept) = kept {
            return Arc::clone(kept);
        }
        let new: Arc<str> = name.into();
        if self.0.len() < MOST {
            self.0.push(Arc::clone(&new));
        }
        new
    }
}

/// The value at `cursor`, which [`measure`] has accepted.
fn read_value(row: &[u8], cursor: &mut usize, names: &mut Names) -> Option<PayloadValue> {
    let tag = take_byte(row, cursor).ok()?;
    let datetime = |value: DateTime| Value::from(value).try_into().ok();
    Some(match tag {
        TAG_TUPLE => {
            let count = take_count(row, cursor, MAX_FIELDS_PER_ROW)?;
            let mut fields = Vec::new();
            for at in 0..count as usize {
                let name = names.get(at, take_name(row, cursor)?);
                fields.push((name, read_value(row, cursor, names)?));
            }
            PayloadValue::tuple(fields)
        }
        TAG_LIST | TAG_BAG => {
            let count = take_count(row, cursor, MAX_CONTAINER_ELEMENTS)?;
            let items: Option<Vec<_>> =
                (0..count).map(|_| read_value(row, cursor, names)).collect();
            match tag {
                TAG_LIST => PayloadValue::list(items?),
                _ => PayloadValue::bag(items?),
            }
        }
        _ => match decode_scalar(tag, row, cursor).ok()? {
            Scalar::Null => PayloadValue::NULL,
            Scalar::Missing => PayloadValue::MISSING,
            Scalar::Bool(b) => b.into(),
            Scalar::I64(i) => i.into(),
            Scalar::F64(f) => f.into(),
            Scalar::Str(s) => s.to_string().into(),
            Scalar::Decimal(d) => Value::from(d).try_into().ok()?,
            Scalar::Bytes(b) => Value::Blob(Box::new(b.to_vec())).try_into().ok()?,
            Scalar::Json(json) => Value::from(json).try_into().ok()?,
            Scalar::Date(d) => datetime(date_to_value(d)?)?,
            Scalar::Time(t) => datetime(time_to_value(t))?,
            Scalar::Timestamp(t) => datetime(timestamp_to_value(t)?)?,
        },
    })
}

/// Ids of elements, by their text. Threads add to it and read it without a lock.
#[derive(Debug)]
struct IdSet {
    /// Seeded, so a table's author cannot choose keys that share a hash.
    hasher: RandomState,
    /// Zero, or half of an id's hash above one more than its element's position. The length is a
    /// power of two, and a quarter or more of it stays zero.
    slots: Vec<AtomicU64>,
}

/// The place of an id in an [`IdSet`]: where to start looking, and what its slot has above the
/// position.
struct Place {
    start: usize,
    tag: u64,
}

impl IdSet {
    /// A set with room for `n` ids.
    fn new(n: usize) -> Self {
        let slots = Self::slots_for(n).next_power_of_two();
        IdSet {
            hasher: RandomState::new(),
            slots: (0..slots).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    /// The fewest slots for `n` ids.
    fn slots_for(n: usize) -> usize {
        n + n / 3 + 1
    }

    fn heap_bytes(&self) -> usize {
        size_of_val(&*self.slots)
    }

    fn place(&self, id: &str) -> Place {
        let hash = self.hasher.hash_one(id);
        Place {
            start: hash as usize,
            tag: hash & !u64::from(u32::MAX),
        }
    }

    fn slots(&self, place: &Place) -> impl Iterator<Item = &AtomicU64> {
        let start = place.start;
        (0..self.slots.len())
            .map(move |i| &self.slots[start.wrapping_add(i) & (self.slots.len() - 1)])
    }

    /// The position that `slot` has, if its tag is `tag`.
    fn position(slot: u64, tag: u64) -> Option<u32> {
        (slot & !u64::from(u32::MAX) == tag).then_some((slot as u32).wrapping_sub(1))
    }

    /// Adds `id`, the id of the element at `at`. False if it has the id already. `id_of` gives
    /// the ids of the elements that were added.
    fn add<'a>(&self, id: &str, at: u32, id_of: impl Fn(u32) -> Option<&'a str>) -> bool {
        let place = self.place(id);
        let new = place.tag | u64::from(at.wrapping_add(1));
        for slot in self.slots(&place) {
            // A slot only names an element, whose id is there before any thread starts, so there
            // is nothing else to order
            let relaxed = Ordering::Relaxed;
            let Err(taken) = slot.compare_exchange(0, new, relaxed, relaxed) else {
                return true;
            };
            if Self::position(taken, place.tag).is_some_and(|at| id_of(at) == Some(id)) {
                return false;
            }
        }
        false
    }

    /// The position of the element with `id`.
    fn find<'a>(&self, id: &str, id_of: impl Fn(u32) -> Option<&'a str>) -> Option<u32> {
        let place = self.place(id);
        self.slots(&place)
            .map(|slot| slot.load(Ordering::Relaxed))
            .take_while(|slot| *slot != 0)
            .filter_map(|slot| Self::position(slot, place.tag))
            .find(|at| id_of(*at) == Some(id))
    }
}

/// A thread panicked, or the build miscounted. Either is a bug.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Bug;

/// The threads that build a graph, the caller's own included. The others live only as long as one
/// call of [`Workers::in_parts`], and they read nothing but memory that the caller filled: the
/// database and its transactions stay on the caller's thread.
struct Workers {
    threads: usize,
    bug: AtomicBool,
    /// Whether a Ctrl-C stops the build before its next part.
    stopped: fn() -> bool,
    /// Every part panics.
    #[cfg(test)]
    panics: bool,
}

#[cfg(test)]
thread_local! {
    /// Whether the builds that this thread asks for panic.
    pub(super) static PANIC_IN_BUILDS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Whether they lose a payload.
    pub(super) static LOSE_A_PAYLOAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Workers {
    fn new(threads: usize) -> Self {
        Workers {
            threads,
            bug: AtomicBool::new(false),
            stopped: interrupt::requested,
            #[cfg(test)]
            panics: PANIC_IN_BUILDS.get(),
        }
    }

    /// What `work` gives for each part of `n` rows, in the order of the rows. `None` once it gives
    /// `None` for a part or panics; the other threads stop after the part they have.
    fn in_parts<T: Send>(
        &self,
        n: usize,
        work: impl Fn(Range<usize>) -> Option<T> + Sync,
    ) -> Option<Vec<T>> {
        let parts = n.div_ceil(PART_ROWS);
        let (next, failed) = (AtomicUsize::new(0), AtomicBool::new(false));
        let run = || {
            let mut done = vec![];
            while !failed.load(Ordering::Relaxed) {
                let part = next.fetch_add(1, Ordering::Relaxed);
                if part >= parts {
                    break;
                }
                let start = part * PART_ROWS;
                let rows = start..n.min(start + PART_ROWS);
                // What a panic leaves half done is not read again, since the whole build fails
                let work = || {
                    #[cfg(test)]
                    assert!(!self.panics, "a panic of a test");
                    // Left to the engine, which stops with the error at its first row
                    if (self.stopped)() {
                        return None;
                    }
                    work(rows)
                };
                match catch_unwind(AssertUnwindSafe(work)) {
                    Ok(Some(result)) => done.push((part, result)),
                    Ok(None) => failed.store(true, Ordering::Relaxed),
                    Err(_) => {
                        self.bug.store(true, Ordering::Relaxed);
                        failed.store(true, Ordering::Relaxed);
                    }
                }
            }
            done
        };
        let threads = self.threads.min(parts);
        let mut done = thread::scope(|scope| {
            // If the system has no thread to give, the others do its work
            let start = |_| {
                let thread = thread::Builder::new().stack_size(QUERY_STACK);
                thread.spawn_scoped(scope, run).ok()
            };
            let helpers: Vec<_> = (1..threads).map_while(start).collect();
            let mut done = run();
            for helper in helpers {
                match helper.join() {
                    Ok(more) => done.extend(more),
                    Err(_) => self.bug.store(true, Ordering::Relaxed),
                }
            }
            done
        });
        if failed.into_inner() || self.bug.load(Ordering::Relaxed) {
            return None;
        }
        done.sort_unstable_by_key(|(part, _)| *part);
        Some(done.into_iter().map(|(_, result)| result).collect())
    }

    /// The set of the first `n` ids of `id_of`, or `None` if two are the same.
    fn distinct_ids<'a>(
        &self,
        n: usize,
        id_of: impl Fn(u32) -> Option<&'a str> + Sync,
    ) -> Option<IdSet> {
        self.more_distinct_ids(None, 0, n, id_of)
    }

    /// The set of the first `n` ids of `id_of`, or `None` if two are the same. `ids` is the set of
    /// the first `had`, if there is one.
    fn more_distinct_ids<'a>(
        &self,
        ids: Option<IdSet>,
        had: usize,
        n: usize,
        id_of: impl Fn(u32) -> Option<&'a str> + Sync,
    ) -> Option<IdSet> {
        let ids = ids.filter(|ids| IdSet::slots_for(n) <= ids.slots.len());
        let had = if ids.is_some() { had } else { 0 };
        let ids = ids.unwrap_or_else(|| IdSet::new(n));
        self.in_parts(n - had, |part| {
            for at in part {
                let at = u32::try_from(had + at).ok()?;
                ids.add(id_of(at)?, at, &id_of).then_some(())?;
            }
            Some(())
        })?;
        Some(ids)
    }
}

/// The size of `value`. `None` for a value that a kept graph cannot have.
pub(super) fn size_of_value(value: &Value) -> Option<Size> {
    let mut size = Size { values: 1, text: 0 };
    match value {
        Value::Tuple(tuple) => {
            for (name, value) in tuple.pairs() {
                size.text += name.len();
                size.add(size_of_value(value)?);
            }
        }
        Value::List(list) => {
            for value in list.iter() {
                size.add(size_of_value(value)?);
            }
        }
        Value::Bag(bag) => {
            for value in bag.iter() {
                size.add(size_of_value(value)?);
            }
        }
        Value::String(text) => size.text += text.len(),
        Value::Blob(bytes) => size.text += bytes.len(),
        Value::Json(json) => size.text += json.view().as_bytes().len(),
        Value::Graph(_) | Value::Variant(_) => return None,
        _ => {}
    }
    Some(size)
}

/// The elements of some rows of a table.
#[derive(Default)]
struct Part {
    /// How many rows. One that a filter drops has no element.
    rows: usize,
    ids: ElementIds,
    /// One for each edge.
    ends: Vec<EdgeEnds>,
    payloads: Vec<Option<PayloadValue>>,
    units: usize,
    /// As [`Built::needed`], from the first of these rows.
    needed: usize,
    /// As [`Elements::costs`].
    costs: Option<Costs>,
}

/// A row that is on its way into a [`Part`].
struct NewRow {
    /// The units that the part had before it.
    before: usize,
    /// What the engine would copy of it.
    copied: Size,
    /// The bytes of its id and those of its ends.
    ids: usize,
    /// The columns that are no properties of an element that has the others.
    left_out: usize,
    /// The properties' tuple.
    properties: Size,
}

impl NewRow {
    /// Counts the property `name`.
    fn property(&mut self, name: &str, value: Size) {
        self.properties.text += name.len();
        self.properties.add(value);
    }
}

impl Part {
    /// Starts with `row`, which takes the units of reading it.
    fn start(&mut self, row: &[u8]) -> NewRow {
        let before = self.units;
        self.rows += 1;
        self.units += read_units(row);
        NewRow {
            before,
            copied: Size::default(),
            ids: 0,
            left_out: 0,
            properties: Size { values: 1, text: 0 },
        }
    }

    /// Adds the ends of an edge.
    fn edge(&mut self, [from, to]: [GNodeId; 2]) {
        let direction = EdgeDirection::Directed;
        self.ends.push(EdgeEnds {
            from,
            to,
            direction,
        });
    }

    /// Counts the units of `row`, which has an element, before its payload is made. So what the
    /// threads hold at once and have not taken from the budget stays small, however large a row is.
    fn count(
        &mut self,
        row: &NewRow,
        spender: &mut Spender<'_, impl Fn(usize) -> bool>,
    ) -> Option<()> {
        let needed = self.units + row_units(row.copied.copied());
        self.needed = self.needed.max(needed);
        let mut cost = ElementCost::new(row.ids, row.left_out);
        cost.add_values(row.properties.values, row.properties.text);
        self.units += cost.units();
        let (units, needed) = (self.units - row.before, needed - row.before);
        self.push_cost(|costs| costs.push(units, needed));
        spender.reach(self.units)
    }

    /// Keeps the units of a row, unless `push` finds that they do not fit.
    fn push_cost(&mut self, push: impl FnOnce(&mut Costs) -> Option<()>) {
        // Not moved out and back, since this runs for every row
        if self
            .costs
            .as_mut()
            .is_some_and(|costs| push(costs).is_none())
        {
            self.costs = None;
        }
    }

    /// Counts the units of `row`, which a filter drops.
    fn drop_row(
        &mut self,
        row: &NewRow,
        spender: &mut Spender<'_, impl Fn(usize) -> bool>,
    ) -> Option<()> {
        let units = self.units - row.before;
        self.push_cost(|costs| costs.push_without(units));
        spender.reach(self.units)
    }

    /// Whether each row has an element. `None` if that is not known.
    fn has_elements(&self) -> Option<Vec<bool>> {
        if self.ids.len() == self.rows {
            return Some(vec![true; self.rows]);
        }
        self.costs.as_ref()?.has_elements(0..self.rows).collect()
    }
}

/// Takes a part's units from the budget, some at a time.
struct Spender<'a, F> {
    /// Takes units of the statement's work, and returns whether it has them.
    spend: &'a F,
    spent: usize,
}

impl<F: Fn(usize) -> bool> Spender<'_, F> {
    fn reach(&mut self, units: usize) -> Option<()> {
        match units - self.spent >= SHARED_UNITS {
            true => self.end(units),
            false => Some(()),
        }
    }

    fn end(&mut self, units: usize) -> Option<()> {
        let more = units - std::mem::replace(&mut self.spent, units);
        (self.spend)(more).then_some(())
    }
}

/// The vertices of the graph, for the ends of an edge table.
struct Vertices<'a, F> {
    /// The ids of the table's source and destination vertex tables.
    ends: &'a [ElementId],
    /// The vertex with an id, which is of the first or the second of `ends`, for the row at a
    /// position.
    find: F,
}

/// The id whose key is `columns` of a row. `None` for a key that is not all INTEGER and STRING
/// values, or is too long. Two such keys are the same key exactly when they are the same text.
fn id_of_key<'a>(
    id: &'a mut ElementId,
    row: &[u8],
    columns: impl Iterator<Item = Option<usize>>,
) -> Option<&'a str> {
    id.clear();
    for at in columns {
        let cursor = &mut at?;
        let tag = take_byte(row, cursor).ok()?;
        let fits = match decode_scalar(tag, row, cursor).ok()? {
            Scalar::I64(i) => id.integer(i),
            Scalar::Str(s) => id.string(s),
            _ => false,
        };
        fits.then_some(())?;
    }
    Some(id.end())
}

/// The id whose key is `values`, as [`id_of_key`] gives it.
fn id_of_values<'a>(
    id: &'a mut ElementId,
    values: impl Iterator<Item = Option<&'a Value>>,
) -> Option<&'a str> {
    id.clear();
    for value in values {
        let fits = match value? {
            Value::Integer(i) => id.integer(*i),
            Value::String(s) => id.string(s),
            _ => false,
        };
        fits.then_some(())?;
    }
    Some(id.end())
}

impl TableRows<'_> {
    /// The elements of the rows `rows`. For an edge table, `vertices` has the graph's vertices.
    /// `spend` takes units of the statement's work, and returns whether it has them.
    fn part(
        &self,
        rows: Range<usize>,
        vertices: Option<&Vertices<'_, impl Fn(usize, usize, &str) -> Option<GNodeId>>>,
        spend: &impl Fn(usize) -> bool,
    ) -> Option<Part> {
        let mut part = Part {
            costs: Some(Costs::with_capacity(rows.len())),
            ..Part::default()
        };
        let mut spender = Spender { spend, spent: 0 };
        match &self.source {
            Source::Columns(plain) => plain.read(rows, vertices, &mut part, &mut spender)?,
            Source::Query {
                query, room, now, ..
            } => {
                let mut of_query = QueryRows {
                    table: self,
                    query,
                    names: Names::default(),
                    id: ElementId::new(&self.def.alias),
                    end_ids: vertices.map_or(vec![], |vertices| vertices.ends.to_vec()),
                };
                let mut stored = self.rows.rows(rows.clone()).enumerate();
                query.run(&self.name, (self.rows, rows), now, *room, |columns| {
                    let (position, row) = stored.next()?;
                    of_query.add((position, row), columns, vertices, &mut part, &mut spender)
                })?;
            }
        }
        spender.end(part.units)?;
        Some(part)
    }
}

impl Plain<'_> {
    /// Adds the elements of the rows `rows` to `part`, as [`TableRows::part`] has them.
    fn read(
        &self,
        rows: Range<usize>,
        vertices: Option<&Vertices<'_, impl Fn(usize, usize, &str) -> Option<GNodeId>>>,
        part: &mut Part,
        spender: &mut Spender<'_, impl Fn(usize) -> bool>,
    ) -> Option<()> {
        let mut names = Names::default();
        let mut attributes = vec![];
        let mut id = ElementId::new(&self.def.alias);
        let mut end_ids = vertices.map_or(vec![], |vertices| vertices.ends.to_vec());
        for (position, row) in rows.clone().zip(self.rows.rows(rows)) {
            let mut new = part.start(row);
            let mut copied = read_row(row, &mut attributes)?;
            let attributes = &attributes;
            // The first attribute of the name, as the engine reads one
            let mut column = |name: Column<'_>| {
                let found = attributes.iter().find(|a| field_matches(name, a.name))?;
                let size = found.size?;
                copied.add(size);
                Some((found.at, size))
            };
            let at = |found: Option<(usize, Size)>| found.map(|(at, _)| at);

            let mut text = 0;
            if let (Some(ends), Some(vertices)) = (&self.ends, vertices) {
                let mut nodes = [GNodeId::new(0); 2];
                let keys = ends.iter().map(|(key, _)| key).zip(&mut end_ids);
                for (end, (node, (key, id))) in nodes.iter_mut().zip(keys).enumerate() {
                    let id = id_of_key(id, row, key.iter().map(|name| at(column(name))))?;
                    *node = (vertices.find)(position, end, id)?;
                    text += id.len();
                }
                part.edge(nodes);
            }
            let id = id_of_key(&mut id, row, self.key.iter().map(|name| at(column(name))))?;
            text += id.len();
            part.ids.push(id);
            new.ids = text;

            // Each property: its name, and where its value starts
            let mut kept = stored_properties(self.def, attributes, &mut names, &mut new);
            for (name, of) in &self.properties {
                if let Some((at, of_value)) = column(of) {
                    new.property(name, of_value);
                    kept.push((Arc::clone(name), at));
                }
            }
            new.copied = copied;
            part.count(&new, spender)?;
            let fields = kept
                .into_iter()
                .map(|(name, mut at)| Some((name, read_value(row, &mut at, &mut names)?)))
                .collect::<Option<Vec<_>>>()?;
            part.payloads.push(Some(PayloadValue::tuple(fields)));
        }
        Some(())
    }
}

/// Names of properties, and where the value of each starts in the row.
type Kept = SmallVec<[(Arc<str>, usize); 8]>;

/// The properties that `PROPERTIES ALL COLUMNS` of `def` makes of the attributes of a stored row,
/// which `new` counts.
fn stored_properties(
    def: &ElementTableDef,
    attributes: &[Attribute<'_>],
    names: &mut Names,
    new: &mut NewRow,
) -> Kept {
    let mut kept = Kept::new();
    if !def.all_columns.is_empty() {
        for (i, attribute) in attributes.iter().enumerate() {
            if is_left_out(def, attribute.name) {
                new.left_out += 1;
            } else if let Some(of_value) = attribute.size {
                new.property(attribute.name, of_value);
                kept.push((names.get(i, attribute.name), attribute.at));
            }
        }
    }
    kept
}

/// Whether every `EXCEPT` list of `def` has the attribute `name`.
fn is_left_out(def: &ElementTableDef, name: &str) -> bool {
    let named = |except: &BindingsName<'_>| field_matches(except, name);
    def.all_columns
        .iter()
        .all(|except| except.iter().any(named))
}

/// Makes elements of the rows of an element table's query.
struct QueryRows<'a> {
    table: &'a TableRows<'a>,
    query: &'a RowQuery,
    names: Names,
    id: ElementId,
    end_ids: Vec<ElementId>,
}

impl QueryRows<'_> {
    /// Adds the element of the stored `row` to `part`, if it has one. `columns` is what the query
    /// gives for the row.
    fn add(
        &mut self,
        (position, row): (usize, &[u8]),
        columns: Option<Vec<Value>>,
        vertices: Option<&Vertices<'_, impl Fn(usize, usize, &str) -> Option<GNodeId>>>,
        part: &mut Part,
        spender: &mut Spender<'_, impl Fn(usize) -> bool>,
    ) -> Option<()> {
        let mut new = part.start(row);
        let mut attributes = vec![];
        // Also for a row without an element: it can have a value that is an error to read
        let of_row = read_row(row, &mut attributes)?;
        let Some(columns) = columns else {
            return part.drop_row(&new, spender);
        };
        let mut columns = columns.into_iter();
        let whole = columns.next()?;
        new.copied = match self.query.stored_row {
            true => of_row,
            false => size_of_value(&whole)?,
        };
        for column in columns.as_slice() {
            if *column != Value::Missing {
                new.copied.add(size_of_value(column)?);
            }
        }
        let def = self.table.def;
        let key: Vec<Value> = columns.by_ref().take(def.key.len()).collect();
        if let (Some(ends), Some(vertices)) = (&def.ends, vertices) {
            let mut nodes = [GNodeId::new(0); 2];
            for (at, (end, id)) in ends.iter().zip(&mut self.end_ids).enumerate() {
                let key: Vec<Value> = columns.by_ref().take(end.key.len()).collect();
                let id = id_of_values(id, end.key_order.iter().map(|at| key.get(*at)))?;
                nodes[at] = (vertices.find)(position, at, id)?;
                new.ids += id.len();
            }
            part.edge(nodes);
        }
        let id = id_of_values(&mut self.id, key.iter().map(Some))?;
        new.ids += id.len();
        part.ids.push(id);

        let mut fields: Vec<(Arc<str>, Property)> = Vec::new();
        if self.query.stored_row {
            let kept = stored_properties(def, &attributes, &mut self.names, &mut new);
            fields.extend(
                kept.into_iter()
                    .map(|(name, at)| (name, Property::Stored(at))),
            );
        } else {
            let Value::Tuple(whole) = whole else {
                return None;
            };
            for (at, (name, value)) in whole.into_pairs().enumerate() {
                if def.all_columns.is_empty() {
                    break;
                } else if is_left_out(def, &name) {
                    new.left_out += 1;
                } else if value != Value::Missing {
                    new.property(&name, size_of_value(&value)?);
                    fields.push((self.names.get(at, &name), Property::Made(value)));
                }
            }
        }
        for (at, (name, value)) in def.properties.iter().zip(columns).enumerate() {
            if value != Value::Missing {
                new.property(name, size_of_value(&value)?);
                fields.push((self.names.get(at, name), Property::Made(value)));
            }
        }
        part.count(&new, spender)?;
        let mut payload = Vec::with_capacity(fields.len());
        for (name, value) in fields {
            let value = match value {
                Property::Stored(mut at) => read_value(row, &mut at, &mut self.names)?,
                Property::Made(value) => value.try_into().ok()?,
            };
            payload.push((name, value));
        }
        part.payloads.push(Some(PayloadValue::tuple(payload)));
        Some(())
    }
}

/// The value of a property.
enum Property {
    /// It starts here in the stored row.
    Stored(usize),
    Made(Value),
}

/// Builds the graph of `def` from the tables of `catalog`. `None` if it is left to the engine, see
/// the module's text. It charges nothing.
pub(super) fn build(
    def: &PropertyGraphDef,
    catalog: &SnapshotCatalog,
    statement: Statement<'_>,
) -> Result<Option<Built>, Bug> {
    let workers = Workers::new(statement.threads);
    let built = build_with(def, catalog, statement, &workers);
    match workers.bug.into_inner() {
        true => Err(Bug),
        false => Ok(built),
    }
}

fn build_with(
    def: &PropertyGraphDef,
    catalog: &SnapshotCatalog,
    statement: Statement<'_>,
    workers: &Workers,
) -> Option<Built> {
    has_distinct_aliases(def).then_some(())?;
    let left = statement.left;
    let read = |table| TableRows::new(table, catalog, statement);
    let vertex_tables: Vec<_> = def.vertex_tables.iter().map(read).collect::<Option<_>>()?;
    let edge_tables: Vec<_> = def.edge_tables.iter().map(read).collect::<Option<_>>()?;
    let reads_today = vertex_tables
        .iter()
        .chain(&edge_tables)
        .any(TableRows::reads_today);
    let count = |tables: &[TableRows<'_>]| tables.iter().map(|table| table.rows.len()).sum();
    let (nodes, edges): (usize, usize) = (count(&vertex_tables), count(&edge_tables));
    // Each row costs a unit or more. This bounds the memory below, which is taken for all rows at
    // once, by the budget and not by the tables.
    if nodes.saturating_add(edges) > left {
        return None;
    }

    let mut graph = Graph {
        topology: TopologyBuilder::new(),
        payloads: Vec::with_capacity(nodes + edges),
        tables: Vec::with_capacity(vertex_tables.len() + edge_tables.len()),
        spent: AtomicUsize::new(0),
        left,
        workers,
    };
    graph.topology.reserve(nodes, edges);
    for table in &vertex_tables {
        if table.ends.is_some() {
            return None;
        }
        graph.add(table, &[], &|_, _| None)?;
    }
    let topology = &graph.topology;
    // A filter can drop rows
    let nodes = topology.node_count();
    let vertices = workers.distinct_ids(nodes, |at| topology.node_id(GNodeId::new(at)))?;
    for table in &edge_tables {
        let ends = table.end_ids(def)?;
        graph.add(table, &ends, &|topology, id| {
            let id_of = |at| topology.node_id(GNodeId::new(at));
            vertices.find(id, id_of).map(GNodeId::new)
        })?;
    }
    drop(vertices);
    let topology = &graph.topology;
    let edges = topology.edge_count();
    workers.distinct_ids(edges, |at| topology.edge_id(GEdgeId::new(at)))?;

    let (units, needed) = cost(&graph.tables);
    if units.max(needed) > left {
        return None;
    }
    let topology = graph.topology.build().ok()?;
    #[cfg(test)]
    if LOSE_A_PAYLOAD.get() {
        graph.payloads.pop();
    }
    let built = VmGraph::try_from_payloads(topology, graph.payloads);
    // The only error is a payload too many or too few, so it is a bug of this module
    let bug = |_| workers.bug.store(true, Ordering::Relaxed);
    Some(Built {
        graph: built.map_err(bug).ok()?,
        units,
        needed,
        tables: graph.tables,
        reads_today,
    })
}

/// The outcome of [`update`].
pub(super) enum Updated {
    Built(Built),
    /// The graph, and its tables without their ids, as they were.
    Not(Arc<VmGraph>, Vec<Elements>),
    /// The new graph is too large, which shows only once the old one is gone.
    TooLarge,
}

/// The graph of `def` after changes to its tables: `graph`, which [`build`] or this built before
/// them with `tables`. `edits` says for each table of `def`, by name, what became of the rows it
/// had, and `rows` has the new rows: first the changed ones that are still there, in order, then
/// the added ones. It is the graph that [`build`] gives, and there is none where that gives none,
/// and for edits that do not fit.
pub(super) fn update(
    def: &PropertyGraphDef,
    rows: &SnapshotCatalog,
    edits: &HashMap<String, Edits>,
    graph: Arc<VmGraph>,
    mut tables: Vec<Elements>,
    statement: Statement<'_>,
) -> Result<Updated, Bug> {
    let workers = Workers::new(statement.threads);
    let before = tables.iter().map(Elements::without_ids).collect();
    let planned = plan_update(def, rows, edits, &graph, &mut tables, statement, &workers);
    let updated = match planned {
        None => Updated::Not(graph, before),
        Some(planned) => {
            let reads_today = planned.reads_today;
            let built = planned.build(graph, &workers);
            built.map_or(Updated::TooLarge, |(graph, units, needed)| {
                Updated::Built(Built {
                    graph,
                    units,
                    needed,
                    tables,
                    reads_today,
                })
            })
        }
    };
    match workers.bug.into_inner() {
        true => Err(Bug),
        false => Ok(updated),
    }
}

/// All that a new graph takes beside the payloads of the one before.
struct Planned {
    /// `None` if the graph keeps the topology that it has.
    topology: Option<TopologyBuilder>,
    /// The payloads that take the place of others, by their positions before.
    replaced: Vec<(usize, Option<PayloadValue>)>,
    /// The positions before of those that are gone.
    gone: Vec<usize>,
    /// Those that are new, by the positions after that.
    added: Vec<(usize, Vec<Option<PayloadValue>>)>,
    units: usize,
    needed: usize,
    reads_today: bool,
}

impl Planned {
    /// The new graph and its cost. It moves the payloads of `graph`.
    fn build(self, graph: Arc<VmGraph>, workers: &Workers) -> Option<(Arc<VmGraph>, usize, usize)> {
        let old = Arc::clone(graph.topology());
        let mut kept = VmGraph::into_payloads(graph);
        let topology = match self.topology {
            None => old,
            Some(topology) => {
                // Before the index is built, so there are never two
                drop(old);
                topology.build().ok()?
            }
        };
        #[cfg(test)]
        let gone = match LOSE_A_PAYLOAD.get() {
            true => [&[0], &*self.gone].concat(),
            false => self.gone,
        };
        #[cfg(not(test))]
        let gone = self.gone;
        let built = (kept.try_replace(self.replaced))
            .and_then(|()| kept.try_remove(&gone))
            .and_then(|()| kept.try_extended(topology, self.added));
        // The only error is a payload out of place, so it is a bug of this module
        let bug = |_| workers.bug.store(true, Ordering::Relaxed);
        Some((built.map_err(bug).ok()?, self.units, self.needed))
    }
}

/// The new elements of a table.
struct Read {
    /// Those of the changed rows that are still there.
    changed: Vec<Part>,
    /// Those of the added rows.
    added: Vec<Part>,
    /// What became of the elements of before.
    edits: Edits,
    /// The number of elements of `added`.
    more: usize,
    /// Whether an element of before has another position in the table.
    shifts: bool,
    /// Whether a changed row has a key that it had not before.
    renames: bool,
}

impl Read {
    /// The elements of `table` after `edits`, those of its rows, where it had `before` of
    /// `elements`. `part` makes a part of the new ones, and `id_before` gives the id that the
    /// element at a position had.
    fn new<'a>(
        table: &TableRows<'_>,
        (elements, edits, before): (&Elements, &Edits, &Before),
        workers: &Workers,
        part: impl Fn(Range<usize>) -> Option<Part> + Sync,
        id_before: impl Fn(usize) -> Option<&'a str>,
    ) -> Option<Read> {
        let there = edits.count(Became::Changed);
        let more = table.rows.len().checked_sub(there)?;
        let changed = workers.in_parts(there, &part)?;
        let added = workers.in_parts(more, |rows| part(there + rows.start..there + rows.end))?;
        let now = changed.iter().map(Part::has_elements);
        let now = now.collect::<Option<Vec<_>>>()?;
        let edits = before.edits(edits, now.into_iter().flatten())?;
        let mut renames = false;
        let mut ids = changed.iter().flat_map(|part| part.ids.iter());
        for (at, became) in &edits.changed {
            renames |= match became {
                Became::Changed => id_before(*at)? != ids.next()?,
                Became::New => ids.next().is_some(),
                Became::Gone => false,
            };
        }
        drop(ids);
        let same_places = edits.count(Became::Changed) == edits.changed.len();
        Some(Read {
            shifts: !same_places || edits.end < elements.count,
            renames,
            more: added.iter().map(|part| part.ids.len()).sum(),
            changed,
            added,
            edits,
        })
    }

    /// How many elements the table has now.
    fn count(&self) -> usize {
        self.edits.left() + self.more
    }

    /// Whether the table's elements are the ones it had, with the same ids.
    fn same_ids(&self) -> bool {
        self.more == 0 && !self.shifts && !self.renames
    }

    /// The id and, for an edge table, the ends of each changed row that has an element.
    fn changed(&self) -> impl Iterator<Item = (&str, Option<EdgeEnds>)> {
        self.changed.iter().flat_map(|part| {
            let ends = part.ends.iter().copied().map(Some);
            part.ids.iter().zip(ends.chain(repeat(None)))
        })
    }
}

impl Elements {
    /// Takes the units of the changed and the removed rows off. `None` if they are not known, or if
    /// `edits` does not fit the table.
    fn forget(&mut self, edits: &Edits) -> Option<()> {
        drop(edits.steps(self.rows)?);
        let changed = edits.changed.iter().map(|(at, _)| *at);
        for at in changed.chain(edits.end..self.rows) {
            let units = self.costs.as_ref()?.units(at)?;
            self.units = self.units.checked_sub(units)?;
        }
        Some(())
    }

    /// Where the elements of the rows of `edits` are.
    pub(super) fn before(&self, edits: &Edits) -> Option<Before> {
        match self.count == self.rows {
            true => Before::new(edits, None),
            false => Before::new(edits, Some(self.costs.as_ref()?)),
        }
    }

    /// Makes these the elements after `edits`, which [`Self::forget`] had, and `read`. `id_of`
    /// gives the new id at a position in the table. `None` if two are the same, or if the units of
    /// the elements do not fit where they are kept.
    fn edit<'a>(
        &mut self,
        edits: &Edits,
        read: &Read,
        workers: &Workers,
        id_of: impl Fn(u32) -> Option<&'a str> + Sync,
    ) -> Option<()> {
        let had = self.count;
        if !edits.changed.is_empty() || edits.end < self.rows {
            let changed = read.changed.iter().map(|part| part.costs.as_ref());
            let changed = changed.collect::<Option<Vec<_>>>()?;
            let costs = self.costs.as_mut()?;
            costs.edit(edits, changed.into_iter())?;
            (self.units, self.needed) = costs.total()?;
            (self.count, self.rows) = (read.edits.left(), edits.left());
        }
        read.added.iter().for_each(|part| self.add(part));

        if read.shifts || read.renames {
            self.ids = None;
        }
        if read.more > 0 || read.renames {
            let ids = self.ids.take();
            self.ids = Some(workers.more_distinct_ids(ids, had, self.count, id_of)?);
        }
        Some(())
    }
}

/// What [`update`] changes. It has made `tables` the new ones, but only read `graph`.
fn plan_update(
    def: &PropertyGraphDef,
    rows: &SnapshotCatalog,
    edits: &HashMap<String, Edits>,
    graph: &VmGraph,
    tables: &mut [Elements],
    statement: Statement<'_>,
    workers: &Workers,
) -> Option<Planned> {
    let left = statement.left;
    let defs = def.vertex_tables.iter().chain(&def.edge_tables);
    let read: Vec<TableRows<'_>> = defs
        .map(|table| TableRows::new(table, rows, statement))
        .collect::<Option<_>>()?;
    let edits = read.iter().map(|table| edits.get(&table.name));
    let edits: Vec<&Edits> = edits.collect::<Option<_>>()?;
    if read.len() != tables.len() {
        return None;
    }
    for (elements, edits) in tables.iter_mut().zip(&edits) {
        elements.forget(edits)?;
    }
    let spent = AtomicUsize::new(tables.iter().map(|table| table.units).sum());
    let spend = |units| spent.fetch_add(units, Ordering::Relaxed) + units <= left;

    let old: &GraphTopology = graph.topology();
    let old_id = |elem| old.id(elem);
    let (node_defs, edge_defs) = read.split_at(def.vertex_tables.len());
    let (node_edits, edge_edits) = edits.split_at(def.vertex_tables.len());
    let (vertices, edge_tables) = tables.split_at_mut(def.vertex_tables.len());

    let mut nodes: Vec<Read> = Vec::with_capacity(node_defs.len());
    let mut places = Places::default();
    let (mut next, mut start) = (0, 0);
    for ((table, edits), elements) in node_defs.iter().zip(node_edits).zip(&*vertices) {
        let none = None::<&Vertices<'_, fn(usize, usize, &str) -> Option<GNodeId>>>;
        let part = |rows| table.part(rows, none, &spend);
        let id_before = |at| old_id(GElemRef::Node(node_at(next, u32::try_from(at).ok()?)?));
        let before = elements.before(edits)?;
        let of_table = (elements, *edits, &before);
        let read = Read::new(table, of_table, workers, part, id_before)?;
        places.starts.push((next, start));
        next += elements.count;
        start += read.count();
        nodes.push(read);
    }
    let same_nodes = nodes.iter().all(Read::same_ids);

    // As `Planned` has them
    let mut replaced: Vec<(usize, Option<PayloadValue>)> = Vec::new();
    let mut gone: Vec<usize> = Vec::new();
    let mut added: Vec<(usize, Vec<Option<PayloadValue>>)> = Vec::new();

    let mut topology = TopologyBuilder::new();
    if nodes.iter().any(|read| read.shifts || read.renames) {
        places.moved = Some(Vec::with_capacity(old.node_count()));
    }
    let node_tables = node_defs.iter().zip(node_edits).zip(&mut *vertices);
    for (((table, edits), elements), (at, read)) in node_tables.zip(nodes.iter_mut().enumerate()) {
        let had = elements.count;
        let (first, start) = *places.starts.get(at)?;
        let mut lost = Vec::new();
        if !same_nodes {
            topology.table(&table.def.labels);
            lost = places.add_nodes(&mut topology, old, read, (first, had))?;
        }
        let id_of = |at| topology.node_id(node_at(start, at)?);
        elements.edit(edits, read, workers, id_of)?;
        // A new node can have the key of one that is gone. Without new keys there is none
        if let (Some(moved), Some(ids)) = (&mut places.moved, &elements.ids) {
            for at in lost {
                let id = old_id(GElemRef::Node(node_at(0, u32::try_from(at).ok()?)?))?;
                if let Some(node) = ids.find(id, id_of) {
                    moved[at] = node_at(start, node)?;
                }
            }
        }
        read.payloads(had, first, &mut replaced, &mut gone, &mut added)?;
    }

    let place = |node| places.of(node);
    let node_id = |node: GNodeId| match same_nodes {
        true => old_id(GElemRef::Node(node)),
        false => topology.node_id(node),
    };
    let mut edges: Vec<Read> = Vec::with_capacity(edge_defs.len());
    let mut same_ends = true;
    let mut next = 0;
    for ((table, edits), elements) in edge_defs.iter().zip(edge_edits).zip(&*edge_tables) {
        let ends = table.ends.as_ref()?;
        let end_ids = table.end_ids(def)?;
        let before_edits = elements.before(edits)?;
        // For each changed row that is still there, its edge if it had one
        let there = edits.changed.iter().zip(&before_edits.changed);
        let there = there.filter(|((_, became), _)| *became == Became::Changed);
        let there: Vec<Option<usize>> = there.map(|(_, (at, had))| had.then_some(*at)).collect();
        let edge_before = |at: usize| Some(GEdgeId::new(u32::try_from(next + at).ok()?));
        let id_before = |at| old_id(GElemRef::Edge(edge_before(at)?));
        // Whether a vertex was looked for in a table that has no ids at hand
        let no_ids = AtomicBool::new(false);
        let read = |vertices: &[Elements]| {
            let find = |row: usize, end: usize, id: &str| {
                // Most changed edges keep their ends
                if let Some(Some(at)) = there.get(row) {
                    let before = old.ends(edge_before(*at)?)?;
                    let before = if end == 0 { before.from } else { before.to };
                    let node = place(before);
                    if node != NOWHERE && old_id(GElemRef::Node(before)) == Some(id) {
                        return Some(node);
                    }
                }
                let of = ends.get(end)?;
                let (_, start) = *places.starts.get(*of)?;
                let Some(ids) = &vertices.get(*of)?.ids else {
                    no_ids.store(true, Ordering::Relaxed);
                    return None;
                };
                node_at(start, ids.find(id, |at| node_id(node_at(start, at)?))?)
            };
            let find = Some(Vertices {
                ends: &end_ids,
                find,
            });
            let part = |rows| table.part(rows, find.as_ref(), &spend);
            let of_table = (elements, *edits, &before_edits);
            Read::new(table, of_table, workers, part, id_before)
        };
        let before = spent.load(Ordering::Relaxed);
        let mut found = match table.rows.len() > there.len() {
            true => None,
            false => read(vertices),
        };
        if found.is_none() {
            if table.rows.len() == there.len() && !no_ids.load(Ordering::Relaxed) {
                return None;
            }
            spent.store(before, Ordering::Relaxed);
            for of in ends {
                let elements = vertices.get_mut(*of)?;
                if elements.ids.is_none() {
                    let (_, start) = *places.starts.get(*of)?;
                    let id_of = |at| node_id(node_at(start, at)?);
                    elements.ids = Some(workers.distinct_ids(elements.count, id_of)?);
                }
            }
            found = read(vertices);
        }
        let found = found?;
        let ends_before = (found.edits.with_new_values()).map(|at| old.ends(edge_before(at)?));
        // They are not the same edges if one is new, which `same_ids` says
        same_ends &= found.changed().map(|(_, ends)| ends).eq(ends_before);
        next += elements.count;
        edges.push(found);
    }

    let shared = same_nodes && same_ends && edges.iter().all(Read::same_ids);
    if !shared && same_nodes {
        let mut next = 0;
        for (table, elements) in node_defs.iter().zip(&*vertices) {
            topology.table(&table.def.labels);
            topology.nodes_of(old, next..next + elements.count).ok()?;
            next += elements.count;
        }
    }
    let mut first = 0;
    for (((table, edits), elements), read) in (edge_defs.iter().zip(edge_edits))
        .zip(edge_tables)
        .zip(&mut edges)
    {
        let (had, start) = (elements.count, topology.edge_count());
        if !shared {
            topology.table(&table.def.labels);
            let mut changed = read.changed();
            for step in read.edits.steps(had)? {
                match step {
                    Step::Kept(rows) => {
                        // An edge that names a node that is gone is an error
                        let rows = first + rows.start..first + rows.end;
                        topology.edges_of(old, rows, place).ok()?;
                    }
                    Step::Changed(_) | Step::New => {
                        let (id, ends) = changed.next()?;
                        let EdgeEnds {
                            from,
                            to,
                            direction,
                        } = ends?;
                        topology.edge(id, from, to, direction).ok()?;
                    }
                    Step::Gone(_) => {}
                }
            }
            for part in &read.added {
                topology.edges(&part.ids, &part.ends).ok()?;
            }
        }
        let id_of =
            |at| topology.edge_id(GEdgeId::new(u32::try_from(start).ok()?.checked_add(at)?));
        elements.edit(edits, read, workers, id_of)?;
        let first_payload = old.node_count() + first;
        read.payloads(had, first_payload, &mut replaced, &mut gone, &mut added)?;
        first += had;
    }

    let (units, needed) = cost(tables);
    if units.max(needed) > left {
        return None;
    }
    Some(Planned {
        topology: (!shared).then_some(topology),
        replaced,
        gone,
        added,
        units,
        needed,
        reads_today: read.iter().any(TableRows::reads_today),
    })
}

/// The places in a new graph of the nodes of the graph before it.
#[derive(Default)]
struct Places {
    /// Where each vertex table starts in the graph before and in the new one.
    starts: Vec<(usize, usize)>,
    /// The place of each node. `None` if each is as far from the start of its table as before.
    moved: Option<Vec<GNodeId>>,
}

impl Places {
    /// The place of `node`, or [`NOWHERE`].
    fn of(&self, node: GNodeId) -> GNodeId {
        if let Some(moved) = &self.moved {
            return moved.get(node.index()).copied().unwrap_or(NOWHERE);
        }
        // In the last table that starts before it
        let table = self.starts.partition_point(|(old, _)| *old <= node.index());
        let start = self.starts.get(table.wrapping_sub(1));
        let place = start.and_then(|(old, new)| {
            let at = u32::try_from(node.index() - old).ok()?;
            node_at(*new, at)
        });
        place.unwrap_or(NOWHERE)
    }

    /// Adds to `topology` the nodes of a table that had `count` in `old`, from `first` on, after
    /// the changes of `read`. Tables come in order. Returns the nodes of `old` that are gone or
    /// have another id, if [`Self::moved`] is wanted: their place is [`NOWHERE`] so far.
    fn add_nodes(
        &mut self,
        topology: &mut TopologyBuilder,
        old: &GraphTopology,
        read: &Read,
        (first, count): (usize, usize),
    ) -> Option<Vec<usize>> {
        let mut lost = Vec::new();
        let mut changed = read.changed();
        for step in read.edits.steps(count)? {
            let to = topology.node_count();
            match step {
                Step::Kept(rows) => {
                    let rows = first + rows.start..first + rows.end;
                    if let Some(moved) = &mut self.moved {
                        for at in 0..rows.len() {
                            moved.push(node_at(to, u32::try_from(at).ok()?)?);
                        }
                    }
                    topology.nodes_of(old, rows).ok()?;
                }
                Step::Changed(at) => {
                    let (id, _) = changed.next()?;
                    let node = topology.node(id).ok()?;
                    let before = node_at(first, u32::try_from(at).ok()?)?;
                    if let Some(moved) = &mut self.moved {
                        if old.id(GElemRef::Node(before)) == Some(id) {
                            moved.push(node);
                        } else {
                            lost.push(before.index());
                            moved.push(NOWHERE);
                        }
                    }
                }
                Step::New => {
                    topology.node(changed.next()?.0).ok()?;
                }
                Step::Gone(rows) => {
                    if let Some(moved) = &mut self.moved {
                        lost.extend(first + rows.start..first + rows.end);
                        moved.resize(moved.len() + rows.len(), NOWHERE);
                    }
                }
            }
        }
        for part in &read.added {
            topology.nodes(&part.ids).ok()?;
        }
        Some(lost)
    }
}

/// No node of a graph.
const NOWHERE: GNodeId = GNodeId::new(u32::MAX);

impl Read {
    /// Moves the payloads out, where `first` is the position before of the table's first one. The
    /// table had `count`.
    fn payloads(
        &mut self,
        count: usize,
        first: usize,
        replaced: &mut Vec<(usize, Option<PayloadValue>)>,
        gone: &mut Vec<usize>,
        added: &mut Vec<(usize, Vec<Option<PayloadValue>>)>,
    ) -> Option<()> {
        let changed = self.changed.iter_mut();
        let mut changed = changed.flat_map(|part| part.payloads.drain(..));
        for (at, became) in &self.edits.changed {
            let at = first + at;
            match became {
                Became::Changed => replaced.push((at, changed.next()?)),
                Became::Gone => gone.push(at),
                Became::New => added.push((at - gone.len(), vec![changed.next()?])),
            }
        }
        gone.extend(first + self.edits.end..first + count);
        let end = first + count - gone.len();
        let new = self.added.iter_mut();
        added.extend(new.map(|part| (end, std::mem::take(&mut part.payloads))));
        Some(())
    }
}

/// The node at `at` in the vertex table whose first node is at `start`.
fn node_at(start: usize, at: u32) -> Option<GNodeId> {
    let start = u32::try_from(start).ok()?;
    start.checked_add(at).map(GNodeId::new)
}

/// The graph so far.
struct Graph<'a> {
    topology: TopologyBuilder,
    payloads: Vec<Option<PayloadValue>>,
    tables: Vec<Elements>,
    /// The units of `left` that are taken, those of a table that is not added yet included.
    spent: AtomicUsize,
    left: usize,
    workers: &'a Workers,
}

impl Graph<'_> {
    /// Adds the elements of `table`. For an edge table, `ends` has the ids of the source and of
    /// the destination vertex table, and `find` gives the vertex of an id.
    fn add(
        &mut self,
        table: &TableRows<'_>,
        ends: &[ElementId],
        find: &(impl Fn(&TopologyBuilder, &str) -> Option<GNodeId> + Sync),
    ) -> Option<()> {
        let spend = |units| self.spent.fetch_add(units, Ordering::Relaxed) + units <= self.left;
        let topology = &self.topology;
        let find = |_, _, id: &str| find(topology, id);
        let vertices = table.ends.is_some().then_some(Vertices { ends, find });
        let parts = self.workers.in_parts(table.rows.len(), |rows| {
            table.part(rows, vertices.as_ref(), &spend)
        })?;

        self.topology.table(&table.def.labels);
        let mut elements = Elements {
            costs: Some(Costs::with_capacity(table.rows.len())),
            ..Elements::default()
        };
        for mut part in parts {
            match table.ends {
                None => self.topology.nodes(&part.ids).ok()?,
                Some(_) => self.topology.edges(&part.ids, &part.ends).ok()?,
            }
            self.payloads.append(&mut part.payloads);
            elements.add(&part);
        }
        self.tables.push(elements);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_come_in_order_on_any_number_of_threads() {
        for n in [0, 1, PART_ROWS, PART_ROWS + 1, 9 * PART_ROWS + 5] {
            for threads in [1, 2, 8, 64] {
                let parts = Workers::new(threads).in_parts(n, Some).unwrap();
                let rows: Vec<usize> = parts.into_iter().flatten().collect();
                assert!(rows == (0..n).collect::<Vec<_>>(), "{n} on {threads}");
            }
        }
    }

    #[test]
    fn one_thread_is_the_callers() {
        let caller = thread::current().id();
        let same = |_| (thread::current().id() == caller).then_some(());
        assert!(Workers::new(1).in_parts(9 * PART_ROWS, same).is_some());
    }

    /// The caller gets no result, whichever thread panics, and no thread is left.
    #[test]
    fn a_panic_of_any_thread_ends_the_work() {
        for threads in [1, 8] {
            for bad in [0, 3 * PART_ROWS, 8 * PART_ROWS] {
                let workers = Workers::new(threads);
                let work = |rows: Range<usize>| {
                    assert_ne!(rows.start, bad, "a panic of this test");
                    Some(())
                };
                assert!(workers.in_parts(9 * PART_ROWS, work).is_none());
                assert!(workers.bug.into_inner());
            }
        }
    }

    #[test]
    fn a_ctrl_c_stops_the_work_before_its_next_part() {
        for threads in [1, 8] {
            let mut workers = Workers::new(threads);
            workers.stopped = || true;
            let work = |_| -> Option<()> { panic!("a part ran") };
            assert!(workers.in_parts(9 * PART_ROWS, work).is_none());
            assert!(!workers.bug.into_inner());
        }
    }

    #[test]
    fn an_id_set_finds_what_it_has() {
        let ids: Vec<String> = (0..1000).map(|i| format!("[{i}]")).collect();
        let id_of = |at: u32| ids.get(at as usize).map(String::as_str);
        let set = Workers::new(1).distinct_ids(ids.len(), id_of).unwrap();
        for (at, id) in ids.iter().enumerate() {
            assert_eq!(set.find(id, id_of), Some(at as u32));
        }
        assert_eq!(set.find("[1000]", id_of), None);
        assert_eq!(IdSet::new(0).find("", id_of), None);
        let twice = |at: u32| id_of(at % 999);
        assert!(Workers::new(1).distinct_ids(ids.len(), twice).is_none());
    }
}
