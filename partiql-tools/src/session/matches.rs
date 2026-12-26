//! Which nodes and edges a query's graph matches gave (EXPERIMENTAL), for the graph page.
//!
//! A `GRAPH_TABLE` row has columns, not elements, so the query runs once more with a hidden
//! attribute, [`MATCH_ELEMENTS`], in each match's row: the elements of the match's paths. The
//! second run ([`QueryAgain`]) is the same query with the same `FROM`, `WHERE`, `ORDER BY` and
//! `LIMIT`, where only the `SELECT` also returns that attribute. So the elements are those of the
//! rows that the user got, and `ANY` picks the same paths. A subquery in `FROM` passes the
//! attribute up. One whose rows cannot have it, since it groups, runs alone, and so does each arm
//! of a set operation.
//!
//! The second run has the graph and nothing else. It has no tables, so it never touches the
//! database and can run on another thread, and no table functions, so `exec()` and `curl()` do
//! not run twice. A query that reads any of them has no second run.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use partiql_ast::ast;
use partiql_ast::visit::{Traverse, Visit, Visitor};
use partiql_ast_passes::error::AstTransformError;
use partiql_common::catalog::{CatalogId, EntryId};
use partiql_common::node::NodeId;
use partiql_graph::{GraphError, DEFAULT_MAX_GRAPH_BINDINGS};
use partiql_logical::LogicalStatement;
use partiql_value::{BindingsName, GEdgeId, GNodeId, Value};
use partiql_vm::source::{CatalogScans, DataSource, DataSourceHandle, ScanId, TableFunctionHandle};
use partiql_vm::value::VmGraph;
use partiql_vm::{
    CompilationCatalog, CompilationContext, CompiledPlan, EngineError, EvaluationMode,
    ExecutionCatalog, ExecutionContext, ExecutionResult, PartiQLVM, PlanCompiler, MATCH_ELEMENTS,
};

use crate::catalog::{
    canonical_name, hash_to_entry_id, PropertyGraphMetadata, PropertyGraphSource,
};
use crate::common::lower_statement;
use crate::row_codec::GraphRead;
use crate::session::property_graph::Names;
use crate::session::value::row_to_value;

/// The name that the second run gives each hidden column and each `FROM` item without one, before
/// its number. It starts with a NUL to stay clear of the names that queries use.
const HIDDEN: &str = "\0m";

const CATALOG_NAME: &str = "default";

/// Why the elements of a query are not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NoMatches {
    /// Not a query with a match on this graph in its `FROM` or in a subquery there.
    NoGraphPattern,
    /// Its patterns on this graph are only in places that the second run does not follow.
    NotFollowed,
    /// It reads a table, another graph or a table function too.
    ReadsMore,
    /// The second run did too much work, or was stopped.
    TooMuch,
    /// The second run failed.
    Failed,
}

/// The elements that a query's matches are made of.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Matches {
    /// The rows of the second run.
    pub rows: usize,
    /// Whether the query groups or drops rows after matching, so that these are all the matches
    /// behind its rows.
    pub behind: bool,
    /// Whether the query also has a pattern on this graph that is not in here.
    pub missed: bool,
    /// Each node once, in the order the rows gave them, with how many steps into its path it
    /// first came.
    pub nodes: Vec<(GNodeId, u32)>,
    /// The edges, in the same way.
    pub edges: Vec<(GEdgeId, u32)>,
}

/// A query to run a second time for the elements it matched. It holds no database handle.
pub struct QueryAgain {
    /// As the user wrote it.
    statement: ast::AstNode<ast::Statement>,
    /// Usually one. The arms of a set operation, and a first subquery in `FROM` that cannot have the
    /// hidden columns, run on their own.
    runs: Vec<ast::AstNode<ast::Statement>>,
    behind: bool,
    missed: bool,
    graph: String,
    names: Names,
    max_match_work: usize,
}

/// Finds an aggregate of the query itself, not of its subqueries.
#[derive(Default)]
struct FindAggregate {
    depth: usize,
    found: bool,
}

impl<'ast> Visitor<'ast> for FindAggregate {
    fn enter_query(&mut self, _query: &'ast ast::Query) -> Traverse {
        self.depth += 1;
        Traverse::Continue
    }

    fn exit_query(&mut self, _query: &'ast ast::Query) -> Traverse {
        self.depth -= 1;
        Traverse::Continue
    }

    fn enter_call_agg(&mut self, _call: &'ast ast::CallAgg) -> Traverse {
        self.found |= self.depth == 0;
        Traverse::Continue
    }
}

/// Makes nodes with ids that the parser did not give out.
struct NewIds(u32);

impl NewIds {
    fn node<T>(&mut self, node: T) -> ast::AstNode<T> {
        self.0 -= 1;
        ast::AstNode {
            id: NodeId(self.0),
            node,
        }
    }
}

fn quoted(value: String) -> ast::SymbolPrimitive {
    ast::SymbolPrimitive {
        value,
        case: ast::CaseSensitivity::CaseSensitive,
    }
}

fn binding(name: &ast::SymbolPrimitive) -> BindingsName<'_> {
    match name.case {
        ast::CaseSensitivity::CaseInsensitive => {
            BindingsName::CaseInsensitive((&name.value).into())
        }
        _ => BindingsName::CaseSensitive((&name.value).into()),
    }
}

/// Whether the rows of `select` are not one for each row of its `FROM` and `WHERE`.
fn groups(select: &ast::Select) -> bool {
    let mut aggregates = FindAggregate::default();
    let _ = select.project.visit(&mut aggregates);
    let project = &select.project.node;
    select.group_by.is_some()
        || select.having.is_some()
        || project.setq == Some(ast::SetQuantifier::Distinct)
        || matches!(project.kind, ast::ProjectionKind::ProjectPivot(_))
        || aggregates.found
}

/// Finds the variables whose value is used as a whole, and not only one attribute of it. The hidden
/// attributes can change what such a use gives, as in `ORDER BY t` or `t = {'x': 1}`.
#[derive(Default)]
struct FindWhole {
    /// In lowercase.
    names: HashSet<String>,
    /// Whether a NATURAL join reads the attributes of every variable.
    natural: bool,
    /// Whether a name such as `_1`, which the planner gives an item with none, is used.
    numbered: bool,
    /// The parts of paths that name an attribute, or a variable of which a path takes one.
    parts: HashSet<*const ast::VarRef>,
}

