//! What the REPL's `.tables`, `.schema` and `.graphs` print.

use std::fmt::Write as _;
use std::io::Write;

use partiql_value::{DateTime, Value};
use rustc_hash::FxHashMap;

use crate::session::engine_error::engine_error;
use crate::session::property_graph;
use crate::session::suggest;
use crate::session::value::row_to_value;
use crate::session::{Commands, PqliteSession, RunOutcome};
use crate::snapshot::Snapshot;
use crate::storage::is_system_table;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The rows of a table that `.schema` reads. A table has no declared columns, so its rows are the
/// only place to find them.
const SCHEMA_ROWS: u64 = 1000;

/// `0 rows`, `1 row`, `2 rows`
pub(super) fn rows_text(n: u64) -> String {
    format!("{n} row{}", if n == 1 { "" } else { "s" })
}

/// The name of the type of `value`.
fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NULL",
        Value::Missing => "MISSING",
        Value::Boolean(_) => "BOOLEAN",
        Value::Integer(_) => "INTEGER",
        Value::Real(_) => "DOUBLE",
        Value::Decimal(_) => "DECIMAL",
        Value::String(_) => "STRING",
        Value::Blob(_) => "BLOB",
        Value::DateTime(t) => match **t {
            DateTime::Date(_) => "DATE",
            DateTime::Time(_) | DateTime::TimeWithTz(..) => "TIME",
            _ => "TIMESTAMP",
        },
        Value::Interval(_) => "INTERVAL",
        Value::List(_) => "LIST",
        Value::Bag(_) => "BAG",
        Value::Tuple(_) => "STRUCT",
        Value::Graph(_) => "GRAPH",
        Value::Json(_) => "JSON",
        Value::Variant(_) => "ION",
        _ => "a type that has no name here",
    }
}

/// A column: its name, the types of its values, and the rows it is in.
struct Column {
    name: String,
    types: Vec<&'static str>,
    rows: u64,
    /// The last row it is in. A row can have a name twice.
    last: u64,
}

/// The columns found so far, in the order found.
#[derive(Default)]
struct Columns {
    all: Vec<Column>,
    by_name: FxHashMap<String, usize>,
}

impl Columns {
    /// Adds a value of row `row`, which counts from 1.
    fn add(&mut self, row: u64, name: &str, value: &Value) {
        let i = self.by_name.get(name).copied().unwrap_or_else(|| {
            self.by_name.insert(name.to_string(), self.all.len());
            self.all.push(Column {
                name: name.to_string(),
                types: vec![],
                rows: 0,
                last: 0,
            });
            self.all.len() - 1
        });
        let column = &mut self.all[i];
        column.rows += u64::from(column.last != row);
        column.last = row;
        let found = type_name(value);
        if !column.types.contains(&found) {
            column.types.push(found);
        }
    }
}

impl PqliteSession {
    /// The user's tables in name order, each with its number of rows.
    fn tables(&self) -> Result<Vec<(String, u64)>> {
        let db = self.db.as_ref().ok_or("no database is open")?;
        let txn = db.read_txn()?;
        let names = db.list_table_names(&txn)?;
        let user = names.into_iter().filter(|name| !is_system_table(name));
        user.map(|name| {
            let rows = db.open_table(&txn, &name)?.len(&txn)?;
            Ok((name, rows))
        })
        .collect()
    }

    /// Writes the user's tables, each with its number of rows.
    pub fn show_tables(&self, out: &mut dyn Write) -> Result<()> {
        let tables = self.tables()?;
        if tables.is_empty() {
            writeln!(
                out,
                "No tables. Make one from a file: CREATE TABLE t AS (SELECT * FROM read('t.csv'));"
            )?;
        }
        let names: Vec<String> = tables
            .iter()
            .map(|(name, _)| suggest::as_written(name))
            .collect();
        let width = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
        for (name, (_, n)) in names.iter().zip(&tables) {
            writeln!(out, "{name:width$}  {}", rows_text(*n))?;
        }
        Ok(())
    }

    /// Writes the columns of the table `name`, or of every table. An unquoted name is in lowercase,
    /// as in a query.
    pub fn show_schema(&self, name: Option<&str>, out: &mut dyn Write) -> Result<()> {
        let mut tables = self.tables()?;
        if let Some(name) = name {
            let quoted = name.strip_prefix('"').and_then(|n| n.strip_suffix('"'));
            let key = quoted.map_or_else(|| name.to_lowercase(), |n| n.replace("\"\"", "\""));
            tables.retain(|(table, _)| *table == key);
            if tables.is_empty() {
                let snapshot = self.db.as_ref().and_then(|db| Snapshot::new(db).ok());
                let hint = suggest::table_or_graph(snapshot.as_deref(), &key);
                return Err(format!("there is no table {name}{hint}").into());
            }
        } else if tables.is_empty() {
            return self.show_tables(out);
        }
        for (table, n) in tables {
            write!(out, "{} ({})", suggest::as_written(&table), rows_text(n))?;
            match n > SCHEMA_ROWS {
                true => writeln!(out, ", columns from a sample, its first {SCHEMA_ROWS} rows")?,
                false => writeln!(out)?,
            }
            out.write_all(self.columns(&table, n.min(SCHEMA_ROWS))?.as_bytes())?;
        }
        Ok(())
    }

    /// The columns in the first `n` rows of `table`, one per line.
    fn columns(&self, table: &str, n: u64) -> Result<String> {
        // Not `quoted_name`, which is for messages: it escapes and cuts a name
        let table = table.replace('"', "\"\"");
        let query = format!("SELECT VALUE t FROM \"{table}\" AS t LIMIT {n}");
        let RunOutcome::Query(handle) = self.run(&Commands::Exec { query }).0? else {
            return Err("not a query".into());
        };
        let (mut columns, mut n_read) = (Columns::default(), 0);
        handle.drain(|rows, shape| {
            while let Some(row) = rows.next() {
                let row = row.map_err(|e| engine_error(&e).to_string())?;
                n_read += 1;
                match row_to_value(&row, shape)? {
                    Value::Tuple(row) => row
                        .pairs()
                        .for_each(|(name, value)| columns.add(n_read, name, value)),
                    value => columns.add(n_read, "", &value),
                }
            }
            Ok(())
        })?;
        let columns = columns.all;
        let names: Vec<String> = columns
            .iter()
            .map(|c| match c.name.as_str() {
                "" => "(a row that is not a tuple)".to_string(),
                name => suggest::as_written(name),
            })
            .collect();
        let width = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
        let mut text = String::new();
        for (name, column) in names.iter().zip(&columns) {
            let mut types = column.types.clone();
            if column.rows < n && !column.name.is_empty() {
                types.push("MISSING");
            }
            let _ = writeln!(text, "  {name:width$}  {}", types.join(" or "));
        }
        Ok(text)
    }

    /// Writes the definition of each property graph, as a statement that makes it again.
    pub fn show_graphs(&self, out: &mut dyn Write) -> Result<()> {
        let db = self.db.as_ref().ok_or("no database is open")?;
        let txn = db.read_txn()?;
        let names = db.list_property_graph_names(&txn)?;
        if names.is_empty() {
            writeln!(
                out,
                "No property graphs. CREATE PROPERTY GRAPH makes one from tables."
            )?;
        }
        for name in names {
            if let Some(row) = db.property_graph_row(&txn, &name)? {
                writeln!(out, "{};", property_graph::definition(row)?.trim_end())?;
            }
        }
        Ok(())
    }
}
