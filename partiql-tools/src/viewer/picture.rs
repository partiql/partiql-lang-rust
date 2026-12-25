//! What of a graph the page draws, and the JSON for it.
//!
//! A picture has at most [`MAX_NODES`] nodes and [`MAX_EDGES`] edges, however large the graph is.
//! The elements that the last query matched come first, then some of their neighbors. With
//! nothing matched it stays as it was, or else shows a sample that walks out from a few nodes.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write;
use std::hash::Hash;
use std::sync::Arc;

use partiql_value::{
    Adjacent, EdgeDirection, GEdgeId, GElemRef, GLabelId, GNodeId, GraphTopology, Step,
};
use partiql_vm::value::VmGraph;

use super::server::Elements;
use crate::session::value::property_texts;
use crate::session::Matches;

/// The most nodes that a picture has.
pub(super) const MAX_NODES: usize = 200;
/// The most edges that a picture has.
pub(super) const MAX_EDGES: usize = 400;
/// The nodes of a picture of a larger graph that no query has matched.
const SAMPLE_NODES: usize = 120;
/// A picture with fewer nodes than this gets neighbors of the matched ones. The page draws up to
/// this many in layers.
const WITH_NEIGHBORS: usize = 48;
/// How many edges of one node a sample follows, so that a hub does not take the whole picture.
const FANOUT: usize = 5;
/// How many edges of one node are looked at for ends that are drawn too.
const MAX_EDGE_READS: usize = 4096;
/// The most labels that the page lists.
const MAX_LABELS: usize = 12;
/// The most properties of an element that the page shows.
const MAX_PROPERTIES: usize = 100;
/// The most neighbors that a click on a node adds.
const MAX_NEIGHBORS: usize = 100;
/// The longest text of a property, in bytes.
const MAX_TEXT: usize = 4096;
/// The longest caption, in bytes. The page cuts it further to fit.
const MAX_CAPTION: usize = 120;
/// How many properties are looked at for a caption.
const CAPTION_PROPERTIES: usize = 20;
/// The properties that make a caption, the first that a node has.
const CAPTIONS: [&str; 4] = ["name", "title", "label", "id"];

const DIRECTIONS: [Adjacent; 3] = [Adjacent::Out, Adjacent::In, Adjacent::Undirected];

/// One state of the graph.
pub(super) struct Drawn {
    pub(super) graph: Arc<VmGraph>,
    /// Counts the states, so that a click on an old picture is not answered from a new graph.
    pub(super) version: u64,
}

/// The elements of a picture, by number.
#[derive(Default)]
pub(super) struct Picture {
    nodes: Vec<GNodeId>,
    edges: Vec<GEdgeId>,
}

/// Adds `text` to `out` as a JSON string.
pub(super) fn text(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Adds `items` to `out` as a JSON array, each written by `write`.
fn array<T>(
    out: &mut String,
    items: impl IntoIterator<Item = T>,
    mut write: impl FnMut(&mut String, T),
) {
    out.push('[');
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        write(out, item);
    }
    out.push(']');
}

/// The edges of `node` with their other ends, out first.
fn steps(topology: &GraphTopology, node: GNodeId) -> impl Iterator<Item = &Step> {
    let index = topology.index();
    DIRECTIONS
        .into_iter()
        .flat_map(move |direction| index.steps(node, direction))
        .take(MAX_EDGE_READS)
}

