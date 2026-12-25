//! Seed indexes for the head of a path: the indexes live in [`partiql_graph::seed`], which
//! `partiql-vm` shares; this module holds a plan's seed hints, its handle on their answers,
//! and the context that evaluates a read with its errors noted.

use crate::error::EvaluationError;
use crate::eval::expr::EvalExpr;
use crate::eval::{EvalContext, GraphWork};
use delegate::delegate;
use partiql_catalog::context::{Bindings, SessionContext, SystemContext};
pub(crate) use partiql_graph::seed::{
    SeedAnswer, SeedIndex, SeedIndexes, SeedKey, SeedRead, SeedValue,
};
use partiql_graph::FilterId;
use partiql_value::{BindingsName, SimpleGraph, Value};
use std::any::Any;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::fmt::{Debug, Formatter};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Weak as ArcWeak};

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

/// A plan's handle on the final seed answer of one of its hints over the graph value it last
/// saw: the exact index, held weakly, or "scan", for an index that is not exact, a read past
/// [`MAX_SEED_READS`](partiql_graph::seed::MAX_SEED_READS) or a name longer than
/// [`MAX_SEED_NAME_SIZE`](partiql_graph::seed::MAX_SEED_NAME_SIZE). A seed ask over the same
/// graph value then takes no lock. It is plan-local, as the plan itself is, and keeps neither
/// the graph value nor the index alive.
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
    fn session_binding<'a>(&'a self, name: &BindingsName<'_>) -> Option<Cow<'a, Value>> {
        self.inner.session_binding(name)
    }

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
    use partiql_value::GraphBuilder;

    fn graph_of(n: u32) -> SimpleGraph {
        let mut g = GraphBuilder::new();
        for i in 0..n {
            g = g.node(format!("n{i}"), Vec::<String>::new(), None);
        }
        g.build().expect("graph")
    }

    fn ask_index(graph: &SimpleGraph) -> Option<Arc<SeedIndex>> {
        SeedIndexes::answer(graph, &SeedRead::ElementId, false, |node| {
            SeedValue::Key(SeedKey::Int(node.index() as i64))
        })
        .index()
    }

    #[test]
    fn a_memo_answers_only_for_its_graph_and_keeps_nothing_alive() {
        let a = Rc::new(graph_of(2));
        let b = Rc::new(graph_of(2));
        let ask = |g: &SimpleGraph| ask_index(g);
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
}