impl<'ast> Visitor<'ast> for FindWhole {
    fn enter_path(&mut self, path: &'ast ast::Path) -> Traverse {
        let named = |step: &ast::PathStep| {
            matches!(
                step,
                ast::PathStep::PathProject(_) | ast::PathStep::PathIndex(_)
            )
        };
        if let (ast::Expr::VarRef(root), Some(true)) = (&*path.root, path.steps.first().map(named))
        {
            self.parts.insert(&root.node);
        }
        for step in &path.steps {
            if let ast::PathStep::PathProject(step) = step {
                if let ast::Expr::VarRef(name) = &*step.index {
                    self.parts.insert(&name.node);
                }
            }
        }
        Traverse::Continue
    }

    fn enter_var_ref(&mut self, name: &'ast ast::VarRef) -> Traverse {
        let digits = name.name.value.strip_prefix('_');
        self.numbered |= digits.is_some_and(|d| d.bytes().all(|b| b.is_ascii_digit()));
        if !self.parts.contains(&std::ptr::from_ref(name)) {
            self.names.insert(name.name.value.to_lowercase());
        }
        Traverse::Continue
    }

    fn enter_join_spec(&mut self, join: &'ast ast::JoinSpec) -> Traverse {
        self.natural |= matches!(join, ast::JoinSpec::Natural);
        Traverse::Continue
    }
}

impl FindWhole {
    /// Looks at what can change which rows `query` gives, other than the `ORDER BY` of one that
    /// is not `nested`. The columns of a nested one count too, since another query reads them.
    fn of(query: &ast::Query, nested: bool) -> FindWhole {
        let mut whole = FindWhole::default();
        let ast::QuerySet::Select(select) = &query.set.node else {
            return whole;
        };
        let select = &select.node;
        let _ = select.from.visit(&mut whole);
        let _ = select.from_let.visit(&mut whole);
        let _ = select.where_clause.visit(&mut whole);
        if nested && !groups(select) {
            let _ = query.order_by.visit(&mut whole);
            let _ = select.project.visit(&mut whole);
        }
        whole
    }

    /// Looks at what the order of the rows depends on: `ORDER BY`, and the columns it can name.
    fn of_order(order_by: &ast::OrderByExpr, project: &ast::Projection) -> FindWhole {
        let mut whole = FindWhole::default();
        let _ = order_by.visit(&mut whole);
        let _ = project.visit(&mut whole);
        whole
    }

    fn has(&self, variable: Option<&ast::SymbolPrimitive>) -> bool {
        self.natural
            || match variable {
                Some(variable) => self.names.contains(&variable.value.to_lowercase()),
                // Without a name of the user, it has a generated one, which the second run gives anew
                None => self.numbered,
            }
    }
}

/// The variable that [`Rewrite::path`] made `path` of, if the user named it.
fn variable_of(path: &ast::Expr) -> Option<&ast::SymbolPrimitive> {
    let ast::Expr::Path(path) = path else {
        return None;
    };
    match &*path.node.root {
        ast::Expr::VarRef(root) if !root.node.name.value.starts_with(HIDDEN) => {
            Some(&root.node.name)
        }
        _ => None,
    }
}

/// Whether `matched` is on the property graph `graph`.
fn is_on(matched: &ast::GraphMatch, graph: &str) -> bool {
    match &*matched.expr {
        ast::Expr::VarRef(name) => {
            canonical_name(&binding(&name.node.name)).as_deref() == Some(graph)
        }
        _ => false,
    }
}

/// Counts the matches on a graph, wherever they are.
struct CountMatches<'a> {
    graph: &'a str,
    count: usize,
}

impl<'ast> Visitor<'ast> for CountMatches<'_> {
    fn enter_graph_match(&mut self, matched: &'ast ast::GraphMatch) -> Traverse {
        self.count += usize::from(is_on(matched, self.graph));
        Traverse::Continue
    }
}

/// Finds a match on a graph that could give a run other rows than the user's query. In a run every
/// row of every match has the hidden attribute, also when no column takes it. So the rows are the
/// same only if the run reads a match by its columns, as in `r.x`. These read the whole row, and one
/// is enough for `found`:
///
/// - a comparison, a function, `IN`, `ON` or a NATURAL join, in `FROM`, `LET` or `WHERE`
/// - `FROM r AS x`, and a match that is not an item of a `FROM`
/// - in a subquery also its columns, `SELECT *`, `DISTINCT`, `GROUP BY`, an aggregate and `ORDER BY`
///
/// The run's own columns only show the row. Its grouping is gone by now, and so is an order that
/// could change what its `LIMIT` keeps.
struct FindChanged<'a> {
    graph: &'a str,
    /// The run's own query.
    top: *const ast::Query,
    /// The matches that are only read by their columns.
    by_column: Vec<*const ast::GraphMatch>,
    found: bool,
}

impl FindChanged<'_> {
    fn add_by_column(&mut self, source: &ast::FromSource, whole: &FindWhole) {
        match source {
            ast::FromSource::Join(join) => {
                self.add_by_column(&join.node.left, whole);
                self.add_by_column(&join.node.right, whole);
            }
            ast::FromSource::FromLet(from) => {
                let from = &from.node;
                let named = |name: &&ast::SymbolPrimitive| !name.value.starts_with(HIDDEN);
                if let ast::Expr::GraphMatch(matched) = &*from.expr {
                    let by_row = from.kind != ast::FromLetKind::Unpivot;
                    if by_row && !whole.has(from.as_alias.as_ref().filter(named)) {
                        self.by_column.push(&matched.node);
                    }
                }
            }
            _ => {}
        }
    }
}

impl<'ast> Visitor<'ast> for FindChanged<'_> {
    fn enter_query(&mut self, query: &'ast ast::Query) -> Traverse {
        let ast::QuerySet::Select(select) = &query.set.node else {
            return Traverse::Continue;
        };
        let select = &select.node;
        let whole = if std::ptr::eq(query, self.top) {
            FindWhole::of(query, false)
        } else if matches!(select.project.node.kind, ast::ProjectionKind::ProjectStar) {
            return Traverse::Continue;
        } else {
            let mut whole = FindWhole::default();
            let _ = query.visit(&mut whole);
            whole
        };
        if let Some(from) = &select.from {
            self.add_by_column(&from.node.source, &whole);
        }
        Traverse::Continue
    }

    fn enter_graph_match(&mut self, matched: &'ast ast::GraphMatch) -> Traverse {
        self.found |=
            is_on(matched, self.graph) && !self.by_column.contains(&std::ptr::from_ref(matched));
        Traverse::Continue
    }
}

