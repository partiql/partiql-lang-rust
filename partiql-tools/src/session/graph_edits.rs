//! What an update of a kept property graph works with: which rows of a table changed ([`Edits`]),
//! and the units that each element took ([`Costs`]).

use std::collections::HashMap;
use std::ops::Range;

/// What became of the rows that a table had, or of its elements.
#[derive(Debug)]
pub(super) struct Edits {
    /// The changes, by position before, in order.
    pub(super) changed: Vec<(usize, Became)>,
    /// Everything from this position on is gone.
    pub(super) end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Became {
    /// It is there, with other values.
    Changed,
    Gone,
    /// This one is new and goes in front of what was at the position. A row never is: a changed row
    /// that had no element has one now.
    New,
}

/// A part of what became of a table's elements, by their positions in the table before.
pub(super) enum Step {
    Kept(Range<usize>),
    /// The next of the changed rows that are still there.
    Changed(usize),
    /// The next of them, which had no element.
    New,
    Gone(Range<usize>),
}

impl Edits {
    /// The steps through a table that had `count` rows, in order. `None` if they do not fit it.
    pub(super) fn steps(&self, count: usize) -> Option<impl Iterator<Item = Step> + '_> {
        // Where the next change can be
        let after = |(at, became): (usize, Became)| at + usize::from(became != Became::New);
        let ordered = (self.changed.windows(2)).all(|two| after(two[0]) <= two[1].0);
        let last = self.changed.last().map_or(0, |last| after(*last));
        if !ordered || last > self.end || self.end > count {
            return None;
        }
        let mut next = 0;
        let changed = self.changed.iter().flat_map(move |&(at, became)| {
            let kept = std::mem::replace(&mut next, after((at, became)))..at;
            let changed = match became {
                Became::Changed => Step::Changed(at),
                Became::Gone => Step::Gone(at..at + 1),
                Became::New => Step::New,
            };
            [Step::Kept(kept), changed]
        });
        let rest = [Step::Kept(last..self.end), Step::Gone(self.end..count)];
        let some = |step: &Step| match step {
            Step::Kept(rows) | Step::Gone(rows) => !rows.is_empty(),
            Step::Changed(_) | Step::New => true,
        };
        Some(changed.chain(rest).filter(some))
    }

    /// How many of the changes are `kind`.
    pub(super) fn count(&self, kind: Became) -> usize {
        let of_kind = |(_, became): &&(usize, Became)| *became == kind;
        self.changed.iter().filter(of_kind).count()
    }

    /// The positions of those with new values, in order.
    pub(super) fn with_new_values(&self) -> impl Iterator<Item = usize> + '_ {
        let changed = self.changed.iter().filter(|(_, b)| *b == Became::Changed);
        changed.map(|(at, _)| *at)
    }

    /// How many there are after the changes, but for those added at the end.
    pub(super) fn left(&self) -> usize {
        self.end + self.count(Became::New) - self.count(Became::Gone)
    }
}

/// The elements of the changed rows of a table, before the change.
pub(super) struct Before {
    /// For each changed row, how many elements the rows in front of it had, and whether it had one.
    pub(super) changed: Vec<(usize, bool)>,
    /// How many elements the rows before [`Edits::end`] had.
    end: usize,
}

impl Before {
    /// `edits` are those of the rows. `costs` is `None` if each row has an element.
    pub(super) fn new(edits: &Edits, costs: Option<&Costs>) -> Option<Self> {
        let (mut elements, mut next) = (0, 0);
        let mut pass = |to: usize| {
            elements += match costs {
                None => to.checked_sub(next)?,
                Some(costs) => costs.elements(next..to)?,
            };
            next = to;
            Some(elements)
        };
        let mut changed = Vec::with_capacity(edits.changed.len());
        for (at, _) in &edits.changed {
            let before = pass(*at)?;
            changed.push((before, pass(at + 1)? > before));
        }
        let end = pass(edits.end)?;
        Some(Before { changed, end })
    }

    /// `edits`, those of the rows, as those of the elements. `now` says for each changed row that
    /// is still there whether it has an element.
    pub(super) fn edits(
        &self,
        edits: &Edits,
        now: impl IntoIterator<Item = bool>,
    ) -> Option<Edits> {
        let mut now = now.into_iter();
        let mut changed = Vec::with_capacity(self.changed.len());
        for ((_, became), &(at, had)) in edits.changed.iter().zip(&self.changed) {
            let has = *became == Became::Changed && now.next()?;
            match (had, has) {
                (true, true) => changed.push((at, Became::Changed)),
                (true, false) => changed.push((at, Became::Gone)),
                (false, true) => changed.push((at, Became::New)),
                (false, false) => {}
            }
        }
        Some(Edits {
            changed,
            end: self.end,
        })
    }
}

