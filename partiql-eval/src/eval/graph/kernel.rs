//! Proven kernels for node WHERE clauses.
//!
//! A node WHERE such as `(m:A WHERE m.w < 50)` compares a property of its own node with an
//! integer or string literal. In general its evaluation must handle MISSING, NULL, values of
//! other types, boxed values and strict-mode errors. Over one graph value it often cannot meet
//! any of them: when every node the pattern's label admits has a payload struct whose `w` is an
//! integer, `m.w < 50` is the integer comparison it reads as, with no error and no unknown.
//!
//! The planner compiles such a WHERE into a [`Kernel`] (the comparisons with a literal, label
//! tests, and `NOT`, `AND` and `OR` of them). Before a match runs over a graph value, the
//! kernel's proof checks the graph's shape statistics ([`PropertyKind`]): for each property
//! the kernel reads, the kind of its value at every node the pattern's label admits. The kernel
//! runs only where the proof holds, and only while the query has recorded no error, since an
//! operator in strict mode gives MISSING once its context holds one. Everywhere else the WHERE
//! is evaluated as before. The proof is per plan and graph value, not per node. The shape
//! facts it reads are kept with the graph value ([`ShapeFacts`]), so a new plan over the same
//! graph proves its kernels without a pass over the nodes.

use crate::eval::graph::plan::{label_filter_matches, LabelFilter};
use crate::eval::graph::seed::SeedRead;
use crate::eval::graph::simple_graph::types::SimpleGraphTypes;
use crate::eval::graph::string_graph::StringGraphTypes;
use partiql_graph::FilterId;
use partiql_value::{BindingsName, GElemRef, GNodeId, SimpleGraph, Value};
use rustc_hash::FxHashMap;
use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::{Mutex, PoisonError};

/// A literal a kernel compares with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Scalar {
    Int(i64),
    Str(String),
}

impl Scalar {
    fn kind(&self) -> PropertyKind {
        match self {
            Scalar::Int(_) => PropertyKind::Int,
            Scalar::Str(_) => PropertyKind::Str,
        }
    }
}

/// A comparison operator, with the property on its left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CmpOp {
    Eq,
    Neq,
    Lt,
    Lteq,
    Gt,
    Gteq,
}

impl CmpOp {
    /// The operator with its operands swapped: `5 < m.w` is `m.w > 5`.
    pub(crate) fn flip(self) -> CmpOp {
        match self {
            CmpOp::Eq => CmpOp::Eq,
            CmpOp::Neq => CmpOp::Neq,
            CmpOp::Lt => CmpOp::Gt,
            CmpOp::Lteq => CmpOp::Gteq,
            CmpOp::Gt => CmpOp::Lt,
            CmpOp::Gteq => CmpOp::Lteq,
        }
    }

    fn holds(self, order: std::cmp::Ordering) -> bool {
        use std::cmp::Ordering::{Equal, Greater, Less};
        match self {
            CmpOp::Eq => order == Equal,
            CmpOp::Neq => order != Equal,
            CmpOp::Lt => order == Less,
            CmpOp::Lteq => order != Greater,
            CmpOp::Gt => order == Greater,
            CmpOp::Gteq => order != Less,
        }
    }
}

/// A node WHERE, or one expression of it, as the planner compiled it.
#[derive(Debug, Clone)]
pub(crate) enum Kernel {
    Bool(bool),
    /// `v.key op literal`, where `v` is the node's own variable.
    Cmp {
        key: BindingsName<'static>,
        op: CmpOp,
        lit: Scalar,
    },
    /// `v IS LABELED label`.
    Labeled(LabelFilter<StringGraphTypes>),
    Not(Box<Kernel>),
    And(Box<Kernel>, Box<Kernel>),
    Or(Box<Kernel>, Box<Kernel>),
}

impl Kernel {
    /// Every property the kernel reads, with the kind of literal it compares it with.
    fn reads<'k>(&'k self, out: &mut Vec<(&'k BindingsName<'static>, PropertyKind)>) {
        match self {
            Kernel::Bool(_) | Kernel::Labeled(_) => {}
            Kernel::Cmp { key, lit, .. } => out.push((key, lit.kind())),
            Kernel::Not(k) => k.reads(out),
            Kernel::And(l, r) | Kernel::Or(l, r) => {
                l.reads(out);
                r.reads(out);
            }
        }
    }
}

