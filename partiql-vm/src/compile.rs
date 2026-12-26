//! Pass 2 of the compiler: emit the bytecode for a [`Query`] lowered by
//! [`crate::lower_ir`].
//!
//! Lowering has assigned every register and cursor and resolved every name, so emission
//! is a walk over the operator tree. Each operator is emitted by
//! `emit_op(op, row)`: the code producing `op`'s rows, with `row` (the operator above it)
//! emitted where each row is ready. A scan becomes a cursor loop, and the operators above
//! it are emitted inside the loop:
//! ```text
//!         OpenCursor c
//!   head: NextRow c, eof→done
//!         <row>                 // e.g. a WHERE that fails jumps back to head
//!         Jump head
//!   done: CloseCursor c
//! ```
//! An operator that runs `row` from more than one place (an outer join: a matched row and
//! a padded row; GROUP BY: a change of keys and the last group) emits it once, as a
//! subroutine each place calls with `Gosub`.
//!
//! Code is emitted into routines, laid out one after another when the program is
//! finished: the main program, then each subroutine, in the order made. Jumps target
//! labels, resolved then.

use crate::arena::SlotId;
use crate::catalog::CompilationContext;
use crate::error::{count_u16, EngineError, Result};
use crate::expr::{
    AggFunc, Expr, GroupSteps, Inst, Program, ProgramBuilder, SubqueryCall, TopRows,
};
use crate::graph_match::{GraphSiteCode, GroupSiteCode, Routine, SiteOutput, VarReg};
use crate::hash_join::{BatchSite, JoinSite, Sides};
use crate::lower_ir::{
    self, Aggregate, Batch, Collect, Cond, Distinct, Filter, GraphSite, GroupAgg, GroupSite, Join,
    JoinKey, JoinSide, JoinType, Limit, Op, Open, Output, Project, Query, Root, RowJoinPlan,
    ScanLoop, SetOp, SetOpKind, Sort, Subquery, SubqueryBody, SubqueryJoin,
};
use crate::plan::{CompiledPlan, EvaluationMode};
use crate::row_join::{Clean, RowJoinSite, SideKey};
use crate::value::ValueOwned;
use partiql_logical::{BindingsOp, LogicalPlan};
use rustc_hash::{FxHashMap, FxHashSet};

pub struct PlanCompiler<'a> {
    compilation_context: &'a CompilationContext,
    mode: EvaluationMode,
}

impl<'a> PlanCompiler<'a> {
    pub fn new(compilation_context: &'a CompilationContext, mode: EvaluationMode) -> Self {
        PlanCompiler {
            compilation_context,
            mode,
        }
    }

    /// Compile a logical plan into a flat bytecode `CompiledPlan`.
    pub fn compile(&mut self, plan: &LogicalPlan<BindingsOp>) -> Result<CompiledPlan> {
        let query = lower_ir::lower(self.compilation_context, self.mode, plan)?;
        let program = Emitter::new(&query, self.mode).emit()?;
        Ok(CompiledPlan {
            program,
            cursors: query.cursors,
            shape: query.shape,
            slot_count: query.reg_count as usize,
            scan_metadata: query.scan_metadata,
            inline_scans: query.inline_scans,
            expr_scan_ids: query.expr_scan_ids,
            table_fn_scans: query.table_fn_scans,
            sorter_metadata: query.sorters,
            hash_tables: query.hash_tables,
            mode: self.mode,
        })
    }
}

// ---------------------------------------------------------------------------
// Assembler
// ---------------------------------------------------------------------------

/// The most instructions a program may have. Code can grow faster than the query text (a
/// FULL JOIN emits its left side twice, so nesting them doubles the code at each level),
/// so this bounds what compiling a query may allocate.
const MAX_PROGRAM_LEN: usize = 1 << 20;

/// A jump target, placed with [`Asm::bind`] before or after the jumps to it.
#[derive(Clone, Copy)]
struct Label(usize);

/// A [`ProgramBuilder`] whose jumps target labels, emitting into routines: runs of code
/// laid out one after another when the program is finished. Routine 0 is the main program;
/// the others (subroutines, and code jumped to once) follow it, in the order they were made.
struct Asm {
    /// `b.insts` is the code of the routine being emitted.
    b: ProgramBuilder,
    /// Each routine's code; the current routine's is in `b.insts` instead.
    routines: Vec<Vec<Inst>>,
    current: usize,
    /// The total length of the routines other than the current one.
    others_len: usize,
    /// Each label's (routine, offset), once bound.
    labels: Vec<Option<(usize, u32)>>,
    /// Jumps to resolve: (routine, offset, target).
    fixups: Vec<(usize, usize, Label)>,
    /// The labels whose addresses the program keeps, for the routines graph instructions
    /// run. A graph routine's `entry` is an index into this until the program is finished.
    exports: Vec<Label>,
}

impl Asm {
    fn new(b: ProgramBuilder) -> Self {
        Asm {
            b,
            routines: vec![vec![]],
            current: 0,
            others_len: 0,
            labels: vec![],
            fixups: vec![],
            exports: vec![],
        }
    }

    /// Keep `label`'s address in the program: the index to read it at.
    fn export(&mut self, label: Label) -> Result<u32> {
        let index = u32::try_from(self.exports.len())
            .map_err(|_| EngineError::TooLarge("graph routines"))?;
        self.exports.push(label);
        Ok(index)
    }

    fn label(&mut self) -> Label {
        self.labels.push(None);
        Label(self.labels.len() - 1)
    }

    /// Place `label` at the next instruction.
    fn bind(&mut self, label: Label) {
        debug_assert!(self.labels[label.0].is_none(), "label bound twice");
        self.labels[label.0] = Some((self.current, self.b.insts.len() as u32));
    }

    /// Start a new routine and emit into it, until [`Asm::resume`] returns to the routine
    /// this returns. `entry` is bound to the new routine's start.
    fn begin_routine(&mut self, entry: Label) -> usize {
        let caller = self.current;
        self.routines.push(vec![]);
        self.resume(self.routines.len() - 1);
        self.bind(entry);
        caller
    }

    /// Emit into `routine`, after its code so far.
    fn resume(&mut self, routine: usize) {
        debug_assert_ne!(routine, self.current);
        let code = std::mem::take(&mut self.routines[routine]);
        self.others_len = self.others_len + self.b.insts.len() - code.len();
        self.routines[self.current] = std::mem::replace(&mut self.b.insts, code);
        self.current = routine;
    }

    /// Fail once the program has outgrown [`MAX_PROGRAM_LEN`].
    fn check_len(&self) -> Result<()> {
        match self.others_len + self.b.insts.len() > MAX_PROGRAM_LEN {
            true => Err(EngineError::TooLarge("instructions")),
            false => Ok(()),
        }
    }

    fn push(&mut self, inst: Inst) {
        self.b.insts.push(inst);
    }

    /// Push `inst`, a jump whose target is filled in with `target`'s address.
    fn push_to(&mut self, inst: Inst, target: Label) {
        self.fixups.push((self.current, self.b.insts.len(), target));
        self.b.insts.push(inst);
    }

    fn jump(&mut self, target: Label) {
        self.push_to(Inst::Jump { target: 0 }, target);
    }

    fn jump_if_not_true(&mut self, src: SlotId, target: Label) {
        self.push_to(Inst::JumpIfNotTrue { src, target: 0 }, target);
    }

    fn gosub(&mut self, ret_reg: SlotId, target: Label) {
        self.push_to(Inst::Gosub { ret_reg, target: 0 }, target);
    }

    fn load_const(&mut self, dst: SlotId, value: ValueOwned) -> Result<()> {
        let const_idx = self.b.push_const_pub(value)?;
        self.push(Inst::LoadConst { dst, const_idx });
        Ok(())
    }