/// Rewrites a query into the ones that give the elements of its matches on `graph`.
struct Rewrite<'a> {
    graph: &'a str,
    ids: NewIds,
    runs: Vec<ast::Query>,
    behind: bool,
    /// How many matches the runs give the elements of.
    matches: usize,
}

impl Rewrite<'_> {
    /// `variable['field']`
    fn path(&mut self, variable: &ast::SymbolPrimitive, field: String) -> ast::Expr {
        let root = self.ids.node(ast::VarRef {
            name: variable.clone(),
            qualifier: ast::ScopeQualifier::Qualified,
        });
        let field = self.ids.node(ast::Lit::CharStringLit(field));
        ast::Expr::Path(self.ids.node(ast::Path {
            root: Box::new(ast::Expr::VarRef(root)),
            steps: vec![ast::PathStep::PathIndex(ast::PathExpr {
                index: Box::new(ast::Expr::Lit(field)),
            })],
        }))
    }

    /// Adds to `found` what gives the elements of each match in `source`, and names the items that
    /// have no name. `first` says that no variable is in scope of `source`.
    fn source(
        &mut self,
        source: &mut ast::FromSource,
        first: bool,
        whole: &FindWhole,
        found: &mut Vec<ast::Expr>,
    ) {
        match source {
            ast::FromSource::Join(join) => {
                self.source(&mut join.node.left, first, whole, found);
                self.source(&mut join.node.right, false, whole, found);
            }
            ast::FromSource::FromLet(from) => {
                let from = &mut from.node;
                let whole = whole.has(from.as_alias.as_ref());
                let fields = match &mut *from.expr {
                    ast::Expr::GraphMatch(matched)
                        if !whole && is_on(&matched.node, self.graph) =>
                    {
                        self.matches += 1;
                        vec![MATCH_ELEMENTS.to_string()]
                    }
                    ast::Expr::Query(query) if from.kind == ast::FromLetKind::Scan => {
                        let columns = self.subquery(&mut query.node, first, whole);
                        (0..columns).map(|i| format!("{HIDDEN}{i}")).collect()
                    }
                    _ => Vec::new(),
                };
                if fields.is_empty() {
                    return;
                }
                let hidden = || quoted(format!("{HIDDEN}{}", found.len()));
                let variable = from.as_alias.get_or_insert_with(hidden).clone();
                for field in fields {
                    let elements = self.path(&variable, field);
                    found.push(elements);
                }
            }
            _ => {}
        }
    }

    /// The elements of each match in the `FROM` of `select`.
    fn elements(
        &mut self,
        select: &mut ast::Select,
        first: bool,
        whole: &FindWhole,
    ) -> Vec<ast::Expr> {
        let mut found = Vec::new();
        if let Some(from) = &mut select.from {
            self.source(&mut from.node.source, first, whole, &mut found);
        }
        found
    }

    fn add_columns(
        &mut self,
        items: &mut Vec<ast::AstNode<ast::ProjectItem>>,
        found: Vec<ast::Expr>,
    ) {
        for (i, expr) in found.into_iter().enumerate() {
            let column = ast::ProjectItem::ProjectExpr(ast::ProjectExpr {
                expr: Box::new(expr),
                as_alias: Some(quoted(format!("{HIDDEN}{i}"))),
            });
            items.push(self.ids.node(column));
        }
    }

    /// Gives the rows of a subquery in `FROM` the elements of its matches, in as many columns as
    /// this returns. The rows that the outer query drops then drop their elements. Rows that
    /// cannot have them, such as groups, get none, and neither do those that the outer query uses
    /// as a `whole`. Such a subquery runs alone instead, if it is `first` and so reads no variable
    /// of the outer query.
    fn subquery(&mut self, query: &mut ast::Query, first: bool, whole: bool) -> usize {
        let inner = FindWhole::of(query, true);
        if let ast::QuerySet::Select(select) = &mut query.set.node {
            let select = &mut select.node;
            let is_list = matches!(
                select.project.node.kind,
                ast::ProjectionKind::ProjectList(_)
            );
            if is_list && !whole && !groups(select) {
                let found = self.elements(select, first, &inner);
                let columns = found.len();
                if let ast::ProjectionKind::ProjectList(items) = &mut select.project.node.kind {
                    self.add_columns(items, found);
                }
                return columns;
            }
        }
        if first {
            let runs = self.runs.len();
            self.query(query.clone());
            self.behind |= self.runs.len() > runs;
        }
        0
    }

    /// Adds the runs for `query`, which reads no variable from outside it.
    fn query(&mut self, mut query: ast::Query) {
        let whole = FindWhole::of(&query, false);
        let select = match query.set.node {
            ast::QuerySet::Select(ref mut select) => &mut select.node,
            ast::QuerySet::BagOp(op) => {
                let op = op.node;
                let all = op.bag_op == ast::BagOperator::OuterUnion
                    && op.setq == Some(ast::SetQuantifier::All)
                    && query.limit_offset.is_none();
                let before = self.runs.len();
                self.query(op.lhs.node);
                let between = self.runs.len();
                self.query(op.rhs.node);
                // The rows of an arm with no run are not counted
                let both = between > before && self.runs.len() > between;
                self.behind |= !(all && both) && self.runs.len() > before;
                return;
            }
            _ => return,
        };
        let found = self.elements(select, true, &whole);
        if found.is_empty() {
            return;
        }
        let grouped = groups(select);
        // The hidden attributes can change which rows come first
        let reordered = match (&query.order_by, &query.limit_offset) {
            (Some(order_by), Some(_)) => {
                let whole = FindWhole::of_order(&order_by.node, &select.project.node);
                found
                    .iter()
                    .any(|elements| whole.has(variable_of(elements)))
            }
            _ => false,
        };
        if grouped || reordered {
            // The order and limit of groups say nothing about one match
            self.behind = true;
            select.group_by = None;
            select.having = None;
            query.order_by = None;
            query.limit_offset = None;
        }
        let project = &mut select.project.node;
        match &mut project.kind {
            // The user's columns stay, since ORDER BY can name them
            ast::ProjectionKind::ProjectList(items) if !grouped => self.add_columns(items, found),
            kind => {
                let list = self.ids.node(ast::List {
                    values: found.into_iter().map(Box::new).collect(),
                    kind: ast::ListKind::Array,
                });
                *kind = ast::ProjectionKind::ProjectValue(Box::new(ast::Expr::List(list)));
                project.setq = None;
                select.exclude = None;
            }
        }
        self.runs.push(query);
    }
}

