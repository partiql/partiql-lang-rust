//! The bindings of one graph match, as the expressions of a pattern's WHERE clauses and of a
//! `GRAPH_TABLE`'s `COLUMNS` see them.

use partiql_value::datum::{RefFieldView, RefTupleView, TupleDatum};
use partiql_value::{
    BindingsName, GEdgeId, GElemBinding, GElemRef, GNodeId, GraphVarIndex, SimpleGraph, Value,
};
use smallvec::SmallVec;
use std::borrow::Cow;
use std::fmt::{Debug, Formatter};

/// The element a variable binds to in one match. It is never a [`Value`]: expressions see an
/// element only through its payload, or through functions that take the variable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ElementRef {
    Node(GNodeId),
    Edge(GEdgeId),
}

impl From<ElementRef> for GElemRef {
    fn from(element: ElementRef) -> Self {
        match element {
            ElementRef::Node(id) => GElemRef::Node(id),
            ElementRef::Edge(id) => GElemRef::Edge(id),
        }
    }
}

/// What a declared variable binds to where an expression is evaluated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum VarBinding {
    /// The variable is declared in the pattern, but not bound where this expression is
    /// evaluated (an element WHERE clause sees only its own element).
    Unbound,
    One(ElementRef),
}

/// One match: every variable the pattern declares, then the row of the enclosing query.
///
/// A declared variable never falls through to the enclosing row, so a pattern variable hides
/// an outer name with the same name. Payloads are borrowed from the graph and the outer row is
/// borrowed, so nothing is copied per match.
pub(crate) struct MatchBindings<'g, 'o: 'g> {
    graph: &'g SimpleGraph,
    vars: SmallVec<[(&'g str, VarBinding); 8]>,
    outer: &'o dyn RefTupleView<'o, Value>,
}

impl<'g, 'o: 'g> MatchBindings<'g, 'o> {
    /// Bindings where each of `declared` is unbound until [`Self::bind`] binds it.
    pub(crate) fn new(
        graph: &'g SimpleGraph,
        declared: &'g [String],
        outer: &'o dyn RefTupleView<'o, Value>,
    ) -> Self {
        MatchBindings {
            graph,
            vars: declared
                .iter()
                .map(|name| (name.as_str(), VarBinding::Unbound))
                .collect(),
            outer,
        }
    }

    /// Binds `name` to `element`. A name the pattern did not declare (an anonymous element)
    /// is added, so that each element of a match can be bound the same way.
    pub(crate) fn bind(&mut self, name: &'g str, element: ElementRef) {
        match self.vars.iter_mut().find(|(n, _)| *n == name) {
            Some((_, binding)) => {
                if *binding == VarBinding::Unbound {
                    *binding = VarBinding::One(element);
                }
            }
            None => self.vars.push((name, VarBinding::One(element))),
        }
    }

    /// The element `name` binds to, if it is a declared variable bound here. This is how
    /// functions of elements (identity, id, labels) will reach the element behind a variable.
    // Only tests call this until those functions are added.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn element(&self, name: &BindingsName<'_>) -> Option<ElementRef> {
        let matcher = name.matcher();
        self.vars
            .iter()
            .find(|(n, _)| matcher.matches(n))
            .and_then(|(_, binding)| match binding {
                VarBinding::One(element) => Some(*element),
                VarBinding::Unbound => None,
            })
    }

    fn payload(&self, element: ElementRef) -> Option<&'g Value> {
        let graph = self.graph;
        match element {
            ElementRef::Node(id) => graph.nodes.get(id.0).and_then(|n| n.value.as_ref()),
            ElementRef::Edge(id) => graph.edges.get(id.0).and_then(|e| e.value.as_ref()),
        }
    }
}

impl Debug for MatchBindings<'_, '_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MatchBindings")
            .field("vars", &self.vars)
            .field("outer", &self.outer)
            .finish()
    }
}

