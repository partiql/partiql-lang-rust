//! Lexical scopes and variable-reference resolution.
//!
//! A [`Scope`] holds the names one query level binds, in declaration order, and borrows the
//! scope of the enclosing query. Lowering builds it clause by clause (FROM, then GROUP BY), so
//! at any point it holds exactly the names visible to the clause being lowered: a FROM item's
//! source sees the items before it but not itself, and GROUP BY keys are visible only to the
//! clauses after GROUP BY.

use partiql_ast::ast::{CaseSensitivity, Expr, ScopeQualifier, SymbolPrimitive, VarRef};
use partiql_ast_passes::error::AstTransformError;
use partiql_ast_passes::graph::find_graph_name;
use partiql_logical::{Lit, PathComponent, ValueExpr, VarRefType};
use partiql_value::BindingsName;
use std::rc::Rc;

use super::group_keys::{attribute, GroupKeys};
use super::{symprim_to_binding, Lowerer, Position, Result, VarRefResolution, MAX_COPIED_NODES};
use crate::graph_ddl::quoted;

/// The clause an expression belongs to; selects the name-resolution rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Clause {
    /// The source expression of a FROM item.
    From,
    /// A join's `ON` predicate.
    On,
    Where,
    GroupBy,
    Having,
    Select,
    OrderBy,
    Limit,
    /// A predicate inside a graph `MATCH` pattern.
    Graph,
    /// The argument of an aggregate.
    AggregateArgument,
    /// An expression query, e.g. a top-level `1 + 2`.
    Value,
    /// The value of an UPDATE's SET.
    Set,
}

/// What introduced a [`Binding`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BindingKind {
    /// A FROM item's `AS` name.
    FromAs,
    /// A FROM item's `AT` name.
    FromAt,
    /// A GROUP BY key.
    GroupKey,
    /// A GROUP BY's `GROUP AS` name.
    GroupAs,
    /// A node or edge variable of a `(g MATCH ...)` pattern, which binds to payloads.
    Graph,
    /// An element variable of a `GRAPH_TABLE`, which binds to a node or an edge.
    GraphElement,
}

#[derive(Debug, Clone)]
pub(super) struct Binding {
    pub name: SymbolPrimitive,
    /// The name was generated (`_1`, ...) because the query gave none.
    pub generated: bool,
    pub kind: BindingKind,
    /// For a variable of a graph pattern, each way the pattern spells the name.
    pub spellings: Vec<SymbolPrimitive>,
}

impl Binding {
    /// Whether `name` finds it.
    fn is_named(&self, name: &SymbolPrimitive) -> bool {
        names_match(name, &self.name.value)
            || self.spellings.iter().any(|s| names_match(name, &s.value))
    }
}

/// The names bound by one query level (or graph pattern), plus the enclosing scope. A query level has
/// one scope that is not a graph pattern's, also while its FROM is lowered.
#[derive(Debug, Default)]
pub(super) struct Scope<'p> {
    parent: Option<&'p Scope<'p>>,
    bindings: Vec<Binding>,
    /// The scope of a graph pattern's variables. It is part of its parent's query level.
    graph: bool,
    /// The GROUP BY keys, for the clauses after GROUP BY.
    pub keys: Option<Rc<GroupKeys>>,
}

impl<'p> Scope<'p> {
    pub fn new(parent: Option<&'p Scope<'p>>) -> Self {
        Scope {
            parent,
            bindings: vec![],
            graph: false,
            keys: None,
        }
    }

    /// The scope of a graph pattern's variables, inside the query level of `parent`.
    pub fn graph(parent: &'p Scope<'p>) -> Self {
        Scope {
            parent: Some(parent),
            bindings: vec![],
            graph: true,
            keys: None,
        }
    }

    /// The bindings of this scope's query level: its own, then, for a graph pattern's scope,
    /// those of the enclosing scopes up to the first that is not a graph pattern's.
    pub fn query_level_bindings(&self) -> Vec<&Binding> {
        let mut bindings = vec![];
        for level in self.levels() {
            bindings.extend(&level.bindings);
            if !level.graph {
                break;
            }
        }
        bindings
    }

