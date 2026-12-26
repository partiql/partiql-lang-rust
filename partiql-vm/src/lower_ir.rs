//! Pass 1 of the compiler: lower a logical plan to a [`Query`], the IR that
//! [`crate::compile`] emits bytecode from.
//!
//! The IR is a physical plan: a tree of operators ([`Op`]) with every decision made. That
//! is the algorithm of each operator (a nested-loop join, a sort-based GROUP BY), which
//! side of a join is the outer loop, which cursor reads each scan and which of a scan's
//! fields it loads, every register the query uses (from one allocator), and every
//! expression, already lowered to register references. Emission only walks the tree.

use crate::aggregate;
use crate::arena::SlotId;
use crate::catalog::CompilationContext;
use crate::error::{count_u16, EngineError, Result};
use crate::expr::{
    bindings_name_to_string, global_ref, lit_to_value, AggFunc, Coercion, Comparison, Expr,
    GraphCallScope, GraphElementVar, LogicalExprCompiler, LoweredGlobals, LoweredSubqueries,
    SlotResolver,
};
use crate::field_resolver::{CompileContext, ExprFieldExtractor};
use crate::graph_match::{SeedHint, VarRead};
use crate::hash_table::KeyForm;
use crate::join_plan::{plan_joins, Condition, JoinKeys, JoinPlan, Side};
use crate::plan::{
    CursorInfo, EvaluationMode, ObjectId, ScanId, ScanMetadata, SortKeys, SortOrder,
    SorterMetadata, TableFnScanMetadata,
};
use crate::source::{
    field_matches, DataSourceHandle, ScanLayout, ScanProjection, ScanSource, ScanSourceType,
    TableFunctionHandle,
};
use crate::value::{variant, FieldName, FieldShape, PhysicalType, RowShape, Shape, ValueOwned};
use partiql_graph::kernel::KernelHint;
use partiql_graph::lower::{
    self as graph_lower, GroupedScan, LowerError, MatchGroup, WhereLowering, WhereSite,
};
use partiql_graph::plan::{FilterId, PathPatternMatch};
use partiql_graph::reach as graph_reach;
use partiql_graph::store_read::StoreReads;
use partiql_graph::string_graph::StringGraphTypes;
use partiql_logical::{
    BagOp, BagOperator, BinaryOp, BindingsOp, CallName, DBRef, ExprQuery, GroupAsName, GroupBy,
    Join as LogicalJoin, JoinKind, LogicalPlan, OpId, OrderBy, PathComponent, Pattern,
    Project as LogicalProject, Scan, SetQuantifier, SortSpecNullOrder, SortSpecOrder, SubQueryExpr,
    ValueExpr, VarRefType, ROW_POSITION,
};
use partiql_logical::{GraphGroupExpr, GraphMatchExpr, GraphMatchOutput};
use partiql_value::BindingsName;
use rustc_hash::{FxHashMap, FxHashSet};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use unicase::UniCase;

// ---------------------------------------------------------------------------
// The IR
// ---------------------------------------------------------------------------

/// A query ready for emission, with the metadata its `CompiledPlan` carries.
pub(crate) struct Query {
    pub(crate) root: Root,
    /// Registers the IR uses. Expression temporaries go above them.
    pub(crate) reg_count: u16,
    pub(crate) cursors: Vec<CursorInfo>,
    pub(crate) shape: Shape,
    pub(crate) scan_metadata: HashMap<ScanId, ScanMetadata>,
    pub(crate) inline_scans: HashMap<ScanId, Vec<ValueOwned>>,
    pub(crate) expr_scan_ids: Vec<ScanId>,
    pub(crate) table_fn_scans: HashMap<ScanId, TableFnScanMetadata>,
    pub(crate) sorters: Vec<SorterMetadata>,
    /// Index = the `id` of `Expr::Subquery`. A subquery is pushed after every subquery its own code
    /// reads, so all that call it have a higher id, or are the query itself. The emitter relies on
    /// this order. Each one but a catalog object is read in one place.
    pub(crate) subqueries: Vec<Subquery>,
    /// The keys of each hash table the operators use.
    pub(crate) hash_tables: Vec<KeyForm>,
    /// How many subqueries are hash joins, and how many [`Batch`]es give their outer rows.
    pub(crate) joins: usize,
    /// How many joins of FROM clauses are hash joins.
    pub(crate) row_joins: usize,
    /// How many passes over a source evaluate conditions for them.
    pub(crate) source_checks: usize,
    pub(crate) batches: usize,
}

pub(crate) enum Root {
    /// A query without FROM: evaluate `expr` into `dst`.
    Expr { expr: Expr, dst: SlotId },
    /// Every row of the operator tree is a result.
    Rows(Op),
}

/// A physical operator. Each produces rows into registers; the operator above it runs
/// once per row. Operators stream (run the one above for each row of their input as it
/// comes) unless noted.
pub(crate) enum Op {
    /// The rows of one cursor.
    Scan(ScanLoop),
    /// A nested-loop join.
    Join(Box<Join>),
    /// The rows of `input` that pass a condition (WHERE, HAVING).
    Filter(Box<Filter>),
    /// The rows of `input`, with the SELECT list evaluated into the output registers.
    Project(Box<Project>),
    /// GROUP BY: one row per group of `input`'s rows. Blocking: it reads all of `input`
    /// before its first row.
    Aggregate(Box<Aggregate>),
    /// ORDER BY: the rows of `input`, sorted. Blocking.
    Sort(Box<Sort>),
    /// The first rows of `input`.
    Limit(Box<Limit>),
    /// SELECT DISTINCT: the rows of `input` not `eqg` to an earlier one.
    Distinct(Box<Distinct>),
    /// OUTER UNION, INTERSECT or EXCEPT of the inputs' rows, each one value.
    SetOperator(Box<SetOp>),
    /// The rows of `input`, as they are, for the hash joins of the operator above. It may read
    /// rows ahead.
    Batch(Box<Batch>),
}

impl Op {
    /// The key of a subquery that filters its rows by one and does no more than that.
    pub(crate) fn join_key(&self) -> Option<&JoinKey> {
        self.join_filter()?.key.as_ref()
    }

    fn join_filter(&self) -> Option<&Filter> {
        match self {
            Op::Project(project) => match &project.input {
                Op::Filter(filter) => Some(filter),
                _ => None,
            },
            _ => None,
        }
    }

    /// The subquery filters the rows of a graph match, which are all built before the first is read.
    fn filters_graph(&self, subqueries: &[Subquery]) -> bool {
        let Some(Op::Scan(scan)) = self.join_filter().map(|filter| &filter.input) else {
            return false;
        };
        let Open::Expr {
            expr: Expr::Subquery { id, .. },
            ..
        } = &scan.open
        else {
            return false;
        };
        let source = subqueries.get(*id as usize);
        source.is_some_and(|source| matches!(source.body, SubqueryBody::Graph(_)))
    }
}

/// The outer rows of the hash joins `joins`.
pub(crate) struct Batch {
    pub(crate) input: Op,
    pub(crate) id: u16,
    /// The registers of a row that the operators above read.
    pub(crate) regs: Vec<SlotId>,
    pub(crate) joins: Vec<u16>,
    /// The join of a FROM clause whose kept side they are.
    pub(crate) row_join: Option<u16>,
}

/// How a join of a FROM clause runs as a hash join (`crate::row_join`). Its kept side is a [`Batch`].
pub(crate) struct RowJoinPlan {
    pub(crate) id: u16,
    pub(crate) batch: u16,
    pub(crate) kept: JoinSide,
    pub(crate) other: JoinSide,
    /// The registers of the other side's rows.
    pub(crate) other_regs: Vec<SlotId>,
    pub(crate) nulls_go_on: bool,
    /// Set for each of its rows if a later join takes over its conditions: whether they, and those that it takes
    /// over, raised no error.
    pub(crate) clean: Option<SlotId>,
    /// The same of the kept side's row alone, if there are conditions on the other side.
    pub(crate) kept_clean: Option<SlotId>,
    /// The `clean` of the join whose conditions it takes over.
    pub(crate) after: Option<SlotId>,
    /// The [`SourceCheck`]s that must raise no error.
    pub(crate) later: Vec<u16>,
}

/// Conditions of a WHERE that read only one source, evaluated in a pass over it for a join of the sources before it.
pub(crate) struct SourceCheck {
    pub(crate) id: u16,
    pub(crate) checks: Vec<Expr>,
    /// The register that each is evaluated into.
    pub(crate) reg: SlotId,
}

impl RowJoinPlan {
    /// The kept side, `input`, whose rows are in `regs`.
    fn kept_side(&self, input: Op, regs: Vec<SlotId>) -> Op {
        Op::Batch(Box::new(Batch {
            input,
            id: self.batch,
            regs,
            joins: vec![],
            row_join: Some(self.id),
        }))
    }
}

/// Whether `join` is a hash join by an equality in the WHERE: without an ON, there is no other.
fn is_joined_by_filter(join: &Join) -> bool {
    join.on.is_none() && join.hash.is_some()
}

/// One side of a [`RowJoinPlan`].
pub(crate) struct JoinSide {
    /// The conditions before the equality that read only this side, and no earlier join evaluates: they may raise
    /// an error.
    pub(crate) checks: Vec<Expr>,
    pub(crate) key: Expr,
    /// The register that each is evaluated into, the key last.
    pub(crate) reg: SlotId,
}

impl JoinSide {
    /// The register of a key that is a column, which has nothing to evaluate. In strict mode its row may not have it.
    pub(crate) fn key_column(&self, strict: bool) -> Option<SlotId> {
        match (&self.key, &*self.checks) {
            (Expr::SlotRef(reg), []) if !strict => Some(*reg),
            _ => None,
        }
    }
}

/// SELECT DISTINCT. Each row of `input` is told apart from the earlier ones by its `key`
/// registers, which `table` holds.
pub(crate) struct Distinct {
    pub(crate) input: Op,
    pub(crate) table: u16,
    pub(crate) key: Vec<SlotId>,
    /// Set when the row's key is new.
    pub(crate) new: SlotId,
}

/// A bag operator (RFC-0007). All inputs write each of their rows, one value, into `row`.
pub(crate) struct SetOp {
    pub(crate) kind: SetOpKind,
    /// DISTINCT rather than ALL.
    pub(crate) distinct: bool,
    /// Two, or more for a chain of the same union.
    pub(crate) inputs: Vec<Op>,
    pub(crate) row: SlotId,
    /// The rows seen or counted; none for UNION ALL, which needs none.
    pub(crate) table: Option<u16>,
    /// Set when a row is to be produced.
    pub(crate) found: SlotId,
    /// What follows the operator runs for the rows of all inputs, so it is a subroutine
    /// returning through this register.
    pub(crate) ret: SlotId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetOpKind {
    Union,
    Intersect,
    Except,
}

pub(crate) struct Filter {
    pub(crate) input: Op,
    pub(crate) cond: Cond,
    /// In a subquery, an equality of `cond` that a hash join can use.
    pub(crate) key: Option<JoinKey>,
}

/// An equality of a subquery's WHERE between a value of the row outside it and one of its own row.
pub(crate) struct JoinKey {
    /// The value of the outer row, evaluated into `outer_reg`.
    pub(crate) outer: Expr,
    pub(crate) outer_reg: SlotId,
    /// The value of the inner row, evaluated into `inner_reg`.
    pub(crate) inner: Expr,
    pub(crate) inner_reg: SlotId,
    /// The rest of the WHERE.
    pub(crate) rest: Option<Cond>,
    /// The WHERE has the equality first, so the rest of it only matters for a row whose key matches.
    pub(crate) first: bool,
    /// How many times `outer` reads a name of the outer row.
    reads: usize,
    /// How many subqueries were lowered before those of the WHERE.
    subqueries: usize,
}

/// The hash join of an `EXISTS` or an `IN`.
pub(crate) struct SubqueryJoin {
    pub(crate) id: u16,
    /// The subquery is a [`Project`] of a [`Filter`] with a key. Otherwise it reads nothing of the row
    /// around it.
    pub(crate) keyed: bool,
    /// For an `IN`, its left side, evaluated into this register.
    pub(crate) member: Option<(Expr, SlotId)>,
    /// The first outer row fills the table: a run for that row alone would take as long.
    pub(crate) at_once: bool,
}

pub(crate) struct Project {
    pub(crate) input: Op,
    pub(crate) outputs: Vec<Output>,
}

/// One step of computing a projection's output registers.
pub(crate) enum Output {
    /// Evaluate `expr` into `dst`.
    Eval { dst: SlotId, expr: Expr },
    /// SELECT * of one binding: make the value in the register a tuple (`{'_1': v}` for a
    /// non-tuple, in strict mode too, as in the legacy evaluator).
    CoerceToTuple(SlotId),
    /// SELECT * of a join: merge the bindings' tuples into `dst`.
    ConcatTuples { dst: SlotId, srcs: Vec<SlotId> },
}

/// LIMIT and OFFSET: `counter` counts down the rows left to produce, `skip` those left to
/// skip.
pub(crate) struct Limit {
    pub(crate) input: Op,
    /// LIMIT's count, evaluated into `counter` before the first row: none for no limit.
    pub(crate) limit: Option<Expr>,
    pub(crate) counter: SlotId,
    /// OFFSET's count of rows to skip, evaluated into `skip`.
    pub(crate) offset: Option<Expr>,
    pub(crate) skip: SlotId,
    /// A count that is not a non-negative integer is an error, rather than ignored.
    pub(crate) strict: bool,
}

/// A cursor loop over one scan.
pub(crate) struct ScanLoop {
    pub(crate) cursor: u16,
    pub(crate) open: Open,
    /// The registers the cursor writes each row into.
    pub(crate) window: Range<SlotId>,
    /// `AT`: the register each row's position is written into.
    pub(crate) position: Option<SlotId>,
}

/// What a scan's cursor needs before `OpenCursor`.
pub(crate) enum Open {
    /// Nothing: a catalog table or literal, bound when the VM starts.
    Bound,
    /// A table function: evaluate each argument into its register, then create the cursor.
    TableFn {
        func_name: String,
        args: Vec<(SlotId, Expr)>,
    },
    /// A collection computed at runtime: evaluate `expr` into `src`, then read from it.
    Expr {
        src: SlotId,
        expr: Expr,
        /// How a value that is no collection is read.
        coercion: Coercion,
        /// Strict mode: fail unless `src` holds a collection.
        assert_collection: bool,
        /// `expr` is a graph match, whose rows the cursor reads in place.
        borrow: bool,
    },
}

/// A nested-loop join of `left` and `right` on `on` (none for CROSS JOIN).
pub(crate) struct Join {
    pub(crate) kind: JoinType,
    /// Runs the join as a hash join. A side it keeps is a [`Batch`].
    pub(crate) hash: Option<RowJoinPlan>,
    /// A FULL JOIN with `hash` runs as a LEFT JOIN by `hash`, then looks each right row up by this.
    pub(crate) back: Option<RowJoinPlan>,
    /// The conditions to evaluate for each row of `right`, for a join in `left`.
    pub(crate) right_check: Option<SourceCheck>,
    pub(crate) left: Op,
    pub(crate) right: Op,
    pub(crate) on: Option<Cond>,
    /// Outer joins: set when the current row of the preserved side found a match.
    pub(crate) matched: SlotId,
    /// Outer joins, and hash joins: what follows the join runs from more than one place, so it becomes a
    /// subroutine returning through this register.
    pub(crate) ret: SlotId,
}

/// CROSS JOIN is an INNER JOIN without ON.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum JoinType {
    Inner,
    Left,
    Right,
    Full,
}

/// A condition: `expr` evaluated into `pred`.
pub(crate) struct Cond {
    pub(crate) pred: SlotId,
    pub(crate) expr: Expr,
}

/// GROUP BY. Each row of `input` is evaluated into a record (its group keys, then its aggregate
/// inputs) and inserted into `sorter`, or folded into the aggregates of its group if that has a
/// record and needs no more (see `Groups`). The sorted records are then read back, and each run of
/// equal keys is folded into the aggregates: one row per group, in the order of the keys.
pub(crate) struct Aggregate {
    pub(crate) input: Op,
    pub(crate) sorter: u16,
    /// The record's expressions, evaluated into consecutive registers from `insert`.
    pub(crate) record_exprs: Vec<Expr>,
    pub(crate) insert: SlotId,
    /// The first register for a row's `eqg` keys.
    pub(crate) eqg_keys: SlotId,
    /// Where each sorted record is read back into.
    pub(crate) record: SlotId,
    pub(crate) key_count: u16,
    /// The current group's keys, as its first record wrote them.
    pub(crate) keys: SlotId,
    /// Set when a record starts a group.
    pub(crate) new_group: SlotId,
    pub(crate) aggs: Vec<GroupAgg>,
    /// How many rows each row of `input` stands for, when it is not one, and the register that holds it.
    pub(crate) weight: Option<(SlotId, Expr)>,
    /// GROUP AS: the group's input rows, made into a bag for each group.
    pub(crate) group_as: Option<GroupAs>,
    /// Every aggregate's accumulator registers, reset for each group.
    pub(crate) accums: Range<SlotId>,
    /// Set once the current group has a record.
    pub(crate) has_data: SlotId,
    /// A group's row is produced from two places (a change of keys, and the last group),
    /// so what follows is a subroutine returning through this register.
    pub(crate) ret: SlotId,
}

/// ORDER BY. Each row of `input` is evaluated into a record (its sort keys, then its
/// payload: every register the operators above can read) and inserted into `sorter`. The
/// sorted records are then read back, each copying its payload back into those registers.
pub(crate) struct Sort {
    pub(crate) input: Op,
    pub(crate) sorter: u16,
    /// The sort keys, evaluated into consecutive registers from `insert`.
    pub(crate) keys: Vec<Expr>,
    /// The registers carried through the sort, copied into the record after the keys.
    pub(crate) payload: Vec<SlotId>,
    pub(crate) insert: SlotId,
    /// Where each sorted record is read back into.
    pub(crate) record: SlotId,
}

/// A value computed by a subroutine of its own, into `dst`, wherever an expression reads it:
/// a subquery, or a catalog object the query names.
pub(crate) struct Subquery {
    pub(crate) body: SubqueryBody,
    pub(crate) dst: SlotId,
    /// An uncorrelated subquery (one that reads nothing of the queries around it) runs at most
    /// once: this register is set once it has.
    pub(crate) once: Option<SlotId>,
    /// The subquery is the inner side of this hash join.
    pub(crate) join: Option<SubqueryJoin>,
    /// The subquery reads nothing further out than the row around it, so its hash join stays valid when
    /// the query around it starts again.
    pub(crate) lasting: bool,
    /// The subquery is a subroutine, called wherever it is read, returning through this.
    pub(crate) ret: SlotId,
}

