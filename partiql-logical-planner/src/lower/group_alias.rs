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
//! An item is valid without its alias if it reads only keys that are columns, or if it is one whole
//! key. An expression with such a key inside it, as in `SELECT (t.a + 1) * 2 AS b ... GROUP BY
//! t.a + 1, b`, is not valid without the alias yet, so there `b` is the alias.

use partiql_ast::ast::{
    CallAgg, Expr, FromLet, FromLetKind, FromSource, GraphMatch, GraphMatchEdge, GraphMatchNode,
    GraphPathPattern, GraphPathSubPattern, GroupByExpr, GroupKey, JoinSpec, Path, PathStep,
    ProjectExpr, ProjectItem, ProjectionKind, Query, ScopeQualifier, Select, SortSpec,
    SymbolPrimitive, VarRef, WhereClause,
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
    /// The key is not a column: the catalog says so, or its name is one from outside of the query
    /// ([`is_outside`]).
    pub not_a_column: bool,
}

/// For each GROUP BY key of `select`, the SELECT item it names. `scope` has the names from before
/// GROUP BY. A key names no item when it is not only a name, when it has an `AS`, when a FROM
/// variable has its name, or when the item has an aggregate.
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
        let column = column(&key.expr, scope);
        if let Expr::VarRef(var) = &*key.expr {
            // Such a key is not a column, unless its item says that it is
            let is_item = |(_, item): (_, &Expr)| self::column(item, scope) == column;
            if is_outside(scope, &var.node.name, catalog)
                && !item_named(select, &var.node.name).is_some_and(is_item)
            {
                continue;
            }
        }
        readable.extend(column);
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
        if *qualifier != ScopeQualifier::Unqualified || binds(scope, name) {
            return None;
        }
        let (index, expr) = item_named(select, name)?;
        let (aggregate, reads_other_columns) = *visited.entry(index).or_insert_with(|| {
            let mut reads = Reads::new(select, &readable, scope, catalog);
            expr.visit(&mut reads);
            (reads.aggregate, reads.other_columns)
        });
        let same_column = column(expr, scope) == column(&key.expr, scope);
        let not_a_column = lacks_column(select, name, catalog)
            || (!same_column && is_outside(scope, name, catalog));
        (!aggregate).then(|| NamedItem {
            index,
            name,
            expr,
            same_column,
            needs_alias: reads_other_columns || not_a_column,
            not_a_column,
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
    let variable = if binds(scope, name) {
        None
    } else {
        single_from(scope)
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

/// Whether `name` is a variable of an enclosing query or a table, and not a FROM variable. Without a
/// schema, that is what `name` reads, not a column.
fn is_outside(scope: &Scope<'_>, name: &SymbolPrimitive, catalog: &dyn SharedCatalog) -> bool {
    !binds(scope, name) && (scope.binds(name) || is_table(name, catalog))
}

fn is_table(name: &SymbolPrimitive, catalog: &dyn SharedCatalog) -> bool {
    symprim_to_binding(name).is_ok_and(|name| catalog.resolve_binding_type(&name).is_some())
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

/// Whether an item of the FROM is only `name`. That is a table, also if the catalog does not know it.
fn has_table(source: &FromSource, name: &SymbolPrimitive) -> bool {
    match source {
        FromSource::FromLet(from) => match &*from.node.expr {
            Expr::VarRef(table) => names_match(name, &table.node.name.value),
            _ => false,
        },
        FromSource::Join(join) => {
            has_table(&join.node.left, name) || has_table(&join.node.right, name)
        }
        _ => false,
    }
}

/// What an expression reads of the rows that GROUP BY groups, other than the columns in
/// `readable`.
///
/// In a subquery, only a variable of the FROM is such a read, and only if the subquery does not bind
/// its name: another bare name there is taken as the subquery's own. A variable of an enclosing
/// query is the same for every row, so it is not one.
struct Reads<'q, 'a> {
    /// The SELECT of the expression.
    select: &'a Select,
    readable: &'a FxHashSet<Column>,
    scope: &'a Scope<'a>,
    catalog: &'a dyn SharedCatalog,
    /// A name that is not a read by itself: the `a` of `t.a`, or a `t` whose `t.a` is readable.
    skip: Option<&'q VarRef>,
    other_columns: bool,
    aggregate: bool,
    /// The open queries and graph matches nested in the expression, from the outermost.
    nested: Vec<Nested>,
}

/// A query or a graph match nested in the expression: the variables read in it, and the names that
/// it binds in FROM, GROUP BY or its graph pattern.
///
/// A clause sees the names that are bound before it: a FROM item those to its left, WHERE and the
/// GROUP BY keys those of FROM. The visitor goes to SELECT first, which sees all of them, as HAVING
/// and ORDER BY do.
#[derive(Default)]
struct Nested {
    reads: Vec<Column>,
    names: FxHashSet<Column>,
    /// The number of `reads` before the open clause.
    before_clause: usize,
    /// The reads of the closed clauses that `names` did not have.
    outer: Vec<Column>,
    /// The names of the SELECT items that are not that variable themselves, each with whether a
    /// GROUP BY key can name it: it has an `AS` and no aggregate. A sort key can name any.
    items: Vec<(SymbolPrimitive, bool)>,
    /// Whether the last of `items` is open.
    in_item: bool,
}

impl<'q, 'a> Reads<'q, 'a> {
    fn new(
        select: &'a Select,
        readable: &'a FxHashSet<Column>,
        scope: &'a Scope<'a>,
        catalog: &'a dyn SharedCatalog,
    ) -> Self {
        Reads {
            select,
            readable,
            scope,
            catalog,
            skip: None,
            other_columns: false,
            aggregate: false,
            nested: vec![],
        }
    }

    fn enter_nested(&mut self) -> Traverse {
        self.nested.push(Nested::default());
        Traverse::Continue
    }

    /// Passes on the reads of the innermost nested query, except for the names that it binds.
    fn exit_nested(&mut self) -> Traverse {
        let query = self.nested.pop().expect("a query that was entered");
        let reads = query.reads.into_iter();
        let reads = reads.filter(|read| !query.names.contains(read));
        for read in reads.chain(query.outer) {
            self.read(read);
        }
        Traverse::Continue
    }

    /// Starts a clause of the innermost nested query that does not see the names bound after it.
    fn enter_clause(&mut self) -> Traverse {
        if let Some(query) = self.nested.last_mut() {
            query.before_clause = query.reads.len();
        }
        Traverse::Continue
    }

    fn exit_clause(&mut self) -> Traverse {
        if let Some(query) = self.nested.last_mut() {
            let reads = query.reads.drain(query.before_clause..);
            let reads = reads.filter(|read| !query.names.contains(read));
            query.outer.extend(reads);
        }
        Traverse::Continue
    }

    /// Adds names that the innermost nested query binds.
    fn bind<'n>(&mut self, names: impl IntoIterator<Item = &'n SymbolPrimitive>) -> Traverse {
        if let Some(query) = self.nested.last_mut() {
            let names = names.into_iter().map(|name| Column::new(None, name));
            query.names.extend(names);
        }
        Traverse::Continue
    }

    /// Reads a variable of the FROM, unless a nested query binds its name.
    fn read(&mut self, variable: Column) {
        match self.nested.last_mut() {
            Some(query) => query.reads.push(variable),
            None => self.other_columns = true,
        }
    }

    /// A sort key or a GROUP BY key that is only the name of a SELECT item is that item, not a
    /// variable of an enclosing query.
    fn skip_item(&mut self, key: &'q Expr, is_sort_key: bool) -> Traverse {
        if let (Expr::VarRef(key), Some(query)) = (key, self.nested.last()) {
            let mut items = query.items.iter();
            if key.node.qualifier == ScopeQualifier::Unqualified
                && items.any(|(item, group_by)| {
                    (is_sort_key || *group_by) && names_match(&key.node.name, &item.value)
                })
            {
                self.skip = Some(&key.node);
            }
        }
        Traverse::Continue
    }
}

impl<'q> Visitor<'q> for Reads<'q, '_> {
    fn enter_query(&mut self, _: &'q Query) -> Traverse {
        self.enter_nested()
    }

    fn exit_query(&mut self, _: &'q Query) -> Traverse {
        self.exit_nested()
    }

    fn enter_graph_match(&mut self, _: &'q GraphMatch) -> Traverse {
        self.enter_nested()
    }

    fn exit_graph_match(&mut self, _: &'q GraphMatch) -> Traverse {
        self.exit_nested()
    }

    fn enter_from_let(&mut self, from: &'q FromLet) -> Traverse {
        if let Expr::VarRef(table) = &*from.expr {
            // `FROM t` is the table `t`, if there is one, before it is the variable
            let from = self.select.from.as_ref();
            let name = &table.node.name;
            if table.node.qualifier == ScopeQualifier::Unqualified
                && (is_table(name, self.catalog)
                    || from.is_some_and(|from| has_table(&from.node.source, name)))
            {
                self.skip = Some(&table.node);
            }
        }
        self.enter_clause()
    }

    fn exit_from_let(&mut self, from: &'q FromLet) -> Traverse {
        self.exit_clause();
        let name = from.as_alias.clone().or_else(|| infer_alias(&from.expr));
        self.bind(name.iter().chain(&from.at_alias))
    }

    fn enter_join_spec(&mut self, _: &'q JoinSpec) -> Traverse {
        self.enter_clause()
    }

    fn exit_join_spec(&mut self, _: &'q JoinSpec) -> Traverse {
        self.exit_clause()
    }

    fn enter_where_clause(&mut self, _: &'q WhereClause) -> Traverse {
        self.enter_clause()
    }

    fn exit_where_clause(&mut self, _: &'q WhereClause) -> Traverse {
        self.exit_clause()
    }

    fn enter_group_by_expr(&mut self, _: &'q GroupByExpr) -> Traverse {
        self.enter_clause()
    }

    fn exit_group_by_expr(&mut self, group_by: &'q GroupByExpr) -> Traverse {
        self.exit_clause();
        for key in &group_by.keys {
            let name = key.node.as_alias.clone();
            self.bind(&name.or_else(|| infer_alias(&key.node.expr)));
        }
        self.bind(&group_by.group_as_alias)
    }

    fn enter_project_expr(&mut self, item: &'q ProjectExpr) -> Traverse {
        let name = item.as_alias.clone().or_else(|| infer_alias(&item.expr));
        let name = name.filter(|name| match &*item.expr {
            Expr::VarRef(var) => !names_match(&var.node.name, &name.value),
            _ => true,
        });
        if let Some(query) = self.nested.last_mut() {
            query.in_item = name.is_some();
            query
                .items
                .extend(name.map(|name| (name, item.as_alias.is_some())));
        }
        Traverse::Continue
    }

    fn exit_project_expr(&mut self, _: &'q ProjectExpr) -> Traverse {
        if let Some(query) = self.nested.last_mut() {
            query.in_item = false;
        }
        Traverse::Continue
    }

    fn enter_group_key(&mut self, key: &'q GroupKey) -> Traverse {
        // With an `AS`, a key names no item
        match key.as_alias {
            Some(_) => Traverse::Continue,
            None => self.skip_item(&key.expr, false),
        }
    }

    fn enter_sort_spec(&mut self, spec: &'q SortSpec) -> Traverse {
        self.skip_item(&spec.expr, true)
    }

    fn enter_graph_match_node(&mut self, node: &'q GraphMatchNode) -> Traverse {
        self.bind(&node.variable)
    }

    fn enter_graph_match_edge(&mut self, edge: &'q GraphMatchEdge) -> Traverse {
        self.bind(&edge.variable)
    }

    fn enter_graph_path_pattern(&mut self, path: &'q GraphPathPattern) -> Traverse {
        self.bind(&path.variable)
    }

    fn enter_graph_path_sub_pattern(&mut self, path: &'q GraphPathSubPattern) -> Traverse {
        self.bind(&path.variable)
    }

    fn enter_call_agg(&mut self, _: &'q CallAgg) -> Traverse {
        match self.nested.last_mut() {
            None => self.aggregate = true,
            Some(query) if query.in_item => {
                if let Some((_, group_by)) = query.items.last_mut() {
                    *group_by = false;
                }
            }
            Some(_) => {}
        }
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
        if binds(self.scope, &var.name) {
            self.read(read);
        } else if self.nested.is_empty() {
            self.other_columns |= !is_outside(self.scope, &var.name, self.catalog);
        }
        Traverse::Continue
    }
}
