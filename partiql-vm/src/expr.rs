use crate::arena::{Arena, SlotId};
use crate::cast;
use crate::compare;
use crate::datetime_math;
use crate::error::{count_u16, EngineError, Result};
use crate::graph_match::{GraphCallCode, GraphCode, GraphFunc};
use crate::hash_join::JoinCode;
use crate::json;
use crate::overlaps;
use crate::source::api::{matches_any_case, owned_name};
use crate::value::{variant, ValueOwned, ValueRef};
use partiql_common::list_index::ListIndex;
use partiql_common::quote::quoted_name;
use partiql_json::{feature, JsonError};
use partiql_logical::{
    BinaryOp, CallExpr, CallName, DBRef, JsonExpr, Lit, PathComponent, Type, ValueExpr, VarRefType,
};
use partiql_value::BindingsName;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
use rustc_hash::FxHashMap;
use std::cmp::Ordering;
use std::fmt::{self, Write};
use std::mem::replace;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub enum Expr {
    Literal(ValueOwned),
    SlotRef(SlotId),
    Add(Box<Expr>, Box<Expr>),
    Sub(Box<Expr>, Box<Expr>),
    Mul(Box<Expr>, Box<Expr>),
    Div(Box<Expr>, Box<Expr>),
    Mod(Box<Expr>, Box<Expr>),
    Exp(Box<Expr>, Box<Expr>),
    Compare(Comparison, Box<Expr>, Box<Expr>),
    /// `left AND right` (`dominant` false) or `left OR right` (`dominant` true). If `skip`, `right`
    /// is not evaluated when `left` is `dominant` (see `ValueExpr::is_boolean_or_unknown`).
    Logical {
        dominant: bool,
        left: Box<Expr>,
        right: Box<Expr>,
        skip: bool,
    },
    Not(Box<Expr>),
    Neg(Box<Expr>),
    Pos(Box<Expr>),
    IsNull(Box<Expr>),
    IsMissing(Box<Expr>),
    /// `<expr> IS [NOT] DATE | TIME | TIMESTAMP | STRING | STRUCT | LIST` (`not` for `IS NOT`).
    IsType {
        expr: Box<Expr>,
        ty: TestedType,
        not: bool,
    },
    /// `a & b`: the bitwise AND of two integers.
    BitwiseAnd(Box<Expr>, Box<Expr>),
    /// `CAST(<expr> AS <type>)` (see `cast`).
    Cast(Box<Expr>, partiql_logical::Type),
    Concat(Box<Expr>, Box<Expr>),
    In(Box<Expr>, Box<Expr>),
    Like {
        value: Box<Expr>,
        pattern: String,
        escape: String,
    },
    LikeDynamic {
        value: Box<Expr>,
        pattern: Box<Expr>,
        escape: Box<Expr>,
    },
    /// A value and the steps into it, so that a long path is no deeper than a short one.
    Path(Box<Expr>, Vec<PathStep>),
    UdfCall {
        name: String,
        args: Vec<Expr>,
    },
    Tuple {
        attrs: Vec<Expr>,
        values: Vec<Expr>,
    },
    List {
        elements: Vec<Expr>,
    },
    Bag {
        elements: Vec<Expr>,
    },
    /// The value of subquery `id` (an index into the query's subqueries), which is run into
    /// register `dst` where the expression reads it, so not at all in an operand that is skipped.
    Subquery {
        id: u32,
        dst: SlotId,
    },
    /// COLL_TO_SCALAR: the one attribute of the one tuple in a collection, NULL for an empty
    /// collection, else MISSING, or an error in strict mode.
    CollToScalar(Box<Expr>),
    /// NULLIF(a, b): NULL when `a = b` is true, else `a`.
    NullIf(Box<Expr>, Box<Expr>),
    /// COALESCE: the first value that is neither NULL nor MISSING, else NULL. Each argument
    /// is evaluated only if those before it are absent.
    Coalesce(Vec<Expr>),
    /// `CASE [operand] WHEN .. THEN .. [ELSE ..] END`: the first pair whose `WHEN` is true, or equals the
    /// operand, else the default. The operand is evaluated once, and a `WHEN` or `THEN` only when it is
    /// reached.
    Case {
        operand: Option<Box<Expr>>,
        pairs: Vec<(Expr, Expr)>,
        default: Box<Expr>,
    },
    /// `v BETWEEN lo AND hi`, each evaluated once.
    Between(Box<Expr>, Box<Expr>, Box<Expr>),
    /// `p1 OVERLAPS p2` (see `overlaps`).
    Overlaps(Box<Expr>, Box<Expr>),
    /// `row IN rows` ([`compare::in_rows`]).
    InRows(Box<Expr>, Box<Expr>),
    /// A graph function or predicate of the current graph match.
    GraphCall(Box<GraphCallCode>),
    /// A property of an element variable of the graph match at `depth`.
    GraphProperty {
        depth: u16,
        var: GraphElementVar,
        name: BindingsName<'static>,
    },
    /// Field `key`, as the query writes it, of a scan's row, which the scan loaded into `slot` by name. In
    /// strict mode it is an error when the row has no such field: `slot` is MISSING while `row_present` is true.
    RowField {
        slot: SlotId,
        row_present: SlotId,
        key: String,
    },
    /// `JSON(...)`, `JSON_VALUE`, `JSON_QUERY` or `JSON_EXISTS` (EXPERIMENTAL; see `json`).
    Json(Box<crate::json::JsonCall>),
}

/// A step of [`Expr::Path`].
#[derive(Debug, Clone)]
pub enum PathStep {
    /// `.name`, as `partiql-eval` takes it: the name matches by its case rule, and in strict mode a
    /// step that finds no value is an error.
    Key(BindingsName<'static>),
    /// `[index]`: the element of a list at a position.
    Index(Expr),
    /// `[CAST(key AS STRING)]`: the attribute of a tuple with the name a string gives.
    ComputedKey(Expr),
}

// TODO: Implement fully
#[derive(Clone, Debug)]
pub enum CastTarget {
    #[allow(dead_code)]
    I64,
    Decimal,
    F64,
    #[allow(dead_code)]
    String,
}

#[derive(Clone, Debug)]
pub enum Inst {
    LoadConst {
        dst: u16,
        const_idx: u16,
    },
    Cast {
        dst: u16,
        from: u16,
        to: CastTarget,
    },
    AddI64 {
        dst: u16,
        a: u16,
        b: u16,
    },
    AddF64 {
        dst: u16,
        a: u16,
        b: u16,
    },
    AddDecimal {
        dst: u16,
        a: u16,
        b: u16,
    },
    // TODO: Is this the right thing to do here?
    AddDynamic {
        dst: u16,
        a: u16,
        a_cast: u16,
        b: u16,
        b_cast: u16,
    },
    SubI64 {
        dst: u16,
        a: u16,
        b: u16,
    },
    SubF64 {
        dst: u16,
        a: u16,
        b: u16,
    },
    SubDecimal {
        dst: u16,
        a: u16,
        b: u16,
    },
    SubDynamic {
        dst: u16,
        a: u16,
        a_cast: u16,
        b: u16,
        b_cast: u16,
    },
    ModI64 {
        dst: u16,
        a: u16,
        b: u16,
    },
    ModF64 {
        dst: u16,
        a: u16,
        b: u16,
    },
    ModDecimal {
        dst: u16,
        a: u16,
        b: u16,
    },
    ModDynamic {
        dst: u16,
        a: u16,
        a_cast: u16,
        b: u16,
        b_cast: u16,
    },
    // --- Mul ---
    MulI64 {
        dst: u16,
        a: u16,
        b: u16,
    },
    MulF64 {
        dst: u16,
        a: u16,
        b: u16,
    },
    MulDecimal {
        dst: u16,
        a: u16,
        b: u16,
    },
    MulDynamic {
        dst: u16,
        a: u16,
        a_cast: u16,
        b: u16,
        b_cast: u16,
    },
    // --- Div ---
    DivI64 {
        dst: u16,
        a: u16,
        b: u16,
    },
    DivF64 {
        dst: u16,
        a: u16,
        b: u16,
    },
    DivDecimal {
        dst: u16,
        a: u16,
        b: u16,
    },
    DivDynamic {
        dst: u16,
        a: u16,
        a_cast: u16,
        b: u16,
        b_cast: u16,
    },
    // --- Exp ---
    ExpF64 {
        dst: u16,
        a: u16,
        b: u16,
    },
    ExpDynamic {
        dst: u16,
        a: u16,
        a_cast: u16,
        b: u16,
        b_cast: u16,
    },
    // --- Comparison ---
    /// `a = b` or `a <> b` (`compare::eq`), or `a < b`, `a <= b`, `a > b` or `a >= b`
    /// (`compare::order`), of any two values. For the last four, values of types that don't
    /// compare give MISSING, or in `strict` mode an error.
    CompareDynamic {
        dst: u16,
        a: u16,
        b: u16,
        op: Comparison,
        strict: bool,
    },
    // --- Lt ---
    /// `CAST(src AS to)`: a value that does not convert gives MISSING, or in `strict` mode an
    /// error.
    CastValue {
        dst: u16,
        src: u16,
        to: Box<partiql_logical::Type>,
        strict: bool,
    },
    /// `lhs OVERLAPS rhs`: a period that is no period gives MISSING, or in `strict` mode an
    /// error.
    Overlaps {
        dst: u16,
        lhs: u16,
        rhs: u16,
        strict: bool,
    },
    // --- Concat ---
    ConcatStr {
        dst: u16,
        a: u16,
        b: u16,
    },
    /// `a || b`. A value of type JSON as either operand is FUNCTION_TYPE_MISMATCH, an error in `strict` mode.
    ConcatDynamic {
        dst: u16,
        a: u16,
        b: u16,
        strict: bool,
    },
    // --- In ---
    /// `value IN collection`. A value of type JSON as `collection` is FUNCTION_TYPE_MISMATCH, an error in `strict`
    /// mode.
    InDynamic {
        dst: u16,
        value: u16,
        collection: u16,
        strict: bool,
        /// The index of a literal collection.
        index: Option<Arc<ListIndex>>,
    },
    /// `a AND b`. An operand that is no boolean gives MISSING, or in `strict` mode an error, whatever
    /// the other is; so do OR and NOT.
    AndBool {
        dst: u16,
        a: u16,
        b: u16,
        strict: bool,
    },
    OrBool {
        dst: u16,
        a: u16,
        b: u16,
        strict: bool,
    },
    NotBool {
        dst: u16,
        src: u16,
        strict: bool,
    },
    /// Copy `src` into `dst`, MISSING becoming NULL.
    MissingToNull {
        dst: u16,
        src: u16,
    },
    /// NULLIF: NULL when `eq` holds true, else the value in `value`.
    NullIf {
        dst: u16,
        value: u16,
        eq: u16,
    },
    /// One argument of COALESCE: if `src` is neither NULL nor MISSING, copy it into `dst` and
    /// skip the next `skip` instructions (the arguments after it). Handled in the VM loop.
    Coalesce {
        dst: u16,
        src: u16,
        skip: u32,
    },
    /// Skip the next `skip` instructions. Relative, as `Coalesce`'s skip. Handled in the VM loop.
    Skip {
        skip: u32,
    },
    /// Skip the next `skip` instructions unless `src` is true. Handled in the VM loop.
    SkipIfNotTrue {
        src: u16,
        skip: u32,
    },
    /// The left operand of AND (`on` false) or OR (`on` true), when it may skip the right one: if
    /// `src` is the boolean `on`, it decides the result, so set `dst` to it and skip the next
    /// `skip` instructions (the right operand and the operator). Handled in the VM loop.
    ShortCircuit {
        dst: u16,
        src: u16,
        on: bool,
        skip: u32,
    },
    /// `row IN rows` ([`compare::in_rows`]).
    InRows {
        dst: u16,
        row: u16,
        rows: u16,
    },
    /// COLL_TO_SCALAR (spec 9.1): a collection of one tuple with one attribute becomes that
    /// attribute's value, an empty collection becomes NULL (SQL:2023 part 2, 7.19 GR 3b), and
    /// anything else becomes MISSING, or an error in strict mode (GR 3a: a cardinality violation).
    CollToScalar {
        dst: u16,
        src: u16,
        strict: bool,
    },
    IsNull {
        dst: u16,
        src: u16,
    },
    IsMissing {
        dst: u16,
        src: u16,
    },
    /// `src IS [NOT] <ty>` (`not` for `IS NOT`): NULL for NULL; for MISSING, MISSING, or NULL
    /// for `IS NOT`, which is `NOT (src IS <ty>)`.
    IsType {
        dst: u16,
        src: u16,
        ty: TestedType,
        not: bool,
    },
    /// `a & b` of two integers. A value that is no number gives MISSING, or in `strict` mode an
    /// error, even beside NULL or MISSING; otherwise NULL and MISSING pass on (MISSING over
    /// NULL).
    BitwiseAnd {
        dst: u16,
        a: u16,
        b: u16,
        strict: bool,
    },
    /// `+src`: a number unchanged.
    PosNum {
        dst: u16,
        src: u16,
    },
    NegNum {
        dst: u16,
        src: u16,
    },
    LikeMatch {
        dst: u16,
        value: u16,
        pattern_idx: u16,
    },
    LikeDynamicMatch {
        dst: u16,
        value: u16,
        pattern: u16,
        escape: u16,
    },
    /// Bind cursor `cursor_id` to the elements of the collection in `src`, or to the value
    /// as `coercion` reads one that is no collection.
    MaterializeCursor {
        src: u16,
        cursor_id: u16,
        coercion: Coercion,
        /// The collection is a graph match's rows, which stay in the match's bank until the
        /// match runs again, so the cursor reads them in place rather than copying them.
        borrow: bool,
    },
    /// Create a table function cursor from evaluated arguments in registers.
    ///
    /// Looks up the table function by name (from the keys pool at `func_name_idx`),
    /// reads arguments from the register bank using the slot mapping stored in
    /// `TableFnScanMetadata`, calls `create()` to produce a `DataSource`, and
    /// stores it in the cursor slot. The subsequent `OpenCursor` opens it.
    CreateTableFnCursor {
        cursor_id: u16,
        func_name_idx: u16,
    },
    /// `AT`: the position (from 0) of `cursor_id`'s current row in its source; MISSING for a
    /// source that is no list (a bag, or a value read as a bag of one), which has none.
    Position {
        cursor_id: u16,
        dst: u16,
    },
    /// Strict mode `AT`: fail unless the source `cursor_id` just opened is a list, whether or
    /// not it has rows (the spec has a position variable over a bag mistyped).
    AssertOrdered {
        cursor_id: u16,
    },
    /// Fail if the field of a scan's row in `slot` is absent: MISSING while `row_present` is true. Handled in the
    /// VM loop, and by `NextRow`, `JumpIfNotTrue` and `FilterCompare` for the checks right after them.
    RowField {
        slot: SlotId,
        row_present: SlotId,
        key_idx: u16,
    },
    /// `dst = base.key`, with `key_idx` matched exactly when `exact`, else ignoring case. In
    /// strict mode a step that finds no value is an error. A NULL `base` gives NULL (SQL:2023 part 2,
    /// 6.16 GR 2), as in partiql-lang-kotlin.
    PropertyStep {
        dst: SlotId,
        base: SlotId,
        key_idx: u16,
        exact: bool,
        strict: bool,
    },
    /// `base[key]`: the attribute of the tuple `base` with the name the string `key` gives, in its own case.
    /// A NULL key of a tuple gives NULL, and so does a NULL `base`. A step that finds no value is MISSING, or in
    /// strict mode an error.
    GetKey {
        dst: u16,
        base: u16,
        key: u16,
        strict: bool,
    },
    /// `base[index]`: element `index` (from 0) of the list `base`. A position outside the list, an index
    /// that is no integer (NULL and MISSING too), or a base that is no list (a bag has no positions) is
    /// MISSING, or in strict mode an error. A NULL base is MISSING in both modes: a NULL has no type here,
    /// so it can't be told from a NULL list, as partiql-lang-kotlin does.
    GetIndex {
        dst: u16,
        base: u16,
        index: u16,
        strict: bool,
    },
    CallUdf {
        dst: u16,
        func_idx: u16,
        args: Vec<u16>,
    },
    MakeTuple {
        dst: u16,
        attr_regs: Vec<u16>,
        value_regs: Vec<u16>,
    },
    MakeList {
        dst: u16,
        element_regs: Vec<u16>,
    },
    MakeBag {
        dst: u16,
        element_regs: Vec<u16>,
    },

    /// If src is already a Tuple, copy to dst. Otherwise wrap as {'key': value}.
    /// const_idx indexes into the Program's const pool for the field name string.
    CoerceToTuple {
        dst: u16,
        src: u16,
        const_idx: u16,
    },

    /// Build one tuple from the values in `srcs`, in order: `SELECT *` over a join, where
    /// each register holds one FROM binding's row (as the legacy evaluator's
    /// `coerce_into_tuple` + concatenation).
    ///
    /// Each source contributes:
    /// - a tuple: all of its fields, in order (duplicate names are kept);
    /// - MISSING: nothing;
    /// - anything else (including the NULL of an outer join's padded side): one field
    ///   named `_1` holding the value.
    ///
    /// The result is allocated in the row's arena.
    ConcatTuples {
        /// Register receiving the new tuple.
        dst: u16,
        /// Registers holding the bindings' values, in FROM order.
        srcs: Vec<u16>,
    },

    /// Strict mode: assert src is a List or Bag. If not, runtime error.
    /// Handled in the VM dispatch loop (relational instruction).
    AssertCollection {
        src: u16,
        coercion: Coercion,
    },

    // === Relational Instructions (SFW bytecode) ===
    /// Open a data source cursor. cursor_id indexes into the VM's cursor array.
    /// The cursor's ScanLayout is determined at compile time from CursorMetadata.
    OpenCursor {
        cursor_id: u16,
    },

    /// Advance cursor to next row, writing columns into registers per ScanLayout.
    /// If no more rows, jump to `eof_target` instruction index.
    NextRow {
        cursor_id: u16,
        eof_target: u32,
    },

    /// Close cursor and release resources.
    CloseCursor {
        cursor_id: u16,
    },

    /// Unconditional jump to instruction at `target`.
    Jump {
        target: u32,
    },

    /// Jump to `target` if register `src` is NOT true (false/null/missing).
    /// Used for WHERE clause filtering.
    JumpIfNotTrue {
        src: u16,
        target: u32,
    },

    /// One comparison of a filter that is an `AND` of comparisons: jump to `target` if it is false.
    /// `all` holds whether those so far are true, or unknown: the first (`first`) sets it, and the
    /// last (`last`) jumps unless it is true. An unknown one doesn't jump before that, because an
    /// error in those after it is still raised, as by `AndBool`. Handled in the VM loop.
    FilterCompare {
        a: u16,
        b: u16,
        all: u16,
        op: Comparison,
        strict: bool,
        first: bool,
        last: bool,
        target: u32,
    },

    /// Yield the current register state as a result row. The VM pauses here
    /// and returns control to the consumer. Execution resumes at the next
    /// instruction when the consumer requests the next row.
    EmitRow,

    /// Halt execution. The query is complete.
    Halt,

    /// Decrement the i64 counter in `counter_reg`. If it was already 0, jump to `target`.
    /// Used for LIMIT: with the counter loaded with the count, once before the first row
    /// and then after each row.
    DecrOrJump {
        counter_reg: u16,
        target: u32,
    },

