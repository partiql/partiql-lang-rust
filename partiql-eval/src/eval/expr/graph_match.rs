use crate::error::EvaluationError;
use crate::eval::expr::{BindError, BindEvalExpr, EvalExpr};
use crate::eval::graph::binding::{ElementRef, MatchBindings};
use crate::eval::graph::evaluator::GraphEvaluator;
use crate::eval::graph::result::GraphElement;
use crate::eval::graph::simple_graph::engine::SimpleGraphEngine;
use crate::eval::graph::simple_graph::types::SimpleGraphTypes;

use crate::eval::graph::plan::{PathElement, PathGroup, PathPatternMatch};
use crate::eval::graph::string_graph::StringGraphTypes;
use crate::eval::EvalContext;
use partiql_logical::graph::bind_name::BindNameExt;
use partiql_value::datum::RefTupleView;
use partiql_value::{Graph, GraphIndex, SimpleGraph, Tuple, Value};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

/// Represents an evaluation `MATCH` operator, e.g. in `graph MATCH () -> ()'`.
#[derive(Debug)]
pub(crate) struct EvalGraphMatch {
    pub(crate) pattern: PathPatternMatch<StringGraphTypes>,
    /// The named variables of the pattern, in order of first appearance, with the path
    /// variables after the element variables.
    declared: Vec<String>,
    /// Each path variable: its index in `declared`, and its path pattern, from 0.
    paths: Vec<(usize, usize)>,
    output: GraphOutput,
}

/// How each match becomes a row.
#[derive(Debug)]
enum GraphOutput {
    /// A tuple from each named variable to its payload.
    Payloads,
    /// A tuple of these columns, in order.
    Columns(Vec<(String, Box<dyn EvalExpr>)>),
}

impl EvalGraphMatch {
    /// A match whose rows hold each named variable's payload.
    pub(crate) fn new(pattern: PathPatternMatch<StringGraphTypes>) -> Self {
        Self::with_output(pattern, vec![], GraphOutput::Payloads)
    }

    /// A `GRAPH_TABLE` match whose rows hold `columns`, evaluated once per match. `variables`
    /// are the element variables in declaration order, then the path variables, which the
    /// indexes of graph function arguments refer to. Each of `paths` is a path variable's index
    /// in `variables` and its path pattern; planning has checked both are in range.
    pub(crate) fn with_columns(
        pattern: PathPatternMatch<StringGraphTypes>,
        variables: Vec<String>,
        paths: Vec<(usize, usize)>,
        columns: Vec<(String, Box<dyn EvalExpr>)>,
    ) -> Self {
        let mut graph_match = Self::with_output(pattern, variables, GraphOutput::Columns(columns));
        graph_match.paths = paths;
        graph_match
    }

    fn with_output(
        pattern: PathPatternMatch<StringGraphTypes>,
        variables: Vec<String>,
        output: GraphOutput,
    ) -> Self {
        let mut declared = variables;
        declared_variables(&pattern, &mut declared);
        EvalGraphMatch {
            pattern,
            declared,
            paths: vec![],
            output,
        }
    }
}

/// Appends the named binders of `pattern` that `declared` does not hold yet.
fn declared_variables(pattern: &PathPatternMatch<StringGraphTypes>, declared: &mut Vec<String>) {
    let mut add = |name: &String| {
        if !name.is_anon() && !declared.contains(name) {
            declared.push(name.clone());
        }
    };
    match pattern {
        PathPatternMatch::Node(n) => add(&n.binder.0),
        PathPatternMatch::Match(m) => {
            let (l, e, r) = &m.binders;
            add(&l.0);
            add(&e.0);
            add(&r.0);
        }
        PathPatternMatch::Concat(parts, _, _) => {
            for part in parts {
                declared_variables(part, declared);
            }
        }
        PathPatternMatch::Graph(g) => {
            for part in &g.patterns {
                declared_variables(part, declared);
            }
        }
        PathPatternMatch::Group(g) => group_variables(g, &mut add),
    }
}

fn group_variables(group: &PathGroup<StringGraphTypes>, add: &mut impl FnMut(&String)) {
    for element in &group.elements {
        match element {
            PathElement::Node(n) => add(&n.binder.0),
            PathElement::Edge(e) => add(&e.binder.0),
            PathElement::Group(g) => group_variables(g, add),
        }
    }
}

