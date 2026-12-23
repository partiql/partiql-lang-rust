//! The plan of a property graph over tables: what `CREATE PROPERTY GRAPH` (SQL/PGQ §11.19)
//! defines.

use crate::{BindingsOp, LogicalPlan};
use partiql_value::BindingsName;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// A property graph over tables, checked by the planner.
///
/// EXPERIMENTAL: this may change in any release.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct PropertyGraphDef {
    pub name: BindingsName<'static>,
    /// In declaration order.
    pub vertex_tables: Vec<ElementTableDef>,
    /// In declaration order.
    pub edge_tables: Vec<ElementTableDef>,
    /// Every table the element tables read, their subqueries included, each once per spelling.
    pub tables: Vec<BindingsName<'static>>,
}

/// One element table of a [`PropertyGraphDef`]: each row of `rows` is one vertex or one edge.
///
/// `rows` projects these columns, in this order: the element table's whole row, the `KEY`
/// columns, for an edge table the `SOURCE` key columns and then the `DESTINATION` key columns,
/// and one column for each of `properties`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ElementTableDef {
    /// The element table's alias. Element ids start with it.
    pub alias: String,
    pub rows: LogicalPlan<BindingsOp>,
    /// The names of the `KEY` columns.
    pub key: Vec<String>,
    /// The source and the destination of an edge table; `None` for a vertex table.
    pub ends: Option<[EdgeEndDef; 2]>,
    /// The labels of every element of the table.
    pub labels: Vec<String>,
    /// The `EXCEPT` list of each label with `PROPERTIES ALL COLUMNS`. A column of the row is a
    /// property unless every list has it; with no list, none is.
    pub all_columns: Vec<Vec<BindingsName<'static>>>,
    /// The names of the declared properties that `all_columns` does not give already.
    pub properties: Vec<String>,
}

/// One end of an edge table: `KEY (...) REFERENCES <vertex table> (...)`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct EdgeEndDef {
    /// The names of the edge table's columns.
    pub key: Vec<String>,
    /// The position of the referenced table in [`PropertyGraphDef::vertex_tables`].
    pub vertex_table: usize,
    /// For each `KEY` column of the vertex table, the position in `key` that references it.
    pub key_order: Vec<usize>,
}