    /// Used for OFFSET: if the i64 counter in `counter_reg` is above 0, decrement it and jump
    /// to `target` (skipping the row); else fall through.
    SkipRow {
        counter_reg: u16,
        target: u32,
    },

    /// A LIMIT or OFFSET count: leave a non-negative integer in `reg`. Replace NULL or
    /// MISSING with `otherwise`, and anything else too, except in strict mode, where it fails.
    RowCount {
        reg: u16,
        strict: bool,
        otherwise: i64,
    },

    // === Sorter Instructions (GROUP BY, ORDER BY) ===
    /// Drop the sorter's records from a previous run and free its bank. Values read out
    /// of the sorter (by `SorterData`) are invalid afterwards: the operator must write a
    /// register before reading it again.
    SorterReset {
        sorter_id: u16,
        /// ORDER BY with a LIMIT: how many rows are read out of the sorter at the most.
        top: Option<TopRows>,
    },

    /// Copy registers `src_reg..src_reg+reg_count` from the row bank into the
    /// sorter's persistent bank, appending a new record. It stands for as many rows as register `weight`
    /// holds, or for one when that is no integer. With `group`, a
    /// row may be aggregated into the record of its group instead (see `Groups`), with its `eqg`
    /// keys in registers from `key_reg`.
    SorterInsert {
        sorter_id: u16,
        src_reg: u16,
        reg_count: u16,
        key_reg: u16,
        weight: Option<u16>,
        group: Option<Box<GroupSteps>>,
    },

    /// GROUP BY: if the current record's group was aggregated as its rows were read, read its
    /// accumulators into registers from `accums` and jump to `target`, or raise its error.
    SorterGroupAccums {
        sorter_id: u16,
        accums: u16,
        target: u32,
    },

    /// Write how many rows the current record stands for into `dst`.
    SorterWeight {
        sorter_id: u16,
        dst: u16,
    },

    /// Sort all records in the sorter by their key fields (see `SortKeys`).
    /// If the sorter is empty, jump to `eof_target`.
    SorterSort {
        sorter_id: u16,
        eof_target: u32,
    },

    /// Write the current record's fields into registers starting at `dst_reg`.
    /// Zero-copy: registers point directly into the sorter's bank.
    SorterData {
        sorter_id: u16,
        dst_reg: u16,
    },

    /// GROUP AS: make field `field` of the records of the group that just ended (from its
    /// first record up to the current one, or to the end once the sorter is exhausted) into a
    /// bag in `dst`, in input order. It lives in the sorter's bank, as `SorterData`'s values do.
    SorterGroupBag {
        sorter_id: u16,
        field: u16,
        dst: u16,
    },

    /// GROUP BY: write to `dst` whether the current record starts a group (its keys are not
    /// `eqg` to the previous record's).
    SorterNewGroup {
        sorter_id: u16,
        dst: u16,
    },

    /// Advance to the next record. If exhausted, fall through; otherwise jump to `target`.
    SorterNext {
        sorter_id: u16,
        target: u32,
    },

    /// Start a subquery: until the matching `ScratchLeave`, `NextRow` rewinds the scratch
    /// bank only to where it is now, so the temporaries of the expressions around the
    /// subquery survive its scans.
    ScratchEnter,
    /// End a subquery: free its temporaries and restore the previous floor.
    ScratchLeave,

    /// Make the sorter's records, in insertion order, into a collection in `dst` (a list
    /// when `list`, else a bag) that lives in the sorter's bank. With `fields`, each record
    /// becomes a tuple whose attributes are named by those keys (MISSING values are left
    /// out); without, each record is its one value.
    SorterCollect {
        sorter_id: u16,
        dst: u16,
        fields: Option<Vec<u16>>,
        list: bool,
    },

    // === Hash Table Instructions (DISTINCT, set operators) ===
    /// Drop the table's keys from a previous run and free its bank.
    HashReset {
        table: u16,
    },

    /// Add the key in registers `key` to the table unless it holds one `eqg` to it. Writes
    /// whether it was new to `new`.
    HashInsert {
        table: u16,
        key: Vec<u16>,
        new: u16,
    },

    /// Count the key in registers `key` once more, adding it if new.
    HashAdd {
        table: u16,
        key: Vec<u16>,
    },

    /// If the table counts the key in registers `key`, count it once less. Writes whether it
    /// did to `found`.
    HashTake {
        table: u16,
        key: Vec<u16>,
        found: u16,
    },

    // === Aggregation Instructions ===
    /// Update accumulator register with a new input value.
    /// For Count, `input_reg` is ignored (counts rows, not values).
    ///
    /// `sorter_id` is the sorter that this aggregation passes by, when the input comes straight from a scan's row: an Ion
    /// variant is decoded first, and an error of the aggregate waits in the sorter for `AggCheck`.
    ///
    /// `weight_reg` holds how many times to take the input, when one row may stand for many. It is
    /// once when that is no integer.
    AggStep {
        func: AggFunc,
        accum_reg: u16,
        input_reg: u16,
        weight_reg: Option<u16>,
        sorter_id: Option<u16>,
    },

    /// Raise the first error that `AggStep` left in the sorter, once every row has been read.
    AggCheck {
        sorter_id: u16,
    },

    /// Finalize the accumulator and write the result to `dst_reg`.
    AggFinal {
        func: AggFunc,
        accum_reg: u16,
        dst_reg: u16,
    },

    /// Reset accumulator registers `accum_start..accum_start+count` to Missing.
    AggReset {
        accum_start: u16,
        count: u16,
    },

    // === Subroutine Instructions ===
    /// Save the next instruction address into `ret_reg`, then jump to `target`.
    Gosub {
        ret_reg: u16,
        target: u32,
    },

    /// Jump to the address stored in `ret_reg`.
    Return {
        ret_reg: u16,
    },

    // === Register Operations ===
    /// Match the graph in `src` with graph match `site` of the program, into `dst`: the bag
    /// of its rows, or MISSING or NULL for a value that is no graph.
    GraphMatch {
        site: u16,
        src: SlotId,
        dst: SlotId,
    },
    /// The list of group aggregate `site`'s argument for each element of its group, into `dst`.
    GraphGroup {
        site: u16,
        dst: SlotId,
    },
    /// Graph function `call` of the current match, into `dst`.
    GraphCall {
        call: u16,
        dst: SlotId,
    },
    /// End a routine that another instruction runs in a nested run of the dispatch loop.
    GraphYield,
    /// Answer the `EXISTS` or `IN` of hash join `join`: its subquery's register gets a bag that gives the
    /// same answer as the subquery's rows. Where the join can't answer, call the subquery, as [`Inst::Gosub`] does.
    JoinProbe {
        join: u16,
    },
    /// Jump if the subquery of `join` runs for its table, not to give its rows.
    JumpIfJoining {
        join: u16,
        target: u32,
    },
    /// Make the inner key in `reg` its `eqg` key. If it is `first` in the WHERE and marking it would
    /// change nothing, jump.
    JoinKey {
        join: u16,
        reg: SlotId,
        first: bool,
        target: u32,
    },
    /// Give the inner row to the table of `join`, then jump. If the subquery runs to give its rows, do
    /// nothing.
    JoinRow {
        join: u16,
        target: u32,
    },
    /// Find the candidates for the kept side's row in the FROM clause's join `join`. If they are not known, jump
    /// to the nested loop.
    RowJoinStart {
        join: u16,
        target: u32,
    },
    /// Jump to the loop over the other side that also keeps its rows, if the kept side's row is the one that fills
    /// the table of `join`.
    RowJoinFill {
        join: u16,
        target: u32,
    },
    /// Put the next candidate in its registers, or jump after the last.
    RowJoinNext {
        join: u16,
        target: u32,
    },
    /// In the loop over the other side of `join`: jump over the row's key and the `RowJoinPass` if the loop only joins
    /// the rows. If it joins and keeps them, an error in the key makes it a loop that only joins, from there on.
    RowJoinKey {
        join: u16,
        target: u32,
    },
    /// In the loop over the other side of `join`: keep its row if the loop runs for that. Jump if it runs for that
    /// only, not to join the rows too.
    RowJoinPass {
        join: u16,
        target: u32,
    },
    /// After the last row of the loop over the other side of `join`: jump unless the loop ran to keep the rows only.
    RowJoinEnd {
        join: u16,
        target: u32,
    },
    /// In the nested loop of `join`: evaluate its conditions on the other side's row for its [`Clean`] register.
    ///
    /// [`Clean`]: crate::row_join::Clean
    RowJoinClean {
        join: u16,
    },
    /// Start `batch` again, and the joins that read its rows.
    BatchReset {
        batch: u16,
    },
    /// The next row of `batch`, or jump after the last.
    BatchNext {
        batch: u16,
        target: u32,
    },
    /// A row of the input of `batch`.
    BatchYield {
        batch: u16,
    },
    /// The end of the input of `batch`.
    BatchEnd {
        batch: u16,
    },
    /// A JSON operator call: site `site` of `Program::json_sites` on the input in `input` and the `n` `PASSING`
    /// arguments in the registers from `passing` on, into `dst`. Handled in the VM loop, which holds each site's
    /// buffers.
    Json {
        site: u16,
        input: u16,
        passing: u16,
        n: u16,
        dst: u16,
    },
    /// Copy the value in `src` to `dst`.
    Copy {
        dst: u16,
        src: u16,
    },
}

/// The type `<expr> IS [NOT] <type>` tests: `DATE`, `TIME` or `TIMESTAMP`, the last two with or
/// without a time zone, `STRING`, `STRUCT` or `LIST`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestedType {
    Date,
    Time,
    Timestamp,
    String,
    Struct,
    List,
}

impl TestedType {
    /// Whether `value`, neither NULL nor MISSING, is of the type.
    fn holds(self, value: ValueRef<'_>) -> bool {
        matches!(
            (self, value),
            (TestedType::Date, ValueRef::Date(_))
                | (TestedType::Time, ValueRef::Time(_))
                | (TestedType::Timestamp, ValueRef::Timestamp(_))
                | (TestedType::String, ValueRef::Str(_))
                | (TestedType::Struct, ValueRef::Tuple(_))
                | (TestedType::List, ValueRef::List(_))
        )
    }
}

/// A comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    Eq,
    /// The negation of `=`, NULL passed on.
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
}

impl Comparison {
    /// The comparison of two values: a boolean, NULL or MISSING.
    #[inline]
    pub(crate) fn of<'a>(
        self,
        a: ValueRef<'a>,
        b: ValueRef<'a>,
        strict: bool,
        arena: &'a Arena,
    ) -> Result<ValueRef<'a>> {
        match (a, b) {
            (ValueRef::I64(a), ValueRef::I64(b)) => Ok(ValueRef::Bool(self.holds(a.cmp(&b)))),
            (a, b) => self.of_any(a, b, strict, arena),
        }
    }

    #[inline(never)]
    fn of_any<'a>(
        self,
        a: ValueRef<'a>,
        b: ValueRef<'a>,
        strict: bool,
        arena: &'a Arena,
    ) -> Result<ValueRef<'a>> {
        if let Comparison::Eq | Comparison::NotEq = self {
            return Ok(match compare::eq(a, b, arena)? {
                ValueRef::Bool(eq) => ValueRef::Bool(eq == (self == Comparison::Eq)),
                absent => absent,
            });
        }
        Ok(match compare::order(a, b, arena)? {
            compare::Order::Missing => ValueRef::Missing,
            compare::Order::Null => ValueRef::Null,
            compare::Order::Ordered(order) => ValueRef::Bool(self.holds(order)),
            compare::Order::Unordered => ValueRef::Bool(false),
            compare::Order::Incomparable if strict => {
                // The error names the types of the values that Ion variants hold
                let (a, b) = (variant::lower(a, arena)?, variant::lower(b, arena)?);
                return Err(EngineError::TypeError(format!(
                    "{self:?} of values that don't compare: {} and {}",
                    compare::type_name(&a),
                    compare::type_name(&b)
                )));
            }
            compare::Order::Incomparable => ValueRef::Missing,
        })
    }

    /// Whether the comparison holds of two values in `order`.
    fn holds(self, order: Ordering) -> bool {
        match self {
            Comparison::Eq => order.is_eq(),
            Comparison::NotEq => order.is_ne(),
            Comparison::Lt => order.is_lt(),
            Comparison::LtEq => order.is_le(),
            Comparison::Gt => order.is_gt(),
            Comparison::GtEq => order.is_ge(),
        }
    }
}

/// What a collection a cursor scans is for, which decides how a value that is no collection
/// is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coercion {
    /// A FROM source: a value that is no collection is its one row.
    From,
    /// An operand of OUTER UNION, INTERSECT or EXCEPT (RFC-0007): NULL and MISSING are no
    /// rows, and any other value that is no collection is its one row.
    SetOp,
}

/// How many rows LIMIT and OFFSET take, once the counter of LIMIT was decremented for the first one.
///
/// The sorter then keeps at most 16 times as many rows, or 8,192 (see `TopN`), but from some row on every row in two
/// cases: a sort key of that row holds a value of type JSON, or the keys before the last seldom repeat, as in
/// `ORDER BY id, name`. It has to remember those of each row that it drops, so that a comparison with a value of type
/// JSON is refused as in a sort of every row. It drops none when fewer than 16 of a sample of about 256 rows repeat
/// them, which is at about 2,000 values equally frequent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TopRows {
    pub counter_reg: u16,
    pub skip_reg: Option<u16>,
}

/// How `SorterInsert` aggregates a row into its group.
#[derive(Debug, Clone)]
pub struct GroupSteps {
    /// How many accumulators a group has.
    pub width: u16,
    /// Each step's function, its first accumulator and its input, counted from the row's first aggregate input.
    pub steps: Vec<(AggFunc, u16, u16)>,
}

/// Aggregate function type used by AggStep and AggFinal instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggFunc {
    Sum,
    Count,
    Avg,
    Min,
    Max,
    Any,
    Every,
}

impl Inst {
    fn new_add_i64(dst: u16, a: u16, b: u16) -> Self {
        Inst::AddI64 { dst, a, b }
    }

    fn new_add_f64(dst: u16, a: u16, b: u16) -> Self {
        Inst::AddF64 { dst, a, b }
    }

    fn new_add_decimal(dst: u16, a: u16, b: u16) -> Self {
        Inst::AddDecimal { dst, a, b }
    }

    fn new_sub_i64(dst: u16, a: u16, b: u16) -> Self {
        Inst::SubI64 { dst, a, b }
    }

    fn new_sub_f64(dst: u16, a: u16, b: u16) -> Self {
        Inst::SubF64 { dst, a, b }
    }

    fn new_sub_decimal(dst: u16, a: u16, b: u16) -> Self {
        Inst::SubDecimal { dst, a, b }
    }

    fn new_mod_i64(dst: u16, a: u16, b: u16) -> Self {
        Inst::ModI64 { dst, a, b }
    }

    fn new_mod_f64(dst: u16, a: u16, b: u16) -> Self {
        Inst::ModF64 { dst, a, b }
    }

    fn new_mod_decimal(dst: u16, a: u16, b: u16) -> Self {
        Inst::ModDecimal { dst, a, b }
    }

    // --- Mul constructors ---
    fn new_mul_i64(dst: u16, a: u16, b: u16) -> Self {
        Inst::MulI64 { dst, a, b }
    }
    fn new_mul_f64(dst: u16, a: u16, b: u16) -> Self {
        Inst::MulF64 { dst, a, b }
    }
    fn new_mul_decimal(dst: u16, a: u16, b: u16) -> Self {
        Inst::MulDecimal { dst, a, b }
    }

    // --- Div constructors ---
    fn new_div_i64(dst: u16, a: u16, b: u16) -> Self {
        Inst::DivI64 { dst, a, b }
    }
    fn new_div_f64(dst: u16, a: u16, b: u16) -> Self {
        Inst::DivF64 { dst, a, b }
    }
    fn new_div_decimal(dst: u16, a: u16, b: u16) -> Self {
        Inst::DivDecimal { dst, a, b }
    }

    // --- Exp constructors ---
    fn new_exp_f64(dst: u16, a: u16, b: u16) -> Self {
        Inst::ExpF64 { dst, a, b }
    }

    // --- Gt constructors ---

    // --- Lt constructors ---
}

pub struct Program {
    pub insts: Vec<Inst>,
    pub(crate) consts: Vec<ValueOwned>,
    #[allow(dead_code)] // Arena is used to back const_refs but not accessed directly
    arena: Arena,
    const_refs: Vec<ValueRef<'static>>,
    pub keys: Vec<String>,
    pub reg_count: u16,
    #[allow(dead_code)]
    pub slot_count: u16,
    /// The graph matches, group aggregates and graph functions the program runs.
    pub(crate) graph: GraphCode,
    /// The hash joins the program runs.
    pub(crate) joins: JoinCode,
    /// The JSON operator calls, by the `site` of `Inst::Json`.
    pub(crate) json_sites: Vec<crate::json::JsonOp>,
    /// Strict mode, in which arithmetic on a value that is not a number fails.
    strict: bool,
}

// Safety: Program is Sync despite containing an Arena because:
// 1. The arena is only written to during Program::build() and Program::clone()
// 2. After construction, the arena is never mutated - it only serves as backing storage
// 3. All ValueRef references into the arena are read-only
// 4. The arena and consts are co-owned by Program and dropped together
// 5. Every other field is Sync, which the check below holds to
unsafe impl Sync for Program {}

// Does not compile if a field of [`Program`] other than its arena is not `Sync`.
const _: fn(&Program) = |program| {
    fn sync<T: Sync>(_: &T) {}
    let Program {
        insts,
        consts,
        arena: _,
        const_refs,
        keys,
        reg_count,
        slot_count,
        graph,
        joins,
        json_sites,
        strict,
    } = program;
    sync(&(insts, consts, const_refs, keys));
    sync(&(reg_count, slot_count, graph, joins, json_sites, strict));
};

impl Clone for Program {
    fn clone(&self) -> Self {
        // Create a new arena for the cloned program
        let arena = Arena::default();

        // Re-convert all constants to ValueRef using the new arena. The refs borrow the strings
        // of the clone's own constants, not this program's, which may be dropped first.
        let consts = self.consts.clone();
        let const_refs: Vec<ValueRef<'_>> = consts
            .iter()
            .map(|c| ValueRef::from_owned(c, &arena))
            .collect();

        // Safety: Same as in build() - Program owns both consts and arena. Moving `consts`
        // into the program moves the vector, not the strings its values hold.
        let const_refs: Vec<ValueRef<'static>> = unsafe { std::mem::transmute(const_refs) };

        Program {
            insts: self.insts.clone(),
            consts,
            arena,
            const_refs,
            keys: self.keys.clone(),
            reg_count: self.reg_count,
            slot_count: self.slot_count,
            graph: self.graph.clone(),
            joins: self.joins.clone(),
            json_sites: self.json_sites.clone(),
            strict: self.strict,
        }
    }
}