impl QueryAgain {
    /// The second run of `statement` for its matches on `graph`. `names` are the names of the
    /// database when the statement ran, so that each name means what it meant then.
    pub(super) fn new(
        statement: &ast::AstNode<ast::Statement>,
        graph: &str,
        names: Names,
        max_match_work: usize,
    ) -> Result<QueryAgain, NoMatches> {
        let ast::Statement::Query(top) = &statement.node else {
            return Err(NoMatches::NoGraphPattern);
        };
        let mut rewrite = Rewrite {
            graph,
            ids: NewIds(u32::MAX),
            runs: Vec::new(),
            behind: false,
            matches: 0,
        };
        rewrite.query(top.query.node.clone());
        let mut all = CountMatches { graph, count: 0 };
        let _ = statement.visit(&mut all);
        if rewrite.runs.is_empty() {
            return Err(match all.count {
                0 => NoMatches::NoGraphPattern,
                _ => NoMatches::NotFollowed,
            });
        }
        let run = |query| {
            let top = ast::TopLevelQuery {
                with: top.with.clone(),
                query: ast::AstNode {
                    id: top.query.id,
                    node: query,
                },
            };
            ast::AstNode {
                id: statement.id,
                node: ast::Statement::Query(top),
            }
        };
        let behind = rewrite.behind;
        let runs: Vec<_> = rewrite.runs.into_iter().map(run).collect();
        for run in &runs {
            let ast::Statement::Query(top) = &run.node else {
                continue;
            };
            let mut changed = FindChanged {
                graph,
                top: &top.query.node,
                by_column: Vec::new(),
                found: false,
            };
            let _ = run.visit(&mut changed);
            if changed.found {
                return Err(NoMatches::NotFollowed);
            }
        }
        Ok(QueryAgain {
            runs,
            statement: statement.clone(),
            behind,
            missed: all.count > rewrite.matches,
            graph: graph.to_string(),
            names,
            // Without its LIMIT or its counting a query can do far more than the user's run did
            max_match_work: match behind {
                true => max_match_work.min(DEFAULT_MAX_GRAPH_BINDINGS),
                false => max_match_work,
            },
        })
    }

    /// Runs it over `graph`. `stop` is asked at each row whether to give up.
    pub fn run(&self, graph: &Arc<VmGraph>, stop: &dyn Fn() -> bool) -> Result<Matches, NoMatches> {
        let topology = graph.topology();
        let mut seen = Seen {
            nodes: vec![false; topology.node_count()],
            edges: vec![false; topology.edge_count()],
            matches: Matches {
                behind: self.behind,
                missed: self.missed,
                ..Matches::default()
            },
        };
        // The runs leave out what has no pattern, and it can read more too
        self.compile(&self.statement, graph)?;
        for statement in &self.runs {
            if stop() {
                return Err(NoMatches::TooMuch);
            }
            self.run_one(statement, graph, stop, &mut seen)?;
        }
        Ok(seen.matches)
    }

    fn compile(
        &self,
        statement: &ast::AstNode<ast::Statement>,
        graph: &Arc<VmGraph>,
    ) -> Result<(CompiledPlan, OneGraphScans, CatalogId), NoMatches> {
        let plan = match lower_statement(&self.names, statement) {
            Ok(LogicalStatement::Query(plan)) => plan,
            Ok(_) => return Err(NoMatches::Failed),
            // The planner knows no table function, so a call of one ends here
            Err(e) => {
                let unknown =
                    |e: &AstTransformError| matches!(e, AstTransformError::UnsupportedFunction(_));
                return Err(match e.errors.iter().any(unknown) {
                    true => NoMatches::ReadsMore,
                    false => NoMatches::Failed,
                });
            }
        };
        let one = Arc::new(OneGraph {
            name: self.graph.clone(),
            graph: Arc::clone(graph),
            reads_more: AtomicBool::new(false),
        });
        let mut context = CompilationContext::new();
        let catalog: Arc<dyn CompilationCatalog> = Arc::clone(&one) as _;
        let id = context.add_catalog(CATALOG_NAME, catalog);
        let compiled = PlanCompiler::new(&context, EvaluationMode::Permissive).compile(&plan);
        if one.reads_more.load(Ordering::Relaxed) {
            return Err(NoMatches::ReadsMore);
        }
        let compiled = compiled.map_err(|_| NoMatches::Failed)?;
        let mut scans = OneGraphScans {
            graph: one,
            scans: HashMap::new(),
        };
        scans.prepare(&compiled.scans_for_catalog(id));
        Ok((compiled, scans, id))
    }

    fn run_one(
        &self,
        statement: &ast::AstNode<ast::Statement>,
        graph: &Arc<VmGraph>,
        stop: &dyn Fn() -> bool,
        seen: &mut Seen,
    ) -> Result<(), NoMatches> {
        let (compiled, scans, id) = self.compile(statement, graph)?;
        let failed = |e: EngineError| match e {
            EngineError::Graph(GraphError::LimitExceeded { .. }) => NoMatches::TooMuch,
            _ => NoMatches::Failed,
        };
        let mut context = ExecutionContext::new()
            .with_max_graph_bindings(self.max_match_work)
            .with_match_elements();
        context.add_catalog(id, Box::new(scans));

        let mut vm = PartiQLVM::new(compiled, &context).map_err(failed)?;
        let shape = vm.shape().clone();
        let ExecutionResult::Query(mut rows) = vm.execute().map_err(failed)?;
        while let Some(row) = rows.next() {
            if stop() {
                return Err(NoMatches::TooMuch);
            }
            let row = row.map_err(failed)?;
            let row = row_to_value(&row, &shape).map_err(|_| NoMatches::Failed)?;
            seen.matches.rows += 1;
            match &row {
                Value::Tuple(columns) => columns
                    .pairs()
                    .filter(|(name, _)| name.starts_with(HIDDEN))
                    .for_each(|(_, elements)| seen.add(elements)),
                Value::List(list) => list.iter().for_each(|elements| seen.add(elements)),
                _ => {}
            }
        }
        Ok(())
    }
}

struct Seen {
    nodes: Vec<bool>,
    edges: Vec<bool>,
    matches: Matches,
}

