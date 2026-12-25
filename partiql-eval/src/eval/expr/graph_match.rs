use crate::error::EvaluationError;
use crate::eval::expr::{value_type_name, BindError, BindEvalExpr, EvalExpr};
use crate::eval::graph::binding::{MatchBindings, MatchGraph, StoreMatch};
use crate::eval::graph::evaluator::GraphEvaluator;
use crate::eval::graph::host::{EvalHost, HostGraph, KeptTests, NodeWheres};
use crate::eval::graph::kernel::{KernelCache, KernelHint};
use crate::eval::graph::plan::PathPatternMatch;
use crate::eval::graph::seed::{SeedHint, SeedMemo};
use crate::eval::graph::string_graph::StringGraphTypes;
use crate::eval::EvalContext;
use partiql_graph::lower::MatchGroup;
use partiql_graph::result::GraphElement;
use partiql_graph::store_engine::StoreEngine;
use partiql_graph::store_read::{StoreReader, StoreReads};
use partiql_graph::store_types::StoreTypes;
use partiql_graph::{FilterId, GraphError};
use partiql_graph_store::GraphStore;
use partiql_value::datum::RefTupleView;
use partiql_value::{Bag, BindingsName, ElemKey, Graph, Tuple, Value};
use std::borrow::Cow;
use std::fmt::Debug;
use std::rc::Rc;

/// Represents an evaluation `MATCH` operator, e.g. in `graph MATCH () -> ()'`.
#[derive(Debug)]
pub(crate) struct EvalGraphMatch {
    pub(crate) pattern: PathPatternMatch<StringGraphTypes>,
    /// The expressions of the pattern's WHERE clauses, which its filters name by index.
    filters: Vec<Box<dyn EvalExpr>>,
    /// The named variables of the pattern, in order of first appearance, with the path
    /// variables after the element variables.
    declared: Vec<String>,
    /// Each path variable: its index in `declared`, and its path pattern, from 0.
    paths: Vec<(usize, usize)>,
    output: GraphOutput,
    /// The WHERE clauses that can seed a path's head.
    seeds: Vec<SeedHint>,
    /// The node WHERE clauses whose result at a node can be kept, by [`FilterId`].
    node_wheres: NodeWheres,
    /// The node WHERE expressions that have a kernel.
    kernels: Vec<KernelHint>,
    /// What the expressions read of each variable, for a graph in a store.
    reads: StoreReads,
    /// Set when the match gives a row per element of one variable, not per match.
    group: Option<MatchGroup>,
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
    /// A match whose rows hold each named variable's payload. `filters` are the expressions of
    /// the pattern's WHERE clauses, which its filters name by index.
    pub(crate) fn new(
        pattern: PathPatternMatch<StringGraphTypes>,
        filters: Vec<Box<dyn EvalExpr>>,
    ) -> Self {
        Self::with_output(pattern, filters, vec![], GraphOutput::Payloads)
    }

    /// A `GRAPH_TABLE` match whose rows hold `columns`, evaluated once per match. `variables`
    /// are the element variables in declaration order, then the path variables, which the
    /// indexes of graph function arguments refer to. Each of `paths` is a path variable's index
    /// in `variables` and its path pattern; planning has checked both are in range.
    pub(crate) fn with_columns(
        pattern: PathPatternMatch<StringGraphTypes>,
        filters: Vec<Box<dyn EvalExpr>>,
        variables: Vec<String>,
        paths: Vec<(usize, usize)>,
        columns: Vec<(String, Box<dyn EvalExpr>)>,
    ) -> Self {
        let mut graph_match =
            Self::with_output(pattern, filters, variables, GraphOutput::Columns(columns));
        graph_match.paths = paths;
        graph_match
    }

    fn with_output(
        pattern: PathPatternMatch<StringGraphTypes>,
        filters: Vec<Box<dyn EvalExpr>>,
        variables: Vec<String>,
        output: GraphOutput,
    ) -> Self {
        let mut declared = variables;
        pattern.declare_variables(&mut declared);
        EvalGraphMatch {
            pattern,
            filters,
            declared,
            paths: vec![],
            output,
            seeds: vec![],
            node_wheres: NodeWheres::default(),
            kernels: vec![],
            reads: StoreReads::default(),
            group: None,
        }
    }

    /// This match with `seeds`, the WHERE clauses that can seed a path's head.
    pub(crate) fn with_seeds(mut self, seeds: Vec<SeedHint>) -> Self {
        self.seeds = seeds;
        self
    }

