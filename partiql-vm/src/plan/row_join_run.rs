//! Running the hash joins of a FROM clause (see [`crate::row_join`]): `RowJoinStart`.
//!
//! As for the other hash joins, a run that fails is undone, and the join is then a nested loop, which
//! raises the error where it belongs.

use super::graph_run::to_static;
use super::join_run::Ran;
use super::{PartiQLVM, QueryIterator};
use crate::compare::eqg_key;
use crate::error::Result;
use crate::graph_match::Routine;
use crate::hash_join::{equals_nothing, is_absent, Question, State, Use};
use crate::row_join::{RowJoinSite, SideKey, Wanted};
use crate::value::ValueRef;
use std::sync::Arc;

/// How many times fewer rows of a batch are asked for when their candidates don't fit, and how many times
/// more when they do.
const STEP: usize = 2;

impl QueryIterator<'_> {
    /// `RowJoinStart`: find the candidates for the kept side's row in `regs`. If it gives false, the row is
    /// joined by a nested loop.
    #[inline(never)]
    pub(super) fn row_join_start(&mut self, regs: &mut [ValueRef<'static>], join: u16) -> bool {
        let compiled = Arc::clone(&self.vm.compiled);
        let site = &compiled.program.joins.row_joins[join as usize];
        let is_found = self.find_candidates(regs, join as usize, site);
        if let Some(clean) = &site.clean {
            let is_clean = is_found || self.is_clean(regs, site);
            regs[clean.kept as usize] = ValueRef::Bool(is_clean);
            regs[clean.slot as usize] = ValueRef::Bool(is_clean);
        }
        is_found
    }

    /// Whether the conditions on the kept side's row raise no error, for a row that runs the nested loop.
    #[inline(never)]
    fn is_clean(&mut self, regs: &mut [ValueRef<'static>], site: &RowJoinSite) -> bool {
        let mark = self.vm.banks[1].mark();
        let is_clean = !matches!(self.wanted(regs, site), Question::Unknown);
        self.vm.banks[1].rewind(mark);
        is_clean
    }

    /// `RowJoinClean`.
    pub(super) fn row_join_clean(&mut self, regs: &mut [ValueRef<'static>], join: u16) {
        let compiled = Arc::clone(&self.vm.compiled);
        let clean = compiled.program.joins.row_joins[join as usize]
            .clean
            .as_ref();
        let Some((clean, checks)) = clean.and_then(|clean| Some((clean, clean.other_checks?)))
        else {
            return;
        };
        let mark = self.vm.banks[1].mark();
        let is_clean = matches!(regs[clean.kept as usize], ValueRef::Bool(true))
            && self.call_routine(regs, checks).is_ok();
        self.vm.banks[1].rewind(mark);
        regs[clean.slot as usize] = ValueRef::Bool(is_clean);
    }

    /// `RowJoinPass`, in a loop that keeps the other side's rows: keep the one in `regs`, and jump to `next` if the
    /// loop does nothing else. If it gives false, the row has no room, and the loop stops.
    pub(super) fn row_join_pass(
        &mut self,
        regs: &mut [ValueRef<'static>],
        join: u16,
        next: u32,
    ) -> Result<bool> {
        let compiled = Arc::clone(&self.vm.compiled);
        let site = &compiled.program.joins.row_joins[join as usize];
        let (j, room) = (join as usize, self.vm.join_share);
        if self.vm.row_joins[j].running == Use::Mark {
            let mark = self.vm.banks[1].mark();
            let key = self.side_key(regs, site.other_key)?;
            self.vm.row_joins[j].mark(site, regs, key, room, &self.vm.banks[1])?;
            self.vm.banks[1].rewind(mark);
        } else {
            self.vm.row_joins[j].keep_row(site, regs, room);
        }
        let join = &mut self.vm.row_joins[j];
        if join.running != Use::Fill {
            self.vm.ip = next as usize;
            return Ok(!join.full);
        }
        if join.full {
            // The loop goes on for its own rows
            join.running = Use::Rows;
            join.forget_rows();
        }
        Ok(true)
    }

    /// Put the rows that are kept in the table. A key that fails gives no table: the nested loop raises the error
    /// where it belongs.
    fn fill_table(&mut self, regs: &mut [ValueRef<'static>], j: usize, site: &RowJoinSite) {
        let room = self.vm.join_share;
        for row in 0..self.vm.row_joins[j].len() {
            let mark = self.vm.banks[1].mark();
            self.vm.row_joins[j].load(site, row, regs);
            let key = self.side_key(regs, site.other_key);
            let join = &mut self.vm.row_joins[j];
            let put = key.and_then(|key| join.insert(site, row, key, room, &self.vm.banks[1]));
            self.vm.banks[1].rewind(mark);
            if put.is_err() {
                return join.give_up();
            }
            if join.full {
                return join.forget_rows();
            }
        }
        self.vm.row_joins[j].state = State::Table;
    }

    fn find_candidates(
        &mut self,
        regs: &mut [ValueRef<'static>],
        j: usize,
        site: &RowJoinSite,
    ) -> bool {
        let mark = self.vm.banks[1].mark();
        loop {
            match self.vm.row_joins[j].state {
                State::First => {
                    self.vm.row_joins[j].state = State::Build;
                    return false;
                }
                State::PerRow => return false,
                // The row before this one kept the other side's rows, unless they have no room
                State::Build if self.vm.row_joins[j].full => {
                    self.vm.row_joins[j].state = match self.later_rows_are_clean(regs, j, site) {
                        true => State::Batch,
                        false => State::PerRow,
                    };
                }
                State::Build if self.vm.row_joins[j].has_all => self.fill_table(regs, j, site),
                State::Build if self.vm.row_joins[j].running == Use::Fill => {
                    // Its loop stopped early, as this row's may. So a run of its own reads the other side
                    self.vm.row_joins[j].forget_rows();
                    match self.run_other(regs, j, site, Use::Build) {
                        Ran::Whole => self.vm.row_joins[j].has_all = true,
                        Ran::Full => self.vm.row_joins[j].forget_rows(),
                        Ran::Failed => self.vm.row_joins[j].give_up(),
                    }
                }
                State::Build if self.vm.batches[site.batch as usize].has_few() => {
                    self.vm.row_joins[j].state = State::PerRow;
                }
                State::Build => {
                    self.vm.row_joins[j].running = Use::Fill;
                    return false;
                }
                State::Table => {
                    let wanted = self.wanted(regs, site);
                    let started = self.vm.row_joins[j].start(wanted, mark, &self.vm.banks[1]);
                    self.vm.banks[1].rewind(mark);
                    if !site.later.is_empty() && started && !self.may_leave_out(regs, j, site) {
                        self.vm.row_joins[j].give_up();
                        return false;
                    }
                    return started;
                }
                State::Batch => {
                    let row = self.vm.batches[site.batch as usize].row();
                    if let Some(started) = self.vm.row_joins[j].start_batched(row, mark) {
                        return started;
                    }
                    self.ask_for_batch(regs, j, site, row);
                    self.vm.banks[1].rewind(mark);
                }
            }
        }
    }

    /// Find the candidates of the batch's rows, from `row` on, for as many as fit.
    fn ask_for_batch(
        &mut self,
        regs: &mut [ValueRef<'static>],
        j: usize,
        site: &RowJoinSite,
        row: usize,
    ) {
        let compiled = Arc::clone(&self.vm.compiled);
        let batch = site.batch as usize;
        let slots = &compiled.program.joins.batches[batch].regs;
        // A row that passes through is in the registers only
        let kept = self.vm.batches[batch].len();
        let room = self.vm.join_share;
        let mut most = self.vm.row_joins[j].most.unwrap_or(usize::MAX);
        loop {
            self.vm.row_joins[j].forget_rows();
            self.vm.row_joins[j].first = row;
            let mark = self.vm.banks[1].mark();
            for next in (row..kept.max(row + 1)).take(most) {
                if next > row {
                    self.vm.batches[batch].load(next, regs, slots);
                }
                let wanted = self.wanted(regs, site);
                let fits = self.vm.row_joins[j].ask(wanted, room, &self.vm.banks[1]);
                self.vm.banks[1].rewind(mark);
                if !fits {
                    break;
                }
            }
            if kept > 0 {
                self.vm.batches[batch].load(row, regs, slots);
            }
            let asked = self.vm.row_joins[j].asked();
            match self.run_other(regs, j, site, Use::Mark) {
                Ran::Whole => {
                    let most = self.vm.row_joins[j].most;
                    self.vm.row_joins[j].most = most.map(|most| most.saturating_mul(STEP));
                    return;
                }
                Ran::Full if asked > 1 => {
                    most = asked / STEP;
                    self.vm.row_joins[j].most = Some(most);
                }
                // The candidates of one row alone don't fit, and need not: they are used one by one
                Ran::Full => return self.vm.row_joins[j].give_up_first(),
                Ran::Failed => return self.vm.row_joins[j].give_up(),
            }
        }
    }

    /// Whether the row that `start` was called for has every row as a candidate, or may leave out the others.
    #[inline(never)]
    fn may_leave_out(
        &mut self,
        regs: &mut [ValueRef<'static>],
        j: usize,
        site: &RowJoinSite,
    ) -> bool {
        let join = &self.vm.row_joins[j];
        join.later_is_clean || !join.leaves_out() || self.later_rows_are_clean(regs, j, site)
    }

    /// Whether the conditions in front of the equality that read a later source raise no error for any of its rows.
    fn later_rows_are_clean(
        &mut self,
        regs: &mut [ValueRef<'static>],
        j: usize,
        site: &RowJoinSite,
    ) -> bool {
        let compiled = Arc::clone(&self.vm.compiled);
        let is_clean = site.later.iter().all(|&source| {
            let source = source as usize;
            self.vm.source_checks[source].unwrap_or_else(|| {
                let entry = compiled.program.joins.source_checks[source];
                let is_clean = matches!(self.run_apart(regs, entry, |_| false), Ran::Whole);
                self.vm.source_checks[source] = Some(is_clean);
                is_clean
            })
        });
        self.vm.row_joins[j].later_is_clean = is_clean;
        is_clean
    }

    /// The key of a row in `regs`.
    #[inline(always)]
    fn side_key(
        &mut self,
        regs: &mut [ValueRef<'static>],
        SideKey { entry, reg }: SideKey,
    ) -> Result<ValueRef<'static>> {
        match entry {
            Some(entry) => self.call_routine(regs, Routine { entry, result: reg }),
            None => Ok(regs[reg as usize]),
        }
    }

    /// What the kept side's row in `regs` looks for.
    #[inline(always)]
    fn wanted(
        &mut self,
        regs: &mut [ValueRef<'static>],
        site: &RowJoinSite,
    ) -> Question<Wanted<ValueRef<'static>>> {
        if let Some(slot) = site.after {
            if !matches!(regs[slot as usize], ValueRef::Bool(true)) {
                return Question::Unknown;
            }
        }
        let key = self.side_key(regs, site.kept_key);
        match key.and_then(|key| eqg_key(key, &self.vm.banks[1])) {
            Ok(key) if equals_nothing(&key) && !site.nulls_go_on => Question::Never,
            Ok(key) if is_absent(&key) => Question::Keys(Wanted::Every),
            Ok(key) => Question::Keys(Wanted::Key(to_static(key))),
            Err(_) => Question::Unknown,
        }
    }

    /// Read the other side.
    fn run_other(
        &mut self,
        regs: &mut [ValueRef<'static>],
        j: usize,
        site: &RowJoinSite,
        running: Use,
    ) -> Ran {
        self.vm.row_joins[j].running = running;
        self.vm.row_joins[j].full = false;
        let ran = self.run_apart(regs, site.entry, |vm| vm.row_joins[j].full);
        self.vm.row_joins[j].running = Use::Rows;
        ran
    }

    /// Run the pass at `entry`, whose scans must not free what the kept side's row reads.
    fn run_apart(
        &mut self,
        regs: &mut [ValueRef<'static>],
        entry: u32,
        is_full: impl FnOnce(&PartiQLVM) -> bool,
    ) -> Ran {
        let floor = self.vm.banks[1].mark();
        self.vm.scratch_floors.push(floor);
        let ran = self.run_or_undo(regs, entry, is_full);
        self.vm.scratch_floors.pop();
        self.vm.banks[1].rewind(floor);
        ran
    }
}

#[cfg(test)]
mod tests {
    use crate::plan::absent_fields::compile;
    use crate::{EvaluationMode, ExecutionContext, ExecutionResult, PartiQLVM};

    /// The plan holds each condition of a WHERE a fixed number of times, however many joins it has.
    #[test]
    fn a_plan_grows_by_sources_plus_conditions() {
        const SOURCES: usize = 40;
        const CONDITIONS: usize = 1_000;
        let query = |sources: usize, conditions: usize, reversed: bool| {
            let from: Vec<_> = (0..sources)
                .map(|i| format!("<<{{'k': {i}}}>> AS s{i}"))
                .collect();
            let mut equalities: Vec<_> = (1..sources)
                .map(|i| format!("s{}.k = s{i}.k", i - 1))
                .collect();
            if reversed {
                equalities.reverse();
            }
            let conditions = (0..conditions).map(|i| format!("s{}.k < 5", i % sources));
            let all: Vec<_> = conditions.chain(equalities).collect();
            format!(
                "SELECT 1 AS x FROM {} WHERE {}",
                from.join(", "),
                all.join(" AND ")
            )
        };
        for mode in [EvaluationMode::Permissive, EvaluationMode::Strict] {
            for reversed in [false, true] {
                let size = |sources, conditions| {
                    let (compiled, _) = compile(&query(sources, conditions, reversed), mode);
                    assert_eq!(compiled.program.joins.row_joins.len(), sources - 1);
                    compiled.program.insts.len()
                };
                let per_condition = |sources| {
                    (size(sources, 2 * CONDITIONS) - size(sources, CONDITIONS)) / CONDITIONS
                };
                let few = per_condition(2);
                assert!(
                    per_condition(SOURCES) <= 2 * few,
                    "{mode:?}, {reversed}, {few}"
                );
                let per_source = |sources: usize| {
                    (size(2 * sources, CONDITIONS) - size(sources, CONDITIONS)) / sources
                };
                let few = per_source(SOURCES / 4);
                assert!(
                    per_source(SOURCES) <= 2 * few,
                    "{mode:?}, {reversed}, {few}"
                );
            }
        }
    }

    /// A join that has no more numbers for its rows reads the other side again, also with no memory limit.
    #[test]
    fn a_join_without_row_numbers_left_runs_in_batches() {
        let table = |rows: i64, key: fn(i64) -> i64| {
            let rows: Vec<_> = (0..rows)
                .map(|i| match i % 5 {
                    0 => format!("{{'n': {i}, 'a': NULL}}"),
                    _ => format!("{{'n': {i}, 'a': {}}}", key(i)),
                })
                .collect();
            format!("<<{}>>", rows.join(", "))
        };
        // Key 0 has more rows than there are numbers, so its rows run the nested loop
        let other = table(400, |i| if i % 2 == 0 { 0 } else { i % 40 });
        let kept = table(250, |i| i % 45);
        for join in ["JOIN", "LEFT JOIN", "FULL JOIN"] {
            let run = |on: &str| {
                let query = format!(
                    "SELECT t.n AS t, r.n AS r FROM {kept} AS t {join} {other} AS r ON {on}"
                );
                let (compiled, _) = compile(&query, EvaluationMode::Permissive);
                let is_hash_join = !compiled.program.joins.row_joins.is_empty();
                let context = ExecutionContext::new().with_max_join_memory(usize::MAX);
                let mut vm = PartiQLVM::new(compiled, &context).expect("VM");
                let shape = vm.shape().row_shape().clone();
                let ExecutionResult::Query(mut rows) = vm.execute().expect("execute");
                let mut out = vec![];
                while let Some(row) = rows.next() {
                    let value = row.expect("a row").to_value(&shape).expect("a value");
                    out.push(format!("{value:?}"));
                }
                (is_hash_join, out)
            };
            // With a condition after it, a row with a NULL key gets a link for each row of the batch
            for after in ["", " AND r.n >= 0"] {
                let (is_hash_join, rows) = run(&format!("r.a = t.a{after}"));
                assert!(is_hash_join);
                assert_eq!(
                    (false, rows),
                    run(&format!("r.a <= t.a AND r.a >= t.a{after}"))
                );
            }
        }
    }
}
