//! The depth-first search of a path pattern with quantifiers, or with path modes on its parts
//! (SQL/PGQ §9.6, §9.7).
//!
//! A [`PathGroup`] tree compiles to a flat [`PathProgram`]: node tests, edge steps, and the
//! entry and exit of each group. [`Search`] runs it from each node that matches the first node
//! pattern, keeping every choice it has not tried on an explicit stack, never on the call
//! stack, and undoing its state through an undo log when it backtracks. Every action spends
//! work before it runs, so the budget bounds the search even past a planner bug.
//!
//! A selective path pattern (§9.8) runs the same search through [`Search::run_selective`],
//! one source at a time, with a growing depth limit and a [`Selection`] per source.

use crate::engine::{GraphEngine, Steps, Stop};
use crate::plan::{
    BindSpec, EdgeStep, LabelFilter, NodeFilter, NodeMatch, PathElement, PathGroup, PathMode,
    SearchKind, SearchPrefix, TripleFilter, TripleStepFilter, TripleStepMatch, ValueFilter,
};
use crate::result::{Item, PathPatternBinding, PathSlots, Paths, RepetitionTest, WaitingTests};
use crate::types::GraphTypes;
use partiql_common::MAX_GRAPH_GROUP_DEPTH;
use partiql_logical::graph::bind_name::BindNameExt;
use rustc_hash::{FxHashMap, FxHashSet, FxHasher};
use smallvec::SmallVec;
use std::hash::{Hash, Hasher};

mod msbfs;

/// Whether a selective path pattern, or a path pattern read only through its endpoints, may
/// take the multi-source search, and a join may extend a path pattern from bound nodes: always, unless a test has set the switch of
/// [`crate::testing`] to the general search.
fn fast_path_allowed() -> bool {
    #[cfg(feature = "test-support")]
    {
        crate::testing::search_path() != crate::testing::SearchPath::General
    }
    #[cfg(not(feature = "test-support"))]
    {
        true
    }
}

/// Whether a path pattern may be matched when the join reaches it: always, unless a test has set
/// the switch of [`crate::testing`].
pub(crate) fn deferring_allowed() -> bool {
    #[cfg(feature = "test-support")]
    {
        !matches!(
            crate::testing::search_path(),
            crate::testing::SearchPath::General | crate::testing::SearchPath::BeforeJoin
        )
    }
    #[cfg(not(feature = "test-support"))]
    {
        true
    }
}

/// Whether the multi-source search may start from the target too: always, unless a test has
/// set the switch of [`crate::testing`].
fn both_ends_allowed() -> bool {
    #[cfg(feature = "test-support")]
    {
        crate::testing::search_path() != crate::testing::SearchPath::FromSources
    }
    #[cfg(not(feature = "test-support"))]
    {
        true
    }
}

pub(crate) use crate::result::Slot;

/// The position of the first node test of a program, the path's head, just after the root's
/// `Enter`. The node scan tests it, so the search does not test it again.
const HEAD: usize = 1;

#[derive(Debug, Clone, Copy)]
enum Op {
    /// Test the current node against node pattern `node`, with no move, and bind `slot`.
    Node { node: usize, slot: Slot },
    /// Take one edge that matches edge step `step` from the current node, binding `slot`.
    Edge { step: usize, slot: Slot },
    /// Start group `0`, then decide whether to repeat it.
    Enter(usize),
    /// End one repetition of group `0`.
    Exit(usize),
    /// A path is found.
    End,
}

#[derive(Debug)]
struct GroupInfo<GT: GraphTypes> {
    lower: u32,
    upper: Option<u32>,
    mode: PathMode,
    filter: ValueFilter,
    /// The positions of the group's `Enter` and `Exit`.
    enter: usize,
    exit: usize,
    /// The group whose repetitions bind the variables declared here: the nearest quantified
    /// group, itself included, or the root.
    scope: usize,
    /// The slots each repetition binds anew.
    resets: Vec<Slot>,
    /// The named slots the group's WHERE sees as single elements, and as lists.
    singles: Vec<Slot>,
    groups: Vec<Slot>,
    /// Both of those, sorted, so that the WHERE finds a log entry's slot among them.
    seen: Vec<Slot>,
    /// The group this one is a part of; `None` for the root.
    parent: Option<usize>,
    /// The slots a selective search keys an open instance of this group on, when it has a
    /// WHERE: its singles, and each group variable unless an unbounded quantifier with no
    /// restrictive mode around it lies between the variable and this group. The WHERE cannot
    /// read those, which repeat without end here (§10.10 SR 4, §10.6 SR 21e iii), so leaving
    /// them out keeps the keys finite. A restrictive mode around a quantifier bounds the
    /// lists, so those stay in the key.
    keyed: Vec<Slot>,
    /// The variables declared outside the group that the WHERE reads: those of this path pattern,
    /// each with whether the group's repetitions come before it, and those of other path patterns.
    outside: Vec<(Slot, bool)>,
    foreign: Vec<BindSpec<GT>>,
    tested: Tested,
    /// Whether the WHERE of a repetition inside it is [`Tested::AtEndOf`] it.
    awaited: bool,
}

/// When the WHERE of a repetition is tested: once every variable it reads is bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tested {
    /// As the repetition ends.
    AtItsEnd,
    /// As the repetition of this group around it ends.
    AtEndOf(usize),
    /// Once the path pattern is joined with the others.
    AfterJoin,
}

/// A path pattern compiled for [`Search`].
#[derive(Debug)]
pub(crate) struct PathProgram<GT: GraphTypes> {
    ops: Vec<Op>,
    nodes: Vec<NodeMatch<GT>>,
    steps: Vec<TripleStepMatch<GT>>,
    groups: Vec<GroupInfo<GT>>,
    /// The binder of each slot, in the order they first appear.
    binders: Vec<BindSpec<GT>>,
    /// Whether each slot is a named variable.
    named: Vec<bool>,
    /// The scope of each slot: see [`GroupInfo::scope`].
    slot_scope: Vec<usize>,
    /// The slot of each binder.
    slots: FxHashMap<BindSpec<GT>, Slot>,
    /// The named slots that more than one node or edge pattern binds: a later one checks the
    /// element an earlier one bound, so a selective search keeps it in its key. The variables that
    /// a WHERE reads from outside its group are here for the same reason.
    joined: Vec<Slot>,
    /// The node pattern of the path's last node, which a selective search reads its targets
    /// from.
    last_node: Option<usize>,
    /// Whether two ways through the program may give one path (see [`Self::one_way`]).
    repeats: bool,
}

