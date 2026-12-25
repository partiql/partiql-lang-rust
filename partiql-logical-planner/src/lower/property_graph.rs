//! The plan of `CREATE PROPERTY GRAPH` (SQL/PGQ §11.19) over tables, and the rules it checks.
//!
//! PartiQL tables declare no columns, so a rule about a column's existence or type cannot be
//! checked here. `KEY`, `REFERENCES`, `EXCEPT` and property columns are attribute names, read
//! with the case rules of `alias.column`, and an attribute a row does not have is `MISSING`.

use super::scope::{BindingKind, Clause, Cx, Scope};
use super::{
    infer_alias, nyi, symprim_to_binding, Lowerer, Position, Result as LowerResult,
    VarRefResolution,
};
use crate::graph_ddl::{element_name, quoted};
use partiql_ast::ast::{
    CaseSensitivity, CreatePropertyGraph, DerivedProperty, EdgeEnd, ElementLabels,
    ElementProperties, ElementTable, ElementTableSource, Expr, ScopeQualifier, SymbolPrimitive,
    TopLevelQuery,
};
use partiql_ast::visit::Visit;
use partiql_ast_passes::error::{AstTransformError, AstTransformationError};
use partiql_catalog::catalog::SharedCatalog;
use partiql_logical::{
    BindingsOp, EdgeEndDef, ElementTableDef, LogicalPlan, PathComponent, Project, PropertyGraphDef,
    Scan, ValueExpr, VarRefType,
};
use partiql_value::BindingsName;
use rustc_hash::FxHashMap;

/// The most element tables of a graph, labels of a table, properties of a label, and columns of
/// a key or an `EXCEPT` list. The rules
/// below compare each with the others, so a limit bounds that work. A PartiQL limit.
const MAX_PARTS: usize = 1024;

/// Whether two names of a definition are the same name: ignoring case if either is unquoted, as a
/// reference to either would match it.
fn same_name(a: &SymbolPrimitive, b: &SymbolPrimitive) -> bool {
    match (&a.case, &b.case) {
        (CaseSensitivity::CaseSensitive, CaseSensitivity::CaseSensitive) => a.value == b.value,
        _ => unicase::eq(a.value.as_str(), b.value.as_str()),
    }
}

/// The first name of `names` that repeats an earlier one.
fn repeated(names: &[SymbolPrimitive]) -> Option<&SymbolPrimitive> {
    (1..names.len())
        .find(|&i| names[..i].iter().any(|n| same_name(n, &names[i])))
        .map(|i| &names[i])
}

/// The column `name` of the element table `alias`.
fn column(alias: &str, name: &SymbolPrimitive) -> LowerResult<ValueExpr> {
    let row = BindingsName::CaseInsensitive(alias.to_string().into());
    Ok(ValueExpr::Path(
        Box::new(ValueExpr::VarRef(row, VarRefType::Local)),
        vec![PathComponent::Key(symprim_to_binding(name)?)],
    ))
}

/// Whether `expr` is a column of an element table, and if `name` is given, that column. A
/// property expression has one variable, its table, so any single-step path from a variable is
/// a column.
fn is_column(expr: &ValueExpr, name: Option<&SymbolPrimitive>) -> bool {
    let ValueExpr::Path(root, steps) = expr else {
        return false;
    };
    match (&**root, steps.as_slice(), name) {
        (ValueExpr::VarRef(..), [PathComponent::Key(_)], None) => true,
        (ValueExpr::VarRef(..), [PathComponent::Key(key)], Some(name)) => match key {
            BindingsName::CaseSensitive(k) if name.case == CaseSensitivity::CaseSensitive => {
                *k == name.value
            }
            BindingsName::CaseSensitive(k) | BindingsName::CaseInsensitive(k) => {
                unicase::eq(k.as_ref(), name.value.as_str())
            }
            _ => false,
        },
        _ => false,
    }
}

/// A declared property: its name and the expression that computes it.
type Property = (SymbolPrimitive, ValueExpr);

/// The properties of one label of one element table.
enum LabelProperties {
    AllColumns { except: Vec<SymbolPrimitive> },
    List(Vec<Property>),
}

struct Label {
    name: String,
    properties: LabelProperties,
}

/// Lowers the definitions of one graph, collecting the rules it breaks.
struct GraphLowerer<'a> {
    catalog: &'a dyn SharedCatalog,
    /// The graph's name, quoted for messages.
    graph: String,
    tables: Vec<BindingsName<'static>>,
    errors: Vec<AstTransformError>,
}

