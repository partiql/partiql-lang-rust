//! The keys of a GROUP BY, as the clauses after it read them.
//!
//! After GROUP BY, an expression that is a key reads that key (spec section 11.2.1, "Direct Use of
//! Grouping Expressions"): after `GROUP BY t.a AS k`, `t.a + 1` is `k + 1`. A group has no `t`.
//!
//! An expression is a key if both lower to the same [`ValueExpr`]. That says nothing about a name:
//! `a`, `t.a` and `T.A` can be one column, and a subquery can bind another `t`. So the names of a key
//! are compared by what they are ([`Source`]), and a column of a key lowers as the key has it,
//! wherever it is read ([`Scope::key_column`]).

use partiql_ast::ast::{CaseSensitivity, Expr, SymbolPrimitive};
use partiql_logical::{Lit, PathComponent, ValueExpr, VarRefType};
use partiql_value::BindingsName;
use std::borrow::Cow;
use std::cell::RefCell;

use super::expr::first_attribute;
use super::scope::{BindingKind, Clause, Cx, Scope, Source};
use super::{symprim_to_binding, Lowerer, Result, VarRefResolution};

/// What an expression reads, by [`Lowerer::recorded`].
#[derive(Debug, Clone)]
pub(super) struct Read {
    pub source: Source,
    /// What it lowers to, in a GROUP BY key outside its subqueries.
    lowered: Option<ValueExpr>,
}

#[derive(Debug, Clone)]
pub(super) struct Key {
    pub name: String,
    pub expr: ValueExpr,
    /// The variables that it reads.
    variables: Vec<SymbolPrimitive>,
}

/// The keys of the GROUP BY of a query level, for the clauses after it.
#[derive(Debug, Clone, Default)]
pub(super) struct GroupKeys {
    pub keys: Vec<Key>,
    /// The columns and variables that the keys read, and what they lower to.
    columns: Vec<(Source, ValueExpr)>,
    /// Second names of keys, by index: a subquery that reads the key binds its first name.
    second_names: RefCell<Vec<(String, usize)>>,
}

impl GroupKeys {
    pub fn push(&mut self, name: String, expr: ValueExpr, reads: Vec<Read>) {
        let mut variables: Vec<SymbolPrimitive> = vec![];
        for read in reads {
            variables.extend(read.source.variable());
            let known = |(column, _): &(Source, _)| column.is_written_as(&read.source);
            if let Some(lowered) = read.lowered {
                if !self.columns.iter().any(known) {
                    self.columns.push((read.source, lowered));
                }
            }
        }
        self.keys.push(Key {
            name,
            expr,
            variables,
        });
    }

    pub fn has_second_names(&self) -> bool {
        !self.second_names.borrow().is_empty()
    }

    /// Each key by name.
    pub fn into_exprs(self) -> impl Iterator<Item = (String, ValueExpr)> {
        let second_names = self.second_names.into_inner().into_iter();
        let seconds: Vec<_> = second_names
            .map(|(name, key)| (name, self.keys[key].expr.clone()))
            .collect();
        let keys = self.keys.into_iter().map(|key| (key.name, key.expr));
        keys.chain(seconds)
    }
}

impl Scope<'_> {
    /// What `source` lowers to after a GROUP BY that has it in a key.
    pub(super) fn key_column(&self, source: &Source) -> Option<&ValueExpr> {
        let level = source.level()?;
        let grouped = self
            .levels()
            .find(|scope| scope.keys.is_some() && scope.level() == level)?;
        let mut columns = grouped.keys.as_ref()?.columns.iter();
        columns
            .find(|(column, _)| column.is_written_as(source))
            .map(|(_, lowered)| lowered)
    }
}

/// A reference to the GROUP BY key `name` of the query level that reads it.
pub(super) fn key_ref(name: &str) -> ValueExpr {
    ValueExpr::VarRef(
        BindingsName::CaseSensitive(Cow::Owned(name.to_string())),
        VarRefType::Local,
    )
}