impl<GT: GraphTypes> PathProgram<GT> {
    /// Compiles the root group of a path pattern. `graph` names the binders.
    pub(crate) fn compile<G: GraphEngine<GT>>(
        root: &PathGroup<GT>,
        graph: &G,
    ) -> Result<Self, &'static str> {
        if !matches!(root.elements.first(), Some(PathElement::Node(_))) {
            return Err("a path pattern that does not start with a node pattern");
        }
        if root.quantifier.is_some() {
            return Err("a quantified path pattern");
        }
        if depth(root) > MAX_GRAPH_GROUP_DEPTH {
            return Err("groups nested too deep");
        }
        let mut program = PathProgram {
            ops: vec![],
            nodes: vec![],
            steps: vec![],
            groups: vec![],
            binders: vec![],
            named: vec![],
            slot_scope: vec![],
            slots: FxHashMap::default(),
            joined: vec![],
            last_node: None,
            repeats: false,
        };
        let mut subtree = vec![];
        let mut outside = vec![];
        program.group(root, 0, None, &mut subtree, &mut outside, graph)?;
        program.ops.push(Op::End);
        // Every edge step has a node test on each side in program order, so the path log
        // alternates nodes and edges; the planner's normal form ensures it.
        for (pc, op) in program.ops.iter().enumerate() {
            if let Op::Edge { .. } = op {
                let node = |i: Option<usize>| {
                    i.and_then(|i| program.ops.get(i))
                        .is_some_and(|op| matches!(op, Op::Node { .. }))
                };
                if !node(pc.checked_sub(1)) || !node(Some(pc + 1)) {
                    return Err("an edge pattern without a node pattern on each side");
                }
            }
        }
        for (g, slots) in subtree.into_iter().enumerate() {
            let scope = program.groups[g].scope;
            for slot in slots {
                let s = usize::from(slot);
                if program.slot_scope[s] == g && program.groups[g].scope == g {
                    program.groups[g].resets.push(slot);
                }
                if !program.named[s] {
                    continue;
                }
                if program.slot_scope[s] == scope {
                    program.groups[g].singles.push(slot);
                } else {
                    program.groups[g].groups.push(slot);
                }
            }
        }
        for info in &mut program.groups {
            info.seen = info.singles.iter().chain(&info.groups).copied().collect();
            info.seen.sort_unstable();
            info.seen.dedup();
        }
        // Whether a restrictive mode encloses each group's repetitions: the mode of a group
        // that contains it. A group's own mode applies to each repetition alone (§9.6 GR 16d).
        let restricted: Vec<bool> = (0..program.groups.len())
            .map(|q| {
                let mut at = program.groups[q].parent;
                while let Some(group) = at {
                    if program.groups[group].mode != PathMode::Walk {
                        return true;
                    }
                    at = program.groups[group].parent;
                }
                false
            })
            .collect();
        for g in 0..program.groups.len() {
            let bounded = |slot: &Slot| {
                // The quantified groups from the slot's own scope up to, not including, `g`.
                let mut at = Some(program.slot_scope[usize::from(*slot)]);
                while let Some(group) = at.filter(|group| *group != g) {
                    if program.groups[group].upper.is_none() && !restricted[group] {
                        return false;
                    }
                    at = program.groups[group].parent;
                }
                true
            };
            let info = &program.groups[g];
            let keyed: Vec<Slot> = info
                .singles
                .iter()
                .copied()
                .chain(info.groups.iter().copied().filter(bounded))
                .collect();
            program.groups[g].keyed = keyed;
        }
        let mut uses = vec![0u32; program.binders.len()];
        for op in &program.ops {
            if let Op::Node { slot, .. } | Op::Edge { slot, .. } = op {
                uses[usize::from(*slot)] += 1;
            }
        }
        program.joined = (0..program.binders.len())
            .filter(|s| program.named[*s] && uses[*s] > 1)
            .filter_map(|s| Slot::try_from(s).ok())
            .collect();
        for (g, binders) in outside.into_iter().enumerate() {
            program.read_outside(g, binders)?;
            if let Tested::AtEndOf(around) = program.groups[g].tested {
                program.groups[around].awaited = true;
            }
        }
        // The root's last part is its last node pattern, just before the root's `Exit`.
        program.last_node = match program.ops.iter().rev().nth(2) {
            Some(Op::Node { node, .. }) => Some(*node),
            _ => None,
        };
        program.repeats = !program.one_way();
        Ok(program)
    }

    /// Whether every path is found in one way: its length gives the number of repetitions of each
    /// group. It does when at most one group repeats a variable number of times, that group is
    /// entered once, and each of its repetitions takes an edge.
    fn one_way(&self) -> bool {
        let mut varying = self.groups.iter().filter(|g| g.upper != Some(g.lower));
        let Some(group) = varying.next() else {
            return true;
        };
        let mut at = group.parent;
        while let Some(parent) = at.map(|p| &self.groups[p]) {
            if (parent.lower, parent.upper) != (1, Some(1)) {
                return false;
            }
            at = parent.parent;
        }
        let takes_edge = |g: &GroupInfo<GT>| {
            let ops = &self.ops[g.enter..g.exit];
            ops.iter().any(|op| matches!(op, Op::Edge { .. }))
        };
        // A group inside it that runs zero times takes none
        let runs = self.groups.iter().all(|g| g.upper != Some(0));
        varying.next().is_none() && takes_edge(group) && runs
    }

    fn group<G: GraphEngine<GT>>(
        &mut self,
        group: &PathGroup<GT>,
        parent_scope: usize,
        parent: Option<usize>,
        subtree: &mut Vec<Vec<Slot>>,
        outside: &mut Vec<Vec<BindSpec<GT>>>,
        graph: &G,
    ) -> Result<usize, &'static str> {
        if group.elements.is_empty() {
            return Err("an empty group");
        }
        let index = self.groups.len();
        let scope = if group.quantifier.is_some() || index == 0 {
            index
        } else {
            parent_scope
        };
        let (lower, upper) = group.quantifier.unwrap_or((1, Some(1)));
        self.groups.push(GroupInfo {
            lower,
            upper,
            mode: group.mode,
            filter: group.filter.clone(),
            enter: self.ops.len(),
            exit: 0,
            scope,
            resets: vec![],
            singles: vec![],
            groups: vec![],
            seen: vec![],
            parent,
            keyed: vec![],
            outside: vec![],
            foreign: vec![],
            tested: Tested::AtItsEnd,
            awaited: false,
        });
        self.ops.push(Op::Enter(index));
        subtree.push(vec![]);
        outside.push(group.outside.clone());
        let mut slots = vec![];
        for element in &group.elements {
            match element {
                PathElement::Node(node) => {
                    let slot = self.slot(&node.binder, scope, graph)?;
                    slots.push(slot);
                    self.nodes.push(node.clone());
                    self.ops.push(Op::Node {
                        node: self.nodes.len() - 1,
                        slot,
                    });
                }
                PathElement::Edge(edge) => {
                    let slot = self.slot(&edge.binder, scope, graph)?;
                    slots.push(slot);
                    self.steps.push(group_edge_step(edge));
                    self.ops.push(Op::Edge {
                        step: self.steps.len() - 1,
                        slot,
                    });
                }
                PathElement::Group(inner) => {
                    let inner = self.group(inner, scope, Some(index), subtree, outside, graph)?;
                    slots.extend(subtree[inner].iter().copied());
                }
            }
        }
        self.groups[index].exit = self.ops.len();
        self.ops.push(Op::Exit(index));
        slots.sort_unstable();
        slots.dedup();
        subtree[index] = slots;
        Ok(index)
    }

    /// Finds the variables `binders`, which the WHERE of group `g` reads from outside the group,
    /// and when the last of them is bound.
    fn read_outside(&mut self, g: usize, binders: Vec<BindSpec<GT>>) -> Result<(), &'static str> {
        for binder in binders {
            let Some(slot) = self.slots.get(&binder).copied() else {
                self.groups[g].tested = Tested::AfterJoin;
                self.groups[g].foreign.push(binder);
                continue;
            };
            let scope = self.slot_scope[usize::from(slot)];
            let mut around = self.groups[g].parent;
            while let Some(group) = around.filter(|group| *group != scope) {
                around = self.groups[group].parent;
            }
            let first = self.ops.iter().position(|op| {
                matches!(op, Op::Node { slot: s, .. } | Op::Edge { slot: s, .. } if *s == slot)
            });
            let (Some(_), Some(first), true) = (around, first, self.groups[g].scope == g) else {
                return Err("a WHERE that reads a variable from outside where it binds no element");
            };
            let after = first > self.groups[g].exit;
            let info = &mut self.groups[g];
            info.outside.push((slot, after));
            // Groups have their numbers in the order they open, so the outermost is the least.
            info.tested = match info.tested {
                Tested::AtItsEnd if after => Tested::AtEndOf(scope),
                Tested::AtEndOf(other) if after => Tested::AtEndOf(other.min(scope)),
                tested => tested,
            };
            if !self.joined.contains(&slot) {
                self.joined.push(slot);
            }
        }
        Ok(())
    }

    fn slot<G: GraphEngine<GT>>(
        &mut self,
        binder: &BindSpec<GT>,
        scope: usize,
        graph: &G,
    ) -> Result<Slot, &'static str> {
        if let Some(slot) = self.slots.get(binder) {
            return Ok(*slot);
        }
        let slot = Slot::try_from(self.binders.len())
            .map_err(|_| "a path pattern with too many variables")?;
        let name = graph.binder_name(binder);
        self.named.push(!name.is_anon());
        self.binders.push(binder.clone());
        self.slot_scope.push(scope);
        self.slots.insert(binder.clone(), slot);
        Ok(slot)
    }
}

