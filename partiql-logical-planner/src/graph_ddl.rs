//! Lowering of `CREATE PROPERTY GRAPH` (SQL/PGQ §11.19) and `DROP PROPERTY GRAPH` (§11.27).
//!
//! Neither statement runs yet. Lowering first reports the clauses the statement must have
//! because the catalog cannot infer them, then reports that the statement is not yet
//! implemented. The tables have no primary or foreign keys, so every element table needs `KEY`
//! (feature G924) and every edge end needs `KEY (...) REFERENCES <alias> (...)`.

use partiql_ast::ast;
use partiql_ast_passes::error::{AstTransformError, AstTransformationError};

/// `name` for a message: in backticks, with control and other special characters escaped, so a
/// quoted name cannot write terminal escapes.
fn quoted(name: &ast::SymbolPrimitive) -> String {
    format!("`{}`", name.value.escape_debug())
}

/// The name an element table goes by in messages: its alias, else its table name.
fn element_name(table: &ast::ElementTable) -> Option<&ast::SymbolPrimitive> {
    match (&table.alias, &table.source) {
        (Some(alias), _) => Some(alias),
        (None, ast::ElementTableSource::Table(name)) => Some(name),
        (None, _) => None,
    }
}

/// The clauses `table` lacks, as one message each.
fn missing_clauses(graph: &str, kind: &str, table: &ast::ElementTable, errors: &mut Vec<String>) {
    let name = element_name(table).map_or_else(|| "?".to_string(), quoted);
    if table.key.is_none() {
        errors.push(format!(
            "property graph {graph}: {kind} table {name} needs a KEY clause, such as KEY (id); \
             the table has no primary key to take it from (SQL/PGQ feature G924)"
        ));
    }
    if let Some(ends) = &table.ends {
        for (end, which) in [(&ends.source, "SOURCE"), (&ends.destination, "DESTINATION")] {
            if end.key.is_none() || end.columns.is_none() {
                let vertex = quoted(&end.alias);
                errors.push(format!(
                    "property graph {graph}: {which} of edge table {name} needs \
                     KEY (...) REFERENCES {vertex} (...); the table has no foreign key to take \
                     it from"
                ));
            }
        }
    }
}

/// The error for a `CREATE PROPERTY GRAPH`: its missing clauses, or "not yet implemented".
pub(crate) fn lower_create_property_graph(
    create: &ast::CreatePropertyGraph,
) -> AstTransformationError {
    let graph = quoted(&create.name);
    let mut messages = vec![];
    for table in &create.vertex_tables {
        missing_clauses(&graph, "vertex", table, &mut messages);
    }
    for table in &create.edge_tables {
        missing_clauses(&graph, "edge", table, &mut messages);
    }
    let errors = if messages.is_empty() {
        vec![AstTransformError::NotYetImplemented(
            "CREATE PROPERTY GRAPH".to_string(),
        )]
    } else {
        messages
            .into_iter()
            .map(AstTransformError::InvalidPropertyGraph)
            .collect()
    };
    AstTransformationError { errors }
}

/// The error for a `DROP PROPERTY GRAPH`: a missing `RESTRICT`, `CASCADE` (feature G980), or
/// "not yet implemented".
pub(crate) fn lower_drop_property_graph(drop: &ast::DropPropertyGraph) -> AstTransformationError {
    let error = match drop.behavior {
        None => AstTransformError::InvalidPropertyGraph(format!(
            "DROP PROPERTY GRAPH {} needs RESTRICT",
            quoted(&drop.name)
        )),
        Some(ast::DropBehavior::Cascade) => AstTransformError::NotYetImplemented(
            "DROP PROPERTY GRAPH ... CASCADE (SQL/PGQ feature G980)".to_string(),
        ),
        Some(ast::DropBehavior::Restrict) => {
            AstTransformError::NotYetImplemented("DROP PROPERTY GRAPH".to_string())
        }
    };
    AstTransformationError {
        errors: vec![error],
    }
}

#[cfg(test)]
mod tests {
    use crate::LogicalPlanner;
    use partiql_ast_passes::error::AstTransformError;
    use partiql_catalog::catalog::PartiqlCatalog;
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

    #[test]
    fn complete_statements_are_not_yet_implemented() {
        let create = "CREATE PROPERTY GRAPH g \
            VERTEX TABLES (person KEY (id)) \
            EDGE TABLES (knows KEY (id) \
              SOURCE KEY (src) REFERENCES person (id) \
              DESTINATION KEY (dst) REFERENCES person (id))";
        assert!(is_not_yet_implemented(create));
        assert_eq!(
            errors(create),
            ["Not yet implemented: CREATE PROPERTY GRAPH"]
        );
        assert!(is_not_yet_implemented("CREATE PROPERTY GRAPH g"));
        assert_eq!(
            errors("DROP PROPERTY GRAPH g RESTRICT"),
            ["Not yet implemented: DROP PROPERTY GRAPH"]
        );
        // `lower`, the query-only entry point, rejects them too
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        let parsed = Parser::default().parse(create).expect("parse");
        assert!(LogicalPlanner::new(&catalog).lower(&parsed).is_err());
    }

    // G924: the tables have no primary key.
    #[test]
    fn key_is_required() {
        assert_eq!(
            errors("CREATE PROPERTY GRAPH g VERTEX TABLES (person, (SELECT * FROM t) AS v)"),
            [
                "property graph `g`: vertex table `person` needs a KEY clause, such as KEY (id); \
                 the table has no primary key to take it from (SQL/PGQ feature G924)",
                "property graph `g`: vertex table `v` needs a KEY clause, such as KEY (id); \
                 the table has no primary key to take it from (SQL/PGQ feature G924)",
            ]
        );
        assert_eq!(
            errors(
                "CREATE PROPERTY GRAPH g VERTEX TABLES (person AS p KEY (id)) EDGE TABLES \
                 (knows AS k SOURCE KEY (a) REFERENCES p (id) DESTINATION KEY (b) REFERENCES p (id))"
            ),
            ["property graph `g`: edge table `k` needs a KEY clause, such as KEY (id); \
              the table has no primary key to take it from (SQL/PGQ feature G924)"]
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
                "property graph `g`: SOURCE of edge table `knows` needs KEY (...) REFERENCES \
                 `person` (...); the table has no foreign key to take it from",
                "property graph `g`: DESTINATION of edge table `knows` needs KEY (...) \
                 REFERENCES `person` (...); the table has no foreign key to take it from",
            ]
        );
        assert_eq!(
            errors(
                "CREATE PROPERTY GRAPH g VERTEX TABLES (person KEY (id)) EDGE TABLES \
                 (knows KEY (id) SOURCE person (id) DESTINATION KEY (dst) REFERENCES person (id))"
            )
            .len(),
            1
        );
    }

    #[test]
    fn drop_needs_restrict_and_cascade_is_g980() {
        assert_eq!(
            errors("DROP PROPERTY GRAPH g"),
            ["DROP PROPERTY GRAPH `g` needs RESTRICT"]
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
            ["DROP PROPERTY GRAPH `a\\u{1b}[31mb` needs RESTRICT"]
        );
    }
}
