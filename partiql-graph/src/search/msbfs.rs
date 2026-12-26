//! The multi-source breadth-first search of a selective path pattern: the fast path for
//! `ANY`, `ANY SHORTEST` and `ALL SHORTEST` when a partial path's future depends only on its
//! state.
//!
//! A state is a vertex, a place in the program at an edge step or at `End`, and the counts of
//! the open quantifiers, an unbounded one counted only up to its lower bound, so that a source reached again after a cycle is told apart from the source itself while the lower bound matters. Up to 512
//! sources run together, one lane each, as bits of a [`LaneMask`]. Each level expands a state
//! once for all of its lanes. A lane keeps, for each state it reaches, its parents at the
//! first level it reaches it: the smallest one for `ANY`, every one for `ALL SHORTEST`. The
//! frontier is sorted by state, so a lane's choice among tied parents does not depend on the
//! other lanes of its batch.
//!
//! When the query reads only the two ends of each path, a lane keeps no parents and no path is
//! rebuilt.
//!
//! The state, parents and finished lanes of a batch are one owned [`Batch`], so batches could
//! run on other threads. Work is charged per lane: what a search from that source alone would
//! read, so the budget does not depend on how sources are batched.
//!
//! One source and one target can be searched from both ends instead: see [`meet`]. That search
//! is charged for what it reads itself, so a pair can cost less than it does in a batch.

use super::{Op, PathProgram, HEAD};
use crate::engine::{GraphEngine, Stop};
use crate::plan::{DirectionFilter, PathMode, SearchKind, SearchPrefix, ValueFilter};
use crate::result::{PathPatternNodes, Slot};
use crate::types::GraphTypes;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use std::cmp::Ordering;
use std::hash::Hash;
use std::ops::Range;

use meet::Meet;

mod meet;

/// The most sources a batch runs together.
pub(super) const LANES: usize = 512;

/// The most sources a batch with a one-word mask runs.
const NARROW_LANES: usize = u64::BITS as usize;

/// A set of lanes.
pub(super) trait LaneMask: Copy + Eq + Default {
    fn bit(lane: usize) -> Self;
    fn or(self, other: Self) -> Self;
    fn and_not(self, other: Self) -> Self;
    fn and(self, other: Self) -> Self;
    fn is_empty(&self) -> bool;
    fn count(&self) -> usize;
    /// Each lane in the set, in order.
    fn lanes(&self) -> SmallVec<[usize; 8]>;
}

impl LaneMask for u64 {
    fn bit(lane: usize) -> Self {
        1u64 << lane
    }
    fn or(self, other: Self) -> Self {
        self | other
    }
    fn and_not(self, other: Self) -> Self {
        self & !other
    }
    fn and(self, other: Self) -> Self {
        self & other
    }
    fn is_empty(&self) -> bool {
        *self == 0
    }
    fn count(&self) -> usize {
        self.count_ones() as usize
    }
    fn lanes(&self) -> SmallVec<[usize; 8]> {
        let mut out = SmallVec::new();
        let mut bits = *self;
        while bits != 0 {
            out.push(bits.trailing_zeros() as usize);
            bits &= bits - 1;
        }
        out
    }
}

/// 512 lanes, as eight words, with no SIMD intrinsics so that every target builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Wide([u64; 8]);

impl LaneMask for Wide {
    fn bit(lane: usize) -> Self {
        let mut w = [0u64; 8];
        w[lane / 64] = 1u64 << (lane % 64);
        Wide(w)
    }
    fn or(self, other: Self) -> Self {
        Wide(std::array::from_fn(|i| self.0[i] | other.0[i]))
    }
    fn and_not(self, other: Self) -> Self {
        Wide(std::array::from_fn(|i| self.0[i] & !other.0[i]))
    }
    fn and(self, other: Self) -> Self {
        Wide(std::array::from_fn(|i| self.0[i] & other.0[i]))
    }
    fn is_empty(&self) -> bool {
        self.0.iter().all(|w| *w == 0)
    }
    fn count(&self) -> usize {
        self.0.iter().map(|w| w.count_ones() as usize).sum()
    }
    fn lanes(&self) -> SmallVec<[usize; 8]> {
        let mut out = SmallVec::new();
        for (i, word) in self.0.iter().enumerate() {
            for lane in word.lanes() {
                out.push(i * 64 + lane);
            }
        }
        out
    }
}