    /// A scope with the same parent and only the first `len` bindings of `self`, before GROUP BY.
    pub fn prefix(&self, len: usize) -> Scope<'p> {
        Scope {
            parent: self.parent,
            bindings: self.bindings[..len].to_vec(),
            graph: self.graph,
            keys: None,
        }
    }

    pub fn bind(&mut self, name: SymbolPrimitive, generated: bool, kind: BindingKind) {
        self.bindings.push(Binding {
            name,
            generated,
            kind,
            spellings: vec![],
        });
    }

    /// Binds a variable of a graph pattern, which the pattern spells in each of `spellings`.
    pub fn bind_graph(
        &mut self,
        name: &SymbolPrimitive,
        spellings: &[SymbolPrimitive],
        kind: BindingKind,
    ) {
        self.bindings.push(Binding {
            name: name.clone(),
            generated: false,
            kind,
            spellings: spellings.to_vec(),
        });
    }

    pub fn len(&self) -> usize {
        self.bindings.len()
    }

    /// Bindings of `self` from index `from` on.
    pub fn bindings_from(&self, from: usize) -> &[Binding] {
        &self.bindings[from..]
    }

    /// This scope, then each enclosing scope.
    pub(super) fn levels(&self) -> impl Iterator<Item = &Scope<'p>> {
        std::iter::successors(Some(self), |s| s.parent)
    }

    /// Whether this scope itself has a binding named `name`.
    pub(super) fn has(&self, name: &SymbolPrimitive) -> bool {
        self.bindings.iter().any(|b| b.is_named(name))
    }

    /// Whether any visible binding is named `name`.
    fn binds(&self, name: &SymbolPrimitive) -> bool {
        self.levels().any(|scope| scope.has(name))
    }

    /// Whether an enclosing query binds `name`.
    fn enclosing_query_binds(&self, name: &SymbolPrimitive) -> bool {
        let own = self.levels().take_while(|level| level.graph).count() + 1;
        self.levels()
            .nth(own)
            .is_some_and(|enclosing| enclosing.binds(name))
    }

    /// The number of query levels up to this one. A graph pattern is part of its query's level.
    pub(super) fn level(&self) -> usize {
        self.levels().filter(|scope| !scope.graph).count()
    }

    /// The innermost visible binding named `name`; an error if `name` finds several variables of a
    /// graph pattern.
    fn binding(&self, name: &SymbolPrimitive) -> Result<Option<Source>> {
        for scope in self.levels() {
            let at = match scope.graph {
                true => find_graph_name(name, scope.bindings.iter().map(|b| &b.spellings[..]))?,
                false => scope.bindings.iter().position(|b| b.is_named(name)),
            };
            if let Some(binding) = at.map(|at| &scope.bindings[at]) {
                return Ok(Some(Source::Binding {
                    level: scope.level(),
                    kind: binding.kind,
                    name: binding.name.clone(),
                }));
            }
        }
        Ok(None)
    }

    /// `name` as an attribute of a FROM variable of the innermost level that has any. GROUP BY keys
    /// and `AT` names are not candidates.
    pub(super) fn implicit_attr(&self, name: &SymbolPrimitive) -> Option<Source> {
        self.levels().find_map(|scope| {
            let from = match scope.variable_names().as_slice() {
                [] => return None,
                [from] => Some((*from).clone()),
                _ => None,
            };
            Some(Source::Attribute {
                level: scope.level(),
                from,
                attribute: name.clone(),
            })
        })
    }

    /// The names of the FROM variables of this scope.
    fn variable_names(&self) -> Vec<&String> {
        let from = self.bindings.iter();
        let from = from.filter(|b| b.kind == BindingKind::FromAs);
        from.map(|b| &b.name.value).collect()
    }

    /// The error for a bare name that may be an attribute of several FROM variables.
    fn ambiguous(&self, name: &SymbolPrimitive) -> AstTransformError {
        let mut from = self.levels().map(Scope::variable_names);
        let candidates = from.find(|from| !from.is_empty()).unwrap_or_default();
        AstTransformError::AmbiguousReference {
            name: name.value.clone(),
            candidates: candidates.into_iter().cloned().collect(),
        }
    }
}

/// What a name is ([`Lowerer::source`]).
#[derive(Debug, Clone)]
pub(super) enum Source {
    /// A binding of the query level `level` ([`Scope::level`]).
    Binding {
        level: usize,
        kind: BindingKind,
        name: SymbolPrimitive,
    },
    /// An attribute of the FROM variable `from`. If the FROM has several items, a bare name may be an
    /// attribute of any of them, and `from` is `None`.
    Attribute {
        level: usize,
        from: Option<String>,
        attribute: SymbolPrimitive,
    },
    /// A table.
    Table(SymbolPrimitive),
    PropertyGraph,
    /// Nothing known. It is read as a global.
    Unknown,
}

