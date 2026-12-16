//! The depth-first search of a path pattern with quantifiers, or with path modes on its parts
//! (SQL/PGQ §9.6, §9.7).
//!
//! A [`PathGroup`] tree compiles to a flat [`PathProgram`]: node tests, edge steps, and the
//! entry and exit of each group. [`Search`] runs it from each node that matches the first node
//! pattern, keeping every choice it has not tried on an explicit stack, never on the call
//! stack, and undoing its state through an undo log when it backtracks. Every action spends
//! work before it runs, so the budget bounds the search even past a planner bug.

use crate::eval::graph::engine::{GraphEngine, Stop};
use crate::eval::graph::plan::{
    BindSpec, GraphPlanConvert, LabelFilter, NodeFilter, NodeMatch, PathElement, PathGroup,
    PathMode, TripleFilter, TripleStepFilter, TripleStepMatch, ValueFilter,
};
use crate::eval::graph::result::{GraphElement, PathPatternBinding, PathPatternNodes, PathSlots};
use crate::eval::graph::string_graph::StringGraphTypes;
use crate::eval::graph::types::GraphTypes;
use crate::eval::EvalContext;
use indexmap::IndexSet;
use partiql_common::MAX_GRAPH_GROUP_DEPTH;
use partiql_logical::graph::bind_name::BindNameExt;
use rustc_hash::{FxBuildHasher, FxHashMap};

type FxIndexSet<T> = IndexSet<T, FxBuildHasher>;

/// The index of a variable in a program's table of binders.
pub(crate) type Slot = u16;

/// The position of the first node test of a program, the path's head, just after the root's
/// `Enter`. The node scan tests it, so the search does not test it again.
const HEAD: usize = 1;

/// A node or an edge on the path being searched.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Item<GT: GraphTypes> {
    Node(GT::NodeId),
    Edge(GT::EdgeId),
}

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
struct GroupInfo {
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
}

/// A path pattern compiled for [`Search`].
#[derive(Debug)]
pub(crate) struct PathProgram<GT: GraphTypes> {
    ops: Vec<Op>,
    nodes: Vec<NodeMatch<GT>>,
    steps: Vec<TripleStepMatch<GT>>,
    groups: Vec<GroupInfo>,
    /// The binder of each slot, in the order they first appear.
    binders: Vec<BindSpec<GT>>,
    /// Whether each slot is a named variable.
    named: Vec<bool>,
    /// The scope of each slot: see [`GroupInfo::scope`].
    slot_scope: Vec<usize>,
    /// The slot of each binder.
    slots: FxHashMap<BindSpec<GT>, Slot>,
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
        };
        let mut subtree = vec![];
        program.group(root, 0, &mut subtree, graph)?;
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
        Ok(program)
    }

    fn group<G: GraphEngine<GT>>(
        &mut self,
        group: &PathGroup<GT>,
        parent_scope: usize,
        subtree: &mut Vec<Vec<Slot>>,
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
        });
        self.ops.push(Op::Enter(index));
        subtree.push(vec![]);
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
                    let any = || NodeFilter {
                        label: LabelFilter::Always,
                        filter: ValueFilter::Always,
                    };
                    self.steps.push(TripleStepMatch {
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
                    });
                    self.ops.push(Op::Edge {
                        step: self.steps.len() - 1,
                        slot,
                    });
                }
                PathElement::Group(inner) => {
                    let inner = self.group(inner, scope, subtree, graph)?;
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
        let name = GraphPlanConvert::<GT, StringGraphTypes>::convert_binder(graph, binder);
        self.named.push(!name.0.is_anon());
        self.binders.push(binder.clone());
        self.slot_scope.push(scope);
        self.slots.insert(binder.clone(), slot);
        Ok(slot)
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

/// A change to undo when the search backtracks.
#[derive(Debug)]
enum Undo<GT: GraphTypes> {
    Log,
    Bound(Slot, Option<Item<GT>>),
    CountPush,
    CountPop(u32),
    CountSet(u32),
    InstancePush,
    InstancePop(Instance),
    Closed(usize),
    LastEdge(GT::EdgeId, Option<u32>),
    LastVertex(GT::NodeId, Option<u32>),
    Edges(u32),
}

fn element<GT: GraphTypes>(item: &Item<GT>) -> GraphElement<'_, GT> {
    match item {
        Item::Node(n) => GraphElement::Node(n),
        Item::Edge(e) => GraphElement::Edge(e),
    }
}

/// A choice not yet tried.
#[derive(Debug)]
enum Resume<GT: GraphTypes> {
    /// The rest of the edges found at `pc`, from `next`.
    Edge {
        pc: usize,
        steps: Vec<(GT::EdgeId, GT::NodeId)>,
        next: usize,
    },
    /// One more repetition of `group`, at `vertex`.
    Repeat { group: usize, vertex: GT::NodeId },
}