    /// Lay the routines out in order and resolve the jumps.
    fn finish(mut self) -> Program {
        debug_assert_eq!(self.current, 0, "a routine was left unfinished");
        self.routines[0] = std::mem::take(&mut self.b.insts);
        let mut base = Vec::with_capacity(self.routines.len());
        let mut insts = Vec::new();
        for code in &mut self.routines {
            base.push(insts.len() as u32);
            insts.append(code);
        }
        let labels = &self.labels;
        let address = |label: Label| {
            let (routine, offset) = labels[label.0].expect("jump to an unbound label");
            base[routine] + offset
        };
        let fixups: Vec<(usize, Label)> = self
            .fixups
            .iter()
            .map(|&(routine, offset, label)| (base[routine] as usize + offset, label))
            .collect();
        // A jump to a `Jump` goes straight to that jump's target
        let jumps: FxHashMap<u32, Label> = fixups
            .iter()
            .filter(|(idx, _)| matches!(insts[*idx], Inst::Jump { .. }))
            .map(|&(idx, target)| (idx as u32, target))
            .collect();
        for &(idx, label) in &fixups {
            let mut addr = address(label);
            for _ in 0..jumps.len() {
                match jumps.get(&addr) {
                    Some(&next) => addr = address(next),
                    None => break,
                }
            }
            match &mut insts[idx] {
                Inst::NextRow { eof_target: t, .. }
                | Inst::SorterSort { eof_target: t, .. }
                | Inst::Jump { target: t }
                | Inst::JumpIfNotTrue { target: t, .. }
                | Inst::FilterCompare { target: t, .. }
                | Inst::DecrOrJump { target: t, .. }
                | Inst::SkipRow { target: t, .. }
                | Inst::Gosub { target: t, .. }
                | Inst::JumpIfJoining { target: t, .. }
                | Inst::JoinKey { target: t, .. }
                | Inst::JoinRow { target: t, .. }
                | Inst::BatchNext { target: t, .. }
                | Inst::RowJoinStart { target: t, .. }
                | Inst::RowJoinKey { target: t, .. }
                | Inst::RowJoinPass { target: t, .. }
                | Inst::RowJoinEnd { target: t, .. }
                | Inst::RowJoinFill { target: t, .. }
                | Inst::RowJoinNext { target: t, .. }
                | Inst::SorterNext { target: t, .. }
                | Inst::SorterGroupAccums { target: t, .. } => *t = addr,
                other => unreachable!("not a jump: {other:?}"),
            }
        }
        // Each routine's entry was the index of its exported label
        let exported: Vec<u32> = self.exports.iter().map(|&label| address(label)).collect();
        let entry = |routine: &mut Routine| routine.entry = exported[routine.entry as usize];
        for site in &mut self.b.graph.sites {
            site.filters.iter_mut().for_each(entry);
            if let SiteOutput::Columns { routine, .. } = &mut site.output {
                entry(routine);
            }
        }
        for group in &mut self.b.graph.groups {
            entry(&mut group.routine);
        }
        for join in &mut self.b.joins.joins {
            for sides in join.key.iter_mut().chain(&mut join.member) {
                entry(&mut sides.outer);
            }
            join.entry = exported[join.entry as usize];
            join.stop = exported[join.stop as usize];
        }
        for join in &mut self.b.joins.row_joins {
            join.kept_key.entry = join.kept_key.entry.map(|entry| exported[entry as usize]);
            join.entry = exported[join.entry as usize];
            let clean = join.clean.as_mut();
            if let Some(checks) = clean.and_then(|clean| clean.other_checks.as_mut()) {
                entry(checks);
            }
        }
        for check in &mut self.b.joins.source_checks {
            *check = exported[*check as usize];
        }
        for batch in &mut self.b.joins.batches {
            batch.entry = exported[batch.entry as usize];
        }
        self.b.insts = insts;
        self.b.build()
    }
}

// ---------------------------------------------------------------------------
// Emission
// ---------------------------------------------------------------------------

/// What an INTERSECT or an EXCEPT runs for each row of its build side.
fn build_inst(set_op: &SetOp, table: u16) -> Inst {
    let key = vec![set_op.row];
    match set_op.distinct {
        true => Inst::HashInsert {
            table,
            key,
            new: set_op.found,
        },
        false => Inst::HashAdd { table, key },
    }
}

/// What an INTERSECT or an EXCEPT runs for each row of its probe side, and whether the row is
/// produced if that finds it.
fn probe_inst(set_op: &SetOp, table: u16) -> (Inst, bool) {
    match (set_op.kind, set_op.distinct) {
        (SetOpKind::Except, true) => (build_inst(set_op, table), true),
        (kind, _) => (
            Inst::HashTake {
                table,
                key: vec![set_op.row],
                found: set_op.found,
            },
            kind == SetOpKind::Intersect,
        ),
    }
}

/// Emits what runs for each row an operator produces: the operator above it.
type Row<'r, 'q> = &'r mut dyn FnMut(&mut Emitter<'q>) -> Result<()>;

struct Emitter<'q> {
    query: &'q Query,
    asm: Asm,
    /// The subroutine of each subquery that is called. Index = subquery id.
    subqueries: Vec<Option<Subroutine>>,
    /// The subqueries from this id up have been emitted.
    emitted_from: usize,
    /// The hash joins and batches emitted so far, by their ids.
    joins: Vec<Option<JoinSite>>,
    row_joins: Vec<Option<RowJoinSite>>,
    source_checks: Vec<Option<u32>>,
    batches: Vec<Option<BatchSite>>,
}

/// The subroutine of a subquery, emitted after everything that calls it.
#[derive(Clone, Copy)]
struct Subroutine {
    entry: Label,
    /// Where its temporaries start: past those of every expression that calls it.
    free_reg: SlotId,
}

impl<'q> Emitter<'q> {
    fn new(query: &'q Query, mode: EvaluationMode) -> Self {
        let mut builder = ProgramBuilder::new(query.reg_count);
        builder.strict = mode == EvaluationMode::Strict;
        Emitter {
            query,
            asm: Asm::new(builder),
            subqueries: vec![None; query.subqueries.len()],
            emitted_from: query.subqueries.len(),
            joins: vec![None; query.joins],
            row_joins: vec![None; query.row_joins],
            source_checks: vec![None; query.source_checks],
            batches: vec![None; query.batches],
        }
    }

    fn emit(mut self) -> Result<Program> {
        match &self.query.root {
            Root::Expr { expr, dst } => {
                self.emit_expr(expr, *dst)?;
                self.asm.push(Inst::EmitRow);
                self.asm.push(Inst::Halt);
            }
            Root::Rows(op) => {
                self.emit_op(op, &mut |e| {
                    e.asm.push(Inst::EmitRow);
                    Ok(())
                })?;
                self.asm.push(Inst::Halt);
            }
        }
        // A subquery is lowered after those inside it, and after the catalog objects it reads, so
        // everything that calls it has a higher id, or is the query itself
        for id in (0..self.subqueries.len()).rev() {
            self.emitted_from = id;
            if let Some(sub) = self.subqueries[id] {
                self.asm.b.next_reg = sub.free_reg;
                self.emit_subquery(&self.query.subqueries[id], sub.entry)?;
            }
        }
        self.check_calls()?;
        self.asm.check_len()?;
        let not_emitted =
            || EngineError::IllegalState("a hash join that was not emitted".to_string());
        let joins = self.joins.into_iter().collect::<Option<_>>();
        let row_joins = self.row_joins.into_iter().collect::<Option<_>>();
        let source_checks = self.source_checks.into_iter().collect::<Option<_>>();
        let batches = self.batches.into_iter().collect::<Option<_>>();
        self.asm.b.joins.joins = joins.ok_or_else(not_emitted)?;
        self.asm.b.joins.row_joins = row_joins.ok_or_else(not_emitted)?;
        self.asm.b.joins.source_checks = source_checks.ok_or_else(not_emitted)?;
        self.asm.b.joins.batches = batches.ok_or_else(not_emitted)?;
        Ok(self.asm.finish())
    }

    /// The code producing the rows of `op`, running `row` for each.
    fn emit_op(&mut self, op: &'q Op, row: Row<'_, 'q>) -> Result<()> {
        self.asm.check_len()?;
        match op {
            Op::Scan(scan) => self.emit_scan(scan, row),
            Op::Join(join) => self.emit_join(join, row),
            Op::Filter(filter) => self.emit_filter(filter, row),
            Op::Project(project) => self.emit_project(project, row),
            Op::Aggregate(aggregate) => self.emit_aggregate(aggregate, row),
            Op::Sort(sort) => self.emit_sort(sort, None, row),
            Op::Limit(limit) => self.emit_limit(limit, row),
            Op::Distinct(distinct) => self.emit_distinct(distinct, row),
            Op::SetOperator(set_op) => self.emit_set_op(set_op, row),
            Op::Batch(batch) => self.emit_batch(batch, row),
        }
    }

    /// The outer rows of hash joins. The input is a routine, which `BatchNext` runs for one row at a time, or for
    /// many before it gives the first:
    /// ```text
    ///         BatchReset
    ///   head: BatchNext, eof→done
    ///         <row>
    ///         Jump head
    ///   done:
    ///
    ///  INPUT: for each input row: BatchYield
    ///         BatchEnd
    /// ```
    fn emit_batch(&mut self, batch: &'q Batch, row: Row<'_, 'q>) -> Result<()> {
        let input = self.asm.label();
        let caller = self.asm.begin_routine(input);
        self.emit_op(&batch.input, &mut |e| {
            e.asm.push(Inst::BatchYield { batch: batch.id });
            Ok(())
        })?;
        self.asm.push(Inst::BatchEnd { batch: batch.id });
        self.asm.resume(caller);
        self.batches[batch.id as usize] = Some(BatchSite {
            entry: self.asm.export(input)?,
            regs: batch.regs.clone(),
            joins: batch.joins.clone(),
            row_join: batch.row_join,
        });

        let (head, done) = (self.asm.label(), self.asm.label());
        self.asm.push(Inst::BatchReset { batch: batch.id });
        self.asm.bind(head);
        self.asm.push_to(
            Inst::BatchNext {
                batch: batch.id,
                target: 0,
            },
            done,
        );
        row(self)?;
        self.asm.jump(head);
        self.asm.bind(done);
        Ok(())
    }

