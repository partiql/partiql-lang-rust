//! The [`GraphHost`] of `partiql-eval`: the WHERE clauses of a pattern are [`EvalExpr`]s, and the
//! budget is the query's [`GraphWork`].

use crate::error::EvaluationError;
use crate::eval::expr::EvalExpr;
use crate::eval::graph::binding::{MatchBindings, MatchGraph, StoreMatch};
use crate::eval::graph::kernel::{self, ProvenKernels};
use crate::eval::graph::seed::{
    QuietContext, SeedHint, SeedIndexes, SeedMemo, SeedRead, SeedValue,
};
use crate::eval::{EvalContext, GraphWork};
use partiql_graph::kernel::Operable;
use partiql_graph::{FilterId, GraphHost};
use partiql_graph_store::{Elem, StoreError, StoreKey};
use partiql_value::datum::RefTupleView;
use partiql_value::{BindingsName, ElemKey, GNodeId, SimpleGraph, Value};
use rustc_hash::FxHashMap;
use std::cell::{Cell, RefCell};
use std::fmt::{Debug, Formatter};
use std::ops::ControlFlow;
use std::rc::Rc;

/// The node WHERE clauses of a match whose result at a node can be kept, by [`FilterId`]: each
/// reads only element variables and does no work, so with only one node bound its result and
/// its errors depend on nothing but the node. Each holds the variables it reads.
#[derive(Debug, Default)]
pub(crate) struct NodeWheres(Box<[Option<Box<[BindingsName<'static>]>>]>);

impl NodeWheres {
    /// The table of a match with `filters` WHERE expressions, of which `kept` can be kept.
    pub(crate) fn new(filters: usize, kept: Vec<(FilterId, Vec<BindingsName<'static>>)>) -> Self {
        let mut table = vec![None; filters];
        for (id, reads) in kept {
            if let Some(slot) = table.get_mut(id.0 as usize) {
                *slot = Some(reads.into_boxed_slice());
            }
        }
        NodeWheres(table.into_boxed_slice())
    }

    /// Whether `id`'s result can be kept when only `variable` is bound: it reads no other
    /// variable.
    fn keeps(&self, id: FilterId, variable: &str) -> bool {
        self.0
            .get(id.0 as usize)
            .and_then(Option::as_ref)
            .is_some_and(|reads| reads.iter().all(|r| r.matcher().matches(variable)))
    }
}

/// What a node WHERE gave at a node, kept for the rest of one evaluation of a match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    /// Not tested yet.
    Unknown,
    True,
    False,
    /// It records an error at this node, so it is evaluated at every test.
    Errors,
}

/// Two bits per node: `known` and `value`. `Errors` is a value with no `known`.
#[derive(Debug)]
struct NodeBits {
    known: Box<[u64]>,
    value: Box<[u64]>,
}

impl NodeBits {
    fn new(nodes: usize) -> Self {
        let words = nodes.div_ceil(64);
        NodeBits {
            known: vec![0; words].into_boxed_slice(),
            value: vec![0; words].into_boxed_slice(),
        }
    }

    fn get(&self, node: usize) -> Kept {
        let (word, bit) = (node / 64, 1u64 << (node % 64));
        let known = self.known.get(word).is_some_and(|w| w & bit != 0);
        let value = self.value.get(word).is_some_and(|w| w & bit != 0);
        match (known, value) {
            (false, false) => Kept::Unknown,
            (true, true) => Kept::True,
            (true, false) => Kept::False,
            (false, true) => Kept::Errors,
        }
    }

    fn set(&mut self, node: usize, kept: Kept) {
        let (word, bit) = (node / 64, 1u64 << (node % 64));
        let (known, value) = match kept {
            Kept::Unknown => (false, false),
            Kept::True => (true, true),
            Kept::False => (true, false),
            Kept::Errors => (false, true),
        };
        if let (Some(k), Some(v)) = (self.known.get_mut(word), self.value.get_mut(word)) {
            *k = if known { *k | bit } else { *k & !bit };
            *v = if value { *v | bit } else { *v & !bit };
        }
    }
}

/// The results of one kept node WHERE at the nodes tested so far. It starts as a map of the
/// nodes tested, so a match that reaches a few nodes, such as a seeded one run once per row of
/// the enclosing query, pays for those nodes only. Once it holds one entry per 32 nodes of the
/// graph it becomes two bits per node, whose size the tests already made have paid for.
#[derive(Debug)]
enum KeptTable {
    Sparse(FxHashMap<u64, Kept>),
    Dense(NodeBits),
}

impl KeptTable {
    fn get(&self, node: u64) -> Kept {
        match self {
            KeptTable::Sparse(map) => map.get(&node).copied().unwrap_or(Kept::Unknown),
            KeptTable::Dense(bits) => bits.get(node as usize),
        }
    }

    /// Keeps `kept` for `node` of a graph whose nodes are 0 up to `nodes`. The keys of a store
    /// have no such range: `nodes` is then `None`, and the table stays a map.
    fn set(&mut self, node: u64, kept: Kept, nodes: Option<usize>) {
        if let KeptTable::Sparse(map) = self {
            let Some(nodes) = nodes.filter(|nodes| map.len() >= (nodes / 32).max(64)) else {
                map.insert(node, kept);
                return;
            };
            let mut bits = NodeBits::new(nodes);
            for (n, k) in map.drain() {
                bits.set(n as usize, k);
            }
            *self = KeptTable::Dense(bits);
        }
        if let KeptTable::Dense(bits) = self {
            bits.set(node as usize, kept);
        }
    }
}

/// The results of the kept node WHERE clauses of one evaluation of a match, per node, by
/// [`FilterId`]. Each table is made the first time its WHERE is tested.
#[derive(Debug, Default)]
pub(crate) struct KeptTests(RefCell<Vec<Option<KeptTable>>>);

/// The graph of a match, as its host holds it.
#[derive(Clone, Copy)]
pub(crate) enum HostGraph<'a> {
    Value(&'a Rc<SimpleGraph>),
    Store(&'a StoreMatch<'a>),
}

impl<'a> HostGraph<'a> {
    pub(crate) fn bindings(self) -> MatchGraph<'a> {
        match self {
            HostGraph::Value(graph) => MatchGraph::Value(graph),
            HostGraph::Store(store) => MatchGraph::Store(store),
        }
    }
}

/// One evaluation of a graph match: its graph, its WHERE clauses by [`FilterId`], and the row
/// and context it is evaluated in.
pub(crate) struct EvalHost<'a, 'o> {
    pub(crate) graph: HostGraph<'a>,
    /// The variables the pattern declares.
    pub(crate) declared: &'a [String],
    /// The expressions of the pattern's WHERE clauses; a [`FilterId`] is an index into it.
    pub(crate) filters: &'a [Box<dyn EvalExpr>],
    /// The row of the enclosing query, which the pattern's WHERE clauses can read.
    pub(crate) outer: &'o dyn RefTupleView<'o, Value>,
    pub(crate) ctx: &'a dyn EvalContext,
    /// The WHERE clauses that can seed a path's head. The graph value keeps the indexes that
    /// answer them.
    pub(crate) seeds: &'a [SeedHint],
    /// The plan's handle on each seed's index, in the order of `seeds`.
    pub(crate) seed_memos: &'a [SeedMemo],
    /// Whether the match runs in strict mode, where a MISSING read makes a seed index not exact.
    pub(crate) strict: bool,
    /// The node WHERE clauses whose results can be kept.
    pub(crate) node_wheres: &'a NodeWheres,
    /// Their results so far.
    pub(crate) kept: KeptTests,
    /// The node WHERE expressions whose kernel is proven over this graph, by [`FilterId`].
    pub(crate) proven: Rc<ProvenKernels>,
}

impl EvalHost<'_, '_> {
    /// Evaluates WHERE `id` with `bindings`, recording its errors in `ctx`: whether it is
    /// `TRUE`.
    fn test(&self, id: FilterId, bindings: &MatchBindings<'_, '_>, ctx: &dyn EvalContext) -> bool {
        let Some(expr) = self.filters.get(id.0 as usize) else {
            ctx.add_error(EvaluationError::IllegalState(format!(
                "invalid graph pattern plan: WHERE {} is not in the plan",
                id.0
            )));
            return false;
        };
        matches!(expr.evaluate(bindings, ctx).as_ref(), Value::Boolean(true))
    }

    /// What kept WHERE `id` gives at `node`, bound to `variable`, from its table or by testing
    /// it once in a context that notes errors. `None` when it records an error at `node`, or
    /// when the context already holds an error; nothing is recorded then, and the caller
    /// evaluates it as usual.
    ///
    /// Results are kept and read only while the context holds no error, because an expression
    /// can read that: in strict mode, an operator whose context holds an error gives MISSING.
    /// So a result kept before the first error is not the one the WHERE gives after it.
    fn kept_test(&self, id: FilterId, variable: &str, node: u64) -> Option<bool> {
        if self.ctx.has_errors() {
            return None;
        }
        // A proven kernel gives what the WHERE gives, with no error, while the context holds
        // none.
        if let (Some(Some(kernel)), HostGraph::Value(graph), Some(node)) = (
            self.proven.get(id.0 as usize),
            self.graph,
            GNodeId::from_u64(node),
        ) {
            if let Some(result) = kernel.test(&**graph, node) {
                return Some(result);
            }
        }
        let known = {
            let tables = self.kept.0.borrow();
            tables
                .get(id.0 as usize)
                .and_then(Option::as_ref)
                .map_or(Kept::Unknown, |table| table.get(node))
        };
        match known {
            Kept::True => return Some(true),
            Kept::False => return Some(false),
            Kept::Errors => return None,
            Kept::Unknown => {}
        }
        let quiet = QuietContext {
            inner: self.ctx,
            noted: Cell::new(false),
        };
        let mut bindings = MatchBindings::new(self.graph.bindings(), self.declared, self.outer);
        bindings.bind(variable, ElemKey::Node(node));
        let result = self.test(id, &bindings, &quiet);
        let kept = match (quiet.noted.get(), result) {
            (true, _) => Kept::Errors,
            (false, true) => Kept::True,
            (false, false) => Kept::False,
        };
        let mut tables = self.kept.0.borrow_mut();
        let id = id.0 as usize;
        if tables.len() <= id {
            tables.resize_with(id + 1, || None);
        }
        let nodes = match self.graph {
            HostGraph::Value(graph) => Some(graph.topology().node_count()),
            HostGraph::Store(_) => None,
        };
        tables[id]
            .get_or_insert_with(|| KeptTable::Sparse(FxHashMap::default()))
            .set(node, kept, nodes);
        (kept != Kept::Errors).then_some(result)
    }
}

impl Debug for EvalHost<'_, '_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvalHost")
            .field("declared", &self.declared)
            .field("filters", &self.filters.len())
            .finish_non_exhaustive()
    }
}

