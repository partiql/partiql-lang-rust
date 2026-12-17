//! Per-node adjacency of a graph.

use super::{EdgeDirection, GEdgeId, GElemRef, GLabelId, GNodeId, GraphTopology};
use std::collections::HashMap;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// How many indexes this thread built.
    static BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many indexes this thread built.
#[cfg(any(test, feature = "test-support"))]
pub(super) fn builds() -> usize {
    BUILDS.with(std::cell::Cell::get)
}

fn count_build() {
    #[cfg(any(test, feature = "test-support"))]
    BUILDS.with(|b| b.set(b.get() + 1));
}

/// The edges at one node, seen from that node.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Adjacent {
    /// Directed edges whose source is the node.
    Out,
    /// Directed edges whose destination is the node.
    In,
    /// Undirected edges with the node as an endpoint.
    Undirected,
}

impl Adjacent {
    const ALL: [Adjacent; 3] = [Adjacent::Out, Adjacent::In, Adjacent::Undirected];

    fn slot(self) -> usize {
        match self {
            Adjacent::Out => 0,
            Adjacent::In => 1,
            Adjacent::Undirected => 2,
        }
    }
}

/// One entry of a node's adjacency: an edge, and the node at its other end.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
pub struct Step {
    /// The edge.
    pub edge: GEdgeId,
    /// The edge's other endpoint; the node itself for a self-loop.
    pub other: GNodeId,
}

/// The endpoints and direction of an edge.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
#[non_exhaustive]
pub struct EdgeEnds {
    /// The source of a directed edge; the first endpoint of an undirected one.
    pub from: GNodeId,
    /// The destination of a directed edge; the second endpoint of an undirected one.
    pub to: GNodeId,
    /// Whether the edge is directed.
    pub direction: EdgeDirection,
}

impl EdgeEnds {
    /// The number of adjacency entries of the edge: one at each end, and one in all for an
    /// undirected self-loop.
    pub(super) fn entries(&self) -> u64 {
        match self.direction {
            EdgeDirection::Undirected if self.from == self.to => 1,
            _ => 2,
        }
    }
}

/// The adjacency index of a [`GraphTopology`]: for each node, its edges by direction and by
/// edge label. Expanding a node through it reads only that node's edges.
///
/// The topology builds it once, in O(V + E × labels per edge), and keeps it; read it with
/// [`GraphTopology::index`]. Offsets and ids are `u32`, which the builder checks every count
/// against.
#[derive(Debug)]
#[non_exhaustive]
pub struct GraphIndex {
    /// `offsets[3 * node + slot]..offsets[3 * node + slot + 1]` is the range of `steps` for
    /// that node and direction.
    offsets: Box<[u32]>,
    /// Steps sorted by node, direction and edge.
    steps: Box<[Step]>,
    /// The range of `labeled` for each node, direction and edge label.
    label_ranges: HashMap<(GNodeId, Adjacent, GLabelId), (u32, u32)>,
    /// Steps sorted by node, direction, label and edge; an edge appears once per label.
    labeled: Box<[Step]>,
}

