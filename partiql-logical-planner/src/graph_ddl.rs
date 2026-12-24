//! Lowering of `CREATE PROPERTY GRAPH` (SQL/PGQ §11.19) and `DROP PROPERTY GRAPH` (§11.27).
//!
//! Lowering first reports the clauses the statement must have because the catalog cannot infer
//! them: the tables have no primary or foreign keys, so every element table needs `KEY` (feature
//! G924) and every edge end needs `KEY (...) REFERENCES <alias> (...)`. A statement that has
//! them is planned, and checked against the other rules, by `lower/property_graph.rs`.

use partiql_ast::ast;
use partiql_ast_passes::error::{AstTransformError, AstTransformationError};
use partiql_catalog::catalog::SharedCatalog;
use partiql_common::quote::quoted_name;
use partiql_logical::PropertyGraphDef;
use partiql_value::BindingsName;

use crate::lower::{lower_property_graph, symprim_to_binding};

/// `name` for a message (see [`quoted_name`]).
pub(crate) fn quoted(name: &ast::SymbolPrimitive) -> String {
    quoted_name(&name.value)
}

/// The name an element table goes by: its alias, else its table name (SQL/PGQ §11.19 SR 5)b)).
pub(crate) fn element_name(table: &ast::ElementTable) -> Option<&ast::SymbolPrimitive> {
    match (&table.alias, &table.source) {
        (Some(alias), _) => Some(alias),
        (None, ast::ElementTableSource::Table(name)) => Some(name),
        // The parser requires an alias after a subquery; only a hand-built tree gets here.
        (None, _) => None,
    }
}

/// The clauses `table` lacks, as one message each.
fn missing_clauses(
    graph: &str,
    is_edge: bool,
    table: &ast::ElementTable,
    errors: &mut Vec<String>,
) {
    let kind = if is_edge { "edge" } else { "vertex" };
    // `?` names a hand-built subquery element table without an alias.
    let name = element_name(table).map_or_else(|| "?".to_string(), quoted);
    if table.key.is_none() {
        errors.push(format!(
            "property graph {graph}: {kind} table {name} needs a KEY clause, such as KEY (id); \
             PartiQL tables have no primary key to infer it from (SQL/PGQ feature G924)"
        ));
    }
    // The parser gives every edge table both ends and no vertex table either; a hand-built
    // tree may not.
    match (&table.ends, is_edge) {
        (Some(_), false) => errors.push(format!(
            "property graph {graph}: vertex table {name} cannot have SOURCE or DESTINATION"
        )),
        (None, true) => errors.push(format!(
            "property graph {graph}: edge table {name} needs SOURCE ... DESTINATION ..."
        )),
        _ => {}
    }
    if let (Some(ends), true) = (&table.ends, is_edge) {
        for (end, which) in [(&ends.source, "SOURCE"), (&ends.destination, "DESTINATION")] {
            if end.key.is_none() || end.columns.is_none() {
                let vertex = quoted(&end.alias);
                errors.push(format!(
                    "property graph {graph}: {which} of edge table {name} needs \
                     KEY (...) REFERENCES {vertex} (...); PartiQL tables have no foreign key to \
                     infer it from"
                ));
            }
        }
    }
}

/// The property graph a `CREATE PROPERTY GRAPH` defines, or every rule it breaks.
pub(crate) fn lower_create_property_graph(
    catalog: &dyn SharedCatalog,
    create: &ast::CreatePropertyGraph,
) -> Result<PropertyGraphDef, AstTransformationError> {
    let graph = quoted(&create.name);
    let mut messages = vec![];
    for table in &create.vertex_tables {
        missing_clauses(&graph, false, table, &mut messages);
    }
    for table in &create.edge_tables {
        missing_clauses(&graph, true, table, &mut messages);
    }
    if messages.is_empty() {
        return lower_property_graph(catalog, create);
    }
    let errors = messages
        .into_iter()
        .map(AstTransformError::InvalidPropertyGraph)
        .collect();
    Err(AstTransformationError { errors })
}

