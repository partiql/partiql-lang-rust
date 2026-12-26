//! Analysis of graph matches, shared by the planners.
//!
//! [`analyze_graph_match`] finds the element variables of a graph pattern, the degree of each
//! reference to them (SQL/PGQ §4.7.5), and the names of the `COLUMNS` of a `GRAPH_TABLE`
//! (§7.1). It reports the errors of a `GRAPH_TABLE` that these rules define, so that each planner
//! only consumes the result.

use crate::error::AstTransformError;
use partiql_ast::ast::{self, CaseSensitivity, Expr, PathStep, SymbolPrimitive};
use partiql_ast::visit::{Traverse, Visit, Visitor};
use partiql_common::node::NodeId;
use partiql_common::{MAX_GRAPH_GROUP_DEPTH, MAX_GRAPH_QUANTIFIER_BOUND};
use std::collections::{HashMap, HashSet};
use std::iter;

/// Which syntax a graph match was written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GraphForm {
    /// The `(g MATCH pattern)` expression, whose variables bind to payloads.
    Match,
    /// `GRAPH_TABLE (g MATCH pattern COLUMNS (...))`, whose variables bind to elements.
    GraphTable,
}

/// Whether an element variable binds to nodes or to edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GraphElementKind {
    /// The variable is declared in a node pattern, such as `(x)`.
    Node,
    /// The variable is declared in an edge pattern, such as `-[e]->`.
    Edge,
}

/// An element variable declared in a graph pattern.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct GraphVariable {
    /// The name as first declared, which rows and messages use.
    pub name: SymbolPrimitive,
    /// The other ways the pattern spells the name: `"X"` in `(x) -> ("X")`. [`find_graph_name`]
    /// finds the variable by any of them.
    pub other_spellings: Vec<SymbolPrimitive>,
    /// Whether the variable binds to nodes or to edges.
    pub kind: GraphElementKind,
}

impl GraphVariable {
    fn spellings(&self) -> Spellings<'_> {
        (&self.name, &self.other_spellings)
    }

    fn find_spelling(
        &self,
        find: impl FnMut(&&SymbolPrimitive) -> bool,
    ) -> Option<&SymbolPrimitive> {
        iter::once(&self.name)
            .chain(&self.other_spellings)
            .find(find)
    }
}

/// The name of a graph variable as first declared, and the other ways the pattern spells it.
type Spellings<'n> = (&'n SymbolPrimitive, &'n [SymbolPrimitive]);

/// How many elements a reference to an element variable stands for (§4.7.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Degree {
    /// Exactly one element: an unconditional singleton of §4.7.5. PartiQL has no questioned
    /// paths or path unions yet, so it has no conditional singletons.
    Singleton,
    /// The list of elements a variable declared under a quantifier binds, referenced from
    /// outside that quantifier.
    Group,
}

/// A reference to an element variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ElementReference {
    /// The index of the variable in [`GraphAnalysis::variables`].
    pub variable: usize,
    /// How many elements the reference stands for where it is written.
    pub degree: Degree,
}

/// Where the planner puts a WHERE of an element pattern or a parenthesized path that reads
/// variables declared outside it (SQL/PGQ features G041 and G051).
///
/// The tests of a pattern are joined by `AND`, so such a WHERE moves outward until its variables
/// are bound (§10.4 GR 9a). It never leaves a repetition: it has to hold in each one.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WherePlace {
    /// The end of its path pattern, which declares every variable it reads.
    Path,
    /// The WHERE after the whole pattern, since it reads a variable of another path pattern.
    Pattern,
    /// The end of each repetition of the innermost quantifier around it. It also reads these
    /// variables, by their index in [`GraphAnalysis::variables`], which are declared outside the
    /// repetition.
    Repetition(Vec<usize>),
}

/// The result of [`analyze_graph_match`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct GraphAnalysis {
    /// The element variables, in the order they are first declared.
    pub variables: Vec<GraphVariable>,
    /// For a `GRAPH_TABLE`, the name of each `COLUMNS` item, in order.
    pub columns: Vec<SymbolPrimitive>,
    /// Each reference to an element variable, by the id of its `VarRef`. For the
    /// `(g MATCH ...)` form, only those where a WHERE reads a property of a variable that the
    /// pattern of the WHERE declares, and that binds one element there.
    pub references: HashMap<NodeId, ElementReference>,
    /// For a `GRAPH_TABLE`, each aggregate over a group variable, by the id of its `CallAgg`.
    pub aggregates: HashMap<NodeId, GraphAggregate>,
    /// For a `GRAPH_TABLE`, the path variables, in the order of their path patterns.
    pub paths: Vec<GraphPathVariable>,
    /// For a `GRAPH_TABLE`, each reference to a path variable, by the id of its `VarRef`: the
    /// index of the variable in [`Self::paths`].
    pub path_references: HashMap<NodeId, usize>,
    /// Each WHERE of an element pattern or a parenthesized path that reads variables declared
    /// outside it, by the id of that pattern or path.
    pub where_places: HashMap<NodeId, WherePlace>,
    /// For a `(g MATCH ...)`, the variables that such a WHERE may not read, by the same id: their
    /// index in [`Self::variables`], and the message of the error. Only a subquery in the WHERE has
    /// such a name, and only name resolution knows whether it is the variable or a name of the
    /// subquery's own.
    pub unreadable: HashMap<NodeId, Vec<(usize, String)>>,
    /// For each path pattern, in order: its boundary variables if it is selective (SQL/PGQ
    /// §10.5 SR 4 and 5), or `None`. Only the tests read it until something seeds from it.
    #[cfg(test)]
    pub(crate) selective: Vec<Option<SelectiveInfo>>,
}

/// The boundary variables of a selective path pattern (SQL/PGQ §10.5 SR 5): the variables
/// declared in its first and last vertex pattern that it exposes as unconditional singletons.
/// Only these join other path patterns (SR 7, NOTE 127).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub(crate) struct SelectiveInfo {
    /// The index in [`GraphAnalysis::variables`] of the left boundary variable, if any.
    pub left: Option<usize>,
    /// The index in [`GraphAnalysis::variables`] of the right boundary variable, if any.
    pub right: Option<usize>,
}

/// The prefix that applies to a path pattern after `KEEP` is applied (SQL/PGQ §10.4 SR 6 and
/// 7), from [`effective_prefix`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct EffectivePrefix<'a> {
    /// The search prefix, when it is one other than `ALL`, which makes the path pattern
    /// selective (§10.5 SR 4).
    pub search: Option<&'a ast::GraphPathSearchPrefix>,
    /// The path mode of the prefix, around the whole path pattern.
    pub mode: Option<&'a ast::GraphPathMode>,
    /// Under `KEEP`, the path pattern's own path mode, which §10.4 SR 6 puts in parentheses
    /// around the path pattern, inside the `KEEP` prefix.
    pub inner: Option<&'a ast::GraphPathMode>,
    /// Whether the path pattern or `KEEP` has a kind of prefix this version does not know,
    /// which the planner refuses.
    pub unsupported: bool,
}

impl EffectivePrefix<'_> {
    /// Whether the path pattern is selective (§10.5 SR 4).
    pub fn is_selective(&self) -> bool {
        self.search.is_some()
    }
}

/// The prefix of `path` once the graph pattern's `KEEP` prefix, if any, is applied (SQL/PGQ
/// §10.4 SR 6 and 7): `KEEP`'s prefix replaces the path pattern's, whose path mode moves to a
/// scope inside it. `ALL` and `ALL M` are the path mode prefix `M`. A path pattern with its
/// own search prefix under `KEEP` breaks SR 6b i, which [`analyze_graph_match`] reports; here
/// its mode is kept as the inner one.
pub fn effective_prefix<'a>(
    path: &'a ast::GraphPathPattern,
    keep: Option<&'a ast::GraphPathPrefix>,
) -> EffectivePrefix<'a> {
    type Split<'a> = (
        Option<&'a ast::GraphPathSearchPrefix>,
        Option<&'a ast::GraphPathMode>,
        bool,
    );
    fn split(prefix: Option<&ast::GraphPathPrefix>) -> Split<'_> {
        match prefix {
            Some(ast::GraphPathPrefix::Mode(mode)) => (None, Some(mode), false),
            Some(ast::GraphPathPrefix::Search(ast::GraphPathSearchPrefix::All, mode)) => {
                (None, mode.as_ref(), false)
            }
            Some(ast::GraphPathPrefix::Search(search, mode)) => {
                (Some(search), mode.as_ref(), false)
            }
            None => (None, None, false),
            Some(_) => (None, None, true),
        }
    }
    let (own_search, own_mode, own_unsupported) = split(path.prefix.as_ref());
    match keep {
        None => EffectivePrefix {
            search: own_search,
            mode: own_mode,
            inner: None,
            unsupported: own_unsupported,
        },
        Some(keep) => {
            let (search, mode, unsupported) = split(Some(keep));
            EffectivePrefix {
                search,
                mode,
                inner: own_mode,
                unsupported: unsupported || own_unsupported,
            }
        }
    }
}

/// A search prefix as an error message writes it.
pub(crate) fn search_prefix_text(prefix: &ast::GraphPathSearchPrefix) -> String {
    use ast::GraphPathSearchPrefix as S;
    match prefix {
        S::All => "ALL".into(),
        S::Any => "ANY".into(),
        S::AnyK(k) => format!("ANY {k}"),
        S::AllShortest => "ALL SHORTEST".into(),
        S::AnyShortest => "ANY SHORTEST".into(),
        S::ShortestK(k) => format!("SHORTEST {k}"),
        S::ShortestKGroup(None) => "SHORTEST GROUP".into(),
        S::ShortestKGroup(Some(k)) => format!("SHORTEST {k} GROUP"),
        _ => "a search prefix".into(),
    }
}

/// A path variable, such as `p` in `MATCH p = (a) -[e]-> (b)` (SQL/PGQ §10.4). It binds to the
/// path its path pattern matches.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct GraphPathVariable {
    /// The name as declared, with its case sensitivity.
    pub name: SymbolPrimitive,
    /// The path pattern that declares it, from 0.
    pub pattern: usize,
}

/// An aggregate over the list of elements a variable declared under a quantifier binds, such
/// as `SUM(e.w)` in `COLUMNS` (SQL/PGQ §6.3 SR 2c).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct GraphAggregate {
    /// The index in [`GraphAnalysis::variables`] of the variable aggregated.
    pub variable: usize,
}

impl GraphAnalysis {
    /// The index in [`Self::variables`] of the variable that the pattern declares as `name`.
    pub fn variable_named(&self, name: &SymbolPrimitive) -> Option<usize> {
        named(name, self.variables.iter().map(GraphVariable::spellings)).next()
    }

    /// Records where the WHERE at `site` goes, if it reads variables declared `outside` it.
    fn place(&mut self, vars: &[Declared], site: &WhereSite<'_>, outside: Vec<usize>) {
        let (Some(id), Some(path), false) = (site.id, site.path, outside.is_empty()) else {
            return;
        };
        let place = match site.scopes.last() {
            Some(scope) => WherePlace::Repetition(
                outside
                    .into_iter()
                    .filter(|v| vars[*v].quantifier != Some(*scope))
                    .collect(),
            ),
            None if outside.iter().all(|v| vars[*v].paths.contains(&path)) => WherePlace::Path,
            None => WherePlace::Pattern,
        };
        self.where_places.insert(id, place);
    }
}

