//! Running hash joins (see [`crate::hash_join`]).
//!
//! `JoinProbe` and `BatchNext` run code of the program in a nested run of the dispatch loop: a join its subquery, for the
//! inner keys, and a batch the outer rows' operators, one row at a time.
//!
//! A join never raises an error. If a run for its table fails, all that the run did is undone, and each
//! outer row runs the subquery as if there were no join, which raises the error where it belongs.

use super::graph_run::to_static;
use super::{Exit, PartiQLVM, QueryIterator};
use crate::compare::eqg_key;
use crate::error::{EngineError, Result};
use crate::expr::Inst;
use crate::hash_join::{
    equals_nothing, BatchSite, JoinSite, OuterRow, Question, Sides, State, Use, NO_ROW,
};
use crate::value::ValueRef;
use std::mem;
use std::sync::Arc;

/// How a run of the inner side for the table ended.
pub(super) enum Ran {
    Whole,
    /// It stopped at a key that did not fit.
    Full,
    Failed,
}

/// Where the loop that fills the table of `join` goes on if the key of a row raises an error (see
/// [`Inst::RowJoinKey`]).
pub(super) struct KeyGuard {
    pub(super) join: u16,
    pub(super) target: u32,
}

impl QueryIterator<'_> {
    /// After an error in this run of the dispatch loop: whether it came from a key of a loop that fills a table. The
    /// run then goes on, without the table.
    #[cold]
    pub(super) fn recover(&mut self) -> bool {
        let Some(KeyGuard { join, target }) = self.vm.key_guard.take() else {
            return false;
        };
        self.vm.row_joins[join as usize].give_up();
        self.vm.ip = target as usize;
        true
    }

    /// Run `inst` if it only jumps, or passes an outer row on. It is apart from [`Self::join_inst`], as it needs no
    /// stack frame.
    #[inline(never)]
    pub(super) fn pass_row(&mut self, inst: &Inst, regs: &mut [ValueRef<'static>]) -> bool {
        let vm = &mut *self.vm;
        let sites = &vm.compiled.program.joins;
        match *inst {
            Inst::JoinProbe { join } => {
                let few = vm.joins[join as usize].few();
                if let Some(few) = few {
                    regs[sites.joins[join as usize].dst as usize] = few;
                }
                few.is_some()
            }
            Inst::BatchNext { batch, .. } => {
                let ip = vm.batches[batch as usize].passing();
                vm.ip = ip.unwrap_or(vm.ip);
                ip.is_some()
            }
            Inst::BatchYield { batch } => {
                let rows = &mut vm.batches[batch as usize];
                if let Some(head) = rows.head {
                    rows.ip = mem::replace(&mut vm.ip, head + 1);
                }
                rows.head.is_some()
            }
            Inst::JumpIfJoining { join, target } => {
                if vm.joins[join as usize].running != Use::Rows {
                    vm.ip = target as usize;
                }
                true
            }
            Inst::RowJoinFill { join, target } => {
                if vm.row_joins[join as usize].running == Use::Fill {
                    vm.ip = target as usize;
                }
                true
            }
            Inst::RowJoinEnd { join, target } => {
                if vm.row_joins[join as usize].end_loop() {
                    vm.ip = target as usize;
                }
                true
            }
            _ => false,
        }
    }

    /// `RowJoinPass`. Apart from [`Self::join_inst`], as it runs for each row of a table.
    #[inline(never)]
    pub(super) fn row_join_pass(
        &mut self,
        regs: &[ValueRef<'static>],
        join: u16,
        target: u32,
    ) -> Option<Result<Exit>> {
        let vm = &mut *self.vm;
        let room = vm.join_share;
        let sites = &vm.compiled.program.joins;
        let site = &sites.row_joins[join as usize];
        let (join, scratch) = (&mut vm.row_joins[join as usize], &vm.banks[1]);
        if join.running != Use::Fill {
            if let Err(e) = join.keep_or_mark(site, regs, room, scratch) {
                return Some(Err(e));
            }
            if join.full {
                return Some(Ok(Exit::Yield));
            }
            vm.ip = target as usize;
            return None;
        }
        vm.key_guard = None;
        match join.keep_row(site, regs, room, scratch) {
            Ok(true) => {}
            Ok(false) => vm.ip = target as usize,
            // The loop goes on for its own rows. It raises the error where that belongs
            Err(_) => join.give_up(),
        }
        if join.full {
            join.running = Use::Rows;
            join.forget_rows();
        }
        None
    }

    /// Run `inst`, an instruction of a hash join. If it gives a value, the dispatch loop ends with it.
    #[inline(never)]
    pub(super) fn join_inst(
        &mut self,
        inst: &Inst,
        regs: &mut [ValueRef<'static>],
    ) -> Option<Result<Exit>> {
        let vm = &mut *self.vm;
        let sites = &vm.compiled.program.joins;
        let room = vm.join_share;
        match *inst {
            Inst::JoinProbe { join } => self.join_probe(regs, join),
            Inst::JoinKey {
                join,
                reg,
                first,
                target,
            } => {
                let (join, site) = (&vm.joins[join as usize], &sites.joins[join as usize]);
                let key = match eqg_key(regs[reg as usize], &vm.banks[1]) {
                    Ok(key) => to_static(key),
                    Err(e) => return Some(Err(e)),
                };
                regs[reg as usize] = key;
                if first {
                    match join.is_skipped(site, key, &vm.banks[1]) {
                        Ok(true) => vm.ip = target as usize,
                        Ok(false) => {}
                        Err(e) => return Some(Err(e)),
                    }
                }
            }
            Inst::JoinRow { join, target } => {
                let (join, site) = (&mut vm.joins[join as usize], &sites.joins[join as usize]);
                if join.running == Use::Rows {
                    return None;
                }
                if let Err(e) = join.inner_row(site, regs, room, &vm.banks[1]) {
                    return Some(Err(e));
                }
                if join.full {
                    return Some(Ok(Exit::Yield));
                }
                vm.ip = target as usize;
            }
            Inst::RowJoinStart { join, target } => {
                if !self.row_join_start(regs, join) {
                    self.vm.ip = target as usize;
                }
            }
            Inst::RowJoinNext { join, target } => {
                let site = &sites.row_joins[join as usize];
                match vm.row_joins[join as usize].next(site, regs) {
                    // What the ON of the last one allocated is not read again
                    Some(scratch) => vm.banks[1].rewind(scratch),
                    None => vm.ip = target as usize,
                }
            }
            Inst::RowJoinClean { join } => self.row_join_clean(regs, join),
            Inst::BatchReset { batch } => self.batch_reset(batch),
            Inst::BatchNext { batch, target } => match self.batch_next(regs, batch) {
                Ok(true) => {}
                Ok(false) => self.vm.ip = target as usize,
                Err(e) => return Some(Err(e)),
            },
            Inst::BatchYield { .. } => return Some(Ok(Exit::Yield)),
            Inst::BatchEnd { batch } => {
                let rows = &mut vm.batches[batch as usize];
                match rows.head {
                    // The `BatchNext` ends the batch
                    Some(head) => {
                        rows.ended = true;
                        vm.ip = head;
                    }
                    None => return Some(Ok(Exit::BatchEnd)),
                }
            }
            _ => {
                return Some(Err(EngineError::IllegalState(
                    "not an instruction of a hash join".to_string(),
                )))
            }
        }
        None
    }

    /// `JoinProbe`: rows that give the same `EXISTS` or `IN` as those of the subquery of `join` for the
    /// outer row in `regs`, or a call of the subquery.
    #[inline(never)]
    fn join_probe(&mut self, regs: &mut [ValueRef<'static>], join: u16) {
        let join = join as usize;
        let site = self.vm.compiled.program.joins.joins[join];
        let scratch = self.vm.banks[1].mark();
        let rows = self.join_answer(regs, join, &site);
        self.vm.banks[1].rewind(scratch);
        match rows {
            Some(rows) => regs[site.dst as usize] = rows,
            None => {
                regs[site.ret as usize] = ValueRef::I64(self.vm.ip as i64);
                self.vm.ip = site.entry as usize;
            }
        }
    }

    /// The rows that answer for the outer row, or `None` if its subquery is to run.
    fn join_answer(
        &mut self,
        regs: &mut [ValueRef<'static>],
        join: usize,
        site: &JoinSite,
    ) -> Option<ValueRef<'static>> {
        loop {
            match self.vm.joins[join].state {
                State::First if site.at_once => self.vm.joins[join].state = State::Build,
                State::First => {
                    self.vm.joins[join].state = State::Build;
                    return None;
                }
                State::PerRow => return None,
                State::Build => {
                    let ran = self.run_inner(regs, join, site, Use::Build);
                    let join = &mut self.vm.joins[join];
                    match ran {
                        Ran::Whole => join.filled(site),
                        Ran::Full => join.state = State::Batch,
                        Ran::Failed => join.state = State::PerRow,
                    }
                    if join.state != State::Table {
                        join.forget_keys();
                    }
                }
                State::Table => {
                    if let Some(few) = self.vm.joins[join].few() {
                        return Some(few);
                    }
                    match self.question(regs, site) {
                        Question::Keys(row) => {
                            let table = &self.vm.joins[join];
                            match table.find(site, row, &self.vm.banks[1]) {
                                Ok(rows) => return Some(rows),
                                Err(_) => return self.run_subquery(join, site),
                            }
                        }
                        Question::Never => return Some(NO_ROW),
                        Question::Unknown => return self.run_subquery(join, site),
                    }
                }
                State::Batch => {
                    let row = self.vm.batches[site.batch as usize].row();
                    match self.vm.joins[join].row(row) {
                        Some(Question::Unknown) => return self.run_subquery(join, site),
                        Some(Question::Never) => return Some(NO_ROW),
                        Some(Question::Keys(keys)) => {
                            return Some(self.vm.joins[join].marked(site, keys))
                        }
                        None => self.mark_batch(regs, join, site, row),
                    }
                }
            }
        }
    }

    /// The subquery is to run for the outer row. If it reads nothing of that row, it runs for the others
    /// too, as it then runs once at most, and its rows stay in the register that an answer would replace.
    fn run_subquery(&mut self, join: usize, site: &JoinSite) -> Option<ValueRef<'static>> {
        if site.key.is_none() {
            self.vm.joins[join].state = State::PerRow;
            self.vm.joins[join].forget_keys();
        }
        None
    }

    /// Put the keys of the batch's rows in the table, from `row` on, as many as fit, and mark those the
    /// inner side has.
    fn mark_batch(
        &mut self,
        regs: &mut [ValueRef<'static>],
        join: usize,
        site: &JoinSite,
        row: usize,
    ) {
        let compiled = Arc::clone(&self.vm.compiled);
        let batch = site.batch as usize;
        let slots = &compiled.program.joins.batches[batch].regs;
        // A row that passes through is in the registers only
        let kept = self.vm.batches[batch].len();
        let state = &mut self.vm.joins[join];
        state.forget_keys();
        state.rows.clear();
        state.first = row;
        state.has_never = false;
        let scratch = self.vm.banks[1].mark();
        for next in row..kept.max(row + 1) {
            if next > row {
                self.vm.batches[batch].load(next, regs, slots);
            }
            let question = match self.question(regs, site) {
                Question::Unknown => Question::Unknown,
                Question::Never => Question::Never,
                Question::Keys(outer) => {
                    // The first row's keys always fit
                    let room = match next > row {
                        true => self.vm.join_share,
                        false => usize::MAX,
                    };
                    match self.vm.joins[join].keep(outer, room, &self.vm.banks[1]) {
                        Ok(Some(keys)) => Question::Keys(keys),
                        Ok(None) => break,
                        Err(_) => Question::Unknown,
                    }
                }
            };
            let state = &mut self.vm.joins[join];
            state.has_never |= matches!(question, Question::Never);
            state.rows.push(question);
            self.vm.banks[1].rewind(scratch);
        }
        if kept > 0 {
            self.vm.batches[batch].load(row, regs, slots);
        }
        if !matches!(self.run_inner(regs, join, site, Use::Mark), Ran::Whole) {
            self.vm.joins[join].state = State::PerRow;
        }
    }

    /// What the outer row in `regs` asks.
    fn question(
        &mut self,
        regs: &mut [ValueRef<'static>],
        site: &JoinSite,
    ) -> Question<OuterRow<'static>> {
        let key = site.key.map(|sides| self.outer_value(regs, sides));
        let (key, member) = match key.transpose() {
            Ok(Some(key)) if equals_nothing(&key) => return Question::Never,
            Ok(key) => (key, site.member.map(|sides| self.outer_value(regs, sides))),
            Err(_) => return Question::Unknown,
        };
        match member.transpose() {
            Ok(member) => Question::Keys(OuterRow { key, member }),
            Err(_) => Question::Unknown,
        }
    }

    /// The `eqg` key of a value of the outer row in `regs`.
    fn outer_value(
        &mut self,
        regs: &mut [ValueRef<'static>],
        sides: Sides,
    ) -> Result<ValueRef<'static>> {
        let value = self.call_routine(regs, sides.outer)?;
        eqg_key(value, &self.vm.banks[1]).map(to_static)
    }

    /// Run the subquery of `join` for its table. Unless it reads the whole inner side, what it did is
    /// undone, also in the count of graph work, so that a query does not reach its limit earlier than
    /// without the join. Such a run stops at the limit too, and happens at most twice each time the
    /// outer query starts: once to fill the table, and once to mark keys.
    fn run_inner(
        &mut self,
        regs: &mut [ValueRef<'static>],
        join: usize,
        site: &JoinSite,
        running: Use,
    ) -> Ran {
        self.vm.joins[join].running = running;
        self.vm.joins[join].full = false;
        regs[site.ret as usize] = ValueRef::I64(i64::from(site.stop));
        let ran = self.run_or_undo(regs, site.entry, |vm| vm.joins[join].full);
        self.vm.joins[join].running = Use::Rows;
        if let Some(once) = site.once {
            // Its rows were not kept
            regs[once as usize] = ValueRef::Missing;
        }
        ran
    }

    /// Run the code at `entry` until its `GraphYield`. What it did is undone if it fails, or if it ends when
    /// what it keeps `is_full`.
    pub(super) fn run_or_undo(
        &mut self,
        regs: &mut [ValueRef<'static>],
        entry: u32,
        is_full: impl FnOnce(&PartiQLVM) -> bool,
    ) -> Ran {
        let ip = self.vm.ip;
        let floors = self.vm.scratch_floors.len();
        let scratch = self.vm.banks[1].mark();
        let work = self.vm.graph_work.used();
        let open = self.vm.source_open.clone();
        self.vm.ip = entry as usize;
        let exit = self.dispatch_nested(regs);
        self.vm.ip = ip;
        let ran = match exit {
            Some(Ok(Exit::Yield)) if is_full(self.vm) => Ran::Full,
            Some(Ok(Exit::Yield)) => return Ran::Whole,
            _ => Ran::Failed,
        };
        self.vm.scratch_floors.truncate(floors);
        self.vm.banks[1].rewind(scratch);
        self.vm.graph_work.restore(work);
        self.close_since(&open);
        ran
    }

    /// Close the cursors that are open but were not in `before`.
    fn close_since(&mut self, before: &[bool]) {
        let cursors = self.vm.cursors.iter_mut().zip(&mut self.vm.source_open);
        for ((cursor, open), &before) in cursors.zip(before) {
            if *open && !before {
                *open = false;
                // The run is dropped, and so is what its cursors say
                if let Some(cursor) = cursor {
                    let _ = cursor.close();
                }
            }
        }
    }

    /// `BatchReset`.
    fn batch_reset(&mut self, batch: u16) {
        let compiled = Arc::clone(&self.vm.compiled);
        let site = &compiled.program.joins.batches[batch as usize];
        self.vm.batches[batch as usize].restart(site.entry as usize);
        for &join in &site.joins {
            let lasting = compiled.program.joins.joins[join as usize].lasting;
            self.vm.joins[join as usize].restart(lasting);
        }
        if let Some(join) = site.row_join {
            self.vm.row_joins[join as usize].restart();
            for &source in &compiled.program.joins.row_joins[join as usize].later {
                self.vm.source_checks[source as usize] = None;
            }
        }
    }

    /// `BatchNext`: put the next outer row in `regs`, if there is one. Rows pass through one by one until
    /// a join needs them kept.
    #[inline(never)]
    fn batch_next(&mut self, regs: &mut [ValueRef<'static>], batch: u16) -> Result<bool> {
        let compiled = Arc::clone(&self.vm.compiled);
        let site = &compiled.program.joins.batches[batch as usize];
        let b = batch as usize;
        loop {
            let rows = &mut self.vm.batches[b];
            if rows.next < rows.len() {
                self.vm.banks[1].rewind(rows.scratch);
                rows.load(rows.next, regs, &site.regs);
                rows.next += 1;
                return Ok(true);
            }
            rows.finish(regs, &site.regs);
            if let Some(error) = rows.error.take() {
                return Err(error);
            }
            if rows.ended {
                return Ok(false);
            }
            let joins = site
                .joins
                .iter()
                .map(|&join| self.vm.joins[join as usize].state);
            let row_join = site
                .row_join
                .map(|join| self.vm.row_joins[join as usize].state);
            let is_kept =
                row_join == Some(State::Batch) || joins.clone().any(|state| state == State::Batch);
            let is_last = joins.chain(row_join).all(State::is_last);
            let looks_ahead = row_join == Some(State::Build) && self.vm.batches[b].look_ahead();
            if !is_kept && !looks_ahead {
                // `finish` put a row that was read but not kept back in the registers
                let rows = &mut self.vm.batches[b];
                if mem::take(&mut rows.pending) {
                    return Ok(true);
                }
                if is_last {
                    // The dispatch loop is one past the `BatchNext`
                    rows.head = Some(mem::replace(&mut self.vm.ip, rows.ip) - 1);
                    return Ok(true);
                }
                return self.batch_input(regs, b);
            }
            self.fill_batch(regs, b, site);
        }
    }

    /// Read the next row of the input of batch `b` into `regs`, if there is one.
    fn batch_input(&mut self, regs: &mut [ValueRef<'static>], b: usize) -> Result<bool> {
        let ip = self.vm.ip;
        let floors = self.vm.scratch_floors.len();
        self.vm.ip = self.vm.batches[b].ip;
        let exit = self.dispatch_nested(regs);
        self.vm.batches[b].ip = mem::replace(&mut self.vm.ip, ip);
        match exit {
            Some(Ok(Exit::Yield)) => Ok(true),
            Some(Ok(Exit::BatchEnd)) => {
                self.vm.batches[b].ended = true;
                Ok(false)
            }
            exit => {
                self.vm.scratch_floors.truncate(floors);
                Err(match exit {
                    Some(Err(error)) => error,
                    _ => EngineError::IllegalState("the input of a batch stopped".to_string()),
                })
            }
        }
    }

    /// Keep the next rows of the input of batch `b`.
    fn fill_batch(&mut self, regs: &mut [ValueRef<'static>], b: usize, site: &BatchSite) {
        for &join in &site.joins {
            self.vm.joins[join as usize].forget_rows();
        }
        if let Some(join) = site.row_join {
            self.vm.row_joins[join as usize].forget_rows();
        }
        let open = self.vm.source_open.clone();
        loop {
            if !self.vm.batches[b].pending {
                match self.batch_input(regs, b) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => {
                        self.vm.batches[b].error = Some(error);
                        self.close_since(&open);
                        break;
                    }
                }
            }
            let room = self.vm.join_share;
            let rows = &mut self.vm.batches[b];
            rows.pending = !rows.push(regs, &site.regs, room);
            if rows.pending {
                break;
            }
        }
        let scratch = self.vm.banks[1].mark();
        self.vm.batches[b].filled(regs, &site.regs, scratch);
    }
}
