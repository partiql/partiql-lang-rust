//! The graph store example of docs/graph-queries.md: it runs, and it keeps the rules of a store.
//! Keep the code between the two lines in sync with the page.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_eval::plan::EvaluationMode;
use partiql_graph_store::testkit::check_store;
use partiql_graph_store::SeedKey;
use partiql_value::{tuple, Bag};

use crate::common::{compile, lower, parse, CountingContext};

mod common;
mod vm_runner;

// ---- docs/graph-queries.md

use partiql_graph_store::Elem::{Edge, Node};
use partiql_graph_store::{
    Adjacent, EdgeDirection, EdgeEnds, ElemKind, GraphStore, GraphStoreHandle, NoNative, PropRead,
    ScalarRef, StoreElem, StoreError,
};
use partiql_value::{Graph, Value};
use std::borrow::Cow;
use std::ops::ControlFlow;

/// People, by position, and who knows whom. An edge's key is its position too.
struct People {
    names: Vec<String>,
    knows: Vec<(u32, u32)>,
}

impl GraphStore for People {
    type Node = u32;
    type Edge = u32;
    type Label = u32;
    type Prop = u32;
    type Native = NoNative;

    fn node_count(&self) -> u64 {
        self.names.len() as u64
    }

    // Every node is a Person and every edge is a Knows, so one key does for both kinds.
    fn label(&self, name: &str, kind: ElemKind) -> Result<Option<u32>, StoreError> {
        let has = match kind {
            ElemKind::Node => name == "Person",
            ElemKind::Edge => name == "Knows",
        };
        Ok(has.then_some(0))
    }

    fn has_label(&self, _: StoreElem<Self>, _: u32) -> Result<bool, StoreError> {
        Ok(true)
    }

    fn has_any_label(&self, _: StoreElem<Self>) -> Result<bool, StoreError> {
        Ok(true)
    }

    fn prop(&self, name: &str) -> Result<Option<u32>, StoreError> {
        Ok((name == "name").then_some(0))
    }

    fn for_each_prop_name<F>(&self, mut f: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, u32) -> ControlFlow<()>,
    {
        let _ = f("name", 0);
        Ok(())
    }

    fn ends(&self, edge: u32) -> Result<EdgeEnds<u32>, StoreError> {
        let (from, to) = *self.knows.get(edge as usize).ok_or(StoreError::Failed)?;
        Ok(EdgeEnds {
            from,
            to,
            direction: EdgeDirection::Directed,
        })
    }

    fn for_each_node<F>(&self, f: F) -> Result<(), StoreError>
    where
        F: FnMut(u32) -> ControlFlow<()>,
    {
        let _ = (0..self.names.len() as u32).try_for_each(f);
        Ok(())
    }

    fn for_each_neighbor<F>(
        &self,
        node: u32,
        dir: Adjacent,
        _: Option<u32>,
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(u32, u32) -> ControlFlow<()>,
    {
        for (edge, (from, to)) in (0..).zip(&self.knows) {
            let other = match dir {
                Adjacent::Out if *from == node => *to,
                Adjacent::In if *to == node => *from,
                _ => continue,
            };
            if f(edge, other).is_break() {
                break;
            }
        }
        Ok(())
    }

    fn read(&self, elem: StoreElem<Self>, _: u32) -> Result<PropRead<'_, NoNative>, StoreError> {
        Ok(match elem {
            Node(n) => PropRead::Scalar(ScalarRef::Str(Cow::Borrowed(&self.names[n as usize]))),
            Edge(_) => PropRead::Missing,
        })
    }

    fn for_each_prop<F>(&self, elem: StoreElem<Self>, mut f: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, PropRead<'_, NoNative>) -> ControlFlow<()>,
    {
        if let Node(_) = elem {
            let _ = f("name", self.read(elem, 0)?);
        }
        Ok(())
    }

    fn element_id(&self, elem: StoreElem<Self>) -> Result<Cow<'_, str>, StoreError> {
        Ok(Cow::Owned(match elem {
            Node(n) => format!("person {n}"),
            Edge(e) => format!("knows {e}"),
        }))
    }
}

fn people_store() -> Value {
    let names = ["Alice", "Bob", "Carol"].map(String::from).to_vec();
    let store = People {
        names,
        knows: vec![(0, 1), (1, 2)],
    };
    Value::from(Graph::Store(GraphStoreHandle::new(store)))
}

// ----

#[test]
fn the_example_store_runs_on_both_engines() {
    let query = "SELECT VALUE r FROM GRAPH_TABLE (g MATCH (a:Person WHERE a.name = 'Alice') -[:Knows]-> (b) COLUMNS (b.name AS n)) AS r";
    let expected = Value::from(Bag::from(vec![Value::from(tuple![("n", "Bob")])]));
    let graph = people_store();
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let lowered = lower(&catalog, &parse(query).expect("parse")).expect("lower");
    let plan = compile(EvaluationMode::Strict, &catalog, lowered).expect("compile");
    let ctx = CountingContext::new(tuple![("g", graph.clone())].into(), usize::MAX);
    assert_eq!(plan.execute(&ctx).expect("rows").result, expected);
    let vm = vm_runner::run_vm(&graph, true, usize::MAX, query);
    assert_eq!(vm.result, Ok(expected));
}

#[test]
fn the_example_store_keeps_the_rules() {
    let Value::Graph(graph) = people_store() else {
        panic!("a graph")
    };
    let Graph::Store(store) = *graph else {
        panic!("a store")
    };
    let labels = ["Person", "Knows"];
    check_store(&store, &labels, &[SeedKey::Str("Bob")]).expect("a store that keeps the rules");
}