#[derive(Debug)]
struct Frame<GT: GraphTypes> {
    /// The length of the undo log when the choice was made.
    mark: usize,
    resume: Resume<GT>,
}

/// The state of one search of a [`PathProgram`].
pub(crate) struct Search<'p, GT: GraphTypes, G: GraphEngine<GT>> {
    program: &'p PathProgram<GT>,
    graph: &'p G,
    ctx: &'p dyn EvalContext,
    /// Under `MATCH DIFFERENT EDGES`, no edge may repeat anywhere in the path.
    different_edges: bool,
    log: Vec<(Slot, Item<GT>)>,
    bound: Vec<Option<Item<GT>>>,
    counts: Vec<u32>,
    instances: Vec<Instance>,
    /// The latest position of each edge and each vertex on the path.
    last_edge: FxHashMap<GT::EdgeId, u32>,
    last_vertex: FxHashMap<GT::NodeId, u32>,
    edges: u32,
    undo: Vec<Undo<GT>>,
    frames: Vec<Frame<GT>>,
    rows: FxIndexSet<PathPatternNodes<GT>>,
}

impl<'p, GT: GraphTypes, G: GraphEngine<GT>> Search<'p, GT, G> {
    pub(crate) fn new(
        program: &'p PathProgram<GT>,
        graph: &'p G,
        ctx: &'p dyn EvalContext,
        different_edges: bool,
    ) -> Self {
        Search {
            program,
            graph,
            ctx,
            different_edges,
            log: vec![],
            bound: vec![None; program.binders.len()],
            counts: vec![],
            instances: vec![],
            last_edge: FxHashMap::default(),
            last_vertex: FxHashMap::default(),
            edges: 0,
            undo: vec![],
            frames: vec![],
            rows: FxIndexSet::default(),
        }
    }

    /// Every path of the program, reduced and once each (§4.7.6, §9.6 GR 14).
    pub(crate) fn run(mut self) -> Result<PathPatternBinding<GT>, Stop> {
        let Some(Op::Node { node, .. }) = self.program.ops.get(HEAD).copied() else {
            return Err(self.graph.invalid_plan("a path pattern with no first node"));
        };
        for head in self.graph.heads(&self.program.nodes[node], self.ctx)? {
            self.reset();
            self.last_vertex.insert(head.clone(), 0);
            self.drive(head)?;
        }
        let group = (0..self.program.binders.len())
            .map(|s| self.program.named[s] && self.program.slot_scope[s] != 0)
            .collect();
        Ok(PathPatternBinding {
            binders: self.program.binders.clone(),
            bindings: self.rows,
            slots: Some(PathSlots { group }),
        })
    }

    fn reset(&mut self) {
        self.log.clear();
        self.bound.iter_mut().for_each(|b| *b = None);
        self.counts.clear();
        self.instances.clear();
        self.last_edge.clear();
        self.last_vertex.clear();
        self.edges = 0;
        self.undo.clear();
        self.frames.clear();
    }

    fn undo_to(&mut self, mark: usize) {
        while self.undo.len() > mark {
            match self.undo.pop() {
                Some(Undo::Log) => {
                    self.log.pop();
                }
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
                Some(Undo::Edges(edges)) => self.edges = edges,
                None => {}
            }
        }
    }