impl BindEvalExpr for EvalGraphMatch {
    fn bind<const STRICT: bool>(
        self,
        args: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn EvalExpr>, BindError> {
        let [graph] =
            <[Box<dyn EvalExpr>; 1]>::try_from(args).map_err(|args| BindError::ArgNumMismatch {
                expected: vec![1],
                found: args.len(),
            })?;
        Ok(Box::new(BoundGraphMatch::<STRICT> {
            graph,
            pattern: self.pattern,
            declared: self.declared,
            paths: self.paths,
            output: self.output,
            index: IndexCache::default(),
        }))
    }
}

/// A graph `MATCH` bound to the expression of its graph. It passes the row it is evaluated in
/// to the pattern's WHERE clauses, so they can read the enclosing query's variables.
#[derive(Debug)]
struct BoundGraphMatch<const STRICT: bool> {
    graph: Box<dyn EvalExpr>,
    pattern: PathPatternMatch<StringGraphTypes>,
    declared: Vec<String>,
    paths: Vec<(usize, usize)>,
    output: GraphOutput,
    index: IndexCache,
}

/// The adjacency index of the last graph matched, so that a match evaluated once per row of
/// an enclosing query over one graph builds it once.
///
/// It lives here, outside the graph value, because interior mutability inside `Value` would
/// make every map keyed by `Value` a mutable key. It holds the graph weakly: while it does,
/// `Rc::get_mut` on the graph fails, and `Rc::make_mut` either clones it or, for the only
/// strong reference, disassociates the weak one. Either way the index never goes stale: a
/// disassociated weak reference no longer upgrades, so the index is rebuilt.
#[derive(Debug, Default)]
struct IndexCache {
    last: RefCell<Option<(Weak<SimpleGraph>, Rc<GraphIndex>)>>,
    /// How many times an index was built.
    builds: Cell<usize>,
}

impl IndexCache {
    fn index(&self, graph: &Rc<SimpleGraph>) -> Rc<GraphIndex> {
        if let Some((weak, index)) = self.last.borrow().as_ref() {
            if weak.upgrade().is_some_and(|g| Rc::ptr_eq(&g, graph)) {
                return index.clone();
            }
        }
        let index = Rc::new(GraphIndex::build(graph));
        self.builds.set(self.builds.get().saturating_add(1));
        *self.last.borrow_mut() = Some((Rc::downgrade(graph), index.clone()));
        index
    }
}

impl<const STRICT: bool> EvalExpr for BoundGraphMatch<STRICT> {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        if ctx.has_fatal_error() {
            return Cow::Owned(Value::Missing);
        }
        let value = self.graph.evaluate(bindings, ctx);
        let result = match value.as_ref() {
            Value::Missing => Value::Missing,
            Value::Null => Value::Null,
            Value::Graph(graph) => match graph.as_ref() {
                Graph::Simple(g) => {
                    let index = self.index.index(g);
                    let engine =
                        SimpleGraphEngine::new(g.clone(), index.clone(), &self.declared, bindings)
                            .with_limit(ctx.max_graph_bindings())
                            .with_work(ctx.graph_work());
                    let evaluator = GraphEvaluator::new(engine);
                    let rows = match &self.output {
                        GraphOutput::Payloads => evaluator.eval(&self.pattern, ctx),
                        GraphOutput::Columns(columns) => {
                            evaluator.eval_rows(&self.pattern, ctx, |named, groups, lengths| {
                                let lists: Vec<Vec<ElementRef>> = groups
                                    .iter()
                                    .map(|(_, elements)| elements.iter().map(element_ref).collect())
                                    .collect();
                                let mut match_bindings =
                                    MatchBindings::new(g, &self.declared, bindings)
                                        .with_index(&index);
                                for (name, element) in named {
                                    match_bindings.bind(name, element_ref(element));
                                }
                                for ((name, _), list) in groups.iter().zip(&lists) {
                                    match_bindings.bind_group(name, list);
                                }
                                // A path pattern with no path in the row leaves its path
                                // variable unbound, so PATH_LENGTH reports it.
                                for (variable, pattern) in &self.paths {
                                    if let Some(Some(edges)) = lengths.get(*pattern) {
                                        match_bindings.bind_path(*variable, *edges);
                                    }
                                }
                                let mut row = Tuple::new();
                                for (name, expr) in columns {
                                    let value = expr.evaluate(&match_bindings, ctx);
                                    // A MISSING value leaves its attribute out, as in SELECT.
                                    if !matches!(value.as_ref(), Value::Missing) {
                                        row.insert(name, value.into_owned());
                                    }
                                }
                                Value::from(row)
                            })
                        }
                    };
                    match evaluator.engine().stop_error() {
                        Some(error) => {
                            ctx.add_error(error);
                            Value::Missing
                        }
                        None => rows,
                    }
                }
                _ => {
                    ctx.add_error(EvaluationError::NotYetImplemented(
                        "graph representation".into(),
                    ));
                    Value::Missing
                }
            },
            other => {
                if STRICT {
                    ctx.add_error(EvaluationError::IllegalState(format!(
                        "expected a graph, found `{}`",
                        value_kind(other)
                    )));
                }
                Value::Missing
            }
        };
        Cow::Owned(result)
    }
}