/// The step that matches edge pattern `edge` of a group: its direction and edge filter, with
/// no test on either node, since the group's node patterns test them in place. The search and
/// the unrolled count expand this same step.
pub(crate) fn group_edge_step<GT: GraphTypes>(edge: &EdgeStep<GT>) -> TripleStepMatch<GT> {
    let any = || NodeFilter {
        label: LabelFilter::Always,
        filter: ValueFilter::Always,
    };
    TripleStepMatch {
        binders: (
            edge.binder.clone(),
            edge.binder.clone(),
            edge.binder.clone(),
        ),
        spec: TripleStepFilter {
            dir: edge.dir,
            triple: TripleFilter {
                lhs: any(),
                e: edge.edge.clone(),
                rhs: any(),
            },
        },
        filter: ValueFilter::Always,
        path_mode: PathMode::Walk,
    }
}

/// How deep groups nest inside `group`, without recursion: 0 for none.
fn depth<GT: GraphTypes>(group: &PathGroup<GT>) -> usize {
    let mut deepest = 0;
    let mut stack = vec![(group, 0usize)];
    while let Some((g, d)) = stack.pop() {
        deepest = deepest.max(d);
        for element in &g.elements {
            if let PathElement::Group(inner) = element {
                stack.push((inner, d + 1));
            }
        }
    }
    deepest
}

impl<GT: GraphTypes> PathProgram<GT> {
    /// Whether a WHERE inside this path pattern reads a variable of another one.
    fn waits_for_join(&self) -> bool {
        self.groups.iter().any(|g| g.tested == Tested::AfterJoin)
    }

    /// The size of the program, which building it took time in proportion to.
    pub(crate) fn size(&self) -> usize {
        self.ops.len().saturating_add(self.binders.len())
    }
}

/// One open repetition of a group.
#[derive(Debug, Clone)]
struct Instance {
    group: usize,
    /// The length of the path log, and the number of edges, when it opened. The number of
    /// edges is also the position of its first vertex.
    log_start: usize,
    edge_start: u32,
    /// For SIMPLE: its first vertex came round again, so it can take no further edge.
    closed: bool,
}

/// A repetition whose WHERE waits for a variable declared after it, or in another path pattern.
#[derive(Debug, Clone, Copy)]
struct Noted {
    group: usize,
    /// Its entries in the path log.
    start: usize,
    end: usize,
}

/// What the WHERE of one repetition reads: single elements and lists, by slot.
struct Reads<'s, GT: GraphTypes> {
    singles: Vec<(Slot, &'s Item<GT>)>,
    groups: Vec<(Slot, Vec<&'s Item<GT>>)>,
}

/// A change to undo when the search backtracks. The path log and the number of edges have no
/// entry: a [`Frame`] keeps their lengths.
#[derive(Debug)]
enum Undo<GT: GraphTypes> {
    Bound(Slot, Option<Item<GT>>),
    CountPush,
    CountPop(u32),
    CountSet(u32),
    InstancePush,
    InstancePop(Instance),
    Closed(usize),
    Noted,
    LastEdge(GT::EdgeId, Option<u32>),
    LastVertex(GT::NodeId, Option<u32>),
}

/// A choice not yet tried.
#[derive(Debug)]
enum Resume<GT: GraphTypes> {
    /// The rest of the edges found at `pc`: those of [`Search::steps`] from `next` to its end,
    /// once the frames after this one are gone. It had `start` steps before them.
    Edge {
        pc: usize,
        start: usize,
        next: usize,
    },
    /// One more repetition of `group`, at `vertex`.
    Repeat { group: usize, vertex: GT::NodeId },
}

#[derive(Debug)]
struct Frame<GT: GraphTypes> {
    /// The lengths of the undo log and the path log, and the number of edges, when the choice was
    /// made.
    mark: usize,
    log: usize,
    edges: u32,
    resume: Resume<GT>,
}

/// The state of one search of a [`PathProgram`].
pub(crate) struct Search<'p, GT: GraphTypes, G: GraphEngine<GT>> {
    program: &'p PathProgram<GT>,
    graph: &'p G,
    /// Under `MATCH DIFFERENT EDGES`, no edge may repeat anywhere in the path.
    different_edges: bool,
    log: Vec<(Slot, Item<GT>)>,
    /// The element of each slot that the program binds more than once.
    bound: Vec<Option<Item<GT>>>,
    counts: Vec<u32>,
    /// The open repetitions, of the groups whose mode or WHERE looks back at one. A selective
    /// search keeps every one.
    instances: Vec<Instance>,
    noted: Vec<Noted>,
    /// The latest position of each edge and each vertex on the path, kept when a path mode looks
    /// at them.
    last_edge: FxHashMap<GT::EdgeId, u32>,
    last_vertex: FxHashMap<GT::NodeId, u32>,
    tracks_edges: bool,
    tracks_vertices: bool,
    edges: u32,
    undo: Vec<Undo<GT>>,
    frames: Vec<Frame<GT>>,
    /// The steps of every [`Resume::Edge`], the last one's at the end.
    steps: Steps<GT>,
    /// The paths found.
    rows: Paths<GT>,
    /// The places in `rows` of the paths with each hash, when the program may give a path twice.
    distinct: FxHashMap<u64, SmallVec<[usize; 1]>>,
    /// For each row, its tests that wait for the join ([`WaitingTests::ways`]). Empty when the
    /// program has none.
    ways: Vec<Vec<Vec<RepetitionTest<GT>>>>,
    /// For a selective path pattern: the hash of the reduced path at each entry of the log, and
    /// what the search has selected.
    hashes: Vec<u64>,
    select: Option<Selection<GT>>,
}

impl<'p, GT: GraphTypes, G: GraphEngine<GT>> Search<'p, GT, G> {
    pub(crate) fn new(program: &'p PathProgram<GT>, graph: &'p G, different_edges: bool) -> Self {
        let has = |modes: &[PathMode]| program.groups.iter().any(|g| modes.contains(&g.mode));
        Search {
            tracks_edges: different_edges || has(&[PathMode::Trail]),
            tracks_vertices: has(&[PathMode::Acyclic, PathMode::Simple]),
            program,
            graph,
            different_edges,
            log: vec![],
            bound: vec![None; program.binders.len()],
            counts: vec![],
            instances: vec![],
            noted: vec![],
            last_edge: FxHashMap::default(),
            last_vertex: FxHashMap::default(),
            edges: 0,
            undo: vec![],
            frames: vec![],
            steps: vec![],
            rows: Paths::new(program.binders.len()),
            distinct: FxHashMap::default(),
            ways: vec![],
            hashes: vec![],
            select: None,
        }
    }

    /// Every path of the program, reduced and once each (§4.7.6, §9.6 GR 14), from the nodes
    /// that match the first node pattern, which are `heads` when given.
    pub(crate) fn run(
        mut self,
        heads: Option<Vec<GT::NodeId>>,
    ) -> Result<PathPatternBinding<GT>, Stop> {
        let Some(Op::Node { node, .. }) = self.program.ops.get(HEAD).copied() else {
            return Err(self.graph.invalid_plan("a path pattern with no first node"));
        };
        let heads = match heads {
            None => self.graph.heads(&self.program.nodes[node])?,
            Some(heads) => heads,
        };
        for head in heads {
            self.reset();
            self.start(&head);
            self.drive(head)?;
        }
        Ok(self.binding())
    }

    /// The place of the path that was just added to [`Self::rows`], and whether it is new. A path
    /// that is there already is removed again.
    fn placed(&mut self) -> (usize, bool) {
        let last = self.rows.len().saturating_sub(1);
        let (true, Some(row)) = (self.program.repeats, self.rows.get(last)) else {
            return (last, true);
        };
        let mut hasher = FxHasher::default();
        row.hash(&mut hasher);
        let places = self.distinct.entry(hasher.finish()).or_default();
        match places.iter().find(|at| self.rows.get(**at) == Some(row)) {
            Some(at) => {
                let at = *at;
                self.rows.pop();
                (at, false)
            }
            None => {
                places.push(last);
                (last, true)
            }
        }
    }

    /// Starts a path at `head`.
    fn start(&mut self, head: &GT::NodeId) {
        if self.tracks_vertices {
            self.last_vertex.insert(head.clone(), 0);
        }
    }