impl TupleDatum for MatchBindings<'_, '_> {
    fn len(&self) -> usize {
        self.vars
            .iter()
            .filter(|(_, binding)| matches!(binding, VarBinding::One(element) if self.payload(*element).is_some()))
            .count()
    }
}

impl<'x, 'g: 'x, 'o: 'g> RefTupleView<'x, Value> for MatchBindings<'g, 'o> {
    /// A declared variable gives its element's payload, or `MISSING` when the element has none
    /// or the variable is not bound here. Any other name is looked up in the enclosing row.
    ///
    /// A property reference `x.name` is a path step on this payload, so a property the payload
    /// does not have, or a payload that is not a struct, gives `MISSING`. SQL/PGQ §6.5
    /// GR 2)b)i) gives the null value there; `MISSING` is a deliberate deviation that matches
    /// path access everywhere else in PartiQL.
    fn get_val(&self, k: &BindingsName<'_>) -> Option<Cow<'x, Value>> {
        let matcher = k.matcher();
        match self.vars.iter().find(|(n, _)| matcher.matches(n)) {
            Some((_, VarBinding::One(element))) => Some(match self.payload(*element) {
                Some(payload) => Cow::Borrowed(payload),
                None => Cow::Owned(Value::Missing),
            }),
            Some((_, VarBinding::Unbound)) => Some(Cow::Owned(Value::Missing)),
            None => self.outer.get_val(k),
        }
    }

    /// The element that the `var`th declared variable binds to, or an unbound binding when it
    /// is declared but not bound here. Variables are indexed in the order they are declared.
    fn graph_element(&self, var: GraphVarIndex) -> Option<GElemBinding<'x>> {
        let (_, binding) = self.vars.get(var.0)?;
        let elem = match binding {
            VarBinding::One(element) => Some((*element).into()),
            VarBinding::Unbound => None,
        };
        Some(GElemBinding::new(self.graph, elem))
    }