/// The property graph that `create` defines, or every rule it breaks.
///
/// Whether the graph's name is free is the catalog owner's check, since only it can check and
/// take a name in one step. The caller has checked that no element table lacks a clause.
pub(crate) fn lower_property_graph(
    catalog: &dyn SharedCatalog,
    create: &CreatePropertyGraph,
) -> Result<PropertyGraphDef, AstTransformationError> {
    let mut lowerer = GraphLowerer {
        catalog,
        graph: quoted(&create.name),
        tables: vec![],
        errors: vec![],
    };
    let def = lowerer.lower(create);
    match (def, lowerer.errors) {
        (Ok(def), errors) if errors.is_empty() => Ok(def),
        (Ok(_), errors) => Err(AstTransformationError { errors }),
        (Err(error), mut errors) => {
            errors.push(error);
            Err(AstTransformationError { errors })
        }
    }
}

impl GraphLowerer<'_> {
    fn invalid(&self, message: String) -> AstTransformError {
        let graph = &self.graph;
        AstTransformError::InvalidPropertyGraph(format!("property graph {graph}: {message}"))
    }

    fn error(&mut self, message: String) {
        let error = self.invalid(message);
        self.errors.push(error);
    }

    fn lower(&mut self, create: &CreatePropertyGraph) -> LowerResult<PropertyGraphDef> {
        let elements: Vec<(&'static str, &ElementTable, &SymbolPrimitive)> = create
            .vertex_tables
            .iter()
            .map(|t| ("vertex", t))
            .chain(create.edge_tables.iter().map(|t| ("edge", t)))
            .map(|(kind, t)| {
                let alias = element_name(&t.node).ok_or_else(|| {
                    AstTransformError::IllegalState("an element subquery without an alias".into())
                })?;
                Ok((kind, &t.node, alias))
            })
            .collect::<LowerResult<_>>()?;
        if elements.len() > MAX_PARTS {
            return Err(self.invalid(format!("it has more than {MAX_PARTS} element tables")));
        }
        // §9.15 SR 4)b)
        let aliases: Vec<SymbolPrimitive> = elements.iter().map(|e| e.2.clone()).collect();
        for (i, alias) in aliases.iter().enumerate() {
            if aliases[..i].iter().any(|a| same_name(a, alias)) {
                let alias = quoted(alias);
                self.error(format!(
                    "two element tables are named {alias}: give one an alias with AS"
                ));
            }
        }

        let vertices = create.vertex_tables.len();
        let mut tables = Vec::with_capacity(elements.len());
        let mut labels: Vec<(String, Label)> = vec![];
        for (kind, table, alias) in &elements {
            let what = format!("{kind} table {}", quoted(alias));
            match self.element_table(&what, table, alias, &elements[..vertices]) {
                Ok((def, table_labels)) => {
                    tables.push(def);
                    labels.extend(table_labels.into_iter().map(|l| (what.clone(), l)));
                }
                Err(error) => self.errors.push(error),
            }
        }
        self.check_shared_labels(&labels);
        let edge_tables = match tables.len() == elements.len() {
            true => tables.split_off(vertices),
            // an error is reported, so the definition is not used
            false => vec![],
        };
        let mut def = PropertyGraphDef::new(symprim_to_binding(&create.name)?);
        def.vertex_tables = tables;
        def.edge_tables = edge_tables;
        def.tables = std::mem::take(&mut self.tables);
        Ok(def)
    }

    fn element_table(
        &mut self,
        what: &str,
        table: &ElementTable,
        alias: &SymbolPrimitive,
        vertices: &[(&'static str, &ElementTable, &SymbolPrimitive)],
    ) -> LowerResult<(ElementTableDef, Vec<Label>)> {
        let ends = table.ends.iter().flat_map(|e| [&e.source, &e.destination]);
        let lists = ends.flat_map(|end| [&end.key, &end.columns]);
        if lists
            .chain([&table.key])
            .flatten()
            .any(|l| l.len() > MAX_PARTS)
        {
            return Err(self.invalid(format!("{what} has a key of more than {MAX_PARTS} columns")));
        }
        let source = match &table.source {
            ElementTableSource::Table(name) => self.table(what, name)?,
            ElementTableSource::Subquery(query) => self.subquery(what, &query.node)?,
            _ => return Err(nyi("this kind of element table")),
        };
        let mut plan = LogicalPlan::new();
        let scan = plan.add_operator(BindingsOp::Scan(Scan {
            expr: source,
            as_key: alias.value.clone(),
            at_key: None,
        }));

        // §9.12 SR 4)b)i)
        let key = table.key.as_deref().unwrap_or_default();
        if let Some(name) = repeated(key) {
            let name = quoted(name);
            self.error(format!("the KEY of {what} names the column {name} twice"));
        }
        let mut columns = vec![ValueExpr::VarRef(
            BindingsName::CaseInsensitive(alias.value.clone().into()),
            VarRefType::Local,
        )];
        let mut add_columns = |names: &[SymbolPrimitive]| -> LowerResult<Vec<String>> {
            for name in names {
                columns.push(column(&alias.value, name)?);
            }
            Ok(names.iter().map(|n| n.value.clone()).collect())
        };
        let key_names = add_columns(key)?;
        let ends = match &table.ends {
            None => None,
            Some(ends) => {
                let source_key = add_columns(ends.source.key.as_deref().unwrap_or_default())?;
                let target_key = add_columns(ends.destination.key.as_deref().unwrap_or_default())?;
                let source = self.edge_end(what, "SOURCE", &ends.source, source_key, vertices);
                let target =
                    self.edge_end(what, "DESTINATION", &ends.destination, target_key, vertices);
                source.zip(target).map(|(source, target)| [source, target])
            }
        };

        let labels = self.labels(what, table, alias)?;
        let (all_columns, properties) = self.properties(what, &labels)?;
        let mut names = Vec::with_capacity(properties.len());
        for (name, expr) in properties {
            names.push(name.value);
            columns.push(expr);
        }

        let exprs = columns
            .into_iter()
            .enumerate()
            .map(|(i, expr)| (format!("c{i}"), expr))
            .collect();
        let project = plan.add_operator(BindingsOp::Project(Project { exprs }));
        let sink = plan.add_operator(BindingsOp::Sink);
        plan.extend_with_flows(&[(scan, project), (project, sink)]);
        let mut def = ElementTableDef::new(alias.value.clone(), plan);
        def.key = key_names;
        def.ends = ends;
        def.labels = labels.iter().map(|l| l.name.clone()).collect();
        def.all_columns = all_columns;
        def.properties = names;
        Ok((def, labels))
    }

    /// An element table given by name (§9.12 SR 2)a)).
    fn table(&mut self, what: &str, name: &SymbolPrimitive) -> LowerResult<ValueExpr> {
        let binding = symprim_to_binding(name)?;
        let refuse = |why: &str| {
            let name = quoted(name);
            Err(self.invalid(format!("{what} reads {name}, which is {why}")))
        };
        if self.catalog.is_property_graph(&binding) {
            return refuse("a property graph, not a table");
        }
        if self.catalog.resolve_binding_type(&binding).is_none() {
            return refuse("not a table");
        }
        let lowerer = Lowerer::new(self.catalog, VarRefResolution::Static);
        let table = lowerer.catalog_object(binding.clone());
        self.add_tables(vec![binding]);
        Ok(table)
    }

    fn add_tables(&mut self, tables: Vec<BindingsName<'static>>) {
        for table in tables {
            if !self.tables.contains(&table) {
                self.tables.push(table);
            }
        }
    }

    /// The subquery of an element table (feature G923).
    fn subquery(&mut self, what: &str, query: &TopLevelQuery) -> LowerResult<ValueExpr> {
        if query.with.is_some() {
            return Err(nyi("WITH"));
        }
        let mut lowerer = Lowerer::new(self.catalog, VarRefResolution::Static);
        lowerer.position = Position::ElementSubquery;
        query.visit(&mut lowerer.numbered_names);
        let subquery = lowerer.lower_subquery(&query.query.node, &Scope::new(None));
        self.finish(what, lowerer, subquery)
    }

    /// The result of `lowerer`, with its errors and the tables it read moved to `self`.
    fn finish(
        &mut self,
        what: &str,
        lowerer: Lowerer<'_>,
        lowered: LowerResult<ValueExpr>,
    ) -> LowerResult<ValueExpr> {
        self.add_tables(lowerer.tables.into_inner());
        let mut errors = lowerer.errors;
        let value = lowered.map_err(|error| errors.push(error));
        let mut errors: Vec<_> = errors
            .into_iter()
            .map(|error| match error {
                AstTransformError::InvalidPropertyGraph(why) => {
                    self.invalid(format!("{what}: {why}"))
                }
                other => other,
            })
            .collect();
        match (value, errors.pop()) {
            (Ok(value), None) => Ok(value),
            (_, last) => {
                self.errors.append(&mut errors);
                Err(last.unwrap_or_else(|| self.invalid(format!("{what} has no plan"))))
            }
        }
    }

    /// `KEY (...) REFERENCES <vertex table> (...)` (§11.19 SR 6), §9.14).
    ///
    /// The referenced columns must be the columns of the vertex table's `KEY`, in any order.
    /// §9.14 SR 9)b)ii) allows any columns of it. The restriction makes an edge match at most
    /// one vertex, since keys are unique.
    fn edge_end(
        &mut self,
        what: &str,
        which: &str,
        end: &EdgeEnd,
        key: Vec<String>,
        vertices: &[(&'static str, &ElementTable, &SymbolPrimitive)],
    ) -> Option<EdgeEndDef> {
        let alias = quoted(&end.alias);
        let Some(vertex_table) = vertices.iter().position(|v| same_name(v.2, &end.alias)) else {
            self.error(format!(
                "{which} of {what} references {alias}, which is not a vertex table of the graph"
            ));
            return None;
        };
        let columns = end.columns.as_deref().unwrap_or_default();
        if columns.len() != key.len() {
            self.error(format!(
                "{which} of {what} has {} KEY columns but references {} columns of {alias}",
                key.len(),
                columns.len()
            ));
            return None;
        }
        let vertex_key = vertices[vertex_table].1.key.as_deref().unwrap_or_default();
        let key_order: Option<Vec<usize>> = vertex_key
            .iter()
            .map(|k| columns.iter().position(|c| same_name(c, k)))
            .collect();
        match key_order {
            Some(key_order) if columns.len() == vertex_key.len() => {
                Some(EdgeEndDef::new(key, vertex_table, key_order))
            }
            _ => {
                self.error(format!(
                    "{which} of {what} must reference the KEY columns of vertex table {alias}, \
                     each once"
                ));
                None
            }
        }
    }

    /// The labels of an element table (§9.12 SR 5) to 9)). A table without a `LABEL` clause has
    /// its default label, named as its alias, and a label without a properties clause has all
    /// columns.
    fn labels(
        &mut self,
        what: &str,
        table: &ElementTable,
        alias: &SymbolPrimitive,
    ) -> LowerResult<Vec<Label>> {
        let clauses: Vec<(&SymbolPrimitive, Option<&ElementProperties>)> = match &table.labels {
            None => vec![(alias, None)],
            Some(ElementLabels::Properties(properties)) => vec![(alias, Some(properties))],
            Some(ElementLabels::Labels(labels)) => labels
                .iter()
                .map(|l| (l.label.as_ref().unwrap_or(alias), l.properties.as_ref()))
                .collect(),
            Some(_) => return Err(nyi("this kind of label clause")),
        };
        if clauses.len() > MAX_PARTS {
            return Err(self.invalid(format!("{what} has more than {MAX_PARTS} labels")));
        }
        let mut labels: Vec<Label> = Vec::with_capacity(clauses.len());
        for (name, properties) in clauses {
            // Label names compare exactly, as a label in MATCH does
            if labels.iter().any(|l| l.name == name.value) {
                let name = quoted(name);
                self.error(format!("{what} has the label {name} twice"));
                continue;
            }
            let properties = match properties {
                None => LabelProperties::AllColumns { except: vec![] },
                Some(ElementProperties::AllColumns { except }) if except.len() > MAX_PARTS => {
                    return Err(self.invalid(format!(
                        "an EXCEPT clause of {what} names more than {MAX_PARTS} columns"
                    )))
                }
                Some(ElementProperties::AllColumns { except }) => LabelProperties::AllColumns {
                    except: except.clone(),
                },
                Some(ElementProperties::NoProperties) => LabelProperties::List(vec![]),
                Some(ElementProperties::List(list)) => {
                    LabelProperties::List(self.property_list(what, alias, list)?)
                }
                Some(_) => return Err(nyi("this kind of properties clause")),
            };
            labels.push(Label {
                name: name.value.clone(),
                properties,
            });
        }
        Ok(labels)
    }

    /// `PROPERTIES (<expression> [AS <name>], ...)` (§9.12 SR 9)b)ii)).
    fn property_list(
        &mut self,
        what: &str,
        alias: &SymbolPrimitive,
        list: &[DerivedProperty],
    ) -> LowerResult<Vec<Property>> {
        if list.len() > MAX_PARTS {
            return Err(self.invalid(format!(
                "a label of {what} has more than {MAX_PARTS} properties"
            )));
        }
        let mut properties: Vec<Property> = Vec::with_capacity(list.len());
        for DerivedProperty { expr, name } in list {
            let value = self.property(what, alias, expr)?;
            let inferred = match is_column(&value, None) {
                true => infer_alias(expr),
                false => None,
            };
            let Some(name) = name.clone().or(inferred) else {
                self.error(format!(
                    "a property of {what} is not a column, so it needs a name: AS <name>"
                ));
                continue;
            };
            if properties.iter().any(|(p, _)| same_name(p, &name)) {
                let name = quoted(&name);
                self.error(format!("a label of {what} has the property {name} twice"));
                continue;
            }
            properties.push((name, value));
        }
        Ok(properties)
    }

    fn property(
        &mut self,
        what: &str,
        alias: &SymbolPrimitive,
        expr: &Expr,
    ) -> LowerResult<ValueExpr> {
        // A bare name is a column, even one with the name of its table
        if let Expr::VarRef(var) = expr {
            if var.node.qualifier == ScopeQualifier::Unqualified {
                return column(&alias.value, &var.node.name);
            }
        }
        let mut scope = Scope::new(None);
        scope.bind(alias.clone(), false, BindingKind::FromAs);
        let mut lowerer = Lowerer::new(self.catalog, VarRefResolution::Static);
        lowerer.position = Position::ElementProperty;
        let value = lowerer.lower_expr(expr, Cx::new(&scope, Clause::Select));
        self.finish(what, lowerer, value)
    }

    /// What an element of a table with these labels has: the `EXCEPT` lists of the labels with
    /// all columns, and the declared properties those labels do not give already (NOTE 59,
    /// NOTE 61).
    #[allow(clippy::type_complexity)]
    fn properties(
        &mut self,
        what: &str,
        labels: &[Label],
    ) -> LowerResult<(Vec<Vec<BindingsName<'static>>>, Vec<Property>)> {
        // In all the labels together, since the checks below compare every pair of names
        let names = labels.iter().map(|label| match &label.properties {
            LabelProperties::AllColumns { except } => except.len(),
            LabelProperties::List(list) => list.len(),
        });
        if names.sum::<usize>() > MAX_PARTS {
            return Err(self.invalid(format!(
                "the labels of {what} name more than {MAX_PARTS} properties and EXCEPT columns"
            )));
        }
        let mut all_columns: Vec<&[SymbolPrimitive]> = vec![];
        let mut union: Vec<Property> = vec![];
        for label in labels {
            match &label.properties {
                LabelProperties::AllColumns { except } => all_columns.push(except),
                LabelProperties::List(list) => {
                    for (name, expr) in list {
                        // §9.12 SR 10)
                        match union.iter().find(|(p, _)| same_name(p, name)) {
                            None => union.push((name.clone(), expr.clone())),
                            Some((_, first)) if first == expr => {}
                            Some(_) => {
                                let name = quoted(name);
                                self.error(format!(
                                    "two labels of {what} give the property {name} different \
                                     expressions"
                                ));
                            }
                        }
                    }
                }
            }
        }
        let is_all_columns = |name: &SymbolPrimitive| {
            all_columns
                .iter()
                .any(|except| !except.iter().any(|e| same_name(e, name)))
        };
        let (given, declared): (Vec<_>, Vec<_>) = union
            .into_iter()
            .partition(|(name, _)| is_all_columns(name));
        for (name, expr) in &given {
            if !is_column(expr, Some(name)) {
                let name = quoted(name);
                self.error(format!(
                    "two labels of {what} give the property {name} different expressions: one \
                     has it from ALL COLUMNS, so exclude it there with EXCEPT"
                ));
            }
        }
        let all_columns = all_columns
            .into_iter()
            .map(|except| except.iter().map(symprim_to_binding).collect())
            .collect::<LowerResult<_>>()?;
        Ok((all_columns, declared))
    }

    /// A label of two element tables has the same property names in both (§9.15 SR 4)c)ii)).
    /// Tables declare no columns, so the names `ALL COLUMNS` gives differ between rows and
    /// cannot be compared: such a label is refused, rather than checked row by row, so that the
    /// answer does not depend on the data.
    fn check_shared_labels(&mut self, labels: &[(String, Label)]) {
        let mut firsts: FxHashMap<&str, &(String, Label)> = Default::default();
        for entry in labels {
            let (what, label) = entry;
            let Some((first_what, first)) = firsts.get(label.name.as_str()) else {
                firsts.insert(&label.name, entry);
                continue;
            };
            let name = quoted(&SymbolPrimitive {
                value: label.name.clone(),
                case: CaseSensitivity::CaseSensitive,
            });
            match (&first.properties, &label.properties) {
                (LabelProperties::List(a), LabelProperties::List(b)) => {
                    let has =
                        |list: &[Property], name| list.iter().any(|(p, _)| same_name(p, name));
                    let same = a.len() == b.len() && a.iter().all(|(p, _)| has(b, p));
                    if !same {
                        self.error(format!(
                            "the label {name} has different property names in {first_what} and \
                             {what}"
                        ));
                    }
                }
                _ => self.error(format!(
                    "the label {name} is in both {first_what} and {what}, so each must list its \
                     properties, with PROPERTIES (...) or NO PROPERTIES, not ALL COLUMNS"
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{LogicalPlanner, VarRefResolution};
    use partiql_catalog::catalog::{
        FunctionEntry, MutableCatalog, PartiqlCatalog, PartiqlSharedCatalog, ReadOnlyCatalog,
        SharedCatalog, TypeEntry, TypeEnvEntry,
    };
    use partiql_common::catalog::ObjectId;
    use partiql_logical::{LogicalStatement, PropertyGraphDef};
    use partiql_parser::Parser;
    use partiql_types::PartiqlShapeBuilder;
    use partiql_value::BindingsName;

    /// Four tables and the property graph `other`.
    #[derive(Debug)]
    struct TestCatalog(PartiqlSharedCatalog);

    impl TestCatalog {
        fn new() -> Self {
            let mut catalog = PartiqlCatalog::default();
            for table in ["person", "knows", "city", "orders"] {
                let ty = PartiqlShapeBuilder::default().new_bag_of_dyn();
                catalog
                    .add_type_entry(TypeEnvEntry::new(table, &[], ty))
                    .expect("a new table");
            }
            TestCatalog(catalog.to_shared_catalog())
        }
    }

    impl ReadOnlyCatalog for TestCatalog {
        fn name(&self) -> &str {
            self.0.name()
        }
        fn get_function(&self, name: &str) -> Option<FunctionEntry<'_>> {
            self.0.get_function(name)
        }
        fn get_function_by_id(&self, id: ObjectId) -> Option<FunctionEntry<'_>> {
            self.0.get_function_by_id(id)
        }
        fn resolve_type(&self, name: &str) -> Option<TypeEntry> {
            self.0.resolve_type(name)
        }
        fn is_property_graph(&self, name: &BindingsName<'_>) -> bool {
            matches!(name, BindingsName::CaseInsensitive(n) if n == "other")
        }
    }

    impl SharedCatalog for TestCatalog {}

    fn lower(q: &str) -> Result<LogicalStatement, Vec<String>> {
        let catalog = TestCatalog::new();
        let planner = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static);
        let parsed = Parser::default().parse(q).expect("parse");
        planner
            .lower_statement(&parsed.statements[0])
            .map_err(|e| e.errors.iter().map(|e| e.to_string()).collect())
    }

    fn def(tables: &str) -> PropertyGraphDef {
        match lower(&format!("CREATE PROPERTY GRAPH g {tables}")) {
            Ok(LogicalStatement::CreatePropertyGraph(def)) => *def,
            other => panic!("{tables}: {other:?}"),
        }
    }

    /// The errors of a graph with these tables, without their `property graph` prefix.
    #[track_caller]
    fn assert_errors(tables: &str, expected: &[&str]) {
        let errors = lower(&format!("CREATE PROPERTY GRAPH g {tables}")).expect_err(tables);
        let errors: Vec<_> = errors
            .iter()
            .map(|e| e.strip_prefix("property graph \"g\": ").unwrap_or(e))
            .collect();
        assert_eq!(errors, expected, "{tables}");
    }

    const KNOWS: &str = "knows KEY (id) SOURCE KEY (src) REFERENCES person (id) \
                         DESTINATION KEY (dst) REFERENCES person (id)";

    #[test]
    fn a_definition_is_planned() {
        let def = def(&format!(
            "VERTEX TABLES (person KEY (id) LABEL Person PROPERTIES (name, person.age + 1 AS next) \
               LABEL Named PROPERTIES (name) DEFAULT LABEL NO PROPERTIES, \
               (SELECT o.id AS o, i.sku AS s FROM orders AS o, o.items AS i) AS item KEY (o, s)) \
             EDGE TABLES ({KNOWS} PROPERTIES ALL COLUMNS EXCEPT (src, dst), \
               knows AS has KEY (id) SOURCE KEY (src) REFERENCES person (id) \
               DESTINATION KEY (a, b) REFERENCES item (s, o))"
        ));
        assert_eq!(def.name, BindingsName::CaseInsensitive("g".into()));
        let names: Vec<_> = def.tables.iter().map(|t| format!("{t:?}")).collect();
        assert_eq!(names.len(), 3, "each table once: {names:?}");
        let [person, item] = def.vertex_tables.as_slice() else {
            panic!("{def:?}")
        };
        assert_eq!(person.alias, "person");
        assert_eq!(person.key, ["id"]);
        assert_eq!(person.labels, ["Person", "Named", "person"]);
        assert_eq!(person.properties, ["name", "next"]);
        assert!(person.all_columns.is_empty());
        // no label clause: the default label with all columns
        assert_eq!(item.labels, ["item"]);
        assert_eq!(item.all_columns, [vec![]]);
        let [knows, has] = def.edge_tables.as_slice() else {
            panic!("{def:?}")
        };
        assert_eq!(knows.all_columns[0].len(), 2);
        let [source, target] = knows.ends.as_ref().expect("ends");
        assert_eq!((source.vertex_table, &source.key), (0, &vec!["src".into()]));
        assert_eq!(target.key, ["dst"]);
        // the referenced columns are the key's, in any order
        let [_, target] = has.ends.as_ref().expect("ends");
        assert_eq!((target.vertex_table, &target.key_order), (1, &vec![1, 0]));
    }

    /// A FROM item without a name gets none that the subquery has, here `_1`.
    #[test]
    fn generated_names_in_a_subquery() {
        let def = def(
            "VERTEX TABLES ((SELECT _1.id AS id FROM (SELECT VALUE p FROM person AS p), \
             city AS _1) AS item KEY (id))",
        );
        let def = format!("{def:?}");
        assert!(def.contains(r#"as_key: "_2""#), "{def}");
    }

    // G921
    #[test]
    fn a_graph_can_be_empty() {
        assert!(def("").vertex_tables.is_empty());
    }

    // §11.19 SR 5), §9.12 SR 2)
    #[test]
    fn element_tables_are_tables() {
        assert_errors(
            "VERTEX TABLES (nope KEY (id), other KEY (id))",
            &[
                "vertex table \"nope\" reads \"nope\", which is not a table",
                "vertex table \"other\" reads \"other\", which is a property graph, not a table",
            ],
        );
    }

    // §9.15 SR 4)b)
    #[test]
    fn aliases_are_unique() {
        assert_errors(
            "VERTEX TABLES (person KEY (id), Person KEY (id) LABEL b)",
            &["two element tables are named \"Person\": give one an alias with AS"],
        );
        let quoted = "VERTEX TABLES (person AS \"p\" KEY (id), person AS \"P\" KEY (id))";
        assert_eq!(def(quoted).vertex_tables.len(), 2);
    }

    // §9.12 SR 4)b)i)
    #[test]
    fn key_columns_are_distinct() {
        assert_errors(
            "VERTEX TABLES (person KEY (id, ID))",
            &["the KEY of vertex table \"person\" names the column \"ID\" twice"],
        );
    }

    // §11.19 SR 6), §9.14
    #[test]
    fn ends_reference_the_vertex_key() {
        let edge = |source: &str| {
            format!(
                "VERTEX TABLES (person KEY (id, org)) EDGE TABLES (knows KEY (id) \
                 SOURCE {source} DESTINATION KEY (a, b) REFERENCES person (org, id))"
            )
        };
        assert_eq!(
            def(&edge("KEY (a, b) REFERENCES person (id, org)"))
                .edge_tables
                .len(),
            1
        );
        for (source, error) in [
            (
                "KEY (a) REFERENCES city (id)",
                "SOURCE of edge table \"knows\" references \"city\", which is not a vertex table of \
                 the graph",
            ),
            (
                "KEY (a) REFERENCES person (id, org)",
                "SOURCE of edge table \"knows\" has 1 KEY columns but references 2 columns of \
                 \"person\"",
            ),
            (
                "KEY (a) REFERENCES person (id)",
                "SOURCE of edge table \"knows\" must reference the KEY columns of vertex table \
                 \"person\", each once",
            ),
            (
                "KEY (a, b) REFERENCES person (id, id)",
                "SOURCE of edge table \"knows\" must reference the KEY columns of vertex table \
                 \"person\", each once",
            ),
        ] {
            assert_errors(&edge(source), &[error]);
        }
    }

    // §9.12 SR 9)a), 9)b)ii)2)
    #[test]
    fn labels_and_properties_are_unique_and_named() {
        assert_errors(
            "VERTEX TABLES (person KEY (id) LABEL a LABEL a)",
            &["vertex table \"person\" has the label \"a\" twice"],
        );
        // label names compare exactly
        let cased = "VERTEX TABLES (person KEY (id) LABEL a LABEL A)";
        assert_eq!(def(cased).vertex_tables[0].labels, ["a", "A"]);
        assert_errors(
            "VERTEX TABLES (person KEY (id) PROPERTIES (name, age AS Name, age + 1))",
            &[
                "a label of vertex table \"person\" has the property \"Name\" twice",
                "a property of vertex table \"person\" is not a column, so it needs a name: \
                 AS <name>",
            ],
        );
        // a column's name is its own, qualified or not
        let columns = "VERTEX TABLES (person KEY (id) PROPERTIES (person.name, person))";
        assert_eq!(def(columns).vertex_tables[0].properties, ["name", "person"]);
    }

    // §9.12 SR 10)
    #[test]
    fn labels_of_a_table_share_property_expressions() {
        let labels =
            |a: &str, b: &str| format!("VERTEX TABLES (person KEY (id) LABEL a {a} LABEL b {b})");
        assert_errors(
            &labels("PROPERTIES (x AS p)", "PROPERTIES (y AS p)"),
            &["two labels of vertex table \"person\" give the property \"p\" different expressions"],
        );
        assert_errors(
            &labels("PROPERTIES (x AS p)", "PROPERTIES ALL COLUMNS"),
            &[
                "two labels of vertex table \"person\" give the property \"p\" different \
                 expressions: one has it from ALL COLUMNS, so exclude it there with EXCEPT",
            ],
        );
        let excluded = def(&labels(
            "PROPERTIES (x AS p)",
            "PROPERTIES ALL COLUMNS EXCEPT (p)",
        ));
        assert_eq!(excluded.vertex_tables[0].properties, ["p"]);
        // ALL COLUMNS already gives the column
        let given = def(&labels("PROPERTIES (p)", "PROPERTIES ALL COLUMNS"));
        assert!(given.vertex_tables[0].properties.is_empty());
    }

    // §9.12 SR 9)b)ii)
    #[test]
    fn property_expressions_read_one_row() {
        for (expr, what) in [
            ("(SELECT VALUE 1 FROM city)", "a subquery"),
            ("COUNT(id)", "an aggregate"),
            ("(other MATCH (n))", "a graph match"),
        ] {
            let error =
                format!("vertex table \"person\": a property expression cannot have {what}");
            assert_errors(
                &format!("VERTEX TABLES (person KEY (id) PROPERTIES ({expr} AS p))"),
                &[&error],
            );
        }
        // a name is a column, even if a table has it
        let def = def("VERTEX TABLES (person KEY (id) PROPERTIES (city || 'x' AS p))");
        assert_eq!(def.tables.len(), 1);
    }

    // Feature G923
    #[test]
    fn element_subqueries_read_tables_only() {
        let q = |query: &str| format!("VERTEX TABLES (({query}) AS v KEY (id))");
        let errors = |query: &str, why: &str| {
            assert_errors(&q(query), &[&format!("vertex table \"v\": {why}")]);
        };
        errors(
            "SELECT * FROM nope",
            "it reads \"nope\", which is not a table",
        );
        errors(
            "SELECT * FROM other",
            "\"other\" is a property graph: query it with GRAPH_TABLE (\"other\" MATCH ...)",
        );
        errors(
            "SELECT * FROM GRAPH_TABLE (other MATCH (n) COLUMNS (1 AS x1)) AS r",
            "an element table's subquery cannot have a graph match",
        );
        let nested = q(
            "SELECT p.id FROM person AS p WHERE EXISTS(SELECT 1 FROM city AS c \
                        WHERE c.id = p.city)",
        );
        assert_eq!(def(&nested).tables.len(), 2);
    }

    // §9.15 SR 4)c)ii)
    #[test]
    fn a_shared_label_has_the_same_properties() {
        let tables = |a: &str, b: &str| {
            format!("VERTEX TABLES (person KEY (id) LABEL l {a}, city KEY (id) LABEL l {b})")
        };
        let same = tables("PROPERTIES (x, y)", "PROPERTIES (z AS Y, x)");
        assert_eq!(def(&same).vertex_tables.len(), 2);
        assert_eq!(
            def(&tables("NO PROPERTIES", "NO PROPERTIES"))
                .vertex_tables
                .len(),
            2
        );
        assert_errors(
            &tables("PROPERTIES (x)", "PROPERTIES (y)"),
            &[
                "the label \"l\" has different property names in vertex table \"person\" and vertex \
               table \"city\"",
            ],
        );
        assert_errors(
            &tables("PROPERTIES (x)", ""),
            &[
                "the label \"l\" is in both vertex table \"person\" and vertex table \"city\", so each \
               must list its properties, with PROPERTIES (...) or NO PROPERTIES, not ALL COLUMNS",
            ],
        );
    }

    #[test]
    fn parts_are_limited() {
        let many = |part: &str, sep: &str| vec![part; super::MAX_PARTS + 1].join(sep);
        assert_errors(
            &format!("VERTEX TABLES ({})", many("person KEY (id)", ", ")),
            &["it has more than 1024 element tables"],
        );
        assert_errors(
            &format!("VERTEX TABLES (person KEY ({}))", many("a", ", ")),
            &["vertex table \"person\" has a key of more than 1024 columns"],
        );
        for (labels, error) in [
            (
                many("LABEL a", " "),
                "vertex table \"person\" has more than 1024 labels",
            ),
            (
                format!("PROPERTIES ({})", many("a", ", ")),
                "a label of vertex table \"person\" has more than 1024 properties",
            ),
            (
                format!("PROPERTIES ALL COLUMNS EXCEPT ({})", many("a", ", ")),
                "an EXCEPT clause of vertex table \"person\" names more than 1024 columns",
            ),
        ] {
            assert_errors(
                &format!("VERTEX TABLES (person KEY (id) {labels})"),
                &[error],
            );
        }
    }

    #[test]
    fn the_names_of_all_labels_are_limited() {
        let list = |from: usize| {
            let names: Vec<_> = (from..from + 600).map(|i| format!("a{i}")).collect();
            names.join(", ")
        };
        assert_errors(
            &format!(
                "VERTEX TABLES (person KEY (id) LABEL l PROPERTIES ({}) LABEL m PROPERTIES ({}))",
                list(0),
                list(600)
            ),
            &[
                "the labels of vertex table \"person\" name more than 1024 properties and EXCEPT \
               columns",
            ],
        );
    }

    // A match reads a property graph; every other place refuses its name.
    #[test]
    fn a_property_graph_is_read_by_a_match_only() {
        for q in [
            "SELECT * FROM GRAPH_TABLE (other MATCH (n) COLUMNS (1 AS x1)) AS r",
            "(other MATCH (n))",
            // the graph comes before a variable of the same name
            "SELECT r.x1 FROM person AS other, \
             GRAPH_TABLE (other MATCH (n) COLUMNS (1 AS x1)) AS r",
        ] {
            let plan = lower(q).expect(q);
            assert!(
                format!("{plan:?}")
                    .contains("DBRef { catalog: \"default\", path: [CaseInsensitive(\"other\")]"),
                "{q}"
            );
        }
        for q in ["SELECT * FROM other", "other"] {
            assert_eq!(
                lower(q).expect_err(q),
                ["\"other\" is a property graph: query it with GRAPH_TABLE (\"other\" MATCH ...)"]
            );
        }
        // a variable or an attribute of the same name is still one
        for q in [
            "SELECT other FROM person AS p",
            "SELECT other.x FROM person AS other",
            "SELECT i FROM person AS other, other.items AS i",
        ] {
            lower(q).expect(q);
        }
    }
}