/// The counts of the open quantifiers.
type Counts = SmallVec<[u32; 4]>;

/// A state of the search (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct State<GT: GraphTypes> {
    vertex: GT::NodeId,
    /// The place in the program and the counts, as a position in [`Batch::places`]. A pattern has
    /// few of them, so a state is a small key.
    place: u32,
}

/// The fewest edges one repetition of the group whose `Enter` is at `enter` matches.
fn min_edges<GT: GraphTypes>(program: &PathProgram<GT>, enter: usize) -> u64 {
    let Some(Op::Enter(group)) = program.ops.get(enter) else {
        return 0;
    };
    let exit = program.groups[*group].exit;
    let mut pc = enter + 1;
    let mut edges = 0u64;
    while pc < exit {
        match program.ops[pc] {
            Op::Edge { .. } => {
                edges = edges.saturating_add(1);
                pc += 1;
            }
            Op::Enter(inner) => {
                let info = &program.groups[inner];
                edges = edges.saturating_add(
                    u64::from(info.lower).saturating_mul(min_edges(program, info.enter)),
                );
                pc = info.exit + 1;
            }
            _ => pc += 1,
        }
    }
    edges
}

/// How the fast path runs a selective path pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FastPath {
    /// A WALK pattern whose states are path-independent.
    Walk,
    /// The chain rule: `(a) -[e]->{l,u} (b)` with `l` at most 1 under TRAIL, ACYCLIC, SIMPLE
    /// or `DIFFERENT EDGES`, searched as a walk. A shortest walk between two different
    /// vertices repeats no vertex, or a cycle could be cut out of it, so it keeps every mode.
    /// A shortest closed walk over directed steps is a cycle that repeats no other vertex and
    /// no edge, so it keeps TRAIL, SIMPLE and `DIFFERENT EDGES`; under ACYCLIC a closed path
    /// of one edge or more is never a match (SQL/PGQ §10.4 NOTE 120), so `drop_cycles` drops it.
    Chain { drop_cycles: bool },
}

/// Whether the fast path runs this selective path pattern, and how: a count of 1, no WHERE on
/// a group, no variable bound twice, and no repetition that can match no edge. Then a state
/// sequence is one path binding, and under WALK a state's future does not depend on the path
/// that reached it. Under a restrictive mode or `DIFFERENT EDGES`, only the chain rule
/// applies.
pub(super) fn applies<GT: GraphTypes>(
    program: &PathProgram<GT>,
    prefix: &SearchPrefix,
    different_edges: bool,
) -> Option<FastPath> {
    let plain = matches!(
        prefix.kind,
        SearchKind::Any | SearchKind::ShortestPaths | SearchKind::ShortestGroups
    ) && prefix.count.get() == 1
        && program.joined.is_empty()
        && program.groups.iter().all(|g| {
            matches!(g.filter, ValueFilter::Always)
                && (g.upper == Some(g.lower) || min_edges(program, g.enter) >= 1)
        });
    if !plain {
        return None;
    }
    let root = program.groups[0].mode;
    let inner_walk = program.groups[1..].iter().all(|g| g.mode == PathMode::Walk);
    if root == PathMode::Walk && !different_edges && inner_walk {
        return Some(FastPath::Walk);
    }
    // The chain rule: one quantified edge, with a lower bound of at most 1.
    let edges: Vec<(usize, usize)> = program
        .ops
        .iter()
        .enumerate()
        .filter_map(|(pc, op)| match op {
            Op::Edge { step, .. } => Some((pc, *step)),
            _ => None,
        })
        .collect();
    let ([(pc, step)], [_, quantified]) = (edges.as_slice(), program.groups.as_slice()) else {
        return None;
    };
    // The one edge is the body of the one inner group: the argument needs it repeated.
    let inside = quantified.enter < *pc && *pc < quantified.exit;
    if !inner_walk || !inside || quantified.lower > 1 {
        return None;
    }
    let directed = matches!(
        program.steps[*step].spec.dir,
        DirectionFilter::L | DirectionFilter::R
    );
    let acyclic = root == PathMode::Acyclic;
    // Over undirected steps, a shortest closed walk can take one edge there and back.
    (acyclic || directed).then_some(FastPath::Chain {
        drop_cycles: acyclic,
    })
}

/// One state reached by node-only moves, by its number, with the named slots bound on the way.
type Reached = (u32, SmallVec<[Slot; 4]>);