impl GraphHost for EvalHost<'_, '_> {
    fn declared_variables(&self) -> usize {
        self.declared.len()
    }

    fn max_graph_bindings(&self) -> usize {
        self.ctx.max_graph_bindings()
    }

    fn graph_work(&self) -> Option<&GraphWork> {
        self.ctx.graph_work()
    }

    fn filter(
        &self,
        filters: &[FilterId],
        singles: &[(&str, ElemKey)],
        groups: &[(&str, &[ElemKey])],
    ) -> bool {
        // A node bound alone: a WHERE that reads only it gives what it gave at the node
        // before, if it recorded no error there.
        let node = match (singles, groups) {
            ([(name, ElemKey::Node(node))], []) => Some((*name, *node)),
            _ => None,
        };
        // The bindings are built only for a WHERE that is evaluated, so a test answered from
        // the table builds none.
        let mut bindings = None;
        filters.iter().all(|id| {
            if let Some((name, node)) = node {
                if self.node_wheres.keeps(*id, name) {
                    if let Some(result) = self.kept_test(*id, name, node) {
                        return result;
                    }
                }
            }
            let bindings = bindings.get_or_insert_with(|| {
                let mut bindings =
                    MatchBindings::new(self.graph.bindings(), self.declared, self.outer);
                for (name, element) in singles {
                    bindings.bind(name, *element);
                }
                for (name, list) in groups {
                    bindings.bind_group(name, list);
                }
                bindings
            });
            self.test(*id, bindings, self.ctx)
        })
    }