/// Analyzes a graph match written in `form`. Every error found is returned.
pub fn analyze_graph_match(
    graph_match: &ast::GraphMatch,
    form: GraphForm,
) -> Result<GraphAnalysis, Vec<AstTransformError>> {
    let shape = &graph_match.shape;
    let mut collector = Collector::default();
    collector.pattern(&graph_match.pattern.node);
    let mut errors = std::mem::take(&mut collector.errors);
    let mut analysis = GraphAnalysis {
        variables: collector.vars.iter().map(|d| d.var.clone()).collect(),
        #[cfg(test)]
        selective: collector.boundaries.clone(),
        ..GraphAnalysis::default()
    };

    // A path variable binds to a path, which the `(g MATCH ...)` form has no result for
    // (RFC-0033). Its other errors would only follow from that one.
    if form == GraphForm::Match && !collector.paths.is_empty() {
        errors.push(AstTransformError::NotYetImplemented(
            "path variables in the (g MATCH ...) form, which does not define a path result; write `GRAPH_TABLE (g MATCH p = ... COLUMNS (PATH_LENGTH(p) AS len))`".into(),
        ));
        return Err(errors);
    }
    for (i, path) in collector.paths.iter().enumerate() {
        // §4.7.4: a path variable may only be declared once.
        if let Some(earlier) = collector.paths[..i]
            .iter()
            .find(|e| same_name(&path.name, &e.name))
        {
            errors.push(invalid(format!(
                "path variable `{}` is declared by path patterns {} and {}; a path variable names one path pattern, so rename one",
                earlier.name.value,
                earlier.pattern + 1,
                path.pattern + 1
            )));
        }
        // §4.7.4: in a GRAPH_TABLE an identifier names at most one graph pattern variable, and
        // path and element variables are both graph pattern variables.
        if let Some(element) = collector
            .vars
            .iter()
            .find(|d| same_name(&path.name, &d.var.name))
        {
            let kind = match element.var.kind {
                GraphElementKind::Node => "a node variable",
                GraphElementKind::Edge => "an edge variable",
            };
            errors.push(invalid(format!(
                "variable `{}` is declared as a path variable and as {kind}: give them different names",
                path.name.value
            )));
        }
    }
    analysis.paths = collector.paths.clone();

    let columns = match (form, &shape.cols) {
        (GraphForm::Match, None) => {
            for site in &collector.wheres {
                if let (Some(expr), Some(_)) = (site.expr, site.path) {
                    let mut refs = OutsideRefs {
                        collector: &collector,
                        site,
                        nodes: vec![],
                        attribute_names: HashSet::new(),
                        nested: Nested::default(),
                        outside: vec![],
                        unreadable: vec![],
                        errors: &mut errors,
                    };
                    expr.visit(&mut refs);
                    let (outside, unreadable) = (refs.outside, refs.unreadable);
                    analysis.place(&collector.vars, site, outside);
                    if let (Some(id), false) = (site.id, unreadable.is_empty()) {
                        analysis.unreadable.insert(id, unreadable);
                    }
                }
                if let Some(expr) = site.expr {
                    expr.visit(&mut OwnRefs {
                        vars: &collector.vars,
                        site,
                        references: &mut analysis.references,
                        nodes: vec![],
                        property_roots: HashSet::new(),
                        nested: Nested::default(),
                    });
                }
            }
            let mut find = FindElementCall::default();
            // Its variables are payloads, with no group bindings to aggregate.
            let mut aggregates = FindAggregate::default();
            for expr in collector.wheres.iter().filter_map(|site| site.expr) {
                expr.visit(&mut find);
                expr.visit(&mut aggregates);
            }
            if let Some(func) = find.found {
                errors.push(element_call_outside_graph_table(func));
            }
            if aggregates.found {
                errors.push(AstTransformError::NotYetImplemented(
                    "aggregates in a WHERE clause of (g MATCH ...); write GRAPH_TABLE (g MATCH ... COLUMNS (...))".into(),
                ));
            }
            return if errors.is_empty() {
                Ok(analysis)
            } else {
                Err(errors)
            };
        }
        (GraphForm::Match, Some(_)) => {
            errors.push(invalid(
                "COLUMNS is only allowed in GRAPH_TABLE: write `GRAPH_TABLE (g MATCH ... COLUMNS (...))`",
            ));
            return Err(errors);
        }
        (GraphForm::GraphTable, None) => {
            errors.push(AstTransformError::NotYetImplemented(
                "GRAPH_TABLE without COLUMNS (SQL/PGQ feature G905); add `COLUMNS (...)`, or write `(g MATCH ...)` without GRAPH_TABLE".into(),
            ));
            return Err(errors);
        }
        (GraphForm::GraphTable, Some(cols)) => &cols.node.columns,
    };

    for site in &collector.wheres {
        let mut check = RefCheck::new(&collector, site, &mut analysis, &mut errors);
        site.expr.visit(&mut check);
        let outside = check.outside;
        analysis.place(&collector.vars, site, outside);
    }
    let all = WhereSite {
        id: None,
        expr: None,
        scopes: vec![],
        locals: Locals::All,
        path: None,
    };
    for (i, column) in columns.iter().enumerate() {
        let ast::GraphTableColumnDef::Expr(expr, alias) = column else {
            errors.push(AstTransformError::NotYetImplemented(
                "x.* in GRAPH_TABLE COLUMNS".into(),
            ));
            continue;
        };
        let mut check = RefCheck::new(&collector, &all, &mut analysis, &mut errors);
        expr.visit(&mut check);
        match alias.clone().or_else(|| implicit_column_name(expr)) {
            Some(name) => analysis.columns.push(name),
            None => errors.push(invalid(format!(
                "COLUMNS item {} needs a name: write `<expression> AS <name>`",
                i + 1
            ))),
        }
    }
    for (i, name) in analysis.columns.iter().enumerate() {
        if let Some(earlier) = analysis.columns[..i].iter().find(|n| same_name(n, name)) {
            let names = if earlier.value == name.value {
                format!("`{}`", name.value)
            } else {
                format!("`{}` and `{}`", earlier.value, name.value)
            };
            errors.push(invalid(format!(
                "COLUMNS has two columns named {names}: rename one with AS"
            )));
        }
    }

    if errors.is_empty() {
        Ok(analysis)
    } else {
        Err(errors)
    }
}

fn invalid(msg: impl Into<String>) -> AstTransformError {
    AstTransformError::InvalidGraphTable(msg.into())
}

/// The error for a graph element function or predicate, such as `ELEMENT_ID(x)`, outside a
/// `GRAPH_TABLE`: in the `(g MATCH ...)` form, whose variables bind to payloads, or outside any
/// graph match. Element functions take element variables, which only a `GRAPH_TABLE` has.
pub fn element_call_outside_graph_table(func: &ast::GraphElementFn) -> AstTransformError {
    if *func == ast::GraphElementFn::PathLength {
        return invalid(
            "PATH_LENGTH needs a path variable, so it is only allowed in GRAPH_TABLE COLUMNS: write `GRAPH_TABLE (g MATCH p = ... COLUMNS (PATH_LENGTH(p) AS len))`",
        );
    }
    invalid(format!(
        "{} needs element variables, so it is only allowed inside GRAPH_TABLE: write `GRAPH_TABLE (g MATCH ... COLUMNS (...))`",
        func.name()
    ))
}

/// What an argument of an element function is, for an error message. It never shows a value.
fn argument_kind(arg: &Expr) -> String {
    match arg {
        Expr::VarRef(var) if var.node.qualifier == ast::ScopeQualifier::Unqualified => {
            format!(
                "`{}`, which the pattern does not declare",
                var.node.name.value
            )
        }
        Expr::Lit(_) => "a literal".into(),
        Expr::Path(_) => "a path".into(),
        Expr::Call(_) | Expr::CallAgg(_) | Expr::WindowCall(_) | Expr::GraphElementCall(_) => {
            "a function call".into()
        }
        Expr::BinOp(_)
        | Expr::UniOp(_)
        | Expr::Like(_)
        | Expr::Between(_)
        | Expr::In(_)
        | Expr::Overlaps(_)
        | Expr::IsType(_)
        | Expr::Json(_) => "an operator".into(),
        Expr::Query(_) => "a subquery".into(),
        _ => "an expression".into(),
    }
}

/// The subqueries and other graph matches around the AST node that a walk of a WHERE or `COLUMNS`
/// item is at. Names there have scopes of their own.
#[derive(Default)]
struct Nested {
    /// How many subqueries. A name there may be one of its own, which only lowering can tell.
    queries: u32,
    /// The element and path variables of each graph match. The innermost declaration of a name is
    /// the one it reads (§9.9 GR 4).
    matches: Vec<(Vec<Declared>, Vec<GraphPathVariable>)>,
}

impl Nested {
    fn is_empty(&self) -> bool {
        self.queries == 0 && self.matches.is_empty()
    }

    /// Whether `name` reads a variable of a graph match in [`Self::matches`].
    fn hides(&self, name: &SymbolPrimitive) -> bool {
        self.matches.iter().any(|(vars, paths)| {
            named(name, spellings(vars).chain(path_spellings(paths)))
                .next()
                .is_some()
        })
    }
}

/// The methods of a [`Visitor`] that keep its field `nested` up to date.
macro_rules! track_nested {
    () => {
        fn enter_query(&mut self, _query: &'ast ast::Query) -> Traverse {
            self.nested.queries += 1;
            Traverse::Continue
        }

        fn exit_query(&mut self, _query: &'ast ast::Query) -> Traverse {
            self.nested.queries -= 1;
            Traverse::Continue
        }

        // Not as the match is entered: the graph before `MATCH` does not see the variables.
        fn enter_graph_pattern(&mut self, pattern: &'ast ast::GraphPattern) -> Traverse {
            let mut collector = Collector::default();
            collector.pattern(pattern);
            self.nested.matches.push((collector.vars, collector.paths));
            Traverse::Continue
        }

        fn exit_graph_match(&mut self, _graph_match: &'ast ast::GraphMatch) -> Traverse {
            self.nested.matches.pop();
            Traverse::Continue
        }
    };
}

/// Finds the first graph element function or predicate outside any other graph match.
#[derive(Default)]
struct FindElementCall<'ast> {
    nested: Nested,
    found: Option<&'ast ast::GraphElementFn>,
}

impl<'ast> Visitor<'ast> for FindElementCall<'ast> {
    track_nested!();

    fn enter_graph_element_call(&mut self, call: &'ast ast::GraphElementCall) -> Traverse {
        if self.nested.matches.is_empty() {
            self.found.get_or_insert(&call.func);
        }
        Traverse::Continue
    }
}

/// Finds an aggregate outside any subquery and other graph match.
#[derive(Default)]
struct FindAggregate {
    nested: Nested,
    found: bool,
}

impl<'ast> Visitor<'ast> for FindAggregate {
    track_nested!();

    fn enter_call_agg(&mut self, _call_agg: &'ast ast::CallAgg) -> Traverse {
        self.found |= self.nested.is_empty();
        Traverse::Continue
    }
}

/// Finds the graph variable that a reference to `name` reads, where `spellings` gives the
/// spellings of each variable: a quoted name exactly, another ignoring case. The result is its
/// position.
///
/// # Errors
/// `name` finds more than one variable, as `x` does after `("x") -> ("X")`.
pub fn find_graph_name<'n>(
    name: &'n SymbolPrimitive,
    spellings: impl Iterator<Item = Spellings<'n>>,
) -> Result<Option<usize>, AstTransformError> {
    let mut found = spellings.enumerate().filter(|(_, s)| finds(name, s));
    let Some((at, (first, _))) = found.next() else {
        return Ok(None);
    };
    match found.next() {
        None => Ok(Some(at)),
        Some((_, (second, _))) => Err(ambiguous_name(name, first, second)),
    }
}

/// The positions of the variables that a reference to `name` finds.
fn named<'n>(
    name: &'n SymbolPrimitive,
    spellings: impl Iterator<Item = Spellings<'n>> + 'n,
) -> impl Iterator<Item = usize> + 'n {
    spellings
        .enumerate()
        .filter(|(_, spellings)| finds(name, spellings))
        .map(|(i, _)| i)
}

/// Whether a reference to `name` finds the variable with these spellings.
fn finds(name: &SymbolPrimitive, (first, others): &Spellings<'_>) -> bool {
    let is = |s: &SymbolPrimitive| match name.case {
        CaseSensitivity::CaseSensitive => name.value == s.value,
        _ => unicase::eq(&name.value, &s.value),
    };
    is(first) || others.iter().any(is)
}

/// The error for an unquoted `name` that equals the names of two different variables.
fn ambiguous_name(
    name: &SymbolPrimitive,
    first: &SymbolPrimitive,
    second: &SymbolPrimitive,
) -> AstTransformError {
    let (name, first, second) = (&name.value, &first.value, &second.value);
    invalid(format!(
        "variable `{name}` can be `\"{first}\"` or `\"{second}\"`, which are different variables: put the one you mean in quotes"
    ))
}

/// Whether two declarations in a graph pattern, or two columns, have one name: exactly equal when
/// both are quoted, equal ignoring case otherwise (SQL §5.2, SQL/PGQ §7.1 SR 2)m)).
///
/// The rule is the same in either order, so a pattern means the same however its parts are
/// ordered (SQL/PGQ §4.7.4). An unquoted name equals every spelling, as an unquoted name finds any
/// `FROM` alias. SQL folds an unquoted name to upper case, so there `x` is `"X"` and not `"x"`;
/// PartiQL folds no name.
fn same_name(a: &SymbolPrimitive, b: &SymbolPrimitive) -> bool {
    match (&a.case, &b.case) {
        (CaseSensitivity::CaseSensitive, CaseSensitivity::CaseSensitive) => a.value == b.value,
        _ => unicase::eq(a.value.as_str(), b.value.as_str()),
    }
}

/// The name of a `COLUMNS` item without `AS` (§7.1 SR 2)j)): the property of a property
/// reference (`x.name`), or the column of a column reference (`k`, `t.k`).
fn implicit_column_name(expr: &Expr) -> Option<SymbolPrimitive> {
    match expr {
        Expr::VarRef(var) => Some(var.node.name.clone()),
        Expr::Path(path) => match (&*path.node.root, path.node.steps.as_slice()) {
            (Expr::VarRef(_), [step]) => key_name(step),
            _ => None,
        },
        _ => None,
    }
}