    /// SELECT DISTINCT, streaming: a row is produced as soon as it is read, if its key is
    /// new, so the rows keep their order and LIMIT stops the input early:
    /// ```text
    ///         HashReset
    ///         for each input row:
    ///             HashInsert key → new
    ///             if new: <row>
    /// ```
    fn emit_distinct(&mut self, distinct: &'q Distinct, row: Row<'_, 'q>) -> Result<()> {
        let table = distinct.table;
        self.asm.push(Inst::HashReset { table });
        self.emit_op(&distinct.input, &mut |e| {
            let skip = e.asm.label();
            e.asm.push(Inst::HashInsert {
                table,
                key: distinct.key.clone(),
                new: distinct.new,
            });
            e.asm.jump_if_not_true(distinct.new, skip);
            row(e)?;
            e.asm.bind(skip);
            Ok(())
        })
    }

    /// A bag operator, calling `row` (as subroutine OUT) for each of its rows. INTERSECT
    /// and EXCEPT read one input whole into the hash table first (the build side), then the
    /// other streams past it (the probe side):
    /// ```text
    ///   UNION ALL           for each input: for v in it: Gosub OUT
    ///   UNION DISTINCT      for each input: for v in it: HashInsert v → new; if new: Gosub OUT
    ///   INTERSECT ALL       for l in L: HashAdd l;  for r in R: HashTake r → found; if found: Gosub OUT
    ///   INTERSECT DISTINCT  for l in L: HashInsert l;  for r in R: as INTERSECT ALL
    ///   EXCEPT ALL          for r in R: HashAdd r;  for l in L: HashTake l → found; if not found: Gosub OUT
    ///   EXCEPT DISTINCT     for r in R: HashInsert r;  for l in L: HashInsert l → new; if new: Gosub OUT
    /// ```
    /// INTERSECT DISTINCT's table counts each value once, so the first of the probe side's
    /// equal rows takes it. EXCEPT DISTINCT's one table removes both the right side's values
    /// and the left side's duplicates.
    fn emit_set_op(&mut self, set_op: &'q SetOp, row: Row<'_, 'q>) -> Result<()> {
        let out = self.emit_subroutine(set_op.ret, row)?;
        match set_op.kind {
            SetOpKind::Union => self.emit_union(set_op, out),
            SetOpKind::Intersect | SetOpKind::Except => self.emit_intersect_or_except(set_op, out),
        }
    }

    fn emit_union(&mut self, set_op: &'q SetOp, out: Label) -> Result<()> {
        let table = set_op.table;
        if let Some(table) = table {
            self.asm.push(Inst::HashReset { table });
        }
        for input in &set_op.inputs {
            self.emit_op(input, &mut |e| {
                let Some(table) = table else {
                    e.asm.gosub(set_op.ret, out);
                    return Ok(());
                };
                e.asm.push(Inst::HashInsert {
                    table,
                    key: vec![set_op.row],
                    new: set_op.found,
                });
                e.emit_if_found(set_op.found, true, set_op.ret, out);
                Ok(())
            })?;
        }
        Ok(())
    }

    fn emit_intersect_or_except(&mut self, set_op: &'q SetOp, out: Label) -> Result<()> {
        let ([left, right], Some(table)) = (&set_op.inputs[..], set_op.table) else {
            return Err(EngineError::IllegalState(
                "INTERSECT and EXCEPT take two inputs and a table".to_string(),
            ));
        };
        self.asm.push(Inst::HashReset { table });
        let (build, probe) = match set_op.kind {
            SetOpKind::Intersect => (left, right),
            _ => (right, left),
        };
        self.emit_op(build, &mut |e| {
            e.asm.push(build_inst(set_op, table));
            Ok(())
        })?;
        self.emit_op(probe, &mut |e| {
            let (inst, produce_hit) = probe_inst(set_op, table);
            e.asm.push(inst);
            e.emit_if_found(set_op.found, produce_hit, set_op.ret, out);
            Ok(())
        })
    }

    /// Call `out` if register `found` is `hit` (true or not).
    fn emit_if_found(&mut self, found: SlotId, hit: bool, ret: SlotId, out: Label) {
        let skip = self.asm.label();
        if hit {
            self.asm.jump_if_not_true(found, skip);
            self.asm.gosub(ret, out);
        } else {
            let call = self.asm.label();
            self.asm.jump_if_not_true(found, call);
            self.asm.jump(skip);
            self.asm.bind(call);
            self.asm.gosub(ret, out);
        }
        self.asm.bind(skip);
    }

    /// ```text
    ///         OpenCursor c
    ///         [AT, strict mode: AssertOrdered c]
    ///   head: NextRow c, eof→done
    ///         [AT: Position c → i]
    ///         <row>
    ///         Jump head
    ///   done: CloseCursor c
    /// ```
    ///
    /// The cursor opens here for each row of the loops around this one. `NextRow` relies on it: in strict mode only
    /// the first row after `OpenCursor` checks the fields of those rows.
    fn emit_scan(&mut self, scan: &'q ScanLoop, row: Row<'_, 'q>) -> Result<()> {
        let cursor_id = scan.cursor;
        let (head, done) = (self.asm.label(), self.asm.label());
        self.emit_open(&scan.open, cursor_id)?;
        if scan.position.is_some() && self.asm.b.strict {
            self.asm.push(Inst::AssertOrdered { cursor_id });
        }
        self.asm.bind(head);
        self.asm.push_to(
            Inst::NextRow {
                cursor_id,
                eof_target: 0,
            },
            done,
        );
        if let Some(dst) = scan.position {
            self.asm.push(Inst::Position { cursor_id, dst });
        }
        row(self)?;
        self.asm.jump(head);
        self.asm.bind(done);
        self.asm.push(Inst::CloseCursor { cursor_id });
        Ok(())
    }

    /// ```text
    /// for each input row:
    ///     if cond: <row>
    /// ```
    fn emit_filter(&mut self, filter: &'q Filter, row: Row<'_, 'q>) -> Result<()> {
        self.emit_op(&filter.input, &mut |e| e.emit_if(Some(&filter.cond), row))
    }

    /// ```text
    /// for each input row:
    ///     evaluate the outputs; <row>
    /// ```
    fn emit_project(&mut self, project: &'q Project, row: Row<'_, 'q>) -> Result<()> {
        self.emit_op(&project.input, &mut |e| {
            for output in &project.outputs {
                e.emit_output(output)?;
            }
            row(e)
        })
    }

    fn emit_output(&mut self, output: &'q Output) -> Result<()> {
        match output {
            Output::Eval { dst, expr } => self.emit_expr(expr, *dst)?,
            Output::CoerceToTuple(reg) => {
                let const_idx = self.asm.b.push_const_pub(ValueOwned::String("_1".into()))?;
                self.asm.push(Inst::CoerceToTuple {
                    dst: *reg,
                    src: *reg,
                    const_idx,
                });
            }
            Output::ConcatTuples { dst, srcs } => self.asm.push(Inst::ConcatTuples {
                dst: *dst,
                srcs: srcs.clone(),
            }),
        }
        Ok(())
    }

    /// LIMIT and OFFSET. The counts are evaluated first; one that is not a non-negative integer
    /// is ignored (in strict mode, an error unless NULL or MISSING). The LIMIT count is
    /// checked after each row,
    /// so the input stops as soon as the last row is out rather than when it produces one
    /// more; `LIMIT 0` reads nothing. Stopping mid-row leaves the input's cursors open, so
    /// `done` closes them (closing is idempotent):
    /// ```text
    ///         [skip = OFFSET]
    ///         [counter = LIMIT; if counter = 0: goto done; counter -= 1]
    ///         for each input row:
    ///             [if skip > 0: skip -= 1; goto next]
    ///             <row>
    ///             [if counter = 0: goto done; counter -= 1]
    ///   next:
    ///   done: CloseCursor each of the input's cursors
    /// ```
    fn emit_limit(&mut self, limit: &'q Limit, row: Row<'_, 'q>) -> Result<()> {
        let done = self.asm.label();
        let decr = Inst::DecrOrJump {
            counter_reg: limit.counter,
            target: 0,
        };
        if let Some(offset) = &limit.offset {
            self.emit_expr(offset, limit.skip)?;
            self.asm.push(Inst::RowCount {
                reg: limit.skip,
                strict: limit.strict,
                otherwise: 0,
            });
        }
        if let Some(count) = &limit.limit {
            self.emit_expr(count, limit.counter)?;
            self.asm.push(Inst::RowCount {
                reg: limit.counter,
                strict: limit.strict,
                otherwise: i64::MAX,
            });
            self.asm.push_to(decr.clone(), done);
        }
        let row: Row<'_, 'q> = &mut |e| {
            let next = e.asm.label();
            if limit.offset.is_some() {
                e.asm.push_to(
                    Inst::SkipRow {
                        counter_reg: limit.skip,
                        target: 0,
                    },
                    next,
                );
            }
            row(e)?;
            if limit.limit.is_some() {
                e.asm.push_to(decr.clone(), done);
            }
            e.asm.bind(next);
            Ok(())
        };
        match &limit.input {
            Op::Sort(sort) if limit.limit.is_some() => {
                let top = TopRows {
                    counter_reg: limit.counter,
                    skip_reg: limit.offset.is_some().then_some(limit.skip),
                };
                self.emit_sort(sort, Some(top), row)?;
            }
            input => self.emit_op(input, row)?,
        }
        self.asm.bind(done);
        for cursor_id in cursors(&limit.input) {
            self.asm.push(Inst::CloseCursor { cursor_id });
        }
        Ok(())
    }