impl Picture {
    /// The picture for `matches`, or the one that follows `before` when there are none. `before`
    /// has the ids of the nodes it showed.
    pub(super) fn new(
        topology: &GraphTopology,
        matches: Option<&Matches>,
        before: &HashSet<String>,
    ) -> Picture {
        let mut nodes = Nodes::default();
        let whole = topology.node_count() <= MAX_NODES;
        let matches = matches.filter(|m| !m.nodes.is_empty());
        if whole {
            topology.nodes().for_each(|n| nodes.add(n));
        } else if let Some(matches) = matches {
            matches.nodes.iter().for_each(|(n, _)| nodes.add(*n));
            nodes.walk(topology, WITH_NEIGHBORS);
        } else {
            if !before.is_empty() {
                for node in topology.nodes() {
                    let id = topology.id(GElemRef::Node(node));
                    if id.is_some_and(|id| before.contains(id)) {
                        nodes.add(node);
                    }
                }
            }
            if nodes.list.is_empty() {
                nodes.sample(topology);
            }
        }
        let matched = matches.map(|m| m.edges.iter().map(|(e, _)| *e));
        let edges = nodes.edges(topology, matched.into_iter().flatten());
        Picture {
            nodes: nodes.list,
            edges,
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The ids of its nodes.
    pub(super) fn ids(&self, topology: &GraphTopology) -> HashSet<String> {
        let ids = self.nodes.iter();
        ids.filter_map(|n| topology.id(GElemRef::Node(*n)))
            .map(ToString::to_string)
            .collect()
    }

    /// The picture's JSON: `"nodes":[...],"edges":[...]`, with the step at which each of `matches`
    /// lights up.
    pub(super) fn json(&self, out: &mut String, graph: &VmGraph, matches: Option<&Matches>) {
        let lit: HashMap<_, _> = matches.iter().flat_map(|m| &m.nodes).copied().collect();
        out.push_str("\"nodes\":");
        array(out, &self.nodes, |out, n| {
            node_json(out, graph, *n, lit.get(n))
        });
        let lit: HashMap<_, _> = matches.iter().flat_map(|m| &m.edges).copied().collect();
        out.push_str(",\"edges\":");
        array(out, &self.edges, |out, e| {
            edge_json(out, graph, *e, lit.get(e))
        });
    }

    /// How many of `matches`' nodes and edges it has.
    pub(super) fn matched(&self, matches: &Matches) -> (usize, usize) {
        fn count<T: Hash + Eq>(matched: &[(T, u32)], drawn: &[T]) -> usize {
            let drawn: HashSet<&T> = drawn.iter().collect();
            matched.iter().filter(|(n, _)| drawn.contains(n)).count()
        }
        (
            count(&matches.nodes, &self.nodes),
            count(&matches.edges, &self.edges),
        )
    }
}

/// The nodes of a picture, in the order they were added.
#[derive(Default)]
struct Nodes {
    list: Vec<GNodeId>,
    set: HashSet<GNodeId>,
}

impl Nodes {
    fn add(&mut self, node: GNodeId) {
        if self.list.len() < MAX_NODES && self.set.insert(node) {
            self.list.push(node);
        }
    }

    /// Adds neighbors of its nodes, then theirs, until it has `most`.
    fn walk(&mut self, topology: &GraphTopology, most: usize) {
        let mut queue: VecDeque<GNodeId> = self.list.iter().copied().collect();
        while let Some(node) = queue.pop_front() {
            let mut added = 0;
            for step in steps(topology, node) {
                if self.list.len() >= most {
                    return;
                }
                if added < FANOUT && !self.set.contains(&step.other) {
                    self.add(step.other);
                    queue.push_back(step.other);
                    added += 1;
                }
            }
        }
    }

    /// Walks out from the first node of each label in turn, then from the second, and so on, until
    /// it has [`SAMPLE_NODES`].
    fn sample(&mut self, topology: &GraphTopology) {
        let by_label: Vec<_> = node_labels(topology).map(|(_, nodes)| nodes).collect();
        let labeled = (0..SAMPLE_NODES).flat_map(|i| {
            by_label
                .iter()
                .filter_map(move |nodes| nodes.get(i).copied())
        });
        // The nodes with no label come last
        for start in labeled.chain(topology.nodes().take(SAMPLE_NODES)) {
            if self.list.len() >= SAMPLE_NODES {
                return;
            }
            self.add(start);
            self.walk(topology, SAMPLE_NODES);
        }
    }

    /// The edges between its nodes: those of `matched` first.
    fn edges(
        &self,
        topology: &GraphTopology,
        matched: impl Iterator<Item = GEdgeId>,
    ) -> Vec<GEdgeId> {
        let mut edges = Vec::new();
        let mut seen = HashSet::new();
        let around = self.list.iter().flat_map(|n| steps(topology, *n));
        for edge in matched.chain(around.map(|step| step.edge)) {
            if edges.len() == MAX_EDGES {
                break;
            }
            let drawn = topology
                .ends(edge)
                .is_some_and(|ends| self.set.contains(&ends.from) && self.set.contains(&ends.to));
            if drawn && seen.insert(edge) {
                edges.push(edge);
            }
        }
        edges
    }
}

/// The labels that nodes have, by name, with their nodes.
fn node_labels(topology: &GraphTopology) -> impl Iterator<Item = (&str, &[GNodeId])> {
    (0..topology.label_count())
        .filter_map(|i| u32::try_from(i).ok().map(GLabelId::new))
        .filter_map(|label| Some((topology.label_name(label)?, topology.labeled_nodes(label))))
        .filter(|(_, nodes)| !nodes.is_empty())
}

/// The graph's numbers and labels: `"name":...,"nodeCount":...,"edgeCount":...,"labels":[...]`.
pub(super) fn graph_json(out: &mut String, name: &str, topology: &GraphTopology) {
    out.push_str("\"name\":");
    text(out, name);
    let _ = write!(
        out,
        ",\"nodeCount\":{},\"edgeCount\":{},\"labelCount\":{},\"labels\":",
        topology.node_count(),
        topology.edge_count(),
        node_labels(topology).count()
    );
    array(
        out,
        node_labels(topology).take(MAX_LABELS),
        |out, (name, nodes)| {
            out.push('[');
            text(out, name);
            let _ = write!(out, ",{}]", nodes.len());
        },
    );
}

/// The first text among `CAPTIONS`, then any string, then the element's key.
fn caption(graph: &VmGraph, node: GNodeId) -> String {
    let (properties, _) = graph.with_payload(GElemRef::Node(node), |payload| {
        payload.map_or_else(Default::default, |view| {
            property_texts(view, CAPTION_PROPERTIES, MAX_CAPTION)
        })
    });
    let named = CAPTIONS.iter().find_map(|caption| {
        properties
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(caption))
    });
    match named.or(properties.first()) {
        Some((_, value)) if !value.is_empty() => value.clone(),
        _ => {
            let id = graph
                .topology()
                .id(GElemRef::Node(node))
                .unwrap_or_default();
            id.chars().take(MAX_CAPTION).collect()
        }
    }
}

fn labels_json(out: &mut String, topology: &GraphTopology, element: GElemRef) {
    array(out, topology.label_names(element).take(MAX_LABELS), text);
}

fn step_json(out: &mut String, step: Option<&u32>) {
    if let Some(step) = step {
        let _ = write!(out, ",\"step\":{step}");
    }
    out.push('}');
}

fn node_json(out: &mut String, graph: &VmGraph, node: GNodeId, step: Option<&u32>) {
    let topology = graph.topology();
    let _ = write!(out, "{{\"n\":{},\"id\":", node.index());
    text(out, topology.id(GElemRef::Node(node)).unwrap_or_default());
    out.push_str(",\"caption\":");
    text(out, &caption(graph, node));
    out.push_str(",\"labels\":");
    labels_json(out, topology, GElemRef::Node(node));
    step_json(out, step);
}

fn edge_json(out: &mut String, graph: &VmGraph, edge: GEdgeId, step: Option<&u32>) {
    let topology = graph.topology();
    let Some(ends) = topology.ends(edge) else {
        out.push_str("null");
        return;
    };
    let _ = write!(
        out,
        "{{\"e\":{},\"from\":{},\"to\":{},\"directed\":{},\"id\":",
        edge.index(),
        ends.from.index(),
        ends.to.index(),
        ends.direction == EdgeDirection::Directed
    );
    text(out, topology.id(GElemRef::Edge(edge)).unwrap_or_default());
    out.push_str(",\"labels\":");
    labels_json(out, topology, GElemRef::Edge(edge));
    step_json(out, step);
}

impl Elements for Drawn {
    /// The properties of the node or edge in `v=VERSION&n=NUMBER` or `v=VERSION&e=NUMBER`, and a
    /// node's neighbors.
    fn answer(&self, query: &str) -> Option<String> {
        let (mut version, mut node, mut edge) = (None, None, None);
        for pair in query.split('&') {
            let (name, value) = pair.split_once('=')?;
            let slot = match name {
                "v" => &mut version,
                "n" => &mut node,
                "e" => &mut edge,
                _ => return None,
            };
            *slot = Some(value.parse::<u64>().ok()?);
        }
        if version? != self.version {
            return Some("{\"old\":true}".to_string());
        }
        let topology = self.graph.topology();
        let number = |n: Option<u64>, count: usize| {
            n.filter(|n| *n < count as u64)
                .and_then(|n| u32::try_from(n).ok())
        };
        let node = number(node, topology.node_count()).map(GNodeId::new);
        let edge = number(edge, topology.edge_count()).map(GEdgeId::new);
        let element = match (node, edge) {
            (Some(node), None) => GElemRef::Node(node),
            (None, Some(edge)) => GElemRef::Edge(edge),
            _ => return None,
        };
        let mut out = "{\"id\":".to_string();
        text(&mut out, topology.id(element).unwrap_or_default());
        out.push_str(",\"labels\":");
        labels_json(&mut out, topology, element);
        let (properties, more) = self.graph.with_payload(element, |payload| {
            payload.map_or_else(Default::default, |view| {
                property_texts(view, MAX_PROPERTIES, MAX_TEXT)
            })
        });
        out.push_str(",\"properties\":");
        array(&mut out, &properties, |out, (name, value)| {
            out.push('[');
            text(out, name);
            out.push(',');
            text(out, value);
            out.push(']');
        });
        let _ = write!(out, ",\"moreProperties\":{more}");
        if let Some(node) = node {
            let mut nodes = Nodes::default();
            nodes.add(node);
            for step in steps(topology, node) {
                if nodes.list.len() > MAX_NEIGHBORS {
                    break;
                }
                nodes.add(step.other);
            }
            let edges = steps(topology, node).filter(|step| nodes.set.contains(&step.other));
            let mut edges: Vec<GEdgeId> = edges.map(|step| step.edge).collect();
            // A loop is a step out and a step in
            edges.sort_unstable();
            edges.dedup();
            edges.truncate(MAX_EDGES);
            let degree = topology.index().degree(node);
            let _ = write!(out, ",\"degree\":{degree},\"nodes\":");
            array(&mut out, &nodes.list, |out, n| {
                node_json(out, &self.graph, *n, None);
            });
            out.push_str(",\"edges\":");
            array(&mut out, &edges, |out, e| {
                edge_json(out, &self.graph, *e, None);
            });
        }
        out.push('}');
        Some(out)
    }
}
