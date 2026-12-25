//! `read()` of a CSV or TSV file, as RFC 4180 describes it.
//!
//! A CSV file has no types, so each column gets one from all of its values: a first pass over the
//! file finds it, and a second pass reads the rows. Neither keeps more than one row in memory. A
//! type of its own for each value would read `02139` as a number next to `K1A 0B1`, a text.

use super::{reader_error, Scalar, Scratch};
use crate::interrupt;
use crate::session::value::view_to_value;
use csv::{ReaderBuilder, StringRecord};
use partiql_value::{Tuple, Value};
use partiql_vm::source::{field_matches, DataSource, RegisterWriter, ScanLayout, ScanSourceType};
use partiql_vm::value::RegisterReader;
use partiql_vm::{EngineError, Result};
use rust_decimal::Decimal;
use rustc_hash::FxHashMap;
use std::fs::File;
use std::io::{Chain, Read, Seek};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The most bytes of one row. A quote that is never closed takes the rest of the file for one value.
const MAX_ROW_BYTES: usize = 64 * 1024 * 1024;

/// The most columns. Each takes memory of its own, and a line of only commas would make millions.
const MAX_COLUMNS: usize = 65_536;

/// Read after the file. It is a row of one empty value, unless the file ends inside a quoted value:
/// then it closes that value, and no such row follows.
const END: &[u8] = b"\n\"";

/// How to read a CSV file: the second argument of `read()`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct CsvOptions {
    path: String,
    delimiter: u8,
    /// Whether the first row has the names of the columns.
    header: bool,
    /// Whether columns get types. Without, every value is a string.
    convert: bool,
}

/// What `read(path, options)` reads.
pub(super) enum Format {
    /// JSON or Ion
    Ion,
    Csv(CsvOptions),
}

/// The format of the file at `path`: what the options in the second argument say, else what its
/// name ends in.
pub(super) fn format(
    path: &str,
    reader: &RegisterReader<'_>,
    slot: Option<&u16>,
) -> Result<Format> {
    let options = match slot {
        None => Tuple::new(),
        Some(slot) => match reader
            .get_value_view(*slot as usize)
            .map(|mut v| view_to_value(&mut v))
        {
            Some(Ok(Value::Tuple(options))) => *options,
            _ => {
                return Err(reader_error(
                    "read: the second argument must be a struct of options, as {'type': 'csv'}",
                ))
            }
        },
    };
    parse_options(path, options).map_err(|e| reader_error(format!("read: {e}")))
}

fn parse_options(path: &str, options: Tuple) -> std::result::Result<Format, String> {
    let ends_in = |e: &str| {
        Path::new(path)
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case(e))
    };
    let mut kind = ["csv", "tsv"]
        .into_iter()
        .find(|e| ends_in(e))
        .unwrap_or("ion")
        .to_string();
    let (mut delimiter, mut header, mut convert, mut csv_only) = (None, true, true, None);
    for (name, value) in options.into_pairs() {
        if !["type", "conversion"].contains(&name.as_str()) {
            csv_only = Some(name.clone());
        }
        match (name.as_str(), value) {
            ("type", Value::String(v)) if ["csv", "tsv", "ion", "json"].contains(&v.as_str()) => kind = *v,
            ("type", _) => return Err("the option 'type' is 'csv', 'tsv', 'json' or 'ion'".into()),
            ("conversion", Value::String(v)) if ["auto", "none"].contains(&v.as_str()) => {
                convert = *v == "auto";
                csv_only = csv_only.or(Some(name));
            }
            ("conversion", _) => return Err("the option 'conversion' is 'auto', or 'none' to read every value as a string".into()),
            ("delimiter", Value::String(v)) if v.len() == 1 && !["\"", "\n", "\r"].contains(&v.as_str()) => {
                delimiter = Some(v.as_bytes()[0]);
            }
            ("delimiter", _) => return Err("the option 'delimiter' is one ASCII character, as ';'".into()),
            ("header", Value::Boolean(v)) => header = v,
            ("header", _) => return Err("the option 'header' is true or false".into()),
            _ => return Err(format!("no option '{name}'; the options are 'type', 'header', 'delimiter' and 'conversion'")),
        }
    }
    let default_delimiter = match kind.as_str() {
        "csv" => b',',
        "tsv" => b'\t',
        _ => {
            return match csv_only {
                Some(name) => Err(format!("the option '{name}' is only for CSV; add 'type': 'csv' for a file with another name")),
                None => Ok(Format::Ion),
            }
        }
    };
    Ok(Format::Csv(CsvOptions {
        path: path.to_string(),
        delimiter: delimiter.unwrap_or(default_delimiter),
        header,
        convert,
    }))
}