/// The attribute name of a path step `.name`, `."Name"` or `['name']`. `[name]` is a position, and
/// a computed key, as in `[CAST(e AS STRING)]`, can't be a property reference, whose name is fixed.
fn key_name(step: &PathStep) -> Option<SymbolPrimitive> {
    match step {
        PathStep::PathProject(step) => match &*step.index {
            Expr::VarRef(var) => Some(var.node.name.clone()),
            _ => None,
        },
        PathStep::PathIndex(step) => match &*step.index {
            Expr::Lit(lit) => match &lit.node {
                ast::Lit::CharStringLit(s) => Some(SymbolPrimitive {
                    value: s.clone(),
                    case: CaseSensitivity::CaseInsensitive,
                }),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

/// Whether `mode` restricts repeated elements, so that it bounds unbounded quantifiers.
fn is_restrictive(mode: &ast::GraphPathMode) -> bool {
    !matches!(mode, ast::GraphPathMode::Walk)
}

/// A quantifier as an error message writes it, in its normal form (§10.7 SR 2).
fn quantifier_text(quant: &ast::GraphMatchQuantifier) -> String {
    match (quant.lower, quant.upper.map(u32::from)) {
        (0, None) => "`*`".to_string(),
        (1, None) => "`+`".to_string(),
        (lower, None) => format!("`{{{lower},}}`"),
        (lower, Some(upper)) if lower == upper => format!("`{{{lower}}}`"),
        (lower, Some(upper)) => format!("`{{{lower},{upper}}}`"),
    }
}

/// The fewest edges a path pattern can match.
fn min_edges(path: &ast::GraphMatchPathPattern) -> u64 {
    use ast::GraphMatchPathPattern as P;
    match path {
        P::Path(parts) => parts
            .iter()
            .fold(0u64, |n, p| n.saturating_add(min_edges(&p.node))),
        P::Union(parts) | P::Multiset(parts) => {
            parts.iter().map(|p| min_edges(&p.node)).min().unwrap_or(0)
        }
        P::Questioned(_) => 0,
        P::Quantified(q) => u64::from(q.quant.node.lower).saturating_mul(min_edges(&q.path.node)),
        P::Sub(sub) => min_edges(&sub.node.path.node),
        P::Node(_) => 0,
        P::Edge(_) => 1,
        // A simplified pattern names edge labels, so it matches at least one edge.
        _ => 1,
    }
}

/// Whether a path pattern can match an empty path, with no vertex (§10.6 SR 14 and 15). An edge
/// pattern implies a vertex on each side (NOTE 136).
fn can_be_empty(path: &ast::GraphMatchPathPattern) -> bool {
    use ast::GraphMatchPathPattern as P;
    match path {
        P::Path(parts) => parts.iter().all(|p| can_be_empty(&p.node)),
        P::Union(parts) | P::Multiset(parts) => parts.iter().any(|p| can_be_empty(&p.node)),
        P::Questioned(_) => true,
        P::Quantified(q) => q.quant.node.lower == 0 || can_be_empty(&q.path.node),
        P::Sub(sub) => can_be_empty(&sub.node.path.node),
        _ => false,
    }
}

/// The variable of the first vertex pattern of `path`, or with `last` of its last one, when
/// the path exposes it as an unconditional singleton (§10.5 SR 5b and c). An edge pattern at
/// that end has an implicit vertex pattern, with no variable. A vertex pattern under a
/// quantifier, a questioned path, a union or a multiset alternation is not one.
fn end_vertex(path: &ast::GraphMatchPathPattern, last: bool) -> Option<&SymbolPrimitive> {
    use ast::GraphMatchPathPattern as P;
    match path {
        P::Path(parts) => {
            let part = if last { parts.last() } else { parts.first() }?;
            end_vertex(&part.node, last)
        }
        P::Sub(sub) => end_vertex(&sub.node.path.node, last),
        P::Node(node) => node.node.variable.as_ref(),
        _ => None,
    }
}

/// An element variable and the innermost quantifier it is declared under, if any.
#[derive(Debug)]
struct Declared {
    var: GraphVariable,
    quantifier: Option<u32>,
    /// Every quantifier the first declaration is under, outermost first.
    scopes: Vec<u32>,
    /// The path patterns that declare the variable, from 0, in order, without repeats.
    paths: Vec<usize>,
    /// A path pattern that declares the variable under a quantifier.
    quantified_in: Option<usize>,
}

/// The name of each of `paths`, for [`find_graph_name`]. A path variable is declared once.
fn path_spellings(paths: &[GraphPathVariable]) -> impl Iterator<Item = Spellings<'_>> {
    paths.iter().map(|p| (&p.name, &[][..]))
}

/// The spellings of each of `vars`, for [`find_graph_name`].
fn spellings(vars: &[Declared]) -> impl Iterator<Item = Spellings<'_>> {
    vars.iter().map(|d| d.var.spellings())
}

/// The element variables declared where a WHERE clause is written.
#[derive(Debug)]
enum Locals {
    /// The clause is outside the pattern, which declares every variable.
    All,
    /// The variable of a node or edge pattern, if it has one.
    Element(Option<usize>),
    /// The variables of a parenthesized path pattern.
    Parenthesized(Vec<usize>),
}

impl Locals {
    fn declare(&self, variable: usize) -> bool {
        match self {
            Locals::All => true,
            Locals::Element(own) => *own == Some(variable),
            Locals::Parenthesized(own) => own.contains(&variable),
        }
    }
}

/// A WHERE clause inside a pattern, with the quantifiers that enclose it.
#[derive(Debug)]
struct WhereSite<'a> {
    /// The node or edge pattern, or the parenthesized path, that the WHERE belongs to.
    id: Option<NodeId>,
    expr: Option<&'a Expr>,
    scopes: Vec<u32>,
    locals: Locals,
    /// The path pattern the WHERE is inside, from 0; `None` for the graph pattern's WHERE and
    /// for `COLUMNS`.
    path: Option<usize>,
}

impl WhereSite<'_> {
    /// Whether `var` binds one element here, or a list of them.
    fn degree(&self, var: &Declared) -> Degree {
        match var.quantifier {
            Some(q) if !self.scopes.contains(&q) => Degree::Group,
            _ => Degree::Singleton,
        }
    }
}

/// Collects the element variables and the WHERE clauses of a pattern, tracking one scope per
/// quantified path primary.
#[derive(Debug, Default)]
struct Collector<'a> {
    vars: Vec<Declared>,
    scopes: Vec<u32>,
    next_scope: u32,
    /// The variables declared while walking each enclosing parenthesized path.
    declaring: Vec<Vec<usize>>,
    wheres: Vec<WhereSite<'a>>,
    /// The path pattern being walked, from 0.
    path: usize,
    /// Declarations that break a rule of the pattern (§10.4 SR 3, SR 5).
    errors: Vec<AstTransformError>,
    /// The variables declared both as a node and as an edge, each reported once.
    kind_clashes: Vec<usize>,
    /// The variables declared under a quantifier and again elsewhere, each reported once.
    scope_clashes: Vec<usize>,
    /// How many restrictive path modes (TRAIL, ACYCLIC, SIMPLE) enclose the walk.
    restrictive: u32,
    /// Whether the graph pattern is `MATCH DIFFERENT EDGES`.
    different_edges: bool,
    /// For each quantifier, by its scope id: whether it is unbounded with no restrictive
    /// path mode around it, which only `DIFFERENT EDGES` allows.
    unrestricted: Vec<bool>,
    /// How deep parenthesized paths and quantifiers nest at the walk, and whether a pattern
    /// nested too deep has been reported.
    depth: usize,
    too_deep: bool,
    /// The path variables, in the order of their path patterns.
    paths: Vec<GraphPathVariable>,
    /// Whether a subpath variable has been reported.
    subpath_reported: bool,
    /// Whether the path pattern being walked is selective (§10.5 SR 4).
    selective: bool,
    /// For each path pattern, its search prefix as written if it is selective.
    prefixes: Vec<Option<String>>,
    /// For each path pattern, its boundary variables if it is selective.
    boundaries: Vec<Option<SelectiveInfo>>,
}

impl<'a> Collector<'a> {
    fn pattern(&mut self, pattern: &'a ast::GraphPattern) {
        self.different_edges = matches!(
            pattern.match_mode,
            Some(ast::GraphMatchMode::DifferentEdges)
        );
        let keep = pattern.keep.as_ref();
        for (i, path) in pattern.patterns.iter().enumerate() {
            self.path = i;
            if let Some(name) = &path.node.variable {
                self.paths.push(GraphPathVariable {
                    name: name.clone(),
                    pattern: i,
                });
            }
            // §10.4 SR 6b i: under KEEP, no path pattern has its own search prefix.
            if let (Some(_), Some(ast::GraphPathPrefix::Search(own, _))) = (keep, &path.node.prefix)
            {
                self.errors.push(invalid(format!(
                    "path pattern {} has its own search prefix {}, so KEEP cannot apply its prefix: remove one of them",
                    i + 1,
                    search_prefix_text(own)
                )));
            }
            let prefix = effective_prefix(&path.node, keep);
            let restrictive = u32::from(prefix.mode.is_some_and(is_restrictive))
                + u32::from(prefix.inner.is_some_and(is_restrictive));
            self.selective = prefix.is_selective();
            self.prefixes.push(prefix.search.map(search_prefix_text));
            self.restrictive += restrictive;
            self.path(&path.node.path.node);
            self.restrictive -= restrictive;
            self.selective = false;
            let boundaries = prefix.is_selective().then(|| {
                let named = |name: Option<&SymbolPrimitive>| {
                    name.and_then(|name| named(name, spellings(&self.vars)).next())
                };
                SelectiveInfo {
                    left: named(end_vertex(&path.node.path.node, false)),
                    right: named(end_vertex(&path.node.path.node, true)),
                }
            });
            self.boundaries.push(boundaries);
            // §10.6 SR 15: a path pattern's minimum vertex count is above 0.
            if can_be_empty(&path.node.path.node) {
                self.errors.push(invalid(format!(
                    "path pattern {} can match an empty path: give its quantifier a lower bound of at least 1, or add a node pattern outside the quantifier",
                    i + 1
                )));
            }
        }
        // §10.4 SR 3: a variable that two path patterns declare joins them, so it must be an
        // unconditional singleton in each.
        for declared in &self.vars {
            if let ([first, second, ..], Some(quantified)) =
                (declared.paths.as_slice(), declared.quantified_in)
            {
                self.errors.push(invalid(format!(
                    "variable `{}` joins path patterns {} and {}, so it must be a single element in each, but path pattern {} declares it under a quantifier",
                    declared.var.name.value,
                    first + 1,
                    second + 1,
                    quantified + 1
                )));
            }
        }
        self.selective_rules(pattern);
        if let Some(expr) = &pattern.where_clause {
            self.wheres.push(WhereSite {
                id: None,
                expr: Some(expr),
                scopes: vec![],
                locals: Locals::All,
                path: None,
            });
        }
    }

    /// The rules of selective path patterns that span path patterns: §10.4 SR 12 and §10.5
    /// SR 7. §10.5 SR 8 is checked with the references.
    fn selective_rules(&mut self, pattern: &ast::GraphPattern) {
        let selective = self.prefixes.iter().filter(|p| p.is_some()).count();
        let count = pattern.patterns.len();
        // §10.4 SR 12: under DIFFERENT EDGES, a selective path pattern is the only one.
        if self.different_edges && selective > 0 && count > 1 {
            let other = if count > 2 {
                "the other path patterns to their own GRAPH_TABLE"
            } else {
                "the other path pattern to its own GRAPH_TABLE"
            };
            let keep = if pattern
                .keep
                .as_ref()
                .is_some_and(|k| matches!(k, ast::GraphPathPrefix::Search(s, _) if *s != ast::GraphPathSearchPrefix::All))
            {
                ", or drop KEEP"
            } else {
                ""
            };
            self.errors.push(invalid(format!(
                "MATCH DIFFERENT EDGES with a search prefix allows only one path pattern, but this graph pattern has {count}: move {other}, or drop DIFFERENT EDGES{keep}"
            )));
        }
        // §10.5 SR 7: a strict interior variable of a selective path pattern joins nothing.
        for (i, boundaries) in self.boundaries.iter().enumerate() {
            let (Some(boundaries), Some(prefix)) = (boundaries, &self.prefixes[i]) else {
                continue;
            };
            for (v, declared) in self.vars.iter().enumerate() {
                if !declared.paths.contains(&i)
                    || boundaries.left == Some(v)
                    || boundaries.right == Some(v)
                    // §10.4 SR 3 already reports a joined variable under a quantifier.
                    || declared.quantified_in.is_some()
                {
                    continue;
                }
                if let Some(other) = declared.paths.iter().find(|p| **p != i) {
                    self.errors.push(invalid(format!(
                        "variable `{}` is inside the {prefix} path pattern {}, so it cannot join path pattern {}; only its first and last node variables can join",
                        declared.var.name.value,
                        i + 1,
                        other + 1
                    )));
                }
            }
        }
    }

    /// The earlier variable that a declaration of `name` declares again ([`same_name`]), with this
    /// spelling added to it.
    ///
    /// Names that are equal ignoring case are one variable when one of them is unquoted, and then
    /// two different quoted ones are an error, wherever they are.
    fn declared_as(&mut self, name: &SymbolPrimitive) -> Option<usize> {
        let mut same = (0..self.vars.len()).filter(|v| {
            let var = &self.vars[*v].var;
            var.find_spelling(|s| same_name(s, name)).is_some()
        });
        let idx = same.next()?;
        let other = same.next();
        let quoted = |s: &&SymbolPrimitive| s.case == CaseSensitivity::CaseSensitive;
        let known = &self.vars[idx].var;
        let different = match other {
            // `name` is unquoted, and equals two quoted names.
            Some(other) => Some((name, &known.name, &self.vars[other].var.name)),
            // An unquoted name equals this one and an earlier quoted one.
            None if quoted(&name) => {
                let unquoted = known.find_spelling(|s| !quoted(s));
                let earlier = known.find_spelling(|s| quoted(s) && s.value != name.value);
                unquoted.zip(earlier).map(|(u, e)| (u, e, name))
            }
            None => None,
        };
        if let Some((name, first, second)) = different {
            let error = ambiguous_name(name, first, second);
            self.errors.push(error);
        }
        let known = &mut self.vars[idx].var;
        if known.find_spelling(|s| *s == name).is_none() {
            known.other_spellings.push(name.clone());
        }
        Some(idx)
    }

    fn declare(&mut self, name: &SymbolPrimitive, kind: GraphElementKind) -> usize {
        let idx = match self.declared_as(name) {
            Some(idx) => {
                // §10.6 SR 21c ii: a variable declared under a quantifier binds a list, so it
                // cannot join another declaration of it in the same path pattern.
                let earlier = &self.vars[idx];
                if earlier.paths.last() == Some(&self.path)
                    && earlier.quantifier != self.scopes.last().copied()
                    && !self.scope_clashes.contains(&idx)
                {
                    self.scope_clashes.push(idx);
                    self.errors.push(invalid(format!(
                        "variable `{}` is declared under a quantifier and again elsewhere in path pattern {}; a variable under a quantifier binds a list and cannot join, so rename one",
                        earlier.var.name.value,
                        self.path + 1
                    )));
                }
                // §10.4 SR 5: a node variable and an edge variable cannot share a name.
                let declared = &self.vars[idx].var;
                if declared.kind != kind && !self.kind_clashes.contains(&idx) {
                    self.kind_clashes.push(idx);
                    self.errors.push(invalid(format!(
                        "variable `{}` is declared as a node and as an edge: give the node variable and the edge variable different names",
                        declared.name.value
                    )));
                }
                idx
            }
            None => {
                self.vars.push(Declared {
                    var: GraphVariable {
                        name: name.clone(),
                        other_spellings: vec![],
                        kind,
                    },
                    quantifier: self.scopes.last().copied(),
                    scopes: self.scopes.clone(),
                    paths: vec![],
                    quantified_in: None,
                });
                self.vars.len() - 1
            }
        };
        let path = self.path;
        let declared = &mut self.vars[idx];
        if declared.paths.last() != Some(&path) {
            declared.paths.push(path);
        }
        if !self.scopes.is_empty() && declared.quantified_in.is_none() {
            declared.quantified_in = Some(path);
        }
        for declared in &mut self.declaring {
            declared.push(idx);
        }
        idx
    }

