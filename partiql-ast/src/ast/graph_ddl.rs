//! The property graph DDL statements of SQL/PGQ: `CREATE PROPERTY GRAPH` (§11.19) and
//! `DROP PROPERTY GRAPH` (§11.27).
//!
//! The nodes follow the Format of §11.19 and §11.27. The grammar accepts a little more than the
//! Format where a friendlier error helps, such as a subquery element table without `KEY` or a
//! `DROP` without `RESTRICT`; lowering rejects those with a message that names the fix.

use crate::ast::{AstNode, Expr, SymbolPrimitive, TopLevelQuery};
use partiql_ast_macros::Visit;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// `CREATE PROPERTY GRAPH <name> [ <vertex tables> [ <edge tables> ] ]` (SQL/PGQ §11.19).
///
/// A graph without content (feature G921) has no vertex tables and no edge tables. The `NODE`
/// and `RELATIONSHIP` synonyms are not kept: they mean `VERTEX` and `EDGE`.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct CreatePropertyGraph {
    #[visit(skip)]
    pub name: SymbolPrimitive,
    /// The `VERTEX TABLES ( ... )` list, in declaration order.
    pub vertex_tables: Vec<AstNode<ElementTable>>,
    /// The `EDGE TABLES ( ... )` list, in declaration order. Empty when the clause is absent.
    pub edge_tables: Vec<AstNode<ElementTable>>,
}

/// `DROP PROPERTY GRAPH <name> <drop behavior>` (SQL/PGQ §11.27).
///
/// The Format requires the drop behavior. The grammar makes it optional, so that lowering can
/// say `RESTRICT` is missing rather than report a syntax error at the end of the input.
#[derive(Visit, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct DropPropertyGraph {
    #[visit(skip)]
    pub name: SymbolPrimitive,
    #[visit(skip)]
    pub behavior: Option<DropBehavior>,
}

/// `RESTRICT` or `CASCADE`, the `<drop behavior>` of SQL:2023 Part 2 §11.3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum DropBehavior {
    Restrict,
    Cascade,
}

/// One `<element table definition>` of a vertex or edge table list (SQL/PGQ §11.19).
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ElementTable {
    /// The table name, or the subquery of feature G923.
    pub source: ElementTableSource,
    /// `AS <element table alias>`. The grammar requires it after a subquery.
    #[visit(skip)]
    pub alias: Option<SymbolPrimitive>,
    /// `KEY ( <column name list> )`.
    #[visit(skip)]
    pub key: Option<Vec<SymbolPrimitive>>,
    /// `SOURCE ... DESTINATION ...`. The parser sets it on every edge table and on no vertex
    /// table.
    #[visit(skip)]
    pub ends: Option<EdgeEnds>,
    /// The `<element table label and properties clause>`, when given.
    pub labels: Option<ElementLabels>,
}

/// What an element table reads.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ElementTableSource {
    /// `<element table name>`.
    #[visit(skip)]
    Table(SymbolPrimitive),
    /// `( <query expression> )`, a `<table subquery>` (feature G923). The parser does not yet
    /// accept a `WITH` clause here, so `with` is `None` in a parsed tree.
    Subquery(Box<AstNode<TopLevelQuery>>),
}

/// The `<source vertex table>` and `<destination vertex table>` of an edge table.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct EdgeEnds {
    pub source: EdgeEnd,
    pub destination: EdgeEnd,
}

/// `SOURCE | DESTINATION [ KEY ( <column name list> ) REFERENCES ] <alias> [ ( <column name list> ) ]`
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct EdgeEnd {
    /// The edge table's columns, from `KEY ( ... ) REFERENCES`.
    pub key: Option<Vec<SymbolPrimitive>>,
    /// The alias of the vertex table this end references.
    pub alias: SymbolPrimitive,
    /// The referenced columns of the vertex table, from `<alias> ( ... )`.
    pub columns: Option<Vec<SymbolPrimitive>>,
}

/// The `<element table label and properties clause>` (SQL/PGQ §11.19).
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ElementLabels {
    /// A properties clause alone, for the table's default label.
    Properties(ElementProperties),
    /// One or more `LABEL <name>` or `DEFAULT LABEL` clauses, each with its properties.
    Labels(Vec<LabelAndProperties>),
}

/// `LABEL <label name> [ <properties> ]` or `DEFAULT LABEL [ <properties> ]`.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct LabelAndProperties {
    /// The label name; `None` for `DEFAULT LABEL`.
    #[visit(skip)]
    pub label: Option<SymbolPrimitive>,
    pub properties: Option<ElementProperties>,
}

/// The `<element table properties clause>` (SQL/PGQ §11.19).
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ElementProperties {
    /// `NO PROPERTIES`.
    #[visit(skip)]
    NoProperties,
    /// `PROPERTIES [ ARE ] ALL COLUMNS [ EXCEPT ( <column name list> ) ]`. `except` is empty
    /// when there is no `EXCEPT` clause, since the clause names at least one column.
    #[visit(skip)]
    AllColumns { except: Vec<SymbolPrimitive> },
    /// `PROPERTIES ( <derived property> [, ...] )`.
    List(Vec<DerivedProperty>),
}

/// `<value expression> [ AS <property name> ]`.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct DerivedProperty {
    pub expr: Box<Expr>,
    #[visit(skip)]
    pub name: Option<SymbolPrimitive>,
}
