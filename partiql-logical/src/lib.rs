#![deny(rust_2018_idioms)]
#![deny(clippy::all)]

//! A `PartiQL` logical plan.
//!
//! This module contains the structures for a `PartiQL` logical plan. Three main entities in the
//! module are [`LogicalPlan`], [`BindingsOp`], and [`ValueExpr`].
//! `LogicalPlan` represents a graph based logical plan. `BindingsOp` represent operations that
//! operate on binding tuples and `ValueExpr` represents `PartiQL` expressions that produce `PartiQL`
//! values; all as specified in [PartiQL Specification 2019](https://partiql.org/assets/PartiQL-Specification.pdf).
//!
//! Plan graph nodes are called _operators_ and edges are called _flows_ re-instating the fact that
//! the plan captures data flows for a given `PartiQL` statement.
//!

mod util;

pub mod graph;
mod json;
mod property_graph;
mod size;

use ordered_float::OrderedFloat;
use partiql_common::catalog::ObjectId;
use partiql_common::quote::quoted_name;
use partiql_value::{BindingsName, DateTime, Interval};

pub use json::{
    cast_default, is_query_returning, today_utc, IntWidth, JsonApiExpr, JsonExistsExpr,
    JsonExistsOn, JsonPassingExpr, JsonPath, JsonPathPlan, JsonPlanError, JsonQueryExpr,
    JsonQueryOn, JsonQuotes, JsonValueExpr, JsonValueOn, JsonWrapper, SqlJsonType,
};
pub use property_graph::{EdgeEndDef, ElementTableDef, PropertyGraphDef};
/// # Examples
/// ```
/// use partiql_logical::{BinaryOp, BindingsOp, LogicalPlan, PathComponent, ProjectValue, Scan, ValueExpr, VarRefType};
/// use partiql_value::{BindingsName, Value};
///
/// // Plan for `SELECT VALUE 2*v.a FROM [{'a': 1}, {'a': 2}, {'a': 3}] AS v`
///
/// let mut p: LogicalPlan<BindingsOp> = LogicalPlan::new();
///
/// let from = p.add_operator(BindingsOp::Scan(Scan {
///     expr: ValueExpr::VarRef(BindingsName::CaseInsensitive("data".into()), VarRefType::Global),
///     as_key: "v".to_string(),
///     at_key: None,
/// }));
///
/// let va = ValueExpr::Path(
///     Box::new(ValueExpr::VarRef(BindingsName::CaseInsensitive(
///         "v".into(),
///     ), VarRefType::Local)),
///     vec![PathComponent::Key(BindingsName::CaseInsensitive("a".to_string().into()))],
/// );
///
/// let select_value = p.add_operator(BindingsOp::ProjectValue(ProjectValue {
///     expr: ValueExpr::BinaryExpr(
///         BinaryOp::Mul,
///         Box::new(va),
///         Box::new(ValueExpr::Lit(Box::new(Value::Integer(2).into()))),
///     ),
/// }));
///
/// let sink = p.add_operator(BindingsOp::Sink);
///
/// // Define the data flow as SCAN -> PROJECT_VALUE -> SINK
/// p.add_flow(from, select_value);
/// p.add_flow(select_value, sink);
///
/// assert_eq!(3, p.operators().len());
/// assert_eq!(2, p.flows().len());
/// ```
use rust_decimal::Decimal as RustDecimal;
use rustc_hash::FxHashMap;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use std::fmt::{Debug, Display, Formatter};
use std::mem::replace;

/// Represents a `PartiQL` logical plan.
#[derive(Debug, Clone, Eq, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct LogicalPlan<T>
where
    T: Default + Debug,
{
    nodes: Vec<T>,
    /// Third argument indicates the branch number into the outgoing node.
    edges: Vec<(OpId, OpId, u8)>,
}

impl<T> LogicalPlan<T>
where
    T: Default + Debug,
{
    /// Creates a new default logical plan.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a new operator to the plan.
    pub fn add_operator(&mut self, op: T) -> OpId {
        self.nodes.push(op);
        OpId(self.operator_count())
    }

    /// Adds a data flow to the plan.
    #[inline]
    pub fn add_flow(&mut self, src: OpId, dst: OpId) {
        assert!(src.index() <= self.operator_count());
        assert!(dst.index() <= self.operator_count());

        self.edges.push((src, dst, 0));
    }

    /// Adds a data flow with a branch number.
    #[inline]
    pub fn add_flow_with_branch_num(&mut self, src: OpId, dst: OpId, branch_num: u8) {
        assert!(src.index() <= self.operator_count());
        assert!(dst.index() <= self.operator_count());

        self.edges.push((src, dst, branch_num));
    }

    /// Extends the logical plan with the given data flows.
    /// #Examples:
    /// ```
    /// use partiql_logical::{BindingsOp, GroupBy, GroupingStrategy, LimitOffset, LogicalPlan, OrderBy};
    /// let mut p: LogicalPlan<BindingsOp> = LogicalPlan::new();
    ///
    /// let a = p.add_operator(BindingsOp::OrderBy(OrderBy{specs: vec![]}));
    /// let b = p.add_operator(BindingsOp::Sink);
    /// let c = p.add_operator(BindingsOp::LimitOffset(LimitOffset{limit:None, offset:None}));
    /// let d = p.add_operator(BindingsOp::GroupBy(GroupBy {
    ///     strategy: GroupingStrategy::GroupFull,
    ///     exprs: Default::default(),
    ///     aggregate_exprs: vec![],
    ///     group_as_alias: None,
    ///     group_as_names: vec![],
    /// }));
    ///
    /// p.add_flow(a, b);
    ///
    /// p.extend_with_flows(&[(a,c), (c, d)]);
    /// assert_eq!(3, p.flows().len());
    /// ```
    #[inline]
    pub fn extend_with_flows(&mut self, flows: &[(OpId, OpId)]) {
        flows.iter().for_each(|&(s, d)| self.add_flow(s, d));
    }

    #[inline]
    pub fn merge_plan(&mut self, other: Self) {
        let LogicalPlan { nodes, edges } = other;
        let mut mapping = FxHashMap::default();
        for (old_id, op) in nodes.into_iter().enumerate().map(|(i, n)| (OpId(i + 1), n)) {
            let new_id = self.add_operator(op);
            mapping.insert(old_id, new_id);
        }

        for (old1, old2, branch) in edges {
            let new1 = mapping[&old1];
            let new2 = mapping[&old2];
            self.edges.push((new1, new2, branch));
        }
    }

    /// Returns the number of operators in the plan.
    #[inline]
    #[must_use]
    pub fn operator_count(&self) -> usize {
        self.nodes.len()
    }

    /// Returns the operators of the plan.
    #[must_use]
    pub fn operators(&self) -> &Vec<T> {
        &self.nodes
    }

    /// Returns the operators of the plan with their `OpId`.
    pub fn operators_by_id(&self) -> impl Iterator<Item = (OpId, &T)> {
        self.nodes.iter().enumerate().map(|(i, n)| (OpId(i + 1), n))
    }

    /// Returns the data flows of the plan.
    #[must_use]
    pub fn flows(&self) -> &Vec<(OpId, OpId, u8)> {
        &self.edges
    }

    #[must_use]
    pub fn operator(&self, id: OpId) -> Option<&T> {
        self.nodes.get(id.0 - 1)
    }

    pub fn operator_as_mut(&mut self, id: OpId) -> Option<&mut T> {
        self.nodes.get_mut(id.0 - 1)
    }

    // TODO add DAG validation method.
}

