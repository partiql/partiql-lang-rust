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

use crate::plan::{label_filter_matches, LabelFilter};
use crate::seed::SeedRead;
use crate::simple_graph::types::SimpleGraphTypes;
use crate::string_graph::StringGraphTypes;
use crate::FilterId;
use partiql_graph_store::StoreKey;
use partiql_value::{BindingsName, GElemRef, GNodeId, GraphTopology, SimpleGraph, Value};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::any::Any;
use std::sync::{Arc, Mutex, PoisonError};

/// A graph value whose node payloads a kernel or a seed index reads (EXPERIMENTAL): the
/// payloads of `partiql-eval`'s [`SimpleGraph`] and of `partiql-vm`'s graph, so both engines
/// share one implementation of the proofs and the indexes.
pub trait NodePayloads {
    /// The graph's ids, labels, edge ends and order.
    fn topology(&self) -> &GraphTopology;

    /// The position of property `key` in `node`'s payload, found as a path step finds it: the
    /// first attribute that matches, when the payload is a struct that has one.
    fn property_position(&self, node: GNodeId, key: &BindingsName<'_>) -> Option<usize>;

    /// The property at position `at` of `node`'s payload, whatever its name, when the payload is
    /// a struct with that many attributes.
    fn property_at(&self, node: GNodeId, at: usize) -> Option<NodeProperty<'_>>;

    /// Property `key` of `node`'s payload, found as a path step finds it, when the payload is
    /// a struct that has it.
    #[inline]
    fn node_property(&self, node: GNodeId, key: &BindingsName<'_>) -> Option<NodeProperty<'_>> {
        self.property_at(node, self.property_position(node, key)?)
    }

    /// The `T` kept with this graph value, as [`SimpleGraph::derived`] keeps it.
    fn derived<T: Any + Default + Send + Sync>(&self) -> Arc<T>;
}

/// The value of a node's property, as a kernel reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeProperty<'a> {
    Int(i64),
    Str(&'a str),
    /// NULL, MISSING or a value of another type.
    Other,
}

impl NodePayloads for SimpleGraph {
    #[inline]
    fn topology(&self) -> &GraphTopology {
        SimpleGraph::topology(self)
    }

    #[inline]
    fn property_position(&self, node: GNodeId, key: &BindingsName<'_>) -> Option<usize> {
        let Some(Value::Tuple(tuple)) = self.payload(GElemRef::Node(node)) else {
            return None;
        };
        tuple.attr_position(key)
    }

    #[inline]
    fn property_at(&self, node: GNodeId, at: usize) -> Option<NodeProperty<'_>> {
        let Some(Value::Tuple(tuple)) = self.payload(GElemRef::Node(node)) else {
            return None;
        };
        Some(match tuple.value_at(at)? {
            Value::Integer(i) => NodeProperty::Int(*i),
            Value::String(s) => NodeProperty::Str(s.as_str()),
            _ => NodeProperty::Other,
        })
    }

    #[inline]
    fn derived<T: Any + Default + Send + Sync>(&self) -> Arc<T> {
        SimpleGraph::derived(self)
    }
}

/// A literal a kernel compares with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scalar {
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
pub enum CmpOp {
    Eq,
    Neq,
    Lt,
    Lteq,
    Gt,
    Gteq,
}

impl CmpOp {
    /// The operator with its operands swapped: `5 < m.w` is `m.w > 5`.
    pub fn flip(self) -> CmpOp {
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

/// One comparison of the WHERE of a path ([`ValueFilter::Compare`](crate::plan::ValueFilter)).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Comparison {
    pub left: Operand,
    pub op: CmpOp,
    pub right: Operand,
}

/// A side of a [`Comparison`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Operand {
    /// `variable.key`, where `variable` is an element variable.
    Property {
        variable: BindingsName<'static>,
        key: BindingsName<'static>,
    },
    /// An integer or a string. At most one side of a comparison is a literal.
    Literal(Scalar),
}

/// What a comparison reads of a property, where the read records no error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Operable<'a> {
    Int(i64),
    Str(&'a str),
    /// NULL or MISSING. A comparison with it is not true, and records no error.
    Absent,
}

impl<'a> From<&'a Scalar> for Operable<'a> {
    fn from(lit: &'a Scalar) -> Self {
        match lit {
            Scalar::Int(i) => Operable::Int(*i),
            Scalar::Str(s) => Operable::Str(s),
        }
    }
}