/// A column's type. An empty value is NULL in each of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ColumnType {
    Integer,
    Decimal,
    Boolean,
    String,
}

/// The value of `text`, which is not empty, if it is an integer written as pqlite prints it: not
/// `007` or `+7`, which may be a code or a phone number.
fn integer(text: &str) -> Option<i64> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    if digits.starts_with(['0', '+']) && text != "0" {
        return None;
    }
    text.parse().ok()
}

/// Like [`integer`], for a decimal.
fn decimal(text: &str) -> Option<Decimal> {
    if !text.starts_with(|c: char| c.is_ascii_digit() || c == '-') {
        return None;
    }
    Decimal::from_str_exact(text)
        .ok()
        .filter(|d| d.to_string() == text)
}

/// Unlike a number, a boolean may be written in another case than pqlite prints it: `TRUE` is a common
/// form of it, and no code or text would lose a part.
fn boolean(text: &str) -> Option<bool> {
    ["false", "true"]
        .iter()
        .position(|w| text.eq_ignore_ascii_case(w))
        .map(|i| i == 1)
}

/// The types that every value of a column so far fits.
#[derive(Clone)]
struct Fits {
    integer: bool,
    decimal: bool,
    boolean: bool,
    /// Whether the column has a value that is not empty.
    any: bool,
}

impl Fits {
    fn add(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.any = true;
        self.integer = self.integer && integer(text).is_some();
        // An integer is also a decimal, so only a column with a fraction is parsed as one
        self.decimal = self.decimal && (self.integer || decimal(text).is_some());
        self.boolean = self.boolean && boolean(text).is_some();
    }

    fn column_type(&self) -> ColumnType {
        match self {
            Fits { any: false, .. } => ColumnType::String,
            Fits { integer: true, .. } => ColumnType::Integer,
            Fits { decimal: true, .. } => ColumnType::Decimal,
            Fits { boolean: true, .. } => ColumnType::Boolean,
            _ => ColumnType::String,
        }
    }
}

/// The columns of a file, each with its name.
type Columns = Vec<(String, ColumnType)>;

/// The columns of each file read, by its options. A join reads its inner side once per outer row,
/// and this keeps it from finding the types again.
pub(super) type Schemas = Mutex<FxHashMap<CsvOptions, Arc<Columns>>>;

/// Reads the file once, for the names and types of its columns.
fn columns(options: &CsvOptions) -> Result<Columns> {
    let mut rows = Rows::open(options)?;
    let names: Vec<String> = match rows.next()? {
        None => return Ok(vec![]),
        Some(first) => (1..)
            .zip(first)
            .map(|(i, name)| match name.trim() {
                name if options.header && !name.is_empty() => name.to_string(),
                _ => format!("_{i}"),
            })
            .collect(),
    };
    if !options.convert {
        return Ok(names.into_iter().map(|n| (n, ColumnType::String)).collect());
    }
    let all = Fits {
        integer: true,
        decimal: true,
        boolean: true,
        any: false,
    };
    let mut fits = vec![all; names.len()];
    if !options.header {
        fits.iter_mut()
            .zip(&rows.row)
            .for_each(|(f, text)| f.add(text));
    }
    while let Some(row) = rows.next()? {
        fits.iter_mut().zip(row).for_each(|(f, text)| f.add(text));
    }
    Ok(names
        .into_iter()
        .zip(fits.iter().map(Fits::column_type))
        .collect())
}

/// The file's bytes. A row may take [`MAX_ROW_BYTES`] of them.
struct Input {
    file: File,
    /// The bytes read since the last row.
    since_row: Arc<AtomicUsize>,
}

