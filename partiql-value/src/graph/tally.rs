//! How many elements of a graph have the same labels.

use super::{EdgeDirection, GElemRef, GLabelId, GraphTopology};
use std::collections::HashMap;
use std::hash::Hash;

/// The elements of a [`GraphTopology`], counted by their labels. Each element is in one group, so
/// the elements that pass any test of labels alone are the sum of the groups that pass it.
///
/// The topology builds it once, in O(V + E), and never changes, so the counts stay right.
#[derive(Debug, Default)]
pub(super) struct LabelTally {
    /// Each distinct list of labels that a node has, and how many nodes have it.
    pub(super) nodes: Box<[(Box<[GLabelId]>, u64)]>,
    pub(super) edges: Box<[EdgeGroup]>,
}

/// Edges with the same labels and direction that all are self-loops, or all are not.
#[derive(Debug)]
pub(super) struct EdgeGroup {
    pub(super) labels: Box<[GLabelId]>,
    pub(super) direction: EdgeDirection,
    pub(super) self_loop: bool,
    pub(super) count: u64,
}

impl LabelTally {
    pub(super) fn heap_bytes(&self) -> usize {
        let nodes = self.nodes.iter().map(|(labels, _)| size_of_val(&**labels));
        let edges = self.edges.iter().map(|g| size_of_val(&*g.labels));
        size_of_val(&*self.nodes) + size_of_val(&*self.edges) + nodes.chain(edges).sum::<usize>()
    }

    pub(super) fn build(topology: &GraphTopology) -> Self {
        let nodes = topology.nodes().map(|n| topology.labels(GElemRef::Node(n)));
        let edges = topology.edges().map(|e| {
            let ends = topology.ends(e).expect("each edge of a topology has ends");
            let labels = topology.labels(GElemRef::Edge(e));
            (labels, ends.direction, ends.from == ends.to)
        });
        LabelTally {
            nodes: count_equal(nodes)
                .into_iter()
                .map(|(labels, count)| (labels.into(), count))
                .collect(),
            edges: count_equal(edges)
                .into_iter()
                .map(|((labels, direction, self_loop), count)| EdgeGroup {
                    labels: labels.into(),
                    direction,
                    self_loop,
                    count,
                })
                .collect(),
        }
    }
}

/// Each distinct item and how many times it comes, sorted. Graphs are often loaded one label at
/// a time, so a run of equal items is counted before it is looked up.
fn count_equal<T: Copy + Ord + Hash>(items: impl Iterator<Item = T>) -> Vec<(T, u64)> {
    let mut counts: HashMap<T, u64> = HashMap::new();
    let mut run: Option<(T, u64)> = None;
    for item in items {
        match &mut run {
            Some((same, count)) if *same == item => *count += 1,
            _ => {
                if let Some((done, count)) = run.replace((item, 1)) {
                    *counts.entry(done).or_default() += count;
                }
            }
        }
    }
    if let Some((done, count)) = run {
        *counts.entry(done).or_default() += count;
    }
    let mut counts: Vec<(T, u64)> = counts.into_iter().collect();
    counts.sort_unstable();
    counts
}