const RECENT: usize = 32;

/// The second of a row's pair in [`Costs`] if the row has no element. No row that has one needs so
/// much.
const NO_ELEMENT: u32 = u32::MAX;

/// For each row of a table, the units that it took and those that had to be left at it. Most rows
/// share a few such pairs, so a row takes one byte. It takes two if there are more than 256 pairs,
/// and four past 65,536. A row without an element has [`NO_ELEMENT`].
#[derive(Debug, Default, Clone)]
pub(super) struct Costs {
    pairs: Vec<[u32; 2]>,
    /// Where each pair is in `pairs`.
    places: HashMap<[u32; 2], u32>,
    /// The places of pairs that were just seen, by a hash of the pair.
    recent: [u32; RECENT],
    /// The low byte of the place of each row's pair.
    low: Vec<u8>,
    /// The second byte, once one is not zero.
    high: Vec<u8>,
    /// The two bytes above, once one is not zero.
    top: Vec<u16>,
}

impl Costs {
    pub(super) fn with_capacity(n: usize) -> Self {
        Costs {
            low: Vec::with_capacity(n),
            ..Costs::default()
        }
    }

    fn place(&mut self, pair: [u32; 2]) -> Option<u32> {
        // Most elements have a pair that was just seen, which is found faster without the map
        let recent = pair[0].wrapping_mul(31).wrapping_add(pair[1]) as usize % RECENT;
        let place = self.recent[recent];
        if self.pairs.get(place as usize) == Some(&pair) {
            return Some(place);
        }
        let place = match self.places.get(&pair) {
            Some(place) => *place,
            None => self.add_pair(pair)?,
        };
        self.recent[recent] = place;
        Some(place)
    }

    fn add_pair(&mut self, pair: [u32; 2]) -> Option<u32> {
        let place = u32::try_from(self.pairs.len()).ok()?;
        self.pairs.push(pair);
        self.places.insert(pair, place);
        Some(place)
    }

    fn set(&mut self, at: usize, place: u32) {
        let [low, high, ..] = place.to_le_bytes();
        let top = (place >> 16) as u16;
        self.low[at] = low;
        if high > 0 && self.high.is_empty() {
            self.high = vec![0; self.low.len()];
        }
        if let Some(place) = self.high.get_mut(at) {
            *place = high;
        }
        if top > 0 && self.top.is_empty() {
            self.top = vec![0; self.low.len()];
        }
        if let Some(place) = self.top.get_mut(at) {
            *place = top;
        }
    }

    fn push_place(&mut self, place: u32) {
        self.low.push(0);
        if !self.high.is_empty() {
            self.high.push(0);
        }
        if !self.top.is_empty() {
            self.top.push(0);
        }
        self.set(self.low.len() - 1, place);
    }

    /// Adds a row with an element. `None` if its units do not fit. A row would need more than 4 GiB
    /// for that, which the file cannot store.
    pub(super) fn push(&mut self, units: usize, needed: usize) -> Option<()> {
        let needed = u32::try_from(needed).ok().filter(|n| *n != NO_ELEMENT)?;
        self.push_pair([u32::try_from(units).ok()?, needed])
    }

    /// Adds a row without an element, as [`Self::push`] adds one with it.
    pub(super) fn push_without(&mut self, units: usize) -> Option<()> {
        self.push_pair([u32::try_from(units).ok()?, NO_ELEMENT])
    }

    fn push_pair(&mut self, pair: [u32; 2]) -> Option<()> {
        let place = self.place(pair)?;
        self.push_place(place);
        Some(())
    }

    /// Adds the rows of `more`. `None` as in [`Self::push`].
    pub(super) fn append(&mut self, more: &Costs) -> Option<()> {
        let places = more.pairs.iter().map(|pair| self.place(*pair));
        let places = places.collect::<Option<Vec<u32>>>()?;
        if self.pairs.len() <= 1 << 8 {
            let place = |low: &u8| places[usize::from(*low)].to_le_bytes()[0];
            self.low.extend(more.low.iter().map(place));
            return Some(());
        }
        for at in 0..more.low.len() {
            self.push_place(places[more.place_at(at)? as usize]);
        }
        Some(())
    }