impl Program {
    /// Create an empty program (no instructions). Used as a default.
    pub fn empty() -> Self {
        Program {
            insts: Vec::new(),
            consts: Vec::new(),
            arena: Arena::default(),
            const_refs: Vec::new(),
            keys: Vec::new(),
            reg_count: 0,
            slot_count: 0,
            graph: GraphCode::default(),
            joins: JoinCode::default(),
            json_sites: Vec::new(),
            strict: false,
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_binary_arithmetic_dynamic<'a>(
        &self,
        dst: u16,
        lhs: u16,
        rhs: u16,
        lhs_cast: u16,
        rhs_cast: u16,
        fn_i64: fn(u16, u16, u16) -> Inst,
        fn_f64: fn(u16, u16, u16) -> Inst,
        fn_decimal: fn(u16, u16, u16) -> Inst,
        not_numbers: fn(ValueRef<'a>, ValueRef<'a>, bool) -> Result<ValueRef<'a>>,
        arena: &'a Arena,
        regs: &mut [ValueRef<'a>],
        udf: Option<&dyn UdfRegistry>,
    ) -> Result<()> {
        let av = regs[lhs as usize];
        let bv = regs[rhs as usize];
        if is_null_or_missing(av) || is_null_or_missing(bv) {
            regs[dst as usize] = arithmetic_on_unknown(av, bv, self.strict)?;
            return Ok(());
        }
        // Mixed numbers widen: an int to the other operand's type; a float with a decimal to
        // a decimal (as in the legacy evaluator)
        match (av, bv) {
            (ValueRef::I64(_), ValueRef::I64(_)) => {
                self.eval_inst(&fn_i64(dst, lhs, rhs), arena, regs, udf)?
            }
            (ValueRef::I64(_), ValueRef::F64(_)) => {
                let cast = Inst::Cast {
                    dst: lhs_cast,
                    from: lhs,
                    to: CastTarget::F64,
                };
                self.eval_inst(&cast, arena, regs, udf)?;
                self.eval_inst(&fn_f64(dst, lhs_cast, rhs), arena, regs, udf)?
            }
            (ValueRef::I64(_), ValueRef::Decimal(_)) => {
                let cast = Inst::Cast {
                    dst: lhs_cast,
                    from: lhs,
                    to: CastTarget::Decimal,
                };
                self.eval_inst(&cast, arena, regs, udf)?;
                self.eval_inst(&fn_decimal(dst, lhs_cast, rhs), arena, regs, udf)?
            }
            (ValueRef::F64(_), ValueRef::F64(_)) => {
                self.eval_inst(&fn_f64(dst, lhs, rhs), arena, regs, udf)?
            }
            (ValueRef::F64(_), ValueRef::I64(_)) => {
                let cast = Inst::Cast {
                    dst: rhs_cast,
                    from: rhs,
                    to: CastTarget::F64,
                };
                self.eval_inst(&cast, arena, regs, udf)?;
                self.eval_inst(&fn_f64(dst, lhs, rhs_cast), arena, regs, udf)?
            }
            (ValueRef::F64(_), ValueRef::Decimal(_)) => {
                let cast = Inst::Cast {
                    dst: lhs_cast,
                    from: lhs,
                    to: CastTarget::Decimal,
                };
                self.eval_inst(&cast, arena, regs, udf)?;
                match regs[lhs_cast as usize] {
                    ValueRef::Missing => regs[dst as usize] = ValueRef::Missing,
                    _ => self.eval_inst(&fn_decimal(dst, lhs_cast, rhs), arena, regs, udf)?,
                }
            }
            (ValueRef::Decimal(_), ValueRef::Decimal(_)) => {
                self.eval_inst(&fn_decimal(dst, lhs, rhs), arena, regs, udf)?
            }
            (ValueRef::Decimal(_), ValueRef::I64(_)) => {
                let cast = Inst::Cast {
                    dst: rhs_cast,
                    from: rhs,
                    to: CastTarget::Decimal,
                };
                self.eval_inst(&cast, arena, regs, udf)?;
                self.eval_inst(&fn_decimal(dst, lhs, rhs_cast), arena, regs, udf)?
            }
            (ValueRef::Decimal(_), ValueRef::F64(_)) => {
                let cast = Inst::Cast {
                    dst: rhs_cast,
                    from: rhs,
                    to: CastTarget::Decimal,
                };
                self.eval_inst(&cast, arena, regs, udf)?;
                match regs[rhs_cast as usize] {
                    ValueRef::Missing => regs[dst as usize] = ValueRef::Missing,
                    _ => self.eval_inst(&fn_decimal(dst, lhs, rhs_cast), arena, regs, udf)?,
                }
            }
            (_, _) => regs[dst as usize] = not_numbers(av, bv, self.strict)?,
        }
        Ok(())
    }
    /// Evaluate dynamic exponentiation with type coercion to f64.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_exp_dynamic<'a>(
        &self,
        dst: u16,
        lhs: u16,
        rhs: u16,
        lhs_cast: u16,
        rhs_cast: u16,
        arena: &'a Arena,
        regs: &mut [ValueRef<'a>],
        udf: Option<&dyn UdfRegistry>,
    ) -> Result<()> {
        let av = regs[lhs as usize];
        let bv = regs[rhs as usize];
        if is_null_or_missing(av) || is_null_or_missing(bv) {
            regs[dst as usize] = arithmetic_on_unknown(av, bv, self.strict)?;
            return Ok(());
        }
        // Cast both operands to f64 if needed, then use ExpF64
        let a_reg = match av {
            ValueRef::F64(_) => lhs,
            ValueRef::I64(_) | ValueRef::Decimal(_) => {
                let cast = Inst::Cast {
                    dst: lhs_cast,
                    from: lhs,
                    to: CastTarget::F64,
                };
                self.eval_inst(&cast, arena, regs, udf)?;
                lhs_cast
            }
            _ => {
                regs[dst as usize] = arithmetic_mismatch(&[av, bv], self.strict)?;
                return Ok(());
            }
        };
        let b_reg = match bv {
            ValueRef::F64(_) => rhs,
            ValueRef::I64(_) | ValueRef::Decimal(_) => {
                let cast = Inst::Cast {
                    dst: rhs_cast,
                    from: rhs,
                    to: CastTarget::F64,
                };
                self.eval_inst(&cast, arena, regs, udf)?;
                rhs_cast
            }
            _ => {
                regs[dst as usize] = arithmetic_mismatch(&[av, bv], self.strict)?;
                return Ok(());
            }
        };
        self.eval_inst(&Inst::new_exp_f64(dst, a_reg, b_reg), arena, regs, udf)?;
        Ok(())
    }

    #[inline]
    fn eval_cast<'a>(
        &self,
        dst: u16,
        from: u16,
        to: &CastTarget,
        _arena: &'a Arena,
        regs: &mut [ValueRef<'a>],
    ) -> Result<()> {
        let v = regs[from as usize];
        let result = match v {
            ValueRef::I64(i) => match to {
                CastTarget::Decimal => ValueRef::Decimal(Decimal::new(i, 0)),
                CastTarget::F64 => ValueRef::F64(i as f64),
                CastTarget::I64 => v,
                CastTarget::String => return Err(EngineError::NotImplemented),
            },
            // A float that no decimal holds (NaN, infinity) is MISSING, as in the legacy
            // evaluator
            ValueRef::F64(f) => match to {
                CastTarget::Decimal => Decimal::from_f64(f)
                    .filter(|_| f.is_finite())
                    .map_or(ValueRef::Missing, ValueRef::Decimal),
                CastTarget::F64 => v,
                _ => return Err(EngineError::NotImplemented),
            },
            ValueRef::Decimal(d) => match to {
                CastTarget::Decimal => v,
                CastTarget::I64 => {
                    ValueRef::I64(d.to_i64().expect("Could not cast decimal to integer."))
                }
                CastTarget::F64 => {
                    ValueRef::F64(d.to_f64().expect("Could not cast decimal to f64."))
                }
                CastTarget::String => return Err(EngineError::NotImplemented),
            },
            _ => return Err(EngineError::NotImplemented),
        };
        regs[dst as usize] = result;
        Ok(())
    }

    /// The constant of [`Inst::LoadConst`].
    #[inline]
    pub(crate) fn constant(&self, const_idx: u16) -> Option<ValueRef<'static>> {
        self.const_refs.get(const_idx as usize).copied()
    }

    /// Run the [`Inst::RowField`] checks from instruction `ip` on, and return the first instruction after them. A
    /// strict query has one for each field it reads, so they run here together and not one per turn of the VM
    /// loop. For an absent field, the error is its key index, for [`Self::absent_field`]: that fits in registers.
    #[inline(always)]
    pub(crate) fn check_row_fields(
        &self,
        mut ip: usize,
        regs: &[ValueRef<'_>],
    ) -> std::result::Result<usize, u16> {
        for inst in self.insts.get(ip..).unwrap_or_default() {
            let Inst::RowField {
                slot,
                row_present,
                key_idx,
            } = inst
            else {
                break;
            };
            if is_missing(regs[*slot as usize])
                && matches!(regs[*row_present as usize], ValueRef::Bool(true))
            {
                return Err(*key_idx);
            }
            ip += 1;
        }
        Ok(ip)
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn absent_field(&self, key_idx: u16) -> EngineError {
        match self.keys.get(key_idx as usize) {
            Some(key) => EngineError::TypeError(format!(
                "path step `.{key}` found no value in a row of its table"
            )),
            None => EngineError::IllegalState("invalid key index".to_string()),
        }
    }

    #[inline]
    /// Run a scalar instruction. An Ion variant it reads as a value is first decoded (into
    /// `arena`) in its register, so each operator sees VM values only, then put back: a
    /// result row shows the literal as written.
    pub(crate) fn eval_inst<'a>(
        &self,
        inst: &Inst,
        arena: &'a Arena,
        regs: &mut [ValueRef<'a>],
        udf: Option<&dyn UdfRegistry>,
    ) -> Result<()> {
        let Some(operands) = ValueOperands::of(inst) else {
            return self.eval_decoded(inst, arena, regs, udf);
        };
        let mut variants = [None; 3];
        for (saved, &reg) in variants.iter_mut().zip(operands.regs()) {
            let value = regs[reg as usize];
            if let ValueRef::Variant(..) = value {
                regs[reg as usize] = variant::lower(value, arena)?;
                *saved = Some((reg, value));
            }
        }
        let result = self.eval_decoded(inst, arena, regs, udf);
        for (reg, value) in variants.into_iter().flatten() {
            if operands.dst != Some(reg) {
                regs[reg as usize] = value;
            }
        }
        result
    }

    /// Run a scalar instruction whose operands are decoded.
    pub(crate) fn eval_decoded<'a>(
        &self,
        inst: &Inst,
        arena: &'a Arena,
        regs: &mut [ValueRef<'a>],
        udf: Option<&dyn UdfRegistry>,
    ) -> Result<()> {
        match inst {
            Inst::AddI64 { dst, a, b } => {
                let av = regs[*a as usize].as_i64()?;
                let bv = regs[*b as usize].as_i64()?;
                regs[*dst as usize] = ValueRef::I64(arithmetic(av.checked_add(bv))?);
            }
            Inst::AddF64 { dst, a, b } => {
                let av = regs[*a as usize].as_f64()?;
                let bv = regs[*b as usize].as_f64()?;
                regs[*dst as usize] = ValueRef::F64(av + bv);
            }
            Inst::AddDecimal { dst, a, b } => {
                let av = regs[*a as usize].as_decimal()?;
                let bv = regs[*b as usize].as_decimal()?;
                regs[*dst as usize] = ValueRef::Decimal(arithmetic(av.checked_add(bv))?);
            }
            Inst::Cast { dst, from, to } => {
                self.eval_cast(*dst, *from, to, arena, regs)?;
            }
            // TODO: If we want to make sure that we inline the other functions, we can create two variants of Inst (Static and Dynamic). Then, eval_inst will match
            // on type and then match on instruction. Dynamic instructions will be the only ones that may not be inlined.
            Inst::AddDynamic {
                dst,
                a,
                b,
                a_cast,
                b_cast,
            } => {
                self.eval_binary_arithmetic_dynamic(
                    *dst,
                    *a,
                    *b,
                    *a_cast,
                    *b_cast,
                    Inst::new_add_i64,
                    Inst::new_add_f64,
                    Inst::new_add_decimal,
                    datetime_math::add,
                    arena,
                    regs,
                    udf,
                )?;
            }
            Inst::SubI64 { dst, a, b } => {
                let av = regs[*a as usize].as_i64()?;
                let bv = regs[*b as usize].as_i64()?;
                regs[*dst as usize] = ValueRef::I64(arithmetic(av.checked_sub(bv))?);
            }
            Inst::SubF64 { dst, a, b } => {
                let av = regs[*a as usize].as_f64()?;
                let bv = regs[*b as usize].as_f64()?;
                regs[*dst as usize] = ValueRef::F64(av - bv);
            }
            Inst::SubDecimal { dst, a, b } => {
                let av = regs[*a as usize].as_decimal()?;
                let bv = regs[*b as usize].as_decimal()?;
                regs[*dst as usize] = ValueRef::Decimal(arithmetic(av.checked_sub(bv))?);
            }
            Inst::SubDynamic {
                dst,
                a,
                b,
                a_cast,
                b_cast,
            } => {
                self.eval_binary_arithmetic_dynamic(
                    *dst,
                    *a,
                    *b,
                    *a_cast,
                    *b_cast,
                    Inst::new_sub_i64,
                    Inst::new_sub_f64,
                    Inst::new_sub_decimal,
                    datetime_math::subtract,
                    arena,
                    regs,
                    udf,
                )?;
            }
            Inst::ModI64 { dst, a, b } => {
                let av = regs[*a as usize].as_i64()?;
                let bv = regs[*b as usize].as_i64()?;
                regs[*dst as usize] = ValueRef::I64(arithmetic(av.checked_rem(bv))?);
            }
            Inst::ModF64 { dst, a, b } => {
                let av = regs[*a as usize].as_f64()?;
                let bv = regs[*b as usize].as_f64()?;
                regs[*dst as usize] = ValueRef::F64(av % bv);
            }
            Inst::ModDecimal { dst, a, b } => {
                let av = regs[*a as usize].as_decimal()?;
                let bv = regs[*b as usize].as_decimal()?;
                regs[*dst as usize] = ValueRef::Decimal(arithmetic(av.checked_rem(bv))?);
            }
            Inst::ModDynamic {
                dst,
                a,
                b,
                a_cast,
                b_cast,
            } => {
                self.eval_binary_arithmetic_dynamic(
                    *dst,
                    *a,
                    *b,
                    *a_cast,
                    *b_cast,
                    Inst::new_mod_i64,
                    Inst::new_mod_f64,
                    Inst::new_mod_decimal,
                    numbers_only,
                    arena,
                    regs,
                    udf,
                )?;
            }
            // --- Mul ---
            Inst::MulI64 { dst, a, b } => {
                let av = regs[*a as usize].as_i64()?;
                let bv = regs[*b as usize].as_i64()?;
                regs[*dst as usize] = ValueRef::I64(arithmetic(av.checked_mul(bv))?);
            }
            Inst::MulF64 { dst, a, b } => {
                let av = regs[*a as usize].as_f64()?;
                let bv = regs[*b as usize].as_f64()?;
                regs[*dst as usize] = ValueRef::F64(av * bv);
            }
            Inst::MulDecimal { dst, a, b } => {
                let av = regs[*a as usize].as_decimal()?;
                let bv = regs[*b as usize].as_decimal()?;
                regs[*dst as usize] = ValueRef::Decimal(arithmetic(av.checked_mul(bv))?);
            }
            Inst::MulDynamic {
                dst,
                a,
                b,
                a_cast,
                b_cast,
            } => {
                self.eval_binary_arithmetic_dynamic(
                    *dst,
                    *a,
                    *b,
                    *a_cast,
                    *b_cast,
                    Inst::new_mul_i64,
                    Inst::new_mul_f64,
                    Inst::new_mul_decimal,
                    numbers_only,
                    arena,
                    regs,
                    udf,
                )?;
            }
            // --- Div ---
            Inst::DivI64 { dst, a, b } => {
                let av = regs[*a as usize].as_i64()?;
                let bv = regs[*b as usize].as_i64()?;
                regs[*dst as usize] = ValueRef::I64(arithmetic(av.checked_div(bv))?);
            }
            Inst::DivF64 { dst, a, b } => {
                let av = regs[*a as usize].as_f64()?;
                let bv = regs[*b as usize].as_f64()?;
                regs[*dst as usize] = ValueRef::F64(av / bv);
            }
            Inst::DivDecimal { dst, a, b } => {
                let av = regs[*a as usize].as_decimal()?;
                let bv = regs[*b as usize].as_decimal()?;
                regs[*dst as usize] = ValueRef::Decimal(arithmetic(av.checked_div(bv))?);
            }
            Inst::DivDynamic {
                dst,
                a,
                b,
                a_cast,
                b_cast,
            } => {
                self.eval_binary_arithmetic_dynamic(
                    *dst,
                    *a,
                    *b,
                    *a_cast,
                    *b_cast,
                    Inst::new_div_i64,
                    Inst::new_div_f64,
                    Inst::new_div_decimal,
                    numbers_only,
                    arena,
                    regs,
                    udf,
                )?;
            }
            // --- Exp ---
            Inst::ExpF64 { dst, a, b } => {
                let av = regs[*a as usize].as_f64()?;
                let bv = regs[*b as usize].as_f64()?;
                regs[*dst as usize] = ValueRef::F64(av.powf(bv));
            }
            Inst::ExpDynamic {
                dst,
                a,
                b,
                a_cast,
                b_cast,
            } => {
                self.eval_exp_dynamic(*dst, *a, *b, *a_cast, *b_cast, arena, regs, udf)?;
            }
            // --- Concat ---
            Inst::ConcatStr { dst, a, b } => {
                let result = match (regs[*a as usize], regs[*b as usize]) {
                    (ValueRef::Str(a_str), ValueRef::Str(b_str)) => {
                        let mut s = String::with_capacity(a_str.len() + b_str.len());
                        s.push_str(a_str);
                        s.push_str(b_str);
                        let bytes = s.into_bytes();
                        let slice = arena.alloc_slice(&bytes);
                        // Safety: we just built this from valid UTF-8 strings
                        let str_ref = unsafe { std::str::from_utf8_unchecked(slice) };
                        ValueRef::Str(str_ref)
                    }
                    _ => {
                        return Err(EngineError::TypeError(
                            "concat requires string operands".to_string(),
                        ));
                    }
                };
                regs[*dst as usize] = result;
            }
            Inst::ConcatDynamic { dst, a, b, strict } => {
                let av = regs[*a as usize];
                let bv = regs[*b as usize];
                if !matches!((av, bv), (ValueRef::Str(_), ValueRef::Str(_))) {
                    regs[*dst as usize] = concat_not_strings(av, bv, *strict)?;
                } else {
                    self.eval_inst(
                        &Inst::ConcatStr {
                            dst: *dst,
                            a: *a,
                            b: *b,
                        },
                        arena,
                        regs,
                        udf,
                    )?;
                }
            }
            // --- In ---
            Inst::InDynamic {
                dst,
                value,
                collection,
                strict,
                index,
            } => {
                let val = regs[*value as usize];
                let coll = regs[*collection as usize];
                // A value of type JSON on the right is not iterated, as PLK has no overload for it
                if matches!(coll, ValueRef::Json(_)) {
                    regs[*dst as usize] = undefined_on_json("IN", *strict)?;
                // Nor is another value that is no collection (`x IN 1`: the parser reads `x IN (1)` as
                // `x IN [1]`). It is a type mismatch, whatever the value on the left
                } else if !matches!(
                    coll,
                    ValueRef::List(_) | ValueRef::Bag(_) | ValueRef::Null | ValueRef::Missing
                ) {
                    regs[*dst as usize] = in_no_collection(coll, *strict)?;
                // A NULL or MISSING value has nothing to be compared with in an empty collection, so
                // `IN` is false, as `= ANY` over no rows is (SQL:2023 part 2, 8.9 GR 2)
                } else if matches!(val, ValueRef::Null | ValueRef::Missing) {
                    regs[*dst as usize] = match coll {
                        ValueRef::List([]) | ValueRef::Bag([]) => ValueRef::Bool(false),
                        _ => ValueRef::Null,
                    };
                } else {
                    regs[*dst as usize] = match coll {
                        // True if an element `=` the value; else NULL if a comparison was
                        // NULL (an element was absent: it might have been equal);
                        // else false (SQL:2023 part 2, 8.4 SR 5 and 8.9 GR 2)
                        ValueRef::List(items) | ValueRef::Bag(items) => {
                            in_items(val, items, index.as_deref(), arena)?
                        }
                        _ => ValueRef::Null,
                    };
                }
            }
            // Three-valued logic, as `partiql_value`'s `BinaryAnd`/`BinaryOr`/`Not`: NULL and
            // MISSING are unknown; any other non-boolean is a type mismatch.
            Inst::AndBool { dst, a, b, strict } => {
                regs[*dst as usize] = logic(regs[*a as usize], regs[*b as usize], false, *strict)?;
            }
            Inst::OrBool { dst, a, b, strict } => {
                regs[*dst as usize] = logic(regs[*a as usize], regs[*b as usize], true, *strict)?;
            }
            Inst::NotBool { dst, src, strict } => {
                regs[*dst as usize] = match regs[*src as usize] {
                    ValueRef::Bool(v) => ValueRef::Bool(!v),
                    ValueRef::Null | ValueRef::Missing => ValueRef::Null,
                    other if *strict => {
                        return Err(EngineError::TypeError(format!(
                            "NOT expects a boolean operand, found {}",
                            compare::type_name(&other)
                        )))
                    }
                    _ => ValueRef::Missing,
                };
            }
            Inst::MissingToNull { dst, src } => {
                regs[*dst as usize] = match regs[*src as usize] {
                    ValueRef::Missing => ValueRef::Null,
                    other => other,
                };
            }
            Inst::RowCount {
                reg,
                strict,
                otherwise,
            } => {
                regs[*reg as usize] = match regs[*reg as usize] {
                    ValueRef::I64(n) if n >= 0 => ValueRef::I64(n),
                    // An unknown count is no count (`LIMIT NULL`), in strict mode too
                    ValueRef::Null | ValueRef::Missing => ValueRef::I64(*otherwise),
                    other if *strict => {
                        let found = match other {
                            ValueRef::I64(_) => "a negative INT",
                            other => compare::type_name(&other),
                        };
                        return Err(EngineError::StrictModeViolation(format!(
                            "LIMIT and OFFSET take a non-negative integer, not {found}"
                        )));
                    }
                    _ => ValueRef::I64(*otherwise),
                };
            }
            Inst::NullIf { dst, value, eq } => {
                regs[*dst as usize] = match regs[*eq as usize] {
                    ValueRef::Bool(true) => ValueRef::Null,
                    _ => regs[*value as usize],
                };
            }
            Inst::InRows { dst, row, rows } => {
                regs[*dst as usize] =
                    compare::in_rows(regs[*row as usize], regs[*rows as usize], arena)?;
            }
            Inst::CollToScalar { dst, src, strict } => {
                regs[*dst as usize] = coll_to_scalar(regs[*src as usize], *strict)?;
            }
            // An Ion typed null (`null.int`) is NULL once decoded
            Inst::IsNull { dst, src } => {
                regs[*dst as usize] = ValueRef::Bool(is_null_or_missing(regs[*src as usize]));
            }
            Inst::IsMissing { dst, src } => {
                regs[*dst as usize] =
                    ValueRef::Bool(matches!(regs[*src as usize], ValueRef::Missing));
            }
            Inst::IsType { dst, src, ty, not } => {
                regs[*dst as usize] = match regs[*src as usize] {
                    ValueRef::Null => ValueRef::Null,
                    ValueRef::Missing if *not => ValueRef::Null,
                    ValueRef::Missing => ValueRef::Missing,
                    value => ValueRef::Bool(ty.holds(value) != *not),
                };
            }
            Inst::BitwiseAnd { dst, a, b, strict } => {
                let (av, bv) = (regs[*a as usize], regs[*b as usize]);
                let number = |v: &ValueRef<'_>| {
                    matches!(
                        v,
                        ValueRef::I64(_) | ValueRef::F64(_) | ValueRef::Decimal(_)
                    )
                };
                // A value that is no number makes a type mismatch, even beside NULL or MISSING,
                // as in the tree-walking evaluator and the reference results: MISSING, or in
                // strict mode an error. Otherwise an unknown operand makes the result unknown,
                // MISSING over NULL.
                let mismatch = |v: &ValueRef<'_>| !(is_null_or_missing(*v) || number(v));
                let mismatched = mismatch(&av) || mismatch(&bv);
                regs[*dst as usize] = match (av, bv) {
                    _ if mismatched && *strict => {
                        return Err(EngineError::TypeError(format!(
                            "`&` expects integer operands, found {} and {}",
                            compare::type_name(&av),
                            compare::type_name(&bv)
                        )))
                    }
                    _ if mismatched => ValueRef::Missing,
                    _ if is_missing(av) || is_missing(bv) => ValueRef::Missing,
                    _ if is_null_or_missing(av) || is_null_or_missing(bv) => ValueRef::Null,
                    (ValueRef::I64(x), ValueRef::I64(y)) => ValueRef::I64(x & y),
                    // Two numbers, one of them no integer.
                    // TODO: the reference results coerce a DECIMAL, REAL or DOUBLE PRECISION
                    // operand to a BIGINT (a DECIMAL rounded half to even, out of range an
                    // error) and AND the BIGINTs; until a case pins that, it is not implemented:
                    // an error in strict mode, MISSING in permissive mode, as in the
                    // tree-walking evaluator.
                    _ if *strict => {
                        return Err(EngineError::UnsupportedExpr(
                            "`&` of a DECIMAL, REAL or DOUBLE PRECISION operand".to_string(),
                        ))
                    }
                    _ => ValueRef::Missing,
                };
            }
            Inst::CastValue {
                dst,
                src,
                to,
                strict,
            } => {
                // RFC 0107's CAST table: only a value of type JSON casts to JSON, unchanged, and a value of type
                // JSON casts to nothing else. Any other cast into or out of JSON is UNDEFINED_CAST, MISSING in
                // permissive mode. An Ion value to JSON has no mapping yet: FEATURE_NOT_SUPPORTED, fatal.
                let value = regs[*src as usize];
                let json_target = **to == Type::JsonType;
                match (value, json_target) {
                    (ValueRef::Null | ValueRef::Missing | ValueRef::Json(_), true) => {
                        regs[*dst as usize] = value;
                        return Ok(());
                    }
                    (ValueRef::Variant(..), true) => {
                        return Err(EngineError::Json(JsonError::not_supported(
                            feature::CAST_ION_TO_JSON,
                        )))
                    }
                    (_, true) | (ValueRef::Json(_), false) => {
                        if *strict {
                            return Err(EngineError::Json(JsonError::undefined_cast(
                                compare::type_name(&value),
                                to.name(),
                            )));
                        }
                        regs[*dst as usize] = ValueRef::Missing;
                        return Ok(());
                    }
                    _ => {}
                }
                regs[*dst as usize] = match cast::cast(regs[*src as usize], to, arena) {
                    Ok(v) => v,
                    Err(why) if *strict => {
                        return Err(EngineError::TypeError(format!(
                            "CAST to {}: {why}",
                            to.name()
                        )))
                    }
                    Err(_) => ValueRef::Missing,
                };
            }
            Inst::Overlaps {
                dst,
                lhs,
                rhs,
                strict,
            } => {
                regs[*dst as usize] =
                    match overlaps::overlaps(regs[*lhs as usize], regs[*rhs as usize], arena) {
                        Ok(v) => v,
                        Err(why) if *strict => {
                            return Err(EngineError::TypeError(format!("OVERLAPS: {why}")))
                        }
                        Err(_) => ValueRef::Missing,
                    };
            }
            Inst::PosNum { dst, src } => {
                regs[*dst as usize] = match regs[*src as usize] {
                    value @ (ValueRef::I64(_)
                    | ValueRef::F64(_)
                    | ValueRef::Decimal(_)
                    | ValueRef::Null
                    | ValueRef::Missing) => value,
                    other => arithmetic_mismatch(&[other], self.strict)?,
                };
            }
            Inst::NegNum { dst, src } => {
                regs[*dst as usize] = match regs[*src as usize] {
                    ValueRef::I64(n) => ValueRef::I64(arithmetic(n.checked_neg())?),
                    ValueRef::F64(n) => ValueRef::F64(-n),
                    ValueRef::Decimal(d) => ValueRef::Decimal(-d),
                    ValueRef::Null => ValueRef::Null,
                    ValueRef::Missing => ValueRef::Missing,
                    other => arithmetic_mismatch(&[other], self.strict)?,
                };
            }
            Inst::LikeMatch {
                dst,
                value,
                pattern_idx,
            } => {
                let pattern_str = self
                    .keys
                    .get(*pattern_idx as usize)
                    .ok_or_else(|| EngineError::IllegalState("invalid pattern key".to_string()))?;
                regs[*dst as usize] = match regs[*value as usize] {
                    ValueRef::Str(s) => match regex::Regex::new(pattern_str) {
                        Ok(re) => ValueRef::Bool(re.is_match(s)),
                        Err(_) => ValueRef::Missing,
                    },
                    ValueRef::Null => ValueRef::Null,
                    ValueRef::Missing => ValueRef::Missing,
                    _ => ValueRef::Missing,
                };
            }
            Inst::LikeDynamicMatch {
                dst,
                value,
                pattern,
                escape,
            } => {
                regs[*dst as usize] = match (
                    regs[*value as usize],
                    regs[*pattern as usize],
                    regs[*escape as usize],
                ) {
                    (ValueRef::Str(v), ValueRef::Str(p), ValueRef::Str(e)) => {
                        let re_pattern = like_to_re_pattern(p, e);
                        match regex::Regex::new(&re_pattern) {
                            Ok(re) => ValueRef::Bool(re.is_match(v)),
                            Err(_) => ValueRef::Missing,
                        }
                    }
                    (ValueRef::Null, _, _) | (_, ValueRef::Null, _) => ValueRef::Null,
                    (ValueRef::Missing, _, _) | (_, ValueRef::Missing, _) => ValueRef::Missing,
                    _ => ValueRef::Missing,
                };
            }
            Inst::PropertyStep {
                dst,
                base,
                key_idx,
                exact,
                strict,
            } => {
                let key = self
                    .keys
                    .get(*key_idx as usize)
                    .ok_or_else(|| EngineError::IllegalState("invalid key index".to_string()))?;
                let base = regs[*base as usize];
                if matches!(base, ValueRef::Json(_)) {
                    return Err(path_step_on_json());
                }
                let found = match base {
                    ValueRef::Null => Some(ValueRef::Null),
                    ValueRef::Tuple(t) => {
                        let key_ascii = key.is_ascii();
                        t.fields
                            .iter()
                            .find(|f| match exact {
                                true => f.name == key,
                                false => matches_any_case(key, key_ascii, f.name),
                            })
                            .map(|f| f.value)
                    }
                    _ => None,
                };
                regs[*dst as usize] = match found {
                    Some(value) => value,
                    None if *strict => {
                        let step = match exact {
                            true => format!(".\"{key}\""),
                            false => format!(".{key}"),
                        };
                        return Err(EngineError::TypeError(format!(
                            "path step `{step}` found no value in a value of type `{}`",
                            compare::type_name(&base)
                        )));
                    }
                    None => ValueRef::Missing,
                };
            }
            Inst::GetIndex {
                dst,
                base,
                index,
                strict,
            } => {
                let (base, index) = (regs[*base as usize], regs[*index as usize]);
                if matches!(base, ValueRef::Json(_)) {
                    return Err(path_step_on_json());
                }
                regs[*dst as usize] = match (base, index) {
                    (ValueRef::Null, _) => ValueRef::Missing,
                    (ValueRef::List(items), ValueRef::I64(i)) => {
                        match usize::try_from(i).ok().and_then(|i| items.get(i)) {
                            Some(element) => *element,
                            None if *strict => {
                                return Err(EngineError::TypeError(format!(
                                    "index {i} is out of range for a list of {} elements",
                                    items.len()
                                )))
                            }
                            None => ValueRef::Missing,
                        }
                    }
                    _ if !*strict => ValueRef::Missing,
                    // An integer too big for an i64 is decoded as a decimal of scale 0
                    (ValueRef::List(items), ValueRef::Decimal(i)) if i.scale() == 0 => {
                        return Err(EngineError::TypeError(format!(
                            "index {i} is out of range for a list of {} elements",
                            items.len()
                        )))
                    }
                    (ValueRef::List(_), index) => {
                        return Err(EngineError::TypeError(format!(
                            "an index must be an integer, not {}",
                            crate::compare::type_name(&index)
                        )))
                    }
                    (base, _) => {
                        return Err(EngineError::TypeError(format!(
                            "cannot index {}: only a list has positions",
                            crate::compare::type_name(&base)
                        )))
                    }
                };
            }
            Inst::GetKey {
                dst,
                base,
                key,
                strict,
            } => {
                let (base, key) = (regs[*base as usize], regs[*key as usize]);
                regs[*dst as usize] = computed_key(base, key, *strict)?;
            }
            Inst::CallUdf {
                dst,
                func_idx,
                args,
            } => {
                let name = self
                    .keys
                    .get(*func_idx as usize)
                    .ok_or_else(|| EngineError::IllegalState("invalid udf key".to_string()))?;
                let registry = udf.ok_or_else(|| EngineError::UdfNotFound(name.clone()))?;
                let mut argv = Vec::with_capacity(args.len());
                for arg in args {
                    argv.push(variant::lower(regs[*arg as usize], arena)?);
                }
                let result = registry.call(name, &argv, arena)?;
                regs[*dst as usize] = result;
            }
            Inst::MakeTuple {
                dst,
                attr_regs,
                value_regs,
            } => {
                // As in the legacy evaluator, an attribute whose name is no string, or whose
                // value is MISSING, is left out
                let mut fields = Vec::with_capacity(attr_regs.len());
                for (attr_reg, value_reg) in attr_regs.iter().zip(value_regs) {
                    let name = variant::lower(regs[*attr_reg as usize], arena)?;
                    let value = regs[*value_reg as usize];
                    if matches!(name, ValueRef::Str(_)) && !matches!(value, ValueRef::Missing) {
                        fields.push((name, value));
                    }
                }
                let tuple_ref = arena.alloc_tuple(fields);
                regs[*dst as usize] = ValueRef::Tuple(tuple_ref);
            }
            Inst::MakeList { dst, element_regs } => {
                // Zero-copy list construction!
                // Collect ValueRefs from element registers
                let elements: Vec<ValueRef<'a>> =
                    element_regs.iter().map(|reg| regs[*reg as usize]).collect();

                // Single arena allocation for the element slice
                let list_slice = arena.alloc_slice(&elements);
                regs[*dst as usize] = ValueRef::List(list_slice);
            }
            Inst::MakeBag { dst, element_regs } => {
                // Zero-copy bag construction!
                // Collect ValueRefs from element registers
                let elements: Vec<ValueRef<'a>> =
                    element_regs.iter().map(|reg| regs[*reg as usize]).collect();

                // Single arena allocation for the element slice
                let bag_slice = arena.alloc_slice(&elements);
                regs[*dst as usize] = ValueRef::Bag(bag_slice);
            }

            Inst::CoerceToTuple {
                dst,
                src,
                const_idx,
            } => {
                let value = regs[*src as usize];
                match value {
                    ValueRef::Tuple(_) => {
                        regs[*dst as usize] = value;
                    }
                    // A MISSING row has no attributes
                    ValueRef::Missing => {
                        regs[*dst as usize] = ValueRef::Tuple(arena.alloc_tuple([]));
                    }
                    _ => {
                        let name_ref = self
                            .const_refs
                            .get(*const_idx as usize)
                            .copied()
                            .ok_or_else(|| {
                                EngineError::IllegalState("invalid const index".to_string())
                            })?;
                        let fields = std::iter::once((name_ref, value));
                        let tuple_ref = arena.alloc_tuple(fields);
                        regs[*dst as usize] = ValueRef::Tuple(tuple_ref);
                    }
                }
            }

            Inst::ConcatTuples { dst, srcs } => {
                let name = ValueRef::Str("_1");
                let mut fields = Vec::new();
                // `srcs` has no fixed length, so its variants are decoded here
                for src in srcs {
                    match variant::lower(regs[*src as usize], arena)? {
                        ValueRef::Tuple(t) => {
                            fields.extend(t.fields.iter().map(|f| (ValueRef::Str(f.name), f.value)))
                        }
                        ValueRef::Missing => {}
                        value => fields.push((name, value)),
                    }
                }
                regs[*dst as usize] = ValueRef::Tuple(arena.alloc_tuple(fields));
            }

            // The interpreter loop runs these itself, so reaching one here is a bug
            Inst::OpenCursor { .. }
            | Inst::NextRow { .. }
            | Inst::Position { .. }
            | Inst::AssertOrdered { .. }
            | Inst::CloseCursor { .. }
            | Inst::Jump { .. }
            | Inst::JumpIfNotTrue { .. }
            | Inst::FilterCompare { .. }
            | Inst::EmitRow
            | Inst::Halt
            | Inst::DecrOrJump { .. }
            | Inst::SkipRow { .. }
            | Inst::RowField { .. }
            | Inst::Coalesce { .. }
            | Inst::Skip { .. }
            | Inst::SkipIfNotTrue { .. }
            | Inst::ShortCircuit { .. }
            | Inst::MaterializeCursor { .. }
            | Inst::CreateTableFnCursor { .. }
            | Inst::AssertCollection { .. }
            | Inst::SorterReset { .. }
            | Inst::SorterInsert { .. }
            | Inst::SorterGroupAccums { .. }
            | Inst::SorterWeight { .. }
            | Inst::SorterSort { .. }
            | Inst::SorterData { .. }
            | Inst::SorterNext { .. }
            | Inst::SorterCollect { .. }
            | Inst::HashReset { .. }
            | Inst::HashInsert { .. }
            | Inst::HashAdd { .. }
            | Inst::HashTake { .. }
            | Inst::ScratchEnter
            | Inst::ScratchLeave
            | Inst::AggStep { .. }
            | Inst::AggCheck { .. }
            | Inst::AggFinal { .. }
            | Inst::AggReset { .. }
            | Inst::Gosub { .. }
            | Inst::Return { .. }
            | Inst::Copy { .. }
            | Inst::CompareDynamic { .. }
            | Inst::LoadConst { .. }
            | Inst::Json { .. }
            | Inst::SorterNewGroup { .. }
            | Inst::SorterGroupBag { .. }
            | Inst::GraphMatch { .. }
            | Inst::GraphGroup { .. }
            | Inst::GraphCall { .. }
            | Inst::GraphYield
            | Inst::JoinProbe { .. }
            | Inst::JumpIfJoining { .. }
            | Inst::JoinKey { .. }
            | Inst::JoinRow { .. }
            | Inst::RowJoinStart { .. }
            | Inst::RowJoinNext { .. }
            | Inst::RowJoinKey { .. }
            | Inst::RowJoinPass { .. }
            | Inst::RowJoinEnd { .. }
            | Inst::RowJoinFill { .. }
            | Inst::RowJoinClean { .. }
            | Inst::BatchReset { .. }
            | Inst::BatchNext { .. }
            | Inst::BatchYield { .. }
            | Inst::BatchEnd { .. } => {
                return Err(EngineError::IllegalState(
                    "an instruction of the interpreter loop reached eval_inst".to_string(),
                ));
            }
        }

        Ok(())
    }
}

pub(crate) trait UdfRegistry {
    fn call<'a>(&self, name: &str, args: &[ValueRef<'a>], arena: &'a Arena)
        -> Result<ValueRef<'a>>;
}

pub trait SlotResolver {
    fn resolve_var(&self, name: &BindingsName<'_>, scope: VarRefType) -> Option<SlotId>;
    fn resolve_alias(&self, name: &BindingsName<'_>) -> Option<SlotId>;
    fn resolve_field(&self, name: &BindingsName<'_>) -> Option<SlotId>;
    fn is_alias(&self, name: &BindingsName<'_>) -> bool;
    /// The slot holding field `field` of the binding named `alias`, when the scan projected it.
    fn resolve_qualified(
        &self,
        alias: &BindingsName<'_>,
        field: &BindingsName<'_>,
    ) -> Option<SlotId>;
    /// For the slot of a field loaded by name in strict mode, the slot that is true while its row
    /// is not NULL.
    fn row_present(&self, _field: SlotId) -> Option<SlotId> {
        None
    }
    /// Whether `name` resolves to a variable of a graph match, whose payload a path steps
    /// into as `partiql-eval` does.
    fn is_graph_var(&self, _name: &BindingsName<'_>) -> bool {
        false
    }
    /// The variable `name` of the graph match whose expression is lowered, for a read of one of its
    /// properties. `None` for a name of anything else, or of a match further out.
    fn graph_element(&self, _name: &BindingsName<'_>) -> Option<GraphElementVar> {
        None
    }
}

/// A variable of a graph match, whose properties are read.
#[derive(Clone, Debug)]
pub struct GraphElementVar {
    pub(crate) name: String,
    /// Its position among the declared variables.
    pub(crate) index: usize,
    /// The register for its payload.
    pub(crate) reg: SlotId,
}

/// A `Gosub` to a subquery, whose operands only the emitter knows.
pub(crate) struct SubqueryCall {
    pub(crate) id: u32,
    /// Its position in the instructions.
    pub(crate) at: usize,
    /// The first register that holds no temporary of the expression at the call. The subquery's
    /// own temporaries start here or above, because the expression still reads those below.
    pub(crate) free_reg: SlotId,
}

#[derive(Default)]
pub struct ProgramBuilder {
    pub(crate) insts: Vec<Inst>,
    consts: Vec<ValueOwned>,
    /// The index of each constant that is shared rather than pushed again.
    shared_consts: FxHashMap<ValueOwned, u16>,
    keys: Vec<String>,
    /// The next free temporary.
    pub(crate) next_reg: u16,
    /// Registers used: the high-water mark of `next_reg`.
    reg_count: u16,
    slot_count: u16,
    /// The calls of subqueries in the expression being compiled, for the emitter to complete.
    pub(crate) calls: Vec<SubqueryCall>,
    /// Strict mode: an operator given values it can't take fails, rather than giving MISSING.
    pub(crate) strict: bool,
    /// The graph matches, group aggregates and graph functions the program runs.
    pub(crate) graph: GraphCode,
    /// The hash joins the program runs.
    pub(crate) joins: JoinCode,
    /// The JSON operator calls, by the `site` of `Inst::Json`.
    json_sites: Vec<crate::json::JsonOp>,
}

impl ProgramBuilder {
    pub fn new(slot_count: u16) -> Self {
        ProgramBuilder {
            insts: Vec::new(),
            consts: Vec::new(),
            shared_consts: FxHashMap::default(),
            keys: Vec::new(),
            next_reg: slot_count,
            reg_count: slot_count,
            slot_count,
            calls: Vec::new(),
            strict: false,
            graph: GraphCode::default(),
            joins: JoinCode::default(),
            json_sites: Vec::new(),
        }
    }

    /// Emit `expr`, evaluated into register `dst`. Its temporaries start at the first
    /// register the builder was not told about; they are free again afterwards.
    pub fn emit_expr(&mut self, expr: &Expr, dst: SlotId) -> Result<()> {
        let scratch = self.next_reg;
        ExprCompiler { builder: self }.compile_to_slot(expr, dst)?;
        self.reg_count = self.reg_count.max(self.next_reg);
        self.next_reg = scratch;
        Ok(())
    }

    /// Emit a filter that is an `AND` of comparisons, if `expr` is one, as one [`Inst::FilterCompare`]
    /// each, with `all` in register `all`. Returns their positions, to fill in the target.
    pub(crate) fn emit_filter(&mut self, expr: &Expr, all: SlotId) -> Result<Vec<usize>> {
        let Some(comparisons) = conjuncts(expr) else {
            return Ok(vec![]);
        };
        let scratch = self.next_reg;
        let strict = self.strict;
        let count = comparisons.len();
        let mut at = Vec::with_capacity(count);
        for (i, (op, left, right)) in comparisons.into_iter().enumerate() {
            let mut compiler = ExprCompiler { builder: self };
            let a = compiler.compile_expr(left)?;
            let b = compiler.compile_expr(right)?;
            at.push(self.insts.len());
            self.insts.push(Inst::FilterCompare {
                a,
                b,
                all,
                op,
                strict,
                first: i == 0,
                last: i + 1 == count,
                target: 0,
            });
            self.reg_count = self.reg_count.max(self.next_reg);
            self.next_reg = scratch;
        }
        Ok(at)
    }

    /// Push a constant and return its index (public for compiler use).
    pub fn push_const_pub(&mut self, value: ValueOwned) -> Result<u16> {
        self.push_const(value)
    }

    /// Push a key and return its index (public for compiler use).
    pub fn push_key_pub(&mut self, key: String) -> Result<u16> {
        self.intern_key(key)
    }

    pub fn build(self) -> Program {
        // Create arena for tuple field arrays
        let arena = Arena::default();

        // Pre-convert all constants to ValueRef
        let const_refs: Vec<ValueRef<'_>> = self
            .consts
            .iter()
            .map(|c| ValueRef::from_owned(c, &arena))
            .collect();

        // Safety: This transmute extends the lifetime from the temporary borrow to 'static.
        // This is safe because:
        // 1. Program owns both `consts` (Vec<ValueOwned>) and `arena`
        // 2. ValueRef references point into either:
        //    - The owned data in `consts` (for String/Bytes via .as_str()/.as_slice())
        //    - The arena (for tuple field arrays)
        // 3. Both live for the entire lifetime of Program
        // 4. They're dropped together when Program is dropped
        let const_refs: Vec<ValueRef<'static>> = unsafe { std::mem::transmute(const_refs) };

        Program {
            insts: self.insts,
            consts: self.consts,
            arena,
            const_refs,
            keys: self.keys,
            reg_count: self.reg_count.max(self.next_reg),
            slot_count: self.slot_count,
            graph: self.graph,
            joins: self.joins,
            json_sites: self.json_sites,
            strict: self.strict,
        }
    }

    /// Makes the skip at instruction `at` end at the next instruction pushed.
    fn skip_to_here(&mut self, at: usize) -> Result<()> {
        let distance = u32::try_from(self.insts.len() - at - 1)
            .map_err(|_| EngineError::TooLarge("instructions"))?;
        match &mut self.insts[at] {
            Inst::Coalesce { skip, .. }
            | Inst::Skip { skip }
            | Inst::SkipIfNotTrue { skip, .. } => {
                *skip = distance;
                Ok(())
            }
            _ => Err(EngineError::IllegalState("no skip to patch".to_string())),
        }
    }

    fn alloc_reg(&mut self) -> Result<u16> {
        let reg = self.next_reg;
        self.next_reg = reg
            .checked_add(1)
            .ok_or(EngineError::TooLarge("registers"))?;
        Ok(reg)
    }

    /// Push a constant, sharing one already pushed when equal. Only scalars whose equality
    /// is identity are shared: equal decimals can differ in scale, equal floats in sign.
    fn push_const(&mut self, value: ValueOwned) -> Result<u16> {
        let shared = matches!(
            value,
            ValueOwned::Missing
                | ValueOwned::Null
                | ValueOwned::Bool(_)
                | ValueOwned::I64(_)
                | ValueOwned::String(_)
        );
        if shared {
            if let Some(&idx) = self.shared_consts.get(&value) {
                return Ok(idx);
            }
        }
        let idx = count_u16(self.consts.len(), "constants")?;
        if shared {
            self.shared_consts.insert(value.clone(), idx);
        }
        self.consts.push(value);
        Ok(idx)
    }

    fn intern_key(&mut self, key: String) -> Result<u16> {
        if let Some((idx, _)) = self.keys.iter().enumerate().find(|(_, k)| *k == &key) {
            return count_u16(idx, "keys");
        }
        let idx = count_u16(self.keys.len(), "keys")?;
        self.keys.push(key);
        Ok(idx)
    }
}

/// Compiles an [`Expr`] into a [`ProgramBuilder`], taking temporaries from its next
/// unallocated register.
struct ExprCompiler<'b> {
    builder: &'b mut ProgramBuilder,
}

impl ExprCompiler<'_> {
    /// The register that holds `expr`, after appending the code that computes it.
    ///
    /// This recurses once per level of the query, so each arm is only a call: what an arm needs
    /// is then on the stack only while that arm runs.
    fn compile_expr(&mut self, expr: &Expr) -> Result<u16> {
        let strict = self.builder.strict;
        match expr {
            Expr::Literal(value) => self.compile_literal(value),
            // Slots are already in registers at indices [0..slot_count]
            Expr::SlotRef(slot) => Ok(*slot),
            Expr::Compare(..)
            | Expr::Add(..)
            | Expr::Sub(..)
            | Expr::Mul(..)
            | Expr::Div(..)
            | Expr::Mod(..)
            | Expr::Exp(..)
            | Expr::Logical { .. }
            | Expr::BitwiseAnd(..)
            | Expr::Concat(..)
            | Expr::In(..)
            | Expr::Overlaps(..)
            | Expr::InRows(..) => self.compile_binary(expr),
            Expr::Not(expr) => {
                self.compile_unary(expr, |dst, src| Inst::NotBool { dst, src, strict })
            }
            Expr::Neg(expr) => self.compile_unary(expr, |dst, src| Inst::NegNum { dst, src }),
            Expr::Pos(expr) => self.compile_unary(expr, |dst, src| Inst::PosNum { dst, src }),
            Expr::IsNull(expr) => self.compile_unary(expr, |dst, src| Inst::IsNull { dst, src }),
            Expr::IsMissing(expr) => {
                self.compile_unary(expr, |dst, src| Inst::IsMissing { dst, src })
            }
            Expr::IsType { expr, ty, not } => self.compile_unary(expr, |dst, src| Inst::IsType {
                dst,
                src,
                ty: *ty,
                not: *not,
            }),
            Expr::Cast(expr, to) => self.compile_unary(expr, |dst, src| Inst::CastValue {
                dst,
                src,
                to: Box::new(to.clone()),
                strict,
            }),
            Expr::CollToScalar(expr) => {
                let strict = self.builder.strict;
                self.compile_unary(expr, |dst, src| Inst::CollToScalar { dst, src, strict })
            }
            Expr::Like {
                value,
                pattern,
                escape,
            } => self.compile_like(value, pattern, escape),
            Expr::LikeDynamic {
                value,
                pattern,
                escape,
            } => self.compile_like_dynamic(value, pattern, escape),
            Expr::Path(base, steps) => self.compile_path(base, steps),
            Expr::UdfCall { name, args } => self.compile_udf(name, args),
            Expr::Tuple { attrs, values } => self.compile_tuple(attrs, values),
            Expr::List { elements } => self.compile_elements(elements, |dst, element_regs| {
                Inst::MakeList { dst, element_regs }
            }),
            Expr::Bag { elements } => self.compile_elements(elements, |dst, element_regs| {
                Inst::MakeBag { dst, element_regs }
            }),
            Expr::Subquery { id, dst } => Ok(self.compile_subquery(*id, *dst)),
            Expr::NullIf(a, b) => self.compile_null_if(a, b),
            Expr::Coalesce(exprs) => self.compile_coalesce(exprs),
            Expr::Case {
                operand,
                pairs,
                default,
            } => self.compile_case(operand.as_deref(), pairs, default),
            Expr::RowField {
                slot,
                row_present,
                key,
            } => self.compile_row_field(*slot, *row_present, key),
            Expr::Between(value, lo, hi) => self.compile_between(value, lo, hi),
            Expr::Json(call) => self.compile_json(call),
            Expr::GraphCall(code) => self.compile_graph_call(code),
            Expr::GraphProperty { depth, var, name } => {
                self.compile_graph_property(*depth, var, name)
            }
        }
    }

    fn compile_pair(&mut self, left: &Expr, right: &Expr) -> Result<(u16, u16)> {
        Ok((self.compile_expr(left)?, self.compile_expr(right)?))
    }

    fn compile_exprs(&mut self, exprs: &[Expr]) -> Result<Vec<u16>> {
        exprs.iter().map(|e| self.compile_expr(e)).collect()
    }

    /// Append the instruction that `inst` builds from its destination register.
    fn emit(&mut self, inst: impl FnOnce(u16) -> Inst) -> Result<u16> {
        let dst = self.builder.alloc_reg()?;
        self.builder.insts.push(inst(dst));
        Ok(dst)
    }

    fn compile_unary(
        &mut self,
        operand: &Expr,
        inst: impl FnOnce(u16, u16) -> Inst,
    ) -> Result<u16> {
        let src = self.compile_expr(operand)?;
        self.emit(|dst| inst(dst, src))
    }

    /// Compile an operator of two operands. A chain such as `a + b + c` nests to the left, so
    /// its left operands are compiled in a loop: a long chain takes no more stack than a short
    /// one.
    fn compile_binary(&mut self, expr: &Expr) -> Result<u16> {
        let (mut first, mut chain) = (expr, vec![]);
        while let Some((left, right)) = operands(first) {
            chain.push((first, right));
            first = left;
        }
        let mut left = self.compile_expr(first)?;
        while let Some((op, right)) = chain.pop() {
            left = match op {
                Expr::Logical { dominant, skip, .. } => {
                    self.compile_logical(left, right, *dominant, *skip)?
                }
                _ => {
                    let right = self.compile_expr(right)?;
                    self.emit_binary(op, left, right)?
                }
            };
        }
        Ok(left)
    }

    /// Compiles an [`Expr::Logical`] whose left operand is in register `a`. A `right` that is
    /// skipped raises no error, as in partiql-eval: `FALSE AND CAST('a' AS INT) = 1` is FALSE.
    fn compile_logical(
        &mut self,
        a: u16,
        right: &Expr,
        dominant: bool,
        may_skip: bool,
    ) -> Result<u16> {
        let strict = self.builder.strict;
        let dst = self.builder.alloc_reg()?;
        let check = self.builder.insts.len();
        if may_skip {
            self.builder.insts.push(Inst::ShortCircuit {
                dst,
                src: a,
                on: dominant,
                skip: 0,
            });
        }
        let b = self.compile_expr(right)?;
        self.builder.insts.push(match dominant {
            false => Inst::AndBool { dst, a, b, strict },
            true => Inst::OrBool { dst, a, b, strict },
        });
        let after = self.builder.insts.len() - check - 1;
        if let Some(Inst::ShortCircuit { skip, .. }) = self.builder.insts.get_mut(check) {
            *skip = u32::try_from(after).map_err(|_| EngineError::TooLarge("instructions"))?;
        }
        Ok(dst)
    }

    /// Append the instruction of `op`, an expression with [`operands`], which are in `a` and `b`.
    fn emit_binary(&mut self, op: &Expr, a: u16, b: u16) -> Result<u16> {
        let strict = self.builder.strict;
        match op {
            Expr::Add(..) => self.emit_math(|dst, a_cast, b_cast| Inst::AddDynamic {
                dst,
                a,
                b,
                a_cast,
                b_cast,
            }),
            Expr::Sub(..) => self.emit_math(|dst, a_cast, b_cast| Inst::SubDynamic {
                dst,
                a,
                b,
                a_cast,
                b_cast,
            }),
            Expr::Mul(..) => self.emit_math(|dst, a_cast, b_cast| Inst::MulDynamic {
                dst,
                a,
                b,
                a_cast,
                b_cast,
            }),
            Expr::Div(..) => self.emit_math(|dst, a_cast, b_cast| Inst::DivDynamic {
                dst,
                a,
                b,
                a_cast,
                b_cast,
            }),
            Expr::Mod(..) => self.emit_math(|dst, a_cast, b_cast| Inst::ModDynamic {
                dst,
                a,
                b,
                a_cast,
                b_cast,
            }),
            Expr::Exp(..) => self.emit_math(|dst, a_cast, b_cast| Inst::ExpDynamic {
                dst,
                a,
                b,
                a_cast,
                b_cast,
            }),
            Expr::Compare(op, ..) => self.emit(|dst| Inst::CompareDynamic {
                dst,
                a,
                b,
                op: *op,
                strict,
            }),
            Expr::BitwiseAnd(..) => self.emit(|dst| Inst::BitwiseAnd { dst, a, b, strict }),
            Expr::Concat(..) => self.emit(|dst| Inst::ConcatDynamic { dst, a, b, strict }),
            Expr::In(_, list) => {
                let index = literal_index(list);
                self.emit(|dst| Inst::InDynamic {
                    dst,
                    value: a,
                    collection: b,
                    strict,
                    index,
                })
            }
            Expr::InRows(..) => self.emit(|dst| Inst::InRows {
                dst,
                row: a,
                rows: b,
            }),
            Expr::Overlaps(..) => self.emit(|dst| Inst::Overlaps {
                dst,
                lhs: a,
                rhs: b,
                strict,
            }),
            other => Err(EngineError::IllegalState(format!(
                "not a binary operator: {other:?}"
            ))),
        }
    }

    /// As [`Self::emit`], for arithmetic: `inst` also takes a register for the cast of each
    /// operand.
    fn emit_math(&mut self, inst: impl FnOnce(u16, u16, u16) -> Inst) -> Result<u16> {
        let dst = self.builder.alloc_reg()?;
        let a_cast = self.builder.alloc_reg()?;
        let b_cast = self.builder.alloc_reg()?;
        self.builder.insts.push(inst(dst, a_cast, b_cast));
        Ok(dst)
    }

    fn compile_elements(
        &mut self,
        elements: &[Expr],
        inst: impl FnOnce(u16, Vec<u16>) -> Inst,
    ) -> Result<u16> {
        let regs = self.compile_exprs(elements)?;
        self.emit(|dst| inst(dst, regs))
    }

    fn compile_tuple(&mut self, attrs: &[Expr], values: &[Expr]) -> Result<u16> {
        let attr_regs = self.compile_exprs(attrs)?;
        let value_regs = self.compile_exprs(values)?;
        self.emit(|dst| Inst::MakeTuple {
            dst,
            attr_regs,
            value_regs,
        })
    }

    fn compile_null_if(&mut self, a: &Expr, b: &Expr) -> Result<u16> {
        let (value, other) = self.compile_pair(a, b)?;
        let strict = self.builder.strict;
        let eq = self.emit(|dst| Inst::CompareDynamic {
            dst,
            a: value,
            b: other,
            op: Comparison::Eq,
            strict,
        })?;
        self.emit(|dst| Inst::NullIf { dst, value, eq })
    }

    fn compile_like_dynamic(&mut self, value: &Expr, pattern: &Expr, escape: &Expr) -> Result<u16> {
        let value = self.compile_expr(value)?;
        let (pattern, escape) = self.compile_pair(pattern, escape)?;
        self.emit(|dst| Inst::LikeDynamicMatch {
            dst,
            value,
            pattern,
            escape,
        })
    }

    fn compile_literal(&mut self, value: &ValueOwned) -> Result<u16> {
        let dst = self.builder.alloc_reg()?;
        let const_idx = self.builder.push_const(value.clone())?;
        self.builder.insts.push(Inst::LoadConst { dst, const_idx });
        Ok(dst)
    }

    fn compile_like(&mut self, value: &Expr, pattern: &str, escape: &str) -> Result<u16> {
        let value = self.compile_expr(value)?;
        let dst = self.builder.alloc_reg()?;
        let regex_str = like_to_re_pattern(pattern, escape);
        let pattern_idx = self.builder.intern_key(regex_str)?;
        self.builder.insts.push(Inst::LikeMatch {
            dst,
            value,
            pattern_idx,
        });
        Ok(dst)
    }

    fn compile_path(&mut self, base: &Expr, steps: &[PathStep]) -> Result<u16> {
        let base = self.compile_expr(base)?;
        steps.iter().try_fold(base, |base, step| match step {
            PathStep::Index(index) => {
                let index = self.compile_expr(index)?;
                let strict = self.builder.strict;
                self.emit(|dst| Inst::GetIndex {
                    dst,
                    base,
                    index,
                    strict,
                })
            }
            PathStep::ComputedKey(key) => {
                let key = self.compile_expr(key)?;
                let strict = self.builder.strict;
                self.emit(|dst| Inst::GetKey {
                    dst,
                    base,
                    key,
                    strict,
                })
            }
            PathStep::Key(name) => self.compile_key_step(base, name),
        })
    }

    /// Append a call of subquery `id`, which the emitter completes.
    fn compile_subquery(&mut self, id: u32, dst: SlotId) -> u16 {
        self.builder.calls.push(SubqueryCall {
            id,
            at: self.builder.insts.len(),
            free_reg: self.builder.next_reg,
        });
        self.builder.insts.push(Inst::Gosub {
            ret_reg: 0,
            target: 0,
        });
        dst
    }

    fn compile_key_step(&mut self, base: u16, name: &BindingsName<'_>) -> Result<u16> {
        let step = self.key_step(name)?;
        self.emit(|dst| step(dst, base))
    }

    /// The instruction of the path step `.name`, from its register and its base's.
    fn key_step(&mut self, name: &BindingsName<'_>) -> Result<impl Fn(u16, u16) -> Inst> {
        let (key, exact) = match name {
            BindingsName::CaseSensitive(s) => (s.to_string(), true),
            other => (bindings_name_to_string(other), false),
        };
        let key_idx = self.builder.intern_key(key)?;
        let strict = self.builder.strict;
        Ok(move |dst, base| Inst::PropertyStep {
            dst,
            base,
            key_idx,
            exact,
            strict,
        })
    }

    fn compile_udf(&mut self, name: &str, args: &[Expr]) -> Result<u16> {
        let args = self.compile_exprs(args)?;
        let dst = self.builder.alloc_reg()?;
        let func_idx = self.builder.intern_key(name.to_string())?;
        self.builder.insts.push(Inst::CallUdf {
            dst,
            func_idx,
            args,
        });
        Ok(dst)
    }

    /// `value >= lo AND value <= hi`, with `value` computed once
    fn compile_between(&mut self, value: &Expr, lo: &Expr, hi: &Expr) -> Result<u16> {
        let value = self.compile_expr(value)?;
        let (lo, hi) = self.compile_pair(lo, hi)?;
        let reg = |r| Box::new(Expr::SlotRef(r));
        // Both comparisons run, whatever the first gives: in strict mode a bound of another type
        // is an error
        let a = self.compile_expr(&Expr::Compare(Comparison::GtEq, reg(value), reg(lo)))?;
        let b = self.compile_expr(&Expr::Compare(Comparison::LtEq, reg(value), reg(hi)))?;
        let strict = self.builder.strict;
        self.emit(|dst| Inst::AndBool { dst, a, b, strict })
    }

    /// ```text
    ///         dst = NULL
    ///         <a1>; if a1 is present: dst = a1, skip to end
    ///         <a2>; if a2 is present: dst = a2, skip to end
    ///   end:
    /// ```
    /// An argument's code runs only if those before it are absent. The skips are
    /// relative, so they hold wherever the expression's code is laid out.
    fn compile_coalesce(&mut self, exprs: &[Expr]) -> Result<u16> {
        let dst = self.builder.alloc_reg()?;
        let const_idx = self.builder.push_const(ValueOwned::Null)?;
        self.builder.insts.push(Inst::LoadConst { dst, const_idx });
        let mut checks = Vec::with_capacity(exprs.len());
        for expr in exprs {
            let src = self.compile_expr(expr)?;
            checks.push(self.builder.insts.len());
            self.builder
                .insts
                .push(Inst::Coalesce { dst, src, skip: 0 });
        }
        for at in checks {
            self.builder.skip_to_here(at)?;
        }
        Ok(dst)
    }

    /// ```text
    ///         <operand>
    ///         <w1>; unless w1 is true (or equals the operand): skip to 2
    ///         <t1>; dst = t1; skip to end
    ///    2:   ..
    ///         <default>; dst = default
    ///   end:
    /// ```
    fn compile_case(
        &mut self,
        operand: Option<&Expr>,
        pairs: &[(Expr, Expr)],
        default: &Expr,
    ) -> Result<u16> {
        let dst = self.builder.alloc_reg()?;
        let operand = match operand {
            Some(operand) => Some(self.compile_expr(operand)?),
            None => None,
        };
        let mut ends = Vec::with_capacity(pairs.len());
        for (when, then) in pairs {
            let when = self.compile_expr(when)?;
            let src = match operand {
                Some(operand) => self.compile_expr(&Expr::Compare(
                    Comparison::Eq,
                    Expr::SlotRef(operand).into(),
                    Expr::SlotRef(when).into(),
                ))?,
                None => when,
            };
            let test = self.builder.insts.len();
            self.builder
                .insts
                .push(Inst::SkipIfNotTrue { src, skip: 0 });
            let src = self.compile_expr(then)?;
            self.builder.insts.push(Inst::Copy { dst, src });
            ends.push(self.builder.insts.len());
            self.builder.insts.push(Inst::Skip { skip: 0 });
            self.builder.skip_to_here(test)?;
        }
        let src = self.compile_expr(default)?;
        self.builder.insts.push(Inst::Copy { dst, src });
        for end in ends {
            self.builder.skip_to_here(end)?;
        }
        Ok(dst)
    }

    fn compile_row_field(&mut self, slot: SlotId, row_present: SlotId, key: &str) -> Result<u16> {
        let key_idx = self.builder.intern_key(key.to_string())?;
        self.builder.insts.push(Inst::RowField {
            slot,
            row_present,
            key_idx,
        });
        Ok(slot)
    }

    fn compile_graph_call(&mut self, code: &GraphCallCode) -> Result<u16> {
        let call = count_u16(self.builder.graph.calls.len(), "graph functions")?;
        self.builder.graph.calls.push(code.clone());
        self.emit(|dst| Inst::GraphCall { call, dst })
    }

    fn compile_graph_property(
        &mut self,
        depth: u16,
        var: &GraphElementVar,
        name: &BindingsName<'static>,
    ) -> Result<u16> {
        let step = self.key_step(name)?(0, 0);
        let call = count_u16(self.builder.graph.calls.len(), "graph functions")?;
        self.builder.graph.calls.push(GraphCallCode {
            depth,
            func: GraphFunc::Property {
                name: name.clone(),
                reg: var.reg,
                step,
            },
            args: vec![(var.name.clone(), var.index)],
        });
        self.emit(|dst| Inst::GraphCall { call, dst })
    }

    /// A JSON operator call. Its `PASSING` arguments are copied into contiguous registers.
    fn compile_json(&mut self, call: &crate::json::JsonCall) -> Result<u16> {
        let input = self.compile_expr(&call.input)?;
        let srcs = call
            .passing
            .iter()
            .map(|p| self.compile_expr(p))
            .collect::<Result<Vec<_>>>()?;
        let n = count_u16(srcs.len(), "PASSING arguments")?;
        let passing = self.builder.next_reg;
        for src in srcs {
            let dst = self.builder.alloc_reg()?;
            self.builder.insts.push(Inst::Copy { dst, src });
        }
        let site = count_u16(self.builder.json_sites.len(), "JSON operator calls")?;
        self.builder.json_sites.push(call.op.clone());
        let dst = self.builder.alloc_reg()?;
        self.builder.insts.push(Inst::Json {
            site,
            input,
            passing,
            n,
            dst,
        });
        Ok(dst)
    }

    fn compile_to_slot(&mut self, expr: &Expr, slot: SlotId) -> Result<()> {
        let reg = self.compile_expr(expr)?;
        self.builder.insts.push(Inst::Copy {
            dst: slot,
            src: reg,
        });
        Ok(())
    }
}

/// The comparisons of `expr`, in order, if it is one or an `AND` of them. A long chain of `AND` takes no more stack
/// than a short one, as in [`ExprCompiler::compile_binary`].
fn conjuncts(expr: &Expr) -> Option<Vec<(Comparison, &Expr, &Expr)>> {
    let (mut comparisons, mut rest) = (vec![], vec![expr]);
    while let Some(expr) = rest.pop() {
        match expr {
            Expr::Compare(op, a, b) => comparisons.push((*op, &**a, &**b)),
            Expr::Logical {
                dominant: false,
                left,
                right,
                skip: true,
            } => rest.extend([&**right, &**left]),
            _ => return None,
        }
    }
    Some(comparisons)
}

/// Subqueries already lowered, by the address of their node in the expression being lowered.
pub(crate) type LoweredSubqueries = FxHashMap<*const (), Expr>;

/// The catalog object `expr` names, if it is a name of one: a `DBRef`, or a global name (as a
/// planner without the catalog's schema writes one).
pub(crate) fn global_ref(expr: &ValueExpr) -> Option<DBRef> {
    match expr {
        ValueExpr::DBRef(db_ref) => Some(db_ref.clone()),
        ValueExpr::VarRef(name, VarRefType::Global) => Some(DBRef {
            catalog: "default".to_string(),
            path: vec![name.clone()],
        }),
        _ => None,
    }
}

/// The catalog objects an expression names, as it names them, already lowered to what reads
/// their values.
pub(crate) type LoweredGlobals = FxHashMap<DBRef, Expr>;

pub struct LogicalExprCompiler<'a, R: SlotResolver> {
    resolver: &'a R,
    subqueries: Option<&'a LoweredSubqueries>,
    globals: Option<&'a LoweredGlobals>,
    graph: Option<GraphCallScope>,
}

/// The innermost graph match around an expression, whose variables graph functions read.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GraphCallScope {
    /// How many graph matches it is inside.
    pub(crate) depth: u16,
    /// How many of its variables are element variables, and how many with its path variables.
    pub(crate) elements: usize,
    pub(crate) total: usize,
}

impl<'a, R: SlotResolver> LogicalExprCompiler<'a, R> {
    pub fn new(resolver: &'a R) -> Self {
        LogicalExprCompiler {
            resolver,
            subqueries: None,
            globals: None,
            graph: None,
        }
    }

