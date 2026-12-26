//! The join of the path patterns of one graph pattern.
//!
//! Every path pattern is either matched before the join, over the whole graph, or *deferred*: it
//! is matched when the join reaches it, only from the nodes that the rows so far bind to its first
//! variable. [`deferred`] says which.
//!
//! Its first nodes are the smaller of two sets. When the rows bind no more nodes than match the
//! first node pattern, which the graph may know without a scan, those bound nodes are tested.
//! Otherwise the graph gives the nodes that match, and those that no row binds are dropped. So a
//! deferred path pattern tests no more nodes than the scan visits, and reads and keeps a subset of
//! the same steps and paths. It never does more work than matching it over the whole graph.
//!
//! The rows and their order are the same either way. A row's matches come in the order of the
//! added path pattern's paths, and the paths from one node have the same order in both. The same
//! errors are recorded too, since a WHERE is evaluated at the same elements. A query that runs out
//! of budget may stop at another path pattern.
//!
//! What cannot be deferred: a path pattern with a WHERE past its first node, which may record an
//! error at an element that the join does not reach, and one that the rows bind only past its
//! first node, since a match goes from its first node to its last.

use super::{FxIndexSet, GraphEvaluator, JoinKeyValue, MatchRow, NOT_MATCHED};
use crate::engine::{GraphEngine, Stop};
use crate::plan::{
    BindSpec, NodeMatch, PathElement, PathGroup, PathPatternMatch, TripleStepMatch, ValueFilter,
};
use crate::result::{GraphElement, PathPatternBinding};
use crate::search::deferring_allowed;
use crate::types::GraphTypes;
use partiql_logical::graph::JoinStep;
use rustc_hash::FxHashMap;
use smallvec::{smallvec, SmallVec};
use std::ops::Range;

/// The place of a row that has none.
const UNSET: u32 = u32::MAX;

/// A path pattern that the join matches when it reaches it.
pub(super) struct Later<GT: GraphTypes> {
    pattern: PathPatternMatch<GT>,
    first: NodeMatch<GT>,
    /// The nodes that match `first`, when it has a WHERE. They are found before the join, so that
    /// the errors of all path patterns are recorded in written order.
    heads: Option<Vec<GT::NodeId>>,
}

/// Which path patterns the join matches when it reaches them, by their place in `patterns`.
///
/// A selective path pattern starts from the nodes that an earlier one binds ([`provider`]), also
/// when it is matched before the join. That one is then matched before the join too.
pub(super) fn deferred<GT: GraphTypes>(
    patterns: &[PathPatternMatch<GT>],
    join: &[JoinStep],
) -> Vec<bool> {
    let mut place = vec![usize::MAX; patterns.len()];
    let mut deferred = vec![false; patterns.len()];
    if !deferring_allowed() {
        return deferred;
    }
    for (n, step) in join.iter().enumerate() {
        let i = step.pattern;
        place[i] = n;
        deferred[i] =
            n > 0 && step.keys.iter().any(|k| k.added == 0) && where_only_on_first(&patterns[i]);
    }
    for (i, pattern) in patterns.iter().enumerate().rev() {
        let Some(group) = selective(pattern) else {
            continue;
        };
        let Some(from) = provider(patterns, i, group) else {
            continue;
        };
        deferred[i] &= place[from] < place[i];
        deferred[from] &= deferred[i];
    }
    deferred
}

/// The path pattern whose nodes the selective one at `index` starts from when it is matched before
/// the join: the first one that binds its first variable, of those that are matched before it.
fn provider<GT: GraphTypes>(
    patterns: &[PathPatternMatch<GT>],
    index: usize,
    group: &PathGroup<GT>,
) -> Option<usize> {
    let Some(PathElement::Node(first)) = group.elements.first() else {
        return None;
    };
    patterns.iter().enumerate().position(|(i, p)| {
        let earlier = i < index || selective(p).is_none();
        i != index && earlier && binds(p, &first.binder)
    })
}

/// The path of a selective path pattern.
fn selective<GT: GraphTypes>(pattern: &PathPatternMatch<GT>) -> Option<&PathGroup<GT>> {
    match pattern {
        PathPatternMatch::Selective(_, group) | PathPatternMatch::SelectiveEnds(_, group) => {
            Some(group)
        }
        _ => None,
    }
}