impl Read for Input {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        interrupt::check().map_err(std::io::Error::other)?;
        let n = self.file.read(buf)?;
        if self.since_row.fetch_add(n, Ordering::Relaxed) > MAX_ROW_BYTES {
            return Err(std::io::Error::other(format!(
                "a row is longer than {} MiB; is a double quote not closed?",
                MAX_ROW_BYTES >> 20
            )));
        }
        Ok(n)
    }
}

/// The rows of a file, its header included.
struct Rows {
    path: String,
    reader: csv::Reader<Chain<Input, &'static [u8]>>,
    since_row: Arc<AtomicUsize>,
    row: StringRecord,
    /// The row after `row`, if it is read already.
    ahead: Option<StringRecord>,
    /// The number of values in the first row, and its line.
    width: Option<(usize, u64)>,
}

impl Rows {
    fn open(options: &CsvOptions) -> Result<Rows> {
        let path = options.path.clone();
        let mut file = super::open_path(&path)?;
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            return Err(reader_error(format!(
                "read `{path}`: a CSV file is read twice, so it cannot be a pipe; save it to a file first"
            )));
        }
        // The `csv` crate takes a file of only a byte order mark for the end of all input
        let mut start = Vec::with_capacity(3);
        let read = (&mut file).take(3).read_to_end(&mut start);
        read.and_then(|_| match start == "\u{feff}".as_bytes() {
            true => Ok(()),
            false => file.rewind(),
        })
        .map_err(|e| reader_error(format!("read `{path}`: {e}")))?;
        let since_row = Arc::new(AtomicUsize::new(0));
        let input = Input {
            file,
            since_row: Arc::clone(&since_row),
        };
        let reader = ReaderBuilder::new()
            .delimiter(options.delimiter)
            .has_headers(false)
            // `next` checks the number of values, for an error that names the line
            .flexible(true)
            .from_reader(input.chain(END));
        Ok(Rows {
            path,
            reader,
            since_row,
            row: StringRecord::new(),
            ahead: None,
            width: None,
        })
    }

    fn error(&self, what: impl std::fmt::Display) -> EngineError {
        reader_error(format!("read `{}`: {what}", self.path))
    }

    /// Reads one record into `into`.
    fn read(&mut self, into: &mut StringRecord) -> Result<bool> {
        self.since_row.store(0, Ordering::Relaxed);
        self.reader.read_record(into).map_err(|e| match e.kind() {
            csv::ErrorKind::Utf8 { pos, .. } => self.error(format!(
                "line {} is not UTF-8 text; convert the file to UTF-8 first",
                pos.as_ref().map_or(0, csv::Position::line)
            )),
            _ => self.error(e),
        })
    }

    fn next(&mut self) -> Result<Option<&StringRecord>> {
        let line = |row: &StringRecord| row.position().map_or(0, csv::Position::line);
        match self.ahead.take() {
            Some(row) => self.row = row,
            None => {
                let mut row = std::mem::take(&mut self.row);
                let last = line(&row);
                if !self.read(&mut row)? {
                    return Err(self.error(format!(
                        "a double quote in the row at line {last} is not closed"
                    )));
                }
                self.row = row;
            }
        }
        // Such a row is `END` if no other follows
        if self.row.len() == 1 && self.row[0].is_empty() {
            let mut ahead = StringRecord::new();
            if !self.read(&mut ahead)? {
                return Ok(None);
            }
            self.ahead = Some(ahead);
        }
        let (width, first) = *self.width.get_or_insert((self.row.len(), line(&self.row)));
        if width > MAX_COLUMNS {
            return Err(self.error(format!(
                "line {first} has {width} values, and a row can have at most {MAX_COLUMNS}"
            )));
        }
        if self.row.len() != width {
            let n = self.row.len();
            return Err(self.error(format!(
                "line {} has {n} value{}, but line {first} has {width}; a value that holds the \
                 delimiter goes in double quotes",
                line(&self.row),
                if n == 1 { "" } else { "s" }
            )));
        }
        Ok(Some(&self.row))
    }
}

