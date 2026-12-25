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
//! schema, a name that nothing binds counts as a column. If the catalog says that the only table
//! has no such column, the name is the alias.

use partiql_ast::ast::{
    CallAgg, Expr, FromLet, FromLetKind, FromSource, GroupKey, Path, PathStep, ProjectItem,
    ProjectionKind, Query, ScopeQualifier, Select, SymbolPrimitive, VarRef,
};
use partiql_ast::visit::{Traverse, Visit, Visitor};
use partiql_catalog::catalog::SharedCatalog;
use rustc_hash::{FxHashMap, FxHashSet};

use super::scope::{names_match, BindingKind, Scope};
use super::{infer_alias, symprim_to_binding};

/// The SELECT item that a GROUP BY key names.
pub(super) struct NamedItem<'q> {
    pub index: usize,
    /// The name of the key.
    pub name: &'q SymbolPrimitive,
    pub expr: &'q Expr,
    /// The item is the column that the key is without the alias, as in `SELECT t.b AS b ...
    /// GROUP BY b`: both readings are the same.
    pub same_column: bool,
    /// The item can only be the key by its alias: it reads a column that is not a key, or the key
    /// is not a column.
    pub needs_alias: bool,
}

/// For each GROUP BY key of `select`, the SELECT item it names. `scope` has the names from before
/// GROUP BY. A key names no item when it is not only a name, when it has an `AS`, when a variable
/// has its name, or when the item has an aggregate.
pub(super) fn named_items<'q>(
    select: &'q Select,
    keys: &[&'q GroupKey],
    group_as: Option<&'q SymbolPrimitive>,
    scope: &Scope<'_>,
    catalog: &dyn SharedCatalog,
) -> Vec<Option<NamedItem<'q>>> {
    let from = single_from(scope);
    let mut readable = FxHashSet::default();
    for key in keys {
        readable.extend(column(&key.expr, scope));
        // After GROUP BY, a key is read by its name too.
        let name = key.as_alias.clone().or_else(|| infer_alias(&key.expr));
        readable.extend(name.map(|name| Column::new(from.clone(), &name)));
    }
    readable.extend(group_as.map(|name| Column::new(from.clone(), name)));

    // Whether an item has an aggregate, and whether it reads a column that is not a key, by index.
    let mut visited = FxHashMap::default();
    let named_item = |key: &&'q GroupKey| {
        let (Expr::VarRef(var), None) = (&*key.expr, &key.as_alias) else {
            return None;
        };
        let VarRef { name, qualifier } = &var.node;
        let ProjectionKind::ProjectList(items) = &select.project.node.kind else {
            return None;
        };
        if *qualifier != ScopeQualifier::Unqualified || scope.binds(name) {
            return None;
        }
        let (index, expr) = items.iter().enumerate().find_map(|(i, item)| {
            let ProjectItem::ProjectExpr(item) = &item.node else {
                return None;
            };
            let alias = item.as_alias.as_ref()?;
            names_match(name, &alias.value).then_some((i, &*item.expr))
        })?;

        let (aggregate, reads_other_columns) = *visited.entry(index).or_insert_with(|| {
            let mut reads = Reads::new(&readable, scope, catalog);
            expr.visit(&mut reads);
            (reads.aggregate, reads.other_columns)
        });
        (!aggregate).then(|| NamedItem {
            index,
            name,
            expr,
            same_column: column(expr, scope) == column(&key.expr, scope),
            needs_alias: reads_other_columns || lacks_column(select, name, catalog),
        })
    };
    keys.iter().map(named_item).collect()
}

/// A variable, or an attribute of one: `t`, `t.a`, or `a` where `t` is the only FROM item. Names
/// are in lowercase, so two columns that differ only in case are one here: that keeps the SQL
/// answer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Column {
    variable: Option<String>,
    name: String,
}

impl Column {
    fn new(variable: Option<String>, name: &SymbolPrimitive) -> Self {
        Column {
            variable,
            name: name.value.to_lowercase(),
        }
    }
}

/// The name of the only FROM item, in lowercase.
fn single_from(scope: &Scope<'_>) -> Option<String> {
    let mut items = scope
        .bindings_from(0)
        .iter()
        .filter(|b| b.kind == BindingKind::FromAs);
    match (items.next(), items.next()) {
        (Some(from), None) => Some(from.name.value.to_lowercase()),
        _ => None,
    }
}

/// Whether the FROM of the query binds `name`.
fn binds(scope: &Scope<'_>, name: &SymbolPrimitive) -> bool {
    let mut bindings = scope.bindings_from(0).iter();
    bindings.any(|b| names_match(name, &b.name.value))
}

fn column(expr: &Expr, scope: &Scope<'_>) -> Option<Column> {
    match expr {
        Expr::VarRef(var) => Some(bare_column(&var.node.name, scope)),
        Expr::Path(path) if path.node.steps.len() == 1 => path_column(&path.node, scope),
        _ => None,
    }
}