/// A place the node-only moves have yet to go on from: the program counter, the counts and
/// the slots bound so far.
type Pending = (usize, Counts, SmallVec<[Slot; 4]>);

/// The parents of a state for one lane: each state before it, with the edge between.
type Parents<GT> = SmallVec<[(u32, <GT as GraphTypes>::EdgeId); 1]>;

/// The states node-only moves reach, as a range of [`Batch::arena`], and the units of work
/// finding them took.
type Closure = (Range<usize>, usize);

/// The search of one batch of sources.
struct Batch<'p, GT: GraphTypes, G: GraphEngine<GT>, M: LaneMask> {
    program: &'p PathProgram<GT>,
    graph: &'p G,
    kind: SearchKind,
    /// Whether the query reads only the two ends of each path. Then no parent is kept.
    ends_only: bool,
    /// Each place in the program with counts that the search has come to.
    places: Vec<(usize, Counts)>,
    place_ids: FxHashMap<(usize, Counts), u32>,
    /// For each place at an edge step, the place after that edge, once it is known.
    after_edge: Vec<Option<u32>>,
    ids: FxHashMap<State<GT>, u32>,
    states: Vec<State<GT>>,
    seen: Vec<M>,
    /// The parents of each state for each lane: the state before it and the edge between.
    parents: FxHashMap<(u32, u16), Parents<GT>>,
    /// The `End` states each lane reached, in order. No quantifier is open at `End`, so each
    /// target has one.
    ends: Vec<Vec<u32>>,
    /// With `ends_only`, whether each lane matched the path of no edge, which is its first end.
    empty: Vec<bool>,
    /// With `ends_only`, an edge into each state, which stands for the whole path.
    last_edge: Vec<Option<GT::EdgeId>>,
    /// The result of each [`Self::closure`] so far, so that lanes and the rebuild share it.
    /// Memory follows charged work: each entry is an arrival a lane paid for.
    memo: FxHashMap<State<GT>, Closure>,
    /// The states of every closure in `memo`, one after another, so that a new vertex
    /// allocates no list of its own.
    arena: Vec<Reached>,
    /// The stack of [`Self::closure`], kept for its capacity.
    pending: Vec<Pending>,
}

impl<'p, GT: GraphTypes, G: GraphEngine<GT>, M: LaneMask> Batch<'p, GT, G, M> {
    fn new(
        program: &'p PathProgram<GT>,
        graph: &'p G,
        kind: SearchKind,
        ends_only: bool,
        lanes: usize,
    ) -> Self {
        Batch {
            program,
            graph,
            kind,
            ends_only,
            places: vec![],
            place_ids: FxHashMap::default(),
            after_edge: vec![],
            ids: FxHashMap::default(),
            states: vec![],
            seen: vec![],
            parents: FxHashMap::default(),
            ends: vec![vec![]; lanes],
            empty: vec![false; lanes],
            last_edge: vec![],
            memo: FxHashMap::default(),
            arena: vec![],
            pending: vec![],
        }
    }

    /// [`Self::closure`], computed once per batch. Every call charges its units of work, as a
    /// search from one source alone would.
    fn reach(&mut self, place: u32, vertex: &GT::NodeId) -> Result<Closure, Stop> {
        let at = State {
            vertex: vertex.clone(),
            place,
        };
        if let Some((reached, units)) = self.memo.get(&at) {
            self.graph.charge(*units)?;
            return Ok((reached.clone(), *units));
        }
        let before = self.graph.work_done();
        let start = self.arena.len();
        let (pc, counts) = self.places[place as usize].clone();
        self.closure(pc, vertex, counts)?;
        // What the closure charged, its WHEREs included.
        let units = self.graph.work_done().saturating_sub(before);
        let reached = start..self.arena.len();
        self.memo.insert(at, (reached.clone(), units));
        Ok((reached, units))
    }