    fn push_frame(&mut self, resume: Resume<GT>) {
        self.frames.push(Frame {
            mark: self.undo.len(),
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
                    let Some(frame) = self.frames.pop() else {
                        return Ok(());
                    };
                    self.undo_to(frame.mark);
                    match frame.resume {
                        Resume::Edge { pc, steps, next } => {
                            let (edge, node) = steps[next].clone();
                            if next + 1 < steps.len() {
                                self.frames.push(Frame {
                                    mark: frame.mark,
                                    resume: Resume::Edge {
                                        pc,
                                        steps,
                                        next: next + 1,
                                    },
                                });
                            }
                            if self.take_edge(pc, edge, node.clone())? {
                                current = Some((pc + 1, node));
                            }
                        }
                        Resume::Repeat { group, vertex } => {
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
                    if !self.group_filter(group)? {
                        continue;
                    }
                    if let Some(instance) = self.instances.pop() {
                        self.undo.push(Undo::InstancePop(instance));
                    }
                    if let Some(count) = self.counts.last_mut() {
                        self.undo.push(Undo::CountSet(*count));
                        *count = count.saturating_add(1);
                    }
                    current = self.decide(group, vertex)?;
                }
                Op::Node { node, slot } => {
                    // The first node pattern is the head, which the node scan has tested.
                    if pc != HEAD
                        && !self
                            .graph
                            .check_node(&self.program.nodes[node], &vertex, self.ctx)?
                    {
                        continue;
                    }
                    if !self.bind(slot, Item::Node(vertex.clone())) {
                        continue;
                    }
                    self.log.push((slot, Item::Node(vertex.clone())));
                    self.undo.push(Undo::Log);
                    current = Some((pc + 1, vertex));
                }
                Op::Edge { step, .. } => {
                    let steps = self
                        .graph
                        .expand(&vertex, &self.program.steps[step], self.ctx)?;
                    if !steps.is_empty() {
                        self.push_frame(Resume::Edge { pc, steps, next: 0 });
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

    /// Opens one more repetition of `group`: its own mode scope, and its variables unbound.
    fn start_repetition(&mut self, group: usize) -> Result<(), Stop> {
        let info = &self.program.groups[group];
        self.graph
            .charge(1usize.saturating_add(info.resets.len()))?;
        self.instances.push(Instance {
            group,
            log_start: self.log.len(),
            edge_start: self.edges,
            closed: false,
        });
        self.undo.push(Undo::InstancePush);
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
        let s = usize::from(slot);
        if !self.program.named[s] {
            return true;
        }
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
        let previous_edge = self.last_edge.get(&edge).copied();
        let previous_vertex = self.last_vertex.get(&node).copied();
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
        self.log.push((slot, Item::Edge(edge.clone())));
        self.undo.push(Undo::Log);
        self.undo.push(Undo::LastEdge(edge.clone(), previous_edge));
        self.last_edge.insert(edge, self.edges);
        self.undo.push(Undo::Edges(self.edges));
        self.edges = self.edges.saturating_add(1);
        self.undo
            .push(Undo::LastVertex(node.clone(), previous_vertex));
        self.last_vertex.insert(node, self.edges);
        for i in closes {
            self.instances[i].closed = true;
            self.undo.push(Undo::Closed(i));
        }
        Ok(true)
    }

    /// Whether the WHERE of `group` holds for the repetition that ends now. It sees the
    /// variables declared in the group: each one bound in the repetition as one element, and
    /// each one under a quantifier inside it as the list of its elements.
    fn group_filter(&self, group: usize) -> Result<bool, Stop> {
        let info = &self.program.groups[group];
        if matches!(info.filter, ValueFilter::Always) {
            return Ok(true);
        }
        let start = self.instances.last().map_or(0, |i| i.log_start);
        let span = &self.log[start..];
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
        let singles: Vec<_> = info
            .singles
            .iter()
            .filter_map(|slot| {
                let item = first[at(slot)?]?;
                Some((&self.program.binders[usize::from(*slot)], element(item)))
            })
            .collect();
        let groups: Vec<_> = info
            .groups
            .iter()
            .map(|slot| {
                let elements = at(slot)
                    .map(|i| all[i].iter().map(|item| element(item)).collect())
                    .unwrap_or_default();
                (&self.program.binders[usize::from(*slot)], elements)
            })
            .collect();
        Ok(self
            .graph
            .filter_bound(&singles, &groups, &info.filter, self.ctx))
    }

    /// Stores the path found, reduced: consecutive nodes on one vertex become one position,
    /// with the named variables bound there (§9.6 GR 13c, GR 14). Storing costs one unit for
    /// each node and edge copied.
    fn store(&mut self) -> Result<(), Stop> {
        // Copying the path reads every entry of the log and writes a row of its nodes, edges
        // and names, and the first position of each variable: charged before any of it.
        let entries = self.log.len().saturating_add(self.program.binders.len());
        self.graph.charge(entries)?;
        let mut head = None;
        let mut tail = Vec::with_capacity(self.edges as usize);
        let mut names: Vec<(u32, Slot)> = vec![];
        let mut firsts: Vec<Option<u32>> = vec![None; self.program.binders.len()];
        let mut position: u32 = 0;
        let mut edge = None;
        for (slot, item) in &self.log {
            match item {
                Item::Node(node) => {
                    if head.is_none() {
                        head = Some(node.clone());
                    } else if let Some(e) = edge.take() {
                        tail.push((e, node.clone()));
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
            let s = usize::from(*slot);
            if self.program.named[s] {
                names.push((position, *slot));
                firsts[s].get_or_insert(position);
            }
        }
        let Some(head) = head else {
            return Ok(());
        };
        self.graph
            .count_stored(1usize.saturating_add(tail.len().saturating_mul(2)));
        self.rows.insert(PathPatternNodes {
            head,
            tail,
            names,
            firsts,
        });
        Ok(())
    }
}
