//! Serde for graphs, in the shape of the Ion `$graph::` literal:
//!
//! ```json
//! {"nodes": [{"id": "n1", "labels": ["A"], "payload": ...}],
//!  "edges": [{"id": "e1", "labels": [], "ends": ["n1", "->", "n2"], "payload": ...}]}
//! ```
//!
//! Labels are written sorted, and `payload` is always written (`None` for an absent payload).
//! A directed edge is written `->` from its source, so an edge read as `(a <- b)` is written
//! `["b", "->", "a"]`.

use super::{EdgeDirection, GElem, Graph, GraphBuilder, SimpleGraph};
use crate::Value;
use serde::de::Error as _;
use serde::ser::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Serialize)]
struct NodeOut<'a> {
    id: &'a str,
    labels: Vec<&'a str>,
    payload: &'a Option<Value>,
}

#[derive(Serialize)]
struct EdgeOut<'a> {
    id: &'a str,
    labels: Vec<&'a str>,
    ends: (&'a str, &'static str, &'a str),
    payload: &'a Option<Value>,
}

#[derive(Serialize)]
struct GraphOut<'a> {
    nodes: Vec<NodeOut<'a>>,
    edges: Vec<EdgeOut<'a>>,
}

#[derive(Deserialize)]
struct NodeIn {
    id: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    payload: Option<Value>,
}

#[derive(Deserialize)]
struct EdgeIn {
    id: String,
    #[serde(default)]
    labels: Vec<String>,
    ends: (String, String, String),
    #[serde(default)]
    payload: Option<Value>,
}

#[derive(Deserialize)]
struct GraphIn {
    nodes: Vec<NodeIn>,
    edges: Vec<EdgeIn>,
}

fn labels<'a, E: serde::ser::Error>(g: &'a SimpleGraph, e: &'a GElem) -> Result<Vec<&'a str>, E> {
    g.label_names(e)
        .into_iter()
        .map(|l| l.ok_or_else(|| E::custom(format!("element '{}' has an unknown label", e.id))))
        .collect()
}

impl Serialize for Graph {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let Graph::Simple(g) = self;
        let nodes = g
            .nodes
            .iter()
            .map(|n| {
                Ok(NodeOut {
                    id: &n.id,
                    labels: labels::<S::Error>(g, n)?,
                    payload: &n.value,
                })
            })
            .collect::<Result<Vec<_>, S::Error>>()?;

        let (ends, stray) = g.edge_ends();
        if let Some((e, ..)) = stray.first() {
            return Err(S::Error::custom(format!(
                "graph has a connection for edge index {e}, which is not an edge"
            )));
        }
        let node_id = |idx: usize| {
            g.nodes.get(idx).map(|n| n.id.as_str()).ok_or_else(|| {
                S::Error::custom(format!(
                    "graph has a connection to node index {idx}, which is not a node"
                ))
            })
        };
        let edges = g
            .edges
            .iter()
            .zip(ends)
            .map(|(e, es)| {
                let [(direction, from, to)] = es[..] else {
                    return Err(S::Error::custom(format!(
                        "edge '{}' has {} connections; it must have exactly one",
                        e.id,
                        es.len()
                    )));
                };
                let arrow = match direction {
                    EdgeDirection::Directed => "->",
                    EdgeDirection::Undirected => "--",
                };
                Ok(EdgeOut {
                    id: &e.id,
                    labels: labels::<S::Error>(g, e)?,
                    ends: (node_id(from)?, arrow, node_id(to)?),
                    payload: &e.value,
                })
            })
            .collect::<Result<Vec<_>, S::Error>>()?;

        GraphOut { nodes, edges }.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Graph {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let GraphIn { nodes, edges } = GraphIn::deserialize(deserializer)?;
        let mut builder = GraphBuilder::new();
        for n in nodes {
            builder = builder.node(n.id, n.labels, n.payload);
        }
        for e in edges {
            let (l, dir, r) = e.ends;
            let (from, to, direction) = match dir.as_str() {
                "->" => (l, r, EdgeDirection::Directed),
                "<-" => (r, l, EdgeDirection::Directed),
                "--" => (l, r, EdgeDirection::Undirected),
                _ => {
                    return Err(D::Error::custom(format!(
                        "edge '{}' has direction '{dir}'; expected '->', '<-' or '--'",
                        e.id
                    )))
                }
            };
            builder = builder.edge(e.id, from, to, e.labels, e.payload, direction);
        }
        builder.build().map(Graph::from).map_err(D::Error::custom)
    }
}