    // Each side of a join is reopened for every row of the side it is nested in, so a
    // lateral right side (`FROM t, t.arr x`) sees the current left row.
    //
    // TODO: in a join without an equality, a side that does not read the other
    // side is recomputed on every pass. Keep its rows instead, as `emit_candidates` does. That
    // also keeps nondeterministic or remote sources (`curl()`, `exec()`, plugins) from being re-read.
    fn emit_join(&mut self, join: &'q Join, row: Row<'_, 'q>) -> Result<()> {
        match join.kind {
            JoinType::Inner => self.emit_inner_join(join, row),
            JoinType::Left => self.emit_left_join(join, row),
            JoinType::Right => self.emit_right_join(join, row),
            JoinType::Full => self.emit_full_join(join, row),
        }
    }

    /// ```text
    /// for l in L:
    ///     for r in R:
    ///         if ON: <row>
    /// ```
    fn emit_inner_join(&mut self, join: &'q Join, row: Row<'_, 'q>) -> Result<()> {
        if let Some(check) = &join.right_check {
            let entry = self.emit_graph_routine(&mut |e| {
                e.emit_op(&join.right, &mut |e| {
                    e.emit_checks(&check.checks, check.reg)
                })
            })?;
            self.source_checks[check.id as usize] = Some(entry);
        }
        if join.hash.is_some() {
            let sub = self.emit_subroutine(join.ret, row)?;
            return self.emit_op(&join.left, &mut |e| {
                e.emit_candidates(join, join.hash.as_ref(), &join.right, &mut |e| {
                    e.asm.gosub(join.ret, sub);
                    Ok(())
                })
            });
        }
        self.emit_op(&join.left, &mut |e| {
            e.emit_op(&join.right, &mut |e| e.emit_if(join.on.as_ref(), row))
        })
    }

    /// ```text
    /// for l in L:
    ///     matched = false
    ///     for r in R:
    ///         if ON: matched = true; Gosub ROW
    ///     if not matched: R = NULL; Gosub ROW
    /// ```
    fn emit_left_join(&mut self, join: &'q Join, row: Row<'_, 'q>) -> Result<()> {
        let sub = self.emit_subroutine(join.ret, row)?;
        self.emit_preserving(join, &join.left, &join.right, sub)
    }

    /// LEFT JOIN with the sides swapped:
    /// ```text
    /// for r in R:
    ///     matched = false
    ///     for l in L:
    ///         if ON: matched = true; Gosub ROW
    ///     if not matched: L = NULL; Gosub ROW
    /// ```
    fn emit_right_join(&mut self, join: &'q Join, row: Row<'_, 'q>) -> Result<()> {
        let sub = self.emit_subroutine(join.ret, row)?;
        self.emit_preserving(join, &join.right, &join.left, sub)
    }

    /// LEFT JOIN, then the right rows no left row matched:
    /// ```text
    /// for l in L:
    ///     matched = false
    ///     for r in R:
    ///         if ON: matched = true; Gosub ROW
    ///     if not matched: R = NULL; Gosub ROW
    /// for r in R:
    ///     for l in L:
    ///         if ON: goto next r
    ///     L = NULL; Gosub ROW
    /// ```
    fn emit_full_join(&mut self, join: &'q Join, row: Row<'_, 'q>) -> Result<()> {
        let sub = self.emit_subroutine(join.ret, row)?;
        self.emit_preserving(join, &join.left, without_batch(&join.right), sub)?;
        self.emit_op(&join.right, &mut |e| {
            let (found, next) = (e.asm.label(), e.asm.label());
            let left = without_batch(&join.left);
            e.emit_candidates(join, join.back.as_ref(), left, &mut |e| {
                e.asm.jump(found);
                Ok(())
            })?;
            e.emit_null(left)?;
            e.asm.gosub(join.ret, sub);
            e.asm.jump(next);
            // Stopping at a match leaves the left side's cursors open
            e.asm.bind(found);
            for cursor_id in cursors(&join.left) {
                e.asm.push(Inst::CloseCursor { cursor_id });
            }
            e.asm.bind(next);
            Ok(())
        })
    }

    /// The loops of an outer join preserving `kept`: each `kept` row with every `other`
    /// row ON matches, or with `other` NULL if none does, calling `sub` for each.
    /// ```text
    /// for k in KEPT:
    ///     matched = false
    ///     for o in OTHER:
    ///         if ON: matched = true; Gosub sub
    ///     if not matched: OTHER = NULL; Gosub sub
    /// ```
    fn emit_preserving(
        &mut self,
        join: &'q Join,
        kept: &'q Op,
        other: &'q Op,
        sub: Label,
    ) -> Result<()> {
        self.emit_op(kept, &mut |e| {
            e.asm.load_const(join.matched, ValueOwned::Bool(false))?;
            e.emit_candidates(join, join.hash.as_ref(), other, &mut |e| {
                e.asm.load_const(join.matched, ValueOwned::Bool(true))?;
                e.asm.gosub(join.ret, sub);
                Ok(())
            })?;
            let (pad, skip) = (e.asm.label(), e.asm.label());
            e.asm.jump_if_not_true(join.matched, pad);
            e.asm.jump(skip);
            e.asm.bind(pad);
            e.emit_null(other)?;
            e.asm.gosub(join.ret, sub);
            e.asm.bind(skip);
            Ok(())
        })
    }

    /// `row` for each row of `other` that the ON of `join` matches with the current row of the side it keeps:
    /// ```text
    ///         [RowJoinStart→nested
    ///   head:  RowJoinNext→done
    ///          if ON: <row>
    ///          Jump head]
    /// nested: [RowJoinFill→KEEPING]
    ///         for o in OTHER:
    ///             if ON: <row>
    ///   done:
    ///
    /// KEEPING: [for o in OTHER:
    ///              RowJoinKey→on; <key>; RowJoinPass→next
    ///      on:     if ON: <row>
    ///    next:
    ///           RowJoinEnd→done
    ///           GraphYield]
    /// ```
    /// If `other` has a hash join too, `KEEPING` is also the nested loop, or code would double with each level of
    /// nesting.
    fn emit_candidates(
        &mut self,
        join: &'q Join,
        plan: Option<&'q RowJoinPlan>,
        other: &'q Op,
        row: Row<'_, 'q>,
    ) -> Result<()> {
        let on = join.on.as_ref();
        let Some(plan) = plan else {
            return self.emit_op(other, &mut |e| e.emit_if(on, row));
        };
        let (join, target) = (plan.id, 0);
        let (head, nested, done) = (self.asm.label(), self.asm.label(), self.asm.label());
        self.asm
            .push_to(Inst::RowJoinStart { join, target }, nested);
        self.asm.bind(head);
        self.asm.push_to(Inst::RowJoinNext { join, target }, done);
        self.emit_if(on, row)?;
        self.asm.jump(head);

        // The nested loop finds out for each row what the lookup proves for all
        let mut join_row = |e: &mut Self| {
            if plan.kept_clean.is_some() {
                e.asm.push(Inst::RowJoinClean { join });
            }
            e.emit_if(on, row)
        };
        self.asm.bind(nested);
        let (keeping, caller) = match has_hash_join(other) {
            true => (nested, None),
            false => {
                let keeping = self.asm.label();
                self.asm
                    .push_to(Inst::RowJoinFill { join, target }, keeping);
                self.emit_op(other, &mut join_row)?;
                (keeping, Some(self.asm.begin_routine(keeping)))
            }
        };
        self.emit_op(other, &mut |e| {
            let (on, next) = (e.asm.label(), e.asm.label());
            e.asm.push_to(Inst::RowJoinKey { join, target }, on);
            e.emit_side_key(&plan.other)?;
            e.asm.push_to(Inst::RowJoinPass { join, target }, next);
            e.asm.bind(on);
            join_row(e)?;
            e.asm.bind(next);
            Ok(())
        })?;
        self.asm.push_to(Inst::RowJoinEnd { join, target }, done);
        self.asm.push(Inst::GraphYield);
        if let Some(caller) = caller {
            self.asm.resume(caller);
        }
        self.asm.bind(done);
        self.emit_row_join_site(plan, keeping)
    }