    /// Appends to the arena the states that node-only moves reach from `pc` at `vertex` with
    /// `counts`, in the order the depth-first search tries them.
    fn closure(&mut self, pc: usize, vertex: &GT::NodeId, counts: Counts) -> Result<(), Stop> {
        let program = self.program;
        self.pending.push((pc, counts, SmallVec::new()));
        while let Some((mut pc, mut counts, mut slots)) = self.pending.pop() {
            loop {
                match program.ops[pc] {
                    Op::Edge { .. } | Op::End => {
                        let id = self.intern(vertex, pc, counts);
                        self.arena.push((id, slots));
                        break;
                    }
                    Op::Node { node, slot } => {
                        if pc != HEAD && !self.graph.check_node(&program.nodes[node], vertex)? {
                            break;
                        }
                        if program.named[usize::from(slot)] {
                            slots.push(slot);
                        }
                        pc += 1;
                    }
                    Op::Enter(group) | Op::Exit(group) => {
                        self.graph.charge(1)?;
                        let info = &program.groups[group];
                        if matches!(program.ops[pc], Op::Enter(_)) {
                            counts.push(0);
                        } else if let Some(c) = counts.last_mut() {
                            *c = match info.upper {
                                None => c.saturating_add(1).min(info.lower),
                                Some(_) => c.saturating_add(1),
                            };
                        }
                        let count = counts.last().copied().unwrap_or(0);
                        let leave = count >= info.lower;
                        let repeat = info.upper.is_none_or(|upper| count < upper);
                        if repeat {
                            let cost = 1usize.saturating_add(info.resets.len());
                            if leave {
                                // Tried after leaving, as the depth-first search does.
                                self.graph.charge(cost)?;
                                self.pending
                                    .push((info.enter + 1, counts.clone(), slots.clone()));
                            } else {
                                self.graph.charge(cost)?;
                                pc = info.enter + 1;
                                continue;
                            }
                        }
                        if leave {
                            counts.pop();
                            pc = info.exit + 1;
                        } else {
                            break;
                        }
                    }
                }
            }
        }
        // `pending` is LIFO, so a repetition pushed while leaving is tried after the leave.
        Ok(())
    }

    /// The number of the place `pc` with `counts`.
    fn place(&mut self, pc: usize, counts: Counts) -> u32 {
        let next = self.places.len() as u32;
        let id = *self.place_ids.entry((pc, counts.clone())).or_insert(next);
        if id == next {
            self.places.push((pc, counts));
            self.after_edge.push(None);
        }
        id
    }

    /// The place after the edge step at `place`, with the same counts.
    fn after_edge(&mut self, place: u32) -> u32 {
        if let Some(after) = self.after_edge[place as usize] {
            return after;
        }
        let (pc, counts) = self.places[place as usize].clone();
        let after = self.place(pc + 1, counts);
        self.after_edge[place as usize] = Some(after);
        after
    }

    /// The number of the state at `vertex`, at `pc` with `counts`.
    fn intern(&mut self, vertex: &GT::NodeId, pc: usize, counts: Counts) -> u32 {
        let state = State {
            vertex: vertex.clone(),
            place: self.place(pc, counts),
        };
        if let Some(id) = self.ids.get(&state) {
            return *id;
        }
        let id = self.states.len() as u32;
        self.states.push(state.clone());
        self.seen.push(M::default());
        if self.ends_only {
            self.last_edge.push(None);
        }
        self.ids.insert(state, id);
        id
    }

    /// The frontier's order: by vertex, then place in the program, then counts.
    fn order(&self, a: u32, b: u32) -> Ordering {
        let (a, b) = (&self.states[a as usize], &self.states[b as usize]);
        a.vertex
            .cmp(&b.vertex)
            .then_with(|| self.places[a.place as usize].cmp(&self.places[b.place as usize]))
    }

    fn op(&self, id: u32) -> Op {
        self.program.ops[self.places[self.states[id as usize].place as usize].0]
    }