impl Source {
    /// `<self>.<attribute>`, if `self` is a FROM variable.
    pub fn step(&self, attribute: &SymbolPrimitive) -> Option<Source> {
        match self {
            Source::Binding {
                level,
                kind: BindingKind::FromAs | BindingKind::FromAt,
                name,
            } => Some(Source::Attribute {
                level: *level,
                from: Some(name.value.clone()),
                attribute: attribute.clone(),
            }),
            _ => None,
        }
    }

    /// The query level that has it.
    pub fn level(&self) -> Option<usize> {
        match self {
            Source::Binding { level, .. } | Source::Attribute { level, .. } => Some(*level),
            _ => None,
        }
    }

    /// The variable that it is or is an attribute of.
    pub fn variable(&self) -> Option<SymbolPrimitive> {
        let name = match self {
            Source::Binding { name, .. } => &name.value,
            Source::Attribute {
                from: Some(name), ..
            } => name,
            _ => return None,
        };
        Some(SymbolPrimitive {
            value: name.clone(),
            case: CaseSensitivity::CaseInsensitive,
        })
    }

    /// The variable of a graph pattern that it is, by the name that the rows of the match have, and
    /// the query level that has it.
    fn graph_variable(&self) -> Option<(&SymbolPrimitive, usize)> {
        match self {
            Source::Binding {
                level,
                kind: BindingKind::Graph | BindingKind::GraphElement,
                name,
            } => Some((name, *level)),
            _ => None,
        }
    }

    /// Whether both are one. Attributes that differ only in case are.
    pub fn is_same(&self, other: &Source) -> bool {
        self.compare(other, |a, b| unicase::eq(&a.value, &b.value))
    }

    /// Whether both are one, and lower to one: `"a"` is only `a`, and `a` can be `A`.
    pub fn is_written_as(&self, other: &Source) -> bool {
        self.compare(other, |a, b| a.case == b.case && names_match(a, &b.value))
    }

    fn compare(
        &self,
        other: &Source,
        same: impl Fn(&SymbolPrimitive, &SymbolPrimitive) -> bool,
    ) -> bool {
        match (self, other) {
            (
                Source::Binding { level, name, .. },
                Source::Binding {
                    level: l, name: n, ..
                },
            ) => level == l && name == n,
            (
                Source::Attribute {
                    level,
                    from,
                    attribute,
                },
                Source::Attribute {
                    level: l,
                    from: f,
                    attribute: a,
                },
            ) => level == l && from == f && same(attribute, a),
            (Source::Table(a), Source::Table(b)) => same(a, b),
            _ => false,
        }
    }
}

/// Where an expression is being lowered.
#[derive(Debug, Clone, Copy)]
pub(super) struct Cx<'s> {
    pub scope: &'s Scope<'s>,
    pub clause: Clause,
    /// Whether this position expects a single value, so a scalar-position SQL `SELECT`
    /// subquery here is coerced to its single value (spec section 9.1).
    pub coerce: bool,
    /// The SELECT list, each item's alias and expression, when lowering the ORDER BY of a SELECT
    /// query.
    pub select_aliases: Option<&'s [(String, ValueExpr)]>,
    /// Where aggregate arguments resolve: the scope before GROUP BY, since an aggregate's
    /// argument is evaluated on each input row of its group, not on the group.
    pub aggregate_scope: Option<&'s Scope<'s>>,
    /// Whether this is the first name of a path.
    pub path_root: bool,
}

impl<'s> Cx<'s> {
    pub fn new(scope: &'s Scope<'s>, clause: Clause) -> Self {
        Cx {
            scope,
            clause,
            coerce: false,
            select_aliases: None,
            aggregate_scope: None,
            path_root: false,
        }
    }

    pub fn aggregates_over(self, aggregate_scope: &'s Scope<'s>) -> Self {
        Cx {
            aggregate_scope: Some(aggregate_scope),
            ..self
        }
    }