/// A kernel whose proof holds over one graph value, with its label names resolved there.
#[derive(Debug)]
pub(crate) enum Proven {
    Bool(bool),
    Cmp {
        key: BindingsName<'static>,
        op: CmpOp,
        lit: Scalar,
    },
    Labeled(LabelFilter<SimpleGraphTypes>),
    Not(Box<Proven>),
    And(Box<Proven>, Box<Proven>),
    Or(Box<Proven>, Box<Proven>),
}

impl Proven {
    fn new(kernel: &Kernel, graph: &SimpleGraph) -> Option<Proven> {
        let new = |k: &Kernel| Proven::new(k, graph).map(Box::new);
        Some(match kernel {
            Kernel::Bool(b) => Proven::Bool(*b),
            Kernel::Cmp { key, op, lit } => Proven::Cmp {
                key: key.clone(),
                op: *op,
                lit: lit.clone(),
            },
            Kernel::Labeled(label) => Proven::Labeled(resolve(label, graph)?),
            Kernel::Not(k) => Proven::Not(new(k)?),
            Kernel::And(l, r) => Proven::And(new(l)?, new(r)?),
            Kernel::Or(l, r) => Proven::Or(new(l)?, new(r)?),
        })
    }

    /// Whether the WHERE is true at `node`. `None` only if the node breaks the proof, which
    /// the proof rules out; the caller then evaluates the WHERE.
    ///
    /// A `None` at a leaf is not enough on its own: `AND` and `OR` stop at their first
    /// operand, so an operand that would raise an error in strict mode may never be read here.
    /// The per-graph proof is what rules such nodes out, so keep it with any change to this.
    pub(crate) fn test(&self, graph: &SimpleGraph, node: GNodeId) -> Option<bool> {
        Some(match self {
            Proven::Bool(b) => *b,
            Proven::Cmp { key, op, lit } => {
                let Some(Value::Tuple(tuple)) = graph.payload(GElemRef::Node(node)) else {
                    return None;
                };
                let order = match (tuple.get(key)?, lit) {
                    (Value::Integer(i), Scalar::Int(lit)) => i.cmp(lit),
                    (Value::String(s), Scalar::Str(lit)) => s.as_str().cmp(lit.as_str()),
                    _ => return None,
                };
                op.holds(order)
            }
            Proven::Labeled(label) => node_has(label, graph, node),
            Proven::Not(k) => !k.test(graph, node)?,
            Proven::And(l, r) => l.test(graph, node)? && r.test(graph, node)?,
            Proven::Or(l, r) => l.test(graph, node)? || r.test(graph, node)?,
        })
    }
}

/// The kind of a property's value at a node, and so at every node a label admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PropertyKind {
    /// A payload struct whose property is an integer.
    Int,
    /// A payload struct whose property is a string.
    Str,
    /// No such property, or a value of another kind, NULL or MISSING.
    Other,
}

/// The kind of property `key` at `node`: `Other` when the node has no struct payload, or the
/// property is absent, NULL, MISSING or of another kind.
fn kind_at(graph: &SimpleGraph, node: GNodeId, key: &BindingsName<'_>) -> PropertyKind {
    match graph.payload(GElemRef::Node(node)) {
        Some(Value::Tuple(tuple)) => match tuple.get(key) {
            Some(Value::Integer(_)) => PropertyKind::Int,
            Some(Value::String(_)) => PropertyKind::Str,
            _ => PropertyKind::Other,
        },
        _ => PropertyKind::Other,
    }
}

/// `label` with its names resolved in `graph`, as the engine resolves a pattern's labels: a
/// name the graph lacks is `Never`. Keep this and [`node_has`] in step with
/// `SimpleGraphEngine::convert_label_filter` and `node_label_matches` in `partiql-graph`:
/// a proof holds only for the nodes the engine tests the WHERE at. `None` for a label expression this does not know, which
/// then proves nothing.
fn resolve(
    label: &LabelFilter<StringGraphTypes>,
    graph: &SimpleGraph,
) -> Option<LabelFilter<SimpleGraphTypes>> {
    let each = |inner: &[LabelFilter<StringGraphTypes>]| {
        inner
            .iter()
            .map(|l| resolve(l, graph))
            .collect::<Option<Vec<_>>>()
    };
    Some(match label {
        LabelFilter::Always => LabelFilter::Always,
        LabelFilter::Never => LabelFilter::Never,
        LabelFilter::AnyLabel => LabelFilter::AnyLabel,
        LabelFilter::Named(name) => match graph.topology().label_id(name) {
            Some(id) => LabelFilter::Named(id),
            None => LabelFilter::Never,
        },
        LabelFilter::Negated(inner) => LabelFilter::Negated(Box::new(resolve(inner, graph)?)),
        LabelFilter::Conjunction(inner) => LabelFilter::Conjunction(each(inner)?),
        LabelFilter::Disjunction(inner) => LabelFilter::Disjunction(each(inner)?),
        _ => return None,
    })
}