fn binds<GT: GraphTypes>(pattern: &PathPatternMatch<GT>, binder: &BindSpec<GT>) -> bool {
    fn in_group<GT: GraphTypes>(group: &PathGroup<GT>, binder: &BindSpec<GT>) -> bool {
        group.elements.iter().any(|e| match e {
            PathElement::Node(node) => node.binder == *binder,
            PathElement::Edge(edge) => edge.binder == *binder,
            PathElement::Group(inner) => in_group(inner, binder),
        })
    }
    match pattern {
        PathPatternMatch::Node(node) => node.binder == *binder,
        PathPatternMatch::Match(TripleStepMatch { binders: b, .. }) => {
            [&b.0, &b.1, &b.2].contains(&binder)
        }
        PathPatternMatch::Concat(parts, ..) => parts.iter().any(|p| binds(p, binder)),
        PathPatternMatch::Group(group)
        | PathPatternMatch::Reach(group)
        | PathPatternMatch::Selective(_, group)
        | PathPatternMatch::SelectiveEnds(_, group) => in_group(group, binder),
        PathPatternMatch::Graph(_) => false,
    }
}

fn always(filter: &ValueFilter) -> bool {
    matches!(filter, ValueFilter::Always)
}

/// Whether `pattern` has no WHERE past its first node pattern. A selective one may have none there
/// either: matched before the join, it tests only the nodes that another path pattern binds.
fn where_only_on_first<GT: GraphTypes>(pattern: &PathPatternMatch<GT>) -> bool {
    fn elements<GT: GraphTypes>(group: &PathGroup<GT>, from: usize) -> bool {
        always(&group.filter)
            && group.elements.iter().skip(from).all(|e| match e {
                PathElement::Node(node) => always(&node.spec.filter),
                PathElement::Edge(edge) => always(&edge.edge.filter),
                PathElement::Group(inner) => elements(inner, 0),
            })
    }
    match pattern {
        PathPatternMatch::Node(_) => true,
        // The left-hand node of a later step is the right-hand one of the step before it
        PathPatternMatch::Match(step) => step.has_no_where(),
        PathPatternMatch::Concat(parts, filter, _) => {
            always(filter) && parts.iter().all(where_only_on_first)
        }
        PathPatternMatch::Group(group) | PathPatternMatch::Reach(group) => elements(group, 1),
        PathPatternMatch::Selective(_, group) | PathPatternMatch::SelectiveEnds(_, group) => {
            elements(group, 0)
        }
        PathPatternMatch::Graph(_) => false,
    }
}

fn first_node<GT: GraphTypes>(pattern: &PathPatternMatch<GT>) -> Option<NodeMatch<GT>> {
    match pattern {
        PathPatternMatch::Node(node) => Some(node.clone()),
        PathPatternMatch::Match(step) => Some(NodeMatch {
            binder: step.binders.0.clone(),
            spec: step.spec.triple.lhs.clone(),
        }),
        // A node part adds nothing to the steps around it
        PathPatternMatch::Concat(parts, _, _) => parts
            .iter()
            .filter(|part| !matches!(part, PathPatternMatch::Node(_)))
            .find_map(first_node),
        PathPatternMatch::Group(group)
        | PathPatternMatch::Reach(group)
        | PathPatternMatch::Selective(_, group)
        | PathPatternMatch::SelectiveEnds(_, group) => match group.elements.first()? {
            PathElement::Node(node) => Some(node.clone()),
            _ => None,
        },
        PathPatternMatch::Graph(_) => None,
    }
}

/// The distinct nodes that the rows of a join bind to one variable.
struct Starts<GT: GraphTypes> {
    nodes: FxIndexSet<GT::NodeId>,
    /// For each row, the place of its node in `nodes`, or [`UNSET`].
    of_row: Vec<u32>,
}

/// The path patterns matched so far.
type Slots<GT> = [Option<PathPatternBinding<GT>>];

/// The element that `row` binds at `key`, a path pattern already joined and a position in it.
fn bound_at<'p, GT: GraphTypes>(
    slots: &'p Slots<GT>,
    row: &MatchRow,
    (pattern, position): (usize, usize),
) -> Option<GraphElement<'p, GT>> {
    let paths = slots[pattern].as_ref()?;
    let path = paths.bindings.get_index(row[pattern] as usize)?;
    paths.first_element(path, position)
}

impl<GT: GraphTypes, G: GraphEngine<GT>> GraphEvaluator<GT, G> {
    /// `pattern`, to be matched when the join reaches it.
    pub(super) fn defer(&self, pattern: PathPatternMatch<GT>) -> Result<Later<GT>, Stop> {
        let first = first_node(&pattern)
            .ok_or_else(|| self.graph.invalid_plan("a path pattern with no first node"))?;
        let heads = match always(&first.spec.filter) {
            true => None,
            false => Some(self.graph.heads(&first)?),
        };
        Ok(Later {
            pattern,
            first,
            heads,
        })
    }

