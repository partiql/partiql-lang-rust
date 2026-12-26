use super::*;
use crate::LogicalPlanner;
use assert_matches::assert_matches;
use indexmap::IndexSet;
use partiql_catalog::catalog::{MutableCatalog, PartiqlCatalog, TypeEnvEntry};
use partiql_logical::graph::PathElement;
use partiql_logical::BindingsOp::Project;
use partiql_logical::ValueExpr;
use partiql_types::{
    PartiqlShape, PartiqlShapeBuilder, Static, StructConstraint, StructField, StructType,
};

#[test]
fn test_plan_non_existent_fns() {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let statement = "foo(1, 2) + bar(3)";
    let parsed = partiql_parser::Parser::default()
        .parse(statement)
        .expect("Expect successful parse");
    let planner = LogicalPlanner::new(&catalog);
    let logical = planner.lower(&parsed);
    assert!(logical.is_err());
    let lowering_errs = logical.expect_err("Expect errs").errors;
    assert_eq!(lowering_errs.len(), 2);
    assert_matches!(
        lowering_errs.first(),
        Some(AstTransformError::UnsupportedFunction(fnc)) if fnc == "foo"
    );
    assert_matches!(
        lowering_errs.get(1),
        Some(AstTransformError::UnsupportedFunction(fnc)) if fnc == "bar"
    );
}

// A character string length of 0 parses (it is one unsigned integer) and is a lowering error in
// a CAST target; the positions with no lowering yet (IS, MAP, CAN_CAST, ...) report not
// implemented.
#[test]
fn zero_character_string_length_is_a_lowering_error() {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let varchar = "the length of VARCHAR must be from 1 to 2147483647";
    for (text, message) in [
        ("CAST(5 AS VARCHAR(0))", varchar),
        (
            "CAST(5 AS CHAR(0))",
            "the length of CHAR must be from 1 to 2147483647",
        ),
        ("CAST(5 AS CHARACTER VARYING(0))", varchar),
        ("cast(5 as char varying(0))", varchar),
    ] {
        let parsed = partiql_parser::Parser::default()
            .parse(text)
            .unwrap_or_else(|e| panic!("{text} must parse: {:?}", e.errors));
        let errs = LogicalPlanner::new(&catalog)
            .lower(&parsed)
            .expect_err(text)
            .errors;
        assert!(
            errs.iter()
                .any(|e| matches!(e, AstTransformError::Unknown(m) if m == message)),
            "{text}: {errs:?}"
        );
    }
    for text in [
        "5 IS VARCHAR(0)",
        "5 IS NOT CHAR(0)",
        "CAST(5 AS MAP<VARCHAR(0), INT>)",
        "CAN_CAST(5 AS VARCHAR(0))",
        "TRY_CAST(5 AS CHAR(0))",
        "f(t: CHARACTER(0))",
    ] {
        let parsed = partiql_parser::Parser::default()
            .parse(text)
            .unwrap_or_else(|e| panic!("{text} must parse: {:?}", e.errors));
        let errs = LogicalPlanner::new(&catalog)
            .lower(&parsed)
            .expect_err(text)
            .errors;
        assert!(
            errs.iter()
                .any(|e| matches!(e, AstTransformError::NotYetImplemented(_))),
            "{text}: {errs:?}"
        );
    }
    // a valid length still lowers
    let parsed = partiql_parser::Parser::default()
        .parse("CAST('a' AS VARCHAR(1))")
        .unwrap();
    assert!(LogicalPlanner::new(&catalog).lower(&parsed).is_ok());
}

// A syntax tree built by hand (or deserialized) can hold a length past 2147483647, which the
// parser never builds; a CAST to it is the same lowering error as a length of 0, so both
// planners reject the same range.
#[test]
fn a_hand_built_character_string_length_past_the_largest_is_a_lowering_error() {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    for (sql, n, message) in [
        (
            "CAST(5 AS VARCHAR(1))",
            2_147_483_648u32,
            "the length of VARCHAR must be from 1 to 2147483647",
        ),
        (
            "CAST(5 AS CHAR(1))",
            u32::MAX,
            "the length of CHAR must be from 1 to 2147483647",
        ),
    ] {
        let mut parsed = partiql_parser::Parser::default().parse(sql).unwrap();
        let ast::Statement::Query(q) = &mut parsed.statements[0].node else {
            panic!("not a query")
        };
        let ast::QuerySet::Expr(e) = &mut q.query.node.set.node else {
            panic!("not an expression")
        };
        let ast::Expr::Call(c) = &mut **e else {
            panic!("not a call: {e:?}")
        };
        let ast::CallArg::NamedType(t) = &mut c.node.args[1].node else {
            panic!("not a type argument")
        };
        t.ty = match t.ty {
            ast::Type::CharacterType(_) => ast::Type::CharacterType(Some(n)),
            _ => ast::Type::CharacterVaryingType(Some(n)),
        };
        let errs = LogicalPlanner::new(&catalog)
            .lower(&parsed)
            .expect_err(sql)
            .errors;
        assert!(
            errs.iter()
                .any(|e| matches!(e, AstTransformError::Unknown(m) if m == message)),
            "{sql} with {n}: {errs:?}"
        );
    }
    // the largest length still lowers
    let parsed = partiql_parser::Parser::default()
        .parse("CAST('a' AS VARCHAR(2147483647))")
        .unwrap();
    assert!(LogicalPlanner::new(&catalog).lower(&parsed).is_ok());
}

// A CAST to a type that has no plan yet, and any other call with a type argument, is not
// implemented yet: lowering reports that, naming the type or the call, after lowering the other
// arguments (so errors inside the operand are reported too), and goes on to report later errors.
#[test]
fn type_argument_call_is_not_yet_implemented() {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse(
            "SELECT CAST(nosuchfn(a) AS DECIMAL(5, 2)), CAST(b AS TINYINT), \
             CAN_CAST(b AS VARCHAR(2)), CAST(b AS VARCHAR(3)), otherfn(c), CAST(b AS \"INT\"), \
             CAST(b AS TIME(3)) FROM t",
        )
        .expect("Expect successful parse");
    let planner = LogicalPlanner::new(&catalog);
    let errs = planner.lower(&parsed).expect_err("Expect errs").errors;
    assert_eq!(errs.len(), 7, "{errs:?}");
    assert_matches!(
        errs.first(),
        Some(AstTransformError::UnsupportedFunction(fnc)) if fnc == "nosuchfn"
    );
    assert_matches!(
        errs.get(1),
        Some(AstTransformError::NotYetImplemented(msg)) if msg == "CAST to DECIMAL with parameters"
    );
    assert_matches!(
        errs.get(2),
        Some(AstTransformError::NotYetImplemented(msg)) if msg == "CAST to TINYINT"
    );
    assert_matches!(
        errs.get(3),
        Some(AstTransformError::NotYetImplemented(msg)) if msg == "`can_cast` with a type argument"
    );
    assert_matches!(
        errs.get(4),
        Some(AstTransformError::UnsupportedFunction(fnc)) if fnc == "otherfn"
    );
    assert_matches!(
        errs.get(5),
        Some(AstTransformError::NotYetImplemented(msg)) if msg == "CAST to \"INT\""
    );
    assert_matches!(
        errs.get(6),
        Some(AstTransformError::NotYetImplemented(msg)) if msg == "CAST to TIME with parameters"
    );
}

// A CAST lowers to a cast expression, whether its target is a name, a type node, NULL or
// MISSING.
#[test]
fn cast_lowers_to_a_cast_expression() {
    use partiql_logical::{BindingsOp, CastExpr, Type, ValueExpr};
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    for (text, want) in [
        ("CAST(1 AS INT)", Type::Integer4Type),
        ("cast(1 as bigint)", Type::Integer8Type),
        ("CAST(1 AS VARCHAR(3))", Type::CharacterVaryingType(Some(3))),
        ("CAST(1 AS CHAR)", Type::CharacterType(None)),
        ("CAST(1 AS DOUBLE PRECISION)", Type::DoublePrecisionType),
        ("CAST(1 AS DATE)", Type::DateType),
        (
            "CAST(1 AS TIMESTAMP WITH TIME ZONE)",
            Type::ZonedTimestampType,
        ),
        ("CAST(1 AS NULL)", Type::NullType),
        ("CAST(1 AS MISSING)", Type::MissingType),
        ("CAST(1 AS ANY)", Type::AnyType),
    ] {
        let parsed = partiql_parser::Parser::default()
            .parse(text)
            .expect("Expect successful parse");
        let plan = LogicalPlanner::new(&catalog)
            .lower(&parsed)
            .unwrap_or_else(|e| panic!("{text}: {e:?}"));
        let found = plan.operators().iter().find_map(|op| match op {
            BindingsOp::ExprQuery(q) => match &q.expr {
                ValueExpr::CastExpr(CastExpr { as_type, .. }) => Some(as_type.clone()),
                _ => None,
            },
            _ => None,
        });
        assert_eq!(found, Some(want), "{text}");
    }
}

#[test]
fn test_plan_bad_num_arguments() {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let statement = "abs(1, 2) + mod(3)";
    let parsed = partiql_parser::Parser::default()
        .parse(statement)
        .expect("Expect successful parse");
    let planner = LogicalPlanner::new(&catalog);
    let logical = planner.lower(&parsed);
    assert!(logical.is_err());
    let lowering_errs = logical.expect_err("Expect errs").errors;
    assert_eq!(lowering_errs.len(), 2);
    assert_matches!(
        lowering_errs.first(),
        Some(AstTransformError::InvalidNumberOfArguments(fnc)) if fnc == "abs"
    );
    assert_matches!(
        lowering_errs.get(1),
        Some(AstTransformError::InvalidNumberOfArguments(fnc)) if fnc == "mod"
    );
}

#[test]
fn test_plan_type_entry_in_catalog() {
    // Expected Logical Plan
    let mut expected_logical = LogicalPlan::new();
    let my_id = ValueExpr::Path(
        Box::new(ValueExpr::DynamicLookup(Box::new(vec![
            ValueExpr::VarRef(
                BindingsName::CaseInsensitive("c".to_string().into()),
                VarRefType::Local,
            ),
            ValueExpr::VarRef(
                BindingsName::CaseInsensitive("c".to_string().into()),
                VarRefType::Global,
            ),
        ]))),
        vec![PathComponent::Key(BindingsName::CaseInsensitive(
            "id".to_string().into(),
        ))],
    );

    let my_name = ValueExpr::Path(
        Box::new(ValueExpr::DynamicLookup(Box::new(vec![ValueExpr::VarRef(
            BindingsName::CaseInsensitive("customers".to_string().into()),
            VarRefType::Global,
        )]))),
        vec![PathComponent::Key(BindingsName::CaseInsensitive(
            "name".to_string().into(),
        ))],
    );

    let scan = expected_logical.add_operator(BindingsOp::Scan(logical::Scan {
        expr: ValueExpr::DynamicLookup(Box::new(vec![ValueExpr::VarRef(
            BindingsName::CaseInsensitive("customers".to_string().into()),
            VarRefType::Global,
        )])),
        as_key: "c".to_string(),
        at_key: None,
    }));

    let project = expected_logical.add_operator(Project(logical::Project {
        exprs: Vec::from([
            ("my_id".to_string(), my_id),
            ("my_name".to_string(), my_name),
        ]),
    }));
    let sink = expected_logical.add_operator(BindingsOp::Sink);
    expected_logical.add_flow_with_branch_num(scan, project, 0);
    expected_logical.add_flow_with_branch_num(project, sink, 0);

    let mut catalog = PartiqlCatalog::default();
    let _oid = catalog.add_type_entry(TypeEnvEntry::new("customers", &[], PartiqlShape::Dynamic));
    let catalog = catalog.to_shared_catalog();
    let statement = "SELECT c.id AS my_id, customers.name AS my_name FROM customers AS c";
    let parsed = partiql_parser::Parser::default()
        .parse(statement)
        .expect("Expect successful parse");
    let planner = LogicalPlanner::new(&catalog);
    let logical = planner.lower(&parsed).expect("Expect successful lowering");
    assert_eq!(expected_logical, logical);

    println!("logical: {:?}", logical);
}

#[test]
fn test_plan_type_entry_in_catalog_static() {
    // Expected Logical Plan
    let mut expected_logical = LogicalPlan::new();

    // c.id resolves to VarRef(Local) since c is a local alias
    let my_id = ValueExpr::Path(
        Box::new(ValueExpr::VarRef(
            BindingsName::CaseInsensitive("c".to_string().into()),
            VarRefType::Local,
        )),
        vec![PathComponent::Key(BindingsName::CaseInsensitive(
            "id".to_string().into(),
        ))],
    );

    // customers.name resolves to DBRef since customers is in the catalog
    let my_name = ValueExpr::Path(
        Box::new(ValueExpr::DBRef(logical::DBRef {
            catalog: "default".to_string(),
            path: vec![BindingsName::CaseInsensitive(
                "customers".to_string().into(),
            )],
        })),
        vec![PathComponent::Key(BindingsName::CaseInsensitive(
            "name".to_string().into(),
        ))],
    );

    // Scan expr resolves to DBRef since customers is in the catalog
    let scan = expected_logical.add_operator(BindingsOp::Scan(logical::Scan {
        expr: ValueExpr::DBRef(logical::DBRef {
            catalog: "default".to_string(),
            path: vec![BindingsName::CaseInsensitive(
                "customers".to_string().into(),
            )],
        }),
        as_key: "c".to_string(),
        at_key: None,
    }));

    let project = expected_logical.add_operator(Project(logical::Project {
        exprs: Vec::from([
            ("my_id".to_string(), my_id),
            ("my_name".to_string(), my_name),
        ]),
    }));
    let sink = expected_logical.add_operator(BindingsOp::Sink);
    expected_logical.add_flow_with_branch_num(scan, project, 0);
    expected_logical.add_flow_with_branch_num(project, sink, 0);

    let mut catalog = PartiqlCatalog::default();
    let _oid = catalog.add_type_entry(TypeEnvEntry::new("customers", &[], PartiqlShape::Dynamic));
    let catalog = catalog.to_shared_catalog();
    let statement = "SELECT c.id AS my_id, customers.name AS my_name FROM customers AS c";
    let parsed = partiql_parser::Parser::default()
        .parse(statement)
        .expect("Expect successful parse");
    let planner = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static);
    let logical = planner.lower(&parsed).expect("Expect successful lowering");
    assert_eq!(expected_logical, logical);

    println!("logical: {:?}", logical);
}