    /// This match with `node_wheres`, the node WHERE clauses that read only element variables
    /// and do no work, each with the variables it reads.
    pub(crate) fn with_node_wheres(
        mut self,
        node_wheres: Vec<(FilterId, Vec<BindingsName<'static>>)>,
    ) -> Self {
        self.node_wheres = NodeWheres::new(self.filters.len(), node_wheres);
        self
    }

    /// This match with `kernels`, its node WHERE expressions that have a proven kernel.
    pub(crate) fn with_kernels(mut self, kernels: Vec<KernelHint>) -> Self {
        self.kernels = kernels;
        self
    }

    /// This match with a row per element that `group` names, when there is one. Every column
    /// then reads only that element.
    pub(crate) fn with_group(mut self, group: Option<MatchGroup>) -> Self {
        self.group = group;
        self
    }

    /// This match with `reads`, what its expressions read of each variable.
    pub(crate) fn with_reads(mut self, reads: StoreReads) -> Self {
        self.reads = reads;
        self
    }
}

impl EvalGraphMatch {
    fn bound<const STRICT: bool>(
        self,
        args: Vec<Box<dyn EvalExpr>>,
    ) -> Result<BoundGraphMatch<STRICT>, BindError> {
        let [graph] =
            <[Box<dyn EvalExpr>; 1]>::try_from(args).map_err(|args| BindError::ArgNumMismatch {
                expected: vec![1],
                found: args.len(),
            })?;
        Ok(BoundGraphMatch::<STRICT> {
            graph,
            pattern: self.pattern,
            filters: self.filters,
            declared: self.declared,
            paths: self.paths,
            output: self.output,
            seed_memos: self.seeds.iter().map(|_| SeedMemo::default()).collect(),
            seeds: self.seeds,
            node_wheres: self.node_wheres,
            kernels: self.kernels,
            kernel_cache: KernelCache::default(),
            reads: self.reads,
            group: self.group,
        })
    }

    /// This match bound to the expression of its graph, as [`BindEvalExpr::bind`] binds it,
    /// for a caller that reads only the number of its rows. Only a `GRAPH_TABLE` match whose
    /// columns can raise no error and do no work, such as literals, may be counted: the count
    /// evaluates no column.
    pub(crate) fn bind_count<const STRICT: bool>(
        self,
        args: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn CountRows>, BindError> {
        Ok(Box::new(self.bound::<STRICT>(args)?))
    }
}

impl BindEvalExpr for EvalGraphMatch {
    fn bind<const STRICT: bool>(
        self,
        args: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn EvalExpr>, BindError> {
        Ok(Box::new(self.bound::<STRICT>(args)?))
    }
}

/// What [`CountRows::count_rows`] gives.
#[derive(Debug)]
pub(crate) enum RowCount {
    /// A bag of this many rows.
    Rows(usize),
    /// A value that is not a bag of rows, such as MISSING after an error.
    Value(Value),
}

/// A graph match whose rows nothing reads, which counts them instead of building them.
pub(crate) trait CountRows: Debug {
    /// What [`EvalExpr::evaluate`] gives, as a number of rows when it is a bag of rows. It
    /// records the same errors. It does the same work, except where the engine counts steps
    /// instead of matching them, which charges the work done
    /// ([`GraphExpand`](partiql_graph::engine::GraphExpand)).
    fn count_rows<'a, 'c>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> RowCount
    where
        'c: 'a;
}

/// A graph `MATCH` bound to the expression of its graph. It passes the row it is evaluated in
/// to the pattern's WHERE clauses, so they can read the enclosing query's variables.
#[derive(Debug)]
struct BoundGraphMatch<const STRICT: bool> {
    graph: Box<dyn EvalExpr>,
    pattern: PathPatternMatch<StringGraphTypes>,
    filters: Vec<Box<dyn EvalExpr>>,
    declared: Vec<String>,
    paths: Vec<(usize, usize)>,
    output: GraphOutput,
    /// The WHERE clauses that can seed a path's head. Their indexes are kept with each graph
    /// value, so every plan over it shares them.
    seeds: Vec<SeedHint>,
    /// The plan's handle on each seed's index, in the order of `seeds`, so a seed ask over the
    /// graph value it last saw takes no lock.
    seed_memos: Box<[SeedMemo]>,
    node_wheres: NodeWheres,
    kernels: Vec<KernelHint>,
    /// The kernels proven over the last graph, checked once per graph value.
    kernel_cache: KernelCache,
    reads: StoreReads,
    group: Option<MatchGroup>,
}

/// The evaluator [`BoundGraphMatch::with_graph`] runs a match over a store `S` with.
type MatchEvaluator<'e, 'h, 'o, S> =
    GraphEvaluator<StoreTypes<S>, StoreEngine<'e, S, EvalHost<'h, 'o>>>;

/// What a match is run for: its rows, or their number.
trait MatchRun {
    type Output;