    /// The rows of the join of the path patterns, in the order of `join`: each row holds, for
    /// each path pattern in written order, the index of its path in `slots`. The path patterns
    /// of `later` are not matched yet; each is matched when the join reaches it.
    pub(super) fn join_patterns(
        &self,
        join: &[JoinStep],
        slots: &mut Slots<GT>,
        mut later: Vec<Option<Later<GT>>>,
        different_edges: bool,
    ) -> Result<Vec<MatchRow>, Stop> {
        let count = slots.len();
        let mut rows: Vec<MatchRow> = vec![];
        for (n, step) in join.iter().enumerate() {
            self.graph.set_pattern(step.pattern, count);
            let mut ranges = None;
            if let Some(later) = later[step.pattern].take() {
                let starts = self.starts(slots, &rows, step)?;
                let heads = self.bound_heads(&starts.nodes, &later.first, later.heads)?;
                let added =
                    self.eval_path_pattern(later.pattern, different_edges, None, Some(heads))?;
                ranges = Some((self.ranges(&starts.nodes, &added)?, starts.of_row));
                slots[step.pattern] = Some(added);
            }
            let slots = &*slots;
            let Some(added) = &slots[step.pattern] else {
                return Err(self.graph.invalid_plan(NOT_MATCHED));
            };
            let size = self.row_index(added.bindings.len())?;
            rows = if n == 0 {
                (0..size)
                    .map(|i| {
                        let mut row: MatchRow = smallvec![UNSET; count];
                        row[step.pattern] = i;
                        row
                    })
                    .collect()
            } else if step.keys.is_empty() {
                self.cross(&rows, step.pattern, size)?
            } else if let Some((ranges, of_row)) = ranges.filter(|_| step.keys.len() == 1) {
                self.join_ranges(&rows, step, added, &ranges, &of_row)?
            } else {
                self.join_hashed(slots, &rows, step, added)?
            };
        }
        Ok(rows)
    }

    /// The nodes that `rows` bind to the first variable of the path pattern that `step` adds, in
    /// the order they first appear. The join charges each row it reads.
    fn starts(
        &self,
        slots: &Slots<GT>,
        rows: &[MatchRow],
        step: &JoinStep,
    ) -> Result<Starts<GT>, Stop> {
        let key = step.keys.iter().find(|k| k.added == 0);
        let key = key.ok_or_else(|| self.graph.invalid_plan("a deferred path pattern"))?;
        let mut nodes: FxIndexSet<GT::NodeId> = FxIndexSet::default();
        let mut of_row = Vec::with_capacity(rows.len());
        for row in rows {
            let Some(GraphElement::Node(node)) = bound_at(slots, row, key.joined) else {
                of_row.push(UNSET);
                continue;
            };
            // Rows with the same node are often next to each other
            let at = match nodes.last() == Some(node) {
                true => nodes.len() - 1,
                false => nodes.insert_full(node.clone()).0,
            };
            of_row.push(self.row_index(at)?);
        }
        Ok(Starts { nodes, of_row })
    }

    /// The nodes of `bound` that match node pattern `first`, from the smaller of the two sets.
    /// `heads` has the nodes that match it, when they are known. A node costs the units that a
    /// scan charges for it.
    fn bound_heads(
        &self,
        bound: &FxIndexSet<GT::NodeId>,
        first: &NodeMatch<GT>,
        heads: Option<Vec<GT::NodeId>>,
    ) -> Result<Vec<GT::NodeId>, Stop> {
        let fewer = || {
            let matching = self.graph.known_node_count(first);
            matching.is_some_and(|n| bound.len() <= n)
        };
        if bound.is_empty() {
            return Ok(vec![]);
        }
        let mut heads = match heads {
            Some(heads) => heads,
            None if fewer() => {
                let mut found = Vec::with_capacity(bound.len());
                for node in bound {
                    if self.graph.check_node(first, node)? {
                        self.graph.charge(1)?;
                        found.push(node.clone());
                    }
                }
                return Ok(found);
            }
            None => self.graph.heads(first)?,
        };
        heads.retain(|node| bound.contains(node));
        Ok(heads)
    }