    fn element(
        &mut self,
        id: NodeId,
        variable: &Option<SymbolPrimitive>,
        kind: GraphElementKind,
        where_clause: &'a Option<Box<Expr>>,
    ) {
        let idx = variable.as_ref().map(|v| self.declare(v, kind));
        if let Some(expr) = where_clause {
            self.wheres.push(WhereSite {
                id: Some(id),
                expr: Some(expr),
                scopes: self.scopes.clone(),
                locals: Locals::Element(idx),
                path: Some(self.path),
            });
        }
    }

    /// Checks a quantifier: its bounds (§10.7 SR 1, D5), and that an unbounded one can only
    /// repeat finitely often (§10.4 SR 14).
    fn quantifier(&mut self, quant: &ast::GraphMatchQuantifier, body: &ast::GraphMatchPathPattern) {
        let upper = quant.upper.map(u32::from);
        for bound in std::iter::once(quant.lower).chain(upper) {
            if bound > MAX_GRAPH_QUANTIFIER_BOUND {
                self.errors.push(invalid(format!(
                    "the graph pattern quantifier bound {bound} is above the limit of {MAX_GRAPH_QUANTIFIER_BOUND}"
                )));
                break;
            }
        }
        if upper.is_some() {
            return;
        }
        let written = quantifier_text(quant);
        let inner_mode = matches!(
            body,
            ast::GraphMatchPathPattern::Sub(sub) if sub.node.mode.as_ref().is_some_and(is_restrictive)
        );
        // §10.4 SR 14: a restrictive path mode around the quantifier, a selective path
        // pattern or DIFFERENT EDGES keeps its matches finite.
        let bounded = self.restrictive > 0 || self.selective || self.different_edges;
        if !bounded && inner_mode {
            // §9.6 GR 16d: a mode inside the repeated part applies to each repetition.
            self.errors.push(invalid(format!(
                "a path mode inside the repeated part applies to each repetition, so it does not bound {written}: put the mode around the quantified part, as in `TRAIL (a) (() -[e]-> ())* (b)`, write ANY SHORTEST before the path pattern to keep one shortest path per pair of end nodes, or give an upper bound such as `{{1,10}}`"
            )));
        } else if !bounded {
            self.errors.push(invalid(format!(
                "the unbounded quantifier {written} could repeat without end: write TRAIL, ACYCLIC or SIMPLE before the path pattern or inside parentheses that contain {written}, use MATCH DIFFERENT EDGES, write ANY SHORTEST before the path pattern to keep one shortest path per pair of end nodes, or give an upper bound such as `{{1,10}}`"
            )));
        }
        // An implementation restriction: each repetition must add an edge, so that a
        // restrictive path mode bounds the repetitions (SQL/PGQ counts vertices only when an
        // edge separates them, so `TRAIL ((x))*` would have infinitely many matches).
        if min_edges(body) == 0 {
            self.errors.push(invalid(format!(
                "the unbounded quantifier {written} repeats a path that can match no edge, so it could repeat without end: put an edge in it, or give an upper bound"
            )));
        }
    }

    fn path(&mut self, path: &'a ast::GraphMatchPathPattern) {
        use ast::GraphMatchPathPattern as P;
        let nests = matches!(path, P::Sub(_) | P::Quantified(_));
        if nests {
            self.depth += 1;
            if self.depth > MAX_GRAPH_GROUP_DEPTH {
                if !self.too_deep {
                    self.too_deep = true;
                    self.errors.push(invalid(format!(
                        "a graph pattern nests parenthesized paths and quantifiers more than {MAX_GRAPH_GROUP_DEPTH} deep"
                    )));
                }
                self.depth -= 1;
                return;
            }
        }
        self.path_parts(path);
        if nests {
            self.depth -= 1;
        }
    }

    fn path_parts(&mut self, path: &'a ast::GraphMatchPathPattern) {
        use ast::GraphMatchPathPattern as P;
        match path {
            P::Path(parts) | P::Union(parts) | P::Multiset(parts) => {
                for part in parts {
                    self.path(&part.node);
                }
            }
            P::Questioned(part) => self.path(&part.node),
            P::Quantified(quantified) => {
                self.quantifier(&quantified.quant.node, &quantified.path.node);
                self.scopes.push(self.next_scope);
                self.next_scope += 1;
                self.unrestricted
                    .push(quantified.quant.node.upper.is_none() && self.restrictive == 0);
                self.path(&quantified.path.node);
                self.scopes.pop();
            }
            P::Sub(sub) => {
                // Subpath variables only tell operands of a path multiset alternation apart
                // (§4.7.4 NOTE 21), which is not supported yet.
                if sub.node.variable.is_some() && !self.subpath_reported {
                    self.subpath_reported = true;
                    self.errors.push(AstTransformError::NotYetImplemented(
                        "subpath variables `(q = ...)` (SQL/PGQ feature G048)".into(),
                    ));
                }
                let restrictive = sub.node.mode.as_ref().is_some_and(is_restrictive);
                self.restrictive += u32::from(restrictive);
                self.declaring.push(vec![]);
                self.path(&sub.node.path.node);
                self.restrictive -= u32::from(restrictive);
                let declared = self.declaring.pop().unwrap_or_default();
                if let Some(expr) = &sub.node.where_clause {
                    self.wheres.push(WhereSite {
                        id: Some(sub.id),
                        expr: Some(expr),
                        scopes: self.scopes.clone(),
                        locals: Locals::Parenthesized(declared),
                        path: Some(self.path),
                    });
                }
            }
            P::Node(node) => self.element(
                node.id,
                &node.node.variable,
                GraphElementKind::Node,
                &node.node.where_clause,
            ),
            P::Edge(edge) => self.element(
                edge.id,
                &edge.node.variable,
                GraphElementKind::Edge,
                &edge.node.where_clause,
            ),
            // Simplified patterns declare no variables.
            _ => {}
        }
    }
}

/// The error for a reference to `variable` from `site` when `site` is inside a selective path
/// pattern that does not declare it (§10.5 SR 8). A reference to an outer query variable is
/// allowed: it is constant during the match.
fn outside_reference(
    vars: &[Declared],
    prefixes: &[Option<String>],
    site: &WhereSite<'_>,
    variable: usize,
) -> Option<String> {
    let path = site.path?;
    let prefix = prefixes.get(path)?.as_ref()?;
    let declared = &vars[variable];
    if declared.paths.contains(&path) {
        return None;
    }
    let other = match declared.paths.first() {
        Some(p) => format!("path pattern {}", p + 1),
        None => "another path pattern".to_string(),
    };
    Some(format!(
        "the {prefix} path pattern {} references `{}`, which {other} declares; a path pattern with a search prefix can reference only its own variables, so move the condition to the WHERE after the whole pattern",
        path + 1,
        declared.var.name.value
    ))
}

/// The error for a WHERE that reads the list of a variable declared outside it (§4.7.5).
fn list_from_outside(name: &str) -> String {
    format!(
        "variable `{name}` is declared under a quantifier outside this WHERE, so it binds a list here, and a WHERE inside the pattern can read only single elements from outside; move the condition to the WHERE after the whole pattern"
    )
}

/// Finds the references from a WHERE inside the pattern of the `(g MATCH ...)` form to variables
/// declared outside it, and those of them that §4.7.5 and §10.5 SR 8 forbid. That form checks no
/// other rule of references.
struct OutsideRefs<'s, 'a> {
    collector: &'s Collector<'a>,
    site: &'s WhereSite<'a>,
    /// The ids of the AST nodes entered and not yet exited.
    nodes: Vec<NodeId>,
    /// `VarRef`s that are attribute names in a path step (`b` in `a.b`), not variables.
    attribute_names: HashSet<NodeId>,
    nested: Nested,
    /// The variables found.
    outside: Vec<usize>,
    /// Those that a subquery may not read ([`GraphAnalysis::unreadable`]).
    unreadable: Vec<(usize, String)>,
    errors: &'s mut Vec<AstTransformError>,
}

impl<'ast> Visitor<'ast> for OutsideRefs<'_, '_> {
    track_nested!();

    fn enter_ast_node(&mut self, id: NodeId) -> Traverse {
        self.nodes.push(id);
        Traverse::Continue
    }

    fn exit_ast_node(&mut self, _id: NodeId) -> Traverse {
        self.nodes.pop();
        Traverse::Continue
    }

    fn enter_path(&mut self, path: &'ast ast::Path) -> Traverse {
        for step in &path.steps {
            if let PathStep::PathProject(step) = step {
                if let Expr::VarRef(var) = &*step.index {
                    self.attribute_names.insert(var.id);
                }
            }
        }
        Traverse::Continue
    }

    fn enter_var_ref(&mut self, var_ref: &'ast ast::VarRef) -> Traverse {
        if self
            .nodes
            .last()
            .is_some_and(|id| self.attribute_names.contains(id))
            || self.nested.hides(&var_ref.name)
        {
            return Traverse::Continue;
        }
        let vars = &self.collector.vars;
        let found = || named(&var_ref.name, spellings(vars));
        if self.nested.queries == 0 && found().nth(1).is_some() {
            // Lowering the name reports that it is ambiguous.
            return Traverse::Continue;
        }
        for variable in found() {
            if self.site.locals.declare(variable) {
                continue;
            }
            let declared = &vars[variable];
            let prefixes = &self.collector.prefixes;
            let is_list = self.site.degree(declared) != Degree::Singleton;
            let error = outside_reference(vars, prefixes, self.site, variable)
                .or_else(|| is_list.then(|| list_from_outside(&declared.var.name.value)));
            match error {
                None if self.outside.contains(&variable) => {}
                None => self.outside.push(variable),
                Some(error) if self.nested.queries == 0 => self.errors.push(invalid(error)),
                Some(_) if self.unreadable.iter().any(|(v, _)| *v == variable) => {}
                Some(error) => self.unreadable.push((variable, error)),
            }
        }
        Traverse::Continue
    }
}

/// The `VarRef` at the root of `path`, when the first step of the path names a property.
fn property_root(path: &ast::Path) -> Option<NodeId> {
    match (&*path.root, path.steps.first()) {
        (Expr::VarRef(root), Some(step)) if key_name(step).is_some() => Some(root.id),
        _ => None,
    }
}

/// Records where a WHERE of the `(g MATCH ...)` form reads a property of a variable that the
/// pattern of the WHERE declares, and that binds one element there. In this form a WHERE may also
/// read other variables, or a whole payload, and those references are not recorded: an engine may
/// test a WHERE that reads only its own elements without evaluating it.
struct OwnRefs<'s, 'a> {
    vars: &'s [Declared],
    site: &'s WhereSite<'a>,
    references: &'s mut HashMap<NodeId, ElementReference>,
    /// The ids of the AST nodes entered and not yet exited.
    nodes: Vec<NodeId>,
    /// `VarRef`s that are the root of a property reference.
    property_roots: HashSet<NodeId>,
    nested: Nested,
}

impl<'ast> Visitor<'ast> for OwnRefs<'_, '_> {
    fn enter_ast_node(&mut self, id: NodeId) -> Traverse {
        self.nodes.push(id);
        Traverse::Continue
    }

    fn exit_ast_node(&mut self, _id: NodeId) -> Traverse {
        self.nodes.pop();
        Traverse::Continue
    }

    track_nested!();

    fn enter_path(&mut self, path: &'ast ast::Path) -> Traverse {
        self.property_roots.extend(property_root(path));
        Traverse::Continue
    }

    fn enter_var_ref(&mut self, var_ref: &'ast ast::VarRef) -> Traverse {
        let Some(&id) = self.nodes.last() else {
            return Traverse::Continue;
        };
        if !self.nested.is_empty() || !self.property_roots.contains(&id) {
            return Traverse::Continue;
        }
        // Lowering a name that finds two variables is an error.
        if let Ok(Some(variable)) = find_graph_name(&var_ref.name, spellings(self.vars)) {
            let own = self.site.locals.declare(variable);
            let degree = self.site.degree(&self.vars[variable]);
            if own && degree == Degree::Singleton {
                self.references
                    .insert(id, ElementReference { variable, degree });
            }
        }
        Traverse::Continue
    }
}

/// Checks the references to element variables in one WHERE clause or `COLUMNS` item, and
/// records them.
struct RefCheck<'s, 'a> {
    vars: &'s [Declared],
    paths: &'s [GraphPathVariable],
    /// For each quantifier, whether it is unbounded with no restrictive path mode around it.
    unrestricted: &'s [bool],
    /// For each path pattern, its search prefix as written if it is selective.
    prefixes: &'s [Option<String>],
    site: &'s WhereSite<'a>,
    analysis: &'s mut GraphAnalysis,
    errors: &'s mut Vec<AstTransformError>,
    /// The ids of the AST nodes entered and not yet exited.
    nodes: Vec<NodeId>,
    /// `VarRef`s that are attribute names in a path step (`b` in `a.b`), not variables.
    attribute_names: HashSet<NodeId>,
    /// `VarRef`s that are the root of a property reference.
    property_roots: HashSet<NodeId>,
    /// `VarRef`s that are arguments of an element function, with their position from 1 and
    /// the function's name.
    element_args: HashMap<NodeId, (usize, &'static str)>,
    /// `VarRef`s that are the argument of `PATH_LENGTH` and name a path variable.
    path_args: HashSet<NodeId>,
    /// `VarRef`s whose error a function call already reported.
    reported: HashSet<NodeId>,
    nested: Nested,
    /// The aggregates entered and not yet exited, outside subqueries: each with its node id and
    /// the group variables its argument references.
    aggregates: Vec<(Option<NodeId>, Vec<usize>)>,
    /// The variables referenced that are declared outside the clause.
    outside: Vec<usize>,
}

impl<'s, 'a> RefCheck<'s, 'a> {
    fn new(
        collector: &'s Collector<'a>,
        site: &'s WhereSite<'a>,
        analysis: &'s mut GraphAnalysis,
        errors: &'s mut Vec<AstTransformError>,
    ) -> Self {
        RefCheck {
            vars: &collector.vars,
            paths: &collector.paths,
            unrestricted: &collector.unrestricted,
            prefixes: &collector.prefixes,
            site,
            analysis,
            errors,
            nodes: vec![],
            attribute_names: HashSet::new(),
            property_roots: HashSet::new(),
            element_args: HashMap::new(),
            path_args: HashSet::new(),
            reported: HashSet::new(),
            nested: Nested::default(),
            aggregates: vec![],
            outside: vec![],
        }
    }

