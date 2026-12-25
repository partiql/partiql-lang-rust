//! Rendering primitives shared by the CLI and the test harness. Session core
//! does not call any of these — it returns structured results and the caller
//! picks a renderer.

use std::io::{self, Write};
use std::time::Duration;

use partiql_vm::value::Shape;

use crate::session::describe::rows_text;
use crate::session::engine_error::engine_error;
use crate::session::exec::CountingRows;
use crate::session::ion_output::{escape_control_chars_in_strings, write_outcome_ion};
use crate::session::json_text::value_text;
use crate::session::naming::format_table_name;
use crate::session::outcome::{DebugCapture, StatementOutcome, StatementTiming};
use crate::session::value::{row_to_value, value_to_element, RowConvertError};

/// Flush a captured AST/plan/program block to `err`. Callers invoke this in
/// the right ordering (before query rows on stdout, or on error).
pub fn flush_debug(debug: &DebugCapture, err: &mut dyn Write) -> io::Result<()> {
    if let Some(ast) = &debug.ast {
        writeln!(err, "{}", ast)?;
    }
    if let Some(plan) = &debug.plan {
        writeln!(err, "{}", plan)?;
    }
    if let Some(program) = &debug.program {
        writeln!(err, "{}", program)?;
    }
    err.flush()
}

/// Text-format streaming query renderer. Emits `<<\n  row,\n  ...\n>>\n` for
/// Bag, `[...]` for List, a bare value for Single, each value in its debug form with values of
/// type JSON in their text form (`json_text`). `rows` counts the rows.
pub fn render_query_text(
    rows: &mut CountingRows<'_>,
    shape: &Shape,
    out: &mut dyn Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let (prefix, tab, suffix) = match shape {
        Shape::Bag(_) => (Some("<<"), "  ", Some(">>")),
        Shape::List(_) => (Some("["), "  ", Some("]")),
        Shape::Single(_) => (None, "", None),
    };
    // Written with the first row, so that a query that fails before it prints only its error
    let mut opened = false;
    let open = |out: &mut dyn Write| match prefix {
        Some(p) => writeln!(out, "{p}"),
        None => Ok(()),
    };
    while let Some(row) = rows.next() {
        let text = (row.map_err(|e| engine_error(&e).to_string()))
            .and_then(|row| row_to_value(&row, shape).map_err(|e| e.to_string()))
            .and_then(|v| value_text(&v).map_err(|e| e.to_string()));
        let text = match text {
            Ok(text) => text,
            Err(e) => {
                // The error starts on a line of its own, after the rows before it
                if opened {
                    writeln!(out)?;
                    out.flush()?;
                }
                return Err(format!("Execution error: {e}").into());
            }
        };
        if std::mem::replace(&mut opened, true) {
            writeln!(out, ",")?;
        } else {
            open(out)?;
        }
        write!(out, "{tab}{text}")?;
    }
    if !opened {
        open(out)?;
    }
    writeln!(out)?;
    if let Some(s) = suffix {
        writeln!(out, "{}", s)?;
    }
    out.flush()?;
    Ok(())
}

