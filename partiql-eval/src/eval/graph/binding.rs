//! The bindings of one graph match, as the expressions of a pattern's WHERE clauses and of a
//! `GRAPH_TABLE`'s `COLUMNS` see them.

use crate::eval::EvalContext;
use partiql_graph::store_read::StoreReader;
use partiql_graph_store::Elem;
use partiql_value::datum::{RefFieldView, RefTupleView, TupleDatum};
use partiql_value::{
    BindingsName, ElemKey, GElemBinding, GPathBinding, GraphVarIndex, List, MatchedGraph,
    SimpleGraph, Value,
};
use smallvec::SmallVec;
use std::borrow::Cow;
use std::cell::Cell;
use std::fmt::{Debug, Formatter};

/// A store for the time of one match. An expression cannot fail, so a store that fails to read
/// an element's properties is noted here, and stops the match and the query.
#[derive(Debug)]
pub(crate) struct StoreMatch<'c> {
    pub(crate) reader: StoreReader,
    ctx: &'c dyn EvalContext,
    failed: Cell<bool>,
}

impl<'c> StoreMatch<'c> {
    pub(crate) fn new(reader: StoreReader, ctx: &'c dyn EvalContext) -> Self {
        StoreMatch {
            reader,
            ctx,
            failed: Cell::new(false),
        }
    }

    /// Whether a read has failed.
    pub(crate) fn failed(&self) -> bool {
        self.failed.get()
    }

    /// The payload `var` reads at `elem`, and none once a read has failed. The failure is
    /// recorded here, so that it comes before the errors of an expression that finds nothing.
    fn payload(&self, var: &str, elem: ElemKey) -> Option<Value> {
        if self.failed() {
            return None;
        }
        self.reader.payload(var, elem).unwrap_or_else(|e| {
            self.failed.set(true);
            self.ctx.add_error(e.into());
            None
        })
    }
}

/// The graph of a match, as its expressions read it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum MatchGraph<'g> {
    Value(&'g SimpleGraph),
    Store(&'g StoreMatch<'g>),
}

impl<'g> MatchGraph<'g> {
    /// The payload the variable `var` reads at `elem`.
    #[inline]
    pub(crate) fn payload(self, var: &str, elem: ElemKey) -> Option<Cow<'g, Value>> {
        match self {
            MatchGraph::Value(graph) => graph.payload(Elem::from_key(elem)?).map(Cow::Borrowed),
            MatchGraph::Store(store) => store.payload(var, elem).map(Cow::Owned),
        }
    }

    /// `elem` as the variable `var` binds it.
    fn binding(self, var: &str, elem: Option<ElemKey>) -> GElemBinding<'g> {
        let graph = match self {
            MatchGraph::Value(graph) => MatchedGraph::Topology(graph.topology()),
            MatchGraph::Store(store) => MatchedGraph::Store(store.reader.store()),
        };
        GElemBinding::new(graph, elem, elem.and_then(|e| self.payload(var, e)))
    }
}

/// What a declared variable binds to where an expression is evaluated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) enum VarBinding<'g> {
    /// The variable is declared in the pattern, but not bound where this expression is
    /// evaluated.
    Unbound,
    One(ElemKey),
    /// A variable declared under a quantifier, seen from outside it: the elements it binds,
    /// in path order (SQL/PGQ §4.7.5).
    Group(&'g [ElemKey]),
    /// A path variable: the number of edges of its path pattern's path (SQL/PGQ §10.11).
    Path(usize),
}

/// One match: every variable the pattern declares, then the row of the enclosing query.
///
/// A declared variable never falls through to the enclosing row, so a pattern variable hides
/// an outer name with the same name. Payloads are borrowed from the graph and the outer row is
/// borrowed, so nothing is copied per match.
pub(crate) struct MatchBindings<'g, 'o: 'g> {
    graph: MatchGraph<'g>,
    vars: SmallVec<[(&'g str, VarBinding<'g>); 8]>,
    outer: &'o dyn RefTupleView<'o, Value>,
}

