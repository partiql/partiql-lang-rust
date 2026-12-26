//! Property graphs over tables (SQL/PGQ §9.5, §11.19): how `_property_graphs` stores a
//! definition, and how a statement builds the graphs it reads.
//!
//! A definition is stored as the text of its `CREATE PROPERTY GRAPH`. Every statement that names
//! the graph parses the text and checks it again, with the parser and the rules that a user's
//! text goes through, so a row that a file's author crafted, or a table that is gone, fails that
//! graph only.
//!
//! A statement builds the graphs it names from their tables before it runs. The definitions and
//! the rows are copied in one read transaction, so all the property graphs of a statement see one
//! state of the tables. The other tables of the statement are read as it runs.
//!
//! The session's cache keeps a built graph for the next statements. A statement reuses it when its
//! own read transaction sees the same definition and the same version of every table the graph
//! reads ([`GraphSource`]), so a kept graph is the one the statement would build.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use partiql_ast::ast;
use partiql_catalog::catalog::{FunctionEntry, ReadOnlyCatalog, SharedCatalog, TypeEntry};
use partiql_common::catalog::{CatalogId, EntryId, ObjectId};
use partiql_common::pretty::ToPretty;
use partiql_common::quote::quoted_name;
use partiql_common::syntax::line_offset_tracker::LineOffsetTracker;
use partiql_graph::materialize::{MaterializeError, Materializer};
use partiql_json_item::ClockDate;
use partiql_logical::{BindingsOp, LogicalPlan, LogicalStatement, PropertyGraphDef};
use partiql_value::{BindingsName, DateTime};
use partiql_vm::value::VmGraph;
use partiql_vm::{
    CompilationCatalog, CompilationContext, CompiledPlan, EngineError, EvaluationMode,
    ExecutionCatalog, ExecutionContext, ExecutionResult, PartiQLVM, PlanCompiler,
};

use crate::catalog::{
    canonical_name, hash_to_entry_id, table_type, PropertyGraphs, RowBlock, SnapshotCatalog,
    OVER_BUDGET,
};
use crate::change_log::Changes;
use crate::common;
use crate::graph_cache::{BuildCost, BuiltGraph, Failed, GraphSource, Parts, RowSizes};
use crate::interrupt::{self, INTERRUPTED};
use crate::lexer::{PartiqlLexer, Token};
use crate::row_codec::{
    serialize_name_row, take_array, take_byte, take_str, DeserializeError, GraphRead,
    MAX_CONTAINER_ELEMENTS, MAX_STRING_LEN, TAG_INTEGER, TAG_LIST, TAG_STRING, TAG_TUPLE,
};
use crate::session::graph_edits::{Became, Edits};
use crate::session::graph_errors::{self, Before, Found};
use crate::session::graph_rows::{self, Bug, Elements, Statement, Updated};
use crate::session::value::{row_to_columns, TOO_LARGE};
use crate::session::GraphSettings;
use crate::snapshot::Snapshot;
use crate::storage::{is_system_table, HeedDB, StorageError, TableVersion, PROPERTY_GRAPHS_DB};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The width that stored definitions are printed at.
const DEFINITION_WIDTH: usize = 80;

/// A stored definition may nest at most this many levels, counted as [`nested_tokens`] does.
/// A debug build runs about 370 levels of the deepest forms on a stack of 8 MiB.
const MAX_NESTED_TOKENS: usize = 128;

/// The longest value a `CHAR(n)` cast gives, in bytes: the engine's limit on `n` for ASCII text.
const MAX_CHAR_BYTES: usize = 1 << 20;

/// The bytes a row may take for each unit the statement has left, before it is copied out of the
/// engine. A unit covers one value and up to this much text.
pub(super) const ROW_BYTES_PER_UNIT: usize = 64;

/// The units that must be left to copy `bytes` of a row.
pub(super) fn row_units(bytes: usize) -> usize {
    bytes.div_ceil(ROW_BYTES_PER_UNIT)
}

/// The name both the planner's and the VM's catalog have.
const CATALOG_NAME: &str = "default";

/// A row of `_property_graphs`: the tuple
/// `{'name': ..., 'format': 1, 'definition': ..., 'tables': [...]}`, in that order.
#[derive(Debug, PartialEq, Eq)]
struct StoredGraph {
    name: String,
    /// The text of the `CREATE PROPERTY GRAPH`.
    definition: String,
    /// The canonical names of the tables it reads, sorted.
    tables: Vec<String>,
}

/// The version of the layout of [`StoredGraph`].
const FORMAT: i64 = 1;

/// The attributes of [`StoredGraph`]'s tuple.
const FIELDS: [&str; 4] = ["name", "format", "definition", "tables"];

fn put_text(row: &mut Vec<u8>, text: &str) -> std::result::Result<(), StorageError> {
    match u32::try_from(text.len()) {
        Ok(len) if len <= MAX_STRING_LEN => {
            row.extend_from_slice(&len.to_le_bytes());
            row.extend_from_slice(text.as_bytes());
            Ok(())
        }
        _ => Err(StorageError::Codec(format!(
            "a property graph's definition is {} bytes of text, more than {MAX_STRING_LEN}",
            text.len()
        ))),
    }
}

fn take_text(row: &[u8], at: &mut usize) -> std::result::Result<String, DeserializeError> {
    let len = u32::from_le_bytes(take_array(row, at)?);
    if len > MAX_STRING_LEN {
        return Err(DeserializeError::StringTooLong(len));
    }
    Ok(take_str(row, at, len)?.to_string())
}

impl StoredGraph {
    fn encode(&self) -> std::result::Result<Vec<u8>, StorageError> {
        let [name, format, definition, tables] = FIELDS;
        let mut row = vec![TAG_TUPLE];
        row.extend_from_slice(&(FIELDS.len() as u32).to_le_bytes());
        put_text(&mut row, name)?;
        row.push(TAG_STRING);
        put_text(&mut row, &self.name)?;
        put_text(&mut row, format)?;
        row.push(TAG_INTEGER);
        row.extend_from_slice(&FORMAT.to_le_bytes());
        put_text(&mut row, definition)?;
        row.push(TAG_STRING);
        put_text(&mut row, &self.definition)?;
        put_text(&mut row, tables)?;
        row.push(TAG_LIST);
        let count = u32::try_from(self.tables.len()).ok();
        let count = count.filter(|n| *n <= MAX_CONTAINER_ELEMENTS);
        let count = count.ok_or_else(|| {
            StorageError::Codec("a property graph reads too many tables".to_string())
        })?;
        row.extend_from_slice(&count.to_le_bytes());
        for table in &self.tables {
            row.push(TAG_STRING);
            put_text(&mut row, table)?;
        }
        Ok(row)
    }

    /// Reads exactly what [`StoredGraph::encode`] writes.
    fn decode(row: &[u8]) -> std::result::Result<StoredGraph, DeserializeError> {
        let wrong = || DeserializeError::Unsupported("not a row of _property_graphs".to_string());
        let at = &mut 0;
        let tag = |at: &mut usize, tag: u8| match take_byte(row, at)? == tag {
            true => Ok(()),
            false => Err(wrong()),
        };
        let field = |at: &mut usize, name: &str| match take_text(row, at)? == name {
            true => Ok(()),
            false => Err(wrong()),
        };
        let count = |at: &mut usize| take_array(row, at).map(u32::from_le_bytes);

        tag(at, TAG_TUPLE)?;
        if count(at)? as usize != FIELDS.len() {
            return Err(wrong());
        }
        field(at, FIELDS[0])?;
        tag(at, TAG_STRING)?;
        let name = take_text(row, at)?;
        field(at, FIELDS[1])?;
        tag(at, TAG_INTEGER)?;
        let format = i64::from_le_bytes(take_array(row, at)?);
        if format != FORMAT {
            return Err(DeserializeError::Unsupported(format!(
                "a property graph definition of format {format}; upgrade pqlite"
            )));
        }
        field(at, FIELDS[2])?;
        tag(at, TAG_STRING)?;
        let definition = take_text(row, at)?;
        field(at, FIELDS[3])?;
        tag(at, TAG_LIST)?;
        let tables = (0..count(at)?)
            .map(|_| {
                tag(at, TAG_STRING)?;
                take_text(row, at)
            })
            .collect::<std::result::Result<_, _>>()?;
        match *at == row.len() {
            true => Ok(StoredGraph {
                name,
                definition,
                tables,
            }),
            false => Err(wrong()),
        }
    }
}

/// The names of a database's tables and property graphs, as one read transaction saw them. A
/// stored definition is planned against it. It has no functions, so a definition that calls a
/// table function has no plan.
#[derive(Debug, Default, Clone)]
pub(super) struct Names {
    tables: HashSet<String>,
    graphs: HashSet<String>,
}

impl Names {
    pub(super) fn read(
        db: &HeedDB,
        rtxn: &heed::RoTxn<'_>,
    ) -> std::result::Result<Names, StorageError> {
        Ok(Names {
            tables: db.list_table_names(rtxn)?.into_iter().collect(),
            graphs: db.list_property_graph_names(rtxn)?.into_iter().collect(),
        })
    }
}

impl Names {
    /// Those of `tables` that there are, and nothing else. A stored definition is planned with
    /// only the tables it reads, so a name made after it cannot change what it means.
    fn only(&self, tables: &[String]) -> Names {
        let tables = tables.iter().filter(|t| self.tables.contains(*t));
        Names {
            tables: tables.cloned().collect(),
            ..Names::default()
        }
    }
}

impl ReadOnlyCatalog for Names {
    fn name(&self) -> &str {
        CATALOG_NAME
    }

    fn get_function(&self, _name: &str) -> Option<FunctionEntry<'_>> {
        None
    }

    fn get_function_by_id(&self, _id: ObjectId) -> Option<FunctionEntry<'_>> {
        None
    }

    fn resolve_type(&self, name: &str) -> Option<TypeEntry> {
        self.resolve_binding_type(&BindingsName::CaseInsensitive(name.into()))
    }

    fn resolve_binding_type(&self, name: &BindingsName<'_>) -> Option<TypeEntry> {
        let canonical = canonical_name(name)?;
        let id = ObjectId::new(CatalogId::from(1), hash_to_entry_id(&canonical));
        self.tables.contains(&canonical).then(|| table_type(id))
    }

    fn is_property_graph(&self, name: &BindingsName<'_>) -> bool {
        canonical_name(name).is_some_and(|name| self.graphs.contains(&name))
    }
}

impl SharedCatalog for Names {}

/// The canonical names of the tables `def` reads, sorted. A system table is refused.
fn tables_of(def: &PropertyGraphDef) -> Result<Vec<String>> {
    let mut tables: Vec<String> = def.tables.iter().filter_map(canonical_name).collect();
    tables.sort();
    tables.dedup();
    match tables.iter().find(|t| is_system_table(t)) {
        Some(table) => Err(format!("it reads the system table {}", quoted_name(table)).into()),
        None => Ok(tables),
    }
}

/// The most levels that `text` can nest: for each open bracket, the tokens since the last comma
/// that separates siblings. In a query's FROM and set operations a comma does not, since
/// `FROM a, b, c` nests one join in the next. A name and a literal nest nothing, so they do
/// not count, but each bracket in an Ion literal does. The result is an upper bound that
/// needs no tree.
fn nested_tokens(text: &str) -> usize {
    /// The tokens of one open bracket.
    #[derive(Default)]
    struct Level {
        tokens: usize,
        selects: bool,
        chains: bool,
    }
    let mut tracker = LineOffsetTracker::default();
    let mut levels = vec![Level::default()];
    let (mut nested, mut most) = (0, 0);
    // A text that does not lex does not parse
    for (_, token, _) in PartiqlLexer::new(text, &mut tracker).map_while(std::result::Result::ok) {
        match token {
            Token::OpenParen
            | Token::OpenSquare
            | Token::OpenCurly
            | Token::OpenDblAngle
            | Token::MinusLeftBracket
            | Token::TildeLeftBracket
            | Token::LeftArrowBracket
            | Token::LeftArrowTildeBracket => {
                levels.push(Level::default());
            }
            Token::CloseParen
            | Token::CloseSquare
            | Token::CloseCurly
            | Token::CloseDblAngle
            | Token::RightBracketMinus
            | Token::RightBracketTilde
            | Token::BracketRightArrow
            | Token::BracketTildeRightArrow
                // The last level stays: a text with more closing brackets does not parse
                if levels.len() > 1 =>
            {
                nested -= levels.pop().map_or(0, |level| level.tokens);
            }
            _ => {}
        }
        let open = usize::from(levels.len() > 1);
        let Some(level) = levels.last_mut() else {
            break;
        };
        match token {
            Token::Select | Token::Values => level.selects = true,
            Token::From => level.chains = true,
            Token::Union | Token::Intersect | Token::Except => level.chains |= level.selects,
            Token::Comma if !level.chains => {
                // The open bracket stays, as the parent of every sibling
                let siblings = level.tokens.saturating_sub(open);
                level.tokens -= siblings;
                nested -= siblings;
                continue;
            }
            _ => {}
        }
        let levels = match token {
            Token::UnquotedIdent(_)
            | Token::QuotedIdent(_)
            | Token::UnquotedAtIdentifier(_)
            | Token::QuotedAtIdentifier(_)
            | Token::Int(_)
            | Token::Real(_)
            | Token::ExpReal(_)
            | Token::String(_) => 0,
            Token::EmbeddedDoc(ion) => ion.matches(['[', '(', '{']).count(),
            _ => 1,
        };
        level.tokens += levels;
        nested += levels;
        most = most.max(nested);
    }
    most
}

/// A rough estimate of the bytes that the expressions of the definition `text` build for one row
/// with `||`, function calls and `CHAR(n)`, when no row of its tables has more than `row` bytes.
/// Each bracket can be a call that copies its input. A chain of `||` copies what it has so far
/// once for each operator, and a cast to `CHAR(n)` pads to `n`.
fn built_bytes(text: &str, row: usize) -> usize {
    let mut tracker = LineOffsetTracker::default();
    let mut tokens = PartiqlLexer::new(text, &mut tracker)
        .map_while(std::result::Result::ok)
        .map(|(_, token, _)| token)
        .peekable();
    let (mut calls, mut concats, mut padded) = (0usize, 0usize, 0usize);
    while let Some(token) = tokens.next() {
        match token {
            Token::OpenParen => calls += 1,
            Token::DblPipe => concats += 1,
            // `CHAR(n)`. Without a length it is CHAR(1), or a column of that name.
            Token::UnquotedIdent(name)
                if (name.eq_ignore_ascii_case("char")
                    || name.eq_ignore_ascii_case("character"))
                    && tokens.next_if(|t| matches!(t, Token::OpenParen)).is_some() =>
            {
                calls += 1;
                let length = match tokens.peek() {
                    Some(Token::Int(n)) => n.parse().unwrap_or(MAX_CHAR_BYTES),
                    _ => 0,
                };
                padded = padded.saturating_add(length.min(MAX_CHAR_BYTES));
            }
            _ => {}
        }
    }
    let input = row.saturating_add(text.len());
    let copies = concats.saturating_mul(concats + 1).saturating_add(calls);
    // A chain can also hold the padded values
    let padded = padded.saturating_mul(concats + 1);
    copies.saturating_mul(input).saturating_add(padded)
}

/// Plans the `CREATE PROPERTY GRAPH` that `text` is.
fn plan_definition(text: &str, names: &Names) -> Result<PropertyGraphDef> {
    if nested_tokens(text) > MAX_NESTED_TOKENS {
        return Err(format!(
            "its text nests more than {MAX_NESTED_TOKENS} levels; move a long query into a table \
             with CREATE TABLE ... AS"
        )
        .into());
    }
    let parsed = common::parse(text).map_err(|_| "its text does not parse")?;
    let [statement] = parsed.statements.as_slice() else {
        return Err("it is not one statement".into());
    };
    match common::lower_statement(names, statement) {
        Ok(LogicalStatement::CreatePropertyGraph(def)) => Ok(*def),
        Ok(_) => Err("it is not a CREATE PROPERTY GRAPH".into()),
        Err(e) => {
            let errors: Vec<_> = e.errors.iter().map(ToString::to_string).collect();
            Err(errors.join("; ").into())
        }
    }
}

/// Stores the property graph `def`, which `create` defines. It reads no rows: §9.5 checks the
/// data each time the graph is built, and rows can change after CREATE.
pub(super) fn create(
    snapshot: Arc<Snapshot>,
    create: &ast::CreatePropertyGraph,
    def: &PropertyGraphDef,
) -> Result<()> {
    let graph = |e: Box<dyn std::error::Error>| -> Box<dyn std::error::Error> {
        format!("property graph {}: {e}", quoted_name(&create.name.value)).into()
    };
    let tables = tables_of(def).map_err(graph)?;
    let name = canonical_name(&def.name).ok_or("a property graph without a name")?;
    let definition = create.to_pretty_string(DEFINITION_WIDTH)?;
    let row = StoredGraph {
        name: name.clone(),
        definition,
        tables: tables.clone(),
    };
    let encoded = row.encode()?;

    // The stored text must mean what the statement did
    let db = Arc::clone(snapshot.db());
    let names = Names::read(&db, &snapshot.txn())?;
    drop(snapshot);
    let reads_back = plan_definition(&row.definition, &names.only(&tables)).map_err(graph)?;
    if reads_back != *def {
        return Err(graph(
            "its text does not read back as the same graph".into(),
        ));
    }
    // A plan the VM does not have is an error now, not in every statement that names the graph
    let empty = tables.iter().map(|t| (t.clone(), Arc::default()));
    let catalog = SnapshotCatalog::new(&db, &Arc::new(GraphRead::new(0)), empty)?;
    for table in def.vertex_tables.iter().chain(&def.edge_tables) {
        compile(&table.rows, &catalog, &DateTime::from_system_now_utc()).map_err(|e| {
            let table = quoted_name(&table.alias);
            graph(format!("element table {table} cannot be read: {e}").into())
        })?;
    }

    let mut system_row = Vec::new();
    serialize_name_row(&[PROPERTY_GRAPHS_DB], &mut system_row)?;
    Ok(db.create_property_graph(&name, &encoded, &tables, &system_row)?)
}

/// Compiles `rows`, a query of an element table's rows, to run in the context that comes with it.
/// That context has the tables of `catalog`, the clock `now` and nothing else.
pub(super) fn compile<C>(
    rows: &LogicalPlan<BindingsOp>,
    catalog: &C,
    now: &DateTime,
) -> std::result::Result<(CompiledPlan, ExecutionContext), EngineError>
where
    C: CompilationCatalog + ExecutionCatalog + Clone + 'static,
{
    let mut context = CompilationContext::new();
    let id = context.add_catalog(CATALOG_NAME, Arc::new(catalog.clone()));
    // As queries run. An expression that fails gives MISSING, so its property is absent. The mode
    // is the same for every session, so a kept graph's key does not have it. If a session can
    // choose the mode of a definition's queries, the key needs it.
    let compiled = PlanCompiler::new(&context, EvaluationMode::Permissive).compile(rows)?;
    let mut catalog = catalog.clone();
    catalog.prepare(&compiled.scans_for_catalog(id));
    // It keeps the default graph match limit, since a definition cannot have a graph match
    let mut execution = ExecutionContext::new().with_now(now.clone());
    execution.add_catalog(id, Box::new(catalog));
    Ok((compiled, execution))
}

/// A property graph of a statement, before it is built.
struct Wanted {
    id: EntryId,
    name: String,
    def: PropertyGraphDef,
    source: GraphSource,
    state: State,
}

/// Whether a [`Wanted`] graph is at hand.
enum State {
    /// An earlier statement built it from the same source.
    Kept(Arc<BuiltGraph>),
    /// An earlier one is kept, with the reason why its tables make no graph now.
    Fails(Arc<BuiltGraph>),
    ToBuild {
        /// See [`BuildCost::copies`].
        copies: Vec<usize>,
        /// See [`BuildCost::largest_built_row`].
        largest_built_row: usize,
        /// See [`Parts::sizes`].
        sizes: Vec<RowSizes>,
    },
}

/// Whether [`build_or_refuse`] may read all rows of the tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AllRows {
    Read,
    /// It gives no graph if one of them needs that.
    Refuse,
}

/// The property graphs among `entries`, the catalog objects a statement reads: each one from the
/// session's cache, or built from its tables. Every other entry is a table, and is left to the
/// statement's own scans.
///
/// Reading and building charge `graphs`, the statement's budget for stored graphs: one unit for
/// each started 64 bytes of table rows and for each read of a row, besides what [`Materializer`]
/// charges. A graph from the cache charges what its build did, in the same order, and needs as much
/// left, so a statement fails at the same budget with and without the cache.
///
/// The tables are read from the statement's snapshot, so a graph is only ever built from, or
/// compared with, the committed rows that the rest of the statement reads.
pub(super) fn build(
    snapshot: &Snapshot,
    entries: &HashSet<EntryId>,
    graphs: &Arc<GraphRead>,
) -> Result<PropertyGraphs> {
    let built = build_or_refuse(snapshot, entries, graphs, AllRows::Read)?;
    Ok(built.into_iter().map(|b| (b.id, b.graph)).collect())
}

