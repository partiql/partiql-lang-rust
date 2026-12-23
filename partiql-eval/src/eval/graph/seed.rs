//! Seed indexes for the head of a path.
//!
//! A head whose only WHERE is one equality between a read of the head's own variable and an
//! integer or string literal, as in `(a WHERE a.id = 5)` or `(a WHERE ELEMENT_ID(a) = 'n5')`,
//! need not test every node. The second such head over a graph value, in any plan, evaluates
//! the read once per node, in a context that notes errors instead of recording them, and keeps
//! the nodes by the value read. Later heads look the literal up. The indexes are kept with the
//! graph value ([`SimpleGraph::derived`]), so a new plan over the same graph uses them.
//!
//! The index is used only when it is exact: every read gave NULL, MISSING (in permissive mode
//! only) or a value of the literal's kind, and none raised an error. Then the WHERE is true
//! exactly for the nodes whose value equals the literal, and raises no error for the others.
//! Otherwise the head scans every node, and records the errors the scan records. The engine
//! charges the scan's work either way ([`partiql_graph::GraphHost::seed`]).

use crate::error::EvaluationError;
use crate::eval::expr::EvalExpr;
use crate::eval::{EvalContext, GraphWork};
use delegate::delegate;
use partiql_catalog::context::{Bindings, SessionContext, SystemContext};
use partiql_graph::FilterId;
use partiql_value::{BindingsName, GNodeId, SimpleGraph, Value};
use rustc_hash::FxHashMap;
use std::any::Any;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::fmt::{Debug, Formatter};
use std::hash::{Hash, Hasher};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex, PoisonError, Weak as ArcWeak};
use unicase::UniCase;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// How many seed indexes this thread built, exact or not.
    static BUILDS: Cell<usize> = const { Cell::new(0) };
}

/// How many seed indexes this thread built, exact or not.
#[cfg(feature = "test-support")]
pub(crate) fn builds() -> usize {
    BUILDS.with(Cell::get)
}

fn count_build() {
    #[cfg(any(test, feature = "test-support"))]
    BUILDS.with(|b| b.set(b.get() + 1));
}

/// A literal a seed looks up: an integer or a string. Only these are kept, because equal
/// decimals, floats and integers would need PartiQL's numeric equality in the key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum SeedKey {
    Int(i64),
    Str(String),
}

impl SeedKey {
    /// The key of a value read from a node, if it is an integer or a string.
    fn of(value: Value) -> Option<SeedKey> {
        match value {
            Value::Integer(i) => Some(SeedKey::Int(i)),
            Value::String(s) => Some(SeedKey::Str(*s)),
            _ => None,
        }
    }