fn node_has(label: &LabelFilter<SimpleGraphTypes>, graph: &SimpleGraph, node: GNodeId) -> bool {
    let labels = graph.topology().labels(GElemRef::Node(node));
    label_filter_matches(label, !labels.is_empty(), &|l| {
        labels.binary_search(l).is_ok()
    })
}

/// A node WHERE expression that has a kernel: its kernel, and the label of its node pattern,
/// which admits every node the engine tests it at.
///
/// A kernel reads the payload of the node it is tested at, whatever variable its property
/// reads name. So it must run only behind [`NodeWheres`](crate::eval::graph::host::NodeWheres)'s
/// check that every read names the bound variable, as the host does.
#[derive(Debug, Clone)]
pub(crate) struct KernelHint {
    pub(crate) filter: FilterId,
    pub(crate) kernel: Kernel,
    pub(crate) label: LabelFilter<StringGraphTypes>,
}

/// A kernel proven over one graph value, with its node pattern's label resolved there.
#[derive(Debug)]
pub(crate) struct ProvenWhere {
    label: LabelFilter<SimpleGraphTypes>,
    kernel: Proven,
}

impl ProvenWhere {
    /// Whether the WHERE is true at `node`, or `None` when `node` is outside the proof: one
    /// that the pattern's label does not admit, or that breaks it. The caller then evaluates
    /// the WHERE. Checking the label here keeps the kernel sound for any caller, not only
    /// those that test the label first, as matching does.
    pub(crate) fn test(&self, graph: &SimpleGraph, node: GNodeId) -> Option<bool> {
        if !node_has(&self.label, graph, node) {
            return None;
        }
        self.kernel.test(graph, node)
    }
}

/// The kernels of a match whose proof holds over its last graph value, by [`FilterId`].
pub(crate) type ProvenKernels = Box<[Option<ProvenWhere>]>;

/// The proven kernels of the last graph value a match ran over. A match keeps one, so each
/// proof is checked once per graph value and plan. It keeps the graph by a weak reference and
/// compares it by pointer.
///
/// The shape facts behind the proofs are kept with the graph value ([`ShapeFacts`]), so only
/// the first plan that needs a fact over a graph value pays its pass over the nodes. Like
/// building a seed index, the pass is not charged to the budget.
#[derive(Debug, Default)]
pub(crate) struct KernelCache {
    last: RefCell<Option<(Weak<SimpleGraph>, Rc<ProvenKernels>)>>,
}

impl KernelCache {
    /// The kernels of `hints` proven over `graph`, among `filters` WHERE expressions. With no
    /// hints, or when `errors` says the query already holds an error, so that no kernel can
    /// run, nothing is checked or kept.
    pub(crate) fn proven(
        &self,
        graph: &Rc<SimpleGraph>,
        hints: &[KernelHint],
        filters: usize,
        errors: bool,
    ) -> Rc<ProvenKernels> {
        if hints.is_empty() || errors {
            return Rc::default();
        }
        let mut last = self.last.borrow_mut();
        if let Some((weak, proven)) = last.as_ref() {
            if weak.upgrade().is_some_and(|g| Rc::ptr_eq(&g, graph)) {
                return proven.clone();
            }
        }
        let proven = Rc::new(prove(graph, hints, filters));
        *last = Some((Rc::downgrade(graph), proven.clone()));
        proven
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// How many passes over a graph's nodes this thread made to compute shape facts.
    static PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many passes over a graph's nodes this thread made to compute shape facts.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn passes() -> usize {
    PASSES.with(std::cell::Cell::get)
}

fn count_pass() {
    #[cfg(any(test, feature = "test-support"))]
    PASSES.with(|p| p.set(p.get() + 1));
}

/// The most shape facts one graph value keeps. Each kept fact holds its key, a copy of the
/// label expression and property name, so this and [`MAX_FACT_KEY_SIZE`] bound the keys a
/// long-lived graph value holds to 64 KiB.
///
/// Facts are kept first come, first kept, and never evicted. Once a graph value holds 64,
/// every other fact is computed for the plan that needs it and not kept, so it costs a pass
/// over the nodes for each new plan. Results do not change either way.
pub(crate) const MAX_SHAPE_FACTS: usize = 64;

/// The largest key a kept fact may have, in bytes: `size_of::<LabelKey>()` for each node of
/// its label expression, `size_of::<SeedRead>()` for its property, and the bytes of every
/// name. A fact with a larger key is computed and not kept, so a query with a large label
/// expression, even one of empty names, or a long property name cannot make a graph value
/// hold a copy of it.
pub(crate) const MAX_FACT_KEY_SIZE: usize = 1024;

/// The shape facts of one graph value: whether every node a label admits has a given kind of
/// value for a given property. They are kept with the graph value
/// ([`SimpleGraph::derived`]), so every plan over the value shares them. A fact depends on the
/// payloads, which graph values that share a topology need not share, so it is kept with the
/// value, not the topology. It does not depend on the mode or the plan.
#[derive(Default)]
pub(crate) struct ShapeFacts {
    facts: Mutex<FxHashMap<FactKey, bool>>,
}

/// One shape fact: at every node `label` admits, property `read` has a value of `kind`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FactKey {
    label: LabelKey,
    /// The property, compared as name lookup compares it ([`SeedRead`]).
    read: SeedRead,
    kind: PropertyKind,
}