    /// The bound variables and their payloads. The enclosing row's fields are not listed: an
    /// expression reaches them only by name, through [`Self::get_val`].
    fn tuple_fields_iter(&'x self) -> Box<dyn Iterator<Item = RefFieldView<'x, Value>> + 'x> {
        Box::new(
            self.vars
                .iter()
                .filter_map(|(name, binding)| match binding {
                    VarBinding::One(element) => {
                        self.payload(*element).map(|payload| RefFieldView {
                            name: Some(*name),
                            value: Cow::Borrowed(payload),
                        })
                    }
                    VarBinding::Unbound => None,
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_value::datum::DatumTupleRef;
    use partiql_value::{tuple, EdgeDirection, GraphBuilder};

    fn graph() -> SimpleGraph {
        GraphBuilder::default()
            .node(
                "n1",
                vec!["A".to_string()],
                Some(Value::from(tuple![("p", 1)])),
            )
            .node("n2", Vec::<String>::new(), None)
            .node("n3", Vec::<String>::new(), Some(Value::Missing))
            .node("n4", Vec::<String>::new(), Some(Value::Integer(4)))
            .edge(
                "e1",
                "n1",
                "n2",
                Vec::<String>::new(),
                Some(Value::from(tuple![("w", 2)])),
                EdgeDirection::Directed,
            )
            .build()
            .expect("graph")
    }

    fn name(n: &str) -> BindingsName<'static> {
        BindingsName::CaseInsensitive(Cow::Owned(n.to_string()))
    }

    #[test]
    fn variables_read_payloads_and_names_fall_through() {
        let g = graph();
        let declared: Vec<String> = ["a", "b", "c", "d", "e", "u", "t"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let outer_tuple = tuple![("t", "shadowed"), ("o", "outer")];
        let outer = DatumTupleRef::Tuple(&outer_tuple);
        let mut mb = MatchBindings::new(&g, &declared, &outer);
        mb.bind("a", ElementRef::Node(GNodeId(0)));
        mb.bind("b", ElementRef::Node(GNodeId(1)));
        mb.bind("c", ElementRef::Node(GNodeId(2)));
        mb.bind("d", ElementRef::Node(GNodeId(3)));
        mb.bind("e", ElementRef::Edge(GEdgeId(0)));
        mb.bind("t", ElementRef::Node(GNodeId(1)));
        let get = |n: &str| RefTupleView::get_val(&mb, &name(n)).map(Cow::into_owned);

        assert_eq!(get("a"), Some(Value::from(tuple![("p", 1)])));
        assert_eq!(get("A"), Some(Value::from(tuple![("p", 1)])));
        assert_eq!(get("b"), Some(Value::Missing));
        assert_eq!(get("c"), Some(Value::Missing));
        assert_eq!(get("d"), Some(Value::Integer(4)));
        assert_eq!(get("e"), Some(Value::from(tuple![("w", 2)])));
        // Declared but unbound here: MISSING, never the outer row.
        assert_eq!(get("u"), Some(Value::Missing));
        // A declared variable hides an outer name.
        assert_eq!(get("t"), Some(Value::Missing));
        assert_eq!(get("o"), Some(Value::from("outer")));
        assert_eq!(get("nope"), None);
    }

    #[test]
    fn graph_element_gives_the_binding_by_index() {
        let g = graph();
        let declared = vec!["x".to_string(), "y".to_string(), "e".to_string()];
        let outer = DatumTupleRef::Empty;
        let mut mb = MatchBindings::new(&g, &declared, &outer);
        mb.bind("x", ElementRef::Node(GNodeId(0)));
        mb.bind("e", ElementRef::Edge(GEdgeId(0)));
        let at = |i: usize| RefTupleView::graph_element(&mb, GraphVarIndex(i));

        let x = at(0).expect("x");
        assert_eq!(x.elem(), Some(GElemRef::Node(GNodeId(0))));
        assert_eq!(x.id(), Some("n1"));
        assert!(x.has_label("A"));
        assert!(!x.has_label("a"));
        assert!(x.has_any_label());
        assert_eq!(x.labels().collect::<Vec<_>>(), vec!["A"]);
        assert_eq!(x.payload(), Some(&Value::from(tuple![("p", 1)])));
        // Declared but unbound here.
        let y = at(1).expect("y");
        assert_eq!(y.elem(), None);
        assert_eq!(y.id(), None);
        assert!(!y.has_any_label());
        let e = at(2).expect("e");
        assert_eq!(e.id(), Some("e1"));
        assert!(!e.has_any_label());
        assert_eq!(at(3).map(|b| b.elem()), None);

        // A dynamic tuple view forwards the call; other views have no elements.
        let dynamic = DatumTupleRef::Dynamic(&mb);
        assert_eq!(
            RefTupleView::graph_element(&dynamic, GraphVarIndex(0)).and_then(|b| b.id()),
            Some("n1")
        );
        let tuple = tuple![("x", 1)];
        assert!(
            RefTupleView::graph_element(&DatumTupleRef::Tuple(&tuple), GraphVarIndex(0)).is_none()
        );
    }

    #[test]
    fn element_gives_the_bound_element() {
        let g = graph();
        let declared = vec!["x".to_string(), "y".to_string(), "e".to_string()];
        let outer = DatumTupleRef::Empty;
        let mut mb = MatchBindings::new(&g, &declared, &outer);
        mb.bind("x", ElementRef::Node(GNodeId(0)));
        mb.bind("e", ElementRef::Edge(GEdgeId(0)));
        // The first binding of a name wins.
        mb.bind("x", ElementRef::Node(GNodeId(1)));

        assert_eq!(mb.element(&name("x")), Some(ElementRef::Node(GNodeId(0))));
        assert_eq!(mb.element(&name("E")), Some(ElementRef::Edge(GEdgeId(0))));
        assert_eq!(mb.element(&name("y")), None);
        assert_eq!(mb.element(&name("z")), None);
        let ElementRef::Node(id) = mb.element(&name("x")).expect("x") else {
            panic!("x is a node")
        };
        assert_eq!(g.nodes[id.0].id, "n1");
    }
}
