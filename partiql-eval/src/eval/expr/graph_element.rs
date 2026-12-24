//! The graph element functions and predicates: `ELEMENT_ID` (SQL/PGQ §6.6), `IS DIRECTED`
//! (§8.2), `IS LABELED` (§8.3), `IS SOURCE OF` and `IS DESTINATION OF` (§8.4),
//! `ALL_DIFFERENT` (§8.5), `SAME` (§8.6) and `PROPERTY_EXISTS` (§8.8).

use crate::error::EvaluationError;
use crate::eval::expr::EvalExpr;
use crate::eval::EvalContext;
use partiql_graph::element::{self, ElementError, ElementFn, ElementValue};
use partiql_graph::GraphError;
use partiql_value::datum::RefTupleView;
use partiql_value::{
    BindingsName, ElemKey, GElemBinding, GraphPayload, GraphVarIndex, MatchedGraph, Value,
};
use smallvec::SmallVec;
use std::borrow::Cow;

/// An element function or predicate applied to element variables of the current match. The
/// function itself is `partiql-graph`'s, which the VM computes too.
#[derive(Debug)]
pub(crate) struct EvalGraphElementCall {
    func: ElementFn,
    /// The property `PROPERTY_EXISTS` names.
    property: Option<BindingsName<'static>>,
    /// Each argument's name, for errors, and its index among the pattern's variables.
    args: Vec<(String, GraphVarIndex)>,
}

impl EvalGraphElementCall {
    /// `func` of the elements `args`; `property` is the property `PROPERTY_EXISTS` names.
    pub(crate) fn new(
        func: ElementFn,
        property: Option<BindingsName<'static>>,
        args: Vec<(String, GraphVarIndex)>,
    ) -> Self {
        EvalGraphElementCall {
            func,
            property,
            args,
        }
    }
}

/// An error that only a bug in the graph analysis pass can cause.
fn no_binding<'o>(ctx: &dyn EvalContext, name: &str) -> Cow<'o, Value> {
    ctx.add_error(EvaluationError::IllegalState(format!(
        "element variable `{name}` has no element binding"
    )));
    Cow::Owned(Value::Missing)
}

/// The number of arguments kept inline, without allocating.
const INLINE_ARGS: usize = 8;

impl EvalExpr for EvalGraphElementCall {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        let mut found: SmallVec<[GElemBinding<'a>; INLINE_ARGS]> = SmallVec::new();
        for (name, var) in &self.args {
            match bindings.graph_element(*var) {
                Some(binding) => found.push(binding),
                None => return no_binding(ctx, name),
            }
        }
        let Some(first) = found.first() else {
            return no_binding(ctx, "argument 1");
        };
        let elems: SmallVec<[Option<ElemKey>; INLINE_ARGS]> =
            found.iter().map(GElemBinding::elem).collect();
        // The element has the property, whatever its value (§8.8 GR 2)b)): an attribute whose
        // value is MISSING is present. A payload built by PartiQL never holds one, as tuple
        // construction drops it; one built by a caller may.
        // `PROPERTY_EXISTS` reads its one argument, `first`
        let has_property = |_elem| match &self.property {
            Some(name) => first.payload().is_some_and(|p| p.has_field(name)),
            None => false,
        };
        let result = match first.graph() {
            MatchedGraph::Topology(graph) => element::call(&self.func, graph, &elems, has_property),
            MatchedGraph::Store(store) => element::call(&self.func, store, &elems, has_property),
            _ => Err(ElementError::Unbound(0)),
        };
        match result {
            Ok(ElementValue::Null) => Cow::Owned(Value::Null),
            Ok(ElementValue::Bool(b)) => Cow::Owned(Value::Boolean(b)),
            Ok(ElementValue::Id(id)) => Cow::Owned(Value::from(id.into_owned())),
            Ok(other) => {
                ctx.add_error(EvaluationError::IllegalState(format!(
                    "a graph element function gave {other:?}, which this engine does not read"
                )));
                Cow::Owned(Value::Missing)
            }
            Err(ElementError::NoArgument(i)) => no_binding(ctx, &format!("argument {}", i + 1)),
            Err(ElementError::Unbound(i)) => {
                no_binding(ctx, self.args.get(i).map_or("argument", |(n, _)| n))
            }
            Err(ElementError::Store(error)) => {
                ctx.add_error(GraphError::StoreReadFailed(error).into());
                Cow::Owned(Value::Missing)
            }
            Err(other) => {
                ctx.add_error(EvaluationError::IllegalState(format!(
                    "a graph element function failed with {other:?}, which this engine does not read"
                )));
                Cow::Owned(Value::Missing)
            }
        }
    }
}