    /// The site of a hash join of a FROM clause, whose loop that keeps the other side's rows starts at `keeping`. A
    /// FULL JOIN around it emits it twice, for the same state. The last one counts, which is right for both: a run
    /// of that loop for the join alone gives no row, and one of the two ends before the other starts.
    fn emit_row_join_site(&mut self, plan: &'q RowJoinPlan, keeping: Label) -> Result<()> {
        let other = &plan.other;
        let clean = match (plan.clean, plan.kept_clean) {
            (Some(slot), Some(kept)) => Some(Clean {
                kept,
                slot,
                other_checks: Some(Routine {
                    entry: self
                        .emit_graph_routine(&mut |e| e.emit_checks(&other.checks, other.reg))?,
                    result: other.reg,
                }),
            }),
            (slot, _) => slot.map(|slot| Clean {
                kept: slot,
                slot,
                other_checks: None,
            }),
        };
        self.row_joins[plan.id as usize] = Some(RowJoinSite {
            entry: self.asm.export(keeping)?,
            kept_key: self.emit_kept_key(&plan.kept)?,
            other_key: self.key_reg(other),
            regs: plan.other_regs.clone(),
            batch: plan.batch,
            nulls_go_on: plan.nulls_go_on,
            clean,
            after: plan.after,
            later: plan.later.clone(),
        });
        Ok(())
    }

    fn emit_kept_key(&mut self, side: &'q JoinSide) -> Result<SideKey> {
        let entry = match side.key_column(self.asm.b.strict) {
            Some(_) => None,
            None => Some(self.emit_graph_routine(&mut |e| e.emit_side_key(side))?),
        };
        let reg = self.key_reg(side);
        Ok(SideKey { entry, reg })
    }

    /// Evaluate the key of a side's row into its [`Self::key_reg`].
    fn emit_side_key(&mut self, side: &'q JoinSide) -> Result<()> {
        if side.key_column(self.asm.b.strict).is_some() {
            return Ok(());
        }
        self.emit_checks(&side.checks, side.reg)?;
        self.emit_expr(&side.key, side.reg)
    }

    fn key_reg(&self, side: &JoinSide) -> SlotId {
        side.key_column(self.asm.b.strict).unwrap_or(side.reg)
    }

    /// Evaluate `checks`, which are for their errors only, into `reg`.
    fn emit_checks(&mut self, checks: &'q [Expr], reg: SlotId) -> Result<()> {
        for check in checks {
            self.emit_expr(check, reg)?;
        }
        Ok(())
    }

    /// `row`, unless `cond` is given and fails.
    fn emit_if(&mut self, cond: Option<&'q Cond>, row: Row<'_, 'q>) -> Result<()> {
        let skip = self.asm.label();
        if let Some(cond) = cond {
            self.check_calls()?;
            let filters = self.asm.b.emit_filter(&cond.expr, cond.pred)?;
            if filters.is_empty() {
                self.emit_expr(&cond.expr, cond.pred)?;
                self.asm.jump_if_not_true(cond.pred, skip);
            } else {
                self.complete_calls()?;
                for at in filters {
                    self.asm.fixups.push((self.asm.current, at, skip));
                }
            }
        }
        row(self)?;
        self.asm.bind(skip);
        Ok(())
    }

    /// Emit `row` as a subroutine returning through `ret`, in a routine of its own.
    fn emit_subroutine(&mut self, ret: SlotId, row: Row<'_, 'q>) -> Result<Label> {
        let sub = self.asm.label();
        let caller = self.asm.begin_routine(sub);
        row(self)?;
        self.asm.push(Inst::Return { ret_reg: ret });
        self.asm.resume(caller);
        Ok(sub)
    }

    /// Bind each variable of a join side to NULL. A scan that loads only some fields gets
    /// MISSING in them instead, as `NULL.field` is MISSING.
    fn emit_null(&mut self, side: &Op) -> Result<()> {
        match side {
            Op::Scan(scan) => {
                let value = match scan.whole_row {
                    true => ValueOwned::Null,
                    false => ValueOwned::Missing,
                };
                for dst in scan.window.clone() {
                    self.asm.load_const(dst, value.clone())?;
                }
                if let Some(dst) = scan.position {
                    self.asm.load_const(dst, ValueOwned::Null)?;
                }
            }
            Op::Batch(batch) => self.emit_null(&batch.input)?,
            Op::Join(join) => {
                self.emit_null(&join.left)?;
                self.emit_null(&join.right)?;
            }
            Op::Filter(_)
            | Op::Project(_)
            | Op::Aggregate(_)
            | Op::Sort(_)
            | Op::Limit(_)
            | Op::Distinct(_)
            | Op::SetOperator(_) => {
                return Err(EngineError::InvalidPlan(
                    "an outer join side that is not a FROM source".to_string(),
                ))
            }
        }
        Ok(())
    }

    /// Bind a scan's cursor to its data, then open it.
    fn emit_open(&mut self, open: &'q Open, cursor_id: u16) -> Result<()> {
        match open {
            Open::Bound => {}
            Open::TableFn { func_name, args } => {
                for (dst, arg) in args {
                    self.emit_expr(arg, *dst)?;
                }
                let func_name_idx = self.asm.b.push_key_pub(func_name.clone())?;
                self.asm.push(Inst::CreateTableFnCursor {
                    cursor_id,
                    func_name_idx,
                });
            }
            Open::Expr {
                src,
                expr,
                coercion,
                assert_collection,
                borrow,
            } => {
                self.emit_expr(expr, *src)?;
                if *assert_collection {
                    self.asm.push(Inst::AssertCollection {
                        src: *src,
                        coercion: *coercion,
                    });
                }
                self.asm.push(Inst::MaterializeCursor {
                    src: *src,
                    cursor_id,
                    coercion: *coercion,
                    borrow: *borrow,
                });
            }
        }
        self.asm.push(Inst::OpenCursor { cursor_id });
        Ok(())
    }

    /// GROUP BY. It reads all of its input into the sorter, then reads the records back
    /// sorted, calling `row` (as subroutine OUTPUT) once per group:
    /// ```text
    ///         SorterReset; has_data = false; reset the accumulators
    ///         for each input row: evaluate its record (MISSING keys as NULL); SorterInsert
    ///         SorterSort, empty→done
    ///   read: SorterData
    ///         if SorterNewGroup: Gosub OUTPUT; AggReset; copy the keys;
    ///             SorterGroupAccums, the group's rows were aggregated as they were read→next
    ///         AggStep each aggregate (a DISTINCT one if HashInsert finds its input new)
    ///   next: has_data = true
    ///         SorterNext → read
    ///   last: Gosub OUTPUT             // the last group
    ///   done:
    /// ```
    /// Without keys the input is one group even when empty (`SELECT COUNT(*) FROM <<>>` is
    /// one row), so an empty sorter jumps to `last` rather than `done`. A group's keys are
    /// those of its first record (`1` and `1.0` are one group).
    ///
    /// Unless the query needs every row of a group (`group_steps`), SorterInsert may step a group's
    /// accumulators with a row in place of making it a record.
    ///
    /// When the aggregates need no record after its row (`needs_no_records`), the sorter keeps none:
    /// ```text
    ///         SorterReset; reset the accumulators
    ///         for each input row: evaluate its record; AggStep each aggregate
    ///         AggCheck                 // an aggregate's error comes after any error in reading a row
    ///         Gosub OUTPUT
    /// ```
    fn emit_aggregate(&mut self, agg: &'q Aggregate, row: Row<'_, 'q>) -> Result<()> {
        let sorter_id = agg.sorter;
        let weight = agg.weight.as_ref().map(|(reg, _)| *reg);
        let mut reset_accums = vec![Inst::AggReset {
            accum_start: agg.accums.start,
            count: agg.accums.len() as u16,
        }];
        for distinct in agg.aggs.iter().filter_map(|a| a.distinct.as_ref()) {
            reset_accums.push(Inst::HashReset {
                table: distinct.table,
            });
        }
        self.asm.push(Inst::SorterReset {
            sorter_id,
            top: None,
        });
        if needs_no_records(agg) {
            for inst in reset_accums {
                self.asm.push(inst);
            }
            self.emit_op(&agg.input, &mut |e| {
                for (dst, expr) in (agg.record..).zip(&agg.record_exprs) {
                    e.emit_expr(expr, dst)?;
                }
                if let Some((dst, expr)) = &agg.weight {
                    e.emit_expr(expr, *dst)?;
                }
                for group_agg in &agg.aggs {
                    e.emit_agg_steps(group_agg, weight, Some(sorter_id));
                }
                Ok(())
            })?;
            let output = self.emit_group_output(agg, row)?;
            self.asm.push(Inst::AggCheck { sorter_id });
            self.asm.gosub(agg.ret, output);
            return Ok(());
        }
        self.asm.load_const(agg.has_data, ValueOwned::Bool(false))?;
        for inst in &reset_accums {
            self.asm.push(inst.clone());
        }
        let group = group_steps(agg).map(Box::new);
        self.emit_op(&agg.input, &mut |e| {
            for (dst, expr) in (agg.insert..).zip(&agg.record_exprs) {
                e.emit_expr(expr, dst)?;
                if dst < agg.insert + agg.key_count {
                    e.asm.push(Inst::MissingToNull { dst, src: dst });
                }
            }
            if let Some((dst, expr)) = &agg.weight {
                e.emit_expr(expr, *dst)?;
            }
            e.asm.push(Inst::SorterInsert {
                sorter_id,
                src_reg: agg.insert,
                reg_count: agg.record_exprs.len() as u16,
                key_reg: agg.eqg_keys,
                weight,
                group: group.clone(),
            });
            Ok(())
        })?;
        let output = self.emit_group_output(agg, row)?;

        let (read, accumulate) = (self.asm.label(), self.asm.label());
        let (last, done) = (self.asm.label(), self.asm.label());
        self.asm.push_to(
            Inst::SorterSort {
                sorter_id,
                eof_target: 0,
            },
            if agg.key_count > 0 { done } else { last },
        );
        self.asm.bind(read);
        self.asm.push(Inst::SorterData {
            sorter_id,
            dst_reg: agg.record,
        });
        if agg.key_count > 0 {
            self.asm.push(Inst::SorterNewGroup {
                sorter_id,
                dst: agg.new_group,
            });
            self.asm.jump_if_not_true(agg.new_group, accumulate);
            self.asm.gosub(agg.ret, output);
            for inst in reset_accums {
                self.asm.push(inst);
            }
            for k in 0..agg.key_count {
                self.asm.push(Inst::Copy {
                    dst: agg.keys + k,
                    src: agg.record + k,
                });
            }
        }
        let aggregated = self.asm.label();
        if group.is_some() {
            self.asm.push_to(
                Inst::SorterGroupAccums {
                    sorter_id,
                    accums: agg.accums.start,
                    target: 0,
                },
                aggregated,
            );
        }
        self.asm.bind(accumulate);
        if let Some(dst) = weight {
            self.asm.push(Inst::SorterWeight { sorter_id, dst });
        }
        for group_agg in &agg.aggs {
            let skip = self.asm.label();
            // A DISTINCT aggregate takes a value once, however many rows have it
            let weight = weight.filter(|_| group_agg.distinct.is_none());
            if let Some(distinct) = &group_agg.distinct {
                self.asm.push(Inst::HashInsert {
                    table: distinct.table,
                    key: vec![group_agg.input],
                    new: distinct.new,
                });
                self.asm.jump_if_not_true(distinct.new, skip);
            }
            self.emit_agg_steps(group_agg, weight, None);
            self.asm.bind(skip);
        }
        self.asm.bind(aggregated);
        self.asm.load_const(agg.has_data, ValueOwned::Bool(true))?;
        self.asm.push_to(
            Inst::SorterNext {
                sorter_id,
                target: 0,
            },
            read,
        );
        self.asm.bind(last);
        self.asm.gosub(agg.ret, output);
        self.asm.bind(done);
        Ok(())
    }

