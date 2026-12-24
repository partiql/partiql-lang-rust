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

use super::{EdgeDirection, GElemRef, Graph, GraphBuilder};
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

impl Serialize for Graph {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let g = match self {
            Graph::Simple(g) => g,
            Graph::Store(_) => return Err(S::Error::custom("a graph store does not serialize")),
        };
        let t = g.topology();
        let id = |e: GElemRef| t.id(e).unwrap_or_default();
        let nodes = t
            .nodes()
            .map(|n| {
                let e = GElemRef::Node(n);
                NodeOut {
                    id: id(e),
                    labels: t.label_names(e).collect(),
                    payload: g.payload_slot(e),
                }
            })
            .collect();
        let edges = t
            .edges()
            .map(|edge| {
                let e = GElemRef::Edge(edge);
                let ends = t
                    .ends(edge)
                    .ok_or_else(|| S::Error::custom(format!("edge '{}' has no ends", id(e))))?;
                let arrow = match ends.direction {
                    EdgeDirection::Directed => "->",
                    EdgeDirection::Undirected => "--",
                };
                Ok(EdgeOut {
                    id: id(e),
                    labels: t.label_names(e).collect(),
                    ends: (
                        id(GElemRef::Node(ends.from)),
                        arrow,
                        id(GElemRef::Node(ends.to)),
                    ),
                    payload: g.payload_slot(e),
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