impl FactKey {
    /// The bytes it holds, as [`MAX_FACT_KEY_SIZE`] counts them.
    fn size(&self) -> usize {
        let name = match &self.read {
            SeedRead::Property(BindingsName::CaseSensitive(name))
            | SeedRead::Property(BindingsName::CaseInsensitive(name)) => name.len(),
            SeedRead::Property(_) => usize::MAX / 2,
            SeedRead::ElementId => 0,
        };
        self.label
            .size()
            .saturating_add(std::mem::size_of::<SeedRead>())
            .saturating_add(name)
    }
}

/// A node pattern's label expression as written, as a key: two equal keys admit the same
/// nodes of every graph. It is also what groups a plan's hints into one pass, so one
/// definition decides both which hints share a pass and which facts they read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LabelKey {
    Always,
    Never,
    AnyLabel,
    Named(String),
    Negated(Box<LabelKey>),
    Conjunction(Vec<LabelKey>),
    Disjunction(Vec<LabelKey>),
}

impl LabelKey {
    /// The bytes it holds, as [`MAX_FACT_KEY_SIZE`] counts them: `size_of::<LabelKey>()` per
    /// node, plus the bytes of every name.
    fn size(&self) -> usize {
        let node = std::mem::size_of::<LabelKey>();
        match self {
            LabelKey::Always | LabelKey::Never | LabelKey::AnyLabel => node,
            LabelKey::Named(name) => node.saturating_add(name.len()),
            LabelKey::Negated(inner) => node.saturating_add(inner.size()),
            LabelKey::Conjunction(inner) | LabelKey::Disjunction(inner) => inner
                .iter()
                .fold(node, |size, k| size.saturating_add(k.size())),
        }
    }

    /// The key of `label`, or `None` for a label expression this does not know. Its facts
    /// are then not kept, and its hints share a pass with no other.
    fn of(label: &LabelFilter<StringGraphTypes>) -> Option<LabelKey> {
        let each = |inner: &[LabelFilter<StringGraphTypes>]| {
            inner.iter().map(LabelKey::of).collect::<Option<Vec<_>>>()
        };
        Some(match label {
            LabelFilter::Always => LabelKey::Always,
            LabelFilter::Never => LabelKey::Never,
            LabelFilter::AnyLabel => LabelKey::AnyLabel,
            LabelFilter::Named(name) => LabelKey::Named(name.clone()),
            LabelFilter::Negated(inner) => LabelKey::Negated(Box::new(LabelKey::of(inner)?)),
            LabelFilter::Conjunction(inner) => LabelKey::Conjunction(each(inner)?),
            LabelFilter::Disjunction(inner) => LabelKey::Disjunction(each(inner)?),
            _ => return None,
        })
    }
}