impl Seen {
    /// Adds the elements in one value of [`MATCH_ELEMENTS`]. An outer join gives rows with none.
    fn add(&mut self, elements: &Value) {
        let Value::List(paths) = elements else {
            return;
        };
        for path in paths.iter() {
            let Value::List(path) = path else {
                continue;
            };
            for (at, element) in path.iter().enumerate() {
                let Value::Integer(number) = element else {
                    continue;
                };
                let Ok(number) = u32::try_from(*number) else {
                    continue;
                };
                let step = u32::try_from(at.div_ceil(2)).unwrap_or(u32::MAX);
                // A node, then an edge and a node for each step
                let is_node = at % 2 == 0;
                let seen = if is_node {
                    self.nodes.get_mut(number as usize)
                } else {
                    self.edges.get_mut(number as usize)
                };
                if seen.is_none_or(|seen| std::mem::replace(seen, true)) {
                    continue;
                }
                if is_node {
                    self.matches.nodes.push((GNodeId::new(number), step));
                } else {
                    self.matches.edges.push((GEdgeId::new(number), step));
                }
            }
        }
    }
}

/// A catalog of one property graph.
struct OneGraph {
    name: String,
    graph: Arc<VmGraph>,
    /// Whether the plan names anything else.
    reads_more: AtomicBool,
}

impl CompilationCatalog for OneGraph {
    fn get_table(&self, path: &[BindingsName<'_>]) -> Option<DataSourceHandle> {
        let name = match path {
            [name] => canonical_name(name),
            _ => None,
        };
        if name.as_deref() != Some(&self.name) {
            self.reads_more.store(true, Ordering::Relaxed);
            return None;
        }
        let id = hash_to_entry_id(&self.name);
        Some(DataSourceHandle::new(id, Arc::new(PropertyGraphMetadata)))
    }

    fn get_table_function(&self, _name: &str) -> Option<TableFunctionHandle> {
        self.reads_more.store(true, Ordering::Relaxed);
        None
    }
}

struct OneGraphScans {
    graph: Arc<OneGraph>,
    scans: HashMap<ScanId, EntryId>,
}

impl ExecutionCatalog for OneGraphScans {
    fn prepare(&mut self, scans: &CatalogScans) {
        self.scans = scans.iter().map(|(scan, entry, _)| (scan, entry)).collect();
    }