pub(crate) enum SubqueryBody {
    /// The collection of a query's rows (a catalog table's are `SELECT VALUE r FROM t r`).
    Rows(Collect),
    /// The bag of a graph match's rows, or MISSING or NULL for a value that is no graph.
    Graph(Box<GraphSite>),
    /// The list of an aggregate's argument over each element of a group variable.
    Group(Box<GroupSite>),
    /// A catalog object that is a single value: the one row `cursor` reads into `row`
    /// (MISSING if it has none), copied into `sorter`, whose bank holds it for the rest of the
    /// run (a source need not keep a row once its cursor closes).
    Value {
        cursor: u16,
        sorter: u16,
        row: SlotId,
    },
}

/// A graph match: `graph` is evaluated into `src`, then matched.
pub(crate) struct GraphSite {
    pub(crate) graph: Expr,
    pub(crate) src: SlotId,
    pub(crate) plan: PathPatternMatch<StringGraphTypes>,
    /// One expression per `FilterId`, each with the register it is evaluated into.
    pub(crate) filters: Vec<(Expr, SlotId)>,
    /// For each `FilterId` of a node WHERE that reads only element variables and literals,
    /// the variables it reads.
    pub(crate) node_only: Vec<Option<Vec<BindingsName<'static>>>>,
    pub(crate) kernels: Vec<KernelHint>,
    pub(crate) seeds: Vec<SeedHint>,
    /// `GRAPH_TABLE`'s columns, each with its register; none for the `(g MATCH ...)` form.
    pub(crate) columns: Option<Vec<(String, Expr, SlotId)>>,
    /// The match's value is the number of its rows, which are not built.
    pub(crate) count: bool,
    /// Set when the match gives a row per element of one variable, not per match.
    pub(crate) group: Option<MatchGroup>,
    pub(crate) declared: Vec<String>,
    /// One register per declared variable, and how the expressions of the match read it.
    pub(crate) var_regs: Vec<SlotId>,
    pub(crate) read: Rc<[Cell<VarRead>]>,
    pub(crate) paths: Vec<(usize, usize)>,
    pub(crate) reads: StoreReads,
    pub(crate) depth: u16,
}

/// An aggregate's argument over the group variable `var` of the match at `depth`.
pub(crate) struct GroupSite {
    pub(crate) depth: u16,
    pub(crate) var: usize,
    pub(crate) name: String,
    pub(crate) var_reg: SlotId,
    pub(crate) read: Rc<[Cell<VarRead>]>,
    pub(crate) element: Expr,
    pub(crate) value: SlotId,
}

/// The collection of `input`'s rows: each row (its registers `row`, copied into consecutive
/// registers from `record`) is inserted into `sorter`, then the records are collected.
pub(crate) struct Collect {
    pub(crate) input: Op,
    pub(crate) sorter: u16,
    pub(crate) row: Vec<SlotId>,
    pub(crate) record: SlotId,
    /// A struct row's attribute names, one per row register; none for a row of one value.
    pub(crate) fields: Option<Vec<String>>,
    /// The rows are in ORDER BY order, so the collection is a list.
    pub(crate) ordered: bool,
}

pub(crate) struct GroupAgg {
    /// The record register holding the aggregate's input.
    pub(crate) input: SlotId,
    /// DISTINCT: the group's inputs so far, so that only a new one is stepped.
    pub(crate) distinct: Option<GroupDistinct>,
    /// The accumulators it steps for each record (AVG keeps a sum and a count).
    pub(crate) steps: Vec<(AggFunc, SlotId)>,
    /// Finalizes the accumulators in place, from the first.
    pub(crate) finalize: AggFunc,
    pub(crate) accum: SlotId,
}

/// GROUP AS: each record's last field is its input row's FROM variables, as a tuple
/// (`{t: <t's row>, ...}`); each group's are made into a bag in `dst`.
pub(crate) struct GroupAs {
    pub(crate) field: u16,
    pub(crate) dst: SlotId,
}

/// The inputs a DISTINCT aggregate has seen in the current group.
pub(crate) struct GroupDistinct {
    pub(crate) table: u16,
    /// Set when the record's input is new.
    pub(crate) new: SlotId,
}

/// The deepest a subquery may nest. Lowering and emission recurse once per level (about
/// 30 KiB of stack each in a debug build), so this keeps them within a 2 MiB thread, the
/// default for spawned threads, with room to spare.
const MAX_SUBQUERY_DEPTH: usize = 32;

/// Lower `plan`.
pub(crate) fn lower(
    compilation_context: &CompilationContext,
    mode: EvaluationMode,
    plan: &LogicalPlan<BindingsOp>,
) -> Result<Query> {
    let mut lowerer = Lowerer {
        compilation_context,
        mode,
        next_scan_id: 0,
        next_reg: 0,
        cursors: Vec::new(),
        scans: HashMap::new(),
        scan_metadata: HashMap::new(),
        inline_scans: HashMap::new(),
        sorters: Vec::new(),
        ordered_scans: FxHashSet::default(),
        subqueries: Vec::new(),
        hash_tables: vec![],
        scopes: Vec::new(),
        globals: FxHashMap::default(),
        graph_scopes: Vec::new(),
        inner_read: Cell::new(false),
        slots_read: RefCell::default(),
        joins: 0,
        row_joins: 0,
        source_checks: 0,
        batches: 0,
        batch_joins: None,
        reach_scans: vec![graph_reach::reach_scans(plan, false)],
        reach_next: false,
        group_next: None,
    };
    let graph = PlanGraph::new(plan);
    let top = graph.single_input(graph.find_sink()?)?;
    let (root, shape) = lowerer.lower_root(&graph, top)?;

    let mut expr_scan_ids = vec![];
    let table_fn_scans = lowerer
        .scans
        .into_iter()
        .filter_map(|(id, scan)| match scan {
            ScanKind::TableFn(tf) => Some((
                id,
                TableFnScanMetadata {
                    func_name: tf.func_name,
                    layout: tf.layout,
                    arg_slots: tf.arg_slots,
                },
            )),
            ScanKind::Expr { .. } => {
                expr_scan_ids.push(id);
                None
            }
            ScanKind::Bound => None,
        })
        .collect();
    Ok(Query {
        root,
        reg_count: lowerer.next_reg,
        cursors: lowerer.cursors,
        shape,
        scan_metadata: lowerer.scan_metadata,
        inline_scans: lowerer.inline_scans,
        expr_scan_ids,
        table_fn_scans,
        sorters: lowerer.sorters,
        subqueries: lowerer.subqueries,
        hash_tables: lowerer.hash_tables,
        joins: lowerer.joins as usize,
        row_joins: lowerer.row_joins as usize,
        source_checks: lowerer.source_checks as usize,
        batches: lowerer.batches as usize,
    })
}

// ---------------------------------------------------------------------------
// Plan graph navigation helpers
// ---------------------------------------------------------------------------

/// Pre-built index for navigating the logical plan graph.
struct PlanGraph<'p> {
    plan: &'p LogicalPlan<BindingsOp>,
    /// For each node, its list of (source_node, branch_number) inputs, sorted by branch.
    inputs: FxHashMap<OpId, Vec<(OpId, u8)>>,
}

impl<'p> PlanGraph<'p> {
    fn new(plan: &'p LogicalPlan<BindingsOp>) -> Self {
        let mut inputs: FxHashMap<OpId, Vec<(OpId, u8)>> = FxHashMap::default();
        for &(src, dst, branch) in plan.flows() {
            inputs.entry(dst).or_default().push((src, branch));
        }
        // Sort inputs by branch number for deterministic ordering
        for v in inputs.values_mut() {
            v.sort_by_key(|(_, b)| *b);
        }
        PlanGraph { plan, inputs }
    }

    fn operator(&self, id: OpId) -> Result<&'p BindingsOp> {
        self.plan
            .operator(id)
            .ok_or_else(|| EngineError::InvalidPlan(format!("missing operator {:?}", id)))
    }

    /// Get the single input to a node (for linear operators like Filter, Project).
    fn single_input(&self, id: OpId) -> Result<OpId> {
        let ins = self.inputs.get(&id);
        match ins.map(|v| v.as_slice()) {
            Some(&[(src, _)]) => Ok(src),
            Some(slice) => Err(EngineError::InvalidPlan(format!(
                "expected 1 input for {:?}, got {}",
                id,
                slice.len()
            ))),
            None => Err(EngineError::InvalidPlan(format!("no inputs for {:?}", id))),
        }
    }

    /// Get the (left, right) inputs of a join or a bag operator.
    fn two_inputs(&self, id: OpId) -> Result<(OpId, OpId)> {
        match self.inputs.get(&id).map(|v| v.as_slice()) {
            Some(&[(left, 0), (right, 1)]) => Ok((left, right)),
            _ => Err(EngineError::InvalidPlan(format!(
                "expected left and right inputs for {:?}",
                id
            ))),
        }
    }

    /// Find the sink node (the node with no outgoing edges that is a Sink).
    fn find_sink(&self) -> Result<OpId> {
        let mut sink = None;
        for (id, op) in self.plan.operators_by_id() {
            if matches!(op, BindingsOp::Sink) {
                if sink.is_some() {
                    return Err(EngineError::InvalidPlan("multiple sinks".to_string()));
                }
                sink = Some(id);
            }
        }
        sink.ok_or_else(|| EngineError::InvalidPlan("no sink node found".to_string()))
    }

    /// The operator whose rows are a subquery's: the one that flows into no other. A
    /// subquery's plan has no sink.
    fn subquery_top(&self) -> Result<OpId> {
        let mut tops = self
            .plan
            .operators_by_id()
            .map(|(id, _)| id)
            .filter(|&id| self.plan.flows().iter().all(|&(src, _, _)| src != id));
        match (tops.next(), tops.next()) {
            (Some(top), None) => Ok(top),
            _ => Err(EngineError::InvalidPlan(
                "subquery plan without a single top operator".to_string(),
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Lowering
// ---------------------------------------------------------------------------

struct Lowerer<'a> {
    compilation_context: &'a CompilationContext,
    mode: EvaluationMode,
    next_scan_id: u64,
    /// The register allocator: the first register not yet assigned.
    next_reg: u16,
    /// Index = cursor_id.
    cursors: Vec<CursorInfo>,
    scans: HashMap<ScanId, ScanKind>,
    scan_metadata: HashMap<ScanId, ScanMetadata>,
    inline_scans: HashMap<ScanId, Vec<ValueOwned>>,
    /// Index = sorter_id.
    sorters: Vec<SorterMetadata>,
    /// The scans whose rows are in an order known when the query compiles (a catalog table
    /// that is a list, a list literal); any other's order is known when its cursor opens.
    ordered_scans: FxHashSet<ScanId>,
    subqueries: Vec<Subquery>,
    hash_tables: Vec<KeyForm>,
    /// While lowering a subquery: the scopes of the queries around it, outermost first.
    scopes: Vec<OuterScope>,
    /// The catalog objects the query names in its expressions, read at most once per run
    /// however many places name them: each one's subquery.
    globals: FxHashMap<ObjectId, Expr>,
    /// The graph matches whose WHERE clauses and columns are being lowered, innermost last.
    graph_scopes: Vec<GraphScope>,
    /// Set when an expression reads a name of the query it is in.
    inner_read: Cell<bool>,
    /// The registers that names resolved to, in the order they were read.
    slots_read: RefCell<Vec<SlotId>>,
    joins: u16,
    row_joins: u16,
    source_checks: u16,
    batches: u16,
    /// While an expression that runs once per row of an operator is lowered: the hash joins it
    /// has so far. The operator's input then becomes a [`Batch`].
    batch_joins: Option<Vec<u16>>,
    /// For the plan being lowered, and each plan around it, the scans whose graph match may
    /// run as reachability ([`graph_reach::reach_scans`]), as `partiql-eval` runs them.
    reach_scans: Vec<FxHashSet<OpId>>,
    /// Set while such a scan's expression is lowered; its graph match takes it.
    reach_next: bool,
    /// Set while the scan of a graph match that [`graph_lower::grouped_graph_match`] rewrote is
    /// lowered; its graph match takes it, and is lowered as the rewritten one.
    group_next: Option<(GraphMatchExpr, MatchGroup)>,
}

/// A graph match whose expressions are being lowered.
struct GraphScope {
    /// How many of its variables are element variables, and how many it has with its path
    /// variables.
    elements: usize,
    total: usize,
    /// One register per declared variable, and how the expressions read it.
    regs: Vec<SlotId>,
    read: Rc<[Cell<VarRead>]>,
}

/// The names of a query around the subquery being lowered.
struct OuterScope {
    resolver: ResolverKind,
    /// Set when the subquery lowered with this scope pushed (or one inside it) reads a name of
    /// this scope or one further out.
    correlated: Cell<bool>,
    /// How many times a name of this scope was read.
    reads: Cell<usize>,
}

/// What reads a subquery's rows.
#[derive(Clone, Copy)]
enum Reader<'e> {
    /// `EXISTS`, which reads only whether there is one.
    Exists,
    /// `value IN`, which compares each with this value.
    In(&'e ValueExpr),
    Other,
}

/// A lowered operator, with what the operators above it see of its rows.
struct Lowered {
    op: Op,
    /// The names of the row's bindings.
    resolver: ResolverKind,
    /// The shape of a result row, once a projection has set it.
    shape: Option<Shape>,
    /// The rows are in ORDER BY order, so the result is a list.
    ordered: bool,
}

impl Lowered {
    fn new(op: Op, resolver: ResolverKind, shape: Option<Shape>) -> Self {
        Lowered {
            op,
            resolver,
            shape,
            ordered: false,
        }
    }

    /// A projection of `input`. Its rows have no bindings: nothing above reads names.
    fn projected(input: Op, outputs: Vec<Output>, shape: Shape) -> Self {
        Lowered::new(
            Op::Project(Box::new(Project { input, outputs })),
            ResolverKind::Empty,
            Some(shape),
        )
    }
}

/// Where a scan's rows come from, as far as emission is concerned.
enum ScanKind {
    /// A catalog table or literal, bound when the VM starts.
    Bound,
    TableFn(TableFnScan),
    /// A collection computed at runtime by the scan's expression into `src`, or MISSING when
    /// `unbound` (a global name that is no table; strict mode then rejects it).
    Expr {
        src: SlotId,
        unbound: bool,
    },
}

struct TableFnScan {
    func_name: String,
    layout: ScanLayout,
    arguments: Vec<ValueExpr>,
    arg_slots: Vec<SlotId>,
}

/// A FROM subtree with its cursors and registers assigned, before its expressions are
/// lowered (they may read any binding of the FROM clause).
enum Layout<'p> {
    Scan(ScanSlots<'p>),
    Join(Box<JoinLayout<'p>>),
}

impl Layout<'_> {
    /// The registers that the rows of the subtree are in.
    fn registers(&self) -> Vec<SlotId> {
        match self {
            Layout::Scan(scan) => scan.window.clone().chain(scan.position).collect(),
            Layout::Join(join) => {
                let mut regs = join.left.registers();
                regs.extend(join.right.registers());
                regs
            }
        }
    }
}

/// The WHERE of a FROM clause, in which the joins without an ON look for an equality.
struct FromFilter<'p> {
    condition: &'p ValueExpr,
    /// The names of the whole FROM clause.
    names: &'p ResolverKind,
}

struct ScanSlots<'p> {
    scan_id: ScanId,
    /// The scan's expression, lowered when the cursor opens if it is computed at runtime.
    expr: &'p ValueExpr,
    binding: PipelineSlotResolver,
    cursor: u16,
    window: Range<SlotId>,
    position: Option<SlotId>,
    /// The scan's graph match may run as reachability.
    reach: bool,
}

struct JoinLayout<'p> {
    kind: JoinType,
    on: Option<&'p ValueExpr>,
    left: Layout<'p>,
    right: Layout<'p>,
}

impl<'a> Lowerer<'a> {
    fn alloc(&mut self, count: usize) -> Result<Range<SlotId>> {
        let start = self.next_reg;
        self.next_reg = u16::try_from(count)
            .ok()
            .and_then(|count| start.checked_add(count))
            .ok_or(EngineError::TooLarge("registers"))?;
        Ok(start..self.next_reg)
    }

    fn alloc_reg(&mut self) -> Result<SlotId> {
        Ok(self.alloc(1)?.start)
    }

    fn add_hash_table(&mut self, form: KeyForm) -> Result<u16> {
        let table = u16::try_from(self.hash_tables.len())
            .map_err(|_| EngineError::TooLarge("hash tables"))?;
        self.hash_tables.push(form);
        Ok(table)
    }

    fn alloc_scan_id(&mut self) -> ScanId {
        let id = ScanId::new(self.next_scan_id);
        self.next_scan_id += 1;
        id
    }

    /// Register a cursor reading `scan_id` into the registers of `window`.
    /// `row_present` is the binding's register of that name, the last of them, which no source writes.
    fn add_cursor(
        &mut self,
        scan_id: ScanId,
        window: Range<SlotId>,
        row_present: Option<SlotId>,
    ) -> Result<u16> {
        let cursor_id = count_u16(self.cursors.len(), "cursors")?;
        let ordered = self.ordered_scans.contains(&scan_id);
        self.cursors.push(CursorInfo {
            scan_id,
            slot_base: window.start,
            ordered,
            row_present,
            width: count_u16(
                window.len() - usize::from(row_present.is_some()),
                "fields of a scan",
            )?,
        });
        Ok(cursor_id)
    }

    /// Lower the operators from `top` (just below the sink) down to the query's sources.
    fn lower_root(&mut self, graph: &PlanGraph<'_>, top: OpId) -> Result<(Root, Shape)> {
        if let BindingsOp::ExprQuery(eq) = graph.operator(top)? {
            return self.lower_expr_query(eq);
        }
        let lowered = self.lower_op(graph, top, &mut CompileContext::new())?;
        let shape = lowered
            .shape
            .unwrap_or(Shape::Bag(RowShape::Register(0, PhysicalType::Dynamic)));
        Ok((Root::Rows(lowered.op), shape))
    }