/// Represents an operator identifier in a [`LogicalPlan`]
#[derive(Debug, Clone, Eq, PartialEq, Copy, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OpId(usize);

impl OpId {
    /// Returns operator's index
    #[must_use]
    pub fn index(&self) -> usize {
        self.0
    }
}

impl<T> Display for LogicalPlan<T>
where
    T: Default + Debug,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let flows = self.flows();
        writeln!(f, "LogicalPlan")?;
        writeln!(f, "---")?;
        for (s, d, _w) in flows {
            let src_node = self.operator(*s).expect("Unable to get the src operator");
            let dst_node = self.operator(*d).expect("Unable to get the dst operator");
            writeln!(f, ">>> [{src_node:?}] -> [{dst_node:?}]")?;
        }
        writeln!(f)
    }
}

/// Represents `PartiQL` binding operators; A `BindingOp` is an operator that operates on
/// binding tuples as specified by [PartiQL Specification 2019](https://partiql.org/assets/PartiQL-Specification.pdf).
#[derive(Debug, Clone, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum BindingsOp {
    Scan(Scan),
    Pivot(Pivot),
    Unpivot(Unpivot),
    Filter(Filter),
    OrderBy(OrderBy),
    LimitOffset(LimitOffset),
    Join(Join),
    BagOp(BagOp),
    Project(Project),
    ProjectAll(ProjectAllMode),
    ProjectValue(ProjectValue),
    ExprQuery(ExprQuery),
    Distinct,
    GroupBy(GroupBy),
    Having(Having),
    #[default]
    Sink,
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ProjectAllMode {
    /// Unwrap the outer alias when project *
    ///     (e.g., for `<< {'_1': {'a': 1, 'b': 2}} >>`, 'unwrap' the `'_1'` to project `a` and `b`)
    #[default]
    Unwrap,
    /// Do not unwrap an outer alias when project *
    ///     (e.g., for `<< {'a': 1, 'b': 2} >>`, project `a` and `b`)
    PassThrough,
}

/// [`Scan`] bridges from [`ValueExpr`]s to [`BindingsOp`]s.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Scan {
    pub expr: ValueExpr,
    pub as_key: String,
    pub at_key: Option<String>,
}

/// [`Pivot`] represents a PIVOT operator, e.g. `PIVOT sp.price AT sp."symbol` in
/// `PIVOT sp.price AT sp."symbol" FROM todaysStockPrices sp`. For `Pivot` operational semantics,
/// see section `6.2` of
/// [PartiQL Specification — August 1, 2019](https://partiql.org/assets/PartiQL-Specification.pdf).
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Pivot {
    pub key: ValueExpr,
    pub value: ValueExpr,
}

/// [`Unpivot`] bridges from [`ValueExpr`]s to [`BindingsOp`]s.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Unpivot {
    pub expr: ValueExpr,
    pub as_key: String,
    pub at_key: Option<String>,
}

/// [`Filter`] represents a filter operator, e.g. `WHERE a = 10` in `SELECT a FROM t WHERE a = 10`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Filter {
    pub expr: ValueExpr,
}

/// [`Having`] represents the having operator, e.g. `HAVING a = 10` in `SELECT b FROM t GROUP BY a, b HAVING a = 10`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Having {
    pub expr: ValueExpr,
}

/// [`OrderBy`] represents a sort operatyion, e.g. `ORDER BY a DESC NULLS LAST` in `SELECT a FROM t ORDER BY a DESC NULLS LAST`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct OrderBy {
    pub specs: Vec<SortSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum SortSpecOrder {
    Asc,
    Desc,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum SortSpecNullOrder {
    First,
    Last,
}

/// Represents a `PartiQL` sort specification.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct SortSpec {
    pub expr: ValueExpr,
    pub order: SortSpecOrder,
    pub null_order: SortSpecNullOrder,
}

/// [`LimitOffset`] represents a possible limit and/or offset operator, e.g. `LIMIT 10 OFFSET 5` in `SELECT a FROM t LIMIT 10 OFFSET 5`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct LimitOffset {
    pub limit: Option<ValueExpr>,
    pub offset: Option<ValueExpr>,
}

/// [`BagOp`] represents a bag operator, e.g. `UNION ALL` in `SELECT a, b FROM foo UNION ALL SELECT c, d FROM bar`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct BagOp {
    pub bag_op: BagOperator,
    pub setq: SetQuantifier,
}

/// Represents the supported bag operator types.
#[derive(Debug, Clone, Eq, PartialEq)]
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

/// ['Join`] represents a join operator, e.g. implicit `CROSS JOIN` specified by comma in `FROM`
/// clause in `SELECT t1.a, t2.b FROM tbl1 AS t1, tbl2 AS t2`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Join {
    pub kind: JoinKind,
    pub left: Box<BindingsOp>,
    pub right: Box<BindingsOp>,
    pub on: Option<ValueExpr>,
}

/// Represents join types.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

/// An SQL aggregation function call with its arguments
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct AggregateExpression {
    pub name: String,
    pub expr: ValueExpr,
    pub func: AggFunc,
    pub setq: SetQuantifier,
}

/// SQL aggregate function
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum AggFunc {
    // TODO: modeling of COUNT(*)
    /// Represents SQL's `AVG` aggregation function
    AggAvg,
    /// Represents SQL's `COUNT` aggregation function
    AggCount,
    /// Represents SQL's `MAX` aggregation function
    AggMax,
    /// Represents SQL's `MIN` aggregation function
    AggMin,
    /// Represents SQL's `SUM` aggregation function
    AggSum,
    /// Represents SQL's `ANY`/`SOME` aggregation function
    AggAny,
    /// Represents SQL's `EVERY` aggregation function
    AggEvery,
}

/// Represents `GROUP BY` <strategy> <`group_key`>[, <`group_key`>] ... \[AS <`as_alias`>\]
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct GroupBy {
    pub strategy: GroupingStrategy,
    pub exprs: FxHashMap<String, ValueExpr>,
    pub aggregate_exprs: Vec<AggregateExpression>,
    pub group_as_alias: Option<String>,
    /// The variables whose name in a row of `GROUP AS` is not their name in a row of the input. The
    /// others keep their name.
    pub group_as_names: Vec<GroupAsName>,
}