impl<'g, 'o: 'g> MatchBindings<'g, 'o> {
    /// Bindings where each of `declared` is unbound until [`Self::bind`] binds it.
    pub(crate) fn new(
        graph: MatchGraph<'g>,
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
    pub(crate) fn bind(&mut self, name: &'g str, element: ElemKey) {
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
    pub(crate) fn bind_group(&mut self, name: &'g str, elements: &'g [ElemKey]) {
        match self.vars.iter_mut().find(|(n, _)| *n == name) {
            Some((_, binding)) => *binding = VarBinding::Group(elements),
            None => self.vars.push((name, VarBinding::Group(elements))),
        }
    }

    /// The value that `name`, which has this binding, reads as.
    fn value(&self, name: &str, binding: &VarBinding<'g>) -> Cow<'g, Value> {
        let payload = |element: &ElemKey| self.graph.payload(name, *element);
        match binding {
            VarBinding::One(element) => payload(element).unwrap_or(Cow::Owned(Value::Missing)),
            // A path is never a value, and the analysis pass lets no name reach it.
            VarBinding::Unbound | VarBinding::Path(_) => Cow::Owned(Value::Missing),
            // A group variable reads as the list of its payloads, MISSING for an element with
            // no payload, as a singleton variable reads. In GRAPH_TABLE the analysis pass allows
            // it only inside an aggregate, which reads it through `graph_group` instead.
            VarBinding::Group(elements) => Cow::Owned(Value::from(
                (elements.iter())
                    .map(|e| payload(e).map_or(Value::Missing, Cow::into_owned))
                    .collect::<List>(),
            )),
        }
    }

    /// Binds the `var`th declared variable, a path variable, to a path of `edges` edges. An
    /// index past the declared variables binds nothing; planning checks every index.
    pub(crate) fn bind_path(&mut self, var: usize, edges: usize) {
        if let Some((_, binding)) = self.vars.get_mut(var) {
            *binding = VarBinding::Path(edges);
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
        self.vars.len()
    }
}

impl<'x, 'g: 'x, 'o: 'g> RefTupleView<'x, Value> for MatchBindings<'g, 'o> {
    /// A declared variable gives its element's payload, or `MISSING` when the element has none
    /// or the variable is not bound here. Any other name is looked up in the enclosing row.
    ///
    /// A property reference `x.name` is a path step on this payload, so a property the payload
    /// does not have, or a payload that is not a struct, gives `MISSING`, and in STRICT mode an
    /// error, as path access does everywhere else in PartiQL. SQL/PGQ §6.5 GR 2)b)i) gives the
    /// null value there; `MISSING` is a deliberate deviation.
    fn get_val(&self, k: &BindingsName<'_>) -> Option<Cow<'x, Value>> {
        let matcher = k.matcher();
        match self.vars.iter().find(|(n, _)| matcher.matches(n)) {
            Some((name, binding)) => Some(self.value(name, binding)),
            None => self.outer.get_val(k),
        }
    }

    /// The element that the `var`th declared variable binds to, or an unbound binding when it
    /// is declared but not bound here. Variables are indexed in the order they are declared.
    fn graph_element(&self, var: GraphVarIndex) -> Option<GElemBinding<'x>> {
        let (name, binding) = self.vars.get(var.0)?;
        let elem = match binding {
            VarBinding::One(element) => Some(*element),
            VarBinding::Unbound => None,
            // An element function takes a single element; the analysis pass rejects a group
            // and a path.
            VarBinding::Group(_) | VarBinding::Path(_) => return None,
        };
        Some(self.graph.binding(name, elem))
    }

    /// Every variable and its value. One with no value is MISSING, so it still hides an outer name. The
    /// enclosing row's fields are not listed: an expression reaches them only by name, through
    /// [`Self::get_val`].
    ///
    /// Only a subquery reads this list, to bind the names it may use, so no query returns the list
    /// itself. It takes [`Self::tuple_fields_named`], which makes no value that it does not name.
    fn tuple_fields_iter(&'x self) -> Box<dyn Iterator<Item = RefFieldView<'x, Value>> + 'x> {
        Box::new(self.vars.iter().map(|(name, binding)| RefFieldView {
            name: Some(*name),
            value: self.value(name, binding),
        }))
    }

    fn tuple_fields_named(&'x self, names: &[BindingsName<'_>]) -> Vec<RefFieldView<'x, Value>> {
        let is_named = |var: &str| names.iter().any(|n| n.matcher().matches(var));
        self.vars
            .iter()
            .filter(|(name, _)| is_named(name))
            .map(|(name, binding)| RefFieldView {
                name: Some(*name),
                value: self.value(name, binding),
            })
            .collect()
    }

    /// The elements the `var`th declared variable binds as a group, in path order.
    fn graph_group(&self, var: GraphVarIndex) -> Option<Vec<GElemBinding<'x>>> {
        let (name, VarBinding::Group(elements)) = self.vars.get(var.0)? else {
            return None;
        };
        Some(
            elements
                .iter()
                .map(|e| self.graph.binding(name, Some(*e)))
                .collect(),
        )
    }

    /// The path the `var`th declared variable binds, when it is a path variable.
    fn graph_path(&self, var: GraphVarIndex) -> Option<GPathBinding> {
        match self.vars.get(var.0)? {
            (_, VarBinding::Path(edges)) => Some(GPathBinding::new(*edges)),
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

    /// A path variable is never a value: it reads as MISSING, is no element, and
    /// gives its edge count only through `graph_path`.
    #[test]
    fn a_path_binding_is_reached_only_through_graph_path() {
        let g = graph();
        let declared = vec!["x".to_string(), "p".to_string()];
        let outer_tuple = tuple![("p", 1)];
        let outer = DatumTupleRef::Tuple(&outer_tuple);
        let mut mb = MatchBindings::new(MatchGraph::Value(&g), &declared, &outer);
        mb.bind("x", ElemKey::Node(0));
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
        // A subquery reads it as MISSING too, not an outer variable with its name.
        let field = mb.tuple_fields_iter().find(|f| f.name == Some("p"));
        assert_eq!(field.expect("p").value.into_owned(), Value::Missing);
        // It takes only the names that it reads.
        let named = |names: &[BindingsName<'_>]| {
            let fields = mb.tuple_fields_named(names);
            fields.iter().filter_map(|f| f.name).collect::<Vec<_>>()
        };
        assert_eq!(named(&[name("P"), name("q")]), ["p"]);
        assert_eq!(named(&[name("p"), name("x")]), ["x", "p"]);
        assert!(named(&[]).is_empty());
    }

    /// A group variable reads as the list of its payloads, MISSING for an element with none or
    /// with a stored MISSING payload; `graph_group` gives its elements in order.
    #[test]
    fn a_group_reads_as_a_list_of_payloads() {
        let g = graph();
        let declared = vec!["x".to_string()];
        let outer_tuple = tuple![];
        let outer = DatumTupleRef::Tuple(&outer_tuple);
        let elements = [
            ElemKey::Node(0),
            ElemKey::Node(1),
            ElemKey::Node(2),
            ElemKey::Node(3),
        ];
        let mut mb = MatchBindings::new(MatchGraph::Value(&g), &declared, &outer);
        mb.bind_group("x", &elements);
        let list = mb.get_val(&name("x")).expect("bound").into_owned();
        let expected: partiql_value::List = [
            Value::from(tuple![("p", 1)]),
            Value::Missing,
            Value::Missing,
            Value::Integer(4),
        ]
        .into_iter()
        .collect();
        assert_eq!(list, Value::from(expected));
        let group = mb.graph_group(GraphVarIndex(0)).expect("a group");
        assert_eq!(group.len(), 4);
        assert_eq!(group[2].elem(), Some(ElemKey::Node(2)));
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
        let mut mb = MatchBindings::new(MatchGraph::Value(&g), &declared, &outer);
        mb.bind("a", ElemKey::Node(0));
        mb.bind("b", ElemKey::Node(1));
        mb.bind("c", ElemKey::Node(2));
        mb.bind("d", ElemKey::Node(3));
        mb.bind("e", ElemKey::Edge(0));
        mb.bind("t", ElemKey::Node(1));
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
        let mut mb = MatchBindings::new(MatchGraph::Value(&g), &declared, &outer);
        mb.bind("x", ElemKey::Node(0));
        mb.bind("e", ElemKey::Edge(0));
        let at = |i: usize| RefTupleView::graph_element(&mb, GraphVarIndex(i));

        let x = at(0).expect("x");
        assert_eq!(x.elem(), Some(ElemKey::Node(0)));
        assert_eq!(
            x.payload().map(Cow::as_ref),
            Some(&Value::from(tuple![("p", 1)]))
        );
        // Declared but unbound here.
        let y = at(1).expect("y");
        assert_eq!(y.elem(), None);
        let e = at(2).expect("e");
        assert_eq!(e.elem(), Some(ElemKey::Edge(0)));
        assert_eq!(at(3).map(|b| b.elem()), None);

        // A dynamic tuple view forwards the call; other views have no elements.
        let dynamic = DatumTupleRef::Dynamic(&mb);
        assert_eq!(
            RefTupleView::graph_element(&dynamic, GraphVarIndex(0)).and_then(|b| b.elem()),
            Some(ElemKey::Node(0))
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
        let mut mb = MatchBindings::new(MatchGraph::Value(&g), &declared, &outer);
        mb.bind("x", ElemKey::Node(0));
        mb.bind("x", ElemKey::Node(1));
        let x = RefTupleView::graph_element(&mb, GraphVarIndex(0)).expect("x");
        assert_eq!(x.elem(), Some(ElemKey::Node(0)));
    }
}