    fn emit_agg_steps(&mut self, agg: &GroupAgg, weight: Option<SlotId>, sorter_id: Option<u16>) {
        for &(func, accum_reg) in &agg.steps {
            self.asm.push(Inst::AggStep {
                func,
                accum_reg,
                input_reg: agg.input,
                weight_reg: weight,
                sorter_id,
            });
        }
    }

    /// ORDER BY. It reads all of its input into the sorter, then replays the records
    /// sorted. With `top`, the sorter keeps only about as many records as that:
    /// ```text
    ///         SorterReset
    ///         for each input row: evaluate the keys; copy the payload; SorterInsert
    ///         SorterSort, empty→done
    ///   read: SorterData
    ///         copy the payload back into its registers
    ///         <row>
    ///         SorterNext → read
    ///   done:
    /// ```
    fn emit_sort(&mut self, sort: &'q Sort, top: Option<TopRows>, row: Row<'_, 'q>) -> Result<()> {
        let sorter_id = sort.sorter;
        let key_count = sort.keys.len() as u16;
        let payload = || (key_count..).zip(&sort.payload);
        self.asm.push(Inst::SorterReset { sorter_id, top });
        self.emit_op(&sort.input, &mut |e| {
            for (dst, key) in (sort.insert..).zip(&sort.keys) {
                e.emit_expr(key, dst)?;
            }
            for (i, &src) in payload() {
                e.asm.push(Inst::Copy {
                    dst: sort.insert + i,
                    src,
                });
            }
            e.asm.push(Inst::SorterInsert {
                sorter_id,
                src_reg: sort.insert,
                reg_count: key_count + sort.payload.len() as u16,
                key_reg: 0,
                weight: None,
                group: None,
            });
            Ok(())
        })?;

        let (read, done) = (self.asm.label(), self.asm.label());
        self.asm.push_to(
            Inst::SorterSort {
                sorter_id,
                eof_target: 0,
            },
            done,
        );
        self.asm.bind(read);
        self.asm.push(Inst::SorterData {
            sorter_id,
            dst_reg: sort.record,
        });
        for (i, &dst) in payload() {
            self.asm.push(Inst::Copy {
                dst,
                src: sort.record + i,
            });
        }
        row(self)?;
        self.asm.push_to(
            Inst::SorterNext {
                sorter_id,
                target: 0,
            },
            read,
        );
        self.asm.bind(done);
        Ok(())
    }

    /// Emit `expr`, evaluated into `dst`. Every expression is emitted here. A subquery runs where
    /// `expr` reads it, so one in an operand that `AND`, `OR` or `COALESCE` skips does not run.
    fn emit_expr(&mut self, expr: &'q Expr, dst: SlotId) -> Result<()> {
        self.check_calls()?;
        self.asm.b.emit_expr(expr, dst)?;
        self.complete_calls()
    }

    /// Fill in the calls of the subqueries that the expression just emitted reads.
    fn complete_calls(&mut self) -> Result<()> {
        let mut called = FxHashSet::default();
        for call in std::mem::take(&mut self.asm.b.calls) {
            self.complete_call(&call, called.insert(call.id))?;
        }
        Ok(())
    }

    /// An expression that reads a subquery and was not emitted by [`Self::emit_expr`] still has a
    /// placeholder for the call, which would jump to the start of the program.
    fn check_calls(&self) -> Result<()> {
        match self.asm.b.calls.as_slice() {
            [] => Ok(()),
            [call, ..] => Err(EngineError::IllegalState(format!(
                "the call of subquery {} was not completed",
                call.id
            ))),
        }
    }

    /// Fill in the operands of `call`, in the current routine. `first` says its expression has not
    /// called the subquery before.
    fn complete_call(&mut self, call: &SubqueryCall, first: bool) -> Result<()> {
        let id = call.id as usize;
        let Some(subquery) = self.query.subqueries[..self.emitted_from].get(id) else {
            return Err(EngineError::IllegalState(format!(
                "subquery {id} is called after it was emitted, or does not exist"
            )));
        };
        // Running a correlated subquery again frees the value of the last run, which the
        // expression may still read. Lowering gives each one in the query its own id
        if !first && subquery.once.is_none() {
            return Err(EngineError::IllegalState(format!(
                "an expression runs subquery {id} twice"
            )));
        }
        let mut sub = match self.subqueries[id] {
            Some(sub) => sub,
            None => Subroutine {
                entry: self.asm.label(),
                free_reg: call.free_reg,
            },
        };
        sub.free_reg = sub.free_reg.max(call.free_reg);
        self.subqueries[id] = Some(sub);
        if let Some(join) = &subquery.join {
            self.asm.b.insts[call.at] = Inst::JoinProbe { join: join.id };
            return Ok(());
        }
        self.asm.b.insts[call.at] = Inst::Gosub {
            ret_reg: subquery.ret,
            target: 0,
        };
        self.asm.fixups.push((self.asm.current, call.at, sub.entry));
        Ok(())
    }