fn element_ref(element: &GraphElement<'_, SimpleGraphTypes>) -> ElementRef {
    match element {
        GraphElement::Node(id) => ElementRef::Node(**id),
        GraphElement::Edge(id) => ElementRef::Edge(**id),
    }
}

/// The kind of `value`, for error messages that must not show the value itself.
fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "NULL",
        Value::Missing => "MISSING",
        Value::Boolean(_) => "BOOL",
        Value::Integer(_) => "INT",
        Value::Real(_) => "DOUBLE PRECISION",
        Value::Decimal(_) => "DECIMAL",
        Value::String(_) => "STRING",
        Value::Blob(_) => "BLOB",
        Value::DateTime(_) => "DATETIME",
        Value::List(_) => "LIST",
        Value::Bag(_) => "BAG",
        Value::Tuple(_) => "STRUCT",
        Value::Graph(_) => "GRAPH",
        Value::Variant(_) => "VARIANT",
        _ => "value",
    }
}

#[cfg(test)]
mod tests {
    use crate::eval::expr::{
        BindEvalExpr, EvalExpr, EvalGlobalVarRef, EvalGraphMatch, EvalLocalVarRef, EvalPath,
        EvalPathComponent,
    };
    use crate::eval::graph::plan::{
        BindSpec, DirectionFilter, EdgeFilter, LabelFilter, NodeFilter, NodeMatch, PathMode,
        PathPatternMatch, TripleFilter, TripleStepFilter, TripleStepMatch, ValueFilter,
    };
    use crate::eval::graph::string_graph::StringGraphTypes;
    use crate::eval::graph::types::GraphTypes;
    use crate::eval::{BasicContext, EvalContext, MapBindings};
    use crate::test_value::TestValue;
    use partiql_catalog::context::SystemContext;
    use partiql_common::pretty::ToPretty;
    use partiql_logical::graph::bind_name::FreshBinder;
    use partiql_value::datum::DatumTupleRef;
    use partiql_value::{tuple, BindingsName, DateTime, Value};

    impl<GT: GraphTypes> From<TripleStepMatch<GT>> for PathPatternMatch<GT> {
        fn from(value: TripleStepMatch<GT>) -> Self {
            Self::Match(value)
        }
    }

    impl<GT: GraphTypes> From<NodeMatch<GT>> for PathPatternMatch<GT> {
        fn from(value: NodeMatch<GT>) -> Self {
            Self::Node(value)
        }
    }

    pub trait ElementFilterBuilder<GT: GraphTypes> {
        fn any() -> Self;
        fn labeled(label: GT::Label) -> Self;
    }

    impl<GT: GraphTypes> ElementFilterBuilder<GT> for NodeFilter<GT> {
        fn any() -> Self {
            Self {
                label: LabelFilter::Always,
                filter: ValueFilter::Always,
            }
        }

        fn labeled(label: GT::Label) -> Self {
            Self {
                label: LabelFilter::Named(label),
                filter: ValueFilter::Always,
            }
        }
    }

    impl<GT: GraphTypes> ElementFilterBuilder<GT> for EdgeFilter<GT> {
        fn any() -> Self {
            Self {
                label: LabelFilter::Always,
                filter: ValueFilter::Always,
            }
        }
        fn labeled(label: GT::Label) -> Self {
            Self {
                label: LabelFilter::Named(label),
                filter: ValueFilter::Always,
            }
        }
    }