    /// Lower graph functions to read the variables of the graph match `graph`.
    pub(crate) fn with_graph(mut self, graph: Option<GraphCallScope>) -> Self {
        self.graph = graph;
        self
    }

    /// `base.name` as a [`Expr::GraphProperty`], if `base` is a variable of the graph match whose
    /// expression this is.
    fn graph_property(&self, base: &ValueExpr, name: &BindingsName<'_>) -> Option<Expr> {
        let ValueExpr::VarRef(var, VarRefType::GraphElement | VarRefType::Local) = base else {
            return None;
        };
        Some(Expr::GraphProperty {
            depth: self.graph?.depth,
            var: self.resolver.graph_element(var)?,
            name: owned_name(name),
        })
    }

    /// Whether `expr` reads a graph element variable.
    fn is_graph_element(&self, expr: &ValueExpr) -> bool {
        match expr {
            ValueExpr::VarRef(_, VarRefType::GraphElement) => true,
            ValueExpr::VarRef(name, VarRefType::Local) => self.resolver.is_graph_var(name),
            _ => false,
        }
    }

    /// `CASE`, with an implicit `ELSE NULL` (SQL:2023 §6.12, Syntax Rule 4).
    fn lower_case(
        &self,
        operand: Option<&ValueExpr>,
        cases: &[(Box<ValueExpr>, Box<ValueExpr>)],
        default: Option<&ValueExpr>,
    ) -> Result<Expr> {
        Ok(Expr::Case {
            operand: match operand {
                Some(operand) => Some(self.lower_expr(operand)?.into()),
                None => None,
            },
            pairs: cases
                .iter()
                .map(|(when, then)| Ok((self.lower_expr(when)?, self.lower_expr(then)?)))
                .collect::<Result<_>>()?,
            default: match default {
                Some(default) => self.lower_expr(default)?.into(),
                None => Expr::Literal(ValueOwned::Null).into(),
            },
        })
    }

