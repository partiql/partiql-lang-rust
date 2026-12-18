//! The [`GraphHost`] of `partiql-eval`: the WHERE clauses of a pattern are [`EvalExpr`]s, and the
//! budget is the query's [`GraphWork`].

use crate::error::EvaluationError;
use crate::eval::expr::EvalExpr;
use crate::eval::graph::binding::MatchBindings;
use crate::eval::graph::seed::{SeedCache, SeedHint};
use crate::eval::{EvalContext, GraphWork};
use partiql_graph::{FilterId, GraphHost};
use partiql_value::datum::RefTupleView;
use partiql_value::{GElemRef, GNodeId, SimpleGraph, Value};
use std::fmt::{Debug, Formatter};
use std::rc::Rc;

/// One evaluation of a graph match: its graph, its WHERE clauses by [`FilterId`], and the row
/// and context it is evaluated in.
pub(crate) struct EvalHost<'a, 'o> {
    pub(crate) graph: &'a Rc<SimpleGraph>,
    /// The variables the pattern declares.
    pub(crate) declared: &'a [String],
    /// The expressions of the pattern's WHERE clauses; a [`FilterId`] is an index into it.
    pub(crate) filters: &'a [Box<dyn EvalExpr>],
    /// The row of the enclosing query, which the pattern's WHERE clauses can read.
    pub(crate) outer: &'o dyn RefTupleView<'o, Value>,
    pub(crate) ctx: &'a dyn EvalContext,
    /// The WHERE clauses that can seed a path's head, and the indexes that answer them.
    pub(crate) seeds: &'a [SeedHint],
    pub(crate) seed_cache: &'a SeedCache,
    /// Whether the match runs in strict mode, where a MISSING read makes a seed index not exact.
    pub(crate) strict: bool,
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
        let mut bindings = MatchBindings::new(self.graph, self.declared, self.outer);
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

    fn seed(&self, variable: &str, filter: FilterId) -> Option<Vec<GNodeId>> {
        let hint = self.seeds.iter().find(|hint| hint.filter == filter)?;
        if !hint.reads(variable) {
            return None;
        }
        // The read is evaluated as the scan evaluates the WHERE: with only the head bound.
        let index =
            self.seed_cache
                .index(self.graph, hint, self.strict, self.ctx, |node, quiet| {
                    let mut bindings = MatchBindings::new(self.graph, self.declared, self.outer);
                    bindings.bind(variable, GElemRef::Node(node));
                    hint.expr.evaluate(&bindings, quiet).into_owned()
                })?;
        index.lookup(&hint.key).map(<[GNodeId]>::to_vec)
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
        let graph = std::rc::Rc::new(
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
            graph: &graph,
            declared: &declared,
            filters: &[],
            outer: &outer,
            ctx: &ctx,
            seeds: &[],
            seed_cache: &SeedCache::default(),
            strict: false,
        };
        let x = [("x", GElemRef::Node(GNodeId::new(0)))];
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