    fn reset(&mut self) {
        self.log.clear();
        self.bound.iter_mut().for_each(|b| *b = None);
        self.counts.clear();
        self.instances.clear();
        self.noted.clear();
        self.last_edge.clear();
        self.last_vertex.clear();
        self.edges = 0;
        self.undo.clear();
        self.frames.clear();
        self.steps.clear();
        self.hashes.clear();
    }

    /// Appends `item`, bound to `slot`, to the path log.
    fn push_log(&mut self, slot: Slot, item: Item<GT>) {
        if self.select.is_some() {
            let hash = self.reduced_hash(slot, &item);
            self.hashes.push(hash);
        }
        self.log.push((slot, item));
    }

    /// The hash of the reduced path (§9.6 GR 13c) once `item`, bound to `slot`, is appended
    /// to the log. Two paths that reduce to one binding have one hash. A node after a node is
    /// the same vertex, so it adds nothing unless it binds a name.
    fn reduced_hash(&self, slot: Slot, item: &Item<GT>) -> u64 {
        let previous = self.hashes.last().copied().unwrap_or(0);
        let mut hasher = FxHasher::default();
        previous.hash(&mut hasher);
        let mut changed = false;
        match item {
            Item::Edge(edge) => {
                1u8.hash(&mut hasher);
                edge.hash(&mut hasher);
                changed = true;
            }
            Item::Node(node) => {
                if !matches!(self.log.last(), Some((_, Item::Node(_)))) {
                    2u8.hash(&mut hasher);
                    node.hash(&mut hasher);
                    changed = true;
                }
            }
        }
        if self.program.named[usize::from(slot)] {
            3u8.hash(&mut hasher);
            slot.hash(&mut hasher);
            self.edges.hash(&mut hasher);
            matches!(item, Item::Edge(_)).hash(&mut hasher);
            changed = true;
        }
        if changed {
            hasher.finish()
        } else {
            previous
        }
    }

    fn undo_to(&mut self, mark: usize) {
        while self.undo.len() > mark {
            match self.undo.pop() {
                Some(Undo::Bound(slot, previous)) => self.bound[usize::from(slot)] = previous,
                Some(Undo::CountPush) => {
                    self.counts.pop();
                }
                Some(Undo::CountPop(count)) => self.counts.push(count),
                Some(Undo::CountSet(count)) => {
                    if let Some(c) = self.counts.last_mut() {
                        *c = count;
                    }
                }
                Some(Undo::InstancePush) => {
                    self.instances.pop();
                }
                Some(Undo::InstancePop(instance)) => self.instances.push(instance),
                Some(Undo::Closed(i)) => self.instances[i].closed = false,
                Some(Undo::Noted) => {
                    self.noted.pop();
                }
                Some(Undo::LastEdge(edge, previous)) => match previous {
                    Some(p) => {
                        self.last_edge.insert(edge, p);
                    }
                    None => {
                        self.last_edge.remove(&edge);
                    }
                },
                Some(Undo::LastVertex(node, previous)) => match previous {
                    Some(p) => {
                        self.last_vertex.insert(node, p);
                    }
                    None => {
                        self.last_vertex.remove(&node);
                    }
                },
                None => {}
            }
        }
    }

    fn push_frame(&mut self, resume: Resume<GT>) {
        self.frames.push(Frame {
            mark: self.undo.len(),
            log: self.log.len(),
            edges: self.edges,
            resume,
        });
        self.graph.note_depth(self.frames.len());
    }

    /// Runs the program from `head` until every choice is tried.
    fn drive(&mut self, head: GT::NodeId) -> Result<(), Stop> {
        let ops = &self.program.ops;
        let mut current = Some((0usize, head));
        loop {
            let (pc, vertex) = match current.take() {
                Some(c) => c,
                None => {
                    let Some(frame) = self.frames.last_mut() else {
                        return Ok(());
                    };
                    let (mark, log, edges) = (frame.mark, frame.log, frame.edges);
                    let resume = match &mut frame.resume {
                        Resume::Edge { pc, start, next } => {
                            let (edge, node) = self.steps[*next].clone();
                            let pc = *pc;
                            *next += 1;
                            if *next == self.steps.len() {
                                self.steps.truncate(*start);
                                self.frames.pop();
                            }
                            Ok((pc, edge, node))
                        }
                        Resume::Repeat { group, vertex } => {
                            let repeat = (*group, vertex.clone());
                            self.frames.pop();
                            Err(repeat)
                        }
                    };
                    self.undo_to(mark);
                    self.log.truncate(log);
                    self.hashes.truncate(log);
                    self.edges = edges;
                    match resume {
                        Ok((pc, edge, node)) => {
                            if self.take_edge(pc, edge, node.clone())? {
                                current = Some((pc + 1, node));
                            }
                        }
                        Err((group, vertex)) => {
                            self.start_repetition(group)?;
                            current = Some((self.program.groups[group].enter + 1, vertex));
                        }
                    }
                    continue;
                }
            };
            match ops[pc] {
                Op::Enter(group) => {
                    self.graph.charge(1)?;
                    self.counts.push(0);
                    self.undo.push(Undo::CountPush);
                    current = self.decide(group, vertex)?;
                }
                Op::Exit(group) => {
                    self.graph.charge(1)?;
                    if !self.end_repetition(group)? {
                        continue;
                    }
                    if self.scoped(group) {
                        if let Some(instance) = self.instances.pop() {
                            self.undo.push(Undo::InstancePop(instance));
                        }
                    }
                    if let Some(count) = self.counts.last_mut() {
                        self.undo.push(Undo::CountSet(*count));
                        *count = count.saturating_add(1);
                    }
                    current = self.decide(group, vertex)?;
                }
                Op::Node { node, slot } => {
                    // The first node pattern is the head, which the node scan has tested.
                    if pc != HEAD && !self.graph.check_node(&self.program.nodes[node], &vertex)? {
                        continue;
                    }
                    if !self.bind(slot, Item::Node(vertex.clone())) {
                        continue;
                    }
                    self.push_log(slot, Item::Node(vertex.clone()));
                    current = Some((pc + 1, vertex));
                }
                Op::Edge { step, .. } => {
                    if self.select.is_some() && !self.selective_step(pc, &vertex)? {
                        continue;
                    }
                    let start = self.steps.len();
                    let step = &self.program.steps[step];
                    self.graph.expand_into(&vertex, step, &mut self.steps)?;
                    if self.steps.len() > start {
                        self.push_frame(Resume::Edge {
                            pc,
                            start,
                            next: start,
                        });
                    }
                }
                Op::End if self.select.is_some() => {
                    if self.select_path()? {
                        return Ok(());
                    }
                }
                Op::End => self.store()?,
            }
        }
    }

    /// After `group` has repeated `count` times: leave it, repeat it, or both, the second as a
    /// choice for later.
    fn decide(
        &mut self,
        group: usize,
        vertex: GT::NodeId,
    ) -> Result<Option<(usize, GT::NodeId)>, Stop> {
        let info = &self.program.groups[group];
        let count = self.counts.last().copied().unwrap_or(0);
        let leave = count >= info.lower;
        let repeat = info.upper.is_none_or(|upper| count < upper);
        if leave && repeat {
            self.push_frame(Resume::Repeat {
                group,
                vertex: vertex.clone(),
            });
        }
        if leave {
            self.counts.pop();
            self.undo.push(Undo::CountPop(count));
            return Ok(Some((info.exit + 1, vertex)));
        }
        if repeat {
            self.start_repetition(group)?;
            return Ok(Some((info.enter + 1, vertex)));
        }
        Ok(None)
    }

    /// Whether an open repetition of `group` is kept in [`Self::instances`].
    fn scoped(&self, group: usize) -> bool {
        let info = &self.program.groups[group];
        let looks_back = info.mode != PathMode::Walk || !matches!(info.filter, ValueFilter::Always);
        looks_back || info.awaited || self.select.is_some()
    }