    /// A graph function or predicate of the current match.
    fn lower_graph_call(&self, call: &partiql_logical::GraphElementCallExpr) -> Result<Expr> {
        use partiql_graph::element::ElementFn;
        use partiql_logical::GraphElementFn as F;
        let Some(scope) = self.graph else {
            return Err(EngineError::InvalidPlan(
                "a graph function outside a graph match".to_string(),
            ));
        };
        partiql_graph::lower::check_element_args(call, Some((scope.elements, scope.total)))
            .map_err(crate::lower_ir::lower_error)?;
        let func = match &call.func {
            F::PathLength => GraphFunc::PathLength,
            F::ElementId => GraphFunc::Element(ElementFn::ElementId, None),
            F::Same => GraphFunc::Element(ElementFn::Same, None),
            F::AllDifferent => GraphFunc::Element(ElementFn::AllDifferent, None),
            F::PropertyExists(name) => {
                GraphFunc::Element(ElementFn::PropertyExists, Some(name.clone()))
            }
            F::IsLabeled(label) => GraphFunc::Element(
                ElementFn::IsLabeled(
                    partiql_graph::lower::label_filter(label)
                        .map_err(crate::lower_ir::lower_error)?,
                ),
                None,
            ),
            F::IsDirected => GraphFunc::Element(ElementFn::IsDirected, None),
            F::IsSourceOf => GraphFunc::Element(ElementFn::IsSourceOf, None),
            F::IsDestinationOf => GraphFunc::Element(ElementFn::IsDestinationOf, None),
            other => return Err(EngineError::UnsupportedExpr(format!("{other:?}"))),
        };
        Ok(Expr::GraphCall(Box::new(GraphCallCode {
            depth: scope.depth,
            func,
            args: call
                .args
                .iter()
                .map(|a| (a.name.clone(), a.index))
                .collect(),
        })))
    }

