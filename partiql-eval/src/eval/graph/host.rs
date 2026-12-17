//! The [`GraphHost`] of `partiql-eval`: the WHERE clauses of a pattern are [`EvalExpr`]s, and the
//! budget is the query's [`GraphWork`].

use crate::error::EvaluationError;
use crate::eval::expr::EvalExpr;
use crate::eval::graph::binding::MatchBindings;
use crate::eval::{EvalContext, GraphWork};
use partiql_graph::{FilterId, GraphHost};
use partiql_value::datum::RefTupleView;
use partiql_value::{GElemRef, GraphIndex, SimpleGraph, Value};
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
        singles: &[(&str, GElemRef)],
        groups: &[(&str, &[GElemRef])],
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::{BasicContext, MapBindings};
    use partiql_catalog::context::SystemContext;
    use partiql_value::datum::DatumTupleRef;
    use partiql_value::{DateTime, GNodeId, GraphBuilder, Tuple};

    #[test]
    fn a_where_the_plan_does_not_have_is_false_with_an_error() {
        let graph = GraphBuilder::new()
            .node("n", Vec::<String>::new(), None)
            .build()
            .expect("graph");
        let index = GraphIndex::build(&graph);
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
            graph: &graph,
            index: &index,
            declared: &declared,
            filters: &[],
            outer: &outer,
            ctx: &ctx,
        };
        let x = [("x", GElemRef::Node(GNodeId(0)))];
        assert!(!host.filter(&[FilterId(0)], &x, &[]));
        let errors: Vec<String> = ctx.errors().iter().map(|e| e.to_string()).collect();
        assert_eq!(
            errors,
            ["Illegal State: invalid graph pattern plan: WHERE 0 is not in the plan"]
        );
        // No filter at all is true.
        assert!(host.filter(&[], &x, &[]));
    }
}