    /// Lower the operator `id` and everything below it. `ctx` collects the fields of FROM
    /// bindings that the operators above read, so that the scans load only those: each
    /// operator adds its own before lowering its input.
    fn lower_op(
        &mut self,
        graph: &PlanGraph<'_>,
        id: OpId,
        ctx: &mut CompileContext,
    ) -> Result<Lowered> {
        let op = graph.operator(id)?;
        if let BindingsOp::Scan(_) | BindingsOp::Join(_) = op {
            return self.lower_scan(graph, id, ctx, None);
        }
        if let BindingsOp::BagOp(bag_op) = op {
            return self.lower_set_op(graph, id, bag_op);
        }

        if let BindingsOp::GroupBy(_) = op {
            if let Some(counted) = self.lower_graph_count(graph, id, op)? {
                return Ok(counted);
            }
        }

        let weight = self.group_graph_match(graph, id, op)?;

        // What the operators above read, before this operator adds its own reads
        let read_above = matches!(op, BindingsOp::OrderBy(_)).then(|| ctx.clone());
        extract_fields(op, ctx);
        if let Some(weight) = &weight {
            ExprFieldExtractor::new(ctx).extract(weight);
        }
        let input = graph.single_input(id)?;
        let input = match (op, graph.operator(input)?) {
            (BindingsOp::Filter(filter), BindingsOp::Join(_)) => {
                self.lower_scan(graph, input, ctx, Some(&filter.expr))?
            }
            _ => self.lower_op(graph, input, ctx)?,
        };
        if self.group_next.take().is_some() {
            return Err(EngineError::InvalidPlan(
                "a grouped graph match that no scan ran".to_string(),
            ));
        }
        self.lower_op_over(op, input, read_above, ctx, weight.as_deref())
    }

    /// Lower a FROM clause. `filter` is the WHERE right above it, if any.
    fn lower_scan(
        &mut self,
        graph: &PlanGraph<'_>,
        id: OpId,
        ctx: &mut CompileContext,
        filter: Option<&ValueExpr>,
    ) -> Result<Lowered> {
        let (resolver, layout) = self.layout_from(graph, id, ctx)?;
        let filter = filter.map(|condition| FromFilter {
            condition,
            names: &resolver,
        });
        let op = self.lower_from(&layout, &mut vec![], filter.as_ref())?;
        Ok(Lowered::new(op, resolver, None))
    }

    /// Lower `op`, whose input is lowered. `read_above` is what the operators above an
    /// `ORDER BY` read, `read` what `op` and they read, and `weight` how many rows each row that
    /// a `GROUP BY` reads stands for. This is apart from [`Self::lower_op`], which recurses once
    /// per operator, so that what one operator needs is on the stack once.
    fn lower_op_over(
        &mut self,
        op: &BindingsOp,
        input: Lowered,
        read_above: Option<CompileContext>,
        read: &CompileContext,
        weight: Option<&ValueExpr>,
    ) -> Result<Lowered> {
        let Lowered {
            op: input,
            resolver,
            shape,
            ordered,
        } = input;
        let mut lowered = match op {
            BindingsOp::Filter(filter) => {
                self.batch_joins = Some(vec![]);
                let subqueries = self.subqueries.len();
                let cond = self.lower_cond(&filter.expr, &resolver)?;
                let input = self.batch(input, &resolver, read)?;
                let key = self.join_key(&filter.expr, &cond, &resolver, subqueries)?;
                let op = match input {
                    // `FROM t, s WHERE t.a = s.a` is `FROM t JOIN s ON t.a = s.a`. With a key, or a batch for
                    // the hash joins of its subqueries, the filter stays, and the join only leaves out pairs.
                    Op::Join(mut join) if is_joined_by_filter(&join) && key.is_none() => {
                        join.on = Some(cond);
                        Op::Join(join)
                    }
                    input => Op::Filter(Box::new(Filter { input, cond, key })),
                };
                Lowered::new(op, resolver, shape)
            }
            BindingsOp::Having(having) => {
                self.batch_joins = Some(vec![]);
                let cond = self.lower_cond(&having.expr, &resolver)?;
                let input = self.batch(input, &resolver, read)?;
                let key = None;
                Lowered::new(
                    Op::Filter(Box::new(Filter { input, cond, key })),
                    resolver,
                    shape,
                )
            }
            BindingsOp::Project(project) => {
                self.batch_joins = Some(vec![]);
                let (outputs, shape) = self.lower_project(project, &resolver)?;
                let input = self.batch(input, &resolver, read)?;
                Lowered::projected(input, outputs, shape)
            }
            BindingsOp::ProjectValue(pv) => {
                self.batch_joins = Some(vec![]);
                let dst = self.alloc_reg()?;
                let outputs = vec![Output::Eval {
                    dst,
                    expr: self.lower_expr(&pv.expr, &resolver)?,
                }];
                let input = self.batch(input, &resolver, read)?;
                let shape = Shape::Bag(RowShape::Register(dst as usize, PhysicalType::Dynamic));
                Lowered::projected(input, outputs, shape)
            }
            BindingsOp::ProjectAll(_) => {
                let (outputs, dst) = self.lower_project_all(&resolver)?;
                let shape = Shape::Bag(RowShape::Register(dst as usize, PhysicalType::Dynamic));
                Lowered::projected(input, outputs, shape)
            }
            BindingsOp::LimitOffset(lo) => {
                // The counts are expressions of nothing in the query (`LIMIT 2 * 3`), checked
                // when run; a negative literal is an error now, in either mode
                let mut count = |expr: &Option<ValueExpr>| {
                    let Some(expr) = expr else {
                        return Ok(None);
                    };
                    if negative_literal(expr) {
                        return Err(EngineError::InvalidPlan(
                            "LIMIT and OFFSET take a non-negative integer".to_string(),
                        ));
                    }
                    self.lower_expr(expr, &ResolverKind::Empty).map(Some)
                };
                let (limit, offset) = (count(&lo.limit)?, count(&lo.offset)?);
                let limit = Limit {
                    input,
                    limit,
                    counter: self.alloc_reg()?,
                    offset,
                    skip: self.alloc_reg()?,
                    strict: self.mode == EvaluationMode::Strict,
                };
                Lowered::new(Op::Limit(Box::new(limit)), resolver, shape)
            }
            BindingsOp::GroupBy(group_by) => {
                let (aggregate, grouped) =
                    self.lower_group_by(group_by, input, &resolver, weight)?;
                Lowered::new(Op::Aggregate(Box::new(aggregate)), grouped, shape)
            }
            BindingsOp::Distinct => {
                let shape = shape.ok_or_else(|| {
                    EngineError::InvalidPlan("DISTINCT without a projection".to_string())
                })?;
                let (input, key, form) = self.row_key(input, shape.row_shape())?;
                let distinct = Distinct {
                    input,
                    table: self.add_hash_table(form)?,
                    key,
                    new: self.alloc_reg()?,
                };
                Lowered::new(Op::Distinct(Box::new(distinct)), resolver, Some(shape))
            }
            BindingsOp::OrderBy(order_by) => {
                let read_above = read_above.unwrap_or_default();
                let sort = self.lower_order_by(order_by, input, &resolver, &read_above)?;
                let mut sorted = Lowered::new(Op::Sort(Box::new(sort)), resolver, shape);
                sorted.ordered = true;
                sorted
            }
            other => {
                return Err(EngineError::InvalidPlan(format!(
                    "unsupported operator in pipeline: {:?}",
                    std::mem::discriminant(other)
                )))
            }
        };
        // The operators above a sort keep its order
        if ordered {
            lowered.ordered = true;
            lowered.shape = lowered.shape.map(|shape| match shape {
                Shape::Bag(row) => Shape::List(row),
                shape => shape,
            });
        }
        Ok(lowered)
    }

    /// `input`, or a [`Batch`] of its rows if the expressions just lowered over it have hash joins.
    fn batch(&mut self, input: Op, names: &ResolverKind, read: &CompileContext) -> Result<Op> {
        let joins = self.batch_joins.take().unwrap_or_default();
        if joins.is_empty() {
            return Ok(input);
        }
        let id = next_join_id(&mut self.batches)?;
        Ok(Op::Batch(Box::new(Batch {
            input,
            id,
            // The others may hold a row whose memory was freed
            regs: names.registers_read(read),
            joins,
            row_join: None,
        })))
    }

    /// The first equality of a WHERE that a hash join can use: `expr`, lowered as `cond` with
    /// `names`, is it or an `AND` with it. One side reads names of the query around this one, and
    /// the other the query's own.
    fn join_key(
        &mut self,
        expr: &ValueExpr,
        cond: &Cond,
        names: &ResolverKind,
        subqueries: usize,
    ) -> Result<Option<JoinKey>> {
        let mut conditions = vec![];
        let (mut expr, mut lowered) = (expr, &cond.expr);
        while let (
            ValueExpr::BinaryExpr(BinaryOp::And, left, right),
            Expr::Logical {
                dominant: false,
                left: lowered_left,
                right: lowered_right,
                ..
            },
        ) = (expr, lowered)
        {
            conditions.push((&**right, &**lowered_right));
            (expr, lowered) = (&**left, &**lowered_left);
        }
        conditions.push((expr, lowered));
        conditions.reverse();

        let mut found = None;
        for (i, (condition, _)) in conditions.iter().enumerate() {
            if let ValueExpr::BinaryExpr(BinaryOp::Eq, left, right) = condition {
                if let Some(sides) = self.join_sides(left, right, names)? {
                    found = Some((i, sides));
                    break;
                }
            }
        }
        let Some((i, (outer, inner, reads))) = found else {
            return Ok(None);
        };
        conditions.remove(i);
        // `AND` refuses a value that is no boolean in strict mode, and a lone condition does not
        let boolean = conditions
            .iter()
            .all(|(condition, _)| condition.is_boolean_or_unknown());
        if self.mode == EvaluationMode::Strict && !boolean {
            return Ok(None);
        }
        let rest = conditions
            .into_iter()
            .map(|(condition, lowered)| (condition.is_boolean_or_unknown(), lowered.clone()))
            .reduce(|(_, left), (skip, right)| {
                let and = Expr::Logical {
                    dominant: false,
                    left: left.into(),
                    right: right.into(),
                    skip,
                };
                (true, and)
            });
        let rest = match rest {
            Some((_, expr)) => Some(Cond {
                pred: self.alloc_reg()?,
                expr,
            }),
            None => None,
        };
        Ok(Some(JoinKey {
            outer,
            outer_reg: self.alloc_reg()?,
            inner,
            inner_reg: self.alloc_reg()?,
            rest,
            first: i == 0 && boolean,
            reads,
            subqueries,
        }))
    }

    /// The sides of an equality that a hash join can use, the outer row's first, and how many times it
    /// reads a name of that row.
    fn join_sides(
        &mut self,
        left: &ValueExpr,
        right: &ValueExpr,
        names: &ResolverKind,
    ) -> Result<Option<(Expr, Expr, usize)>> {
        let mut refs = ExprRefs::default();
        expr_refs(left, &mut refs);
        expr_refs(right, &mut refs);
        if self.scopes.is_empty() || !refs.is_empty() {
            return Ok(None);
        }
        let (left, left_outer, left_inner) = self.join_side(left, names)?;
        let (right, right_outer, right_inner) = self.join_side(right, names)?;
        Ok(match (left_outer, left_inner, right_outer, right_inner) {
            (reads @ 1.., false, 0, true) => Some((left, right, reads)),
            (0, true, reads @ 1.., false) => Some((right, left, reads)),
            _ => None,
        })
    }

    /// `expr`, which was lowered before as a part of the WHERE, lowered by itself: with how many times it
    /// reads a name of the query around this one, and whether it reads one of this query.
    fn join_side(&mut self, expr: &ValueExpr, names: &ResolverKind) -> Result<(Expr, usize, bool)> {
        let reads = |lowerer: &Self| lowerer.scopes.last().map_or(0, |scope| scope.reads.get());
        let before = reads(self);
        self.inner_read.set(false);
        let lowered = self.lower_expr(expr, names)?;
        let after = reads(self);
        // They count the reads of the subquery as it runs without the join
        if let Some(scope) = self.scopes.last() {
            scope.reads.set(before);
        }
        Ok((lowered, after - before, self.inner_read.get()))
    }

    /// The hash join whose inner side is the subquery `lowered`, if there can be one: it reads the row
    /// around it, in `scope`, only in the key it filters its rows by. Without a key, an `IN` compares each
    /// row with the same values, whatever the row around it.
    fn subquery_join(
        &mut self,
        lowered: &Lowered,
        scope: &OuterScope,
        reader: Reader<'_>,
        names: &ResolverKind,
    ) -> Result<Option<SubqueryJoin>> {
        let key = lowered.op.join_key();
        // The WHERE without the key passes more rows. A subquery that runs for each of them could
        // take longer than the join saves
        let repeats = |key: &JoinKey| {
            let mut inside = self.subqueries[key.subqueries..].iter();
            inside.any(|subquery| subquery.once.is_none() && subquery.join.is_none())
        };
        if scope.reads.get() != key.map_or(0, |key| key.reads) || key.is_some_and(repeats) {
            return Ok(None);
        }
        let keyed = key.is_some();
        let row = lowered.shape.as_ref().map(Shape::row_shape);
        let is_one_value = matches!(row, Some(RowShape::Register(..)));
        let member = match reader {
            Reader::Exists if keyed => None,
            Reader::In(value) if self.batch_joins.is_some() && is_one_value => {
                let mut refs = ExprRefs::default();
                expr_refs(value, &mut refs);
                if !refs.is_empty() {
                    return Ok(None);
                }
                let (value, ..) = self.join_side(value, names)?;
                Some((value, self.alloc_reg()?))
            }
            _ => return Ok(None),
        };
        let at_once = !keyed || lowered.op.filters_graph(&self.subqueries);
        let id = self.add_join()?;
        Ok(id.map(|id| SubqueryJoin {
            id,
            keyed,
            member,
            at_once,
        }))
    }

    /// Lower a bag operator. Its rows are values (a projection's row made into one), and it
    /// reads nothing of its inputs' bindings.
    fn lower_set_op(&mut self, graph: &PlanGraph<'_>, id: OpId, bag_op: &BagOp) -> Result<Lowered> {
        let kind = set_op_kind(&bag_op.bag_op)?;
        let row = self.alloc_reg()?;
        let mut inputs = vec![];
        for id in set_op_inputs(graph, id, bag_op)? {
            inputs.push(self.lower_operand(graph, id, row)?);
        }
        self.set_op_over(kind, bag_op.setq == SetQuantifier::Distinct, inputs, row)
    }

    /// The bag operator over `inputs`. This is apart from [`Self::lower_set_op`], which recurses
    /// once per operator, so that what one operator needs is on the stack once.
    fn set_op_over(
        &mut self,
        kind: SetOpKind,
        distinct: bool,
        inputs: Vec<Op>,
        row: SlotId,
    ) -> Result<Lowered> {
        let table = match (kind, distinct) {
            (SetOpKind::Union, false) => None,
            _ => Some(self.add_hash_table(KeyForm::Values)?),
        };
        let set_op = SetOp {
            kind,
            distinct,
            inputs,
            row,
            table,
            found: self.alloc_reg()?,
            ret: self.alloc_reg()?,
        };
        Ok(Lowered::new(
            Op::SetOperator(Box::new(set_op)),
            ResolverKind::Empty,
            Some(Shape::Bag(RowShape::Register(
                row as usize,
                PhysicalType::Dynamic,
            ))),
        ))
    }

    /// An operand of a bag operator, writing each of its rows, as one value, into `row`: a
    /// query's rows, or the elements of a value (coerced to a bag as RFC-0007 does).
    fn lower_operand(&mut self, graph: &PlanGraph<'_>, id: OpId, row: SlotId) -> Result<Op> {
        match graph.operator(id)? {
            BindingsOp::ExprQuery(query) => self.lower_value_operand(query, row),
            BindingsOp::BagOp(bag_op) => operand_values(self.lower_set_op(graph, id, bag_op)?, row),
            _ => {
                let lowered = self.lower_op(graph, id, &mut CompileContext::new())?;
                operand_values(lowered, row)
            }
        }
    }

    fn lower_value_operand(&mut self, query: &ExprQuery, row: SlotId) -> Result<Op> {
        // A catalog table streams its rows, as in FROM
        if let Some(scan) = self.table_operand(&query.expr, row)? {
            return Ok(scan);
        }
        let expr = self.lower_expr(&query.expr, &ResolverKind::Empty)?;
        let src = self.alloc_reg()?;
        let scan_id = self.whole_value_scan(ScanKind::Expr {
            src,
            unbound: false,
        });
        Ok(Op::Scan(ScanLoop {
            cursor: self.add_cursor(scan_id, row..row + 1, None)?,
            open: Open::Expr {
                src,
                expr,
                coercion: Coercion::SetOp,
                assert_collection: self.mode == EvaluationMode::Strict,
                borrow: false,
            },
            window: row..row + 1,
            position: None,
        }))
    }

    /// A scan of the catalog table `expr` names, its rows read into `row`, if it names one.
    fn table_operand(&mut self, expr: &ValueExpr, row: SlotId) -> Result<Option<Op>> {
        let Some(db_ref) = global_ref(expr) else {
            return Ok(None);
        };
        let Ok((catalog_id, handle)) = self.resolve_catalog_table(&db_ref) else {
            return Ok(None);
        };
        // A single value is coerced as any other operand's value is
        if !handle.is_collection() {
            return Ok(None);
        }
        let scan_id = self.alloc_scan_id();
        let object_id = ObjectId::new(catalog_id, handle.entry_id);
        self.scan_metadata.insert(
            scan_id,
            ScanMetadata {
                layout: whole_value_layout(),
                object_id,
            },
        );
        self.scans.insert(scan_id, ScanKind::Bound);
        Ok(Some(Op::Scan(ScanLoop {
            cursor: self.add_cursor(scan_id, row..row + 1, None)?,
            open: Open::Bound,
            window: row..row + 1,
            position: None,
        })))
    }

    /// The registers that tell a projection's rows apart: those of its values when its
    /// attribute names are fixed and distinct (so rows are equal exactly when they are), else
    /// the row made into one value (by a projection added to `input`).
    fn row_key(&mut self, input: Op, row: &RowShape) -> Result<(Op, Vec<SlotId>, KeyForm)> {
        if let Some(regs) = fixed_row_registers(row) {
            let form = match row {
                RowShape::Register(..) => KeyForm::Values,
                RowShape::Struct(_) => KeyForm::Attributes,
            };
            return Ok((input, regs, form));
        }
        let dst = self.alloc_reg()?;
        let outputs = vec![Output::Eval {
            dst,
            expr: row_value(row),
        }];
        let project = Op::Project(Box::new(Project { input, outputs }));
        Ok((project, vec![dst], KeyForm::Values))
    }

