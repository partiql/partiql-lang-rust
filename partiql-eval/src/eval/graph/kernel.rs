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
//! is evaluated as before. The proof is per graph value and plan, not per node.

use crate::eval::graph::plan::{label_filter_matches, LabelFilter};
use crate::eval::graph::simple_graph::types::SimpleGraphTypes;
use crate::eval::graph::string_graph::StringGraphTypes;
use partiql_graph::FilterId;
use partiql_value::{BindingsName, GElemRef, GNodeId, SimpleGraph, Value};
use std::cell::RefCell;
use std::rc::{Rc, Weak};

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

/// The kind of a property's value at every node a label admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PropertyKind {
    /// Every node has a payload struct whose property is an integer.
    Int,
    /// Every node has a payload struct whose property is a string.
    Str,
    /// Some node has no such property, or a value of another kind, NULL or MISSING.
    Other,
}

/// The kind of property `key` at every node of `graph` that `label` admits: one pass over the
/// payloads. A label that admits no node gives `Int` and `Str` alike, so it is reported as the
/// kind asked for, `want`.
fn property_kind(
    graph: &SimpleGraph,
    label: &LabelFilter<SimpleGraphTypes>,
    key: &BindingsName<'_>,
    want: PropertyKind,
) -> PropertyKind {
    let mut kind = None;
    for node in graph.topology().nodes() {
        if !node_has(label, graph, node) {
            continue;
        }
        let here = match graph.payload(GElemRef::Node(node)) {
            Some(Value::Tuple(tuple)) => match tuple.get(key) {
                Some(Value::Integer(_)) => PropertyKind::Int,
                Some(Value::String(_)) => PropertyKind::Str,
                _ => return PropertyKind::Other,
            },
            _ => return PropertyKind::Other,
        };
        if *kind.get_or_insert(here) != here {
            return PropertyKind::Other;
        }
    }
    kind.unwrap_or(want)
}

/// `label` with its names resolved in `graph`, as the engine resolves a pattern's labels: a
/// name the graph lacks is `Never`. `None` for a label expression this does not know, which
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

/// The kernels of a match whose proof holds over its last graph value, by [`FilterId`].
pub(crate) type ProvenKernels = Box<[Option<Proven>]>;

/// The proven kernels of the last graph value a match ran over. A match keeps one, so each
/// proof is checked once per graph value and plan. The shape statistics behind a proof are
/// computed for it and not kept. Like building a seed index, checking a proof is not charged
/// to the budget: it reads each admitted node's payload once per property its kernel reads. It keeps the graph by a weak reference and compares it by pointer, as the seed
/// cache does.
#[derive(Debug, Default)]
pub(crate) struct KernelCache {
    last: RefCell<Option<(Weak<SimpleGraph>, Rc<ProvenKernels>)>>,
}

impl KernelCache {
    /// The kernels of `hints` proven over `graph`, among `filters` WHERE expressions.
    pub(crate) fn proven(
        &self,
        graph: &Rc<SimpleGraph>,
        hints: &[KernelHint],
        filters: usize,
    ) -> Rc<ProvenKernels> {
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

/// Checks each kernel's proof over `graph`: one shape pass per property each kernel reads.
fn prove(graph: &SimpleGraph, hints: &[KernelHint], filters: usize) -> ProvenKernels {
    let mut table: Vec<Option<Proven>> = (0..filters).map(|_| None).collect();
    for hint in hints {
        let Some(label) = resolve(&hint.label, graph) else {
            continue;
        };
        let mut reads = vec![];
        hint.kernel.reads(&mut reads);
        let holds = reads
            .into_iter()
            .all(|(key, want)| property_kind(graph, &label, key, want) == want);
        if let (true, Some(slot)) = (holds, table.get_mut(hint.filter.0 as usize)) {
            *slot = Proven::new(&hint.kernel, graph);
        }
    }
    table.into_boxed_slice()
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_value::{tuple, GraphBuilder};

    fn graph(payloads: Vec<Option<Value>>) -> SimpleGraph {
        let mut g = GraphBuilder::new();
        for (i, p) in payloads.into_iter().enumerate() {
            let label = if i.is_multiple_of(2) { "A" } else { "B" };
            g = g.node(format!("n{i}"), [label], p);
        }
        g.build().expect("graph")
    }

    fn w() -> BindingsName<'static> {
        BindingsName::CaseInsensitive("w".into())
    }

    #[test]
    fn a_kind_holds_only_when_every_admitted_node_has_it() {
        let ints = |n: i64| Some(Value::from(tuple![("w", n)]));
        let g = graph(vec![
            ints(1),
            None,
            ints(3),
            Some(Value::from(tuple![("w", "x")])),
        ]);
        let a = resolve(&LabelFilter::Named("A".into()), &g).expect("label");
        let b = resolve(&LabelFilter::Named("B".into()), &g).expect("label");
        let int = PropertyKind::Int;
        assert_eq!(property_kind(&g, &a, &w(), int), PropertyKind::Int);
        // Node 1 has no payload.
        assert_eq!(property_kind(&g, &b, &w(), int), PropertyKind::Other);
        assert_eq!(
            property_kind(&g, &LabelFilter::Always, &w(), int),
            PropertyKind::Other
        );
        // A label the graph lacks admits no node.
        let none = resolve(&LabelFilter::Named("C".into()), &g).expect("label");
        assert_eq!(
            property_kind(&g, &none, &w(), PropertyKind::Str),
            PropertyKind::Str
        );
        let g = graph(vec![ints(1), Some(Value::from(tuple![("w", Value::Null)]))]);
        assert_eq!(
            property_kind(&g, &LabelFilter::Always, &w(), int),
            PropertyKind::Other
        );
    }

    #[test]
    fn a_kernel_is_proven_per_graph_and_label() {
        let ints = |n: i64| Some(Value::from(tuple![("w", n)]));
        let g = Rc::new(graph(vec![ints(10), ints(60), ints(40), None]));
        let lt = Kernel::Cmp {
            key: w(),
            op: CmpOp::Lt,
            lit: Scalar::Int(50),
        };
        let hint = |label: &str| KernelHint {
            filter: FilterId(0),
            kernel: lt.clone(),
            label: LabelFilter::Named(label.into()),
        };
        let cache = KernelCache::default();
        let proven = cache.proven(&g, &[hint("A")], 1);
        let k = proven[0].as_ref().expect("proven over A");
        assert_eq!(k.test(&g, GNodeId::new(0)), Some(true));
        assert_eq!(k.test(&g, GNodeId::new(2)), Some(true));
        // Node 3, a B with no payload, is outside the proof.
        assert!(KernelCache::default().proven(&g, &[hint("B")], 1)[0].is_none());
        // A string literal needs string values.
        let mut text = hint("A");
        text.kernel = Kernel::Cmp {
            key: w(),
            op: CmpOp::Eq,
            lit: Scalar::Str("x".into()),
        };
        assert!(KernelCache::default().proven(&g, &[text], 1)[0].is_none());
    }
}