/// The two names of a variable that shares its name with one before it in the `FROM`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct GroupAsName {
    /// The generated name that its value has in a row of the input.
    pub row_name: String,
    /// The name that the query gives it, which its value has in a row of `GROUP AS`.
    pub name: String,
}

/// Grouping qualifier: ALL or PARTIAL
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum GroupingStrategy {
    GroupFull,
    GroupPartial,
}

/// Represents a projection, e.g. `SELECT a` in `SELECT a FROM t`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct Project {
    pub exprs: Vec<(String, ValueExpr)>,
}

/// Represents a value projection (SELECT VALUE) e.g. `SELECT VALUE t.a * 2` in
///`SELECT VALUE t.a * 2 IN tbl AS t`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ProjectValue {
    pub expr: ValueExpr,
}

/// Represents an expression query e.g. `a * 2` in `a * 2` or an expression like `2+2`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ExprQuery {
    pub expr: ValueExpr,
}

/// Represents a database object reference with a catalog name and path.
/// Used for qualified table references like `my_catalog.schema.table`.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct DBRef {
    /// Name of the catalog
    pub catalog: String,

    /// Path to the database object - each component with case sensitivity
    /// Examples:
    /// - Single table: vec![BindingsName("users")]
    /// - Schema.table: vec![BindingsName("public"), BindingsName("users")]
    /// - Schema.schema.table: vec![BindingsName("db"), BindingsName("public"), BindingsName("users")]
    pub path: Vec<BindingsName<'static>>,
}

/// A top-level `PartiQL` statement produced by the planner.
///
/// DDL is a statement *category* that contains a query, not a relational
/// operator — so it lives here, above [`LogicalPlan`], rather than inside
/// [`BindingsOp`]. The relational operator graph is left untouched.
///
/// The target `table_name` is a name being *defined*, carried verbatim as a
/// case-preserving [`BindingsName`] (single identifier, no catalog/path). The
/// library never resolves the destination catalog or performs writes; a
/// consumer orchestrates storage/transactions around query execution.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum LogicalStatement {
    /// An ordinary data-retrieval query.
    Query(LogicalPlan<BindingsOp>),
    /// `CREATE TABLE <name> AS (<query>)` — the target plus the lowered source query.
    CreateTableAs {
        table_name: BindingsName<'static>,
        query: LogicalPlan<BindingsOp>,
    },
    /// `CREATE TABLE <name>` — the target only, no source query.
    CreateTable { table_name: BindingsName<'static> },
    /// `INSERT INTO <name> <query>` — target table plus the lowered source query.
    InsertInto {
        table_name: BindingsName<'static>,
        query: LogicalPlan<BindingsOp>,
    },
    /// `DELETE FROM <name> [[AS] <alias>] [WHERE <condition>]`. Each row of `query` is one value, the
    /// position of a row to delete: 0 for the first row of a scan of the table.
    Delete {
        table_name: BindingsName<'static>,
        query: LogicalPlan<BindingsOp>,
    },
    /// `UPDATE <name> [[AS] <alias>] SET <target> = <expr>, ... [WHERE <condition>]`. No target is
    /// a prefix of another. Each row of `query` is a tuple: `"0"` is the position of a row to change,
    /// as in [`LogicalStatement::Delete`], and `"1"`, `"2"`, ... are the new values of `targets`, in
    /// order. The value of a target that is assigned MISSING is absent.
    Update {
        table_name: BindingsName<'static>,
        targets: Vec<UpdateTarget>,
        query: LogicalPlan<BindingsOp>,
    },
    /// `CREATE PROPERTY GRAPH ...` (SQL/PGQ §11.19), a property graph over tables.
    CreatePropertyGraph(Box<PropertyGraphDef>),
    /// `DROP PROPERTY GRAPH <name> RESTRICT` (SQL/PGQ §11.27).
    DropPropertyGraph { name: BindingsName<'static> },
    /// `DROP TABLE [IF EXISTS] <name> [RESTRICT]`. A consumer refuses it while something reads the
    /// table, such as a property graph.
    DropTable {
        table_name: BindingsName<'static>,
        /// `IF EXISTS`: a table that does not exist is not an error, and nothing changes.
        if_exists: bool,
    },
}

/// What one assignment of an `UPDATE` changes: an attribute of the row, or a value inside it.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct UpdateTarget {
    pub attribute: BindingsName<'static>,
    /// The steps from the attribute's value to the value to change.
    pub steps: Vec<UpdateStep>,
}

/// As a statement writes it, a quoted name in quotes and an unquoted one bare: `a."B"[0]`.
impl Display for UpdateTarget {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let text = |name: &BindingsName<'_>| match name {
            BindingsName::CaseSensitive(s) => quoted_name(s),
            // An identifier has no quote in it
            BindingsName::CaseInsensitive(s) => quoted_name(s).replace('"', ""),
            other => format!("{other:?}"),
        };
        write!(f, "{}", text(&self.attribute))?;
        for step in &self.steps {
            match step {
                UpdateStep::Key(name) => write!(f, ".{}", text(name))?,
                UpdateStep::Index(index) => write!(f, "[{index}]")?,
            }
        }
        Ok(())
    }
}