    /// Lay out a FROM subtree: compile its scans, give each a cursor and a window of
    /// registers, and resolve its bindings.
    fn layout_from<'p>(
        &mut self,
        graph: &PlanGraph<'p>,
        id: OpId,
        ctx: &mut CompileContext,
    ) -> Result<(ResolverKind, Layout<'p>)> {
        match graph.operator(id)? {
            BindingsOp::Scan(scan) => self.layout_scan(id, scan, ctx),
            BindingsOp::Join(join) => self.layout_join(graph, id, join, ctx),
            other => Err(EngineError::InvalidPlan(format!(
                "unsupported FROM source: {:?}",
                std::mem::discriminant(other)
            ))),
        }
    }

    fn layout_scan<'p>(
        &mut self,
        id: OpId,
        scan: &'p Scan,
        ctx: &mut CompileContext,
    ) -> Result<(ResolverKind, Layout<'p>)> {
        let (scan_id, binding, width) = self.compile_scan(scan, ctx)?;
        let window = self.alloc(width)?;
        let mut binding = binding.shifted(window.start);
        // `AT i`: each row's position, in a register of its own
        let position = match scan.at_key {
            Some(_) => Some(self.alloc_reg()?),
            None => None,
        };
        binding.at_slot = position;
        let slots = ScanSlots {
            scan_id,
            expr: &scan.expr,
            binding: binding.clone(),
            cursor: self.add_cursor(scan_id, window.clone(), binding.row_present)?,
            window,
            position,
            reach: self
                .reach_scans
                .last()
                .is_some_and(|scans| scans.contains(&id)),
        };
        Ok((ResolverKind::Pipeline(binding), Layout::Scan(slots)))
    }

    fn layout_join<'p>(
        &mut self,
        graph: &PlanGraph<'p>,
        id: OpId,
        join: &'p LogicalJoin,
        ctx: &mut CompileContext,
    ) -> Result<(ResolverKind, Layout<'p>)> {
        let (left_id, right_id) = graph.two_inputs(id)?;
        {
            let mut extractor = ExprFieldExtractor::new(ctx);
            if let Some(on) = &join.on {
                extractor.extract(on);
            }
            // A lateral right side (`FROM t, t.arr x`) reads fields of the left side.
            for expr in from_source_exprs(graph, right_id)? {
                extractor.extract(expr);
            }
        }
        let (left_resolver, left) = self.layout_from(graph, left_id, ctx)?;
        let (right_resolver, right) = self.layout_from(graph, right_id, ctx)?;
        let mut bindings = left_resolver.into_bindings()?;
        bindings.extend(right_resolver.into_bindings()?);
        let layout = Layout::Join(Box::new(JoinLayout {
            kind: match join.kind {
                JoinKind::Inner | JoinKind::Cross => JoinType::Inner,
                JoinKind::Left => JoinType::Left,
                JoinKind::Right => JoinType::Right,
                JoinKind::Full => JoinType::Full,
                _ => {
                    return Err(EngineError::InvalidPlan(format!(
                        "unsupported join kind: {:?}",
                        join.kind
                    )))
                }
            },
            on: join.on.as_ref(),
            left,
            right,
        }));
        Ok((ResolverKind::Multi(bindings), layout))
    }

    /// Lower a laid-out FROM subtree. `left` holds the bindings to its left, in FROM order;
    /// the subtree's own are appended. A scan's source sees only the bindings to its left
    /// (`FROM t, t.arr x`), and a join's ON those of both its sides as well, so a name a
    /// binding shadows still reaches an enclosing query (`(SELECT ... FROM e.items e)`).
    fn lower_from(
        &mut self,
        layout: &Layout<'_>,
        left: &mut Vec<PipelineSlotResolver>,
        filter: Option<&FromFilter<'_>>,
    ) -> Result<Op> {
        match layout {
            Layout::Scan(scan) => self.lower_from_scan(scan, left),
            Layout::Join(join) => self.lower_from_join(join, left, filter),
        }
    }

    fn lower_from_scan(
        &mut self,
        scan: &ScanSlots<'_>,
        left: &mut Vec<PipelineSlotResolver>,
    ) -> Result<Op> {
        self.reach_next = scan.reach;
        let open = self.lower_open(scan.scan_id, scan.expr, &scope_of(left.clone()));
        self.reach_next = false;
        let open = open?;
        left.push(scan.binding.clone());
        Ok(Op::Scan(ScanLoop {
            cursor: scan.cursor,
            open,
            window: scan.window.clone(),
            position: scan.position,
        }))
    }

    fn lower_from_join(
        &mut self,
        join: &JoinLayout<'_>,
        left: &mut Vec<PipelineSlotResolver>,
        filter: Option<&FromFilter<'_>>,
    ) -> Result<Op> {
        if let (Some(filter), JoinType::Inner, None) = (filter, join.kind, join.on) {
            return self.lower_comma_joins(join, left, filter);
        }
        let before = left.len();
        let left_op = self.lower_from(&join.left, left, None)?;
        let read_before = self.slots_read.borrow().len();
        let right_op = match join.kind {
            // Only a right side nested in the left one may read it. RIGHT and FULL JOIN
            // also run the right side on its own (before the left, or after the left's
            // cursor is done), where the left's registers hold no row.
            JoinType::Right | JoinType::Full => {
                let mut outer = left[..before].to_vec();
                let right_op = self.lower_from(&join.right, &mut outer, None)?;
                left.extend(outer.drain(before..));
                right_op
            }
            JoinType::Inner | JoinType::Left => self.lower_from(&join.right, left, None)?,
        };
        self.lower_join_over(join, (left_op, right_op), read_before, left)
    }

    /// Lower `join`, whose sides are lowered. The right one's code starts at `read_before` in
    /// `slots_read`. This is apart from [`Self::lower_from_join`], which recurses once per source, so that what
    /// one join needs is on the stack once.
    #[inline(never)]
    fn lower_join_over(
        &mut self,
        join: &JoinLayout<'_>,
        (left_op, right_op): (Op, Op),
        read_before: usize,
        left: &[PipelineSlotResolver],
    ) -> Result<Op> {
        let resolver = scope_of(left.to_vec());
        // The left side's registers were assigned before the right side's
        let left_regs = join.left.registers();
        let is_left = |slot: &SlotId| left_regs.contains(slot);
        let is_lateral = self.slots_read.borrow()[read_before..].iter().any(is_left);
        let on = join
            .on
            .map(|on| self.lower_cond(on, &resolver))
            .transpose()?;
        let on_keys = join.on.filter(|_| !is_lateral);
        let mut plan =
            |kind| on_keys.map_or(Ok(None), |on| self.row_join(join, kind, on, &resolver));
        let hash = plan(join.kind)?;
        let back = match (join.kind, &hash) {
            (JoinType::Full, Some(_)) => plan(JoinType::Right)?,
            _ => None,
        };
        let (keeps_left, keeps_right) = match join.kind {
            JoinType::Right => (None, hash.as_ref()),
            _ => (hash.as_ref(), back.as_ref()),
        };
        let left_op = match keeps_left {
            Some(plan) => plan.kept_side(left_op, join.left.registers()),
            None => left_op,
        };
        let right_op = match keeps_right {
            Some(plan) => plan.kept_side(right_op, join.right.registers()),
            None => right_op,
        };
        Ok(Op::Join(Box::new(Join {
            kind: join.kind,
            hash,
            back,
            right_check: None,
            left: left_op,
            right: right_op,
            on,
            matched: self.alloc_reg()?,
            ret: self.alloc_reg()?,
        })))
    }

    /// Whether `layout` is a table of the catalog, or a literal collection.
    ///
    /// In strict mode, a FROM source that is no collection is an error of the compilation for these two.
    fn is_table(&self, layout: &Layout<'_>) -> bool {
        match layout {
            Layout::Scan(scan) => matches!(self.scans[&scan.scan_id], ScanKind::Bound),
            Layout::Join(_) => false,
        }
    }

    /// Lower `join` and the joins to its left that have no ON either, for each of which `filter` may have an
    /// equality (`FROM a, b, c WHERE a.x = b.x AND b.y = c.y`). They are lowered in a loop.
    ///
    /// Without a pair of the rows before it, a source is not read. The first row of a join makes all its pairs, so an
    /// error of reading a table still shows. A computed source can fail on a later pair only, so the joins before it
    /// are left as they are.
    #[inline(never)]
    fn lower_comma_joins(
        &mut self,
        join: &JoinLayout<'_>,
        left: &mut Vec<PipelineSlotResolver>,
        filter: &FromFilter<'_>,
    ) -> Result<Op> {
        let mut joins = vec![join];
        let mut last = join;
        while let (true, Layout::Join(next)) = (self.is_table(&last.right), &last.left) {
            if next.kind != JoinType::Inner || next.on.is_some() {
                break;
            }
            joins.push(next);
            last = next;
        }
        joins.reverse();

        let mut op = self.lower_from(&last.left, left, None)?;
        let mut regs = last.left.registers();
        let mut sources: FxHashMap<SlotId, usize> = regs.iter().map(|&reg| (reg, 0)).collect();
        let (mut rights, mut may_join) = (vec![], vec![false]);
        for (i, join) in joins.into_iter().enumerate() {
            let before = self.slots_read.borrow().len();
            let right = self.lower_from(&join.right, left, None)?;
            let read = self.slots_read.borrow();
            let is_lateral = read[before..].iter().any(|reg| sources.contains_key(reg));
            may_join.push(!is_lateral);
            let right_regs = join.right.registers();
            sources.extend(right_regs.iter().map(|&reg| (reg, i + 1)));
            rights.push((right, right_regs));
        }

        let plan = self.plan_joins(filter.condition, filter.names, &sources, &may_join)?;
        let mut checks = vec![];
        for conditions in plan.sources {
            checks.push(match conditions.is_empty() {
                true => None,
                false => Some(SourceCheck {
                    id: next_join_id(&mut self.source_checks)?,
                    checks: conditions,
                    reg: self.alloc_reg()?,
                }),
            });
        }
        let mut clean: Vec<Option<SlotId>> = vec![None; plan.joins.len()];
        for level in plan.joins.iter().flatten().filter_map(|join| join.after) {
            if clean[level].is_none() {
                clean[level] = Some(self.alloc_reg()?);
            }
        }
        let steps = rights.into_iter().zip(plan.joins.into_iter().skip(1));
        for (i, ((right, right_regs), keys)) in steps.enumerate() {
            let mut hash = None;
            if let Some(keys) = keys {
                let later = keys
                    .later
                    .iter()
                    .filter_map(|&source| checks[source].as_ref());
                let later = later.map(|check| check.id).collect();
                let after = keys.after.and_then(|level| clean[level]);
                let mut plan = self.row_join_plan(keys, right_regs.clone())?;
                (plan.clean, plan.after, plan.later) = (clean[i + 1], after, later);
                if plan.clean.is_some() && !plan.other.checks.is_empty() {
                    plan.kept_clean = Some(self.alloc_reg()?);
                }
                op = plan.kept_side(op, regs.clone());
                hash = Some(plan);
            }
            regs.extend(right_regs);
            regs.extend(clean[i + 1]);
            op = Op::Join(Box::new(Join {
                kind: JoinType::Inner,
                hash,
                back: None,
                right_check: checks[i + 1].take(),
                left: op,
                right,
                on: None,
                matched: self.alloc_reg()?,
                ret: self.alloc_reg()?,
            }));
        }
        Ok(op)
    }

    /// How the join of `join` runs as a hash join, if it can, as a join of `kind` whose ON is `on`.
    fn row_join(
        &mut self,
        join: &JoinLayout<'_>,
        kind: JoinType,
        on: &ValueExpr,
        names: &ResolverKind,
    ) -> Result<Option<RowJoinPlan>> {
        let (left, right) = (join.left.registers(), join.right.registers());
        let (kept, other) = match kind {
            JoinType::Right => (right, left),
            JoinType::Inner | JoinType::Left | JoinType::Full => (left, right),
        };
        let sources = kept.iter().map(|&reg| (reg, 0));
        let sources = sources.chain(other.iter().map(|&reg| (reg, 1))).collect();
        let mut plan = self.plan_joins(on, names, &sources, &[false, true])?;
        let keys = plan.joins.pop().flatten();
        keys.map(|keys| self.row_join_plan(keys, other)).transpose()
    }

    /// The hash join that finds its pairs by `keys`. The rows of its other side are in `other_regs`.
    fn row_join_plan(&mut self, keys: JoinKeys, other_regs: Vec<SlotId>) -> Result<RowJoinPlan> {
        let mut side = |side: Side| -> Result<JoinSide> {
            Ok(JoinSide {
                checks: side.checks,
                key: side.key,
                reg: self.alloc_reg()?,
            })
        };
        Ok(RowJoinPlan {
            kept: side(keys.kept)?,
            other: side(keys.other)?,
            id: next_join_id(&mut self.row_joins)?,
            batch: next_join_id(&mut self.batches)?,
            other_regs,
            nulls_go_on: keys.nulls_go_on,
            clean: None,
            kept_clean: None,
            after: None,
            later: vec![],
        })
    }

    /// Plan the joins of a FROM clause by `on`, an ON or a WHERE. `sources` has the source of each register.
    fn plan_joins(
        &mut self,
        on: &ValueExpr,
        names: &ResolverKind,
        sources: &FxHashMap<SlotId, usize>,
        may_join: &[bool],
    ) -> Result<JoinPlan> {
        let mut conditions = vec![];
        let mut rest = on;
        while let ValueExpr::BinaryExpr(BinaryOp::And, left, right) = rest {
            conditions.push(&**right);
            rest = left;
        }
        conditions.push(rest);
        conditions.reverse();
        let count = conditions.len();
        let mut lowered = vec![];
        // `AND` refuses a value that is no boolean, whatever its other side is
        if conditions.iter().all(|c| c.is_boolean_or_unknown()) {
            for condition in conditions {
                // What comes after a condition that cannot be evaluated apart is of no use
                let Some(condition) = self.lower_condition(condition, names, sources)? else {
                    break;
                };
                lowered.push(condition);
            }
        }
        Ok(plan_joins(&lowered, count, may_join))
    }

    /// `expr`, a condition of an ON or a WHERE, lowered by itself. `None` if it reads the value of a query.
    fn lower_condition(
        &mut self,
        expr: &ValueExpr,
        names: &ResolverKind,
        sources: &FxHashMap<SlotId, usize>,
    ) -> Result<Option<Condition>> {
        let mut refs = ExprRefs::default();
        expr_refs(expr, &mut refs);
        if !refs.is_empty() {
            return Ok(None);
        }
        let is_strict = self.mode == EvaluationMode::Strict;
        let mut lower = |expr: &ValueExpr| -> Result<_> {
            let before = self.slots_read.borrow().len();
            let (expr, ..) = self.join_side(expr, names)?;
            let slots = self.slots_read.borrow();
            let read = || slots[before..].iter().filter_map(|slot| sources.get(slot));
            let reads = read().min().zip(read().max());
            Ok((expr, reads.map(|(&first, &last)| first..=last)))
        };
        let (lowered, reads) = lower(expr)?;
        let (mut reads, mut checks) = (vec![reads], vec![lowered.clone()]);
        if let ValueExpr::BinaryExpr(op, a, b) = expr {
            let is_apart = match op {
                BinaryOp::Eq | BinaryOp::Neq => true,
                // Two values that have no order are an error in strict mode
                BinaryOp::Lt | BinaryOp::Lteq | BinaryOp::Gt | BinaryOp::Gteq => !is_strict,
                _ => false,
            };
            if is_apart {
                let (a, b) = (lower(a)?, lower(b)?);
                if a.1.is_some() && b.1.is_some() {
                    reads = vec![a.1, b.1];
                    // A side that is of type JSON does not compare, not even with itself
                    let check = |side: Expr| {
                        Expr::Compare(Comparison::Eq, side.clone().into(), side.into())
                    };
                    checks = vec![check(a.0), check(b.0)];
                }
            }
        }
        Ok(Some(Condition {
            expr: lowered,
            reads,
            checks,
        }))
    }

    fn lower_open(
        &mut self,
        scan_id: ScanId,
        scan_expr: &ValueExpr,
        resolver: &ResolverKind,
    ) -> Result<Open> {
        Ok(match &self.scans[&scan_id] {
            ScanKind::Bound => Open::Bound,
            ScanKind::TableFn(tf) => {
                let func_name = tf.func_name.clone();
                let (arg_slots, arguments) = (tf.arg_slots.clone(), tf.arguments.clone());
                let mut args = Vec::with_capacity(arguments.len());
                for (slot, arg) in arg_slots.into_iter().zip(&arguments) {
                    args.push((slot, self.lower_expr(arg, resolver)?));
                }
                Open::TableFn { func_name, args }
            }
            &ScanKind::Expr { src, unbound } => Open::Expr {
                src,
                expr: match unbound {
                    true => Expr::Literal(ValueOwned::Missing),
                    false => self.lower_expr(scan_expr, resolver)?,
                },
                coercion: Coercion::From,
                assert_collection: self.mode == EvaluationMode::Strict,
                borrow: !unbound && matches!(scan_expr, ValueExpr::GraphMatch(_)),
            },
        })
    }

    fn lower_cond(&mut self, expr: &ValueExpr, resolver: &ResolverKind) -> Result<Cond> {
        Ok(Cond {
            pred: self.alloc_reg()?,
            expr: self.lower_expr(expr, resolver)?,
        })
    }

    /// Lower `expr`, resolving names with `resolver`, then with those of the queries around
    /// this one, then as the catalog objects they name. Its subqueries and the catalog objects
    /// it names are lowered first.
    fn lower_expr(&mut self, expr: &ValueExpr, resolver: &ResolverKind) -> Result<Expr> {
        let mut refs = ExprRefs::default();
        expr_refs(expr, &mut refs);
        let mut subqueries = LoweredSubqueries::default();
        for subquery in refs.subqueries {
            let address = std::ptr::from_ref(subquery);
            let mut readers = refs.readers.iter();
            let reader = readers.find(|(read, _)| *read == address);
            let reader = reader.map_or(Reader::Other, |(_, reader)| *reader);
            let lowered = self.lower_subquery(subquery, resolver, reader)?;
            subqueries.insert(std::ptr::from_ref(subquery).cast(), lowered);
        }
        let mut globals = LoweredGlobals::default();
        for db_ref in refs.globals {
            if globals.contains_key(&db_ref) {
                continue;
            }
            if let Some(global) = self.lower_global(&db_ref)? {
                globals.insert(db_ref, global);
            }
        }
        for graph in refs.graphs {
            let lowered = self.lower_graph_match(graph, resolver, false)?;
            subqueries.insert(std::ptr::from_ref(graph).cast(), lowered);
        }
        for group in refs.groups {
            let lowered = self.lower_graph_group(group, resolver)?;
            subqueries.insert(std::ptr::from_ref(group).cast(), lowered);
        }
        let scoped = ScopedResolver {
            inner: resolver,
            outer: &self.scopes,
            inner_read: &self.inner_read,
            slots_read: &self.slots_read,
        };
        let graph = self.graph_scopes.last().map(|scope| GraphCallScope {
            depth: (self.graph_scopes.len() - 1) as u16,
            elements: scope.elements,
            total: scope.total,
        });
        LogicalExprCompiler::new(&scoped)
            .with_subqueries(&subqueries)
            .with_globals(&globals)
            .with_graph(graph)
            .lower_expr(expr)
    }

    /// Lower a graph match, read with `resolver`'s names, as a subquery whose value is the bag
    /// of its rows. Its WHERE clauses and columns see the pattern's variables, then
    /// `resolver`'s names, then those around it, as `partiql-eval` binds them: a pattern
    /// variable hides an outer name.
    ///
    /// With `count`, its value is the number of its rows instead, which it counts without
    /// building them, and its columns are not lowered: [`graph_lower::counted_graph_match`]
    /// has checked they cannot fail.
    fn lower_graph_match(
        &mut self,
        gm: &GraphMatchExpr,
        resolver: &ResolverKind,
        count: bool,
    ) -> Result<Expr> {
        let patterns = graph_lower::path_patterns(&gm.pattern);
        graph_lower::check_paths(&gm.variables, &gm.paths, patterns).map_err(lower_error)?;
        // What the match evaluates does not run once per row of the operator around it
        let batch_joins = self.batch_joins.take();
        let reach = std::mem::take(&mut self.reach_next);
        let (table, group) = self.group_next.take().unzip();
        let gm = table.as_ref().unwrap_or(gm);
        if self.scopes.len() >= MAX_SUBQUERY_DEPTH {
            return Err(EngineError::TooLarge("subquery nesting"));
        }
        // A match does graph work each time it runs, so a subquery around it runs each time
        // too, as in `partiql-eval`, and charges the same work
        for scope in &self.scopes {
            scope.correlated.set(true);
        }
        let graph = self.lower_expr(&gm.value, resolver)?;
        let src = self.alloc_reg()?;
        // The WHERE clauses are lowered once the pattern's variables are known
        let mut wheres = CollectWheres {
            elements: gm.variables.len().saturating_sub(gm.paths.len()),
            ..CollectWheres::default()
        };
        let plan = graph_lower::lower_pattern(&gm.pattern, &mut wheres).map_err(lower_error)?;
        let plan = graph_reach::ends_only(plan, gm, reach);
        let mut declared = gm.variables.clone();
        plan.declare_variables(&mut declared);
        let var_regs: Vec<SlotId> = self.alloc(declared.len())?.collect();
        let read: Rc<[Cell<VarRead>]> = declared.iter().map(|_| Cell::default()).collect();
        let names = ResolverKind::Graph(GraphNames {
            names: declared.iter().cloned().collect(),
            regs: var_regs.iter().copied().collect(),
            read: Rc::clone(&read),
        });
        let elements = gm.variables.len() - gm.paths.len();
        self.scopes.push(OuterScope {
            resolver: resolver.clone(),
            correlated: Cell::new(false),
            reads: Cell::new(0),
        });
        self.graph_scopes.push(GraphScope {
            elements,
            total: gm.variables.len(),
            regs: var_regs.clone(),
            read: Rc::clone(&read),
        });
        let lowered = self.lower_graph_exprs(gm, &wheres.exprs, &names, count);
        self.graph_scopes.pop();
        self.scopes.pop();
        self.batch_joins = batch_joins;
        let (filters, columns) = lowered?;
        let site = GraphSite {
            graph,
            src,
            plan,
            filters,
            node_only: wheres.node_only,
            kernels: wheres.kernels,
            seeds: wheres.seeds,
            columns,
            count,
            declared,
            var_regs,
            read,
            paths: gm.paths.iter().map(|p| (p.variable, p.pattern)).collect(),
            reads: match &group {
                Some(group) => group.reads.clone(),
                None => StoreReads::of(gm),
            },
            group,
            depth: self.graph_scopes.len() as u16,
        };
        self.push_graph_subquery(SubqueryBody::Graph(Box::new(site)))
    }

    /// The WHERE expressions and the columns of a graph match, with `names` its variables.
    #[allow(clippy::type_complexity)]
    fn lower_graph_exprs(
        &mut self,
        gm: &GraphMatchExpr,
        wheres: &[ValueExpr],
        names: &ResolverKind,
        count: bool,
    ) -> Result<(Vec<(Expr, SlotId)>, Option<Vec<(String, Expr, SlotId)>>)> {
        let mut filters = Vec::with_capacity(wheres.len());
        for expr in wheres {
            filters.push((self.lower_expr(expr, names)?, self.alloc_reg()?));
        }
        let columns = match &gm.output {
            _ if count => None,
            GraphMatchOutput::Payloads => None,
            GraphMatchOutput::Columns(columns) => {
                let mut lowered = Vec::with_capacity(columns.len());
                for column in columns {
                    let expr = self.lower_expr(&column.expr, names)?;
                    lowered.push((column.name.clone(), expr, self.alloc_reg()?));
                }
                Some(lowered)
            }
            _ => {
                return Err(EngineError::UnsupportedExpr(
                    "this output of a graph match".to_string(),
                ))
            }
        };
        Ok((filters, columns))
    }

    /// How many rows each row that `op`, operator `id`, reads stands for, when it is a `GROUP BY`
    /// that reads one element of each row of a graph match, as in `partiql-eval`
    /// ([`graph_lower::grouped_graph_match`]). The graph match below it is then lowered next, as
    /// one that gives a row per element.
    fn group_graph_match(
        &mut self,
        graph: &PlanGraph<'_>,
        id: OpId,
        op: &BindingsOp,
    ) -> Result<Option<Box<ValueExpr>>> {
        if !matches!(op, BindingsOp::GroupBy(_)) {
            return Ok(None);
        }
        let scan = graph.operator(graph.single_input(id)?)?;
        let strict = self.mode == EvaluationMode::Strict;
        let grouped = graph_lower::grouped_graph_match(scan, op, strict);
        Ok(self.lower_grouped_next(grouped).map(Box::new))
    }

    /// Lower the graph match of `grouped` next, in place of the one it was rewritten from.
    /// Returns the weight of its rows, or `None` if nothing was rewritten.
    fn lower_grouped_next(&mut self, grouped: Option<GroupedScan>) -> Option<ValueExpr> {
        let grouped = grouped?;
        let BindingsOp::Scan(partiql_logical::Scan {
            expr: ValueExpr::GraphMatch(table),
            ..
        }) = &grouped.scan
        else {
            return None;
        };
        self.group_next = Some((table.as_ref().clone(), grouped.match_group));
        Some(grouped.weight)
    }

    /// If the plan of an `EXISTS`, with top operator `top`, reads only one element of each row of a
    /// graph match, lower the graph match next as one that gives a row per element.
    fn distinct_graph_match(&mut self, graph: &PlanGraph<'_>, top: OpId) -> Result<()> {
        let mut exprs: Vec<&ValueExpr> = vec![];
        match graph.operator(top)? {
            BindingsOp::Project(project) => exprs.extend(project.exprs.iter().map(|(_, e)| e)),
            BindingsOp::ProjectValue(value) => exprs.push(&value.expr),
            _ => return Ok(()),
        }
        let filter = graph.single_input(top)?;
        let BindingsOp::Filter(condition) = graph.operator(filter)? else {
            return Ok(());
        };
        exprs.push(&condition.expr);
        let scan = graph.operator(graph.single_input(filter)?)?;
        let strict = self.mode == EvaluationMode::Strict;
        let grouped = graph_lower::distinct_graph_match(scan, exprs, strict);
        // An EXISTS does not count rows, so it needs no weight. `lower_op` checks that a scan took it.
        self.lower_grouped_next(grouped);
        Ok(())
    }

    /// GROUP BY `group` (operator `id`) over a scan of a `GRAPH_TABLE` whose rows it only
    /// counts, when [`graph_lower::counted_graph_match`] says so: one row holding each
    /// `COUNT`, the number of matches, counted without building them, as `partiql-eval`
    /// counts them. A value that is no graph is one row, as a FROM clause reads it.
    fn lower_graph_count(
        &mut self,
        graph: &PlanGraph<'_>,
        id: OpId,
        group: &BindingsOp,
    ) -> Result<Option<Lowered>> {
        let scan = graph.operator(graph.single_input(id)?)?;
        let strict = self.mode == EvaluationMode::Strict;
        let Some((gm, names)) = graph_lower::counted_graph_match(scan, group, strict) else {
            return Ok(None);
        };
        let count = self.lower_graph_match(gm, &ResolverKind::Empty, true)?;
        // One row, read from a literal of one value, for the projection to run on
        let scan_id = self.whole_value_scan(ScanKind::Bound);
        self.inline_scans.insert(scan_id, vec![ValueOwned::Missing]);
        let window = self.alloc(1)?;
        let input = Op::Scan(ScanLoop {
            cursor: self.add_cursor(scan_id, window.clone(), None)?,
            open: Open::Bound,
            window,
            position: None,
        });
        let rows = self.alloc_reg()?;
        let mut outputs = vec![Output::Eval {
            dst: rows,
            expr: count,
        }];
        let mut column_slots = FxHashMap::default();
        for name in names {
            let dst = self.alloc_reg()?;
            outputs.push(Output::Eval {
                dst,
                expr: Expr::SlotRef(rows),
            });
            column_slots.insert(name, dst);
        }
        let grouped = ResolverKind::Pipeline(PipelineSlotResolver {
            base_row_slot: None,
            scan_alias: String::new(),
            at_alias: None,
            at_slot: None,
            column_slots,
            field_slots: vec![],
            row_present: None,
            group_output: true,
        });
        let op = Op::Project(Box::new(Project { input, outputs }));
        Ok(Some(Lowered::new(op, grouped, None)))
    }

    /// Lower an aggregate's argument over a group variable of the innermost graph match, as
    /// a subquery whose value is the list of the argument for each element of the group.
    fn lower_graph_group(
        &mut self,
        group: &GraphGroupExpr,
        resolver: &ResolverKind,
    ) -> Result<Expr> {
        let Some(scope) = self.graph_scopes.last() else {
            return Err(EngineError::InvalidPlan(format!(
                "the aggregate over `{}` is outside a graph match",
                group.variable.name
            )));
        };
        let var = group.variable.index;
        if var >= scope.elements {
            return Err(EngineError::InvalidPlan(format!(
                "invalid graph plan: the aggregate over `{}` names a variable that is not an element variable",
                group.variable.name
            )));
        }
        let (var_reg, read) = (scope.regs[var], Rc::clone(&scope.read));
        let depth = (self.graph_scopes.len() - 1) as u16;
        let element = self.lower_expr(&group.element, resolver)?;
        let site = GroupSite {
            depth,
            var,
            name: group.variable.name.clone(),
            var_reg,
            read,
            element,
            value: self.alloc_reg()?,
        };
        self.push_graph_subquery(SubqueryBody::Group(Box::new(site)))
    }

    /// A subquery of `body`, run each time it is read.
    fn push_graph_subquery(&mut self, body: SubqueryBody) -> Result<Expr> {
        let (dst, ret) = (self.alloc_reg()?, self.alloc_reg()?);
        let id = u32::try_from(self.subqueries.len())
            .map_err(|_| EngineError::TooLarge("subqueries"))?;
        self.subqueries.push(Subquery {
            body,
            dst,
            once: None,
            join: None,
            lasting: false,
            ret,
        });
        Ok(Expr::Subquery { id, dst })
    }

    /// The catalog object `db_ref` names, as an expression reading its value (a table's is
    /// the collection of its rows, as `COLL_COUNT(t)` reads it), if the catalog has one. Each
    /// object is read by one subquery, at most once per run, the first time an expression
    /// reading it runs.
    fn lower_global(&mut self, db_ref: &DBRef) -> Result<Option<Expr>> {
        let Ok((catalog_id, handle)) = self.resolve_catalog_table(db_ref) else {
            return Ok(None);
        };
        let object_id = ObjectId::new(catalog_id, handle.entry_id);
        if let Some(global) = self.globals.get(&object_id) {
            return Ok(Some(global.clone()));
        }
        let scan_id = self.alloc_scan_id();
        let row = self.alloc_reg()?;
        let layout = whole_value_layout();
        self.scan_metadata
            .insert(scan_id, ScanMetadata { layout, object_id });
        self.scans.insert(scan_id, ScanKind::Bound);
        let cursor = self.add_cursor(scan_id, row..row + 1, None)?;
        let sorter = count_u16(self.sorters.len(), "subqueries")?;
        self.sorters.push(SorterMetadata {
            keys: SortKeys::Group(0),
        });
        let body = match handle.is_collection() {
            true => SubqueryBody::Rows(Collect {
                input: Op::Scan(ScanLoop {
                    cursor,
                    open: Open::Bound,
                    window: row..row + 1,
                    position: None,
                }),
                sorter,
                row: vec![row],
                record: row,
                fields: None,
                ordered: handle.is_ordered(),
            }),
            false => SubqueryBody::Value {
                cursor,
                sorter,
                row,
            },
        };
        let (dst, once, ret) = (self.alloc_reg()?, self.alloc_reg()?, self.alloc_reg()?);
        let id = u32::try_from(self.subqueries.len())
            .map_err(|_| EngineError::TooLarge("subqueries"))?;
        self.subqueries.push(Subquery {
            body,
            dst,
            once: Some(once),
            join: None,
            lasting: false,
            ret,
        });
        let global = Expr::Subquery { id, dst };
        self.globals.insert(object_id, global.clone());
        Ok(Some(global))
    }

    /// Lower a subquery of an expression that names things with `resolver`.
    fn lower_subquery(
        &mut self,
        subquery: &SubQueryExpr,
        resolver: &ResolverKind,
        reader: Reader<'_>,
    ) -> Result<Expr> {
        let graph = PlanGraph::new(&subquery.plan);
        let top = match graph.find_sink() {
            Ok(sink) => graph.single_input(sink)?,
            Err(_) => graph.subquery_top()?,
        };
        if let BindingsOp::ExprQuery(_) = graph.operator(top)? {
            return Err(EngineError::UnsupportedExpr(
                "subquery without FROM".to_string(),
            ));
        }
        // Lowering and emission recurse once per level
        if self.scopes.len() >= MAX_SUBQUERY_DEPTH {
            return Err(EngineError::TooLarge("subquery nesting"));
        }
        self.scopes.push(OuterScope {
            resolver: resolver.clone(),
            correlated: Cell::new(false),
            reads: Cell::new(0),
        });
        self.reach_scans.push(graph_reach::reach_scans(
            &subquery.plan,
            matches!(reader, Reader::Exists),
        ));
        let batch_joins = self.batch_joins.take();
        let further = self.scopes.len().checked_sub(2);
        // Whether this subquery reads further out, apart from what was read before it
        let read_before = further.map(|at| self.scopes[at].correlated.replace(false));
        let grouped = match reader {
            Reader::Exists => self.distinct_graph_match(&graph, top),
            _ => Ok(()),
        };
        let lowered = grouped.and_then(|()| self.lower_op(&graph, top, &mut CompileContext::new()));
        self.batch_joins = batch_joins;
        self.reach_scans.pop();
        let scope = self.scopes.pop().expect("pushed above");
        let mut lasting = true;
        if let (Some(scope), Some(before)) = (self.scopes.last(), read_before) {
            lasting = !scope.correlated.get();
            scope.correlated.set(before || !lasting);
        }
        let lowered = lowered?;
        let join = self.subquery_join(&lowered, &scope, reader, resolver)?;

        let (row, fields) = match lowered.shape {
            Some(
                Shape::Bag(RowShape::Register(reg, _)) | Shape::List(RowShape::Register(reg, _)),
            ) => (vec![reg as SlotId], None),
            Some(Shape::Bag(RowShape::Struct(shapes)) | Shape::List(RowShape::Struct(shapes))) => {
                let mut row = Vec::with_capacity(shapes.len());
                let mut fields = Vec::with_capacity(shapes.len());
                for shape in shapes {
                    let (FieldName::Static(name), RowShape::Register(reg, _)) =
                        (shape.name, shape.value)
                    else {
                        return Err(EngineError::InvalidPlan(
                            "subquery row with computed attributes".to_string(),
                        ));
                    };
                    fields.push(name.to_string());
                    row.push(reg as SlotId);
                }
                (row, Some(fields))
            }
            _ => {
                return Err(EngineError::InvalidPlan(
                    "subquery without a projection".to_string(),
                ))
            }
        };
        // Insert the row's registers in place when they are consecutive
        let record = match row.first() {
            Some(&first) if row.windows(2).all(|w| w[1] == w[0] + 1) => first,
            _ => self.alloc(row.len())?.start,
        };
        let sorter = count_u16(self.sorters.len(), "subqueries")?;
        self.sorters.push(SorterMetadata {
            keys: SortKeys::Group(0),
        });
        let (dst, ret) = (self.alloc_reg()?, self.alloc_reg()?);
        let once = match scope.correlated.get() {
            true => None,
            false => Some(self.alloc_reg()?),
        };
        let id = u32::try_from(self.subqueries.len())
            .map_err(|_| EngineError::TooLarge("subqueries"))?;
        self.subqueries.push(Subquery {
            body: SubqueryBody::Rows(Collect {
                input: lowered.op,
                sorter,
                row,
                record,
                fields,
                ordered: lowered.ordered,
            }),
            dst,
            once,
            join,
            lasting,
            ret,
        });
        Ok(Expr::Subquery { id, dst })
    }

    /// A hash join of the expression being lowered, if it runs once per row of an operator.
    fn add_join(&mut self) -> Result<Option<u16>> {
        let Some(joins) = &mut self.batch_joins else {
            return Ok(None);
        };
        let id = next_join_id(&mut self.joins)?;
        joins.push(id);
        Ok(Some(id))
    }

    /// Lower a SELECT list: its outputs and the shape of its rows.
    fn lower_project(
        &mut self,
        project: &LogicalProject,
        resolver: &ResolverKind,
    ) -> Result<(Vec<Output>, Shape)> {
        let dsts = self.alloc(project.exprs.len())?;
        let mut outputs = Vec::with_capacity(project.exprs.len());
        let mut fields = Vec::with_capacity(project.exprs.len());
        for (dst, (name, expr)) in dsts.zip(&project.exprs) {
            outputs.push(Output::Eval {
                dst,
                expr: self.lower_expr(expr, resolver)?,
            });
            fields.push(FieldShape {
                name: FieldName::Static(name.clone()),
                value: RowShape::Register(dst as usize, PhysicalType::Dynamic),
            });
        }
        Ok((outputs, Shape::Bag(RowShape::Struct(fields))))
    }

    /// Lower `SELECT *`: its outputs and its output register.
    fn lower_project_all(&mut self, resolver: &ResolverKind) -> Result<(Vec<Output>, SlotId)> {
        let dst = self.alloc_reg()?;
        let mut outputs = vec![];
        match resolver {
            ResolverKind::Pipeline(binding) if binding.at_slot.is_none() => {
                let row = ValueExpr::VarRef(
                    BindingsName::CaseInsensitive(binding.scan_alias.clone().into()),
                    VarRefType::Local,
                );
                outputs.push(Output::Eval {
                    dst,
                    expr: self.lower_expr(&row, resolver)?,
                });
                outputs.push(Output::CoerceToTuple(dst));
            }
            ResolverKind::Pipeline(binding) => {
                outputs.push(Self::concat_variables(std::slice::from_ref(binding), dst)?)
            }
            ResolverKind::Multi(bindings) => outputs.push(Self::concat_variables(bindings, dst)?),
            ResolverKind::Empty | ResolverKind::Graph(_) => {
                return Err(EngineError::InvalidPlan(
                    "SELECT * on expression query".to_string(),
                ))
            }
        }
        Ok((outputs, dst))
    }

    /// `SELECT *` over `bindings`: the concatenation of each FROM variable's fields, in FROM
    /// order: a binding's, then its AT variable's (a position is no tuple, so it is `_1`, as
    /// for any such value).
    fn concat_variables(bindings: &[PipelineSlotResolver], dst: SlotId) -> Result<Output> {
        let mut srcs = Vec::with_capacity(bindings.len());
        for b in bindings {
            srcs.push(b.base_row_slot.ok_or_else(|| {
                EngineError::InvalidPlan(format!(
                    "SELECT * without the whole row of {}",
                    b.scan_alias
                ))
            })?);
            srcs.extend(b.at_slot);
        }
        Ok(Output::ConcatTuples { dst, srcs })
    }

    /// Lower GROUP BY over `input`, and the resolver for what follows (group keys, aggregates
    /// and the GROUP AS variable by name).
    fn lower_group_by(
        &mut self,
        group_by: &GroupBy,
        input: Op,
        resolver: &ResolverKind,
        weight: Option<&ValueExpr>,
    ) -> Result<(Aggregate, ResolverKind)> {
        let keys: Vec<(&String, &ValueExpr)> = group_by.exprs.iter().collect();
        // Every index into the record fits a register number once the record is allocated
        let group_as_len = usize::from(group_by.group_as_alias.is_some());
        let record_len = keys.len() + group_by.aggregate_exprs.len() + group_as_len;
        let key_count = count_u16(keys.len(), "GROUP BY keys")?;

        let mut record_exprs = Vec::with_capacity(record_len);
        for (_, expr) in &keys {
            record_exprs.push(self.lower_expr(expr, resolver)?);
        }
        for agg in &group_by.aggregate_exprs {
            record_exprs.push(self.lower_expr(&agg.expr, resolver)?);
        }
        if group_by.group_as_alias.is_some() {
            record_exprs.push(group_as_row(resolver, &group_by.group_as_names)?);
        }
        let sorter = count_u16(self.sorters.len(), "GROUP BY clauses")?;
        self.sorters.push(SorterMetadata {
            keys: SortKeys::Group(key_count as usize),
        });
        let insert = self.alloc(record_len)?.start;
        let weight = match weight {
            Some(weight) => Some((self.alloc_reg()?, self.lower_expr(weight, resolver)?)),
            None => None,
        };

        let record = self.alloc(record_len)?.start;
        let group_keys = self.alloc(keys.len())?.start;
        let accums_start = self.next_reg;
        let mut aggs = Vec::with_capacity(group_by.aggregate_exprs.len());
        for (i, agg) in group_by.aggregate_exprs.iter().enumerate() {
            let input = record + key_count + i as u16;
            // DISTINCT changes no result of MIN, MAX, ANY and EVERY, which a duplicate can't move, but it
            // still tells the inputs apart, so a value of type JSON is refused there too, as in partiql-eval
            let distinct = match agg.setq == SetQuantifier::Distinct {
                true => Some(GroupDistinct {
                    table: self.add_hash_table(KeyForm::Values)?,
                    new: self.alloc_reg()?,
                }),
                false => None,
            };
            let func = agg_func(&agg.func)?;
            let accum = self.alloc(aggregate::accums(func))?.start;
            let mut steps = vec![(func, accum)];
            // AVG keeps a count after its sum
            if let AggFunc::Avg = func {
                steps.push((AggFunc::Count, self.alloc_reg()?));
            }
            aggs.push(GroupAgg {
                input,
                distinct,
                steps,
                finalize: func,
                accum,
            });
        }
        let accums = accums_start..self.next_reg;
        let group_as = match &group_by.group_as_alias {
            Some(_) => Some(GroupAs {
                field: count_u16(record_len - 1, "GROUP BY record fields")?,
                dst: self.alloc_reg()?,
            }),
            None => None,
        };

        // Group keys, aggregates and the GROUP AS variable, by name, for HAVING and the
        // SELECT list
        let mut column_slots = FxHashMap::default();
        for (i, (name, _)) in keys.iter().enumerate() {
            column_slots.insert((*name).clone(), group_keys + i as u16);
        }
        for (agg, lowered) in group_by.aggregate_exprs.iter().zip(&aggs) {
            column_slots.insert(agg.name.clone(), lowered.accum);
        }
        if let (Some(name), Some(group_as)) = (&group_by.group_as_alias, &group_as) {
            // The planner gives such a key another name, so only a plan from elsewhere has this
            if keys.iter().any(|(key, _)| *key == name) {
                return Err(EngineError::InvalidPlan(format!(
                    "GROUP AS {name} names a GROUP BY key too"
                )));
            }
            column_slots.insert(name.clone(), group_as.dst);
        }
        let grouped = ResolverKind::Pipeline(PipelineSlotResolver {
            base_row_slot: None,
            scan_alias: String::new(),
            at_alias: None,
            at_slot: None,
            column_slots,
            field_slots: vec![],
            row_present: None,
            group_output: true,
        });

        let aggregate = Aggregate {
            input,
            sorter,
            record_exprs,
            insert,
            eqg_keys: self.alloc(keys.len())?.start,
            record,
            key_count,
            keys: group_keys,
            new_group: self.alloc_reg()?,
            aggs,
            weight,
            group_as,
            accums,
            has_data: self.alloc_reg()?,
            ret: self.alloc_reg()?,
        };
        Ok((aggregate, grouped))
    }

    /// Lower ORDER BY over `input`. Its rows keep `input`'s bindings: the payload is every
    /// register of them that the operators above read (`read_above`).
    fn lower_order_by(
        &mut self,
        order_by: &OrderBy,
        input: Op,
        resolver: &ResolverKind,
        read_above: &CompileContext,
    ) -> Result<Sort> {
        let mut keys = Vec::with_capacity(order_by.specs.len());
        for spec in &order_by.specs {
            keys.push(self.lower_expr(&spec.expr, resolver)?);
        }
        let orders = order_by
            .specs
            .iter()
            .map(|spec| SortOrder {
                desc: matches!(spec.order, SortSpecOrder::Desc),
                nulls_first: matches!(spec.null_order, SortSpecNullOrder::First),
            })
            .collect();
        let payload = resolver.registers_read(read_above);
        // Every index into the record fits a register number once the record is allocated
        let record_len = keys.len() + payload.len();
        let sorter = count_u16(self.sorters.len(), "ORDER BY clauses")?;
        self.sorters.push(SorterMetadata {
            keys: SortKeys::Order(orders),
        });
        Ok(Sort {
            input,
            sorter,
            keys,
            payload,
            insert: self.alloc(record_len)?.start,
            record: self.alloc(record_len)?.start,
        })
    }

    /// Lower a query without FROM.
    fn lower_expr_query(
        &mut self,
        expr_query: &partiql_logical::ExprQuery,
    ) -> Result<(Root, Shape)> {
        let expr = self.lower_expr(&expr_query.expr, &ResolverKind::Empty)?;
        let dst = self.alloc_reg()?;
        let shape = Shape::Single(RowShape::Register(dst as usize, PhysicalType::Dynamic));
        Ok((Root::Expr { expr, dst }, shape))
    }

    // -----------------------------------------------------------------------
    // Scans
    // -----------------------------------------------------------------------

    /// Compile a scan: what it reads and which fields it loads, into registers numbered
    /// from 0. Returns its id, its binding and how many registers it fills.
    fn compile_scan(
        &mut self,
        scan: &Scan,
        ctx: &CompileContext,
    ) -> Result<(ScanId, PipelineSlotResolver, usize)> {
        let strict = self.mode == EvaluationMode::Strict;
        // Literal collections are inlined at compile time
        if let Some((values, kind)) = try_expr_to_inline_values(&scan.expr) {
            if self.mode == EvaluationMode::Strict && kind == InlineKind::Value {
                return Err(EngineError::StrictModeViolation(
                    "FROM clause requires collection value".to_string(),
                ));
            }
            let scan_id = self.whole_value_scan(ScanKind::Bound);
            self.inline_scans.insert(scan_id, values);
            if kind == InlineKind::List {
                self.ordered_scans.insert(scan_id);
            }
            return Ok((scan_id, whole_row_binding(scan), 1));
        }

        // Table functions
        if let ValueExpr::Call(call) = &scan.expr {
            if let CallName::ByName(func_name) = &call.name {
                if let Some(handle) = self.resolve_table_function(func_name) {
                    let (binding, layout) =
                        pushdown(scan, ctx, strict, |field| handle.resolve(field));
                    let width = binding.width(&layout);
                    let tf = TableFnScan {
                        func_name: func_name.clone(),
                        layout: layout.clone(),
                        arguments: call.arguments.clone(),
                        arg_slots: self.alloc(call.arguments.len())?.collect(),
                    };
                    let scan_id = self.alloc_scan_id();
                    self.scan_metadata.insert(
                        scan_id,
                        ScanMetadata {
                            layout,
                            object_id: unbound_object_id(),
                        },
                    );
                    self.scans.insert(scan_id, ScanKind::TableFn(tf));
                    return Ok((scan_id, binding, width));
                }
            }
        }

        // Catalog tables
        let Ok((catalog_id, reader_factory)) = self.resolve_reader_factory(scan) else {
            // Anything else is evaluated at runtime and scanned from its value
            let unbound = matches!(
                scan.expr,
                ValueExpr::VarRef(_, VarRefType::Global) | ValueExpr::DBRef(_)
            );
            let src = self.alloc_reg()?;
            let scan_id = self.whole_value_scan(ScanKind::Expr { src, unbound });
            return Ok((scan_id, whole_row_binding(scan), 1));
        };
        if self.mode == EvaluationMode::Strict && !reader_factory.is_collection() {
            return Err(EngineError::StrictModeViolation(
                "FROM clause requires collection value".to_string(),
            ));
        }
        let (binding, layout) = pushdown(scan, ctx, strict, |field| reader_factory.resolve(field));
        let width = binding.width(&layout);
        let scan_id = self.alloc_scan_id();
        let object_id = ObjectId::new(catalog_id, reader_factory.entry_id);
        self.scan_metadata
            .insert(scan_id, ScanMetadata { layout, object_id });
        self.scans.insert(scan_id, ScanKind::Bound);
        // A DELETE or an UPDATE names the rows to change by their position in the scan
        if reader_factory.is_ordered() || scan.at_key.as_deref() == Some(ROW_POSITION) {
            self.ordered_scans.insert(scan_id);
        }
        Ok((scan_id, binding, width))
    }

    /// Register a scan that loads whole rows into one register.
    fn whole_value_scan(&mut self, kind: ScanKind) -> ScanId {
        let scan_id = self.alloc_scan_id();
        self.scan_metadata.insert(
            scan_id,
            ScanMetadata {
                layout: whole_value_layout(),
                object_id: unbound_object_id(),
            },
        );
        self.scans.insert(scan_id, kind);
        scan_id
    }

    /// Search all catalogs for a table function by name.
    fn resolve_table_function(&self, name: &str) -> Option<TableFunctionHandle> {
        // Only the "default" catalog is searched for now.
        let (_id, catalog) = self.compilation_context.get_catalog("default")?;
        catalog.get_table_function(name)
    }

    fn resolve_reader_factory(
        &self,
        scan: &Scan,
    ) -> Result<(partiql_common::catalog::CatalogId, DataSourceHandle)> {
        match &scan.expr {
            ValueExpr::DBRef(db_ref) => self.resolve_catalog_table(db_ref),
            // A name the planner resolved to a variable (of this FROM clause, `FROM l, @l
            // AS r`, or of an enclosing query) is that variable's value, even when a table
            // has the name: the planner, whose catalog must know the tables the VM's does,
            // resolves a table's name to the table
            ValueExpr::VarRef(_, VarRefType::Local) => {
                Err(EngineError::InvalidPlan("a scan of a variable".to_string()))
            }
            ValueExpr::VarRef(table_name, _) => {
                let db_ref = DBRef {
                    catalog: "default".to_string(),
                    path: vec![table_name.clone()],
                };
                self.resolve_catalog_table(&db_ref)
            }
            // A table if there is one, else what the planner puts after it
            ValueExpr::DynamicLookup(lookups) => match lookups.first().and_then(global_ref) {
                Some(db_ref) => self.resolve_catalog_table(&db_ref),
                None => Err(EngineError::InvalidPlan("a scan of a variable".to_string())),
            },
            _ => Err(EngineError::InvalidPlan(
                "unsupported scan expression type".to_string(),
            )),
        }
    }

    fn resolve_catalog_table(
        &self,
        db_ref: &DBRef,
    ) -> Result<(partiql_common::catalog::CatalogId, DataSourceHandle)> {
        let (catalog_id, catalog) = self
            .compilation_context
            .get_catalog(&db_ref.catalog)
            .ok_or_else(|| {
                EngineError::InvalidPlan(format!("catalog '{}' not found", db_ref.catalog))
            })?;

        let handle = catalog.get_table(&db_ref.path).ok_or_else(|| {
            let path_str = db_ref
                .path
                .iter()
                .map(|c| match c {
                    BindingsName::CaseSensitive(s) => format!("\"{}\"", s),
                    BindingsName::CaseInsensitive(s) => s.to_string(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join(".");
            EngineError::InvalidPlan(format!(
                "table '{}' not found in catalog '{}'",
                path_str, db_ref.catalog
            ))
        })?;

        Ok((catalog_id, handle))
    }
}

/// Projection pushdown: load only the fields the query reads from the scan, each into its
/// own register, when the source can `resolve` every one of them; else the whole row.
///
/// In `strict` mode, a step on a row without the field is an error. So a scan that loads a field by
/// name also gets a register for whether its row is not NULL ([`PipelineSlotResolver::row_present`]).
fn pushdown(
    scan: &Scan,
    ctx: &CompileContext,
    strict: bool,
    resolve: impl Fn(&BindingsName<'_>) -> Option<ScanSource>,
) -> (PipelineSlotResolver, ScanLayout) {
    let requests = ctx.requests_for_alias(&scan.as_key);
    // Two names that differ only in case, such as `t.a` and `t."A"`, may read the same field of a row,
    // which a source loads into one register
    let mut names = FxHashSet::default();
    let clash = !requests
        .iter()
        .all(|r| names.insert(UniCase::new(bindings_name_to_string(&r.field))));
    let whole_value = requests.is_empty() || ctx.needs_whole_value(&scan.as_key) || clash;
    let mut binding = PipelineSlotResolver {
        base_row_slot: None,
        scan_alias: scan.as_key.clone(),
        at_alias: scan.at_key.clone(),
        at_slot: None,
        column_slots: FxHashMap::default(),
        field_slots: vec![],
        row_present: None,
        group_output: false,
    };
    if !whole_value {
        let mut projections = Vec::with_capacity(requests.len());
        for req in &requests {
            let Some(source) = resolve(&req.field) else {
                break;
            };
            let slot = projections.len() as SlotId;
            projections.push(ScanProjection {
                source,
                target_slot: slot,
            });
            binding.field_slots.push((req.field.clone(), slot));
        }
        if projections.len() == requests.len() {
            // A column read by its position is in every row
            let by_name =
                |p: &ScanProjection| matches!(p.source.source_type, ScanSourceType::FieldPath(_));
            binding.row_present =
                (strict && projections.iter().any(by_name)).then_some(projections.len() as SlotId);
            return (binding, ScanLayout { projections });
        }
        binding.field_slots.clear();
    }
    binding.base_row_slot = Some(0);
    (binding, whole_value_layout())
}

fn whole_row_binding(scan: &Scan) -> PipelineSlotResolver {
    PipelineSlotResolver {
        base_row_slot: Some(0),
        scan_alias: scan.as_key.clone(),
        at_alias: scan.at_key.clone(),
        at_slot: None,
        column_slots: FxHashMap::default(),
        field_slots: vec![],
        row_present: None,
        group_output: false,
    }
}

fn whole_value_layout() -> ScanLayout {
    ScanLayout {
        projections: vec![ScanProjection {
            source: ScanSource::whole_value(),
            target_slot: 0,
        }],
    }
}

/// The object id of a scan not read from a catalog table (literals, table functions,
/// runtime collections).
fn unbound_object_id() -> ObjectId {
    ObjectId::from((
        partiql_common::catalog::CatalogId::from(u64::MAX),
        partiql_common::catalog::EntryId::from(u64::MAX),
    ))
}

/// GROUP AS's tuple of an input row: each FROM variable's value, named by the variable.
///
/// `names` has the variables whose name in the input is another one.
fn group_as_row(resolver: &ResolverKind, names: &[GroupAsName]) -> Result<Expr> {
    let name = |row_name: &String| {
        let renamed = names.iter().find(|renamed| renamed.row_name == *row_name);
        let name = renamed.map_or(row_name, |renamed| &renamed.name);
        Expr::Literal(ValueOwned::String(name.clone()))
    };
    let bindings = match resolver {
        ResolverKind::Pipeline(binding) => std::slice::from_ref(binding),
        ResolverKind::Multi(bindings) => bindings.as_slice(),
        ResolverKind::Empty | ResolverKind::Graph(_) => &[],
    };
    let (mut attrs, mut values) = (vec![], vec![]);
    for binding in bindings {
        // GROUP AS reads every variable's whole value (`extract_fields`)
        let row = binding.base_row_slot.ok_or_else(|| {
            EngineError::InvalidPlan(format!(
                "GROUP AS without the whole row of {}",
                binding.scan_alias
            ))
        })?;
        attrs.push(name(&binding.scan_alias));
        values.push(Expr::SlotRef(row));
        // ... and its `AT` variable
        if let Some(at) = &binding.at_alias {
            let slot = binding.at_slot.ok_or_else(|| {
                EngineError::InvalidPlan(format!("the AT variable {at} without a register"))
            })?;
            attrs.push(name(at));
            values.push(Expr::SlotRef(slot));
        }
    }
    Ok(Expr::Tuple { attrs, values })
}

/// The registers of a row's values, in order, when its attribute names are fixed and
/// distinct, or it is one value.
fn fixed_row_registers(row: &RowShape) -> Option<Vec<SlotId>> {
    match row {
        RowShape::Register(reg, _) => Some(vec![*reg as SlotId]),
        RowShape::Struct(fields) => {
            let mut names = FxHashSet::default();
            let mut regs = Vec::with_capacity(fields.len());
            for field in fields {
                match (&field.name, &field.value) {
                    (FieldName::Static(name), RowShape::Register(reg, _))
                        if names.insert(name.as_str()) =>
                    {
                        regs.push(*reg as SlotId)
                    }
                    _ => return None,
                }
            }
            Some(regs)
        }
    }
}

/// An expression making a row into one value: its value, or the tuple of its attributes
/// (leaving out those whose value is MISSING, as the row would).
fn row_value(row: &RowShape) -> Expr {
    match row {
        RowShape::Register(reg, _) => Expr::SlotRef(*reg as SlotId),
        RowShape::Struct(fields) => {
            let attrs = fields
                .iter()
                .map(|field| match &field.name {
                    FieldName::Static(name) => Expr::Literal(ValueOwned::String(name.clone())),
                    FieldName::Register(reg) => Expr::SlotRef(*reg as SlotId),
                })
                .collect();
            let values = fields.iter().map(|field| row_value(&field.value)).collect();
            Expr::Tuple { attrs, values }
        }
    }
}

/// Record the fields of FROM bindings that `op` reads.
fn extract_fields(op: &BindingsOp, ctx: &mut CompileContext) {
    if let BindingsOp::ProjectAll(_) = op {
        ctx.request_all_whole_values();
        return;
    }
    let mut extractor = ExprFieldExtractor::new(ctx);
    match op {
        BindingsOp::Filter(filter) => extractor.extract(&filter.expr),
        BindingsOp::Having(having) => extractor.extract(&having.expr),
        BindingsOp::Project(project) => {
            for (_, expr) in &project.exprs {
                extractor.extract(expr);
            }
        }
        BindingsOp::ProjectValue(pv) => extractor.extract(&pv.expr),
        BindingsOp::GroupBy(group_by) => {
            if group_by.group_as_alias.is_some() {
                extractor.request_all_whole_values();
            }
            for expr in group_by.exprs.values() {
                extractor.extract(expr);
            }
            for agg in &group_by.aggregate_exprs {
                extractor.extract(&agg.expr);
            }
        }
        BindingsOp::OrderBy(order_by) => {
            for spec in &order_by.specs {
                extractor.extract(&spec.expr);
            }
        }
        _ => {}
    }
}

/// What an expression reads that is lowered before it: its subqueries, outermost first (not
/// those inside them), and the catalog objects it names, outside its subqueries.
#[derive(Default)]
struct ExprRefs<'e> {
    subqueries: Vec<&'e SubQueryExpr>,
    globals: Vec<DBRef>,
    /// Graph matches, and aggregates over group variables, lowered like subqueries.
    graphs: Vec<&'e GraphMatchExpr>,
    groups: Vec<&'e GraphGroupExpr>,
    /// The subqueries that an `EXISTS` or an `IN` reads.
    readers: Vec<(*const SubQueryExpr, Reader<'e>)>,
}

impl ExprRefs<'_> {
    fn is_empty(&self) -> bool {
        self.subqueries.is_empty()
            && self.globals.is_empty()
            && self.graphs.is_empty()
            && self.groups.is_empty()
    }
}

/// The next of the ids that `next` counts.
fn next_join_id(next: &mut u16) -> Result<u16> {
    let id = *next;
    *next = id
        .checked_add(1)
        .ok_or(EngineError::TooLarge("hash joins"))?;
    Ok(id)
}

/// Add what `expr` reads that is lowered before it to `out`.
fn expr_refs<'e>(expr: &'e ValueExpr, out: &mut ExprRefs<'e>) {
    let mut walk_all = |exprs: &mut dyn Iterator<Item = &'e ValueExpr>| {
        exprs.for_each(|e| expr_refs(e, out));
    };
    match expr {
        ValueExpr::SubQueryExpr(subquery) => out.subqueries.push(subquery),
        ValueExpr::GraphMatch(graph) => out.graphs.push(graph),
        ValueExpr::GraphGroup(group) => out.groups.push(group),
        ValueExpr::VarRef(..) | ValueExpr::DBRef(_) => out.globals.extend(global_ref(expr)),
        ValueExpr::Lit(_) => {}
        ValueExpr::Path(base, steps) => {
            let step_exprs = steps.iter().filter_map(|step| match step {
                PathComponent::KeyExpr(e) | PathComponent::IndexExpr(e) => Some(&**e),
                _ => None,
            });
            walk_all(&mut std::iter::once(&**base).chain(step_exprs));
        }
        ValueExpr::UnExpr(_, e) => walk_all(&mut std::iter::once(&**e)),
        ValueExpr::BinaryExpr(..) => {
            let (first, chain) = expr.operator_chain();
            let rest = chain.into_iter().rev().map(|(_, right)| right);
            walk_all(&mut std::iter::once(first).chain(rest));
            let mut left = expr;
            while let ValueExpr::BinaryExpr(op, value, right) = left {
                if let (BinaryOp::In, ValueExpr::SubQueryExpr(subquery)) = (op, &**right) {
                    let address = std::ptr::from_ref(subquery);
                    out.readers.push((address, Reader::In(value)));
                }
                left = value;
            }
        }
        ValueExpr::DynamicLookup(lookups) => walk_all(&mut lookups.iter()),
        ValueExpr::TupleExpr(t) => walk_all(&mut t.attrs.iter().chain(&t.values)),
        ValueExpr::ListExpr(l) => walk_all(&mut l.elements.iter()),
        ValueExpr::BagExpr(b) => walk_all(&mut b.elements.iter()),
        ValueExpr::BetweenExpr(b) => walk_all(&mut [&*b.value, &*b.from, &*b.to].into_iter()),
        ValueExpr::OverlapsExpr(o) => walk_all(&mut [&*o.lhs, &*o.rhs].into_iter()),
        ValueExpr::PatternMatchExpr(m) => {
            walk_all(&mut std::iter::once(&*m.value));
            if let Pattern::LikeNonStringNonLiteral(p) = &m.pattern {
                walk_all(&mut [&*p.pattern, &*p.escape].into_iter());
            }
        }
        ValueExpr::SimpleCase(c) => {
            let cases = c.cases.iter().flat_map(|(w, t)| [&**w, &**t]);
            walk_all(
                &mut std::iter::once(&*c.expr)
                    .chain(cases)
                    .chain(c.default.as_deref()),
            );
        }
        ValueExpr::SearchedCase(c) => {
            let cases = c.cases.iter().flat_map(|(w, t)| [&**w, &**t]);
            walk_all(&mut cases.chain(c.default.as_deref()));
        }
        ValueExpr::IsTypeExpr(t) => walk_all(&mut std::iter::once(&*t.expr)),
        ValueExpr::CastExpr(c) => walk_all(&mut std::iter::once(&*c.expr)),
        ValueExpr::NullIfExpr(n) => walk_all(&mut [&*n.lhs, &*n.rhs].into_iter()),
        ValueExpr::CoalesceExpr(c) => walk_all(&mut c.elements.iter()),
        ValueExpr::Call(c) => {
            walk_all(&mut c.arguments.iter());
            if c.name == CallName::Exists {
                for arg in &c.arguments {
                    if let ValueExpr::SubQueryExpr(subquery) = arg {
                        let address = std::ptr::from_ref(subquery);
                        out.readers.push((address, Reader::Exists));
                    }
                }
            }
        }
        ValueExpr::Json(json) => walk_all(&mut crate::json::operands(json).into_iter()),
        // Expression lowering rejects the rest
        _ => {}
    }
}