/// `PATH_LENGTH(p)` (§6.10): the number of edges of the path that the path variable `p` of the
/// current match binds.
///
/// SQL/PGQ leaves its type to the implementation (IV123), as an exact numeric with scale 0
/// (§6.10 SR 2). PartiQL uses INT8, as `COUNT` does. A path pattern always matches a vertex
/// (§10.6 SR 15), so the null value of §6.10 GR 2)b) never arises.
#[derive(Debug)]
pub(crate) struct EvalPathLength {
    /// The path variable's name, for errors, and its index among the match's variables.
    name: String,
    var: GraphVarIndex,
}

impl EvalPathLength {
    pub(crate) fn new(name: String, var: GraphVarIndex) -> Self {
        EvalPathLength { name, var }
    }
}

impl EvalExpr for EvalPathLength {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        let name = &self.name;
        let Some(path) = bindings.graph_path(self.var) else {
            ctx.add_error(EvaluationError::IllegalState(format!(
                "path variable `{name}` has no path binding"
            )));
            return Cow::Owned(Value::Missing);
        };
        match i64::try_from(path.edge_count()) {
            Ok(edges) => Cow::Owned(Value::Integer(edges)),
            Err(_) => {
                ctx.add_error(EvaluationError::IllegalState(format!(
                    "path variable `{name}` has more edges than PATH_LENGTH can count"
                )));
                Cow::Owned(Value::Missing)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::graph::binding::{MatchBindings, MatchGraph};
    use crate::eval::graph::plan::LabelFilter;
    use crate::eval::{BasicContext, MapBindings};
    use partiql_catalog::context::SystemContext;
    use partiql_value::datum::DatumTupleRef;
    use partiql_value::{tuple, DateTime, EdgeDirection, GraphBuilder, Tuple};

    fn context() -> BasicContext<'static> {
        let sys = SystemContext {
            now: DateTime::from_system_now_utc(),
        };
        BasicContext::new(MapBindings::default(), sys)
    }

    /// `func` on each variable of a graph whose nodes have a struct payload with `p`, no
    /// payload, an integer payload, and a struct whose `p` is MISSING. Its edges are `e`,
    /// `n1 -> n2`; `f`, `n2 - n3`, undirected; and `g`, `n3 -> n3`, a self-loop. `u` is unbound.
    fn run(func: fn() -> ElementFn, vars: &[usize]) -> (Value, usize) {
        let mut missing = Tuple::new();
        missing.insert("p", Value::Missing);
        let g = GraphBuilder::default()
            .node(
                "n1",
                vec!["A".to_string()],
                Some(Value::from(tuple![("p", Value::Null)])),
            )
            .node("n2", Vec::<String>::new(), None)
            .node("n3", Vec::<String>::new(), Some(Value::Integer(3)))
            .node("n4", Vec::<String>::new(), Some(Value::from(missing)))
            .edge(
                "e1",
                "n1",
                "n2",
                vec!["T".to_string()],
                None,
                EdgeDirection::Directed,
            )
            .edge(
                "e2",
                "n2",
                "n3",
                Vec::<String>::new(),
                None,
                EdgeDirection::Undirected,
            )
            .edge(
                "e3",
                "n3",
                "n3",
                Vec::<String>::new(),
                None,
                EdgeDirection::Directed,
            )
            .build()
            .expect("graph");
        let declared: Vec<String> = ["a", "b", "c", "d", "e", "u", "f", "g"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let outer = DatumTupleRef::Empty;
        let mut mb = MatchBindings::new(MatchGraph::Value(&g), &declared, &outer);
        mb.bind("a", ElemKey::Node(0));
        mb.bind("b", ElemKey::Node(1));
        mb.bind("c", ElemKey::Node(2));
        mb.bind("d", ElemKey::Node(3));
        mb.bind("e", ElemKey::Edge(0));
        mb.bind("f", ElemKey::Edge(1));
        mb.bind("g", ElemKey::Edge(2));
        let args = vars
            .iter()
            .map(|i| {
                let name = declared.get(*i).cloned().unwrap_or_else(|| "z".into());
                (name, GraphVarIndex(*i))
            })
            .collect();
        let property = Some(BindingsName::CaseInsensitive(Cow::Borrowed("P")));
        let call = EvalGraphElementCall::new(func(), property, args);
        let ctx = context();
        let value = call.evaluate(&mb, &ctx).into_owned();
        (value, ctx.errors().len())
    }

    /// PATH_LENGTH reads a path binding. A variable that is not one, which only a plan built
    /// without the planner can name, is an error, not a value.
    #[test]
    fn path_length_needs_a_path_binding() {
        let g = GraphBuilder::default()
            .node("n1", Vec::<String>::new(), None)
            .build()
            .expect("graph");
        let declared: Vec<String> = ["x", "p", "q"].iter().map(|s| s.to_string()).collect();
        let outer = DatumTupleRef::Empty;
        let mut mb = MatchBindings::new(MatchGraph::Value(&g), &declared, &outer);
        mb.bind("x", ElemKey::Node(0));
        mb.bind_path(1, 2);
        let run = |var: usize| {
            let call = EvalPathLength::new(declared[var].clone(), GraphVarIndex(var));
            let ctx = context();
            let value = call.evaluate(&mb, &ctx).into_owned();
            let errors: Vec<String> = ctx.errors().iter().map(|e| e.to_string()).collect();
            (value, errors)
        };
        assert_eq!(run(1), (Value::Integer(2), vec![]));
        for (var, name) in [(0, "x"), (2, "q")] {
            assert_eq!(
                run(var),
                (
                    Value::Missing,
                    vec![format!(
                        "Illegal State: path variable `{name}` has no path binding"
                    )]
                )
            );
        }
    }

    #[test]
    fn element_functions_by_binding() {
        let p = || ElementFn::PropertyExists;
        // §8.8 GR 2)b): present even when NULL or MISSING; absent for no payload or a non-struct.
        assert_eq!(run(p, &[0]), (Value::Boolean(true), 0));
        assert_eq!(run(p, &[1]), (Value::Boolean(false), 0));
        assert_eq!(run(p, &[2]), (Value::Boolean(false), 0));
        assert_eq!(run(p, &[3]), (Value::Boolean(true), 0));
        assert_eq!(run(p, &[4]), (Value::Boolean(false), 0));
        // Unbound: the null value.
        assert_eq!(run(p, &[5]), (Value::Null, 0));
        assert_eq!(run(|| ElementFn::ElementId, &[5]), (Value::Null, 0));
        assert_eq!(run(|| ElementFn::ElementId, &[4]), (Value::from("e1"), 0));
        let labeled = || ElementFn::IsLabeled(LabelFilter::Named("T".to_string()));
        assert_eq!(run(labeled, &[4]), (Value::Boolean(true), 0));
        assert_eq!(run(labeled, &[0]), (Value::Boolean(false), 0));
        assert_eq!(run(labeled, &[5]), (Value::Null, 0));
        assert_eq!(
            run(|| ElementFn::IsLabeled(LabelFilter::AnyLabel), &[1]),
            (Value::Boolean(false), 0)
        );
        assert_eq!(
            run(|| ElementFn::Same, &[0, 0, 0]),
            (Value::Boolean(true), 0)
        );
        assert_eq!(run(|| ElementFn::Same, &[0, 4]), (Value::Boolean(false), 0));
        assert_eq!(
            run(|| ElementFn::AllDifferent, &[0, 4, 1]),
            (Value::Boolean(true), 0)
        );
        assert_eq!(
            run(|| ElementFn::AllDifferent, &[0, 4, 0]),
            (Value::Boolean(false), 0)
        );
        // Only a bug in the pass leaves SAME's argument unbound, or names no variable.
        assert_eq!(run(|| ElementFn::Same, &[0, 5]), (Value::Missing, 1));
        assert_eq!(run(|| ElementFn::ElementId, &[9]), (Value::Missing, 1));
    }

    #[test]
    fn edge_predicates_by_binding() {
        let (a, b, c, e, u, f, g) = (0, 1, 2, 4, 5, 6, 7);
        let t = (Value::Boolean(true), 0);
        let no = (Value::Boolean(false), 0);
        let null = (Value::Null, 0);
        let directed = || ElementFn::IsDirected;
        let source = || ElementFn::IsSourceOf;
        let destination = || ElementFn::IsDestinationOf;
        assert_eq!(run(directed, &[e]), t);
        assert_eq!(run(directed, &[f]), no);
        assert_eq!(run(directed, &[g]), t);
        assert_eq!(run(directed, &[u]), null);
        // A directed edge.
        assert_eq!(run(source, &[a, e]), t);
        assert_eq!(run(source, &[b, e]), no);
        assert_eq!(run(destination, &[b, e]), t);
        assert_eq!(run(destination, &[a, e]), no);
        // An undirected edge has no source or destination (§8.4 GR 2)b)i)).
        for node in [b, c] {
            assert_eq!(run(source, &[node, f]), no);
            assert_eq!(run(destination, &[node, f]), no);
        }
        // A self-loop's node is both.
        assert_eq!(run(source, &[c, g]), t);
        assert_eq!(run(destination, &[c, g]), t);
        // An unbound node or edge gives the null value (§8.4 GR 2)a)).
        assert_eq!(run(source, &[u, e]), null);
        assert_eq!(run(source, &[a, u]), null);
        assert_eq!(run(destination, &[u, e]), null);
        assert_eq!(run(destination, &[a, u]), null);
    }
}