impl CmpOp {
    /// Whether `left op right` is true. `None` where the comparison may record an error: the
    /// WHERE is then evaluated.
    #[inline]
    pub fn compare(self, left: Operable<'_>, right: Operable<'_>) -> Option<bool> {
        Some(match (left, right) {
            (Operable::Int(l), Operable::Int(r)) => self.holds(l.cmp(&r)),
            (Operable::Str(l), Operable::Str(r)) => self.holds(l.cmp(r)),
            (Operable::Absent, _) | (_, Operable::Absent) => false,
            // Values of two types are never equal, which is no error. They have no order, which is.
            _ => match self {
                CmpOp::Eq => false,
                CmpOp::Neq => true,
                _ => return None,
            },
        })
    }
}

/// A node WHERE, or one expression of it, as the planner compiled it.
#[derive(Debug, Clone)]
pub enum Kernel {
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
    /// The operands of a chain of `AND`s, in order.
    And(Vec<Kernel>),
    /// The operands of a chain of `OR`s, in order.
    Or(Vec<Kernel>),
}

impl Kernel {
    /// Adds every property the kernel reads to `out`, each once.
    fn reads<'k>(&'k self, out: &mut Vec<&'k BindingsName<'static>>) {
        match self {
            Kernel::Bool(_) | Kernel::Labeled(_) => {}
            Kernel::Cmp { key, .. } if out.contains(&key) => {}
            Kernel::Cmp { key, .. } => out.push(key),
            Kernel::Not(k) => k.reads(out),
            Kernel::And(all) | Kernel::Or(all) => all.iter().for_each(|k| k.reads(out)),
        }
    }
}

/// A kernel whose proof holds over one graph value, with its label names resolved there.
#[derive(Debug)]
enum Proven {
    Bool(bool),
    Cmp {
        key: BindingsName<'static>,
        /// Where the property is in every payload the proof covers, when it is at one position
        /// in all of them.
        at: Option<usize>,
        op: CmpOp,
        lit: Scalar,
    },
    Labeled(LabelFilter<SimpleGraphTypes>),
    Not(Box<Proven>),
    And(Vec<Proven>),
    Or(Vec<Proven>),
}

impl Proven {
    /// `kernel` over `graph`, where `fact` gives what is known of each property it reads. `None`
    /// when a fact does not prove a comparison.
    fn new<G: NodePayloads + ?Sized>(
        kernel: &Kernel,
        graph: &G,
        fact: &impl Fn(&BindingsName<'static>) -> Option<PropertyFact>,
    ) -> Option<Proven> {
        let new = |k: &Kernel| Proven::new(k, graph, fact);
        Some(match kernel {
            Kernel::Bool(b) => Proven::Bool(*b),
            Kernel::Cmp { key, op, lit } => {
                let PropertyFact { kind, at } = fact(key)?;
                // With no node admitted, the comparison is never run.
                if kind.is_some_and(|kind| kind != lit.kind()) {
                    return None;
                }
                Proven::Cmp {
                    key: key.clone(),
                    at,
                    op: *op,
                    lit: lit.clone(),
                }
            }
            Kernel::Labeled(label) => Proven::Labeled(resolve(label, graph)?),
            Kernel::Not(k) => Proven::Not(Box::new(new(k)?)),
            Kernel::And(all) => Proven::And(all.iter().map(new).collect::<Option<_>>()?),
            Kernel::Or(all) => Proven::Or(all.iter().map(new).collect::<Option<_>>()?),
        })
    }

    /// Whether the WHERE is true at `node`. `None` only if the node breaks the proof, which
    /// the proof rules out; the caller then evaluates the WHERE.
    ///
    /// A `None` at a leaf is not enough on its own: `AND` and `OR` stop at their first
    /// operand, so an operand that would raise an error in strict mode may never be read here.
    /// The per-graph proof is what rules such nodes out, so keep it with any change to this.
    pub fn test<G: NodePayloads + ?Sized>(&self, graph: &G, node: GNodeId) -> Option<bool> {
        Some(match self {
            Proven::Bool(b) => *b,
            Proven::Cmp { key, at, op, lit } => {
                let property = match at {
                    Some(at) => graph.property_at(node, *at),
                    None => graph.node_property(node, key),
                };
                let order = match (property?, lit) {
                    (NodeProperty::Int(i), Scalar::Int(lit)) => i.cmp(lit),
                    (NodeProperty::Str(s), Scalar::Str(lit)) => s.cmp(lit.as_str()),
                    _ => return None,
                };
                op.holds(order)
            }
            Proven::Labeled(label) => node_has(label, graph, node),
            Proven::Not(k) => !k.test(graph, node)?,
            Proven::And(all) => {
                for k in all {
                    if !k.test(graph, node)? {
                        return Some(false);
                    }
                }
                true
            }
            Proven::Or(all) => {
                for k in all {
                    if k.test(graph, node)? {
                        return Some(true);
                    }
                }
                false
            }
        })
    }
}

/// The kind of a property's value at a node, and so at every node a label admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PropertyKind {
    /// A payload struct whose property is an integer.
    Int,
    /// A payload struct whose property is a string.
    Str,
    /// No such property, or a value of another kind, NULL or MISSING.
    Other,
}