/// The rows of the query `lowered`, each made into one value in `row`.
fn operand_values(lowered: Lowered, row: SlotId) -> Result<Op> {
    let shape = lowered.shape.ok_or_else(|| {
        EngineError::InvalidPlan("a set operator's operand without a projection".to_string())
    })?;
    let outputs = vec![Output::Eval {
        dst: row,
        expr: row_value(shape.row_shape()),
    }];
    Ok(Op::Project(Box::new(Project {
        input: lowered.op,
        outputs,
    })))
}

/// The inputs of a bag operator, in order. `a UNION b UNION c` is one union of three, whether or
/// not its first keeps duplicates.
fn set_op_inputs(graph: &PlanGraph<'_>, id: OpId, bag_op: &BagOp) -> Result<Vec<OpId>> {
    let (mut first, right) = graph.two_inputs(id)?;
    let mut inputs = vec![right];
    while let (BagOperator::OuterUnion, BindingsOp::BagOp(inner)) =
        (&bag_op.bag_op, graph.operator(first)?)
    {
        let absorbed = bag_op.setq == SetQuantifier::Distinct || inner.setq == bag_op.setq;
        if inner.bag_op != bag_op.bag_op || !absorbed {
            break;
        }
        let (left, right) = graph.two_inputs(first)?;
        inputs.push(right);
        first = left;
    }
    inputs.push(first);
    inputs.reverse();
    Ok(inputs)
}