    fn run<S: GraphStore>(
        self,
        graph: MatchGraph<'_>,
        evaluator: &MatchEvaluator<'_, '_, '_, S>,
    ) -> Self::Output;
}

impl<const STRICT: bool> BoundGraphMatch<STRICT> {
    /// Evaluates the graph expression and, when it is a graph, does `run` with the graph and an
    /// evaluator over it. `Err` holds what the match gives instead: MISSING or NULL for those
    /// values, and MISSING after an error, which this records. The errors are a fatal error
    /// already recorded, a graph representation that is not supported, a value that is not a
    /// graph in strict mode, and the error that stopped matching.
    ///
    /// [`EvalExpr::evaluate`] and [`CountRows::count_rows`] both run through it, so they record
    /// the same errors in the same order.
    fn with_graph<'a, 'c, R: MatchRun>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
        run: R,
    ) -> Result<R::Output, Value>
    where
        'c: 'a,
    {
        if ctx.has_fatal_error() {
            return Err(Value::Missing);
        }
        let value = self.graph.evaluate(bindings, ctx);
        let graph = match value.as_ref() {
            Value::Missing => return Err(Value::Missing),
            Value::Null => return Err(Value::Null),
            Value::Graph(graph) => graph.as_ref(),
            other => {
                if STRICT {
                    ctx.add_error(EvaluationError::IllegalState(format!(
                        "expected a graph, found `{}`",
                        value_type_name(other)
                    )));
                }
                return Err(Value::Missing);
            }
        };
        let stopped = |error: GraphError| {
            ctx.add_error(error.into());
            Value::Missing
        };
        match graph {
            // The graph's index was built with the graph, so no match builds one.
            Graph::Simple(g) => self
                .match_over(&**g.topology(), HostGraph::Value(g), bindings, ctx, run)
                .map_err(stopped),
            Graph::Store(store) => {
                let store = StoreReader::new(store.clone(), &self.reads, ctx.graph_work())
                    .map_err(stopped)?;
                let store = StoreMatch::new(store, ctx);
                let graph = HostGraph::Store(&store);
                let result = self.match_over(store.reader.store(), graph, bindings, ctx, run);
                // A read that failed stopped the match, or was of the last row, and is recorded.
                match store.failed() {
                    true => Err(Value::Missing),
                    false => result.map_err(stopped),
                }
            }
            _ => {
                ctx.add_error(EvaluationError::NotYetImplemented(
                    "graph representation".into(),
                ));
                Err(Value::Missing)
            }
        }
    }

    /// Does `run` over `store`, whose elements' payloads `graph` reads. `Err` holds the error
    /// that stopped matching.
    fn match_over<'a, R: MatchRun, S: GraphStore>(
        &'a self,
        store: &S,
        graph: HostGraph<'_>,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &dyn EvalContext,
        run: R,
    ) -> Result<R::Output, GraphError> {
        let host = EvalHost {
            graph,
            declared: &self.declared,
            filters: &self.filters,
            outer: bindings,
            ctx,
            seeds: &self.seeds,
            seed_memos: &self.seed_memos,
            strict: STRICT,
            node_wheres: &self.node_wheres,
            kept: KeptTests::default(),
            proven: match graph {
                HostGraph::Value(g) => {
                    self.kernel_cache
                        .proven(g, &self.kernels, self.filters.len(), ctx.has_errors())
                }
                HostGraph::Store(_) => Rc::default(),
            },
        };
        let evaluator = GraphEvaluator::new(StoreEngine::new(store, &host));
        let result = run.run(graph.bindings(), &evaluator);
        match evaluator.engine().stop_error() {
            Some(error) => Err(error),
            None => Ok(result),
        }
    }
}

/// The rows of a match.
struct Rows<'a, 'c, const STRICT: bool> {
    of: &'a BoundGraphMatch<STRICT>,
    bindings: &'a dyn RefTupleView<'a, Value>,
    ctx: &'c dyn EvalContext,
}

impl<const STRICT: bool> MatchRun for Rows<'_, '_, STRICT> {
    type Output = Value;