    /*
        A simple 3-node, 3-edge graph which is intended to be able to be exactly matched by:
       ```(graph MATCH
            (n1:a WHERE n1 == 1) -[e12:e WHERE e12 == 1.2]-> (n2),
            (n2:b WHERE n2 == 2) -[e23:d WHERE e23 == 2.3]-> (n3),
            (n3:a WHERE n3 == 3) ~[e_u:self WHERE e_u == <<>>]~ (n3)
        )```
    */
    fn graph() -> Value {
        let graph = r##"
            $graph::{
                nodes: [ {id: n1, labels: ["a"], payload: 1},
                         {id: n2, labels: ["b"], payload: 2},
                         {id: n3, labels: ["a"], payload: 3} ],
                edges: [ {id: e12, labels: ["e"], payload: 1.2, ends: (n1 -> n2) },
                         {id: e23, labels: ["d"], payload: 2.3, ends: (n2 -> n3) },
                         {id: e_u, labels: ["self"], payload: $bag::[] , ends: (n3 -- n3) } ]
            }
            "##;
        TestValue::from(graph).value
    }

    fn bindings() -> MapBindings<Value> {
        let mut bindings: MapBindings<Value> = MapBindings::default();
        bindings.insert("graph", graph());
        bindings
    }

    fn context() -> BasicContext<'static> {
        let sys = SystemContext {
            now: DateTime::from_system_now_utc(),
        };
        let ctx = BasicContext::new(bindings(), sys);
        ctx
    }

    fn graph_reference() -> Box<EvalGlobalVarRef> {
        Box::new(EvalGlobalVarRef {
            name: BindingsName::CaseInsensitive("graph".to_string().into()),
        })
    }

    #[track_caller]
    fn test_graph(matcher: PathPatternMatch<StringGraphTypes>, expected: &'static str) {
        let eval = EvalGraphMatch::new(matcher)
            .bind::<false>(vec![graph_reference()])
            .expect("graph match bind");

        let bindings = tuple![("graph", graph())];
        let bindings = DatumTupleRef::Tuple(&bindings);
        let ctx = context();
        let res = eval.evaluate(&bindings, &ctx);
        let expected = crate::test_value::parse_partiql_value_str(expected);

        let pretty = |v: &Value| v.to_pretty_string(80).unwrap();

        // Matches have no order (SQL/PGQ §9.1), so the bags compare as multisets.
        assert_eq!(
            &expected,
            res.as_ref(),
            "expected {}, got {}",
            pretty(&expected),
            pretty(res.as_ref())
        );
    }

    #[test]
    fn column_property_of_a_payload_that_is_not_a_struct() {
        // Query: GRAPH_TABLE (graph MATCH (x:a) COLUMNS (x.p AS p)). The payloads are integers,
        // so `x.p` is MISSING and the column is left out, with no error in either mode.
        fn run<const STRICT: bool>() {
            let matcher = NodeMatch {
                binder: BindSpec("x".to_string()),
                spec: NodeFilter::labeled("a".to_string()),
            };
            let property: Box<dyn EvalExpr> = Box::new(EvalPath {
                expr: Box::new(EvalLocalVarRef {
                    name: BindingsName::CaseInsensitive("x".to_string().into()),
                }),
                components: vec![EvalPathComponent::Key(BindingsName::CaseInsensitive(
                    "p".to_string().into(),
                ))],
            });
            let eval = EvalGraphMatch::with_columns(
                matcher.into(),
                vec![],
                vec![],
                vec![("p".into(), property)],
            )
            .bind::<STRICT>(vec![graph_reference()])
            .expect("graph match bind");
            let bindings = tuple![("graph", graph())];
            let bindings = DatumTupleRef::Tuple(&bindings);
            let ctx = context();
            let res = eval.evaluate(&bindings, &ctx);
            let expected = crate::test_value::parse_partiql_value_str("<< {}, {} >>");
            assert_eq!(&expected, res.as_ref(), "strict: {STRICT}");
            assert!(!ctx.has_errors(), "strict: {STRICT}: {:?}", ctx.errors());
        }
        run::<false>();
        run::<true>();
    }

    #[test]
    fn the_index_is_built_once_per_graph() {
        // A match evaluated once per row of an enclosing query over one graph, as a lateral
        // GRAPH_TABLE is, builds the graph's index once.
        let matcher: PathPatternMatch<StringGraphTypes> = NodeMatch {
            binder: BindSpec("x".to_string()),
            spec: NodeFilter::labeled("a".to_string()),
        }
        .into();
        let bound = super::BoundGraphMatch::<false> {
            graph: graph_reference(),
            pattern: matcher,
            declared: vec![],
            paths: vec![],
            output: super::GraphOutput::Payloads,
            index: super::IndexCache::default(),
        };
        let bindings = tuple![("graph", graph())];
        let bindings = DatumTupleRef::Tuple(&bindings);
        let ctx = context();
        for _ in 0..10 {
            let res = bound.evaluate(&bindings, &ctx);
            assert!(matches!(res.as_ref(), Value::Bag(b) if b.len() == 2));
        }
        assert_eq!(bound.index.builds.get(), 1);
        // Another graph value gets its own index.
        let other = context();
        bound.evaluate(&bindings, &other);
        assert_eq!(bound.index.builds.get(), 2);
    }

    #[test]
    fn node() {
        // Query: (graph MATCH (x:a))
        let binder = BindSpec("x".to_string());
        let spec = NodeFilter::labeled("a".to_string());
        let matcher = NodeMatch { binder, spec };

        test_graph(matcher.into(), "<< { 'x': 1 }, { 'x': 3 } >>")
    }

    #[test]
    fn no_edge_matches() {
        let fresh = FreshBinder::default();

        // Query: (graph MATCH () -[e:foo]- ())
        let binders = (
            BindSpec(fresh.node()),
            BindSpec("e".to_string()),
            BindSpec(fresh.node()),
        );
        let spec = TripleStepFilter {
            dir: DirectionFilter::LUR,
            triple: TripleFilter {
                lhs: NodeFilter::any(),
                e: EdgeFilter::labeled("foo".to_string()),
                rhs: NodeFilter::any(),
            },
        };

        let matcher: TripleStepMatch<StringGraphTypes> = TripleStepMatch {
            binders,
            spec,
            filter: ValueFilter::Always,
            path_mode: PathMode::Walk,
        };

        test_graph(matcher.into(), "<<  >>")
    }

    #[test]
    fn no_node_matches() {
        let fresh = FreshBinder::default();

        // Query: (graph MATCH (:foo) -[]- ())
        let binders = (
            BindSpec(fresh.node()),
            BindSpec(fresh.edge()),
            BindSpec(fresh.node()),
        );
        let spec = TripleStepFilter {
            dir: DirectionFilter::LUR,
            triple: TripleFilter {
                lhs: NodeFilter::labeled("foo".to_string()),
                e: EdgeFilter::any(),
                rhs: NodeFilter::any(),
            },
        };

        let matcher: TripleStepMatch<StringGraphTypes> = TripleStepMatch {
            binders,
            spec,
            filter: ValueFilter::Always,
            path_mode: PathMode::Walk,
        };

        test_graph(matcher.into(), "<<  >>")
    }

    #[test]
    fn node_edge_node() {
        // Query: (graph MATCH (x)<-[z:e]-(y))
        let binders = (
            BindSpec("x".to_string()),
            BindSpec("z".to_string()),
            BindSpec("y".to_string()),
        );
        let spec = TripleStepFilter {
            dir: DirectionFilter::L,
            triple: TripleFilter {
                lhs: NodeFilter::any(),
                e: EdgeFilter::labeled("e".to_string()),
                rhs: NodeFilter::any(),
            },
        };

        let matcher: TripleStepMatch<StringGraphTypes> = TripleStepMatch {
            binders,
            spec,
            filter: ValueFilter::Always,
            path_mode: PathMode::Walk,
        };

        test_graph(matcher.into(), "<< {'x': 2, 'z': 1.2, 'y': 1} >>")
    }

    #[test]
    fn edge() {
        let fresh = FreshBinder::default();

        // Query: (graph MATCH -> )
        let binders = (
            BindSpec(fresh.node()),
            BindSpec(fresh.edge()),
            BindSpec(fresh.node()),
        );
        let spec = TripleStepFilter {
            dir: DirectionFilter::R,
            triple: TripleFilter {
                lhs: NodeFilter::any(),
                e: EdgeFilter::any(),
                rhs: NodeFilter::any(),
            },
        };

        let matcher: TripleStepMatch<StringGraphTypes> = TripleStepMatch {
            binders,
            spec,
            filter: ValueFilter::Always,
            path_mode: PathMode::Walk,
        };

        test_graph(matcher.into(), "<< {  }, {  } >>")
    }

    #[test]
    fn edge_outgoing() {
        let fresh = FreshBinder::default();

        // Query: (graph MATCH <-[z]-> )
        let binders = (
            BindSpec(fresh.node()),
            BindSpec("z".to_string()),
            BindSpec(fresh.node()),
        );
        let spec = TripleStepFilter {
            dir: DirectionFilter::LR,
            triple: TripleFilter {
                lhs: NodeFilter::any(),
                e: EdgeFilter::any(),
                rhs: NodeFilter::any(),
            },
        };

        let matcher: TripleStepMatch<StringGraphTypes> = TripleStepMatch {
            binders,
            spec,
            filter: ValueFilter::Always,
            path_mode: PathMode::Walk,
        };

        test_graph(
            matcher.into(),
            "<< { 'z': 1.2 }, { 'z': 1.2 }, { 'z': 2.3 }, { 'z': 2.3 } >>",
        )
    }

    #[test]
    fn n_e_n_e_n() {
        // Query: (graph MATCH (x:b)-[z1]-(y1:a)-[z2]-(y2:b) )
        let binders = (
            BindSpec("x".to_string()),
            BindSpec("z1".to_string()),
            BindSpec("y1".to_string()),
        );
        let spec = TripleStepFilter {
            dir: DirectionFilter::LUR,
            triple: TripleFilter {
                lhs: NodeFilter::labeled("b".to_string()),
                e: EdgeFilter::any(),
                rhs: NodeFilter::labeled("a".to_string()),
            },
        };
        let matcher1: TripleStepMatch<StringGraphTypes> = TripleStepMatch {
            binders,
            spec,
            filter: Default::default(),
            path_mode: PathMode::Walk,
        };

        let binders = (
            BindSpec("y1".to_string()),
            BindSpec("z2".to_string()),
            BindSpec("y2".to_string()),
        );
        let spec = TripleStepFilter {
            dir: DirectionFilter::LUR,
            triple: TripleFilter {
                lhs: NodeFilter::labeled("a".to_string()),
                e: EdgeFilter::any(),
                rhs: NodeFilter::labeled("b".to_string()),
            },
        };
        let matcher2: TripleStepMatch<StringGraphTypes> = TripleStepMatch {
            binders,
            spec,
            filter: Default::default(),
            path_mode: PathMode::Walk,
        };

        let pattern_match = PathPatternMatch::Concat(
            vec![
                PathPatternMatch::Match(matcher1),
                PathPatternMatch::Match(matcher2),
            ],
            Default::default(),
            PathMode::Walk,
        );

        test_graph(
            pattern_match,
            "<< { 'x': 2, 'z1': 1.2, 'y1': 1, 'z2': 1.2, 'y2': 2 }, \
                             { 'x': 2, 'z1': 2.3, 'y1': 3, 'z2': 2.3, 'y2': 2 } >>",
        )
    }
    #[test]
    fn cycle() {
        let fresh = FreshBinder::default();

        // Query: (graph MATCH (x1) - (x2) - (x1))
        let binders = (
            BindSpec("x1".to_string()),
            BindSpec(fresh.edge()),
            BindSpec("x2".to_string()),
        );
        let spec = TripleStepFilter {
            dir: DirectionFilter::LUR,
            triple: TripleFilter {
                lhs: NodeFilter::any(),
                e: EdgeFilter::any(),
                rhs: NodeFilter::any(),
            },
        };
        let matcher1: TripleStepMatch<StringGraphTypes> = TripleStepMatch {
            binders,
            spec,
            filter: Default::default(),
            path_mode: PathMode::Walk,
        };

        let binders = (
            BindSpec("x2".to_string()),
            BindSpec(fresh.edge()),
            BindSpec("x1".to_string()),
        );
        let spec = TripleStepFilter {
            dir: DirectionFilter::LUR,
            triple: TripleFilter {
                lhs: NodeFilter::any(),
                e: EdgeFilter::any(),
                rhs: NodeFilter::any(),
            },
        };
        let matcher2: TripleStepMatch<StringGraphTypes> = TripleStepMatch {
            binders,
            spec,
            filter: Default::default(),
            path_mode: PathMode::Walk,
        };

        let pattern_match = PathPatternMatch::Concat(
            vec![
                PathPatternMatch::Match(matcher1),
                PathPatternMatch::Match(matcher2),
            ],
            Default::default(),
            PathMode::Walk,
        );
        test_graph(
            pattern_match,
            "<< { 'x1': 3, 'x2': 3 }, \
                             { 'x1': 1, 'x2': 2 }, \
                             { 'x1': 2, 'x2': 1 }, \
                             { 'x1': 2, 'x2': 3 }, \
                             { 'x1': 3, 'x2': 2 } >>",
        )
    }
}
