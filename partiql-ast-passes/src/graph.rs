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
use std::collections::{HashMap, HashSet};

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
    /// The name as first declared, with its case sensitivity. References find it as
    /// [`SymbolPrimitive`] lookups do: exactly when quoted, ignoring case otherwise.
    pub name: SymbolPrimitive,
    /// Whether the variable binds to nodes or to edges.
    pub kind: GraphElementKind,
}

/// How many elements a reference to an element variable stands for (§4.7.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Degree {
    /// At most one element. This covers both the unconditional and the conditional singletons
    /// of §4.7.5; a later version may split it into two variants.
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

/// The result of [`analyze_graph_match`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct GraphAnalysis {
    /// The element variables, in the order they are first declared.
    pub variables: Vec<GraphVariable>,
    /// For a `GRAPH_TABLE`, the name of each `COLUMNS` item, in order.
    pub columns: Vec<SymbolPrimitive>,
    /// For a `GRAPH_TABLE`, each reference to an element variable, by the id of its `VarRef`.
    pub references: HashMap<NodeId, ElementReference>,
}

impl GraphAnalysis {
    /// The index in [`Self::variables`] of the variable that `name`, written in the pattern or
    /// in a reference, names: exactly if `name` is quoted, ignoring case otherwise.
    pub fn variable_named(&self, name: &SymbolPrimitive) -> Option<usize> {
        self.variables
            .iter()
            .position(|v| refers_to(name, &v.name.value))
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
        ..GraphAnalysis::default()
    };

    let columns = match (form, &shape.cols) {
        (GraphForm::Match, None) => {
            let mut find = FindElementCall(None);
            graph_match.pattern.visit(&mut find);
            if let Some(func) = find.0 {
                errors.push(element_call_outside_graph_table(func));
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
        let mut check = RefCheck::new(&collector.vars, site, false, &mut analysis, &mut errors);
        site.expr.visit(&mut check);
    }
    let all = WhereSite {
        expr: None,
        scopes: vec![],
        locals: Locals::All,
    };
    for (i, column) in columns.iter().enumerate() {
        let ast::GraphTableColumnDef::Expr(expr, alias) = column else {
            errors.push(AstTransformError::NotYetImplemented(
                "x.* in GRAPH_TABLE COLUMNS".into(),
            ));
            continue;
        };
        let mut check = RefCheck::new(&collector.vars, &all, true, &mut analysis, &mut errors);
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
        if let Some(earlier) = analysis.columns[..i].iter().find(|n| names_clash(n, name)) {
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
        | Expr::IsType(_) => "an operator".into(),
        Expr::Query(_) => "a subquery".into(),
        _ => "an expression".into(),
    }
}

/// Finds the first graph element function or predicate in a tree.
struct FindElementCall<'ast>(Option<&'ast ast::GraphElementFn>);

impl<'ast> Visitor<'ast> for FindElementCall<'ast> {
    fn enter_graph_element_call(&mut self, call: &'ast ast::GraphElementCall) -> Traverse {
        self.0.get_or_insert(&call.func);
        Traverse::Continue
    }
}

/// Whether reference `name` refers to a variable declared as `declared`: exactly if the
/// reference is quoted, else ignoring case.
fn refers_to(name: &SymbolPrimitive, declared: &str) -> bool {
    match name.case {
        CaseSensitivity::CaseSensitive => name.value == declared,
        _ => unicase::eq(name.value.as_str(), declared),
    }
}

/// Whether two column names would be found by the same lookup: exactly equal when both are
/// quoted, equal ignoring case otherwise (SQL §5.2, SQL/PGQ §7.1 SR 2)m)).
fn names_clash(a: &SymbolPrimitive, b: &SymbolPrimitive) -> bool {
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
            (Expr::VarRef(_), [PathStep::PathProject(step) | PathStep::PathIndex(step)]) => {
                key_name(&step.index)
            }
            _ => None,
        },
        _ => None,
    }
}

/// The attribute name of a path step `.name`, `."Name"`, `['name']` or `[name]`.
fn key_name(index: &Expr) -> Option<SymbolPrimitive> {
    match index {
        Expr::VarRef(var) => Some(var.node.name.clone()),
        Expr::Lit(lit) => match &lit.node {
            ast::Lit::CharStringLit(s) => Some(SymbolPrimitive {
                value: s.clone(),
                case: CaseSensitivity::CaseInsensitive,
            }),
            _ => None,
        },
        _ => None,
    }
}

/// An element variable and the innermost quantifier it is declared under, if any.
#[derive(Debug)]
struct Declared {
    var: GraphVariable,
    quantifier: Option<u32>,
    /// The path patterns that declare the variable, from 0, in order, without repeats.
    paths: Vec<usize>,
    /// A path pattern that declares the variable under a quantifier.
    quantified_in: Option<usize>,
}