    fn run<S: GraphStore>(
        self,
        graph: MatchGraph<'_>,
        evaluator: &MatchEvaluator<'_, '_, '_, S>,
    ) -> Value {
        let of = self.of;
        let columns = match &of.output {
            GraphOutput::Payloads => {
                // Every element is read whole, so its variable's name does not matter.
                let payload = |element: &GraphElement<'_, StoreTypes<S>>| {
                    graph.payload("", ElemKey::from(element))
                };
                return evaluator.eval(&of.pattern, payload);
            }
            GraphOutput::Columns(columns) => columns,
        };
        let grouped = of
            .group
            .as_ref()
            .filter(|group| match (&group.proof, graph) {
                (None, _) => true,
                (Some(proof), MatchGraph::Value(graph)) => proof.holds(graph),
                (Some(_), MatchGraph::Store(_)) => false,
            });
        if let Some(group) = grouped {
            let mut rows = vec![];
            let matched =
                evaluator.visit_groups(&of.pattern, &group.variable, |element, matches| {
                    let mut element_bindings =
                        MatchBindings::new(graph, &of.declared, self.bindings);
                    element_bindings.bind(&group.variable, ElemKey::from(&element));
                    let mut row = column_row(columns, &element_bindings, self.ctx);
                    row.insert(&group.matches, Value::from(matches));
                    rows.push(Value::from(row));
                });
            return match matched {
                true => Value::from(Bag::from(rows)),
                false => Value::Missing,
            };
        }
        evaluator.eval_rows(&of.pattern, |named, groups, lengths| {
            let lists: Vec<Vec<ElemKey>> = groups
                .iter()
                .map(|(_, elements)| elements.iter().map(ElemKey::from).collect())
                .collect();
            let mut match_bindings = MatchBindings::new(graph, &of.declared, self.bindings);
            for (name, element) in named {
                match_bindings.bind(name, ElemKey::from(element));
            }
            for ((name, _), list) in groups.iter().zip(&lists) {
                match_bindings.bind_group(name, list);
            }
            // A path pattern with no path in the row leaves its path variable unbound,
            // so PATH_LENGTH reports it.
            for (variable, pattern) in &of.paths {
                if let Some(Some(edges)) = lengths.get(*pattern) {
                    match_bindings.bind_path(*variable, *edges);
                }
            }
            let mut row = column_row(columns, &match_bindings, self.ctx);
            // A row with no number of matches counts as one too, but reading the number is an error
            // in strict mode.
            if let (Some(group), true) = (&of.group, STRICT) {
                row.insert(&group.matches, Value::from(1));
            }
            Value::from(row)
        })
    }
}

/// The row of `columns` where the match binds `bindings`.
fn column_row(
    columns: &[(String, Box<dyn EvalExpr>)],
    bindings: &MatchBindings<'_, '_>,
    ctx: &dyn EvalContext,
) -> Tuple {
    let mut row = Tuple::new();
    for (name, expr) in columns {
        let value = expr.evaluate(bindings, ctx);
        // A MISSING value leaves its attribute out, as in SELECT.
        if !matches!(value.as_ref(), Value::Missing) {
            row.insert(name, value.into_owned());
        }
    }
    row
}

/// The number of rows of a match with this pattern.
struct Count<'a>(&'a PathPatternMatch<StringGraphTypes>);

impl MatchRun for Count<'_> {
    type Output = Option<usize>;

    fn run<S: GraphStore>(
        self,
        _: MatchGraph<'_>,
        evaluator: &MatchEvaluator<'_, '_, '_, S>,
    ) -> Option<usize> {
        evaluator.count_rows(self.0)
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
        let rows = Rows {
            of: self,
            bindings,
            ctx,
        };
        let rows = self.with_graph(bindings, ctx, rows);
        Cow::Owned(rows.unwrap_or_else(|value| value))
    }
}

impl<const STRICT: bool> CountRows for BoundGraphMatch<STRICT> {
    fn count_rows<'a, 'c>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> RowCount
    where
        'c: 'a,
    {
        match self.with_graph(bindings, ctx, Count(&self.pattern)) {
            Ok(Some(rows)) => RowCount::Rows(rows),
            // Matching stopped, and recorded why.
            Ok(None) => RowCount::Value(Value::Missing),
            Err(value) => RowCount::Value(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::eval::expr::{
        BindEvalExpr, EvalGlobalVarRef, EvalGraphMatch, EvalLocalVarRef, EvalPath,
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
        let eval = EvalGraphMatch::new(matcher, vec![])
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
        // so `x.p` is MISSING and the column is left out. STRICT mode also reports an error,
        // as for any path step that finds no value. It reports only one, though both matches
        // fail.
        fn run<const STRICT: bool>() {
            let matcher = NodeMatch {
                binder: BindSpec("x".to_string()),
                spec: NodeFilter::labeled("a".to_string()),
            };
            let property = EvalPath {
                expr: Box::new(EvalLocalVarRef {
                    name: BindingsName::CaseInsensitive("x".to_string().into()),
                }),
                components: vec![EvalPathComponent::Key(BindingsName::CaseInsensitive(
                    "p".to_string().into(),
                ))],
            }
            .bind::<STRICT>(vec![])
            .expect("path bind");
            let eval = EvalGraphMatch::with_columns(
                matcher.into(),
                vec![],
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
            assert_eq!(ctx.errors().len(), usize::from(STRICT), "strict: {STRICT}");
        }
        run::<false>();
        run::<true>();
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
