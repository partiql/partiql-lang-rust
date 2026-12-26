//! Hash joins of a FROM clause: what a join with an equality in its ON keeps, so that it reads one
//! side a few times rather than once per row of the other. `plan::row_join_run` runs them.
//!
//! The *kept* side gives the outer loop, and the *other* side is read for each of its rows. The first row runs
//! the nested loop. So does the second, and that loop keeps the other side's rows as it reads them. The third
//! puts them in a table by their keys. So a query that stops before has read no row twice and made no table. If
//! the second row's loop stops before its end, as a FULL JOIN's does at a match, the third row reads the other
//! side. Once the rows pass the join's share of the memory limit, a
//! [`RowBatch`](crate::hash_join::RowBatch) keeps rows of the kept side instead, and one run of the other side
//! finds the matches of all of them.
//!
//! A *candidate* is a row of the other side for which the join evaluates the whole ON. The keys only leave
//! out rows for which the ON is not true and raises no error, so the rows, their order and the errors are
//! those of a nested loop. An equality with a NULL does not end an `AND`, so if the ON has a condition after
//! it, a row with a NULL key is a candidate for every row.
//!
//! For `FROM t, s WHERE t.a = s.a`, the WHERE takes the place of the ON. If there are more sources, the joins
//! before the last look for an equality in it too, and the last one evaluates it.
//!
//! A FULL JOIN is two of these: a LEFT JOIN, then a pass that keeps the right side and drops the rows that
//! have a match.

use crate::arena::{Arena, ArenaMark, SlotId};
use crate::compare;
use crate::error::Result;
use crate::graph_match::Routine;
use crate::hash_join::{equals_nothing, is_absent, KeyTable, Question, Rows, State, Use};
use crate::value::ValueRef;

/// What a link costs: a vector allocates ahead.
const LINK_COST: usize = 2 * size_of::<Link>();

/// How many rows, and how many links, a join numbers with a `u32`. A run stops there as if they had no room. It is
/// small in the unit tests, so that they get there.
const MOST_NUMBERS: usize = if cfg!(test) { 100 } else { u32::MAX as usize };

/// The number of the next row or link, after `count` of them. The caller stops at [`MOST_NUMBERS`]: `keep_other`
/// and `ask` check their rows, and each link of `matches`. `by_key` has no more links than there are rows.
fn next_number(count: usize) -> u32 {
    debug_assert!(count < MOST_NUMBERS, "no numbers left");
    count as u32
}

/// One join of a FROM clause.
#[derive(Debug, Clone)]
pub(crate) struct RowJoinSite {
    /// The loop over the other side with a `RowJoinPass` for each row.
    pub(crate) entry: u32,
    /// The key of the kept side's row, and that of the other side's.
    pub(crate) kept_key: SideKey,
    pub(crate) other_key: SideKey,
    /// The registers of a row of the other side.
    pub(crate) regs: Vec<SlotId>,
    /// The batch that gives the kept side's rows.
    pub(crate) batch: u16,
    /// The ON has conditions after the equality, which a NULL key does not skip.
    pub(crate) nulls_go_on: bool,
    /// For a later join that takes over the conditions of this one.
    pub(crate) clean: Option<Clean>,
    /// The [`Clean::slot`] of the join whose conditions this one takes over.
    pub(crate) after: Option<SlotId>,
    /// The passes over later sources that must raise no error. They run when the join first leaves out a pair, for
    /// which a nested loop would read those sources too.
    pub(crate) later: Vec<u16>,
}

/// The key of a side's row.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SideKey {
    /// Evaluates it into `reg`. The conditions before the equality that read only this side run first, for their errors
    /// alone. A key that is a column has nothing to evaluate, but in strict mode its row may not have it.
    pub(crate) entry: Option<u32>,
    pub(crate) reg: SlotId,
}

/// Whether the conditions in front of a join's equality raise no error for a row that it gives. A row for which one
/// does runs the nested loop of the next join, so that the WHERE meets all its rows.
#[derive(Debug, Clone)]
pub(crate) struct Clean {
    /// The register that says it of the kept side's row.
    pub(crate) kept: SlotId,
    /// The register that says it of the joined row. It is `kept` without `other_checks`.
    pub(crate) slot: SlotId,
    /// Evaluates the conditions that read only the other side's row.
    pub(crate) other_checks: Option<Routine>,
}