/// A property graph that a statement has.
struct Ready {
    id: EntryId,
    graph: Arc<VmGraph>,
    /// As [`BuiltGraph::today`].
    today: Option<ClockDate>,
}

/// As [`build`], but the result is empty if `all_rows` refuses to read what it needs.
fn build_or_refuse(
    snapshot: &Snapshot,
    entries: &HashSet<EntryId>,
    graphs: &Arc<GraphRead>,
    all_rows: AllRows,
) -> Result<Vec<Ready>> {
    if entries.is_empty() {
        return Ok(vec![]);
    }
    let db = snapshot.db();
    let rtxn = snapshot.txn();
    // Before a definition is planned, since that can read the date. The date in UTC is all of the
    // clock that a definition can read, see `CompiledPlan::reads_today`. The test
    // `the_engine_reads_the_clock_in_known_places` lists the places that read a clock.
    let now = DateTime::from_system_now_utc();
    let today = ClockDate::from(&now);
    let mut stored: Vec<(EntryId, String)> = db
        .list_property_graph_names(&rtxn)?
        .into_iter()
        .map(|name| (hash_to_entry_id(&name), name))
        .filter(|(id, _)| entries.contains(id))
        .collect();
    if stored.is_empty() {
        return Ok(vec![]);
    }
    stored.sort_by(|a, b| a.1.cmp(&b.1));
    let names = Names::read(db, &rtxn)?;
    let mut all: HashMap<EntryId, &String> = HashMap::new();
    for name in names.tables.iter().chain(&names.graphs) {
        if let Some(existing) = all.insert(hash_to_entry_id(name), name) {
            return Err(StorageError::HashCollision {
                existing: existing.clone(),
                new: name.clone(),
            }
            .into());
        }
    }

    let mut blocks: HashMap<String, Arc<RowBlock>> = HashMap::new();
    // The tables whose copy the statement has paid for. A kept graph pays without a copy.
    let mut paid: HashSet<String> = HashSet::new();
    let mut wanted = Vec::with_capacity(stored.len());
    // Whether the cache keeps other graphs than before
    let mut changed = false;
    for (id, name) in stored {
        let row = db
            .property_graph_row(&rtxn, &name)?
            .ok_or_else(|| StorageError::PropertyGraphMissing(name.clone()))?;
        let (def, text) = load(row, &name, &names)
            .map_err(|e| in_graph(&name, &format!("its stored definition is not valid: {e}")))?;
        let tables = tables_of(&def)?;
        let versions = tables
            .iter()
            .map(|t| Ok((t.clone(), db.table_version(&rtxn, t)?)));
        let source = GraphSource {
            definition: row.to_vec(),
            tables: versions.collect::<Result<_>>()?,
        };
        let cache = graphs.cache();
        let kept = cache.map_or(Err(None), |c| c.get_built(db.id(), &name, &source, today));
        changed |= kept.is_err();
        let kept = match (cache, kept) {
            (Some(cache), Err(Some(older))) => {
                let next = update(
                    db,
                    &rtxn,
                    *older,
                    (&name, &def, &text),
                    &source,
                    &now,
                    graphs,
                )?;
                next.map(|mut built| {
                    if built.bytes > cache.cap() {
                        built.forget_ids();
                    }
                    let built = Arc::new(built);
                    cache.insert_built(db.id(), &name, Arc::clone(&built));
                    built
                })
            }
            (_, kept) => kept.ok(),
        };
        let is_failed = |kept: &BuiltGraph| failed_for(kept, &source).is_some();
        let kept = kept.filter(|kept| kept.source == source || is_failed(kept));
        let state = match kept {
            Some(kept) => {
                let failed = failed_for(&kept, &source);
                let copies = failed.map_or(&kept.cost.copies, |failed| &failed.copies);
                for (table, units) in tables.into_iter().zip(copies) {
                    if paid.insert(table) && !graphs.charge_hit(*units) {
                        return Err(over_budget(&name, graphs));
                    }
                }
                match failed.map(|failed| failed.most) {
                    None => State::Kept(kept),
                    // Finding out what comes first, the error or the limit, takes all rows
                    Some(most) if most > graphs.left() && all_rows == AllRows::Refuse => {
                        return Ok(vec![])
                    }
                    Some(_) => State::Fails(kept),
                }
            }
            None if all_rows == AllRows::Refuse => return Ok(vec![]),
            None => {
                let mut sizes = Vec::with_capacity(tables.len());
                for table in tables {
                    let block = match blocks.get(&table) {
                        Some(block) => Arc::clone(block),
                        None => {
                            let pays = paid.insert(table.clone());
                            let block = copy_table(db, &rtxn, &table, |units| {
                                match !pays || graphs.charge_hit(units) {
                                    true => Ok(()),
                                    false => Err(over_budget(&name, graphs)),
                                }
                            })?;
                            Arc::clone(blocks.entry(table).or_insert(Arc::new(block)))
                        }
                    };
                    sizes.push(block.row_sizes().collect());
                }
                let (copies, largest_built_row) = costs_of(&text, &sizes);
                State::ToBuild {
                    copies,
                    largest_built_row,
                    sizes,
                }
            }
        };
        let largest_built_row = match &state {
            State::Kept(kept) => kept.cost.largest_built_row,
            State::Fails(kept) => (kept.failed.as_ref()).map_or(0, |f| f.largest_built_row),
            State::ToBuild {
                largest_built_row, ..
            } => *largest_built_row,
        };
        if largest_built_row > graphs.left().saturating_mul(ROW_BYTES_PER_UNIT) {
            let limit = graphs.budget();
            return Err(in_graph(
                &name,
                &format!(
                    "its expressions could build a row larger than what is left of the statement's \
                     limit of {limit} units of graph work (--max-graph-bindings), by an estimate \
                     from its text and its tables' largest row"
                ),
            ));
        }
        wanted.push(Wanted {
            id,
            name,
            def,
            source,
            state,
        });
    }
    drop(rtxn);

    let catalog = SnapshotCatalog::new(db, graphs, blocks)?;
    let built = wanted
        .into_iter()
        .map(|graph| graph.get(snapshot, &catalog, &now, graphs))
        .collect();
    if let (Some(cache), true) = (graphs.cache(), changed) {
        cache.keep_changes(db);
    }
    built
}

/// [`BuildCost::copies`] and [`BuildCost::largest_built_row`] of a graph with the definition `text`
/// over tables of `sizes`, see [`Parts::sizes`].
fn costs_of(text: &str, sizes: &[RowSizes]) -> (Vec<usize>, usize) {
    let copies = sizes.iter().map(|rows| row_units(rows.bytes())).collect();
    let largest_row = sizes.iter().map(RowSizes::largest).max();
    (copies, built_bytes(text, largest_row.unwrap_or(0)))
}

/// Whether [`update`] may make a graph of `source` from `older`: this process made every write
/// between them, and noted what it did.
fn can_update(db: &HeedDB, older: &BuiltGraph, source: &GraphSource, today: ClockDate) -> bool {
    let mut tables = older.source.tables.iter().zip(&source.tables);
    older.parts.is_some()
        && older.is_of_day(today)
        && older.source.definition == source.definition
        && older.source.tables.len() == source.tables.len()
        && tables.all(|((a, from), (b, to))| a == b && db.knows_changes(a, from, to))
}

/// Why the tables of `kept` make no graph as they are in `source`, if a statement found that out.
fn failed_for<'a>(kept: &'a BuiltGraph, source: &GraphSource) -> Option<&'a Failed> {
    kept.failed
        .as_ref()
        .filter(|failed| failed.source == *source)
}

/// What to keep for the graph of `source`, where the cache has `older`: that graph, made from
/// `older` and the rows that have changed since, or `older` itself. It then has the error of the
/// new rows as its [`BuiltGraph::failed`], or the statement has too few units left. `None` if the
/// graph has to be built from all rows, which also finds any other error. A graph, its cost and the
/// error are the same either way, and nothing is charged here.
fn update(
    db: &Arc<HeedDB>,
    rtxn: &heed::RoTxn<'_>,
    mut older: BuiltGraph,
    (name, def, text): (&str, &PropertyGraphDef, &str),
    source: &GraphSource,
    now: &DateTime,
    graphs: &Arc<GraphRead>,
) -> Result<Option<BuiltGraph>> {
    if !can_update(db, &older, source, ClockDate::from(now)) {
        return Ok(None);
    }
    if failed_for(&older, source).is_some() || graphs.left() < older.cost.needed {
        return Ok(Some(older));
    }
    let Some(parts) = &older.parts else {
        return Ok(None);
    };
    let versions = || older.source.tables.iter().zip(&source.tables);
    let changes = versions().map(|((_, from), (table, to))| db.changes(table, from, to));
    let Some(changes) = changes.collect::<Option<Vec<_>>>() else {
        return Ok(None);
    };
    let had: u64 = versions().map(|((_, from), _)| from.rows()).sum();
    let changed = changes.iter().flat_map(|of_table| &of_table.changed);
    if changed.filter(|row| !row.deleted).count() as u64 > had / CHANGED_PART {
        return Ok(None);
    }
    let mut room = graphs.left().saturating_mul(ROW_BYTES_PER_UNIT);
    let mut blocks = Vec::with_capacity(source.tables.len());
    let mut edits = HashMap::new();
    let mut sizes = parts.sizes.clone();
    let tables = versions().zip(changes).zip(&mut sizes);
    for ((((_, from), (table, to)), changes), sizes) in tables {
        let Some((block, edit)) = read_changes(db, rtxn, (table, from, to), &changes, |row| {
            room = room.checked_sub(row).ok_or(TooMuch)?;
            Ok(())
        }) else {
            return Ok(None);
        };
        for row in changes.changed.iter().chain(&changes.gone) {
            if sizes.remove(row.old_bytes as usize).is_none() {
                return Ok(None);
            }
        }
        block.row_sizes().for_each(|size| sizes.add(size));
        blocks.push((table.clone(), Arc::new(block)));
        edits.insert(table.clone(), edit);
    }
    let rows = SnapshotCatalog::new(db, graphs, blocks)?;
    let statement = Statement::new(now, graphs);
    let (copies, largest_built_row) = costs_of(text, &sizes);
    let graph_bytes = older.bytes - parts.heap_bytes();
    let Some(parts) = older.parts.take() else {
        return Ok(None);
    };
    let updated = graph_rows::update(def, &rows, &edits, older.graph, parts.elements, statement);
    let (graph, elements) = match updated.map_err(|Bug| build_bug(name))? {
        Updated::Built(built) => {
            #[cfg(test)]
            UPDATED.set(UPDATED.get() + 1);
            let parts = Parts {
                sizes,
                elements: built.tables,
            };
            return Ok(Some(BuiltGraph {
                bytes: built.graph.heap_bytes() + parts.heap_bytes(),
                graph: built.graph,
                source: source.clone(),
                cost: BuildCost {
                    copies,
                    largest_built_row,
                    units: built.units,
                    needed: built.needed,
                },
                today: built.reads_today.then(|| ClockDate::from(now)),
                parts: Some(parts),
                failed: None,
            }));
        }
        Updated::TooLarge => return Ok(None),
        Updated::Not(graph, elements) => (graph, elements),
    };
    let no_limit = Statement {
        left: usize::MAX,
        ..statement
    };
    let before = Before {
        topology: graph.topology(),
        tables: &elements,
        edits: &edits,
    };
    let found = graph_errors::find(def, &rows, Some(&before), no_limit);
    // After a Ctrl-C there is no error to find, and the next statement can use the graph
    if found.is_none() && !interrupt::requested() {
        return Ok(None);
    }
    let failed = found.map(|Found { error, most }| Failed {
        source: source.clone(),
        error: error.to_string(),
        most,
        copies,
        largest_built_row,
    });
    let parts = Parts { elements, ..parts };
    Ok(Some(BuiltGraph {
        bytes: graph_bytes + parts.heap_bytes(),
        graph,
        parts: Some(parts),
        failed,
        ..older
    }))
}

/// If more than one row in this many changed, building the graph from all rows is faster than an
/// [`update`], which finds each of them by its key. Both took about the same time at half of
/// 60,000, of 600,000 and of 1,000,000 rows. New rows and deleted ones have no such limit.
const CHANGED_PART: u64 = 2;

/// The rows of `table` in `rtxn`, which has its version `to`, that are not as in the version
/// `from`, and what became of those of `from`. `None` if `changes` does not fit the table, or if
/// `admit`, which gets the bytes of each row before it is copied, refuses one.
fn read_changes(
    db: &HeedDB,
    rtxn: &heed::RoTxn<'_>,
    (table, from, to): (&str, &TableVersion, &TableVersion),
    changes: &Changes,
    admit: impl FnMut(usize) -> std::result::Result<(), TooMuch>,
) -> Option<(RowBlock, Edits)> {
    let had = usize::try_from(from.rows()).ok()?;
    let end = had.checked_sub(changes.gone.len())?;
    if from == to {
        let changed = vec![];
        return Some((RowBlock::default(), Edits { changed, end }));
    }
    let keys = changes.changed.iter().map(|row| row.key);
    let copied = RowBlock::copy_changes(db, rtxn, table, keys, changes.last, admit);
    let (block, there) = copied.ok()?;
    // Without the changed rows and the gone ones, all others are as they were
    let same = end.checked_sub(there.len())?;
    if u64::try_from(same + block.len()) != Ok(to.rows()) {
        return None;
    }
    let positions = changes
        .changed
        .iter()
        .map(|row| usize::try_from(row.position));
    let changed = positions.zip(there).map(|(at, there)| {
        let became = match there {
            true => Became::Changed,
            false => Became::Gone,
        };
        Some((at.ok()?, became))
    });
    let changed = changed.collect::<Option<_>>()?;
    Some((block, Edits { changed, end }))
}

/// The changed rows cannot be read, or not within the statement's budget.
struct TooMuch;

impl From<StorageError> for TooMuch {
    /// Building the graph from all rows gives the error.
    fn from(_: StorageError) -> Self {
        TooMuch
    }
}

