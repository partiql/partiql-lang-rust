//! GROUP BY names a SELECT alias, as in `SELECT t.a + 1 AS x ... GROUP BY x`.
//!
//! The two specifications differ on it:
//! - In SQL:2023 part 2, 7.13 SR 1, a GROUP BY key is a column of the FROM. It is never an alias.
//! - The PartiQL spec, section 11.2.4 "Aliases from SELECT clause", rewrites a key that is an alias to
//!   the aliased expression, whatever the FROM has.
//!
//! SQL comes first here, so a query that is valid SQL keeps its SQL answer: an alias is used only
//! in a query that is not valid without it. This differs from the PartiQL text for a query such as
//! `SELECT 1 AS b, COUNT(*) ... GROUP BY b`, which counts per value of the column `b`. Without a
//! schema, a name that nothing binds counts as a column. A name is the alias if the catalog says that
//! the only table has no such column, or if it is a variable of an enclosing query or a table: that
//! is what the name reads otherwise, and it is the same for every row.
//!
//! An item is valid without its alias if all that it reads of the rows is in keys. Nothing here
//! decides what a name is: the item is lowered as if no key were an alias, only to see what its
//! names are by [`Lowerer::source`] and which of its parts are keys by [`Lowerer::key_or`].

use partiql_ast::ast::{
    Expr, FromLetKind, FromSource, GroupKey, ProjectItem, ProjectionKind, ScopeQualifier, Select,
    SymbolPrimitive,
};
use partiql_catalog::catalog::SharedCatalog;

use super::group_keys::Read;
use super::scope::{names_match, BindingKind, Clause, Cx, Scope, Source};
use super::{symprim_to_binding, Lowerer, Result};

/// The SELECT item that a GROUP BY key names.
#[derive(Clone, Copy)]
pub(super) struct NamedItem<'q> {
    pub index: usize,
    pub expr: &'q Expr,
    /// The item is the column that the key is without the alias, as in `SELECT t.b AS b ...
    /// GROUP BY b`: both readings are the same.
    pub same_column: bool,
    /// The key is not a column: it is a table, or something of an enclosing query.
    outside: bool,
}

/// An item that was lowered only to see what it reads.
pub(super) struct Trial {
    /// An item with an aggregate cannot be a key.
    pub has_aggregate: bool,
    pub needs_alias: bool,
    pub reads: Vec<Read>,
}

impl Lowerer<'_> {
    /// The SELECT item that `key` names: none if it is not only a name, if it has an `AS`, or if a FROM
    /// variable has its name. `cx` is that of the keys.
    pub(super) fn named_item<'q>(
        &self,
        select: &'q Select,
        key: &GroupKey,
        cx: &Cx<'_>,
    ) -> Result<Option<NamedItem<'q>>> {
        let (Expr::VarRef(var), None) = (&*key.expr, &key.as_alias) else {
            return Ok(None);
        };
        let name = &var.node.name;
        if var.node.qualifier != ScopeQualifier::Unqualified || cx.scope.has(name) {
            return Ok(None);
        }
        let Some((index, expr)) = item_named(select, name) else {
            return Ok(None);
        };
        let source = self.source(&var.node, cx)?;
        // An item `t.b` says that `t` has a column `b`. SQL reads that, whatever else is named `b`
        let same_column = self.column(expr, cx)?.is_some_and(|item| {
            let column = cx.scope.implicit_attr(name);
            item.is_same(&source) || column.is_some_and(|column| item.is_same(&column))
        });
        let outside = match source {
            Source::Table(_) | Source::PropertyGraph => true,
            source => source
                .level()
                .is_some_and(|level| level != cx.scope.level()),
        };
        Ok(Some(NamedItem {
            index,
            expr,
            same_column,
            outside: outside && !same_column,
        }))
    }

    /// Whether the query is valid without the alias of `item`, which `key` names. `scope` has the names
    /// from before GROUP BY, and `grouped` those after it if no key is an alias.
    pub(super) fn needs_alias(
        &mut self,
        select: &Select,
        key: &GroupKey,
        item: &NamedItem<'_>,
        scope: &Scope<'_>,
        grouped: &Scope<'_>,
    ) -> Result<Trial> {
        let cx = Cx::new(grouped, Clause::Select).aggregates_over(scope);
        let mut trial = self.try_item(item.expr, cx)?;
        let level = scope.level();
        let reads_other_columns = trial.reads.iter().any(|read| {
            // A key or a graph variable is no column
            let is_column = !matches!(&read.source, Source::Binding { kind, .. }
                if !matches!(kind, BindingKind::FromAs | BindingKind::FromAt));
            is_column && read.source.level() == Some(level)
        });
        trial.needs_alias =
            reads_other_columns || item.outside || lacks_column(select, key, self.catalog);
        Ok(trial)
    }

    /// Lowers `item` only to see what it reads. A trial in a trial lowers each item once
    /// ([`Lowerer::lower_group_by`]), so the time does not double with each level of nesting.
    fn try_item(&mut self, item: &Expr, cx: Cx<'_>) -> Result<Trial> {
        let (fresh_ids, agg_ids) = (self.fresh_ids, self.agg_ids);
        let (errors, aggs) = (self.errors.len(), self.aggs.len());
        let outer = std::mem::replace(&mut self.trial, true);
        let (lowered, reads) = self.recorded(|this| this.lower_select_item(item, cx.coerce(true)));
        self.trial = outer;
        let has_aggregate = self.aggs.len() > aggs;
        self.aggs.truncate(aggs);
        self.errors.truncate(errors);
        (self.fresh_ids, self.agg_ids) = (fresh_ids, agg_ids);
        lowered?;
        Ok(Trial {
            has_aggregate,
            needs_alias: false,
            reads,
        })
    }
}

/// The first SELECT item whose `AS` is `name`, and its index.
fn item_named<'q>(select: &'q Select, name: &SymbolPrimitive) -> Option<(usize, &'q Expr)> {
    let ProjectionKind::ProjectList(items) = &select.project.node.kind else {
        return None;
    };
    items.iter().enumerate().find_map(|(i, item)| {
        let ProjectItem::ProjectExpr(item) = &item.node else {
            return None;
        };
        let alias = item.as_alias.as_ref()?;
        names_match(name, &alias.value).then_some((i, &*item.expr))
    })
}

/// Whether the catalog says that the only table of the FROM has no column with the name of `key`.
fn lacks_column(select: &Select, key: &GroupKey, catalog: &dyn SharedCatalog) -> bool {
    let Expr::VarRef(var) = &*key.expr else {
        return false;
    };
    let name = &var.node.name;
    let Some(FromSource::FromLet(from)) = select.from.as_ref().map(|from| &from.node.source) else {
        return false;
    };
    let (FromLetKind::Scan, Expr::VarRef(table)) = (&from.node.kind, &*from.node.expr) else {
        return false;
    };
    let row = symprim_to_binding(&table.node.name)
        .ok()
        .and_then(|table| catalog.resolve_binding_type(&table))
        .and_then(|table| table.ty().element_type()?.expect_struct().ok());
    row.is_some_and(|row| {
        row.is_closed() && row.fields().all(|field| !names_match(name, field.name()))
    })
}