    /// Opens one more repetition of `group`: its own mode scope, and its variables unbound.
    fn start_repetition(&mut self, group: usize) -> Result<(), Stop> {
        let info = &self.program.groups[group];
        self.graph
            .charge(1usize.saturating_add(info.resets.len()))?;
        if self.scoped(group) {
            self.instances.push(Instance {
                group,
                log_start: self.log.len(),
                edge_start: self.edges,
                closed: false,
            });
            self.undo.push(Undo::InstancePush);
        }
        for slot in &info.resets {
            let s = usize::from(*slot);
            if let Some(previous) = self.bound[s].take() {
                self.undo.push(Undo::Bound(*slot, Some(previous)));
            }
        }
        Ok(())
    }

    /// Binds `slot` to `item`, or checks that a variable bound before in this repetition binds
    /// the same element: a variable declared twice is a join (§4.7.4).
    fn bind(&mut self, slot: Slot, item: Item<GT>) -> bool {
        if !self.program.joined.contains(&slot) {
            return true;
        }
        let s = usize::from(slot);
        match &self.bound[s] {
            Some(previous) => *previous == item,
            None => {
                self.bound[s] = Some(item);
                self.undo.push(Undo::Bound(slot, None));
                true
            }
        }
    }

    /// Takes `edge` to `node` for the edge step at `pc`, unless a path mode forbids it
    /// (§9.6 GR 16d). Each restrictive mode applies within each open repetition of the group
    /// that declares it; DIFFERENT EDGES applies to the whole path.
    fn take_edge(&mut self, pc: usize, edge: GT::EdgeId, node: GT::NodeId) -> Result<bool, Stop> {
        let Op::Edge { slot, .. } = self.program.ops[pc] else {
            return Err(self
                .graph
                .invalid_plan("an edge choice at a step that is not an edge"));
        };
        let edge_at = self.tracks_edges.then(|| self.last_edge.get(&edge));
        let previous_edge = edge_at.flatten().copied();
        let vertex_at = self.tracks_vertices.then(|| self.last_vertex.get(&node));
        let previous_vertex = vertex_at.flatten().copied();
        if self.different_edges && previous_edge.is_some() {
            return Ok(false);
        }
        let mut closes: Vec<usize> = vec![];
        for (i, instance) in self.instances.iter().enumerate() {
            let start = instance.edge_start;
            let seen = |p: Option<u32>| p.is_some_and(|p| p >= start);
            match self.program.groups[instance.group].mode {
                // No restriction.
                PathMode::Walk => {}
                // No edge twice.
                PathMode::Trail => {
                    if seen(previous_edge) {
                        return Ok(false);
                    }
                }
                // No vertex twice.
                PathMode::Acyclic => {
                    if seen(previous_vertex) {
                        return Ok(false);
                    }
                }
                // No vertex twice, except the first, as the last.
                PathMode::Simple => {
                    if instance.closed {
                        return Ok(false);
                    }
                    if let Some(p) = previous_vertex.filter(|p| *p >= start) {
                        if p > start {
                            return Ok(false);
                        }
                        closes.push(i);
                    }
                }
            }
        }
        if !self.bind(slot, Item::Edge(edge.clone())) {
            return Ok(false);
        }
        self.push_log(slot, Item::Edge(edge.clone()));
        if self.tracks_edges {
            self.undo.push(Undo::LastEdge(edge.clone(), previous_edge));
            self.last_edge.insert(edge, self.edges);
        }
        self.edges = self.edges.saturating_add(1);
        if self.tracks_vertices {
            self.undo
                .push(Undo::LastVertex(node.clone(), previous_vertex));
            self.last_vertex.insert(node, self.edges);
        }
        for i in closes {
            self.instances[i].closed = true;
            self.undo.push(Undo::Closed(i));
        }
        Ok(true)
    }

    /// Whether the search may go on as a repetition of `group` ends: the WHERE of the group holds,
    /// and so does each WHERE of a repetition inside it that waited for this end.
    fn end_repetition(&mut self, group: usize) -> Result<bool, Stop> {
        let info = &self.program.groups[group];
        let start = self.instances.last().map_or(0, |i| i.log_start);
        let noted = match info.awaited {
            true => self.noted.len(),
            false => 0,
        };
        for i in (0..noted).rev() {
            let noted = self.noted[i];
            if noted.start < start {
                break;
            }
            self.graph.charge(1)?;
            let tested = self.program.groups[noted.group].tested;
            if tested == Tested::AtEndOf(group) && !self.where_holds(noted)? {
                return Ok(false);
            }
        }
        if matches!(info.filter, ValueFilter::Always) {
            return Ok(true);
        }
        let ended = Noted {
            group,
            start,
            end: self.log.len(),
        };
        if info.tested == Tested::AtItsEnd {
            return self.where_holds(ended);
        }
        self.graph.charge(1)?;
        self.noted.push(ended);
        self.undo.push(Undo::Noted);
        Ok(true)
    }

    /// Whether the WHERE of the repetition `ended` holds.
    fn where_holds(&self, ended: Noted) -> Result<bool, Stop> {
        let read = self.where_reads(ended)?;
        let binder = |slot: &Slot| &self.program.binders[usize::from(*slot)];
        let singles: Vec<_> = read
            .singles
            .iter()
            .map(|(slot, item)| (binder(slot), item.element()))
            .collect();
        let groups: Vec<_> = read
            .groups
            .iter()
            .map(|(slot, items)| (binder(slot), items.iter().map(|i| i.element()).collect()))
            .collect();
        let filter = &self.program.groups[ended.group].filter;
        Ok(self.graph.filter_bound(&singles, &groups, filter))
    }