#[test]
fn test_ctas_lowers_to_create_table_as() {
    use partiql_logical::{BindingsOp, LogicalStatement};
    use partiql_value::BindingsName;

    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let statement = "CREATE TABLE t AS (SELECT a FROM foo WHERE a > 1)";
    let parsed = partiql_parser::Parser::default()
        .parse(statement)
        .expect("Expect successful parse");
    let planner = LogicalPlanner::new(&catalog);
    let stmt = planner
        .lower_statement(&parsed.statements[0])
        .expect("Expect successful lowering");

    let (table_name, query) = assert_matches!(
        stmt,
        LogicalStatement::CreateTableAs { table_name, query } => (table_name, query)
    );

    // Target carried verbatim, case-insensitive (bare identifier).
    assert_eq!(table_name, BindingsName::CaseInsensitive("t".into()));

    // Inner plan is the ordinary relational DAG, terminating in Sink.
    assert!(
        query.operator_count() >= 2,
        "expected a non-trivial inner plan"
    );
    assert_matches!(
        query.operators().last(),
        Some(BindingsOp::Sink),
        "inner plan must terminate in Sink"
    );
}

#[test]
fn test_plain_create_table_lowers_to_create_table() {
    use partiql_logical::LogicalStatement;
    use partiql_value::BindingsName;

    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse("CREATE TABLE t")
        .expect("Expect successful parse");
    let planner = LogicalPlanner::new(&catalog);
    let stmt = planner
        .lower_statement(&parsed.statements[0])
        .expect("Expect successful lowering");

    let table_name = assert_matches!(
        stmt,
        LogicalStatement::CreateTable { table_name } => table_name
    );
    assert_eq!(table_name, BindingsName::CaseInsensitive("t".into()));
}

#[test]
fn test_ctas_preserves_quoted_target_casing() {
    use partiql_logical::LogicalStatement;
    use partiql_value::BindingsName;

    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse("CREATE TABLE \"T\" AS (SELECT a FROM foo)")
        .expect("Expect successful parse");
    let planner = LogicalPlanner::new(&catalog);
    let stmt = planner
        .lower_statement(&parsed.statements[0])
        .expect("Expect successful lowering");

    let table_name = assert_matches!(
        stmt,
        LogicalStatement::CreateTableAs { table_name, .. } => table_name
    );
    // Quoted identifier -> CaseSensitive, value preserved verbatim.
    assert_eq!(table_name, BindingsName::CaseSensitive("T".into()));
}

#[test]
fn test_ctas_inner_source_resolves_through_existing_path() {
    use partiql_logical::{self as logical, LogicalStatement};
    use partiql_value::BindingsName;

    let mut catalog = PartiqlCatalog::default();
    let _oid = catalog.add_type_entry(TypeEnvEntry::new("customers", &[], PartiqlShape::Dynamic));
    let catalog = catalog.to_shared_catalog();

    let parsed = partiql_parser::Parser::default()
        .parse("CREATE TABLE t AS (SELECT customers.name FROM customers AS c)")
        .expect("Expect successful parse");
    let planner = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static);
    let stmt = planner
        .lower_statement(&parsed.statements[0])
        .expect("Expect successful lowering");

    let query = assert_matches!(
        stmt,
        LogicalStatement::CreateTableAs { query, .. } => query
    );

    // The catalog-registered source lowered to a Scan over a DBRef (not a fallback
    // Global VarRef), proving the inner query used the normal resolution path.
    let has_dbref_scan = query.operators().iter().any(|op| {
        matches!(
            op,
            BindingsOp::Scan(logical::Scan { expr: ValueExpr::DBRef(db), .. })
                if db.catalog == "default"
                    && db.path == vec![BindingsName::CaseInsensitive("customers".into())]
        )
    });
    assert!(
        has_dbref_scan,
        "inner source `customers` must resolve to a DBRef Scan"
    );
}

#[test]
fn test_legacy_lower_rejects_ctas() {
    // Back-compat contract: the legacy `lower` entry point (used by ~16 callers
    // that only handle relational plans) must still reject DDL rather than
    // silently changing its return type. CTAS is surfaced via `lower_statement`.
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse("CREATE TABLE t AS (SELECT a FROM foo)")
        .expect("Expect successful parse");
    let planner = LogicalPlanner::new(&catalog);
    let errs = planner
        .lower(&parsed)
        .expect_err("legacy lower() must reject CTAS")
        .errors;
    // Assert the specific rejection error, not merely that *some* error occurred,
    // so a future change that swapped this for a different error (a parse error,
    // the inner query's error, etc.) would fail rather than silently pass.
    assert_matches!(
        errs.as_slice(),
        [AstTransformError::NotYetImplemented(msg)] if msg == "DDL statement lowering"
    );
}

#[test]
fn test_legacy_lower_short_circuits_ddl_before_inner_query() {
    // The legacy `lower` shim must reject DDL at the front door, BEFORE lowering
    // the inner query. Here the CTAS source references an undefined function, which
    // would itself produce a lowering error — but `lower()` must still return the
    // uniform DDL rejection, never leak the inner-query error.
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse("CREATE TABLE t AS (SELECT undefined_fn(a) FROM foo)")
        .expect("Expect successful parse");
    let planner = LogicalPlanner::new(&catalog);
    let errs = planner
        .lower(&parsed)
        .expect_err("legacy lower() must reject CTAS")
        .errors;
    // Uniform DDL error — NOT the inner UnsupportedFunction("undefined_fn") error.
    assert_matches!(
        errs.as_slice(),
        [AstTransformError::NotYetImplemented(msg)] if msg == "DDL statement lowering"
    );
}

#[test]
fn test_legacy_lower_rejects_plain_create_table() {
    // The no-AS form (`CreateTable`, as_query: None) must also be rejected by the
    // legacy `lower` shim with the same uniform DDL error — covering the
    // CreateTable branch of the shim, not just CTAS.
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse("CREATE TABLE t")
        .expect("Expect successful parse");
    let planner = LogicalPlanner::new(&catalog);
    let errs = planner
        .lower(&parsed)
        .expect_err("legacy lower() must reject plain CREATE TABLE")
        .errors;
    assert_matches!(
        errs.as_slice(),
        [AstTransformError::NotYetImplemented(msg)] if msg == "DDL statement lowering"
    );
}

#[test]
fn test_insert_lowers_to_insert_into() {
    use partiql_logical::{BindingsOp, LogicalStatement};
    use partiql_value::BindingsName;

    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse("INSERT INTO t SELECT a FROM foo WHERE a > 1")
        .expect("Expect successful parse");
    let planner = LogicalPlanner::new(&catalog);
    let stmt = planner
        .lower_statement(&parsed.statements[0])
        .expect("Expect successful lowering");

    let (table_name, query) = assert_matches!(
        stmt,
        LogicalStatement::InsertInto { table_name, query } => (table_name, query)
    );
    // Target carried verbatim, case-insensitive (bare identifier).
    assert_eq!(table_name, BindingsName::CaseInsensitive("t".into()));
    // Inner plan is the ordinary relational DAG, terminating in Sink.
    assert!(
        query.operator_count() >= 2,
        "expected a non-trivial inner plan"
    );
    assert_matches!(
        query.operators().last(),
        Some(BindingsOp::Sink),
        "inner plan must terminate in Sink"
    );
}

#[test]
fn test_insert_preserves_quoted_target_casing() {
    use partiql_logical::LogicalStatement;
    use partiql_value::BindingsName;

    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse("INSERT INTO \"T\" SELECT a FROM foo")
        .expect("Expect successful parse");
    let planner = LogicalPlanner::new(&catalog);
    let stmt = planner
        .lower_statement(&parsed.statements[0])
        .expect("Expect successful lowering");

    let table_name = assert_matches!(
        stmt,
        LogicalStatement::InsertInto { table_name, .. } => table_name
    );
    // Quoted identifier -> CaseSensitive, value preserved verbatim.
    assert_eq!(table_name, BindingsName::CaseSensitive("T".into()));
}

#[test]
fn test_insert_inner_source_resolves_through_existing_path() {
    use partiql_logical::{self as logical, LogicalStatement};
    use partiql_value::BindingsName;

    let mut catalog = PartiqlCatalog::default();
    let _oid = catalog.add_type_entry(TypeEnvEntry::new("customers", &[], PartiqlShape::Dynamic));
    let catalog = catalog.to_shared_catalog();

    let parsed = partiql_parser::Parser::default()
        .parse("INSERT INTO t SELECT customers.name FROM customers AS c")
        .expect("Expect successful parse");
    let planner = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static);
    let stmt = planner
        .lower_statement(&parsed.statements[0])
        .expect("Expect successful lowering");

    let query = assert_matches!(
        stmt,
        LogicalStatement::InsertInto { query, .. } => query
    );
    // The catalog-registered source lowers to a Scan over a DBRef (not a
    // fallback Global VarRef), proving the wrapped inner query used the normal
    // resolution path — the same assertion the CTAS twin makes.
    let has_dbref_scan = query.operators().iter().any(|op| {
        matches!(
            op,
            BindingsOp::Scan(logical::Scan { expr: ValueExpr::DBRef(db), .. })
                if db.catalog == "default"
                    && db.path == vec![BindingsName::CaseInsensitive("customers".into())]
        )
    });
    assert!(
        has_dbref_scan,
        "inner source `customers` must resolve to a DBRef Scan"
    );
}

#[test]
fn test_legacy_lower_rejects_dml() {
    // Same back-compat contract as the DDL arms: the legacy `lower` shim must
    // reject DML with the uniform error, not silently change its return type.
    // DML is surfaced via `lower_statement`.
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    for statement in [
        "INSERT INTO t SELECT a FROM foo",
        "DELETE FROM t",
        "UPDATE t SET a = 1",
    ] {
        let parsed = partiql_parser::Parser::default()
            .parse(statement)
            .expect("Expect successful parse");
        let planner = LogicalPlanner::new(&catalog);
        let errs = planner
            .lower(&parsed)
            .expect_err("legacy lower() must reject DML")
            .errors;
        assert_matches!(
            errs.as_slice(),
            [AstTransformError::NotYetImplemented(msg)] if msg == "DML statement lowering"
        );
    }
}

/// The statement `sql` as the VM's planner lowers it, with a catalog that has the table `t`.
fn lower_dml(sql: &str) -> std::result::Result<logical::LogicalStatement, String> {
    let mut catalog = PartiqlCatalog::default();
    let _ = catalog.add_type_entry(TypeEnvEntry::new("t", &[], PartiqlShape::Dynamic));
    let catalog = catalog.to_shared_catalog();
    let parsed = partiql_parser::Parser::default().parse(sql).expect("parse");
    LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static)
        .lower_statement(&parsed.statements[0])
        .map_err(|e| e.errors[0].to_string())
}

#[test]
fn test_delete_reads_the_positions_of_its_rows() {
    let statement = lower_dml("DELETE FROM T AS x WHERE x.a > 1").expect("lower");
    let logical::LogicalStatement::Delete { table_name, query } = statement else {
        panic!("{statement:?}");
    };
    assert_eq!(table_name, BindingsName::CaseInsensitive("T".into()));
    let [BindingsOp::Scan(scan), BindingsOp::Filter(_), BindingsOp::ProjectValue(value), BindingsOp::Sink] =
        query.operators().as_slice()
    else {
        panic!("{query:?}");
    };
    assert_eq!(scan.as_key, "x");
    assert_eq!(scan.at_key.as_deref(), Some(logical::ROW_POSITION));
    assert_matches!(&value.expr, ValueExpr::VarRef(BindingsName::CaseSensitive(name), VarRefType::Local)
        if name == logical::ROW_POSITION);
}