/// What holds for one property at every node a label admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct PropertyFact {
    /// The kind of its value at every one of them, `Other` when they differ, or `None` when the
    /// label admits no node.
    kind: Option<PropertyKind>,
    /// Its position in the payload struct of every one of them, as
    /// [`NodePayloads::property_position`] finds it. `None` when the kind is `Other`, when it is at
    /// another position in some, or when the label admits no node.
    at: Option<usize>,
}

impl PropertyFact {
    /// It proves no comparison, and no other node can change it.
    const OTHER: PropertyFact = PropertyFact {
        kind: Some(PropertyKind::Other),
        at: None,
    };

    /// The fact of the nodes seen so far and `node`.
    fn and<G: NodePayloads + ?Sized>(
        self,
        graph: &G,
        node: GNodeId,
        key: &BindingsName<'_>,
    ) -> PropertyFact {
        let at = graph.property_position(node, key);
        let kind = match at.and_then(|at| graph.property_at(node, at)) {
            Some(NodeProperty::Int(_)) => PropertyKind::Int,
            Some(NodeProperty::Str(_)) => PropertyKind::Str,
            Some(NodeProperty::Other) | None => PropertyKind::Other,
        };
        match self.kind {
            _ if kind == PropertyKind::Other => PropertyFact::OTHER,
            None => PropertyFact {
                kind: Some(kind),
                at,
            },
            Some(before) if before == kind => PropertyFact {
                kind: Some(kind),
                at: self.at.filter(|before| Some(*before) == at),
            },
            Some(_) => PropertyFact::OTHER,
        }
    }
}

/// `label` with its names resolved in `graph`, as the engine resolves a pattern's labels: a
/// name the graph lacks is `Never`. Keep this and [`node_has`] in step with
/// `SimpleGraphEngine::convert_label_filter` and `node_label_matches` in `partiql-graph`:
/// a proof holds only for the nodes the engine tests the WHERE at. `None` for a label expression this does not know, which
/// then proves nothing.
fn resolve<G: NodePayloads + ?Sized>(
    label: &LabelFilter<StringGraphTypes>,
    graph: &G,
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
    })
}

fn node_has<G: NodePayloads + ?Sized>(
    label: &LabelFilter<SimpleGraphTypes>,
    graph: &G,
    node: GNodeId,
) -> bool {
    let labels = graph.topology().labels(GElemRef::Node(node));
    label_filter_matches(label, !labels.is_empty(), &|l| {
        labels.binary_search(l).is_ok()
    })
}

