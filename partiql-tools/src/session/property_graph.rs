//! Property graphs over tables (SQL/PGQ §9.5, §11.19): how `_property_graphs` stores a
//! definition, and how a statement builds the graphs it reads.
//!
//! A definition is stored as the text of its `CREATE PROPERTY GRAPH`. Every statement that names
//! the graph parses the text and checks it again, with the parser and the rules that a user's
//! text goes through, so a row that a file's author crafted, or a table that is gone, fails that
//! graph only.
//!
//! A graph is built from its tables for each statement that names it, before the statement runs.
//! The definitions and the rows are copied in one read transaction, so all the property graphs of
//! a statement see one state of the tables. The other tables of the statement are read as it
//! runs.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use partiql_ast::ast;
use partiql_catalog::catalog::{FunctionEntry, ReadOnlyCatalog, SharedCatalog, TypeEntry};
use partiql_common::catalog::{CatalogId, EntryId, ObjectId};
use partiql_common::pretty::ToPretty;
use partiql_common::quote::quoted_name;
use partiql_common::syntax::line_offset_tracker::LineOffsetTracker;
use partiql_graph::materialize::{MaterializeError, Materializer};
use partiql_logical::{ElementTableDef, LogicalStatement, PropertyGraphDef};
use partiql_value::BindingsName;
use partiql_vm::value::VmGraph;
use partiql_vm::{
    CompilationContext, CompiledPlan, EngineError, EvaluationMode, ExecutionCatalog,
    ExecutionContext, ExecutionResult, PartiQLVM, PlanCompiler,
};

use crate::catalog::{
    canonical_name, hash_to_entry_id, table_type, PropertyGraphs, RowBlock, SnapshotCatalog,
    OVER_BUDGET,
};
use crate::common;
use crate::lexer::{PartiqlLexer, Token};
use crate::row_codec::{
    serialize_name_row, take_array, take_byte, take_str, DeserializeError, GraphRead,
    MAX_CONTAINER_ELEMENTS, MAX_STRING_LEN, TAG_INTEGER, TAG_LIST, TAG_STRING, TAG_TUPLE,
};
use crate::session::value::{row_to_columns, TOO_LARGE};
use crate::storage::{is_system_table, HeedDB, StorageError, PROPERTY_GRAPHS_DB};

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
const ROW_BYTES_PER_UNIT: usize = 64;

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
#[derive(Debug, Default)]
struct Names {
    tables: HashSet<String>,
    graphs: HashSet<String>,
}