    /// What the WHERE of the repetition `ended` reads in this path. It sees the variables declared
    /// in the group: each one bound in the repetition as one element, and each one under a
    /// quantifier inside it as the list of its elements. A variable declared outside the group
    /// has the element of the repetition around this one: the nearest in the path before or after
    /// it (§9.9 GR 4).
    fn where_reads(&self, ended: Noted) -> Result<Reads<'_, GT>, Stop> {
        let info = &self.program.groups[ended.group];
        let span = &self.log[ended.start..ended.end];
        // One pass over the repetition's log sorts each entry into its slot: charged first.
        self.graph.charge(span.len())?;
        // The tables have one entry per variable the WHERE sees, so they are charged too.
        let seen = &info.seen;
        self.graph.charge(seen.len())?;
        let mut first: Vec<Option<&Item<GT>>> = vec![None; seen.len()];
        let mut all: Vec<Vec<&Item<GT>>> = vec![vec![]; seen.len()];
        for (slot, item) in span {
            if let Ok(i) = seen.binary_search(slot) {
                first[i].get_or_insert(item);
                all[i].push(item);
            }
        }
        let at = |slot: &Slot| seen.binary_search(slot).ok();
        let mut singles: Vec<(Slot, &Item<GT>)> = info
            .singles
            .iter()
            .filter_map(|slot| Some((*slot, first[at(slot)?]?)))
            .collect();
        for (slot, after) in &info.outside {
            // At the end of the repetition itself, the variable is still bound.
            let item = match (after, ended.end == self.log.len()) {
                (false, true) => self.bound[usize::from(*slot)].as_ref(),
                (false, false) => self.nearest(self.log[..ended.start].iter().rev(), *slot)?,
                (true, _) => self.nearest(self.log[ended.end..].iter(), *slot)?,
            };
            singles.extend(item.map(|item| (*slot, item)));
        }
        let groups = info
            .groups
            .iter()
            .map(|slot| (*slot, at(slot).map(|i| all[i].clone()).unwrap_or_default()))
            .collect();
        Ok(Reads { singles, groups })
    }

    /// The first element of `entries` that `slot` binds. Each entry passed costs one unit.
    fn nearest<'s>(
        &'s self,
        entries: impl Iterator<Item = &'s (Slot, Item<GT>)>,
        slot: Slot,
    ) -> Result<Option<&'s Item<GT>>, Stop> {
        for (s, item) in entries {
            self.graph.charge(1)?;
            if *s == slot {
                return Ok(Some(item));
            }
        }
        Ok(None)
    }

    /// The tests of this path that wait for the join. Each element kept costs one unit.
    fn waiting_tests(&self) -> Result<Vec<RepetitionTest<GT>>, Stop> {
        let mut tests: Vec<RepetitionTest<GT>> = vec![];
        for noted in &self.noted {
            self.graph.charge(1)?;
            if self.program.groups[noted.group].tested != Tested::AfterJoin {
                continue;
            }
            let read = self.where_reads(*noted)?;
            let kept = read.groups.iter().map(|(_, items)| items.len());
            self.graph
                .charge(kept.fold(read.singles.len(), usize::saturating_add))?;
            let own = |items: &[&Item<GT>]| items.iter().map(|i| (*i).clone()).collect();
            tests.push(RepetitionTest {
                group: noted.group,
                singles: read
                    .singles
                    .into_iter()
                    .map(|(slot, item)| (slot, item.clone()))
                    .collect(),
                groups: read
                    .groups
                    .iter()
                    .map(|(slot, items)| (*slot, own(items)))
                    .collect(),
            });
        }
        Ok(tests)
    }

    /// Stores the path found, reduced: consecutive nodes on one vertex become one position,
    /// with the named variables bound there (§9.6 GR 13c, GR 14). Storing costs one unit for
    /// each node and edge copied.
    fn store(&mut self) -> Result<(), Stop> {
        if !self.reduced_row()? {
            return Ok(());
        }
        if !self.program.waits_for_join() {
            self.placed();
            return Ok(());
        }
        let tests = self.waiting_tests()?;
        let (index, _) = self.placed();
        match self.ways.get_mut(index) {
            None => self.ways.push(vec![tests]),
            Some(ways) => {
                self.graph.charge(ways.len())?;
                if !ways.contains(&tests) {
                    ways.push(tests);
                }
            }
        }
        Ok(())
    }

    /// Adds the path found to [`Self::rows`], reduced, with its cost charged. `false` when there is
    /// none.
    fn reduced_row(&mut self) -> Result<bool, Stop> {
        // Copying the path reads every entry of the log and writes a row of its nodes, edges
        // and names, and the first position of each variable: charged before any of it.
        let entries = self.log.len().saturating_add(self.program.binders.len());
        self.graph.charge(entries)?;
        let mut head = None;
        let mut position: u32 = 0;
        let mut edge = None;
        for (slot, item) in &self.log {
            match item {
                Item::Node(node) => {
                    if head.is_none() {
                        head = Some(node);
                    } else if let Some(e) = edge.take() {
                        self.rows.push_step(e, node.clone());
                        position = position.saturating_add(1);
                    }
                }
                Item::Edge(e) => {
                    edge = Some(e.clone());
                    position = position.saturating_add(1);
                }
            }
            // Each elementary binding of a named variable is kept, even one at the same position
            // as the one before: a variable bound in two repetitions at one vertex binds it
            // twice (§9.6 GR 11, GR 14).
            if self.program.named[usize::from(*slot)] {
                self.rows.push_name(position, *slot);
            }
        }
        let Some(head) = head else {
            return Ok(false);
        };
        self.rows.end_path(head.clone());
        let steps = usize::try_from(position / 2).unwrap_or(usize::MAX);
        self.graph
            .count_stored(1usize.saturating_add(steps.saturating_mul(2)));
        Ok(true)
    }
}

/// The search of a selective path pattern (SQL/PGQ §9.8), from one source at a time.
///
/// Each source runs the depth-first search of [`Search`] with a growing depth limit: pass `d`
/// takes no edge past `d` edges and selects only paths of exactly `d` edges. So paths reach
/// the selection in order of length, and among paths of one length in the order the search
/// reaches them, as a breadth-first search would. Memory stays in proportion to one path.
///
/// A key prunes the search: two partial paths with one key have the same continuations, so
/// only the first `N` distinct ones at a key can lead to a selected path, or for `SHORTEST N
/// GROUPS` the ones at its first `N` lengths. The key holds the path's place in the program,
/// its vertex, its quantifier counts up to their lower bounds, the elements a later join
/// reads, and for each open scope what its later steps depend on: for a scope with a WHERE,
/// the elements of the variables the WHERE can read, and for a restrictive mode or
/// `DIFFERENT EDGES`, the set of edges or vertices used. A WHERE reads only singles and
/// bounded group variables (§10.10 SR 4), so there are finitely many keys, and the search
/// stops without the budget.
///
/// Every field is owned and scoped to one source, so sources could run on other threads.
pub(crate) struct Selection<GT: GraphTypes> {
    kind: SearchKind,
    count: u32,
    /// The depth of the current pass, in edges.
    limit: u32,
    /// Whether a partial path of the pass reached `limit` edges and may go on, so that another
    /// pass is needed.
    reached: bool,
    keys: FxHashMap<Key<GT>, Admitted>,
    /// The selected paths of each partition, by its last vertex: the source is fixed.
    partitions: FxHashMap<GT::NodeId, Kept>,
    /// The vertices the last node pattern matches, when it has a label or a WHERE: once
    /// each has a full partition, the source is done.
    targets: Option<FxHashSet<GT::NodeId>>,
    full: usize,
    /// Every target has a full partition.
    done: bool,
}

/// What a partition has selected.
#[derive(Debug, Default, Clone, Copy)]
struct Kept {
    paths: u32,
    groups: u32,
    last_len: u32,
    full: bool,
}

/// What a key has admitted (see [`Selection`]).
#[derive(Debug)]
enum Admitted {
    /// For `ANY N` and `SHORTEST N PATHS`: the hashes of the reduced partial paths admitted at
    /// each length, and how many distinct ones in all.
    Paths {
        lengths: SmallVec<[(u32, SmallVec<[u64; 2]>); 2]>,
        distinct: u32,
    },
    /// For `SHORTEST N GROUPS`: the lengths admitted.
    Groups { lengths: SmallVec<[u32; 2]> },
}

/// A partial path's state, as far as its continuations depend on it (see [`Selection`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key<GT: GraphTypes> {
    pc: usize,
    vertex: GT::NodeId,
    counts: SmallVec<[u32; 4]>,
    joined: SmallVec<[Option<Item<GT>>; 2]>,
    /// What each open scope with a restrictive mode or a WHERE holds, outermost first, and
    /// under `DIFFERENT EDGES` the edges of the whole path.
    scopes: Vec<ScopeKey<GT>>,
}

/// What a later step of an open scope depends on. A scope with a WHERE reads the elements of
/// the variables its WHERE can see. A restrictive mode reads only which elements the scope holds: TRAIL its edges,
/// ACYCLIC its vertices, SIMPLE its first vertex and the others. A set is listed in the order
/// of its elements' hashes, so two scopes with the same set compare equal, except when two
/// elements share a hash, which only prunes less.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ScopeKey<GT: GraphTypes> {
    /// For each slot a WHERE can read, its elements so far.
    Read(Vec<Vec<Item<GT>>>),
    /// The repetitions whose WHERE is still to be tested, each different one once: its group, and
    /// what the WHERE can read. As a set they are finitely many, however often the group repeats.
    Noted(Vec<(usize, Vec<Vec<Item<GT>>>)>),
    Edges(Vec<GT::EdgeId>),
    Vertices(Vec<GT::NodeId>),
    Simple {
        first: Option<GT::NodeId>,
        others: Vec<GT::NodeId>,
    },
}

impl<GT: GraphTypes> ScopeKey<GT> {
    fn len(&self) -> usize {
        match self {
            ScopeKey::Read(read) => read.iter().fold(0usize, |n, r| n.saturating_add(r.len())),
            ScopeKey::Noted(noted) => (noted.iter().flat_map(|(_, read)| read))
                .fold(noted.len(), |n, r| n.saturating_add(r.len())),
            ScopeKey::Edges(e) => e.len(),
            ScopeKey::Vertices(v) => v.len(),
            ScopeKey::Simple { others, .. } => others.len().saturating_add(1),
        }
    }
}

/// What the WHERE at the end of `info`'s group can read of the entries `span` of a repetition:
/// each keyed slot's elements, the first one for a single. One pass over the span.
fn keyed_items<GT: GraphTypes>(
    info: &GroupInfo<GT>,
    span: &[(Slot, Item<GT>)],
) -> Vec<Vec<Item<GT>>> {
    let mut read: Vec<Vec<Item<GT>>> = vec![vec![]; info.keyed.len()];
    for (slot, item) in span {
        if let Some(at) = info.keyed.iter().position(|k| k == slot) {
            if read[at].is_empty() || !info.singles.contains(slot) {
                read[at].push(item.clone());
            }
        }
    }
    read
}

