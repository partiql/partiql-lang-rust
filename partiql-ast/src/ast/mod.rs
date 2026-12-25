//! A `PartiQL` abstract syntax tree (AST).
//!
//! This module contains the structures for the language AST.
//! Two main entities in the module are [`Statement`] and [`AstNode`]. `AstNode` represents an AST node
//! and `Statement` represents a `PartiQL` statement type, e.g. query, data definition language (DDL)
//! data manipulation language (DML).

// As more changes to this AST are expected, unless explicitly advised, using the structures exposed
// in this crate directly is not recommended.

use rust_decimal::Decimal as RustDecimal;

use partiql_ast_macros::Visit;
use partiql_common::node::{IdAnnotated, NodeId};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use std::fmt;
use std::mem::replace;
use std::ops::Deref;

mod graph;
mod graph_ddl;
pub use graph::*;
pub use graph_ddl::*;

/// Represents an AST node.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct AstNode<T> {
    pub id: NodeId,
    pub node: T,
}

impl<T> Deref for AstNode<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.node
    }
}

impl<T> IdAnnotated<NodeId> for AstNode<T> {
    fn id(&self) -> NodeId {
        self.id
    }
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum Statement {
    Query(TopLevelQuery),
    Ddl(DdlOp),
    Dml(Dml),
}

impl fmt::Display for Statement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum DdlOp {
    /// `CREATE TABLE <symbol>` or `CREATE TABLE <symbol> AS (<query>)`
    CreateTable(CreateTable),
    /// `DROP TABLE [IF EXISTS] <name> [RESTRICT | CASCADE]` (SQL:2023 §11.21, which has no
    /// `IF EXISTS`)
    DropTable(DropTable),
    /// `CREATE INDEX ON <Ident> (<expr> [, <expr>]...)`
    CreateIndex(CreateIndex),
    /// DROP INDEX <Ident> ON <Ident>
    /// In Statement, first <Ident> represents keys, second represents table
    DropIndex(DropIndex),
    /// `CREATE PROPERTY GRAPH <name> ...` (SQL/PGQ §11.19)
    CreatePropertyGraph(CreatePropertyGraph),
    /// `DROP PROPERTY GRAPH <name> [RESTRICT | CASCADE]` (SQL/PGQ §11.27)
    DropPropertyGraph(DropPropertyGraph),
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct CreateTable {
    #[visit(skip)]
    pub table_name: SymbolPrimitive,
    /// Optional source query for `CREATE TABLE <name> AS (<query>)` (CTAS).
    /// `None` for a plain `CREATE TABLE <name>`. Holds a `TopLevelQuery` so the
    /// CTAS source may carry a `WITH` (CTE) clause, per the SQL specification.
    pub as_query: Option<Box<AstNode<TopLevelQuery>>>,
}

#[derive(Visit, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct DropTable {
    #[visit(skip)]
    pub table_name: SymbolPrimitive,
    /// `IF EXISTS`: a table that does not exist is not an error, and nothing changes.
    #[visit(skip)]
    pub if_exists: bool,
    /// `None` when the statement has neither word, which means `RESTRICT`. SQL:2023 requires one.
    #[visit(skip)]
    pub behavior: Option<DropBehavior>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct CreateIndex {
    #[visit(skip)]
    pub index_name: SymbolPrimitive,
    pub fields: Vec<Box<Expr>>,
}

#[derive(Visit, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct DropIndex {
    #[visit(skip)]
    pub table: SymbolPrimitive,
    #[visit(skip)]
    pub keys: SymbolPrimitive,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Dml {
    pub op: DmlOp,
    pub from_clause: Option<FromClause>,
    pub where_clause: Option<Box<Expr>>,
    pub returning: Option<ReturningExpr>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum DmlOp {
    /// `INSERT INTO <expr> <expr>`
    Insert(Insert),
    /// `INSERT INTO <expr> VALUE <expr> [AT <expr>]` [ON CONFLICT WHERE <expr> DO NOTHING]`
    InsertValue(InsertValue),
    /// The `SET <assignment> [, <assignment>]...` of an UPDATE. The table and its alias are the
    /// statement's `from_clause`.
    Set(Set),
    /// `REMOVE <expr>`
    Remove(Remove),
    /// DELETE. The table and its alias are the statement's `from_clause`.
    Delete(Delete),
}

/// `RETURNING (<returning_elem> [, <returning_elem>]...)`
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ReturningExpr {
    pub elems: Vec<ReturningElem>,
}

/// `<returning mapping> (<expr> [, <expr>]...)`
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ReturningElem {
    #[visit(skip)]
    pub mapping: ReturningMapping,
    #[visit(skip)]
    pub column: ColumnComponent,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ColumnComponent {
    ReturningWildcard,
    ReturningColumn(ReturningColumn),
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ReturningColumn {
    pub expr: Box<Expr>,
}

/// ( MODIFIED | ALL ) ( NEW | OLD )
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ReturningMapping {
    ModifiedNew,
    ModifiedOld,
    AllNew,
    AllOld,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Insert {
    pub target: Box<Expr>,
    pub values: Box<Expr>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct InsertValue {
    pub target: Box<Expr>,
    pub value: Box<Expr>,
    pub index: Option<Box<Expr>>,
    pub on_conflict: Option<OnConflict>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Set {
    pub assignments: Vec<Assignment>,
}

/// Represents `<expr> = <expr>` in a DML SET operation.  Note that in this case, `=` is representing
/// an assignment operation and *not* the equality operator.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Assignment {
    pub target: Box<Expr>,
    pub value: Box<Expr>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Remove {
    pub target: Box<Expr>,
}

#[derive(Visit, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Delete {}

/// `ON CONFLICT <expr> <conflict_action>`
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OnConflict {
    pub expr: Box<Expr>,
    #[visit(skip)]
    pub conflict_action: ConflictAction,
}

/// `CONFLICT_ACTION <action>`
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ConflictAction {
    DoNothing,
}

// Evaluation order
// WITH,
// FROM,
// LET,
// WHERE,
// GROUP BY,
// HAVING,
// LETTING (which is special to PartiQL),
// ORDER BY,
// LIMIT / OFFSET
// SELECT (or SELECT VALUE or PIVOT, which are both special to ion PartiQL).

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct TopLevelQuery {
    pub with: Option<AstNode<WithClause>>,
    pub query: AstNode<Query>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Query {
    pub set: AstNode<QuerySet>,
    pub order_by: Option<Box<AstNode<OrderByExpr>>>,
    pub limit_offset: Option<Box<AstNode<LimitOffsetClause>>>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct WithClause {
    #[visit(skip)]
    pub recursive: bool,
    pub withs: Vec<AstNode<WithElement>>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct WithElement {
    #[visit(skip)]
    pub query_name: SymbolPrimitive,
    #[visit(skip)]
    pub columns: Option<Vec<SymbolPrimitive>>,
    pub subquery: AstNode<Expr>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum QuerySet {
    BagOp(Box<AstNode<BagOpExpr>>),
    Select(Box<AstNode<Select>>),
    Expr(Box<Expr>),
    Values(Vec<Box<Expr>>),
    Table(QueryTable),
}

#[derive(Visit, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct BagOpExpr {
    #[visit(skip)]
    pub bag_op: BagOperator,
    #[visit(skip)]
    pub setq: Option<SetQuantifier>,
    pub lhs: Box<AstNode<Query>>,
    pub rhs: Box<AstNode<Query>>,
}

/// A chain such as `q UNION r UNION s` nests to the left, so its left operands are cloned in a
/// loop: a long chain takes no more stack than a short one.
impl Clone for BagOpExpr {
    fn clone(&self) -> Self {
        let (mut first, mut chain) = (&self.lhs, vec![]);
        while let QuerySet::BagOp(link) = &first.node.set.node {
            chain.push((first, link));
            first = &link.node.lhs;
        }
        let mut lhs = first.clone();
        for (query, link) in chain.into_iter().rev() {
            let set = QuerySet::BagOp(Box::new(AstNode {
                id: link.id,
                node: link.node.with_lhs(lhs),
            }));
            lhs = Box::new(AstNode {
                id: query.id,
                node: Query {
                    set: AstNode {
                        id: query.node.set.id,
                        node: set,
                    },
                    order_by: query.node.order_by.clone(),
                    limit_offset: query.node.limit_offset.clone(),
                },
            });
        }
        self.with_lhs(lhs)
    }
}

impl BagOpExpr {
    /// This operator with its right operand cloned and `lhs` as the left one.
    fn with_lhs(&self, lhs: Box<AstNode<Query>>) -> Self {
        BagOpExpr {
            bag_op: self.bag_op.clone(),
            setq: self.setq.clone(),
            lhs,
            rhs: self.rhs.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum BagOperator {
    Union,
    Except,
    Intersect,
    OuterUnion,
    OuterExcept,
    OuterIntersect,
}

/// Indicates if a set should be reduced to its distinct elements or not.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum SetQuantifier {
    All,
    Distinct,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Select {
    pub project: AstNode<Projection>,
    pub exclude: Option<AstNode<Exclusion>>,
    pub from: Option<AstNode<FromClause>>,
    pub from_let: Option<AstNode<Let>>,
    pub where_clause: Option<Box<AstNode<WhereClause>>>,
    pub group_by: Option<Box<AstNode<GroupByExpr>>>,
    pub having: Option<Box<AstNode<HavingClause>>>,
}

#[derive(Visit, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct QueryTable {
    #[visit(skip)]
    pub table_name: SymbolPrimitive,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Projection {
    pub kind: ProjectionKind,
    #[visit(skip)]
    pub setq: Option<SetQuantifier>,
}

/// Indicates the type of projection in a SFW query.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ProjectionKind {
    #[visit(skip)]
    ProjectStar,
    ProjectList(Vec<AstNode<ProjectItem>>),
    ProjectPivot(ProjectPivot),
    ProjectValue(Box<Expr>),
}

/// An item to be projected in a `SELECT`-list.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ProjectItem {
    /// For `.*` in SELECT list
    ProjectAll(ProjectAll), // TODO remove this?
    /// For `<expr> [AS <id>]`
    ProjectExpr(ProjectExpr),
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ProjectPivot {
    pub key: Box<Expr>,
    pub value: Box<Expr>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ProjectAll {
    pub expr: Box<Expr>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ProjectExpr {
    pub expr: Box<Expr>,
    #[visit(skip)]
    pub as_alias: Option<SymbolPrimitive>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Exclusion {
    pub items: Vec<AstNode<ExcludePath>>,
}

/// The expressions that can result in values.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum Expr {
    Lit(AstNode<Lit>),
    /// Variable reference
    VarRef(AstNode<VarRef>),
    /// Binary operator
    BinOp(AstNode<BinOp>),
    /// Unary operators
    UniOp(AstNode<UniOp>),
    /// Comparison operators
    Like(AstNode<Like>),
    Between(AstNode<Between>),
    In(AstNode<In>),
    /// `<period> OVERLAPS <period>`
    Overlaps(AstNode<Overlaps>),
    /// `<expr> IS [NOT] <type>`, e.g. `x IS DATE` or `x IS NOT MAP<STRING, INT>`
    IsType(AstNode<IsType>),
    Case(AstNode<Case>),
    /// Constructors
    Struct(AstNode<Struct>),
    Bag(AstNode<Bag>),
    List(AstNode<List>),
    /// `MAP { <key>: <value>, ... }`
    Map(AstNode<Map>),
    /// Other expression types
    Path(AstNode<Path>),
    Call(AstNode<Call>),
    CallAgg(AstNode<CallAgg>),
    /// A window function, `<call> [RESPECT | IGNORE NULLS] OVER <window>`
    WindowCall(AstNode<WindowCall>),
    /// <expr> MATCH <graph_pattern>
    GraphMatch(Box<AstNode<GraphMatch>>),
    /// A graph element function or predicate, such as `ELEMENT_ID(x)` or `x IS LABELED L`
    GraphElementCall(AstNode<GraphElementCall>),
    /// A JSON operator, such as `JSON(text WITH UNIQUE KEYS)` (EXPERIMENTAL)
    Json(AstNode<JsonExpr>),

    /// Query, e.g. `UNION` | `EXCEPT` | `INTERSECT` | `SELECT` and their parts.
    Query(AstNode<Query>),

    /// Indicates an error occurred during query processing; The exact error details are out of band of the AST
    #[visit(skip)]
    Error,
}

impl IdAnnotated<NodeId> for Expr {
    fn id(&self) -> NodeId {
        match self {
            Expr::Lit(l) => l.id(),
            Expr::VarRef(v) => v.id(),
            Expr::BinOp(b) => b.id(),
            Expr::UniOp(u) => u.id(),
            Expr::Like(l) => l.id(),
            Expr::Between(l) => l.id(),
            Expr::In(l) => l.id(),
            Expr::Overlaps(o) => o.id(),
            Expr::IsType(l) => l.id(),
            Expr::Case(c) => c.id(),
            Expr::Struct(s) => s.id(),
            Expr::Bag(b) => b.id(),
            Expr::List(l) => l.id(),
            Expr::Map(m) => m.id(),
            Expr::Path(p) => p.id(),
            Expr::Call(c) => c.id(),
            Expr::CallAgg(c) => c.id(),
            Expr::WindowCall(w) => w.id(),
            Expr::GraphMatch(g) => g.id(),
            Expr::GraphElementCall(g) => g.id(),
            Expr::Json(j) => j.id(),
            Expr::Query(q) => q.id(),
            Expr::Error => unreachable!(),
        }
    }
}

/// `Lit` is mostly inspired by SQL-92 Literals standard and `PartiQL` specification.
/// See section 5.3 in the following:
/// <https://www.contrib.andrew.cmu.edu/~shadow/sql/sql1992.txt>
/// and Section 2 of the following (Figure 1: BNF Grammar for `PartiQL` Values):
/// <https://partiql.org/assets/PartiQL-Specification.pdf>
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[visit(skip_recurse)]
#[non_exhaustive]
pub enum Lit {
    #[visit(skip)]
    Null,
    #[visit(skip)]
    Missing,
    #[visit(skip)]
    Int8Lit(i8),
    #[visit(skip)]
    Int16Lit(i16),
    #[visit(skip)]
    Int32Lit(i32),
    #[visit(skip)]
    Int64Lit(i64),
    #[visit(skip)]
    DecimalLit(RustDecimal),
    #[visit(skip)]
    NumericLit(RustDecimal),
    #[visit(skip)]
    RealLit(f32),
    #[visit(skip)]
    FloatLit(f32),
    #[visit(skip)]
    DoubleLit(f64),
    #[visit(skip)]
    BoolLit(bool),
    #[visit(skip)]
    EmbeddedDocLit(String, Type),
    #[visit(skip)]
    CharStringLit(String),
    #[visit(skip)]
    NationalCharStringLit(String),
    #[visit(skip)]
    BitStringLit(String),
    #[visit(skip)]
    HexStringLit(String),
    #[visit(skip)]
    StructLit(AstNode<StructLit>),
    #[visit(skip)]
    BagLit(AstNode<BagLit>),
    #[visit(skip)]
    ListLit(AstNode<ListLit>),
    /// E.g. `TIME WITH TIME ZONE` in `SELECT TIME WITH TIME ZONE '12:00' FROM ...`;
    /// an interval literal such as `INTERVAL '1-2' YEAR TO MONTH` is a `TypedLit` of
    /// [`Type::IntervalType`]
    #[visit(skip)]
    TypedLit(String, Type),
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct LitField {
    pub first: String,
    pub second: AstNode<Lit>,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct StructLit {
    pub fields: Vec<LitField>,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct BagLit {
    pub values: Vec<Lit>,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ListLit {
    pub values: Vec<Lit>,
    /// How the list is written: `[a, b]` or `(a, b)`.
    #[cfg_attr(feature = "serde", serde(default))]
    pub kind: ListKind,
}

/// How a list ([`List`], [`ListLit`]) is written: as an array constructor `[a, b]` or as a row
/// value `(a, b)`. Both are lists; a SELECT list compared with an array constructor is coerced
/// to a row value, and one compared with a row value to a scalar.
///
/// A row shares the list nodes on purpose: lowering and evaluation treat both the same, so a
/// consumer that matches [`Expr::List`] keeps working, and only one that must tell them apart
/// (typing a comparison, printing) reads the kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ListKind {
    /// `[a, b]`, and a list not written in the query.
    #[default]
    Array,
    /// `(a, b)` (`(a,)` for one value). A row has at least one value: the parser makes none
    /// empty, and the pretty printer prints an empty one as the array `[]`.
    Row,
}

#[derive(Visit, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct VarRef {
    #[visit(skip)]
    pub name: SymbolPrimitive,
    #[visit(skip)]
    pub qualifier: ScopeQualifier,
}

/// Indicates scope search order when resolving variables.
/// Has no effect except within `FROM` sources.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ScopeQualifier {
    /// The variable was *NOT* prefixed with `@`.
    /// Resolve the variable by looking first in the database environment, then in the 'lexical' scope.
    Unqualified,
    /// The variable *WAS* prefixed with `@`.
    /// Resolve the variable by looking first in the 'lexical' scope, then in the database environment.
    Qualified,
}

/// A binary operator.
///
/// A chain such as `a + b + c` nests to the left, so `BinOp` is cloned, visited and dropped with a
/// loop over its left operands: a long chain takes no more stack than a short one. That holds for a
/// tree built without the parser too. `==` and `{:?}` are derived, and recurse on each operand.
#[derive(Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct BinOp {
    pub kind: BinOpKind,
    pub lhs: Box<Expr>,
    pub rhs: Box<Expr>,
}

impl Drop for BinOp {
    fn drop(&mut self) {
        while let Expr::BinOp(link) = &mut *self.lhs {
            let leaf = Expr::Lit(AstNode {
                id: link.id,
                node: Lit::Null,
            });
            *self.lhs = replace(&mut *link.node.lhs, leaf);
        }
    }
}

impl Clone for BinOp {
    fn clone(&self) -> Self {
        let (mut first, mut chain) = (&self.lhs, vec![]);
        while let Expr::BinOp(link) = &**first {
            chain.push(link);
            first = &link.node.lhs;
        }
        let mut lhs = first.clone();
        while let Some(link) = chain.pop() {
            lhs = Box::new(Expr::BinOp(AstNode {
                id: link.id,
                node: link.node.with_lhs(lhs),
            }));
        }
        self.with_lhs(lhs)
    }
}

impl BinOp {
    /// This operator with its right operand cloned and `lhs` as the left one.
    fn with_lhs(&self, lhs: Box<Expr>) -> Self {
        BinOp {
            kind: self.kind.clone(),
            lhs,
            rhs: self.rhs.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum BinOpKind {
    // Arithmetic
    Add,
    Div,
    Exp,
    Mod,
    Mul,
    Sub,
    // Logical
    And,
    Or,
    // String
    Concat,
    /// `&`, at the level of `||`, left-associative. The variant names the operator, not a
    /// meaning: PartiQL does not define what `&` means, so that is left to operator resolution.
    Ampersand,
    // Comparison
    Eq,
    Gt,
    Gte,
    Lt,
    Lte,
    Ne,
    Is,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct UniOp {
    #[visit(skip)]
    pub kind: UniOpKind,
    pub expr: Box<Expr>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum UniOpKind {
    Pos,
    Neg,
    Not,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Like {
    pub value: Box<Expr>,
    pub pattern: Box<Expr>,
    pub escape: Option<Box<Expr>>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Between {
    pub value: Box<Expr>,
    pub from: Box<Expr>,
    pub to: Box<Expr>,
}

/// The `OVERLAPS` predicate, `<lhs> OVERLAPS <rhs>`, e.g. `(d1, d2) OVERLAPS (d3, d4)`. Each
/// side is a period, written as any expression (a pair, a list or a bag); it is a predicate of
/// its own, like `Between`, so that lowering can treat its operands as periods rather than as
/// scalar values.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Overlaps {
    pub lhs: Box<Expr>,
    pub rhs: Box<Expr>,
}

/// A JSON operator (EXPERIMENTAL). There is one variant per operator.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum JsonExpr {
    /// `JSON(text [FORMAT JSON] [WITH | WITHOUT UNIQUE [KEYS]])`
    Parse(JsonParse),
    /// `JSON_VALUE(...)`
    Value(JsonValue),
    /// `JSON_QUERY(...)`
    Query(JsonQuery),
    /// `JSON_EXISTS(...)`
    Exists(JsonExists),
}

/// `JSON(text [FORMAT JSON] [WITH | WITHOUT UNIQUE [KEYS]])`, SQL:2023's `<JSON parse>`
/// (Subclause 6.40), which parses JSON text into a value of type JSON (EXPERIMENTAL).
///
/// `FORMAT JSON` is not kept: it is the default and only format.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct JsonParse {
    /// The JSON text.
    pub input: Box<Expr>,
    /// `true` for `WITH UNIQUE [KEYS]`; `false` for `WITHOUT UNIQUE [KEYS]` or no clause.
    #[visit(skip)]
    pub unique_keys: bool,
}

impl JsonParse {
    /// `JSON(input)`, with `WITH UNIQUE KEYS` when `unique_keys` is `true`.
    pub fn new(input: Box<Expr>, unique_keys: bool) -> Self {
        Self { input, unique_keys }
    }
}

/// The input, path and `PASSING` clause that `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` share,
/// SQL:2023's `<JSON API common syntax>` (Subclause 10.14) (EXPERIMENTAL).
///
/// `input FORMAT JSON` is kept, though it changes nothing: JSON is the only format.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct JsonApiCommon {
    /// The context item: a string of JSON text, or a value of type JSON.
    pub input: Box<Expr>,
    /// `true` for `input FORMAT JSON`.
    #[visit(skip)]
    pub input_format_json: bool,
    /// The path, the text of a string literal with its escapes decoded.
    #[visit(skip)]
    pub path: String,
    /// The `PASSING` arguments, in order.
    pub passing: Vec<JsonPassing>,
}

impl JsonApiCommon {
    /// `input, 'path'`, with no `FORMAT JSON` and no `PASSING` clause.
    pub fn new(input: Box<Expr>, path: String) -> Self {
        Self {
            input,
            input_format_json: false,
            path,
            passing: vec![],
        }
    }
}

/// One `PASSING` argument, `value [FORMAT JSON] AS name` (EXPERIMENTAL).
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct JsonPassing {
    pub value: Box<Expr>,
    /// `true` for `value FORMAT JSON`: a string value is JSON text.
    #[visit(skip)]
    pub format_json: bool,
    /// The name, which binds the path variable `$name` spelled exactly the same, quoted or not.
    #[visit(skip)]
    pub name: SymbolPrimitive,
}

impl JsonPassing {
    /// `value [FORMAT JSON] AS name`.
    pub fn new(value: Box<Expr>, format_json: bool, name: SymbolPrimitive) -> Self {
        Self {
            value,
            format_json,
            name,
        }
    }
}

/// A behavior of `JSON_VALUE`, before `ON EMPTY` or `ON ERROR` (EXPERIMENTAL).
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum JsonValueBehavior {
    /// `ERROR`
    #[visit(skip)]
    Error,
    /// `NULL`
    #[visit(skip)]
    Null,
    /// `DEFAULT expr`
    Default(Box<Expr>),
}

/// A behavior of `JSON_QUERY`, before `ON EMPTY` or `ON ERROR` (EXPERIMENTAL).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum JsonQueryBehavior {
    /// `ERROR`
    Error,
    /// `NULL`
    Null,
    /// `EMPTY ARRAY`
    EmptyArray,
    /// `EMPTY OBJECT`
    EmptyObject,
}

/// The behavior of `JSON_EXISTS` before `ON ERROR` (EXPERIMENTAL).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum JsonExistsBehavior {
    /// `TRUE`
    True,
    /// `FALSE`
    False,
    /// `UNKNOWN`
    Unknown,
    /// `ERROR`
    Error,
}

/// The wrapper clause of `JSON_QUERY` (EXPERIMENTAL). `ARRAY` is not kept: it changes nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum JsonWrapper {
    /// `WITHOUT [ARRAY] WRAPPER`
    Without,
    /// `WITH CONDITIONAL [ARRAY] WRAPPER`
    Conditional,
    /// `WITH [UNCONDITIONAL] [ARRAY] WRAPPER`
    Unconditional,
}

/// The quotes clause of `JSON_QUERY` (EXPERIMENTAL). `ON SCALAR STRING` is not kept: it changes
/// nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum JsonQuotes {
    /// `KEEP QUOTES [ON SCALAR STRING]`
    Keep,
    /// `OMIT QUOTES [ON SCALAR STRING]`
    Omit,
}

/// `JSON_VALUE(common [RETURNING type] [behavior ON EMPTY] [behavior ON ERROR])`, SQL:2023's
/// `<JSON value function>` (Subclause 6.28), which reads an SQL/JSON scalar as an SQL value
/// (EXPERIMENTAL).
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct JsonValue {
    pub common: JsonApiCommon,
    #[visit(skip)]
    pub returning: Option<Type>,
    pub on_empty: Option<JsonValueBehavior>,
    pub on_error: Option<JsonValueBehavior>,
}

impl JsonValue {
    /// `JSON_VALUE(common)`, with no other clause.
    pub fn new(common: JsonApiCommon) -> Self {
        Self {
            common,
            returning: None,
            on_empty: None,
            on_error: None,
        }
    }
}

/// `JSON_QUERY(common [RETURNING type [FORMAT JSON]] [wrapper] [quotes] [behavior ON EMPTY]
/// [behavior ON ERROR])`, SQL:2023's `<JSON query>` (Subclause 6.35), which reads an SQL/JSON
/// item (EXPERIMENTAL).
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct JsonQuery {
    pub common: JsonApiCommon,
    #[visit(skip)]
    pub returning: Option<Type>,
    /// `true` for `RETURNING type FORMAT JSON`.
    #[visit(skip)]
    pub returning_format_json: bool,
    #[visit(skip)]
    pub wrapper: Option<JsonWrapper>,
    #[visit(skip)]
    pub quotes: Option<JsonQuotes>,
    #[visit(skip)]
    pub on_empty: Option<JsonQueryBehavior>,
    #[visit(skip)]
    pub on_error: Option<JsonQueryBehavior>,
}

impl JsonQuery {
    /// `JSON_QUERY(common)`, with no other clause.
    pub fn new(common: JsonApiCommon) -> Self {
        Self {
            common,
            returning: None,
            returning_format_json: false,
            wrapper: None,
            quotes: None,
            on_empty: None,
            on_error: None,
        }
    }
}

/// `JSON_EXISTS(common [behavior ON ERROR])`, SQL:2023's `<JSON exists predicate>` (Subclause
/// 8.23), which tests whether a path finds an item (EXPERIMENTAL).
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct JsonExists {
    pub common: JsonApiCommon,
    #[visit(skip)]
    pub on_error: Option<JsonExistsBehavior>,
}

impl JsonExists {
    /// `JSON_EXISTS(common)`, with no `ON ERROR` clause.
    pub fn new(common: JsonApiCommon) -> Self {
        Self {
            common,
            on_error: None,
        }
    }
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct In {
    pub lhs: Box<Expr>,
    pub rhs: Box<Expr>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum Case {
    /// CASE <expr> [ WHEN <expr> THEN <expr> ]... [ ELSE <expr> ] END
    SimpleCase(SimpleCase),
    /// CASE [ WHEN <expr> THEN <expr> ]... [ ELSE <expr> ] END
    SearchedCase(SearchedCase),
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct SimpleCase {
    pub expr: Box<Expr>,
    pub cases: Vec<ExprPair>,
    pub default: Option<Box<Expr>>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct SearchedCase {
    pub cases: Vec<ExprPair>,
    pub default: Option<Box<Expr>>,
}

/// A generic pair of expressions. Used in the `pub struct`, `searched_case`
/// and `simple_case` expr variants above.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ExprPair {
    pub first: Box<Expr>,
    pub second: Box<Expr>,
}

/// `<value> IS [NOT] <ty>`, a type test; `not` marks `IS NOT`
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct IsType {
    pub value: Box<Expr>,
    #[visit(skip)]
    pub ty: Type,
    /// `IS NOT <ty>`
    #[visit(skip)]
    pub not: bool,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Struct {
    pub fields: Vec<ExprPair>,
}

/// A map constructor, `MAP { <key>: <value>, ... }`; unlike a struct, its keys need not be strings
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Map {
    pub entries: Vec<ExprPair>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Bag {
    pub values: Vec<Box<Expr>>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct List {
    pub values: Vec<Box<Expr>>,
    /// How the list is written: `[a, b]` or `(a, b)`.
    #[visit(skip)]
    #[cfg_attr(feature = "serde", serde(default))]
    pub kind: ListKind,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct CallAgg {
    #[visit(skip)]
    pub func_name: SymbolPrimitive,
    pub args: Vec<AstNode<CallArg>>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Call {
    #[visit(skip)]
    pub func_name: SymbolPrimitive,
    pub args: Vec<AstNode<CallArg>>,
}

/// A window function call, `<call> [RESPECT | IGNORE NULLS] OVER <window>`, e.g.
/// `LAG(a, 1) IGNORE NULLS OVER (PARTITION BY b ORDER BY c)` or `SUM(a) OVER (ORDER BY b)`.
/// `call` is any call ([`WindowFunction::Call`]) or aggregation call
/// ([`WindowFunction::CallAgg`]); which names are window functions is left to planning. The
/// parser checks the forms SQL gives some of them: `RANK()`, `DENSE_RANK()`, `PERCENT_RANK()`,
/// `CUME_DIST()` and `ROW_NUMBER()` take no arguments, `LEAD`/`LAG(<expr> [, <offset>
/// [, <default>]])` a non-negative integer literal offset, and only `LEAD`, `LAG`,
/// `FIRST_VALUE`, `LAST_VALUE` and `NTH_VALUE` take a null treatment. It does not check that
/// an aggregation call with `DISTINCT` has a window without `ORDER BY` (SQL:2023 6.10); that
/// is left to planning, which does not plan aggregation calls as window functions yet.
///
/// `call` names the window function; it is not a scalar function call or an aggregation,
/// though a visitor's `enter_call` or `enter_call_agg` sees it as one (inside
/// `enter_window_call`). A pass that resolves function names should handle `WindowCall` before
/// descending into it.
///
/// `#[non_exhaustive]`, so that fields can be added; build one with [`WindowCall::new`].
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct WindowCall {
    pub call: WindowFunction,
    #[visit(skip)]
    pub null_treatment: Option<NullTreatment>,
    pub window: WindowNameOrSpec,
}

impl WindowCall {
    /// `call` is a [`WindowFunction`], or an `AstNode<Call>` or `AstNode<CallAgg>` for one.
    pub fn new(
        call: impl Into<WindowFunction>,
        null_treatment: Option<NullTreatment>,
        window: WindowNameOrSpec,
    ) -> Self {
        Self {
            call: call.into(),
            null_treatment,
            window,
        }
    }
}

/// The function of a [`WindowCall`]: a call (`RANK()`, `LAG(a)`, `NTILE(4)`, ...) or an
/// aggregation call (`SUM(a)`, `COUNT(*)`, ...).
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum WindowFunction {
    Call(AstNode<Call>),
    CallAgg(AstNode<CallAgg>),
}

impl WindowFunction {
    /// The function's name as written.
    pub fn func_name(&self) -> &SymbolPrimitive {
        match self {
            WindowFunction::Call(c) => &c.node.func_name,
            WindowFunction::CallAgg(c) => &c.node.func_name,
        }
    }

    /// The function's arguments.
    pub fn args(&self) -> &[AstNode<CallArg>] {
        match self {
            WindowFunction::Call(c) => &c.node.args,
            WindowFunction::CallAgg(c) => &c.node.args,
        }
    }
}

impl From<AstNode<Call>> for WindowFunction {
    fn from(call: AstNode<Call>) -> Self {
        WindowFunction::Call(call)
    }
}

impl From<AstNode<CallAgg>> for WindowFunction {
    fn from(call: AstNode<CallAgg>) -> Self {
        WindowFunction::CallAgg(call)
    }
}

/// `RESPECT NULLS` or `IGNORE NULLS` of a `LEAD`, `LAG`, `FIRST_VALUE`, `LAST_VALUE` or
/// `NTH_VALUE` window function
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum NullTreatment {
    RespectNulls,
    IgnoreNulls,
}

/// The window of a window function: a window name (`OVER w`) or an in-line specification
/// (`OVER (...)`)
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum WindowNameOrSpec {
    #[visit(skip)]
    Name(SymbolPrimitive),
    Spec(AstNode<WindowSpec>),
}

/// A window specification, `( [<existing window name>] [PARTITION BY <expr>, ...] [ORDER BY ...] )`
///
/// `#[non_exhaustive]`, so that fields (e.g. a window frame) can be added; build one with
/// [`WindowSpec::new`].
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct WindowSpec {
    #[visit(skip)]
    pub existing_name: Option<SymbolPrimitive>,
    pub partition_by: Vec<Box<Expr>>,
    pub order_by: Option<Box<AstNode<OrderByExpr>>>,
}

impl WindowSpec {
    pub fn new(
        existing_name: Option<SymbolPrimitive>,
        partition_by: Vec<Box<Expr>>,
        order_by: Option<Box<AstNode<OrderByExpr>>>,
    ) -> Self {
        Self {
            existing_name,
            partition_by,
            order_by,
        }
    }
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum CallArg {
    /// `*` used as an argument to a function call (e.g., in `count(*)`)
    #[visit(skip)]
    Star(),
    /// positional argument to a function call (e.g., all arguments in `foo(1, 'a', 3)`)
    Positional(Box<Expr>),
    /// E.g. `INT` in `foo(INT)`
    #[visit(skip)]
    PositionalType(Type),
    /// named argument to a function call (e.g., the `"from" : 2` in `substring(a, "from":2)`
    Named(CallArgNamed),
    /// E.g. `AS: VARCHAR` in `CAST('abc' AS VARCHAR)`
    NamedType(CallArgNamedType),
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct CallArgNamed {
    #[visit(skip)]
    pub name: SymbolPrimitive,
    pub value: Box<Expr>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct CallArgNamedType {
    #[visit(skip)]
    pub name: SymbolPrimitive,
    #[visit(skip)]
    pub ty: Type,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Path {
    pub root: Box<Expr>,
    pub steps: Vec<PathStep>,
}

/// A "step" within a path expression; that is the components of the expression following the root.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum PathStep {
    PathProject(PathExpr),
    PathIndex(PathExpr),
    #[visit(skip)]
    PathForEach,
    #[visit(skip)]
    PathUnpivot,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct PathExpr {
    pub index: Box<Expr>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ExcludePath {
    pub root: AstNode<VarRef>,
    pub steps: Vec<ExcludePathStep>,
}

/// A "step" within an exclude path; that is the components of the exclude path following the root.
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ExcludePathStep {
    #[visit(skip)]
    PathProject(AstNode<SymbolPrimitive>),
    #[visit(skip)]
    PathIndex(AstNode<Lit>),
    #[visit(skip)]
    PathForEach,
    #[visit(skip)]
    PathUnpivot,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Let {
    /// A list of LET bindings
    pub let_bindings: Vec<LetBinding>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct LetBinding {
    pub expr: Box<Expr>,
    #[visit(skip)]
    pub as_alias: SymbolPrimitive,
}

/// FROM clause of an SFW query
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct FromClause {
    pub source: FromSource,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum FromSource {
    FromLet(AstNode<FromLet>),
    /// <from_source> JOIN \[INNER | LEFT | RIGHT | FULL\] <from_source> ON <expr>
    Join(AstNode<Join>),
}

impl IdAnnotated<NodeId> for FromSource {
    fn id(&self) -> NodeId {
        match self {
            Self::FromLet(node) => node.id,
            Self::Join(node) => node.id,
        }
    }
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct WhereClause {
    pub expr: Box<Expr>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct HavingClause {
    pub expr: Box<Expr>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct FromLet {
    pub expr: Box<Expr>,
    #[visit(skip)]
    pub kind: FromLetKind,
    #[visit(skip)]
    pub as_alias: Option<SymbolPrimitive>,
    #[visit(skip)]
    pub at_alias: Option<SymbolPrimitive>,
    #[visit(skip)]
    pub by_alias: Option<SymbolPrimitive>,
}

/// Indicates the type of `FromLet`, see the following for more details:
/// https:///github.com/partiql/partiql-lang-kotlin/issues/242
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum FromLetKind {
    Scan,
    Unpivot,
    GraphTable,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Join {
    #[visit(skip)]
    pub kind: JoinKind,
    pub left: Box<FromSource>,
    pub right: Box<FromSource>,
    pub predicate: Option<AstNode<JoinSpec>>,
}

/// Indicates the logical type of join.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum JoinSpec {
    On(Box<Expr>),
    Using(Vec<Path>),
    #[visit(skip)]
    Natural,
}

/// GROUP BY <`grouping_strategy`> <`group_key`>[, <`group_key`>]... \[AS <symbol>\]
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct GroupByExpr {
    #[visit(skip)]
    pub strategy: Option<GroupingStrategy>,
    pub keys: Vec<AstNode<GroupKey>>,
    #[visit(skip)]
    pub group_as_alias: Option<SymbolPrimitive>,
}

/// Desired grouping qualifier:  ALL or PARTIAL.  Note: the `group_` prefix is
/// needed to avoid naming clashes.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum GroupingStrategy {
    GroupFull,
    GroupPartial,
}

/// <expr> [AS <symbol>]
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct GroupKey {
    pub expr: Box<Expr>,
    #[visit(skip)]
    pub as_alias: Option<SymbolPrimitive>,
}

/// ORDER BY <`sort_spec`>...
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OrderByExpr {
    pub sort_specs: Vec<AstNode<SortSpec>>,
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct LimitOffsetClause {
    pub limit: Option<Box<Expr>>,
    pub offset: Option<Box<Expr>>,
}

/// <expr> [ASC | DESC] ?
#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct SortSpec {
    pub expr: Box<Expr>,
    #[visit(skip)]
    pub ordering_spec: Option<OrderingSpec>,
    #[visit(skip)]
    pub null_ordering_spec: Option<NullOrderingSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum OrderingSpec {
    Asc,
    Desc,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum NullOrderingSpec {
    First,
    Last,
}

/// Represents all possible `PartiQL` data types.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum Type {
    NullType,
    BooleanType,
    Integer2Type,
    Integer4Type,
    Integer8Type,
    DecimalType,
    NumericType,
    RealType,
    DoublePrecisionType,
    TimestampType,
    /// `CHAR [(<length>)]` or `CHARACTER [(<length>)]`; `None` when no length is written. It
    /// pretty-prints as `CHAR [(<length>)]`, which parses back to it as a cast form's target, a
    /// named argument of any call, after IS and as a MAP key or value type, the positions the
    /// parser builds it in.
    CharacterType(Option<u32>),
    /// `VARCHAR [(<length>)]`, `CHAR VARYING [(<length>)]` or `CHARACTER VARYING [(<length>)]`,
    /// one shape for every spelling; `None` when no length is written. It pretty-prints as
    /// `CHARACTER VARYING [(<length>)]`, which parses back to it as a cast form's target, a named
    /// argument of any call and a MAP key or value type, and as `VARCHAR [(<length>)]` after IS, where
    /// two words read as a type and an alias. (A positional type argument takes no two-word
    /// type.)
    CharacterVaryingType(Option<u32>),
    MissingType,
    StringType,
    SymbolType,
    BlobType,
    ClobType,
    DateType,
    TimeType,
    ZonedTimestampType,
    StructType,
    TupleType,
    ListType,
    BagType,
    AnyType,
    /// `INTERVAL <qualifier>`, e.g. `INTERVAL DAY TO SECOND(3)`
    IntervalType(IntervalQualifier),
    /// `MAP<key, value>`
    MapType(Box<Type>, Box<Type>),

    CustomType(CustomType),
}

/// The `<interval qualifier>` of an interval type or literal (SQL:2023 10.1),
/// e.g. `DAY(2)`, `SECOND(2, 3)` or `HOUR TO SECOND(3)`. A single field's
/// `fractional_precision` is only set together with its `precision`, and a range's
/// `end_fractional_precision` only when its `end` is `SECOND`. The parser accepts a leading
/// precision of 1 to 9 and a fractional seconds precision of 0 to 9, and builds no other
/// qualifier. Built by hand, a `fractional_precision` without a `precision` pretty-prints with
/// SQL's default leading precision, 2 (`SECOND(2, 3)`), and a fractional precision on a field
/// other than `SECOND` is printed as given, as text that does not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum IntervalQualifier {
    /// A single field: `<field> [(<precision>)]`, or `SECOND [(<precision> [, <fractional precision>])]`
    Single {
        field: DatetimeField,
        precision: Option<u32>,
        fractional_precision: Option<u32>,
    },
    /// `<start field> [(<precision>)] TO <end field>`, where an end field of `SECOND` may have
    /// a fractional precision: `SECOND [(<fractional precision>)]`
    Range {
        start: DatetimeField,
        start_precision: Option<u32>,
        end: DatetimeField,
        end_fractional_precision: Option<u32>,
    },
}

/// A datetime field of an interval qualifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum DatetimeField {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum CustomTypeParam {
    /// E.g. `2` in `VARCHAR(2)`
    Lit(Lit),
    /// E.g. `INT` in `FooType(INT)`
    Type(Type),
}

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum CustomTypePart {
    /// E.g. any of `WITH`, `TIME`, and`ZONE` in `TIME(20) WITH TIME ZONE`
    Name(SymbolPrimitive),
    /// E.g. `TIME(20) in `TIME(20) WITH TIME ZONE`
    Parameterized(SymbolPrimitive, Vec<CustomTypeParam>),
}

#[derive(Visit, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct CustomType {
    #[visit(skip)]
    pub parts: Vec<CustomTypePart>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct SymbolPrimitive {
    pub value: String,
    pub case: CaseSensitivity,
}

/// Is used to determine if variable lookup should be case-sensitive or not.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum CaseSensitivity {
    CaseSensitive,
    CaseInsensitive,
}
