//! Lexical scopes and variable-reference resolution.
//!
//! A [`Scope`] holds the names one query level binds, in declaration order, and borrows the
//! scope of the enclosing query. Lowering builds it clause by clause (FROM, then GROUP BY), so
//! at any point it holds exactly the names visible to the clause being lowered: a FROM item's
//! source sees the items before it but not itself, and GROUP BY keys are visible only to the
//! clauses after GROUP BY.

use partiql_ast::ast::{CaseSensitivity, Expr, ScopeQualifier, SymbolPrimitive, VarRef};
use partiql_ast_passes::error::AstTransformError;
use partiql_logical::{PathComponent, ValueExpr, VarRefType};
use partiql_value::BindingsName;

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
}

/// The names bound by one query level (or graph pattern), plus the enclosing scope. A query level has
/// one scope that is not a graph pattern's, also while its FROM is lowered.
#[derive(Debug, Default)]
pub(super) struct Scope<'p> {
    parent: Option<&'p Scope<'p>>,
    bindings: Vec<Binding>,
    /// The scope of a graph pattern's variables. It is part of its parent's query level.
    graph: bool,
}

impl<'p> Scope<'p> {
    pub fn new(parent: Option<&'p Scope<'p>>) -> Self {
        Scope {
            parent,
            bindings: vec![],
            graph: false,
        }
    }

