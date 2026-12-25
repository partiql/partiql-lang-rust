//! Per-node adjacency of a graph.

use std::ops::Range;

use super::{Adjacent, EdgeDirection, GEdgeId, GElemRef, GLabelId, GNodeId, GraphTopology};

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

const ADJACENT: [Adjacent; 3] = [Adjacent::Out, Adjacent::In, Adjacent::Undirected];

/// The position of `dir` among a node's ranges in [`GraphIndex`].
fn slot(dir: Adjacent) -> usize {
    match dir {
        Adjacent::Out => 0,
        Adjacent::In => 1,
        Adjacent::Undirected => 2,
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

/// The endpoints and direction of an edge of a [`GraphTopology`].
pub type EdgeEnds = partiql_graph_store::EdgeEnds<GNodeId>;

/// The number of adjacency entries of an edge: one at each end, and one in all for an
/// undirected self-loop.
pub(super) fn entries(ends: &EdgeEnds) -> u64 {
    match ends.direction {
        EdgeDirection::Undirected if ends.from == ends.to => 1,
        _ => 2,
    }
}

/// The adjacency index of a [`GraphTopology`]: for each node, its edges by direction and by
/// edge label. Expanding a node through it reads only that node's edges.
///
/// The topology builds it once and keeps it; read it with [`GraphTopology::index`]. The build
/// takes O(V + E × labels per edge) time, plus a sort by label of each node's steps in one
/// direction when they have more than one label. Offsets and ids are `u32`, which the builder
/// checks every count against.
#[derive(Debug)]
#[non_exhaustive]
pub struct GraphIndex {
    /// `offsets[3 * node + slot]..offsets[3 * node + slot + 1]` is the range of `steps` for
    /// that node and direction.
    offsets: Box<[u32]>,
    /// Steps sorted by node, direction and edge.
    steps: Box<[Step]>,
    /// `run_offsets[3 * node + slot]..run_offsets[3 * node + slot + 1]` is the range of `runs`
    /// for that node and direction.
    run_offsets: Box<[u32]>,
    /// The steps with one label of a node and direction: the label, and where they start in
    /// `labeled`. They end where the next run starts. Sorted by node, direction and label.
    runs: Box<[(GLabelId, u32)]>,
    /// Steps sorted by node, direction, label and edge; an edge appears once per label. `None`
    /// when that is `steps`.
    labeled: Option<Box<[Step]>>,
}

/// A `u32` offset into an array whose length the builder checked against `u32::MAX`.
fn offset(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The range of a node and direction in an array that `offsets` divides, which has an entry
/// where each range starts and one for the end of the last.
#[inline]
fn range(offsets: &[u32], node: GNodeId, dir: Adjacent) -> Option<Range<usize>> {
    let at = node.index().checked_mul(3)?.checked_add(slot(dir))?;
    let start = *offsets.get(at)?;
    let end = *offsets.get(at.checked_add(1)?)?;
    Some(start as usize..end as usize)
}

/// Calls `f` with each adjacency entry of `topology` and the position of its range in
/// [`GraphIndex`], in the order of the edges.
fn for_each_entry(topology: &GraphTopology, mut f: impl FnMut(usize, Step)) {
    let at = |node: GNodeId, dir| 3 * node.index() + slot(dir);
    for (edge, ends) in topology.edges().zip(topology.all_ends()) {
        let (from, to) = (ends.from, ends.to);
        match ends.direction {
            EdgeDirection::Directed => {
                f(at(from, Adjacent::Out), Step { edge, other: to });
                f(at(to, Adjacent::In), Step { edge, other: from });
            }
            EdgeDirection::Undirected => {
                f(at(from, Adjacent::Undirected), Step { edge, other: to });
                if from != to {
                    f(at(to, Adjacent::Undirected), Step { edge, other: from });
                }
            }
        }
    }
}

/// The steps of `topology` sorted by node, direction and edge, by a counting sort, and the
/// `offsets` of [`range`] for them.
fn sorted_steps(topology: &GraphTopology) -> (Box<[u32]>, Box<[Step]>) {
    let ranges = 3 * topology.node_count();
    // One entry more than the offsets. After the counts are added up, `next[at + 1]` is where
    // range `at` starts, and once its steps are placed, where it ends, which is its offset.
    let mut next = vec![0u32; ranges + 2];
    for_each_entry(topology, |at, _| next[at + 2] += 1);
    for i in 1..next.len() {
        next[i] += next[i - 1];
    }
    let nowhere = Step {
        edge: GEdgeId(0),
        other: GNodeId(0),
    };
    let mut steps = vec![nowhere; next.last().map_or(0, |end| *end as usize)];
    for_each_entry(topology, |at, step| {
        let end = &mut next[at + 1];
        steps[*end as usize] = step;
        *end += 1;
    });
    next.pop();
    (next.into_boxed_slice(), steps.into_boxed_slice())
}

impl GraphIndex {
    pub(super) fn heap_bytes(&self) -> usize {
        size_of_val(&*self.offsets)
            + size_of_val(&*self.steps)
            + size_of_val(&*self.run_offsets)
            + size_of_val(&*self.runs)
            + self.labeled.as_deref().map_or(0, size_of_val)
    }

    /// An index of no nodes, a placeholder until [`Self::build`] replaces it.
    pub(crate) fn empty() -> Self {
        GraphIndex {
            offsets: Box::new([0]),
            steps: Box::new([]),
            run_offsets: Box::new([0]),
            runs: Box::new([]),
            labeled: None,
        }
    }

    /// Builds the index of `topology`, whose ends and labels are already set. Crate-private:
    /// only the builder makes one, after it checked the counts.
    pub(crate) fn build(topology: &GraphTopology) -> Self {
        count_build();
        let (offsets, steps) = sorted_steps(topology);

        let mut run_offsets = Vec::with_capacity(offsets.len());
        run_offsets.push(0);
        let mut runs: Vec<(GLabelId, u32)> = vec![];
        // The labeled steps so far, `None` while they are the first `placed` of `steps`
        let mut labeled: Option<Vec<Step>> = None;
        let mut placed = 0;
        let mut of_range: Vec<(GLabelId, Step)> = vec![];
        for (start, end) in offsets.iter().zip(&offsets[1..]) {
            of_range.clear();
            for step in &steps[*start as usize..*end as usize] {
                let labels = topology.labels(GElemRef::Edge(step.edge)).iter();
                of_range.extend(labels.map(|label| (*label, *step)));
            }
            if !of_range.is_sorted_by_key(|(label, _)| *label) {
                // Stable, so the steps with one label stay sorted by edge
                of_range.sort_by_key(|(label, _)| *label);
            }
            let first_run = runs.len();
            for (label, step) in &of_range {
                if runs[first_run..].last().map(|(last, _)| last) != Some(label) {
                    runs.push((*label, offset(placed)));
                }
                // Equal steps are enough: a loop's two steps are equal, and only values are read
                if labeled.is_none() && steps.get(placed) != Some(step) {
                    let mut same = Vec::with_capacity(steps.len());
                    same.extend_from_slice(&steps[..placed]);
                    labeled = Some(same);
                }
                if let Some(labeled) = &mut labeled {
                    labeled.push(*step);
                }
                placed += 1;
            }
            run_offsets.push(offset(runs.len()));
        }
        if labeled.is_none() && placed < steps.len() {
            // The edges of the last steps have no label
            labeled = Some(steps[..placed].to_vec());
        }

        GraphIndex {
            offsets,
            steps,
            run_offsets: run_offsets.into_boxed_slice(),
            runs: runs.into_boxed_slice(),
            labeled: labeled.map(Vec::into_boxed_slice),
        }
    }

    /// The steps at `node` in direction `dir`, sorted by edge. Empty for a node the graph
    /// does not have.
    pub fn steps(&self, node: GNodeId, dir: Adjacent) -> &[Step] {
        range(&self.offsets, node, dir)
            .and_then(|r| self.steps.get(r))
            .unwrap_or_default()
    }

    /// The steps at `node` in direction `dir` whose edge has `label`, sorted by edge.
    pub fn labeled_steps(&self, node: GNodeId, dir: Adjacent, label: GLabelId) -> &[Step] {
        let labeled = || {
            let of_node = range(&self.run_offsets, node, dir)?;
            let first = of_node.start;
            let at = self.runs.get(of_node)?;
            let run = first + at.binary_search_by_key(&label, |(label, _)| *label).ok()?;
            let start = self.runs[run].1 as usize;
            let labeled = self.labeled.as_ref().unwrap_or(&self.steps);
            match self.runs.get(run + 1) {
                Some((_, end)) => labeled.get(start..*end as usize),
                None => labeled.get(start..),
            }
        };
        labeled().unwrap_or_default()
    }

    /// The number of steps at `node`, over every direction.
    pub fn degree(&self, node: GNodeId) -> usize {
        ADJACENT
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

    /// For every node, direction and label, the steps by label are those steps of the node whose
    /// edge has the label.
    #[test]
    fn steps_by_label_are_the_steps_with_it() {
        let nodes = ["a", "b", "c", "d"];
        let labels = ["V", "W", "X", "Y", "Z"];
        let mut g = GraphBuilder::new();
        for node in nodes {
            g = g.node(node, ["N"], None);
        }
        // `d` has no edge, and the labels of an edge are the bits of `i`.
        for i in 0..64usize {
            let direction = match i % 3 {
                0 => EdgeDirection::Undirected,
                _ => EdgeDirection::Directed,
            };
            let of_edge = labels
                .iter()
                .enumerate()
                .filter(|(bit, _)| i >> bit & 1 == 1);
            let of_edge: Vec<&str> = of_edge.map(|(_, label)| *label).collect();
            let (from, to) = (nodes[i / 7 % 3], nodes[i / 5 % 3]);
            g = g.edge(format!("e{i}"), from, to, of_edge, None, direction);
        }
        let g = g.build().expect("a graph");
        let t = g.topology();
        for node in t.nodes() {
            for dir in ADJACENT {
                for label in labels {
                    let label = t.label_id(label).expect("a label");
                    let has = |s: &&Step| t.has_label(GElemRef::Edge(s.edge), label);
                    let steps = t.index().steps(node, dir).iter().filter(has).copied();
                    assert_eq!(
                        t.index().labeled_steps(node, dir, label),
                        steps.collect::<Vec<_>>(),
                        "{node:?} {dir:?} {label:?}"
                    );
                }
                // A label of the nodes that no edge has.
                let of_nodes = t.label_id("N").expect("a label");
                assert_eq!(t.index().labeled_steps(node, dir, of_nodes), []);
            }
        }
        // Nodes that the graph does not have, the first of them right after its last.
        let label = t.label_id("V").expect("a label");
        for node in [4, 99, u32::MAX] {
            for dir in ADJACENT {
                assert_eq!(t.index().labeled_steps(GNodeId(node), dir, label), []);
            }
        }
    }

    /// The labeled steps are not kept twice when they are the steps, and only then.
    #[test]
    fn labeled_steps_are_shared_when_they_are_the_steps() {
        /// The target and the labels of an edge.
        type Edge = (&'static str, &'static [&'static str]);
        let build = |edges: &[Edge]| {
            let mut g = GraphBuilder::new()
                .node("a", ["N"], None)
                .node("b", ["N"], None);
            for (i, (to, labels)) in edges.iter().enumerate() {
                let direction = EdgeDirection::Directed;
                g = g.edge(format!("e{i}"), "a", *to, labels.to_vec(), None, direction);
            }
            g.build().expect("a graph")
        };
        let cases: [(&[Edge], bool); 8] = [
            (&[("b", &["X"]), ("b", &["X"])], true),
            (&[("b", &["X"]), ("b", &["Y"])], true),
            (&[("b", &["Y"]), ("b", &["X"])], false),
            (&[("b", &["X", "Y"])], false),
            // The last steps have no label
            (&[("b", &["X"]), ("b", &[])], false),
            (&[("b", &[])], false),
            // The loop of `a`
            (&[("a", &["X"])], true),
            (&[("a", &["X", "Y"])], false),
        ];
        for (edges, shared) in cases {
            let g = build(edges);
            let t = g.topology();
            assert_eq!(t.index().labeled.is_none(), shared, "{edges:?}");
            for node in t.nodes() {
                for dir in ADJACENT {
                    for label in (0..t.label_count()).map(|l| GLabelId(offset(l))) {
                        let has = |s: &&Step| t.has_label(GElemRef::Edge(s.edge), label);
                        let steps = t.index().steps(node, dir).iter().filter(has).copied();
                        let steps: Vec<_> = steps.collect();
                        assert_eq!(t.index().labeled_steps(node, dir, label), steps);
                    }
                }
            }
        }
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
