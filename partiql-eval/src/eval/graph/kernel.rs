//! Proven kernels for node WHERE clauses: the kernels and their proofs live in
//! [`partiql_graph::kernel`], which `partiql-vm` shares; this module keeps a plan's handle on
//! the kernels proven over the last graph value a match ran over.

pub(crate) use partiql_graph::kernel::{prove, proven_where, KernelHint, ProvenKernels};
use partiql_value::SimpleGraph;
use std::cell::RefCell;
use std::rc::{Rc, Weak};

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
        let proven = Rc::new(prove(&**graph, hints, filters));
        *last = Some((Rc::downgrade(graph), proven.clone()));
        proven
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_graph::kernel::{CmpOp, Kernel, Scalar};
    use partiql_graph::plan::LabelFilter;
    use partiql_graph::FilterId;
    use partiql_value::{tuple, BindingsName, GraphBuilder, Value};

    #[test]
    fn nothing_is_proven_with_an_error_or_no_hints() {
        let g = Rc::new(
            GraphBuilder::new()
                .node("n0", ["A"], Some(Value::from(tuple![("w", 1)])))
                .build()
                .expect("graph"),
        );
        let hint = || KernelHint {
            filter: FilterId(0),
            kernel: Kernel::Cmp {
                key: BindingsName::CaseInsensitive("w".into()),
                op: CmpOp::Lt,
                lit: Scalar::Int(50),
            },
            label: LabelFilter::Named("A".into()),
        };
        assert!(KernelCache::default().proven(&g, &[hint()], 1, false)[0].is_some());
        assert!(KernelCache::default()
            .proven(&g, &[hint()], 1, true)
            .is_empty());
        assert!(KernelCache::default().proven(&g, &[], 1, false).is_empty());
    }
}