/// A step of an [`UpdateTarget`].
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum UpdateStep {
    /// `.a` or `['a']`: an attribute of a tuple.
    Key(BindingsName<'static>),
    /// `[0]`: an element of a list, counted from 0.
    Index(u64),
}

/// The `AT` name of the scan of a `DELETE`'s or an `UPDATE`'s table in its query. A scan with this
/// name counts its rows from 0, also when the table's rows have no order.
pub const ROW_POSITION: &str = "$__row";

/// Represents a `PartiQL` value expression. Evaluation of a [`ValueExpr`] leads to a `PartiQL` value as
/// specified by [PartiQL Specification 2019](https://partiql.org/assets/PartiQL-Specification.pdf).
#[derive(Debug, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum ValueExpr {
    UnExpr(UnaryOp, Box<ValueExpr>),
    BinaryExpr(BinaryOp, Box<ValueExpr>, Box<ValueExpr>),
    Lit(Box<Lit>),
    DynamicLookup(Box<Vec<ValueExpr>>),
    Path(Box<ValueExpr>, Vec<PathComponent>),
    VarRef(BindingsName<'static>, VarRefType),
    DBRef(DBRef),
    TupleExpr(TupleExpr),
    ListExpr(ListExpr),
    BagExpr(BagExpr),
    BetweenExpr(BetweenExpr),
    OverlapsExpr(OverlapsExpr),
    PatternMatchExpr(PatternMatchExpr),
    SubQueryExpr(SubQueryExpr),
    SimpleCase(SimpleCase),
    SearchedCase(SearchedCase),
    IsTypeExpr(IsTypeExpr),
    CastExpr(CastExpr),
    NullIfExpr(NullIfExpr),
    CoalesceExpr(CoalesceExpr),
    Call(CallExpr),
    GraphMatch(Box<GraphMatchExpr>),
    /// A graph element function or predicate, such as `ELEMENT_ID(x)`, over the current match
    /// of a `GRAPH_TABLE`.
    GraphElementCall(Box<GraphElementCallExpr>),
    /// The list of `element`, evaluated once for each element a group variable binds in the
    /// current match, in path order: the argument of an aggregate over the group, such as
    /// `SUM(e.w)` (SQL/PGQ §6.3 SR 2c).
    GraphGroup(Box<GraphGroupExpr>),
    /// A JSON operator, such as `JSON(text WITH UNIQUE KEYS)` (EXPERIMENTAL).
    Json(JsonExpr),
}

impl ValueExpr {
    /// The leftmost operand of a chain such as `a + b + c`, and its operators with their right
    /// operands, the last one first. Any expression but a binary operator is its own leftmost
    /// operand.
    ///
    /// A chain nests to the left, so a pass that recurses only on what this returns takes no more
    /// stack for a long chain than for a short one.
    #[doc(hidden)]
    #[must_use]
    pub fn operator_chain(&self) -> (&ValueExpr, Vec<(&BinaryOp, &ValueExpr)>) {
        let (mut first, mut chain) = (self, vec![]);
        while let ValueExpr::BinaryExpr(op, left, right) = first {
            chain.push((op, &**right));
            first = left;
        }
        (first, chain)
    }

    /// A clone of a binary operator, with its left operands cloned in a loop.
    fn clone_chain(&self) -> Self {
        let (first, chain) = self.operator_chain();
        chain
            .into_iter()
            .rev()
            .fold(first.clone(), |left, (op, right)| {
                ValueExpr::BinaryExpr(op.clone(), Box::new(left), Box::new(right.clone()))
            })
    }

    /// Whether every value of the expression is a boolean, `NULL` or `MISSING`, as a comparison's
    /// is. The type of a path, a function call or a `CASE` isn't known until it is evaluated, so for
    /// them it is false.
    ///
    /// `AND` and `OR` skip such a right operand when the left one decides the result. Any other
    /// right operand is evaluated even then, because a value that is present and not a boolean is a
    /// type mismatch: `MISSING` in permissive mode, an error in strict mode.
    ///
    /// An error inside a skipped operand is not raised, in strict mode too:
    /// `FALSE AND CAST('a' AS INT) = 1` is `FALSE`. This is a deliberate choice, which SQL leaves to
    /// the implementation (SQL:2023 part 1, 6.3.3.3, UA005).
    pub fn is_boolean_or_unknown(&self) -> bool {
        match self {
            ValueExpr::Lit(lit) => matches!(**lit, Lit::Null | Lit::Missing | Lit::Bool(_)),
            ValueExpr::UnExpr(op, _) => matches!(op, UnaryOp::Not),
            ValueExpr::BinaryExpr(op, ..) => matches!(
                op,
                BinaryOp::And
                    | BinaryOp::Or
                    | BinaryOp::Eq
                    | BinaryOp::Neq
                    | BinaryOp::Gt
                    | BinaryOp::Gteq
                    | BinaryOp::Lt
                    | BinaryOp::Lteq
                    | BinaryOp::In
            ),
            ValueExpr::BetweenExpr(_)
            | ValueExpr::OverlapsExpr(_)
            | ValueExpr::PatternMatchExpr(_)
            | ValueExpr::IsTypeExpr(_)
            | ValueExpr::Json(JsonExpr::Exists(_)) => true,
            ValueExpr::CastExpr(cast) => cast.as_type == Type::BooleanType,
            ValueExpr::Call(call) => matches!(call.name, CallName::Exists | CallName::InRows),
            // Listed one by one, so that a function added later is not taken for a predicate
            ValueExpr::GraphElementCall(call) => matches!(
                call.func,
                GraphElementFn::Same
                    | GraphElementFn::AllDifferent
                    | GraphElementFn::PropertyExists(_)
                    | GraphElementFn::IsLabeled(_)
                    | GraphElementFn::IsDirected
                    | GraphElementFn::IsSourceOf
                    | GraphElementFn::IsDestinationOf
            ),
            _ => false,
        }
    }
}

/// Drops a chain such as `a + b + c` in a loop over its left operands, so that a long chain takes
/// no more stack than a short one.
impl Drop for ValueExpr {
    fn drop(&mut self) {
        let ValueExpr::BinaryExpr(_, left, _) = self else {
            return;
        };
        while let ValueExpr::BinaryExpr(_, next, _) = &mut **left {
            // Any expression that owns nothing
            let leaf = ValueExpr::VarRef(BindingsName::CaseSensitive("".into()), VarRefType::Local);
            **left = replace(&mut **next, leaf);
        }
    }
}

/// As derived, but a long chain of operators takes no more stack than a short one.
impl Clone for ValueExpr {
    fn clone(&self) -> Self {
        match self {
            ValueExpr::UnExpr(a, b) => ValueExpr::UnExpr(a.clone(), b.clone()),
            ValueExpr::BinaryExpr(..) => self.clone_chain(),
            ValueExpr::Lit(a) => ValueExpr::Lit(a.clone()),
            ValueExpr::DynamicLookup(a) => ValueExpr::DynamicLookup(a.clone()),
            ValueExpr::Path(a, b) => ValueExpr::Path(a.clone(), b.clone()),
            ValueExpr::VarRef(a, b) => ValueExpr::VarRef(a.clone(), b.clone()),
            ValueExpr::DBRef(a) => ValueExpr::DBRef(a.clone()),
            ValueExpr::TupleExpr(a) => ValueExpr::TupleExpr(a.clone()),
            ValueExpr::ListExpr(a) => ValueExpr::ListExpr(a.clone()),
            ValueExpr::BagExpr(a) => ValueExpr::BagExpr(a.clone()),
            ValueExpr::BetweenExpr(a) => ValueExpr::BetweenExpr(a.clone()),
            ValueExpr::OverlapsExpr(a) => ValueExpr::OverlapsExpr(a.clone()),
            ValueExpr::PatternMatchExpr(a) => ValueExpr::PatternMatchExpr(a.clone()),
            ValueExpr::SubQueryExpr(a) => ValueExpr::SubQueryExpr(a.clone()),
            ValueExpr::SimpleCase(a) => ValueExpr::SimpleCase(a.clone()),
            ValueExpr::SearchedCase(a) => ValueExpr::SearchedCase(a.clone()),
            ValueExpr::IsTypeExpr(a) => ValueExpr::IsTypeExpr(a.clone()),
            ValueExpr::CastExpr(a) => ValueExpr::CastExpr(a.clone()),
            ValueExpr::NullIfExpr(a) => ValueExpr::NullIfExpr(a.clone()),
            ValueExpr::CoalesceExpr(a) => ValueExpr::CoalesceExpr(a.clone()),
            ValueExpr::Call(a) => ValueExpr::Call(a.clone()),
            ValueExpr::GraphMatch(a) => ValueExpr::GraphMatch(a.clone()),
            ValueExpr::GraphElementCall(a) => ValueExpr::GraphElementCall(a.clone()),
            ValueExpr::GraphGroup(a) => ValueExpr::GraphGroup(a.clone()),
            ValueExpr::Json(a) => ValueExpr::Json(a.clone()),
        }
    }
}

/// As derived, but a long chain of operators takes no more stack than a short one.
impl PartialEq for ValueExpr {
    fn eq(&self, other: &Self) -> bool {
        let (mut this, mut other) = (self, other);
        while let (ValueExpr::BinaryExpr(op, left, right), ValueExpr::BinaryExpr(o, l, r)) =
            (this, other)
        {
            if op != o || right != r {
                return false;
            }
            (this, other) = (left, l);
        }
        match this {
            // `other` is none
            ValueExpr::BinaryExpr(..) => false,
            ValueExpr::UnExpr(a, b) => matches!(other, ValueExpr::UnExpr(c, d) if a == c && b == d),
            ValueExpr::Path(a, b) => matches!(other, ValueExpr::Path(c, d) if a == c && b == d),
            ValueExpr::VarRef(a, b) => matches!(other, ValueExpr::VarRef(c, d) if a == c && b == d),
            ValueExpr::Lit(a) => matches!(other, ValueExpr::Lit(b) if a == b),
            ValueExpr::DynamicLookup(a) => matches!(other, ValueExpr::DynamicLookup(b) if a == b),
            ValueExpr::DBRef(a) => matches!(other, ValueExpr::DBRef(b) if a == b),
            ValueExpr::TupleExpr(a) => matches!(other, ValueExpr::TupleExpr(b) if a == b),
            ValueExpr::ListExpr(a) => matches!(other, ValueExpr::ListExpr(b) if a == b),
            ValueExpr::BagExpr(a) => matches!(other, ValueExpr::BagExpr(b) if a == b),
            ValueExpr::BetweenExpr(a) => matches!(other, ValueExpr::BetweenExpr(b) if a == b),
            ValueExpr::OverlapsExpr(a) => matches!(other, ValueExpr::OverlapsExpr(b) if a == b),
            ValueExpr::PatternMatchExpr(a) => {
                matches!(other, ValueExpr::PatternMatchExpr(b) if a == b)
            }
            ValueExpr::SubQueryExpr(a) => matches!(other, ValueExpr::SubQueryExpr(b) if a == b),
            ValueExpr::SimpleCase(a) => matches!(other, ValueExpr::SimpleCase(b) if a == b),
            ValueExpr::SearchedCase(a) => matches!(other, ValueExpr::SearchedCase(b) if a == b),
            ValueExpr::IsTypeExpr(a) => matches!(other, ValueExpr::IsTypeExpr(b) if a == b),
            ValueExpr::CastExpr(a) => matches!(other, ValueExpr::CastExpr(b) if a == b),
            ValueExpr::NullIfExpr(a) => matches!(other, ValueExpr::NullIfExpr(b) if a == b),
            ValueExpr::CoalesceExpr(a) => matches!(other, ValueExpr::CoalesceExpr(b) if a == b),
            ValueExpr::Call(a) => matches!(other, ValueExpr::Call(b) if a == b),
            ValueExpr::GraphMatch(a) => matches!(other, ValueExpr::GraphMatch(b) if a == b),
            ValueExpr::GraphElementCall(a) => {
                matches!(other, ValueExpr::GraphElementCall(b) if a == b)
            }
            ValueExpr::GraphGroup(a) => matches!(other, ValueExpr::GraphGroup(b) if a == b),
            ValueExpr::Json(a) => matches!(other, ValueExpr::Json(b) if a == b),
        }
    }
}

/// Represents a `PartiQL` literal value.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum Lit {
    Null,
    Missing,
    Int8(i8),
    Int16(i16),
    Int32(i32),
    Int64(i64),
    Decimal(RustDecimal),
    Double(OrderedFloat<f64>),
    Bool(bool),
    String(String),
    Variant(Vec<u8>, String), // (bytes, type-name as string) TODO replace with strongly typed box name.
    Struct(Vec<(String, Lit)>),
    Bag(Vec<Lit>),
    List(Vec<Lit>),
    /// A `DATE`, `TIME [WITH TIME ZONE]` or `TIMESTAMP [WITH TIME ZONE]` literal.
    DateTime(DateTime),
    /// An `INTERVAL` literal.
    Interval(Interval),
}
// TODO we should replace this enum with some identifier that can be looked up in a symtab/funcregistry?
/// Represents logical plan's unary operators.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum UnaryOp {
    Pos,
    Neg,
    Not,
}

