//! Counting the paths of a small bounded quantifier level by level, in place of the search.
//!
//! A counted pattern such as `TRAIL (a WHERE a.id = 5) -[:E]->{1,3} (b)` has a fixed series of
//! at most [`MAX_UNROLLED`] steps. [`Unrolled::count`] expands its heads one level at a time,
//! keeps each level's paths as a parent index and one step, and counts the last level from the
//! number of steps at each path's end, without reading them. Under `TRAIL` the steps of a path's
//! own edges are taken off that number, by looking each edge up in a range of steps sorted by
//! edge. The search finds the same paths once each, so the count is the same.

use crate::engine::{GraphEngine, Stop};
use crate::evaluator::MAX_COUNTED_ROWS;
use crate::plan::{
    LabelFilter, NodeFilter, NodeMatch, PathElement, PathGroup, PathMode, PathPatternMatch,
    TripleFilter, TripleStepFilter, TripleStepMatch, ValueFilter,
};
use crate::types::GraphTypes;
use smallvec::SmallVec;

/// The most repetitions of a quantifier that [`Unrolled`] counts. Each level is kept in memory,
/// one entry per path, where the depth-first search keeps one path at a time; the budget bounds
/// both. 4 covers the bounded patterns of the graph benchmarks (`{1,3}`, W1-B5) with a margin,
/// and is a limit chosen for this change, not a measured crossover: a longer quantifier stays
/// on the search until a benchmark shows that keeping its levels still wins.
pub(crate) const MAX_UNROLLED: u32 = 4;

/// The work of keeping one path of a level below the last: one entry, its parent and its step.
pub(crate) const LEVEL_PATH_COST: usize = 1;

/// The edges of a path of a level: at most [`MAX_UNROLLED`] - 1 of them are looked up.
type PathEdges<GT> = SmallVec<[<GT as GraphTypes>::EdgeId; MAX_UNROLLED as usize]>;

/// A counted path pattern `(head) -[e]->{lower,upper} (tail)` with nothing to test but the
/// head and the edge's label, whose paths [`Self::count`] counts level by level.
#[derive(Debug)]
pub(crate) struct Unrolled<'p, GT: GraphTypes> {
    head: &'p NodeMatch<GT>,
    /// The quantified edge, as the search expands it.
    step: TripleStepMatch<GT>,
    lower: usize,
    upper: usize,
    /// No edge twice on a path.
    trail: bool,
}

/// One path of a level: the index of the path it extends in the level before, and its last
/// step. A head has no step.
#[derive(Debug)]
struct LevelPath<GT: GraphTypes> {
    parent: usize,
    edge: Option<GT::EdgeId>,
    node: GT::NodeId,
}

impl<'p, GT: GraphTypes> Unrolled<'p, GT> {
    /// The unrolled form of `matcher`, when it is a path pattern with no search prefix whose
    /// root is a head node, one quantified edge and a tail node, and:
    ///
    /// - the quantifier is `{lower,upper}` with `1 <= lower <= upper <= MAX_UNROLLED`;
    /// - the root's path mode is `WALK` or `TRAIL`, and the group's is too (a one-edge group
    ///   repeats no edge, so its `TRAIL` checks nothing);
    /// - neither the root nor the group has a WHERE;
    /// - no node but the head has a label or a WHERE, and the edge has no WHERE;
    /// - no variable repeats, so no two positions must bind one element.
    ///
    /// The head may have a label and a WHERE: [`GraphExpand::heads`](crate::engine::GraphExpand::heads)
    /// tests them as the search does. Any other pattern is searched.
    pub(crate) fn of(matcher: &'p PathPatternMatch<GT>) -> Option<Self> {
        let PathPatternMatch::Group(root) = matcher else {
            return None;
        };
        let walk_or_trail = |mode: PathMode| matches!(mode, PathMode::Walk | PathMode::Trail);
        if root.quantifier.is_some()
            || !walk_or_trail(root.mode)
            || !matches!(root.filter, ValueFilter::Always)
        {
            return None;
        }
        let [PathElement::Node(head), PathElement::Group(group), PathElement::Node(tail)] =
            root.elements.as_slice()
        else {
            return None;
        };
        let PathGroup {
            elements,
            mode,
            filter,
            quantifier: Some((lower, Some(upper))),
        } = group.as_ref()
        else {
            return None;
        };
        if !(1 <= *lower && lower <= upper && *upper <= MAX_UNROLLED)
            || !walk_or_trail(*mode)
            || !matches!(filter, ValueFilter::Always)
        {
            return None;
        }
        let [PathElement::Node(from), PathElement::Edge(edge), PathElement::Node(to)] =
            elements.as_slice()
        else {
            return None;
        };
        let untested = |node: &NodeMatch<GT>| {
            matches!(node.spec.label, LabelFilter::Always)
                && matches!(node.spec.filter, ValueFilter::Always)
        };
        if ![from, to, tail].into_iter().all(untested)
            || !matches!(edge.edge.filter, ValueFilter::Always)
        {
            return None;
        }
        let binders = [
            &head.binder,
            &from.binder,
            &edge.binder,
            &to.binder,
            &tail.binder,
        ];
        let repeats = binders
            .iter()
            .enumerate()
            .any(|(i, b)| binders[..i].contains(b));
        if repeats {
            return None;
        }
        let any = || NodeFilter {
            label: LabelFilter::Always,
            filter: ValueFilter::Always,
        };
        // The step the search expands for an edge of a group (see `PathProgram::compile`).
        let step = TripleStepMatch {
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
        };
        Some(Unrolled {
            head,
            step,
            lower: *lower as usize,
            upper: *upper as usize,
            trail: root.mode == PathMode::Trail,
        })
    }

