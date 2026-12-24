//! The search from both ends, for one source, one other vertex as the target, and one
//! quantified edge: `ANY SHORTEST (a WHERE a.id = 1) -[e]->+ (b WHERE b.id = 2)`.
//!
//! One side follows the edge from the source, the other follows it backward from the target,
//! and each turn one side reads one whole level. The side from the target goes on only while it
//! will have read less than a quarter of the edges of the other: see [`BACKWARD_WEIGHT`]. While
//! no vertex is on both sides, no path is as short as the two depths together, so the first
//! level that puts one there gives the shortest length, and every shortest path crosses it.
//!
//! The path returned is the one the search from the source alone returns. Each side keeps every
//! link into a new level. The backward links that no shortest path uses are dropped, and the
//! path is then read from the target back with the same choice among tied parents: the
//! smallest vertex, then its first edge.

use super::{Batch, LaneMask, State};
use crate::engine::{GraphEngine, Steps, Stop};
use crate::plan::{
    DirectionFilter, LabelFilter, NodeMatch, SearchKind, TripleStepMatch, ValueFilter,
};
use crate::search::{Op, PathProgram};
use crate::types::GraphTypes;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::smallvec;
use std::collections::hash_map::Entry;

/// How many edges of the side from the source one edge of the other side counts as, when the two
/// are weighed. The search from the source pays 2 units for an edge that a label rejects, and
/// this one up to 6 for an edge it keeps, or 8 when it asks for three degrees per vertex. With
/// a weight of 4, the worst charge is about twice that of the search from the source. A store that
/// reads each edge to count them adds one unit per edge on both sides.
const BACKWARD_WEIGHT: usize = 4;

/// The edge of a program that the search from both ends runs.
pub(super) struct Meet<'p, GT: GraphTypes> {
    /// Where the edge step is in the program.
    pc: usize,
    lower: u32,
    upper: Option<u32>,
    forward: &'p TripleStepMatch<GT>,
    backward: TripleStepMatch<GT>,
    /// The node patterns with a label before the edge and after it, in one repetition.
    before: Vec<&'p NodeMatch<GT>>,
    after: Vec<&'p NodeMatch<GT>>,
}

impl<'p, GT: GraphTypes> Meet<'p, GT> {
    /// How to run `program`, for which [`super::applies`] holds, from both ends, or `None` when
    /// it is not one quantified edge with a lower bound of at most 1, or when something between
    /// the two end nodes has a WHERE.
    ///
    /// A WHERE is left to the search from the source because it can raise an error, and the
    /// two searches test different elements. A test on an end of the edge step is too, since the
    /// step's ends swap when it runs backward.
    pub(super) fn new(program: &'p PathProgram<GT>) -> Option<Self> {
        let [Op::Enter(_), Op::Node { .. }, Op::Enter(group), body @ .., Op::Exit(_), Op::Node { .. }, Op::Exit(_), Op::End] =
            program.ops.as_slice()
        else {
            return None;
        };
        let info = &program.groups[*group];
        let (at, step) = body.iter().enumerate().find_map(|(at, op)| match op {
            Op::Edge { step, .. } => Some((at, *step)),
            _ => None,
        })?;
        let forward = &program.steps[step];
        let triple = &forward.spec.triple;
        let plain = [&forward.filter, &triple.e.filter]
            .into_iter()
            .chain([&triple.lhs.filter, &triple.rhs.filter])
            .all(|filter| matches!(filter, ValueFilter::Always))
            && [&triple.lhs.label, &triple.rhs.label]
                .into_iter()
                .all(|label| matches!(label, LabelFilter::Always));
        if info.lower > 1 || !plain {
            return None;
        }
        // `None` for a second edge, a group, or a node with a WHERE.
        let labeled = |ops: &[Op]| {
            let mut nodes = vec![];
            for op in ops {
                let Op::Node { node, .. } = op else {
                    return None;
                };
                let node = &program.nodes[*node];
                if !matches!(node.spec.filter, ValueFilter::Always) {
                    return None;
                }
                if !matches!(node.spec.label, LabelFilter::Always) {
                    nodes.push(node);
                }
            }
            Some(nodes)
        };
        let before = labeled(&body[..at])?;
        let after = labeled(&body[at + 1..])?;
        let mut backward = forward.clone();
        backward.spec.dir = match forward.spec.dir {
            DirectionFilter::L => DirectionFilter::R,
            DirectionFilter::R => DirectionFilter::L,
            DirectionFilter::LU => DirectionFilter::UR,
            DirectionFilter::UR => DirectionFilter::LU,
            dir @ (DirectionFilter::U | DirectionFilter::LR | DirectionFilter::LUR) => dir,
        };
        Some(Meet {
            pc: super::HEAD + 2 + at,
            lower: info.lower,
            upper: info.upper,
            forward,
            backward,
            before,
            after,
        })
    }
}