impl Names {
    fn read(db: &HeedDB, rtxn: &heed::RoTxn<'_>) -> std::result::Result<Names, StorageError> {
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
    db: &Arc<HeedDB>,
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
    let names = Names::read(db, &db.read_txn()?)?;
    let reads_back = plan_definition(&row.definition, &names.only(&tables)).map_err(graph)?;
    if reads_back != *def {
        return Err(graph(
            "its text does not read back as the same graph".into(),
        ));
    }
    // A plan the VM does not have is an error now, not in every statement that names the graph
    let empty = tables.iter().map(|t| (t.clone(), Arc::default()));
    let catalog = SnapshotCatalog::new(db, &Arc::new(GraphRead::new(0)), empty)?;
    for table in def.vertex_tables.iter().chain(&def.edge_tables) {
        compile(table, &catalog).map_err(|e| {
            let table = quoted_name(&table.alias);
            graph(format!("element table {table} cannot be read: {e}").into())
        })?;
    }

    let mut system_row = Vec::new();
    serialize_name_row(&[PROPERTY_GRAPHS_DB], &mut system_row)?;
    Ok(db.create_property_graph(&name, &encoded, &tables, &system_row)?)
}

/// Compiles the row query of an element table, to run in the context that comes with it. That
/// context has the tables of `catalog` and nothing else.
fn compile(
    table: &ElementTableDef,
    catalog: &SnapshotCatalog,
) -> std::result::Result<(CompiledPlan, ExecutionContext), EngineError> {
    let mut context = CompilationContext::new();
    let id = context.add_catalog(CATALOG_NAME, Arc::new(catalog.clone()));
    // As queries run. An expression that fails gives MISSING, so its property is absent.
    let compiled = PlanCompiler::new(&context, EvaluationMode::Permissive).compile(&table.rows)?;
    let mut catalog = catalog.clone();
    catalog.prepare(&compiled.scans_for_catalog(id));
    let mut execution = ExecutionContext::new();
    execution.add_catalog(id, Box::new(catalog));
    Ok((compiled, execution))
}

/// Builds the property graphs among `entries`, the catalog objects a statement reads. Every
/// other entry is a table, and is left to the statement's own scans.
///
/// Reading and building charge `graphs`, the statement's budget for stored graphs: one unit for
/// each started 64 bytes of table rows and for each read of a row, besides what [`Materializer`] charges.
pub(super) fn build(
    db: &Arc<HeedDB>,
    entries: &HashSet<EntryId>,
    graphs: &Arc<GraphRead>,
) -> Result<PropertyGraphs> {
    if entries.is_empty() {
        return Ok(PropertyGraphs::new());
    }
    let (rtxn, txn) = db.read_txn_at()?;
    let mut stored: Vec<(EntryId, String)> = db
        .list_property_graph_names(&rtxn)?
        .into_iter()
        .map(|name| (hash_to_entry_id(&name), name))
        .filter(|(id, _)| entries.contains(id))
        .collect();
    if stored.is_empty() {
        return Ok(PropertyGraphs::new());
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
    let mut defs = Vec::with_capacity(stored.len());
    for (id, name) in stored {
        let row = db
            .property_graph_row(&rtxn, &name)?
            .ok_or_else(|| StorageError::PropertyGraphMissing(name.clone()))?;
        let (def, text) = load(row, &name, &names)
            .map_err(|e| in_graph(&name, &format!("its stored definition is not valid: {e}")))?;
        for table in tables_of(&def)? {
            if blocks.contains_key(&table) {
                continue;
            }
            let mut bytes = 0;
            let block = RowBlock::copy_table(db, &rtxn, txn, &table, |row| {
                let before = usize::div_ceil(bytes, ROW_BYTES_PER_UNIT);
                bytes += row;
                let units = usize::div_ceil(bytes, ROW_BYTES_PER_UNIT) - before;
                match graphs.charge_hit(units) {
                    true => Ok(()),
                    false => Err(over_budget(&name, graphs)),
                }
            })?;
            blocks.insert(table, Arc::new(block));
        }
        let largest = tables_of(&def)?;
        let largest = largest.iter().filter_map(|t| blocks.get(t)?.largest_row());
        let room = graphs.left().saturating_mul(ROW_BYTES_PER_UNIT);
        if built_bytes(&text, largest.max().unwrap_or(0)) > room {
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
        defs.push((id, name, def));
    }
    drop(rtxn);

    let catalog = SnapshotCatalog::new(db, graphs, blocks)?;
    defs.into_iter()
        .map(|(id, name, def)| Ok((id, build_one(&name, &def, &catalog, graphs)?)))
        .collect()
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

fn build_one(
    name: &str,
    def: &PropertyGraphDef,
    catalog: &SnapshotCatalog,
    graphs: &GraphRead,
) -> Result<Arc<VmGraph>> {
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
                EngineError::ReaderError(why) => why,
                _ => "its query failed".to_string(),
            };
            cannot_read(&why)
        };
        let (compiled, context) = compile(table, catalog).map_err(unreadable)?;
        let mut vm = PartiQLVM::new(compiled, &context).map_err(unreadable)?;
        let shape = vm.shape().clone();
        let columns = Materializer::columns(table);
        let ExecutionResult::Query(mut rows) = vm.execute().map_err(unreadable)?;
        while let Some(row) = rows.next() {
            let room = graphs.left().saturating_mul(ROW_BYTES_PER_UNIT);
            let row = row_to_columns(&row.map_err(unreadable)?, &shape, columns, room);
            let row = row.map_err(|why| match why.0 == TOO_LARGE {
                true => over_budget(name, graphs),
                // The conversion's own text can quote the value
                false => cannot_read("one of its values has no PartiQL value"),
            })?;
            materializer.row(row).map_err(failed)?;
        }
        materializer.end_table().map_err(failed)?;
    }
    let graph = materializer.finish().map_err(failed)?;
    // This error names an element's position and a type, never its data
    VmGraph::try_from_simple(&graph).map_err(|e| in_graph(name, &e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{Commands, DebugFlags, GraphSettings, PqliteSession, RunOutcome};
    use crate::storage::PROPERTY_GRAPH_SCHEMA_VERSION;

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
}
