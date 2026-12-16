//! The bindings of one graph match, as the expressions of a pattern's WHERE clauses and of a
//! `GRAPH_TABLE`'s `COLUMNS` see them.

use partiql_value::datum::{RefFieldView, RefTupleView, TupleDatum};
use partiql_value::{
    BindingsName, GEdgeId, GElemBinding, GElemRef, GNodeId, GPathBinding, GraphIndex,
    GraphVarIndex, SimpleGraph, Value,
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
pub(crate) enum VarBinding<'g> {
    /// The variable is declared in the pattern, but not bound where this expression is
    /// evaluated (an element WHERE clause sees only its own element).
    Unbound,
    One(ElementRef),
    /// A variable declared under a quantifier, seen from outside it: the elements it binds,
    /// in path order (SQL/PGQ §4.7.5).
    Group(&'g [ElementRef]),
    /// A path variable: the number of edges of its path pattern's path (SQL/PGQ §10.11).
    Path(usize),
}

/// One match: every variable the pattern declares, then the row of the enclosing query.
///
/// A declared variable never falls through to the enclosing row, so a pattern variable hides
/// an outer name with the same name. Payloads are borrowed from the graph and the outer row is
/// borrowed, so nothing is copied per match.
pub(crate) struct MatchBindings<'g, 'o: 'g> {
    graph: &'g SimpleGraph,
    index: Option<&'g GraphIndex>,
    vars: SmallVec<[(&'g str, VarBinding<'g>); 8]>,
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
            index: None,
            vars: declared
                .iter()
                .map(|name| (name.as_str(), VarBinding::Unbound))
                .collect(),
            outer,
        }
    }

    /// These bindings with the graph's index, which element functions use to find an edge's
    /// ends.
    pub(crate) fn with_index(mut self, index: &'g GraphIndex) -> Self {
        self.index = Some(index);
        self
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

    /// Binds `name` to the list `elements`, for a variable declared under a quantifier.
    pub(crate) fn bind_group(&mut self, name: &'g str, elements: &'g [ElementRef]) {
        match self.vars.iter_mut().find(|(n, _)| *n == name) {
            Some((_, binding)) => *binding = VarBinding::Group(elements),
            None => self.vars.push((name, VarBinding::Group(elements))),
        }
    }

    /// Binds the `var`th declared variable, a path variable, to a path of `edges` edges. An
    /// index past the declared variables binds nothing; planning checks every index.
    pub(crate) fn bind_path(&mut self, var: usize, edges: usize) {
        if let Some((_, binding)) = self.vars.get_mut(var) {
            *binding = VarBinding::Path(edges);
        }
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
    ///
    /// An element WHERE sees only its own element, so in the `(g MATCH ...)` form, which has no
    /// locality check, a reference there to another path pattern's variable is `MISSING`.
    /// SQL/PGQ §10.4 GR 9a would use the joined binding; `GRAPH_TABLE` rejects such a reference
    /// (feature G041), and the graph pattern's WHERE sees every variable in both forms.
    fn get_val(&self, k: &BindingsName<'_>) -> Option<Cow<'x, Value>> {
        let matcher = k.matcher();
        match self.vars.iter().find(|(n, _)| matcher.matches(n)) {
            Some((_, VarBinding::One(element))) => Some(match self.payload(*element) {
                Some(payload) => Cow::Borrowed(payload),
                None => Cow::Owned(Value::Missing),
            }),
            // A path is never a value, and the analysis pass lets no name reach it.
            Some((_, VarBinding::Unbound | VarBinding::Path(_))) => {
                Some(Cow::Owned(Value::Missing))
            }
            // A group variable reads as the list of its payloads, NULL for an element with no
            // payload. In GRAPH_TABLE the analysis pass allows it only inside an aggregate,
            // which reads it through `graph_group` instead.
            Some((_, VarBinding::Group(elements))) => Some(Cow::Owned(Value::from(
                elements
                    .iter()
                    .map(|e| match self.payload(*e) {
                        Some(Value::Missing) | None => Value::Null,
                        Some(payload) => payload.clone(),
                    })
                    .collect::<partiql_value::List>(),
            ))),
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
            // An element function takes a single element; the analysis pass rejects a group
            // and a path.
            VarBinding::Group(_) | VarBinding::Path(_) => return None,
        };
        Some(match self.index {
            Some(index) => GElemBinding::with_index(self.graph, index, elem),
            None => GElemBinding::new(self.graph, elem),
        })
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
                    VarBinding::Unbound | VarBinding::Group(_) | VarBinding::Path(_) => None,
                }),
        )
    }

    /// The elements the `var`th declared variable binds as a group, in path order.
    fn graph_group(&self, var: GraphVarIndex) -> Option<Vec<GElemBinding<'x>>> {
        let (_, VarBinding::Group(elements)) = self.vars.get(var.0)? else {
            return None;
        };
        Some(
            elements
                .iter()
                .map(|e| match self.index {
                    Some(index) => GElemBinding::with_index(self.graph, index, Some((*e).into())),
                    None => GElemBinding::new(self.graph, Some((*e).into())),
                })
                .collect(),
        )
    }

    /// The path the `var`th declared variable binds, when it is a path variable.
    fn graph_path(&self, var: GraphVarIndex) -> Option<GPathBinding<'x>> {
        match self.vars.get(var.0)? {
            (_, VarBinding::Path(edges)) => Some(GPathBinding::new(self.graph, *edges)),
            _ => None,
        }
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

    /// A path variable is never a value: it reads as MISSING, is no element and no field, and
    /// gives its edge count only through `graph_path`.
    #[test]
    fn a_path_binding_is_reached_only_through_graph_path() {
        let g = graph();
        let declared = vec!["x".to_string(), "p".to_string()];
        let outer_tuple = tuple![("p", 1)];
        let outer = DatumTupleRef::Tuple(&outer_tuple);
        let mut mb = MatchBindings::new(&g, &declared, &outer);
        mb.bind("x", ElementRef::Node(GNodeId(0)));
        mb.bind_path(1, 3);
        assert_eq!(
            mb.get_val(&name("p")).expect("declared").into_owned(),
            Value::Missing
        );
        assert!(mb.graph_element(GraphVarIndex(1)).is_none());
        assert_eq!(
            mb.graph_path(GraphVarIndex(1)).map(|p| p.edge_count()),
            Some(3)
        );
        assert!(mb.graph_path(GraphVarIndex(0)).is_none());
        assert!(mb.graph_path(GraphVarIndex(2)).is_none());
        let fields: Vec<_> = mb.tuple_fields_iter().filter_map(|f| f.name).collect();
        assert_eq!(fields, vec!["x"]);
        assert_eq!(mb.len(), 1);
    }

    /// A group variable reads as the list of its payloads, NULL for an element with none or
    /// with a stored MISSING payload; `graph_group` gives its elements in order.
    #[test]
    fn a_group_reads_as_a_list_of_payloads() {
        let g = graph();
        let declared = vec!["x".to_string()];
        let outer_tuple = tuple![];
        let outer = DatumTupleRef::Tuple(&outer_tuple);
        let elements = [
            ElementRef::Node(GNodeId(0)),
            ElementRef::Node(GNodeId(1)),
            ElementRef::Node(GNodeId(2)),
            ElementRef::Node(GNodeId(3)),
        ];
        let mut mb = MatchBindings::new(&g, &declared, &outer);
        mb.bind_group("x", &elements);
        let list = mb.get_val(&name("x")).expect("bound").into_owned();
        let expected: partiql_value::List = [
            Value::from(tuple![("p", 1)]),
            Value::Null,
            Value::Null,
            Value::Integer(4),
        ]
        .into_iter()
        .collect();
        assert_eq!(list, Value::from(expected));
        let group = mb.graph_group(GraphVarIndex(0)).expect("a group");
        assert_eq!(group.len(), 4);
        assert_eq!(group[2].id(), Some("n3"));
        assert!(mb.graph_element(GraphVarIndex(0)).is_none());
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
    fn the_first_binding_of_a_name_wins() {
        let g = graph();
        let declared = vec!["x".to_string()];
        let outer = DatumTupleRef::Empty;
        let mut mb = MatchBindings::new(&g, &declared, &outer);
        mb.bind("x", ElementRef::Node(GNodeId(0)));
        mb.bind("x", ElementRef::Node(GNodeId(1)));
        let x = RefTupleView::graph_element(&mb, GraphVarIndex(0)).expect("x");
        assert_eq!(x.elem(), Some(GElemRef::Node(GNodeId(0))));
        assert_eq!(x.id(), Some("n1"));
    }
}