/// An edge between two vertices of a path, in the order the path takes them.
struct Link<GT: GraphTypes> {
    from: GT::NodeId,
    edge: GT::EdgeId,
    to: GT::NodeId,
}

/// The search from one end.
struct Side<'a, GT: GraphTypes> {
    step: &'a TripleStepMatch<GT>,
    /// What a vertex must match for this side to go on from it, and to reach it.
    leave: &'a [&'a NodeMatch<GT>],
    enter: &'a [&'a NodeMatch<GT>],
    backward: bool,
    /// The level that first reached each vertex.
    seen: FxHashMap<GT::NodeId, usize>,
    /// The vertices of the last level, in the order it reached them.
    frontier: Vec<GT::NodeId>,
    /// The links into each level from the one before it.
    levels: Vec<Vec<Link<GT>>>,
    /// The edges the levels read, and those the next level will read, once counted.
    read: usize,
    due: Option<usize>,
}

impl<'a, GT: GraphTypes> Side<'a, GT> {
    fn new(meet: &'a Meet<'_, GT>, end: &GT::NodeId, backward: bool) -> Self {
        let (step, leave, enter) = if backward {
            (&meet.backward, &meet.after, &meet.before)
        } else {
            (meet.forward, &meet.before, &meet.after)
        };
        Side {
            step,
            leave,
            enter,
            backward,
            seen: FxHashMap::from_iter([(end.clone(), 0)]),
            frontier: vec![end.clone()],
            levels: vec![],
            read: 0,
            due: None,
        }
    }

    /// The edges this side will have read after its next level, or `None` when the graph cannot
    /// tell. It drops the vertices of the frontier that no path goes on from.
    fn read_after_next<G: GraphEngine<GT>>(&mut self, graph: &G) -> Result<Option<usize>, Stop> {
        if self.due.is_none() {
            let mut due = 0usize;
            let mut kept = Vec::with_capacity(self.frontier.len());
            for vertex in std::mem::take(&mut self.frontier) {
                let Some(steps) = graph.steps_to_read(&vertex, self.step) else {
                    return Ok(None);
                };
                let steps = steps?;
                if matches_all(graph, self.leave, &vertex)? {
                    due = due.saturating_add(steps);
                    kept.push(vertex);
                }
            }
            self.frontier = kept;
            self.due = Some(due);
        }
        Ok(self.due.map(|due| self.read.saturating_add(due)))
    }

    /// Reads one whole level, and returns whether it reached a vertex of `other`. Like the
    /// search from the source alone, it charges each edge read, each label tested, each new
    /// vertex and each link kept. [`Self::read_after_next`] has run for this level.
    fn advance<G: GraphEngine<GT>>(&mut self, graph: &G, other: &Self) -> Result<bool, Stop> {
        let level = self.levels.len() + 1;
        self.read = self.read.saturating_add(self.due.take().unwrap_or(0));
        let mut met = false;
        let mut links = vec![];
        for at in std::mem::take(&mut self.frontier) {
            for (edge, next) in graph.expand(&at, self.step)? {
                match self.seen.get(&next) {
                    Some(first) if *first < level => continue,
                    Some(_) => {}
                    None => {
                        if !matches_all(graph, self.enter, &next)? {
                            continue;
                        }
                        graph.charge(1)?;
                        self.seen.insert(next.clone(), level);
                        self.frontier.push(next.clone());
                        met |= other.seen.contains_key(&next);
                    }
                }
                graph.charge(1)?;
                let at = at.clone();
                links.push(if self.backward {
                    Link {
                        from: next,
                        edge,
                        to: at,
                    }
                } else {
                    Link {
                        from: at,
                        edge,
                        to: next,
                    }
                });
            }
        }
        self.levels.push(links);
        Ok(met)
    }
}

fn matches_all<GT: GraphTypes, G: GraphEngine<GT>>(
    graph: &G,
    nodes: &[&NodeMatch<GT>],
    vertex: &GT::NodeId,
) -> Result<bool, Stop> {
    for node in nodes {
        if !graph.check_node(node, vertex)? {
            return Ok(false);
        }
    }
    Ok(true)
}