    fn lookup(&self, name: &SymbolPrimitive) -> Option<usize> {
        named(name, spellings(self.vars)).next()
    }

    fn lookup_path(&self, name: &SymbolPrimitive) -> Option<usize> {
        named(name, path_spellings(self.paths)).next()
    }

    /// Marks the variable an argument names, bare or as the root of a path such as `p.x`, as
    /// reported, so that one wrong argument gives one error.
    fn mark_reported(&mut self, arg: &Expr) {
        let root = match arg {
            Expr::Path(path) => &*path.node.root,
            other => other,
        };
        if let Expr::VarRef(var) = root {
            self.reported.insert(var.id);
        }
    }

    /// What an argument of a graph function is, for an error message: as [`argument_kind`],
    /// but naming the pattern's path and element variables.
    fn arg_kind(&self, arg: &Expr) -> String {
        if let Expr::VarRef(var) = arg {
            if var.node.qualifier == ast::ScopeQualifier::Unqualified {
                if let Some(p) = self.lookup_path(&var.node.name) {
                    return format!("the path variable `{}`", self.paths[p].name.value);
                }
                if let Some(v) = self.lookup(&var.node.name) {
                    let kind = match self.vars[v].var.kind {
                        GraphElementKind::Node => "node",
                        GraphElementKind::Edge => "edge",
                    };
                    return format!("the {kind} variable `{}`", self.vars[v].var.name.value);
                }
            }
        }
        argument_kind(arg)
    }

    fn degree(&self, var: usize) -> Degree {
        self.site.degree(&self.vars[var])
    }
}

impl<'ast> Visitor<'ast> for RefCheck<'_, '_> {
    fn enter_ast_node(&mut self, id: NodeId) -> Traverse {
        self.nodes.push(id);
        Traverse::Continue
    }

    fn exit_ast_node(&mut self, _id: NodeId) -> Traverse {
        self.nodes.pop();
        Traverse::Continue
    }

    fn enter_path(&mut self, path: &'ast ast::Path) -> Traverse {
        for step in &path.steps {
            if let PathStep::PathProject(step) = step {
                if let Expr::VarRef(var) = &*step.index {
                    self.attribute_names.insert(var.id);
                }
            }
        }
        // The positions where an element variable may appear: the root of a path whose first
        // step names a property. Further kinds (such as function arguments) can be added here.
        self.property_roots.extend(property_root(path));
        Traverse::Continue
    }

    fn enter_var_ref(&mut self, var_ref: &'ast ast::VarRef) -> Traverse {
        let Some(&id) = self.nodes.last() else {
            return Traverse::Continue;
        };
        if self.attribute_names.contains(&id)
            || self.reported.contains(&id)
            || self.nested.hides(&var_ref.name)
        {
            return Traverse::Continue;
        }
        let all = spellings(self.vars).chain(path_spellings(self.paths));
        if let Err(error) = find_graph_name(&var_ref.name, all) {
            self.errors.push(error);
            return Traverse::Continue;
        }
        if let Some(path) = self.lookup_path(&var_ref.name) {
            let name = &self.paths[path].name.value;
            if self.site.expr.is_some() {
                // §4.7.5, §6.10 SR 1, §10.6 SR 23: only COLUMNS can reference a path variable.
                self.errors.push(invalid(format!(
                    "path variable `{name}` can only be used in COLUMNS: return `PATH_LENGTH({name}) AS len` as a column and filter on `len` outside the GRAPH_TABLE"
                )));
            } else if !self.path_args.contains(&id) {
                self.errors.push(invalid(format!(
                    "path variable `{name}` can only be used as the argument of PATH_LENGTH, such as `PATH_LENGTH({name})`"
                )));
            } else if self.nested.queries > 0 {
                self.errors.push(AstTransformError::NotYetImplemented(
                    "path variables in a subquery".into(),
                ));
            } else {
                self.analysis.path_references.insert(id, path);
            }
            return Traverse::Continue;
        }
        let Some(variable) = self.lookup(&var_ref.name) else {
            return Traverse::Continue;
        };
        let name = &self.vars[variable].var.name.value;
        let element_arg = self.element_args.get(&id).copied();
        if !self.property_roots.contains(&id) && element_arg.is_none() {
            self.errors.push(invalid(format!(
                "element variable `{name}` can only be used in a property reference, such as `{name}.name`, or in an element function, such as `ELEMENT_ID({name})`"
            )));
            return Traverse::Continue;
        }
        if self.nested.queries > 0 {
            self.errors.push(AstTransformError::NotYetImplemented(
                "element variables in a subquery".into(),
            ));
            return Traverse::Continue;
        }
        if let Some(error) = outside_reference(self.vars, self.prefixes, self.site, variable) {
            self.errors.push(invalid(error));
            return Traverse::Continue;
        }
        if !self.site.locals.declare(variable) {
            if self.degree(variable) == Degree::Group {
                self.errors.push(invalid(list_from_outside(name)));
                return Traverse::Continue;
            }
            if !self.outside.contains(&variable) {
                self.outside.push(variable);
            }
        }
        let degree = self.degree(variable);
        // An element function takes a single element, even inside an aggregate (§6.6 SR 1,
        // §8.3 SR 1, §8.5 and §8.6 SR 1, §8.8 SR 2).
        if let (Some((position, func)), Degree::Group) = (element_arg, degree) {
            self.errors.push(invalid(format!(
                "argument {position} of {func} must be a single element, but `{name}` is declared under a quantifier and binds a list here"
            )));
            return Traverse::Continue;
        }
        if degree == Degree::Group {
            let Some((_, group)) = self.aggregates.last_mut() else {
                self.errors.push(invalid(format!(
                    "variable `{name}` is declared under a quantifier, so it binds a list here; use it inside an aggregate, such as `COUNT({name}.id)`"
                )));
                return Traverse::Continue;
            };
            if !group.contains(&variable) {
                group.push(variable);
            }
            // §6.3 SR 2c: the list must be effectively bounded where it is aggregated. Only
            // MATCH DIFFERENT EDGES allows an unbounded quantifier outside a restrictive path
            // mode, and inside a parenthesized path its list has no bound (§10.6 SR 21e iii).
            let parenthesized = matches!(self.site.locals, Locals::Parenthesized(_));
            let unbounded = self.vars[variable]
                .scopes
                .iter()
                .any(|s| !self.site.scopes.contains(s) && self.unrestricted[*s as usize]);
            if parenthesized && unbounded {
                self.errors.push(invalid(format!(
                    "variable `{name}` can repeat without end inside these parentheses, so an aggregate here cannot read it; move the condition to the graph pattern WHERE or to COLUMNS"
                )));
                return Traverse::Continue;
            }
        }
        self.analysis
            .references
            .insert(id, ElementReference { variable, degree });
        Traverse::Continue
    }

    fn enter_graph_element_call(&mut self, call: &'ast ast::GraphElementCall) -> Traverse {
        // The analysis of the other graph match checks its calls.
        if !self.nested.matches.is_empty() {
            return Traverse::Continue;
        }
        let func = call.func.name();
        // §6.10, §10.11: PATH_LENGTH takes a path variable.
        if call.func == ast::GraphElementFn::PathLength {
            for arg in &call.args {
                match &**arg {
                    Expr::VarRef(var)
                        if var.node.qualifier == ast::ScopeQualifier::Unqualified
                            && self.lookup_path(&var.node.name).is_some() =>
                    {
                        self.path_args.insert(var.id);
                    }
                    other => {
                        self.mark_reported(other);
                        self.errors.push(invalid(format!(
                            "the argument of PATH_LENGTH must be a path variable, declared as `p = ...` before a path pattern, but it is {}",
                            self.arg_kind(other)
                        )));
                    }
                }
            }
            return Traverse::Continue;
        }
        // §8.2 SR 1, §8.4 SR 1 and 2: the kind of element each argument must be.
        let kinds: &[GraphElementKind] = match call.func {
            ast::GraphElementFn::IsDirected { .. } => &[GraphElementKind::Edge],
            ast::GraphElementFn::IsSourceOf { .. }
            | ast::GraphElementFn::IsDestinationOf { .. } => {
                &[GraphElementKind::Node, GraphElementKind::Edge]
            }
            _ => &[],
        };
        let kind_name = |kind: GraphElementKind| match kind {
            GraphElementKind::Node => "a node variable",
            GraphElementKind::Edge => "an edge variable",
        };
        for (i, arg) in call.args.iter().enumerate() {
            match &**arg {
                Expr::VarRef(var)
                    if var.node.qualifier == ast::ScopeQualifier::Unqualified
                        && self.lookup(&var.node.name).is_some() =>
                {
                    self.element_args.insert(var.id, (i + 1, func));
                    let declared = self.lookup(&var.node.name).map(|v| &self.vars[v].var);
                    if let (Some(want), Some(declared)) = (kinds.get(i), declared) {
                        if declared.kind != *want {
                            self.errors.push(invalid(format!(
                                "argument {} of {func} must be {}, but `{}` is {}",
                                i + 1,
                                kind_name(*want),
                                var.node.name.value,
                                kind_name(declared.kind)
                            )));
                        }
                    }
                }
                other => {
                    self.mark_reported(other);
                    self.errors.push(invalid(format!(
                        "argument {} of {func} must be an element variable, such as `x`, but it is {}",
                        i + 1,
                        self.arg_kind(other)
                    )));
                }
            }
        }
        Traverse::Continue
    }

    track_nested!();

    fn enter_call_agg(&mut self, _call_agg: &'ast ast::CallAgg) -> Traverse {
        if !self.nested.is_empty() {
            return Traverse::Continue;
        }
        if !self.aggregates.is_empty() {
            self.errors.push(invalid(
                "an aggregate in a graph pattern cannot contain another aggregate",
            ));
        }
        let id = self.nodes.last().copied();
        self.aggregates.push((id, vec![]));
        Traverse::Continue
    }

    fn exit_call_agg(&mut self, _call_agg: &'ast ast::CallAgg) -> Traverse {
        if !self.nested.is_empty() {
            return Traverse::Continue;
        }
        let Some((id, group)) = self.aggregates.pop() else {
            return Traverse::Continue;
        };
        // §6.3 SR 2c: a within-match aggregate aggregates exactly one group variable.
        match group.as_slice() {
            [] => self.errors.push(invalid(
                "an aggregate in a graph pattern must aggregate a variable declared under a quantifier, such as `COUNT(e.id)`",
            )),
            [variable] => match id {
                Some(id) => {
                    self.analysis.aggregates.insert(
                        id,
                        GraphAggregate {
                            variable: *variable,
                        },
                    );
                }
                // Every aggregate is inside an AST node, which the visitor entered.
                None => self.errors.push(AstTransformError::IllegalState(
                    "an aggregate with no node id".into(),
                )),
            },
            [first, second, ..] => self.errors.push(invalid(format!(
                "an aggregate in a graph pattern aggregates one variable declared under a quantifier, but this one aggregates `{}` and `{}`",
                self.vars[*first].var.name.value, self.vars[*second].var.name.value
            ))),
        }
        Traverse::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first graph match in `query`.
    struct FindMatch<'ast>(Option<&'ast ast::GraphMatch>);

    impl<'ast> Visitor<'ast> for FindMatch<'ast> {
        fn enter_graph_match(&mut self, graph_match: &'ast ast::GraphMatch) -> Traverse {
            self.0.get_or_insert(graph_match);
            Traverse::Continue
        }
    }

    fn analyze(query: &str, form: GraphForm) -> Result<GraphAnalysis, Vec<String>> {
        let parsed = partiql_parser::Parser::default()
            .parse(query)
            .expect("parse");
        let mut find = FindMatch(None);
        parsed.statements[0].visit(&mut find);
        analyze_graph_match(find.0.expect("a graph match"), form)
            .map_err(|errors| errors.iter().map(ToString::to_string).collect())
    }

    fn table(query: &str) -> Result<GraphAnalysis, Vec<String>> {
        analyze(query, GraphForm::GraphTable)
    }

    fn columns(query: &str) -> Vec<String> {
        table(query)
            .expect("no errors")
            .columns
            .into_iter()
            .map(|c| c.value)
            .collect()
    }

    #[track_caller]
    fn fails_with(query: &str, message: &str) {
        let errors = table(query).expect_err("an error");
        assert!(
            errors.iter().any(|e| e == message),
            "`{query}` failed with {errors:?}; expected `{message}`"
        );
    }

    const E2_X: &str =
        "element variable `x` can only be used in a property reference, such as `x.name`, or in an element function, such as `ELEMENT_ID(x)`";

