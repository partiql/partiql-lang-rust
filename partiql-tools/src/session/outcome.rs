//! Non-query outcomes (CTAS / INSERT / CREATE TABLE). Query results are
//! delivered as a live handle in `RunOutcome::Query` and do not flow through
//! this type — the caller renders rows and their footer directly from the
//! handle's timing/row-count fields.

use std::time::Duration;

use clap::ValueEnum;
use partiql_value::BindingsName;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
#[non_exhaustive]
pub enum OutputFormat {
    Text,
    Ion,
    Json,
    Csv,
    // Run every statement to completion (draining all query rows) but write
    // nothing to stdout; timing footers and `--debug` output still go to
    // stderr. Plain comment, not `///`: a variant doc would become per-value
    // help text in the generated shell completions.
    None,
}

impl std::fmt::Display for OutputFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            OutputFormat::Text => "text",
            OutputFormat::Ion => "ion",
            OutputFormat::Json => "json",
            OutputFormat::Csv => "csv",
            OutputFormat::None => "none",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct StatementTiming {
    pub parse: Duration,
    pub lower: Duration,
    /// `Duration::ZERO` for pure-DDL CREATE TABLE (no compile step).
    pub compile: Duration,
    pub exec: Duration,
}

impl StatementTiming {
    pub fn total(&self) -> Duration {
        self.parse + self.lower + self.compile + self.exec
    }
}

impl std::ops::AddAssign for StatementTiming {
    fn add_assign(&mut self, other: Self) {
        self.parse += other.parse;
        self.lower += other.lower;
        self.compile += other.compile;
        self.exec += other.exec;
    }
}

/// AST/plan/program captured under `--debug`, flushed to stderr.
#[derive(Debug, Default)]
pub struct DebugCapture {
    pub ast: Option<String>,
    pub plan: Option<String>,
    pub program: Option<String>,
}

#[derive(Debug)]
pub enum StatementOutcome {
    CreateTableAs {
        table_name: BindingsName<'static>,
        canonical_key: String,
        rows: u64,
        timing: StatementTiming,
        debug: DebugCapture,
    },
    InsertInto {
        table_name: BindingsName<'static>,
        rows: u64,
        timing: StatementTiming,
        debug: DebugCapture,
    },
    Delete {
        table_name: BindingsName<'static>,
        rows: u64,
        timing: StatementTiming,
        debug: DebugCapture,
    },
    Update {
        table_name: BindingsName<'static>,
        rows: u64,
        timing: StatementTiming,
        debug: DebugCapture,
    },
    CreateTable {
        table_name: BindingsName<'static>,
        canonical_key: String,
        /// `compile` is `Duration::ZERO`; CREATE TABLE has no compile step.
        timing: StatementTiming,
        debug: DebugCapture,
    },
    CreatePropertyGraph {
        name: BindingsName<'static>,
        canonical_key: String,
        timing: StatementTiming,
        debug: DebugCapture,
    },
    DropPropertyGraph {
        name: BindingsName<'static>,
        canonical_key: String,
        timing: StatementTiming,
        debug: DebugCapture,
    },
    DropTable {
        table_name: BindingsName<'static>,
        canonical_key: String,
        /// False if there was no such table, which only `IF EXISTS` allows.
        dropped: bool,
        timing: StatementTiming,
        debug: DebugCapture,
    },
}

impl StatementOutcome {
    pub fn debug(&self) -> &DebugCapture {
        match self {
            StatementOutcome::CreateTableAs { debug, .. }
            | StatementOutcome::InsertInto { debug, .. }
            | StatementOutcome::Delete { debug, .. }
            | StatementOutcome::Update { debug, .. }
            | StatementOutcome::CreateTable { debug, .. }
            | StatementOutcome::CreatePropertyGraph { debug, .. }
            | StatementOutcome::DropPropertyGraph { debug, .. }
            | StatementOutcome::DropTable { debug, .. } => debug,
        }
    }

    /// Rows written or removed, or `None` for DDL that writes no rows.
    pub fn rows(&self) -> Option<u64> {
        match self {
            StatementOutcome::CreateTableAs { rows, .. }
            | StatementOutcome::InsertInto { rows, .. }
            | StatementOutcome::Delete { rows, .. }
            | StatementOutcome::Update { rows, .. } => Some(*rows),
            StatementOutcome::CreateTable { .. }
            | StatementOutcome::CreatePropertyGraph { .. }
            | StatementOutcome::DropPropertyGraph { .. }
            | StatementOutcome::DropTable { .. } => None,
        }
    }

    pub fn timing(&self) -> &StatementTiming {
        match self {
            StatementOutcome::CreateTableAs { timing, .. }
            | StatementOutcome::InsertInto { timing, .. }
            | StatementOutcome::Delete { timing, .. }
            | StatementOutcome::Update { timing, .. }
            | StatementOutcome::CreateTable { timing, .. }
            | StatementOutcome::CreatePropertyGraph { timing, .. }
            | StatementOutcome::DropPropertyGraph { timing, .. }
            | StatementOutcome::DropTable { timing, .. } => timing,
        }
    }
}