    /// Runs the batch from `sources`, which match the first node pattern. `targets`, when
    /// given, are the vertices the last node pattern matches.
    fn run(
        &mut self,
        sources: &[GT::NodeId],
        targets: Option<&FxHashSet<GT::NodeId>>,
    ) -> Result<(), Stop> {
        let mut active = M::default();
        let mut next: FxHashMap<u32, M> = FxHashMap::default();
        let start = self.place(0, Counts::new());
        for (lane, source) in sources.iter().enumerate() {
            active = active.or(M::bit(lane));
            let (reached, _) = self.reach(start, source)?;
            for at in reached {
                self.graph.charge(1)?;
                let id = self.arena[at].0;
                self.empty[lane] |= matches!(self.op(id), Op::End);
                let bits = next.entry(id).or_default();
                *bits = bits.or(M::bit(lane));
            }
        }
        loop {
            // The level's arrivals become seen, then the frontier is sorted by state.
            let mut frontier: Vec<(u32, M)> = next.drain().collect();
            for (id, bits) in &frontier {
                let seen = &mut self.seen[*id as usize];
                *seen = seen.or(*bits);
            }
            frontier.sort_unstable_by(|a, b| self.order(a.0, b.0));
            // Paths found at this level.
            for (id, bits) in &frontier {
                if !matches!(self.op(*id), Op::End) {
                    continue;
                }
                for lane in bits.and(active).lanes() {
                    self.ends[lane].push(*id);
                    if targets.is_some_and(|t| self.ends[lane].len() >= t.len()) {
                        active = active.and_not(M::bit(lane));
                    }
                }
            }
            if active.is_empty() {
                return Ok(());
            }
            for (id, bits) in frontier {
                let lanes = bits.and(active);
                if lanes.is_empty() {
                    continue;
                }
                let Op::Edge { step, .. } = self.op(id) else {
                    continue;
                };
                let State { vertex, place } = self.states[id as usize].clone();
                let place = self.after_edge(place);
                // The adjacency is read once for every lane, and charged as each lane would
                // read it alone.
                let before = self.graph.work_done();
                let steps = self.graph.expand(&vertex, &self.program.steps[step])?;
                let read = self.graph.work_done().saturating_sub(before);
                let others = lanes.count() - 1;
                self.graph.charge(read.saturating_mul(others))?;
                for (edge, vertex) in steps {
                    let (reached, units) = self.reach(place, &vertex)?;
                    self.graph.charge(units.saturating_mul(others))?;
                    for at in reached {
                        let to = self.arena[at].0;
                        let new = lanes.and_not(self.seen[to as usize]);
                        if new.is_empty() {
                            continue;
                        }
                        let entry = next.entry(to).or_default();
                        if self.ends_only {
                            let first = new.and_not(*entry);
                            self.graph.charge(first.count())?;
                            *entry = entry.or(new);
                            self.last_edge[to as usize].get_or_insert_with(|| edge.clone());
                            continue;
                        }
                        let arriving = match self.kind {
                            // Only the first, smallest parent of each lane.
                            SearchKind::Any | SearchKind::ShortestPaths => new.and_not(*entry),
                            // Every parent at the first level, for every shortest path.
                            SearchKind::ShortestGroups => new,
                            _ => {
                                return Err(self
                                    .graph
                                    .invalid_plan("a search kind the fast path does not know"))
                            }
                        };
                        // One unit per new state of a lane, and per parent link.
                        self.graph
                            .charge(new.and_not(*entry).count().saturating_add(arriving.count()))?;
                        *entry = entry.or(new);
                        for lane in arriving.lanes() {
                            self.parents
                                .entry((to, lane as u16))
                                .or_default()
                                .push((id, edge.clone()));
                        }
                    }
                }
            }
            if next.is_empty() {
                return Ok(());
            }
        }
    }

    /// The ends of the paths of `lane`, from `source`, one row per target, in the order
    /// [`Self::rows`] gives them. A row binds only the first and the last node pattern, and an edge
    /// into its last vertex stands for the path between them.
    fn end_rows(
        &mut self,
        lane: usize,
        source: &GT::NodeId,
        out: &mut Vec<PathPatternNodes<GT>>,
    ) -> Result<(), Stop> {
        let ops = &self.program.ops;
        let (Some(Op::Node { slot: head, .. }), Some(Op::Node { slot: last, .. })) =
            // The program ends with the last node, the exit of the root group and `End`
            (ops.get(HEAD), ops.iter().rev().nth(2))
        else {
            return Err(self.graph.invalid_plan("a path with no node at an end"));
        };
        let slots = self.program.binders.len();
        for (i, end) in self.ends[lane].iter().enumerate() {
            // The cost of a whole path of no edge: its one state is read, then its row is built
            self.graph.charge(row_cost(1, slots).saturating_add(1))?;
            // The search ends first at the source itself, if a path of no edge matches
            let empty = i == 0 && self.empty[lane];
            let vertex = &self.states[*end as usize].vertex;
            let tail = match &self.last_edge[*end as usize] {
                _ if empty => vec![],
                Some(edge) => vec![(edge.clone(), vertex.clone())],
                None => return Err(self.graph.invalid_plan("a fast path step with no edge")),
            };
            let mut names = vec![];
            let mut firsts = vec![None; slots];
            for (slot, position) in [(*head, 0), (*last, 2 * tail.len() as u32)] {
                if self.program.named[usize::from(slot)] {
                    names.push((position, slot));
                    firsts[usize::from(slot)].get_or_insert(position);
                }
            }
            self.graph.count_stored(1 + 2 * tail.len());
            out.push(PathPatternNodes {
                head: source.clone(),
                tail,
                names,
                firsts,
            });
        }
        Ok(())
    }