fn bare_column(name: &SymbolPrimitive, scope: &Scope<'_>) -> Column {
    let variable = match binds(scope, name) {
        true => None,
        false => single_from(scope),
    };
    Column::new(variable, name)
}

/// The column `t.a` that `path` starts with.
fn path_column(path: &Path, scope: &Scope<'_>) -> Option<Column> {
    let (Expr::VarRef(root), Some(PathStep::PathProject(step))) = (&*path.root, path.steps.first())
    else {
        return None;
    };
    let Expr::VarRef(attribute) = &*step.index else {
        return None;
    };
    let variable = root.node.name.value.to_lowercase();
    binds(scope, &root.node.name).then(|| Column::new(Some(variable), &attribute.node.name))
}

/// Whether the catalog says that the only table of the FROM has no column `name`.
fn lacks_column(select: &Select, name: &SymbolPrimitive, catalog: &dyn SharedCatalog) -> bool {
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

/// What an expression reads of the rows that GROUP BY groups, other than the columns in
/// `readable`.
///
/// In a subquery, only a variable of the FROM is such a read: a bare name there is taken as the
/// subquery's own. A variable of an enclosing query is the same for every row, so it is not one.
struct Reads<'q, 'a> {
    readable: &'a FxHashSet<Column>,
    scope: &'a Scope<'a>,
    catalog: &'a dyn SharedCatalog,
    /// A name that is not a read by itself: the `a` of `t.a`, or a `t` whose `t.a` is readable.
    skip: Option<&'q VarRef>,
    other_columns: bool,
    aggregate: bool,
    /// The open queries nested in the expression, from the outermost.
    nested: Vec<NestedQuery>,
}

/// A query nested in the expression: the variables read in it, and the names that its FROM binds.
#[derive(Default)]
struct NestedQuery {
    reads: Vec<Column>,
    names: FxHashSet<Column>,
}

impl<'q, 'a> Reads<'q, 'a> {
    fn new(
        readable: &'a FxHashSet<Column>,
        scope: &'a Scope<'a>,
        catalog: &'a dyn SharedCatalog,
    ) -> Self {
        Reads {
            readable,
            scope,
            catalog,
            skip: None,
            other_columns: false,
            aggregate: false,
            nested: vec![],
        }
    }

    fn is_table(&self, name: &SymbolPrimitive) -> bool {
        symprim_to_binding(name).is_ok_and(|n| self.catalog.resolve_binding_type(&n).is_some())
    }
}

impl<'q> Visitor<'q> for Reads<'q, '_> {
    fn enter_query(&mut self, _: &'q Query) -> Traverse {
        self.nested.push(NestedQuery::default());
        Traverse::Continue
    }

    fn exit_query(&mut self, _: &'q Query) -> Traverse {
        let NestedQuery { mut reads, names } = self.nested.pop().unwrap_or_default();
        reads.retain(|read| !names.contains(read));
        match self.nested.last_mut() {
            Some(outer) => outer.reads.append(&mut reads),
            None => self.other_columns |= !reads.is_empty(),
        }
        Traverse::Continue
    }

    fn enter_from_let(&mut self, from: &'q FromLet) -> Traverse {
        let name = from.as_alias.clone().or_else(|| infer_alias(&from.expr));
        let names = name.iter().chain(&from.at_alias);
        if let Some(query) = self.nested.last_mut() {
            let names = names.map(|name| Column::new(None, name));
            query.names.extend(names);
        }
        Traverse::Continue
    }

    fn enter_call_agg(&mut self, _: &'q CallAgg) -> Traverse {
        self.aggregate |= self.nested.is_empty();
        Traverse::Continue
    }

    fn enter_path(&mut self, path: &'q Path) -> Traverse {
        if let Expr::VarRef(root) = &*path.root {
            if path_column(path, self.scope).is_some_and(|c| self.readable.contains(&c)) {
                self.skip = Some(&root.node);
            }
        }
        Traverse::Continue
    }

    fn enter_path_step(&mut self, step: &'q PathStep) -> Traverse {
        if let PathStep::PathProject(step) = step {
            if let Expr::VarRef(attribute) = &*step.index {
                self.skip = Some(&attribute.node);
            }
        }
        Traverse::Continue
    }

    fn enter_var_ref(&mut self, var: &'q VarRef) -> Traverse {
        if self.skip.take().is_some_and(|skip| std::ptr::eq(skip, var)) {
            return Traverse::Continue;
        }
        let read = bare_column(&var.name, self.scope);
        if self.readable.contains(&read) {
            return Traverse::Continue;
        }
        match (self.nested.last_mut(), binds(self.scope, &var.name)) {
            (Some(query), true) => query.reads.push(read),
            (Some(_), false) => {}
            (None, true) => self.other_columns = true,
            (None, false) => {
                let outside = self.scope.binds(&var.name) || self.is_table(&var.name);
                self.other_columns |= !outside;
            }
        }
        Traverse::Continue
    }
}