/// `items` in the order of their hashes.
fn by_hash<T: Hash>(mut items: Vec<T>) -> Vec<T> {
    let hash = |t: &T| {
        let mut hasher = FxHasher::default();
        t.hash(&mut hasher);
        hasher.finish()
    };
    items.sort_by_cached_key(hash);
    items
}

/// The vertices of a log span, once per position: its first vertex, then each vertex an edge
/// reaches. Its edges, in order.
#[allow(clippy::type_complexity)]
fn positions<GT: GraphTypes>(
    span: &[(Slot, Item<GT>)],
) -> (Option<GT::NodeId>, Vec<GT::NodeId>, Vec<GT::EdgeId>) {
    let mut first = None;
    let mut after = vec![];
    let mut edges = vec![];
    let mut after_edge = false;
    for (_, item) in span {
        match item {
            Item::Edge(e) => {
                edges.push(e.clone());
                after_edge = true;
            }
            Item::Node(n) => {
                if after_edge {
                    after.push(n.clone());
                    after_edge = false;
                } else if first.is_none() && after.is_empty() && edges.is_empty() {
                    first = Some(n.clone());
                }
            }
        }
    }
    (first, after, edges)
}

impl<GT: GraphTypes> Key<GT> {
    /// Its size, the units of work building, hashing or storing it costs.
    fn size(&self) -> usize {
        self.scopes.iter().fold(
            2usize
                .saturating_add(self.counts.len())
                .saturating_add(self.joined.len()),
            |n, scope| n.saturating_add(scope.len()).saturating_add(1),
        )
    }
}

impl<GT: GraphTypes> Selection<GT> {
    fn new(prefix: SearchPrefix) -> Self {
        Selection {
            kind: prefix.kind,
            count: prefix.count.get(),
            limit: 0,
            reached: false,
            keys: FxHashMap::default(),
            partitions: FxHashMap::default(),
            targets: None,
            full: 0,
            done: false,
        }
    }

    /// Starts the search from a new source.
    fn reset_source(&mut self) {
        self.limit = 0;
        self.reached = false;
        self.keys.clear();
        self.partitions.clear();
        self.full = 0;
        self.done = false;
    }

    /// Whether the partial path with `key`, `length` edges and reduced hash `hash` may go on.
    /// A pass whose depth is `length` decides, in the order it reaches them; a later pass finds
    /// the same partial paths in the same order, and reads the decision.
    fn admit(&mut self, key: Key<GT>, length: u32, hash: u64) -> (bool, usize) {
        let deciding = length == self.limit;
        let count = self.count;
        let groups = self.kind == SearchKind::ShortestGroups;
        let mut stored = 0;
        let admitted = match self.keys.get_mut(&key) {
            Some(Admitted::Groups { lengths }) => {
                if lengths.contains(&length) {
                    true
                } else if deciding && (lengths.len() as u32) < count {
                    lengths.push(length);
                    stored = 1;
                    true
                } else {
                    false
                }
            }
            Some(Admitted::Paths { lengths, distinct }) => {
                let at = lengths.iter().position(|(l, _)| *l == length);
                if at.is_some_and(|i| lengths[i].1.contains(&hash)) {
                    // The same reduced path again, by another way through the program: it
                    // counts once.
                    true
                } else if deciding && *distinct < count {
                    match at {
                        Some(i) => lengths[i].1.push(hash),
                        None => lengths.push((length, SmallVec::from_slice(&[hash]))),
                    }
                    *distinct += 1;
                    stored = 1;
                    true
                } else {
                    false
                }
            }
            None if deciding => {
                stored = key.size().saturating_add(1);
                let admitted = if groups {
                    Admitted::Groups {
                        lengths: SmallVec::from_slice(&[length]),
                    }
                } else {
                    Admitted::Paths {
                        lengths: SmallVec::from_elem((length, SmallVec::from_slice(&[hash])), 1),
                        distinct: 1,
                    }
                };
                self.keys.insert(key, admitted);
                true
            }
            None => false,
        };
        (admitted, stored)
    }
}