/// A node WHERE expression that has a kernel: its kernel, and the label of its node pattern,
/// which admits every node the engine tests it at.
///
/// A kernel reads the payload of the node it is tested at, whatever variable its property
/// reads name. So it must run only behind the host's
/// check that every read names the bound variable, as the host does.
#[derive(Debug, Clone)]
pub struct KernelHint {
    pub filter: FilterId,
    pub kernel: Kernel,
    pub label: LabelFilter<StringGraphTypes>,
}

/// A kernel proven over one graph value, with its node pattern's label resolved there.
#[derive(Debug)]
pub struct ProvenWhere {
    label: LabelFilter<SimpleGraphTypes>,
    kernel: Proven,
}

impl ProvenWhere {
    /// Whether the WHERE is true at `node`, or `None` when `node` is outside the proof: one
    /// that the pattern's label does not admit, or that breaks it. The caller then evaluates
    /// the WHERE. Checking the label here keeps the kernel sound for any caller, not only
    /// those that test the label first, as matching does.
    pub fn test<G: NodePayloads + ?Sized>(&self, graph: &G, node: GNodeId) -> Option<bool> {
        if !node_has(&self.label, graph, node) {
            return None;
        }
        self.kernel.test(graph, node)
    }
}

/// A test of whether the WHERE of each of `filters` is true at a node, or `None` when one of them has
/// no proof in `proven`. The test gives `None` for a node that breaks the proof.
///
/// Unlike [`ProvenWhere::test`], it does not test the label of the node pattern, which would read
/// each node once more. The caller must give it only nodes that the label admits: at any other node
/// the answer may be wrong. A debug build checks this at every node.
pub fn proven_where<'a, G: NodePayloads + ?Sized>(
    proven: &'a ProvenKernels,
    graph: &'a G,
    filters: &[FilterId],
) -> Option<impl Fn(u64) -> Option<bool> + 'a> {
    let proof = |id: &FilterId| proven.get(id.0 as usize)?.as_ref();
    let wheres: SmallVec<[&ProvenWhere; 2]> = filters.iter().map(proof).collect::<Option<_>>()?;
    Some(move |node| {
        let node = GNodeId::from_u64(node)?;
        for w in &wheres {
            debug_assert!(node_has(&w.label, graph, node));
            if !w.kernel.test(graph, node)? {
                return Some(false);
            }
        }
        Some(true)
    })
}

/// The kernels of a match whose proof holds over its last graph value, by [`FilterId`].
pub type ProvenKernels = Box<[Option<ProvenWhere>]>;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// How many passes over a graph's nodes this thread made to compute shape facts.
    static PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many passes over a graph's nodes this thread made to compute shape facts.
#[cfg(any(test, feature = "test-support"))]
pub fn passes() -> usize {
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
pub const MAX_SHAPE_FACTS: usize = 64;

/// The largest key a kept fact may have, in bytes: `size_of::<LabelKey>()` for each node of
/// its label expression, `size_of::<SeedRead>()` for its property, and the bytes of every
/// name. A fact with a larger key is computed and not kept, so a query with a large label
/// expression, even one of empty names, or a long property name cannot make a graph value
/// hold a copy of it.
pub const MAX_FACT_KEY_SIZE: usize = 1024;

/// The shape facts of one graph value: what kind of value every node a label admits has for a
/// given property, and at which position. They are kept with the graph value
/// ([`SimpleGraph::derived`]), so every plan over the value shares them. A fact depends on the
/// payloads, which graph values that share a topology need not share, so it is kept with the
/// value, not the topology. It does not depend on the mode or the plan.
#[derive(Default)]
pub struct ShapeFacts {
    facts: Mutex<FxHashMap<FactKey, PropertyFact>>,
}

/// What one shape fact is about: property `read` at every node `label` admits.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FactKey {
    label: LabelKey,
    /// The property, compared as name lookup compares it ([`SeedRead`]).
    read: SeedRead,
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
        })
    }
}