    /// The paths of `lane`, from `source`, as reduced rows: one per target for `ANY`, every
    /// shortest one for `ALL SHORTEST`.
    fn rows(
        &mut self,
        lane: usize,
        source: &GT::NodeId,
        out: &mut Vec<PathPatternNodes<GT>>,
    ) -> Result<(), Stop> {
        for end in self.ends[lane].clone() {
            // Each path, from its end back to its first state, depth first, with one path
            // buffer: a step forward or back costs one unit, and each path found is copied
            // once, which `rebuild` charges.
            let mut back: Vec<(u32, Option<GT::EdgeId>)> = vec![(end, None)];
            let mut next: Vec<usize> = vec![0];
            while let Some(&(id, _)) = back.last() {
                let depth = back.len() - 1;
                let at = next[depth];
                next[depth] += 1;
                let step = match self.parents.get(&(id, lane as u16)) {
                    None => {
                        if at == 0 {
                            let path: Vec<_> = back.iter().rev().cloned().collect();
                            out.push(self.rebuild(source, &path)?);
                        }
                        None
                    }
                    Some(parents) => parents.get(at).cloned(),
                };
                self.graph.charge(1)?;
                match step {
                    Some((parent, edge)) => {
                        back.push((parent, Some(edge)));
                        next.push(0);
                    }
                    None => {
                        back.pop();
                        next.pop();
                    }
                }
            }
        }
        Ok(())
    }

    /// The reduced row of the path from `source` through `path`: each state, with the edge
    /// that leaves it. The node-only moves between two states are found again, for their
    /// variables.
    fn rebuild(
        &mut self,
        source: &GT::NodeId,
        path: &[(u32, Option<GT::EdgeId>)],
    ) -> Result<PathPatternNodes<GT>, Stop> {
        self.graph
            .charge(row_cost(path.len(), self.program.binders.len()))?;
        let mut names: Vec<(u32, Slot)> = vec![];
        let mut firsts: Vec<Option<u32>> = vec![None; self.program.binders.len()];
        let mut tail = vec![];
        let mut name = |position: u32, slot: Slot, names: &mut Vec<(u32, Slot)>| {
            names.push((position, slot));
            firsts[usize::from(slot)].get_or_insert(position);
        };
        let start = self.place(0, Counts::new());
        for slot in self.route(start, source, path[0].0)? {
            name(0, slot, &mut names);
        }
        for (i, window) in path.windows(2).enumerate() {
            let (from, edge) = &window[0];
            let to = window[1].0;
            let vertex = self.states[to as usize].vertex.clone();
            let Some(edge) = edge else {
                return Err(self.graph.invalid_plan("a fast path step with no edge"));
            };
            let Op::Edge { slot, .. } = self.op(*from) else {
                return Err(self.graph.invalid_plan("a fast path step at no edge"));
            };
            let position = (2 * i + 1) as u32;
            if self.program.named[usize::from(slot)] {
                name(position, slot, &mut names);
            }
            let place = self.after_edge(self.states[*from as usize].place);
            for slot in self.route(place, &vertex, to)? {
                name(position + 1, slot, &mut names);
            }
            tail.push((edge.clone(), vertex));
        }
        self.graph
            .count_stored(1usize.saturating_add(tail.len().saturating_mul(2)));
        Ok(PathPatternNodes {
            head: source.clone(),
            tail,
            names,
            firsts,
        })
    }
}

impl<GT: GraphTypes, G: GraphEngine<GT>, M: LaneMask> Batch<'_, GT, G, M> {
    /// The named slots node-only moves bind from `place` at `vertex` to the state `to`. A state
    /// sequence is one binding, so there is one such route.
    fn route(
        &mut self,
        place: u32,
        vertex: &GT::NodeId,
        to: u32,
    ) -> Result<SmallVec<[Slot; 4]>, Stop> {
        let (reached, _) = self.reach(place, vertex)?;
        self.arena[reached]
            .iter()
            .find(|(state, _)| *state == to)
            .map(|(_, slots)| slots.clone())
            .ok_or_else(|| self.graph.invalid_plan("a fast path state with no route"))
    }
}