impl<GT: GraphTypes, G: GraphEngine<GT>> Search<'_, GT, G> {
    /// The paths of a path pattern that the query reads only through its endpoints and
    /// whose duplicate rows it removes ([`crate::plan::PathPatternMatch::Reach`]: one
    /// path per pair of endpoints, from the multi-source search for `ANY`, where that search
    /// applies; every path, as [`Self::run`] finds them, elsewhere. With `ends_only`, that one
    /// path is not built, only its ends.
    ///
    /// `ANY` keeps one path of each partition, and a partition is a pair of endpoints
    /// (SQL/PGQ §9.8 GR 13), so its pairs are those of every path. [`msbfs::applies`] admits
    /// WALK, and under TRAIL, ACYCLIC and SIMPLE only the chain rule, where a shortest walk
    /// keeps the mode. Any other mode, and `DIFFERENT EDGES`, is matched path by path.
    pub(crate) fn run_reach(
        self,
        ends_only: bool,
        heads: Option<Vec<GT::NodeId>>,
    ) -> Result<PathPatternBinding<GT>, Stop> {
        let any = SearchPrefix::new(SearchKind::Any, std::num::NonZeroU32::MIN);
        let fast = !self.different_edges
            && fast_path_allowed()
            && msbfs::applies(self.program, &any, false).is_some();
        if fast {
            self.run_selective(any, heads, ends_only)
        } else {
            self.run(heads)
        }
    }

    /// The paths of a selective path pattern, selected per partition by `prefix` (SQL/PGQ
    /// §9.8 GR 12 and 13), in order of source, then of length. The sources are the nodes that
    /// match the first node pattern, which are `heads` when given.
    /// With `ends_only`, the query reads only the two ends of each path, and [`msbfs::run`] may
    /// leave out what is between them.
    pub(crate) fn run_selective(
        mut self,
        prefix: SearchPrefix,
        heads: Option<Vec<GT::NodeId>>,
        ends_only: bool,
    ) -> Result<PathPatternBinding<GT>, Stop> {
        if self.program.waits_for_join() {
            // §10.5 SR 8
            return Err(self
                .graph
                .invalid_plan("a selective path pattern that reads a variable of another one"));
        }
        let Some(Op::Node { node, .. }) = self.program.ops.get(HEAD).copied() else {
            return Err(self.graph.invalid_plan("a path pattern with no first node"));
        };
        let heads = match heads {
            None => self.graph.heads(&self.program.nodes[node])?,
            Some(heads) => heads,
        };
        let mut select = Selection::new(prefix);
        if let Some(last) = self.program.last_node {
            let spec = &self.program.nodes[last].spec;
            let open = matches!(spec.label, LabelFilter::Always)
                && matches!(spec.filter, ValueFilter::Always);
            if !open {
                let targets = self.graph.heads(&self.program.nodes[last])?;
                self.graph.charge(targets.len())?;
                select.targets = Some(targets.into_iter().collect());
            }
        }
        let fast = msbfs::applies(self.program, &prefix, self.different_edges)
            .filter(|_| fast_path_allowed());
        if let Some(fast) = fast {
            self.rows = msbfs::run(
                self.program,
                self.graph,
                prefix.kind,
                fast,
                ends_only,
                &heads,
                select.targets.as_ref(),
            )?;
            return Ok(self.binding());
        }
        self.select = Some(select);
        for head in heads {
            if let Some(select) = &mut self.select {
                select.reset_source();
            }
            loop {
                self.reset();
                if let Some(select) = &mut self.select {
                    select.reached = false;
                }
                self.start(&head);
                self.drive(head.clone())?;
                let Some(select) = &mut self.select else {
                    break;
                };
                if !select.done && select.kind == SearchKind::ShortestGroups {
                    // A partition with N lengths is full once a pass of a greater length
                    // begins: no later pass adds a path of those lengths.
                    self.graph.charge(select.partitions.len())?;
                    for kept in select.partitions.values_mut() {
                        if !kept.full && kept.groups >= select.count {
                            kept.full = true;
                            select.full += 1;
                        }
                    }
                    select.done = select
                        .targets
                        .as_ref()
                        .is_some_and(|t| select.full >= t.len());
                }
                if select.done || !select.reached {
                    break;
                }
                match select.limit.checked_add(1) {
                    Some(limit) => select.limit = limit,
                    None => return Err(self.graph.too_large()),
                }
            }
        }
        Ok(self.binding())
    }

    /// The paths found, as the binding of the path pattern.
    fn binding(self) -> PathPatternBinding<GT> {
        let group = (0..self.program.binders.len())
            .map(|s| self.program.named[s] && self.program.slot_scope[s] != 0)
            .collect();
        debug_assert_eq!(
            self.rows.iter().collect::<FxHashSet<_>>().len(),
            self.rows.len(),
            "a path pattern yielded a path twice"
        );
        PathPatternBinding {
            binders: self.program.binders.clone(),
            bindings: self.rows,
            slots: Some(PathSlots { group }),
            waiting: self.program.waits_for_join().then(|| WaitingTests {
                wheres: (self.program.groups.iter())
                    .map(|g| (g.filter.clone(), g.foreign.clone()))
                    .collect(),
                ways: self.ways,
            }),
        }
    }

    /// At the edge step `pc`, at `vertex`: whether the partial path may take an edge. A
    /// partial path at the pass's depth takes none, and notes that a deeper pass is needed if
    /// its key admits it.
    fn selective_step(&mut self, pc: usize, vertex: &GT::NodeId) -> Result<bool, Stop> {
        let length = self.edges;
        let Some(select) = &self.select else {
            return Ok(true);
        };
        let limit = select.limit;
        if length > limit {
            return Ok(false);
        }
        // Building the key reads each open scope's log once, charged first; hashing and keeping
        // it reads each of its elements.
        self.graph.charge(self.key_reads())?;
        let key = self.key(pc, vertex);
        self.graph.charge(key.size())?;
        let hash = self.hashes.last().copied().unwrap_or(0);
        let Some(select) = &mut self.select else {
            return Ok(false);
        };
        let (admitted, stored) = select.admit(key, length, hash);
        self.graph.charge(stored)?;
        if length == limit {
            if admitted {
                if let Some(select) = &mut self.select {
                    select.reached = true;
                }
            }
            return Ok(false);
        }
        Ok(admitted)
    }

    /// Which passes over an open scope's log [`Self::key`] makes: one for what a WHERE reads,
    /// and one for what a restrictive mode has used. [`Self::key_reads`] charges the same.
    fn key_passes(info: &GroupInfo<GT>) -> (bool, bool) {
        (
            !matches!(info.filter, ValueFilter::Always),
            info.mode != PathMode::Walk,
        )
    }

    /// The log entries [`Self::key`] reads: each pass over each open scope, and under
    /// `DIFFERENT EDGES` one over the whole path.
    fn key_reads(&self) -> usize {
        let mut reads = 0usize;
        for instance in &self.instances {
            let (read, mode) = Self::key_passes(&self.program.groups[instance.group]);
            let span = self.log.len().saturating_sub(instance.log_start);
            let passes = usize::from(read) + usize::from(mode);
            reads = reads.saturating_add(span.saturating_mul(passes));
        }
        if self.different_edges {
            reads = reads.saturating_add(self.log.len());
        }
        // Each one reads its own entries and looks back for the variables from outside.
        reads = reads.saturating_add(self.noted.len());
        for noted in self.waiting() {
            reads = reads.saturating_add(noted.end);
        }
        reads
    }

    /// The key of the partial path at `pc`, at `vertex` (see [`Selection`]).
    fn key(&self, pc: usize, vertex: &GT::NodeId) -> Key<GT> {
        let counts = self
            .instances
            .iter()
            .zip(&self.counts)
            .map(|(instance, count)| {
                let info = &self.program.groups[instance.group];
                match info.upper {
                    // Past its lower bound, an unbounded count no longer matters.
                    None => (*count).min(info.lower),
                    Some(_) => *count,
                }
            })
            .collect();
        let joined = self
            .program
            .joined
            .iter()
            .map(|slot| self.bound[usize::from(*slot)].clone())
            .collect();
        let mut scopes = vec![];
        for instance in &self.instances {
            let info = &self.program.groups[instance.group];
            let span = &self.log[instance.log_start..];
            let (read_pass, mode_pass) = Self::key_passes(info);
            if read_pass {
                scopes.push(ScopeKey::Read(keyed_items(info, span)));
            }
            match info.mode {
                _ if !mode_pass => {}
                PathMode::Walk => {}
                PathMode::Trail => scopes.push(ScopeKey::Edges(by_hash(positions(span).2))),
                PathMode::Acyclic => {
                    let (first, mut after, _) = positions(span);
                    after.extend(first);
                    scopes.push(ScopeKey::Vertices(by_hash(after)));
                }
                PathMode::Simple => {
                    let (first, after, _) = positions(span);
                    scopes.push(ScopeKey::Simple {
                        first,
                        others: by_hash(after),
                    });
                }
            }
        }
        if self.different_edges {
            scopes.push(ScopeKey::Edges(by_hash(positions(&self.log).2)));
        }
        if !self.noted.is_empty() {
            let mut waiting: Vec<_> = self.waiting().map(|n| self.noted_key(n)).collect();
            waiting = by_hash(waiting);
            waiting.dedup();
            scopes.push(ScopeKey::Noted(waiting));
        }
        Key {
            pc,
            vertex: vertex.clone(),
            counts,
            joined,
            scopes,
        }
    }

    /// The repetitions whose WHERE is still to be tested.
    fn waiting(&self) -> impl Iterator<Item = &Noted> {
        self.noted.iter().filter(|noted| {
            let tested = self.program.groups[noted.group].tested;
            self.instances
                .iter()
                .any(|open| tested == Tested::AtEndOf(open.group) && open.log_start <= noted.start)
        })
    }

    /// What the WHERE of a noted repetition can read of the path so far, as [`Self::key`] keys
    /// an open one.
    fn noted_key(&self, noted: &Noted) -> (usize, Vec<Vec<Item<GT>>>) {
        let info = &self.program.groups[noted.group];
        let before = info
            .outside
            .iter()
            .filter(|(_, after)| !after)
            .map(|(slot, _)| {
                let mut entries = self.log[..noted.start].iter().rev();
                let found = entries.find(|(s, _)| s == slot);
                found.map(|(_, item)| item.clone()).into_iter().collect()
            });
        let mut read = keyed_items(info, &self.log[noted.start..noted.end]);
        read.extend(before);
        (noted.group, read)
    }

    /// Selects the path found at `End`, if the pass is at its length and its partition takes
    /// it, and returns whether every target is done.
    fn select_path(&mut self) -> Result<bool, Stop> {
        let length = self.edges;
        match &self.select {
            Some(select) if select.limit == length => {}
            _ => return Ok(false),
        }
        if !self.reduced_row()? {
            return Ok(false);
        }
        let Some(target) = (self.rows.last()).map(|row| row.last().clone()) else {
            return Ok(false);
        };
        let Some(select) = &mut self.select else {
            return Ok(false);
        };
        let kept = match select.partitions.get(&target) {
            Some(kept) => *kept,
            None => {
                // A new partition is one entry.
                self.graph.charge(1)?;
                Kept::default()
            }
        };
        let takes = match select.kind {
            SearchKind::ShortestGroups => {
                (kept.groups > 0 && kept.last_len == length) || kept.groups < select.count
            }
            _ => kept.paths < select.count,
        };
        if !takes || kept.full {
            self.rows.pop();
            return Ok(false);
        }
        // A path counts once: §9.8 GR 10 and 11 select among distinct reduced bindings.
        if !self.placed().1 {
            return Ok(false);
        }
        let Some(select) = &mut self.select else {
            return Ok(false);
        };
        let mut kept = kept;
        kept.paths += 1;
        if kept.groups == 0 || kept.last_len != length {
            kept.groups += 1;
            kept.last_len = length;
        }
        if select.kind != SearchKind::ShortestGroups && kept.paths >= select.count {
            kept.full = true;
            select.full += 1;
            select.done = select
                .targets
                .as_ref()
                .is_some_and(|t| select.full >= t.len());
        }
        select.partitions.insert(target, kept);
        Ok(select.done)
    }
}