/// The name of the property graph to drop, or the error for a missing `RESTRICT` or for
/// `CASCADE` (feature G980).
pub(crate) fn lower_drop_property_graph(
    drop: &ast::DropPropertyGraph,
) -> Result<BindingsName<'static>, AstTransformationError> {
    let error = match drop.behavior {
        None => AstTransformError::InvalidPropertyGraph(format!(
            "DROP PROPERTY GRAPH {} needs RESTRICT",
            quoted(&drop.name)
        )),
        Some(ast::DropBehavior::Cascade) => AstTransformError::NotYetImplemented(
            "DROP PROPERTY GRAPH ... CASCADE (SQL/PGQ feature G980)".to_string(),
        ),
        Some(ast::DropBehavior::Restrict) => {
            return symprim_to_binding(&drop.name)
                .map_err(|e| AstTransformationError { errors: vec![e] })
        }
    };
    Err(AstTransformationError {
        errors: vec![error],
    })
}

#[cfg(test)]
mod tests {
    use crate::LogicalPlanner;
    use partiql_ast_passes::error::AstTransformError;
    use partiql_catalog::catalog::PartiqlCatalog;
    use partiql_common::quote::MAX_QUOTED_NAME_CHARS;
    use partiql_parser::Parser;

    /// The lowering errors of `q`, as text.
    fn errors(q: &str) -> Vec<String> {
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        let planner = LogicalPlanner::new(&catalog);
        let parsed = Parser::default().parse(q).expect("parse");
        match planner.lower_statement(&parsed.statements[0]) {
            Ok(plan) => panic!("{q}: lowered to {plan:?}"),
            Err(e) => e.errors.iter().map(|e| e.to_string()).collect(),
        }
    }

    fn is_not_yet_implemented(q: &str) -> bool {
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        let planner = LogicalPlanner::new(&catalog);
        let parsed = Parser::default().parse(q).expect("parse");
        let err = planner.lower_statement(&parsed.statements[0]).expect_err(q);
        matches!(
            err.errors.as_slice(),
            [AstTransformError::NotYetImplemented(_)]
        )
    }

    // `lower`, the query-only entry point, rejects both statements.
    #[test]
    fn lower_rejects_ddl() {
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        for q in ["CREATE PROPERTY GRAPH g", "DROP PROPERTY GRAPH g RESTRICT"] {
            let parsed = Parser::default().parse(q).expect("parse");
            assert!(LogicalPlanner::new(&catalog).lower(&parsed).is_err());
        }
    }

    // G924: the tables have no primary key.
    #[test]
    fn key_is_required() {
        assert_eq!(
            errors("CREATE PROPERTY GRAPH g VERTEX TABLES (person, (SELECT * FROM t) AS v)"),
            [
                "property graph \"g\": vertex table \"person\" needs a KEY clause, such as KEY (id); \
                 PartiQL tables have no primary key to infer it from (SQL/PGQ feature G924)",
                "property graph \"g\": vertex table \"v\" needs a KEY clause, such as KEY (id); \
                 PartiQL tables have no primary key to infer it from (SQL/PGQ feature G924)",
            ]
        );
        assert_eq!(
            errors(
                "CREATE PROPERTY GRAPH g VERTEX TABLES (person AS p KEY (id)) EDGE TABLES \
                 (knows AS k SOURCE KEY (a) REFERENCES p (id) DESTINATION KEY (b) REFERENCES p (id))"
            ),
            ["property graph \"g\": edge table \"k\" needs a KEY clause, such as KEY (id); \
              PartiQL tables have no primary key to infer it from (SQL/PGQ feature G924)"]
        );
    }

    // The tables have no foreign keys, so each end names its columns on both sides.
    #[test]
    fn key_references_is_required() {
        assert_eq!(
            errors(
                "CREATE PROPERTY GRAPH g VERTEX TABLES (person KEY (id)) EDGE TABLES \
                 (knows KEY (id) SOURCE person DESTINATION KEY (dst) REFERENCES person)"
            ),
            [
                "property graph \"g\": SOURCE of edge table \"knows\" needs KEY (...) REFERENCES \
                 \"person\" (...); PartiQL tables have no foreign key to infer it from",
                "property graph \"g\": DESTINATION of edge table \"knows\" needs KEY (...) \
                 REFERENCES \"person\" (...); PartiQL tables have no foreign key to infer it from",
            ]
        );
        assert_eq!(
            errors(
                "CREATE PROPERTY GRAPH g VERTEX TABLES (person KEY (id)) EDGE TABLES \
                 (knows KEY (id) SOURCE person (id) DESTINATION KEY (dst) REFERENCES person (id))"
            ),
            [
                "property graph \"g\": SOURCE of edge table \"knows\" needs KEY (...) REFERENCES \
              \"person\" (...); PartiQL tables have no foreign key to infer it from"
            ]
        );
    }

