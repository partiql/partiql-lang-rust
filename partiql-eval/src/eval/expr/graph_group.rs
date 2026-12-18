//! The argument of an aggregate over a group variable of a graph match, such as the `e.w` of
//! `SUM(e.w)` (SQL/PGQ §6.3 SR 2c, §4.7.5): one value for each element the group binds, in path
//! order.

use crate::error::EvaluationError;
use crate::eval::expr::EvalExpr;
use crate::eval::EvalContext;
use partiql_graph::GraphError;
use partiql_value::datum::{RefFieldView, RefTupleView, TupleDatum};
use partiql_value::{BindingsName, GElemBinding, GPathBinding, GraphVarIndex, List, Value};
use std::borrow::Cow;
use std::fmt::{Debug, Formatter};

/// `element`, evaluated once for each element of the group variable `var`.
#[derive(Debug)]
pub(crate) struct EvalGraphGroup {
    /// The variable's name, as the expression reads it, and its index among the pattern's
    /// variables.
    name: String,
    var: GraphVarIndex,
    element: Box<dyn EvalExpr>,
}

impl EvalGraphGroup {
    pub(crate) fn new(name: String, var: GraphVarIndex, element: Box<dyn EvalExpr>) -> Self {
        EvalGraphGroup { name, var, element }
    }
}

impl EvalExpr for EvalGraphGroup {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        // The analysis pass allows a group variable only in a graph match's aggregates, whose
        // bindings always have it.
        let Some(elements) = bindings.graph_group(self.var) else {
            ctx.add_error(EvaluationError::IllegalState(format!(
                "group variable `{}` has no group binding",
                self.name
            )));
            return Cow::Owned(Value::Missing);
        };
        // Each aggregate reads its group's list again, so each pays for its length.
        if let Some(work) = ctx.graph_work() {
            // Past the limit the query stops with a fatal error, so the list is never used;
            // an empty one keeps the aggregate from adding errors of its own.
            if work.exceeded() {
                return Cow::Owned(Value::from(List::default()));
            }
            if !work.charge(elements.len()) {
                ctx.add_error(
                    GraphError::AggregateLimitExceeded {
                        limit: work.limit(),
                    }
                    .into(),
                );
                return Cow::Owned(Value::from(List::default()));
            }
        }
        let values: List = elements
            .into_iter()
            .map(|element| {
                let one = OneElement {
                    inner: bindings,
                    name: self.name.as_str(),
                    var: self.var,
                    element,
                };
                self.element.evaluate(&one, ctx).into_owned()
            })
            .collect();
        Cow::Owned(Value::from(values))
    }
}

/// The bindings of a match with one group variable bound to one of its elements.
struct OneElement<'a, 'n> {
    inner: &'a dyn RefTupleView<'a, Value>,
    name: &'n str,
    var: GraphVarIndex,
    element: GElemBinding<'a>,
}

impl Debug for OneElement<'_, '_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OneElement")
            .field("var", &self.var)
            .field("inner", &self.inner)
            .finish()
    }
}

impl TupleDatum for OneElement<'_, '_> {
    fn len(&self) -> usize {
        usize::from(self.element.payload().is_some())
    }
}

impl<'b, 'a: 'b> RefTupleView<'b, Value> for OneElement<'a, '_> {
    fn get_val(&self, k: &BindingsName<'_>) -> Option<Cow<'b, Value>> {
        if k.matcher().matches(self.name) {
            return Some(match self.element.payload() {
                Some(payload) => Cow::Borrowed(payload),
                None => Cow::Owned(Value::Missing),
            });
        }
        self.inner.get_val(k)
    }

    fn graph_element(&self, var: GraphVarIndex) -> Option<GElemBinding<'b>> {
        if var == self.var {
            return Some(self.element);
        }
        self.inner.graph_element(var)
    }

    fn graph_path(&self, var: GraphVarIndex) -> Option<GPathBinding<'b>> {
        self.inner.graph_path(var)
    }

    /// The variable bound to its element; an expression reaches other names only by name.
    fn tuple_fields_iter(&'b self) -> Box<dyn Iterator<Item = RefFieldView<'b, Value>> + 'b> {
        Box::new(
            self.element
                .payload()
                .into_iter()
                .map(|payload| RefFieldView {
                    name: Some(self.name),
                    value: Cow::Borrowed(payload),
                }),
        )
    }
}