    fn create(&self, scan: ScanId) -> partiql_vm::Result<Box<dyn DataSource>> {
        if self.scans.get(&scan) != Some(&hash_to_entry_id(&self.graph.name)) {
            return Err(EngineError::IllegalState(
                "a scan of something other than the graph".to_string(),
            ));
        }
        let graph = Arc::clone(&self.graph.graph);
        // The graph is in memory, so nothing is read against this budget
        Ok(Box::new(PropertyGraphSource::new(
            graph,
            Arc::new(GraphRead::default()),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        parse_script, DebugFlags, GraphNow, HeldGraph, PqliteSession, RunOutcome,
    };
    use partiql_value::GElemRef;
    use std::cell::Cell;
    use std::path::Path;

    /// `a -> b -> c -> d`, and `a -> d`, with a weight on each edge.
    const SETUP: &str = "
        CREATE TABLE n; CREATE TABLE e; CREATE TABLE other;
        INSERT INTO n SELECT * FROM << {'id': 'a'}, {'id': 'b'}, {'id': 'c'}, {'id': 'd'} >> AS x;
        INSERT INTO e SELECT * FROM << {'id': 1, 's': 'a', 't': 'b'}, {'id': 2, 's': 'b', 't': 'c'},
                         {'id': 3, 's': 'c', 't': 'd'}, {'id': 4, 's': 'a', 't': 'd'} >> AS x;
        INSERT INTO other SELECT * FROM << {'id': 'a'} >> AS x;
        CREATE PROPERTY GRAPH g
          VERTEX TABLES (n KEY (id) LABEL P PROPERTIES (id))
          EDGE TABLES (e KEY (id) SOURCE KEY (s) REFERENCES n (id)
                         DESTINATION KEY (t) REFERENCES n (id) LABEL to PROPERTIES (id));
        CREATE PROPERTY GRAPH h VERTEX TABLES (other KEY (id));";

    fn run(session: &PqliteSession, script: &str) -> usize {
        let script = parse_script(script, &DebugFlags::default()).unwrap();
        let mut rows = 0;
        for statement in script.statements() {
            if let RunOutcome::Query(query) = session.run_statement(statement).0.unwrap() {
                rows = query.drain(|_, _| Ok(())).unwrap().1.row_count as usize;
            }
        }
        rows
    }

    fn open(dir: &Path) -> PqliteSession {
        let session = PqliteSession::open(&dir.join("g.pqlite"), DebugFlags::default()).unwrap();
        run(&session, SETUP);
        session
    }

    fn matches(session: &PqliteSession, query: &str) -> Result<Matches, NoMatches> {
        let script = parse_script(query, &DebugFlags::default()).unwrap();
        let again = session.query_again(&script.statements()[0], "g")?;
        let GraphNow::Ready(HeldGraph { graph, .. }) =
            session.property_graph("g", u64::MAX, None).unwrap()
        else {
            panic!("no graph");
        };
        again.run(&graph, &|| false)
    }

    /// The ids of the nodes, then of the edges, that `query` matched, each with its step.
    fn shown(session: &PqliteSession, query: &str) -> String {
        let found = matches(session, query).unwrap_or_else(|e| panic!("{query}: {e:?}"));
        let GraphNow::Ready(HeldGraph { graph, .. }) =
            session.property_graph("g", u64::MAX, None).unwrap()
        else {
            panic!("no graph");
        };
        let topology = graph.topology();
        let mut out = Vec::new();
        let mut put = |element: GElemRef, step: u32| {
            let id = topology.id(element).unwrap();
            let key = id.split(',').next_back().unwrap();
            out.push(format!("{}{step}", key.trim_matches(['"', ']'])));
        };
        for (n, step) in &found.nodes {
            put(GElemRef::Node(*n), *step);
        }
        for (e, step) in &found.edges {
            put(GElemRef::Edge(*e), *step);
        }
        out.sort();
        out.join(" ")
    }

    /// The elements are those behind the rows that the user gets: unnamed ones, the inside of a
    /// quantifier, and only what WHERE, ORDER BY and LIMIT leave.
    #[test]
    fn finds_the_elements_behind_the_rows() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        for (query, expected) in [
            (
                "SELECT r.x FROM GRAPH_TABLE (g MATCH (a WHERE a.id = 'a')-[]->(b) \
                 COLUMNS (b.id AS x)) AS r",
                "11 41 a0 b1 d1",
            ),
            // No name for the match
            (
                "SELECT x FROM GRAPH_TABLE (g MATCH (a WHERE a.id = 'a')-[]->()-[]->(b) \
                 COLUMNS (b.id AS x))",
                "11 22 a0 b1 c2",
            ),
            (
                "SELECT * FROM GRAPH_TABLE (G MATCH ANY SHORTEST (a WHERE a.id = 'a') -[]->+ \
                 (b WHERE b.id = 'c') COLUMNS (b.id AS x)) AS r",
                "11 22 a0 b1 c2",
            ),
            (
                "SELECT VALUE r.b.id FROM (g MATCH (a)-[e]->(b)) AS r WHERE r.e.id = 3",
                "31 c0 d1",
            ),
            // The hidden columns leave the names of ORDER BY alone
            (
                "SELECT r.x AS y FROM GRAPH_TABLE (g MATCH (a)-[e]->(b) \
                 COLUMNS (e.id AS x)) AS r ORDER BY y DESC LIMIT 1",
                "41 a0 d1",
            ),
            (
                "SELECT * FROM GRAPH_TABLE (g MATCH (a)-[e]->(b) \
                 COLUMNS (e.id AS x)) AS r ORDER BY x DESC LIMIT 1",
                "41 a0 d1",
            ),
            (
                "SELECT hop.id FROM (g MATCH (a WHERE a.id = 'a') (-[]->(n)){3} (b)) AS r, \
                 r.n AS hop",
                "11 22 33 a0 b1 c2 d3",
            ),
            // Two path patterns, and two matches
            (
                "SELECT r.x FROM GRAPH_TABLE (g MATCH (a WHERE a.id = 'b'), (c WHERE c.id = 'd') \
                 COLUMNS (a.id AS x)) AS r",
                "b0 d0",
            ),
            (
                "SELECT 1 AS x FROM (g MATCH (a WHERE a.id = 'a')) AS r, \
                 (g MATCH (c WHERE c.id = 'c')-[]->(d)) AS s",
                "31 a0 c0 d1",
            ),
            // A subquery in FROM: what the outer query drops stays dark
            (
                "SELECT VALUE t FROM (SELECT r.e.id FROM (g MATCH (a)-[e]->(b)) AS r) AS t \
                 WHERE t.id = 3",
                "31 c0 d1",
            ),
            (
                "SELECT x FROM (SELECT x FROM (SELECT r.e.id AS x FROM (g MATCH (a)-[e]->(b)) AS r)) \
                 ORDER BY x DESC LIMIT 1",
                "41 a0 d1",
            ),
            (
                "SELECT s.b.id FROM (SELECT r.b.id AS x FROM (g MATCH (a WHERE a.id = 'a')-[]->(b)) \
                 AS r) AS t, (g MATCH (b WHERE b.id = 'c')) AS s WHERE t.x = 'd'",
                "41 a0 c0 d1",
            ),
            // One of two subqueries has no name
            (
                "SELECT t.x FROM (SELECT r.b.id AS x FROM (g MATCH (a)-[]->(b)) AS r) AS t, \
                 (SELECT r.a.id AS y FROM (g MATCH (a WHERE a.id = 'c')) AS r) WHERE t.x = 'b'",
                "11 a0 b1 c0",
            ),
            (
                "SELECT r.a.id FROM (g MATCH (a WHERE a.id = 'a')) AS r OUTER UNION ALL \
                 SELECT r.a.id FROM (g MATCH (a WHERE a.id = 'c')) AS r",
                "a0 c0",
            ),
            // The order of the rows does not matter without a LIMIT
            (
                "SELECT r.b.id FROM (g MATCH (a WHERE a.id = 'a')-[]->(b)) AS r ORDER BY r",
                "11 41 a0 b1 d1",
            ),
        ] {
            assert_eq!(shown(&session, query), expected, "{query}");
            let rows = run(&session, query);
            let found = matches(&session, query).unwrap();
            assert_eq!((found.rows, found.behind), (rows, false), "{query}");
        }
    }

    /// A query that groups gets every match behind its groups, whatever its LIMIT.
    #[test]
    fn groups_show_every_match_behind_them() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        for query in [
            "SELECT COUNT(*) AS n FROM (g MATCH (a WHERE a.id = 'a')-[]->(b)) AS r",
            "SELECT DISTINCT r.a.id FROM (g MATCH (a WHERE a.id = 'a')-[]->(b)) AS r",
            "SELECT x, COUNT(*) AS n FROM (g MATCH (a WHERE a.id = 'a')-[]->(b)) AS r \
             GROUP BY r.b.id AS x HAVING COUNT(*) > 0 ORDER BY n LIMIT 1",
            "SELECT t.n FROM (SELECT COUNT(*) AS n FROM (g MATCH (a WHERE a.id = 'a')-[]->(b)) AS r) \
             AS t WHERE t.n > 9",
            "SELECT t.n FROM (SELECT COUNT(*) AS n FROM (g MATCH (a WHERE a.id = 'a')-[]->(b)) AS r \
             GROUP BY r AS k) AS t",
            "SELECT t.b.id FROM (SELECT VALUE r FROM (g MATCH (a WHERE a.id = 'a')-[]->(b)) AS r) AS t",
            // SELECT * has no list to add the elements to
            "SELECT t.b.id FROM (SELECT * FROM (g MATCH (a WHERE a.id = 'a')-[]->(b)) AS r) AS t \
             LIMIT 1",
            "SELECT r.b.id FROM (g MATCH (a WHERE a.id = 'a')-[]->(b WHERE b.id = 'b')) AS r OUTER UNION \
             SELECT r.b.id FROM (g MATCH (a WHERE a.id = 'a')-[]->(b WHERE b.id = 'd')) AS r",
            "SELECT t.id FROM (SELECT r.b.id FROM (g MATCH (a WHERE a.id = 'a')-[]->(b WHERE b.id = \
             'b')) AS r OUTER UNION ALL SELECT r.b.id FROM (g MATCH (a WHERE a.id = 'a')-[]->(b WHERE b.id \
             = 'd')) AS r) AS t",
            // One arm has no pattern, so its rows are not in the second run
            "SELECT r.b.id FROM (g MATCH (a WHERE a.id = 'a')-[]->(b)) AS r OUTER UNION ALL \
             SELECT VALUE [[[2]]] FROM << 1 >> AS o",
            "SELECT r.b.id FROM (g MATCH (a WHERE a.id = 'a')-[]->(b WHERE b.id = 'b')) AS r OUTER UNION ALL \
             SELECT r.b.id FROM (g MATCH (a WHERE a.id = 'a')-[]->(b WHERE b.id = 'd')) AS r LIMIT 1",
            "SELECT r.b.id FROM (g MATCH (a WHERE a.id = 'a')-[]->(b WHERE b.id = 'b')) AS r OUTER EXCEPT \
             SELECT r.b.id FROM (g MATCH (a WHERE a.id = 'a')-[]->(b WHERE b.id = 'd')) AS r",
            // The elements would be part of what this sorts by
            "SELECT r.b.id FROM (g MATCH (a WHERE a.id = 'a')-[]->(b)) AS r ORDER BY r LIMIT 1",
            "SELECT r AS x FROM (g MATCH (a WHERE a.id = 'a')-[]->(b)) AS r ORDER BY x LIMIT 1",
        ] {
            assert_eq!(shown(&session, query), "11 41 a0 b1 d1", "{query}");
            assert!(matches(&session, query).unwrap().behind, "{query}");
        }
        let nested = "SELECT (SELECT COUNT(*) FROM << 1 >> AS o) AS n \
                      FROM (g MATCH (a WHERE a.id = 'a')) AS r";
        assert!(!matches(&session, nested).unwrap().behind);
    }

    /// A query that reads anything but the graph has no second run, so `exec()` runs once.
    #[test]
    fn what_reads_more_is_not_run_again() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        let ran = dir.path().join("ran");
        let from = "FROM (g MATCH (a)) AS r";
        let exec = format!(
            "SELECT r.a.id {from}, exec('echo x >> \"{}\"; echo \"{{x: 1}}\"') AS t",
            ran.display()
        );
        run(&session, &exec);
        let before = std::fs::read(&ran).unwrap();
        for query in [
            exec,
            format!("SELECT r.a.id {from}, other AS t"),
            format!("SELECT r.a.id {from} WHERE r.a.id IN (SELECT VALUE t.id FROM other AS t)"),
            format!("SELECT r.a.id {from}, (h MATCH (b)) AS s"),
            format!("SELECT r.a.id {from}, mem(1, 1) AS t"),
            format!("SELECT r.a.id {from} OUTER UNION SELECT t.id FROM other AS t"),
            format!("SELECT r.a.id {from} OUTER UNION ALL SELECT t.id FROM other AS t"),
            format!("SELECT t.n FROM (SELECT COUNT(*) AS n {from}) AS t, other AS o"),
        ] {
            assert_eq!(
                matches(&session, &query),
                Err(NoMatches::ReadsMore),
                "{query}"
            );
        }
        assert_eq!(std::fs::read(&ran).unwrap(), before);
    }