    // The parser cannot build these trees; lowering still rejects them.
    #[test]
    fn hand_built_ends_are_checked() {
        use partiql_ast::ast;
        let name = |s: &str| ast::SymbolPrimitive {
            value: s.to_string(),
            case: ast::CaseSensitivity::CaseInsensitive,
        };
        let end = |alias: &str| ast::EdgeEnd {
            key: Some(vec![name("a")]),
            alias: name(alias),
            columns: Some(vec![name("id")]),
        };
        let table = |t: &str, ends: Option<ast::EdgeEnds>| ast::AstNode {
            id: partiql_common::node::NodeId(1),
            node: ast::ElementTable {
                source: ast::ElementTableSource::Table(name(t)),
                alias: None,
                key: Some(vec![name("id")]),
                ends,
                labels: None,
            },
        };
        let create = ast::CreatePropertyGraph {
            name: name("g"),
            vertex_tables: vec![table(
                "p",
                Some(ast::EdgeEnds {
                    source: end("p"),
                    destination: end("p"),
                }),
            )],
            edge_tables: vec![table("k", None)],
        };
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        let messages: Vec<_> = super::lower_create_property_graph(&catalog, &create)
            .expect_err("both tables are wrong")
            .errors
            .iter()
            .map(|e| e.to_string())
            .collect();
        assert_eq!(
            messages,
            [
                "property graph \"g\": vertex table \"p\" cannot have SOURCE or DESTINATION",
                "property graph \"g\": edge table \"k\" needs SOURCE ... DESTINATION ...",
            ]
        );
    }

    #[test]
    fn drop_needs_restrict_and_cascade_is_g980() {
        assert_eq!(
            errors("DROP PROPERTY GRAPH g"),
            ["DROP PROPERTY GRAPH \"g\" needs RESTRICT"]
        );
        assert!(is_not_yet_implemented("DROP PROPERTY GRAPH g CASCADE"));
        assert_eq!(
            errors("DROP PROPERTY GRAPH g CASCADE"),
            ["Not yet implemented: DROP PROPERTY GRAPH ... CASCADE (SQL/PGQ feature G980)"]
        );
    }

    // A quoted name with control characters is escaped in messages.
    #[test]
    fn names_are_escaped() {
        assert_eq!(
            errors("DROP PROPERTY GRAPH \"a\u{1b}[31mb\""),
            ["DROP PROPERTY GRAPH \"a\\u{1b}[31mb\" needs RESTRICT"]
        );
        // a double quote is doubled, so it cannot end the quote, and a backslash is itself
        assert_eq!(
            errors("DROP PROPERTY GRAPH \"a\"\" needs RESTRICT; \"\"b's\\\""),
            ["DROP PROPERTY GRAPH \"a\"\" needs RESTRICT; \"\"b's\\\" needs RESTRICT"]
        );
    }

    // A long name is cut, so each message has a bounded size.
    #[test]
    fn long_names_are_cut() {
        let long = "n".repeat(10_000);
        let tables = vec!["t"; 50].join(", ");
        let messages = errors(&format!(
            "CREATE PROPERTY GRAPH \"{long}\" VERTEX TABLES ({tables})"
        ));
        assert_eq!(messages.len(), 50);
        let expected = format!(
            "property graph \"{}\"...: vertex table \"t\" needs a KEY clause, such as KEY (id); \
             PartiQL tables have no primary key to infer it from (SQL/PGQ feature G924)",
            "n".repeat(MAX_QUOTED_NAME_CHARS)
        );
        assert!(messages.iter().all(|m| *m == expected), "{}", messages[0]);
        // exactly the limit is not cut
        let at_limit = "n".repeat(MAX_QUOTED_NAME_CHARS);
        assert_eq!(
            errors(&format!("DROP PROPERTY GRAPH \"{at_limit}\"")),
            [format!("DROP PROPERTY GRAPH \"{at_limit}\" needs RESTRICT")]
        );
    }
}