    /// Lower each subquery of the expression to its entry in `subqueries`.
    pub(crate) fn with_subqueries(mut self, subqueries: &'a LoweredSubqueries) -> Self {
        self.subqueries = Some(subqueries);
        self
    }

    /// Lower each catalog object the expression names (that no binding answers) to its entry
    /// in `globals`.
    pub(crate) fn with_globals(mut self, globals: &'a LoweredGlobals) -> Self {
        self.globals = Some(globals);
        self
    }

    /// What reads the catalog object `db_ref` names, if the expression names one.
    fn global(&self, db_ref: &DBRef) -> Option<Expr> {
        self.globals?.get(db_ref).cloned()
    }

    /// Apply path `components` to `base`: a key step reads an attribute, an index step an
    /// element of a list.
    fn path_tail(&self, base: Expr, components: &[PathComponent]) -> Result<Expr> {
        let steps = components
            .iter()
            .map(|component| match component {
                PathComponent::Key(name) => Ok(PathStep::Key(name.clone())),
                _ => self.index_step(component),
            })
            .collect::<Result<_>>()?;
        Ok(path(base, steps))
    }

    fn index_step(&self, component: &PathComponent) -> Result<PathStep> {
        match component {
            &PathComponent::Index(i) => Ok(PathStep::Index(Expr::Literal(ValueOwned::I64(i)))),
            PathComponent::IndexExpr(index) => self.lower_expr(index).map(PathStep::Index),
            PathComponent::KeyExpr(key) => self.lower_expr(key).map(PathStep::ComputedKey),
            _ => Err(EngineError::UnsupportedExpr(format!(
                "unsupported path component: {component:?}"
            ))),
        }
    }

    /// The field `name` that a scan loaded into `slot`.
    fn row_field(&self, slot: SlotId, name: &BindingsName<'_>) -> Expr {
        match self.resolver.row_present(slot) {
            Some(row_present) => Expr::RowField {
                slot,
                row_present,
                key: match name {
                    BindingsName::CaseSensitive(name) => format!("\"{name}\""),
                    name => bindings_name_to_string(name),
                },
            },
            None => Expr::SlotRef(slot),
        }
    }

