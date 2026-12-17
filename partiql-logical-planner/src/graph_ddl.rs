//! Lowering of `CREATE PROPERTY GRAPH` (SQL/PGQ §11.19) and `DROP PROPERTY GRAPH` (§11.27).
//!
//! Neither statement runs yet. Lowering first reports the clauses the statement must have
//! because the catalog cannot infer them, then reports that the statement is not yet
//! implemented. The tables have no primary or foreign keys, so every element table needs `KEY`
//! (feature G924) and every edge end needs `KEY (...) REFERENCES <alias> (...)`.

use partiql_ast::ast;
use partiql_ast_passes::error::{AstTransformError, AstTransformationError};

/// The longest name, in characters, that a message quotes whole.
const MAX_QUOTED_NAME_CHARS: usize = 200;

/// `name` for a message: in backticks, with control and other special characters escaped, so a
/// quoted name cannot write terminal escapes, and a backtick doubled, so it cannot end the
/// quote. A name longer than [`MAX_QUOTED_NAME_CHARS`] is cut and marked with `...`, so a
/// message has a bounded size however long the name or however many messages repeat it.
fn quoted(name: &ast::SymbolPrimitive) -> String {
    let mut out = String::from("`");
    for c in name.value.chars().take(MAX_QUOTED_NAME_CHARS) {
        if c == '`' {
            out.push_str("``");
        } else {
            out.extend(c.escape_debug());
        }
    }
    out.push('`');
    if name.value.chars().nth(MAX_QUOTED_NAME_CHARS).is_some() {
        out.push_str("...");
    }
    out
}

/// The name an element table goes by in messages: its alias, else its table name.
fn element_name(table: &ast::ElementTable) -> Option<&ast::SymbolPrimitive> {
    match (&table.alias, &table.source) {
        (Some(alias), _) => Some(alias),
        (None, ast::ElementTableSource::Table(name)) => Some(name),
        // The parser requires an alias after a subquery; only a hand-built tree gets here.
        (None, _) => None,
    }
}

/// The clauses `table` lacks, as one message each.
fn missing_clauses(graph: &str, kind: &str, table: &ast::ElementTable, errors: &mut Vec<String>) {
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
    let is_edge = kind == "edge";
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
                 PartiQL tables have no primary key to infer it from (SQL/PGQ feature G924)",
                "property graph `g`: vertex table `v` needs a KEY clause, such as KEY (id); \
                 PartiQL tables have no primary key to infer it from (SQL/PGQ feature G924)",
            ]
        );
        assert_eq!(
            errors(
                "CREATE PROPERTY GRAPH g VERTEX TABLES (person AS p KEY (id)) EDGE TABLES \
                 (knows AS k SOURCE KEY (a) REFERENCES p (id) DESTINATION KEY (b) REFERENCES p (id))"
            ),
            ["property graph `g`: edge table `k` needs a KEY clause, such as KEY (id); \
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
                "property graph `g`: SOURCE of edge table `knows` needs KEY (...) REFERENCES \
                 `person` (...); PartiQL tables have no foreign key to infer it from",
                "property graph `g`: DESTINATION of edge table `knows` needs KEY (...) \
                 REFERENCES `person` (...); PartiQL tables have no foreign key to infer it from",
            ]
        );
        assert_eq!(
            errors(
                "CREATE PROPERTY GRAPH g VERTEX TABLES (person KEY (id)) EDGE TABLES \
                 (knows KEY (id) SOURCE person (id) DESTINATION KEY (dst) REFERENCES person (id))"
            ),
            [
                "property graph `g`: SOURCE of edge table `knows` needs KEY (...) REFERENCES \
              `person` (...); PartiQL tables have no foreign key to infer it from"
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
        let messages: Vec<_> = super::lower_create_property_graph(&create)
            .errors
            .iter()
            .map(|e| e.to_string())
            .collect();
        assert_eq!(
            messages,
            [
                "property graph `g`: vertex table `p` cannot have SOURCE or DESTINATION",
                "property graph `g`: edge table `k` needs SOURCE ... DESTINATION ...",
            ]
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
        ); // a backtick is doubled, so it cannot end the quote
        assert_eq!(
            errors("DROP PROPERTY GRAPH \"a` needs RESTRICT; `b\""),
            ["DROP PROPERTY GRAPH `a`` needs RESTRICT; ``b` needs RESTRICT"]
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
            "property graph `{}`...: vertex table `t` needs a KEY clause, such as KEY (id); \
             PartiQL tables have no primary key to infer it from (SQL/PGQ feature G924)",
            "n".repeat(super::MAX_QUOTED_NAME_CHARS)
        );
        assert!(messages.iter().all(|m| *m == expected), "{}", messages[0]);
        // exactly the limit is not cut
        let at_limit = "n".repeat(super::MAX_QUOTED_NAME_CHARS);
        assert_eq!(
            errors(&format!("DROP PROPERTY GRAPH \"{at_limit}\"")),
            [format!("DROP PROPERTY GRAPH `{at_limit}` needs RESTRICT")]
        );
    }
}