/// The element variables a WHERE clause may reference.
#[derive(Debug)]
enum Locals {
    All,
    /// Only these variables. A reference to another one needs the optional feature this
    /// describes, which is not supported yet.
    Only(Vec<usize>, NonLocal),
}

/// The WHERE clauses whose references to variables declared outside them are an optional
/// SQL/PGQ feature.
#[derive(Debug, Clone, Copy)]
enum NonLocal {
    /// The WHERE of a node or edge pattern (feature G041).
    Element,
    /// The WHERE of a parenthesized path pattern (feature G051).
    Parenthesized,
}

/// A WHERE clause inside a pattern, with the quantifiers that enclose it.
#[derive(Debug)]
struct WhereSite<'a> {
    expr: Option<&'a Expr>,
    scopes: Vec<u32>,
    locals: Locals,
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
}

impl<'a> Collector<'a> {
    fn pattern(&mut self, pattern: &'a ast::GraphPattern) {
        for (i, path) in pattern.patterns.iter().enumerate() {
            self.path = i;
            self.path(&path.node.path.node);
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
        if let Some(expr) = &pattern.where_clause {
            self.wheres.push(WhereSite {
                expr: Some(expr),
                scopes: vec![],
                locals: Locals::All,
            });
        }
    }

    fn declare(&mut self, name: &SymbolPrimitive, kind: GraphElementKind) -> usize {
        // A later declaration finds an earlier one as a reference would, so `(x) -> (X)` is
        // one variable.
        let idx = match self
            .vars
            .iter()
            .position(|d| refers_to(name, &d.var.name.value))
        {
            Some(idx) => {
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
                        kind,
                    },
                    quantifier: self.scopes.last().copied(),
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
        variable: &Option<SymbolPrimitive>,
        kind: GraphElementKind,
        where_clause: &'a Option<Box<Expr>>,
    ) {
        let idx = variable.as_ref().map(|v| self.declare(v, kind));
        if let Some(expr) = where_clause {
            self.wheres.push(WhereSite {
                expr: Some(expr),
                scopes: self.scopes.clone(),
                locals: Locals::Only(idx.into_iter().collect(), NonLocal::Element),
            });
        }
    }

    fn path(&mut self, path: &'a ast::GraphMatchPathPattern) {
        use ast::GraphMatchPathPattern as P;
        match path {
            P::Path(parts) | P::Union(parts) | P::Multiset(parts) => {
                for part in parts {
                    self.path(&part.node);
                }
            }
            P::Questioned(part) => self.path(&part.node),
            P::Quantified(quantified) => {
                self.scopes.push(self.next_scope);
                self.next_scope += 1;
                self.path(&quantified.path.node);
                self.scopes.pop();
            }
            P::Sub(sub) => {
                self.declaring.push(vec![]);
                self.path(&sub.node.path.node);
                let declared = self.declaring.pop().unwrap_or_default();
                if let Some(expr) = &sub.node.where_clause {
                    self.wheres.push(WhereSite {
                        expr: Some(expr),
                        scopes: self.scopes.clone(),
                        locals: Locals::Only(declared, NonLocal::Parenthesized),
                    });
                }
            }
            P::Node(node) => self.element(
                &node.node.variable,
                GraphElementKind::Node,
                &node.node.where_clause,
            ),
            P::Edge(edge) => self.element(
                &edge.node.variable,
                GraphElementKind::Edge,
                &edge.node.where_clause,
            ),
            // Simplified patterns declare no variables.
            _ => {}
        }
    }
}

/// Checks the references to element variables in one WHERE clause or `COLUMNS` item, and
/// records them.
struct RefCheck<'s, 'a> {
    vars: &'s [Declared],
    site: &'s WhereSite<'a>,
    in_columns: bool,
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
    subqueries: u32,
    aggregates: u32,
}

impl<'s, 'a> RefCheck<'s, 'a> {
    fn new(
        vars: &'s [Declared],
        site: &'s WhereSite<'a>,
        in_columns: bool,
        analysis: &'s mut GraphAnalysis,
        errors: &'s mut Vec<AstTransformError>,
    ) -> Self {
        RefCheck {
            vars,
            site,
            in_columns,
            analysis,
            errors,
            nodes: vec![],
            attribute_names: HashSet::new(),
            property_roots: HashSet::new(),
            element_args: HashMap::new(),
            subqueries: 0,
            aggregates: 0,
        }
    }

    fn lookup(&self, name: &SymbolPrimitive) -> Option<usize> {
        self.vars
            .iter()
            .position(|d| refers_to(name, &d.var.name.value))
    }

    fn degree(&self, var: usize) -> Degree {
        match self.vars[var].quantifier {
            Some(q) if !self.site.scopes.contains(&q) => Degree::Group,
            _ => Degree::Singleton,
        }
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
            if let PathStep::PathProject(step) | PathStep::PathIndex(step) = step {
                if let Expr::VarRef(var) = &*step.index {
                    self.attribute_names.insert(var.id);
                }
            }
        }
        // The positions where an element variable may appear: the root of a path whose first
        // step names a property. Further kinds (such as function arguments) can be added here.
        if let (Expr::VarRef(root), Some(PathStep::PathProject(step) | PathStep::PathIndex(step))) =
            (&*path.root, path.steps.first())
        {
            if key_name(&step.index).is_some() {
                self.property_roots.insert(root.id);
            }
        }
        Traverse::Continue
    }

    fn enter_var_ref(&mut self, var_ref: &'ast ast::VarRef) -> Traverse {
        let Some(&id) = self.nodes.last() else {
            return Traverse::Continue;
        };
        if self.attribute_names.contains(&id) {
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
        if self.subqueries > 0 {
            self.errors.push(AstTransformError::NotYetImplemented(
                "element variables in a subquery".into(),
            ));
            return Traverse::Continue;
        }
        if let Locals::Only(locals, non_local) = &self.site.locals {
            if !locals.contains(&variable) {
                let (clause, feature) = match non_local {
                    NonLocal::Element => ("an element pattern", "G041"),
                    NonLocal::Parenthesized => ("a parenthesized path pattern", "G051"),
                };
                self.errors.push(AstTransformError::NotYetImplemented(format!(
                    "a WHERE clause of {clause} that references a variable declared outside it, here `{name}` (SQL/PGQ feature {feature}); move the condition to the WHERE after the whole pattern"
                )));
                return Traverse::Continue;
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
        if degree == Degree::Group && self.aggregates == 0 {
            self.errors.push(invalid(format!(
                "variable `{name}` is declared under a quantifier, so it binds a list here; use it inside an aggregate, such as `COUNT({name}.id)`"
            )));
            return Traverse::Continue;
        }
        self.analysis
            .references
            .insert(id, ElementReference { variable, degree });
        Traverse::Continue
    }

    fn enter_graph_element_call(&mut self, call: &'ast ast::GraphElementCall) -> Traverse {
        let func = call.func.name();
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
                other => self.errors.push(invalid(format!(
                    "argument {} of {func} must be an element variable, such as `x`, but it is {}",
                    i + 1,
                    argument_kind(other)
                ))),
            }
        }
        Traverse::Continue
    }

    fn enter_query(&mut self, _query: &'ast ast::Query) -> Traverse {
        self.subqueries += 1;
        Traverse::Continue
    }

    fn exit_query(&mut self, _query: &'ast ast::Query) -> Traverse {
        self.subqueries -= 1;
        Traverse::Continue
    }

    fn enter_call_agg(&mut self, _call_agg: &'ast ast::CallAgg) -> Traverse {
        if self.subqueries == 0 {
            let place = if self.in_columns {
                "aggregate functions in GRAPH_TABLE COLUMNS"
            } else {
                "aggregate functions in a graph pattern WHERE clause"
            };
            self.errors
                .push(AstTransformError::NotYetImplemented(place.into()));
        }
        self.aggregates += 1;
        Traverse::Continue
    }

    fn exit_call_agg(&mut self, _call_agg: &'ast ast::CallAgg) -> Traverse {
        self.aggregates -= 1;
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
        // Locality and subqueries keep their errors.
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e WHERE SAME(a, e)]-> (b) COLUMNS (a.x AS x))",
            "Not yet implemented: a WHERE clause of an element pattern that references a variable declared outside it, here `a` (SQL/PGQ feature G041); move the condition to the WHERE after the whole pattern",
        );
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
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) COLUMNS (COUNT(x.a) AS c))",
            "Not yet implemented: aggregate functions in GRAPH_TABLE COLUMNS",
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (x) -> (y) WHERE COUNT(x.a) > 1 COLUMNS (x.a AS a))",
            "Not yet implemented: aggregate functions in a graph pattern WHERE clause",
        );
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
            names(r#"SELECT 1 FROM GRAPH_TABLE (g MATCH (x) -> ("X") COLUMNS (x.a AS a))"#),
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
    }

    #[test]
    fn non_local_predicates() {
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) -[e WHERE e.x = a.x]-> (b) COLUMNS (e.x AS x))",
            "Not yet implemented: a WHERE clause of an element pattern that references a variable declared outside it, here `a` (SQL/PGQ feature G041); move the condition to the WHERE after the whole pattern",
        );
        fails_with(
            "SELECT 1 FROM GRAPH_TABLE (g MATCH (a) ((b) -> (c) WHERE b.x = a.x) COLUMNS (b.x AS x))",
            "Not yet implemented: a WHERE clause of a parenthesized path pattern that references a variable declared outside it, here `a` (SQL/PGQ feature G051); move the condition to the WHERE after the whole pattern",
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
}