#[cfg(test)]
thread_local! {
    /// How many graphs [`update`] made on this thread.
    static UPDATED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A property graph and what it was built from, for a caller that holds on to it. The cache does
/// not keep every graph.
#[derive(Clone)]
pub struct HeldGraph {
    pub graph: Arc<VmGraph>,
    name: String,
    source: GraphSource,
    /// As [`BuiltGraph::today`].
    today: Option<ClockDate>,
}

/// A property graph as a page beside the shell can have it.
#[non_exhaustive]
pub enum GraphNow {
    Ready(HeldGraph),
    /// The session keeps no graph for what the tables hold now, and they have more rows than the
    /// caller builds one for.
    Changed,
    /// The database has no property graph of that name.
    Gone,
}

/// The property graph `name`: `held` or the kept one if it is still right or can be updated, or
/// else built here if its tables have at most `max_rows` rows together. The graph is built as a
/// statement builds it, and the cache keeps it if it can.
pub(super) fn now(
    db: &Arc<HeedDB>,
    name: &str,
    graphs: &GraphSettings,
    max_rows: u64,
    held: Option<&HeldGraph>,
) -> Result<GraphNow> {
    let cache = graphs.graph_cache();
    let snapshot = Snapshot::new(db)?;
    let (source, all_rows) = {
        let rtxn = snapshot.txn();
        let Some(row) = db.property_graph_row(&rtxn, name)? else {
            return Ok(GraphNow::Gone);
        };
        let mut source = GraphSource {
            definition: row.to_vec(),
            tables: Vec::new(),
        };
        let mut rows = 0u64;
        let stored = StoredGraph::decode(row)?;
        for table in stored.tables {
            let version = db.table_version(&rtxn, &table)?;
            // LMDB counts the rows that are there, so a DELETE lowers it
            rows = rows.saturating_add(db.open_table(&rtxn, &table)?.len(&rtxn)?);
            source.tables.push((table, version));
        }
        let today = ClockDate::from(&DateTime::from_system_now_utc());
        let right = |held: &&HeldGraph| {
            held.name == name && held.source == source && held.today.is_none_or(|of| of == today)
        };
        if let Some(held) = held.filter(right) {
            return Ok(GraphNow::Ready(held.clone()));
        }
        let at_hand = |built: &BuiltGraph| {
            (built.source == source && built.is_of_day(today))
                || can_update(db, built, &source, today)
        };
        let all_rows = match rows > max_rows {
            true if !cache.has_built(db.id(), name, at_hand) => return Ok(GraphNow::Changed),
            true => AllRows::Refuse,
            false => AllRows::Read,
        };
        (source, all_rows)
    };
    let id = hash_to_entry_id(name);
    let read = GraphRead::new(graphs.max_graph_bindings()).with_cache(Arc::clone(cache));
    let entries = HashSet::from([id]);
    let built = build_or_refuse(&snapshot, &entries, &Arc::new(read), all_rows)?;
    // The snapshot has the graph, so it is only missing if it needs all rows
    let ready = built.into_iter().next().map(|built| {
        GraphNow::Ready(HeldGraph {
            graph: built.graph,
            name: name.to_string(),
            source,
            today: built.today,
        })
    });
    Ok(ready.unwrap_or(GraphNow::Changed))
}

/// Every row of `table` as `rtxn` sees it. `charge` gets one unit for each started 64 bytes of the
/// rows, before they are copied.
fn copy_table(
    db: &HeedDB,
    rtxn: &heed::RoTxn<'_>,
    table: &str,
    charge: impl Fn(usize) -> Result<()>,
) -> Result<RowBlock> {
    let mut bytes = 0;
    RowBlock::copy_table(db, rtxn, table, |row| {
        let before = row_units(bytes);
        bytes += row;
        charge(row_units(bytes) - before)
    })
}

impl Wanted {
    /// The graph, which charges `graphs` its units after the copies of its tables. A graph built
    /// here is kept for the statements that follow, if nothing but its source decides what it is.
    fn get(
        self,
        snapshot: &Snapshot,
        catalog: &SnapshotCatalog,
        now: &DateTime,
        graphs: &Arc<GraphRead>,
    ) -> Result<Ready> {
        let id = self.id;
        let today = ClockDate::from(now);
        let ready = |graph, today| Ok(Ready { id, graph, today });
        let name = &self.name;
        let db = snapshot.db();
        let (copies, largest_built_row, sizes) = match self.state {
            State::Kept(kept) => {
                let cost = &kept.cost;
                if graphs.left() < cost.needed || !graphs.charge_hit(cost.units) {
                    return Err(over_budget(name, graphs));
                }
                return ready(Arc::clone(&kept.graph), kept.today);
            }
            State::Fails(kept) => {
                if let Some(failed) = kept.failed.as_ref().filter(|f| f.most <= graphs.left()) {
                    return Err(failed.error.clone().into());
                }
                // The end of the budget can come first, which the engine finds out
                let rtxn = snapshot.txn();
                let copy = |(table, _): &(String, _)| {
                    let block = copy_table(db, &rtxn, table, |_| Ok(()))?;
                    Ok((table.clone(), Arc::new(block)))
                };
                let blocks = self.source.tables.iter().map(copy);
                let blocks = blocks.collect::<Result<Vec<_>>>()?;
                drop(rtxn);
                let catalog = SnapshotCatalog::new(db, graphs, blocks)?;
                let built = build_with_engine(name, &self.def, &catalog, now, graphs)?;
                return ready(built.graph, built.reads_today.then_some(today));
            }
            State::ToBuild {
                copies,
                largest_built_row,
                sizes,
            } => (copies, largest_built_row, sizes),
        };
        let stored_reads = graphs.stored_reads();
        let before = graphs.used();
        let built = build_one(name, &self.def, catalog, now, graphs)?;
        let (graph, needed) = (built.graph, built.needed);
        let today = built.reads_today.then_some(today);
        let units = graphs.used() - before;
        // A statement charges a stored graph once, wherever it reads it, so what a build with
        // stored graphs in its rows charges depends on the rest of the statement
        let same_charge = graphs.stored_reads() == stored_reads;
        if let (Some(cache), true) = (graphs.cache(), same_charge) {
            let parts = built.elements.map(|elements| Parts { sizes, elements });
            let built = BuiltGraph {
                graph: Arc::clone(&graph),
                source: self.source,
                cost: BuildCost {
                    copies,
                    largest_built_row,
                    units,
                    needed,
                },
                bytes: graph.heap_bytes() + parts.as_ref().map_or(0, Parts::heap_bytes),
                today,
                parts,
                failed: None,
            };
            cache.insert_built(db.id(), name, Arc::new(built));
        }
        ready(graph, today)
    }
}

fn in_graph(name: &str, what: &str) -> Box<dyn std::error::Error> {
    format!("property graph {}: {what}", quoted_name(name)).into()
}

fn over_budget(name: &str, graphs: &GraphRead) -> Box<dyn std::error::Error> {
    let limit = graphs.budget();
    in_graph(
        name,
        &format!(
            "building it passed the statement's limit of {limit} units of graph work \
             (--max-graph-bindings)"
        ),
    )
}

/// The text of the definition in `row`, not checked.
pub(super) fn definition(row: &[u8]) -> Result<String> {
    Ok(StoredGraph::decode(row)?.definition)
}

/// The definition in `row`, stored under `name`, and its text.
fn load(row: &[u8], name: &str, names: &Names) -> Result<(PropertyGraphDef, String)> {
    let stored = StoredGraph::decode(row)?;
    let def = plan_definition(&stored.definition, &names.only(&stored.tables))?;
    if stored.name != name || canonical_name(&def.name).as_deref() != Some(name) {
        return Err("it is stored under another name".into());
    }
    if names.tables.contains(name) {
        return Err("a table has the same name".into());
    }
    if tables_of(&def)? != stored.tables {
        return Err("its list of tables is not the list of tables it reads".into());
    }
    Ok((def, stored.definition))
}

/// Whether the property graph `name`, defined by `row`, reads the table `table`.
pub(super) fn reads_table(
    name: &str,
    row: &[u8],
    table: &str,
) -> std::result::Result<bool, StorageError> {
    match StoredGraph::decode(row) {
        Ok(graph) => Ok(graph.tables.iter().any(|t| t == table)),
        Err(e) => Err(StorageError::CannotChange(format!(
            "property graph {} may read {}, but its definition cannot be read: {e}",
            quoted_name(name),
            quoted_name(table)
        ))),
    }
}

fn build_bug(name: &str) -> Box<dyn std::error::Error> {
    in_graph(name, "building it failed: this is a bug in pqlite")
}

/// A property graph that was just built.
struct New {
    graph: Arc<VmGraph>,
    /// The units that had to be left at the start.
    needed: usize,
    /// The elements of each table, if [`graph_rows::update`] can change them.
    elements: Option<Vec<Elements>>,
    /// Whether it can depend on the date.
    reads_today: bool,
}

/// Builds the property graph `name`.
fn build_one(
    name: &str,
    def: &PropertyGraphDef,
    catalog: &SnapshotCatalog,
    now: &DateTime,
    graphs: &GraphRead,
) -> Result<New> {
    // What this gives up on, the engine does from the start with the whole budget, so a build that
    // fails can do up to twice the work of the budget. Which error a statement gets depends on what
    // comes first in the order of the rows, the end of the budget or a bad row. Threads that stop
    // early do not know that, and `find` gives an error only if the budget is enough for all rows
    let built = graph_rows::build(def, catalog, Statement::new(now, graphs));
    if let Some(built) = built.map_err(|Bug| build_bug(name))? {
        if graphs.charge_hit(built.units) {
            return Ok(New {
                graph: built.graph,
                needed: built.needed,
                elements: Some(built.tables),
                reads_today: built.reads_today,
            });
        }
    }
    if let Some(found) = graph_errors::find(def, catalog, None, Statement::new(now, graphs)) {
        return Err(found.error.to_string().into());
    }
    build_with_engine(name, def, catalog, now, graphs)
}

/// As [`build_one`], with the engine running the query of each element table.
fn build_with_engine(
    name: &str,
    def: &PropertyGraphDef,
    catalog: &SnapshotCatalog,
    now: &DateTime,
    graphs: &GraphRead,
) -> Result<New> {
    let before = graphs.used();
    let mut needed = 0;
    let mut reads_today = false;
    let charge = |units| graphs.charge_hit(units);
    let mut materializer = Materializer::new(def, &charge);
    let failed = |e: MaterializeError| match e {
        MaterializeError::LimitExceeded => over_budget(name, graphs),
        // these texts name the graph
        e @ MaterializeError::Data { .. } => e.to_string().into(),
        e => in_graph(name, &e.to_string()),
    };
    while let Some(table) = materializer.current() {
        let cannot_read = |why: &str| {
            let table = quoted_name(&table.alias);
            in_graph(
                name,
                &format!("element table {table} cannot be read: {why}"),
            )
        };
        // The engine's texts can quote a row's values, so only the scan's own texts, which name
        // positions and limits, are kept
        let unreadable = |e: EngineError| {
            let why = match e {
                EngineError::ReaderError(why) if why == OVER_BUDGET => {
                    return over_budget(name, graphs);
                }
                EngineError::ReaderError(why) if why == INTERRUPTED => return why.into(),
                EngineError::ReaderError(why) => why,
                _ => "its query failed".to_string(),
            };
            cannot_read(&why)
        };
        let (compiled, context) = compile(&table.rows, catalog, now).map_err(unreadable)?;
        reads_today |= compiled.reads_today();
        let mut vm = PartiQLVM::new(compiled, &context).map_err(unreadable)?;
        let shape = vm.shape().clone();
        let columns = Materializer::columns(table);
        let ExecutionResult::Query(mut rows) = vm.execute().map_err(unreadable)?;
        while let Some(row) = rows.next() {
            let room = graphs.left().saturating_mul(ROW_BYTES_PER_UNIT);
            let row = row_to_columns(&row.map_err(unreadable)?, &shape, columns, room);
            let (row, bytes) = row.map_err(|why| match why.0 == TOO_LARGE {
                true => over_budget(name, graphs),
                // The conversion's own text can quote the value
                false => cannot_read("one of its values has no PartiQL value"),
            })?;
            let units = graphs.used() - before;
            needed = needed.max(units + row_units(bytes));
            materializer.row(row).map_err(failed)?;
        }
        materializer.end_table().map_err(failed)?;
    }
    let graph = materializer.finish().map_err(failed)?;
    // This error names an element's position and a type, never its data
    let graph = VmGraph::try_from_owned(graph).map_err(|e| in_graph(name, &e.to_string()))?;
    Ok(New {
        graph,
        needed: needed.max(graphs.used() - before),
        elements: None,
        reads_today,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::graph_errors::{FIND_NOTHING, FOUND};
    use crate::session::{render_query_text, Commands, DebugFlags, PqliteSession, RunOutcome};
    use crate::storage::{RowChange, PROPERTY_GRAPH_SCHEMA_VERSION};
    use partiql_parser::Parser;
    use partiql_value::{DateTime, GElemRef};
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    /// Data that no message may repeat.
    const SECRET: &str = "sentinel-7f3a";

    const CREATE_G: &str = "CREATE PROPERTY GRAPH g VERTEX TABLES (t KEY (id))";
    const MATCH_G: &str = "SELECT VALUE COUNT(*) FROM (g MATCH (a)) AS m";

    fn open() -> (tempfile::TempDir, PqliteSession) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("g.pqlite");
        let session = PqliteSession::open(&path, DebugFlags::default()).unwrap();
        (dir, session)
    }

    /// Runs `query` to its end and returns the number of rows of a query.
    fn run(session: &PqliteSession, query: &str) -> std::result::Result<usize, String> {
        let query = query.to_string();
        let mut count = 0;
        match session.run(&Commands::Exec { query }).0 {
            Ok(RunOutcome::Statement(_)) => {}
            Ok(RunOutcome::Query(handle)) => {
                let drained = handle.drain(|rows, _| {
                    while let Some(row) = rows.next() {
                        row.map_err(|e| std::io::Error::other(e.to_string()))?;
                        count += 1;
                    }
                    Ok(())
                });
                drained.map_err(|e| e.to_string())?;
            }
            Err(e) => return Err(e.to_string()),
        }
        Ok(count)
    }

    /// A session on the same database with a budget of its own.
    fn with_budget(session: &PqliteSession, budget: usize) -> PqliteSession {
        let mut graphs = GraphSettings::default();
        graphs.set_max_graph_bindings(budget).unwrap();
        PqliteSession {
            _one_thread: std::marker::PhantomData,
            db: session.db.clone(),
            debug: DebugFlags::default(),
            graphs,
        }
    }

    fn db(session: &PqliteSession) -> &Arc<HeedDB> {
        session.db.as_ref().unwrap()
    }

    fn stored(name: &str, definition: &str, tables: &[&str]) -> StoredGraph {
        StoredGraph {
            name: name.to_string(),
            definition: definition.to_string(),
            tables: tables.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn stored_graph_round_trips() {
        let graph = stored("g", CREATE_G, &["a", "t"]);
        let row = graph.encode().unwrap();
        assert_eq!(StoredGraph::decode(&row).unwrap(), graph);
        for len in 0..row.len() {
            assert!(StoredGraph::decode(&row[..len]).is_err(), "{len} bytes");
        }
        let mut longer = row.clone();
        longer.push(0);
        assert!(StoredGraph::decode(&longer).is_err());

        let at = row.windows(8).position(|w| w == FORMAT.to_le_bytes());
        let mut newer = row;
        newer[at.unwrap()] = 2;
        let error = StoredGraph::decode(&newer).unwrap_err().to_string();
        assert!(error.contains("format 2; upgrade pqlite"), "{error}");
    }

    #[test]
    fn first_create_that_succeeds_stamps_the_version() {
        let (_dir, session) = open();
        let version = || db(&session).read_schema_version().unwrap();
        run(&session, "CREATE TABLE t").unwrap();
        let before = version();
        assert!(before < PROPERTY_GRAPH_SCHEMA_VERSION);
        for fails in [
            "CREATE PROPERTY GRAPH g VERTEX TABLES (missing KEY (id))",
            "CREATE PROPERTY GRAPH t",
            "DROP PROPERTY GRAPH g RESTRICT",
        ] {
            run(&session, fails).unwrap_err();
            assert_eq!(version(), before, "{fails}");
        }
        let names = db(&session)
            .list_table_names(&db(&session).read_txn().unwrap())
            .unwrap();
        assert_eq!(names, ["_tables", "t"]);
        run(&session, CREATE_G).unwrap();
        assert_eq!(version(), PROPERTY_GRAPH_SCHEMA_VERSION);
        assert_eq!(run(&session, "SELECT * FROM _property_graphs").unwrap(), 1);
    }

    #[test]
    fn a_user_table_with_the_system_name_blocks_property_graphs() {
        let (_dir, session) = open();
        run(&session, "CREATE TABLE t").unwrap();
        // As a binary without property graphs could make it
        db(&session).inject_table_for_tests(PROPERTY_GRAPHS_DB);
        let error = run(&session, CREATE_G).unwrap_err();
        assert!(
            error.contains("has a table named _property_graphs"),
            "{error}"
        );
        assert_eq!(run(&session, "SELECT * FROM _property_graphs").unwrap(), 0);
        let version = db(&session).read_schema_version().unwrap();
        assert!(version < PROPERTY_GRAPH_SCHEMA_VERSION);
    }

    /// A file that got a later version without property graphs keeps its user table.
    #[test]
    fn a_later_version_does_not_make_a_user_table_the_system_table() {
        let (_dir, session) = open();
        run(&session, "CREATE TABLE t").unwrap();
        db(&session).inject_table_for_tests(PROPERTY_GRAPHS_DB);
        let later = PROPERTY_GRAPH_SCHEMA_VERSION + 1;
        db(&session).set_schema_version(later).unwrap();
        let names = db(&session)
            .list_property_graph_names(&db(&session).read_txn().unwrap())
            .unwrap();
        assert!(names.is_empty());
        let error = run(&session, CREATE_G).unwrap_err();
        assert!(
            error.contains("has a table named _property_graphs"),
            "{error}"
        );
    }

    /// The first property graph keeps a later version.
    #[test]
    fn the_first_property_graph_keeps_a_later_version() {
        let (_dir, session) = open();
        run(&session, "CREATE TABLE t").unwrap();
        let later = PROPERTY_GRAPH_SCHEMA_VERSION + 1;
        db(&session).set_schema_version(later).unwrap();
        db(&session)
            .create_property_graph("g", b"row", &[], b"name")
            .unwrap();
        assert_eq!(db(&session).read_schema_version().unwrap(), later);
        let names = db(&session)
            .list_property_graph_names(&db(&session).read_txn().unwrap())
            .unwrap();
        assert_eq!(names, ["g"]);
    }

    /// A row that a file's author crafted fails its own graph, and no other.
    #[test]
    fn crafted_rows_fail_their_graph_only() {
        let (dir, session) = open();
        run(&session, "CREATE TABLE t").unwrap();
        run(&session, CREATE_G).unwrap();
        run(&session, "CREATE PROPERTY GRAPH bad").unwrap();

        let touched = dir.path().join("touched");
        let exec = format!(
            "CREATE PROPERTY GRAPH bad VERTEX TABLES \
             ((SELECT * FROM exec('touch {}') AS x) AS v KEY (id))",
            touched.display()
        );
        let long = format!("CREATE PROPERTY GRAPH bad {}", " ".repeat(2 << 20));
        let nested = |open: &str, levels: usize, close: &str| {
            let value = format!("{}1{}", open.repeat(levels), close.repeat(levels));
            format!(
                "CREATE PROPERTY GRAPH bad VERTEX TABLES (t KEY (id) PROPERTIES ({value} AS p))"
            )
        };
        let deep_ion = format!("{}1{}", "[".repeat(5_000), "]".repeat(5_000));
        let vertices = |table: &str| format!("CREATE PROPERTY GRAPH bad VERTEX TABLES ({table})");
        let encoded = |name: &str, text: &str, tables: &[&str]| {
            let mut row = Vec::new();
            // `encode` without its length checks
            let graph = stored(name, "", tables).encode().unwrap();
            let at = graph.windows(10).position(|w| w == b"definition").unwrap() + 11;
            row.extend_from_slice(&graph[..at]);
            row.extend_from_slice(&(text.len() as u32).to_le_bytes());
            row.extend_from_slice(text.as_bytes());
            row.extend_from_slice(&graph[at + 4..]);
            row
        };
        for (row, expected) in [
            (encoded("bad", &exec, &[]), "exec"),
            (encoded("bad", &long, &[]), "string"),
            (
                encoded("bad", &vertices("gone KEY (id)"), &["gone"]),
                "gone",
            ),
            (encoded("bad", "not a statement", &[]), "does not parse"),
            (encoded("bad", "SELECT 1 FROM t", &[]), "not a CREATE"),
            (
                encoded("bad", &format!("{CREATE_G}; {CREATE_G}"), &[]),
                "does not parse",
            ),
            (encoded("bad", CREATE_G, &["t"]), "another name"),
            (
                encoded("g", &vertices("t KEY (id)"), &["t"]),
                "another name",
            ),
            (encoded("bad", &vertices("t KEY (id)"), &[]), "not a table"),
            (
                encoded("bad", &vertices("t KEY (id)"), &["_tables", "t"]),
                "list of tables",
            ),
            (
                encoded("bad", &vertices("_tables KEY (name)"), &["_tables"]),
                "system table",
            ),
            (
                encoded("bad", &nested("[", 5_000, "]"), &["t"]),
                "nests more than",
            ),
            (
                encoded(
                    "bad",
                    &nested("`[", 1, "]`").replace('1', &deep_ion),
                    &["t"],
                ),
                "nests more than",
            ),
            (
                encoded("bad", &nested("NOT ", 5_000, ""), &["t"]),
                "nests more than",
            ),
            (
                encoded("bad", &nested("1 + ", 5_000, ""), &["t"]),
                "nests more than",
            ),
            (
                encoded("bad", &nested("[", 500_000, "]"), &["t"]),
                "nests more than",
            ),
            (vec![TAG_TUPLE], "not valid"),
        ] {
            db(&session).inject_property_graph_for_tests("bad", &row);
            let error = run(&session, "SELECT * FROM (bad MATCH (a)) AS m").unwrap_err();
            assert!(error.contains(expected), "{expected}: {error}");
            assert_eq!(run(&session, MATCH_G), Ok(1), "{expected}");
        }
        assert!(!touched.exists());
        run(&session, "DROP PROPERTY GRAPH bad RESTRICT").unwrap();
    }

    #[test]
    fn nesting_is_bounded_by_tokens() {
        assert_eq!(nested_tokens("a.b.c, 'x', 1.5"), 2);
        assert_eq!(nested_tokens("f(a, [b, c], d)"), 2);
        assert_eq!(nested_tokens("(((a)))"), 3);
        assert_eq!(nested_tokens("[1, [1, [1, [1]]]]"), 4);
        assert_eq!(nested_tokens("[-[1, -[1, -[1]]]]"), 4);
        assert_eq!(nested_tokens("`[[{a: (1)}]]`"), 4);
        // a join nests in the next one, and so does a set operation
        assert_eq!(nested_tokens("SELECT a, b FROM t, t, t"), 3);
        assert_eq!(
            nested_tokens("SELECT 1, 2 UNION SELECT 1, 2 UNION SELECT 1, 2"),
            6
        );
        assert_eq!(nested_tokens("VALUES (1), (2) UNION VALUES (1), (2)"), 6);
        // siblings do not add up
        let tables = vec!["t KEY (id) PROPERTIES (x, y)"; 1024].join(", ");
        assert!(nested_tokens(&format!("VERTEX TABLES ({tables})")) < 20);
    }

    /// Every form of nesting runs at the limit, in the stack that a main thread has.
    #[test]
    fn definitions_at_the_nesting_limit_run() {
        let check = || {
            let (_dir, session) = open();
            run(
                &session,
                "CREATE TABLE t AS (SELECT * FROM << {'id': 1} >>)",
            )
            .unwrap();
            run(&session, "CREATE PROPERTY GRAPH g").unwrap();
            let property = |value: &str| {
                format!(
                    "CREATE PROPERTY GRAPH g VERTEX TABLES (t KEY (id) PROPERTIES ({value} AS p))"
                )
            };
            let query = |query: &str| {
                format!("CREATE PROPERTY GRAPH g VERTEX TABLES (({query}) AS v KEY (id))")
            };
            let forms: [(&str, &str, &str, bool); 11] = [
                ("[", "1", "]", false),
                ("`", "1", "`", false),
                ("NOT ", "true", "", false),
                ("- ", "1", "", false),
                ("1 + ", "1", "", false),
                ("'a' || ", "'a'", "", false),
                ("(", "1", " IS NULL)", false),
                ("CAST(", "1", " AS INT)", false),
                ("", "id", ".a", false),
                ("COALESCE(", "1", ", 2)", false),
                ("t AS a, ", "t AS b", "", true),
            ];
            for (open, middle, close, is_from) in forms {
                let text = |levels: usize| {
                    let value = match open {
                        "`" => format!("`{}1{}` IS NULL", "[".repeat(levels), "]".repeat(levels)),
                        _ => format!("{}{middle}{}", open.repeat(levels), close.repeat(levels)),
                    };
                    match is_from {
                        true => query(&format!("SELECT b.id AS id FROM {value}")),
                        false => property(&value),
                    }
                };
                let fits = |levels: &usize| nested_tokens(&text(*levels)) <= MAX_NESTED_TOKENS;
                let levels = (1..=MAX_NESTED_TOKENS).take_while(fits).last().unwrap();
                let row = stored("g", &text(levels), &["t"]).encode().unwrap();
                db(&session).inject_property_graph_for_tests("g", &row);
                assert_eq!(run(&session, MATCH_G), Ok(1), "{levels} levels of {open}");
            }
        };
        let thread = std::thread::Builder::new().stack_size(8 << 20);
        thread.spawn(check).unwrap().join().unwrap();
    }

    /// The work of a definition's queries, and the size of the rows they give, fit the budget.
    #[test]
    fn a_small_budget_stops_large_queries_and_rows() {
        let (_dir, session) = open();
        let rows: Vec<String> = (0..100).map(|i| format!("{{'id': {i}}}")).collect();
        let text = "x".repeat(100_000);
        for create in [
            format!(
                "CREATE TABLE t AS (SELECT * FROM << {} >>)",
                rows.join(", ")
            ),
            format!("CREATE TABLE big AS (SELECT * FROM << {{'id': 1, 'x': '{text}'}} >>)"),
            "CREATE PROPERTY GRAPH joins VERTEX TABLES \
             ((SELECT a.id FROM t AS a, t AS b, t AS c WHERE a.id < 0) AS v KEY (id))"
                .to_string(),
            "CREATE PROPERTY GRAPH wide VERTEX TABLES \
             (big KEY (id) PROPERTIES (x AS a, x AS b, x AS c))"
                .to_string(),
            format!(
                "CREATE PROPERTY GRAPH built VERTEX TABLES \
                 (big KEY (id) PROPERTIES (CHAR_LENGTH({}x) AS a))",
                "x || ".repeat(20)
            ),
        ] {
            run(&session, &create).unwrap();
        }
        let with = |graph: &str, budget| {
            let query = format!("SELECT * FROM ({graph} MATCH (a)) AS m");
            run(&with_budget(&session, budget), &query)
        };
        for (graph, budget, rows) in [("joins", 5_000, 0), ("wide", 6_000, 1), ("built", 6_000, 1)]
        {
            let error = with(graph, budget).unwrap_err();
            assert!(error.contains("units of graph work"), "{graph}: {error}");
            assert_eq!(with(graph, 2_000_000), Ok(rows), "{graph}");
        }
    }

    /// The copy of a table charges by its bytes: about 2,000 units for 200 rows of 600 bytes, and
    /// the rest of the build takes less than 1,000.
    #[test]
    fn copying_a_table_charges_its_bytes() {
        let (_dir, session) = open();
        let text = "x".repeat(600);
        let rows: Vec<String> = (0..200)
            .map(|i| format!("{{'id': {i}, 'x': '{text}'}}"))
            .collect();
        for create in [
            &format!(
                "CREATE TABLE t AS (SELECT * FROM << {} >>)",
                rows.join(", ")
            ),
            "CREATE PROPERTY GRAPH g VERTEX TABLES (t KEY (id) NO PROPERTIES)",
        ] {
            run(&session, create).unwrap();
        }
        assert!(run(&with_budget(&session, 1_500), MATCH_G).is_err());
        assert_eq!(run(&with_budget(&session, 3_500), MATCH_G), Ok(1));
    }

    #[test]
    fn the_built_bytes_estimate_reads_lengths() {
        // a column named char pads nothing
        assert_eq!(built_bytes("char", 0), 0);
        assert_eq!(built_bytes("CHAR(7)", 0), 7 + 7);
        assert_eq!(
            built_bytes("CHARACTER(9999999999999999999999)", 0),
            33 + MAX_CHAR_BYTES
        );
        assert_eq!(built_bytes("a||b||c", 3), 6 * (3 + 7));
    }

    /// A table or graph made later, the graph itself included, does not change what a bare name
    /// in a stored definition means.
    #[test]
    fn later_names_do_not_change_a_definition() {
        let (_dir, session) = open();
        run(
            &session,
            "CREATE TABLE t AS (SELECT * FROM << {'id': 1, 'g': true, 'age': 30} >>)",
        )
        .unwrap();
        run(
            &session,
            "CREATE PROPERTY GRAPH g VERTEX TABLES \
             ((SELECT id FROM t WHERE g AND age > 18) AS v KEY (id))",
        )
        .unwrap();
        let ids = "SELECT v.id FROM GRAPH_TABLE (g MATCH (a) COLUMNS (a.id AS id)) AS v";
        assert_eq!(run(&session, ids), Ok(1));
        run(&session, "CREATE TABLE age").unwrap();
        run(&session, "CREATE PROPERTY GRAPH id").unwrap();
        assert_eq!(run(&session, ids), Ok(1));
    }

    #[test]
    fn building_charges_the_statement_budget() {
        let (_dir, session) = open();
        let rows: Vec<String> = (0..10).map(|i| format!("{{'id': {i}}}")).collect();
        let rows = rows.join(", ");
        run(
            &session,
            &format!("CREATE TABLE t AS (SELECT * FROM << {rows} >>)"),
        )
        .unwrap();
        run(&session, CREATE_G).unwrap();
        assert_eq!(run(&session, MATCH_G), Ok(1));
        // one unit to copy the table, then to read a row, a vertex, its payload and one value
        let with = |budget| run(&with_budget(&session, budget), MATCH_G);
        let error = with(30).unwrap_err();
        assert!(error.contains("limit of 30 units of graph work"), "{error}");
        assert!(with(5).is_err());
        assert_eq!(with(1000), Ok(1));
    }

    #[test]
    fn messages_hold_no_data() {
        let (_dir, session) = open();
        let rows = format!("<< {{'id': '{SECRET}', 'x': '{SECRET}'}} >>");
        run(
            &session,
            &format!("CREATE TABLE t AS (SELECT * FROM {rows})"),
        )
        .unwrap();
        run(
            &session,
            "CREATE PROPERTY GRAPH g VERTEX TABLES (t KEY (id)) EDGE TABLES \
             (t AS e KEY (id) SOURCE KEY (id) REFERENCES t (id) \
             DESTINATION KEY (y) REFERENCES t (id) PROPERTIES (CAST(x AS INT) AS n))",
        )
        .unwrap();
        let error = run(&session, MATCH_G).unwrap_err();
        assert!(
            error.contains("22G0L") && !error.contains(SECRET),
            "{error}"
        );
    }

    /// The ids of the graph `g`'s vertices.
    const IDS: &str = "SELECT VALUE v.id FROM GRAPH_TABLE (g MATCH (a) COLUMNS (a.id AS id)) AS v \
                       ORDER BY v.id";

    /// The rows of `query` as text, on one line.
    fn rows(session: &PqliteSession, query: &str) -> String {
        let query = query.to_string();
        let RunOutcome::Query(handle) = session.run(&Commands::Exec { query }).0.unwrap() else {
            panic!("not a query");
        };
        let mut out = Vec::new();
        handle
            .drain(|rows, shape| render_query_text(rows, shape, &mut out))
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn run_each(session: &PqliteSession, statements: &[&str]) {
        for statement in statements {
            run(session, statement).unwrap();
        }
    }

    /// The hits and misses of the session's cache.
    fn lookups(session: &PqliteSession) -> (u64, u64) {
        session.graphs.graph_cache().hits_and_misses()
    }

    /// People 1 and 2, who know each other, in the graph `g`, and a table that it does not read.
    fn open_people() -> (tempfile::TempDir, PqliteSession) {
        let (dir, session) = open();
        run_each(
            &session,
            &[
                "CREATE TABLE person AS (SELECT * FROM << {'id': 1}, {'id': 2} >>)",
                "CREATE TABLE knows AS (SELECT * FROM << {'id': 1, 'src': 1, 'dst': 2} >>)",
                "CREATE TABLE other AS (SELECT * FROM << {'id': 1} >>)",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (person KEY (id)) EDGE TABLES (knows KEY (id) \
                 SOURCE KEY (src) REFERENCES person (id) DESTINATION KEY (dst) REFERENCES person (id))",
            ],
        );
        (dir, session)
    }

    #[test]
    fn the_second_statement_reuses_the_graph() {
        let (_dir, session) = open_people();
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        assert_eq!(lookups(&session), (0, 1));
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        assert_eq!(run(&session, "SELECT * FROM (g MATCH -[e]->) AS m"), Ok(1));
        assert_eq!(lookups(&session), (2, 1));
        assert_eq!(session.graphs.graph_cache().len(), 1);
    }

    #[test]
    fn an_insert_into_a_table_of_the_graph_builds_it_again() {
        let (_dir, session) = open_people();
        let edges = "SELECT * FROM (g MATCH -[e]->) AS m";
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        run(&session, "INSERT INTO person SELECT * FROM << {'id': 3} >>").unwrap();
        assert_eq!(rows(&session, IDS), "[ 1, 2, 3 ]");
        assert_eq!(run(&session, edges), Ok(1));
        assert_eq!(lookups(&session), (1, 2));
        let edge = "INSERT INTO knows SELECT * FROM << {'id': 2, 'src': 2, 'dst': 3} >>";
        run(&session, edge).unwrap();
        assert_eq!(run(&session, edges), Ok(2));
        assert_eq!(lookups(&session), (1, 3));
        assert_eq!(
            session.graphs.graph_cache().len(),
            1,
            "it replaced the old one"
        );
        // an edge that matches no vertex is an error on the first statement after it
        run(
            &session,
            "INSERT INTO knows SELECT * FROM << {'id': 3, 'src': 9, 'dst': 1} >>",
        )
        .unwrap();
        assert!(run(&session, edges).unwrap_err().contains("22G0L"));
    }

    #[test]
    fn a_write_that_the_graph_does_not_read_keeps_it() {
        let (_dir, session) = open_people();
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        let writes = [
            "INSERT INTO other SELECT * FROM << {'id': 2} >>",
            "CREATE TABLE more AS (SELECT * FROM person)",
            "CREATE TABLE id",
            "CREATE PROPERTY GRAPH h VERTEX TABLES (other KEY (id))",
            "DROP PROPERTY GRAPH h RESTRICT",
            // these read the graph itself
            "INSERT INTO other SELECT v.id FROM GRAPH_TABLE (g MATCH (a) COLUMNS (a.id AS id)) AS v",
            "CREATE TABLE ids AS (SELECT * FROM GRAPH_TABLE (g MATCH (a) COLUMNS (a.id AS id)))",
        ];
        run_each(&session, &writes);
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        assert_eq!(lookups(&session), (3, 1));
    }

    /// Every way that a graph can be read again after its definition changed.
    #[test]
    fn a_graph_made_again_is_built_again() {
        let (_dir, session) = open_people();
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        run(&session, "DROP PROPERTY GRAPH g RESTRICT").unwrap();
        assert!(session.graphs.graph_cache().is_empty());
        assert!(run(&session, IDS).is_err());
        let other = "CREATE PROPERTY GRAPH g VERTEX TABLES \
                     ((SELECT p.id + 10 AS id FROM person AS p) AS person KEY (id))";
        run(&session, other).unwrap();
        assert_eq!(rows(&session, IDS), "[ 11, 12 ]");

        // the same without this session's DROP, as another process does it
        run_each(
            &session,
            &["DROP PROPERTY GRAPH g RESTRICT", CREATE_PEOPLE_ONLY],
        );
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        let row = stored("g", other, &["person"]).encode().unwrap();
        db(&session).inject_property_graph_for_tests("g", &row);
        assert_eq!(rows(&session, IDS), "[ 11, 12 ]");
        assert_eq!(lookups(&session).0, 0);
    }

    const CREATE_PEOPLE_ONLY: &str = "CREATE PROPERTY GRAPH g VERTEX TABLES (person KEY (id))";

    /// The bytes of a row `{'id': id}`.
    fn id_row(session: &PqliteSession, id: i64) -> Vec<u8> {
        let row = db(session).read_row_for_tests("person", 0);
        let at = row.len() - size_of::<i64>();
        assert_eq!(row[at..], 1i64.to_le_bytes());
        [&row[..at], &id.to_le_bytes()].concat()
    }

    /// A write that rolls back frees its row ids, and the next write uses them for other rows. No
    /// statement sees the first rows, not even while that write is open.
    #[test]
    fn a_rolled_back_write_changes_nothing() {
        let (_dir, session) = open_people();
        let (third, fourth) = (id_row(&session, 3), id_row(&session, 4));
        let write = |row: &[u8]| {
            let mut writer = db(&session).open_table_for_append("person").unwrap();
            writer.push_row(row).unwrap();
            writer
        };
        // the graph is first built while the write is open
        let writer = write(&third);
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        assert_eq!(lookups(&session), (0, 1));
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        drop(writer);
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        assert_eq!(lookups(&session), (2, 1));

        write(&fourth).commit().unwrap();
        assert_eq!(db(&session).read_row_for_tests("person", 2), fourth);
        assert_eq!(rows(&session, IDS), "[ 1, 2, 4 ]");
    }

    /// A statement that reads the graph and writes to its tables builds it from the rows before
    /// the write, and the next statement sees the new rows.
    #[test]
    fn a_statement_that_writes_reads_committed_rows() {
        let (_dir, session) = open_people();
        let next = |step: u32| {
            format!(
                "INSERT INTO person SELECT v.id + {step} AS id FROM \
                 GRAPH_TABLE (g MATCH (a) COLUMNS (a.id AS id)) AS v"
            )
        };
        run(&session, &next(2)).unwrap();
        assert_eq!(rows(&session, IDS), "[ 1, 2, 3, 4 ]");
        run(&session, &next(4)).unwrap();
        assert_eq!(rows(&session, IDS), "[ 1, 2, 3, 4, 5, 6, 7, 8 ]");
        // these read the graph, then fail
        let into = |table: &str| next(9).replace("INTO person", &format!("INTO {table}"));
        run(&session, &into("missing")).unwrap_err();
        let again = "CREATE TABLE person AS \
                     (SELECT * FROM GRAPH_TABLE (g MATCH (a) COLUMNS (a.id AS id)))";
        run(&session, again).unwrap_err();
        assert_eq!(rows(&session, IDS), "[ 1, 2, 3, 4, 5, 6, 7, 8 ]");
    }

    /// A graph kept from a file is not used for the file opened again, or for another file whose
    /// tables have as many rows.
    #[test]
    fn a_file_opened_again_builds_its_graphs_again() {
        let dir = tempfile::tempdir().unwrap();
        let graphs = GraphSettings::default();
        let cache = Arc::clone(graphs.graph_cache());
        let open = |name: &str| {
            let path = dir.path().join(name);
            let session = PqliteSession::open(&path, DebugFlags::default()).unwrap();
            session.with_graph_settings(graphs.clone())
        };
        let make = |session: &PqliteSession, id: u32| {
            let person = format!("CREATE TABLE person AS (SELECT * FROM << {{'id': {id}}} >>)");
            run_each(session, &[&person, CREATE_PEOPLE_ONLY]);
        };
        let session = open("a.pqlite");
        make(&session, 1);
        assert_eq!(rows(&session, IDS), "[ 1 ]");
        drop(session);
        let session = open("a.pqlite");
        assert_eq!(rows(&session, IDS), "[ 1 ]");
        assert_eq!(cache.hits_and_misses(), (0, 2));
        drop(session);

        let session = open("b.pqlite");
        make(&session, 2);
        assert_eq!(rows(&session, IDS), "[ 2 ]");
        assert_eq!((cache.hits_and_misses(), cache.len()), ((0, 3), 1));
        drop(session);
        assert!(cache.is_empty(), "a closed session leaves nothing");
    }

    #[test]
    fn a_graph_over_the_cache_limit_is_built_for_each_statement() {
        let (_dir, session) = open_people();
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        let bytes = session.graphs.graph_cache().bytes();
        assert!(bytes > 0);
        for (limit, hits) in [(0, 0), (bytes - 1, 0), (bytes, 1)] {
            let session = PqliteSession {
                _one_thread: std::marker::PhantomData,
                db: session.db.clone(),
                debug: DebugFlags::default(),
                graphs: GraphSettings::default().with_graph_cache_bytes(limit),
            };
            for _ in 0..2 {
                assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
            }
            assert_eq!(lookups(&session).0, hits, "{limit}");
            assert_eq!(session.graphs.graph_cache().len() as u64, hits, "{limit}");
        }
    }

    /// With every budget, a statement charges the same, and fails with the same message, whichever
    /// of its graphs are kept.
    #[test]
    fn a_kept_graph_charges_what_its_build_did() {
        let (_dir, session) = open_people();
        let text = "x".repeat(1_000);
        let wide = format!("INSERT INTO other SELECT * FROM << {{'id': 0, 'x': '{text}'}} >>");
        let small: Vec<_> = (2..=100).map(|id| format!("{{'id': {id}}}")).collect();
        let small = small.join(", ");
        run_each(
            &session,
            &[
                &format!("INSERT INTO other SELECT * FROM << {small} >>"),
                &wide,
                // It reads a table of `g`. Its last row needs more room than it charges, and the
                // rows before it charge more than the estimate of its largest row.
                "CREATE PROPERTY GRAPH h VERTEX TABLES (person KEY (id), \
                 other KEY (id) PROPERTIES (CHAR_LENGTH(x || x) AS n))",
            ],
        );
        let entries: HashSet<EntryId> = ["g", "h"].map(hash_to_entry_id).into();
        // The units charged, or the error, with the graphs of `names` kept
        let build_with = |names: &[&str], budget: usize| {
            let settings = GraphSettings::default();
            let cache = settings.graph_cache();
            for name in names {
                let read = GraphRead::new(usize::MAX).with_cache(Arc::clone(cache));
                build(
                    &Snapshot::new(db(&session)).unwrap(),
                    &HashSet::from([hash_to_entry_id(name)]),
                    &Arc::new(read),
                )
                .unwrap();
            }
            let read = Arc::new(GraphRead::new(budget).with_cache(Arc::clone(cache)));
            let snapshot = Snapshot::new(db(&session)).unwrap();
            let built = build(&snapshot, &entries, &read);
            if built.is_ok() {
                assert_eq!(cache.hits_and_misses().0, names.len() as u64);
            }
            built.map(|_| read.used()).map_err(|e| e.to_string())
        };
        let enough = build_with(&[], usize::MAX).unwrap();
        let (mut failed, mut passed) = (0, 0);
        for budget in 0..enough + 50 {
            let expected = build_with(&[], budget);
            match &expected {
                Ok(_) => passed += 1,
                Err(_) => failed += 1,
            }
            for kept in [&["g"][..], &["h"], &["g", "h"]] {
                assert_eq!(build_with(kept, budget), expected, "{budget} {kept:?}");
            }
        }
        assert!(
            failed > enough,
            "no row needed more room than it charged: {failed} {enough}"
        );
        assert!(passed > 0, "{failed} {enough}");
    }

    /// The key has the tables that nested subqueries read.
    #[test]
    fn an_insert_into_a_table_of_a_nested_subquery_builds_the_graph_again() {
        let (_dir, session) = open_people();
        run_each(
            &session,
            &[
                "DROP PROPERTY GRAPH g RESTRICT",
                "CREATE TABLE deep AS (SELECT * FROM << {'id': 1} >>)",
                "CREATE PROPERTY GRAPH g VERTEX TABLES ((SELECT p.id FROM person AS p WHERE p.id IN \
                 (SELECT VALUE o.id FROM other AS o WHERE o.id IN (SELECT VALUE d.id FROM deep AS d))) \
                 AS v KEY (id))",
            ],
        );
        assert_eq!(rows(&session, IDS), "[ 1 ]");
        run(&session, "INSERT INTO other SELECT * FROM << {'id': 2} >>").unwrap();
        assert_eq!(rows(&session, IDS), "[ 1 ]");
        assert_eq!(lookups(&session), (0, 2));
        run(&session, "INSERT INTO deep SELECT * FROM << {'id': 2} >>").unwrap();
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        assert_eq!(lookups(&session), (1, 3));
    }

    /// The graph of each expression that gives a TIME today's date, or could, is kept for that day.
    #[test]
    fn a_graph_that_reads_the_clock_is_kept_for_a_day() {
        let (_dir, session) = open();
        let row =
            r#"{'id': 1, 'j': '{"t": "10:00:00", "d": "2024-01-31"}', 'time': TIME '10:00:00'}"#;
        run(
            &session,
            &format!("CREATE TABLE t AS (SELECT * FROM << {row} >>)"),
        )
        .unwrap();
        let property = |value: &str| {
            format!("CREATE PROPERTY GRAPH g VERTEX TABLES (t KEY (id) PROPERTIES ({value} AS p))")
        };
        let query = |value: &str| {
            format!(
                "CREATE PROPERTY GRAPH g VERTEX TABLES \
                 ((SELECT t.id, {value} AS p FROM t) AS v KEY (id))"
            )
        };
        // The definition, whether its value has today's date, and whether it is kept for a day only
        let cases = [
            ("JSON_VALUE(t.j, 'lax $.t.time()' RETURNING TIMESTAMP)", true, true),
            ("json_value(t.j, 'lax $.t.time()' returning Timestamp)", true, true),
            ("JSON_VALUE(t.j, 'lax $.t.time()' RETURNING TIMESTAMP WITH TIME ZONE)", true, true),
            ("JSON_VALUE(t.j, 'lax $x' PASSING t.\"time\" AS x RETURNING TIMESTAMP)", true, true),
            (
                "JSON_VALUE(t.j, 'lax $.none' RETURNING TIMESTAMP DEFAULT TIME '09:00:00' ON EMPTY)",
                true,
                true,
            ),
            ("CAST(t.\"time\" AS TIMESTAMP)", false, false),
            ("t.\"time\" < TIMESTAMP '2024-01-31 10:00:00'", false, false),
            ("JSON_VALUE(t.j, 'lax $.t.time().timestamp()')", false, false),
            ("JSON_VALUE(t.j, 'lax $.t.time().timestamp_tz()')", false, false),
            // this could, but its path gives no TIME
            ("JSON_VALUE(t.j, 'lax $.t' RETURNING TIMESTAMP)", false, true),
            // comparisons of a TIME in a path have no clock to read
            ("JSON_VALUE(t.j, 'lax $.t.time()' RETURNING TIME)", false, false),
            ("JSON_VALUE(t.j, 'lax $.t.time()' RETURNING DATE)", false, false),
            ("JSON_VALUE(t.j, 'lax $.d.date()' RETURNING DATE)", false, false),
            ("JSON_EXISTS(t.j, 'lax $.t.time() ? (@ < $.d.date())')", false, false),
            ("CAST(t.\"time\" AS DATE)", false, false),
        ];
        let values = "SELECT v.p FROM GRAPH_TABLE (g MATCH (a) COLUMNS (a.p AS p)) AS v";
        let today = || match ClockDate::from(&DateTime::from_system_now_utc()) {
            ClockDate::Date { year, month, day } => format!("{year:04}-{month:02}-{day:02}"),
            _ => panic!("the clock has no date"),
        };
        let mut ran = 0;
        for (value, has_today, for_a_day) in cases {
            for create in [property(&value.replace("t.j", "j")), query(value)] {
                if let Err(e) = run(&session, &create) {
                    // a path method that the engine does not have yet cannot read a clock
                    assert!(!has_today, "{create}: {e}");
                    continue;
                }
                ran += 1;
                // midnight can pass between these
                let before = today();
                let text = rows(&session, values);
                let days = [before, today()];
                let found = days.iter().any(|day| text.contains(day.as_str()));
                assert_eq!(found, has_today, "{create}: {text}");
                let cache = session.graphs.graph_cache();
                let id = db(&session).id();
                let mut source = None;
                let of_today = |built: &BuiltGraph| {
                    source = Some(built.source.clone());
                    built.today.is_some()
                };
                assert_eq!(cache.has_built(id, "g", of_today), for_a_day, "{create}");
                // On another day the graph is not found, and the next statement builds it
                let other_day = cache.get_built(id, "g", &source.unwrap(), ClockDate::NoDate);
                assert_eq!(other_day.is_err(), for_a_day, "{create}");
                assert_eq!(cache.len(), usize::from(!for_a_day), "{create}");
                run(&session, "DROP PROPERTY GRAPH g RESTRICT").unwrap();
            }
        }
        assert!(ran >= 20, "{ran}");
    }

    /// A caller can hold a graph that reads the date until the date changes.
    #[test]
    fn a_held_graph_that_reads_the_clock_is_right_for_a_day() {
        let (_dir, session) = open();
        let property = "JSON_VALUE(j, 'lax $.t.time()' RETURNING TIMESTAMP) AS p";
        run_each(
            &session,
            &[
                r#"CREATE TABLE t AS (SELECT * FROM << {'id': 1, 'j': '{"t": "10:00:00"}'} >>)"#,
                &format!(
                    "CREATE PROPERTY GRAPH g VERTEX TABLES (t KEY (id) PROPERTIES ({property}))"
                ),
            ],
        );
        let now = |held: Option<&HeldGraph>| match session.property_graph("g", 1, held).unwrap() {
            GraphNow::Ready(held) => held,
            _ => panic!("no graph"),
        };
        // midnight can pass between two of these, but not twice
        let same = |a: &HeldGraph, b: &HeldGraph| Arc::ptr_eq(&a.graph, &b.graph);
        let first = now(None);
        let second = now(Some(&first));
        assert!(same(&second, &first) || same(&now(Some(&second)), &second));
        let old = HeldGraph {
            today: Some(ClockDate::Date {
                year: 2024,
                month: 1,
                day: 31,
            }),
            ..second
        };
        session
            .graphs
            .graph_cache()
            .drop_built(db(&session).id(), "g");
        assert!(!same(&now(Some(&old)), &old));
    }

    /// What a build with stored graphs charges depends on the statement, so it is not kept.
    #[test]
    fn a_graph_with_stored_graphs_in_its_rows_is_not_kept() {
        let (dir, session) = open();
        let input = dir.path().join("g.ion");
        let row = "{id: 1, x: $graph::{nodes: [{id: a}], edges: []}}";
        std::fs::write(&input, row).unwrap();
        let create = format!(
            "CREATE TABLE t AS (SELECT * FROM read('{}') AS r)",
            input.display()
        );
        run_each(&session, &[&create, CREATE_G]);
        for _ in 0..2 {
            assert_eq!(run(&session, MATCH_G), Ok(1));
            // the stored graph itself
            assert_eq!(session.graphs.graph_cache().len(), 1);
        }
    }

    /// A graph over a table whose rows changed is built again, also when the table has as many rows
    /// and the same last row id as before.
    #[test]
    fn a_table_with_other_rows_builds_the_graph_again() {
        let (_dir, session) = open_people();
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        let (row, other) = (id_row(&session, 7), id_row(&session, 8));
        db(&session).inject_row_for_tests("person", 1, &id_row(&session, 2));
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        assert_eq!(lookups(&session), (0, 2), "a write, though of the same row");
        run_each(
            &session,
            &["DROP PROPERTY GRAPH g RESTRICT", CREATE_PEOPLE_ONLY],
        );
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        db(&session).replace_table_for_tests("person", &[&row]);
        assert_eq!(rows(&session, IDS), "[ 7 ]");
        db(&session).inject_row_for_tests("person", 0, &other);
        assert_eq!(rows(&session, IDS), "[ 8 ]");
        assert_eq!(lookups(&session).0, 0);
    }

    /// None of these parse. One that does must count its write (`HeedDB::count_write`) before it
    /// runs, or a kept graph stays after its rows change.
    #[test]
    fn no_other_statement_changes_or_removes_rows() {
        let (_dir, session) = open_people();
        for statement in [
            "UPSERT INTO person SELECT * FROM << {'id': 1} >>",
            "REPLACE INTO person SELECT * FROM << {'id': 1} >>",
            "TRUNCATE TABLE person",
            "ALTER TABLE person RENAME TO people",
        ] {
            assert!(
                Parser::default().parse(statement).is_err(),
                "{statement} parses now"
            );
            assert!(run(&session, statement).is_err(), "{statement} runs now");
        }
        assert_eq!(
            rows(&session, "SELECT VALUE p.id FROM person AS p"),
            "<< 1, 2 >>"
        );
    }

    /// A table that a graph reads stays, whatever else the definition reads or names.
    #[test]
    fn a_table_of_a_property_graph_is_not_dropped() {
        let (_dir, session) = open_people();
        run(
            &session,
            "CREATE TABLE names AS (SELECT * FROM << {'id': 1} >>)",
        )
        .unwrap();
        run(
            &session,
            "CREATE PROPERTY GRAPH h VERTEX TABLES ((SELECT * FROM << {'id': 1} >> AS p WHERE EXISTS \
             (SELECT 1 FROM names AS n WHERE n.id = p.id)) AS v KEY (id))",
        )
        .unwrap();
        for (table, graph) in [("person", "g"), ("KNOWS", "g"), ("names", "h")] {
            let error = run(&session, &format!("DROP TABLE {table}")).unwrap_err();
            let name = table.to_lowercase();
            let expected = format!("property graph \"{graph}\" reads table \"{name}\"");
            assert!(error.contains(&expected), "{error}");
        }
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        let error = run(&session, "DROP TABLE g").unwrap_err();
        assert!(
            error.contains("\"g\" is a property graph, not a table"),
            "{error}"
        );
        run(
            &session,
            "CREATE PROPERTY GRAPH \"G\" VERTEX TABLES (names KEY (id))",
        )
        .unwrap();
        let error = run(&session, "DROP TABLE \"G\"").unwrap_err();
        assert!(error.contains("\"G\" is a property graph"), "{error}");
        run(&session, "DROP PROPERTY GRAPH \"G\" RESTRICT").unwrap();

        run_each(
            &session,
            &[
                "DROP PROPERTY GRAPH g RESTRICT",
                "DROP TABLE person",
                "DROP TABLE knows RESTRICT",
            ],
        );
        run(&session, "SELECT * FROM person").unwrap_err();
        run(&session, "DROP TABLE person").unwrap_err();
        run(&session, "DROP TABLE IF EXISTS person").unwrap();
        // `h` still reads its table
        for (statement, why) in [
            ("DROP TABLE names", "property graph \"h\" reads"),
            ("DROP TABLE IF EXISTS names", "property graph \"h\" reads"),
            ("DROP TABLE IF EXISTS h", "\"h\" is a property graph"),
        ] {
            let error = run(&session, statement).unwrap_err();
            assert!(error.contains(why), "{statement}: {error}");
        }

        // A definition that cannot be read may read any table
        db(&session).inject_property_graph_for_tests("bad", &[0xEE]);
        run(&session, "CREATE TABLE unread").unwrap();
        let error = run(&session, "DROP TABLE unread").unwrap_err();
        assert!(error.contains("\"bad\" may read \"unread\""), "{error}");
        run(&session, "DROP TABLE IF EXISTS nothing").unwrap();
        let error = run(&session, "DROP TABLE nothing").unwrap_err();
        assert!(error.contains("table not found"), "{error}");
        run_each(
            &session,
            &["DROP PROPERTY GRAPH bad RESTRICT", "DROP TABLE unread"],
        );
    }

    /// Each statement leaves as many rows as before it, or the same last row, so only the count of
    /// writes tells the versions of the table apart.
    #[test]
    fn a_changed_or_deleted_row_builds_the_graph_again() {
        let (dir, session) = open_people();
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        run(&session, "DELETE FROM knows").unwrap();
        assert_eq!(rows(&session, IDS), "[ 1, 2 ]");
        run(&session, "UPDATE person SET id = 7 WHERE id = 1").unwrap();
        assert_eq!(rows(&session, IDS), "[ 2, 7 ]");
        run(&session, "DELETE FROM person WHERE id = 7").unwrap();
        assert_eq!(rows(&session, IDS), "[ 2 ]");
        // The new row takes the id of the deleted one
        run(&session, "DELETE FROM person WHERE id = 2").unwrap();
        run(&session, "INSERT INTO person << {'id': 8} >>").unwrap();
        assert_eq!(rows(&session, IDS), "[ 8 ]");
        assert_eq!(lookups(&session).0, 0);

        // A statement that changes no row, or fails, keeps the graph
        run(&session, "UPDATE person SET id = 9 WHERE id = 1").unwrap();
        run(&session, "DELETE FROM person WHERE id = 1").unwrap();
        run(&session, "UPDATE person SET id.x = 9").unwrap_err();
        assert_eq!(rows(&session, IDS), "[ 8 ]");
        assert_eq!(lookups(&session).0, 1);

        drop(session);
        let path = dir.path().join("g.pqlite");
        let session = PqliteSession::open(&path, DebugFlags::default()).unwrap();
        assert_eq!(rows(&session, IDS), "[ 8 ]");
    }

    /// A graph whose rows break a rule fails until DELETE or UPDATE repairs them.
    #[test]
    fn deletes_and_updates_break_and_repair_a_graph() {
        let (_dir, session) = open_people();
        let edges = "SELECT * FROM (g MATCH -[e]->) AS m";
        assert_eq!(run(&session, edges), Ok(1));
        // An edge without its vertex
        run(&session, "DELETE FROM person WHERE id = 2").unwrap();
        assert!(run(&session, edges).unwrap_err().contains("22G0L"));
        run(&session, "DELETE FROM knows WHERE dst = 2").unwrap();
        assert_eq!(run(&session, edges), Ok(0));
        // Two vertices with one key
        run(&session, "INSERT INTO person << {'id': 1}, {'id': 3} >>").unwrap();
        assert!(run(&session, edges)
            .unwrap_err()
            .contains("have the same KEY"));
        let repair = "DELETE FROM person WHERE id = 1";
        run(&session, repair).unwrap();
        assert_eq!(rows(&session, IDS), "[ 3 ]");
        // A key that is NULL
        run(&session, "INSERT INTO person << {'id': NULL} >>").unwrap();
        run(&session, IDS).unwrap_err();
        run(&session, "UPDATE person SET id = 4 WHERE id IS NULL").unwrap();
        assert_eq!(rows(&session, IDS), "[ 3, 4 ]");
    }

    /// A statement can read the graph whose tables it changes.
    #[test]
    fn a_delete_reads_the_graph_of_its_table() {
        let (_dir, session) = open_people();
        let isolated = "DELETE FROM knows WHERE dst IN \
                        (SELECT VALUE v.id FROM GRAPH_TABLE (g MATCH ()->(b) COLUMNS (b.id AS id)) AS v)";
        run(&session, isolated).unwrap();
        assert_eq!(run(&session, "SELECT * FROM (g MATCH -[e]->) AS m"), Ok(0));
        let swap = "UPDATE person SET id = (SELECT v.id FROM \
                    GRAPH_TABLE (g MATCH (a) COLUMNS (a.id AS id)) AS v WHERE v.id <> person.id)";
        run(&session, swap).unwrap();
        assert_eq!(
            rows(&session, "SELECT VALUE p.id FROM person AS p"),
            "<< 2, 1 >>"
        );
    }

    /// Stored graphs move inside their rows and tables, so their places name other graphs.
    #[test]
    fn a_stored_graph_is_read_again_after_its_row_changes() {
        let (dir, session) = open();
        let input = dir.path().join("g.ion");
        let rows_of_graphs = "{id: 1, g: $graph::{nodes: [{id: a}], edges: []}} \
             {id: 2, g: $graph::{nodes: [{id: a}, {id: b}], edges: [{id: e, ends: (a -> b)}]}}";
        std::fs::write(&input, rows_of_graphs).unwrap();
        let read = format!("SELECT * FROM read('{}') AS r", input.display());
        run_each(&session, &[&format!("CREATE TABLE s AS ({read})")]);
        let nodes = "SELECT r.id, COUNT(*) AS n FROM s AS r, (r.g MATCH (a)) AS m GROUP BY r.id";
        let count = |id: &str| rows(&session, &format!("{nodes} HAVING r.id = {id}"));
        assert_eq!(count("1"), "<< { 'id': 1, 'n': 1 } >>");
        assert_eq!(count("2"), "<< { 'id': 2, 'n': 2 } >>");
        // Each graph takes the place of the other
        let other = "(SELECT o.g FROM s AS o WHERE o.id <> s.id)";
        run(&session, &format!("UPDATE s SET g = {other}")).unwrap();
        assert_eq!(count("1"), "<< { 'id': 1, 'n': 2 } >>");
        assert_eq!(count("2"), "<< { 'id': 2, 'n': 1 } >>");
        // Its bytes stay as they are when a change comes after it, or before it
        run(&session, "UPDATE s SET id = 'longer', x = 1 WHERE id = 1").unwrap();
        assert_eq!(count("'longer'"), "<< { 'id': 'longer', 'n': 2 } >>");
        run(&session, "UPDATE s SET x = [g], g = MISSING WHERE id = 2").unwrap();
        run(&session, "UPDATE s SET x[1] = 0, id = 3 WHERE id = 2").unwrap();
        run(&session, "UPDATE s SET g = x[0] WHERE id = 3").unwrap();
        run(&session, "DELETE FROM s WHERE id = 'longer'").unwrap();
        assert_eq!(count("3"), "<< { 'id': 3, 'n': 1 } >>");
    }

    /// A write that this session does not make drops the stored graphs of its own table only.
    #[test]
    fn a_write_of_another_connection_keeps_the_stored_graphs_of_other_tables() {
        let (dir, session) = open();
        let input = dir.path().join("g.ion");
        std::fs::write(&input, "{g: $graph::{nodes: [{id: a}], edges: []}}").unwrap();
        for table in ["t", "u"] {
            let read = format!("SELECT * FROM read('{}') AS r", input.display());
            run_each(&session, &[&format!("CREATE TABLE {table} AS ({read})")]);
        }
        let read = |table: &str| {
            let before = lookups(&session);
            let nodes = format!("SELECT * FROM {table} AS r, (r.g MATCH (a)) AS m");
            assert_eq!(run(&session, &nodes), Ok(1));
            let after = lookups(&session);
            (after.0 - before.0, after.1 - before.1)
        };
        assert_eq!([read("t"), read("u")], [(0, 1), (0, 1)]);
        assert_eq!([read("t"), read("u")], [(1, 0), (1, 0)]);
        // Past the session, as another process writes
        let writer = db(&session).open_table_for_append("t").unwrap();
        writer.commit().unwrap();
        assert_eq!([read("t"), read("u")], [(0, 1), (1, 0)]);
    }

    /// The places that can read a clock, by file: a statement that reaches a new one may give
    /// another graph each time. If this fails, check that [`CompiledPlan::reads_today`]
    /// is true for every plan that reaches the new place, add a case to
    /// `a_graph_that_reads_the_clock_is_kept_for_a_day`, and then change the list.
    #[test]
    fn the_engine_reads_the_clock_in_known_places() {
        // Every crate that a query runs through
        const CRATES: [&str; 15] = [
            "partiql-parser",
            "partiql-ast",
            "partiql-ast-passes",
            "partiql-catalog",
            "partiql-common",
            "partiql-logical",
            "partiql-logical-planner",
            "partiql-value",
            "partiql-vm",
            "partiql-graph",
            "partiql-graph-store",
            "partiql-tools",
            "partiql-json",
            "partiql-json-item",
            "partiql-types",
        ];
        // Reads of the system's clock, and uses of the two functions and the field that hold one
        const READS: [&str; 7] = [
            "now_utc(",
            "now_local(",
            "current_local_offset(",
            "SystemTime",
            "UNIX_EPOCH",
            "today_utc(",
            "json_today",
        ];
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut dirs: Vec<PathBuf> = CRATES.iter().map(|c| root.join(c).join("src")).collect();
        let mut found = BTreeMap::new();
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = fs::read_to_string(&path).unwrap().replace("\r\n", "\n");
                    let code = text.split("#[cfg(test)]\nmod tests").next().unwrap();
                    let lines = code.lines().filter(|l| !l.trim_start().starts_with("//"));
                    let count = lines
                        .filter(|l| READS.iter().any(|r| l.contains(r)))
                        .count();
                    if count > 0 {
                        let name = path.strip_prefix(&root).unwrap();
                        found.insert(name.to_string_lossy().replace('\\', "/"), count);
                    }
                }
            }
        }
        // `partiql-json` and `partiql-vm/src/json.rs` turn the clock's time into a date. Lowering
        // reads it for a DEFAULT, and the plan's run for a path's TIME. This file reads it to
        // know when a graph that the graph page holds is of another day.
        let known = [
            ("partiql-json/src/ops/run.rs", 1),
            ("partiql-logical-planner/src/lower/json.rs", 1),
            ("partiql-logical/src/json.rs", 2),
            ("partiql-tools/src/session/property_graph.rs", 3),
            ("partiql-value/src/datetime.rs", 2),
            ("partiql-vm/src/json.rs", 1),
            ("partiql-vm/src/plan.rs", 5),
        ];
        assert_eq!(found, known.map(|(f, n)| (f.to_string(), n)).into());
    }

    /// The indexes that queries add to a kept graph count, and the limit holds with them. A graph
    /// that no longer fits is dropped, and the queries give the same rows.
    #[test]
    fn a_kept_graph_counts_the_indexes_that_queries_add() {
        let (_dir, session) = open();
        let row = |i: u32| format!("{{'id': {i}, 'name': 'person number {i}'}}");
        let people: Vec<_> = (0..200).map(row).collect();
        let create = format!(
            "CREATE TABLE t AS (SELECT * FROM << {} >>)",
            people.join(", ")
        );
        run_each(&session, &[&create, CREATE_G]);
        let by_name = "SELECT VALUE v.id FROM GRAPH_TABLE \
                       (g MATCH (a WHERE a.name = 'person number 7') COLUMNS (a.id AS id)) AS v";
        let cache = session.graphs.graph_cache();
        assert_eq!(rows(&session, by_name), "<< 7 >>");
        let graph = cache.bytes();
        // the second query with a WHERE builds its index
        assert_eq!(rows(&session, by_name), "<< 7 >>");
        let with_index = cache.bytes();
        assert!(
            with_index > graph + 200 * "person number 7".len(),
            "{with_index}"
        );
        assert_eq!(rows(&session, by_name), "<< 7 >>");
        assert_eq!((cache.bytes(), cache.len()), (with_index, 1));

        for (limit, kept) in [(with_index, 1), (with_index - 1, 0)] {
            let session = PqliteSession {
                _one_thread: std::marker::PhantomData,
                db: session.db.clone(),
                debug: DebugFlags::default(),
                graphs: GraphSettings::default().with_graph_cache_bytes(limit),
            };
            for _ in 0..2 {
                assert_eq!(rows(&session, by_name), "<< 7 >>");
            }
            assert_eq!(session.graphs.graph_cache().len(), kept, "{limit}");
            assert_eq!(rows(&session, by_name), "<< 7 >>");
            assert!(session.graphs.graph_cache().bytes() <= limit);
        }
    }

    /// What builds a graph gives: the graph with its order and every payload, the units it
    /// charges, and those that had to be left.
    type Shown = (String, usize, usize);

    fn shown(graph: &VmGraph, units: usize, needed: usize) -> Shown {
        let graph = graph.to_simple().unwrap();
        let topology = graph.topology();
        let mut text = format!("{:?}", graph.payloads());
        let nodes = topology.nodes().map(|node| (GElemRef::Node(node), None));
        let edges = topology.edges();
        let edges = edges.map(|edge| (GElemRef::Edge(edge), topology.ends(edge)));
        for (element, ends) in nodes.chain(edges) {
            let labels: Vec<&str> = topology.label_names(element).collect();
            text += &format!("{:?} {labels:?} {ends:?}", topology.id(element));
        }
        (text, units, needed)
    }

    /// The graph `g` as [`graph_rows`] builds it with `left` units on 1, 2 and 8 threads, which
    /// must give the same, and as the engine does with no limit.
    fn both_ways(session: &PqliteSession, left: usize) -> (Option<Shown>, Result<Shown>) {
        both_ways_after(session, left, || {})
    }

    /// As [`both_ways`], calling `between` once the tables are read.
    fn both_ways_after(
        session: &PqliteSession,
        left: usize,
        between: impl FnOnce(),
    ) -> (Option<Shown>, Result<Shown>) {
        let db = db(session);
        let rtxn = db.read_txn().unwrap();
        let row = db.property_graph_row(&rtxn, "g").unwrap().unwrap();
        let (def, _) = load(row, "g", &Names::read(db, &rtxn).unwrap()).unwrap();
        let copy = |table: String| {
            let block = copy_table(db, &rtxn, &table, |_| Ok(())).unwrap();
            (table, Arc::new(block))
        };
        let blocks: Vec<_> = tables_of(&def).unwrap().into_iter().map(copy).collect();
        let graphs = Arc::new(GraphRead::new(usize::MAX));
        let catalog = SnapshotCatalog::new(db, &graphs, blocks).unwrap();
        drop(rtxn);
        between();
        let now = DateTime::from_system_now_utc();
        let on = |threads| {
            let statement = Statement {
                now: &now,
                left,
                threads,
            };
            let built = graph_rows::build(&def, &catalog, statement).unwrap();
            built.map(|b| shown(&b.graph, b.units, b.needed))
        };
        let by_rows = on(1);
        // not `assert_eq`, whose message would be the graph
        assert!(by_rows == on(2) && by_rows == on(8));
        let by_engine = build_with_engine("g", &def, &catalog, &now, &graphs)
            .map(|new| shown(&new.graph, graphs.used(), new.needed));
        (by_rows, by_engine)
    }

    /// A thread that panics or a payload that is lost ends the statement, which does not try the
    /// engine instead. So it does when the graph is extended.
    #[test]
    fn a_bug_of_a_build_is_an_error() {
        let error = "property graph \"g\": building it failed: this is a bug in pqlite";
        for bug in [&graph_rows::PANIC_IN_BUILDS, &graph_rows::LOSE_A_PAYLOAD] {
            let (_dir, session) = open_people();
            for person in [3, 4] {
                bug.set(true);
                let failed = run(&session, MATCH_G);
                bug.set(false);
                assert_eq!(failed, Err(error.to_string()));
                assert_eq!(run(&session, MATCH_G), Ok(1));
                let insert = format!("INSERT INTO person << {{'id': {person}}} >>");
                run(&session, &insert).unwrap();
            }
        }
    }

    /// The planner refuses such a definition, so no statement gets here.
    #[test]
    fn tables_with_one_alias_are_left_to_the_engine() {
        let (_dir, session) = open_people();
        let db = db(&session);
        let rtxn = db.read_txn().unwrap();
        let row = db.property_graph_row(&rtxn, "g").unwrap().unwrap();
        let (mut def, _) = load(row, "g", &Names::read(db, &rtxn).unwrap()).unwrap();
        let graphs = Arc::new(GraphRead::new(usize::MAX));
        let empty = |table| (table, Arc::new(RowBlock::default()));
        let blocks: Vec<_> = tables_of(&def).unwrap().into_iter().map(empty).collect();
        let catalog = SnapshotCatalog::new(db, &graphs, blocks).unwrap();
        let now = DateTime::from_system_now_utc();
        let statement = Statement::new(&now, &graphs);
        let build = |def: &_| graph_rows::build(def, &catalog, statement).unwrap();
        assert!(build(&def).is_some());
        let twice = def.vertex_tables[0].clone();
        def.vertex_tables.push(twice);
        assert!(build(&def).is_none());
        let error = build_with_engine("g", &def, &catalog, &now, &graphs)
            .err()
            .unwrap();
        assert!(error.to_string().contains("two tables with one alias"));
    }

    /// The columns that a definition's vertices and edges read, in values of every type.
    const MIXED_ROWS: &[&str] = &[
        "CREATE TABLE v",
        "CREATE TABLE e",
        "INSERT INTO v << {'id': 1, 'k': 'a', 'x': 1.50, 'long': 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'}, \
         {'K': 'b\"\\\u{e9}', 'Id': -2, 'x': NULL, 'd': DATE '2026-01-02', 'n': {'a': [1, NULL, {'b': 2e0}], 'c': <<true, 'x'>>}}, \
         {'id': 3, 'k': '', 'X': MISSING, 'id': 4, 't': TIMESTAMP '2026-01-02 03:04:05.5', 'u': TIME '01:02:03'} >>",
        "INSERT INTO e << {'id': 1, 's': 1, 'sk': 'a', 'd': -2, 'dk': 'b\"\\\u{e9}', 'w': 1}, \
         {'id': '1', 's': 3, 'sk': '', 'd': 3, 'dk': ''} >>",
    ];

    #[test]
    fn plain_tables_build_the_graph_that_the_engine_builds() {
        let vertices = "VERTEX TABLES (v KEY (id, k)";
        let edges = "EDGE TABLES (e KEY (id) SOURCE KEY (dk, d) REFERENCES v (k, id) \
                     DESTINATION KEY (s, sk) REFERENCES v (id, k)";
        for definition in [
            format!("{vertices})"),
            format!("{vertices}) {edges})"),
            format!("{vertices} NO PROPERTIES) {edges} NO PROPERTIES)"),
            format!("{vertices} PROPERTIES (x, n AS m, nope)) {edges} LABEL l PROPERTIES (w, id))"),
            format!("{vertices} PROPERTIES ALL COLUMNS EXCEPT (K, x)) {edges} LABEL a LABEL b)"),
            format!(
                "{vertices} LABEL a PROPERTIES ALL COLUMNS EXCEPT (id, k, i) LABEL b PROPERTIES \
                 (id AS i, x)) {edges})"
            ),
            "VERTEX TABLES (v AS \"V \"\"1\" KEY (id), v AS w KEY (k)) EDGE TABLES (v AS e \
                 KEY (id) SOURCE KEY (k) REFERENCES w (k) DESTINATION KEY (id) REFERENCES \
                 \"V \"\"1\" (id))"
                .to_string(),
        ] {
            builds_as_the_engine_does(&definition);
        }
    }

    fn builds_as_the_engine_does(definition: &str) {
        let (_dir, session) = open();
        run_each(&session, MIXED_ROWS);
        let create = format!("CREATE PROPERTY GRAPH g {definition}");
        run_each(&session, &[&create]);
        let (by_rows, by_engine) = both_ways(&session, usize::MAX);
        let by_engine = by_engine.unwrap_or_else(|e| panic!("{definition}: {e}"));
        let by_rows = by_rows.unwrap_or_else(|| panic!("{definition}: left to the engine"));
        let (graph, units, needed) = &by_rows;
        assert_eq!((graph, *units), (&by_engine.0, by_engine.1), "{definition}");
        // It needs the budget that the engine needs. That reads a subquery to its end before the
        // first element, so it can need a little more
        let read_first = definition.contains("(SELECT");
        assert!(
            *needed == by_engine.2 || read_first && *needed < by_engine.2,
            "{definition}"
        );
        let least = *units.max(needed);
        assert_eq!(both_ways(&session, least).0.as_ref(), Some(&by_rows));
        assert_eq!(both_ways(&session, least - 1).0, None, "{definition}");
    }

    /// Tables with filters, expressions and queries of one table in each other.
    #[test]
    fn computed_tables_build_the_graph_that_the_engine_builds() {
        let edges = "EDGE TABLES (e KEY (id) SOURCE KEY (dk, d) REFERENCES v (k, id) \
                     DESTINATION KEY (s, sk) REFERENCES v (id, k))";
        for (rows, rest) in [
            // The properties of a table by name
            ("v", "PROPERTIES (id + 1 AS n, UPPER(k) AS up, x * 2 AS x, n.a[0] AS head)"),
            ("v", "PROPERTIES (CASE WHEN id > 0 THEN 'p' END AS sign, COALESCE(x, id) AS c)"),
            ("v", "PROPERTIES (CAST(k AS INTEGER) AS i, k LIKE 'a%' AS a, n IS NOT NULL AS t, x IS MISSING AS u)"),
            ("v", "PROPERTIES ({'a': [id, <<k>>], 'b': d} AS built, t AS t, u AS u)"),
            ("v", "PROPERTIES (NULLIF(id, 1) AS n, id BETWEEN 0 AND 3 AS b, EXTRACT(YEAR FROM d) AS y)"),
            // Filters: TRUE keeps a row, FALSE, NULL and MISSING drop it
            ("(SELECT * FROM v AS t WHERE t.id > 0)", ""),
            ("(SELECT * FROM v AS t WHERE t.x > 0)", "PROPERTIES ALL COLUMNS EXCEPT (id, x)"),
            ("(SELECT * FROM v AS t WHERE t.nope = 1)", ""),
            ("(SELECT * FROM v AS t WHERE CAST(t.k AS INTEGER) = 1 OR t.id = 3)", ""),
            // Rows that the query makes
            ("(SELECT t.id AS id, t.k AS k, t.x + 1 AS y, t.nope AS nope FROM v AS t)", ""),
            ("(SELECT t.id AS id, t.k AS k, t.n AS n FROM v AS t)", "PROPERTIES (n, id - 1 AS m)"),
            ("(SELECT VALUE {'id': t.id, 'k': t.k, 'both': t.k || t.k} FROM v AS t)", ""),
            ("(SELECT VALUE {'k': t.k, 'id': t.id, 'id': 9} FROM v AS t)", "PROPERTIES (id AS i)"),
            // One in the other
            (
                "(SELECT s.id, s.k, s.x AS z FROM (SELECT * FROM v AS t WHERE t.id < 4) AS s \
                 WHERE s.id > 0)",
                "PROPERTIES ALL COLUMNS EXCEPT (k)",
            ),
            (
                "(SELECT q.id, q.k, q.y + 1 AS y FROM (SELECT s.id, s.k, s.x + 1 AS y FROM \
                 (SELECT t.id, t.k, t.x FROM v AS t WHERE t.id < 4) AS s WHERE s.id <> 1) AS q)",
                "",
            ),
            ("(SELECT * FROM (SELECT * FROM (SELECT * FROM v AS t) AS s) AS q)", ""),
            (
                "(SELECT * FROM (SELECT VALUE {'id': t.id, 'k': t.k} FROM v AS t) AS s)",
                "PROPERTIES ALL COLUMNS EXCEPT (id)",
            ),
        ] {
            let table = match rows {
                "v" => "v".to_string(),
                _ => format!("{rows} AS v"),
            };
            builds_as_the_engine_does(&format!("VERTEX TABLES ({table} KEY (id, k) {rest})"));
        }
        // Edges of filtered vertices, and filtered edges
        for definition in [
            format!("VERTEX TABLES ((SELECT * FROM v AS t WHERE t.id < 4) AS v KEY (id, k)) {edges}"),
            "VERTEX TABLES ((SELECT * FROM v AS t WHERE t.id <> 1) AS v KEY (id, k)) EDGE TABLES \
             ((SELECT x.id, x.s, x.d AS d, x.sk || '' AS sk, x.dk, x.s + x.d AS sum FROM e AS x WHERE \
             x.s <> 1) AS e KEY (id) SOURCE KEY (dk, d) REFERENCES v (k, id) DESTINATION KEY (s, sk) \
             REFERENCES v (id, k))"
                .to_string(),
        ] {
            builds_as_the_engine_does(&definition);
        }
    }

    /// The bytes of a row with these attributes.
    fn row_of(attributes: Vec<(&str, i64)>) -> Vec<u8> {
        let mut row = vec![TAG_TUPLE];
        row.extend((attributes.len() as u32).to_le_bytes());
        for (name, value) in attributes {
            put_text(&mut row, name).unwrap();
            row.push(TAG_INTEGER);
            row.extend(value.to_le_bytes());
        }
        row
    }

    /// A table of several parts keeps the order of its rows, whatever thread reads each.
    #[test]
    fn tables_of_many_parts_build_the_graph_that_the_engine_builds() {
        let (_dir, session) = open();
        run_each(&session, &["CREATE TABLE v", "CREATE TABLE e"]);
        let append = |table: &str, rows: &mut dyn Iterator<Item = Vec<(&str, i64)>>| {
            let mut writer = db(&session).open_table_for_append(table).unwrap();
            for row in rows {
                writer.push_row(&row_of(row)).unwrap();
            }
            writer.commit().unwrap();
        };
        let n = 20_000i64;
        let vertex = |i: i64| vec![("id", i * 7), ("n", i)];
        append("v", &mut (0..n).map(vertex));
        let edge = |i: i64| vec![("s", i % n * 7), ("d", i * i % n * 7), ("id", i)];
        append("e", &mut (0..3 * n).map(edge));
        let create = "CREATE PROPERTY GRAPH g VERTEX TABLES (v KEY (id)) EDGE TABLES (e KEY (id) \
                      SOURCE KEY (s) REFERENCES v (id) DESTINATION KEY (d) REFERENCES v (id))";
        run_each(&session, &[create]);
        let (by_rows, by_engine) = both_ways(&session, usize::MAX);
        let by_engine = by_engine.unwrap();
        assert!(by_rows.as_ref() == Some(&by_engine));
        // The budget is one for all threads
        let least = by_engine.1.max(by_engine.2);
        assert!(both_ways(&session, least).0 == by_rows);
        assert!(both_ways(&session, least - 1).0.is_none());

        // The threads read the rows that one transaction saw, not what is written meanwhile
        let more = || append("e", &mut [vec![("s", 0), ("d", 0), ("id", -1)]].into_iter());
        assert!(both_ways_after(&session, usize::MAX, more).0 == by_rows);

        // Two bad rows in different parts: the error is of the first, whoever finds which first
        for (at, table, bad, error) in [
            (
                30_000,
                "e",
                vec![("s", 1), ("d", 0), ("id", -2)],
                "source key that matches no row",
            ),
            (
                20_000,
                "e",
                vec![("s", 0), ("d", 1), ("id", -3)],
                "destination key that matches",
            ),
            (
                10_000,
                "e",
                vec![("s", 0), ("id", -4)],
                "NULL or MISSING destination key",
            ),
            (
                15_000,
                "v",
                vec![("id", 7)],
                "rows 2 and 15001 of vertex table",
            ),
            (9_000, "v", vec![("n", 7)], "NULL or MISSING KEY column"),
        ] {
            db(&session).inject_row_for_tests(table, at, &row_of(bad));
            let (by_rows, by_engine) = both_ways(&session, usize::MAX);
            assert!(by_rows.is_none());
            let engine_error = by_engine.unwrap_err().to_string();
            assert!(engine_error.contains(error), "{engine_error}");
            assert!(
                engine_error.contains(&(at + 1).to_string()),
                "{engine_error}"
            );
            assert_eq!(run(&session, MATCH_G), Err(engine_error));
        }
    }

    /// Each session, on 1 and on 8 threads, gives the graph of the tables as they are after each
    /// statement, over tables of several parts.
    #[test]
    fn updates_and_deletes_change_the_graph_on_any_number_of_threads() {
        for (vertices, edges) in [
            ("v", "e"),
            (
                "(SELECT t.id, t.n + 0 AS n FROM v AS t WHERE t.n > 0) AS v",
                "(SELECT * FROM e AS t WHERE t.id % 10 >= 0) AS e",
            ),
        ] {
            updates_and_deletes_on_threads(vertices, edges);
        }
    }

    fn updates_and_deletes_on_threads(vertices: &str, edges: &str) {
        let (_dir, session) = open();
        let on = |threads| PqliteSession {
            _one_thread: std::marker::PhantomData,
            db: session.db.clone(),
            debug: DebugFlags::default(),
            graphs: GraphSettings::default().with_build_threads(threads),
        };
        let sessions = [on(1), on(8)];
        run_each(&session, &["CREATE TABLE v", "CREATE TABLE e"]);
        let n = 10_000i64;
        let append = |table: &str, row: &dyn Fn(i64) -> Vec<(&'static str, i64)>| {
            let mut writer = db(&session).open_table_for_append(table).unwrap();
            for i in 0..n {
                writer.push_row(&row_of(row(i))).unwrap();
            }
            writer.commit().unwrap();
        };
        append("v", &|i| vec![("id", i), ("n", 1)]);
        append("e", &|i| vec![("id", i), ("s", i), ("d", (i + 1) % n)]);
        let create = format!(
            "CREATE PROPERTY GRAPH g VERTEX TABLES ({vertices} KEY (id)) EDGE TABLES ({edges} KEY \
             (id) SOURCE KEY (s) REFERENCES v (id) DESTINATION KEY (d) REFERENCES v (id))"
        );
        run_each(&session, &[&create]);
        let sums = "SELECT COUNT(*) AS c, SUM(r.n) AS n, SUM(r.d) AS d FROM GRAPH_TABLE (g \
                    MATCH (a)-[e]->(b) COLUMNS (a.n AS n, e.d AS d)) AS r";
        let all = n * (n - 1) / 2;
        // Every tenth edge goes: 500 that start at an `n` of 2, and 500 at an `n` of 1
        let kept = n - n / 10;
        let tenths: i64 = (0..n).step_by(10).map(|i| i + 1).sum();
        for (statement, count, n_sum, d_sum) in [
            ("UPDATE v SET n = 2 WHERE id < 5000", n, n + 5_000, all),
            (
                "DELETE FROM e WHERE id % 10 = 0",
                kept,
                n + 3_500,
                all - tenths,
            ),
            ("UPDATE e SET d = 0 WHERE id >= 5000", kept, n + 3_500, {
                (0..5_000).filter(|i| i % 10 != 0).map(|i| i + 1).sum()
            }),
        ] {
            run(&session, statement).unwrap();
            let expected = format!("<< {{ 'c': {count}, 'n': {n_sum}, 'd': {d_sum} }} >>");
            for session in &sessions {
                assert_eq!(rows(session, sums), expected, "{statement}");
            }
            let (by_rows, by_engine) = both_ways(&session, usize::MAX);
            let by_engine = by_engine.unwrap();
            let costs = |shown: &Shown| (shown.0.len(), shown.1, shown.2);
            assert!(
                by_rows.as_ref() == Some(&by_engine),
                "{statement}: {:?} {:?}",
                by_rows.as_ref().map(costs),
                costs(&by_engine)
            );
        }
        // A vertex that an edge needs is gone
        run(&session, "DELETE FROM v WHERE id = 7501").unwrap();
        let [one, eight] = sessions.each_ref().map(|s| run(s, sums).unwrap_err());
        assert_eq!(one, eight);
        assert!(one.contains("22G0L"), "{one}");
        run(&session, "DELETE FROM e WHERE s = 7501").unwrap();
        for session in &sessions {
            assert!(rows(session, sums).contains(&format!("'c': {}", kept - 1)));
        }
    }

    /// UPDATE and DELETE leave gaps in the row ids.
    #[test]
    fn gaps_in_the_row_ids_change_nothing() {
        let (_dir, session) = open_people();
        for id in [5, 9, 1 << 40] {
            let row = id_row(&session, id);
            db(&session).inject_row_for_tests("person", id as u64, &row);
        }
        let (by_rows, by_engine) = both_ways(&session, usize::MAX);
        assert_eq!(by_rows, Some(by_engine.unwrap()));
        assert_eq!(rows(&session, IDS), "[ 1, 2, 5, 9, 1099511627776 ]");
    }

    /// The engine builds these, or finds what is wrong with them.
    #[test]
    fn other_graphs_are_left_to_the_engine() {
        let keys = "INSERT INTO v << {'id': 1} >>";
        let edges = "VERTEX TABLES (v KEY (id)) EDGE TABLES (e KEY (id) SOURCE KEY (s) REFERENCES \
                     v (id) DESTINATION KEY (d) REFERENCES v (id))";
        for (rows, definition, works) in [
            (keys, "VERTEX TABLES ((SELECT DISTINCT t.id FROM v AS t) AS v KEY (id))", true),
            (keys, "VERTEX TABLES ((SELECT t.id FROM v AS t LIMIT 1) AS v KEY (id))", true),
            (keys, "VERTEX TABLES ((SELECT t.id FROM v AS t ORDER BY t.id) AS v KEY (id))", true),
            (
                keys,
                "VERTEX TABLES ((SELECT t.id, COUNT(*) AS n FROM v AS t GROUP BY t.id) AS v KEY (id))",
                true,
            ),
            (
                keys,
                "VERTEX TABLES ((SELECT i AS id FROM v AS t AT i) AS v KEY (id))",
                false,
            ),
            (
                keys,
                "VERTEX TABLES ((SELECT t.id FROM v AS t, v AS s) AS v KEY (id))",
                true,
            ),
            (
                keys,
                "VERTEX TABLES ((SELECT t.id FROM v AS t, <<1>> AS s) AS v KEY (id))",
                true,
            ),
            (
                keys,
                "VERTEX TABLES ((SELECT t.id FROM v AS t OUTER UNION ALL SELECT s.k AS id FROM e AS s) \
                 AS v KEY (id))",
                true,
            ),
            (
                keys,
                "VERTEX TABLES ((SELECT t.id FROM v AS t WHERE EXISTS (SELECT * FROM v AS s)) AS v \
                 KEY (id))",
                true,
            ),
            (
                keys,
                "VERTEX TABLES ((SELECT t.id FROM v AS t WHERE t.id IN (SELECT VALUE s.id FROM v AS \
                 s)) AS v KEY (id))",
                true,
            ),
            (
                "INSERT INTO v << {'id': 1.0} >>",
                "VERTEX TABLES (v KEY (id))",
                true,
            ),
            (
                "INSERT INTO v << {'id': 1}, {'id': 1} >>",
                "VERTEX TABLES (v KEY (id))",
                false,
            ),
            (
                "INSERT INTO v << {'id': NULL} >>",
                "VERTEX TABLES (v KEY (id))",
                false,
            ),
            (
                "INSERT INTO v << {'k': 1} >>",
                "VERTEX TABLES (v KEY (id))",
                false,
            ),
            ("INSERT INTO v << 1 >>", "VERTEX TABLES (v KEY (id))", false),
            (
                "INSERT INTO e << {'id': 1, 's': 1, 'd': 1} >>",
                edges,
                false,
            ),
            (
                "INSERT INTO e << {'id': 1, 's': NULL, 'd': 1} >>",
                edges,
                false,
            ),
        ] {
            let (_dir, session) = open();
            let create = format!("CREATE PROPERTY GRAPH g {definition}");
            run_each(
                &session,
                &["CREATE TABLE v", "CREATE TABLE e", rows, &create],
            );
            let (by_rows, by_engine) = both_ways(&session, usize::MAX);
            assert_eq!(by_rows, None, "{rows} {definition}");
            assert_eq!(by_engine.is_ok(), works, "{rows} {definition}");
            let error = by_engine.err().map(|e| e.to_string());
            assert_eq!(run(&session, MATCH_G).err(), error, "{rows} {definition}");
        }
    }

    /// Everything that a session keeps for the graph `g` as its tables are, but not its memory,
    /// which depends on how the graph was made.
    fn kept(session: &PqliteSession) -> Option<String> {
        let mut text = None;
        let cache = session.graphs.graph_cache();
        cache.has_built(db(session).id(), "g", |built| {
            if built.failed.is_some() {
                return false;
            }
            let parts = built.parts.as_ref().map(|parts| {
                let elements: Vec<_> = parts.elements.iter().map(Elements::costs).collect();
                format!("{:?} {elements:?}", parts.sizes)
            });
            let cost = &built.cost;
            let graph = shown(&built.graph, cost.units, cost.needed);
            let index = format!("{:?}", built.graph.topology().index());
            text = Some(format!("{graph:?} {index} {cost:?} {parts:?}"));
            true
        });
        text
    }

    /// A session that has built nothing, with a new open database of the same file. So it shares
    /// neither the kept graphs nor the noted changes.
    fn another(session: &PqliteSession, threads: usize) -> PqliteSession {
        let path = db(session).path().to_path_buf();
        let session = PqliteSession::open(&path, DebugFlags::default()).unwrap();
        session.with_graph_settings(GraphSettings::default().with_build_threads(threads))
    }

    /// Runs a query of `g` in the session and in a new one, which must agree on the result or the
    /// error, and on all that they keep. The new one gets every error from the engine. Returns
    /// whether the session updated its graph.
    fn agrees_with_a_rebuild(session: &PqliteSession, after: &str) -> bool {
        let query = "SELECT * FROM (g MATCH (a)-[e]->(b)) AS m";
        let result = |session: &PqliteSession| match run(session, query) {
            Ok(_) => Ok(rows(session, query)),
            Err(e) => Err(e),
        };
        let before = UPDATED.get();
        let ours = result(session);
        let updated = UPDATED.get() > before;
        let new = another(session, 1);
        FIND_NOTHING.set(true);
        let theirs = result(&new);
        FIND_NOTHING.set(false);
        // not `assert_eq`, whose message would be the graph
        assert!(
            ours == theirs,
            "{after}: {:?} {:?}",
            ours.err(),
            theirs.err()
        );
        assert!(kept(session) == kept(&new), "{after}");
        if ours.is_ok() {
            // Ours has the indexes of the graph before, and theirs none at its first query
            for value in ["3", "'n'", "'v3'"] {
                let query = format!(
                    "SELECT VALUE r.i FROM GRAPH_TABLE (g MATCH (a WHERE a.n = {value}) \
                     COLUMNS (ELEMENT_ID(a) AS i)) AS r"
                );
                let ours = rows(session, &query);
                assert_eq!(ours, rows(&new, &query), "{after}: {value}");
            }
        }
        updated
    }

    /// Vertices of two tables, one with keys of two columns, and edges within and between them.
    /// `v` is in the graph twice.
    const CREATE_MIXED: &str =
        "CREATE PROPERTY GRAPH g VERTEX TABLES (v KEY (id), w KEY (id, k) LABEL w LABEL x \
         PROPERTIES (n), v AS u KEY (id) NO PROPERTIES) EDGE TABLES (e KEY (id) SOURCE KEY (s) \
         REFERENCES v (id) DESTINATION KEY (d) REFERENCES v (id), f KEY (id) SOURCE KEY (s) \
         REFERENCES u (id) DESTINATION KEY (k, d) REFERENCES w (k, id) NO PROPERTIES)";

    fn open_mixed() -> (tempfile::TempDir, PqliteSession) {
        let (dir, session) = open();
        let tables = ["v", "w", "e", "f"].map(|table| format!("CREATE TABLE {table}"));
        run_each(&session, &tables.each_ref().map(String::as_str));
        let numbers = |row: &str| {
            let rows: Vec<String> = (0..9).map(|i| row.replace('#', &i.to_string())).collect();
            rows.join(", ")
        };
        for (table, row) in [
            ("v", "{'id': #, 'n': 'v#'}"),
            ("w", "{'id': #, 'k': 'k', 'n': #}"),
            ("e", "{'id': #, 's': #, 'd': 0, 'n': 1.5}"),
            ("f", "{'id': #, 's': 1, 'd': #, 'k': 'k'}"),
        ] {
            run(
                &session,
                &format!("INSERT INTO {table} << {} >>", numbers(row)),
            )
            .unwrap();
        }
        run(&session, CREATE_MIXED).unwrap();
        assert!(!agrees_with_a_rebuild(&session, "the first build"));
        (dir, session)
    }

    #[test]
    fn inserts_update_the_graph() {
        let (_dir, session) = open_mixed();
        for statement in [
            "INSERT INTO v << {'id': 10, 'n': 'new'} >>",
            "INSERT INTO e << {'id': 10, 's': 10, 'd': 3} >>",
            "INSERT INTO w << {'id': 10, 'k': 'k'}, {'id': 10, 'k': 'l'} >>",
            // the largest row yet, and an edge between two new vertices
            "INSERT INTO f << {'id': 10, 's': 10, 'd': 10, 'k': 'l', \
             'long': 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'} >>",
        ] {
            run(&session, statement).unwrap();
            assert!(agrees_with_a_rebuild(&session, statement), "{statement}");
            assert!(!agrees_with_a_rebuild(&session, "nothing"), "{statement}");
        }
        // Writes to several tables, and two to one of them, are one change
        run_each(
            &session,
            &[
                "INSERT INTO v << {'id': 11} >>",
                "INSERT INTO e << {'id': 11, 's': 12, 'd': 11} >>",
                "INSERT INTO v << {'id': 12} >>",
            ],
        );
        assert!(agrees_with_a_rebuild(&session, "three inserts"));
    }

    #[test]
    fn updates_and_deletes_update_the_graph() {
        let long = format!("UPDATE v SET n = '{}' WHERE id = 1", "long".repeat(500));
        for statements in [
            // properties only, of vertices and of edges
            &["UPDATE v SET n = 'new' WHERE id = 1"][..],
            &["UPDATE v SET n = 'new', other = [1, 2]"],
            &["UPDATE e SET n = id, more = 'more'"],
            // the largest row grows, and shrinks again
            &[&long, "UPDATE v SET n = 1 WHERE id = 1"],
            // one row is changed twice, and one changed and then deleted
            &[
                "UPDATE v SET n = 2 WHERE id = 1",
                "UPDATE v SET n = 3 WHERE id < 3",
            ],
            &[
                "UPDATE e SET n = 2 WHERE id < 3",
                "DELETE FROM e WHERE id = 1",
            ],
            // edge ends
            &["UPDATE e SET d = 5 WHERE id = 2"],
            &["UPDATE e SET s = d, d = s"],
            &["UPDATE f SET s = 7, d = 7 WHERE id > 2 AND id < 5"],
            // edge keys
            &["UPDATE e SET id = id + 100"],
            &["UPDATE e SET id = 8 - id"],
            &["UPDATE f SET id = 'text' WHERE id = 3"],
            // vertex keys: of a vertex with no edge, and of two that change places
            &[
                "DELETE FROM f WHERE d = 3",
                "UPDATE w SET id = 30 WHERE id = 3",
            ],
            &["UPDATE v SET id = 8 - id"],
            &[
                "UPDATE v SET id = 30 WHERE id = 3",
                "UPDATE e SET s = 30 WHERE s = 3",
            ],
            // rows go from the start, the middle and the end
            &["DELETE FROM e WHERE id = 0"],
            &["DELETE FROM e WHERE id = 4 OR id = 6 OR id = 8"],
            &["DELETE FROM e"],
            &[
                "DELETE FROM e WHERE s = 4 OR d = 4",
                "DELETE FROM v WHERE id = 4",
            ],
            &["DELETE FROM f WHERE d >= 7", "DELETE FROM w WHERE id >= 7"],
            &["DELETE FROM e", "DELETE FROM f", "DELETE FROM v"],
            // a new row has the key of one that is gone, with edges that name it
            &[
                "DELETE FROM v WHERE id = 3",
                "INSERT INTO v << {'n': 'new', 'id': 3} >>",
            ],
            &[
                "DELETE FROM v WHERE id = 8",
                "INSERT INTO v << {'n': 'new', 'id': 8} >>",
            ],
            // many more rows than there were
            &["INSERT INTO v SELECT VALUE {'id': r.id * 10 + 50 + s.id} FROM v AS r, w AS s"],
            // rows come and go before the graph is read again
            &[
                "INSERT INTO v << {'id': 100} >>",
                "DELETE FROM v WHERE id = 100",
            ],
            &[
                "INSERT INTO v << {'id': 100}, {'id': 101} >>",
                "UPDATE v SET n = 'new' WHERE id > 6",
                "DELETE FROM v WHERE id = 100",
                "INSERT INTO e << {'id': 100, 's': 101, 'd': 1} >>",
                "UPDATE e SET d = 101 WHERE id > 7",
            ],
            &[
                "DELETE FROM e WHERE id > 5",
                "INSERT INTO e << {'id': 80, 's': 1, 'd': 1} >>",
                "UPDATE e SET n = 'new' WHERE id > 4",
                "DELETE FROM e WHERE id = 80",
                "INSERT INTO e << {'id': 81, 's': 1, 'd': 1}, {'id': 82, 's': 1, 'd': 2} >>",
            ],
        ] {
            let (_dir, session) = open_mixed();
            run_each(&session, statements);
            let after = statements.join("; ");
            assert!(agrees_with_a_rebuild(&session, &after), "{after}");
            assert!(kept(&session).is_some(), "{after}");
            // What an update leaves behind is good for the next one
            run_each(
                &session,
                &[
                    "INSERT INTO v << {'id': 200} >>",
                    "INSERT INTO w << {'id': 200, 'k': 'k'} >>",
                    "INSERT INTO e << {'id': 200, 's': 200, 'd': 200} >>",
                    "INSERT INTO f << {'id': 200, 's': 200, 'd': 200, 'k': 'k'} >>",
                    "UPDATE v SET n = 'last' WHERE id < 50",
                    "DELETE FROM e WHERE id = 7",
                ],
            );
            assert!(agrees_with_a_rebuild(&session, &after), "{after}, again");
        }
        let (_dir, session) = open_mixed();
        let all = ["e", "f", "v", "w"].map(|table| format!("DELETE FROM {table}"));
        run_each(&session, &all.each_ref().map(String::as_str));
        assert!(agrees_with_a_rebuild(&session, "no rows are left"));
    }

    /// A statement that fails or that a Ctrl-C stops changes nothing, and the next one is followed.
    #[test]
    fn a_failed_change_is_not_followed() {
        let (_dir, session) = open_mixed();
        let version = || {
            let rtxn = db(&session).read_txn().unwrap();
            db(&session).table_version(&rtxn, "v").unwrap()
        };
        let stops = |i: usize, _: &[u8], _: &mut Vec<u8>| match i {
            0 => Ok(RowChange::Delete),
            _ => Err(StorageError::CannotChange("stopped".to_string())),
        };
        let stopped = db(&session).change_rows("v", &version(), vec![0, 1], 0, stops);
        assert!(stopped.is_err());
        assert_eq!(db(&session).log_bytes(), 0);
        assert!(!agrees_with_a_rebuild(&session, "a write that rolled back"));
        assert_eq!(lookups(&session).1, 1);
        run(&session, "UPDATE v SET n = 5 WHERE id = 5").unwrap();
        assert!(agrees_with_a_rebuild(&session, "a write after it"));
    }

    /// The changes count against the cache's cap, and they go when no graph needs them.
    #[test]
    fn changes_are_kept_for_the_kept_graphs() {
        let (_dir, session) = open_mixed();
        let cache = session.graphs.graph_cache();
        let of_graph = cache.bytes();
        run(&session, "UPDATE v SET n = 5 WHERE id > 5").unwrap();
        let changes = db(&session).log_bytes();
        assert!(changes > 0);
        assert_eq!(cache.bytes(), of_graph + changes);
        assert!(agrees_with_a_rebuild(&session, "an update"));
        assert_eq!(db(&session).log_bytes(), 0);
        // No graph reads the table, and then there is no graph
        run_each(
            &session,
            &["CREATE TABLE z", "INSERT INTO z << 1 >>", "DELETE FROM z"],
        );
        assert_eq!(db(&session).log_bytes(), 0);
        run_each(
            &session,
            &[
                "DROP PROPERTY GRAPH g RESTRICT",
                "UPDATE v SET n = 6 WHERE id > 5",
            ],
        );
        assert_eq!((db(&session).log_bytes(), cache.bytes()), (0, 0));

        // A cache with room for the graph and not for the changes keeps the graph
        run(&session, CREATE_MIXED).unwrap();
        let small = PqliteSession::open(db(&session).path(), DebugFlags::default()).unwrap();
        let settings = GraphSettings::default().with_graph_cache_bytes(of_graph + 10);
        let small = small.with_graph_settings(settings);
        assert!(run(&small, MATCH_G).is_ok());
        run(&small, "UPDATE v SET n = 7 WHERE id > 5").unwrap();
        assert_eq!(db(&small).log_bytes(), 0);
        assert_eq!(small.graphs.graph_cache().len(), 1);
        assert!(!agrees_with_a_rebuild(&small, "a change without a record"));
    }

    /// These build the graph from all rows, or give the error that doing so gives.
    #[test]
    fn other_changes_build_the_graph_again() {
        let add = "INSERT INTO v << {'id': 100} >>";
        for (statements, works) in [
            (&["INSERT INTO v << {'id': 3} >>"][..], false),
            (&["INSERT INTO e << {'id': 3, 's': 1, 'd': 1} >>"], false),
            (&["INSERT INTO e << {'id': 10, 's': 10, 'd': 1} >>"], false),
            (
                &["INSERT INTO f << {'id': 10, 's': 1, 'd': 1, 'k': 'j'} >>"],
                false,
            ),
            (&["INSERT INTO v << {'id': NULL} >>"], false),
            (&["INSERT INTO v << {'n': 1} >>"], false),
            (&["INSERT INTO v << 1 >>"], false),
            (&["INSERT INTO v << {'id': 200}, {'id': 200} >>"], false),
            // vertices that edges still name, by a DELETE and by an UPDATE of the key
            (&["DELETE FROM v WHERE id = 3"], false),
            (&["DELETE FROM w WHERE id = 8"], false),
            (&["UPDATE v SET id = 30 WHERE id = 3"], false),
            (&["UPDATE w SET k = 'z' WHERE id = 3"], false),
            (&["UPDATE v SET id = 4 WHERE id = 3"], false),
            (&["UPDATE e SET id = 4 WHERE id = 3"], false),
            (&["UPDATE e SET d = 30 WHERE id = 3"], false),
            (&["UPDATE e SET d = NULL WHERE id = 3"], false),
            (&["UPDATE v SET id = NULL WHERE id = 3"], false),
            // a key of another type
            (&["INSERT INTO v << {'id': 1.5} >>"], true),
            (&["UPDATE e SET id = 1.5 WHERE id = 3"], true),
            // more rows change than the log has
            (
                &[
                    "INSERT INTO w SELECT VALUE {'id': r.id + 10 * s.id + 10, 'k': 'k'} \
                     FROM v AS r, v AS s",
                    "UPDATE w SET n = 1",
                    "UPDATE w SET n = 2",
                ],
                true,
            ),
            // more than half of the rows
            (
                &[
                    "UPDATE v SET n = 1",
                    "UPDATE w SET n = 1",
                    "UPDATE e SET n = 1",
                    "UPDATE f SET n = 1",
                ],
                true,
            ),
            (&["DROP PROPERTY GRAPH g RESTRICT", CREATE_MIXED, add], true),
        ] {
            let (_dir, session) = open_mixed();
            run_each(&session, statements);
            let after = statements.join("; ");
            assert!(!agrees_with_a_rebuild(&session, &after), "{after}");
            assert_eq!(kept(&session).is_some(), works, "{after}");
        }
    }

    /// The graph stays while its tables make none, with the error, which comes from the changed
    /// rows. The next change that makes the tables good again updates it.
    #[test]
    fn a_failed_query_keeps_the_graph() {
        for (bad, good) in [
            (
                "INSERT INTO v << {'id': 3} >>",
                "DELETE FROM v WHERE n IS MISSING",
            ),
            // the changed row comes first, and an unchanged one has the same key
            (
                "UPDATE v SET id = 4 WHERE id = 3",
                "UPDATE v SET id = 3 WHERE n = 'v3'",
            ),
            (
                "UPDATE v SET id = 3 WHERE id = 4",
                "UPDATE v SET id = 4 WHERE n = 'v4'",
            ),
            (
                "INSERT INTO v << {'id': 200}, {'id': 200} >>",
                "DELETE FROM v WHERE id = 200",
            ),
            (
                "INSERT INTO v << {'id': NULL} >>",
                "DELETE FROM v WHERE id IS NULL",
            ),
            (
                "INSERT INTO v << {'n': 1} >>",
                "DELETE FROM v WHERE id IS MISSING",
            ),
            (
                "UPDATE w SET k = NULL WHERE id = 3",
                "UPDATE w SET k = 'k' WHERE id = 3",
            ),
            (
                "INSERT INTO e << {'id': 3, 's': 1, 'd': 1} >>",
                "DELETE FROM e WHERE n IS MISSING",
            ),
            (
                "UPDATE e SET id = 4 WHERE id = 3",
                "UPDATE e SET id = 3 WHERE s = 3",
            ),
            (
                "INSERT INTO e << {'id': NULL, 's': 1, 'd': 1} >>",
                "DELETE FROM e WHERE id IS NULL",
            ),
            (
                "INSERT INTO e << {'id': 10, 's': 10, 'd': 1} >>",
                "DELETE FROM e WHERE s = 10",
            ),
            (
                "INSERT INTO e << {'id': 10, 's': 1} >>",
                "DELETE FROM e WHERE id = 10",
            ),
            (
                "UPDATE e SET d = [0] WHERE id = 3",
                "UPDATE e SET d = 1 WHERE id = 3",
            ),
            (
                "UPDATE e SET d = 30 WHERE id > 3 AND id < 7",
                "UPDATE e SET d = 1 WHERE d = 30",
            ),
            (
                "INSERT INTO f << {'id': 10, 's': 1, 'd': 1, 'k': 'j'} >>",
                "DELETE FROM f WHERE id = 10",
            ),
            (
                "INSERT INTO f << {'id': 10, 's': 1, 'd': NULL, 'k': 'j'} >>",
                "DELETE FROM f WHERE id = 10",
            ),
            // unchanged edges without a vertex, one of them and all
            (
                "DELETE FROM v WHERE id = 3",
                "INSERT INTO v << {'id': 3} >>",
            ),
            (
                "DELETE FROM v WHERE id = 0",
                "INSERT INTO v << {'id': 0} >>",
            ),
            (
                "UPDATE v SET id = 30 WHERE id = 3",
                "UPDATE v SET id = 3 WHERE id = 30",
            ),
            (
                "UPDATE w SET k = 'z' WHERE id = 3",
                "UPDATE w SET k = 'k' WHERE id = 3",
            ),
        ] {
            let (_dir, session) = open_mixed();
            run(&session, bad).unwrap();
            let found = FOUND.get();
            assert!(!agrees_with_a_rebuild(&session, bad), "{bad}");
            assert_eq!(FOUND.get(), found + 1, "{bad}");
            // Asking again finds nothing out again
            let error = run(&session, MATCH_G).unwrap_err();
            assert_eq!(FOUND.get(), found + 1, "{bad}");
            // A statement can end its budget before the bad row
            let limited = |budget| run(&with_budget(&another(&session, 1), budget), MATCH_G);
            for budget in (20..1000).step_by(35) {
                FIND_NOTHING.set(true);
                let by_engine = limited(budget);
                FIND_NOTHING.set(false);
                assert_eq!(limited(budget), by_engine, "{budget} {bad}");
                let mut small = with_budget(&session, budget);
                small.graphs.cache = Arc::clone(&session.graphs.cache);
                assert_eq!(run(&small, MATCH_G), by_engine, "{budget} {bad}");
            }
            assert_eq!(run(&session, MATCH_G), Err(error), "{bad}");
            // A second bad change, and then none
            run(&session, "INSERT INTO w << {'n': 'bad'} >>").unwrap();
            assert!(!agrees_with_a_rebuild(&session, bad), "{bad}");
            run_each(&session, &[good, "DELETE FROM w WHERE n = 'bad'"]);
            assert!(agrees_with_a_rebuild(&session, good), "{good}");
        }
    }

    /// Another open database of the file writes, as another process does.
    #[test]
    fn a_write_of_another_connection_builds_the_graph_again() {
        let (dir, session) = open_mixed();
        let add = |session: &PqliteSession, id: u32| {
            run(session, &format!("INSERT INTO v << {{'id': {id}}} >>")).unwrap();
        };
        let path = db(&session).path().to_path_buf();
        let other = PqliteSession::open(&path, DebugFlags::default()).unwrap();
        add(&other, 20);
        assert!(!agrees_with_a_rebuild(&session, "their write"));
        add(&session, 21);
        assert!(agrees_with_a_rebuild(&session, "our write"));
        add(&session, 22);
        add(&other, 23);
        add(&session, 24);
        assert!(!agrees_with_a_rebuild(&session, "theirs between ours"));
        drop(dir);
    }

    #[test]
    fn only_a_committed_insert_updates_the_graph() {
        let (_dir, session) = open_mixed();
        let row = row_of(vec![("id", 30)]);
        let mut writer = db(&session).open_table_for_append("v").unwrap();
        writer.push_row(&row).unwrap();
        drop(writer);
        assert!(!agrees_with_a_rebuild(&session, "a write that rolled back"));
        assert_eq!(lookups(&session).1, 1);
        run(&session, "INSERT INTO v << {'id': 31} >>").unwrap();
        assert!(agrees_with_a_rebuild(&session, "a write after it"));
    }

    /// Two graphs that read one table, each kept at its own version of it.
    #[test]
    fn graphs_at_two_versions_are_both_updated() {
        let (_dir, session) = open_mixed();
        run(
            &session,
            "CREATE PROPERTY GRAPH h VERTEX TABLES (v KEY (id))",
        )
        .unwrap();
        let of_h = "SELECT VALUE COUNT(*) FROM (h MATCH (a)) AS m";
        assert_eq!(rows(&session, of_h), "<< 9 >>");
        let add = |id: u32| {
            run(&session, &format!("INSERT INTO v << {{'id': {id}}} >>")).unwrap();
        };
        add(40);
        assert!(agrees_with_a_rebuild(&session, "40"));
        add(41);
        let before = UPDATED.get();
        assert_eq!(rows(&session, of_h), "<< 11 >>");
        assert_eq!(UPDATED.get(), before + 1);
        assert!(agrees_with_a_rebuild(&session, "41"));
        // `g` follows four writes and `h` none, and then `h` follows all of them
        for statement in [
            "UPDATE v SET n = 'new' WHERE id = 2",
            "DELETE FROM v WHERE id >= 40",
            "INSERT INTO v << {'id': 42} >>",
            "UPDATE v SET n = 'newer' WHERE id = 42",
        ] {
            run(&session, statement).unwrap();
            assert!(agrees_with_a_rebuild(&session, statement), "{statement}");
        }
        let before = UPDATED.get();
        assert_eq!(rows(&session, of_h), "<< 10 >>");
        assert_eq!(UPDATED.get(), before + 1);
        // Both have what they need, so nothing is left to keep
        assert_eq!(db(&session).log_bytes(), 0);
    }

    /// An update of half of the rows of the graph's tables is followed, and of one more is not.
    #[test]
    fn more_changes_than_half_of_the_rows_build_the_graph_again() {
        for (over, updated) in [(0, true), (1, false)] {
            let (_dir, session) = open();
            run_each(
                &session,
                &[
                    "CREATE TABLE t AS (SELECT VALUE {'id': i} FROM << 1, 2, 3, 4, 5, 6, 7, 8 >> AS i)",
                    CREATE_G,
                    MATCH_G,
                ],
            );
            let change = format!("UPDATE t SET n = 1 WHERE id <= {}", 4 + over);
            run(&session, &change).unwrap();
            let before = UPDATED.get();
            assert_eq!(run(&session, MATCH_G), Ok(1));
            assert_eq!(UPDATED.get() > before, updated, "{change}");
        }
    }

    /// The noted changes only get the memory that the graphs leave, also while a statement runs.
    #[test]
    fn noted_changes_drop_no_graph() {
        let of_h = "SELECT VALUE COUNT(*) FROM (h MATCH (a)) AS m";
        let add = "INSERT INTO v << {'id': 70} >>";
        let (dir, session) = open_mixed();
        let create = [
            "CREATE TABLE z AS (SELECT VALUE {'id': i} FROM << 1, 2 >> AS i)",
            "CREATE PROPERTY GRAPH h VERTEX TABLES (z KEY (id))",
        ];
        run_each(&session, &create);
        run_each(
            &session,
            &[of_h, "UPDATE v SET n = 1 WHERE id = 1", MATCH_G],
        );
        // A copy of the file, to learn what both graphs take after the insert
        let copy = dir.path().join("copy.pqlite");
        fs::copy(db(&session).path(), &copy).unwrap();
        let after = |path: &Path, cap: usize| {
            let session = PqliteSession::open(path, DebugFlags::default()).unwrap();
            let settings = GraphSettings::default().with_graph_cache_bytes(cap);
            let session = session.with_graph_settings(settings);
            run_each(&session, &[of_h, MATCH_G, add]);
            let noted = db(&session).log_bytes();
            run(&session, MATCH_G).unwrap();
            let cache = session.graphs.graph_cache();
            (noted, cache.len(), cache.bytes())
        };
        let (noted, graphs, bytes) = after(&copy, usize::MAX);
        assert!(noted > 0 && graphs == 2);
        let path = db(&session).path().to_path_buf();
        drop(session);
        assert_eq!(after(&path, bytes), (noted, 2, bytes));
    }

    /// A reader keeps the graph that it has.
    #[test]
    fn a_held_graph_does_not_change() {
        let (_dir, session) = open_mixed();
        let held = || match session.property_graph("g", 0, None).unwrap() {
            GraphNow::Ready(held) => held.graph,
            _ => panic!("no graph at hand"),
        };
        let old = held();
        let before = shown(&old, 0, 0);
        run(&session, "INSERT INTO v << {'id': 50} >>").unwrap();
        // The page gets the new graph though its tables have more rows than it builds one for
        let new = held();
        assert!(shown(&old, 0, 0) == before);
        assert_eq!(new.topology().node_count(), old.topology().node_count() + 2);
        assert!(!agrees_with_a_rebuild(&session, "the page updated it"));
        // Only a property changes, so both graphs have one topology
        run(&session, "UPDATE v SET n = 'new' WHERE id = 50").unwrap();
        let before = shown(&new, 0, 0);
        let newer = held();
        assert!(shown(&new, 0, 0) == before);
        assert!(shown(&newer, 0, 0) != before);
        assert!(Arc::ptr_eq(newer.topology(), new.topology()));
        let changed = || {
            let now = session.property_graph("g", 0, None).unwrap();
            assert!(matches!(now, GraphNow::Changed));
        };
        // Only a build from all rows has the error for a row that does not fit
        let kept = run(&session, MATCH_G);
        run(&session, "INSERT INTO v << {'id': 1.5} >>").unwrap();
        changed();
        run(&session, "DELETE FROM v WHERE id = 1.5").unwrap();
        assert_eq!(run(&session, MATCH_G), kept);
        // A write that no one noted
        let other = another(&session, 1);
        run(&other, "DELETE FROM v WHERE id = 50").unwrap();
        changed();
    }

    /// The index that a query by name built is there after a change, with the changed names.
    #[test]
    fn an_updated_graph_keeps_its_index() {
        let (_dir, session) = open();
        run_each(
            &session,
            &[
                "CREATE TABLE v",
                "INSERT INTO v << {'id': 1, 'n': 'a'}, {'id': 2, 'n': 'b'}, {'id': 3} >>",
                "CREATE PROPERTY GRAPH g VERTEX TABLES (v KEY (id))",
            ],
        );
        let ids = |name: &str| {
            let query = format!("SELECT VALUE a.id FROM (g MATCH (a WHERE a.n = '{name}')) AS m");
            let text = rows(&session, &query);
            let ids: Vec<_> = text.split(|c: char| !c.is_ascii_digit()).collect();
            ids.concat()
        };
        assert_eq!(ids("b"), "2");
        assert_eq!(ids("b"), "2");
        let index_bytes = || {
            let mut bytes = 0;
            let cache = session.graphs.graph_cache();
            cache.has_built(db(&session).id(), "g", |built| {
                bytes = built.graph.index_bytes();
                true
            });
            bytes
        };
        assert!(index_bytes() > 0);
        for (statement, b, c) in [
            (
                "INSERT INTO v << {'id': 4, 'n': 'b'}, {'id': 5, 'n': 'c'} >>",
                "24",
                "5",
            ),
            ("DELETE FROM v WHERE id = 1", "24", "5"),
            ("UPDATE v SET n = 'c' WHERE id = 2", "4", "25"),
        ] {
            let before = UPDATED.get();
            run_each(&session, &[statement, MATCH_G]);
            assert_eq!(UPDATED.get(), before + 1, "{statement}");
            assert!(index_bytes() > 0, "{statement}");
            assert_eq!(ids("b"), b, "{statement}");
            assert_eq!(ids("c"), c, "{statement}");
        }
    }

    /// A graph that fits the cache only without the ids for the next update is kept without them.
    #[test]
    fn an_updated_graph_is_kept_without_its_ids_if_they_do_not_fit() {
        let (_dir, session) = open_mixed();
        let bytes_of = |session: &PqliteSession| {
            let mut bytes = None;
            let cache = session.graphs.graph_cache();
            cache.has_built(db(session).id(), "g", |built| {
                bytes = Some(built.bytes);
                true
            });
            bytes
        };
        let kept_in = |cap| {
            let small = another(&session, 1)
                .with_graph_settings(GraphSettings::default().with_graph_cache_bytes(cap));
            run(&small, MATCH_G).unwrap();
            run(&small, "INSERT INTO v << {'id': 70} >>").unwrap();
            let before = UPDATED.get();
            run(&small, MATCH_G).unwrap();
            assert_eq!(UPDATED.get(), before + 1);
            let bytes = bytes_of(&small);
            run(&small, "DELETE FROM v WHERE id = 70").unwrap();
            bytes
        };
        let with_ids = kept_in(1 << 30).unwrap();
        let without = kept_in(with_ids - 1).unwrap();
        assert!(without < with_ids);
        assert_eq!(kept_in(without), Some(without));
        assert_eq!(kept_in(without - 1), None);
    }

    /// A budget that a rebuild fails at fails an updated graph too, with the same error.
    #[test]
    fn an_updated_graph_needs_the_budget_of_a_rebuild() {
        let (_dir, session) = open_mixed();
        let all = with_budget(&session, 1_000_000);
        let mut least = 0;
        run(&all, MATCH_G).unwrap();
        all.graphs
            .graph_cache()
            .has_built(db(&all).id(), "g", |built| {
                let cost = &built.cost;
                least = cost.copies.iter().sum::<usize>() + cost.needed.max(cost.units);
                true
            });
        for statement in [
            "INSERT INTO v << {'id': 60, 'n': 'twenty bytes of text'} >>",
            "UPDATE v SET n = 'more than sixty-four bytes of text, so the row takes more units' \
             WHERE id = 4",
            "UPDATE e SET n = 1 WHERE id = 4",
            "DELETE FROM e WHERE id < 4",
        ] {
            let before = UPDATED.get();
            for budget in least - 5..least + 40 {
                let (_dir, session) = open_mixed();
                let small = with_budget(&session, budget);
                let first = run(&small, MATCH_G);
                assert_eq!(first.is_ok(), budget >= least, "{budget}");
                run(&small, statement).unwrap();
                let after = run(&small, MATCH_G);
                let new = run(&with_budget(&session, budget), MATCH_G);
                assert_eq!(after, new, "{budget} {statement}");
            }
            assert!(UPDATED.get() > before, "{statement}");
        }
    }

    /// Random batches of statements: rows added to every table, some of them wrong and then taken
    /// out again, and rows changed and deleted.
    #[test]
    fn random_batches_agree_with_a_rebuild() {
        random_batches(CREATE_MIXED);
    }

    /// As [`CREATE_MIXED`], with rows that queries make. Updates give the rows of `w` and `e` an
    /// element and take it from them.
    const CREATE_COMPUTED: &str =
        "CREATE PROPERTY GRAPH g VERTEX TABLES ((SELECT t.id AS id, t.n AS n, t.n + 1 AS m, t.bad \
         AS bad, CAST(t.n AS INTEGER) AS i FROM v AS t) AS v KEY (id), (SELECT * FROM w AS t \
         WHERE CASE WHEN t.n = 'n' THEN FALSE ELSE TRUE END) AS w KEY (id, k) LABEL w PROPERTIES (n, UPPER(k) AS up), (SELECT s.i FROM (SELECT VALUE \
         {'i': t.id} FROM v AS t) AS s WHERE s.i >= 0) AS u KEY (i) NO PROPERTIES) EDGE TABLES \
         ((SELECT * FROM e AS t WHERE t.n IS MISSING OR t.n <> 'n') AS e KEY (id) SOURCE KEY (s) \
         REFERENCES v (id) DESTINATION KEY (d) REFERENCES v (id), f KEY (id) SOURCE KEY (s) \
         REFERENCES u (i) DESTINATION KEY (k, d) REFERENCES w (k, id) PROPERTIES (s + d AS sum))";

    #[test]
    fn random_batches_agree_with_a_rebuild_of_computed_tables() {
        random_batches(CREATE_COMPUTED);
    }

    /// A division by zero ends a query. A filter keeps it from a row that is not in the graph.
    #[test]
    fn an_expression_that_fails_on_a_changed_row() {
        let (_dir, session) = open_mixed();
        let create = "CREATE PROPERTY GRAPH g VERTEX TABLES ((SELECT t.id, 10 / t.n AS inv FROM v AS \
                      t WHERE t.id < 100) AS v KEY (id)) EDGE TABLES (e KEY (id) SOURCE KEY (s) \
                      REFERENCES v (id) DESTINATION KEY (d) REFERENCES v (id) PROPERTIES (12 / d AS q))";
        let start = [
            "DROP PROPERTY GRAPH g RESTRICT",
            "UPDATE v SET n = 5",
            "UPDATE e SET d = 1",
        ];
        run_each(&session, &start);
        run_each(&session, &[create]);
        assert!(!agrees_with_a_rebuild(&session, create));
        for (statement, works) in [
            ("UPDATE v SET n = 2 WHERE id = 3", true),
            ("INSERT INTO v << {'id': 200, 'n': 0} >>", true),
            ("UPDATE v SET n = 0 WHERE id = 3", false),
            ("UPDATE v SET n = 4 WHERE id = 3", true),
            ("UPDATE v SET id = 9 WHERE id = 200", false),
            ("DELETE FROM v WHERE id = 9", true),
            ("UPDATE v SET n = 0, id = 300 WHERE id = 8", false),
            ("DELETE FROM e WHERE s = 8", true),
            ("UPDATE e SET d = 0 WHERE id = 1", false),
            ("UPDATE e SET d = 2 WHERE id = 1", true),
        ] {
            run_each(&session, &[statement]);
            agrees_with_a_rebuild(&session, statement);
            assert_eq!(run(&session, MATCH_G).is_ok(), works, "{statement}");
        }
    }

    fn random_batches(create: &str) {
        let (_dir, session) = open_mixed();
        run_each(&session, &["DROP PROPERTY GRAPH g RESTRICT", create]);
        assert!(!agrees_with_a_rebuild(&session, create));
        let mut state = 7u64;
        let mut random = move |n: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % n
        };
        let mut next = 1000u64;
        let (mut updated, mut failed, mut recovered) = (0, 0, 0);
        for round in 0..400 {
            let mut batch = vec![];
            for _ in 0..1 + random(3) {
                next += 2;
                let (id, some) = (next, random(9));
                batch.push(match random(40) {
                    0..=6 => format!(
                        "INSERT INTO v << {{'id': {id}, 'n': {some}}}, {{'id': {}}} >>",
                        id + 1
                    ),
                    7..=10 => {
                        format!("INSERT INTO w << {{'id': {id}, 'k': 'k{some}', 'n': 'n'}} >>")
                    }
                    11..=15 => format!(
                        "INSERT INTO e << {{'id': {id}, 's': {some}, 'd': {}}} >>",
                        random(9)
                    ),
                    16..=19 => format!(
                        "INSERT INTO f << {{'id': '{id}', 's': {some}, 'd': {}, 'k': 'k'}} >>",
                        random(9)
                    ),
                    20 => format!("UPDATE v SET n = {id} WHERE id = {some}"),
                    21 => format!("DELETE FROM e WHERE id = {some} OR id > {}", id - 6),
                    22 => format!("INSERT INTO e << {{'id': {some}, 's': {some}, 'd': {id}}} >>"),
                    23 => format!("INSERT INTO v << {{'id': {some}, 'bad': true}} >>"),
                    24..=26 => format!("UPDATE v SET n = {id} WHERE id > {}", id - 9),
                    27 | 28 => format!("UPDATE v SET id = {id} WHERE id = {}", id - 5),
                    29 => format!("UPDATE e SET s = d, d = s WHERE id > {}", id - 30),
                    30 => format!("UPDATE e SET s = {some}, n = 'n' WHERE d = {}", random(9)),
                    31 | 32 => format!("UPDATE w SET n = [{id}, 'n'] WHERE id > {}", id - 20),
                    33 => format!("UPDATE f SET d = {some}, k = 'k' WHERE s = {}", random(9)),
                    34 => format!("DELETE FROM f WHERE s = {some} AND d = {}", random(9)),
                    35 => format!("DELETE FROM e WHERE id > {}", id - 40),
                    36 => format!("DELETE FROM w WHERE id > {}", id - 9),
                    37 => format!("UPDATE w SET n = 'n' WHERE id > {}", id - 40),
                    _ => format!("DELETE FROM v WHERE id > {}", id - 5),
                });
            }
            run_each(
                &session,
                &batch.iter().map(String::as_str).collect::<Vec<_>>(),
            );
            let after = format!("round {round}: {}", batch.join("; "));
            updated += usize::from(agrees_with_a_rebuild(&session, &after));
            if round % 8 == 0 {
                let (by_rows, by_engine) = both_ways(&session, usize::MAX);
                let parts = |shown: Shown| (shown.0, shown.1);
                let same = by_rows.map(parts) == by_engine.ok().map(parts);
                assert!(same, "{after}: not as the engine builds it");
            }
            if kept(&session).is_none() {
                failed += 1;
                run_each(
                    &session,
                    &[
                        "DELETE FROM v WHERE bad",
                        "DELETE FROM e WHERE d >= 1000 OR id < 9",
                    ],
                );
                recovered += usize::from(agrees_with_a_rebuild(&session, &after));
                assert!(kept(&session).is_some(), "{after}");
            }
        }
        assert!(updated > 200 && failed > 5, "{updated} {failed}");
        assert_eq!(recovered, failed);
    }
}