    /// The scope of a graph pattern's variables, inside the query level of `parent`.
    pub fn graph(parent: &'p Scope<'p>) -> Self {
        Scope {
            parent: Some(parent),
            bindings: vec![],
            graph: true,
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

    /// A scope with the same parent and only the first `len` bindings of `self`.
    pub fn prefix(&self, len: usize) -> Scope<'p> {
        Scope {
            parent: self.parent,
            bindings: self.bindings[..len].to_vec(),
            graph: self.graph,
        }
    }

    pub fn bind(&mut self, name: SymbolPrimitive, generated: bool, kind: BindingKind) {
        self.bindings.push(Binding {
            name,
            generated,
            kind,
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
    fn levels(&self) -> impl Iterator<Item = &Scope<'p>> {
        std::iter::successors(Some(self), |s| s.parent)
    }

    /// Whether any visible binding is named `name`.
    fn binds(&self, name: &SymbolPrimitive) -> bool {
        self.levels()
            .flat_map(|level| &level.bindings)
            .any(|b| names_match(name, &b.name.value))
    }

    /// Whether an enclosing query binds `name`.
    fn enclosing_query_binds(&self, name: &SymbolPrimitive) -> bool {
        let own = self.levels().take_while(|level| level.graph).count() + 1;
        self.levels()
            .nth(own)
            .is_some_and(|enclosing| enclosing.binds(name))
    }

    /// `name` as an attribute of the single FROM binding of the innermost level that has any;
    /// an error if that level has several. GROUP BY keys and `AT` names are not candidates.
    fn implicit_attr(&self, name: &SymbolPrimitive) -> Result<Option<ValueExpr>> {
        for level in self.levels() {
            let candidates: Vec<&Binding> = level
                .bindings
                .iter()
                .filter(|b| b.kind == BindingKind::FromAs)
                .collect();
            match candidates.as_slice() {
                [] => continue,
                [from] => {
                    return Ok(Some(ValueExpr::Path(
                        Box::new(ValueExpr::VarRef(
                            BindingsName::CaseInsensitive(from.name.value.clone().into()),
                            VarRefType::Local,
                        )),
                        vec![PathComponent::Key(symprim_to_binding(name)?)],
                    )))
                }
                _ => {
                    return Err(AstTransformError::AmbiguousReference {
                        name: name.value.clone(),
                        candidates: candidates.iter().map(|b| b.name.value.clone()).collect(),
                    })
                }
            }
        }
        Ok(None)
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
    /// The GROUP BY keys, each with its name, when lowering a clause after GROUP BY.
    pub group_keys: &'s [(String, ValueExpr)],
}

impl<'s> Cx<'s> {
    pub fn new(scope: &'s Scope<'s>, clause: Clause) -> Self {
        Cx {
            scope,
            clause,
            coerce: false,
            select_aliases: None,
            aggregate_scope: None,
            group_keys: &[],
        }
    }

    pub fn grouped_by(self, group_keys: &'s [(String, ValueExpr)]) -> Self {
        Cx { group_keys, ..self }
    }

    /// `expr`, or a reference to the GROUP BY key that it is (spec section 11.2.1, "Direct Use of
    /// Grouping Expressions"): after `GROUP BY t.a AS k`, `t.a + 1` is `k + 1`. A group has no `t`.
    ///
    /// The parts of `expr` were replaced before it, so with the keys `t.a` and `t.a IS NULL`, `t.a IS NULL` tests the
    /// first key and nothing reads the second one directly. PartiQL Kotlin 1.9.0 does the same.
    ///
    /// TODO: also in a subquery, which has a `Cx` of its own.
    pub fn key_or(&self, expr: ValueExpr) -> ValueExpr {
        match self.group_keys.iter().find(|(_, key)| *key == expr) {
            Some((name, _)) => ValueExpr::VarRef(
                BindingsName::CaseSensitive(name.clone().into()),
                VarRefType::Local,
            ),
            None => expr,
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
fn names_match(name: &SymbolPrimitive, binding: &str) -> bool {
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
        match self.resolution {
            VarRefResolution::Dynamic => self.resolve_dynamic(var, cx),
            VarRefResolution::Static => self.resolve_static(var, cx),
        }
    }

    /// A copy of a SELECT item's expression, for an ORDER BY name that stands for it; an error past
    /// [`MAX_COPIED_NODES`].
    pub(super) fn copy_select_item(&self, expr: &ValueExpr) -> Result<ValueExpr> {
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

    /// A catalog table named `name`.
    fn resolve_global(&self, name: &SymbolPrimitive) -> Result<Option<ValueExpr>> {
        if self.position == Position::ElementProperty {
            return Ok(None);
        }
        let binding = symprim_to_binding(name)?;
        if self.catalog.resolve_binding_type(&binding).is_none() {
            return Ok(None);
        }
        let mut tables = self.tables.borrow_mut();
        if !tables.contains(&binding) {
            tables.push(binding.clone());
        }
        Ok(Some(self.catalog_object(binding)))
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

    /// [`VarRefResolution::Static`]: resolve to a single local `VarRef`, `Path` or `DBRef`.
    ///
    /// Order (spec section 10; partiql-lang-kotlin's `TypeEnv`): an unqualified name in a FROM
    /// source is a table first, then a visible binding; anywhere else (or with `@`) a visible
    /// binding comes first. Failing both, outside FROM it is an attribute of the single FROM
    /// binding in scope, else a global.
    fn resolve_static(&self, var: &VarRef, cx: &Cx<'_>) -> Result<ValueExpr> {
        let name = &var.name;
        let globals_first = match var.qualifier {
            ScopeQualifier::Unqualified => cx.clause == Clause::From,
            ScopeQualifier::Qualified => false,
            _ => {
                return Err(AstTransformError::NotYetImplemented(
                    "scope qualifier".into(),
                ))
            }
        };
        let resolved = if globals_first {
            match self.resolve_global(name)? {
                Some(expr) => Some(expr),
                None if cx.scope.binds(name) => Some(local(name)?),
                None => None,
            }
        } else if cx.scope.binds(name) {
            Some(local(name)?)
        } else {
            self.resolve_global(name)?
        };
        if let Some(expr) = resolved {
            return Ok(expr);
        }
        // `FROM t1, t2` joins two tables; it never means `t1.t2`.
        if cx.clause != Clause::From {
            if let Some(expr) = cx.scope.implicit_attr(name)? {
                return Ok(expr);
            }
        }
        // Last, since a graph has a meaning only inside a graph match ([`Self::property_graph`]),
        // so its name hides no variable and no attribute
        if self.catalog.is_property_graph(&symprim_to_binding(name)?) {
            let name = quoted(name);
            return Err(AstTransformError::InvalidPropertyGraph(format!(
                "{name} is a property graph: query it with GRAPH_TABLE ({name} MATCH ...)"
            )));
        }
        match self.position {
            Position::Query => global(name),
            _ => Err(AstTransformError::InvalidPropertyGraph(format!(
                "it reads {}, which is not a table",
                quoted(name)
            ))),
        }
    }

    /// [`VarRefResolution::Dynamic`]: a [`ValueExpr::DynamicLookup`] of every candidate, in
    /// order; the evaluator uses the first that is not `MISSING`. Candidates come from the
    /// current query level only: the evaluator binds enclosing queries' variables as globals.
    /// A [`partiql_logical::DBRef`] candidate is only the catalog's object.
    fn resolve_dynamic(&self, var: &VarRef, cx: &Cx<'_>) -> Result<ValueExpr> {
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
        let add_global = |lookups: &mut Vec<ValueExpr>| -> Result<()> {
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
        if bindings.iter().any(|b| !b.generated && b.name == *name) {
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