    /// Where this is, for the error about an aggregate that cannot be here. `in_aggregate_clause` is
    /// whether an enclosing query has this in a clause that can hold its aggregates.
    pub fn aggregate_place(&self, in_aggregate_clause: bool) -> String {
        let place = match self.clause {
            Clause::From => "FROM",
            Clause::On => "ON",
            Clause::Where => "WHERE",
            Clause::GroupBy => "GROUP BY",
            Clause::Having => "HAVING",
            Clause::Select => "SELECT",
            Clause::OrderBy => "the ORDER BY of a query that is not a SELECT",
            Clause::Limit => "LIMIT or OFFSET",
            Clause::Graph => "the MATCH or COLUMNS of a graph query",
            Clause::AggregateArgument => "the argument of another aggregate",
            Clause::Value => "an expression outside a SELECT query",
            Clause::Set => "the SET of an UPDATE",
        };
        match self.clause {
            Clause::Where | Clause::On if in_aggregate_clause => {
                format!("the {place} of a subquery, and one over the outer query is not supported there")
            }
            _ => place.to_string(),
        }
    }

    pub fn coerce(self, coerce: bool) -> Self {
        Cx { coerce, ..self }
    }

    /// The expression of the first SELECT-list item whose alias is `name`, in ORDER BY.
    ///
    /// TODO: partiql-lang-kotlin reports `VAR_REF_AMBIGUOUS` when several items have the alias.
    pub fn select_alias(&self, name: &SymbolPrimitive) -> Option<&'s ValueExpr> {
        self.select_aliases
            .into_iter()
            .flatten()
            .find(|(alias, _)| names_match(name, alias))
            .map(|(_, expr)| expr)
    }
}

/// Whether reference `name` matches `binding`: exactly if the reference is quoted, else
/// case-insensitively.
pub(super) fn names_match(name: &SymbolPrimitive, binding: &str) -> bool {
    match name.case {
        CaseSensitivity::CaseSensitive => name.value == binding,
        _ => unicase::eq(name.value.as_str(), binding),
    }
}

fn push_unique(lookups: &mut Vec<ValueExpr>, expr: ValueExpr) {
    if !lookups.contains(&expr) {
        lookups.push(expr);
    }
}

fn local(name: &SymbolPrimitive) -> Result<ValueExpr> {
    Ok(ValueExpr::VarRef(
        symprim_to_binding(name)?,
        VarRefType::Local,
    ))
}

fn global(name: &SymbolPrimitive) -> Result<ValueExpr> {
    Ok(ValueExpr::VarRef(
        symprim_to_binding(name)?,
        VarRefType::Global,
    ))
}