fn set_op_kind(op: &BagOperator) -> Result<SetOpKind> {
    match op {
        BagOperator::OuterUnion => Ok(SetOpKind::Union),
        BagOperator::OuterIntersect => Ok(SetOpKind::Intersect),
        BagOperator::OuterExcept => Ok(SetOpKind::Except),
        // SQL's set operators take operands of compatible columns, by position (RFC-0007),
        // which needs their static types
        BagOperator::Union | BagOperator::Intersect | BagOperator::Except => {
            let name = match op {
                BagOperator::Union => "UNION",
                BagOperator::Intersect => "INTERSECT",
                _ => "EXCEPT",
            };
            Err(EngineError::UnsupportedExpr(format!(
                "{name} without OUTER (OUTER {name} is supported)"
            )))
        }
        _ => Err(EngineError::InvalidPlan(format!(
            "unsupported bag operator: {op:?}"
        ))),
    }
}

fn agg_func(func: &partiql_logical::AggFunc) -> Result<AggFunc> {
    Ok(match func {
        partiql_logical::AggFunc::AggSum => AggFunc::Sum,
        partiql_logical::AggFunc::AggCount => AggFunc::Count,
        partiql_logical::AggFunc::AggAvg => AggFunc::Avg,
        partiql_logical::AggFunc::AggMin => AggFunc::Min,
        partiql_logical::AggFunc::AggMax => AggFunc::Max,
        partiql_logical::AggFunc::AggAny => AggFunc::Any,
        partiql_logical::AggFunc::AggEvery => AggFunc::Every,
        other => {
            return Err(EngineError::UnsupportedExpr(format!(
                "aggregate function {other:?}"
            )))
        }
    })
}