impl ShapeFacts {
    /// The fact of each of `needed` at every node `label` admits in `graph`, where `written`
    /// is the label's key, if it has one: the kept facts, and one pass over the nodes for the
    /// others, which are then kept while there is room.
    fn of<G: NodePayloads + ?Sized>(
        graph: &G,
        written: Option<&LabelKey>,
        label: &LabelFilter<SimpleGraphTypes>,
        needed: &[&BindingsName<'static>],
    ) -> Vec<PropertyFact> {
        let facts = graph.derived::<ShapeFacts>();
        let keys: Option<Vec<FactKey>> = written.map(|label| {
            needed
                .iter()
                .map(|key| FactKey {
                    label: label.clone(),
                    read: SeedRead::Property((*key).clone()),
                })
                .collect()
        });
        let known: Vec<Option<PropertyFact>> = match &keys {
            Some(keys) => {
                let kept = facts.facts.lock().unwrap_or_else(PoisonError::into_inner);
                keys.iter().map(|k| kept.get(k).copied()).collect()
            }
            None => vec![None; needed.len()],
        };
        if known.iter().all(Option::is_some) {
            return known.into_iter().flatten().collect();
        }
        // One pass for the facts not kept, with the lock released.
        count_pass();
        let mut pass: Vec<PropertyFact> = known.iter().map(|k| k.unwrap_or_default()).collect();
        let mut more = |node| {
            let mut more = false;
            for ((key, fact), known) in needed.iter().zip(&mut pass).zip(&known) {
                if known.is_none() && *fact != PropertyFact::OTHER {
                    *fact = fact.and(graph, node, key);
                    more = true;
                }
            }
            more
        };
        let topology = graph.topology();
        // Each stops at the first node that no fact needs.
        let _ = match label {
            LabelFilter::Named(label) => topology.labeled_nodes(*label).iter().all(|n| more(*n)),
            _ => topology
                .nodes()
                .filter(|n| node_has(label, graph, *n))
                .all(more),
        };
        if let Some(keys) = keys {
            let mut kept = facts.facts.lock().unwrap_or_else(PoisonError::into_inner);
            for ((key, fact), known) in keys.into_iter().zip(&pass).zip(&known) {
                if known.is_none()
                    && kept.len() < MAX_SHAPE_FACTS
                    && key.size() <= MAX_FACT_KEY_SIZE
                {
                    kept.insert(key, *fact);
                }
            }
        }
        pass
    }
}

/// What the value of a property at every node must be for matches to be grouped by node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Needs {
    /// An integer at every node.
    Int,
    /// An integer at every node, or a string at every node.
    OneKind,
    /// Any value but MISSING. It is only known where the values are as [`Self::OneKind`] needs.
    Present,
}

/// What must hold of a graph value for a graph match to give a row per node of one variable
/// ([`MatchGroup`](crate::lower::MatchGroup)): every node that `label` admits, and so every node
/// the variable binds, has each property, of the kind it needs.
#[derive(Debug, Clone)]
pub struct GroupProof {
    label: LabelFilter<StringGraphTypes>,
    properties: Vec<BindingsName<'static>>,
    needs: Vec<Needs>,
}