impl Lowerer<'_> {
    /// In ORDER BY, a SELECT alias that no visible binding shadows stands for its projected
    /// expression, and for nothing else: a row where that is `MISSING` does not read an attribute
    /// of the same name. An alias that is the whole sort key is not shadowed
    /// ([`Self::lower_sort_key`]).
    ///
    /// Reading an alias inside a larger key, as in `ORDER BY -x`, is a deliberate extension: the
    /// spec defines only a key that is the whole alias, and partiql-lang-kotlin expands only that.
    /// So in `SELECT -t.a AS a ... ORDER BY a + 0`, `a` is the alias, not the attribute `t.a`:
    /// without a schema, lowering does not know that `t` has it.
    pub(super) fn resolve_var(&self, var: &VarRef, cx: &Cx<'_>) -> Result<ValueExpr> {
        if let Some(expr) = cx.select_alias(&var.name) {
            if !cx.scope.binds(&var.name) {
                return self.copy_select_item(expr);
            }
        }
        let source = self.source(var, cx)?;
        let lowered = match (cx.scope.key_column(&source), self.resolution) {
            (Some(lowered), _) => Ok(lowered.clone()),
            (None, VarRefResolution::Dynamic) => self.resolve_dynamic(var, &source, cx),
            (None, VarRefResolution::Static) => self.resolve_static(&var.name, &source, cx),
        };
        let lowered = match lowered {
            // The item is lowered again, which reports it
            Err(_) if self.trial => global(&var.name)?,
            lowered => lowered?,
        };
        self.add_read(source, &lowered, cx);
        Ok(lowered)
    }

    /// A copy of a SELECT item's expression, for an ORDER BY name that stands for it; an error past
    /// [`MAX_COPIED_NODES`].
    pub(super) fn copy_select_item(&self, expr: &ValueExpr) -> Result<ValueExpr> {
        if self.trial {
            // The reads of the item are known
            return Ok(ValueExpr::Lit(Box::new(Lit::Missing)));
        }
        let copied = self.copied.get().saturating_add(expr.node_count());
        self.copied.set(copied);
        if copied > MAX_COPIED_NODES {
            return Err(AstTransformError::LimitExceeded(format!(
                "the ORDER BY keys repeat too many SELECT expressions, or too large ones \
                 (limit: {MAX_COPIED_NODES} expression nodes)"
            )));
        }
        Ok(expr.clone())
    }

    /// What `var` is. This is the one place that decides it: [`VarRefResolution::Static`] reads just
    /// that, and [`VarRefResolution::Dynamic`] also keeps the readings that only a row can rule out.
    ///
    /// Order (spec section 10; partiql-lang-kotlin's `TypeEnv`): an unqualified name in a FROM
    /// source is a table first, then a visible binding; anywhere else (or with `@`) a visible
    /// binding comes first. Failing both, outside FROM it is an attribute of the FROM variables of
    /// the innermost query that has any.
    pub(super) fn source(&self, var: &VarRef, cx: &Cx<'_>) -> Result<Source> {
        let name = &var.name;
        let table_first = match var.qualifier {
            ScopeQualifier::Unqualified => cx.clause == Clause::From,
            ScopeQualifier::Qualified => false,
            _ => {
                return Err(AstTransformError::NotYetImplemented(
                    "scope qualifier".into(),
                ))
            }
        };
        let binding = symprim_to_binding(name)?;
        let is_table = self.position != Position::ElementProperty
            && self.catalog.resolve_binding_type(&binding).is_some();
        // A table has no attributes, so only the catalog can say that the `t` of `FROM t.a` is one
        let is_from_item = table_first && !cx.path_root;
        let is_unknown_table = is_from_item && self.unknown_tables.borrow().contains(&binding);
        if table_first && is_table || is_unknown_table {
            return Ok(Source::Table(name.clone()));
        }
        if let Some(binding) = cx.scope.binding(name)? {
            return Ok(binding);
        }
        if is_table {
            return Ok(Source::Table(name.clone()));
        }
        // `FROM t1, t2` joins two tables; it never means `t1.t2`.
        if cx.clause != Clause::From {
            if let Some(attribute) = cx.scope.implicit_attr(name) {
                return Ok(attribute);
            }
        }
        // Last, since a graph has a meaning only inside a graph match ([`Self::property_graph`]),
        // so its name hides no variable and no attribute
        if self.catalog.is_property_graph(&binding) {
            return Ok(Source::PropertyGraph);
        }
        if is_from_item {
            // `FROM t` reads a table `t` that the catalog does not have, so the next `FROM t` does too
            self.unknown_tables.borrow_mut().push(binding);
        }
        Ok(Source::Unknown)
    }

    /// The table named `name`: a global if the catalog does not have it.
    fn table(&self, name: &SymbolPrimitive) -> Result<ValueExpr> {
        let binding = symprim_to_binding(name)?;
        if self.unknown_tables.borrow().contains(&binding) {
            return global(name);
        }
        let mut tables = self.tables.borrow_mut();
        if !tables.contains(&binding) {
            tables.push(binding.clone());
        }
        Ok(self.catalog_object(binding))
    }

    /// The object of the catalog named `name`.
    pub(super) fn catalog_object(&self, name: BindingsName<'static>) -> ValueExpr {
        ValueExpr::DBRef(partiql_logical::DBRef {
            catalog: self.catalog.name().to_string(),
            path: vec![name],
        })
    }

    /// The property graph that `expr`, the graph of a match, names. An unqualified name is a
    /// property graph before it is a table or a variable.
    pub(super) fn property_graph(&self, expr: &Expr) -> Result<Option<ValueExpr>> {
        let Expr::VarRef(var) = expr else {
            return Ok(None);
        };
        if var.node.qualifier != ScopeQualifier::Unqualified {
            return Ok(None);
        }
        let name = symprim_to_binding(&var.node.name)?;
        Ok(self
            .catalog
            .is_property_graph(&name)
            .then(|| self.catalog_object(name)))
    }

    /// [`VarRefResolution::Static`]: `name`, which is `source`, as a single local `VarRef`, `Path` or
    /// `DBRef`, or as a global if nothing has the name.
    fn resolve_static(
        &self,
        name: &SymbolPrimitive,
        source: &Source,
        cx: &Cx<'_>,
    ) -> Result<ValueExpr> {
        match source {
            Source::Binding { .. } => local(source.graph_variable().map_or(name, |(name, _)| name)),
            Source::Table(_) => self.table(name),
            Source::Attribute {
                from: Some(from), ..
            } => {
                let from = BindingsName::CaseInsensitive(from.clone().into());
                attribute(ValueExpr::VarRef(from, VarRefType::Local), name)
            }
            Source::Attribute { from: None, .. } => Err(cx.scope.ambiguous(name)),
            Source::PropertyGraph => {
                let name = quoted(name);
                Err(AstTransformError::InvalidPropertyGraph(format!(
                    "{name} is a property graph: query it with GRAPH_TABLE ({name} MATCH ...)"
                )))
            }
            Source::Unknown if self.position == Position::Query => global(name),
            Source::Unknown => Err(AstTransformError::InvalidPropertyGraph(format!(
                "it reads {}, which is not a table",
                quoted(name)
            ))),
        }
    }

    /// [`VarRefResolution::Dynamic`]: a [`ValueExpr::DynamicLookup`] of every candidate, in
    /// order; the evaluator uses the first that is not `MISSING`. Candidates come from the
    /// current query level only: the evaluator binds enclosing queries' variables as globals.
    /// A [`partiql_logical::DBRef`] candidate is only the catalog's object.
    fn resolve_dynamic(&self, var: &VarRef, source: &Source, cx: &Cx<'_>) -> Result<ValueExpr> {
        let name = &var.name;
        let binding = symprim_to_binding(name)?;
        let mut lookups: Vec<ValueExpr> = vec![];

        let locals_first = match var.qualifier {
            ScopeQualifier::Unqualified => cx.clause != Clause::From,
            ScopeQualifier::Qualified => true,
            _ => {
                return Err(AstTransformError::NotYetImplemented(
                    "scope qualifier".into(),
                ))
            }
        };
        let level = cx.scope.level();
        let (own, enclosing) = match source.graph_variable() {
            Some((variable, l)) if l == level => (Some(variable), None),
            // `name` can be another of its spellings
            Some((variable, _)) => (None, Some(variable)),
            None => (None, None),
        };
        let add_global = |lookups: &mut Vec<ValueExpr>| -> Result<()> {
            if let Some(variable) = enclosing.filter(|v| !names_match(name, &v.value)) {
                push_unique(lookups, global(variable)?);
            }
            push_unique(lookups, global(name)?);
            Ok(())
        };
        if !locals_first {
            // The evaluator binds an enclosing query's `t` as a global too, but `FROM t` reads
            // the table `t` before it
            if cx.scope.enclosing_query_binds(name) {
                lookups.push(self.catalog_object(binding.clone()));
            }
            add_global(&mut lookups)?;
        }

        let bindings = cx.scope.query_level_bindings();
        if let Some(variable) = own {
            lookups.push(local(variable)?);
        } else if bindings.iter().any(|b| !b.generated && b.name == *name) {
            lookups.push(local(name)?);
        } else {
            if cx.select_aliases.is_some() {
                // In ORDER BY, a variable comes before an attribute of another variable. Above, `name` is a variable
                // of this query level, which is the only lookup, and lowers as it does in a GROUP BY key.
                lookups.push(ValueExpr::DynamicLookup(Box::new(vec![local(name)?])));
            }
            for b in bindings {
                let var = |n: &SymbolPrimitive| -> Result<ValueExpr> {
                    Ok(ValueExpr::VarRef(
                        if b.generated {
                            BindingsName::CaseInsensitive(n.value.clone().into())
                        } else {
                            symprim_to_binding(n)?
                        },
                        VarRefType::Local,
                    ))
                };
                let same = if b.generated {
                    b.name.value == name.value
                } else {
                    names_match(name, &b.name.value)
                };
                let expr = if same {
                    var(&b.name)?
                } else if !b.generated && self.catalog.resolve_binding_type(&binding).is_some() {
                    global(name)?
                } else {
                    ValueExpr::Path(
                        Box::new(var(&b.name)?),
                        vec![PathComponent::Key(binding.clone())],
                    )
                };
                push_unique(&mut lookups, expr);
            }
        }

        if locals_first {
            add_global(&mut lookups)?;
        }
        Ok(ValueExpr::DynamicLookup(Box::new(lookups)))
    }
}