// TODO we should replace this enum with some identifier that can be looked up in a symtab/funcregistry?
/// Represents logical plan's binary operators.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum BinaryOp {
    And,
    Or,
    Concat,
    Eq,
    Neq,
    Gt,
    Gteq,
    Lt,
    Lteq,

    // Arithmetic ops
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Exp,
    /// `&`: the bitwise AND of two integers.
    BitwiseAnd,

    In,
}

#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
/// Represents a path component in a plan.
#[non_exhaustive]
pub enum PathComponent {
    /// E.g. `b` in `a.b`
    Key(BindingsName<'static>),
    /// E.g. 4 in `a[4]`
    Index(i64),
    KeyExpr(Box<ValueExpr>),
    IndexExpr(Box<ValueExpr>),
}

/// Represents a `PartiQL` tuple expression, e.g: `{ a.b: a.c * 2, 'count': a.c + 10}`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct TupleExpr {
    pub attrs: Vec<ValueExpr>,
    pub values: Vec<ValueExpr>,
}

impl TupleExpr {
    /// Creates a new default [`TupleExpr`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Represents a `PartiQL` list expression, e.g. `[a.c * 2, 5]`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ListExpr {
    pub elements: Vec<ValueExpr>,
}

impl ListExpr {
    /// Creates a new default [`ListExpr`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Represents a `PartiQL` bag expression, e.g. `<<a.c * 2, 5>>`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct BagExpr {
    pub elements: Vec<ValueExpr>,
}

impl BagExpr {
    /// Creates a new default [`BagExpr`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Represents a `PartiQL` `BETWEEN` expression, e.g. `BETWEEN 500 AND 600`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct BetweenExpr {
    pub value: Box<ValueExpr>,
    pub from: Box<ValueExpr>,
    pub to: Box<ValueExpr>,
}