    /// A subquery, as a subroutine of its own: emitted once however many places read it
    /// (a FULL JOIN emits its sides twice), so code does not multiply with nesting. Its rows
    /// are collected in its sorter, then made into a collection; a catalog object that is a
    /// single value is its cursor's one row instead. An uncorrelated subquery (a catalog
    /// object's always is) runs only the first time (registers start each run MISSING). A
    /// subquery never calls itself, so its return register is free whenever it is called. Its
    /// scans would reset the scratch bank, which holds the temporaries of the expression
    /// reading it (and of the others of the same step), so it raises the bank's floor while
    /// it runs. Its temporary registers are above the ones that expression is using:
    /// ```text
    ///   SUB:  [if once: goto done]
    ///         ScratchEnter
    ///         rows:  SorterReset
    ///                for each row of the subquery: copy the row into the record; SorterInsert
    ///                SorterCollect → dst
    ///         value: SorterReset; OpenCursor; NextRow (none→close); SorterInsert
    ///         close: CloseCursor; SorterSort (empty→done); SorterData → dst
    ///         ScratchLeave
    ///         [once = true]
    ///   done: Return
    /// ```
    fn emit_subquery(&mut self, subquery: &'q Subquery, entry: Label) -> Result<()> {
        let caller = self.asm.begin_routine(entry);
        let done = self.asm.label();
        if let Some(once) = subquery.once {
            let run = self.asm.label();
            self.asm.jump_if_not_true(once, run);
            self.asm.jump(done);
            self.asm.bind(run);
        }
        self.asm.push(Inst::ScratchEnter);
        match &subquery.body {
            SubqueryBody::Rows(collect) => {
                self.emit_collect(collect, subquery.dst, subquery.join.as_ref())?
            }
            SubqueryBody::Graph(site) => self.emit_graph_site(site, subquery.dst)?,
            SubqueryBody::Group(group) => self.emit_graph_group(group, subquery.dst)?,
            &SubqueryBody::Value {
                cursor,
                sorter: sorter_id,
                row,
            } => {
                // The row is copied into the sorter, which holds it for the rest of the run
                let (close, empty) = (self.asm.label(), self.asm.label());
                self.asm.push(Inst::SorterReset {
                    sorter_id,
                    top: None,
                });
                self.asm.push(Inst::OpenCursor { cursor_id: cursor });
                self.asm.push_to(
                    Inst::NextRow {
                        cursor_id: cursor,
                        eof_target: 0,
                    },
                    close,
                );
                self.asm.push(Inst::SorterInsert {
                    sorter_id,
                    src_reg: row,
                    reg_count: 1,
                    key_reg: 0,
                    weight: None,
                    group: None,
                });
                self.asm.bind(close);
                self.asm.push(Inst::CloseCursor { cursor_id: cursor });
                self.asm.push_to(
                    Inst::SorterSort {
                        sorter_id,
                        eof_target: 0,
                    },
                    empty,
                );
                self.asm.push(Inst::SorterData {
                    sorter_id,
                    dst_reg: subquery.dst,
                });
                self.asm.bind(empty);
            }
        }
        self.asm.push(Inst::ScratchLeave);
        if let Some(once) = subquery.once {
            self.asm.load_const(once, ValueOwned::Bool(true))?;
        }
        self.asm.bind(done);
        self.asm.push(Inst::Return {
            ret_reg: subquery.ret,
        });
        self.asm.resume(caller);
        match &subquery.join {
            Some(join) => self.emit_join_site(subquery, join, entry),
            None => Ok(()),
        }
    }

    /// The other code of hash join `join`, whose inner side is `subquery`: the routines of the outer
    /// row's key and of the left side of its `IN`, and where the subquery returns to when the join runs it.
    fn emit_join_site(
        &mut self,
        subquery: &'q Subquery,
        join: &'q SubqueryJoin,
        entry: Label,
    ) -> Result<()> {
        let SubqueryBody::Rows(Collect { input, row, .. }) = &subquery.body else {
            return Err(not_a_join());
        };
        let key = match join.keyed {
            true => {
                let key = input.join_key().ok_or_else(not_a_join)?;
                Some(self.emit_join_sides(&key.outer, key.outer_reg, key.inner_reg)?)
            }
            false => None,
        };
        let member = match (&join.member, &row[..]) {
            (Some((value, reg)), &[inner]) => Some(self.emit_join_sides(value, *reg, inner)?),
            (None, _) => None,
            _ => return Err(not_a_join()),
        };
        self.joins[join.id as usize] = Some(JoinSite {
            entry: self.asm.export(entry)?,
            ret: subquery.ret,
            dst: subquery.dst,
            once: subquery.once,
            stop: self.emit_graph_routine(&mut |_| Ok(()))?,
            key,
            member,
            batch: self.query_batch(join.id)?,
            lasting: subquery.lasting,
            at_once: join.at_once,
        });
        Ok(())
    }

    /// A value of the outer row, `expr` evaluated into `reg`, and the register of the inner row's value
    /// that it is compared with.
    fn emit_join_sides(&mut self, expr: &'q Expr, reg: SlotId, inner: SlotId) -> Result<Sides> {
        let entry = self.emit_graph_routine(&mut |e| e.emit_expr(expr, reg))?;
        let outer = Routine { entry, result: reg };
        Ok(Sides { outer, inner })
    }

    /// The batch that gives the outer rows of `join`, which was emitted before it.
    fn query_batch(&self, join: u16) -> Result<u16> {
        let gives = |batch: &Option<BatchSite>| {
            batch
                .as_ref()
                .is_some_and(|batch| batch.joins.contains(&join))
        };
        match self.batches.iter().position(gives) {
            Some(id) => count_u16(id, "hash joins"),
            None => Err(not_a_join()),
        }
    }

    /// The rows of a hash join's inner side. The join runs it to give its rows, which are those the whole WHERE
    /// passes, or for its table, which takes the key of each row that the rest of the WHERE passes:
    /// ```text
    ///         for each input row:
    ///             JumpIfJoining→keys
    ///             if WHERE: goto pass
    ///             goto next
    ///       keys: <inner key> → key
    ///             JoinKey key→next
    ///             if the rest of WHERE: goto pass
    ///             goto next
    ///       pass: evaluate the outputs
    ///             JoinRow→next
    ///             <row>
    ///       next:
    /// ```
    /// The key comes first, so that its error is not lost on a row that the rest does not pass. A join
    /// without a key takes each row of its input.
    fn emit_join_rows(
        &mut self,
        input: &'q Op,
        join: &'q SubqueryJoin,
        row: Row<'_, 'q>,
    ) -> Result<()> {
        let mut give = |e: &mut Self| {
            let next = e.asm.label();
            let to_table = Inst::JoinRow {
                join: join.id,
                target: 0,
            };
            e.asm.push_to(to_table, next);
            row(e)?;
            e.asm.bind(next);
            Ok(())
        };
        if !join.keyed {
            return self.emit_op(input, &mut give);
        }
        let (project, filter, key) = join_parts(input)?;
        let join = join.id;
        self.emit_op(&filter.input, &mut |e| {
            let (keys, pass, next) = (e.asm.label(), e.asm.label(), e.asm.label());
            let mut to_pass = |e: &mut Self| {
                e.asm.jump(pass);
                Ok(())
            };
            e.asm.push_to(Inst::JumpIfJoining { join, target: 0 }, keys);
            e.emit_if(Some(&filter.cond), &mut to_pass)?;
            e.asm.jump(next);
            e.asm.bind(keys);
            e.emit_expr(&key.inner, key.inner_reg)?;
            let to_key = Inst::JoinKey {
                join,
                reg: key.inner_reg,
                first: key.first,
                target: 0,
            };
            e.asm.push_to(to_key, next);
            e.emit_if(key.rest.as_ref(), &mut to_pass)?;
            e.asm.jump(next);
            e.asm.bind(pass);
            for output in &project.outputs {
                e.emit_output(output)?;
            }
            give(e)?;
            e.asm.bind(next);
            Ok(())
        })
    }