impl GroupProof {
    pub(crate) fn new(
        label: LabelFilter<StringGraphTypes>,
        properties: Vec<(BindingsName<'static>, Needs)>,
    ) -> Self {
        let (properties, needs) = properties.into_iter().unzip();
        GroupProof {
            label,
            properties,
            needs,
        }
    }

    /// Whether it holds of `graph`, from the facts kept with it ([`ShapeFacts`]). A graph keeps a
    /// bounded number of facts ([`MAX_SHAPE_FACTS`]), and each call finds any other again with a
    /// pass over the nodes.
    pub fn holds<G: NodePayloads + ?Sized>(&self, graph: &G) -> bool {
        let Some(label) = resolve(&self.label, graph) else {
            return false;
        };
        let written = LabelKey::of(&self.label);
        let read: Vec<_> = self.properties.iter().collect();
        let facts = ShapeFacts::of(graph, written.as_ref(), &label, &read);
        facts
            .iter()
            .zip(&self.needs)
            .all(|(fact, needs)| match fact.kind {
                // With no node admitted, there is no match.
                None | Some(PropertyKind::Int) => true,
                Some(PropertyKind::Str) => *needs != Needs::Int,
                Some(PropertyKind::Other) => false,
            })
    }
}

/// Checks each kernel's proof over `graph`. The hints are grouped by their node pattern's
/// label. Each group reads its facts from [`ShapeFacts`], which makes one pass over the nodes
/// for the facts not yet kept, reading each such property once per admitted node.
pub fn prove<G: NodePayloads + ?Sized>(
    graph: &G,
    hints: &[KernelHint],
    filters: usize,
) -> ProvenKernels {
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
        let mut needed: Vec<&BindingsName<'static>> = vec![];
        for hint in &group {
            hint.kernel.reads(&mut needed);
        }
        let facts = ShapeFacts::of(graph, key.as_ref(), &label, &needed);
        let fact = |key: &BindingsName<'static>| {
            let i = needed.iter().position(|n| *n == key)?;
            facts.get(i).copied()
        };
        for hint in group {
            let slot = table.get_mut(hint.filter.0 as usize);
            if let (Some(slot), Some(kernel)) = (slot, Proven::new(&hint.kernel, graph, &fact)) {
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
    use std::rc::Rc;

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
        let table = prove(&**g, &[hint], 1);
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
        // Another comparison of the same property reads the same fact.
        let eq = cmp("W", CmpOp::Eq, Scalar::Int(7));
        assert_eq!(proven(&g, hint(eq, "A")), Some(true));
        assert_eq!(passes() - before, 1);
        // Another label is another fact. A literal of another kind reads the same one.
        assert_eq!(proven(&g, hint(lt(), "B")), Some(true));
        let s = cmp("w", CmpOp::Eq, Scalar::Str("x".into()));
        assert_eq!(proven(&g, hint(s, "A")), None);
        assert_eq!(passes() - before, 2);
        // A case-sensitive read is its own fact: it reads only that name.
        let sensitive = Kernel::Cmp {
            key: BindingsName::CaseSensitive("w".into()),
            op: CmpOp::Lt,
            lit: Scalar::Int(50),
        };
        assert_eq!(proven(&g, hint(sensitive, "A")), Some(true));
        assert_eq!(passes() - before, 3);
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
        let table = prove(&*g, &[wide], 1);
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
            prove(&*g, &hints, hints.len());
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
        let mixed = Kernel::Or(vec![
            cmp("w", CmpOp::Eq, Scalar::Int(7)),
            cmp("w", CmpOp::Eq, Scalar::Str("x".into())),
        ]);
        assert_eq!(proven(&g, hint(mixed, "A")), None);
        // A NULL is not an integer.
        let g = graph(vec![
            ints(1),
            None,
            Some(Value::from(tuple![("w", Value::Null)])),
        ]);
        assert_eq!(proven(&g, hint(lt(), "A")), None);
    }

    /// What holds for each of `keys` at every node with the label `A`.
    fn facts(graph: &SimpleGraph, keys: &[&BindingsName<'static>]) -> Vec<PropertyFact> {
        let label = resolve(&LabelFilter::Named("A".into()), graph).expect("a label");
        ShapeFacts::of(graph, None, &label, keys)
    }

    /// The position of a property is used only when it is the same in every admitted payload.
    #[test]
    fn a_position_is_that_of_every_admitted_payload() {
        let first = |w: i64| Some(Value::from(tuple![("w", w), ("s", "x")]));
        let second = |w: i64| Some(Value::from(tuple![("s", "x"), ("w", w)]));
        let other_case = |w: i64| Some(Value::from(tuple![("W", 99), ("w", w)]));
        let twice = |w: i64| Some(Value::from(tuple![("w", w), ("w", 99)]));
        let any = key("w");
        let exact = BindingsName::CaseSensitive("w".into());
        // The payloads of nodes 0 and 2, the `A` nodes, and where each name finds `w`.
        for (a, c, at_any, at_exact) in [
            (first(10), first(60), Some(0), Some(0)),
            (second(10), second(60), Some(1), Some(1)),
            (first(10), second(60), None, None),
            (first(10), twice(60), Some(0), Some(0)),
            // `w` finds the integer `W` before it, and `"w"` does not.
            (other_case(10), second(60), None, Some(1)),
            (other_case(10), other_case(60), Some(0), Some(1)),
        ] {
            let g = graph(vec![a, None, c]);
            let fact = |at| PropertyFact {
                kind: Some(PropertyKind::Int),
                at,
            };
            assert_eq!(facts(&g, &[&any, &exact]), [fact(at_any), fact(at_exact)]);
            // With or without a position, the kernel reads what a path step reads.
            for name in [&any, &exact] {
                let lt = Kernel::Cmp {
                    key: name.clone(),
                    op: CmpOp::Lt,
                    lit: Scalar::Int(50),
                };
                let table = prove(&*g, &[hint(lt, "A")], 1);
                let kernel = table[0].as_ref().expect("proven");
                for node in [GNodeId::new(0), GNodeId::new(2)] {
                    let Some(NodeProperty::Int(w)) = g.node_property(node, name) else {
                        panic!("an integer");
                    };
                    assert_eq!(kernel.test(&*g, node), Some(w < 50));
                }
            }
        }
        // A node without the property leaves neither a position nor a kind. Nor does a value of
        // another kind at the same position.
        for last in [tuple![("s", "x")], tuple![("w", "x"), ("s", "x")]] {
            let g = graph(vec![first(10), None, Some(Value::from(last))]);
            assert_eq!(facts(&g, &[&any]), [PropertyFact::OTHER]);
        }
    }

    #[test]
    fn a_proven_kernel_answers_at_admitted_nodes_only() {
        let g = graph(vec![ints(10), ints(60), ints(40)]);
        let table = prove(&*g, &[hint(cmp("w", CmpOp::Lt, Scalar::Int(50)), "A")], 1);
        let k = table[0].as_ref().expect("proven");
        assert_eq!(k.test(&*g, GNodeId::new(0)), Some(true));
        assert_eq!(k.test(&*g, GNodeId::new(2)), Some(true));
        // Node 1 is a B, which the pattern's label does not admit.
        assert_eq!(k.test(&*g, GNodeId::new(1)), None);
    }

    #[test]
    fn the_combinators_give_boolean_logic() {
        let g = graph(vec![Some(Value::from(tuple![("w", 5), ("s", "m")]))]);
        let node = GNodeId::new(0);
        let t = || cmp("w", CmpOp::Eq, Scalar::Int(5));
        let f = || cmp("s", CmpOp::Lt, Scalar::Str("a".into()));
        // The facts of a label that admits no node let every comparison through.
        let unproven = |_: &BindingsName<'static>| Some(PropertyFact::default());
        for (kernel, expected) in [
            (Kernel::Not(Box::new(t())), false),
            (Kernel::And(vec![t(), f()]), false),
            (Kernel::And(vec![t(), t()]), true),
            (Kernel::Or(vec![f(), t()]), true),
            (Kernel::Or(vec![f(), f()]), false),
            (Kernel::Bool(true), true),
            (Kernel::Labeled(LabelFilter::Named("A".into())), true),
            (Kernel::Labeled(LabelFilter::Named("B".into())), false),
            (Kernel::Labeled(LabelFilter::Named("Nope".into())), false),
        ] {
            let p = Proven::new(&kernel, &*g, &unproven).expect("resolves");
            assert_eq!(p.test(&*g, node), Some(expected), "{kernel:?}");
        }
        // A leaf the node breaks gives `None`, and so does an `AND` that reads it.
        let missing = cmp("nope", CmpOp::Eq, Scalar::Int(1));
        let p = Proven::new(&Kernel::And(vec![t(), missing]), &*g, &unproven).expect("resolves");
        assert_eq!(p.test(&*g, node), None);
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
        let table = prove(
            &*g,
            &[hint(cmp("w", CmpOp::Lt, Scalar::Int(50)), "A"), second],
            2,
        );
        assert!(table[0].is_some());
        assert!(table[1].is_none());
    }
}
