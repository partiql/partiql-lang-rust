//! Per-node adjacency and per-edge ends of a [`SimpleGraph`].

use super::{EdgeDirection, GEdgeId, GLabelId, GNodeId, SimpleGraph};
use lasso::Key;
use std::collections::HashMap;
use std::ops::Range;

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

/// An index over one [`SimpleGraph`]: for each node, its edges by direction and by edge label,
/// and for each edge, its ends. Expanding a node through it reads only that node's edges.
///
/// Build one with [`GraphIndex::build`], in O(V + E × labels per edge). It holds only element
/// ids, so it stays valid exactly as long as the graph it was built from does not change.
///
/// A graph whose public fields were edited by hand never makes it panic: a triple with an
/// index out of range is skipped, and an edge with no triple, or with more than one, has no
/// [`ends`](Self::ends).
#[derive(Debug)]
#[non_exhaustive]
pub struct GraphIndex {
    /// `offsets[3 * node + slot]..offsets[3 * node + slot + 1]` is the range of `steps` for
    /// that node and direction.
    offsets: Vec<usize>,
    /// Steps sorted by node, direction and edge.
    steps: Vec<Step>,
    /// The range of `labeled` for each node, direction and edge label.
    label_ranges: HashMap<(GNodeId, Adjacent, GLabelId), Range<usize>>,
    /// Steps sorted by node, direction, label and edge; an edge appears once per label.
    labeled: Vec<Step>,
    /// The ends of each edge, by edge index.
    ends: Vec<Option<EdgeEnds>>,
}

impl GraphIndex {
    /// Builds the index of `graph`.
    pub fn build(graph: &SimpleGraph) -> Self {
        let nodes = graph.nodes.len();
        let edges = graph.edges.len();
        let valid = |(from, edge, to): &(GNodeId, GEdgeId, GNodeId)| {
            from.0 < nodes && to.0 < nodes && edge.0 < edges
        };

        // (node, direction, step) entries, and the ends of each edge.
        let mut entries: Vec<(GNodeId, Adjacent, Step)> = vec![];
        let mut triples = vec![0usize; edges];
        let mut ends: Vec<Option<EdgeEnds>> = vec![None; edges];
        let mut add = |direction, triple: &(GNodeId, GEdgeId, GNodeId)| {
            let (from, edge, to) = *triple;
            triples[edge.0] += 1;
            ends[edge.0] = Some(EdgeEnds {
                from,
                to,
                direction,
            });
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
        };
        for triple in graph.g_dir.iter().filter(|t| valid(t)) {
            add(EdgeDirection::Directed, triple);
        }
        for triple in graph.g_undir.iter().filter(|t| valid(t)) {
            add(EdgeDirection::Undirected, triple);
        }
        for (edge, count) in triples.iter().enumerate() {
            if *count != 1 {
                ends[edge] = None;
            }
        }

        entries.sort_by_key(|(node, dir, step)| (node.0, dir.slot(), step.edge.0, step.other.0));
        let mut offsets = vec![0usize; 3 * nodes + 1];
        for (node, dir, _) in &entries {
            offsets[3 * node.0 + dir.slot() + 1] += 1;
        }
        for i in 1..offsets.len() {
            offsets[i] += offsets[i - 1];
        }

        let mut labeled: Vec<(GNodeId, Adjacent, GLabelId, Step)> = entries
            .iter()
            .flat_map(|(node, dir, step)| {
                graph.edges[step.edge.0]
                    .labels
                    .0
                    .iter()
                    .map(move |label| (*node, *dir, *label, *step))
            })
            .collect();
        labeled.sort_by_key(|(node, dir, label, step)| {
            (
                node.0,
                dir.slot(),
                label.0.into_usize(),
                step.edge.0,
                step.other.0,
            )
        });
        let mut label_ranges = HashMap::new();
        let mut start = 0;
        for i in 1..=labeled.len() {
            let key = |j: usize| (labeled[j].0, labeled[j].1, labeled[j].2);
            if i == labeled.len() || key(i) != key(start) {
                label_ranges.insert(key(start), start..i);
                start = i;
            }
        }

        GraphIndex {
            offsets,
            steps: entries.into_iter().map(|(_, _, step)| step).collect(),
            label_ranges,
            labeled: labeled.into_iter().map(|(_, _, _, step)| step).collect(),
            ends,
        }
    }