/// The units of work of building the row of a path of `states` states that has `slots` slots.
fn row_cost(states: usize, slots: usize) -> usize {
    states.saturating_mul(2).saturating_add(slots)
}

/// The rows the fast path selects from `heads`, in batches of up to [`LANES`] sources, in
/// order. With `ends_only` and one path per target, the rows hold the ends of each path (see [`Batch::end_rows`]).
pub(super) fn run<GT: GraphTypes, G: GraphEngine<GT>>(
    program: &PathProgram<GT>,
    graph: &G,
    kind: SearchKind,
    fast: FastPath,
    ends_only: bool,
    heads: &[GT::NodeId],
    targets: Option<&FxHashSet<GT::NodeId>>,
) -> Result<Vec<PathPatternNodes<GT>>, Stop> {
    // `ALL SHORTEST` gives a row for each path, and several can have the same ends.
    let ends_only = ends_only && kind != SearchKind::ShortestGroups;
    let mut rows = vec![];
    if let Some((source, target)) = one_pair(heads, targets) {
        if let Some(meet) = Meet::new(program) {
            // This search joins two halves of one path, so it builds that path with `ends_only` too
            let mut batch = Batch::<'_, GT, G, u64>::new(program, graph, kind, false, 1);
            if batch.meet(&meet, source, target)? {
                batch.rows(0, source, &mut rows)?;
                return Ok(rows);
            }
        }
    }
    if heads.len() <= NARROW_LANES {
        batch::<GT, G, u64>(program, graph, kind, ends_only, heads, targets, &mut rows)?;
    } else {
        for sources in heads.chunks(LANES) {
            batch::<GT, G, Wide>(program, graph, kind, ends_only, sources, targets, &mut rows)?;
        }
    }
    if fast == (FastPath::Chain { drop_cycles: true }) {
        rows.retain(|row| row.tail.last().is_none_or(|(_, last)| *last != row.head));
    }
    Ok(rows)
}

/// The one source and the one target, when they are two vertices. A closed path is left to the
/// search from the source, since both ends would start on the same vertex.
fn one_pair<'a, N: Eq + Hash>(
    heads: &'a [N],
    targets: Option<&'a FxHashSet<N>>,
) -> Option<(&'a N, &'a N)> {
    let ([source], Some(targets)) = (heads, targets) else {
        return None;
    };
    let target = targets.iter().next()?;
    (targets.len() == 1 && target != source && super::both_ends_allowed())
        .then_some((source, target))
}

fn batch<GT: GraphTypes, G: GraphEngine<GT>, M: LaneMask>(
    program: &PathProgram<GT>,
    graph: &G,
    kind: SearchKind,
    ends_only: bool,
    sources: &[GT::NodeId],
    targets: Option<&FxHashSet<GT::NodeId>>,
    rows: &mut Vec<PathPatternNodes<GT>>,
) -> Result<(), Stop> {
    let mut batch: Batch<'_, GT, G, M> = Batch::new(program, graph, kind, ends_only, sources.len());
    batch.run(sources, targets)?;
    for (lane, source) in sources.iter().enumerate() {
        match ends_only {
            true => batch.end_rows(lane, source, rows)?,
            false => batch.rows(lane, source, rows)?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{LaneMask, Wide};

    #[test]
    fn wide_masks_match_one_word_masks() {
        // Across the word boundaries, eight words act as one wide bit set.
        let lanes = [0usize, 1, 63, 64, 65, 127, 128, 255, 256, 300, 511];
        let mut wide = Wide::default();
        for lane in lanes {
            wide = wide.or(Wide::bit(lane));
        }
        assert_eq!(wide.count(), lanes.len());
        assert_eq!(wide.lanes().as_slice(), lanes.as_slice());
        let some = Wide::bit(64).or(Wide::bit(511));
        assert_eq!(wide.and(some).lanes().as_slice(), &[64, 511]);
        assert_eq!(wide.and_not(some).count(), lanes.len() - 2);
        assert!(Wide::default().is_empty() && !some.is_empty());
        let narrow = 1u64.or(1u64 << 63);
        assert_eq!(narrow.lanes().as_slice(), &[0, 63]);
        assert_eq!(narrow.and_not(1).lanes().as_slice(), &[63]);
    }
}