impl<GT: GraphTypes, G: GraphEngine<GT>, M: LaneMask> Batch<'_, GT, G, M> {
    /// Finds the shortest paths from `source` to `target`, another vertex, as [`Self::run`]
    /// does for the one lane of a batch. Returns `false`, with nothing found, when the graph
    /// cannot tell how many edges a vertex has, so that neither side can be weighed.
    ///
    /// The two sides read at most a quarter more edges than the search from the source. The side
    /// from the source, with the parents read again, reads only edges that search reads, and
    /// [`BACKWARD_WEIGHT`] keeps the other side below a quarter of that.
    pub(super) fn meet(
        &mut self,
        meet: &Meet<'_, GT>,
        source: &GT::NodeId,
        target: &GT::NodeId,
    ) -> Result<bool, Stop> {
        let every = match self.kind {
            SearchKind::Any | SearchKind::ShortestPaths => false,
            SearchKind::ShortestGroups => true,
            _ => {
                return Err(self
                    .graph
                    .invalid_plan("a search kind the fast path does not know"))
            }
        };
        let mut out = Side::new(meet, source, false);
        let mut back = Side::new(meet, target, true);
        let mut met = false;
        while !met {
            let depth = out.levels.len() + back.levels.len();
            let full = meet.upper.is_some_and(|upper| depth >= upper as usize);
            if full || out.frontier.is_empty() || back.frontier.is_empty() {
                return Ok(true);
            }
            let (Some(ahead), Some(behind)) = (
                out.read_after_next(self.graph)?,
                back.read_after_next(self.graph)?,
            ) else {
                return Ok(false);
            };
            met = if ahead <= behind.saturating_mul(BACKWARD_WEIGHT) {
                out.advance(self.graph, &back)?
            } else {
                back.advance(self.graph, &out)?
            };
        }

        // The backward links on a shortest path: from a vertex where the sides met, then from
        // one that such a link reaches.
        let middle = out.levels.len();
        let mut on_path: FxHashSet<GT::NodeId> = back
            .frontier
            .iter()
            .filter(|vertex| out.seen.get(*vertex) == Some(&middle))
            .cloned()
            .collect();
        for links in back.levels.iter_mut().rev() {
            links.retain(|link| on_path.contains(&link.from));
            on_path = links.iter().map(|link| link.to.clone()).collect();
        }

        // From the target back, the parents of each vertex that a returned path visits.
        let mut depth = middle + back.levels.len();
        let mut wanted: FxHashMap<GT::NodeId, u32> = FxHashMap::default();
        let end = self.intern(State {
            vertex: target.clone(),
            pc: self.program.ops.len() - 1,
            counts: smallvec![],
        });
        wanted.insert(target.clone(), end);
        self.ends[0].push(end);
        let levels = back.levels.into_iter().map(|links| (links, true));
        for (mut links, backward) in
            levels.chain(out.levels.into_iter().rev().map(|links| (links, false)))
        {
            depth -= 1;
            links.retain(|link| wanted.contains_key(&link.to));
            // Stable, so that a forward level keeps the order each vertex gives its edges in.
            links.sort_by(|a, b| (&a.to, &a.from).cmp(&(&b.to, &b.from)));
            let count = depth.min(meet.upper.unwrap_or(meet.lower) as usize) as u32;
            let mut parents: FxHashMap<GT::NodeId, u32> = FxHashMap::default();
            // The steps of each parent read again, which happens once however many children it has.
            let mut again: FxHashMap<GT::NodeId, Steps<GT>> = FxHashMap::default();
            for run in links.chunk_by(|a, b| a.to == b.to && a.from == b.from) {
                let Link { from, to, .. } = &run[0];
                let child = wanted[to];
                if !every && self.parents.contains_key(&(child, 0)) {
                    continue;
                }
                let parent = self.intern(State {
                    vertex: from.clone(),
                    pc: meet.pc,
                    counts: smallvec![0, count],
                });
                parents.insert(from.clone(), parent);
                let mut edges: Vec<GT::EdgeId> = if backward && run.len() > 1 {
                    // Parallel edges count in the order `from` gives them, which `to` may not.
                    let steps = match again.entry(from.clone()) {
                        Entry::Occupied(steps) => steps.into_mut(),
                        Entry::Vacant(slot) => slot.insert(self.graph.expand(from, meet.forward)?),
                    };
                    let steps = steps.iter().filter(|(_, next)| next == to);
                    steps.map(|(edge, _)| edge.clone()).collect()
                } else {
                    run.iter().map(|link| link.edge.clone()).collect()
                };
                if !every {
                    edges.truncate(1);
                }
                self.parents
                    .entry((child, 0))
                    .or_default()
                    .extend(edges.into_iter().map(|edge| (parent, edge)));
            }
            wanted = parents;
        }
        Ok(true)
    }
}