impl ShapeFacts {
    /// Whether each of `needed` holds at every node `label` admits in `graph`, where `written`
    /// is the label's key, if it has one: the kept facts,
    /// and one pass over the nodes for the others, which are then kept while there is room.
    fn holds(
        graph: &SimpleGraph,
        written: Option<&LabelKey>,
        label: &LabelFilter<SimpleGraphTypes>,
        needed: &[(&BindingsName<'static>, PropertyKind)],
    ) -> Vec<bool> {
        let facts = graph.derived::<ShapeFacts>();
        let keys: Option<Vec<FactKey>> = written.map(|label| {
            needed
                .iter()
                .map(|(key, kind)| FactKey {
                    label: label.clone(),
                    read: SeedRead::Property((*key).clone()),
                    kind: *kind,
                })
                .collect()
        });
        let mut holds: Vec<Option<bool>> = match &keys {
            Some(keys) => {
                let kept = facts.facts.lock().unwrap_or_else(PoisonError::into_inner);
                keys.iter().map(|k| kept.get(k).copied()).collect()
            }
            None => vec![None; needed.len()],
        };
        if holds.iter().any(Option::is_none) {
            // One pass for the facts not kept, with the lock released.
            count_pass();
            let mut pass: Vec<bool> = holds.iter().map(Option::is_none).collect();
            for node in graph.topology().nodes() {
                if !pass.contains(&true) {
                    break;
                }
                if !node_has(label, graph, node) {
                    continue;
                }
                for (((key, want), ok), unknown) in needed.iter().zip(pass.iter_mut()).zip(&holds) {
                    if unknown.is_none() && *ok && kind_at(graph, node, key) != *want {
                        *ok = false;
                    }
                }
            }
            let mut kept = facts.facts.lock().unwrap_or_else(PoisonError::into_inner);
            for (i, fact) in holds.iter_mut().enumerate() {
                if fact.is_none() {
                    *fact = Some(pass[i]);
                    if let Some(keys) = &keys {
                        if kept.len() < MAX_SHAPE_FACTS && keys[i].size() <= MAX_FACT_KEY_SIZE {
                            kept.insert(keys[i].clone(), pass[i]);
                        }
                    }
                }
            }
        }
        holds.into_iter().map(|h| h.unwrap_or(false)).collect()
    }
}

/// Checks each kernel's proof over `graph`. The hints are grouped by their node pattern's
/// label. Each group reads its facts from [`ShapeFacts`], which makes one pass over the nodes
/// for the facts not yet kept, reading each such property once per admitted node.
fn prove(graph: &SimpleGraph, hints: &[KernelHint], filters: usize) -> ProvenKernels {
    let mut table: Vec<Option<ProvenWhere>> = (0..filters).map(|_| None).collect();
    // Hints with equal label keys share a pass. A label with no key shares with no other.
    let mut grouped: Vec<(Option<LabelKey>, Vec<&KernelHint>)> = vec![];
    for hint in hints {
        let key = LabelKey::of(&hint.label);
        match grouped.iter_mut().find(|(k, _)| key.is_some() && *k == key) {
            Some((_, group)) => group.push(hint),
            None => grouped.push((key, vec![hint])),
        }
    }
    for (key, group) in grouped {
        let Some(label) = resolve(&group[0].label, graph) else {
            continue;
        };
        let mut needed: Vec<(&BindingsName<'static>, PropertyKind)> = vec![];
        for hint in &group {
            let mut reads = vec![];
            hint.kernel.reads(&mut reads);
            for read in reads {
                if !needed.contains(&read) {
                    needed.push(read);
                }
            }
        }
        let holds = ShapeFacts::holds(graph, key.as_ref(), &label, &needed);
        for hint in group {
            let mut reads = vec![];
            hint.kernel.reads(&mut reads);
            let proven = reads.iter().all(|read| {
                needed
                    .iter()
                    .position(|n| n == read)
                    .is_some_and(|i| holds[i])
            });
            let slot = table.get_mut(hint.filter.0 as usize);
            if let (true, Some(slot), Some(kernel)) =
                (proven, slot, Proven::new(&hint.kernel, graph))
            {
                *slot = Some(ProvenWhere {
                    label: label.clone(),
                    kernel,
                });
            }
        }
    }
    table.into_boxed_slice()
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_value::{tuple, GraphBuilder};
    use std::cmp::Ordering::{Equal, Greater, Less};

    /// Nodes `n0`, `n1`, ... labeled `A` at even positions and `B` at odd ones.
    fn graph(payloads: Vec<Option<Value>>) -> Rc<SimpleGraph> {
        let mut g = GraphBuilder::new();
        for (i, p) in payloads.into_iter().enumerate() {
            let label = if i.is_multiple_of(2) { "A" } else { "B" };
            g = g.node(format!("n{i}"), [label], p);
        }
        Rc::new(g.build().expect("graph"))
    }

    fn key(name: &str) -> BindingsName<'static> {
        BindingsName::CaseInsensitive(name.to_string().into())
    }

    fn cmp(name: &str, op: CmpOp, lit: Scalar) -> Kernel {
        Kernel::Cmp {
            key: key(name),
            op,
            lit,
        }
    }

    fn hint(kernel: Kernel, label: &str) -> KernelHint {
        KernelHint {
            filter: FilterId(0),
            kernel,
            label: if label.is_empty() {
                LabelFilter::Always
            } else {
                LabelFilter::Named(label.into())
            },
        }
    }

    fn proven(g: &Rc<SimpleGraph>, hint: KernelHint) -> Option<bool> {
        let table = KernelCache::default().proven(g, &[hint], 1, false);
        table[0].as_ref().map(|_| true)
    }

    fn ints(w: i64) -> Option<Value> {
        Some(Value::from(tuple![("w", w), ("s", "k")]))
    }

    #[test]
    fn flip_and_holds_cover_every_operator() {
        use CmpOp::{Eq, Gt, Gteq, Lt, Lteq, Neq};
        for (op, flipped, less, equal, greater) in [
            (Eq, Eq, false, true, false),
            (Neq, Neq, true, false, true),
            (Lt, Gt, true, false, false),
            (Lteq, Gteq, true, true, false),
            (Gt, Lt, false, false, true),
            (Gteq, Lteq, false, true, true),
        ] {
            assert_eq!(op.flip(), flipped, "{op:?}");
            assert_eq!(op.flip().flip(), op, "{op:?}");
            assert_eq!(
                [op.holds(Less), op.holds(Equal), op.holds(Greater)],
                [less, equal, greater],
                "{op:?}"
            );
            // `a op b` is `b flip(op) a`.
            for order in [Less, Equal, Greater] {
                assert_eq!(op.holds(order), op.flip().holds(order.reverse()), "{op:?}");
            }
        }
    }

    #[test]
    fn a_new_plan_reuses_the_facts_of_the_graph_value() {
        let g = graph(vec![ints(10), ints(60), ints(40), ints(1)]);
        let lt = || cmp("w", CmpOp::Lt, Scalar::Int(50));
        let before = passes();
        // Each `proven` call is a new plan's cache.
        assert_eq!(proven(&g, hint(lt(), "A")), Some(true));
        assert_eq!(passes() - before, 1);
        assert_eq!(proven(&g, hint(lt(), "A")), Some(true));
        // Another comparison of the same property and kind reads the same fact.
        let eq = cmp("W", CmpOp::Eq, Scalar::Int(7));
        assert_eq!(proven(&g, hint(eq, "A")), Some(true));
        assert_eq!(passes() - before, 1);
        // Another label or kind is another fact.
        assert_eq!(proven(&g, hint(lt(), "B")), Some(true));
        let s = cmp("w", CmpOp::Eq, Scalar::Str("x".into()));
        assert_eq!(proven(&g, hint(s, "A")), None);
        assert_eq!(passes() - before, 3);
        // A case-sensitive read is its own fact: it reads only that name.
        let sensitive = Kernel::Cmp {
            key: BindingsName::CaseSensitive("w".into()),
            op: CmpOp::Lt,
            lit: Scalar::Int(50),
        };
        assert_eq!(proven(&g, hint(sensitive, "A")), Some(true));
        assert_eq!(passes() - before, 4);
    }

    /// The facts `g` keeps.
    fn kept(g: &SimpleGraph) -> usize {
        g.derived::<ShapeFacts>().facts.lock().expect("lock").len()
    }

    #[test]
    fn a_fact_with_a_key_past_max_fact_key_size_is_not_kept() {
        // A key of label `A` and a property named `name` is the two nodes' sizes and 1 + len.
        let fixed = std::mem::size_of::<LabelKey>() + 1 + std::mem::size_of::<SeedRead>();
        let at = |len: usize| hint(cmp(&"w".repeat(len), CmpOp::Lt, Scalar::Int(1)), "A");
        let g = graph(vec![ints(10), ints(60)]);
        assert_eq!(proven(&g, at(MAX_FACT_KEY_SIZE - fixed)), None);
        assert_eq!(kept(&g), 1, "a key of exactly the limit is kept");
        let before = passes();
        assert_eq!(proven(&g, at(MAX_FACT_KEY_SIZE - fixed + 1)), None);
        assert_eq!(proven(&g, at(MAX_FACT_KEY_SIZE - fixed + 1)), None);
        assert_eq!(kept(&g), 1, "one byte more is not kept");
        // Not kept, so each new plan makes its pass again.
        assert_eq!(passes() - before, 2);
    }

    #[test]
    fn a_wide_label_of_empty_names_is_not_kept() {
        // Every node of a label expression counts, so empty names cannot hide its size.
        let names = MAX_FACT_KEY_SIZE / std::mem::size_of::<LabelKey>() + 1;
        let label = LabelFilter::Disjunction(
            (0..names)
                .map(|_| LabelFilter::Named(String::new()))
                .collect(),
        );
        let g = graph(vec![ints(10), ints(60)]);
        let wide = KernelHint {
            filter: FilterId(0),
            kernel: cmp("w", CmpOp::Lt, Scalar::Int(50)),
            label,
        };
        let table = KernelCache::default().proven(&g, &[wide], 1, false);
        // No node has an empty label, so the label admits none and the kernel is proven.
        assert!(table[0].is_some());
        assert_eq!(kept(&g), 0);
    }

    #[test]
    fn hints_are_grouped_by_label_key_into_one_pass_each() {
        let g = graph(vec![ints(10), ints(60), ints(40)]);
        let with = |filter: u32, kernel: Kernel, label: LabelFilter<StringGraphTypes>| KernelHint {
            filter: FilterId(filter),
            kernel,
            label,
        };
        let a = || LabelFilter::Named("A".into());
        let run = |hints: Vec<KernelHint>| {
            let before = passes();
            KernelCache::default().proven(&g, &hints, hints.len(), false);
            passes() - before
        };
        // Two hints on `A`, reading facts not yet kept, share one pass.
        let lt = |name: &str| cmp(name, CmpOp::Lt, Scalar::Int(50));
        assert_eq!(run(vec![with(0, lt("p"), a()), with(1, lt("q"), a())]), 1);
        // `A` and `B` are two groups, so two passes.
        let b = LabelFilter::Named("B".into());
        assert_eq!(run(vec![with(0, lt("r"), a()), with(1, lt("s"), b)]), 2);
        // Every label form has a key today; one without would share a pass with no other.
    }

    #[test]
    fn graphs_that_share_a_topology_do_not_share_facts() {
        let a = graph(vec![ints(10), ints(60), ints(40)]);
        let b = Rc::new(
            SimpleGraph::try_from_parts(
                a.topology().clone(),
                vec![ints(10), ints(60), Some(Value::from(tuple![("w", "x")]))].into_boxed_slice(),
            )
            .expect("graph"),
        );
        let lt = || cmp("w", CmpOp::Lt, Scalar::Int(50));
        assert_eq!(proven(&a, hint(lt(), "A")), Some(true));
        // Node 2 of `b` has a string `w`, so the proof fails there.
        assert_eq!(proven(&b, hint(lt(), "A")), None);
        assert_eq!(proven(&a, hint(lt(), "A")), Some(true));
    }

    #[test]
    fn a_graph_keeps_at_most_max_shape_facts() {
        let g = graph(vec![ints(10), ints(60)]);
        let fact = |i: usize| hint(cmp(&format!("p{i}"), CmpOp::Lt, Scalar::Int(1)), "A");
        for i in 0..MAX_SHAPE_FACTS + 4 {
            assert_eq!(proven(&g, fact(i)), None);
        }
        let before = passes();
        // The kept facts need no pass; the ones past the bound need one each time.
        for i in 0..MAX_SHAPE_FACTS {
            assert_eq!(proven(&g, fact(i)), None);
        }
        assert_eq!(passes(), before);
        for i in MAX_SHAPE_FACTS..MAX_SHAPE_FACTS + 4 {
            assert_eq!(proven(&g, fact(i)), None);
        }
        assert_eq!(passes() - before, 4);
        let facts = g.derived::<ShapeFacts>();
        assert_eq!(facts.facts.lock().expect("lock").len(), MAX_SHAPE_FACTS);
    }

    #[test]
    fn a_kernel_is_proven_per_graph_and_label() {
        let g = graph(vec![ints(10), ints(60), ints(40), None]);
        let lt = || cmp("w", CmpOp::Lt, Scalar::Int(50));
        assert_eq!(proven(&g, hint(lt(), "A")), Some(true));
        // Node 3, a B with no payload, is outside the proof, and so is every node with no label.
        assert_eq!(proven(&g, hint(lt(), "B")), None);
        assert_eq!(proven(&g, hint(lt(), "")), None);
        // A label the graph lacks admits no node, so it proves anything.
        assert_eq!(proven(&g, hint(lt(), "C")), Some(true));
        // A string literal needs string values.
        assert_eq!(
            proven(&g, hint(cmp("w", CmpOp::Eq, Scalar::Str("x".into())), "A")),
            None
        );
        // A property read as an integer in one place and a string in another is never proven
        // over a graph with an admitted node.
        let mixed = Kernel::Or(
            Box::new(cmp("w", CmpOp::Eq, Scalar::Int(7))),
            Box::new(cmp("w", CmpOp::Eq, Scalar::Str("x".into()))),
        );
        assert_eq!(proven(&g, hint(mixed, "A")), None);
        // A NULL is not an integer.
        let g = graph(vec![
            ints(1),
            None,
            Some(Value::from(tuple![("w", Value::Null)])),
        ]);
        assert_eq!(proven(&g, hint(lt(), "A")), None);
    }

    #[test]
    fn a_proven_kernel_answers_at_admitted_nodes_only() {
        let g = graph(vec![ints(10), ints(60), ints(40)]);
        let table = KernelCache::default().proven(
            &g,
            &[hint(cmp("w", CmpOp::Lt, Scalar::Int(50)), "A")],
            1,
            false,
        );
        let k = table[0].as_ref().expect("proven");
        assert_eq!(k.test(&g, GNodeId::new(0)), Some(true));
        assert_eq!(k.test(&g, GNodeId::new(2)), Some(true));
        // Node 1 is a B, which the pattern's label does not admit.
        assert_eq!(k.test(&g, GNodeId::new(1)), None);
        // Nothing is checked or kept when the query holds an error, or with no hints.
        let none = KernelCache::default().proven(
            &g,
            &[hint(cmp("w", CmpOp::Lt, Scalar::Int(50)), "A")],
            1,
            true,
        );
        assert!(none.is_empty());
        assert!(KernelCache::default().proven(&g, &[], 1, false).is_empty());
    }

    #[test]
    fn the_combinators_give_boolean_logic() {
        let g = graph(vec![Some(Value::from(tuple![("w", 5), ("s", "m")]))]);
        let node = GNodeId::new(0);
        let t = || Box::new(cmp("w", CmpOp::Eq, Scalar::Int(5)));
        let f = || Box::new(cmp("s", CmpOp::Lt, Scalar::Str("a".into())));
        for (kernel, expected) in [
            (Kernel::Not(t()), false),
            (Kernel::And(t(), f()), false),
            (Kernel::And(t(), t()), true),
            (Kernel::Or(f(), t()), true),
            (Kernel::Or(f(), f()), false),
            (Kernel::Bool(true), true),
            (Kernel::Labeled(LabelFilter::Named("A".into())), true),
            (Kernel::Labeled(LabelFilter::Named("B".into())), false),
            (Kernel::Labeled(LabelFilter::Named("Nope".into())), false),
        ] {
            let p = Proven::new(&kernel, &g).expect("resolves");
            assert_eq!(p.test(&g, node), Some(expected), "{kernel:?}");
        }
        // A leaf the node breaks gives `None`, and so does an `AND` that reads it.
        let missing = Box::new(cmp("nope", CmpOp::Eq, Scalar::Int(1)));
        let p = Proven::new(&Kernel::And(t(), missing), &g).expect("resolves");
        assert_eq!(p.test(&g, node), None);
    }

    #[test]
    fn hints_with_one_label_share_one_pass() {
        let key = |l: &LabelFilter<StringGraphTypes>| LabelKey::of(l).expect("a key");
        let a = || LabelFilter::Named("A".into());
        assert_eq!(key(&a()), key(&a()));
        assert_ne!(key(&a()), key(&LabelFilter::Named("B".into())));
        let ab = || LabelFilter::Disjunction(vec![a(), LabelFilter::Named("B".into())]);
        assert_eq!(key(&ab()), key(&ab()));
        assert_ne!(key(&ab()), key(&LabelFilter::Always));
        // Two kernels on one label, one of which fails, are proven one by one.
        let g = graph(vec![ints(10), None, ints(40)]);
        let mut second = hint(cmp("s", CmpOp::Eq, Scalar::Int(1)), "A");
        second.filter = FilterId(1);
        let table = KernelCache::default().proven(
            &g,
            &[hint(cmp("w", CmpOp::Lt, Scalar::Int(50)), "A"), second],
            2,
            false,
        );
        assert!(table[0].is_some());
        assert!(table[1].is_none());
    }
}