    /// For each node of `nodes`, its paths in `added`, whose paths from one node are next to each
    /// other.
    fn ranges(
        &self,
        nodes: &FxIndexSet<GT::NodeId>,
        added: &PathPatternBinding<GT>,
    ) -> Result<Vec<Range<u32>>, Stop> {
        let paths = &added.bindings;
        let mut ranges = vec![0..0; nodes.len()];
        let mut at = 0;
        while let Some(path) = paths.get_index(at) {
            let from = at;
            while paths.get_index(at).is_some_and(|p| p.head == path.head) {
                at += 1;
            }
            if let Some(node) = nodes.get_index_of(&path.head) {
                ranges[node] = self.row_index(from)?..self.row_index(at)?;
            }
        }
        Ok(ranges)
    }

    /// `rows` crossed with the `size` paths of path pattern `pattern`, checked against the budget
    /// before the product is built.
    fn cross(&self, rows: &[MatchRow], pattern: usize, size: u32) -> Result<Vec<MatchRow>, Stop> {
        let width = rows.first().map_or(0, |r| r.len());
        self.graph
            .reserve_product(rows.len(), (size as usize).saturating_mul(width))?;
        let mut joined = vec![];
        for row in rows {
            self.add_rows(row, pattern, 0..size, &mut joined)?;
        }
        Ok(joined)
    }

    /// Appends `row` with each path of `paths` for path pattern `pattern`.
    fn add_rows(
        &self,
        row: &MatchRow,
        pattern: usize,
        paths: impl Iterator<Item = u32>,
        joined: &mut Vec<MatchRow>,
    ) -> Result<(), Stop> {
        for i in paths {
            self.graph.charge(row.len())?;
            let mut row = row.clone();
            row[pattern] = i;
            joined.push(row);
        }
        Ok(())
    }

    /// Charges the read of the keys of each path of `added`. Finding a key's element reads the
    /// path up to the key's position.
    fn charge_build(&self, step: &JoinStep, added: &PathPatternBinding<GT>) -> Result<(), Stop> {
        let cost = step
            .keys
            .iter()
            .fold(0usize, |c, k| c.saturating_add(k.added).saturating_add(1));
        for _ in 0..added.bindings.len() {
            self.graph.charge(cost)?;
            self.graph.count_join_row_built();
        }
        Ok(())
    }

    /// Joins `rows` with `added` on its first node alone: `ranges` holds the paths from each node
    /// that the rows bind, and `of_row` the place of each row's node.
    fn join_ranges(
        &self,
        rows: &[MatchRow],
        step: &JoinStep,
        added: &PathPatternBinding<GT>,
        ranges: &[Range<u32>],
        of_row: &[u32],
    ) -> Result<Vec<MatchRow>, Stop> {
        self.charge_build(step, added)?;
        let cost = probe_cost(step);
        let mut joined = vec![];
        for (row, start) in rows.iter().zip(of_row) {
            self.graph.charge(cost)?;
            self.graph.count_join_row_probed();
            if let Some(range) = ranges.get(*start as usize) {
                self.add_rows(row, step.pattern, range.clone(), &mut joined)?;
            }
        }
        Ok(joined)
    }

    /// Joins `rows` with the paths of `added` through a hash table of their keys.
    fn join_hashed(
        &self,
        slots: &Slots<GT>,
        rows: &[MatchRow],
        step: &JoinStep,
        added: &PathPatternBinding<GT>,
    ) -> Result<Vec<MatchRow>, Stop> {
        self.charge_build(step, added)?;
        let mut table: FxHashMap<JoinKeyValue<'_, GT>, SmallVec<[u32; 1]>> = FxHashMap::default();
        for (i, path) in added.bindings.iter().enumerate() {
            let key = step
                .keys
                .iter()
                .map(|k| added.first_element(path, k.added))
                .collect::<Option<JoinKeyValue<'_, GT>>>();
            if let Some(key) = key {
                table.entry(key).or_default().push(self.row_index(i)?);
            }
        }
        let cost = probe_cost(step);
        let mut joined = vec![];
        for row in rows {
            self.graph.charge(cost)?;
            self.graph.count_join_row_probed();
            let key = step
                .keys
                .iter()
                .map(|k| bound_at(slots, row, k.joined))
                .collect::<Option<JoinKeyValue<'_, GT>>>();
            if let Some(matched) = key.as_ref().and_then(|k| table.get(k)) {
                self.add_rows(row, step.pattern, matched.iter().copied(), &mut joined)?;
            }
        }
        Ok(joined)
    }
}

/// The units of work of reading the keys of one row.
fn probe_cost(step: &JoinStep) -> usize {
    step.keys.iter().fold(0usize, |c, k| {
        c.saturating_add(k.joined.1).saturating_add(1)
    })
}