    /// The steps at `node` in direction `dir`, sorted by edge. Empty for a node the graph
    /// does not have.
    pub fn steps(&self, node: GNodeId, dir: Adjacent) -> &[Step] {
        let slot = node
            .0
            .checked_mul(3)
            .and_then(|i| i.checked_add(dir.slot()));
        match slot {
            Some(i) if i + 1 < self.offsets.len() => {
                &self.steps[self.offsets[i]..self.offsets[i + 1]]
            }
            _ => &[],
        }
    }

    /// The steps at `node` in direction `dir` whose edge has `label`, sorted by edge.
    pub fn labeled_steps(&self, node: GNodeId, dir: Adjacent, label: GLabelId) -> &[Step] {
        match self.label_ranges.get(&(node, dir, label)) {
            Some(range) => &self.labeled[range.clone()],
            None => &[],
        }
    }

    /// The ends of `edge`, or `None` for an edge the graph does not have, or one whose
    /// endpoints were edited by hand so that it has no triple or several.
    pub fn ends(&self, edge: GEdgeId) -> Option<EdgeEnds> {
        self.ends.get(edge.0).copied().flatten()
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
    use crate::graph::GraphBuilder;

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
        steps
            .iter()
            .map(|s| (g.edges[s.edge.0].id.clone(), g.nodes[s.other.0].id.clone()))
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
        let index = GraphIndex::build(&g);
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
    }

    #[test]
    fn steps_by_label() {
        let g = graph();
        let index = GraphIndex::build(&g);
        let label = |name: &str| GLabelId(g.labels.get(name).expect("label"));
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
    }

    #[test]
    fn edge_ends() {
        let g = graph();
        let index = GraphIndex::build(&g);
        let ends = index.ends(GEdgeId(1)).expect("ends");
        assert_eq!(
            (ends.from, ends.to, ends.direction),
            (GNodeId(2), GNodeId(0), EdgeDirection::Directed)
        );
        let ends = index.ends(GEdgeId(3)).expect("ends");
        assert_eq!(ends.direction, EdgeDirection::Undirected);
        assert_eq!(index.ends(GEdgeId(99)), None);
    }

    #[test]
    fn hand_edited_graph_does_not_panic() {
        let mut g = graph();
        g.g_dir.push((GNodeId(7), GEdgeId(0), GNodeId(0)));
        g.g_dir.push((GNodeId(0), GEdgeId(9), GNodeId(0)));
        // Edge 1 gets a second triple, and edge 2 loses its only one.
        g.g_dir.push((GNodeId(0), GEdgeId(1), GNodeId(1)));
        g.g_dir.retain(|(_, e, _)| e.0 != 2);
        let index = GraphIndex::build(&g);
        assert!(index.ends(GEdgeId(0)).is_some());
        assert_eq!(index.ends(GEdgeId(1)), None);
        assert_eq!(index.ends(GEdgeId(2)), None);
        assert_eq!(index.steps(GNodeId(0), Adjacent::Out).len(), 2);
    }

    #[test]
    fn binding_edge_ends_with_and_without_the_index() {
        use crate::graph::{GElemBinding, GElemRef};
        let mut g = graph();
        g.g_dir.retain(|(_, e, _)| e.0 != 2);
        let index = GraphIndex::build(&g);
        for elem in [
            Some(GElemRef::Edge(GEdgeId(0))),
            Some(GElemRef::Edge(GEdgeId(2))),
            Some(GElemRef::Edge(GEdgeId(3))),
            Some(GElemRef::Node(GNodeId(0))),
            None,
        ] {
            let scanned = GElemBinding::new(&g, elem).edge_ends();
            let indexed = GElemBinding::with_index(&g, &index, elem).edge_ends();
            assert_eq!(scanned, indexed, "{elem:?}");
        }
        assert!(GElemBinding::new(&g, Some(GElemRef::Edge(GEdgeId(0))))
            .edge_ends()
            .is_some());
        assert!(GElemBinding::new(&g, Some(GElemRef::Edge(GEdgeId(2))))
            .edge_ends()
            .is_none());
    }
}