/// What the kept side's row looks for.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Wanted<K> {
    /// The rows with this key.
    Key(K),
    /// Every row: its key is NULL or MISSING.
    Every,
}

/// The candidates left for a row of the kept side.
#[derive(Debug, Clone, Copy, Default)]
struct Candidates {
    /// The next in a list.
    link: Option<u32>,
    /// The next of the rows with a NULL key, as a position in `nulls`, or if `every` of all rows.
    next: usize,
    every: bool,
    /// Where the scratch bank was before the ON was evaluated.
    scratch: ArenaMark,
}

/// One join's state.
#[derive(Debug, Default)]
pub(crate) struct RowJoin {
    pub(crate) state: State,
    pub(crate) running: Use,
    /// What a run keeps had no room.
    pub(crate) full: bool,
    keys: KeyTable,
    /// Rows of the other side.
    rows: Rows,
    /// How many rows of the other side a run has read.
    read: usize,
    /// `rows` has all of them, and none is in the table yet.
    pub(crate) has_all: bool,
    /// The passes of [`RowJoinSite::later`] raised no error.
    pub(crate) later_is_clean: bool,
    /// By the position of a key: the rows of the other side that have it, or while the state is
    /// [`State::Batch`] those of the batch.
    by_key: Lists,
    /// The rows that are candidates for every row of the side whose rows are not in `by_key`.
    nulls: Vec<u32>,
    /// In [`State::Batch`], the candidates of each row of the batch, from row `first` on.
    matches: Lists,
    asked: Vec<Question<Wanted<u32>>>,
    pub(crate) first: usize,
    /// How many rows of the batch a run may look for, once the candidates of more did not fit.
    pub(crate) most: Option<usize>,
    left: Candidates,
}

impl RowJoin {
    /// The kept side starts again.
    pub(crate) fn restart(&mut self) {
        self.forget_rows();
        self.state = State::First;
        // The loop that filled the table may have stopped early
        self.running = Use::Rows;
        self.full = false;
        self.later_is_clean = false;
        self.most = None;
    }

