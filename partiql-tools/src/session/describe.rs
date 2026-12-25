//! What the REPL's `.tables`, `.schema` and `.graphs` print.

use std::fmt::Write as _;
use std::io::Write;

use partiql_common::quote::quoted_name;
use partiql_common::syntax::line_offset_tracker::LineOffsetTracker;
use partiql_value::{DateTime, Value};

use crate::lexer::{PartiqlLexer, Token};
use crate::session::engine_error::engine_error;
use crate::session::property_graph;
use crate::session::suggest;
use crate::session::value::row_to_value;
use crate::session::{Commands, PqliteSession, RunOutcome};
use crate::storage::is_system_table;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The rows of a table that `.schema` reads. A table has no declared columns, so its rows are the
/// only place to find them.
const SCHEMA_ROWS: u64 = 1000;

/// `name` as a query has to write it.
fn shown(name: &str) -> String {
    let mut lines = LineOffsetTracker::default();
    let mut tokens = PartiqlLexer::new(name, &mut lines);
    let one_name = matches!(tokens.next(), Some(Ok((_, Token::UnquotedIdent(n), _))) if n == name);
    match one_name && name.to_lowercase() == name {
        true => name.to_string(),
        false => quoted_name(name),
    }
}

fn rows(n: u64) -> String {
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
        _ => "ION",
    }
}

/// A column: its name, the types of its values, and the rows it is in.
struct Column {
    name: String,
    types: Vec<&'static str>,
    rows: u64,
}

fn add(columns: &mut Vec<Column>, name: &str, value: &Value) {
    let i = columns.iter().position(|c| c.name == name);
    let i = i.unwrap_or_else(|| {
        columns.push(Column {
            name: name.to_string(),
            types: vec![],
            rows: 0,
        });
        columns.len() - 1
    });
    columns[i].rows += 1;
    let found = type_name(value);
    if !columns[i].types.contains(&found) {
        columns[i].types.push(found);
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

    /// Writes the user's tables, and how many property graphs there are.
    pub fn show_tables(&self, out: &mut dyn Write) -> Result<()> {
        let tables = self.tables()?;
        if tables.is_empty() {
            writeln!(
                out,
                "No tables. Make one from a file: CREATE TABLE t AS (SELECT * FROM read('t.csv'));"
            )?;
        }
        let names: Vec<String> = tables.iter().map(|(name, _)| shown(name)).collect();
        let width = names.iter().map(|n| n.chars().count()).max().unwrap_or(0);
        for (name, (_, n)) in names.iter().zip(&tables) {
            writeln!(out, "{name:width$}  {}", rows(*n))?;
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
                let hint = suggest::table_or_graph(self.db.as_deref(), &key);
                return Err(format!("there is no table {name}{hint}").into());
            }
        } else if tables.is_empty() {
            return self.show_tables(out);
        }
        for (table, n) in tables {
            write!(out, "{} ({})", shown(&table), rows(n))?;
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
        let query = format!("SELECT VALUE t FROM {} AS t LIMIT {n}", quoted_name(table));
        let RunOutcome::Query(handle) = self.run(&Commands::Exec { query }).0? else {
            return Err("not a query".into());
        };
        let mut columns: Vec<Column> = vec![];
        handle.drain(|rows, shape| {
            while let Some(row) = rows.next() {
                let row = row.map_err(|e| engine_error(&e).to_string())?;
                match row_to_value(&row, shape)? {
                    Value::Tuple(row) => row
                        .pairs()
                        .for_each(|(name, value)| add(&mut columns, name, value)),
                    value => add(&mut columns, "", &value),
                }
            }
            Ok(())
        })?;
        let names: Vec<String> = columns
            .iter()
            .map(|c| match c.name.as_str() {
                "" => "(a row that is not a tuple)".to_string(),
                name => shown(name),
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