/// A `u32` offset into an array whose length the builder checked against `u32::MAX`.
fn offset(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

impl GraphIndex {
    /// An index of no nodes, a placeholder until [`Self::build`] replaces it.
    pub(crate) fn empty() -> Self {
        GraphIndex {
            offsets: Box::new([0]),
            steps: Box::new([]),
            label_ranges: HashMap::new(),
            labeled: Box::new([]),
        }
    }

    /// Builds the index of `topology`, whose ends and labels are already set. Crate-private:
    /// only the builder makes one, after it checked the counts.
    pub(crate) fn build(topology: &GraphTopology) -> Self {
        count_build();
        let nodes = topology.node_count();

        // (node, direction, step) entries.
        let mut entries: Vec<(GNodeId, Adjacent, Step)> = vec![];
        for edge in topology.edges() {
            let Some(EdgeEnds {
                from,
                to,
                direction,
            }) = topology.ends(edge)
            else {
                continue;
            };
            match direction {
                EdgeDirection::Directed => {
                    entries.push((from, Adjacent::Out, Step { edge, other: to }));
                    entries.push((to, Adjacent::In, Step { edge, other: from }));
                }
                EdgeDirection::Undirected => {
                    entries.push((from, Adjacent::Undirected, Step { edge, other: to }));
                    if from != to {
                        entries.push((to, Adjacent::Undirected, Step { edge, other: from }));
                    }
                }
            }
        }

        entries.sort_by_key(|(node, dir, step)| (node.0, dir.slot(), step.edge.0, step.other.0));
        let mut offsets = vec![0u32; 3 * nodes + 1];
        for (node, dir, _) in &entries {
            offsets[3 * node.index() + dir.slot() + 1] += 1;
        }
        for i in 1..offsets.len() {
            offsets[i] += offsets[i - 1];
        }

        let mut labeled: Vec<(GNodeId, Adjacent, GLabelId, Step)> = entries
            .iter()
            .flat_map(|(node, dir, step)| {
                topology
                    .labels(GElemRef::Edge(step.edge))
                    .iter()
                    .map(move |label| (*node, *dir, *label, *step))
            })
            .collect();
        labeled.sort_by_key(|(node, dir, label, step)| {
            (node.0, dir.slot(), label.0, step.edge.0, step.other.0)
        });
        let mut label_ranges = HashMap::new();
        let mut start = 0;
        for i in 1..=labeled.len() {
            let key = |j: usize| (labeled[j].0, labeled[j].1, labeled[j].2);
            if i == labeled.len() || key(i) != key(start) {
                label_ranges.insert(key(start), (offset(start), offset(i)));
                start = i;
            }
        }

        GraphIndex {
            offsets: offsets.into_boxed_slice(),
            steps: entries.into_iter().map(|(_, _, step)| step).collect(),
            label_ranges,
            labeled: labeled.into_iter().map(|(_, _, _, step)| step).collect(),
        }
    }

    /// The steps at `node` in direction `dir`, sorted by edge. Empty for a node the graph
    /// does not have.
    pub fn steps(&self, node: GNodeId, dir: Adjacent) -> &[Step] {
        let slot = node
            .index()
            .checked_mul(3)
            .and_then(|i| i.checked_add(dir.slot()));
        let range = slot.and_then(|i| {
            let start = *self.offsets.get(i)?;
            let end = *self.offsets.get(i.checked_add(1)?)?;
            Some(start as usize..end as usize)
        });
        range.and_then(|r| self.steps.get(r)).unwrap_or_default()
    }

    /// The steps at `node` in direction `dir` whose edge has `label`, sorted by edge.
    pub fn labeled_steps(&self, node: GNodeId, dir: Adjacent, label: GLabelId) -> &[Step] {
        match self.label_ranges.get(&(node, dir, label)) {
            Some((start, end)) => self
                .labeled
                .get(*start as usize..*end as usize)
                .unwrap_or_default(),
            None => &[],
        }
    }

    /// The number of steps at `node`, over every direction.
    pub fn degree(&self, node: GNodeId) -> usize {
        Adjacent::ALL
            .iter()
            .map(|dir| self.steps(node, *dir).len())
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{GraphBuilder, SimpleGraph};

    fn graph() -> SimpleGraph {
        GraphBuilder::new()
            .node("a", ["A"], None)
            .node("b", Vec::<String>::new(), None)
            .node("c", Vec::<String>::new(), None)
            .edge("ab", "a", "b", ["X", "Y"], None, EdgeDirection::Directed)
            .edge("ca", "c", "a", ["X"], None, EdgeDirection::Directed)
            .edge("aa", "a", "a", ["Z"], None, EdgeDirection::Directed)
            .edge(
                "bc",
                "b",
                "c",
                Vec::<String>::new(),
                None,
                EdgeDirection::Undirected,
            )
            .edge("cc", "c", "c", ["X"], None, EdgeDirection::Undirected)
            .build()
            .expect("graph")
    }

    fn ids(g: &SimpleGraph, steps: &[Step]) -> Vec<(String, String)> {
        let t = g.topology();
        let id = |e| t.id(e).expect("id").to_string();
        steps
            .iter()
            .map(|s| (id(GElemRef::Edge(s.edge)), id(GElemRef::Node(s.other))))
            .collect()
    }

    fn pairs(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn steps_by_direction() {
        let g = graph();
        let index = g.topology().index();
        let (a, b, c) = (GNodeId(0), GNodeId(1), GNodeId(2));
        assert_eq!(
            ids(&g, index.steps(a, Adjacent::Out)),
            pairs(&[("ab", "b"), ("aa", "a")])
        );
        assert_eq!(
            ids(&g, index.steps(a, Adjacent::In)),
            pairs(&[("ca", "c"), ("aa", "a")])
        );
        assert!(index.steps(a, Adjacent::Undirected).is_empty());
        assert_eq!(
            ids(&g, index.steps(b, Adjacent::Undirected)),
            pairs(&[("bc", "c")])
        );
        // An undirected self-loop is listed once.
        assert_eq!(
            ids(&g, index.steps(c, Adjacent::Undirected)),
            pairs(&[("bc", "b"), ("cc", "c")])
        );
        assert_eq!(index.degree(a), 4);
        assert!(index.steps(GNodeId(99), Adjacent::Out).is_empty());
        assert!(index
            .steps(GNodeId(u32::MAX), Adjacent::Undirected)
            .is_empty());
    }

    #[test]
    fn steps_by_label() {
        let g = graph();
        let index = g.topology().index();
        let label = |name: &str| g.topology().label_id(name).expect("label");
        let a = GNodeId(0);
        // An edge with two labels is listed under each.
        assert_eq!(
            ids(&g, index.labeled_steps(a, Adjacent::Out, label("X"))),
            pairs(&[("ab", "b")])
        );
        assert_eq!(
            ids(&g, index.labeled_steps(a, Adjacent::Out, label("Y"))),
            pairs(&[("ab", "b")])
        );
        assert_eq!(
            ids(&g, index.labeled_steps(a, Adjacent::In, label("X"))),
            pairs(&[("ca", "c")])
        );
        assert_eq!(
            ids(&g, index.labeled_steps(a, Adjacent::Out, label("Z"))),
            pairs(&[("aa", "a")])
        );
        assert!(index
            .labeled_steps(a, Adjacent::Undirected, label("X"))
            .is_empty());
        assert!(index
            .labeled_steps(a, Adjacent::Out, GLabelId(99))
            .is_empty());
    }

    #[test]
    fn edge_ends() {
        let g = graph();
        let t = g.topology();
        let ends = t.ends(GEdgeId(1)).expect("ends");
        assert_eq!(
            (ends.from, ends.to, ends.direction),
            (GNodeId(2), GNodeId(0), EdgeDirection::Directed)
        );
        let ends = t.ends(GEdgeId(3)).expect("ends");
        assert_eq!(ends.direction, EdgeDirection::Undirected);
        assert_eq!(t.ends(GEdgeId(99)), None);
    }

    #[test]
    fn steps_are_u32_pairs() {
        assert_eq!(std::mem::size_of::<Step>(), 8);
    }

    #[test]
    fn a_graph_builds_its_index_once() {
        let before = builds();
        let g = graph();
        assert_eq!(builds() - before, 1);
        for _ in 0..3 {
            let _ = g.topology().index().degree(GNodeId(0));
        }
        let _ = crate::Graph::from(g).clone();
        assert_eq!(builds() - before, 1);
    }
}