    fn failed(&self) -> bool {
        matches!(self.graph, HostGraph::Store(store) if store.failed())
    }

    fn property(&self, element: ElemKey, key: &BindingsName<'_>) -> Option<Operable<'_>> {
        let HostGraph::Value(graph) = self.graph else {
            return None;
        };
        // In strict mode an operator gives MISSING once the context holds an error.
        if self.ctx.has_errors() {
            return None;
        }
        // A step that finds no value is an error in strict mode.
        let absent = (!self.strict).then_some(Operable::Absent);
        let Some(Value::Tuple(tuple)) = graph.payload(Elem::from_key(element)?) else {
            return absent;
        };
        match tuple.attr_position(key).and_then(|at| tuple.value_at(at)) {
            Some(Value::Integer(i)) => Some(Operable::Int(*i)),
            Some(Value::String(s)) => Some(Operable::Str(s)),
            Some(Value::Null) => Some(Operable::Absent),
            Some(_) => None,
            None => absent,
        }
    }

    fn node_where(&self, variable: &str, filters: &[FilterId], node: u64) -> Option<bool> {
        for id in filters {
            if !self.node_wheres.keeps(*id, variable) {
                return None;
            }
        }
        // In order, stopping at the first that is not true, as `filter` does.
        for id in filters {
            if !self.kept_test(*id, variable, node)? {
                return Some(false);
            }
        }
        Some(true)
    }

    fn proven_where(
        &self,
        variable: &str,
        filters: &[FilterId],
    ) -> Option<impl Fn(u64) -> Option<bool>> {
        let HostGraph::Value(graph) = self.graph else {
            return None;
        };
        if self.ctx.has_errors()
            || !filters
                .iter()
                .all(|id| self.node_wheres.keeps(*id, variable))
        {
            return None;
        }
        kernel::proven_where(&self.proven, &**graph, filters)
    }

    fn seed(&self, variable: &str, filter: FilterId) -> Option<Vec<u64>> {
        let HostGraph::Value(graph) = self.graph else {
            return None;
        };
        let at = self.seeds.iter().position(|hint| hint.filter == filter)?;
        let hint = &self.seeds[at];
        if !hint.reads(variable) {
            return None;
        }
        let memo = self.seed_memos.get(at);
        // The plan's handle gives a final answer over this graph value with no lock.
        let index = match memo.and_then(|m| m.get(graph)) {
            Some(index) => index?,
            None => {
                // The read is evaluated as the scan evaluates the WHERE: with only the head
                // bound.
                let answer = SeedIndexes::answer(&**graph, &hint.read, self.strict, |node| {
                    let quiet = QuietContext {
                        inner: self.ctx,
                        noted: Cell::new(false),
                    };
                    let mut bindings =
                        MatchBindings::new(self.graph.bindings(), self.declared, self.outer);
                    bindings.bind(variable, ElemKey::Node(node.to_u64()));
                    let value = hint.expr.evaluate(&bindings, &quiet);
                    match quiet.noted.get() {
                        true => SeedValue::Inexact,
                        false => SeedValue::of(&value),
                    }
                });
                if let Some(memo) = memo {
                    memo.set(graph, &answer);
                }
                answer.index()?
            }
        };
        index
            .lookup(&hint.key)
            .map(|nodes| nodes.iter().map(|n| n.to_u64()).collect())
    }

    /// Only in permissive mode: a strict read of a property that a node does not have is an
    /// error, which the scan reports.
    fn store_seed(
        &self,
        variable: &str,
        filter: FilterId,
        each: &mut dyn FnMut(u64) -> ControlFlow<()>,
    ) -> Option<Result<(), StoreError>> {
        let HostGraph::Store(store) = self.graph else {
            return None;
        };
        let hint = self.seeds.iter().find(|hint| hint.filter == filter)?;
        match &hint.read {
            SeedRead::Property(name) if !self.strict && hint.reads(variable) => {
                store.reader.seed(name, &hint.key, each)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::{BasicContext, MapBindings};
    use partiql_catalog::context::SystemContext;
    use partiql_value::datum::DatumTupleRef;
    use partiql_value::{DateTime, GraphBuilder, Tuple};
    use std::borrow::Cow;

    #[test]
    fn a_where_the_plan_does_not_have_is_false_with_an_error() {
        let graph = Rc::new(
            GraphBuilder::new()
                .node("n", Vec::<String>::new(), None)
                .build()
                .expect("graph"),
        );
        let outer = Tuple::new();
        let outer = DatumTupleRef::Tuple(&outer);
        let ctx = BasicContext::new(
            MapBindings::default(),
            SystemContext {
                now: DateTime::from_system_now_utc(),
            },
        );
        let declared = vec!["x".to_string()];
        let host = EvalHost {
            graph: HostGraph::Value(&graph),
            declared: &declared,
            filters: &[],
            outer: &outer,
            ctx: &ctx,
            seeds: &[],
            seed_memos: &[],
            strict: false,
            node_wheres: &NodeWheres::default(),
            kept: KeptTests::default(),
            proven: Rc::default(),
        };
        let x = [("x", ElemKey::Node(0))];
        assert!(!host.filter(&[FilterId(0)], &x, &[]));
        let errors: Vec<String> = ctx.errors().iter().map(|e| e.to_string()).collect();
        assert_eq!(
            errors,
            ["Illegal State: invalid graph pattern plan: WHERE 0 is not in the plan"]
        );
        // No filter at all is true.
        assert!(host.filter(&[], &x, &[]));
    }

    /// A WHERE that counts its evaluations: true at even nodes, and an error at node 3.
    #[derive(Debug)]
    struct Counted(Rc<Cell<usize>>);

    impl EvalExpr for Counted {
        fn evaluate<'a, 'c, 'o>(
            &'a self,
            bindings: &'a dyn RefTupleView<'a, Value>,
            ctx: &'c dyn EvalContext,
        ) -> Cow<'o, Value>
        where
            'c: 'a,
            'a: 'o,
        {
            let _ = bindings;
            self.0.set(self.0.get() + 1);
            let index = NODE.with(Cell::get);
            if index == 3 {
                ctx.add_error(EvaluationError::IllegalState("node 3".into()));
                return Cow::Owned(Value::Missing);
            }
            Cow::Owned(Value::Boolean(index.is_multiple_of(2)))
        }
    }

    thread_local! {
        /// The node the test is about to ask about; the expression reads it, not its binding.
        static NODE: Cell<usize> = const { Cell::new(0) };
    }

    #[test]
    fn a_kept_node_where_is_evaluated_once_per_node_until_an_error() {
        let mut g = GraphBuilder::new();
        for i in 0..5 {
            g = g.node(format!("n{i}"), Vec::<String>::new(), None);
        }
        let graph = Rc::new(g.build().expect("graph"));
        let outer = Tuple::new();
        let outer = DatumTupleRef::Tuple(&outer);
        let ctx = BasicContext::new(
            MapBindings::default(),
            SystemContext {
                now: DateTime::from_system_now_utc(),
            },
        );
        let calls = Rc::new(Cell::new(0));
        let filters: Vec<Box<dyn EvalExpr>> = vec![Box::new(Counted(calls.clone()))];
        let declared = vec!["x".to_string()];
        let kept = vec![(FilterId(0), vec![BindingsName::CaseSensitive("x".into())])];
        let node_wheres = NodeWheres::new(1, kept);
        let host = EvalHost {
            graph: HostGraph::Value(&graph),
            declared: &declared,
            filters: &filters,
            outer: &outer,
            ctx: &ctx,
            seeds: &[],
            seed_memos: &[],
            strict: false,
            node_wheres: &node_wheres,
            kept: KeptTests::default(),
            proven: Rc::default(),
        };
        let ask = |node: u32, name: &str| {
            NODE.with(|n| n.set(node as usize));
            host.filter(
                &[FilterId(0)],
                &[(name, ElemKey::Node(u64::from(node)))],
                &[],
            )
        };
        let once = |node: u32, name: &str| {
            NODE.with(|n| n.set(node as usize));
            host.node_where(name, &[FilterId(0)], u64::from(node))
        };
        // Each node is evaluated once, however often it is tested.
        for _ in 0..3 {
            assert!(ask(0, "x"));
            assert!(!ask(1, "x"));
        }
        assert_eq!(calls.get(), 2);
        assert_eq!(once(2, "x"), Some(true));
        assert_eq!(calls.get(), 3);
        // Another variable is not the one the WHERE reads, so nothing is kept for it.
        assert_eq!(once(0, "y"), None);
        assert!(ask(0, "y"));
        assert_eq!(calls.get(), 4);
        // At node 3 it records an error: `node_where` records nothing, and `filter` evaluates
        // it at every test, recording the error each time.
        assert_eq!(once(3, "x"), None);
        assert!(!ctx.has_errors());
        assert!(!ask(3, "x"));
        assert!(ctx.has_errors());
        // Once the context holds an error, no kept result is read: every test evaluates.
        let before = calls.get();
        assert!(ask(0, "x"));
        assert!(!ask(3, "x"));
        assert_eq!(calls.get(), before + 2);
        assert_eq!(once(0, "x"), None);
        // `errors` takes the errors: node 3 recorded its error at both of its tests.
        assert_eq!(ctx.errors().len(), 2);
    }

    #[test]
    fn a_kept_table_starts_sparse_and_keeps_every_result_when_it_grows() {
        let nodes = 10_000;
        let mut table = KeptTable::Sparse(FxHashMap::default());
        let kinds = [Kept::True, Kept::False, Kept::Errors];
        for n in 0..400 {
            table.set(n * 7, kinds[(n % 3) as usize], Some(nodes));
            if n < 312 {
                assert!(matches!(table, KeptTable::Sparse(_)), "dense at {n}");
            }
        }
        assert!(matches!(table, KeptTable::Dense(_)));
        for n in 0..400 {
            assert_eq!(table.get(n * 7), kinds[(n % 3) as usize], "node {}", n * 7);
        }
        assert_eq!(table.get(1), Kept::Unknown);
    }
}