    /// Lower `expr`, resolving its names to registers.
    ///
    /// This recurses once per level of the query, so each arm is only a call: what an arm needs
    /// is then on the stack only while that arm runs.
    pub fn lower_expr(&self, expr: &ValueExpr) -> Result<Expr> {
        match expr {
            ValueExpr::Lit(lit) => lit_to_value(lit).map(Expr::Literal),
            ValueExpr::VarRef(name, scope) => self.lower_var(expr, name, scope),
            ValueExpr::DBRef(db_ref) => self.lower_db_ref(db_ref),
            ValueExpr::DynamicLookup(lookups) => self.lower_lookup(lookups),
            ValueExpr::Path(base, components) => self.lower_path(base, components),
            ValueExpr::BinaryExpr(..) => self.lower_binary(expr),
            ValueExpr::UnExpr(op, operand) => self.lower_unary(op, operand),
            ValueExpr::Call(CallExpr {
                name: CallName::CollToScalar,
                arguments,
            }) => match arguments.as_slice() {
                [arg] => self.lower_boxed(arg).map(Expr::CollToScalar),
                _ => Err(unsupported(expr)),
            },
            ValueExpr::Call(CallExpr {
                name: CallName::InRows,
                arguments,
            }) => match arguments.as_slice() {
                [row, rows] => self
                    .lower_pair(row, rows)
                    .map(|(row, rows)| Expr::InRows(row, rows)),
                _ => Err(unsupported(expr)),
            },
            ValueExpr::Call(call) => self.lower_exprs(&call.arguments).map(|args| Expr::UdfCall {
                name: call_name(call),
                args,
            }),
            ValueExpr::ListExpr(list) => self
                .lower_exprs(&list.elements)
                .map(|elements| Expr::List { elements }),
            ValueExpr::BagExpr(bag) => self
                .lower_exprs(&bag.elements)
                .map(|elements| Expr::Bag { elements }),
            ValueExpr::TupleExpr(tuple) => self.lower_tuple(tuple),
            ValueExpr::BetweenExpr(between) => self.lower_between(between),
            ValueExpr::OverlapsExpr(o) => self
                .lower_pair(&o.lhs, &o.rhs)
                .map(|(lhs, rhs)| Expr::Overlaps(lhs, rhs)),
            ValueExpr::PatternMatchExpr(pm) => self.lower_pattern(pm),
            ValueExpr::SubQueryExpr(sub_query_expr) => self
                .lowered(std::ptr::from_ref(sub_query_expr).cast())
                .ok_or_else(|| unsupported(expr)),
            ValueExpr::SimpleCase(case) => {
                self.lower_case(Some(&case.expr), &case.cases, case.default.as_deref())
            }
            ValueExpr::SearchedCase(case) => {
                self.lower_case(None, &case.cases, case.default.as_deref())
            }
            ValueExpr::IsTypeExpr(is_type_expr) => self.lower_is_type(is_type_expr),
            ValueExpr::CastExpr(cast) => self.lower_cast(cast),
            ValueExpr::NullIfExpr(nullif) => self
                .lower_pair(&nullif.lhs, &nullif.rhs)
                .map(|(lhs, rhs)| Expr::NullIf(lhs, rhs)),
            ValueExpr::CoalesceExpr(coalesce) if !coalesce.elements.is_empty() => {
                self.lower_exprs(&coalesce.elements).map(Expr::Coalesce)
            }
            // Lowered before the expression, as subqueries are
            ValueExpr::GraphMatch(graph) => self
                .lowered(std::ptr::from_ref(&**graph).cast())
                .ok_or_else(|| EngineError::UnsupportedExpr("a graph match".to_string())),
            ValueExpr::GraphGroup(group) => self
                .lowered(std::ptr::from_ref(&**group).cast())
                .ok_or_else(|| {
                    EngineError::UnsupportedExpr("an aggregate over a group variable".to_string())
                }),
            ValueExpr::GraphElementCall(call) => self.lower_graph_call(call),
            ValueExpr::Json(json) => self.lower_json(json),
            _ => Err(unsupported(expr)),
        }
    }

    fn lower_exprs(&self, exprs: &[ValueExpr]) -> Result<Vec<Expr>> {
        exprs.iter().map(|e| self.lower_expr(e)).collect()
    }

    fn lower_boxed(&self, expr: &ValueExpr) -> Result<Box<Expr>> {
        self.lower_expr(expr).map(Box::new)
    }

    fn lower_pair(&self, lhs: &ValueExpr, rhs: &ValueExpr) -> Result<(Box<Expr>, Box<Expr>)> {
        Ok((self.lower_boxed(lhs)?, self.lower_boxed(rhs)?))
    }

    /// The subquery, graph match or aggregate over a group variable at `node`, which the caller
    /// lowered before the expression that holds it.
    fn lowered(&self, node: *const ()) -> Option<Expr> {
        self.subqueries?.get(&node).cloned()
    }

    fn lower_var(
        &self,
        expr: &ValueExpr,
        name: &BindingsName<'_>,
        scope: &VarRefType,
    ) -> Result<Expr> {
        self.resolver
            .resolve_var(name, scope.clone())
            .map(Expr::SlotRef)
            // A global name no binding answers: a catalog object (as a planner without
            // the catalog's schema writes one)
            .or_else(|| self.global(&global_ref(expr)?))
            .ok_or_else(|| {
                let name = match name {
                    BindingsName::CaseSensitive(name) => quoted_name(name),
                    BindingsName::CaseInsensitive(name) => name.to_string(),
                    other => format!("{other:?}"),
                };
                EngineError::UnsupportedExpr(format!("unresolved variable {name}"))
            })
    }

    fn lower_db_ref(&self, db_ref: &DBRef) -> Result<Expr> {
        // A catalog object: what reads it, else the first component of its path as a
        // global variable a resolver answers
        if let Some(global) = self.global(db_ref) {
            return Ok(global);
        }
        if let Some(name) = db_ref.path.first() {
            self.resolver
                .resolve_var(name, VarRefType::Global)
                .map(Expr::SlotRef)
                .ok_or_else(|| {
                    EngineError::UnsupportedExpr(format!(
                        "unresolved DB object {}.{}",
                        db_ref.catalog,
                        bindings_name_to_string(name)
                    ))
                })
        } else {
            Err(EngineError::UnsupportedExpr(
                "DBRef with empty path".to_string(),
            ))
        }
    }

    fn lower_lookup(&self, lookups: &[ValueExpr]) -> Result<Expr> {
        for lookup in lookups.iter() {
            if let Ok(expr) = self.lower_expr(lookup) {
                return Ok(expr);
            }
        }
        Err(EngineError::UnsupportedExpr("dynamic lookup".to_string()))
    }

    fn lower_path(&self, base: &ValueExpr, components: &[PathComponent]) -> Result<Expr> {
        if let [PathComponent::Key(name), rest @ ..] = components {
            if let Some(property) = self.graph_property(base, name) {
                return self.path_tail(property, rest);
            }
        }
        if self.is_graph_element(base) {
            // No scan loads a property of a graph element into a register
            return self.path_tail(self.lower_expr(base)?, components);
        }

        // `alias.field` the scan of `alias` projected into its own slot
        if let (ValueExpr::VarRef(alias, _), Some(PathComponent::Key(field))) =
            (base, components.first())
        {
            if let Some(slot) = self.resolver.resolve_qualified(alias, field) {
                return self.path_tail(self.row_field(slot, field), &components[1..]);
            }
        }

        // First, try to resolve the first component as a pushed-down field of the
        // base binding; any remaining components navigate within that field. Skip
        // this when the base is some other binding: after `GROUP BY d.k AS k`, `k.k`
        // reads field `k` of the key `k`, not the key itself.
        // TODO(#695): field slots are keyed by field name only; key them by
        // (binding, field) and drop this name-only lookup.
        if let (ValueExpr::VarRef(base_name, scope), Some(PathComponent::Key(name))) =
            (base, components.first())
        {
            let base_is_other_binding = !self.resolver.is_alias(base_name)
                && self
                    .resolver
                    .resolve_var(base_name, scope.clone())
                    .is_some();
            if let Some(slot) = (!base_is_other_binding)
                .then(|| self.resolver.resolve_field(name))
                .flatten()
            {
                return self.path_tail(self.row_field(slot, name), &components[1..]);
            }
        }

        // Check if base is an alias with a resolvable slot
        if let Some((is_alias, base_slot)) = resolve_alias_info(self.resolver, base) {
            if is_alias {
                if let Some(base_slot) = base_slot {
                    // We have a resolved base slot - read the steps from it
                    return self.path_tail(Expr::SlotRef(base_slot), components);
                }
                // is_alias=true but base_slot=None means VarRef(Local) that can't be resolved yet
                // This can happen for table names in FROM clause - fall through to generic handling
            }
        }

        // Generic path handling - lower the base expression and read the steps from it
        self.path_tail(self.lower_expr(base)?, components)
    }

    fn lower_binary(&self, expr: &ValueExpr) -> Result<Expr> {
        let (first, chain) = expr.operator_chain();
        let mut left = self.lower_expr(first)?;
        for (op, right) in chain.into_iter().rev() {
            let skip = right.is_boolean_or_unknown();
            left = binary_expr(op, left, self.lower_expr(right)?, skip)?;
        }
        Ok(left)
    }

    fn lower_json(&self, json: &JsonExpr) -> Result<Expr> {
        json::validate(json)?;
        let operands = json::operands(json)
            .into_iter()
            .map(|e| self.lower_expr(e))
            .collect::<Result<_>>()?;
        json::lower_call(json, operands)
    }

    fn lower_unary(&self, op: &partiql_logical::UnaryOp, operand: &ValueExpr) -> Result<Expr> {
        let expr = self.lower_expr(operand)?;
        match op {
            partiql_logical::UnaryOp::Not => Ok(Expr::Not(expr.into())),
            partiql_logical::UnaryOp::Neg => Ok(Expr::Neg(expr.into())),
            partiql_logical::UnaryOp::Pos => Ok(Expr::Pos(expr.into())),
            other => Err(EngineError::UnsupportedExpr(format!("{other:?}"))),
        }
    }

    fn lower_tuple(&self, tuple: &partiql_logical::TupleExpr) -> Result<Expr> {
        let attrs = self.lower_exprs(&tuple.attrs)?;
        let values = self.lower_exprs(&tuple.values)?;
        Ok(Expr::Tuple { attrs, values })
    }

    /// `v BETWEEN lo AND hi` is `v >= lo AND v <= hi`
    fn lower_between(&self, between: &partiql_logical::BetweenExpr) -> Result<Expr> {
        let value = self.lower_boxed(&between.value)?;
        let (from, to) = self.lower_pair(&between.from, &between.to)?;
        Ok(Expr::Between(value, from, to))
    }

    fn lower_pattern(&self, pm: &partiql_logical::PatternMatchExpr) -> Result<Expr> {
        let value = self.lower_expr(&pm.value)?;
        match &pm.pattern {
            partiql_logical::Pattern::Like(like) => Ok(Expr::Like {
                value: value.into(),
                pattern: like.pattern.clone(),
                escape: like.escape.clone(),
            }),
            partiql_logical::Pattern::LikeNonStringNonLiteral(like) => {
                let pattern = self.lower_expr(&like.pattern)?;
                let escape = self.lower_expr(&like.escape)?;
                Ok(Expr::LikeDynamic {
                    value: value.into(),
                    pattern: pattern.into(),
                    escape: escape.into(),
                })
            }
            other => Err(EngineError::UnsupportedExpr(format!("{other:?}"))),
        }
    }

    fn lower_is_type(&self, is_type_expr: &partiql_logical::IsTypeExpr) -> Result<Expr> {
        use partiql_logical::Type;
        let inner = self.lower_expr(&is_type_expr.expr)?;
        // NULL and MISSING give NULL or MISSING, not a truth value; the instruction
        // reads `IS NOT` itself.
        let tested = match &is_type_expr.is_type {
            Type::DateType => Some(TestedType::Date),
            Type::TimeType => Some(TestedType::Time),
            Type::TimestampType => Some(TestedType::Timestamp),
            Type::StringType => Some(TestedType::String),
            Type::StructType => Some(TestedType::Struct),
            Type::ListType => Some(TestedType::List),
            _ => None,
        };
        if let Some(ty) = tested {
            return Ok(Expr::IsType {
                expr: inner.into(),
                ty,
                not: is_type_expr.not,
            });
        }
        let check = match &is_type_expr.is_type {
            Type::NullType => Expr::IsNull(inner.into()),
            Type::MissingType => Expr::IsMissing(inner.into()),
            other => {
                return Err(EngineError::UnsupportedExpr(format!(
                    "IS type check for {:?}",
                    other
                )));
            }
        };
        if is_type_expr.not {
            Ok(Expr::Not(check.into()))
        } else {
            Ok(check)
        }
    }

    fn lower_cast(&self, cast: &partiql_logical::CastExpr) -> Result<Expr> {
        use partiql_logical::Type;
        match cast.as_type {
            Type::NullType | Type::MissingType => Err(EngineError::InvalidPlan(format!(
                "there is no cast to {}",
                if cast.as_type == Type::NullType {
                    "NULL"
                } else {
                    "MISSING"
                }
            ))),
            _ => Ok(Expr::Cast(
                self.lower_expr(&cast.expr)?.into(),
                cast.as_type.clone(),
            )),
        }
    }
}

/// The operands of a binary operator, or `None` for any other expression.
fn operands(expr: &Expr) -> Option<(&Expr, &Expr)> {
    match expr {
        Expr::Compare(_, left, right)
        | Expr::Add(left, right)
        | Expr::Sub(left, right)
        | Expr::Mul(left, right)
        | Expr::Div(left, right)
        | Expr::Mod(left, right)
        | Expr::Exp(left, right)
        | Expr::Logical { left, right, .. }
        | Expr::BitwiseAnd(left, right)
        | Expr::Concat(left, right)
        | Expr::In(left, right)
        | Expr::Overlaps(left, right)
        | Expr::InRows(left, right) => Some((left, right)),
        _ => None,
    }
}

/// The index of the right side of `x IN [1, 2, 3]`, if it is a literal list or bag that is worth one. A list with
/// any other element, such as a name or `1 + 1`, is made for each row, so it gets none.
fn literal_index(list: &Expr) -> Option<Arc<ListIndex>> {
    match list {
        Expr::Literal(ValueOwned::List(elements) | ValueOwned::Bag(elements)) => {
            ListIndex::new(elements.len()).map(Arc::new)
        }
        _ => None,
    }
}

/// `value IN items`, for a `value` that is neither NULL nor MISSING, with the `index` of a literal list.
fn in_items<'a>(
    value: ValueRef<'a>,
    items: &[ValueRef<'a>],
    index: Option<&ListIndex>,
    arena: &'a Arena,
) -> Result<ValueRef<'a>> {
    let value = compare::EqOperand::new(value, arena)?;
    if let Some(index) = index {
        if let Some(found) = in_index(&value, items, index, arena)? {
            return Ok(found);
        }
    }
    let mut found = ValueRef::Bool(false);
    let mut compared = items.len();
    for (position, item) in items.iter().enumerate() {
        match value.eq(*item, arena)? {
            ValueRef::Bool(true) => {
                found = ValueRef::Bool(true);
                compared = position + 1;
                break;
            }
            ValueRef::Null => found = ValueRef::Null,
            _ => {}
        }
    }
    if let Some(index) = index {
        index.add_compared(compared);
    }
    Ok(found)
}

/// `value IN items` by their `index`. `None` if it isn't made, or if only a comparison with each item can tell.
#[inline(never)]
fn in_index<'a>(
    value: &compare::EqOperand<'a>,
    items: &[ValueRef<'a>],
    index: &ListIndex,
    arena: &'a Arena,
) -> Result<Option<ValueRef<'a>>> {
    let hash = |item: &ValueRef<'a>| compare::EqOperand::new(*item, arena).ok()?.hash();
    let Some(hashes) = index.get(|| items.iter().map(hash)) else {
        return Ok(None);
    };
    let Some(Some(hash)) = value.hash() else {
        return Ok(None);
    };
    for position in hashes.candidates(hash) {
        if let ValueRef::Bool(true) = value.eq(items[position], arena)? {
            return Ok(Some(ValueRef::Bool(true)));
        }
    }
    Ok(Some(match hashes.has_absent() {
        true => ValueRef::Null,
        false => ValueRef::Bool(false),
    }))
}

/// The left operand of a binary operator, or `None` for any other expression.
fn left_operand(expr: &mut Expr) -> Option<&mut Expr> {
    match expr {
        Expr::Compare(_, left, _)
        | Expr::Add(left, _)
        | Expr::Sub(left, _)
        | Expr::Mul(left, _)
        | Expr::Div(left, _)
        | Expr::Mod(left, _)
        | Expr::Exp(left, _)
        | Expr::Logical { left, .. }
        | Expr::BitwiseAnd(left, _)
        | Expr::Concat(left, _)
        | Expr::In(left, _)
        | Expr::Overlaps(left, _)
        | Expr::InRows(left, _) => Some(left),
        _ => None,
    }
}

/// Drops a chain of operators in a loop, as `ValueExpr` does.
impl Drop for Expr {
    fn drop(&mut self) {
        let Some(left) = left_operand(self) else {
            return;
        };
        while let Some(next) = left_operand(left) {
            // `SlotRef` owns nothing
            let next = replace(next, Expr::SlotRef(0));
            *left = next;
        }
    }
}

fn path(base: Expr, steps: Vec<PathStep>) -> Expr {
    match steps.is_empty() {
        true => base,
        false => Expr::Path(base.into(), steps),
    }
}

/// The expression of `op`. `skip` is that of an [`Expr::Logical`].
fn binary_expr(op: &BinaryOp, left: Expr, right: Expr, skip: bool) -> Result<Expr> {
    match op {
        BinaryOp::Add => Ok(Expr::Add(left.into(), right.into())),
        BinaryOp::Sub => Ok(Expr::Sub(left.into(), right.into())),
        BinaryOp::Mod => Ok(Expr::Mod(left.into(), right.into())),
        BinaryOp::Neq => Ok(compare(Comparison::NotEq, left, right)),
        BinaryOp::Eq => Ok(compare(Comparison::Eq, left, right)),
        BinaryOp::And | BinaryOp::Or => Ok(Expr::Logical {
            dominant: *op == BinaryOp::Or,
            left: left.into(),
            right: right.into(),
            skip,
        }),
        BinaryOp::Concat => Ok(Expr::Concat(left.into(), right.into())),
        BinaryOp::Gt => Ok(compare(Comparison::Gt, left, right)),
        BinaryOp::Gteq => Ok(compare(Comparison::GtEq, left, right)),
        BinaryOp::Lt => Ok(compare(Comparison::Lt, left, right)),
        BinaryOp::Lteq => Ok(compare(Comparison::LtEq, left, right)),
        BinaryOp::Mul => Ok(Expr::Mul(left.into(), right.into())),
        BinaryOp::Div => Ok(Expr::Div(left.into(), right.into())),
        BinaryOp::Exp => Ok(Expr::Exp(left.into(), right.into())),
        BinaryOp::In => Ok(Expr::In(left.into(), right.into())),
        BinaryOp::BitwiseAnd => Ok(Expr::BitwiseAnd(left.into(), right.into())),
        other => Err(EngineError::UnsupportedExpr(format!("{other:?}"))),
    }
}

/// The error of an expression the VM does not compile. It has the start of its debug form: that
/// recurses, so a long chain in an operand would need as much stack as it is long.
fn unsupported(expr: &ValueExpr) -> EngineError {
    struct Start(String);
    impl Write for Start {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            const MAX: usize = 1_000;
            self.0
                .extend(text.chars().take(MAX - self.0.len().min(MAX)));
            if self.0.len() < MAX {
                Ok(())
            } else {
                self.0.push_str("...");
                Err(fmt::Error)
            }
        }
    }
    let mut start = Start(String::new());
    let _ = write!(start, "{expr:?}");
    EngineError::UnsupportedExpr(start.0)
}