/// The rows of a CSV file, each a tuple of its columns.
pub(super) struct CsvDataSource {
    options: CsvOptions,
    columns: Arc<Columns>,
    rows: Option<Rows>,
    /// The columns to load, each with its register.
    fields: Vec<(usize, u16)>,
    whole_value_slot: Option<u16>,
    scratch: Scratch,
}

impl CsvDataSource {
    pub(super) fn new(options: CsvOptions, schemas: &Schemas, layout: &ScanLayout) -> Result<Self> {
        let known = schemas.lock().expect("schemas lock").get(&options).cloned();
        let columns = match known {
            Some(columns) => columns,
            None => {
                let columns = Arc::new(columns(&options)?);
                let mut schemas = schemas.lock().expect("schemas lock");
                schemas.insert(options.clone(), Arc::clone(&columns));
                columns
            }
        };
        let (mut fields, mut whole_value_slot) = (vec![], None);
        for proj in &layout.projections {
            match &proj.source.source_type {
                ScanSourceType::FieldPath(name) => fields.extend(
                    columns
                        .iter()
                        .position(|(column, _)| field_matches(name, column))
                        .map(|i| (i, proj.target_slot)),
                ),
                ScanSourceType::WholeValue => whole_value_slot = Some(proj.target_slot),
                _ => {}
            }
        }
        Ok(CsvDataSource {
            options,
            columns,
            rows: None,
            fields,
            whole_value_slot,
            scratch: Scratch::default(),
        })
    }
}

/// The value `text` is in a column of type `column`, or `None` if it does not fit.
fn value<'s>(text: &str, column: ColumnType, scratch: &mut Scratch) -> Option<Scalar<'s>> {
    if text.is_empty() {
        return Some(Scalar::Null);
    }
    match column {
        ColumnType::Integer => integer(text).map(Scalar::I64),
        ColumnType::Decimal => decimal(text).map(Scalar::Decimal),
        ColumnType::Boolean => boolean(text).map(Scalar::Bool),
        ColumnType::String => Some(Scalar::Str(scratch.str(text))),
    }
}

impl DataSource for CsvDataSource {
    fn open(&mut self) -> Result<()> {
        self.scratch.clear();
        let mut rows = Rows::open(&self.options)?;
        // A file without a header has no rows either
        let any = !self.options.header || rows.next()?.is_some();
        self.rows = any.then_some(rows);
        Ok(())
    }

    fn next_row(&mut self, writer: &mut RegisterWriter<'_, '_>) -> Result<bool> {
        interrupt::check()?;
        self.scratch.clear();
        let Some(rows) = self.rows.as_mut() else {
            return Ok(false);
        };
        let Some(row) = rows.next()? else {
            self.rows = None;
            return Ok(false);
        };
        let changed = || {
            reader_error(format!(
                "read `{}`: the file changed while it was read",
                self.options.path
            ))
        };
        if row.len() != self.columns.len() {
            return Err(changed());
        }
        if let Some(slot) = self.whole_value_slot {
            let mut vw = writer.value_writer(slot)?;
            vw.step_in_tuple()?;
            for ((name, column), text) in self.columns.iter().zip(row) {
                vw.put_field_name(self.scratch.str(name))?;
                value(text, *column, &mut self.scratch)
                    .ok_or_else(changed)?
                    .put(&mut vw)?;
            }
            vw.step_out()?;
            vw.finish()?;
        }
        for &(i, slot) in &self.fields {
            let scalar =
                value(&row[i], self.columns[i].1, &mut self.scratch).ok_or_else(changed)?;
            scalar.write(writer, slot)?;
        }
        Ok(true)
    }

    fn close(&mut self) -> Result<()> {
        self.rows = None;
        self.scratch.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_has_a_most_bytes() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "ab").unwrap();
        let read = |before: usize| {
            let mut input = Input {
                file: File::open(file.path()).unwrap(),
                since_row: Arc::new(AtomicUsize::new(before)),
            };
            input.read(&mut [0; 8]).map_err(|e| e.to_string())
        };
        assert_eq!(read(MAX_ROW_BYTES), Ok(2));
        let error = read(MAX_ROW_BYTES + 1).unwrap_err();
        assert!(error.starts_with("a row is longer than 64 MiB"), "{error}");
    }
}