// ---------------------------------------------------------------------------
// Slot resolvers
// ---------------------------------------------------------------------------

/// How a scope's names resolve to registers.
#[derive(Clone)]
enum ResolverKind {
    /// Single-scan resolver (maps alias and column names to slots)
    Pipeline(PipelineSlotResolver),
    /// One resolver per FROM binding of a join, in FROM order
    Multi(Vec<PipelineSlotResolver>),
    /// No names: a query without FROM, an operand of a set operator, LIMIT and OFFSET (catalog
    /// objects are resolved apart from the resolvers)
    Empty,
    /// The variables of a graph match, each to the register its payload is written to.
    Graph(GraphNames),
}

/// The variables a graph pattern declares, as its WHERE clauses and columns read them.
#[derive(Clone)]
struct GraphNames {
    names: Rc<[String]>,
    regs: Rc<[SlotId]>,
    /// How the expressions read each variable.
    read: Rc<[Cell<VarRead>]>,
}

impl GraphNames {
    /// The register of the variable `name`, matched as `partiql-eval` matches it: the first
    /// declared variable the name matches.
    fn resolve(&self, name: &BindingsName<'_>) -> Option<SlotId> {
        let i = self.position(name)?;
        self.read[i].set(VarRead::Payload);
        Some(self.regs[i])
    }

    fn position(&self, name: &BindingsName<'_>) -> Option<usize> {
        self.names.iter().position(|n| field_matches(name, n))
    }
}

impl SlotResolver for ResolverKind {
    fn resolve_var(&self, name: &BindingsName<'_>, scope: VarRefType) -> Option<SlotId> {
        match self {
            ResolverKind::Pipeline(r) => r.resolve_var(name, scope),
            // A global (catalog) name never means a FROM binding of the same name
            ResolverKind::Multi(_) if scope == VarRefType::Global => None,
            ResolverKind::Multi(rs) => binding_for(rs, name).and_then(|r| r.resolve_alias(name)),
            ResolverKind::Empty => None,
            // A global name reads the catalog, never a pattern variable
            ResolverKind::Graph(_) if scope == VarRefType::Global => None,
            ResolverKind::Graph(g) => g.resolve(name),
        }
    }
    fn resolve_alias(&self, name: &BindingsName<'_>) -> Option<SlotId> {
        match self {
            ResolverKind::Pipeline(r) => r.resolve_alias(name),
            ResolverKind::Multi(rs) => binding_for(rs, name).and_then(|r| r.resolve_alias(name)),
            ResolverKind::Empty => None,
            ResolverKind::Graph(g) => g.resolve(name),
        }
    }
    fn resolve_field(&self, name: &BindingsName<'_>) -> Option<SlotId> {
        match self {
            ResolverKind::Pipeline(r) => r.resolve_field(name),
            // An unqualified field is ambiguous across join bindings; the planner qualifies it.
            ResolverKind::Multi(_) => None,
            ResolverKind::Empty | ResolverKind::Graph(_) => None,
        }
    }
    fn is_alias(&self, name: &BindingsName<'_>) -> bool {
        match self {
            ResolverKind::Pipeline(r) => r.is_alias(name),
            ResolverKind::Multi(rs) => binding_for(rs, name).is_some(),
            ResolverKind::Empty => false,
            ResolverKind::Graph(g) => g.names.iter().any(|n| field_matches(name, n)),
        }
    }
    fn resolve_qualified(
        &self,
        alias: &BindingsName<'_>,
        field: &BindingsName<'_>,
    ) -> Option<SlotId> {
        match self {
            ResolverKind::Pipeline(r) => r.resolve_qualified(alias, field),
            ResolverKind::Multi(rs) => binding_for(rs, alias)?.resolve_qualified(alias, field),
            ResolverKind::Empty | ResolverKind::Graph(_) => None,
        }
    }
    fn row_present(&self, field: SlotId) -> Option<SlotId> {
        match self {
            ResolverKind::Pipeline(r) => r.row_present(field),
            ResolverKind::Multi(rs) => rs.iter().find_map(|r| r.row_present(field)),
            ResolverKind::Empty | ResolverKind::Graph(_) => None,
        }
    }
    fn is_graph_var(&self, name: &BindingsName<'_>) -> bool {
        match self {
            ResolverKind::Graph(g) => g.position(name).is_some(),
            _ => false,
        }
    }
    fn graph_element(&self, name: &BindingsName<'_>) -> Option<GraphElementVar> {
        let ResolverKind::Graph(g) = self else {
            return None;
        };
        let index = g.position(name)?;
        g.read[index].set(g.read[index].get().max(VarRead::Properties));
        Some(GraphElementVar {
            name: g.names[index].clone(),
            index,
            reg: g.regs[index],
        })
    }
}

impl ResolverKind {
    /// The registers that names read in `reads` resolve to, in order.
    fn registers_read(&self, reads: &CompileContext) -> Vec<SlotId> {
        let mut regs: Vec<SlotId> = match self {
            ResolverKind::Pipeline(r) => r.registers_read(reads),
            ResolverKind::Multi(rs) => rs.iter().flat_map(|r| r.registers_read(reads)).collect(),
            ResolverKind::Empty | ResolverKind::Graph(_) => vec![],
        };
        regs.sort_unstable();
        regs.dedup();
        regs
    }

    /// The per-binding resolvers of a FROM subtree.
    fn into_bindings(self) -> Result<Vec<PipelineSlotResolver>> {
        match self {
            ResolverKind::Pipeline(r) => Ok(vec![r]),
            ResolverKind::Multi(rs) => Ok(rs),
            ResolverKind::Empty | ResolverKind::Graph(_) => Err(EngineError::InvalidPlan(
                "join input is not a FROM source".to_string(),
            )),
        }
    }
}

/// The names of FROM bindings, in FROM order.
fn scope_of(mut bindings: Vec<PipelineSlotResolver>) -> ResolverKind {
    match bindings.len() {
        0 => ResolverKind::Empty,
        1 => ResolverKind::Pipeline(bindings.remove(0)),
        _ => ResolverKind::Multi(bindings),
    }
}

/// The join binding `name` refers to: an alias match first, then an `AT` variable. `None` when
/// no binding or more than one matches (`FROM t1 AS x, t2 AS X` makes `x` ambiguous).
fn binding_for<'r>(
    bindings: &'r [PipelineSlotResolver],
    name: &BindingsName<'_>,
) -> Option<&'r PipelineSlotResolver> {
    let first_two = |pred: &dyn Fn(&PipelineSlotResolver) -> bool| {
        let mut matches = bindings.iter().filter(move |r| pred(r));
        (matches.next(), matches.next())
    };
    match first_two(&|r| r.matches_alias(name)) {
        (Some(r), None) => Some(r),
        (Some(_), Some(_)) => None,
        (None, _) => match first_two(&|r| r.matches_at(name)) {
            (Some(r), None) => Some(r),
            _ => None,
        },
    }
}