/// The `OVERLAPS` predicate, `lhs OVERLAPS rhs`, where each side is a period: a list (an array
/// `[a, b]` or a row value `(a, b)`) or a bag of two values, a start datetime and either an end
/// datetime or an interval (SQL:2023 8.14).
/// Built with [`OverlapsExpr::new`].
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct OverlapsExpr {
    pub lhs: Box<ValueExpr>,
    pub rhs: Box<ValueExpr>,
}

impl OverlapsExpr {
    /// `lhs OVERLAPS rhs`.
    pub fn new(lhs: Box<ValueExpr>, rhs: Box<ValueExpr>) -> Self {
        OverlapsExpr { lhs, rhs }
    }
}

/// A JSON operator (EXPERIMENTAL). There is one variant per operator.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum JsonExpr {
    /// `JSON(text [FORMAT JSON] [WITH | WITHOUT UNIQUE [KEYS]])`
    Parse(JsonParseExpr),
    /// `JSON_VALUE(...)`
    Value(Box<JsonValueExpr>),
    /// `JSON_QUERY(...)`
    Query(Box<JsonQueryExpr>),
    /// `JSON_EXISTS(...)`
    Exists(Box<JsonExistsExpr>),
}

/// `JSON(text [FORMAT JSON] [WITH | WITHOUT UNIQUE [KEYS]])`, SQL:2023's `<JSON parse>` (Subclause 6.40), which
/// parses JSON text into a value of type JSON (EXPERIMENTAL). Built with [`JsonParseExpr::new`].
///
/// MISSING gives MISSING and NULL gives NULL. A string that is not JSON text, and a value that is not a string,
/// give MISSING in permissive mode and an error in strict mode. A limit of the JSON text parser and a feature it
/// doesn't support are errors in both modes.
///
/// A path step on the result, as in `JSON('{"a": 1}').a`, is FEATURE_NOT_SUPPORTED, as in PLK 1.9.0: a compile
/// error, since lowering knows the type.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct JsonParseExpr {
    /// The JSON text.
    pub input: Box<ValueExpr>,
    /// `true` for `WITH UNIQUE [KEYS]`: an object that repeats a key is an error.
    pub unique_keys: bool,
}

impl JsonParseExpr {
    /// `JSON(input)`, with `WITH UNIQUE KEYS` when `unique_keys` is `true`.
    pub fn new(input: Box<ValueExpr>, unique_keys: bool) -> Self {
        JsonParseExpr { input, unique_keys }
    }
}

/// Represents a `PartiQL` Pattern Match expression, e.g. `'foo' LIKE 'foo'`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct PatternMatchExpr {
    pub value: Box<ValueExpr>,
    pub pattern: Pattern,
}

#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum Pattern {
    Like(LikeMatch), // TODO other e.g., SIMILAR_TO, or regex match
    LikeNonStringNonLiteral(LikeNonStringNonLiteralMatch),
}

/// Represents a LIKE expression where both the `pattern` and `escape` are string literals,
/// e.g. `'foo%' ESCAPE '/'`
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct LikeMatch {
    pub pattern: String,
    pub escape: String,
}

/// Represents a LIKE expression where one of `pattern` and `escape` is not a string literal,
/// e.g. `some_pattern ESCAPE '/'`
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct LikeNonStringNonLiteralMatch {
    pub pattern: Box<ValueExpr>,
    pub escape: Box<ValueExpr>,
}

/// Represents a `PartiQL` GPML expression, e.g. `graph MATCH (node1:NodeLabel) -> (node2:OtherLabel)`.
/// Build one with [`GraphMatchExpr::new`].
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct GraphMatchExpr {
    /// The graph to match against.
    pub value: Box<ValueExpr>,
    pub pattern: graph::PathPatternMatch,
    /// How each match becomes a result row.
    pub output: GraphMatchOutput,
    /// For a `GRAPH_TABLE`, the element variables in the order the pattern declares them,
    /// then the path variables of [`Self::paths`]: the first `variables.len() - paths.len()`
    /// names are element variables. A [`GraphElementArg::index`] is a position in this list.
    pub variables: Vec<String>,
    /// For a `GRAPH_TABLE`, its path variables (SQL/PGQ §10.4), in the order of their path
    /// patterns. Empty for the `(g MATCH ...)` form.
    #[cfg_attr(feature = "serde", serde(default))]
    pub paths: Vec<GraphPathVariable>,
}

impl GraphMatchExpr {
    /// The match of `pattern` against the graph `value`, with each match turned into a row as
    /// `output` says.
    pub fn new(
        value: Box<ValueExpr>,
        pattern: graph::PathPatternMatch,
        output: GraphMatchOutput,
    ) -> Self {
        GraphMatchExpr {
            value,
            pattern,
            output,
            variables: vec![],
            paths: vec![],
        }
    }

    /// The same match, with the element variables then the path variables `variables`, in
    /// declaration order.
    pub fn with_variables(mut self, variables: Vec<String>) -> Self {
        self.variables = variables;
        self
    }

    /// The same match, with the path variables `paths`. Their names end
    /// [`Self::variables`].
    pub fn with_paths(mut self, paths: Vec<GraphPathVariable>) -> Self {
        self.paths = paths;
        self
    }
}

/// A path variable of a `GRAPH_TABLE`, such as `p` in `MATCH p = (a) -[e]-> (b)`, which binds
/// to the path its path pattern matches (SQL/PGQ §10.4, §10.11). Build one with
/// [`GraphPathVariable::new`].
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct GraphPathVariable {
    /// The variable's position in [`GraphMatchExpr::variables`], after the element variables.
    pub variable: usize,
    /// The path pattern that declares it, from 0.
    pub pattern: usize,
}

impl GraphPathVariable {
    /// The path variable at position `variable` of [`GraphMatchExpr::variables`], declared by
    /// path pattern `pattern`, from 0.
    pub fn new(variable: usize, pattern: usize) -> Self {
        GraphPathVariable { variable, pattern }
    }
}

/// A graph element function or predicate applied to element variables of the current match.
/// Build one with [`GraphElementCallExpr::new`].
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct GraphElementCallExpr {
    /// Which function or predicate it is, with what it takes besides the element variables.
    pub func: GraphElementFn,
    /// The element variables it is applied to, in order; for `PATH_LENGTH`, its path variable.
    pub args: Vec<GraphElementArg>,
}

impl GraphElementCallExpr {
    /// `func` applied to the element variables `args`.
    pub fn new(func: GraphElementFn, args: Vec<GraphElementArg>) -> Self {
        GraphElementCallExpr { func, args }
    }
}

/// The list of an expression over each element of a group variable. Build one with
/// [`GraphGroupExpr::new`].
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct GraphGroupExpr {
    /// The group variable.
    pub variable: GraphElementArg,
    /// The expression, evaluated with the variable bound to one element at a time.
    pub element: Box<ValueExpr>,
}