    /// How many rows are kept.
    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    /// Put row `row` in `regs`.
    pub(crate) fn load(&self, site: &RowJoinSite, row: usize, regs: &mut [ValueRef<'static>]) {
        self.rows.load(row, regs, &site.regs);
    }

    /// All rows run the nested loop from here on.
    pub(crate) fn give_up(&mut self) {
        self.forget_rows();
        self.state = State::PerRow;
        self.running = Use::Rows;
    }

    /// Forget all rows and keys.
    pub(crate) fn forget_rows(&mut self) {
        self.keys.clear();
        self.rows.clear();
        self.read = 0;
        self.has_all = false;
        self.by_key.clear();
        self.nulls.clear();
        self.matches.clear();
        self.asked.clear();
        self.first = 0;
    }

    fn used(&self) -> usize {
        let links = self.by_key.links.len() + self.matches.links.len() + self.nulls.len();
        self.keys
            .used()
            .saturating_add(self.rows.used())
            .saturating_add(links.saturating_mul(LINK_COST))
    }

    /// Keep the row of the other side in `regs`, to go in the table later.
    pub(crate) fn keep_row(&mut self, site: &RowJoinSite, regs: &[ValueRef<'static>], room: usize) {
        self.read += 1;
        self.full = self.rows.len() >= MOST_NUMBERS || !self.rows.push(regs, &site.regs, room);
        if self.full && self.running == Use::Fill {
            // The loop goes on for its own rows
            self.running = Use::Rows;
            self.forget_rows();
        }
    }

    /// Put row `row` of those kept in the table by its key `key`.
    pub(crate) fn insert(
        &mut self,
        site: &RowJoinSite,
        row: usize,
        key: ValueRef<'_>,
        room: usize,
        scratch: &Arena,
    ) -> Result<()> {
        let key = compare::eqg_key(key, scratch)?;
        if equals_nothing(&key) && !site.nulls_go_on {
            return Ok(());
        }
        let row = next_number(row);
        if is_absent(&key) {
            self.nulls.push(row);
        } else if let Some(at) = self.keys.insert(key, room, scratch)? {
            self.by_key.add(at as usize, row);
        } else {
            self.full = true;
        }
        self.full |= self.used() > room;
        Ok(())
    }

    /// Keep the row of the other side in `regs`, whose key is `key`, if a row of the batch wants it.
    pub(crate) fn mark(
        &mut self,
        site: &RowJoinSite,
        regs: &[ValueRef<'static>],
        key: ValueRef<'_>,
        room: usize,
        scratch: &Arena,
    ) -> Result<()> {
        let key = compare::eqg_key(key, scratch)?;
        if equals_nothing(&key) && !site.nulls_go_on {
            return Ok(());
        }
        if self.rows.len() >= MOST_NUMBERS {
            self.full = true;
            return Ok(());
        }
        let row = next_number(self.rows.len());
        let before = self.matches.links.len();
        // One row can match every row of the batch, so each link needs the check
        let mut add = |at: usize| {
            let has_number = self.matches.links.len() < MOST_NUMBERS;
            if has_number {
                self.matches.add(at, row);
            }
            has_number
        };
        let mut all = true;
        if is_absent(&key) {
            let wants = |asked: &Question<_>| matches!(asked, Question::Keys(_));
            let mut asked = self.asked.iter().enumerate();
            all = asked.all(|(at, asked)| !wants(asked) || add(at));
        } else {
            if let Some(at) = self.keys.find(key, scratch)? {
                let mut next = self.by_key.first(at as usize);
                while let (true, Some(link)) = (all, next) {
                    let Link { item, after } = self.by_key.links[link as usize];
                    all = add(item as usize);
                    next = after;
                }
            }
            all = all && self.nulls.iter().all(|&at| add(at as usize));
        }
        if !all {
            self.full = true;
        } else if self.matches.links.len() > before {
            self.full = !self.rows.push(regs, &site.regs, room) || self.used() > room;
        }
        Ok(())
    }

    /// The loop over the other side is at its end: whether it also joined the rows.
    pub(crate) fn end_loop(&mut self) -> bool {
        if self.running == Use::Fill {
            self.running = Use::Rows;
            self.has_all = true;
        }
        self.running == Use::Rows
    }

    /// Have the next run look for what row `first + asked.len()` of the batch wants. Whether it fits.
    pub(crate) fn ask(
        &mut self,
        question: Question<Wanted<ValueRef<'_>>>,
        room: usize,
        scratch: &Arena,
    ) -> bool {
        let count = self.asked.len();
        if count >= MOST_NUMBERS || (count > 0 && self.used() > room) {
            return false;
        }
        let row = next_number(count);
        self.asked.push(match question {
            Question::Keys(Wanted::Key(key)) => match self.keys.insert(key, usize::MAX, scratch) {
                Ok(Some(at)) => {
                    self.by_key.add(at as usize, row);
                    Question::Keys(Wanted::Key(at))
                }
                _ => Question::Unknown,
            },
            Question::Keys(Wanted::Every) => {
                self.nulls.push(row);
                Question::Keys(Wanted::Every)
            }
            Question::Never => Question::Never,
            Question::Unknown => Question::Unknown,
        });
        true
    }

    /// How many rows of the batch the last run looked for.
    pub(crate) fn asked(&self) -> usize {
        self.asked.len()
    }

    /// The next rows of the batch run the nested loop, or are asked for again.
    pub(crate) fn give_up_first(&mut self) {
        let first = self.first;
        self.forget_rows();
        self.first = first;
        self.asked.push(Question::Unknown);
    }

    /// Start giving the candidates of row `row` of the batch: whether they were found, or `None` if the row
    /// was not asked for.
    pub(crate) fn start_batched(&mut self, row: usize, scratch: ArenaMark) -> Option<bool> {
        let at = row.checked_sub(self.first)?;
        let link = match self.asked.get(at)? {
            Question::Unknown => return Some(false),
            Question::Never => None,
            Question::Keys(_) => self.matches.first(at),
        };
        self.left = Candidates {
            link,
            // `nulls` are rows of the batch here, and `matches` has their candidates
            next: self.nulls.len(),
            every: false,
            scratch,
        };
        Some(true)
    }

    /// Start giving the candidates for a row that wants `question`: whether they are known.
    pub(crate) fn start(
        &mut self,
        question: Question<Wanted<ValueRef<'_>>>,
        mark: ArenaMark,
        scratch: &Arena,
    ) -> bool {
        self.left = match question {
            Question::Keys(Wanted::Key(key)) => match self.keys.find(key, scratch) {
                Ok(at) => Candidates {
                    link: at.and_then(|at| self.by_key.first(at as usize)),
                    ..Candidates::default()
                },
                Err(_) => return false,
            },
            Question::Keys(Wanted::Every) => Candidates {
                every: true,
                ..Candidates::default()
            },
            Question::Never => Candidates {
                next: self.nulls.len(),
                ..Candidates::default()
            },
            Question::Unknown => return false,
        };
        self.left.scratch = mark;
        true
    }

    /// Whether the table has a row of the other side that is no candidate for the row that `start` was called for.
    pub(crate) fn leaves_out(&self) -> bool {
        let mut count = if self.left.every {
            self.rows.len()
        } else {
            self.nulls.len() - self.left.next
        };
        let mut next = self.left.link;
        while let Some(link) = next {
            count += 1;
            next = self.by_key.links[link as usize].after;
        }
        count < self.read
    }

    /// Put the next candidate in `regs`, if there is one. They come in the order of the other side.
    pub(crate) fn next(
        &mut self,
        site: &RowJoinSite,
        regs: &mut [ValueRef<'static>],
    ) -> Option<ArenaMark> {
        let left = &self.left;
        let row = if left.every {
            (left.next < self.rows.len()).then_some(left.next)
        } else {
            let linked = left.link.map(|link| self.by_key_or_matches(link));
            let null = self.nulls.get(left.next).copied();
            match (linked, null) {
                (Some(link), null) if null.is_none_or(|null| link.item < null) => {
                    self.left.link = link.after;
                    self.rows.load(link.item as usize, regs, &site.regs);
                    return Some(self.left.scratch);
                }
                (_, null) => null.map(|row| row as usize),
            }
        }?;
        self.left.next += 1;
        self.rows.load(row, regs, &site.regs);
        Some(self.left.scratch)
    }

    fn by_key_or_matches(&self, link: u32) -> Link {
        match self.state {
            State::Batch => self.matches.links[link as usize],
            _ => self.by_key.links[link as usize],
        }
    }
}

/// Lists of row numbers, each in the order its rows were added.
#[derive(Debug, Default)]
struct Lists {
    /// The first and last link of each list.
    ends: Vec<Option<(u32, u32)>>,
    links: Vec<Link>,
}

#[derive(Debug, Clone, Copy)]
struct Link {
    item: u32,
    after: Option<u32>,
}

impl Lists {
    fn clear(&mut self) {
        self.ends.clear();
        self.links.clear();
    }

    fn first(&self, list: usize) -> Option<u32> {
        self.ends
            .get(list)
            .copied()
            .flatten()
            .map(|(first, _)| first)
    }

    fn add(&mut self, list: usize, item: u32) {
        let at = next_number(self.links.len());
        self.links.push(Link { item, after: None });
        if self.ends.len() <= list {
            self.ends.resize(list + 1, None);
        }
        self.ends[list] = Some(match self.ends[list] {
            Some((first, last)) => {
                self.links[last as usize].after = Some(at);
                (first, at)
            }
            None => (at, at),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_join_stops_keeping_rows_at_its_room() {
        const ROOM: usize = 1 << 12;
        let site = RowJoinSite {
            entry: 0,
            kept_key: SideKey {
                entry: None,
                reg: 0,
            },
            other_key: SideKey {
                entry: None,
                reg: 1,
            },
            regs: vec![1],
            batch: 0,
            nulls_go_on: false,
            clean: None,
            after: None,
            later: vec![],
        };
        let regs = [ValueRef::Null, ValueRef::Str("a value of some length")];
        let mut join = RowJoin {
            running: Use::Fill,
            ..RowJoin::default()
        };
        let mut kept = 0;
        while !join.full {
            assert!(join.used() <= ROOM);
            kept = join.len();
            join.keep_row(&site, &regs, ROOM);
        }
        assert!(kept > 10 && kept < MOST_NUMBERS, "{kept} rows");
        assert!(
            join.used() == 0 && join.running == Use::Rows,
            "it lets the rows go"
        );
    }
}