/// PartiQL-encoded-Ion streaming query renderer. Emits `{rows: $bag::[...]}`
/// (Bag), `{rows: [...]}` (List), or `{rows: v}` (Single). Streams one row at
/// a time; peak memory is O(1) in row count.
pub fn render_query_ion(
    rows: &mut CountingRows<'_>,
    shape: &Shape,
    out: &mut dyn Write,
) -> Result<(), Box<dyn std::error::Error>> {
    let (open, close) = match shape {
        Shape::Bag(_) => ("{rows: $bag::[", "]}"),
        Shape::List(_) => ("{rows: [", "]}"),
        Shape::Single(_) => ("{rows: ", "}"),
    };

    let mut count: u64 = 0;
    let mut opened = false;
    while let Some(row_result) = rows.next() {
        let row = row_result.map_err(|e| format!("Execution error: {}", engine_error(&e)))?;
        let value = row_to_value(&row, shape).map_err(|e| format!("Execution error: {e}"))?;
        let element = value_to_element(&value).map_err(|e: RowConvertError| {
            io::Error::new(io::ErrorKind::InvalidData, e.to_string())
        })?;
        let text = element
            .to_text(ion_rs::element::writer::TextKind::Compact)
            .map_err(|e| io::Error::other(e.to_string()))?;
        let escaped = escape_control_chars_in_strings(&text);

        if matches!(shape, Shape::Single(_)) && count >= 1 {
            return Err(
                "single-row query produced more than one row (invalid Ion envelope)".into(),
            );
        }

        if !opened {
            out.write_all(open.as_bytes())?;
        } else {
            out.write_all(b", ")?;
        }
        out.write_all(escaped.as_bytes())?;
        opened = true;
        count += 1;
    }

    if matches!(shape, Shape::Single(_)) && count == 0 {
        return Err("single-row query produced no row".into());
    }

    if !opened {
        out.write_all(open.as_bytes())?;
    }
    out.write_all(close.as_bytes())?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

/// Ion envelope for a completed non-query outcome.
pub fn render_outcome_ion(outcome: &StatementOutcome, out: &mut dyn Write) -> io::Result<()> {
    write_outcome_ion(outcome, out)
}

/// Human-readable summary for a completed non-query outcome, written to
/// `err`. Timing is rendered separately (`render_statement_timing` /
/// `render_total_timing`).
pub fn render_outcome_text(outcome: &StatementOutcome, err: &mut dyn Write) -> io::Result<()> {
    match outcome {
        StatementOutcome::CreateTableAs {
            table_name, rows, ..
        } => writeln!(
            err,
            "Created table {} ({})",
            format_table_name(table_name),
            rows_text(*rows)
        )?,
        StatementOutcome::InsertInto {
            table_name, rows, ..
        } => writeln!(
            err,
            "Inserted {} into {}",
            rows_text(*rows),
            format_table_name(table_name)
        )?,
        StatementOutcome::Delete {
            table_name, rows, ..
        } => writeln!(
            err,
            "Deleted {} from {}",
            rows_text(*rows),
            format_table_name(table_name)
        )?,
        StatementOutcome::Update {
            table_name, rows, ..
        } => writeln!(
            err,
            "Updated {} in {}",
            rows_text(*rows),
            format_table_name(table_name)
        )?,
        StatementOutcome::CreateTable { table_name, .. } => {
            writeln!(err, "Created table {}", format_table_name(table_name))?
        }
        StatementOutcome::CreatePropertyGraph { name, .. } => {
            writeln!(err, "Created property graph {}", format_table_name(name))?
        }
        StatementOutcome::DropPropertyGraph { name, .. } => {
            writeln!(err, "Dropped property graph {}", format_table_name(name))?
        }
        StatementOutcome::DropTable {
            table_name,
            dropped: true,
            ..
        } => writeln!(err, "Dropped table {}", format_table_name(table_name))?,
        StatementOutcome::DropTable { table_name, .. } => writeln!(
            err,
            "Table {} does not exist, so nothing was dropped",
            format_table_name(table_name)
        )?,
    }
    err.flush()
}

/// One statement of a multi-statement script. Parse time is script-level, so
/// it is reported only on the total line:
///
/// ```text
/// Statement 1: (3 rows in 0.5ms, lower: 0.3ms, compile: 0.1ms, exec: 0.1ms)
/// ```
///
/// `rows` is the query's row count or the rows written; `None` (CREATE TABLE)
/// omits the `R rows in` part.
pub fn render_statement_timing(
    statement: usize,
    rows: Option<u64>,
    timing: &StatementTiming,
    err: &mut dyn Write,
) -> io::Result<()> {
    writeln!(
        err,
        "Statement {statement}: ({}{:.1}ms, lower: {:.1}ms, compile: {:.1}ms, exec: {:.1}ms)",
        rows_prefix(rows),
        ms(timing.lower + timing.compile + timing.exec),
        ms(timing.lower),
        ms(timing.compile),
        ms(timing.exec),
    )?;
    err.flush()
}

/// Whole-script timing, including the script's parse time:
///
/// ```text
/// Total Timing: (5 rows in 0.9ms, parse: 0.1ms, lower: 0.4ms, compile: 0.2ms, exec: 0.2ms)
/// ```
pub fn render_total_timing(
    rows: Option<u64>,
    timing: &StatementTiming,
    err: &mut dyn Write,
) -> io::Result<()> {
    writeln!(
        err,
        "Total Timing: ({}{:.1}ms, parse: {:.1}ms, lower: {:.1}ms, compile: {:.1}ms, exec: {:.1}ms)",
        rows_prefix(rows),
        ms(timing.total()),
        ms(timing.parse),
        ms(timing.lower),
        ms(timing.compile),
        ms(timing.exec),
    )?;
    err.flush()
}

fn rows_prefix(rows: Option<u64>) -> String {
    rows.map(|n| format!("{} in ", rows_text(n)))
        .unwrap_or_default()
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use partiql_value::BindingsName;

    use super::*;

    #[test]
    fn a_count_of_one_has_no_plural() {
        for (rows, text) in [(0, "0 rows"), (1, "1 row"), (2, "2 rows")] {
            let table_name = BindingsName::CaseInsensitive(Cow::Borrowed("t"));
            let (timing, debug) = (StatementTiming::default, DebugCapture::default);
            let outcomes = [
                (
                    StatementOutcome::CreateTableAs {
                        table_name: table_name.clone(),
                        canonical_key: "t".to_string(),
                        rows,
                        timing: timing(),
                        debug: debug(),
                    },
                    format!("Created table t ({text})\n"),
                ),
                (
                    StatementOutcome::InsertInto {
                        table_name: table_name.clone(),
                        rows,
                        timing: timing(),
                        debug: debug(),
                    },
                    format!("Inserted {text} into t\n"),
                ),
                (
                    StatementOutcome::Delete {
                        table_name: table_name.clone(),
                        rows,
                        timing: timing(),
                        debug: debug(),
                    },
                    format!("Deleted {text} from t\n"),
                ),
                (
                    StatementOutcome::Update {
                        table_name,
                        rows,
                        timing: timing(),
                        debug: debug(),
                    },
                    format!("Updated {text} in t\n"),
                ),
            ];
            for (outcome, expected) in outcomes {
                let mut err = Vec::new();
                render_outcome_text(&outcome, &mut err).unwrap();
                assert_eq!(String::from_utf8(err).unwrap(), expected);
            }
        }
    }
}