impl GraphGroupExpr {
    /// `element` over each element that `variable` binds.
    pub fn new(variable: GraphElementArg, element: Box<ValueExpr>) -> Self {
        GraphGroupExpr { variable, element }
    }
}

/// An element variable that a graph element function is applied to. Build one with
/// [`GraphElementArg::new`].
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct GraphElementArg {
    /// The variable's name as declared.
    pub name: String,
    /// The variable's position in [`GraphMatchExpr::variables`].
    pub index: usize,
}

impl GraphElementArg {
    /// The variable `name`, the `index`th the pattern declares.
    pub fn new(name: String, index: usize) -> Self {
        GraphElementArg { name, index }
    }
}

/// Which graph element function or predicate a [`GraphElementCallExpr`] is.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum GraphElementFn {
    /// `ELEMENT_ID(x)` (SQL/PGQ §6.6)
    ElementId,
    /// `SAME(x, y, ...)` (§8.6)
    Same,
    /// `ALL_DIFFERENT(x, y, ...)` (§8.5)
    AllDifferent,
    /// `PROPERTY_EXISTS(x, name)` (§8.8)
    PropertyExists(BindingsName<'static>),
    /// `x IS LABELED <label>` (§8.3); `IS NOT LABELED` is a `NOT` around it
    IsLabeled(graph::LabelFilter),
    /// `e IS DIRECTED` (§8.2); `IS NOT DIRECTED` is a `NOT` around it
    IsDirected,
    /// `v IS SOURCE OF e` (§8.4), with the node then the edge; the `NOT` form is a `NOT`
    /// around it
    IsSourceOf,
    /// `v IS DESTINATION OF e` (§8.4), with the node then the edge; the `NOT` form is a `NOT`
    /// around it
    IsDestinationOf,
    /// `PATH_LENGTH(p)` (§6.10): the number of edges of the path a path variable binds. Its one
    /// argument names a path variable.
    PathLength,
}

/// How a [`GraphMatchExpr`] turns each match into a result row.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum GraphMatchOutput {
    /// `(g MATCH pattern)`: one tuple per match, from each named variable to its payload.
    Payloads,
    /// `GRAPH_TABLE (... COLUMNS (...))` with `ONE ROW PER MATCH`: one tuple per match with
    /// these columns, in order.
    Columns(Vec<GraphColumn>),
}

/// A column of a `GRAPH_TABLE`, evaluated once per match. Build one with [`GraphColumn::new`].
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct GraphColumn {
    /// The column's name: its `AS` name, or the name implied by the expression.
    pub name: String,
    /// The expression that computes the column's value from the current match.
    pub expr: ValueExpr,
}

impl GraphColumn {
    /// The column `name`, computed by `expr`.
    pub fn new(name: String, expr: ValueExpr) -> Self {
        GraphColumn { name, expr }
    }
}
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct GraphPathPattern {}

/// Represents a sub-query expression, e.g. `SELECT v.a*2 AS u FROM t AS v` in
/// `SELECT t.a, s FROM data AS t, (SELECT v.a*2 AS u FROM t AS v) AS s`
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct SubQueryExpr {
    pub plan: LogicalPlan<BindingsOp>,
}

/// Represents a `PartiQL`'s simple case expressions,
/// e.g.`CASE <expr> [ WHEN <expr> THEN <expr> ]... [ ELSE <expr> ] END`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct SimpleCase {
    pub expr: Box<ValueExpr>,
    pub cases: Vec<(Box<ValueExpr>, Box<ValueExpr>)>,
    pub default: Option<Box<ValueExpr>>,
}

/// Represents a `PartiQL`'s searched case expressions,
/// e.g.`CASE [ WHEN <expr> THEN <expr> ]... [ ELSE <expr> ] END`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct SearchedCase {
    pub cases: Vec<(Box<ValueExpr>, Box<ValueExpr>)>,
    pub default: Option<Box<ValueExpr>>,
}

/// Represents an `IS` expression, e.g. `IS TRUE`. In an `IS`, [`Type::TimeType`] and
/// [`Type::TimestampType`] match a value with or without a time zone.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct IsTypeExpr {
    pub not: bool,
    pub expr: Box<ValueExpr>,
    pub is_type: Type,
}

/// Represents a `CAST` expression, e.g. `CAST(a AS INT)`: the value of `expr` as a value of
/// `as_type`. `#[non_exhaustive]`, so that fields can be added (for targets with more
/// parameters); build one with [`CastExpr::new`].
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct CastExpr {
    pub expr: Box<ValueExpr>,
    pub as_type: Type,
}

impl CastExpr {
    /// The cast of `expr` to `as_type`.
    pub fn new(expr: Box<ValueExpr>, as_type: Type) -> Self {
        CastExpr { expr, as_type }
    }
}

/// Represents a `PartiQL` Type.
#[derive(Clone, Debug, PartialEq, Eq)]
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
    /// `CHAR [(<length>)]`; `None` when no length is written, which a `CAST` reads as 1.
    CharacterType(Option<u32>),
    /// `VARCHAR [(<length>)]`; `None` when no length is written, which a `CAST` reads as 1.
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
    SexpType,
    BagType,
    AnyType,
    /// `JSON` (EXPERIMENTAL), only as the target of a `CAST` whose operand has a type lowering doesn't know. RFC 0107
    /// lets only a value of type JSON, or NULL, cast to JSON: an engine gives the value unchanged, refuses an Ion
    /// value with FEATURE_NOT_SUPPORTED, and gives UNDEFINED_CAST for any other value.
    JsonType,
    // TODO CustomType
}

impl Type {
    /// The name of the type as a cast target, for messages: lowering and both engines name it the same way.
    pub fn name(&self) -> String {
        match self {
            Type::BooleanType => "BOOL".into(),
            Type::Integer2Type => "SMALLINT".into(),
            Type::Integer4Type => "INT".into(),
            Type::Integer8Type => "BIGINT".into(),
            Type::DecimalType => "DECIMAL".into(),
            Type::NumericType => "NUMERIC".into(),
            Type::RealType => "REAL".into(),
            Type::DoublePrecisionType => "DOUBLE PRECISION".into(),
            Type::StringType => "STRING".into(),
            Type::CharacterType(n) => format!("CHAR({})", n.unwrap_or(1)),
            Type::CharacterVaryingType(n) => format!("VARCHAR({})", n.unwrap_or(1)),
            Type::DateType => "DATE".into(),
            Type::TimeType => "TIME".into(),
            Type::TimestampType => "TIMESTAMP".into(),
            Type::ZonedTimestampType => "TIMESTAMP WITH TIME ZONE".into(),
            Type::ListType => "LIST".into(),
            Type::BagType => "BAG".into(),
            Type::StructType => "STRUCT".into(),
            Type::TupleType => "TUPLE".into(),
            Type::AnyType => "ANY".into(),
            Type::JsonType => "JSON".into(),
            Type::NullType => "NULL".into(),
            Type::MissingType => "MISSING".into(),
            Type::SymbolType => "SYMBOL".into(),
            Type::BlobType => "BLOB".into(),
            Type::ClobType => "CLOB".into(),
            Type::SexpType => "SEXP".into(),
        }
    }
}