    /// The number of paths of `lower` to `upper` edges from each head.
    ///
    /// It charges the work it does: the heads, as [`GraphExpand::heads`](crate::engine::GraphExpand::heads)
    /// charges them; one unit per step read, as [`GraphExpand::expand`](crate::engine::GraphExpand::expand)
    /// charges it, for each path below the last level but one; [`LEVEL_PATH_COST`] for each
    /// path kept at a level below the last; and for each path of the last level but one, what
    /// [`GraphExpand::count_steps_except`](crate::engine::GraphExpand::count_steps_except)
    /// charges, or the steps read when the engine cannot count the step. A count that does
    /// not fit in a `usize` stops as too large.
    pub(crate) fn count<G: GraphEngine<GT>>(&self, graph: &G) -> Result<usize, Stop> {
        let heads = graph.heads(self.head)?;
        let mut levels: Vec<Vec<LevelPath<GT>>> = vec![heads
            .into_iter()
            .map(|node| LevelPath {
                parent: 0,
                edge: None,
                node,
            })
            .collect()];
        let mut total: usize = 0;
        let mut edges: PathEdges<GT> = SmallVec::new();
        for depth in 1..=self.upper {
            let last = depth == self.upper;
            let level = levels.len() - 1;
            let mut next = vec![];
            for (index, path) in levels[level].iter().enumerate() {
                edges.clear();
                if self.trail {
                    path_edges(&levels, level, index, &mut edges);
                }
                if last {
                    if let Some(found) = graph.count_steps_except(&path.node, &self.step, &edges) {
                        total = add(graph, total, found?)?;
                        continue;
                    }
                }
                for (edge, node) in graph.expand(&path.node, &self.step)? {
                    if edges.contains(&edge) {
                        continue;
                    }
                    if last {
                        total = add(graph, total, 1)?;
                        continue;
                    }
                    graph.charge(LEVEL_PATH_COST)?;
                    next.push(LevelPath {
                        parent: index,
                        edge: Some(edge),
                        node,
                    });
                }
            }
            if last {
                break;
            }
            if depth >= self.lower {
                total = add(graph, total, next.len())?;
            }
            if next.is_empty() {
                // No path reaches the next level, so nothing is left to read.
                break;
            }
            levels.push(next);
        }
        Ok(total)
    }
}

/// `total + found`, or too large when the sum passes the rows a join can index, as matching
/// the paths would (see `GraphEvaluator::count_rows`).
fn add<GT: GraphTypes, G: GraphEngine<GT>>(
    graph: &G,
    total: usize,
    found: usize,
) -> Result<usize, Stop> {
    match total.checked_add(found) {
        Some(sum) if (sum as u64) <= MAX_COUNTED_ROWS => Ok(sum),
        _ => Err(graph.too_large()),
    }
}

/// Appends the edges of path `index` of level `level` to `edges`, last first.
fn path_edges<GT: GraphTypes>(
    levels: &[Vec<LevelPath<GT>>],
    level: usize,
    index: usize,
    edges: &mut PathEdges<GT>,
) {
    let mut at = (level, index);
    while let Some(path) = levels.get(at.0).and_then(|l| l.get(at.1)) {
        let Some(edge) = &path.edge else {
            return;
        };
        edges.push(edge.clone());
        let Some(up) = at.0.checked_sub(1) else {
            return;
        };
        at = (up, path.parent);
    }
}