#[test]
fn test_update_reads_the_positions_and_the_values() {
    let sql = "UPDATE t SET a = b, \"C\".d['E'][2].f = MISSING";
    let statement = lower_dml(sql).expect("lower");
    let logical::LogicalStatement::Update { targets, query, .. } = statement else {
        panic!("{statement:?}");
    };
    let targets: Vec<String> = targets.iter().map(|t| t.to_string()).collect();
    assert_eq!(targets, ["a", r#""C".d."E"[2].f"#]);
    let columns: Vec<&str> = project_exprs(&query)
        .iter()
        .map(|(n, _)| n.as_str())
        .collect();
    assert_eq!(columns, ["0", "1", "2"]);
    // An unqualified name is an attribute of the row
    assert_eq!(project_exprs(&query)[1].1, attr("t", "b"));
}

/// A FROM item without a name gets none that the statement has, here `_1`.
#[test]
fn generated_names_in_an_update_and_a_delete() {
    for sql in [
        "DELETE FROM t WHERE a = (SELECT _1 FROM << {'_1': 1} >>)",
        "UPDATE t SET a = (SELECT _1 FROM << {'_1': 1} >>)",
        "UPDATE t AS _1 SET a = (SELECT VALUE COUNT(*) FROM << 1 >>)",
    ] {
        let statement = format!("{:?}", lower_dml(sql).expect("lower"));
        assert!(statement.contains(r#"as_key: "_2""#), "{sql}: {statement}");
    }
}

#[test]
fn test_update_targets_may_not_overlap() {
    for (targets, overlap) in [
        ("a = 1, a = 2", true),
        ("a = 1, A = 2", true),
        ("a = 1, \"A\" = 2", true),
        ("\"a\" = 1, \"A\" = 2", false),
        ("a = 1, a.b = 2", true),
        ("a[1].b = 1, a[1] = 2", true),
        ("a[1] = 1, a[2] = 2", false),
        ("a.b = 1, a.c = 2, b.b = 3", false),
        ("a.b = 1, a['B'] = 2", true),
        ("\"Stra\u{df}e\" = 1, STRASSE = 2", true),
    ] {
        let lowered = lower_dml(&format!("UPDATE t SET {targets}"));
        match overlap {
            true => assert!(lowered.unwrap_err().contains("overlap"), "{targets}"),
            false => assert!(lowered.is_ok(), "{targets}: {lowered:?}"),
        }
    }
}

#[test]
fn test_update_has_a_limit_of_assignments() {
    let update = |n: usize| {
        let assignments: Vec<String> = (0..n).map(|i| format!("a{i} = 1")).collect();
        lower_dml(&format!("UPDATE t SET {}", assignments.join(", ")))
    };
    assert!(update(1023).is_ok());
    let error = update(1024).expect_err("too many");
    assert!(
        error.contains("SET has 1024 assignments, more than 1023"),
        "{error}"
    );
}

#[test]
fn test_drop_table_is_restrict() {
    for (sql, if_exists) in [
        ("DROP TABLE t", false),
        ("DROP TABLE t RESTRICT", false),
        ("DROP TABLE IF EXISTS t", true),
    ] {
        let expected = logical::LogicalStatement::DropTable {
            table_name: BindingsName::CaseInsensitive("t".into()),
            if_exists,
        };
        assert_eq!(lower_dml(sql), Ok(expected), "{sql}");
    }
    let error = lower_dml("DROP TABLE t CASCADE").expect_err("CASCADE");
    assert!(
        error.contains("Not yet implemented: DROP TABLE ... CASCADE"),
        "{error}"
    );
}

#[test]
fn test_dml_forms_that_are_refused() {
    for (sql, error) in [
        (
            "DELETE FROM s.t",
            "DELETE target other than a bare table name",
        ),
        (
            "UPDATE s.t SET a = 1",
            "UPDATE target other than a bare table name",
        ),
        (
            "DELETE FROM t WHERE COUNT(*) > 1",
            "the aggregate \"COUNT\" is not allowed in WHERE",
        ),
        (
            "UPDATE t SET a = MAX(b)",
            "the aggregate \"MAX\" is not allowed in the SET of an UPDATE",
        ),
    ] {
        let message = lower_dml(sql).expect_err(sql);
        assert!(message.contains(error), "{sql}: {message}");
    }
    lower_dml("UPDATE t SET a = (SELECT MAX(x.b) AS m FROM t AS x)").expect("in a subquery");
}

#[test]
fn test_legacy_lower_short_circuits_dml_before_inner_query() {
    // The shim must reject DML at the front door, BEFORE lowering the inner
    // query. The INSERT source references an undefined function that would
    // itself error, but `lower()` must still return the uniform DML rejection.
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse("INSERT INTO t SELECT undefined_fn(a) FROM foo")
        .expect("Expect successful parse");
    let planner = LogicalPlanner::new(&catalog);
    let errs = planner
        .lower(&parsed)
        .expect_err("legacy lower() must reject INSERT")
        .errors;
    assert_matches!(
        errs.as_slice(),
        [AstTransformError::NotYetImplemented(msg)] if msg == "DML statement lowering"
    );
}

// --- Static resolution of FROM aliases, lateral items and unqualified names ---

fn lower_static(
    statement: &str,
) -> std::result::Result<LogicalPlan<BindingsOp>, AstTransformationError> {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse(statement)
        .expect("Expect successful parse");
    LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static).lower(&parsed)
}

fn scan_expr<'p>(plan: &'p LogicalPlan<BindingsOp>, as_key: &str) -> &'p ValueExpr {
    plan.operators()
        .iter()
        .find_map(|op| match op {
            BindingsOp::Scan(logical::Scan {
                expr, as_key: k, ..
            }) if k == as_key => Some(expr),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no scan `{as_key}` in {plan:?}"))
}

fn project_exprs(plan: &LogicalPlan<BindingsOp>) -> &[(String, ValueExpr)] {
    plan.operators()
        .iter()
        .find_map(|op| match op {
            Project(logical::Project { exprs }) => Some(exprs.as_slice()),
            _ => None,
        })
        .expect("project")
}

fn global(name: &str) -> ValueExpr {
    ValueExpr::VarRef(
        BindingsName::CaseInsensitive(name.to_string().into()),
        VarRefType::Global,
    )
}

fn attr(var: &str, key: &str) -> ValueExpr {
    ValueExpr::Path(
        Box::new(ValueExpr::VarRef(
            BindingsName::CaseInsensitive(var.to_string().into()),
            VarRefType::Local,
        )),
        vec![PathComponent::Key(BindingsName::CaseInsensitive(
            key.to_string().into(),
        ))],
    )
}

#[test]
fn test_static_from_alias_does_not_capture_its_own_source() {
    // `example` used to lower to `e.example`.
    let plan = lower_static("SELECT e.a FROM example e").expect("lower");
    assert_eq!(scan_expr(&plan, "e"), &global("example"));
    assert_eq!(project_exprs(&plan), &[("a".to_string(), attr("e", "a"))]);
}

#[test]
fn test_static_unqualified_name_is_attribute_of_single_binding() {
    let plan = lower_static("SELECT a FROM example AS e WHERE b > 1").expect("lower");
    assert_eq!(project_exprs(&plan), &[("a".to_string(), attr("e", "a"))]);
}

#[test]
fn test_static_from_source_ignores_group_by_keys() {
    // `example` used to lower to `c.example` (GROUP BY key registered on all ancestors).
    let plan = lower_static("SELECT c, COUNT(*) AS n FROM example e GROUP BY e.c").expect("lower");
    assert_eq!(scan_expr(&plan, "e"), &global("example"));
}

#[test]
fn test_static_lateral_from_item_sees_preceding_binding() {
    let plan = lower_static("SELECT n.x FROM table1 t1, t1.nodes n").expect("lower");
    assert_eq!(scan_expr(&plan, "t1"), &global("table1"));
    assert_eq!(scan_expr(&plan, "n"), &attr("t1", "nodes"));
}

#[test]
fn test_static_unqualified_from_source_is_global_not_lateral_attribute() {
    // `FROM t1, t2` is a join of two tables, not `t1.t2`.
    let plan = lower_static("SELECT u.x FROM table1 t, table2 u").expect("lower");
    assert_eq!(scan_expr(&plan, "u"), &global("table2"));
}

#[test]
fn test_static_unqualified_name_with_two_bindings_is_ambiguous() {
    let err = lower_static("SELECT x FROM table1 t1, t1.nodes n").expect_err("ambiguous");
    assert_matches!(
        err.errors.as_slice(),
        [AstTransformError::AmbiguousReference { name, candidates }]
            if name == "x" && candidates == &["t1".to_string(), "n".to_string()]
    );
}

#[test]
fn test_static_subquery_from_items_do_not_leak_into_outer_query() {
    let plan = lower_static("SELECT a FROM example e WHERE EXISTS (SELECT 1 FROM table1 t)")
        .expect("lower");
    assert_eq!(project_exprs(&plan), &[("a".to_string(), attr("e", "a"))]);
}

#[test]
fn test_static_subquery_group_by_alias_does_not_leak_into_outer_query() {
    let plan = lower_static(
        "SELECT k FROM example x WHERE EXISTS (SELECT 1 FROM table1 y GROUP BY y.k AS k)",
    )
    .expect("lower");
    assert_eq!(project_exprs(&plan), &[("k".to_string(), attr("x", "k"))]);
}

fn subquery_scan_project_exprs<'p>(
    plan: &'p LogicalPlan<BindingsOp>,
    as_key: &str,
) -> &'p [(String, ValueExpr)] {
    match scan_expr(plan, as_key) {
        ValueExpr::SubQueryExpr(sq) => project_exprs(&sq.plan),
        other => panic!("scan `{as_key}` is not a subquery: {other:?}"),
    }
}

#[test]
fn test_static_subquery_in_from_source_does_not_see_later_from_items() {
    // `t` inside `s` is not the later outer item `t` (unavailable when `s` is evaluated)
    // but an attribute of the subquery's own binding `q`.
    let plan =
        lower_static("SELECT s.x FROM (SELECT t.x AS x FROM <<{'x':1}>> q) s, <<{'x':2}>> t")
            .expect("lower");
    let t_x = ValueExpr::Path(
        Box::new(attr("q", "t")),
        vec![PathComponent::Key(BindingsName::CaseInsensitive(
            "x".into(),
        ))],
    );
    assert_eq!(
        subquery_scan_project_exprs(&plan, "s"),
        &[("x".to_string(), t_x)]
    );
}

#[test]
fn test_static_subquery_in_from_source_sees_preceding_from_items() {
    let plan =
        lower_static("SELECT s.y FROM table1 a, (SELECT a.x AS y FROM <<1>> q) s").expect("lower");
    assert_eq!(
        subquery_scan_project_exprs(&plan, "s"),
        &[("y".to_string(), attr("a", "x"))]
    );
}

#[test]
fn test_static_from_less_lateral_subquery_sees_implicit_attribute() {
    // The FROM-source rule (unmatched name is a global) applies to the FROM source
    // itself, not to a query nested in it: `x` is `a.x`.
    let plan = lower_static("SELECT s.y FROM <<{'x':1}>> a, (SELECT x AS y) s").expect("lower");
    assert_eq!(
        subquery_scan_project_exprs(&plan, "s"),
        &[("y".to_string(), attr("a", "x"))]
    );
}

#[test]
fn test_static_graph_pattern_predicate_sees_pattern_binding() {
    let plan = lower_static("SELECT x.n FROM (g MATCH (n WHERE n.a = 1)) AS x").expect("lower");
    let plan = format!("{plan:?}");
    assert!(
        plan.contains(
            r#"Path(VarRef(CaseInsensitive("n"), GraphElement), [Key(CaseInsensitive("a"))])"#
        ),
        "{plan}"
    );
}

// In the (g MATCH ...) form, a WHERE marks the property reads of the variables that its own pattern
// declares and that bind one element there. The other references stay names, since an engine may
// test a WHERE in place that reads only its own elements.
#[test]
fn match_form_marks_the_reads_of_its_own_elements() {
    for resolution in [VarRefResolution::Static, VarRefResolution::Dynamic] {
        let catalog = PartiqlCatalog::default().to_shared_catalog();
        let elements = |pattern: &str| {
            let query = format!("SELECT * FROM (g MATCH {pattern})");
            let parsed = partiql_parser::Parser::default()
                .parse(&query)
                .expect("parse");
            let plan = LogicalPlanner::with_var_resolution(&catalog, resolution)
                .lower(&parsed)
                .expect("lower");
            format!("{plan:?}").matches("GraphElement)").count()
        };
        for (pattern, marked) in [
            ("(a WHERE a.x = 1)", 1),
            ("(a WHERE A.x = 1 AND a['y'] > 2)", 2),
            ("(a) -[e WHERE e.x = 1]-> (b)", 1),
            ("(a) (-[e WHERE e.x = 1]-> ()){1,3} (b)", 1),
            ("(a) -> (b WHERE a.x = 1)", 0),
            ("(a) -> (b WHERE a.x = b.x)", 1),
            ("(a) -> (WHERE a.x = 1)", 0),
            // The whole payload, and a read inside a subquery
            ("(a WHERE a = 1)", 0),
            (
                "(a WHERE EXISTS (SELECT 1 FROM <<1>> AS t WHERE a.x = t))",
                0,
            ),
            // A read inside another graph match, which has names of its own
            ("(a WHERE EXISTS((g MATCH (b WHERE a.x = 1))))", 0),
            (
                "(a WHERE EXISTS((g MATCH (b WHERE b.x = 1))) AND a.x = 1)",
                2,
            ),
            // A variable declared twice
            ("(a WHERE a.x = 1) -> (a)", 1),
            // A name that two variables have
            (r#"("A") -> ("a" WHERE a.x = 1)"#, 0),
            // The WHERE of a path or of the graph pattern
            ("(a) -> (b) WHERE a.x = 1", 1),
            ("(a) -> (b), (b) -> (c) WHERE a.x = c.x AND b = 1", 2),
            ("((a) -> (b) WHERE a.x = b.x AND c.x = 1) -> (c)", 2),
            // `e` binds a list outside its quantifier
            ("(a) (-[e]-> (b) WHERE e.x = b.x){1,3} (c)", 2),
            ("(a) -[e]->{1,3} (c) WHERE e.x = a.x", 1),
            (
                "(a) -> (b) WHERE EXISTS((g MATCH (c) -> (a) WHERE a.x = b.x))",
                1,
            ),
        ] {
            assert_eq!(elements(pattern), marked, "{pattern}");
        }
    }
}

#[test]
fn test_static_nested_group_by_key_is_attribute_of_its_own_query() {
    // The GROUP BY key sees the outer `o` too, but `x` belongs to the inner query's
    // single FROM binding `i` -- not ambiguous.
    let plan = lower_static(
        "SELECT * FROM outer_table o WHERE EXISTS (SELECT COUNT(*) FROM inner_table i GROUP BY x)",
    )
    .expect("lower");
    let group_by = format!("{plan:?}");
    assert!(
        group_by.contains(r#"exprs: {"x": Path(VarRef(CaseInsensitive("i"), Local), [Key(CaseInsensitive("x"))])}"#),
        "{group_by}"
    );
}

#[test]
fn test_static_local_binding_shadows_global_outside_from() {
    // `t` is both a catalog table and the alias of `orders`: in FROM the table is used,
    // elsewhere the local binding wins.
    let mut catalog = PartiqlCatalog::default();
    for name in ["t", "orders"] {
        let _oid = catalog.add_type_entry(TypeEnvEntry::new(name, &[], PartiqlShape::Dynamic));
    }
    let catalog = catalog.to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse("SELECT t.a FROM orders AS t")
        .expect("Expect successful parse");
    let plan = LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static)
        .lower(&parsed)
        .expect("lower");
    assert_matches!(scan_expr(&plan, "t"), ValueExpr::DBRef(db)
        if db.path == vec![BindingsName::CaseInsensitive("orders".into())]);
    assert_eq!(project_exprs(&plan), &[("a".to_string(), attr("t", "a"))]);
}

#[test]
fn test_static_at_names_the_binding_in_from() {
    // In a FROM source `a` is the catalog table `a` before the binding `a`; `@a` (and
    // `@"a"`) the binding.
    let mut catalog = PartiqlCatalog::default();
    let _oid = catalog.add_type_entry(TypeEnvEntry::new("a", &[], PartiqlShape::Dynamic));
    let catalog = catalog.to_shared_catalog();
    let lower = |statement: &str| {
        let parsed = partiql_parser::Parser::default()
            .parse(statement)
            .expect("Expect successful parse");
        LogicalPlanner::with_var_resolution(&catalog, VarRefResolution::Static)
            .lower(&parsed)
            .expect("lower")
    };
    let path_base = |plan: &LogicalPlan<BindingsOp>| match scan_expr(plan, "v") {
        ValueExpr::Path(base, _) => (**base).clone(),
        other => panic!("not a path: {other:?}"),
    };

    let plan = lower("SELECT VALUE v FROM a, a.arr AS v");
    assert_matches!(&path_base(&plan), ValueExpr::DBRef(db)
        if db.path == vec![BindingsName::CaseInsensitive("a".into())]);
    let plan = lower("SELECT VALUE v FROM a, @a.arr AS v");
    assert_eq!(
        path_base(&plan),
        ValueExpr::VarRef(BindingsName::CaseInsensitive("a".into()), VarRefType::Local)
    );
    let plan = lower(r#"SELECT VALUE v FROM a, @"a".arr AS v"#);
    assert_eq!(
        path_base(&plan),
        ValueExpr::VarRef(BindingsName::CaseSensitive("a".into()), VarRefType::Local)
    );
}

#[test]
fn test_static_from_infers_alias_from_table_name_or_last_path_step() {
    let mut catalog = PartiqlCatalog::default();
    let _oid = catalog.add_type_entry(TypeEnvEntry::new("onek", &[], PartiqlShape::Dynamic));
    let with_catalog = catalog.to_shared_catalog();
    let without_catalog = PartiqlCatalog::default().to_shared_catalog();
    for catalog in [&with_catalog, &without_catalog] {
        let lower = |statement: &str| {
            let parsed = partiql_parser::Parser::default()
                .parse(statement)
                .expect("Expect successful parse");
            LogicalPlanner::with_var_resolution(catalog, VarRefResolution::Static)
                .lower(&parsed)
                .expect("lower")
        };

        // `FROM onek` binds `onek` (not a generated `_1`), whether or not the catalog
        // knows the table.
        let plan = lower("SELECT onek.x FROM onek WHERE onek.x > 1");
        scan_expr(&plan, "onek");
        assert_eq!(
            project_exprs(&plan),
            &[("x".to_string(), attr("onek", "x"))]
        );

        // A path source binds its last step.
        let plan = lower("SELECT unique1.y FROM onek.unique1");
        scan_expr(&plan, "unique1");
        assert_eq!(
            project_exprs(&plan),
            &[("y".to_string(), attr("unique1", "y"))]
        );
    }
}

fn join_right_scan(plan: &LogicalPlan<BindingsOp>) -> &ValueExpr {
    let join = plan
        .operators()
        .iter()
        .find_map(|op| match op {
            BindingsOp::Join(join) => Some(join),
            _ => None,
        })
        .expect("join");
    match join.right.as_ref() {
        BindingsOp::Scan(scan) => &scan.expr,
        other => panic!("right side is not a scan: {other:?}"),
    }
}

#[test]
fn test_static_inner_left_and_cross_joins_are_lateral() {
    for join in ["JOIN", "INNER JOIN", "LEFT JOIN", "CROSS JOIN"] {
        let on = if join == "CROSS JOIN" { "" } else { " ON true" };
        let plan = lower_static(&format!("SELECT n.x FROM t1 AS a {join} a.nodes AS n{on}"))
            .expect("lower");
        assert_eq!(join_right_scan(&plan), &attr("a", "nodes"), "{join}");
    }
}

#[test]
fn test_static_right_and_full_joins_are_not_lateral() {
    // The right side does not see `a`, so `a.nodes` is a path on the global `a`.
    for join in ["RIGHT JOIN", "FULL JOIN"] {
        let plan = lower_static(&format!(
            "SELECT n.x FROM t1 AS a {join} a.nodes AS n ON true"
        ))
        .expect("lower");
        let expected = ValueExpr::Path(
            Box::new(global("a")),
            vec![PathComponent::Key(BindingsName::CaseInsensitive(
                "nodes".into(),
            ))],
        );
        assert_eq!(join_right_scan(&plan), &expected, "{join}");
    }
}

#[test]
fn test_select_item_equal_to_group_key_reads_the_key() {
    // `e.c` is the GROUP BY key `c`, so the projection reads `c`, whatever its own alias.
    let plan = lower_static("SELECT e.c AS k FROM example AS e GROUP BY e.c").expect("lower");
    assert_eq!(
        project_exprs(&plan),
        &[(
            "k".to_string(),
            ValueExpr::VarRef(BindingsName::CaseSensitive("c".into()), VarRefType::Local)
        )]
    );
}

#[test]
fn test_static_order_by_sees_select_aliases() {
    let plan = lower_static("SELECT e.a AS x FROM example AS e ORDER BY x").expect("lower");
    let order_by = plan
        .operators()
        .iter()
        .find_map(|op| match op {
            BindingsOp::OrderBy(order_by) => Some(order_by),
            _ => None,
        })
        .expect("order by");
    assert_eq!(order_by.specs[0].expr, attr("e", "a"));
}

#[test]
fn test_dynamic_outer_query_bindings_are_globals_in_a_subquery() {
    // The evaluator binds an enclosing query's variables as globals of the subquery. FROM reads a
    // table of the name before one.
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse("SELECT o.a FROM outer_t AS o WHERE EXISTS (SELECT i.b FROM o.items AS i)")
        .expect("Expect successful parse");
    let plan = LogicalPlanner::new(&catalog).lower(&parsed).expect("lower");
    let plan = format!("{plan:?}");
    assert!(
        plan.contains(r#"Scan(Scan { expr: Path(DynamicLookup([DBRef(DBRef { catalog: "default", path: [CaseInsensitive("o")] }), VarRef(CaseInsensitive("o"), Global)]), [Key(CaseInsensitive("items"))]), as_key: "i""#),
        "{plan}"
    );
}

#[test]
fn test_dynamic_from_looks_for_a_table_first_only_for_an_enclosing_name() {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    for (sql, table_first) in [
        ("SELECT (SELECT i.b FROM g AS i) AS x FROM t AS g", true),
        (
            "SELECT (SELECT i.b FROM \"G\" AS i) AS x FROM t AS g",
            false,
        ),
        // Two levels up
        (
            "SELECT (SELECT (SELECT i.b FROM g AS i) AS y FROM u AS h) AS x FROM t AS g",
            true,
        ),
        // The enclosing query does not bind the name
        ("SELECT (SELECT i.b FROM g AS i) AS x FROM t AS o", false),
        // A variable of the same FROM
        (
            "SELECT o.b FROM <<{'items': []}>> AS g, g.items AS o",
            false,
        ),
        ("SELECT (SELECT i.b FROM @g AS i) AS x FROM t AS g", false),
        // In a graph pattern, whose scope is part of its query level
        (
            "SELECT r.a FROM t AS g, GRAPH_TABLE (gr MATCH (x WHERE EXISTS (SELECT i.b FROM g AS i)) \
             COLUMNS (x.a AS a)) AS r",
            true,
        ),
        (
            "SELECT r.a FROM GRAPH_TABLE (gr MATCH (x WHERE EXISTS (SELECT i.b FROM g AS i)) \
             COLUMNS (x.a AS a)) AS r",
            false,
        ),
    ] {
        let parsed = partiql_parser::Parser::default().parse(sql).expect(sql);
        let plan = LogicalPlanner::new(&catalog).lower(&parsed).expect(sql);
        assert_eq!(format!("{plan:?}").contains("DBRef"), table_first, "{sql}");
    }
}

#[test]
fn test_unnamed_select_items_are_named_in_order() {
    let plan = lower_static("SELECT e.a, e.b + 1, 2 FROM example AS e").expect("lower");
    let names: Vec<&str> = project_exprs(&plan)
        .iter()
        .map(|(n, _)| n.as_str())
        .collect();
    assert_eq!(names, ["a", "_1", "_2"]);
}

#[test]
fn test_static_order_by_binding_shadows_select_alias() {
    let plan = lower_static("SELECT a.x AS a FROM t AS a ORDER BY a.y").expect("lower");
    let order_by = plan
        .operators()
        .iter()
        .find_map(|op| match op {
            BindingsOp::OrderBy(order_by) => Some(order_by),
            _ => None,
        })
        .expect("order by");
    assert_eq!(order_by.specs[0].expr, attr("a", "y"));
}

#[test]
fn test_static_quoted_name_matches_exactly() {
    // `"e"` is the binding `e`; `"E"` is not, so it is an attribute of `e`.
    let plan = lower_static("SELECT \"E\".a AS x, \"e\".b AS y FROM t AS e").expect("lower");
    let key = |k: &str| PathComponent::Key(BindingsName::CaseInsensitive(k.to_string().into()));
    let e_quoted = ValueExpr::VarRef(BindingsName::CaseSensitive("e".into()), VarRefType::Local);
    let e_dot_quoted_e = ValueExpr::Path(
        Box::new(ValueExpr::VarRef(
            BindingsName::CaseInsensitive("e".into()),
            VarRefType::Local,
        )),
        vec![PathComponent::Key(BindingsName::CaseSensitive("E".into()))],
    );
    assert_eq!(
        project_exprs(&plan),
        &[
            (
                "x".to_string(),
                ValueExpr::Path(Box::new(e_dot_quoted_e), vec![key("a")])
            ),
            (
                "y".to_string(),
                ValueExpr::Path(Box::new(e_quoted), vec![key("b")])
            )
        ]
    );
}

#[test]
fn test_static_set_op_order_by_reads_the_set_result() {
    let plan = lower_static("(SELECT a FROM t UNION SELECT a FROM u) ORDER BY a").expect("lower");
    assert_matches!(scan_expr(&plan, "$__set"), ValueExpr::SubQueryExpr(_));
    let order_by = plan
        .operators()
        .iter()
        .find_map(|op| match op {
            BindingsOp::OrderBy(order_by) => Some(order_by),
            _ => None,
        })
        .expect("order by");
    assert_eq!(order_by.specs[0].expr, attr("$__set", "a"));
}

#[test]
fn test_aggregate_arguments_resolve_before_group_by() {
    // `c` is also the GROUP BY key, but each aggregate reads the input row's `e.c`, whether
    // it is in SELECT, HAVING or ORDER BY.
    let plan = lower_static(
        "SELECT c, SUM(c) AS s FROM t AS e GROUP BY c HAVING MAX(c) > 1 ORDER BY MIN(c)",
    )
    .expect("lower");
    let group_by = plan
        .operators()
        .iter()
        .find_map(|op| match op {
            BindingsOp::GroupBy(group_by) => Some(group_by),
            _ => None,
        })
        .expect("group by");
    assert_eq!(group_by.aggregate_exprs.len(), 3);
    for agg in &group_by.aggregate_exprs {
        assert_eq!(agg.expr, attr("e", "c"), "{agg:?}");
    }
}

#[test]
fn test_an_aggregate_outside_select_having_and_order_by_is_an_error() {
    for (query, aggregate, place) in [
        ("SELECT t.a FROM t WHERE sum(t.b) = 1", "sum", "WHERE"),
        ("SELECT t.a FROM t JOIN u ON SUM(t.b) = u.b", "SUM", "ON"),
        ("SELECT 1 AS x FROM t GROUP BY SUM(t.b)", "SUM", "GROUP BY"),
        (
            "SELECT SUM(MAX(t.b)) FROM t",
            "MAX",
            "the argument of another aggregate",
        ),
        ("SELECT t.a FROM t LIMIT SUM(1)", "SUM", "LIMIT or OFFSET"),
        ("SELECT x FROM SUM(1) AS x", "SUM", "FROM"),
        ("SUM(1)", "SUM", "an expression outside a SELECT query"),
        (
            "SELECT t.a FROM t UNION SELECT u.a FROM u ORDER BY SUM(a)",
            "SUM",
            "the ORDER BY of a query that is not a SELECT",
        ),
        (
            "SELECT t.a FROM t UNION SELECT u.a FROM u LIMIT SUM(1)",
            "SUM",
            "LIMIT or OFFSET",
        ),
        (
            "SELECT t.a FROM t WHERE t.b IN (SELECT u.b FROM u WHERE SUM(u.b) = 1)",
            "SUM",
            "WHERE",
        ),
        (
            "SELECT t.a FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.b = SUM(t.b))",
            "SUM",
            "WHERE",
        ),
        (
            "SELECT t.a FROM t GROUP BY t.a HAVING MAX((SELECT u.b FROM u WHERE SUM(u.b) = 1)) = 1",
            "SUM",
            "WHERE",
        ),
        // SQL allows this one
        (
            "SELECT t.a FROM t GROUP BY t.a HAVING EXISTS (SELECT u.b FROM u WHERE u.b = SUM(t.b))",
            "SUM",
            "the WHERE of a subquery, and one over the outer query is not supported there",
        ),
    ] {
        let errors = lower_static(query).expect_err(query).errors;
        let texts: Vec<_> = errors.iter().map(ToString::to_string).collect();
        let expected = format!("the aggregate \"{aggregate}\" is not allowed in {place}");
        assert_eq!(texts, [expected], "{query}");
    }
    for query in [
        "SELECT t.a FROM t WHERE t.b = (SELECT MAX(u.b) FROM u WHERE u.a = t.a)",
        "SELECT t.a FROM t JOIN u ON t.b = (SELECT MAX(v.b) FROM v)",
        "SELECT t.a, SUM(t.b) FROM t GROUP BY t.a HAVING MAX(t.b) > 2 ORDER BY MIN(t.b)",
        "SELECT t.a FROM t WHERE COLL_SUM(<<1, 2>>) = 3",
    ] {
        lower_static(query).expect(query);
    }
}

#[test]
fn test_aggregate_without_group_by_has_no_keys() {
    // No keys: the whole input is one group, even when it is empty
    let plan = lower_static("SELECT COUNT(*) AS c, SUM(e.a) AS s FROM t AS e").expect("lower");
    let group_by = plan
        .operators()
        .iter()
        .find_map(|op| match op {
            BindingsOp::GroupBy(group_by) => Some(group_by),
            _ => None,
        })
        .expect("group by");
    assert!(group_by.exprs.is_empty(), "{:?}", group_by.exprs);
    assert_eq!(group_by.aggregate_exprs.len(), 2);
}

/// The expression of a single-expression query (`SELECT VALUE`-less statement).
fn lower_expr_query(statement: &str) -> std::result::Result<ValueExpr, Vec<AstTransformError>> {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse(statement)
        .expect("Expect successful parse");
    let plan = LogicalPlanner::new(&catalog)
        .lower(&parsed)
        .map_err(|e| e.errors)?;
    Ok(plan
        .operators()
        .iter()
        .find_map(|op| match op {
            BindingsOp::ExprQuery(q) => Some(q.expr.clone()),
            _ => None,
        })
        .expect("an expression query"))
}

// OVERLAPS lowers to an `OverlapsExpr` of its two periods, each lowered as a whole value.
#[test]
fn overlaps_lowers_to_an_overlaps_expression() {
    use partiql_logical::{Lit, OverlapsExpr};
    let expr = lower_expr_query("(1, 2) OVERLAPS [3, 4]").expect("lower");
    let pair = |a, b| {
        Box::new(ValueExpr::Lit(Box::new(Lit::List(vec![
            Lit::Int64(a),
            Lit::Int64(b),
        ]))))
    };
    assert_eq!(
        expr,
        ValueExpr::OverlapsExpr(OverlapsExpr::new(pair(1, 2), pair(3, 4)))
    );

    // An operand that does not lower is reported.
    let errs = lower_expr_query("(1, INTERVAL '100' DAY) OVERLAPS (3, 4)").expect_err("errs");
    assert_matches!(errs.as_slice(), [AstTransformError::Literal { .. }]);
}

// A list or bag of literals, some with a sign, is a literal. The negation of the smallest integer has no value.
#[test]
fn a_list_of_signed_numbers_is_a_literal() {
    use partiql_logical::Lit;
    let list = |text: &str| match &lower_expr_query(text).expect("lower") {
        ValueExpr::Lit(lit) => match &**lit {
            Lit::List(elements) | Lit::Bag(elements) => Some(elements.clone()),
            lit => panic!("{lit:?}"),
        },
        ValueExpr::ListExpr(_) | ValueExpr::BagExpr(_) => None,
        expr => panic!("{expr:?}"),
    };
    let numbers = [
        Lit::Int64(-1),
        Lit::Int64(2),
        Lit::Decimal(rust_decimal::Decimal::new(-150, 2)),
        Lit::Int64(i64::MIN),
    ];
    assert_eq!(
        list("[-1, +2, -1.50, -9223372036854775808]").as_deref(),
        Some(numbers.as_slice())
    );
    assert_eq!(
        list("<<[-1], 'a'>>"),
        Some(vec![
            Lit::List(vec![Lit::Int64(-1)]),
            Lit::String("a".into())
        ])
    );
    for expression in ["[1, - -9223372036854775808]", "[-'a']", "[-1, 1 + 1]"] {
        assert_eq!(list(expression), None, "{expression}");
    }
}

// Datetime and interval literals lower to their values; text that is no value is a literal error.
#[test]
fn datetime_and_interval_literals() {
    use partiql_logical::Lit;
    use partiql_value::{DateTime, Interval};
    use std::num::NonZeroU8;
    let lit = |s: &str| match lower_expr_query(s) {
        Ok(expr) => match &expr {
            ValueExpr::Lit(l) => Ok((**l).clone()),
            other => panic!("not a literal: {other:?}"),
        },
        Err(errs) => Err(errs),
    };
    let lit_ok = |s: &str| lit(s).unwrap_or_else(|e| panic!("{s}: {e:?}"));
    assert_eq!(
        lit_ok("DATE '2024-02-29'"),
        (Lit::DateTime(DateTime::from_ymd(2024, NonZeroU8::new(2).unwrap(), 29)))
    );
    // `==` compares the UTC time only; Debug also shows the local time and offset.
    assert_eq!(
        format!("{:?}", lit_ok("TIME WITH TIME ZONE '23:59:59.25+01:00'")),
        format!(
            "{:?}",
            Lit::DateTime(DateTime::from_hms_nano_tz(
                23,
                59,
                59,
                250_000_000,
                Some(1),
                Some(0)
            ))
        )
    );
    assert_eq!(
        lit_ok("TIMESTAMP(3) '2023-01-02 03:04:05'"),
        (Lit::DateTime(DateTime::from_ymdhms_nano_offset_minutes(
            2023,
            NonZeroU8::new(1).unwrap(),
            2,
            3,
            4,
            5,
            0,
            None
        )))
    );
    assert_eq!(
        lit_ok("INTERVAL '-1-2' YEAR TO MONTH"),
        (Lit::Interval(Interval::from_months(-14)))
    );
    assert_eq!(
        lit_ok("INTERVAL '1 02' DAY TO HOUR"),
        (Lit::Interval(Interval::from_nanos(26 * 3_600_000_000_000).unwrap()))
    );
    for bad in [
        "DATE '2023-02-29'",
        "TIME '24:00:00'",
        "TIME WITHOUT TIME ZONE '12:00:00+01:00'",
        "TIMESTAMP '2023-01-02T03:04:05'",
        "DATE(3) '2023-01-01'",
        "INTERVAL '1-2' DAY",
        "INTERVAL '100' DAY",
        "INTERVAL '1 24' DAY TO HOUR",
        "INTERVAL '1' MONTH TO YEAR",
        "INTERVAL '1' YEAR TO DAY",
    ] {
        assert_matches!(
            lit(bad).as_ref().map_err(Vec::as_slice),
            Err([AstTransformError::Literal { .. }]),
            "{bad}"
        );
    }
}

/// The graph matches in a plan's operators and their expressions.
fn graph_matches(plan: &LogicalPlan<BindingsOp>) -> Vec<partiql_logical::GraphMatchExpr> {
    plan.operators()
        .iter()
        .filter_map(|op| match op {
            BindingsOp::Scan(partiql_logical::Scan {
                expr: ValueExpr::GraphMatch(graph_match),
                ..
            }) => Some((**graph_match).clone()),
            _ => None,
        })
        .collect()
}

fn lower_graph_query(query: &str) -> LogicalPlan<BindingsOp> {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse(query)
        .expect("Expect successful parse");
    LogicalPlanner::new(&catalog)
        .lower(&parsed)
        .expect("Expect successful lowering")
}

// GRAPH_TABLE lowers its COLUMNS in order, and each element variable that roots a property
// reference is marked as one. The (g MATCH ...) form keeps its payload rows.
#[test]
fn graph_table_columns() {
    let plan = lower_graph_query(
        "SELECT r.o FROM GRAPH_TABLE (g MATCH (x) -[e]-> (y) COLUMNS (x.owner AS o, e.amount)) AS r",
    );
    let [graph_match] = graph_matches(&plan).try_into().expect("one graph match");
    let partiql_logical::GraphMatchOutput::Columns(columns) = graph_match.output else {
        panic!("COLUMNS output");
    };
    let names: Vec<_> = columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["o", "amount"]);
    assert_matches!(
        &columns[0].expr,
        ValueExpr::Path(root, _) if matches!(
            root.as_ref(),
            ValueExpr::VarRef(BindingsName::CaseInsensitive(name), VarRefType::GraphElement) if name == "x"
        )
    );

    let plan = lower_graph_query("SELECT m.x FROM (g MATCH (x)) AS m");
    let [graph_match] = graph_matches(&plan).try_into().expect("one graph match");
    assert_eq!(
        graph_match.output,
        partiql_logical::GraphMatchOutput::Payloads
    );
}

// Element functions lower to the declared variables by index, in declaration order; IS NOT
// LABELED is a NOT around IS LABELED, and `%` is AnyLabel.
#[test]
fn graph_element_calls() {
    use partiql_logical::graph::LabelFilter;
    use partiql_logical::{GraphElementArg, GraphElementFn, UnaryOp};
    let plan = lower_graph_query(
        "SELECT r.i FROM GRAPH_TABLE (g MATCH (x) -[e]-> (Y) COLUMNS (ELEMENT_ID(e) AS i, \
         SAME(y, X) AS s, x IS NOT LABELED % AS l)) AS r",
    );
    let [graph_match] = graph_matches(&plan).try_into().expect("one graph match");
    assert_eq!(graph_match.variables, vec!["x", "e", "Y"]);
    let partiql_logical::GraphMatchOutput::Columns(columns) = graph_match.output else {
        panic!("COLUMNS output");
    };
    let call = |expr: &ValueExpr| match expr {
        ValueExpr::GraphElementCall(call) => call.as_ref().clone(),
        other => panic!("not an element call: {other:?}"),
    };
    let id = call(&columns[0].expr);
    assert_eq!(id.func, GraphElementFn::ElementId);
    assert_eq!(id.args, vec![GraphElementArg::new("e".into(), 1)]);
    let same = call(&columns[1].expr);
    assert_eq!(
        same.args,
        vec![
            GraphElementArg::new("Y".into(), 2),
            GraphElementArg::new("x".into(), 0)
        ]
    );
    let ValueExpr::UnExpr(UnaryOp::Not, inner) = &columns[2].expr else {
        panic!("NOT");
    };
    assert_eq!(
        call(inner).func,
        GraphElementFn::IsLabeled(LabelFilter::AnyLabel)
    );
}

// --- `IS [NOT] DATE | TIME | TIMESTAMP`, typed datetime literals and `&` ---

/// The plan of `expr`, the one item of a SELECT list.
fn lower_item(expr: &str) -> std::result::Result<ValueExpr, Vec<AstTransformError>> {
    let plan =
        lower_static(&format!("SELECT {expr} AS r FROM <<1>> AS z")).map_err(|e| e.errors)?;
    Ok(project_exprs(&plan)[0].1.clone())
}

fn nyi_message(expr: &str) -> String {
    match lower_item(expr)
        .expect_err("not yet implemented")
        .as_slice()
    {
        [AstTransformError::NotYetImplemented(msg)] => msg.clone(),
        errs => panic!("{expr}: {errs:?}"),
    }
}

#[test]
fn is_datetime_type_lowers_to_a_type_test() {
    for (expr, not, is_type) in [
        ("z IS DATE", false, logical::Type::DateType),
        ("z IS NOT DATE", true, logical::Type::DateType),
        ("z IS TIME", false, logical::Type::TimeType),
        (
            "z IS TIME WITHOUT TIME ZONE",
            false,
            logical::Type::TimeType,
        ),
        ("z IS NOT TIMESTAMP", true, logical::Type::TimestampType),
        (
            "z IS TIMESTAMP WITHOUT TIME ZONE",
            false,
            logical::Type::TimestampType,
        ),
    ] {
        let lowered = lower_item(expr).unwrap_or_else(|e| panic!("{expr}: {e:?}"));
        assert_matches!(
            &lowered,
            ValueExpr::IsTypeExpr(logical::IsTypeExpr { not: n, is_type: t, .. })
                if *n == not && *t == is_type,
            "{expr}"
        );
    }
}

// The reference results do not settle these yet: they have no plan.
#[test]
fn is_zoned_or_precise_datetime_type_is_not_yet_implemented() {
    for (expr, msg) in [
        ("z IS TIME WITH TIME ZONE", "IS TIME WITH TIME ZONE"),
        (
            "z IS NOT TIMESTAMP WITH TIME ZONE",
            "IS TIMESTAMP WITH TIME ZONE",
        ),
        ("z IS TIME (3)", "IS TIME (<precision>)"),
        ("z IS TIMESTAMP (6)", "IS TIMESTAMP (<precision>)"),
        (
            "z IS CHAR",
            "IS <type> for a type other than DATE, TIME or TIMESTAMP",
        ),
        (
            "z IS MAP<INT, INT>",
            "IS <type> for a type other than DATE, TIME or TIMESTAMP",
        ),
    ] {
        assert_eq!(nyi_message(expr), msg, "{expr}");
    }
}

// The forms of an `IS` type that are no datetime type do not parse, so they never reach
// lowering.
#[test]
fn invalid_is_datetime_types_do_not_parse() {
    for statement in [
        "SELECT z IS DATE (3) AS r FROM <<1>> AS z",
        "SELECT z IS TIME (12) AS r FROM <<1>> AS z",
        "SELECT z IS DATE WITH TIME ZONE AS r FROM <<1>> AS z",
    ] {
        assert!(
            partiql_parser::Parser::default().parse(statement).is_err(),
            "{statement}"
        );
    }
}

// Between a TIMESTAMP literal's date and time, one whitespace character of any kind.
#[test]
fn timestamp_literal_separator() {
    use partiql_value::DateTime;
    let nz = |m| std::num::NonZeroU8::new(m).unwrap();
    let value = DateTime::from_ymdhms_nano_offset_minutes(2021, nz(2), 28, 12, 30, 45, 0, None);
    for expr in [
        "TIMESTAMP '2021-02-28 12:30:45'",
        "TIMESTAMP '2021-02-28\t12:30:45'",
    ] {
        assert_eq!(
            lower_item(expr).unwrap_or_else(|e| panic!("{expr}: {e:?}")),
            ValueExpr::Lit(Box::new(logical::Lit::DateTime(value.clone()))),
            "{expr}"
        );
    }
    let errs = lower_item("TIMESTAMP '2021-02-28  12:30:45'").expect_err("two spaces");
    assert_matches!(errs.as_slice(), [AstTransformError::Literal { .. }]);
}

#[test]
fn datetime_literals_lower_to_values() {
    use partiql_value::DateTime;
    let nz = |m| std::num::NonZeroU8::new(m).unwrap();
    for (expr, value) in [
        ("DATE '2021-02-28'", DateTime::from_ymd(2021, nz(2), 28)),
        // a year divisible by 400 is a leap year
        ("DATE '2000-02-29'", DateTime::from_ymd(2000, nz(2), 29)),
        ("TIME '12:30:45'", DateTime::from_hms(12, 30, 45)),
        (
            "TIME WITHOUT TIME ZONE '12:30:45.5'",
            DateTime::from_hms_nano(12, 30, 45, 500_000_000),
        ),
        // An offset makes a value with a time zone, without `WITH TIME ZONE` too
        (
            "TIME '12:30:45+05:00'",
            DateTime::from_hms_nano_tz(12, 30, 45, 0, Some(5), Some(0)),
        ),
        (
            "TIME (3) WITH TIME ZONE '12:30:45.123-01:30'",
            DateTime::from_hms_nano_tz(12, 30, 45, 123_000_000, Some(-1), Some(-30)),
        ),
        (
            "TIMESTAMP '2021-02-28 12:30:45'",
            DateTime::from_ymdhms_nano_offset_minutes(2021, nz(2), 28, 12, 30, 45, 0, None),
        ),
        (
            "TIMESTAMP (3) '2021-02-28 12:30:45.123+05:00'",
            DateTime::from_ymdhms_nano_offset_minutes(
                2021,
                nz(2),
                28,
                12,
                30,
                45,
                123_000_000,
                Some(300),
            ),
        ),
    ] {
        let lowered = lower_item(expr).unwrap_or_else(|e| panic!("{expr}: {e:?}"));
        assert_eq!(
            lowered,
            ValueExpr::Lit(Box::new(logical::Lit::DateTime(value))),
            "{expr}"
        );
    }
}

// Path variables follow the element variables, each with its path pattern; PATH_LENGTH
// lowers to its path variable by index, and the pattern's plan does not change.
#[test]
fn graph_path_variables() {
    use partiql_logical::{GraphElementArg, GraphElementFn, GraphPathVariable};
    let plan = lower_graph_query(
        "SELECT r.n FROM GRAPH_TABLE (g MATCH (x) -[e]-> (y), q = TRAIL (y) -[f]->{1,3} (z) \
         COLUMNS (PATH_LENGTH(Q) AS n, x.a AS a)) AS r",
    );
    let [graph_match] = graph_matches(&plan).try_into().expect("one graph match");
    assert_eq!(graph_match.variables, vec!["x", "e", "y", "f", "z", "q"]);
    assert_eq!(graph_match.paths, vec![GraphPathVariable::new(5, 1)]);
    let partiql_logical::GraphMatchOutput::Columns(columns) = &graph_match.output else {
        panic!("COLUMNS output");
    };
    let ValueExpr::GraphElementCall(call) = &columns[0].expr else {
        panic!("not a graph call: {:?}", columns[0].expr);
    };
    assert_eq!(call.func, GraphElementFn::PathLength);
    assert_eq!(call.args, vec![GraphElementArg::new("q".into(), 5)]);

    let with = lower_graph_query(
        "SELECT r.a FROM GRAPH_TABLE (g MATCH p = TRAIL (x) -[e]->{1,3} (y) COLUMNS (x.a AS a)) AS r",
    );
    let without = lower_graph_query(
        "SELECT r.a FROM GRAPH_TABLE (g MATCH TRAIL (x) -[e]->{1,3} (y) COLUMNS (x.a AS a)) AS r",
    );
    let [with] = graph_matches(&with).try_into().expect("one graph match");
    let [without] = graph_matches(&without).try_into().expect("one graph match");
    assert_eq!(with.pattern, without.pattern);
    assert_eq!(with.paths, vec![GraphPathVariable::new(3, 0)]);
    assert!(without.paths.is_empty());
}

/// The root group of the one path pattern of a query's graph match.
fn root_group(query: &str) -> partiql_logical::graph::PathGroup {
    let plan = lower_graph_query(query);
    let [graph_match] = graph_matches(&plan).try_into().expect("one graph match");
    match graph_match.pattern {
        partiql_logical::graph::PathPatternMatch::Group(group) => group,
        partiql_logical::graph::PathPatternMatch::Graph(g) => match g.patterns.as_slice() {
            [partiql_logical::graph::PathPatternMatch::Group(group)] => group.clone(),
            other => panic!("`{query}` planned as {other:?}"),
        },
        other => panic!("`{query}` planned as {other:?}"),
    }
}

/// The shape of a group: `n` for a node, `e` for an edge, and a nested group in brackets with
/// its quantifier and path mode.
fn group_shape(group: &partiql_logical::graph::PathGroup) -> String {
    use partiql_logical::graph::{PathElement, PathMode};
    let mut shape = String::new();
    for element in &group.elements {
        match element {
            PathElement::Node(_) => shape.push('n'),
            PathElement::Edge(..) => shape.push('e'),
            PathElement::Group(g) => {
                shape.push('[');
                shape.push_str(&group_shape(g));
                shape.push(']');
                if let Some(q) = g.quantifier {
                    match q.upper {
                        Some(u) => shape.push_str(&format!("{{{},{u}}}", q.lower)),
                        None => shape.push_str(&format!("{{{},}}", q.lower)),
                    }
                }
                if g.mode != PathMode::Walk {
                    shape.push_str(&format!("{:?}", g.mode));
                }
            }
            _ => shape.push('?'),
        }
    }
    shape
}

// A quantified edge repeats `(() -[e]-> ())`; a parenthesized path keeps its own mode, WHERE
// and quantifier; a root that starts or ends with a group gets a node there. Paths with no
// quantifier and no inner path mode keep the plan of a single path.
#[test]
fn graph_quantifiers_plan_as_groups() {
    use partiql_logical::graph::{PathMode, PathPatternMatch, ValueFilter};
    let cases = [
        ("(a) -[e]->{1,3} (b)", "n[nen]{1,3}n"),
        ("(a) -[e]->{,3} (b)", "n[nen]{0,3}n"),
        ("(a) -[e]->{2} (b)", "n[nen]{2,2}n"),
        ("TRAIL (a) -[e]->* (b)", "n[nen]{0,}n"),
        ("((a) -[e]-> (b) WHERE e.w > 1){1,2}", "n[nen]{1,2}n"),
        (
            "(a) -[]-> (ACYCLIC (b) -[]->{1,3} (c))",
            "nen[n[nen]{1,3}n]Acyclicn",
        ),
        ("(TRAIL (a) -[e]-> (b)) -[f]-> (c)", "n[nen]Trailnen"),
        (
            "(a) ((b) -[]-> (c) -[]->{1,2} (d)){2}",
            "n[nen[nen]{1,2}n]{2,2}n",
        ),
    ];
    for (pattern, shape) in cases {
        let group = root_group(&format!(
            "SELECT * FROM GRAPH_TABLE (g MATCH {pattern} COLUMNS (1 AS c)) AS r"
        ));
        assert_eq!(group_shape(&group), shape, "`{pattern}`");
        assert!(group.quantifier.is_none());
    }
    let root = root_group("SELECT * FROM (g MATCH TRAIL (a) -[e]->{1,3} (b) WHERE a.x = 1)");
    assert_eq!(root.mode, PathMode::Trail);
    assert!(matches!(root.filter, ValueFilter::Filter(_)));
    let [PathElement::Node(_), PathElement::Group(inner), PathElement::Node(_)] =
        root.elements.as_slice()
    else {
        panic!("{root:?}");
    };
    assert!(matches!(inner.filter, ValueFilter::Always));
    // The binders of a group are listed once each, in the order they first appear.
    let plan = lower_graph_query("SELECT * FROM (g MATCH (a) -[e]->{1,3} (b) -[f]-> (a))");
    let [graph_match] = graph_matches(&plan).try_into().expect("one graph match");
    let named: Vec<&str> = graph_match
        .pattern
        .binders()
        .into_iter()
        .filter(|b| !b.is_anon())
        .map(|b| b.0.as_str())
        .collect();
    assert_eq!(named, vec!["a", "e", "b", "f"]);
    // No quantifier and no inner path mode: a single path, as before.
    let plan = lower_graph_query("SELECT * FROM (g MATCH TRAIL (a) -[e]-> ((b) -[f]-> (c)))");
    let [graph_match] = graph_matches(&plan).try_into().expect("one graph match");
    assert!(matches!(graph_match.pattern, PathPatternMatch::Concat(..)));
}

// Every plan the planner builds passes the check evaluation runs before a search.
#[test]
fn graph_groups_pass_the_search_check() {
    for pattern in [
        "(a) -[e]->{1,3} (b)",
        "TRAIL (a) -[e]->* (b)",
        "(a) (TRAIL (b) -[e]->+ (c))",
        "DIFFERENT EDGES (a) -[e]->* (b)",
        "(x) ((a) -[e]-> (b)){0,2}",
    ] {
        let group = root_group(&format!("SELECT * FROM (g MATCH {pattern})"));
        let different_edges = pattern.starts_with("DIFFERENT");
        assert_eq!(
            group.check(1_000, 256, different_edges),
            Ok(()),
            "`{pattern}`"
        );
    }
}

/// The one graph match of `query`, with a graph pattern of path patterns.
fn graph_pattern(query: &str) -> partiql_logical::graph::GraphPatternMatch {
    let plan = lower_graph_query(query);
    let [graph_match] = graph_matches(&plan).try_into().expect("one graph match");
    match graph_match.pattern {
        partiql_logical::graph::PathPatternMatch::Graph(g) => g,
        other => panic!("`{query}` planned as {other:?}"),
    }
}

// §10.5 SR 2: each search prefix plans as its kind and count, in a graph pattern, with its
// path mode on the root group. ALL is the path mode prefix (G015).
#[test]
fn graph_search_prefixes_plan_as_selective() {
    use partiql_logical::graph::{PathMode, PathPatternMatch, SearchKind, ValueFilter};
    use std::num::NonZeroU32;
    let n = |k: u32| NonZeroU32::new(k).expect("positive");
    let cases = [
        ("ANY", SearchKind::Any, 1, PathMode::Walk),
        ("ANY 3", SearchKind::Any, 3, PathMode::Walk),
        ("ANY SHORTEST", SearchKind::ShortestPaths, 1, PathMode::Walk),
        (
            "ALL SHORTEST",
            SearchKind::ShortestGroups,
            1,
            PathMode::Walk,
        ),
        ("SHORTEST 2", SearchKind::ShortestPaths, 2, PathMode::Walk),
        (
            "SHORTEST 4 GROUP",
            SearchKind::ShortestGroups,
            4,
            PathMode::Walk,
        ),
        (
            "SHORTEST GROUP",
            SearchKind::ShortestGroups,
            1,
            PathMode::Walk,
        ),
        (
            "ANY SHORTEST TRAIL",
            SearchKind::ShortestPaths,
            1,
            PathMode::Trail,
        ),
        ("ANY 2 ACYCLIC", SearchKind::Any, 2, PathMode::Acyclic),
    ];
    for (prefix, kind, count, mode) in cases {
        for pattern in ["(a) -[e]->* (b)", "(a) -[e]-> (b)", "(a)"] {
            let query = format!(
                "SELECT * FROM GRAPH_TABLE (g MATCH {prefix} {pattern} WHERE a.x = 1 COLUMNS (1 AS c)) AS r"
            );
            let g = graph_pattern(&query);
            let [PathPatternMatch::Selective(search, root)] = g.patterns.as_slice() else {
                panic!("`{query}` planned as {:?}", g.patterns);
            };
            assert_eq!((search.kind, search.count), (kind, n(count)), "`{query}`");
            assert_eq!(root.mode, mode, "`{query}`");
            assert!(root.quantifier.is_none());
            // The graph pattern WHERE runs after selection (§4.7.6).
            assert!(matches!(root.filter, ValueFilter::Always), "`{query}`");
            assert!(matches!(g.filter, ValueFilter::Filter(_)), "`{query}`");
            assert_eq!(root.check_selective(1_000, 256), Ok(()), "`{query}`");
        }
    }
    // ALL and ALL TRAIL are the path mode prefixes WALK and TRAIL.
    let plan = |q: &str| {
        let plan = lower_graph_query(q);
        let [graph_match] = graph_matches(&plan).try_into().expect("one graph match");
        graph_match.pattern
    };
    assert_eq!(
        plan("SELECT * FROM (g MATCH ALL TRAIL (a) -[e]->* (b))"),
        plan("SELECT * FROM (g MATCH TRAIL (a) -[e]->* (b))")
    );
    assert_eq!(
        plan("SELECT * FROM (g MATCH ALL (a) -[e]-> (b))"),
        plan("SELECT * FROM (g MATCH (a) -[e]-> (b))")
    );
}

// §10.4 SR 6: KEEP applies its prefix to every path pattern, and each path pattern's own mode
// applies inside it.
#[test]
fn graph_keep_applies_its_prefix() {
    use partiql_logical::graph::{PathMode, PathPatternMatch, SearchKind};
    let g = graph_pattern(
        "SELECT * FROM (g MATCH (a) -[e]->* (b), TRAIL (b) -[f]->* (c) KEEP ANY SHORTEST SIMPLE)",
    );
    let [PathPatternMatch::Selective(first, one), PathPatternMatch::Selective(second, two)] =
        g.patterns.as_slice()
    else {
        panic!("{:?}", g.patterns);
    };
    assert_eq!(first.kind, SearchKind::ShortestPaths);
    assert_eq!(second.kind, SearchKind::ShortestPaths);
    assert_eq!(
        (one.mode, group_shape(one).as_str()),
        (PathMode::Simple, "n[nen]{0,}n")
    );
    // A simple path need not be a trail, so TRAIL stays a scope of its own.
    assert_eq!(
        (two.mode, group_shape(two).as_str()),
        (PathMode::Simple, "n[n[nen]{0,}n]Trailn")
    );
    // When one mode implies the other, the stronger one stands for both.
    let g =
        graph_pattern("SELECT * FROM (g MATCH TRAIL (a) -[e]->* (b), (b) -> (c) KEEP ANY ACYCLIC)");
    let [PathPatternMatch::Selective(_, one), PathPatternMatch::Selective(_, two)] =
        g.patterns.as_slice()
    else {
        panic!("{:?}", g.patterns);
    };
    assert_eq!(
        (one.mode, group_shape(one).as_str()),
        (PathMode::Acyclic, "n[nen]{0,}n")
    );
    assert_eq!(
        (two.mode, group_shape(two).as_str()),
        (PathMode::Acyclic, "nen")
    );
    // KEEP with a path mode prefix is not selective.
    let a = lower_graph_query("SELECT * FROM (g MATCH (a) -[e]->* (b) KEEP TRAIL)");
    let b = lower_graph_query("SELECT * FROM (g MATCH TRAIL (a) -[e]->* (b))");
    assert_eq!(graph_matches(&a)[0].pattern, graph_matches(&b)[0].pattern);
}

#[test]
fn malformed_datetime_literals_are_literal_errors() {
    for expr in [
        "DATE '2023-02-29'",
        // a year divisible by 100 but not by 400 is not a leap year
        "DATE '1900-02-29'",
        "DATE '2021-2-28'",
        "TIME '24:00:00'",
        "TIME '12:30:45-00:00'",
        "TIME '12:30:45+18:01'",
        "TIME WITH TIME ZONE '12:30:45'",
        "TIME WITHOUT TIME ZONE '12:30:45+05:00'",
        "TIMESTAMP '2021-02-28T12:30:45'",
        // an empty fraction, a field out of range, a short offset
        "TIME '12:30:45.'",
        "TIME '12:60:00'",
        "TIME '12:30:60'",
        "TIME '12:30:45+05:60'",
        "TIME '12:30:45+5:00'",
    ] {
        let errs = lower_item(expr).expect_err(expr);
        assert_matches!(
            errs.as_slice(),
            [AstTransformError::Literal { .. }],
            "{expr}"
        );
    }
}

#[test]
fn ampersand_lowers_to_bitwise_and() {
    let lowered = lower_item("5 & 3").expect("lower");
    assert_matches!(
        lowered,
        ValueExpr::BinaryExpr(logical::BinaryOp::BitwiseAnd, _, _)
    );
}

// The text's fraction is cut at its ninth digit: digits past the ninth never round up.
#[test]
fn datetime_literal_fraction_past_nine_digits_is_cut() {
    use partiql_value::DateTime;
    for (expr, (h, m, s, nanos)) in [
        ("TIME '12:30:45.1234567895'", (12, 30, 45, 123_456_789)),
        ("TIME (9) '12:30:45.1234567895'", (12, 30, 45, 123_456_789)),
        ("TIME (9) '00:00:00.9999999995'", (0, 0, 0, 999_999_999)),
    ] {
        assert_eq!(
            lower_item(expr).unwrap_or_else(|e| panic!("{expr}: {e:?}")),
            ValueExpr::Lit(Box::new(logical::Lit::DateTime(DateTime::from_hms_nano(
                h, m, s, nanos
            )))),
            "{expr}"
        );
    }
}

// A datetime literal's precision out of range is a literal error that names only the type word;
// a text that is no value is one that quotes the text as written, a `'` doubled.
#[test]
fn datetime_literal_errors() {
    for (expr, literal, error) in [
        (
            "TIME (10) '12:30:45'",
            "TIME",
            "the precision of a datetime literal is one integer from 0 to 9",
        ),
        ("DATE 'it''s'", "DATE 'it''s'", "not a DATE"),
    ] {
        let errs = lower_item(expr).expect_err(expr);
        assert_matches!(
            errs.as_slice(),
            [AstTransformError::Literal { literal: l, error: e }] if l == literal && e == error,
            "{expr}: {errs:?}"
        );
    }
}

// An aggregate over a group variable lowers to a collection aggregate over the group's list,
// keeping its set quantifier.
#[test]
fn graph_aggregates_lower_to_collection_aggregates() {
    let plan = lower_graph_query(
        "SELECT * FROM GRAPH_TABLE (g MATCH (a) -[e]->{1,3} (b) COLUMNS (SUM(DISTINCT e.w) AS s)) AS r",
    );
    let [graph_match] = graph_matches(&plan).try_into().expect("one graph match");
    let partiql_logical::GraphMatchOutput::Columns(columns) = graph_match.output else {
        panic!("COLUMNS output");
    };
    assert_matches!(
        &columns[0].expr,
        ValueExpr::Call(partiql_logical::CallExpr {
            name: partiql_logical::CallName::CollSum(partiql_logical::SetQuantifier::Distinct),
            arguments,
        }) if matches!(
            arguments.as_slice(),
            [ValueExpr::GraphGroup(group)] if group.variable.name == "e"
        )
    );
}

// --- `JSON(...)` (EXPERIMENTAL) ---

// The other shapes of `json(...)` are calls, and no built-in function is named `json`.
#[test]
fn other_json_shapes_are_calls() {
    for expr in ["JSON()", "json(z, z)", r#""json"('{}')"#, "JSON(*)"] {
        match lower_item(expr)
            .expect_err("no function named json")
            .as_slice()
        {
            [AstTransformError::UnsupportedFunction(name)] => assert_eq!(name, "json", "{expr}"),
            errs => panic!("{expr}: {errs:?}"),
        }
    }
}

// --- The limit on the SELECT expressions that ORDER BY keys copy ---

/// Checks in both ways to resolve names that `query` lowers, or that its one error is the limit.
#[track_caller]
fn check_copy_limit(query: &str, within: bool) {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse(query)
        .expect("parses");
    for resolution in [VarRefResolution::Dynamic, VarRefResolution::Static] {
        let plan = LogicalPlanner::with_var_resolution(&catalog, resolution).lower(&parsed);
        match plan {
            Ok(_) => assert!(within, "expected the limit"),
            Err(e) => {
                assert!(!within, "{e:?}");
                assert_matches!(e.errors.as_slice(), [AstTransformError::LimitExceeded(_)]);
            }
        }
    }
}

/// A `SELECT` of a list of `nodes` nodes as `x`, with `keys` as its sort keys.
fn order_by_list(nodes: usize, keys: &[&str]) -> String {
    let list = vec!["0"; nodes - 1].join(", ");
    let keys = keys.join(", ");
    format!("SELECT [{list}] AS x FROM << 1 >> AS t ORDER BY {keys}")
}

#[test]
fn order_by_copies_stop_at_the_limit() {
    let nodes = 2_000;
    let most = MAX_COPIED_NODES / nodes;
    // The whole key is the alias, or the alias is inside a larger key.
    for key in ["x", "CARDINALITY(x)"] {
        check_copy_limit(&order_by_list(nodes, &vec![key; most]), true);
        check_copy_limit(&order_by_list(nodes, &vec![key; most + 1]), false);
    }
}

/// A long chain in one sort key copies a long chain at each of its operands.
#[test]
fn order_by_copies_in_an_operator_chain_count() {
    let chain = |operand: &str, terms| vec![operand; terms].join(" + ");
    let query = |terms| {
        let (item, key) = (chain("t.a", terms), chain("x", terms));
        format!("SELECT ({item}) AS x FROM << {{'a': 1}} >> AS t ORDER BY {key}")
    };
    check_copy_limit(&query(100), true);
    check_copy_limit(&query(6_000), false);
}

#[test]
fn order_by_copies_of_one_statement_share_the_limit() {
    let nodes = 2_000;
    let half = order_by_list(nodes, &vec!["x"; MAX_COPIED_NODES / nodes / 2]);
    check_copy_limit(&format!("({half}) UNION ALL ({half})"), true);
    check_copy_limit(
        &format!("({half}) UNION ALL ({half}) UNION ALL ({half})"),
        false,
    );
}

/// Each level copies the copies of the level inside it.
#[test]
fn order_by_copies_of_nested_queries_count() {
    let nest = |levels| {
        (0..levels).fold("1".to_string(), |inner, _| {
            format!("(SELECT {inner} AS x FROM << 1 >> AS t ORDER BY x, x, x, x)")
        })
    };
    check_copy_limit(&nest(3), true);
    check_copy_limit(&nest(20), false);
}

/// Every kind of expression counts what it holds.
#[test]
fn node_count_grows_with_the_expression() {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let count = |item: &str| {
        let query = format!("SELECT {item} AS x FROM << 1 >> AS t");
        let parsed = partiql_parser::Parser::default()
            .parse(&query)
            .map_err(|e| format!("{:?}", e.errors))?;
        let plan = LogicalPlanner::new(&catalog)
            .lower(&parsed)
            .map_err(|e| format!("{:?}", e.errors))?;
        let counts = plan.operators().iter().filter_map(|op| match op {
            Project(p) => Some(p.exprs[0].1.node_count()),
            _ => None,
        });
        Ok::<_, String>(counts.max().expect("a SELECT list"))
    };
    let mut wrong = vec![];
    let n = 300;
    let many = |part: &str, separator: &str| vec![part; n].join(separator);
    let list = many("t", ", ");
    let text = "a".repeat(n * 32);
    let chain = many("t", " + ");
    for item in [
        format!("[{list}]"),
        format!("<<{list}>>"),
        format!("{{ 'a': [{list}] }}"),
        chain.clone(),
        format!("-({chain})"),
        format!("t[{chain}]"),
        format!("t.\"{text}\""),
        format!("t{}", ".a".repeat(n)),
        format!("'{text}'"),
        format!("`[{}]`", many("1", ", ")),
        format!("t LIKE '{text}'"),
        format!("t LIKE t ESCAPE ({})", many("t", " || ")),
        format!("t BETWEEN 0 AND {chain}"),
        format!("(t, t) OVERLAPS (t, {chain})"),
        format!("({chain}) IS NULL"),
        format!("CAST({chain} AS INT)"),
        format!("NULLIF(t, {chain})"),
        format!("COALESCE(t, {chain})"),
        format!("ABS({chain})"),
        format!("CASE t {} END", many("WHEN 1 THEN 2", " ")),
        format!("CASE {} END", many("WHEN t THEN 2", " ")),
        format!("CASE WHEN t THEN 1 ELSE {chain} END"),
        format!("(SELECT {list} FROM << 1 >> AS u)"),
        format!("(SELECT VALUE {chain} FROM << 1 >> AS u)"),
        format!("(SELECT u FROM << {list} >> AS u)"),
        format!("(SELECT u FROM << 1 >> AS u WHERE {chain} = 1)"),
        format!("(SELECT u FROM << 1 >> AS u ORDER BY {list})"),
        format!("(SELECT u FROM << 1 >> AS u LIMIT {chain})"),
        format!("(SELECT u FROM << 1 >> AS u JOIN << 2 >> AS v ON {chain} = 1)"),
        format!("(SELECT k FROM << 1 >> AS u GROUP BY {chain} AS k)"),
        format!("(SELECT VALUE {chain} - 1 FROM << 1 >> AS u GROUP BY {chain} AS k, u)"),
        format!("(SELECT SUM({chain}) FROM << 1 >> AS u)"),
        format!("(SELECT k FROM << 1 >> AS u GROUP BY u AS k HAVING {chain} = 1)"),
        format!("(PIVOT u AT {chain} FROM << 1 >> AS u)"),
        format!("(SELECT u FROM UNPIVOT {{ 'a': [{list}] }} AS u AT v)"),
        format!("(SELECT VALUE 1 FROM << 1 >> AS u) UNION ALL <<{list}>>").replacen('(', "((", 1)
            + ")",
        format!("(g MATCH (a:{}))", many("L", "|")),
        format!("(g MATCH (a WHERE {chain} = 1))"),
        format!("(g MATCH (a) -[e:{}]-> (b))", many("L", "|")),
        format!("(g MATCH (a) -[e WHERE {chain} = 1]-> (b) -> (c))"),
        format!("(g MATCH (a) {})", many("-> (b)", " ")),
        format!("(g MATCH (a) -[e WHERE {chain} = 1]->{{1,2}} (b))"),
        format!("JSON({})", many("t", " || ")),
        format!("JSON_EXISTS({}, 'lax $')", many("t", " || ")),
        format!("JSON_VALUE(t, 'lax $.{}')", "a".repeat(n)),
        format!("JSON_QUERY(t, 'lax $' PASSING {chain} AS \"v\")"),
        format!("JSON_VALUE(t, 'lax $' DEFAULT '{text}' ON EMPTY)"),
    ] {
        let start: String = item.chars().take(60).collect();
        match count(&item) {
            Ok(nodes) if (n..20 * n).contains(&nodes) => {}
            other => wrong.push(format!("`{start}...`: {other:?}")),
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The key of `SELECT 1 AS b FROM t GROUP BY b` is the alias only if the catalog says that `t` has
/// no column `b`.
#[test]
fn group_by_alias_when_the_table_has_no_such_column() {
    let mut shapes = PartiqlShapeBuilder::default();
    let int = shapes.new_static(Static::Int);
    let mut table = |fields: &[&str], open| {
        let fields = fields
            .iter()
            .map(|name| StructField::new(name, int.clone()));
        let row = shapes.new_struct(StructType::new(IndexSet::from([
            StructConstraint::Open(open),
            StructConstraint::Fields(fields.collect()),
        ])));
        shapes.new_bag_of(row)
    };
    let cases = [
        (table(&["a", "B"], false), "b", false),
        (table(&["a", "B"], false), "\"b\"", true),
        (table(&["a"], false), "b", true),
        (table(&["a"], true), "b", false),
    ];
    for (table, key, is_alias) in cases {
        let mut catalog = PartiqlCatalog::default();
        let _oid = catalog.add_type_entry(TypeEnvEntry::new("t", &[], table));
        let catalog = catalog.to_shared_catalog();
        let query = format!("SELECT 1 AS b FROM t GROUP BY {key}");
        let parsed = partiql_parser::Parser::default()
            .parse(&query)
            .expect("parses");
        for resolution in [VarRefResolution::Dynamic, VarRefResolution::Static] {
            let planner = LogicalPlanner::with_var_resolution(&catalog, resolution);
            let plan = planner.lower(&parsed).expect("lowers");
            let key = plan.operators().iter().find_map(|op| match op {
                BindingsOp::GroupBy(group_by) => group_by.exprs.get("b"),
                _ => None,
            });
            match key {
                Some(ValueExpr::Lit(_)) => assert!(is_alias, "{query}"),
                Some(ValueExpr::Path(..) | ValueExpr::DynamicLookup(_)) => {
                    assert!(!is_alias, "{query}");
                }
                other => panic!("{query}: {other:?}"),
            }
        }
    }
}

/// As above for an item that is another key as a whole: both keys are the item, not a column `b`.
#[test]
fn group_by_alias_of_another_key_when_the_table_has_no_such_column() {
    let mut shapes = PartiqlShapeBuilder::default();
    let field = StructField::new("a", shapes.new_static(Static::Int));
    let row = shapes.new_struct(StructType::new(IndexSet::from([
        StructConstraint::Open(false),
        StructConstraint::Fields(IndexSet::from([field])),
    ])));
    let table = shapes.new_bag_of(row);
    let mut catalog = PartiqlCatalog::default();
    let _oid = catalog.add_type_entry(TypeEnvEntry::new("t", &[], table));
    let catalog = catalog.to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse("SELECT t.a + 1 AS b FROM t GROUP BY t.a + 1, b")
        .expect("parses");
    for resolution in [VarRefResolution::Dynamic, VarRefResolution::Static] {
        let planner = LogicalPlanner::with_var_resolution(&catalog, resolution);
        let plan = planner.lower(&parsed).expect("lowers");
        let group_by = plan.operators().iter().find_map(|op| match op {
            BindingsOp::GroupBy(group_by) => Some(group_by),
            _ => None,
        });
        let keys = &group_by.expect("a GROUP BY").exprs;
        assert_eq!(keys.len(), 2, "{keys:?}");
        assert!(
            keys.values()
                .all(|key| matches!(key, ValueExpr::BinaryExpr(..))),
            "{keys:?}"
        );
    }
}

/// A key that has the name of a table is the alias: the table is no column. If the item is a column of
/// that name, the key is that column, and `b` stays one too.
#[test]
fn group_by_alias_that_is_the_name_of_a_table() {
    let mut catalog = PartiqlCatalog::default();
    let mut shapes = PartiqlShapeBuilder::default();
    let int = shapes.new_static(Static::Int);
    let table = shapes.new_bag_of(int);
    let _oid = catalog.add_type_entry(TypeEnvEntry::new("dept", &[], table));
    let catalog = catalog.to_shared_catalog();
    for (items, by_alias) in [
        ("1 AS dept, 2 AS b", true),
        ("t.dept AS dept, 2 AS b", false),
    ] {
        let query = format!("SELECT {items} FROM <<>> AS t GROUP BY dept, b");
        let parsed = partiql_parser::Parser::default()
            .parse(&query)
            .expect("parses");
        for resolution in [VarRefResolution::Dynamic, VarRefResolution::Static] {
            let planner = LogicalPlanner::with_var_resolution(&catalog, resolution);
            let plan = planner.lower(&parsed).expect("lowers");
            let keys = plan.operators().iter().find_map(|op| match op {
                BindingsOp::GroupBy(group_by) => Some(&group_by.exprs),
                _ => None,
            });
            let keys = keys.expect("a GROUP BY");
            for name in ["dept", "b"] {
                let is_literal = matches!(keys.get(name), Some(ValueExpr::Lit(_)));
                assert_eq!(is_literal, by_alias, "{keys:?}");
            }
        }
    }
}

/// `t` in a subquery is not the outer `t` when it is a table or a graph variable there, so the key
/// stays the column `b`.
#[test]
fn group_by_column_when_a_subquery_has_its_own_t() {
    let without_table = PartiqlCatalog::default().to_shared_catalog();
    let mut catalog = PartiqlCatalog::default();
    let mut shapes = PartiqlShapeBuilder::default();
    let int = shapes.new_static(Static::Int);
    let table = shapes.new_bag_of(int);
    let _oid = catalog.add_type_entry(TypeEnvEntry::new("t", &[], table));
    let with_table = catalog.to_shared_catalog();
    let of_table = [
        ("t AS u", false),
        (
            "GRAPH_TABLE (g MATCH (t WHERE t.x = 1) COLUMNS (t.x AS y)) AS u",
            false,
        ),
        (
            "GRAPH_TABLE (g MATCH () -[t]-> () COLUMNS (t.x AS y)) AS u",
            false,
        ),
        (
            "GRAPH_TABLE (g MATCH t = () COLUMNS (PATH_LENGTH(t) AS y)) AS u",
            false,
        ),
        // These read the outer `t`
        ("@t AS u", true),
        ("t.rows AS u", true),
        (
            "GRAPH_TABLE (g MATCH (n WHERE n.x = t.x) COLUMNS (n.x AS y)) AS u",
            true,
        ),
    ]
    .map(|(from, is_alias)| (&without_table, "t", from, is_alias));
    // The outer `t` is not the table `t`, which only the second catalog has
    let bag = "<< {'x': 1} >> AS t";
    let of_bag = [
        (&without_table, bag, "t AS u", true),
        (&with_table, bag, "t AS u", false),
    ];
    for (catalog, outer, from, is_alias) in of_table.into_iter().chain(of_bag) {
        let query = format!("SELECT (SELECT COUNT(*) FROM {from}) AS b FROM {outer} GROUP BY b");
        let parsed = partiql_parser::Parser::default()
            .parse(&query)
            .expect("parses");
        // Graphs need the static resolution
        let planner = LogicalPlanner::with_var_resolution(catalog, VarRefResolution::Static);
        let plan = planner.lower(&parsed).expect("lowers");
        let key = plan.operators().iter().find_map(|op| match op {
            BindingsOp::GroupBy(group_by) => group_by.exprs.get("b"),
            _ => None,
        });
        match key {
            // A call that takes the single value of the subquery
            Some(ValueExpr::Call(_)) => assert!(is_alias, "{query}"),
            Some(ValueExpr::Path(..)) => assert!(!is_alias, "{query}"),
            other => panic!("{query}: {other:?}"),
        }
    }
}

/// The planner lowers an item to see whether GROUP BY needs its alias. An error in the item is still
/// reported once.
#[test]
fn errors_of_an_item_that_group_by_names_are_reported_once() {
    let parsed = partiql_parser::Parser::default()
        .parse("SELECT no_such_function(t.a) AS b FROM t GROUP BY no_such_function(t.a), b")
        .expect("parses");
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let errors = LogicalPlanner::new(&catalog)
        .lower(&parsed)
        .expect_err("no such function")
        .errors;
    // One for the key and one for the item
    assert_eq!(errors.len(), 2, "{errors:?}");
}

/// To compare an expression with the GROUP BY keys takes no more stack for a long chain.
#[test]
fn long_chains_are_compared_with_group_by_keys() {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let chain = |terms| vec!["t.a"; terms].join(" + ");
    let keys = (0..20).map(|i| format!("{} AS k{i}", chain(6_000 - i)));
    let query = format!(
        "SELECT {} AS x FROM << 1 >> AS t GROUP BY {}",
        chain(6_001),
        keys.collect::<Vec<_>>().join(", ")
    );
    let parsed = partiql_parser::Parser::default()
        .parse(&query)
        .expect("parse");
    let plan = LogicalPlanner::new(&catalog).lower(&parsed).expect("lower");
    let nodes = plan.operators().iter().find_map(|op| match op {
        Project(p) => Some(p.exprs[0].1.node_count()),
        _ => None,
    });
    // The shortest key is found first, and then `+ t.a` 20 times: far fewer nodes than the 6,001 terms have
    assert!(nodes.is_some_and(|nodes| nodes < 500), "{nodes:?}");
}

/// The time to lower a query does not double with each level of items that GROUP BY names.
#[test]
fn nested_items_that_group_by_names() {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    for item in ["1", "t.a", "COUNT(*)"] {
        let mut query = format!("SELECT {item} AS x FROM << 1 >> AS t GROUP BY x");
        for operand in ["", " + t.a"].repeat(20) {
            query = format!("SELECT ({query}){operand} AS x FROM << 1 >> AS t GROUP BY x");
        }
        let parsed = partiql_parser::Parser::default()
            .parse(&query)
            .expect("parses");
        for resolution in [VarRefResolution::Dynamic, VarRefResolution::Static] {
            let planner = LogicalPlanner::with_var_resolution(&catalog, resolution);
            planner.lower(&parsed).expect("lowers");
        }
    }
}