    /// A routine that a graph instruction runs in a nested run of the dispatch loop: `body`,
    /// then `GraphYield`. Returns the index of its exported entry.
    fn emit_graph_routine(
        &mut self,
        body: &mut dyn FnMut(&mut Emitter<'q>) -> Result<()>,
    ) -> Result<u32> {
        let entry = self.asm.label();
        let caller = self.asm.begin_routine(entry);
        body(self)?;
        self.asm.push(Inst::GraphYield);
        self.asm.resume(caller);
        self.asm.export(entry)
    }

    /// A graph match into `dst`: its graph is evaluated, then `GraphMatch` runs the matcher,
    /// which runs the routine of each WHERE as it tests a candidate, and the routine of the
    /// columns once per match:
    /// ```text
    ///         <graph> → src; GraphMatch site, src → dst
    ///  WHERE: <expr> → pred; GraphYield           (one routine per WHERE expression)
    ///   COLS: <column> → reg, ...; GraphYield
    /// ```
    fn emit_graph_site(&mut self, site: &'q GraphSite, dst: SlotId) -> Result<()> {
        self.emit_expr(&site.graph, site.src)?;
        let mut filters = Vec::with_capacity(site.filters.len());
        for (expr, pred) in &site.filters {
            let entry = self.emit_graph_routine(&mut |e| e.emit_expr(expr, *pred))?;
            filters.push(Routine {
                entry,
                result: *pred,
            });
        }
        let output = match &site.columns {
            None if site.count => SiteOutput::Count,
            None => SiteOutput::Payloads,
            Some(columns) => {
                let entry = self.emit_graph_routine(&mut |e| {
                    for (_, expr, reg) in columns {
                        e.emit_expr(expr, *reg)?;
                    }
                    Ok(())
                })?;
                SiteOutput::Columns {
                    routine: Routine {
                        entry,
                        result: site.src,
                    },
                    columns: columns
                        .iter()
                        .map(|(name, _, reg)| (name.clone(), *reg))
                        .collect(),
                }
            }
        };
        let var_regs = site
            .var_regs
            .iter()
            .zip(site.read.iter())
            .map(|(&reg, read)| VarReg::new(reg, read.get()))
            .collect();
        let index = count_u16(self.asm.b.graph.sites.len(), "graph matches")?;
        self.asm.b.graph.sites.push(GraphSiteCode {
            plan: site.plan.clone(),
            filters,
            node_only: site
                .node_only
                .iter()
                .map(|reads| reads.clone().map(Vec::into_boxed_slice))
                .collect(),
            kernels: site.kernels.clone(),
            seeds: site.seeds.clone(),
            output,
            declared: site.declared.clone(),
            var_regs,
            paths: site.paths.clone(),
            reads: site.reads.clone(),
            group: site.group.clone(),
            depth: site.depth,
        });
        self.asm.push(Inst::GraphMatch {
            site: index,
            src: site.src,
            dst,
        });
        Ok(())
    }

    /// An aggregate's argument over a group variable, into `dst`: `GraphGroup` runs the
    /// routine of the argument once per element of the group.
    fn emit_graph_group(&mut self, group: &'q GroupSite, dst: SlotId) -> Result<()> {
        let entry = self.emit_graph_routine(&mut |e| e.emit_expr(&group.element, group.value))?;
        let index = count_u16(self.asm.b.graph.groups.len(), "group aggregates")?;
        self.asm.b.graph.groups.push(GroupSiteCode {
            depth: group.depth,
            var: group.var,
            name: group.name.clone(),
            var_reg: VarReg::new(group.var_reg, group.read[group.var].get()),
            routine: Routine {
                entry,
                result: group.value,
            },
        });
        self.asm.push(Inst::GraphGroup { site: index, dst });
        Ok(())
    }

    /// The collection of `collect`'s rows, into `dst`.
    fn emit_collect(
        &mut self,
        collect: &'q Collect,
        dst: SlotId,
        join: Option<&'q SubqueryJoin>,
    ) -> Result<()> {
        let Collect {
            ref input,
            sorter: sorter_id,
            ref row,
            record,
            ref fields,
            ordered,
        } = *collect;
        self.asm.push(Inst::SorterReset {
            sorter_id,
            top: None,
        });
        let mut insert = |e: &mut Self| {
            for (dst, &src) in (record..).zip(row) {
                if dst != src {
                    e.asm.push(Inst::Copy { dst, src });
                }
            }
            e.asm.push(Inst::SorterInsert {
                sorter_id,
                src_reg: record,
                reg_count: row.len() as u16,
                key_reg: 0,
                weight: None,
                group: None,
            });
            Ok(())
        };
        match join {
            Some(join) => self.emit_join_rows(input, join, &mut insert)?,
            None => self.emit_op(input, &mut insert)?,
        }
        let fields = match fields {
            Some(names) => Some(
                names
                    .iter()
                    .map(|name| self.asm.b.push_key_pub(name.clone()))
                    .collect::<Result<Vec<_>>>()?,
            ),
            None => None,
        };
        self.asm.push(Inst::SorterCollect {
            sorter_id,
            dst,
            fields,
            list: ordered,
        });
        Ok(())
    }

    /// GROUP BY's OUTPUT subroutine, run per group: skip an empty group (unless there are
    /// no keys), collect the GROUP AS bag, finalize the aggregates, then `row`.
    fn emit_group_output(&mut self, agg: &'q Aggregate, row: Row<'_, 'q>) -> Result<Label> {
        let output = self.asm.label();
        let caller = self.asm.begin_routine(output);
        let ret = self.asm.label();
        if agg.key_count > 0 {
            self.asm.jump_if_not_true(agg.has_data, ret);
        }
        if let Some(group_as) = &agg.group_as {
            self.asm.push(Inst::SorterGroupBag {
                sorter_id: agg.sorter,
                field: group_as.field,
                dst: group_as.dst,
            });
        }
        for group_agg in &agg.aggs {
            self.asm.push(Inst::AggFinal {
                func: group_agg.finalize,
                accum_reg: group_agg.accum,
                dst_reg: group_agg.accum,
            });
        }
        row(self)?;
        self.asm.bind(ret);
        self.asm.push(Inst::Return { ret_reg: agg.ret });
        self.asm.resume(caller);
        Ok(output)
    }
}

/// Whether each row can be aggregated as it is read: there is one group, and what each aggregate keeps is a number or
/// a boolean. MIN and MAX keep a value that may live only as long as its row, such as a string.
fn needs_no_records(agg: &Aggregate) -> bool {
    agg.key_count == 0
        && agg.group_as.is_none()
        && agg
            .aggs
            .iter()
            .all(|a| a.distinct.is_none() && !matches!(a.finalize, AggFunc::Min | AggFunc::Max))
}

/// How to aggregate a row as it is read, when its group needs no more than the accumulators: GROUP AS needs every row,
/// and a DISTINCT aggregate the values it has taken.
fn group_steps(agg: &Aggregate) -> Option<GroupSteps> {
    if agg.group_as.is_some() || agg.aggs.iter().any(|a| a.distinct.is_some()) {
        return None;
    }
    let steps = agg.aggs.iter().zip(0..).flat_map(|(a, input)| {
        let steps = a.steps.iter();
        steps.map(move |&(func, accum)| (func, accum - agg.accums.start, input))
    });
    Some(GroupSteps {
        width: agg.accums.len() as u16,
        steps: steps.collect(),
    })
}

/// The operators of a hash join's inner side, and its key.
fn join_parts(input: &Op) -> Result<(&Project, &Filter, &JoinKey)> {
    if let Op::Project(project) = input {
        if let Op::Filter(filter) = &project.input {
            if let Some(key) = &filter.key {
                return Ok((project, filter, key));
            }
        }
    }
    Err(not_a_join())
}

fn not_a_join() -> EngineError {
    EngineError::IllegalState("a hash join without a key or a batch".to_string())
}

/// Every cursor an operator's subtree reads.
fn cursors(op: &Op) -> Vec<u16> {
    match op {
        Op::Scan(scan) => vec![scan.cursor],
        Op::Join(join) => {
            let mut ids = cursors(&join.left);
            ids.extend(cursors(&join.right));
            ids
        }
        Op::Filter(filter) => cursors(&filter.input),
        Op::Project(project) => cursors(&project.input),
        Op::Aggregate(aggregate) => cursors(&aggregate.input),
        Op::Sort(sort) => cursors(&sort.input),
        Op::Limit(limit) => cursors(&limit.input),
        Op::Distinct(distinct) => cursors(&distinct.input),
        Op::SetOperator(set_op) => set_op.inputs.iter().flat_map(cursors).collect(),
        Op::Batch(batch) => cursors(&batch.input),
    }
}

/// A side of a FULL JOIN, without the batch that keeps its rows.
fn without_batch(side: &Op) -> &Op {
    match side {
        Op::Batch(batch) => &batch.input,
        side => side,
    }
}

/// Whether a join in `op`, a part of a FROM clause, is a hash join.
fn has_hash_join(op: &Op) -> bool {
    match op {
        Op::Join(join) => {
            join.hash.is_some() || has_hash_join(&join.left) || has_hash_join(&join.right)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// Emit an expression that reads subqueries `ids` of a query of two: 0, run each time it is
    /// read, and 1, run once.
    fn emit_reads(ids: &[u32], prepare: impl FnOnce(&mut Emitter<'_>)) -> Result<()> {
        let subquery = |once| Subquery {
            body: SubqueryBody::Value {
                cursor: 0,
                sorter: 0,
                row: 0,
            },
            dst: 0,
            once,
            join: None,
            lasting: false,
            ret: 0,
        };
        let query = Query {
            root: Root::Expr {
                expr: Expr::List {
                    elements: ids
                        .iter()
                        .map(|&id| Expr::Subquery { id, dst: 0 })
                        .collect(),
                },
                dst: 0,
            },
            reg_count: 1,
            cursors: vec![],
            shape: Default::default(),
            scan_metadata: HashMap::new(),
            inline_scans: HashMap::new(),
            expr_scan_ids: vec![],
            table_fn_scans: HashMap::new(),
            sorters: vec![],
            subqueries: vec![subquery(None), subquery(Some(0))],
            hash_tables: 0,
            joins: 0,
            row_joins: 0,
            source_checks: 0,
            batches: 0,
        };
        let mut emitter = Emitter::new(&query, EvaluationMode::Permissive);
        prepare(&mut emitter);
        emitter.emit().map(|_| ())
    }

    #[track_caller]
    fn illegal(result: Result<()>, why: &str) {
        match result {
            Err(EngineError::IllegalState(message)) => assert!(message.contains(why), "{message}"),
            other => panic!("expected an illegal state, got {other:?}"),
        }
    }

    #[test]
    fn only_a_subquery_that_runs_once_is_read_twice() {
        emit_reads(&[0, 1, 1], |_| {}).expect("subquery 1 runs once");
        illegal(emit_reads(&[0, 1, 0], |_| {}), "runs subquery 0 twice");
    }

    #[test]
    fn a_subquery_that_was_emitted_or_does_not_exist_is_not_called() {
        illegal(emit_reads(&[1], |e| e.emitted_from = 1), "subquery 1");
        illegal(emit_reads(&[2], |_| {}), "subquery 2");
    }

    #[test]
    fn a_call_left_by_an_expression_compiled_elsewhere_is_refused() {
        let elsewhere = |e: &mut Emitter<'_>| {
            let read = Expr::Subquery { id: 0, dst: 0 };
            e.asm.b.emit_expr(&read, 0).expect("the placeholder");
        };
        illegal(emit_reads(&[1], elsewhere), "was not completed");
    }
}
