//! The search from both ends, for one source, one other vertex as the target, and one
//! quantified edge: `ANY SHORTEST (a WHERE a.id = 1) -[e]->+ (b WHERE b.id = 2)`.
//!
//! One side follows the edge from the source, the other follows it backward from the target,
//! and each turn the side with the smaller frontier reads one whole level. While no vertex is
//! on both sides, no path is as short as the two depths together, so the first level that puts
//! one there gives the shortest length, and every shortest path crosses it.
//!
//! The path returned is the one the search from the source alone returns. Each side keeps every
//! link into a new level. The backward links that no shortest path uses are dropped, and the
//! path is then read from the target back with the same choice among tied parents: the
//! smallest vertex, then its first edge.

use super::{Batch, LaneMask, State};
use crate::engine::{GraphEngine, Stop};
use crate::plan::{
    DirectionFilter, LabelFilter, NodeMatch, SearchKind, TripleStepMatch, ValueFilter,
};
use crate::search::{Op, PathProgram};
use crate::types::GraphTypes;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::smallvec;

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
    /// it is not one quantified edge with a lower bound of at most 1, when something between
    /// the two end nodes has a WHERE, or when the graph does not read edges backward.
    ///
    /// A WHERE is left to the search from the source because it can raise an error, and the
    /// two searches test different elements.
    pub(super) fn new<G: GraphEngine<GT>>(program: &'p PathProgram<GT>, graph: &G) -> Option<Self> {
        let [Op::Enter(_), Op::Node { .. }, Op::Enter(group), body @ .., Op::Exit(_), Op::Node { .. }, Op::Exit(_), Op::End] =
            program.ops.as_slice()
        else {
            return None;
        };
        let info = &program.groups[*group];
        let at = body.iter().position(|op| matches!(op, Op::Edge { .. }))?;
        let Op::Edge { step, .. } = body[at] else {
            return None;
        };
        let forward = &program.steps[step];
        let plain = matches!(forward.filter, ValueFilter::Always)
            && matches!(forward.spec.triple.e.filter, ValueFilter::Always);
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
        // The other directions read incoming edges from the source too.
        let new_read = matches!(forward.spec.dir, DirectionFilter::R | DirectionFilter::UR);
        if new_read && !graph.expands_backward() {
            return None;
        }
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
        }
    }

    /// Reads one whole level, and returns whether it reached a vertex of `other`. Like the
    /// search from the source alone, it charges each edge read, each label tested, each new
    /// vertex and each link kept.
    fn advance<G: GraphEngine<GT>>(&mut self, graph: &G, other: &Self) -> Result<bool, Stop> {
        let level = self.levels.len() + 1;
        let mut met = false;
        let mut links = vec![];
        for at in std::mem::take(&mut self.frontier) {
            if !matches_all(graph, self.leave, &at)? {
                continue;
            }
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
    /// does for the one lane of a batch.
    pub(super) fn meet(
        &mut self,
        meet: &Meet<'_, GT>,
        source: &GT::NodeId,
        target: &GT::NodeId,
    ) -> Result<(), Stop> {
        let mut out = Side::new(meet, source, false);
        let mut back = Side::new(meet, target, true);
        let mut met = false;
        while !met {
            let depth = out.levels.len() + back.levels.len();
            let full = meet.upper.is_some_and(|upper| depth >= upper as usize);
            if full || out.frontier.is_empty() || back.frontier.is_empty() {
                return Ok(());
            }
            met = if out.frontier.len() <= back.frontier.len() {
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
            for run in links.chunk_by(|a, b| a.to == b.to && a.from == b.from) {
                let Link { from, to, .. } = &run[0];
                let child = wanted[to];
                if self.kind != SearchKind::ShortestGroups && self.parents.contains_key(&(child, 0))
                {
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
                    let steps = self.graph.expand(from, meet.forward)?;
                    let steps = steps.into_iter().filter(|(_, next)| next == to);
                    steps.map(|(edge, _)| edge).collect()
                } else {
                    run.iter().map(|link| link.edge.clone()).collect()
                };
                if self.kind != SearchKind::ShortestGroups {
                    edges.truncate(1);
                }
                self.parents
                    .entry((child, 0))
                    .or_default()
                    .extend(edges.into_iter().map(|edge| (parent, edge)));
            }
            wanted = parents;
        }
        Ok(())
    }
}