    /// The parser's own nesting limit is lower, so only an AST that another program builds
    /// reaches this one.
    #[test]
    fn groups_nest_at_most_256_deep() {
        let parsed = partiql_parser::Parser::default()
            .parse("SELECT 1 FROM (g MATCH ((a) -[]-> (b)))")
            .expect("parse");
        let mut find = FindMatch(None);
        parsed.statements[0].visit(&mut find);
        let mut graph_match = find.0.expect("a graph match").clone();
        let mut analyze_at = |levels: usize| {
            for _ in 0..levels {
                let path = &mut graph_match.pattern.node.patterns[0].node.path;
                let id = path.id;
                let inner = path.clone();
                let node = ast::GraphPathSubPattern {
                    variable: None,
                    mode: None,
                    path: inner,
                    where_clause: None,
                };
                path.node = ast::GraphMatchPathPattern::Sub(Box::new(ast::AstNode { id, node }));
            }
            analyze_graph_match(&graph_match, GraphForm::Match)
                .map(|_| ())
                .map_err(|errors| errors.iter().map(ToString::to_string).collect::<Vec<_>>())
        };
        // The pattern's own group is the first level
        assert_eq!(analyze_at(255), Ok(()));
        let errors = analyze_at(1).expect_err("one level more");
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].ends_with(
                "a graph pattern nests parenthesized paths and quantifiers more than 256 deep"
            ),
            "{errors:?}"
        );
    }

    /// Element functions take element variables of the GRAPH_TABLE (§10.10, §4.7.5).
    #[test]
    fn element_function_arguments() {
        let ok = table(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x WHERE x IS LABELED A) -[e]-> (y) \
             WHERE SAME(x, y) COLUMNS (ELEMENT_ID(x) AS id, ALL_DIFFERENT(x, e, y) AS d, \
             PROPERTY_EXISTS(e, w) AS w, y IS NOT LABELED B AS b))",
        )
        .expect("no errors");
        assert_eq!(ok.references.len(), 9);
        assert!(ok
            .references
            .values()
            .all(|r| r.degree == Degree::Singleton));
        // Names find variables as references do.
        table("SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (ELEMENT_ID(X) AS id))")
            .expect("no errors");
        table(r#"SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (ELEMENT_ID("x") AS id))"#)
            .expect("no errors");
        fails_with(
            r#"SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (ELEMENT_ID("X") AS id))"#,
            "argument 1 of ELEMENT_ID must be an element variable, such as `x`, but it is `X`, which the pattern does not declare",
        );

        let not_an_element_variable = |kind: &str| {
            format!("argument 1 of ELEMENT_ID must be an element variable, such as `x`, but it is {kind}")
        };
        for (arg, kind) in [
            ("x.id", "a path"),
            ("1", "a literal"),
            ("'x'", "a literal"),
            ("t", "`t`, which the pattern does not declare"),
            ("upper(x.id)", "a function call"),
            ("ELEMENT_ID(x)", "a function call"),
            ("x.a + 1", "an operator"),
            ("(SELECT VALUE 1 FROM <<1>>)", "a subquery"),
            ("[x.a]", "an expression"),
            ("@x", "an expression"),
        ] {
            fails_with(
                &format!(
                    "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (ELEMENT_ID({arg}) AS i))"
                ),
                &not_an_element_variable(kind),
            );
        }
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) -> (y) COLUMNS (SAME(x, 'y') AS s))",
            "argument 2 of SAME must be an element variable, such as `x`, but it is a literal",
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x.a IS LABELED A AS l))",
            "argument 1 of IS LABELED must be an element variable, such as `x`, but it is a path",
        );
        // A bare variable outside an element function is still E2.
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (ELEMENT_ID(x) || x AS v))",
            E2_X,
        );
        gt_ok("(a) -[e WHERE SAME(a, e)]-> (b)");
        // Subqueries keep their error.
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS ((SELECT VALUE ELEMENT_ID(x) FROM <<1>>) AS c))",
            "Not yet implemented: element variables in a subquery",
        );
    }

    /// An element function takes a single element, even inside an aggregate.
    #[test]
    fn element_function_needs_a_singleton() {
        let not_a_singleton = "argument 1 of ELEMENT_ID must be a single element, but `e` is declared under a quantifier and binds a list here";
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,3} (b) COLUMNS (ELEMENT_ID(e) AS i))",
            not_a_singleton,
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,3} (b) COLUMNS (COUNT(ELEMENT_ID(e)) AS n))",
            not_a_singleton,
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,3} (b) WHERE e IS LABELED T COLUMNS (a.x AS x))",
            "argument 1 of IS LABELED must be a single element, but `e` is declared under a quantifier and binds a list here",
        );
        // Inside the quantifier the reference is a singleton.
        assert!(table(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e WHERE e IS LABELED T]->{1,3} (b) COLUMNS (a.x AS x))"
        )
        .is_ok());
    }

    /// The `(g MATCH ...)` form binds payloads, so element functions are an error there.
    #[test]
    fn element_function_in_the_match_form() {
        let outside_graph_table = |q: &str, name: &str| {
            let errors = analyze(q, GraphForm::Match).expect_err("an error");
            assert_eq!(
                errors,
                vec![format!("{name} needs element variables, so it is only allowed inside GRAPH_TABLE: write `GRAPH_TABLE (g MATCH ... COLUMNS (...))`")]
            );
        };
        outside_graph_table(
            "SELECT * FROM (g MATCH (x WHERE ELEMENT_ID(x) = 'a'))",
            "ELEMENT_ID",
        );
        outside_graph_table(
            "SELECT * FROM (g MATCH (x) -> (y) WHERE SAME(x, y))",
            "SAME",
        );
        outside_graph_table(
            "SELECT * FROM (g MATCH (x WHERE x IS LABELED A))",
            "IS LABELED",
        );
        assert!(analyze(
            "SELECT * FROM (g MATCH (x WHERE x.a = 1))",
            GraphForm::Match
        )
        .is_ok());
    }

    #[test]
    fn implicit_column_names() {
        assert_eq!(
            columns(
                r#"SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x.title, x."Title2", x['t'], t.k, x.a + 1 AS e))"#
            ),
            vec!["title", "Title2", "t", "k", "e"]
        );
        assert_eq!(
            columns("SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (k))"),
            vec!["k"]
        );
    }

    #[test]
    fn unnamed_column() {
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x.id AS id, x.a + 1))",
            "COLUMNS item 2 needs a name: write `<expression> AS <name>`",
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x.a.b))",
            "COLUMNS item 1 needs a name: write `<expression> AS <name>`",
        );
    }

    #[test]
    fn duplicate_columns() {
        let dup =
            |names: &str| format!("COLUMNS has two columns named {names}: rename one with AS");
        // A regular name clashes with any spelling of it; both spellings are shown.
        fails_with(
            r#"SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x.a AS a, x.b AS "A"))"#,
            &dup("`a` and `A`"),
        );
        fails_with(
            r#"SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x.a AS a, x.b AS "a"))"#,
            &dup("`a`"),
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) -> (y) COLUMNS (x.id, y.id))",
            &dup("`id`"),
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) -> (y) COLUMNS (x.id, y.name AS ID))",
            &dup("`id` and `ID`"),
        );
        assert_eq!(
            columns(r#"SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x.a AS "a", x.b AS "A"))"#),
            vec!["a", "A"]
        );
    }

    #[test]
    fn element_variable_outside_a_property_reference() {
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x AS v))",
            E2_X,
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x WHERE x IS NOT NULL) COLUMNS (x.a AS a))",
            E2_X,
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x[1 + 1] AS v))",
            E2_X,
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS ((SELECT VALUE x FROM <<1>>) AS c))",
            E2_X,
        );
        // An attribute named like a variable is not a reference to it.
        assert_eq!(
            columns("SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (x.x))"),
            vec!["x"]
        );
    }

    #[test]
    fn not_yet_implemented() {
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS ((SELECT VALUE x.a FROM <<1>>) AS c))",
            "Not yet implemented: element variables in a subquery",
        );
    }

    const NO_GROUP: &str = "an aggregate in a graph pattern must aggregate a variable declared under a quantifier, such as `COUNT(e.id)`";

    /// §6.3 SR 2c and 2d: an aggregate in a graph pattern aggregates exactly one group
    /// variable, effectively bounded where it is read.
    #[test]
    fn aggregates_over_group_variables() {
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (COUNT(x.a) AS c))",
            NO_GROUP,
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) -> (y) WHERE COUNT(x.a) > 1 COLUMNS (x.a AS a))",
            NO_GROUP,
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) -[e]->{1,3} (y) COLUMNS (COUNT(*) AS c))",
            NO_GROUP,
        );
        let two = "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,3} (b) -[f]->{1,3} (c) COLUMNS (SUM(e.w + f.w) AS s))";
        fails_with(
            two,
            "an aggregate in a graph pattern aggregates one variable declared under a quantifier, but this one aggregates `e` and `f`",
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,3} (b) COLUMNS (SUM(COUNT(e.w)) AS s))",
            "an aggregate in a graph pattern cannot contain another aggregate",
        );
        // Under DIFFERENT EDGES alone, `*` has no bound inside the parentheses around it.
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH DIFFERENT EDGES ((a)-[e]->*(b) WHERE SUM(e.w) > 1) COLUMNS (a.x AS x))",
            "variable `e` can repeat without end inside these parentheses, so an aggregate here cannot read it; move the condition to the graph pattern WHERE or to COLUMNS",
        );
        for ok in [
            "SELECT 1 FROM GRAPH_TABLE (g MATCH DIFFERENT EDGES (a)-[e]->*(b) COLUMNS (SUM(e.w) AS s))",
            "SELECT 1 FROM GRAPH_TABLE (g MATCH TRAIL ((a)-[e]->*(b) WHERE SUM(e.w) > 1) COLUMNS (a.x AS x))",
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a)-[e]->{1,3}(b) WHERE SUM(e.w) < 100 COLUMNS (COUNT(e.id) AS n, a.x AS x))",
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a)-[e]->{1,3}(b) COLUMNS (MAX(e.w * a.k) AS m))",
        ] {
            let analysis = table(ok).unwrap_or_else(|e| panic!("`{ok}`: {e:?}"));
            assert!(!analysis.aggregates.is_empty(), "`{ok}`");
        }
    }

    fn match_fails_with(query: &str, message: &str) {
        match analyze(query, GraphForm::Match) {
            Ok(_) => panic!("`{query}` passed; expected `{message}`"),
            Err(errors) => assert!(
                errors.iter().any(|e| e == message),
                "`{query}` failed with {errors:?}; expected `{message}`"
            ),
        }
    }

    /// The quantifier rules hold in both forms (§10.4 SR 14, §10.6 SR 15 and 21c, §10.7).
    #[test]
    fn quantifier_rules() {
        let in_both = |pattern: &str, message: &str| {
            fails_with(
                &format!("SELECT 1 FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (1 AS c))"),
                message,
            );
            match_fails_with(&format!("SELECT * FROM (g MATCH {pattern})"), message);
        };
        let too_large =
            |b: u32| format!("the graph pattern quantifier bound {b} is above the limit of 1000");
        in_both("(a)-[e]->{1,1001}(b)", &too_large(1001));
        in_both("TRAIL (a)-[e]->{1001,}(b)", &too_large(1001));
        let unbounded = |q: &str| {
            format!("the unbounded quantifier `{q}` could repeat without end: write TRAIL, ACYCLIC or SIMPLE before the path pattern or inside parentheses that contain `{q}`, use MATCH DIFFERENT EDGES, write ANY SHORTEST before the path pattern to keep one shortest path per pair of end nodes, or give an upper bound such as `{{1,10}}`")
        };
        in_both("(a)-[e]->*(b)", &unbounded("*"));
        in_both("(a)-[e]->+(b)", &unbounded("+"));
        in_both("(a)-[e]->{2,}(b)", &unbounded("{2,}"));
        in_both("(a)-[e]->{,}(b)", &unbounded("*"));
        in_both(
            "(a) (TRAIL () -[e]-> ())* (b)",
            "a path mode inside the repeated part applies to each repetition, so it does not bound `*`: put the mode around the quantified part, as in `TRAIL (a) (() -[e]-> ())* (b)`, write ANY SHORTEST before the path pattern to keep one shortest path per pair of end nodes, or give an upper bound such as `{1,10}`",
        );
        in_both(
            "(a) -[e]->{1,2} (b) -[e]-> (c)",
            "variable `e` is declared under a quantifier and again elsewhere in path pattern 1; a variable under a quantifier binds a list and cannot join, so rename one",
        );
        in_both(
            "->*",
            "path pattern 1 can match an empty path: give its quantifier a lower bound of at least 1, or add a node pattern outside the quantifier",
        );
        let no_edge = |q: &str| {
            format!("the unbounded quantifier `{q}` repeats a path that can match no edge, so it could repeat without end: put an edge in it, or give an upper bound")
        };
        in_both("TRAIL (x) ((a))*", &no_edge("*"));
        in_both("TRAIL (x) ((a) -[]->{0,2} (b))*", &no_edge("*"));
        for ok in [
            "(a)-[e]->{1,1000}(b)",
            "(a)-[e]->{,3}(b)",
            "TRAIL (a)-[e]->*(b)",
            "(a) (TRAIL (b)-[e]->*(c))",
            "TRAIL (a) (WALK (b)-[e]->*(c))",
            "(a) (SIMPLE (b)-[e]->+(c))",
            "DIFFERENT EDGES (a)-[e]->*(b)",
            "((x)-[]->(y)-[]->(x)){1,2}",
        ] {
            table(&format!(
                "SELECT 1 FROM GRAPH_TABLE (g MATCH {ok} COLUMNS (1 AS c))"
            ))
            .unwrap_or_else(|e| panic!("`{ok}`: {e:?}"));
            analyze(&format!("SELECT * FROM (g MATCH {ok})"), GraphForm::Match)
                .unwrap_or_else(|e| panic!("`{ok}`: {e:?}"));
        }
    }

    /// §8.2 SR 1, §8.4 SR 1 and 2: IS DIRECTED takes an edge, and IS SOURCE OF and
    /// IS DESTINATION OF take a node, then an edge, each a single element.
    #[test]
    fn edge_predicate_arguments() {
        let q = |cols: &str| {
            format!("SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e]-> (b) COLUMNS ({cols} AS c))")
        };
        for cols in [
            "e IS DIRECTED",
            "e IS NOT DIRECTED",
            "a IS SOURCE OF e",
            "b IS NOT DESTINATION OF e",
        ] {
            assert!(table(&q(cols)).is_ok(), "{cols}");
        }
        fails_with(
            &q("a IS DIRECTED"),
            "argument 1 of IS DIRECTED must be an edge variable, but `a` is a node variable",
        );
        fails_with(
            &q("e IS SOURCE OF e"),
            "argument 1 of IS SOURCE OF must be a node variable, but `e` is an edge variable",
        );
        fails_with(
            &q("a IS DESTINATION OF b"),
            "argument 2 of IS DESTINATION OF must be an edge variable, but `b` is a node variable",
        );
        fails_with(
            &q("a.x IS DIRECTED"),
            "argument 1 of IS DIRECTED must be an element variable, such as `x`, but it is a path",
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,2} (b) COLUMNS (e IS DIRECTED AS c))",
            "argument 1 of IS DIRECTED must be a single element, but `e` is declared under a quantifier and binds a list here",
        );
        assert_eq!(
            analyze("SELECT 1 FROM (g MATCH (a) -[e]-> (b) WHERE e IS DIRECTED)", GraphForm::Match)
                .expect_err("an error"),
            vec!["IS DIRECTED needs element variables, so it is only allowed inside GRAPH_TABLE: write `GRAPH_TABLE (g MATCH ... COLUMNS (...))`".to_string()]
        );
    }

    /// §10.4 SR 5: a node variable and an edge variable cannot share a name, in either form,
    /// within one path pattern or across several.
    #[test]
    fn a_node_and_an_edge_cannot_share_a_name() {
        let clash = |name: &str| {
            format!("variable `{name}` is declared as a node and as an edge: give the node variable and the edge variable different names")
        };
        for (pattern, name) in [
            ("(x) -[x]-> (y)", "x"),
            ("(x) -[e]-> (y), () -[X]-> ()", "x"),
            ("() -[e]-> (), (e)", "e"),
        ] {
            for query in [
                format!("SELECT 1 FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (1 AS c))"),
                format!("SELECT 1 FROM (g MATCH {pattern})"),
            ] {
                let form = if query.contains("GRAPH_TABLE") {
                    GraphForm::GraphTable
                } else {
                    GraphForm::Match
                };
                assert_eq!(
                    analyze(&query, form).expect_err("an error"),
                    vec![clash(name)],
                    "{query}"
                );
            }
        }
        // The other errors of the match are reported with it.
        let no_columns = "Not yet implemented: GRAPH_TABLE without COLUMNS (SQL/PGQ feature G905); add `COLUMNS (...)`, or write `(g MATCH ...)` without GRAPH_TABLE";
        assert_eq!(
            table("SELECT 1 FROM GRAPH_TABLE (g MATCH (x) -[x]-> (y))").expect_err("an error"),
            vec![clash("x"), no_columns.to_string()]
        );
        assert_eq!(
            analyze("(g MATCH (x) -[x]-> (y) COLUMNS (x.a AS a))", GraphForm::Match)
                .expect_err("an error"),
            vec![
                clash("x"),
                "COLUMNS is only allowed in GRAPH_TABLE: write `GRAPH_TABLE (g MATCH ... COLUMNS (...))`".to_string()
            ]
        );
        assert_eq!(
            analyze("(g MATCH (x) -[x]-> (y WHERE ELEMENT_ID(y) = 'a'))", GraphForm::Match)
                .expect_err("an error"),
            vec![
                clash("x"),
                "ELEMENT_ID needs element variables, so it is only allowed inside GRAPH_TABLE: write `GRAPH_TABLE (g MATCH ... COLUMNS (...))`".to_string()
            ]
        );
        // One kind, several declarations, is fine.
        assert!(table(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) -[e]-> (y), (y) -[e]-> (x) COLUMNS (1 AS c))"
        )
        .is_ok());
    }

    /// §10.4 SR 3: a variable that joins path patterns is a single element in each.
    #[test]
    fn a_shared_variable_is_a_singleton() {
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,3} (b), (c) -[e]-> (d) COLUMNS (1 AS c))",
            "variable `e` joins path patterns 1 and 2, so it must be a single element in each, but path pattern 1 declares it under a quantifier",
        );
        // A variable declared in one path pattern only, under a quantifier, is not shared.
        assert!(table(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,3} (b), (c) COLUMNS (1 AS c))"
        )
        .is_ok());
    }

    #[test]
    fn declarations_find_each_other_as_references_do() {
        let names = |query: &str| -> Vec<String> {
            table(query)
                .expect("ok")
                .variables
                .into_iter()
                .map(|v| v.name.value)
                .collect()
        };
        assert_eq!(
            names("SELECT 1 FROM GRAPH_TABLE (g MATCH (x) -> (X) COLUMNS (X.a AS a))"),
            vec!["x"]
        );
        assert_eq!(
            names(r#"SELECT 1 FROM GRAPH_TABLE (g MATCH ("x") -> (X) COLUMNS (x.a AS a))"#),
            vec!["x"]
        );
        assert_eq!(
            names(r#"SELECT 1 FROM GRAPH_TABLE (g MATCH (x) -> ("X") COLUMNS ("X".a AS a))"#),
            vec!["x"]
        );
        assert_eq!(
            names(r#"SELECT 1 FROM GRAPH_TABLE (g MATCH ("x") -> ("X") COLUMNS ("X".a AS a))"#),
            vec!["x", "X"]
        );
    }

    #[test]
    fn columns_clause_by_form() {
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x))",
            "Not yet implemented: GRAPH_TABLE without COLUMNS (SQL/PGQ feature G905); add `COLUMNS (...)`, or write `(g MATCH ...)` without GRAPH_TABLE",
        );
        let errors =
            analyze("(g MATCH (x) COLUMNS (x.a AS a))", GraphForm::Match).expect_err("an error");
        assert_eq!(
            errors,
            vec!["COLUMNS is only allowed in GRAPH_TABLE: write `GRAPH_TABLE (g MATCH ... COLUMNS (...))`"]
        );
        let ok = analyze("(g MATCH (x WHERE x = 1) -[e]-> (y))", GraphForm::Match).expect("ok");
        assert_eq!(ok.variables.len(), 3);
        assert!(ok.references.is_empty());
        let own = analyze(
            "(g MATCH (x WHERE x.a = 1) -[e]-> (y WHERE x.a = 1))",
            GraphForm::Match,
        )
        .expect("ok");
        let references: Vec<_> = own.references.values().map(|r| r.variable).collect();
        assert_eq!(references, vec![0]);
        // The WHERE of a path reads its own variables, and `e` only inside its quantifier.
        let path = analyze(
            "(g MATCH (x) (-[e]-> () WHERE e.a = 1 AND x.a = 1){1,2} (y) WHERE y.a = 1 AND e.a = 1 AND x = 1)",
            GraphForm::Match,
        )
        .expect("ok");
        let mut references: Vec<_> = path.references.values().map(|r| r.variable).collect();
        references.sort_unstable();
        assert_eq!(references, vec![1, 2]);
    }

    #[test]
    fn non_local_predicates() {
        // Where the WHERE of each pattern goes, in both forms
        for (pattern, expected) in [
            ("(a) -[k WHERE k.x > 1]-> (b)", None),
            ("(a) -[k WHERE k.x > a.x]-> (b)", Some(WherePlace::Path)),
            ("(a WHERE a.x > b.x) -[k]-> (b)", Some(WherePlace::Path)),
            (
                "((a) -[k]-> (b) WHERE k.x > c.x) -> (c)",
                Some(WherePlace::Path),
            ),
            ("(a WHERE a.x > b.x), (b)", Some(WherePlace::Pattern)),
            // `b` joins both path patterns, so the second one declares it too
            (
                "(a) -> (b), (c WHERE c.x > b.x) -> (b)",
                Some(WherePlace::Path),
            ),
            (
                "((x) -> (y WHERE y.x > x.x)){1,2}",
                Some(WherePlace::Repetition(vec![])),
            ),
            (
                "(a) ((x) -> (y WHERE y.x > x.x + a.x)){1,2}",
                Some(WherePlace::Repetition(vec![0])),
            ),
            (
                "(a) -[k WHERE k.x > b.x]->{1,2} (b)",
                Some(WherePlace::Repetition(vec![2])),
            ),
            (
                "(a) ((x) -[k WHERE k.x > x.x]->{1,2} (y)){1,2} (b)",
                Some(WherePlace::Repetition(vec![1])),
            ),
        ] {
            for query in [
                format!("SELECT 1 FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (1 AS c))"),
                format!("SELECT * FROM (g MATCH {pattern})"),
            ] {
                let form = match query.contains("COLUMNS") {
                    true => GraphForm::GraphTable,
                    false => GraphForm::Match,
                };
                let analysis = analyze(&query, form).expect(&query);
                let places: Vec<_> = analysis.where_places.into_values().collect();
                assert_eq!(places, Vec::from_iter(expected.clone()), "{query}");
            }
        }
        in_both_forms(
            "(a) -[e]->{1,2} () -[f WHERE f.x > e.x]-> (b)",
            "variable `e` is declared under a quantifier outside this WHERE, so it binds a list here, and a WHERE inside the pattern can read only single elements from outside; move the condition to the WHERE after the whole pattern",
        );
        // The WHERE after the pattern sees every variable, and names the pattern does not
        // declare are left to name resolution.
        table(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e]-> (b) WHERE e.x = a.x COLUMNS (e.x AS x))",
        )
        .expect("ok");
        table(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e WHERE e.x = t.x]-> (b) COLUMNS (e.x AS x))",
        )
        .expect("ok");
    }

    #[test]
    fn degrees() {
        let analysis =
            table("SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e WHERE e.w > 1]->{1,3} (b) COLUMNS (a.id AS id))")
                .expect("ok");
        let e = analysis
            .variables
            .iter()
            .position(|v| v.name.value == "e")
            .expect("e");
        assert_eq!(analysis.variables[e].kind, GraphElementKind::Edge);
        let degrees: Vec<_> = analysis
            .references
            .values()
            .map(|r| (r.variable, r.degree))
            .collect();
        assert!(degrees.contains(&(e, Degree::Singleton)));
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,3} (b) COLUMNS (e.w AS w))",
            "variable `e` is declared under a quantifier, so it binds a list here; use it inside an aggregate, such as `COUNT(e.id)`",
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,3} (b) WHERE e.w > 1 COLUMNS (a.id AS id))",
            "variable `e` is declared under a quantifier, so it binds a list here; use it inside an aggregate, such as `COUNT(e.id)`",
        );
    }

    /// `SELECT 1 FROM GRAPH_TABLE (g MATCH <pattern> COLUMNS (<columns>))`.
    fn gt(pattern: &str, columns: &str) -> String {
        format!("SELECT 1 FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS ({columns}))")
    }

    fn outside_path_length(p: &str) -> String {
        format!("path variable `{p}` can only be used as the argument of PATH_LENGTH, such as `PATH_LENGTH({p})`")
    }

    fn in_a_where(p: &str) -> String {
        format!("path variable `{p}` can only be used in COLUMNS: return `PATH_LENGTH({p}) AS len` as a column and filter on `len` outside the GRAPH_TABLE")
    }

    fn not_a_path_variable(kind: &str) -> String {
        format!("the argument of PATH_LENGTH must be a path variable, declared as `p = ...` before a path pattern, but it is {kind}")
    }

    /// Path variables (G004) are declared before a path pattern, and `PATH_LENGTH` (G802)
    /// reads them in COLUMNS (§10.4, §6.10).
    #[test]
    fn path_variables() {
        let analysis = table(&gt(
            "p = TRAIL (a) -[e]->{0,3} (b), q = (b) -[f]-> (c)",
            "PATH_LENGTH(p) AS n, PATH_LENGTH(Q) AS m, a.id AS id",
        ))
        .expect("ok");
        let paths: Vec<_> = analysis
            .paths
            .iter()
            .map(|p| (p.name.value.as_str(), p.pattern))
            .collect();
        assert_eq!(paths, vec![("p", 0), ("q", 1)]);
        let mut refs: Vec<_> = analysis.path_references.values().copied().collect();
        refs.sort_unstable();
        assert_eq!(refs, vec![0, 1]);
        // A path variable hides an outer name, and is an unconditional singleton: an
        // aggregate over it aggregates no group variable.
        table(&gt("p = (a)", "PATH_LENGTH(p) + 1 AS n")).expect("ok");
        fails_with(
            &gt("p = (a) -[e]->{1,3} (b)", "SUM(PATH_LENGTH(p)) AS n"),
            "an aggregate in a graph pattern must aggregate a variable declared under a quantifier, such as `COUNT(e.id)`",
        );
        table(&gt(
            "p = (a) -[e]->{1,3} (b)",
            "SUM(e.w) + PATH_LENGTH(p) AS n",
        ))
        .expect("ok");
    }

    /// §4.7.4: a path variable is declared once, and an identifier names at most one graph
    /// pattern variable.
    #[test]
    fn path_variable_names() {
        fails_with(
            &gt("p = (a), P = (b)", "a.id AS id"),
            "path variable `p` is declared by path patterns 1 and 2; a path variable names one path pattern, so rename one",
        );
        // A quoted name clashes with an unquoted one in either order (§5.2).
        fails_with(
            &gt("p = (a), \"P\" = (b)", "a.id AS id"),
            "path variable `p` is declared by path patterns 1 and 2; a path variable names one path pattern, so rename one",
        );
        fails_with(
            &gt("\"P\" = (a), p = (b)", "a.id AS id"),
            "path variable `P` is declared by path patterns 1 and 2; a path variable names one path pattern, so rename one",
        );
        table(&gt("\"p\" = (a), \"P\" = (b)", "a.id AS id")).expect("distinct quoted names");
        fails_with(
            &gt("\"P\" = (p)", "1 AS c"),
            "variable `P` is declared as a path variable and as a node variable: give them different names",
        );
        for pattern in ["p = (p)", "(p), p = (a)", "p = (a), (p)"] {
            fails_with(
                &gt(pattern, "1 AS c"),
                "variable `p` is declared as a path variable and as a node variable: give them different names",
            );
        }
        fails_with(
            &gt("p = (a) -[p]-> (b)", "1 AS c"),
            "variable `p` is declared as a path variable and as an edge variable: give them different names",
        );
    }

    /// §4.7.5, §6.10 SR 1, §10.6 SR 23: a path variable is used only in COLUMNS, and only as
    /// the argument of PATH_LENGTH.
    #[test]
    fn path_variable_references() {
        for column in ["p AS c", "p.x AS c", "p['x'] AS c", "COUNT(p) AS c"] {
            fails_with(&gt("p = (a) -[e]-> (b)", column), &outside_path_length("p"));
        }
        fails_with(
            &gt("p = (a) -[e]-> (b)", "ELEMENT_ID(p) AS c"),
            "argument 1 of ELEMENT_ID must be an element variable, such as `x`, but it is the path variable `p`",
        );
        for pattern in [
            "p = (a WHERE PATH_LENGTH(p) > 1) -[e]-> (b)",
            "p = ((a) -[e]-> (b) WHERE PATH_LENGTH(p) > 1)",
            "p = (a) -[e]-> (b) WHERE PATH_LENGTH(p) > 1",
            "p = (a) -[e]-> (b) WHERE p IS NULL",
        ] {
            fails_with(&gt(pattern, "a.id AS id"), &in_a_where("p"));
        }
        fails_with(
            &gt("p = (a) -[e]-> (b)", "PATH_LENGTH(e) AS n"),
            &not_a_path_variable("the edge variable `e`"),
        );
        fails_with(
            &gt("p = (a)", "PATH_LENGTH(1) AS n"),
            &not_a_path_variable("a literal"),
        );
        fails_with(
            &gt("p = (a)", "PATH_LENGTH(t) AS n"),
            &not_a_path_variable("`t`, which the pattern does not declare"),
        );
        fails_with(
            &gt("p = (a)", "(SELECT VALUE PATH_LENGTH(p) FROM <<1>>) AS n"),
            "Not yet implemented: path variables in a subquery",
        );
        // Each mistake is reported once.
        let errors = table(&gt("p = (a)", "PATH_LENGTH(a) AS n")).expect_err("an error");
        assert_eq!(errors, vec![not_a_path_variable("the node variable `a`")]);
        let errors = table(&gt("p = (a)", "PATH_LENGTH(p.x) AS n")).expect_err("an error");
        assert_eq!(errors, vec![not_a_path_variable("a path")]);
    }

    /// The `(g MATCH ...)` form has no path results (RFC-0033), and no form has subpath
    /// variables yet (G048).
    #[test]
    fn path_variables_by_form() {
        let e33 = "Not yet implemented: path variables in the (g MATCH ...) form, which does not define a path result; write `GRAPH_TABLE (g MATCH p = ... COLUMNS (PATH_LENGTH(p) AS len))`";
        let errors = analyze(
            "SELECT 1 FROM (g MATCH p = (x WHERE PATH_LENGTH(p) > 0))",
            GraphForm::Match,
        )
        .expect_err("an error");
        assert_eq!(errors, vec![e33.to_string()]);
        match_fails_with(
            "SELECT 1 FROM (g MATCH (x WHERE PATH_LENGTH(x) > 0))",
            "PATH_LENGTH needs a path variable, so it is only allowed in GRAPH_TABLE COLUMNS: write `GRAPH_TABLE (g MATCH p = ... COLUMNS (PATH_LENGTH(p) AS len))`",
        );
        let g048 = "Not yet implemented: subpath variables `(q = ...)` (SQL/PGQ feature G048)";
        match_fails_with("SELECT 1 FROM (g MATCH (q = (a) -> (b)))", g048);
        fails_with(&gt("(q = (a) -> (b))", "a.id AS id"), g048);
    }

    fn gt_ok(pattern: &str) -> GraphAnalysis {
        let q = format!("SELECT 1 FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (1 AS c))");
        table(&q).unwrap_or_else(|e| panic!("`{q}`: {e:?}"))
    }

    fn in_both_forms(pattern: &str, message: &str) {
        fails_with(
            &format!("SELECT 1 FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (1 AS c))"),
            message,
        );
        match_fails_with(&format!("SELECT * FROM (g MATCH {pattern})"), message);
    }

    /// §10.4 SR 14c: a selective path pattern allows an unbounded quantifier, in both forms,
    /// and E26 still holds.
    #[test]
    fn selective_prefixes_bound_quantifiers() {
        for prefix in [
            "ANY",
            "ANY 2",
            "ANY SHORTEST",
            "ALL SHORTEST",
            "SHORTEST 3",
            "SHORTEST 2 GROUP",
            "SHORTEST GROUP",
            "ANY SHORTEST WALK",
        ] {
            for q in ["*", "+", "{2,}"] {
                let pattern = format!("{prefix} (a)-[e]->{q}(b)");
                gt_ok(&pattern);
                analyze(
                    &format!("SELECT * FROM (g MATCH {pattern})"),
                    GraphForm::Match,
                )
                .unwrap_or_else(|e| panic!("`{pattern}`: {e:?}"));
            }
            gt_ok(&format!("{prefix} (a) (() -[e]-> ())* (b)"));
            gt_ok(&format!("(a) -[e]->* (b) KEEP {prefix}"));
        }
        // KEEP makes every path pattern selective.
        gt_ok("(a)-[e]->*(b) KEEP ANY SHORTEST");
        // ALL is not a search prefix that selects (§10.5 SR 4).
        in_both_forms(
            "ALL (a)-[e]->*(b)",
            "the unbounded quantifier `*` could repeat without end: write TRAIL, ACYCLIC or SIMPLE before the path pattern or inside parentheses that contain `*`, use MATCH DIFFERENT EDGES, write ANY SHORTEST before the path pattern to keep one shortest path per pair of end nodes, or give an upper bound such as `{1,10}`",
        );
        gt_ok("ALL TRAIL (a)-[e]->*(b)");
        gt_ok("(a)-[e]->*(b) KEEP TRAIL");
        in_both_forms(
            "ANY SHORTEST TRAIL (x) ((a))*",
            "the unbounded quantifier `*` repeats a path that can match no edge, so it could repeat without end: put an edge in it, or give an upper bound",
        );
    }

    /// §10.10 SR 4 with §10.6 SR 21e iii: inside parentheses, an aggregate cannot read an
    /// unbounded group variable of a selective WALK pattern, though COLUMNS and the graph
    /// pattern WHERE can (SR 21h ii, NOTE 141).
    #[test]
    fn selective_aggregates() {
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH ANY SHORTEST ((a)-[e]->*(b) WHERE SUM(e.w) > 1) COLUMNS (1 AS c))",
            "variable `e` can repeat without end inside these parentheses, so an aggregate here cannot read it; move the condition to the graph pattern WHERE or to COLUMNS",
        );
        table("SELECT 1 FROM GRAPH_TABLE (g MATCH ANY SHORTEST (a)-[e]->*(b) WHERE SUM(e.w) > 1 COLUMNS (SUM(e.w) AS w))")
            .expect("an aggregate in COLUMNS and the graph pattern WHERE");
        table("SELECT 1 FROM GRAPH_TABLE (g MATCH ANY SHORTEST ((a)-[e]->{1,5}(b) WHERE SUM(e.w) > 1) COLUMNS (1 AS c))")
            .expect("a bounded group variable");
    }

    /// §10.4 SR 6b i: under KEEP, no path pattern has its own search prefix.
    #[test]
    fn keep_over_a_search_prefix() {
        in_both_forms(
            "(a) -> (b), ANY SHORTEST (b) -> (c) KEEP ANY",
            "path pattern 2 has its own search prefix ANY SHORTEST, so KEEP cannot apply its prefix: remove one of them",
        );
        in_both_forms(
            "ALL TRAIL (a) -> (b) KEEP TRAIL",
            "path pattern 1 has its own search prefix ALL, so KEEP cannot apply its prefix: remove one of them",
        );
        // A path mode prefix is allowed under KEEP.
        gt_ok("TRAIL (a) -[e]->* (b), SIMPLE (b) -> (c) KEEP ANY SHORTEST");
    }

    /// §10.4 SR 12: under DIFFERENT EDGES, a selective path pattern is the only path pattern.
    #[test]
    fn different_edges_with_a_selective_pattern() {
        in_both_forms(
            "DIFFERENT EDGES ANY SHORTEST (a) ->* (b), (b) -> (c)",
            "MATCH DIFFERENT EDGES with a search prefix allows only one path pattern, but this graph pattern has 2: move the other path pattern to its own GRAPH_TABLE, or drop DIFFERENT EDGES",
        );
        in_both_forms(
            "DIFFERENT EDGES (a) -> (b), (b) -> (c), (c) -> (d) KEEP ANY",
            "MATCH DIFFERENT EDGES with a search prefix allows only one path pattern, but this graph pattern has 3: move the other path patterns to their own GRAPH_TABLE, or drop DIFFERENT EDGES, or drop KEEP",
        );
        gt_ok("DIFFERENT EDGES ANY SHORTEST (a) -[e]->* (b)");
        gt_ok("DIFFERENT EDGES (a) -[e]->* (b), (b) -> (c)");
    }

    /// §10.5 SR 5 and 7, NOTE 127: only the boundary variables of a selective path pattern join
    /// other path patterns.
    #[test]
    fn selective_interior_variables() {
        in_both_forms(
            "ANY SHORTEST (a) -> (m) ->* (b), (m) -> (c)",
            "variable `m` is inside the ANY SHORTEST path pattern 1, so it cannot join path pattern 2; only its first and last node variables can join",
        );
        in_both_forms(
            "(m) -> (c), SHORTEST 2 GROUP (a) -[e]-> (m) -> (b)",
            "variable `m` is inside the SHORTEST 2 GROUP path pattern 2, so it cannot join path pattern 1; only its first and last node variables can join",
        );
        in_both_forms(
            "(a) -[e]-> (b), ANY (c) -[e]-> (d)",
            "variable `e` is inside the ANY path pattern 2, so it cannot join path pattern 1; only its first and last node variables can join",
        );
        // A variable at an end under a quantifier is not a boundary variable.
        in_both_forms(
            "ANY SHORTEST (() -[e]-> (m))+ -> (b), (x) -[e]-> (y)",
            "variable `e` joins path patterns 1 and 2, so it must be a single element in each, but path pattern 1 declares it under a quantifier",
        );
        // Boundary variables join exterior variables and other selective boundary variables.
        let analysis = gt_ok("ANY SHORTEST (a) ->* (b), ANY SHORTEST (b) ->* (c), (c) -> (d)");
        let b = analysis.variables.iter().position(|v| v.name.value == "b");
        let a = analysis.variables.iter().position(|v| v.name.value == "a");
        let c = analysis.variables.iter().position(|v| v.name.value == "c");
        assert_eq!(
            analysis.selective,
            vec![
                Some(SelectiveInfo { left: a, right: b }),
                Some(SelectiveInfo { left: b, right: c }),
                None
            ]
        );
        // The ends of parenthesized paths are boundaries; an edge at an end leaves none.
        let analysis = gt_ok("ANY ((a) -> (m)) ->* ((b)), (a) -> (b)");
        assert_eq!(
            analysis.selective,
            vec![
                Some(SelectiveInfo {
                    left: Some(0),
                    right: analysis.variables.iter().position(|v| v.name.value == "b")
                }),
                None
            ]
        );
        let analysis = gt_ok("ANY -[e]->* (b)");
        assert_eq!(analysis.selective[0].map(|s| s.left), Some(None));
        // A variable at both ends is a boundary variable.
        gt_ok("ANY SHORTEST (a) ->+ (a), (a) -> (c)");
    }

    /// §10.5 SR 8: a selective path pattern references only its own variables. Outer query
    /// variables are constants during the match.
    #[test]
    fn selective_outside_references() {
        in_both_forms(
            "(c) -> (d), ANY SHORTEST (a WHERE a.x = c.x) ->* (b)",
            "the ANY SHORTEST path pattern 2 references `c`, which path pattern 1 declares; a path pattern with a search prefix can reference only its own variables, so move the condition to the WHERE after the whole pattern",
        );
        in_both_forms(
            "ANY ((a) ->* (b) WHERE a.x = c.x), (c) -> (d)",
            "the ANY path pattern 1 references `c`, which path pattern 2 declares; a path pattern with a search prefix can reference only its own variables, so move the condition to the WHERE after the whole pattern",
        );
        // An attribute named like another pattern's variable is not a reference to it.
        gt_ok("(c) -> (d), ANY SHORTEST (a WHERE a.c = 1) ->* (b)");
        analyze(
            "SELECT * FROM (g MATCH (c) -> (d), ANY SHORTEST (a WHERE a.c = 1) ->* (b))",
            GraphForm::Match,
        )
        .expect("an attribute name");
        // Own variables, outer variables and the graph pattern WHERE are fine.
        gt_ok("ANY SHORTEST ((a) -[e]->* (b) WHERE a.x = b.x), (b) -> (c) WHERE a.x = c.x");
        table("SELECT 1 FROM t, GRAPH_TABLE (g MATCH ANY SHORTEST (a WHERE a.x = t.x) ->* (b) COLUMNS (1 AS c))")
            .expect("an outer variable");
        // So is an own variable declared outside the element.
        gt_ok("ANY SHORTEST (a) -> (b WHERE b.x = a.x)");
    }
}