pub(crate) fn lit_to_value(lit: &Lit) -> Result<ValueOwned> {
    Ok(match lit {
        Lit::Missing => ValueOwned::Missing,
        Lit::Null => ValueOwned::Null,
        Lit::Int64(v) => ValueOwned::I64(*v),
        Lit::Bool(v) => ValueOwned::Bool(*v),
        Lit::String(v) => ValueOwned::String(v.clone()),
        Lit::Struct(fields) => {
            // Recursively convert each field in the struct
            let tuple_fields = fields
                .iter()
                .map(|(name, field_lit)| {
                    Ok(super::value::TupleFieldOwned {
                        name: name.as_str().into(),
                        value: lit_to_value(field_lit)?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            ValueOwned::Tuple(super::value::TupleOwned {
                fields: tuple_fields,
            })
        }
        Lit::List(elements) => {
            // Recursively convert each element in the list
            let items = elements
                .iter()
                .map(lit_to_value)
                .collect::<Result<Vec<_>>>()?;
            ValueOwned::List(items)
        }
        Lit::Bag(elements) => {
            // Recursively convert each element in the bag
            let items = elements
                .iter()
                .map(lit_to_value)
                .collect::<Result<Vec<_>>>()?;
            ValueOwned::Bag(items)
        }
        Lit::Int8(v) => ValueOwned::I64((*v).into()),
        Lit::Int16(v) => ValueOwned::I64((*v).into()),
        Lit::Int32(v) => ValueOwned::I64((*v).into()),
        Lit::Decimal(d) => ValueOwned::Decimal(*d),
        Lit::Double(f) => ValueOwned::F64(*f),
        Lit::DateTime(dt) => datetime_value(dt)
            .ok_or_else(|| EngineError::UnsupportedExpr(format!("the datetime {dt:?}")))?,
        Lit::Interval(i) => ValueOwned::Interval(*i),
        // Kept as written and decoded where an operator reads it, but checked now
        Lit::Variant(bytes, type_name) => {
            variant::validate(bytes)?;
            ValueOwned::Variant(bytes.clone(), type_name.clone())
        }
        other => return Err(EngineError::UnsupportedExpr(format!("{other:?}"))),
    })
}

/// A datetime literal's value in the VM's microseconds, its fraction of a second rounded to
/// as many digits as it has (at most 6); `None` for one the VM can't hold (an offset with
/// seconds).
pub(crate) fn datetime_value(value: &partiql_value::DateTime) -> Option<ValueOwned> {
    use crate::value::{Date, Offset, Time, Timestamp, MAX_PRECISION};
    use partiql_value::DateTime as D;
    // The digits a fraction of `nanos` has, written without trailing zeros.
    let precision = |nanos: u32| {
        let digits = format!("{nanos:09}").trim_end_matches('0').len();
        (digits as u8).min(MAX_PRECISION)
    };
    let offset = |seconds: i32| match seconds % 60 {
        0 => Offset::minutes(seconds / 60),
        _ => None,
    };
    Some(match value {
        D::Date(d) => ValueOwned::Date(Date::from_ymd(d.year(), u8::from(d.month()), d.day())?),
        D::Time(t) | D::TimeWithTz(t, _) => {
            let offset = match value {
                D::TimeWithTz(_, o) => offset(o.whole_seconds())?,
                _ => Offset::NONE,
            };
            let nanos = t.nanosecond();
            ValueOwned::Time(Time::from_hms_nano(
                t.hour(),
                t.minute(),
                t.second(),
                nanos,
                offset,
                precision(nanos),
            )?)
        }
        D::Timestamp(ts) => {
            let date = Date::from_ymd(ts.year(), u8::from(ts.month()), ts.day())?;
            let nanos = ts.nanosecond();
            ValueOwned::Timestamp(Timestamp::from_local_nano(
                date,
                (ts.hour(), ts.minute(), ts.second()),
                nanos,
                Offset::NONE,
                precision(nanos),
            )?)
        }
        D::TimestampWithTz(ts) => {
            let offset = offset(ts.offset().whole_seconds())?;
            let date = Date::from_ymd(ts.year(), u8::from(ts.month()), ts.day())?;
            let nanos = ts.nanosecond();
            ValueOwned::Timestamp(Timestamp::from_local_nano(
                date,
                (ts.hour(), ts.minute(), ts.second()),
                nanos,
                offset,
                precision(nanos),
            )?)
        }
        #[allow(unreachable_patterns)]
        _ => return None,
    })
}

/// A path step on a value of type JSON: SQL:2023's simplified accessor (§6.36), which partiql-lang-kotlin 1.9.0
/// doesn't implement. It is a fatal FEATURE_NOT_SUPPORTED in both modes, as in partiql-lang-kotlin
/// (`JsonValues.rejectPathStep`) and partiql-eval.
fn path_step_on_json() -> EngineError {
    EngineError::Json(JsonError::not_supported(feature::PATH_STEP))
}

/// The most characters of a computed key that an error shows, as it can be as large as the input.
const KEY_PREVIEW_CHARS: usize = 32;

/// The attribute of `base` with the name `key` gives (see [`Inst::GetKey`]). It stays out of the interpreter loop.
#[inline(never)]
fn computed_key<'a>(base: ValueRef<'a>, key: ValueRef<'a>, strict: bool) -> Result<ValueRef<'a>> {
    match (base, key) {
        (ValueRef::Json(_), _) => return Err(path_step_on_json()),
        (ValueRef::Null, _) | (ValueRef::Tuple(_), ValueRef::Null) => return Ok(ValueRef::Null),
        (ValueRef::Tuple(tuple), ValueRef::Str(key)) => {
            if let Some(field) = tuple.fields.iter().find(|f| f.name == key) {
                return Ok(field.value);
            }
        }
        _ => {}
    }
    if !strict {
        return Ok(ValueRef::Missing);
    }
    let step = match key {
        ValueRef::Str(key) => {
            let start: String = key.chars().take(KEY_PREVIEW_CHARS).collect();
            let cut = if start.len() < key.len() { "..." } else { "" };
            format!("{start:?}{cut}")
        }
        key => compare::type_name(&key).to_string(),
    };
    Err(EngineError::TypeError(format!(
        "path step `[{step}]` found no value in a value of type `{}`",
        compare::type_name(&base)
    )))
}

/// What [`Inst::CollToScalar`] makes of `rows`.
///
/// Not inlined, for the reason `concat_not_strings` gives.
#[inline(never)]
fn coll_to_scalar(rows: ValueRef<'_>, strict: bool) -> Result<ValueRef<'_>> {
    match rows {
        ValueRef::Bag([]) | ValueRef::List([]) => return Ok(ValueRef::Null),
        ValueRef::Bag([ValueRef::Tuple(row)]) | ValueRef::List([ValueRef::Tuple(row)]) => {
            if let [field] = row.fields {
                return Ok(field.value);
            }
        }
        _ => {}
    }
    match strict {
        true => Err(EngineError::StrictModeViolation(
            "a scalar subquery gives more than one row, or a row that is not one value".to_string(),
        )),
        false => Ok(ValueRef::Missing),
    }
}

/// `operator`, as written, doesn't take an operand of type JSON: FUNCTION_TYPE_MISMATCH, an error in strict mode and
/// MISSING in permissive mode, before any NULL or MISSING rule, as partiql-lang-kotlin 1.9.0's dispatch gives.
fn undefined_on_json<'a>(operator: &'static str, strict: bool) -> Result<ValueRef<'a>> {
    if strict {
        Err(EngineError::Json(JsonError::operator_type_mismatch(
            operator,
        )))
    } else {
        Ok(ValueRef::Missing)
    }
}

/// `x IN coll` where `coll` is no collection: MISSING, or an error in strict mode.
///
/// Not inlined, for the reason `concat_not_strings` gives.
#[inline(never)]
fn in_no_collection<'a>(coll: ValueRef<'_>, strict: bool) -> Result<ValueRef<'a>> {
    match strict {
        true => Err(EngineError::TypeError(format!(
            "IN expects a collection, found {}",
            compare::type_name(&coll)
        ))),
        false => Ok(ValueRef::Missing),
    }
}

/// `a || b` where one is no string. A value that is neither a string, NULL nor MISSING is a type
/// mismatch, whatever the other is: MISSING, or an error in strict mode. Otherwise MISSING wins over
/// NULL (spec section 7.1).
///
/// Not inlined, as few rows need it, and the instruction loop is slower the bigger its body is.
#[inline(never)]
fn concat_not_strings<'a>(a: ValueRef<'_>, b: ValueRef<'_>, strict: bool) -> Result<ValueRef<'a>> {
    if matches!(a, ValueRef::Json(_)) || matches!(b, ValueRef::Json(_)) {
        return undefined_on_json("||", strict);
    }
    let mismatch = |v| !is_null_or_missing(v) && !matches!(v, ValueRef::Str(_));
    match mismatch(a) || mismatch(b) {
        true if strict => Err(EngineError::TypeError(format!(
            "`||` expects string operands, found {} and {}",
            compare::type_name(&a),
            compare::type_name(&b)
        ))),
        false if !is_missing(a) && !is_missing(b) => Ok(ValueRef::Null),
        _ => Ok(ValueRef::Missing),
    }
}

/// Three-valued AND (`dominant` false) or OR (`dominant` true). The dominant value decides
/// the result even next to an unknown; otherwise an unknown makes NULL. A mismatch is MISSING, or an
/// error in `strict` mode.
#[inline]
fn logic<'a>(
    a: ValueRef<'a>,
    b: ValueRef<'a>,
    dominant: bool,
    strict: bool,
) -> Result<ValueRef<'a>> {
    match (a, b) {
        (ValueRef::Bool(x), ValueRef::Bool(y)) => {
            Ok(ValueRef::Bool(if dominant { x || y } else { x && y }))
        }
        (a, b) => logic_of_unknowns(a, b, dominant, strict),
    }
}

/// [`logic`] when an operand is not a boolean. Kept out of the dispatch loop.
#[inline(never)]
fn logic_of_unknowns<'a>(
    a: ValueRef<'a>,
    b: ValueRef<'a>,
    dominant: bool,
    strict: bool,
) -> Result<ValueRef<'a>> {
    let logical =
        |v: &ValueRef<'_>| matches!(v, ValueRef::Null | ValueRef::Missing | ValueRef::Bool(_));
    Ok(match (a, b) {
        (ValueRef::Bool(x), other) | (other, ValueRef::Bool(x))
            if x == dominant && matches!(other, ValueRef::Null | ValueRef::Missing) =>
        {
            ValueRef::Bool(dominant)
        }
        (a, b) if logical(&a) && logical(&b) => ValueRef::Null,
        (a, b) if strict => {
            return Err(EngineError::TypeError(format!(
                "{} expects boolean operands, found {} and {}",
                if dominant { "OR" } else { "AND" },
                compare::type_name(&a),
                compare::type_name(&b)
            )))
        }
        _ => ValueRef::Missing,
    })
}

fn call_name(call: &CallExpr) -> String {
    match &call.name {
        CallName::ByName(name) => name.clone(),
        CallName::ById(name, _, _) => name.clone(),
        other => format!("{other:?}"),
    }
}

/// The result of checked integer or decimal arithmetic: an error on overflow or division by
/// zero, where unchecked arithmetic would panic.
fn arithmetic<T>(result: Option<T>) -> Result<T> {
    result.ok_or_else(|| EngineError::Arithmetic("overflow or division by zero".to_string()))
}

/// The result of arithmetic on `operands`, one of which is not a number: MISSING, or an error in
/// strict mode, as in the tree-walking evaluator. For `*`, `/` and `%`, a datetime or an INTERVAL is an error in
/// both modes: SQL has `*` and `/` of an interval and a number, and the VM doesn't, so MISSING would be wrong.
/// `+` and `-` over them are in [`datetime_math`], which gives MISSING for a pair that SQL has no result for.
pub(crate) fn arithmetic_mismatch<'a>(
    operands: &[ValueRef<'_>],
    strict: bool,
) -> Result<ValueRef<'a>> {
    if !strict && !operands.iter().any(is_datetime_or_interval) {
        return Ok(ValueRef::Missing);
    }
    let types: Vec<&str> = operands.iter().map(compare::type_name).collect();
    Err(EngineError::TypeError(format!(
        "arithmetic takes numbers, not {}",
        types.join(" and ")
    )))
}

/// [`arithmetic_mismatch`] of two operands, for an operator that takes numbers only.
fn numbers_only<'a>(a: ValueRef<'a>, b: ValueRef<'a>, strict: bool) -> Result<ValueRef<'a>> {
    arithmetic_mismatch(&[a, b], strict)
}

/// The result of arithmetic on two operands, one of which is NULL or MISSING: unknown, MISSING
/// over NULL. A value of a type that has no arithmetic is a mismatch all the same, as in the
/// tree-walking evaluator.
fn arithmetic_on_unknown<'a>(
    a: ValueRef<'_>,
    b: ValueRef<'_>,
    strict: bool,
) -> Result<ValueRef<'a>> {
    let has_arithmetic = |v: &ValueRef<'_>| {
        is_null_or_missing(*v)
            || matches!(
                v,
                ValueRef::I64(_) | ValueRef::F64(_) | ValueRef::Decimal(_)
            )
            || is_datetime_or_interval(v)
    };
    let operands = [a, b];
    if !operands.iter().all(has_arithmetic) {
        return arithmetic_mismatch(&operands, strict);
    }
    Ok(match is_missing(a) || is_missing(b) {
        true => ValueRef::Missing,
        false => ValueRef::Null,
    })
}

fn is_datetime_or_interval(v: &ValueRef<'_>) -> bool {
    matches!(
        v,
        ValueRef::Date(_) | ValueRef::Time(_) | ValueRef::Timestamp(_) | ValueRef::Interval(_)
    )
}

fn is_null_or_missing(v: ValueRef<'_>) -> bool {
    matches!(v, ValueRef::Null | ValueRef::Missing)
}

fn is_missing(v: ValueRef<'_>) -> bool {
    matches!(v, ValueRef::Missing)
}

/// The registers an instruction reads as values of any type, and the one it writes: where
/// an Ion variant is decoded before the instruction runs.
struct ValueOperands {
    regs: [u16; 3],
    len: usize,
    dst: Option<u16>,
}

impl ValueOperands {
    fn of(inst: &Inst) -> Option<Self> {
        let ops = |dst: Option<u16>, regs: &[u16]| {
            let mut ops = ValueOperands {
                regs: [0; 3],
                len: regs.len(),
                dst,
            };
            ops.regs[..regs.len()].copy_from_slice(regs);
            Some(ops)
        };
        match *inst {
            // A CAST to JSON reads an Ion value as it is, since RFC 0107 has no mapping for it yet
            Inst::CastValue { ref to, .. } if **to == Type::JsonType => None,
            Inst::AddDynamic { dst, a, b, .. }
            | Inst::SubDynamic { dst, a, b, .. }
            | Inst::ModDynamic { dst, a, b, .. }
            | Inst::MulDynamic { dst, a, b, .. }
            | Inst::DivDynamic { dst, a, b, .. }
            | Inst::ExpDynamic { dst, a, b, .. }
            | Inst::ConcatDynamic { dst, a, b, .. }
            | Inst::BitwiseAnd { dst, a, b, .. }
            | Inst::AndBool { dst, a, b, .. }
            | Inst::OrBool { dst, a, b, .. } => ops(Some(dst), &[a, b]),
            Inst::InDynamic {
                dst,
                value,
                collection,
                ..
            } => ops(Some(dst), &[value, collection]),
            Inst::RowCount { reg, .. } => ops(Some(reg), &[reg]),
            Inst::NotBool { dst, src, .. }
            | Inst::NegNum { dst, src }
            | Inst::PosNum { dst, src }
            | Inst::MissingToNull { dst, src }
            | Inst::CollToScalar { dst, src, .. }
            | Inst::IsNull { dst, src }
            | Inst::IsMissing { dst, src }
            | Inst::IsType { dst, src, .. }
            | Inst::CastValue { dst, src, .. }
            | Inst::CoerceToTuple { dst, src, .. } => ops(Some(dst), &[src]),
            Inst::Cast { dst, from, .. } => ops(Some(dst), &[from]),
            Inst::PropertyStep { dst, base, .. } => ops(Some(dst), &[base]),
            Inst::GetIndex {
                dst, base, index, ..
            } => ops(Some(dst), &[base, index]),
            Inst::GetKey { dst, base, key, .. } => ops(Some(dst), &[base, key]),
            Inst::LikeMatch { dst, value, .. } => ops(Some(dst), &[value]),
            Inst::Overlaps { dst, lhs, rhs, .. } => ops(Some(dst), &[lhs, rhs]),
            Inst::InRows { dst, row, rows } => ops(Some(dst), &[row, rows]),
            Inst::LikeDynamicMatch {
                dst,
                value,
                pattern,
                escape,
            } => ops(Some(dst), &[value, pattern, escape]),
            _ => None,
        }
    }

    fn regs(&self) -> &[u16] {
        &self.regs[..self.len]
    }
}

fn like_to_re_pattern(like_expr: &str, escape: &str) -> String {
    let escape_ch = escape.chars().next();
    let mut pattern = String::from("^");
    pattern.reserve(like_expr.len() + 6);
    let mut escaped = false;
    let mut wildcard = false;
    for ch in like_expr.chars() {
        let is_any = std::mem::replace(&mut wildcard, false);
        let is_escaped = std::mem::replace(&mut escaped, false);
        match (ch, is_escaped) {
            (_, false) if Some(ch) == escape_ch => escaped = true,
            ('%', false) => {
                if !is_any {
                    pattern.push_str(".*?");
                }
                wildcard = true;
            }
            ('_', false) => pattern.push('.'),
            _ => {
                if regex_syntax::is_meta_character(ch) {
                    pattern.push('\\');
                }
                pattern.push(ch);
            }
        }
    }
    pattern.push('$');
    pattern
}

pub(crate) fn bindings_name_to_string(name: &BindingsName<'_>) -> String {
    match name {
        BindingsName::CaseSensitive(s) => s.to_string(),
        BindingsName::CaseInsensitive(s) => s.to_string(),
        other => format!("{other:?}"),
    }
}

fn resolve_alias_info<R: SlotResolver>(
    resolver: &R,
    base: &ValueExpr,
) -> Option<(bool, Option<SlotId>)> {
    match base {
        ValueExpr::VarRef(name, scope) => {
            // For Local scope VarRefs, treat them as aliases
            // This handles cases like "FROM data" where "data" is both table and alias
            if *scope == VarRefType::Local {
                Some((true, resolver.resolve_var(name, scope.clone())))
            } else if resolver.is_alias(name) {
                Some((true, resolver.resolve_alias(name)))
            } else {
                Some((false, None))
            }
        }
        ValueExpr::DynamicLookup(lookups) => lookups.iter().find_map(|lookup| {
            if let ValueExpr::VarRef(name, scope) = lookup {
                if *scope == VarRefType::Local {
                    Some((true, resolver.resolve_var(name, scope.clone())))
                } else if resolver.is_alias(name) {
                    Some((true, resolver.resolve_alias(name)))
                } else {
                    None
                }
            } else {
                None
            }
        }),
        _ => None,
    }
}

/// The comparison `op` of two lowered operands.
fn compare(op: Comparison, left: Expr, right: Expr) -> Expr {
    Expr::Compare(op, left.into(), right.into())
}

#[cfg(test)]
mod tests {
    use super::{Comparison, Expr};

    #[test]
    fn long_chains_drop() {
        let chain = || {
            (0..50_000).fold(Expr::SlotRef(0), |left, _| {
                let sum = Expr::Add(left.into(), Expr::SlotRef(1).into());
                Expr::Logical {
                    dominant: false,
                    left: Expr::Compare(Comparison::Lt, sum.into(), Expr::SlotRef(2).into()).into(),
                    right: Expr::Not(Expr::SlotRef(3).into()).into(),
                    skip: false,
                }
            })
        };
        // Takes far more than a test thread's stack if each link takes a frame
        drop(super::compare(Comparison::Eq, chain(), chain()));
    }
}