    #[test]
    fn other_statements_have_no_matches() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        for query in [
            "SELECT t.id FROM other AS t",
            "SELECT r.b FROM (h MATCH (b)) AS r",
            "INSERT INTO other SELECT * FROM << {'id': 'b'} >> AS x",
            "1 + 1",
        ] {
            assert_eq!(
                matches(&session, query),
                Err(NoMatches::NoGraphPattern),
                "{query}"
            );
        }
        let limited = "SELECT r.a.id FROM (g MATCH (a)) AS r";
        let mut session = session;
        session.set_max_match_work(1).unwrap();
        assert_eq!(matches(&session, limited), Err(NoMatches::TooMuch));
    }

    /// The hidden attribute is in the row of every match of a run, so using one as a whole could
    /// give other rows than the user got.
    #[test]
    fn a_match_used_as_a_whole_beside_a_pattern_lights_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        let beside = "(g MATCH (b)) AS s";
        let first = "FROM (g MATCH (a)) AS r";
        let mut queries: Vec<String> = [
            "WHERE r <> {'a': s.b}",
            "WHERE CARDINALITY(r) = 1",
            "WHERE r IN << {'a': s.b} >>",
            "WHERE EXISTS (SELECT 1 AS x FROM << 1 >> AS o WHERE r = {'a': s.b})",
        ]
        .iter()
        .map(|rest| format!("SELECT s.b.id {first}, {beside} {rest} LIMIT 1"))
        .collect();
        queries.extend([
            format!("SELECT s.b.id {first} JOIN {beside} ON r = {{'a': s.b}}"),
            format!("SELECT s.b.id {first} CROSS JOIN {beside}, UNPIVOT r AS v AT k"),
            format!("SELECT s.b.id {first} NATURAL JOIN {beside}"),
        ]);
        let in_subquery = [
            "SELECT r AS x FROM (g MATCH (a)) AS r",
            "SELECT VALUE r FROM (g MATCH (a)) AS r",
            "SELECT * FROM (g MATCH (a)) AS r",
            "SELECT DISTINCT r AS x FROM (g MATCH (a)-[]->(b)) AS r",
            "SELECT COUNT(DISTINCT r) AS x FROM (g MATCH (a)-[]->(b)) AS r",
            "SELECT COUNT(*) AS x FROM (g MATCH (a)-[]->(b)) AS r GROUP BY r AS k",
            "SELECT 1 AS x FROM (g MATCH (a)) AS r WHERE r = {'a': 1}",
        ];
        for subquery in in_subquery {
            queries.push(format!(
                "SELECT s.b.id FROM {beside}, ({subquery}) AS t WHERE t.x = 1"
            ));
            queries.push(format!(
                "SELECT s.b.id FROM {beside} WHERE EXISTS ({subquery})"
            ));
        }
        queries.push(format!(
            "SELECT s.b.id FROM {beside}, \
             (SELECT r.a.id AS x FROM (g MATCH (a)) AS r ORDER BY r LIMIT 1) AS t WHERE t.x = s.b.id"
        ));
        for query in queries {
            assert_eq!(
                matches(&session, &query),
                Err(NoMatches::NotFollowed),
                "{query}"
            );
        }
        let not_an_item =
            format!("SELECT s.b.id FROM {beside} WHERE CARDINALITY((g MATCH (a))) = 4");
        assert_eq!(matches(&session, &not_an_item), Err(NoMatches::NotFollowed));
        // Its value is only shown
        let shown_whole = "SELECT r, s.b.id FROM (g MATCH (a WHERE a.id = 'a')) AS r, \
                           (g MATCH (b WHERE b.id = 'b')) AS s";
        assert_eq!(shown(&session, shown_whole), "a0 b0");
    }

    /// A pattern that the second run does not follow is said to be missing.
    #[test]
    fn a_pattern_that_is_not_shown_is_said_to_be() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        for query in [
            "SELECT t.id FROM other AS t WHERE EXISTS (SELECT 1 FROM (g MATCH (a)) AS r)",
            "SELECT r.a.id FROM (g MATCH (a)) AS r WHERE r <> {'a': 1}",
        ] {
            assert_eq!(
                matches(&session, query),
                Err(NoMatches::NotFollowed),
                "{query}"
            );
        }
        let beside = "SELECT r.a.id, t.n FROM (g MATCH (a WHERE a.id = 'a')) AS r, \
                      (SELECT COUNT(*) AS n FROM (g MATCH (b)-[]->(c)) AS s) AS t";
        assert_eq!(shown(&session, beside), "a0");
        assert!(matches(&session, beside).unwrap().missed);
    }

    /// Where each match of a query is in memory.
    #[derive(Default)]
    struct Places(Vec<*const ast::GraphMatch>);

    impl<'ast> Visitor<'ast> for Places {
        fn enter_graph_match(&mut self, matched: &'ast ast::GraphMatch) -> Traverse {
            self.0.push(matched);
            Traverse::Continue
        }
    }

    /// The arms of a set operation move into their runs. The prompt waits for this, and a copy of
    /// what is left at each arm would take time in the square of their number.
    #[test]
    fn arms_are_not_copied() {
        let arms = ["SELECT r.a.id FROM (g MATCH (a)) AS r"; 10].join(" OUTER UNION ALL ");
        let script = parse_script(&arms, &DebugFlags::default()).unwrap();
        let ast::Statement::Query(top) = script.statements()[0].node.clone() else {
            panic!("not a query");
        };
        let query = top.query.node;
        let mut before = Places::default();
        let _ = query.visit(&mut before);
        let mut rewrite = Rewrite {
            graph: "g",
            ids: NewIds(u32::MAX),
            runs: Vec::new(),
            behind: false,
            matches: 0,
        };
        rewrite.query(query);
        let mut after = Places::default();
        for run in &rewrite.runs {
            let _ = run.visit(&mut after);
        }
        assert_eq!((after.0.len(), rewrite.behind), (10, false));
        assert_eq!(before.0, after.0);
    }

    /// Hidden columns never change which rows a query gives: a subquery whose rows are used as a
    /// whole gets none.
    #[test]
    fn rows_used_as_a_whole_get_no_hidden_columns() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        let from = "FROM (SELECT r.b.id AS x FROM (g MATCH (a)-[]->(b)) AS r) AS t";
        for rest in [
            "ORDER BY t LIMIT 1",
            "WHERE t <> {'x': 'b'} LIMIT 1",
            "WHERE T IN << {'x': 'c'} >>",
        ] {
            let query = format!("SELECT t.x {from} {rest}");
            let found = matches(&session, &query).unwrap();
            assert_eq!((found.edges.len(), found.behind), (4, true), "{query}");
        }
        let numbered = "SELECT _1.x FROM (SELECT r.b.id AS x FROM (g MATCH (a)-[]->(b)) AS r), \
                        << {'x': 'c'} >> AS _1 WHERE _1.x = 'c'";
        assert!(matches(&session, numbered).unwrap().behind);
        let one = format!("SELECT t.x {from} WHERE t.x = 'c' ORDER BY t.x");
        assert!(!matches(&session, &one).unwrap().behind);
    }

    /// Only a table function the planner does not know means that the query reads more.
    #[test]
    fn a_second_run_that_does_not_lower_has_failed() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        let query = "SELECT CHAR_LENGTH(r.a.id, 1) FROM (g MATCH (a)) AS r";
        assert_eq!(matches(&session, query), Err(NoMatches::Failed));
    }

    /// The second run ends at the row where it is told to stop.
    #[test]
    fn a_second_run_can_be_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        let query = "SELECT DISTINCT r.a.id FROM (g MATCH (a)-[]->(b)) AS r LIMIT 1";
        let script = parse_script(query, &DebugFlags::default()).unwrap();
        let again = session.query_again(&script.statements()[0], "g").unwrap();
        let GraphNow::Ready(HeldGraph { graph, .. }) =
            session.property_graph("g", u64::MAX, None).unwrap()
        else {
            panic!("no graph");
        };
        let asked = Cell::new(0);
        let stop = || asked.replace(asked.get() + 1) == 2;
        assert_eq!(again.run(&graph, &stop), Err(NoMatches::TooMuch));
        assert_eq!(asked.get(), 3);
    }

    /// Whether the graph is built here depends on how many rows its tables have. One that is kept
    /// needs no build, nor does one whose rows this session changed.
    #[test]
    fn a_large_graph_is_not_built_after_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let session = open(dir.path());
        let now = |rows| session.property_graph("g", rows, None).unwrap();
        assert!(matches!(now(7), GraphNow::Changed));
        assert!(matches!(now(8), GraphNow::Ready(_)));
        assert!(matches!(now(0), GraphNow::Ready(_)), "kept");
        run(
            &session,
            "INSERT INTO n SELECT * FROM << {'id': 'e'} >> AS x",
        );
        let GraphNow::Ready(HeldGraph { graph, .. }) = now(0) else {
            panic!("added rows need no build");
        };
        assert_eq!(graph.topology().node_count(), 5);
        run(&session, "UPDATE n SET id = 'f' WHERE id = 'e'");
        assert!(matches!(now(0), GraphNow::Ready(_)), "a changed row");
        // Three edges and two nodes go, one of them with no edge left. The session does not know
        // what another one did
        let other = PqliteSession::open(&dir.path().join("g.pqlite"), DebugFlags::default());
        run(
            &other.unwrap(),
            "DELETE FROM e AS x WHERE x.id > 1; DELETE FROM n AS x WHERE x.id > 'c'",
        );
        assert!(matches!(now(3), GraphNow::Changed));
        let GraphNow::Ready(HeldGraph { graph, .. }) = now(4) else {
            panic!("three nodes and one edge are left");
        };
        let topology = graph.topology();
        assert_eq!((topology.node_count(), topology.edge_count()), (3, 1));
        run(&session, "DROP PROPERTY GRAPH g RESTRICT");
        assert!(matches!(now(u64::MAX), GraphNow::Gone));
        assert_eq!(session.property_graph_names().unwrap(), ["h"]);
    }
}