    fn place_at(&self, at: usize) -> Option<u32> {
        let high = self.high.get(at).copied().unwrap_or(0);
        let top = self.top.get(at).copied().unwrap_or(0);
        let low = u16::from_le_bytes([*self.low.get(at)?, high]);
        Some(u32::from(top) << 16 | u32::from(low))
    }

    /// Whether each of `rows` has an element.
    pub(super) fn has_elements(
        &self,
        rows: Range<usize>,
    ) -> impl Iterator<Item = Option<bool>> + '_ {
        rows.map(|at| {
            let [_, needed] = self.pairs.get(self.place_at(at)? as usize)?;
            Some(*needed != NO_ELEMENT)
        })
    }

    /// How many of `rows` have an element.
    pub(super) fn elements(&self, rows: Range<usize>) -> Option<usize> {
        let mut elements = 0;
        for has in self.has_elements(rows) {
            elements += usize::from(has?);
        }
        Some(elements)
    }

    /// The units of the row at `at`.
    pub(super) fn units(&self, at: usize) -> Option<usize> {
        let [units, _] = self.pairs.get(self.place_at(at)? as usize)?;
        Some(*units as usize)
    }

    /// Follows `edits`, those of the rows, where `changed` has the changed ones that are still
    /// there. `None` as in
    /// [`Self::push`], or if they do not fit.
    pub(super) fn edit<'a>(
        &mut self,
        edits: &Edits,
        changed: impl Iterator<Item = &'a Costs>,
    ) -> Option<()> {
        let mut new = Costs::default();
        for part in changed {
            new.append(part)?;
        }
        let places = new.pairs.iter().map(|pair| self.place(*pair));
        let places = places.collect::<Option<Vec<u32>>>()?;
        let (mut next, mut to) = (0, 0);
        for step in edits.steps(self.low.len())? {
            match step {
                Step::Kept(rows) => {
                    let n = rows.len();
                    if rows.start != to {
                        self.low.copy_within(rows.clone(), to);
                        if !self.high.is_empty() {
                            self.high.copy_within(rows.clone(), to);
                        }
                        if !self.top.is_empty() {
                            self.top.copy_within(rows, to);
                        }
                    }
                    to += n;
                }
                Step::Changed(_) | Step::New => {
                    self.set(to, places[new.place_at(next)? as usize]);
                    next += 1;
                    to += 1;
                }
                Step::Gone(_) => {}
            }
        }
        self.low.truncate(to);
        self.high.truncate(to);
        self.top.truncate(to);
        Some(())
    }

    /// The units of all rows, and those that had to be left at the first.
    pub(super) fn total(&self) -> Option<(usize, usize)> {
        let (mut units, mut needed) = (0, 0);
        for at in 0..self.low.len() {
            let [of_this, left] = self.pairs.get(self.place_at(at)? as usize)?;
            if *left != NO_ELEMENT {
                needed = needed.max(units + *left as usize);
            }
            units += *of_this as usize;
        }
        Some((units, needed))
    }

    /// The memory that it takes.
    pub(super) fn heap_bytes(&self) -> usize {
        // A pair is in the list and in the map, whose slots are half full or more
        let pairs = self.pairs.capacity() * (size_of::<[u32; 2]>() + 2 * size_of::<[u32; 4]>());
        pairs + self.low.capacity() + self.high.capacity() + 2 * self.top.capacity()
    }

    /// Every row's pair.
    #[cfg(test)]
    pub(super) fn all(&self) -> Vec<[u32; 2]> {
        let places = (0..self.low.len()).filter_map(|at| self.place_at(at));
        places.map(|place| self.pairs[place as usize]).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pairs of the elements stay as in a plain list, with few pairs and with more than one
    /// and two bytes can tell apart.
    #[test]
    fn costs_follow_edits_as_a_list_does() {
        for (kinds, n) in [(3, 2000), (1000, 2000), (100_003, 150_000)] {
            let pair = |i: usize| [(i * 7 % kinds) as u32, (i % 2) as u32];
            let costs = |of: &[[u32; 2]]| {
                let mut costs = Costs::with_capacity(of.len());
                for [units, needed] in of {
                    assert!(costs.push(*units as usize, *needed as usize).is_some());
                }
                costs
            };
            let mut list: Vec<_> = (0..n).map(pair).collect();
            let mut all = costs(&list[..n - 500]);
            assert!(all.append(&costs(&list[n - 500..])).is_some());
            assert_eq!(all.all(), list);

            let edits = Edits {
                changed: vec![
                    (0, Became::Changed),
                    (5, Became::Gone),
                    (6, Became::Changed),
                    (1000, Became::Gone),
                    (n - 200, Became::Changed),
                ],
                end: n - 100,
            };
            let new = [[9000, 1], [1, 1], [9001, 9002]];
            assert!(all
                .edit(&edits, [costs(&new[..1]), costs(&new[1..])].iter())
                .is_some());
            (list[0], list[6], list[n - 200]) = (new[0], new[1], new[2]);
            list.truncate(n - 100);
            list.remove(1000);
            list.remove(5);
            assert_eq!(all.all(), list);
            assert_eq!(all.units(0), Some(9000));

            let mut units = 0;
            let left = list.iter().map(|[of_this, left]| {
                units += *of_this as usize;
                units - *of_this as usize + *left as usize
            });
            let needed = left.max();
            assert_eq!(all.total(), Some((units, needed.unwrap_or(0))));
        }
    }

    #[test]
    fn costs_of_a_row_that_cannot_be_are_refused() {
        assert!(Costs::default().push((1 << 32) - 1, 0).is_some());
        assert!(Costs::default().push(1 << 32, 0).is_none());
    }

    #[test]
    fn edits_that_do_not_fit_are_refused() {
        let fits = |changed: &[usize], end| {
            let changed = changed.iter().map(|at| (*at, Became::Changed)).collect();
            Edits { changed, end }.steps(5).is_some()
        };
        assert!(fits(&[], 5) && fits(&[], 0) && fits(&[0, 4], 5));
        assert!(!fits(&[1, 1], 5) && !fits(&[2, 1], 5) && !fits(&[4], 4) && !fits(&[], 6));
    }

    /// The changes of the elements, made on a list of the rows that have one, give the rows that
    /// have one after the changes of the rows.
    #[test]
    fn edits_of_elements_follow_those_of_rows() {
        let mut state = 5u64;
        let mut random = move |n: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) % n
        };
        for round in 0..2000 {
            let n = random(12) as usize;
            // Each row's number, and whether it has an element
            let rows: Vec<(usize, bool)> = (0..n).map(|i| (i, random(3) > 0)).collect();
            let mut costs = Costs::default();
            for (_, has) in &rows {
                let pushed = match has {
                    true => costs.push(1, 1),
                    false => costs.push_without(1),
                };
                assert!(pushed.is_some());
            }
            let end = n - (random(3) as usize).min(n);
            let mut changed = vec![];
            for at in 0..end {
                match random(9) {
                    0 | 1 => changed.push((at, Became::Changed)),
                    2 => changed.push((at, Became::Gone)),
                    _ => {}
                }
            }
            let there = changed.iter().filter(|(_, b)| *b == Became::Changed);
            let there: Vec<usize> = there.map(|(at, _)| *at).collect();
            let now: Vec<bool> = there.iter().map(|_| random(2) == 0).collect();

            // A changed row has its number and 100 more
            let mut expected = Vec::new();
            let mut now_has = now.iter();
            for (at, had) in &rows[..end] {
                match changed.iter().find(|(changed, _)| changed == at) {
                    None if *had => expected.push(*at),
                    Some((_, Became::Changed)) if *now_has.next().unwrap() => {
                        expected.push(at + 100);
                    }
                    _ => {}
                }
            }
            let edits = Edits { changed, end };
            let places = Before::new(&edits, Some(&costs)).unwrap();
            let of_elements = places.edits(&edits, now.iter().copied()).unwrap();
            let elements: Vec<_> = rows.iter().filter(|(_, has)| *has).collect();
            let mut new = there.iter().zip(&now).filter(|(_, has)| **has);
            let mut found = Vec::new();
            for step in of_elements.steps(elements.len()).unwrap() {
                match step {
                    Step::Kept(kept) => found.extend(elements[kept].iter().map(|(at, _)| *at)),
                    Step::Changed(at) => {
                        let (row, _) = new.next().unwrap();
                        assert_eq!(elements[at].0, *row, "round {round}");
                        found.push(row + 100);
                    }
                    Step::New => found.push(new.next().unwrap().0 + 100),
                    Step::Gone(_) => {}
                }
            }
            assert_eq!(found, expected, "round {round}");
            assert_eq!(of_elements.left(), expected.len(), "round {round}");
        }
    }
}