/// Represents a `NULLIF` expression, e.g. `NULLIF(v1, v2)` in `SELECT NULLIF(v1, v2) FROM data`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct NullIfExpr {
    pub lhs: Box<ValueExpr>,
    pub rhs: Box<ValueExpr>,
}

/// Represents a `COALESCE` expression, e.g.
/// `COALESCE(NULL, 10)` in `SELECT COALESCE(NULL, 10) FROM data`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct CoalesceExpr {
    pub elements: Vec<ValueExpr>,
}

/// Represents a `CALL` expression (i.e., a function call), e.g. `LOWER("ALL CAPS")`.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct CallExpr {
    pub name: CallName,
    pub arguments: Vec<ValueExpr>,
}

/// Represents a known function.
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum CallName {
    Lower,
    Upper,
    CharLength,
    OctetLength,
    BitLength,
    LTrim,
    BTrim,
    RTrim,
    Substring,
    Position,
    Overlay,
    Exists,
    Abs,
    Mod,
    Cardinality,
    /// The value of a scalar subquery: the one attribute of its one row, NULL without rows, and MISSING
    /// otherwise, in permissive mode. Strict mode has no error for it yet.
    CollToScalar,
    /// `row IN rows`, where `rows` is a SQL `SELECT` of several columns or of `*`. Each of its
    /// rows is a list or a tuple of the columns' values, which are compared one by one with those
    /// of `row`. A list has one value per column, which is MISSING if the row lacks it. A tuple, of
    /// `*`, has the attributes that the row has, in the order that the row stores them: `*` names no
    /// columns, and a tuple has no order of its own.
    ///
    /// A `row` is a list. A bag has no order, so it equals no row of several columns, and neither does
    /// a `row` with another number of values than the columns. SQL refuses such a
    /// query from its static types, which PartiQL does not have.
    InRows,
    ExtractYear,
    ExtractMonth,
    ExtractDay,
    ExtractHour,
    ExtractMinute,
    ExtractSecond,
    ExtractTimezoneHour,
    ExtractTimezoneMinute,
    CollAvg(SetQuantifier),
    CollCount(SetQuantifier),
    CollMax(SetQuantifier),
    CollMin(SetQuantifier),
    CollSum(SetQuantifier),
    CollAny(SetQuantifier),
    CollEvery(SetQuantifier),
    ByName(String),
    ById(String, ObjectId, usize),
}

/// Indicates if a set should be reduced to its distinct elements or not.
///
/// Consumers must account for future variants:
///
/// ```
/// use partiql_logical::SetQuantifier;
///
/// fn is_distinct(quantifier: &SetQuantifier) -> Option<bool> {
///     match quantifier {
///         SetQuantifier::All => Some(false),
///         SetQuantifier::Distinct => Some(true),
///         _ => None, // An unsupported quantifier.
///     }
/// }
///
/// assert_eq!(is_distinct(&SetQuantifier::All), Some(false));
/// assert_eq!(is_distinct(&SetQuantifier::Distinct), Some(true));
/// ```
///
/// Listing only today's variants is not exhaustive outside this crate:
///
/// ```compile_fail
/// use partiql_logical::SetQuantifier;
///
/// fn is_distinct(quantifier: &SetQuantifier) -> bool {
///     match quantifier {
///         SetQuantifier::All => false,
///         SetQuantifier::Distinct => true,
///     }
/// }
/// ```
#[derive(Debug, Clone, Eq, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum SetQuantifier {
    All,
    Distinct,
}

/// Indicates whether to look in the local/lexical or global environment when resolving a variable.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum VarRefType {
    /// Resolve the variable by looking in the global environment.
    Global,
    /// Resolve the variable by looking in the local/lexical scope environment.
    Local,
    /// The variable is an element variable of a graph match: it names a node or an edge of the
    /// current match, and a path from it reads the element's payload. In the `(g MATCH ...)` form
    /// only a WHERE has them, for a variable that its pattern declares and that binds one element.
    GraphElement,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chain of mixed operators drops on a small stack as the left or the right operand.
    #[test]
    fn long_chains_drop() {
        let lit = || ValueExpr::Lit(Box::new(Lit::Null));
        let binary = |op, left, right| ValueExpr::BinaryExpr(op, Box::new(left), Box::new(right));
        let chain = move || {
            (0..50_000).fold(lit(), |left, _| {
                let sum = binary(BinaryOp::Add, left, lit());
                binary(
                    BinaryOp::And,
                    sum,
                    ValueExpr::UnExpr(UnaryOp::Not, lit().into()),
                )
            })
        };
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || drop(binary(BinaryOp::Or, chain(), chain())))
            .expect("a thread")
            .join()
            .expect("the chains drop");
    }

    #[test]
    fn test_plan() {
        let mut p: LogicalPlan<BindingsOp> = LogicalPlan::new();
        let a = p.add_operator(BindingsOp::OrderBy(OrderBy { specs: vec![] }));
        let b = p.add_operator(BindingsOp::Sink);
        let c = p.add_operator(BindingsOp::LimitOffset(LimitOffset {
            limit: None,
            offset: None,
        }));
        let d = p.add_operator(BindingsOp::GroupBy(GroupBy {
            strategy: GroupingStrategy::GroupFull,
            exprs: Default::default(),
            aggregate_exprs: vec![],
            group_as_alias: None,
            group_as_names: vec![],
        }));
        p.add_flow(a, b);
        p.add_flow(a, c);
        p.extend_with_flows(&[(c, d), (b, c)]);
        assert_eq!(4, p.operators().len());
        assert_eq!(4, p.flows().len());
    }

    #[test]
    fn a_target_prints_as_it_is_written() {
        let step = |name: &str| BindingsName::CaseSensitive(name.to_string().into());
        let target = |attribute: String| UpdateTarget {
            attribute: BindingsName::CaseInsensitive(attribute.into()),
            steps: vec![UpdateStep::Key(step("B")), UpdateStep::Index(0)],
        };
        assert_eq!(target("a".to_string()).to_string(), r#"a."B"[0]"#);
        // A long name is cut, and has no quote either
        let long = target("x".repeat(1000)).to_string();
        assert!(long.ends_with(r#"xxx...."B"[0]"#), "{long}");
        assert!(long.len() < 1000, "{long}");
    }
}