    fn kind(&self) -> KeyKind {
        match self {
            SeedKey::Int(_) => KeyKind::Int,
            SeedKey::Str(_) => KeyKind::Str,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyKind {
    Int,
    Str,
}

/// What a seed reads from the head's node. Seeds with the same read share one index.
///
/// Two reads are equal when they read the same values: a case-insensitive name equals another
/// that folds to the same case, as name lookup compares them, so `a.NAME` and `a.name` share
/// one index. A case-sensitive name equals only the same name read case-sensitively.
#[derive(Debug, Clone)]
pub(crate) enum SeedRead {
    /// `v.key`.
    Property(BindingsName<'static>),
    /// `ELEMENT_ID(v)`.
    ElementId,
}

impl SeedRead {
    /// Whether a slot may keep this read: its name is at most [`MAX_SEED_NAME_SIZE`] bytes.
    fn fits(&self) -> bool {
        match self {
            SeedRead::ElementId => true,
            SeedRead::Property(BindingsName::CaseSensitive(name))
            | SeedRead::Property(BindingsName::CaseInsensitive(name)) => {
                name.len() <= MAX_SEED_NAME_SIZE
            }
            SeedRead::Property(_) => false,
        }
    }
}

impl PartialEq for SeedRead {
    fn eq(&self, other: &Self) -> bool {
        use BindingsName::{CaseInsensitive, CaseSensitive};
        match (self, other) {
            (SeedRead::ElementId, SeedRead::ElementId) => true,
            (SeedRead::Property(CaseSensitive(a)), SeedRead::Property(CaseSensitive(b))) => a == b,
            (SeedRead::Property(CaseInsensitive(a)), SeedRead::Property(CaseInsensitive(b))) => {
                UniCase::new(a.as_ref()) == UniCase::new(b.as_ref())
            }
            (SeedRead::Property(a), SeedRead::Property(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for SeedRead {}

impl Hash for SeedRead {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            SeedRead::ElementId => 0u8.hash(state),
            SeedRead::Property(BindingsName::CaseSensitive(name)) => {
                1u8.hash(state);
                name.hash(state);
            }
            SeedRead::Property(BindingsName::CaseInsensitive(name)) => {
                2u8.hash(state);
                UniCase::new(name.as_ref()).hash(state);
            }
            SeedRead::Property(name) => {
                3u8.hash(state);
                name.hash(state);
            }
        }
    }
}

/// The seed one WHERE allows: `filter` is `var`'s `read` equal to `key`.
pub(crate) struct SeedHint {
    pub(crate) filter: FilterId,
    pub(crate) var: BindingsName<'static>,
    pub(crate) read: SeedRead,
    /// The planned read, which the index evaluates once per node.
    pub(crate) expr: Box<dyn EvalExpr>,
    pub(crate) key: SeedKey,
}

impl SeedHint {
    /// Whether the hint reads `variable`, the head's name as the pattern declares it.
    pub(crate) fn reads(&self, variable: &str) -> bool {
        self.var.matcher().matches(variable)
    }
}

impl Debug for SeedHint {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SeedHint")
            .field("filter", &self.filter)
            .field("var", &self.var)
            .field("read", &self.read)
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// The nodes of one graph by the value one read gives.
#[derive(Debug)]
pub(crate) struct SeedIndex {
    /// The kind of every value read, or `None` when every read gave NULL or MISSING.
    kind: Option<KeyKind>,
    nodes: FxHashMap<SeedKey, Vec<GNodeId>>,
}

impl SeedIndex {
    /// The nodes whose read equals `key`, in node order, or `None` when the index does not
    /// answer a key of that kind exactly.
    pub(crate) fn lookup(&self, key: &SeedKey) -> Option<&[GNodeId]> {
        if self.kind.is_some_and(|kind| kind != key.kind()) {
            return None;
        }
        Some(self.nodes.get(key).map_or(&[], Vec::as_slice))
    }

    /// The index of `read_node` over the graph's `nodes`, or `None` when it is not exact. A
    /// read that raises an error, or gives MISSING in strict mode, or a value that is neither
    /// an integer nor a string, or values of both kinds, make it not exact.
    fn build(
        nodes: impl Iterator<Item = GNodeId>,
        strict: bool,
        ctx: &dyn EvalContext,
        read_node: impl Fn(GNodeId, &dyn EvalContext) -> Value,
    ) -> Option<SeedIndex> {
        count_build();
        let quiet = QuietContext {
            inner: ctx,
            noted: Cell::new(false),
        };
        let mut index = SeedIndex {
            kind: None,
            nodes: FxHashMap::default(),
        };
        for node in nodes {
            let value = read_node(node, &quiet);
            if quiet.noted.get() {
                return None;
            }
            match value {
                Value::Null => {}
                Value::Missing if !strict => {}
                value => {
                    let key = SeedKey::of(value)?;
                    if *index.kind.get_or_insert(key.kind()) != key.kind() {
                        return None;
                    }
                    index.nodes.entry(key).or_default().push(node);
                }
            }
        }
        Some(index)
    }
}

/// The most reads whose indexes one graph value keeps in one mode. A read past it scans, and
/// keeps nothing. Each index holds at most one entry per node, so a graph value keeps at most
/// this many node-sized indexes per mode, freed with the value.
pub(crate) const MAX_SEED_READS: usize = 16;

/// The longest property name, in bytes, whose index a graph value keeps. A read of a longer
/// name scans and takes no slot, so a slot never holds a copy of a very long name.
pub(crate) const MAX_SEED_NAME_SIZE: usize = 1024;

/// The seed indexes of one graph value, by mode and read. They are kept with the graph value
/// ([`SimpleGraph::derived`]), so each index is built at most once per graph value, read and
/// mode, and every plan over the value shares it. A graph never changes, and a read is
/// evaluated with only the head bound, so an index does not depend on the plan that built it.
///
/// The first head that asks for a read over a graph gets no index and scans, and the second
/// builds it. Building costs about one scan, so a graph that is matched once pays nothing
/// extra. At most [`MAX_SEED_READS`] reads per mode get a slot, asked or built.
#[derive(Default)]
pub(crate) struct SeedIndexes {
    slots: Mutex<ModeSlots>,
}

/// The slots of each mode. A MISSING read makes an index not exact in strict mode only, so
/// the two modes do not share indexes.
#[derive(Default)]
struct ModeSlots {
    permissive: FxHashMap<SeedRead, SeedSlot>,
    strict: FxHashMap<SeedRead, SeedSlot>,
}

impl ModeSlots {
    fn of(&mut self, strict: bool) -> &mut FxHashMap<SeedRead, SeedSlot> {
        if strict {
            &mut self.strict
        } else {
            &mut self.permissive
        }
    }
}

/// The index of one read over one graph.
#[derive(Debug)]
enum SeedSlot {
    /// Asked for once; the next ask builds it.
    Asked,
    /// Built: `None` when the index is not exact.
    Built(Option<Arc<SeedIndex>>),
}

impl SeedIndexes {
    /// The index of `hint`'s read over `graph`, built the second time it is asked for, or
    /// `None` to scan, and whether that answer is final for this graph value: a built index,
    /// exact or not, or a read past [`MAX_SEED_READS`] or with a name longer than
    /// [`MAX_SEED_NAME_SIZE`]. A first ask is not final, since the
    /// next one builds the index. `read_node` evaluates the read for one node.
    pub(crate) fn answer(
        graph: &SimpleGraph,
        hint: &SeedHint,
        strict: bool,
        ctx: &dyn EvalContext,
        read_node: impl Fn(GNodeId, &dyn EvalContext) -> Value,
    ) -> SeedAnswer {
        let indexes = graph.derived::<SeedIndexes>();
        {
            let mut slots = indexes.slots.lock().unwrap_or_else(PoisonError::into_inner);
            let slots = slots.of(strict);
            match slots.get(&hint.read) {
                None if slots.len() >= MAX_SEED_READS || !hint.read.fits() => {
                    return SeedAnswer::Final(None)
                }
                None => {
                    slots.insert(hint.read.clone(), SeedSlot::Asked);
                    return SeedAnswer::Scan;
                }
                Some(SeedSlot::Built(index)) => return SeedAnswer::Final(index.clone()),
                Some(SeedSlot::Asked) => {}
            }
        }
        // Built with the lock released, since the read is a PartiQL expression.
        let index =
            SeedIndex::build(graph.topology().nodes(), strict, ctx, read_node).map(Arc::new);
        let mut slots = indexes.slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots
            .of(strict)
            .insert(hint.read.clone(), SeedSlot::Built(index.clone()));
        SeedAnswer::Final(index)
    }
}

/// What [`SeedIndexes::answer`] gives.
#[derive(Debug)]
pub(crate) enum SeedAnswer {
    /// Scan this time; a later ask may get an index.
    Scan,
    /// The index for good, or `None` to scan for good: an index that is not exact, or a read
    /// past [`MAX_SEED_READS`] or [`MAX_SEED_NAME_SIZE`].
    Final(Option<Arc<SeedIndex>>),
}

impl SeedAnswer {
    /// The index to use, or `None` to scan.
    pub(crate) fn index(self) -> Option<Arc<SeedIndex>> {
        match self {
            SeedAnswer::Scan => None,
            SeedAnswer::Final(index) => index,
        }
    }
}

/// A plan's handle on the final seed answer of one of its hints over the graph value it last
/// saw: the exact index, held weakly, or "scan", for an index that is not exact or a read past
/// [`MAX_SEED_READS`]. A seed ask over the same graph value then takes no lock. It is
/// plan-local, as the plan itself is, and keeps neither the graph value nor the index alive.
///
/// The `Weak<SimpleGraph>` keeps the `Rc` allocation, though not the graph value, so no other
/// graph value can take its address while the memo holds it. That is what makes the pointer
/// comparison in [`Self::get`] sound; do not replace the handle with a raw pointer or an
/// address.
#[derive(Debug, Default)]
pub(crate) struct SeedMemo {
    last: RefCell<Option<(Weak<SimpleGraph>, Memo)>>,
}

#[derive(Debug)]
enum Memo {
    Index(ArcWeak<SeedIndex>),
    Scan,
}

impl SeedMemo {
    /// The final answer this memo holds for `graph`: `Some(Some(index))`, `Some(None)` to scan,
    /// or `None` when it holds nothing for `graph` and the caller must ask.
    pub(crate) fn get(&self, graph: &Rc<SimpleGraph>) -> Option<Option<Arc<SeedIndex>>> {
        let last = self.last.borrow();
        let (weak_graph, memo) = last.as_ref()?;
        if !std::ptr::eq(weak_graph.as_ptr(), Rc::as_ptr(graph)) {
            return None;
        }
        match memo {
            Memo::Index(index) => index.upgrade().map(Some),
            Memo::Scan => Some(None),
        }
    }

    /// Notes `answer` for `graph`, when it is final.
    pub(crate) fn set(&self, graph: &Rc<SimpleGraph>, answer: &SeedAnswer) {
        let memo = match answer {
            SeedAnswer::Scan => return,
            SeedAnswer::Final(Some(index)) => Memo::Index(Arc::downgrade(index)),
            SeedAnswer::Final(None) => Memo::Scan,
        };
        *self.last.borrow_mut() = Some((Rc::downgrade(graph), memo));
    }
}

/// A context that notes that an error was raised instead of recording it, for building an
/// index or testing a node WHERE once. Everything else is the context it wraps.
pub(crate) struct QuietContext<'c> {
    pub(crate) inner: &'c dyn EvalContext,
    pub(crate) noted: Cell<bool>,
}

impl Debug for QuietContext<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuietContext")
            .field("noted", &self.noted.get())
            .finish_non_exhaustive()
    }
}

impl SessionContext for QuietContext<'_> {
    delegate! {
        to self.inner {
            fn system_context(&self) -> &SystemContext;
            fn user_context(&self, name: &str) -> Option<&dyn Any>;
        }
    }
}

impl Bindings<Value> for QuietContext<'_> {
    fn get<'a>(&'a self, name: &BindingsName<'_>) -> Option<Cow<'a, Value>> {
        self.inner.get(name)
    }
}

impl EvalContext for QuietContext<'_> {
    fn add_error(&self, _error: EvaluationError) {
        self.noted.set(true);
    }

    fn has_errors(&self) -> bool {
        self.noted.get() || self.inner.has_errors()
    }

    /// The errors of the context it wraps. A noted error is not kept.
    fn errors(&self) -> Vec<EvaluationError> {
        self.inner.errors()
    }

    fn has_fatal_error(&self) -> bool {
        self.inner.has_fatal_error()
    }

    fn max_graph_bindings(&self) -> usize {
        self.inner.max_graph_bindings()
    }

    fn max_json_steps(&self) -> u64 {
        self.inner.max_json_steps()
    }

    fn graph_work(&self) -> Option<&GraphWork> {
        self.inner.graph_work()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::expr::EvalLitExpr;
    use crate::eval::BasicContext;
    use crate::eval::MapBindings;
    use partiql_value::{DateTime, GraphBuilder};

    fn ctx() -> BasicContext<'static> {
        BasicContext::new(
            MapBindings::default(),
            SystemContext {
                now: DateTime::from_system_now_utc(),
            },
        )
    }

    fn build(values: Vec<Value>, strict: bool) -> Option<SeedIndex> {
        let nodes = (0..values.len()).map(|i| GNodeId::new(i as u32));
        SeedIndex::build(nodes, strict, &ctx(), |node, _| {
            values[node.index()].clone()
        })
    }

    #[test]
    fn an_index_keeps_nodes_by_value() {
        let values = vec![
            Value::from(3),
            Value::Null,
            Value::from(5),
            Value::Missing,
            Value::from(3),
        ];
        let index = build(values.clone(), false).expect("exact");
        let nodes = |ids: &[u32]| ids.iter().map(|i| GNodeId::new(*i)).collect::<Vec<_>>();
        assert_eq!(
            index.lookup(&SeedKey::Int(3)),
            Some(nodes(&[0, 4]).as_slice())
        );
        assert_eq!(index.lookup(&SeedKey::Int(4)), Some(&[][..]));
        // A string key is not answered by an index of integers.
        assert_eq!(index.lookup(&SeedKey::Str("3".into())), None);
        // MISSING is not exact in strict mode.
        assert!(build(values, true).is_none());
    }

    #[test]
    fn an_index_of_mixed_or_other_values_is_not_exact() {
        assert!(build(vec![Value::from(1), Value::from("1")], false).is_none());
        assert!(build(vec![Value::from(1), Value::from(1.0)], false).is_none());
        let none = build(vec![Value::Null, Value::Missing], false).expect("exact");
        assert_eq!(none.lookup(&SeedKey::Str("x".into())), Some(&[][..]));
        assert_eq!(none.lookup(&SeedKey::Int(1)), Some(&[][..]));
    }

    /// The index [`SeedIndexes::answer`] gives, for tests that do not need to know whether
    /// it is final.
    fn ask_index(
        graph: &SimpleGraph,
        hint: &SeedHint,
        strict: bool,
        ctx: &dyn EvalContext,
        read_node: impl Fn(GNodeId, &dyn EvalContext) -> Value,
    ) -> Option<Arc<SeedIndex>> {
        SeedIndexes::answer(graph, hint, strict, ctx, read_node).index()
    }

    fn element_id_hint(key: i64) -> SeedHint {
        SeedHint {
            filter: FilterId(0),
            var: BindingsName::CaseSensitive("x".into()),
            read: SeedRead::ElementId,
            expr: Box::new(EvalLitExpr {
                val: Value::Missing,
            }),
            key: SeedKey::Int(key),
        }
    }

    fn graph_of(n: u32) -> SimpleGraph {
        let mut g = GraphBuilder::new();
        for i in 0..n {
            g = g.node(format!("n{i}"), Vec::<String>::new(), None);
        }
        g.build().expect("graph")
    }

    #[test]
    fn an_index_is_built_on_the_second_ask_and_kept_with_the_graph() {
        let graph = graph_of(2);
        let hint = element_id_hint(1);
        let reads = Cell::new(0);
        let ask = |strict| {
            ask_index(&graph, &hint, strict, &ctx(), |node, _| {
                reads.set(reads.get() + 1);
                Value::from(node.index() as i64)
            })
        };
        assert!(ask(false).is_none());
        assert_eq!(reads.get(), 0);
        let index = ask(false).expect("built");
        assert_eq!(index.lookup(&SeedKey::Int(1)), Some(&[GNodeId::new(1)][..]));
        assert_eq!(reads.get(), 2);
        // Any later ask, from this plan or another, gets the same index.
        assert!(Arc::ptr_eq(&ask(false).expect("kept"), &index));
        assert_eq!(reads.get(), 2);
        // Strict mode has its own index, since MISSING makes one not exact there.
        assert!(ask(true).is_none());
        assert!(ask(true).is_some());
        assert_eq!(reads.get(), 4);
    }

    #[test]
    fn each_graph_value_has_its_own_indexes() {
        let (a, b) = (graph_of(2), graph_of(3));
        let hint = element_id_hint(2);
        let ask = |g: &SimpleGraph| {
            ask_index(g, &hint, false, &ctx(), |node, _| {
                Value::from(node.index() as i64)
            })
        };
        assert!(ask(&a).is_none());
        let index = ask(&a).expect("built over a");
        assert_eq!(index.lookup(&SeedKey::Int(2)), Some(&[][..]));
        // Another graph starts at the first ask, and gets its own index.
        assert!(ask(&b).is_none());
        let index = ask(&b).expect("built over b");
        assert_eq!(index.lookup(&SeedKey::Int(2)), Some(&[GNodeId::new(2)][..]));
        // The first graph keeps its index.
        assert_eq!(
            ask(&a).expect("kept over a").lookup(&SeedKey::Int(2)),
            Some(&[][..])
        );
    }

    fn property_hint(name: BindingsName<'static>) -> SeedHint {
        SeedHint {
            read: SeedRead::Property(name),
            ..element_id_hint(1)
        }
    }

    #[test]
    fn case_variants_of_an_insensitive_name_share_one_index() {
        let graph = graph_of(2);
        let builds = Cell::new(0);
        let ask = |name: BindingsName<'static>| {
            ask_index(&graph, &property_hint(name), false, &ctx(), |node, _| {
                if node.index() == 0 {
                    builds.set(builds.get() + 1);
                }
                Value::from(node.index() as i64)
            })
        };
        let insensitive = |s: &'static str| BindingsName::CaseInsensitive(s.into());
        assert!(ask(insensitive("name")).is_none());
        assert!(ask(insensitive("NAME")).is_some());
        assert!(ask(insensitive("nAmE")).is_some());
        assert_eq!(builds.get(), 1);
        // A case-sensitive name reads only that name, so it has its own index.
        assert!(ask(BindingsName::CaseSensitive("NAME".into())).is_none());
        assert!(ask(BindingsName::CaseSensitive("NAME".into())).is_some());
        assert_eq!(builds.get(), 2);
    }

    #[test]
    fn a_graph_keeps_at_most_max_seed_reads_per_mode() {
        let graph = graph_of(2);
        let reads = Cell::new(0);
        let answer = |i: usize, strict: bool| {
            let name = BindingsName::CaseSensitive(format!("p{i}").into());
            SeedIndexes::answer(&graph, &property_hint(name), strict, &ctx(), |_, _| {
                reads.set(reads.get() + 1);
                Value::from(1)
            })
        };
        let ask = |i: usize, strict: bool| answer(i, strict).index();
        for i in 0..MAX_SEED_READS + 4 {
            let (first, second) = (answer(i, false), answer(i, false));
            if i < MAX_SEED_READS {
                assert!(matches!(first, SeedAnswer::Scan), "read {i}");
                assert!(matches!(second, SeedAnswer::Final(Some(_))), "read {i}");
            } else {
                // Past the bound, the first ask is already final: scan for good.
                assert!(matches!(first, SeedAnswer::Final(None)), "read {i}");
                assert!(matches!(second, SeedAnswer::Final(None)), "read {i}");
            }
        }
        // Only the first MAX_SEED_READS reads built an index, over 2 nodes each.
        assert_eq!(reads.get(), 2 * MAX_SEED_READS);
        let indexes = graph.derived::<SeedIndexes>();
        let mut slots = indexes.slots.lock().expect("lock");
        assert_eq!(slots.of(false).len(), MAX_SEED_READS);
        // The bound is per mode: strict mode still has room.
        assert!(slots.of(true).is_empty());
        drop(slots);
        assert!(ask(0, true).is_none());
        assert!(ask(0, true).is_some());
    }

    #[test]
    fn a_memo_answers_only_for_its_graph_and_keeps_nothing_alive() {
        let a = Rc::new(graph_of(2));
        let b = Rc::new(graph_of(2));
        let hint = element_id_hint(1);
        let ask = |g: &SimpleGraph| {
            ask_index(g, &hint, false, &ctx(), |node, _| {
                Value::from(node.index() as i64)
            })
        };
        assert!(ask(&a).is_none());
        let index = ask(&a).expect("built");
        let memo = SeedMemo::default();
        assert!(memo.get(&a).is_none());
        memo.set(&a, &SeedAnswer::Scan);
        assert!(memo.get(&a).is_none(), "a first ask is not final");
        memo.set(&a, &SeedAnswer::Final(Some(index.clone())));
        let held = memo.get(&a).expect("held").expect("an index");
        assert!(Arc::ptr_eq(&held, &index));
        drop(held);
        assert!(memo.get(&b).is_none(), "another graph value");
        memo.set(&b, &SeedAnswer::Final(None));
        assert!(matches!(memo.get(&b), Some(None)), "scan for good over b");
        assert!(memo.get(&a).is_none(), "the memo now holds b");
        // The memo holds the index weakly: with the graph and its index gone, it gives nothing.
        let weak = Arc::downgrade(&index);
        drop(index);
        drop(a);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn an_answer_says_whether_it_is_final() {
        let graph = graph_of(2);
        let ask = |hint: &SeedHint, values: [Value; 2]| {
            SeedIndexes::answer(&graph, hint, false, &ctx(), |node, _| {
                values[node.index()].clone()
            })
        };
        let ints = || [Value::from(0), Value::from(1)];
        // A first ask scans, and only then: the second builds an exact index.
        let exact = property_hint(BindingsName::CaseSensitive("exact".into()));
        assert!(matches!(ask(&exact, ints()), SeedAnswer::Scan));
        assert!(matches!(ask(&exact, ints()), SeedAnswer::Final(Some(_))));
        assert!(matches!(ask(&exact, ints()), SeedAnswer::Final(Some(_))));
        // An index that is not exact scans for good.
        let mixed = property_hint(BindingsName::CaseSensitive("mixed".into()));
        let both = || [Value::from(0), Value::from("1")];
        assert!(matches!(ask(&mixed, both()), SeedAnswer::Scan));
        assert!(matches!(ask(&mixed, both()), SeedAnswer::Final(None)));
        assert!(matches!(ask(&mixed, both()), SeedAnswer::Final(None)));
        // A name past MAX_SEED_NAME_SIZE scans for good and takes no slot.
        let long = property_hint(BindingsName::CaseSensitive(
            "n".repeat(MAX_SEED_NAME_SIZE + 1).into(),
        ));
        assert!(matches!(ask(&long, ints()), SeedAnswer::Final(None)));
        let at = property_hint(BindingsName::CaseSensitive(
            "n".repeat(MAX_SEED_NAME_SIZE).into(),
        ));
        assert!(
            matches!(ask(&at, ints()), SeedAnswer::Scan),
            "a name at the limit fits"
        );
        let slots = graph.derived::<SeedIndexes>();
        assert_eq!(slots.slots.lock().expect("lock").of(false).len(), 3);
    }

    #[test]
    fn graphs_that_share_a_topology_do_not_share_indexes() {
        // The same nodes with other payloads, which a property read would read. This read
        // ignores payloads, so only the slots tell the two graphs apart.
        let a = graph_of(2);
        let b = SimpleGraph::try_from_parts(
            a.topology().clone(),
            vec![Some(Value::from(1)), None].into_boxed_slice(),
        )
        .expect("graph");
        let hint = element_id_hint(1);
        let ask = |g: &SimpleGraph| {
            ask_index(g, &hint, false, &ctx(), |node, _| {
                Value::from(node.index() as i64)
            })
        };
        assert!(ask(&a).is_none());
        assert!(ask(&a).is_some());
        assert!(ask(&b).is_none(), "b asks for the first time");
    }

    #[test]
    fn an_error_makes_an_index_not_exact_and_is_not_recorded() {
        let ctx = ctx();
        let nodes = (0..2).map(GNodeId::new);
        let index = SeedIndex::build(nodes, false, &ctx, |node, quiet| {
            if node.index() == 1 {
                quiet.add_error(EvaluationError::IllegalState("read".into()));
            }
            Value::from(1)
        });
        assert!(index.is_none());
        assert!(!ctx.has_errors());
    }
}
