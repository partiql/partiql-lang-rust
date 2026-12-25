//! Running hash joins (see [`crate::hash_join`]): `JoinProbe` and `BatchNext`.
//!
//! Both run code of the program in a nested run of the dispatch loop: a join its subquery, for the
//! inner keys, and a batch the outer rows' operators, one row at a time.
//!
//! A join never raises an error. If a run for its table fails, all that the run did is undone, and each
//! outer row runs the subquery as if there were no join, which raises the error where it belongs.

use super::graph_run::{as_static, to_static};
use super::{Exit, QueryIterator};
use crate::compare::eqg_key;
use crate::error::{EngineError, Result};
use crate::hash_join::{equals_nothing, BatchSite, JoinSite, OuterKey, State, Use};
use crate::value::ValueRef;
use std::mem;
use std::sync::Arc;

/// The value of a subquery with no row, and of one with a row, for `EXISTS`.
const NO_ROW: ValueRef<'static> = ValueRef::Bag(&[]);
const A_ROW: ValueRef<'static> = ValueRef::Bag(&[ValueRef::Bool(true)]);

/// How a run of the inner side for the table ended.
enum Ran {
    Whole,
    /// It stopped at a key that did not fit.
    Full,
    Failed,
}

impl QueryIterator<'_> {
    /// `JoinProbe`: whether the subquery of `join` has a row for the outer row in `regs`, or a call of
    /// the subquery.
    #[inline(never)]
    pub(super) fn join_probe(&mut self, regs: &mut [ValueRef<'_>], join: u16) {
        let regs = as_static(regs);
        let join = join as usize;
        let site = self.vm.compiled.program.joins.joins[join];
        let scratch = self.vm.banks[1].mark();
        let found = self.join_answer(regs, join, &site);
        self.vm.banks[1].rewind(scratch);
        match found {
            Some(found) => regs[site.dst as usize] = if found { A_ROW } else { NO_ROW },
            None => {
                regs[site.ret as usize] = ValueRef::I64(self.vm.ip as i64);
                self.vm.ip = site.entry as usize;
            }
        }
    }

    /// Whether the outer row has a match, or `None` if its subquery is to run.
    fn join_answer(
        &mut self,
        regs: &mut [ValueRef<'static>],
        join: usize,
        site: &JoinSite,
    ) -> Option<bool> {
        loop {
            match self.vm.joins[join].state {
                State::First => {
                    self.vm.joins[join].state = State::Build;
                    return None;
                }
                State::PerRow => return None,
                State::Build => {
                    let ran = self.run_inner(regs, join, site, Use::Build);
                    let join = &mut self.vm.joins[join];
                    join.state = match ran {
                        Ran::Whole => State::Table,
                        Ran::Full => State::Batch,
                        Ran::Failed => State::PerRow,
                    };
                    if join.state != State::Table {
                        join.table.clear();
                    }
                }
                State::Table => {
                    return match self.outer_key(regs, site) {
                        OuterKey::Unknown => None,
                        OuterKey::Never => Some(false),
                        OuterKey::Key(key) => {
                            let table = &self.vm.joins[join].table;
                            let found = table.find(key, &self.vm.banks[1]).ok()?;
                            Some(found.is_some())
                        }
                    };
                }
                State::Batch => {
                    let row = self.vm.batches[site.batch as usize].row();
                    match self.vm.joins[join].row(row) {
                        Some(OuterKey::Unknown) => return None,
                        Some(OuterKey::Never) => return Some(false),
                        Some(OuterKey::Key(at)) => {
                            return Some(self.vm.joins[join].table.is_marked(at))
                        }
                        None => self.mark_batch(regs, join, site, row),
                    }
                }
            }
        }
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
        let kept = self.vm.batches[batch].len;
        let state = &mut self.vm.joins[join];
        state.table.clear();
        state.rows.clear();
        state.first = row;
        state.has_never = false;
        let scratch = self.vm.banks[1].mark();
        for next in row..kept.max(row + 1) {
            if next > row {
                self.vm.batches[batch].load(next, regs, slots);
            }
            let key = match self.outer_key(regs, site) {
                OuterKey::Unknown => OuterKey::Unknown,
                OuterKey::Never => OuterKey::Never,
                OuterKey::Key(key) => {
                    let room = self.vm.join_share;
                    let table = &mut self.vm.joins[join].table;
                    match table.insert(key, room, &self.vm.banks[1]) {
                        Ok(Some(at)) => OuterKey::Key(at),
                        Ok(None) => break,
                        Err(_) => OuterKey::Unknown,
                    }
                }
            };
            let state = &mut self.vm.joins[join];
            state.has_never |= matches!(key, OuterKey::Never);
            state.rows.push(key);
            self.vm.banks[1].rewind(scratch);
        }
        if kept > 0 {
            self.vm.batches[batch].load(row, regs, slots);
        }
        if !matches!(self.run_inner(regs, join, site, Use::Mark), Ran::Whole) {
            self.vm.joins[join].state = State::PerRow;
        }
    }

    /// The key of the outer row in `regs`.
    fn outer_key(
        &mut self,
        regs: &mut [ValueRef<'static>],
        site: &JoinSite,
    ) -> OuterKey<ValueRef<'static>> {
        let key = self.call_routine(regs, site.key);
        match key.and_then(|key| eqg_key(key, &self.vm.banks[1])) {
            Ok(key) if equals_nothing(&key) => OuterKey::Never,
            Ok(key) => OuterKey::Key(to_static(key)),
            Err(_) => OuterKey::Unknown,
        }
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
        let ip = self.vm.ip;
        let floors = self.vm.scratch_floors.len();
        let scratch = self.vm.banks[1].mark();
        let work = self.vm.graph_work.used();
        let open = self.vm.source_open.clone();

        self.vm.joins[join].running = running;
        self.vm.joins[join].full = false;
        regs[site.ret as usize] = ValueRef::I64(i64::from(site.stop));
        self.vm.ip = site.entry as usize;
        let exit = self.dispatch(regs, true);
        self.vm.ip = ip;
        self.vm.joins[join].running = Use::Rows;

        let ran = match exit {
            Some(Ok(Exit::Yield)) if self.vm.joins[join].full => Ran::Full,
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
    pub(super) fn batch_reset(&mut self, batch: u16) {
        let compiled = Arc::clone(&self.vm.compiled);
        let site = &compiled.program.joins.batches[batch as usize];
        self.vm.batches[batch as usize].restart(site.entry as usize);
        for &join in &site.joins {
            let lasting = compiled.program.joins.joins[join as usize].lasting;
            self.vm.joins[join as usize].restart(lasting);
        }
    }

    /// `BatchNext`: put the next outer row in `regs`, if there is one. Rows pass through one by one until
    /// a join needs them kept.
    #[inline(never)]
    pub(super) fn batch_next(&mut self, regs: &mut [ValueRef<'_>], batch: u16) -> Result<bool> {
        let regs = as_static(regs);
        let compiled = Arc::clone(&self.vm.compiled);
        let site = &compiled.program.joins.batches[batch as usize];
        let b = batch as usize;
        loop {
            let rows = &mut self.vm.batches[b];
            if rows.next < rows.len {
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
            let keep = site
                .joins
                .iter()
                .any(|&join| self.vm.joins[join as usize].state == State::Batch);
            if !keep {
                // `finish` put a row that was read but not kept back in the registers
                return match mem::take(&mut self.vm.batches[b].pending) {
                    true => Ok(true),
                    false => self.batch_input(regs, b),
                };
            }
            self.fill_batch(regs, b, site);
        }
    }

    /// Read the next row of the input of batch `b` into `regs`, if there is one.
    fn batch_input(&mut self, regs: &mut [ValueRef<'static>], b: usize) -> Result<bool> {
        let ip = self.vm.ip;
        let floors = self.vm.scratch_floors.len();
        self.vm.ip = self.vm.batches[b].ip;
        let exit = self.dispatch(regs, true);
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