impl Lowerer<'_> {
    /// Runs `lower`, and gives what the names that it lowers are.
    pub(super) fn recorded<T>(&mut self, lower: impl FnOnce(&mut Self) -> T) -> (T, Vec<Read>) {
        let outer = self.reads.replace(Some(vec![]));
        let lowered = lower(self);
        let reads = self.reads.replace(outer).unwrap_or_default();
        (lowered, reads)
    }

    /// Adds `reads` to those of the open [`Self::recorded`], if there is one.
    pub(super) fn add_reads(&self, reads: impl IntoIterator<Item = Read>) {
        if let Some(open) = &mut *self.reads.borrow_mut() {
            open.extend(reads);
        }
    }

    pub(super) fn read_count(&self) -> usize {
        self.reads.borrow().as_ref().map_or(0, Vec::len)
    }

    pub(super) fn drop_reads_after(&self, count: usize) {
        if let Some(open) = &mut *self.reads.borrow_mut() {
            open.truncate(count);
        }
    }

    pub(super) fn add_read(&self, source: Source, lowered: &ValueExpr, cx: &Cx<'_>) {
        let lowered = (cx.clause == Clause::GroupBy).then(|| lowered.clone());
        self.add_reads([Read { source, lowered }]);
    }

    /// `expr`, or a reference to the GROUP BY key that it is, in this query or one around it. The names
    /// in `expr` are the reads after the first `reads`.
    ///
    /// The parts of `expr` were replaced before it, so with the keys `t.a` and `t.a IS NULL`, `t.a IS NULL` tests the
    /// first key and nothing reads the second one directly. PartiQL Kotlin 1.9.0 does the same.
    pub(super) fn key_or(
        &mut self,
        expr: ValueExpr,
        reads: usize,
        cx: &Cx<'_>,
    ) -> Result<ValueExpr> {
        // The operands of LIMIT and OFFSET are the same for every row
        if cx.clause == Clause::Limit {
            return Ok(expr);
        }
        let level = cx.scope.level();
        for (i, scope) in cx.scope.levels().enumerate() {
            let Some(group) = &scope.keys else {
                continue;
            };
            let own = scope.level() == level;
            let hidden = |name: &SymbolPrimitive| {
                let mut inner = cx.scope.levels().take(i);
                inner.any(|scope| scope.has(name))
            };
            // In a subquery, an expression with a variable that the subquery binds is not the key
            let is_key = |key: &Key| {
                key.expr == expr
                    && (own || (!key.variables.is_empty() && !key.variables.iter().any(hidden)))
            };
            let Some(index) = group.keys.iter().position(is_key) else {
                continue;
            };
            self.drop_reads_after(reads);
            if self.trial {
                // Only the reads count
                return Ok(ValueExpr::Lit(Box::new(Lit::Missing)));
            }
            let name = &group.keys[index].name;
            if own {
                return Ok(key_ref(name));
            }
            let symbol = SymbolPrimitive {
                value: name.clone(),
                case: CaseSensitivity::CaseInsensitive,
            };
            let name = if hidden(&symbol) {
                let mut second_names = group.second_names.borrow_mut();
                match second_names.iter().find(|(_, key)| *key == index) {
                    Some((name, _)) => name.clone(),
                    None => {
                        let name = self.fresh_name(BindingKind::FromAs).value;
                        second_names.push((name.clone(), index));
                        name
                    }
                }
            } else {
                name.clone()
            };
            // The evaluator binds the variables of the queries around this one as globals
            let kind = match self.resolution {
                VarRefResolution::Dynamic => VarRefType::Global,
                VarRefResolution::Static => VarRefType::Local,
            };
            return Ok(ValueExpr::VarRef(
                BindingsName::CaseSensitive(name.into()),
                kind,
            ));
        }
        Ok(expr)
    }

    /// Whether `a` and `b` are one column or variable, as `t.a` and `t.A` are.
    pub(super) fn is_same_column(&self, a: &Expr, b: &Expr, cx: &Cx<'_>) -> bool {
        match (self.column(a, cx), self.column(b, cx)) {
            (Ok(Some(a)), Ok(Some(b))) => a.is_written_as(&b),
            _ => false,
        }
    }

    /// The column or variable that `expr` is as a whole.
    pub(super) fn column(&self, expr: &Expr, cx: &Cx<'_>) -> Result<Option<Source>> {
        Ok(match expr {
            Expr::VarRef(var) => Some(self.source(&var.node, cx)?),
            Expr::Path(path) if path.node.steps.len() == 1 => {
                match (&*path.node.root, first_attribute(&path.node)) {
                    (Expr::VarRef(root), Some(name)) => self.source(&root.node, cx)?.step(name),
                    _ => None,
                }
            }
            _ => None,
        })
    }
}

/// `root.name`.
pub(super) fn attribute(root: ValueExpr, name: &SymbolPrimitive) -> Result<ValueExpr> {
    Ok(ValueExpr::Path(
        Box::new(root),
        vec![PathComponent::Key(symprim_to_binding(name)?)],
    ))
}
