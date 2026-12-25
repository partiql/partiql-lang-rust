//! Running the hash joins of a FROM clause (see [`crate::row_join`]): `RowJoinStart`.
//!
//! As for the other hash joins, a run that fails is undone, and the join is then a nested loop, which
//! raises the error where it belongs.

use super::graph_run::to_static;
use super::join_run::Ran;
use super::QueryIterator;
use crate::compare::eqg_key;
use crate::hash_join::{equals_nothing, is_absent, Question, State, Use};
use crate::row_join::{RowJoinSite, Wanted};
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
        let j = join as usize;
        let mark = self.vm.banks[1].mark();
        loop {
            match self.vm.row_joins[j].state {
                State::First => {
                    self.vm.row_joins[j].state = State::Build;
                    return false;
                }
                State::PerRow => return false,
                State::Build if self.vm.batches[site.batch as usize].has_few() => {
                    self.vm.row_joins[j].state = State::PerRow;
                }
                State::Build => {
                    self.vm.row_joins[j].forget_rows();
                    self.vm.row_joins[j].state = match self.run_other(regs, j, site, Use::Build) {
                        Ran::Whole => State::Table,
                        Ran::Full => State::Batch,
                        Ran::Failed => State::PerRow,
                    };
                    if self.vm.row_joins[j].state != State::Table {
                        self.vm.row_joins[j].forget_rows();
                    }
                }
                State::Table => {
                    let wanted = self.wanted(regs, site);
                    let started = self.vm.row_joins[j].start(wanted, mark, &self.vm.banks[1]);
                    self.vm.banks[1].rewind(mark);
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
                Ran::Failed => {
                    self.vm.row_joins[j].state = State::PerRow;
                    return self.vm.row_joins[j].forget_rows();
                }
            }
        }
    }

    /// What the kept side's row in `regs` looks for.
    fn wanted(
        &mut self,
        regs: &mut [ValueRef<'static>],
        site: &RowJoinSite,
    ) -> Question<Wanted<ValueRef<'static>>> {
        let key = self.call_routine(regs, site.key);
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
        // The pass's scans must not free what the kept side's row reads
        let floor = self.vm.banks[1].mark();
        self.vm.scratch_floors.push(floor);
        let ran = self.run_or_undo(regs, site.entry, |vm| vm.row_joins[j].full);
        self.vm.scratch_floors.pop();
        self.vm.banks[1].rewind(floor);
        self.vm.row_joins[j].running = Use::Rows;
        ran
    }
}

#[cfg(test)]
mod tests {
    use crate::lower_ir::MOST_WHERE_CONDITIONS;
    use crate::plan::absent_fields::compile;
    use crate::{EvaluationMode, ExecutionContext, ExecutionResult, PartiQLVM};

    /// The joins of a WHERE look at a limited number of conditions in all. Those past it are nested loops, whose
    /// code does not repeat the conditions.
    #[test]
    fn many_sources_and_conditions_share_a_limit() {
        const SOURCES: usize = 60;
        const CONDITIONS: usize = 4_000;
        let sources: String = (0..SOURCES)
            .map(|i| format!("<<{{'k': {i}}}>> AS s{i}, "))
            .collect();
        let equalities: String = (1..SOURCES)
            .map(|i| format!(" AND s{}.k = s{i}.k", i - 1))
            .collect();
        let query = |conditions: usize| {
            let first = vec!["s0.k < 5"; conditions].join(" AND ");
            let from = sources.trim_end_matches(", ");
            format!("SELECT 1 AS x FROM {from} WHERE {first}{equalities}")
        };
        let joins = |query: &str| {
            let (compiled, _) = compile(query, EvaluationMode::Permissive);
            compiled.program.joins.row_joins.len()
        };
        assert_eq!(joins(&query(1)), SOURCES - 1);
        assert_eq!(
            joins(&query(CONDITIONS)),
            MOST_WHERE_CONDITIONS / CONDITIONS
        );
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