/// The names of a query: its own (`inner`), then those of the queries around it, innermost
/// first. Resolving a name of an outer query marks the subqueries in between as correlated.
/// Unqualified fields, and bindings whose pushed-down fields a path may read, are the query's
/// own only: an outer binding is read whole, so an inner field `a` never answers `e.a`.
struct ScopedResolver<'r> {
    inner: &'r ResolverKind,
    outer: &'r [OuterScope],
    /// Set when a name of `inner` is read.
    inner_read: &'r Cell<bool>,
    slots_read: &'r RefCell<Vec<SlotId>>,
}

impl ScopedResolver<'_> {
    /// `slot`, which a name of the query's own resolved to.
    fn inward(&self, slot: Option<SlotId>) -> Option<SlotId> {
        if slot.is_some() {
            self.inner_read.set(true);
        }
        self.slots_read.borrow_mut().extend(slot);
        slot
    }

    fn outward(&self, resolve: impl Fn(&ResolverKind) -> Option<SlotId>) -> Option<SlotId> {
        self.outer
            .iter()
            .enumerate()
            .rev()
            .find_map(|(depth, scope)| {
                let slot = resolve(&scope.resolver)?;
                self.read_outer(depth, slot);
                Some(slot)
            })
    }

    /// A name of the query at `depth` was read: the subqueries inside it are correlated.
    fn read_outer(&self, depth: usize, slot: SlotId) {
        self.slots_read.borrow_mut().push(slot);
        for scope in &self.outer[depth..] {
            scope.correlated.set(true);
        }
        let reads = &self.outer[depth].reads;
        reads.set(reads.get() + 1);
    }
}

impl SlotResolver for ScopedResolver<'_> {
    fn resolve_var(&self, name: &BindingsName<'_>, scope: VarRefType) -> Option<SlotId> {
        self.inward(self.inner.resolve_var(name, scope.clone()))
            .or_else(|| self.outward(|r| r.resolve_var(name, scope.clone())))
    }
    fn resolve_alias(&self, name: &BindingsName<'_>) -> Option<SlotId> {
        self.inward(self.inner.resolve_alias(name))
            .or_else(|| self.outward(|r| r.resolve_alias(name)))
    }
    fn resolve_field(&self, name: &BindingsName<'_>) -> Option<SlotId> {
        self.inward(self.inner.resolve_field(name))
    }
    fn is_alias(&self, name: &BindingsName<'_>) -> bool {
        self.inner.is_alias(name)
    }
    fn resolve_qualified(
        &self,
        alias: &BindingsName<'_>,
        field: &BindingsName<'_>,
    ) -> Option<SlotId> {
        // The innermost query binding `alias` answers, whether or not it pushed `field` down:
        // an inner whole-row `t` hides an outer `t`'s pushed-down `a` from `t.a`
        if self.inner.is_alias(alias) {
            return self.inward(self.inner.resolve_qualified(alias, field));
        }
        let depth = self
            .outer
            .iter()
            .rposition(|s| s.resolver.is_alias(alias))?;
        let slot = self.outer[depth].resolver.resolve_qualified(alias, field)?;
        self.read_outer(depth, slot);
        Some(slot)
    }
    fn row_present(&self, field: SlotId) -> Option<SlotId> {
        self.inner.row_present(field).or_else(|| {
            self.outer
                .iter()
                .find_map(|s| s.resolver.row_present(field))
        })
    }
    fn is_graph_var(&self, name: &BindingsName<'_>) -> bool {
        // The scope that answers the name, innermost first
        let answers = |r: &ResolverKind| r.resolve_var(name, VarRefType::Local).is_some();
        if answers(self.inner) {
            return self.inner.is_graph_var(name);
        }
        self.outer
            .iter()
            .rev()
            .find(|scope| answers(&scope.resolver))
            .is_some_and(|scope| scope.resolver.is_graph_var(name))
    }
    fn graph_element(&self, name: &BindingsName<'_>) -> Option<GraphElementVar> {
        // A subquery reads the variables of a match around it from their registers, which the
        // match writes, and is run again when they change
        let element = self.inner.graph_element(name)?;
        self.inner_read.set(true);
        Some(element)
    }
}

/// Resolves the names of one FROM binding: its alias (or table name) to the register
/// holding its whole row, and its pushed-down fields to theirs.
#[derive(Clone)]
struct PipelineSlotResolver {
    base_row_slot: Option<SlotId>,
    scan_alias: String,
    /// The scan's `AT` variable, and the register holding each row's position.
    at_alias: Option<String>,
    at_slot: Option<SlotId>,
    /// GROUP BY's keys and aggregates, by the names they are given.
    column_slots: FxHashMap<String, SlotId>,
    /// The fields the scan loads, each by the name the query reads it by.
    field_slots: Vec<(BindingsName<'static>, SlotId)>,
    /// In strict mode, the register that is true while the scan's row is not NULL, if it loads
    /// fields by name. A field that is MISSING then is absent from the row, which is an error to
    /// read. A row that is NULL, or pads an outer join, has no such error.
    row_present: Option<SlotId>,
    /// GROUP BY's output instead: its keys and aggregates by name, with no alias.
    group_output: bool,
}

impl PipelineSlotResolver {
    /// The registers a scan with `layout` fills.
    fn width(&self, layout: &ScanLayout) -> usize {
        layout.projections.len() + usize::from(self.row_present.is_some())
    }

    /// Whether `name` is the binding's `AT` variable.
    fn matches_at(&self, name: &BindingsName<'_>) -> bool {
        self.at_alias
            .as_ref()
            .is_some_and(|at| field_matches(name, at))
    }

    /// Whether `name` is the binding's alias. The name of the table it scans is not another name
    /// for it: `FROM t AS x` binds `x` alone, so `t` is an enclosing query's `t` or the table.
    fn matches_alias(&self, name: &BindingsName<'_>) -> bool {
        field_matches(name, &self.scan_alias)
    }

    /// The binding's registers that names read in `reads` resolve to: the requested
    /// fields, and the whole row when it is read (or a field is read through it).
    fn registers_read(&self, reads: &CompileContext) -> Vec<SlotId> {
        // Field requests name FROM bindings, never GROUP BY's keys and aggregates
        if self.group_output {
            return self.column_slots.values().copied().collect();
        }
        let mut whole_row = reads.needs_whole_value(&self.scan_alias);
        let mut regs = vec![];
        for request in reads.requests_for_alias(&self.scan_alias) {
            match self.resolve_field(&request.field) {
                Some(slot) => {
                    regs.push(slot);
                    regs.extend(self.row_present);
                }
                None => whole_row = true,
            }
        }
        if whole_row {
            regs.extend(self.base_row_slot);
        }
        regs.extend(self.at_slot);
        regs
    }

    /// The same binding with its registers moved up by `offset`.
    fn shifted(mut self, offset: SlotId) -> Self {
        self.base_row_slot = self.base_row_slot.map(|s| s + offset);
        self.row_present = self.row_present.map(|s| s + offset);
        for slot in self.column_slots.values_mut() {
            *slot += offset;
        }
        for (_, slot) in &mut self.field_slots {
            *slot += offset;
        }
        self
    }
}

impl SlotResolver for PipelineSlotResolver {
    fn row_present(&self, field: SlotId) -> Option<SlotId> {
        self.row_present
            .filter(|_| self.field_slots.iter().any(|(_, slot)| *slot == field))
    }

    fn resolve_qualified(
        &self,
        alias: &BindingsName<'_>,
        field: &BindingsName<'_>,
    ) -> Option<SlotId> {
        // An AT variable is a position, with no pushed-down fields
        if !self.matches_at(alias) && self.matches_alias(alias) {
            self.resolve_field(field)
        } else {
            None
        }
    }

    fn resolve_var(&self, name: &BindingsName<'_>, _scope: VarRefType) -> Option<SlotId> {
        if self.matches_at(name) || self.matches_alias(name) {
            return self.resolve_alias(name);
        }
        self.resolve_field(name)
    }

    fn resolve_alias(&self, name: &BindingsName<'_>) -> Option<SlotId> {
        if self.matches_at(name) {
            self.at_slot
        } else if self.matches_alias(name) {
            self.base_row_slot
        } else {
            None
        }
    }

    fn resolve_field(&self, name: &BindingsName<'_>) -> Option<SlotId> {
        // The query's own spelling of a field: no two of a scan's differ only in case
        let field = |(field, _): &&(BindingsName<'static>, SlotId)| match (field, name) {
            (BindingsName::CaseInsensitive(a), BindingsName::CaseInsensitive(b)) => {
                field_matches(name, a) || a == b
            }
            (a, b) => *a == *b,
        };
        let group = |(key, _): &(&String, &SlotId)| field_matches(name, key);
        self.field_slots
            .iter()
            .find(field)
            .map(|(_, slot)| *slot)
            .or_else(|| self.column_slots.iter().find(group).map(|(_, slot)| *slot))
    }

    fn is_alias(&self, name: &BindingsName<'_>) -> bool {
        self.matches_at(name) || self.matches_alias(name)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The WHERE expressions of a graph pattern, kept to be lowered once its variables are known,
/// in the order of the ids the plan names them by.
#[derive(Default)]
struct CollectWheres {
    exprs: Vec<ValueExpr>,
    /// The number of element variables of the match.
    elements: usize,
    /// For each expression of a node WHERE that reads only element variables and literals
    /// ([`graph_lower::node_only_reads`]), the variables it reads.
    node_only: Vec<Option<Vec<BindingsName<'static>>>>,
    kernels: Vec<KernelHint>,
    seeds: Vec<SeedHint>,
}

impl WhereLowering for CollectWheres {
    fn lower_where(
        &mut self,
        exprs: &[ValueExpr],
        site: WhereSite<'_>,
    ) -> std::result::Result<Box<[FilterId]>, LowerError> {
        let mut ids = Vec::with_capacity(exprs.len());
        for expr in exprs {
            let id = u32::try_from(self.exprs.len()).map_err(|_| {
                LowerError::IllegalState("a graph match with too many WHERE clauses".into())
            })?;
            let mut reads = vec![];
            let node_only = matches!(site, WhereSite::Node(_))
                && graph_lower::node_only_reads(expr, self.elements, &mut reads);
            // As `partiql-eval` plans them: a node WHERE expression that reads only its node
            // may run as a kernel, and a node WHERE of one expression may seed its head
            if let (true, WhereSite::Node(label)) = (node_only, site) {
                if let Some(kernel) = graph_lower::plan_kernel(expr) {
                    self.kernels.push(KernelHint {
                        filter: FilterId(id),
                        kernel,
                        label: label.clone(),
                    });
                }
            }
            if let ([_], WhereSite::Node(_)) = (exprs, site) {
                if let Some((var, read, _, key)) = graph_lower::seed_conjunct(expr, self.elements) {
                    self.seeds.push(SeedHint {
                        filter: FilterId(id),
                        var,
                        read,
                        key,
                    });
                }
            }
            self.node_only.push(node_only.then_some(reads));
            self.exprs.push(expr.clone());
            ids.push(FilterId(id));
        }
        Ok(ids.into_boxed_slice())
    }
}

/// The engine error of a graph pattern that did not lower.
pub(crate) fn lower_error(e: LowerError) -> EngineError {
    match e {
        LowerError::NotYetImplemented(what) => EngineError::UnsupportedExpr(what),
        other => EngineError::InvalidPlan(other.to_string()),
    }
}

/// The expressions a FROM subtree evaluates per row of what is to its left: scan sources and
/// table function arguments.
fn from_source_exprs<'p>(graph: &PlanGraph<'p>, id: OpId) -> Result<Vec<&'p ValueExpr>> {
    match graph.operator(id)? {
        BindingsOp::Scan(scan) => Ok(match &scan.expr {
            ValueExpr::Call(call) => call.arguments.iter().collect(),
            expr => vec![expr],
        }),
        BindingsOp::Join(join) => {
            let (left, right) = graph.two_inputs(id)?;
            let mut exprs = from_source_exprs(graph, left)?;
            exprs.extend(from_source_exprs(graph, right)?);
            exprs.extend(join.on.as_ref());
            Ok(exprs)
        }
        _ => Ok(vec![]),
    }
}

/// What a literal FROM source holds: a list's or bag's elements, or one value scanned as
/// `<<value>>`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InlineKind {
    List,
    Bag,
    Value,
}

/// Try to convert a scan expression to inline values: the rows of a literal list, bag or
/// struct, and which it is. None for any other expression.
fn try_expr_to_inline_values(expr: &ValueExpr) -> Option<(Vec<ValueOwned>, InlineKind)> {
    let all = |values: Vec<ValueOwned>, len: usize| (values.len() == len).then_some(values);
    match expr {
        ValueExpr::Lit(lit) => match lit.as_ref() {
            partiql_logical::Lit::List(elements) | partiql_logical::Lit::Bag(elements) => {
                let values = elements
                    .iter()
                    .filter_map(|e| lit_to_value(e).ok())
                    .collect();
                let kind = match lit.as_ref() {
                    partiql_logical::Lit::List(_) => InlineKind::List,
                    _ => InlineKind::Bag,
                };
                Some((all(values, elements.len())?, kind))
            }
            partiql_logical::Lit::Struct(_) => lit_to_value(lit)
                .ok()
                .map(|val| (vec![val], InlineKind::Value)),
            // An Ion list literal is a collection of rows
            partiql_logical::Lit::Variant(bytes, _) => match variant::decode_owned(bytes).ok()? {
                ValueOwned::List(items) => Some((items, InlineKind::List)),
                ValueOwned::Bag(items) => Some((items, InlineKind::Bag)),
                value => Some((vec![value], InlineKind::Value)),
            },
            _ => lit_to_value(lit)
                .ok()
                .map(|val| (vec![val], InlineKind::Value)),
        },
        ValueExpr::ListExpr(list) => {
            let values = list
                .elements
                .iter()
                .filter_map(try_expr_to_single_value)
                .collect();
            Some((all(values, list.elements.len())?, InlineKind::List))
        }
        ValueExpr::BagExpr(bag) => {
            let values = bag
                .elements
                .iter()
                .filter_map(try_expr_to_single_value)
                .collect();
            Some((all(values, bag.elements.len())?, InlineKind::Bag))
        }
        ValueExpr::TupleExpr(_) => {
            // A tuple expression in FROM — treat as a single row
            try_expr_to_single_value(expr).map(|val| (vec![val], InlineKind::Value))
        }
        _ => None,
    }
}

/// Try to convert a single ValueExpr to a ValueOwned (for literal expressions).
fn try_expr_to_single_value(expr: &ValueExpr) -> Option<ValueOwned> {
    match expr {
        ValueExpr::Lit(lit) => lit_to_value(lit).ok(),
        ValueExpr::TupleExpr(tuple) => {
            let mut fields = Vec::with_capacity(tuple.attrs.len());
            for (attr, val) in tuple.attrs.iter().zip(tuple.values.iter()) {
                let name = match attr {
                    ValueExpr::Lit(lit) => match lit.as_ref() {
                        partiql_logical::Lit::String(s) => s.as_str().into(),
                        _ => return None,
                    },
                    _ => return None,
                };
                let value = try_expr_to_single_value(val)?;
                fields.push(crate::value::TupleFieldOwned { name, value });
            }
            Some(ValueOwned::Tuple(crate::value::TupleOwned { fields }))
        }
        ValueExpr::ListExpr(list) => {
            let items: Vec<ValueOwned> = list
                .elements
                .iter()
                .filter_map(try_expr_to_single_value)
                .collect();
            if items.len() == list.elements.len() {
                Some(ValueOwned::List(items))
            } else {
                None
            }
        }
        ValueExpr::BagExpr(bag) => {
            let items: Vec<ValueOwned> = bag
                .elements
                .iter()
                .filter_map(try_expr_to_single_value)
                .collect();
            if items.len() == bag.elements.len() {
                Some(ValueOwned::Bag(items))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// A negative integer literal, as written (`-1`).
fn negative_literal(expr: &ValueExpr) -> bool {
    use partiql_logical::{Lit, UnaryOp};
    match expr {
        ValueExpr::Lit(lit) => match **lit {
            Lit::Int8(n) => n < 0,
            Lit::Int16(n) => n < 0,
            Lit::Int32(n) => n < 0,
            Lit::Int64(n) => n < 0,
            _ => false,
        },
        ValueExpr::UnExpr(UnaryOp::Neg, operand) => matches!(
            **operand,
            ValueExpr::Lit(ref lit) if matches!(
                **lit,
                Lit::Int8(1..) | Lit::Int16(1..) | Lit::Int32(1..) | Lit::Int64(1..)
            )
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(s: &str) -> BindingsName<'static> {
        BindingsName::CaseInsensitive(s.to_string().into())
    }

    fn binding(alias: &str, whole_row: Option<SlotId>, fields: &[(&str, SlotId)]) -> ResolverKind {
        ResolverKind::Pipeline(PipelineSlotResolver {
            base_row_slot: whole_row,
            scan_alias: alias.to_string(),
            at_alias: None,
            at_slot: None,
            column_slots: fields.iter().map(|&(f, s)| (f.to_string(), s)).collect(),
            field_slots: vec![],
            row_present: None,
            group_output: false,
        })
    }

    /// `t.a` in a subquery that binds `t` (whole) reads the subquery's `t`, even where an
    /// outer `t` pushed field `a` down. No query reaches this yet (a subquery makes every
    /// outer scan load whole rows), so it is checked on the resolver.
    #[test]
    fn inner_binding_hides_an_outer_pushed_down_field() {
        let outer = [OuterScope {
            resolver: binding("t", None, &[("a", 7)]),
            correlated: Cell::new(false),
            reads: Cell::new(0),
        }];
        let inner = binding("t", Some(3), &[]);
        let inner_read = Cell::new(false);
        let slots_read = RefCell::default();
        let scoped = ScopedResolver {
            inner: &inner,
            outer: &outer,
            inner_read: &inner_read,
            slots_read: &slots_read,
        };
        assert_eq!(scoped.resolve_qualified(&name("t"), &name("a")), None);
        assert!(!outer[0].correlated.get());

        // Without an inner `t`, the outer field answers, and the subquery is correlated
        let inner = binding("u", Some(3), &[]);
        let scoped = ScopedResolver {
            inner: &inner,
            outer: &outer,
            inner_read: &inner_read,
            slots_read: &slots_read,
        };
        assert_eq!(scoped.resolve_qualified(&name("t"), &name("a")), Some(7));
        assert!(outer[0].correlated.get());
    }
}
