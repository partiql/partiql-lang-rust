//! The [`GraphHost`] of `partiql-eval`: the WHERE clauses of a pattern are [`EvalExpr`]s, and the
//! budget is the query's [`GraphWork`].

use crate::error::EvaluationError;
use crate::eval::expr::EvalExpr;
use crate::eval::graph::binding::{ElementRef, MatchBindings};
use crate::eval::{EvalContext, GraphWork};
use partiql_graph::{FilterId, GraphHost};
use partiql_value::datum::RefTupleView;
use partiql_value::{GraphIndex, SimpleGraph, Value};
use std::fmt::{Debug, Formatter};

/// One evaluation of a graph match: its graph, its WHERE clauses by [`FilterId`], and the row
/// and context it is evaluated in.
pub(crate) struct EvalHost<'a, 'o> {
    pub(crate) graph: &'a SimpleGraph,
    pub(crate) index: &'a GraphIndex,
    /// The variables the pattern declares.
    pub(crate) declared: &'a [String],
    /// The expressions of the pattern's WHERE clauses; a [`FilterId`] is an index into it.
    pub(crate) filters: &'a [Box<dyn EvalExpr>],
    /// The row of the enclosing query, which the pattern's WHERE clauses can read.
    pub(crate) outer: &'o dyn RefTupleView<'o, Value>,
    pub(crate) ctx: &'a dyn EvalContext,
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
    fn max_graph_bindings(&self) -> usize {
        self.ctx.max_graph_bindings()
    }

    fn graph_work(&self) -> Option<&GraphWork> {
        self.ctx.graph_work()
    }

    fn filter(
        &self,
        filters: &[FilterId],
        singles: &[(&str, ElementRef)],
        groups: &[(&str, &[ElementRef])],
    ) -> bool {
        let mut bindings =
            MatchBindings::new(self.graph, self.declared, self.outer).with_index(self.index);
        for (name, element) in singles {
            bindings.bind(name, *element);
        }
        for (name, list) in groups {
            bindings.bind_group(name, list);
        }
        filters.iter().all(|id| {
            let Some(expr) = self.filters.get(id.0 as usize) else {
                self.ctx.add_error(EvaluationError::IllegalState(format!(
                    "invalid graph pattern plan: WHERE {} is not in the plan",
                    id.0
                )));
                return false;
            };
            matches!(
                expr.evaluate(&bindings, self.ctx).as_ref(),
                Value::Boolean(true)
            )
        })
    }
}
