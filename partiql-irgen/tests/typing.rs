//! The typing rules of the planner, one test per rule, over a small catalog.

use std::sync::Arc;

use partiql_catalog::typed::{Identifier, Name, Session, Table, TypedCatalog};
use partiql_ir::{Plan, Rel, RelOp, Rex, RexOp};
use partiql_irgen::{AbortOnError, Collector, Planner, ProblemCode};
use partiql_types::{ArrayType, BagType, PartiqlShape, ShapeKind, Static, StructField, StructType};

/// A catalog of named tables; names match by the usual case rules.
#[derive(Debug)]
struct Tables(Vec<Table>);

impl TypedCatalog for Tables {
    fn name(&self) -> &str {
        "default"
    }

    fn get_table(&self, _session: &Session, name: &Name) -> Option<Table> {
        self.0.iter().find(|t| t.name() == name).cloned()
    }

    fn resolve_table(&self, _session: &Session, id: &Identifier) -> Option<Name> {
        let head = id.parts().next()?;
        self.0
            .iter()
            .find(|t| head.matches(t.name().name()))
            .map(|t| t.name().clone())
    }

    fn has_namespaces(&self) -> bool {
        false
    }
}

fn int() -> PartiqlShape {
    PartiqlShape::of(Static::Int32)
}

fn string() -> PartiqlShape {
    PartiqlShape::of(Static::String)
}

fn row(fields: &[(&str, PartiqlShape)]) -> PartiqlShape {
    PartiqlShape::of(Static::Struct(StructType::new_row(
        fields.iter().map(|(n, t)| StructField::new(n, t.clone())),
    )))
}

fn bag(e: PartiqlShape) -> PartiqlShape {
    PartiqlShape::of(Static::Bag(BagType::new(Box::new(e))))
}

fn array(e: PartiqlShape) -> PartiqlShape {
    PartiqlShape::of(Static::Array(ArrayType::new(Box::new(e))))
}

fn i1_again(b: &mut partiql_types::PartiqlShapeBuilder) -> PartiqlShape {
    b.new_static(Static::Int32)
}

fn session() -> Session {
    let t = Table::new(
        Name::of(["t"]).unwrap(),
        bag(row(&[("a", int()), ("b", string())])),
    );
    let dup = Table::new(
        Name::of(["dup"]).unwrap(),
        bag(row(&[
            ("x", int()),
            ("X", string()),
            ("y", int()),
            ("Y", int()),
        ])),
    );
    let anything = Table::new(Name::of(["anything"]).unwrap(), PartiqlShape::Dynamic);
    // Rows of unknown columns: an open struct.
    let opens = Table::new(
        Name::of(["opens"]).unwrap(),
        bag(PartiqlShape::of(Static::Struct(StructType::new_any()))),
    );
    // A scaled NUMERIC column, and an array to index with it.
    let nums = Table::new(
        Name::of(["nums"]).unwrap(),
        bag(row(&[
            ("i", PartiqlShape::of(Static::NumericP(10, 2))),
            ("arr", array(int())),
        ])),
    );
    // A VARIANT column.
    let variants = Table::new(
        Name::of(["variants"]).unwrap(),
        bag(row(&[(
            "v",
            PartiqlShape::of(Static::Variant(partiql_types::VariantType::new("ion"))),
        )])),
    );
    // A schema as a logical-planner catalog builds it: node ids, an unbounded INT, a union.
    let mut ids = partiql_types::PartiqlShapeBuilder::default();
    let (i1, i2, s1) = (
        ids.new_static(Static::Int32),
        ids.new_static(Static::Int32),
        ids.new_static(Static::String),
    );
    let i3 = i1_again(&mut ids);
    let legacy_row = StructType::new_row([
        StructField::new("n", ids.new_static(Static::Int)),
        StructField::new("u", ids.any_of([i1, i2])),
        StructField::new("v", ids.any_of([i3, s1])),
    ]);
    let legacy_row = ids.new_static(Static::Struct(legacy_row));
    let legacy = Table::new(
        Name::of(["legacy"]).unwrap(),
        ids.new_static(Static::Bag(BagType::new(Box::new(legacy_row)))),
    );
    // Wide tables, as real schemas have them.
    let wide = |name: &str, columns: usize| {
        let cols: Vec<(String, PartiqlShape)> =
            (0..columns).map(|i| (format!("c{i}"), int())).collect();
        let fields: Vec<(&str, PartiqlShape)> =
            cols.iter().map(|(n, t)| (n.as_str(), t.clone())).collect();
        Table::new(Name::of([name]).unwrap(), bag(row(&fields)))
    };
    Session::builder()
        .catalog("default")
        .catalogs([Arc::new(Tables(vec![
            t,
            dup,
            anything,
            opens,
            legacy,
            nums,
            variants,
            wide("w500", 500),
            wide("w1000", 1000),
        ])) as Arc<dyn TypedCatalog>])
        .build()
        .unwrap()
}

/// The plan of `sql` and its problem codes; every plan holds the typed plan's invariants.
fn plan(sql: &str) -> (Plan, Vec<ProblemCode>) {
    let parsed = partiql_parser::Parser::default().parse(sql).expect(sql);
    let mut problems = Collector::default();
    let out = Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    if let Err(v) = partiql_ir::validate(&out.plan) {
        panic!("{sql}: {v:?}\n{}", out.plan.dump());
    }
    let codes = problems.problems.iter().map(|p| p.code()).collect();
    (out.plan, codes)
}

/// The plan of `sql` and its problem codes, without the invariant check.
fn plan_unchecked(sql: &str) -> (Plan, Vec<ProblemCode>) {
    let parsed = partiql_parser::Parser::default().parse(sql).expect(sql);
    let mut problems = Collector::default();
    let out = Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    let codes = problems.problems.iter().map(|p| p.code()).collect();
    (out.plan, codes)
}

fn root(plan: &Plan) -> &Rex {
    match plan.action() {
        partiql_ir::Action::Query { rex, .. } => rex,
        _ => unreachable!(),
    }
}

/// The type of `sql`'s result, with no problems reported.
fn ty(sql: &str) -> PartiqlShape {
    let (p, problems) = plan(sql);
    assert!(problems.is_empty(), "{sql}: {problems:?}");
    root(&p).ty().clone()
}

/// The projection of a `SELECT` plan's result, and the project's input.
fn projection(plan: &Plan) -> (&Rex, &Rel) {
    let RexOp::Select { input, .. } = root(plan).op() else {
        panic!("not a select: {}", plan.dump());
    };
    let RelOp::Project {
        input, projections, ..
    } = input.op()
    else {
        panic!("not a project: {}", plan.dump());
    };
    (&projections[0], input)
}

#[test]
fn literals() {
    assert_eq!(ty("true"), PartiqlShape::of(Static::Bool));
    assert_eq!(ty("1"), int());
    assert_eq!(ty("3000000000"), PartiqlShape::of(Static::Int64));
    assert_eq!(ty("1.0"), PartiqlShape::of(Static::DecimalP(2, 1)));
    // Precision counts the digits of the unscaled value.
    assert_eq!(ty("0.01"), PartiqlShape::of(Static::DecimalP(1, 2)));
    assert_eq!(ty("1e0"), PartiqlShape::of(Static::Float64));
    assert_eq!(ty("'a'"), string());
    // NULL and MISSING are absent values, typed as the bottom type.
    assert_eq!(ty("NULL"), PartiqlShape::Undefined);
    assert_eq!(ty("MISSING"), PartiqlShape::Undefined);
}

#[test]
fn collections_collapse_their_element_types() {
    assert_eq!(ty("[1, 2]"), array(int()));
    assert_eq!(ty("(1, 2)"), array(int()));
    assert_eq!(ty("[1, 'a']"), array(PartiqlShape::Dynamic));
    assert_eq!(ty("<<1, NULL>>"), bag(int()));
    assert_eq!(ty("[]"), array(PartiqlShape::Dynamic));
    assert_eq!(ty("[NULL]"), array(PartiqlShape::Undefined));
    // Bags of different elements collapse to an array, as the reference typing does.
    assert_eq!(ty("[<<1>>, <<NULL>>]"), array(array(int())));
    assert_eq!(
        ty("[{'a': 1}, {'a': 'x'}]"),
        array(row(&[("a", PartiqlShape::Dynamic)]))
    );
    assert_eq!(
        ty("[{'a': 1}, {'b': 1}]"),
        array(PartiqlShape::of(Static::Struct(StructType::new_any())))
    );
}

#[test]
fn struct_constructors() {
    assert_eq!(
        ty("{'a': 1, 'a': 'x'}"),
        row(&[("a", int()), ("a", string())])
    );
    // A key that is not a string literal makes the struct's fields unknown.
    let (p, problems) = plan("SELECT VALUE {x.b: 1} FROM t AS x");
    assert!(problems.is_empty());
    assert_eq!(
        root(&p).ty(),
        &bag(PartiqlShape::of(Static::Struct(StructType::new_any())))
    );
}

#[test]
fn select_lists_project_a_row_of_their_items() {
    assert_eq!(
        ty("SELECT a, x.b AS c FROM t AS x"),
        bag(row(&[("a", int()), ("c", string())]))
    );
    // Items without a name are `_1`, `_2`, ...: counted only where a name is generated.
    assert_eq!(
        ty("SELECT 1, a, 2 FROM t"),
        bag(row(&[("_1", int()), ("a", int()), ("_2", int())]))
    );
    // A FROM source without an alias is named by its binder, here `_0`.
    assert_eq!(ty("SELECT VALUE _0 FROM [1]"), bag(int()));
    let (p, _) = plan("SELECT a FROM t");
    let (_, scan) = projection(&p);
    assert_eq!(scan.ty().fields()[0].name(), "t");
}

#[test]
fn an_implicit_attribute_reads_the_binding_that_has_it() {
    let (p, _) = plan("SELECT VALUE b FROM t AS x");
    let (proj, _) = projection(&p);
    // `b` is `x."b"`: a key step with the field's exact name.
    let RexOp::PathKey { operand, key, .. } = proj.op() else {
        panic!("{}", p.dump());
    };
    assert!(matches!(
        operand.op(),
        RexOp::Var {
            scope: 0,
            offset: 0,
            ..
        }
    ));
    assert!(matches!(key.op(), RexOp::Lit { .. }));
    assert_eq!(proj.ty(), &string());
}

#[test]
fn select_star_expands_rows_into_their_fields() {
    let t_row = [("a", int()), ("b", string())];
    assert_eq!(ty("SELECT * FROM t"), bag(row(&t_row)));
    assert_eq!(
        ty("SELECT x.*, 1 FROM t AS x"),
        bag(row(&[("a", int()), ("b", string()), ("_1", int())]))
    );
    let (p, _) = plan("SELECT * FROM t");
    let (proj, _) = projection(&p);
    assert!(matches!(proj.op(), RexOp::Struct { .. }));
    // Over a value that is not a row, each source is `CASE WHEN x IS STRUCT THEN x ELSE
    // {'_1': x} END`, and SELECT * the spread of those, typed DYNAMIC (the one plan shape
    // `validate` rejects, as in the reference typing results).
    let (p, problems) = plan_unchecked("SELECT * FROM anything");
    assert!(problems.is_empty(), "{problems:?}");
    let (proj, _) = projection(&p);
    assert_eq!(proj.ty(), &PartiqlShape::Dynamic);
    let RexOp::Spread { args, .. } = proj.op() else {
        panic!("{}", p.dump());
    };
    assert!(matches!(args[0].op(), RexOp::Case { .. }), "{}", p.dump());
}

#[test]
fn a_star_operand_reports_its_problems_as_often_as_it_is_read() {
    let (_, problems) = plan("SELECT {'a': nope}.* FROM t");
    assert_eq!(problems, [ProblemCode::VarRefNotFound; 3]);
}

#[test]
fn key_steps() {
    assert_eq!(ty("{'a': 1}['a']"), int());
    assert_eq!(ty("{'a': 1, 'a': 2}['a']"), int());
    assert_eq!(ty("{'a': 1, 'a': 'x'}['a']"), PartiqlShape::Dynamic);
    // A key the row lacks, or a key step on a non-struct, never succeeds, as an absent value.
    let (p, problems) = plan("{'a': 1}['A']");
    assert_eq!(problems, [ProblemCode::PathKeyNeverSucceeds]);
    assert!(matches!(root(&p).op(), RexOp::Error { .. }));
    let (p, problems) = plan("[{'a': 1}['b']]");
    assert_eq!(problems, [ProblemCode::PathKeyNeverSucceeds]);
    assert_eq!(root(&p).ty(), &array(PartiqlShape::Undefined));
    let (p, problems) = plan("[[1]['a']]");
    assert_eq!(problems, [ProblemCode::PathKeyNeverSucceeds]);
    assert_eq!(root(&p).ty(), &array(PartiqlShape::Undefined));
    // An integer step on a struct is an index step, which never succeeds, as a failure.
    let (p, problems) = plan("[{'a': 1}[1]]");
    assert_eq!(problems, [ProblemCode::PathIndexNeverSucceeds]);
    assert_eq!(root(&p).ty(), &array(PartiqlShape::Dynamic));
    // On a dynamic value: dynamic.
    assert_eq!(
        ty("SELECT VALUE v['a'] FROM anything AS v"),
        bag(PartiqlShape::Dynamic)
    );
}

#[test]
fn symbol_steps_match_ignoring_case() {
    // Two names with different types: a DYNAMIC symbol step.
    let (p, _) = plan("SELECT VALUE d.X FROM dup AS d");
    let (proj, _) = projection(&p);
    assert!(
        matches!(proj.op(), RexOp::PathSymbol { .. }),
        "{}",
        p.dump()
    );
    assert_eq!(proj.ty(), &PartiqlShape::Dynamic);
    // Two names with one type: a symbol step of that type.
    let (p, _) = plan("SELECT VALUE d.y FROM dup AS d");
    let (proj, _) = projection(&p);
    assert!(matches!(proj.op(), RexOp::PathSymbol { .. }));
    assert_eq!(proj.ty(), &int());
    // One matching name: a key step with that exact name.
    let (p, _) = plan("SELECT VALUE x.A FROM t AS x");
    let (proj, _) = projection(&p);
    assert!(matches!(proj.op(), RexOp::PathKey { .. }));
    assert_eq!(proj.ty(), &int());
    // No field: an unresolved variable; on a non-struct: never succeeds.
    let (_, problems) = plan("SELECT VALUE x.c FROM t AS x");
    assert_eq!(problems, [ProblemCode::VarRefNotFound]);
    let (_, problems) = plan("[1].a");
    assert_eq!(problems, [ProblemCode::PathSymbolNeverSucceeds]);
}

#[test]
fn index_steps() {
    assert_eq!(ty("[1, 2][0]"), int());
    let (_, problems) = plan("[1][1.0]");
    assert_eq!(problems, [ProblemCode::PathIndexNeverSucceeds]);
    let (_, problems) = plan("<<1>>[0]");
    assert_eq!(problems, [ProblemCode::PathIndexNeverSucceeds]);
}

#[test]
fn tuple_union() {
    assert_eq!(ty("TUPLEUNION()"), row(&[]));
    assert_eq!(
        ty("TUPLEUNION({'a': 1}, {'b': 'x'})"),
        row(&[("a", int()), ("b", string())])
    );
    // A row that is not a constructor is spread.
    let (p, _) = plan("SELECT VALUE TUPLEUNION(x.r) FROM [{'r': {'a': 1}}] AS x");
    let (proj, _) = projection(&p);
    assert!(matches!(proj.op(), RexOp::Spread { .. }));
    assert_eq!(proj.ty(), &row(&[("a", int())]));
    let (_, problems) = plan("TUPLEUNION(1)");
    assert_eq!(problems, [ProblemCode::FunctionTypeMismatch]);
}

#[test]
fn unresolved_variables_are_absent_values() {
    let (p, problems) = plan("SELECT VALUE nope FROM t");
    assert_eq!(problems, [ProblemCode::VarRefNotFound]);
    assert_eq!(root(&p).ty(), &bag(PartiqlShape::Undefined));
    // A FROM source that resolves to nothing: its binding is absent too.
    let (p, problems) = plan("SELECT VALUE 1 FROM nope AS n");
    assert_eq!(problems, [ProblemCode::VarRefNotFound]);
    let (_, scan) = projection(&p);
    assert_eq!(scan.ty().fields()[0].ty(), &PartiqlShape::Undefined);
}

#[test]
fn outer_variables_have_their_depth() {
    let (p, problems) = plan("SELECT VALUE (SELECT VALUE x FROM [1] AS y) FROM t AS x");
    assert!(problems.is_empty());
    let (proj, _) = projection(&p);
    let RexOp::Select { input, .. } = proj.op() else {
        panic!("{}", p.dump());
    };
    let RelOp::Project { projections, .. } = input.op() else {
        panic!();
    };
    assert!(matches!(
        projections[0].op(),
        RexOp::Var {
            scope: 1,
            offset: 0,
            ..
        }
    ));
    assert_eq!(
        root(&p).ty(),
        &bag(bag(row(&[("a", int()), ("b", string())])))
    );
}

#[test]
fn from_sources_resolve_tables_first_and_expressions_locals_first() {
    // In FROM, `t` is the table, although a local binding has that name.
    assert_eq!(
        ty("SELECT VALUE (SELECT VALUE z FROM t AS z) FROM [1] AS t"),
        bag(bag(row(&[("a", int()), ("b", string())])))
    );
    // In an expression, `t` is the local binding.
    assert_eq!(ty("SELECT VALUE t FROM [1] AS t"), bag(int()));
    // A table's remaining name parts are a path into it.
    let (p, problems) = plan("anything.a");
    assert!(problems.is_empty());
    assert!(matches!(root(&p).op(), RexOp::PathSymbol { .. }));
}

#[test]
fn where_keeps_the_input_schema() {
    let (p, problems) = plan("SELECT VALUE x FROM t AS x WHERE x.a");
    assert!(problems.is_empty());
    let (_, filter) = projection(&p);
    assert!(matches!(filter.op(), RelOp::Filter { .. }));
    assert_eq!(filter.ty().fields()[0].name(), "x");
}

#[test]
fn constructs_of_later_slices_are_reported_and_planned_as_errors() {
    for sql in [
        "SELECT a FROM t UNION SELECT a FROM t ORDER BY a",
        "SELECT a FROM t GROUP BY a GROUP AS g",
        "SELECT x FROM t AS x BY i",
        "SELECT v FROM UNPIVOT {'a': 1} AS v",
        "PIVOT x.a AT x.b FROM t AS x ORDER BY x.a",
        "SELECT LAG(x.a) OVER w AS l FROM t AS x",
        "DATE '2020-01-01'",
    ] {
        let (_, problems) = plan(sql);
        assert!(problems.contains(&ProblemCode::NotImplemented), "{sql}");
    }
}

#[test]
fn listeners_decide_whether_planning_stops() {
    let parse = |sql| partiql_parser::Parser::default().parse(sql).unwrap();
    let both = parse("[nope, DATE '2020-01-01']");
    let mut keep = Collector::default();
    assert!(Planner::default()
        .plan(&session(), &both, &mut keep)
        .is_ok());
    assert_eq!(keep.problems.len(), 2);
    let mut strict = AbortOnError::default();
    let aborted = Planner::default()
        .plan(&session(), &both, &mut strict)
        .unwrap_err();
    assert_eq!(aborted.problem.code(), ProblemCode::NotImplemented);
    // Warnings do not stop planning.
    let mut strict = AbortOnError::default();
    let warned = parse("[nope]");
    assert!(Planner::default()
        .plan(&session(), &warned, &mut strict)
        .is_ok());
    assert_eq!(strict.warnings.len(), 1);
}

#[test]
fn a_text_must_hold_one_statement() {
    let parsed = partiql_parser::Parser::default()
        .parse_statements("1; 2")
        .unwrap();
    let mut problems = Collector::default();
    let out = Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    assert_eq!(problems.problems[0].code(), ProblemCode::NotImplemented);
    assert!(matches!(root(&out.plan).op(), RexOp::Error { .. }));
    // An empty text too: user input, not an internal error.
    let empty = partiql_parser::Parser::default()
        .parse_statements("")
        .unwrap();
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &empty, &mut problems)
        .unwrap();
    assert_eq!(problems.problems[0].code(), ProblemCode::NotImplemented);
}

#[test]
fn shapes_are_built_without_ids() {
    let (p, _) = plan("SELECT a FROM t");
    // A fresh plan of the same text is equal: shapes compare structurally.
    assert_eq!(p, plan("SELECT a FROM t").0);
    assert_eq!(root(&p).ty().kind(), Some(ShapeKind::Bag));
}

#[test]
fn a_plan_dump() {
    let (p, _) = plan("SELECT x.a AS v FROM t AS x WHERE true");
    insta::assert_snapshot!(p.dump());
}

#[test]
fn deep_nesting_is_reported_not_overflowed() {
    let deep = |open: &str, inner: &str, close: &str, n: usize| {
        format!("{}{inner}{}", open.repeat(n), close.repeat(n))
    };
    for sql in [
        deep("[", "1", "]", 700),
        deep("SELECT VALUE (", "1", ") FROM [1] AS x", 600),
        format!("SELECT VALUE x{} FROM [1] AS x", "[0]".repeat(900)),
    ] {
        let parsed = partiql_parser::Parser::default().parse(&sql).unwrap();
        let mut problems = Collector::default();
        Planner::default()
            .plan(&session(), &parsed, &mut problems)
            .unwrap();
        let codes: Vec<ProblemCode> = problems.problems.iter().map(|p| p.code()).collect();
        assert_eq!(codes, [ProblemCode::NestingTooDeep], "{}", &sql[..40]);
    }
    // Below the limit, nesting is planned.
    assert_eq!(ty(&deep("[", "1", "]", 40)).kind(), Some(ShapeKind::Array));
}

#[test]
fn session_attributes_are_calls_not_variables() {
    assert_eq!(ty("CURRENT_USER"), string());
    // Not the field of a binding of that name.
    assert_eq!(
        ty("SELECT CURRENT_USER FROM [{'current_user': 1}] AS t"),
        bag(row(&[("CURRENT_USER", string())]))
    );
    assert_eq!(
        ty("SELECT VALUE current_date FROM t"),
        bag(PartiqlShape::of(Static::Date))
    );
    let (p, _) = plan("CURRENT_USER");
    assert!(matches!(root(&p).op(), RexOp::Call { .. }));
}

#[test]
fn table_schemas_are_normalized() {
    // Without ids, the union of two INTs is INT; INT unbounded and a real union are DYNAMIC.
    assert_eq!(
        ty("SELECT VALUE x FROM legacy AS x"),
        bag(row(&[
            ("n", PartiqlShape::Dynamic),
            ("u", int()),
            ("v", PartiqlShape::Dynamic)
        ]))
    );
    assert_eq!(ty("SELECT VALUE x.u FROM legacy AS x"), bag(int()));
}

#[test]
fn computed_keys_and_indexes_are_steps() {
    // A CAST to STRING is a key step; its key is not a literal, so it reads DYNAMIC.
    let (p, problems) = plan("{'a': 1}[CAST(1 AS STRING)]");
    assert!(problems.is_empty(), "{problems:?}");
    assert!(matches!(root(&p).op(), RexOp::PathKey { .. }));
    assert_eq!(root(&p).ty(), &PartiqlShape::Dynamic);
    // An integer expression is an index step.
    let (p, problems) = plan("[1][1 + 1]");
    assert!(problems.is_empty(), "{problems:?}");
    assert!(matches!(root(&p).op(), RexOp::PathIndex { .. }));
    assert_eq!(root(&p).ty(), &int());
}

#[test]
fn an_alias_on_a_star_item_is_reported() {
    let (_, problems) = plan("SELECT x.* AS y FROM [{'a': 1}] AS x");
    assert_eq!(problems, [ProblemCode::NotImplemented]);
}

/// The problems of `sql` (no invariant check: a limit may leave a partial plan).
fn problems_of(sql: &str) -> Vec<ProblemCode> {
    let parsed = partiql_parser::Parser::default().parse(sql).expect(sql);
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    problems.problems.iter().map(|p| p.code()).collect()
}

#[test]
fn nested_star_items_do_not_multiply_problems_without_bound() {
    let mut q = "SELECT nope.* FROM [1] AS v".to_string();
    for _ in 0..12 {
        q = format!("SELECT (SELECT VALUE w FROM ({q}) AS w).* FROM [1] AS u");
    }
    let problems = problems_of(&q);
    assert!(
        problems.len() <= partiql_irgen::MAX_PROBLEMS + 1,
        "{} problems",
        problems.len()
    );
    assert!(
        problems.contains(&ProblemCode::LimitExceeded)
            || problems.contains(&ProblemCode::NestingTooDeep),
        "{problems:?}"
    );
}

#[test]
fn nested_star_items_do_not_copy_without_bound() {
    let fields: String = (0..30).map(|i| format!("'a{i}': 1, ")).collect();
    let mut q = "[1]".to_string();
    // Few enough levels to stay within `MAX_NESTING`, wide enough to pass the copy limit.
    for _ in 0..4 {
        q = format!("(SELECT {{{fields}'z': (SELECT VALUE w FROM {q} AS w)}}.* FROM [1] AS v)");
    }
    let q = format!("SELECT VALUE w FROM {q} AS w");
    let (_, problems) = plan(&q);
    assert_eq!(problems, [ProblemCode::LimitExceeded]);
}

#[test]
fn a_plan_is_never_deeper_than_validation_allows() {
    for levels in [20, 31, 42, 60] {
        let mut q = "[1]".to_string();
        for _ in 0..levels {
            q = format!("(SELECT VALUE v FROM {q} AS v WHERE TRUE)");
        }
        // `plan` checks the invariants, depth included.
        let (_, problems) = plan(&q);
        assert!(
            problems.is_empty() || problems == [ProblemCode::NestingTooDeep],
            "{levels}: {problems:?}"
        );
    }
}

#[test]
fn other_statements_and_query_forms_are_reported() {
    for sql in [
        "CREATE TABLE foo",
        "INSERT INTO foo VALUES (1)",
        "VALUES (1, 2)",
        "TABLE foo",
        "SELECT 1",
        "TUPLEUNION(a: 1)",
        "SELECT VALUE v FROM t[*] AS v",
        "`1`",
        "SELECT t[*] FROM t",
    ] {
        let (_, problems) = plan(sql);
        assert_eq!(problems, [ProblemCode::NotImplemented], "{sql}");
    }
}

#[test]
fn a_local_qualified_variable_resolves_locals_first() {
    assert_eq!(
        ty("SELECT VALUE @x FROM t AS x"),
        bag(row(&[("a", int()), ("b", string())]))
    );
}

#[test]
fn a_parenthesized_from_source_is_a_query_over_it() {
    assert_eq!(ty("SELECT VALUE v FROM ([1, 2]) AS v"), bag(int()));
    // A query block as a FROM source is ranged over, not coerced to a scalar.
    assert_eq!(
        ty("SELECT VALUE v FROM (SELECT VALUE w FROM [1] AS w) AS v"),
        bag(int())
    );
}

#[test]
fn items_without_a_name_get_one_by_the_binder_rules() {
    // An index step that is not a string key: a generated name.
    let (p, _) = plan("SELECT t[0] FROM [[1]] AS t");
    assert_eq!(root(&p).ty(), &bag(row(&[("_1", int())])));
    // A key step with a variable key: a generated name.
    let (p, _) = plan("SELECT t[x] FROM [{'a': 1}] AS t, [1] AS x");
    assert!(root(&p).ty().kind().is_some());
    // A CAST is named by its operand.
    let (p, problems) = plan("SELECT CAST(x.a AS STRING) FROM t AS x");
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(root(&p).ty(), &bag(row(&[("a", string())])));
}

#[test]
fn a_typed_plan_too_deep_in_its_shapes_is_replaced() {
    // Within the nesting limit as a query, but the nested array types make the typed plan
    // deeper than it; or caught while converting. Either way the plan holds the invariants.
    for n in [30, 40, 50, 60] {
        let sql = format!("{}1{}", "[".repeat(n), "]".repeat(n));
        let (p, problems) = plan(&sql);
        if problems.is_empty() {
            assert_eq!(root(&p).ty().kind(), Some(ShapeKind::Array), "{n}");
        } else {
            assert_eq!(problems, [ProblemCode::NestingTooDeep], "{n}");
            assert!(matches!(root(&p).op(), RexOp::Error { .. }), "{n}");
        }
    }
}

#[test]
fn a_listener_can_abort_on_a_text_without_one_statement() {
    let parsed = partiql_parser::Parser::default()
        .parse_statements("1; 2")
        .unwrap();
    let planner = Planner::new(partiql_irgen::PlannerOptions::default());
    let aborted = planner
        .plan(&session(), &parsed, &mut AbortOnError::default())
        .unwrap_err();
    assert_eq!(aborted.problem.code(), ProblemCode::NotImplemented);
    assert!(aborted
        .to_string()
        .starts_with("planning aborted: ERROR NOT_IMPLEMENTED"));
}

#[test]
fn sibling_star_items_share_one_copy_budget() {
    // Each element expands a 30-field struct with `.*`, well under the plan-size limit on its
    // own. 1,000 of them side by side pass it together.
    let fields: Vec<String> = (0..30).map(|i| format!("'a{i}': 1")).collect();
    let element = format!(
        "(SELECT VALUE w FROM (SELECT {{{}}}.* FROM [1] AS v) AS w)",
        fields.join(", ")
    );
    let one = format!("[{element}]");
    let (_, problems) = plan(&one);
    assert!(problems.is_empty(), "{problems:?}");
    let many = format!("[{}]", vec![element; 1000].join(", "));
    let (_, problems) = plan(&many);
    assert_eq!(problems, [ProblemCode::LimitExceeded]);
}

#[test]
fn many_distinct_rows_collapse_to_one_struct() {
    let rows: Vec<String> = (0..2000).map(|i| format!("{{'a{i}': 1}}")).collect();
    let sql = format!("[{}]", rows.join(", "));
    assert_eq!(
        ty(&sql),
        array(PartiqlShape::of(Static::Struct(StructType::new_any())))
    );
}

#[test]
fn integer_literals_past_bigint_are_decimals() {
    assert_eq!(ty("9223372036854775807"), PartiqlShape::of(Static::Int64));
    assert_eq!(
        ty("9223372036854775808"),
        PartiqlShape::of(Static::DecimalP(19, 0))
    );
}

#[test]
fn in_an_expression_a_table_comes_before_a_field_of_a_binding() {
    // As in the reference typing: a name resolves to a local binding, then a table, then a
    // field of a binding. So the table `anything` wins over the field `x.anything`.
    let (p, problems) = plan("SELECT VALUE anything FROM [{'anything': 1}] AS x");
    assert!(problems.is_empty());
    let (proj, _) = projection(&p);
    assert!(matches!(proj.op(), RexOp::Table { .. }), "{}", p.dump());
}

#[test]
fn an_index_may_be_any_numeric() {
    // As in the reference typing, any NUMERIC index is accepted, scaled or not.
    assert_eq!(ty("SELECT VALUE n.arr[n.i] FROM nums AS n"), bag(int()));
}

/// `levels` nestings of `wrap` (which holds `{}` for the inner query) around `start`.
fn nest(start: &str, wrap: &str, levels: usize) -> String {
    (0..levels).fold(start.to_string(), |e, _| wrap.replace("{}", &e))
}

#[test]
fn star_siblings_nested_are_bounded_by_type_size() {
    let sql = format!(
        "SELECT VALUE w FROM {} AS w",
        nest("[{'a': 1}]", "(SELECT x.*, x.*, x.* FROM {} AS x)", 9)
    );
    assert!(problems_of(&sql).contains(&ProblemCode::LimitExceeded));
}

#[test]
fn tuple_union_nesting_is_bounded() {
    let sql = nest(
        "[{'a': 1}]",
        "(SELECT VALUE TUPLEUNION(x, x, x, x) FROM {} AS x)",
        9,
    );
    assert!(problems_of(&sql).contains(&ProblemCode::LimitExceeded));
}

#[test]
fn a_wide_row_under_select_star_is_bounded() {
    let fields: Vec<String> = (0..2000).map(|i| format!("'a{i}': 1")).collect();
    let sql = format!("SELECT * FROM [{{{}}}] AS x", fields.join(", "));
    assert_eq!(problems_of(&sql), [ProblemCode::LimitExceeded]);
}

#[test]
fn many_references_to_a_wide_binding_are_bounded() {
    let fields: Vec<String> = (0..1000).map(|i| format!("'a{i}': 1")).collect();
    let refs = vec!["x"; 3000].join(", ");
    let sql = format!(
        "SELECT VALUE [{refs}] FROM [{{{}}}] AS x",
        fields.join(", ")
    );
    assert_eq!(problems_of(&sql), [ProblemCode::LimitExceeded]);
}

#[test]
fn long_names_in_problems_are_clipped() {
    let name = "z".repeat(100_000);
    let parsed = partiql_parser::Parser::default().parse(&name).unwrap();
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    assert_eq!(problems.problems[0].code(), ProblemCode::VarRefNotFound);
    assert!(problems.problems[0].message().len() < 1000);
}

#[test]
fn ordinary_queries_over_wide_tables_plan() {
    for sql in [
        "SELECT * FROM w500 AS x".to_string(),
        "SELECT * FROM w1000 AS x".to_string(),
        format!(
            "SELECT {} FROM w1000 AS x",
            (0..200)
                .map(|i| format!("x.c{i}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        format!(
            "SELECT {} FROM w1000 AS x",
            (0..200)
                .map(|i| format!("c{i}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    ] {
        let (_, problems) = plan(&sql);
        assert!(problems.is_empty(), "{}: {problems:?}", &sql[..30]);
    }
}

#[test]
fn problem_messages_stay_small_under_nested_stars() {
    // A long name in a problem's message, repeated by star items around it.
    let long = "z".repeat(100_000);
    for inner in [
        format!("SELECT v.{long}.* FROM [1] AS v"),
        // A string key: kept below the parser's debug-build limit on literal length.
        format!(
            "SELECT {{'a': 1}}['{}'].* FROM [1] AS v",
            "z".repeat(20_000)
        ),
    ] {
        let sql = nest(
            &inner,
            "SELECT (SELECT VALUE w FROM ({}) AS w).* FROM [1] AS u",
            4,
        );
        let parsed = partiql_parser::Parser::default().parse(&sql).unwrap();
        let mut problems = Collector::default();
        Planner::default()
            .plan(&session(), &parsed, &mut problems)
            .unwrap();
        let bytes: usize = problems.problems.iter().map(|p| p.message().len()).sum();
        assert!(!problems.problems.is_empty());
        assert!(bytes < 100_000, "{bytes} message bytes");
    }
}

/// 100 sibling star items, each copying `text` (a 20,000-character literal or name, below the
/// parser's debug-build limit on literal length) once per field of a 50-field row. Without the
/// text counted the copies stay far under the budget; with it they pass it.
fn sibling_stars_copying(text_expr: &str) -> String {
    let fields: Vec<String> = (0..50).map(|i| format!("'a{i}': 1")).collect();
    let element = format!(
        "(SELECT VALUE w FROM (SELECT {{'k': {text_expr}, 'r': x}}.r.* FROM [{{{}}}] AS x) AS w)",
        fields.join(", ")
    );
    format!("[{}]", vec![element; 100].join(", "))
}

#[test]
fn long_literals_copied_by_star_items_are_bounded() {
    let sql = sibling_stars_copying(&format!("'{}'", "z".repeat(20_000)));
    assert_eq!(problems_of(&sql), [ProblemCode::LimitExceeded]);
}

#[test]
fn long_symbols_copied_by_star_items_are_bounded() {
    let sql = sibling_stars_copying(&format!("{{x: 1}}.{}", "z".repeat(20_000)));
    assert_eq!(problems_of(&sql), [ProblemCode::LimitExceeded]);
}

#[test]
fn unresolved_names_over_a_wide_binding_are_bounded() {
    // Each unresolved name scans every field in scope.
    let fields: Vec<String> = (0..3000).map(|i| format!("'a{i}': 1")).collect();
    let sql = format!(
        "SELECT VALUE [{}] FROM [{{{}}}] AS x",
        vec!["q"; 1000].join(", "),
        fields.join(", ")
    );
    let problems = problems_of(&sql);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{}",
        problems.len()
    );
}

#[test]
fn the_limit_is_the_only_problem_it_causes() {
    // Columns that exist are not reported as unresolved once the limit trips.
    let cols: Vec<String> = (0..1000).map(|i| format!("c{}", i % 1000)).collect();
    let sql = format!(
        "SELECT VALUE [{}] FROM w1000 AS x",
        vec![cols.join(", "); 3].join(", ")
    );
    let problems = problems_of(&sql);
    assert_eq!(problems, [ProblemCode::LimitExceeded]);
}

/// A catalog named `name` holding one table `t` of `BAG(ROW(a: INT))`.
#[derive(Debug)]
struct Named(String);

impl TypedCatalog for Named {
    fn name(&self) -> &str {
        &self.0
    }

    fn get_table(&self, _session: &Session, name: &Name) -> Option<Table> {
        (name.name() == "t").then(|| Table::new(name.clone(), bag(row(&[("a", int())]))))
    }

    fn resolve_table(&self, _session: &Session, id: &Identifier) -> Option<Name> {
        let head = id.parts().next()?;
        head.matches("t").then(|| Name::of(["t"]).unwrap())
    }

    fn has_namespaces(&self) -> bool {
        false
    }
}

/// The problem codes of `sql` in a session whose catalogs `foo` and `FOO` differ only in case.
fn problems_with_case_twins(sql: &str) -> Vec<ProblemCode> {
    let session = Session::builder()
        .catalog("default")
        .catalogs([
            Arc::new(Tables(vec![])) as Arc<dyn TypedCatalog>,
            Arc::new(Named("foo".into())) as Arc<dyn TypedCatalog>,
            Arc::new(Named("FOO".into())) as Arc<dyn TypedCatalog>,
        ])
        .build()
        .unwrap();
    let parsed = partiql_parser::Parser::default().parse(sql).unwrap();
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session, &parsed, &mut problems)
        .unwrap();
    problems.problems.iter().map(|p| p.code()).collect()
}

#[test]
fn an_ambiguous_catalog_qualifier_is_an_unresolved_name() {
    // A regular `Foo` matches both catalogs: the query's own problem, not an internal error.
    assert_eq!(
        problems_with_case_twins("Foo.t"),
        [ProblemCode::VarRefNotFound]
    );
    // A delimited qualifier picks one catalog.
    assert!(problems_with_case_twins("\"foo\".t").is_empty());
    // When a later lookup resolves the name, nothing is reported.
    assert!(
        problems_with_case_twins("SELECT VALUE Foo.t FROM [{'Foo': {'t': 1}}] AS x").is_empty()
    );
}

#[test]
fn problem_messages_count_toward_the_plan_size() {
    // Many unresolved names, each reported with the (clipped) names in scope.
    let alias = "b".repeat(200);
    let sql = format!(
        "SELECT VALUE [{}] FROM [{{'b': 1}}] AS {alias}",
        vec!["a"; 300_000].join(", ")
    );
    let problems = problems_of(&sql);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{}",
        problems.len()
    );
}

#[test]
fn path_steps_on_absent_values_never_succeed() {
    // NULL and MISSING are typed `Undefined`, which is neither dynamic nor a struct or array.
    assert_eq!(
        problems_of("NULL.a"),
        [ProblemCode::PathSymbolNeverSucceeds]
    );
    assert_eq!(
        problems_of("MISSING['a']"),
        [ProblemCode::PathKeyNeverSucceeds]
    );
    assert_eq!(
        problems_of("NULL[0]"),
        [ProblemCode::PathIndexNeverSucceeds]
    );
    // A failed key step is seen as `Undefined`, so a step after it fails too.
    assert_eq!(
        problems_of("{'a': 1}['b'].c"),
        [
            ProblemCode::PathKeyNeverSucceeds,
            ProblemCode::PathSymbolNeverSucceeds
        ]
    );
}

/// The lines of a plan dump that start (after their indentation) with `prefix`.
fn dump_lines<'a>(dump: &'a str, prefix: &str) -> Vec<&'a str> {
    dump.lines()
        .map(str::trim_start)
        .filter(|l| l.starts_with(prefix))
        .collect()
}

#[test]
fn unnamed_from_sources_are_numbered_per_query_block() {
    // Each source without an alias is numbered by the sources without an alias before it in its
    // query block, across the sides of a join (#789): one named by its binder (`t`) counts, one
    // with an alias (`t AS t`) does not. A nested block counts its own.
    let (p, problems) =
        plan("SELECT VALUE (SELECT VALUE 1 FROM <<1>>) FROM <<{'a': 1}>>, t, <<{'b': 2}>>");
    assert!(problems.is_empty(), "{problems:?}");
    let dump = p.dump();
    let scans = dump_lines(&dump, "left: RelScan")
        .into_iter()
        .chain(dump_lines(&dump, "right: RelScan"))
        .chain(dump_lines(&dump, "input: RelScan"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(scans.contains("Rel[_0: Row{a: Int32}]"), "{dump}");
    assert!(scans.contains("Rel[t: Row{a: Int32, b: String}]"), "{dump}");
    assert!(scans.contains("Rel[_2: Row{b: Int32}]"), "{dump}");
    assert!(scans.contains("Rel[_0: Int32]"), "{dump}");

    let (p, problems) = plan("SELECT VALUE 1 FROM <<{'a': 1}>>, t AS t, <<{'b': 2}>>");
    assert!(problems.is_empty(), "{problems:?}");
    let dump = p.dump();
    assert!(dump.contains("Rel[_0: Row{a: Int32}]"), "{dump}");
    assert!(dump.contains("Rel[_1: Row{b: Int32}]"), "{dump}");
}

#[test]
fn joins_without_outer_references_type_their_condition_over_both_sides() {
    let (p, problems) = plan("SELECT x.a FROM t AS x LEFT JOIN t AS y ON x.a = y.a");
    assert!(problems.is_empty(), "{problems:?}");
    let (_, join) = projection(&p);
    let RelOp::Join { join_type, .. } = join.op() else {
        panic!("not a join: {}", p.dump());
    };
    assert_eq!(*join_type, partiql_ir::JoinType::Left);
    let names: Vec<&str> = join.ty().fields().iter().map(|f| f.name()).collect();
    assert_eq!(names, ["x", "y"]);
    // An outer join does not widen the types of its sides.
    assert_eq!(
        join.ty().fields()[1].ty(),
        &row(&[("a", int()), ("b", string())])
    );
}

#[test]
fn a_right_side_over_the_left_is_a_correlate_with_a_filter() {
    let (p, problems) = plan("SELECT x.a, y FROM t AS x, x.b AS y");
    assert!(problems.is_empty(), "{problems:?}");
    let (_, rel) = projection(&p);
    let RelOp::Correlate {
        right, join_type, ..
    } = rel.op()
    else {
        panic!("not a correlate: {}", p.dump());
    };
    assert_eq!(*join_type, partiql_ir::JoinType::Inner);
    let RelOp::Filter { input, .. } = right.op() else {
        panic!("not a filter: {}", p.dump());
    };
    // The right side sees the left side one scope out.
    let RelOp::Scan { rex, .. } = input.op() else {
        panic!("not a scan: {}", p.dump());
    };
    let RexOp::PathKey { operand, .. } = rex.op() else {
        panic!("not a path: {}", p.dump());
    };
    assert!(
        matches!(
            operand.op(),
            RexOp::Var {
                scope: 1,
                offset: 0,
                ..
            }
        ),
        "{}",
        p.dump()
    );
}

#[test]
fn a_reference_to_the_left_inside_a_nested_join_on_the_right_is_a_correlate() {
    // The right side of a nested inner join, or of a nested correlate, sees one more scope, so a
    // reference to the outer left side from inside it is one level deeper.
    for sql in [
        "SELECT VALUE c FROM t AS a, (SELECT VALUE e FROM t AS d, <<a>> AS e) AS c",
        "SELECT VALUE c FROM t AS a, (SELECT VALUE e FROM t AS d, <<d, a>> AS e) AS c",
        "SELECT VALUE c FROM t AS a, (SELECT VALUE e FROM t AS d LEFT JOIN <<a>> AS e ON TRUE) AS c",
    ] {
        let (p, problems) = plan(sql);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
        let (_, rel) = projection(&p);
        assert!(
            matches!(rel.op(), RelOp::Correlate { .. }),
            "{sql}: not a correlate: {}",
            p.dump()
        );
    }
    // A nested join's right side that refers only to the nested left side does not make the
    // outer join a correlate.
    let sql = "SELECT VALUE c FROM t AS a, (SELECT VALUE e FROM t AS d, <<d>> AS e) AS c";
    let (p, problems) = plan(sql);
    assert!(problems.is_empty(), "{sql}: {problems:?}");
    let (_, rel) = projection(&p);
    assert!(
        matches!(rel.op(), RelOp::Join { .. }),
        "{sql}: not a join: {}",
        p.dump()
    );
}

#[test]
fn a_right_or_full_join_whose_right_side_refers_out_is_a_join() {
    // The right side of a right or full join does not see the left side: what it refers to out
    // of it is an enclosing query's binding, at any depth, and the join is a join.
    for sql in [
        "SELECT VALUE (SELECT VALUE b FROM t AS a RIGHT JOIN <<o>> AS b ON TRUE) FROM t AS o",
        "SELECT VALUE (SELECT VALUE b FROM t AS a FULL JOIN <<o.a>> AS b ON TRUE) FROM t AS o",
        "SELECT VALUE (SELECT VALUE (SELECT VALUE b FROM t AS a RIGHT JOIN <<o>> AS b ON TRUE) \
         FROM t AS p) FROM t AS o",
    ] {
        let (p, problems) = plan(sql);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
        let dump = p.dump();
        assert!(!dump.contains("RelCorrelate"), "{sql}: {dump}");
        assert!(dump.contains("RelJoin"), "{sql}: {dump}");
    }
}

#[test]
fn aggregations_bind_their_calls_then_their_keys() {
    let (p, problems) = plan("SELECT x.a AS k, COUNT(*) AS n, SUM(x.a) FROM t AS x GROUP BY x.a");
    assert!(problems.is_empty(), "{problems:?}");
    let (constructor, agg) = projection(&p);
    let RelOp::Aggregate {
        measures, groups, ..
    } = agg.op()
    else {
        panic!("not an aggregate: {}", p.dump());
    };
    let names: Vec<&str> = agg.ty().fields().iter().map(|f| f.name()).collect();
    assert_eq!(names, ["$agg_0", "$agg_1", "a"]);
    assert_eq!(groups.len(), 1);
    // COUNT(*) counts the literal 1.
    assert_eq!(measures[0].agg().name().name(), "count");
    assert!(matches!(measures[0].args()[0].op(), RexOp::Lit { .. }));
    assert_eq!(measures[1].agg().name().name(), "sum");
    assert_eq!(
        constructor.ty(),
        &row(&[
            ("k", int()),
            ("n", PartiqlShape::of(Static::Int64)),
            ("_1", PartiqlShape::of(Static::Int64))
        ])
    );
}

#[test]
fn an_aggregation_call_outside_the_aggregated_clauses_is_no_scalar_function() {
    // WHERE is not among the clauses whose aggregation calls the query block computes.
    let (_, problems) = plan_unchecked("SELECT a FROM t WHERE COUNT(a) > 1");
    assert!(
        problems.contains(&ProblemCode::FunctionNotFound),
        "{problems:?}"
    );
}

#[test]
fn order_by_sorts_and_the_result_is_an_array() {
    let (p, problems) = plan("SELECT a AS k FROM t ORDER BY k DESC LIMIT 2 OFFSET 1");
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(root(&p).ty(), &array(row(&[("k", int())])));
    let (_, limit) = projection(&p);
    let RelOp::Limit { input, .. } = limit.op() else {
        panic!("not a limit: {}", p.dump());
    };
    let RelOp::Offset { input, .. } = input.op() else {
        panic!("not an offset: {}", p.dump());
    };
    let RelOp::Sort { collations, .. } = input.op() else {
        panic!("not a sort: {}", p.dump());
    };
    // The alias names the item's expression; DESC puts nulls first by default.
    assert!(matches!(collations[0].column().op(), RexOp::PathKey { .. }));
    assert_eq!(collations[0].order(), partiql_ir::Order::Desc);
    assert_eq!(collations[0].nulls(), partiql_ir::Nulls::First);
}

#[test]
fn each_order_by_spec_has_its_order_and_nulls() {
    // ASC is the default order; nulls sort last for ASC and first for DESC unless given.
    use partiql_ir::{Nulls, Order};
    for (spec, order, nulls) in [
        ("", Order::Asc, Nulls::Last),
        ("ASC", Order::Asc, Nulls::Last),
        ("ASC NULLS FIRST", Order::Asc, Nulls::First),
        ("ASC NULLS LAST", Order::Asc, Nulls::Last),
        ("DESC", Order::Desc, Nulls::First),
        ("DESC NULLS FIRST", Order::Desc, Nulls::First),
        ("DESC NULLS LAST", Order::Desc, Nulls::Last),
        ("NULLS FIRST", Order::Asc, Nulls::First),
        ("NULLS LAST", Order::Asc, Nulls::Last),
    ] {
        let sql = format!("SELECT a FROM t ORDER BY a {spec}");
        let (p, problems) = plan(&sql);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
        let (_, sort) = projection(&p);
        let RelOp::Sort { collations, .. } = sort.op() else {
            panic!("not a sort: {}", p.dump());
        };
        assert_eq!(collations[0].order(), order, "{sql}");
        assert_eq!(collations[0].nulls(), nulls, "{sql}");
    }
}

#[test]
fn an_offset_that_is_not_a_number_is_planned_as_a_limit() {
    let (p, problems) = plan_unchecked("SELECT a FROM t OFFSET 'x'");
    assert_eq!(problems, [ProblemCode::TypeUnexpected]);
    let (_, limit) = projection(&p);
    let RelOp::Limit { limit, .. } = limit.op() else {
        panic!("not a limit: {}", p.dump());
    };
    assert!(matches!(limit.op(), RexOp::Error { .. }), "{}", p.dump());
}

#[test]
fn distinct_is_over_the_projection() {
    let (p, problems) = plan("SELECT DISTINCT a FROM t");
    assert!(problems.is_empty(), "{problems:?}");
    let RexOp::Select { input, .. } = root(&p).op() else {
        panic!("not a select: {}", p.dump());
    };
    let RelOp::Distinct { input, .. } = input.op() else {
        panic!("not a distinct: {}", p.dump());
    };
    assert!(matches!(input.op(), RelOp::Project { .. }));
}

#[test]
fn a_select_list_in_an_expression_is_a_scalar_subquery() {
    assert_eq!(ty("SELECT VALUE (SELECT a FROM t) FROM t"), bag(int()));
    // Compared with a row value, it is still a scalar subquery, of its first column.
    let (p, problems) = plan_unchecked("(1, 'x') = (SELECT a, b FROM t)");
    assert_eq!(problems, [ProblemCode::DegreeViolationScalarSubquery]);
    assert!(p.dump().contains("RexSubquery"), "{}", p.dump());
    assert!(p.dump().contains("scalar: true"), "{}", p.dump());
}

#[test]
fn after_an_aggregation_a_name_qualified_like_its_keys_is_a_key() {
    // HAVING is not rewritten by the keys: `x.a` names the key `a`, qualified by `x`.
    let (p, problems) = plan("SELECT COUNT(*) AS n FROM t AS x GROUP BY x.a HAVING x.a > 1");
    assert!(problems.is_empty(), "{problems:?}");
    let (_, filter) = projection(&p);
    let RelOp::Filter { input, .. } = filter.op() else {
        panic!("not a filter: {}", p.dump());
    };
    assert!(matches!(input.op(), RelOp::Aggregate { .. }));
    let dump = p.dump();
    let having = dump.split("predicate:").nth(1).expect("a predicate");
    assert!(
        having.contains("RexVar :: Int32 {scope: 0, offset: 1}"),
        "{dump}"
    );
}

#[test]
fn an_order_by_name_aliasing_several_items_is_ambiguous() {
    // The name is then a variable: `t`'s binding has no `k`, typed as an absent value.
    let (_, problems) = plan_unchecked("SELECT a AS k, b AS K FROM t ORDER BY k");
    assert_eq!(
        problems.first(),
        Some(&ProblemCode::VarRefAmbiguous),
        "{problems:?}"
    );
    // A delimited name matches by case.
    let (_, problems) = plan("SELECT a AS k, b AS K FROM t ORDER BY \"k\"");
    assert!(problems.is_empty(), "{problems:?}");
}

#[test]
fn select_star_with_group_by_is_the_struct_of_the_keys() {
    assert_eq!(
        ty("SELECT * FROM t AS x GROUP BY x.a, x.b AS c"),
        bag(row(&[("a", int()), ("c", string())]))
    );
}

/// `n` items made by `item(i)`, comma-separated.
fn items(n: usize, item: impl Fn(usize) -> String) -> String {
    (0..n).map(item).collect::<Vec<_>>().join(", ")
}

#[test]
fn comparing_a_projection_with_many_group_keys_is_bounded() {
    let sql = format!(
        "SELECT {} FROM t GROUP BY {}",
        items(2000, |i| format!("1 AS c{i}")),
        items(2000, |i| format!("t.a AS k{i}"))
    );
    let (_, problems) = plan_unchecked(&sql);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{problems:?}"
    );
}

#[test]
fn looking_many_order_by_names_up_among_many_aliases_is_bounded() {
    let sql = format!(
        "SELECT {} FROM t ORDER BY {}",
        items(2000, |i| format!("t.a AS c{i}")),
        items(2000, |i| format!("c{i}"))
    );
    let (_, problems) = plan_unchecked(&sql);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{problems:?}"
    );
}

#[test]
fn looking_many_names_up_among_many_group_keys_is_bounded() {
    let sql = format!(
        "SELECT VALUE 1 FROM t GROUP BY {} ORDER BY {}",
        items(2000, |i| format!("t.a AS k{i}")),
        items(2000, |_| "k1999".to_string())
    );
    let (_, problems) = plan_unchecked(&sql);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{problems:?}"
    );
}

#[test]
fn group_keys_in_nested_query_blocks_are_substituted_unless_rebound() {
    // A nested block's own binding is not the outer key, even when written like it.
    let shadowed =
        "SELECT VALUE (SELECT VALUE s.a FROM <<{'a': 'str'}>> AS s) FROM t AS s GROUP BY s.a";
    assert_eq!(ty(shadowed), bag(bag(string())));
    let renamed =
        "SELECT VALUE (SELECT VALUE s.a FROM <<{'a': 'str'}>> AS s) FROM t AS s GROUP BY s.a AS k";
    assert_eq!(ty(renamed), bag(bag(string())));
    // A nested block reads an outer key it does not rebind, by any key: a path, an aliased path
    // or an expression.
    for sql in [
        "SELECT VALUE (SELECT VALUE u.b FROM t AS u WHERE u.a = x.a) FROM t AS x GROUP BY x.a",
        "SELECT VALUE (SELECT VALUE u.b FROM t AS u WHERE u.a = x.a) FROM t AS x GROUP BY x.a AS k",
        "SELECT VALUE (SELECT VALUE u.b FROM t AS u WHERE u.a = x.a + 1) FROM t AS x \
         GROUP BY x.a + 1",
    ] {
        assert_eq!(ty(sql), bag(bag(string())), "{sql}");
    }
}

#[test]
fn an_order_by_alias_of_a_grouped_item_is_the_item_as_written() {
    // The copy is not substituted by the GROUP BY keys: in the reference typing results
    // (tpc_ds/query03 and /query52) such a copy is an error node. Here a name the aggregation
    // hides is unresolved, with this planner's problem for an unresolved variable.
    let sql = "SELECT y.a AS k FROM t AS x, t AS y GROUP BY x.b, y.a ORDER BY k";
    let (_, problems) = plan(sql);
    assert_eq!(problems, [ProblemCode::VarRefNotFound], "{sql}");
    let sql = "SELECT a + 1 AS x FROM t GROUP BY a + 1 ORDER BY x";
    let (_, problems) = plan(sql);
    assert_eq!(
        problems,
        [ProblemCode::VarRefNotFound, ProblemCode::AlwaysMissing],
        "{sql}"
    );
    // The projection itself reads the keys.
    let sql = "SELECT y.a AS k FROM t AS x, t AS y GROUP BY x.b, y.a";
    assert_eq!(ty(sql), bag(row(&[("k", int())])));
}

#[test]
fn a_nested_block_does_not_capture_a_substituted_key() {
    // A substituted key is a variable of the key's alias: a nested block that binds the alias
    // itself keeps the key as written.
    let sql = "SELECT VALUE (SELECT VALUE x.a FROM t AS a) FROM t AS x GROUP BY x.a";
    assert_eq!(ty(sql), bag(bag(int())), "{sql}");
    let sql = "SELECT VALUE (SELECT VALUE x.a FROM t AS k) FROM t AS x GROUP BY x.a AS k";
    // The key stays as written there, and `x` is hidden by the aggregation.
    let (_, problems) = plan(sql);
    assert_eq!(problems, [ProblemCode::VarRefNotFound], "{sql}");
}

#[test]
fn a_substituted_key_reads_a_binding_not_a_table() {
    // The variable reads a binding, never a table (`t` is one).
    let sql = "SELECT VALUE (SELECT VALUE v FROM x.a AS v) FROM t AS x GROUP BY x.a AS t";
    assert_eq!(ty(sql), bag(bag(int())), "{sql}");
}

#[test]
fn a_key_that_holds_a_query_is_not_substituted_where_its_names_are_rebound() {
    let sql = "SELECT VALUE (SELECT VALUE (SELECT VALUE COUNT(*) FROM t AS u WHERE u.a = x.a) \
               FROM <<{'a': 'str'}>> AS x) FROM t AS x \
               GROUP BY (SELECT VALUE COUNT(*) FROM t AS u WHERE u.a = x.a) AS g";
    let (p, _) = plan_unchecked(sql);
    let dump = p.dump();
    assert_eq!(dump.matches("RexSelect").count(), 4, "{sql}\n{dump}");
}

#[test]
fn select_star_with_group_by_keeps_its_field_names() {
    // A key equal to a field name's literal does not replace the name.
    assert_eq!(
        ty("SELECT * FROM t GROUP BY t.a, 'a'"),
        bag(row(&[("a", int()), ("_2", string())]))
    );
}

#[test]
fn looking_long_names_up_is_bounded_by_their_length() {
    let name = |i: usize| format!("{}{i}", "p".repeat(1000));
    let sql = format!(
        "SELECT {} FROM t ORDER BY {}",
        items(1400, |i| format!("t.a AS {}", name(i))),
        items(1400, name)
    );
    let (_, problems) = plan_unchecked(&sql);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{problems:?}"
    );
    let sql = format!(
        "SELECT VALUE 1 FROM t GROUP BY {} ORDER BY {}",
        items(1400, |i| format!("t.a AS {}", name(i))),
        items(1400, name)
    );
    let (_, problems) = plan_unchecked(&sql);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{problems:?}"
    );
}

#[test]
fn ordering_by_an_alias_many_times_is_bounded() {
    let sql = format!(
        "SELECT [{}] AS c FROM t ORDER BY {}",
        items(20000, |_| "1".to_string()),
        items(8000, |_| "c".to_string())
    );
    // Each copy of the item counts toward the limit before the next is made.
    assert_eq!(conversion_limit(&sql), Some(true), "{sql:.80}");
}

#[test]
fn ordering_by_the_alias_of_an_aggregation_many_times_is_bounded() {
    // Each copy of the item is a new aggregation call, which counts as well.
    let sql = format!(
        "SELECT SUM([{}]) AS c FROM t ORDER BY {}",
        items(20000, |_| "1".to_string()),
        items(8000, |_| "c".to_string())
    );
    assert_eq!(conversion_limit(&sql), Some(true), "{sql:.80}");
}

/// Whether planning `sql` reports the plan-size limit, and if so whether converting the query
/// reached it (so the rest of the copies were not built), or `None` when it is not reported.
fn conversion_limit(sql: &str) -> Option<bool> {
    let parsed = partiql_parser::Parser::default()
        .parse(sql)
        .expect("parses");
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    problems
        .problems
        .iter()
        .find(|p| p.code() == ProblemCode::LimitExceeded)
        .map(|p| p.message().contains("too much work"))
}

#[test]
fn an_alias_copy_counts_toward_the_plan_twice() {
    // A copy is held twice, untyped and typed, where the same plan written out in full holds
    // only its typed nodes past the query text: the copy counts toward the limit for both.
    let list = format!("[{}]", items(400_000, |_| "1".to_string()));
    let aliased = format!("SELECT {list} AS c FROM t ORDER BY c");
    let written = format!("SELECT {list} AS c FROM t ORDER BY {list}");
    assert_eq!(conversion_limit(&written), None);
    assert!(conversion_limit(&aliased).is_some());
}

#[test]
fn nested_alias_copies_are_bounded_by_one_budget() {
    // Each level copies the level below once per ORDER BY key: the copies grow as
    // (keys + 1) ^ depth from a few hundred bytes of text, and the copies, the typed plan and
    // the conversion's work share the one limit.
    let nested = |depth: usize| {
        let mut e = "x.a".to_string();
        for _ in 0..depth {
            e = format!("(SELECT {e} AS a FROM t AS x ORDER BY a, a, a, a, a)");
        }
        format!("SELECT VALUE {e} FROM t AS x")
    };
    assert_eq!(conversion_limit(&nested(5)), None);
    let deep = nested(7);
    assert!(deep.len() < 400, "{}", deep.len());
    assert!(conversion_limit(&deep).is_some());
}

#[test]
fn a_long_key_name_is_not_charged_without_a_nested_block() {
    // The names of nested blocks are compared with the keys' first names only where there is
    // a nested block.
    let name = "n".repeat(64 * 1024);
    let list = format!("[{}]", items(1100, |_| "1".to_string()));
    let sql = format!("SELECT VALUE {list} FROM t AS {name} GROUP BY {name}.a");
    assert_eq!(conversion_limit(&sql), None);
}

#[test]
fn a_key_read_as_an_implicit_attribute_is_not_captured_from_a_nested_source() {
    // `a` names no FROM source of the grouped block: it is a field of one. In a nested block
    // with sources of its own, `a` may be a field of those, so the key stays as written there.
    let sql =
        "SELECT VALUE (SELECT VALUE a FROM <<{'a': 'str'}>> AS y) FROM t AS x GROUP BY a AS k";
    assert_eq!(ty(sql), bag(bag(string())), "{sql}");
}

#[test]
fn a_scalar_subquery_over_rows_of_unknown_columns_is_dynamic() {
    // A star over a source of open structs is typed DYNAMIC (each row is `CASE WHEN x IS STRUCT
    // THEN x ELSE ..`), so the subquery is DYNAMIC: its degree is known only at run time.
    let sql = "SELECT a FROM t WHERE a = (SELECT * FROM opens)";
    let (p, problems) = plan_unchecked(sql);
    assert!(problems.is_empty(), "{sql}: {problems:?}");
    let dump = p.dump();
    assert!(dump.contains("RexSubquery :: Dynamic"), "{dump}");
}

#[test]
fn an_aggregation_binds_the_calls_of_the_projection_having_and_order_by_in_order() {
    let sql = "SELECT SUM(a) FROM t GROUP BY b HAVING COUNT(*) > 1 ORDER BY MAX(a)";
    let (p, problems) = plan(sql);
    assert!(problems.is_empty(), "{problems:?}");
    let dump = p.dump();
    let agg = dump
        .lines()
        .find(|l| l.contains("RelAggregate ::"))
        .expect("an aggregation");
    assert!(
        agg.contains("Rel[$agg_0: Int64, $agg_1: Int64, $agg_2: Int32, b: String]"),
        "{dump}"
    );
    let calls: Vec<&str> = dump
        .lines()
        .filter_map(|l| l.split("RoutineRef {name: \"$system\".\"").nth(1))
        .filter_map(|l| l.split('"').next())
        .filter(|n| ["sum", "count", "max"].contains(n))
        .collect();
    assert_eq!(calls, ["sum", "count", "max"], "{dump}");
    // HAVING reads `$agg_1` and ORDER BY `$agg_2`.
    let having = dump.split("predicate:").nth(1).expect("a predicate");
    let having = having.split("collations").next().unwrap_or(having);
    assert!(
        having.contains("RexVar :: Int64 {scope: 0, offset: 1}"),
        "{dump}"
    );
    let order = dump.split("collations[0]").nth(1).expect("a sort key");
    assert!(
        order
            .lines()
            .nth(1)
            .is_some_and(|l| l.contains("RexVar :: Int32 {scope: 0, offset: 2}")),
        "{dump}"
    );
}

#[test]
fn an_aggregation_without_group_by_and_its_flags() {
    // Without GROUP BY the block is one group; DISTINCT is the measure's flag. An UNKNOWN
    // argument takes the DYNAMIC overload and is passed as it is, with no cast, as the reference
    // typing results record for an unresolved argument (`tpc_ds/query03`,
    // `schema_inferencer/aggs-01`); no record has a NULL or MISSING literal argument.
    let (p, problems) = plan("SELECT COUNT(*) AS n, COUNT(DISTINCT a) AS d FROM t");
    assert!(problems.is_empty(), "{problems:?}");
    let (_, agg) = projection(&p);
    let RelOp::Aggregate {
        measures, groups, ..
    } = agg.op()
    else {
        panic!("not an aggregate: {}", p.dump());
    };
    assert!(groups.is_empty());
    assert!(!measures[0].is_distinct());
    assert!(measures[1].is_distinct());
    let (p, problems) = plan("SELECT SUM(NULL) AS s, SUM(MISSING) AS m FROM t");
    assert!(problems.is_empty(), "{problems:?}");
    let (_, agg) = projection(&p);
    let RelOp::Aggregate { measures, .. } = agg.op() else {
        panic!("not an aggregate: {}", p.dump());
    };
    for m in measures {
        assert_eq!(m.agg().specific(), "sum(DYNAMIC)", "{}", p.dump());
        assert_eq!(m.agg().params(), [PartiqlShape::Dynamic], "{}", p.dump());
        assert!(
            matches!(m.args()[0].op(), RexOp::Lit { .. }),
            "{}",
            p.dump()
        );
    }
    // So does a VARIANT argument (no record has one).
    let (p, problems) = plan("SELECT SUM(x.v) AS s FROM variants AS x");
    assert!(problems.is_empty(), "{problems:?}");
    let (_, agg) = projection(&p);
    let RelOp::Aggregate { measures, .. } = agg.op() else {
        panic!("not an aggregate: {}", p.dump());
    };
    assert_eq!(measures[0].agg().specific(), "sum(DYNAMIC)", "{}", p.dump());
    assert_eq!(
        measures[0].agg().params(),
        [PartiqlShape::Dynamic],
        "{}",
        p.dump()
    );
    let arg = &measures[0].args()[0];
    assert!(
        matches!(arg.op(), RexOp::PathKey { .. } | RexOp::PathSymbol { .. }),
        "{}",
        p.dump()
    );
    assert_eq!(arg.ty().kind(), Some(ShapeKind::Variant), "{}", p.dump());
}

#[test]
fn count_without_arguments_is_count_of_star() {
    // The parser takes `COUNT()`; it is planned as `COUNT(*)`, the count of the literal 1.
    let (a, problems) = plan("SELECT COUNT() AS n FROM t");
    assert!(problems.is_empty(), "{problems:?}");
    let (b, _) = plan("SELECT COUNT(*) AS n FROM t");
    assert_eq!(a.dump(), b.dump());
}

#[test]
fn a_limit_or_offset_of_null_missing_or_dynamic_is_unexpected() {
    // Only a number is a LIMIT or OFFSET: not NULL, MISSING or a DYNAMIC value.
    for clause in ["LIMIT", "OFFSET"] {
        for (value, found) in [
            ("NULL", "UNKNOWN"),
            ("MISSING", "UNKNOWN"),
            ("x.a", "DYNAMIC"),
        ] {
            let sql = format!("SELECT x.a FROM anything AS x {clause} {value}");
            let parsed = partiql_parser::Parser::default()
                .parse(&sql)
                .expect("parses");
            let mut problems = Collector::default();
            Planner::default()
                .plan(&session(), &parsed, &mut problems)
                .unwrap();
            let codes: Vec<ProblemCode> = problems.problems.iter().map(|p| p.code()).collect();
            assert_eq!(codes, [ProblemCode::TypeUnexpected], "{sql}");
            let message = problems.problems[0].message();
            assert_eq!(
                message,
                format!("{clause} expects a number, found {found}"),
                "{sql}"
            );
        }
    }
}

#[test]
fn after_an_aggregation_a_name_qualified_by_another_keys_source_is_not_a_key() {
    // The aggregation's bindings are all qualified by its first key's qualifier: a name
    // qualified by another key's source does not name that key. The reference typing results
    // show this half: in tpc_ds/query03 and /query52 the ORDER BY name of the key
    // `item.i_brand_id` (after `dt.d_year`) does not name the key.
    let sql = "SELECT COUNT(*) AS n FROM t AS t1, t AS t2 GROUP BY t1.a, t2.b HAVING t2.b = 'x'";
    let (_, problems) = plan_unchecked(sql);
    assert!(
        problems.contains(&ProblemCode::VarRefNotFound),
        "{sql}: {problems:?}"
    );
}

/// The root of `sql`'s plan, with the problems `expected`.
fn planned(sql: &str, expected: &[ProblemCode]) -> Plan {
    let (p, problems) = plan(sql);
    assert_eq!(problems, expected, "{sql}");
    p
}

#[test]
fn set_operations_are_typed_by_the_column_supertypes() {
    let p = planned("SELECT a FROM t UNION ALL SELECT a FROM t", &[]);
    assert_eq!(root(&p).ty(), &bag(row(&[("a", int())])));
    let RexOp::Select { input, .. } = root(&p).op() else {
        panic!("{}", p.dump());
    };
    assert!(
        matches!(input.op(), RelOp::Union { all: true, .. }),
        "{}",
        p.dump()
    );
    // Each kind carries its `ALL` flag, nested sides too.
    for (sql, want) in [
        ("SELECT a FROM t INTERSECT ALL SELECT a FROM t", true),
        ("SELECT a FROM t EXCEPT ALL SELECT a FROM t", true),
        ("SELECT a FROM t UNION SELECT a FROM t", false),
        ("SELECT a FROM t INTERSECT DISTINCT SELECT a FROM t", false),
        ("SELECT a FROM t EXCEPT SELECT a FROM t", false),
    ] {
        let p = planned(sql, &[]);
        let RexOp::Select { input, .. } = root(&p).op() else {
            panic!("{}", p.dump());
        };
        let all = match input.op() {
            RelOp::Union { all, .. } | RelOp::Intersect { all, .. } | RelOp::Except { all, .. } => {
                *all
            }
            _ => panic!("{}", p.dump()),
        };
        assert_eq!(all, want, "{sql}");
    }
    let p = planned(
        "(SELECT a FROM t EXCEPT ALL SELECT a FROM t) UNION SELECT CAST(a AS BIGINT) AS a FROM t",
        &[],
    );
    let RexOp::Select { input, .. } = root(&p).op() else {
        panic!("{}", p.dump());
    };
    let RelOp::Union {
        left, all: false, ..
    } = input.op()
    else {
        panic!("{}", p.dump());
    };
    assert!(
        matches!(left.op(), RelOp::Except { all: true, .. }),
        "{}",
        p.dump()
    );
    // Columns of other names are named `_`, on both sides.
    assert_eq!(
        ty("SELECT a FROM t INTERSECT SELECT a AS z FROM t"),
        bag(row(&[("_", int())]))
    );
    // A side of another type is cast to the supertype.
    let p = planned("SELECT a FROM t EXCEPT SELECT i AS a FROM nums", &[]);
    let numeric = PartiqlShape::of(Static::NumericP(12, 2));
    assert_eq!(root(&p).ty(), &bag(row(&[("a", numeric.clone())])));
    let RexOp::Select { input, .. } = root(&p).op() else {
        panic!("{}", p.dump());
    };
    let RelOp::Except { left, .. } = input.op() else {
        panic!("{}", p.dump());
    };
    let RelOp::Project { projections, .. } = left.op() else {
        panic!("{}", p.dump());
    };
    let RexOp::Struct { fields, .. } = projections[0].op() else {
        panic!("{}", p.dump());
    };
    let RexOp::Cast { .. } = fields[0].value().op() else {
        panic!("{}", p.dump());
    };
    assert_eq!(fields[0].value().ty(), &numeric);
    // Nested set operations, in parentheses or not.
    assert_eq!(
        ty("(SELECT a FROM t UNION SELECT a FROM t) INTERSECT SELECT a FROM t"),
        bag(row(&[("a", int())]))
    );
    assert_eq!(
        ty("SELECT DISTINCT a FROM t UNION SELECT a FROM t EXCEPT SELECT a FROM t"),
        bag(row(&[("a", int())]))
    );
}

#[test]
fn set_operations_without_common_column_types_stop_typing() {
    for sql in [
        // No supertype.
        "SELECT a FROM t UNION SELECT b AS a FROM t",
        // Another number of columns.
        "SELECT a FROM t EXCEPT SELECT a, b FROM t",
        // A DYNAMIC column.
        "SELECT x.a FROM anything AS x INTERSECT SELECT a FROM t",
    ] {
        let p = planned(
            sql,
            &[
                ProblemCode::SetOpSchemaIncompatible,
                ProblemCode::InternalError,
            ],
        );
        assert!(matches!(root(&p).op(), RexOp::Error { .. }), "{}", p.dump());
    }
    // As in the reference typing results (`tpc_ds/query33`), typing goes on to the enclosing
    // set operation, whose failed side has no columns, and stops at the `SELECT VALUE` over
    // them: the problems of the other side are reported, then a second
    // SET_OP_SCHEMA_INCOMPATIBLE.
    planned(
        "SELECT a FROM t UNION SELECT b FROM t UNION SELECT nope FROM t",
        &[
            ProblemCode::SetOpSchemaIncompatible,
            ProblemCode::VarRefNotFound,
            ProblemCode::SetOpSchemaIncompatible,
            ProblemCode::InternalError,
        ],
    );
    // Two failed sides have the same (no) columns: one problem each, none for the outer one.
    planned(
        "(SELECT a FROM t UNION SELECT b FROM t) UNION (SELECT a FROM t UNION SELECT b FROM t)",
        &[
            ProblemCode::SetOpSchemaIncompatible,
            ProblemCode::SetOpSchemaIncompatible,
            ProblemCode::InternalError,
        ],
    );
    // Past the `SELECT VALUE`, typing stops: a later problem is not reported.
    planned(
        "SELECT y.a FROM (SELECT a FROM t UNION SELECT b FROM t) AS y WHERE nope",
        &[
            ProblemCode::SetOpSchemaIncompatible,
            ProblemCode::InternalError,
        ],
    );
}

/// The set operation under the `SELECT VALUE` of a plan, and its `outer` and `all` flags.
fn set_op_of(p: &Plan) -> (&Rel, bool, bool) {
    let RexOp::Select { input, .. } = root(p).op() else {
        panic!("{}", p.dump());
    };
    let flags = match input.op() {
        RelOp::Union { all, outer, .. }
        | RelOp::Intersect { all, outer, .. }
        | RelOp::Except { all, outer, .. } => (*outer, *all),
        _ => panic!("{}", p.dump()),
    };
    (input, flags.0, flags.1)
}

/// The kind of a set operation: `Union`, `Intersect` or `Except`.
fn kind_of(rel: &Rel) -> &'static str {
    match rel.op() {
        RelOp::Union { .. } => "Union",
        RelOp::Intersect { .. } => "Intersect",
        RelOp::Except { .. } => "Except",
        _ => panic!("not a set operation: {rel:?}"),
    }
}

/// The two sides of a set operation.
fn sides(rel: &Rel) -> (&Rel, &Rel) {
    match rel.op() {
        RelOp::Union { left, right, .. }
        | RelOp::Intersect { left, right, .. }
        | RelOp::Except { left, right, .. } => (left, right),
        _ => panic!("not a set operation: {rel:?}"),
    }
}

/// Whether a side's projection casts any value (a field of its row too).
fn casts(side: &Rel) -> bool {
    let RelOp::Project { projections, .. } = side.op() else {
        panic!("not a projection: {side:?}");
    };
    projections.iter().any(|p| match p.op() {
        RexOp::Cast { .. } => true,
        RexOp::Struct { fields, .. } => fields
            .iter()
            .any(|f| matches!(f.value().op(), RexOp::Cast { .. })),
        _ => false,
    })
}

#[test]
fn outer_set_operations_skip_the_column_checks_and_keep_their_sides() {
    // Each kind is planned as itself and carries its OUTER and ALL flags, with no problem and
    // no cast.
    for (sql, kind, want) in [
        (
            "SELECT a FROM t OUTER UNION SELECT a FROM t",
            "Union",
            false,
        ),
        (
            "SELECT a FROM t OUTER UNION ALL SELECT a FROM t",
            "Union",
            true,
        ),
        (
            "SELECT a FROM t OUTER INTERSECT SELECT a FROM t",
            "Intersect",
            false,
        ),
        (
            "SELECT a FROM t OUTER INTERSECT ALL SELECT a FROM t",
            "Intersect",
            true,
        ),
        (
            "SELECT a FROM t OUTER EXCEPT SELECT a FROM t",
            "Except",
            false,
        ),
        (
            "SELECT a FROM t OUTER EXCEPT ALL SELECT a FROM t",
            "Except",
            true,
        ),
    ] {
        let p = planned(sql, &[]);
        assert_eq!(root(&p).ty(), &bag(row(&[("a", int())])), "{sql}");
        let (rel, outer, all) = set_op_of(&p);
        assert_eq!(kind_of(rel), kind, "{sql}");
        assert_eq!((outer, all), (true, want), "{sql}");
    }
    // OUTER UNION: a column of one type on both sides has that type; else it is DYNAMIC. The
    // sides are neither checked nor cast, so a column with no common type, another number of
    // columns, other names or fields in another order are no problem.
    for sql in [
        "SELECT a FROM t OUTER UNION SELECT b AS a FROM t",
        "SELECT a FROM t OUTER UNION SELECT a, b FROM t",
        "SELECT a FROM t OUTER UNION SELECT a AS z FROM t",
        "SELECT a, b FROM t OUTER UNION SELECT b, a FROM t",
        // The same fields in another order.
        "SELECT a, a AS b FROM t OUTER UNION SELECT a AS b, a FROM t",
        "SELECT a FROM t OUTER UNION SELECT i AS a FROM nums",
    ] {
        let p = planned(sql, &[]);
        assert_eq!(root(&p).ty(), &bag(PartiqlShape::Dynamic), "{sql}");
        let (rel, _, _) = set_op_of(&p);
        let (left, right) = sides(rel);
        assert!(!casts(left) && !casts(right), "{sql}: {}", p.dump());
    }
    // OUTER INTERSECT and EXCEPT have the left side's columns.
    for sql in [
        "SELECT a FROM t OUTER INTERSECT SELECT b AS a FROM t",
        "SELECT a FROM t OUTER EXCEPT ALL SELECT a, b FROM t",
        "SELECT a FROM t OUTER INTERSECT SELECT i AS z FROM nums",
    ] {
        let p = planned(sql, &[]);
        assert_eq!(root(&p).ty(), &bag(row(&[("a", int())])), "{sql}");
        let (rel, _, _) = set_op_of(&p);
        let (left, right) = sides(rel);
        assert!(!casts(left) && !casts(right), "{sql}: {}", p.dump());
    }
    // A column that is DYNAMIC is no problem either.
    assert_eq!(
        ty("SELECT x.a FROM anything AS x OUTER UNION SELECT x.a FROM anything AS x"),
        bag(row(&[("a", PartiqlShape::Dynamic)]))
    );
}

#[test]
fn an_outer_set_operation_under_another_one_is_retyped_with_its_sides() {
    // The enclosing UNION casts the OUTER UNION's sides to its column types, and keeps the
    // OUTER flag.
    let p = planned(
        "(SELECT a FROM t OUTER UNION ALL SELECT a FROM t) UNION SELECT CAST(a AS BIGINT) AS a FROM t",
        &[],
    );
    assert_eq!(
        root(&p).ty(),
        &bag(row(&[("a", PartiqlShape::of(Static::Int64))]))
    );
    let (rel, outer, _) = set_op_of(&p);
    assert!(!outer, "{}", p.dump());
    let (nested, _) = sides(rel);
    assert!(
        matches!(
            nested.op(),
            RelOp::Union {
                outer: true,
                all: true,
                ..
            }
        ),
        "{}",
        p.dump()
    );
    let (left, right) = sides(nested);
    assert!(casts(left) && casts(right), "{}", p.dump());
    // An OUTER side of another column type than the other side fails the enclosing operation.
    planned(
        "(SELECT a FROM t OUTER UNION SELECT b AS a FROM t) UNION SELECT a FROM t",
        &[
            ProblemCode::SetOpSchemaIncompatible,
            ProblemCode::InternalError,
        ],
    );
    // So does one whose rows have the same fields in another order.
    planned(
        "(SELECT a, a AS b FROM t OUTER UNION SELECT a AS b, a FROM t) UNION SELECT a, a AS b FROM t",
        &[
            ProblemCode::SetOpSchemaIncompatible,
            ProblemCode::InternalError,
        ],
    );
    // An OUTER side whose own sides differ in type is not retyped yet.
    let sql = "(SELECT a FROM t OUTER INTERSECT SELECT b AS a FROM t) UNION SELECT a FROM t";
    let (_, problems) = plan(sql);
    assert_eq!(problems, [ProblemCode::NotImplemented]);
    let why = message_of(sql, ProblemCode::NotImplemented);
    assert!(
        why.contains("an OUTER set operation whose sides differ in type"),
        "{why}"
    );
    // Each OUTER kind keeps its OUTER and ALL flags when retyped.
    for (sql, want) in [
        (
            "(SELECT a FROM t OUTER INTERSECT ALL SELECT a FROM t) UNION SELECT CAST(a AS BIGINT) AS a FROM t",
            "Intersect",
        ),
        (
            "(SELECT a FROM t OUTER EXCEPT ALL SELECT a FROM t) UNION SELECT CAST(a AS BIGINT) AS a FROM t",
            "Except",
        ),
    ] {
        let p = planned(sql, &[]);
        let (rel, _, _) = set_op_of(&p);
        let (nested, _) = sides(rel);
        let got = match nested.op() {
            RelOp::Intersect {
                outer: true,
                all: true,
                ..
            } => "Intersect",
            RelOp::Except {
                outer: true,
                all: true,
                ..
            } => "Except",
            _ => panic!("{sql}: {}", p.dump()),
        };
        assert_eq!(got, want, "{sql}");
        let (left, right) = sides(nested);
        assert!(casts(left) && casts(right), "{sql}: {}", p.dump());
    }
}

#[test]
fn an_outer_set_operation_under_another_outer_one_is_not_retyped() {
    // An OUTER side of an OUTER operation is neither checked nor cast.
    let p = planned(
        "(SELECT a FROM t OUTER UNION SELECT b AS a FROM t) OUTER UNION SELECT a FROM t",
        &[],
    );
    assert_eq!(root(&p).ty(), &bag(PartiqlShape::Dynamic));
    let (rel, outer, _) = set_op_of(&p);
    assert!(outer, "{}", p.dump());
    let (nested, right) = sides(rel);
    let (l, r) = sides(nested);
    assert!(!casts(l) && !casts(r) && !casts(right), "{}", p.dump());
    // OUTER INTERSECT has its left side's columns, here the OUTER UNION's DYNAMIC one.
    assert_eq!(
        ty("(SELECT a FROM t OUTER UNION SELECT b AS a FROM t) OUTER INTERSECT SELECT a FROM t"),
        bag(PartiqlShape::Dynamic)
    );
}

#[test]
fn outer_union_sides_are_one_column_of_the_same_name() {
    // `SELECT *` and nested set operations are sides of one column too, so an OUTER UNION of
    // them is typed, not NOT_IMPLEMENTED.
    for sql in [
        "SELECT * FROM t OUTER UNION SELECT a FROM t",
        "SELECT a FROM t OUTER UNION (SELECT a FROM t UNION SELECT a FROM t)",
        "(SELECT * FROM t OUTER UNION SELECT a FROM t) OUTER UNION SELECT DISTINCT b FROM t",
    ] {
        let p = planned(sql, &[]);
        let (rel, _, _) = set_op_of(&p);
        let (left, right) = sides(rel);
        for side in [rel, left, right] {
            let names: Vec<_> = side.ty().fields().iter().map(|f| f.name()).collect();
            assert_eq!(names, ["_1"], "{sql}: {}", p.dump());
        }
    }
}

/// The message of the problem of `code` that planning `sql` reports.
fn message_of(sql: &str, code: ProblemCode) -> String {
    let parsed = partiql_parser::Parser::default().parse(sql).expect(sql);
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    problems
        .problems
        .iter()
        .find(|p| p.code() == code)
        .map(|p| p.message().to_string())
        .unwrap_or_else(|| panic!("{sql}: no {code:?}"))
}

#[test]
fn outer_set_operations_over_a_failed_side() {
    // A failed side has no columns. OUTER INTERSECT and EXCEPT have the left side's: none
    // when it is the left side that failed, and the `SELECT VALUE` over them stops typing.
    let fail = "(SELECT a FROM t UNION SELECT b FROM t)";
    planned(
        &format!("{fail} OUTER EXCEPT SELECT a FROM t"),
        &[
            ProblemCode::SetOpSchemaIncompatible,
            ProblemCode::InternalError,
        ],
    );
    planned(
        &format!("{fail} OUTER INTERSECT SELECT a FROM t"),
        &[
            ProblemCode::SetOpSchemaIncompatible,
            ProblemCode::InternalError,
        ],
    );
    let why = message_of(
        &format!("{fail} OUTER INTERSECT SELECT a FROM t"),
        ProblemCode::InternalError,
    );
    assert!(
        why.contains("an OUTER INTERSECT over a failed set operation"),
        "{why}"
    );
    // A failed right side leaves them typed by the left side.
    for kind in ["INTERSECT", "EXCEPT"] {
        let sql = format!("SELECT a FROM t OUTER {kind} {fail}");
        let p = planned(&sql, &[ProblemCode::SetOpSchemaIncompatible]);
        assert_eq!(root(&p).ty(), &bag(row(&[("a", int())])), "{sql}");
    }
    // An OUTER UNION of two failed sides has no columns either.
    planned(
        &format!("{fail} OUTER UNION {fail}"),
        &[
            ProblemCode::SetOpSchemaIncompatible,
            ProblemCode::SetOpSchemaIncompatible,
            ProblemCode::InternalError,
        ],
    );
    // The internal error names the OUTER operation's own cause: it checked no column types.
    let why = message_of(
        &format!("{fail} OUTER EXCEPT SELECT a FROM t"),
        ProblemCode::InternalError,
    );
    assert!(
        why.contains("an OUTER EXCEPT over a failed set operation"),
        "{why}"
    );
    let why = message_of(
        &format!("{fail} OUTER UNION {fail}"),
        ProblemCode::InternalError,
    );
    assert!(
        why.contains("an OUTER UNION of two failed set operations"),
        "{why}"
    );
    // A set operation that is not OUTER keeps its cause.
    let why = message_of(fail, ProblemCode::InternalError);
    assert!(
        why.contains("whose sides have no common column types"),
        "{why}"
    );
    // One with one failed side is not typed yet.
    for sql in [
        format!("SELECT a FROM t OUTER UNION {fail}"),
        format!("{fail} OUTER UNION SELECT a FROM t"),
    ] {
        let (_, problems) = plan(&sql);
        assert_eq!(
            problems,
            [
                ProblemCode::SetOpSchemaIncompatible,
                ProblemCode::NotImplemented
            ],
            "{sql}"
        );
    }
}

#[test]
fn set_operations_of_other_forms_are_reported() {
    for sql in [
        "SELECT VALUE a FROM t UNION SELECT VALUE a FROM t",
        "1 IN (SELECT a FROM t UNION SELECT a FROM t)",
        "[(SELECT a FROM t UNION SELECT a FROM t)]",
    ] {
        let (_, problems) = plan(sql);
        assert!(
            !problems.is_empty() && problems.iter().all(|c| *c == ProblemCode::NotImplemented),
            "{sql}: {problems:?}"
        );
    }
}

/// The exclusions of a `SELECT` plan, and the type of the rows the projection reads.
fn exclusions(plan: &Plan) -> (&[partiql_ir::Exclusion], &partiql_ir::RelType) {
    let (_, input) = projection(plan);
    let RelOp::Exclude { exclusions, .. } = input.op() else {
        panic!("no exclude: {}", plan.dump());
    };
    (exclusions, input.ty())
}

#[test]
fn exclude_removes_fields_from_the_bindings() {
    let p = planned("SELECT * EXCLUDE t.a FROM t", &[]);
    assert_eq!(root(&p).ty(), &bag(row(&[("b", string())])));
    let (ex, rows) = exclusions(&p);
    assert_eq!(rows.fields()[0].ty(), &row(&[("b", string())]));
    assert_eq!(ex.len(), 1);
    // The variable is typed as the result of the SELECT, as in the reference typing results.
    assert_eq!(ex[0].var().ty(), root(&p).ty());
    // A symbol matches ignoring case, a key exactly.
    assert_eq!(
        ty("SELECT * EXCLUDE d.x FROM dup AS d"),
        bag(row(&[("y", int()), ("Y", int())]))
    );
    assert_eq!(
        ty("SELECT * EXCLUDE d.\"x\", d['Y'] FROM dup AS d"),
        bag(row(&[("X", string()), ("y", int())]))
    );
    // `.*` removes every field; a path through a collection applies to its elements.
    assert_eq!(ty("SELECT * EXCLUDE t.* FROM t"), bag(row(&[])));
    assert_eq!(
        ty("SELECT * EXCLUDE n.arr[*] FROM nums AS n"),
        bag(row(&[
            ("i", PartiqlShape::of(Static::NumericP(10, 2))),
            ("arr", array(int()))
        ]))
    );
    assert_eq!(
        ty("SELECT * EXCLUDE x.r[*].c FROM [{'r': [{'c': 1, 'd': 2}]}] AS x"),
        bag(row(&[("r", array(row(&[("d", int())])))]))
    );
}

#[test]
fn exclude_paths_of_a_binding_merge_into_one_tree() {
    // A path that ends where another continues removes the longer one.
    let p = planned(
        "SELECT * EXCLUDE x.a, x.a.b, x.c FROM [{'a': {'b': 1}, 'c': 2, 'd': 3}] AS x",
        &[],
    );
    let (ex, _) = exclusions(&p);
    assert_eq!(ex.len(), 1);
    assert_eq!(ex[0].items().len(), 2);
    assert!(ex[0].items().iter().all(|i| i.items().is_empty()));
    assert_eq!(root(&p).ty(), &bag(row(&[("d", int())])));
    // One exclusion per binding, in the order of their first paths.
    let p = planned("SELECT * EXCLUDE u.b, s.a, u.a FROM t AS s, t AS u", &[]);
    let (ex, rows) = exclusions(&p);
    let offsets: Vec<_> = ex
        .iter()
        .map(|e| match e.var().op() {
            RexOp::Var { offset, .. } => *offset,
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(offsets, [1, 0]);
    assert_eq!(ex[0].items().len(), 2);
    assert_eq!(rows.fields()[0].ty(), &row(&[("b", string())]));
    assert_eq!(rows.fields()[1].ty(), &row(&[]));
}

#[test]
fn exclude_paths_that_match_nothing_are_reported() {
    for (sql, path) in [
        // No such field.
        ("SELECT * EXCLUDE t.c FROM t", " EXCLUDE t.c"),
        // A collection step on a row, a struct step on an array.
        ("SELECT * EXCLUDE t.a[*] FROM t", " EXCLUDE t.a[*]"),
        (
            "SELECT * EXCLUDE n.arr.x FROM nums AS n",
            " EXCLUDE n.arr.x",
        ),
        // A step into an open struct.
        ("SELECT x.a EXCLUDE x.a FROM opens AS x", " EXCLUDE x.a"),
    ] {
        let p = planned(sql, &[ProblemCode::InvalidExcludePath]);
        // The path is kept, and no type changes.
        let (ex, rows) = exclusions(&p);
        assert_eq!(ex.len(), 1, "{sql}");
        let without = sql.replace(path, "");
        assert_eq!(root(&p).ty(), &ty(&without), "{sql}");
        let (p0, _) = plan(&without);
        let (_, input) = projection(&p0);
        assert_eq!(rows, input.ty(), "{sql}");
    }
    // A path whose variable is no binding is left out.
    let p = planned(
        "SELECT * EXCLUDE s.a FROM t",
        &[ProblemCode::InvalidExcludePath, ProblemCode::VarRefNotFound],
    );
    assert!(exclusions(&p).0.is_empty());
    assert_eq!(root(&p).ty(), &bag(row(&[("a", int()), ("b", string())])));
}

#[test]
fn pivot_is_an_open_struct() {
    let p = planned("PIVOT x.a AT x.b FROM t AS x WHERE x.a > 0", &[]);
    let RexOp::Pivot {
        input, key, value, ..
    } = root(&p).op()
    else {
        panic!("{}", p.dump());
    };
    assert_eq!(root(&p).ty().kind(), Some(ShapeKind::Struct));
    assert!(matches!(input.op(), RelOp::Filter { .. }), "{}", p.dump());
    assert_eq!(key.ty(), &string());
    assert_eq!(value.ty(), &int());
}

#[test]
fn unpivot_binds_the_keys_then_the_values() {
    assert_eq!(
        ty("SELECT k, v FROM UNPIVOT {'a': 1, 'b': 2} AS v AT k"),
        bag(row(&[("k", string()), ("v", int())]))
    );
    // Fields of several types, or of an open struct: DYNAMIC values.
    assert_eq!(
        ty("SELECT VALUE v FROM UNPIVOT {'a': 1, 'b': 'x'} AS v AT k"),
        bag(PartiqlShape::Dynamic)
    );
    assert_eq!(
        ty("SELECT VALUE v FROM opens AS o, UNPIVOT o AS v AT k"),
        bag(PartiqlShape::Dynamic)
    );
    let (_, problems) = plan("SELECT VALUE v FROM UNPIVOT 1 AS v AT k");
    assert_eq!(problems, [ProblemCode::NotImplemented]);
}

#[test]
fn at_binds_each_position_as_a_bigint() {
    let p = planned("SELECT x, i FROM t AS x AT i", &[]);
    let (_, input) = projection(&p);
    assert!(matches!(input.op(), RelOp::Iterate { .. }), "{}", p.dump());
    let bigint = PartiqlShape::of(Static::Int64);
    assert_eq!(
        root(&p).ty(),
        &bag(row(&[
            ("x", row(&[("a", int()), ("b", string())])),
            ("i", bigint.clone())
        ]))
    );
    // Over a bag or a value that is no collection, the position is MISSING at run time; it is
    // still typed BIGINT.
    for sql in [
        "SELECT i FROM 1 AS x AT i",
        "SELECT i FROM <<1, 2>> AS x AT i",
    ] {
        assert_eq!(ty(sql), bag(row(&[("i", bigint.clone())])), "{sql}");
    }
}

#[test]
fn long_exclude_paths_are_reported_not_overflowed() {
    for steps in [300, 5000] {
        let sql = format!("SELECT * EXCLUDE t{} FROM t", ".a".repeat(steps));
        // `plan` checks the invariants, depth included.
        let (_, problems) = plan(&sql);
        assert_eq!(problems, [ProblemCode::NestingTooDeep], "{steps} steps");
    }
}

#[test]
fn many_exclude_paths_are_bounded() {
    let paths: Vec<String> = (0..5000).map(|i| format!("t.x{i}")).collect();
    let sql = format!("SELECT * EXCLUDE {} FROM t", paths.join(", "));
    let (_, problems) = plan(&sql);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{:?}",
        &problems[problems.len().saturating_sub(3)..]
    );
}

#[test]
fn select_star_over_positions_or_unpivot_is_reported() {
    // A position or an unpivoted value is not a row: `SELECT *` over it is not planned yet.
    for sql in [
        "SELECT * FROM t AS x AT i",
        "SELECT * FROM t AS s, t AS x AT i",
        "SELECT * FROM UNPIVOT {'a': 1} AS v AT k",
    ] {
        let (_, problems) = plan(sql);
        assert_eq!(problems, [ProblemCode::NotImplemented], "{sql}");
    }
    assert_eq!(
        ty("SELECT x.* FROM t AS x AT i"),
        bag(row(&[("a", int()), ("b", string())]))
    );
}

#[test]
fn a_set_operation_past_the_plan_size_limit_is_not_a_schema_mismatch() {
    let (_, problems) = plan("SELECT * FROM w1000 UNION SELECT * FROM w1000");
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{problems:?}"
    );
    assert!(
        !problems.contains(&ProblemCode::SetOpSchemaIncompatible),
        "{problems:?}"
    );
}

#[test]
fn an_aggregation_in_pivot_is_reported() {
    let (_, problems) = plan("PIVOT COUNT(*) AT 'n' FROM t");
    assert_eq!(problems, [ProblemCode::NotImplemented]);
}

#[test]
fn a_set_operation_in_parentheses_on_the_right_of_in_is_reported() {
    let (_, problems) = plan("1 IN ((SELECT a FROM t UNION SELECT a FROM t))");
    assert!(
        !problems.is_empty() && problems.iter().all(|c| *c == ProblemCode::NotImplemented),
        "{problems:?}"
    );
}

#[test]
fn a_star_item_over_a_position_or_unpivoted_value_is_reported() {
    for sql in [
        "SELECT i.* FROM t AS x AT i",
        "SELECT v.* FROM UNPIVOT {'a': 1} AS v AT k",
        "SELECT k.* FROM UNPIVOT {'a': 1} AS v AT k",
        // From an enclosing block, or an earlier FROM source.
        "SELECT (SELECT i.* FROM t AS y) AS s FROM t AS x AT i",
        "SELECT VALUE (SELECT i.* FROM t AS y) FROM t AS x AT i",
        "SELECT z FROM t AS x AT i, (SELECT i.* FROM t AS y) AS z",
    ] {
        let (_, problems) = plan(sql);
        assert_eq!(problems, [ProblemCode::NotImplemented], "{sql}");
    }
}

/// A FROM source whose one binding `q` is a row of a field `abcdefghij`, a row of `x` and of
/// `y`, a row of 40 rows of 1,000 fields each: a FROM source within the plan size limit.
const WIDE_Q: &str =
    "(SELECT VALUE {'abcdefghij': {'x': 1, 'y': s}} FROM (SELECT ROWS FROM w1000 AS w) AS s) AS q";

fn wide_q() -> String {
    let rows: Vec<String> = (0..40).map(|i| format!("w AS r{i}")).collect();
    WIDE_Q.replace("ROWS", &rows.join(", "))
}

/// The 2^n spellings of `name` in upper and lower case.
fn case_variants(name: &str, n: usize) -> Vec<String> {
    (0..1usize << n)
        .map(|bits| {
            name.chars()
                .enumerate()
                .map(|(i, c)| {
                    if i < n && bits & (1 << i) != 0 {
                        c.to_ascii_uppercase()
                    } else {
                        c
                    }
                })
                .collect()
        })
        .collect()
}

#[test]
fn exclude_paths_into_a_wide_type_are_charged_for_its_size() {
    // Each spelling of `abcdefghij` is its own node of the tree, and each reads the whole
    // field it matches.
    let paths: Vec<String> = case_variants("abcdefghij", 10)
        .iter()
        .map(|v| format!("q.{v}.x"))
        .collect();
    let sql = format!(
        "SELECT 1 AS z EXCLUDE {} FROM {}",
        paths.join(", "),
        wide_q()
    );
    let (_, problems) = plan(&sql);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{problems:?}"
    );
}

#[test]
fn exclusion_variables_typed_as_a_wide_result_are_charged_for_it() {
    // Each exclusion's variable is typed as the whole result.
    let sources: Vec<String> = (1..=40).map(|i| format!("t AS x{i}")).collect();
    let paths: Vec<String> = (1..=40).map(|i| format!("x{i}.a")).collect();
    let sql = format!(
        "SELECT q AS g EXCLUDE {} FROM {}, {}",
        paths.join(", "),
        sources.join(", "),
        wide_q()
    );
    let (_, problems) = plan(&sql);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{problems:?}"
    );
}

#[test]
fn a_set_operation_side_with_order_by_or_limit_is_reported() {
    for sql in [
        "(SELECT a FROM t ORDER BY a LIMIT 1) UNION SELECT a FROM t",
        "SELECT a FROM t INTERSECT (SELECT a FROM t LIMIT 1)",
    ] {
        let (_, problems) = plan(sql);
        assert_eq!(problems, [ProblemCode::NotImplemented], "{sql}");
    }
}

#[test]
fn an_ambiguous_exclude_variable_is_reported_as_any_ambiguous_variable() {
    // As for any variable outside ORDER BY: VAR_REF_NOT_FOUND, and the path is left out.
    let (p, problems) = plan("SELECT 1 AS q EXCLUDE x.b FROM t AS x, t AS X");
    assert_eq!(
        problems,
        [ProblemCode::InvalidExcludePath, ProblemCode::VarRefNotFound]
    );
    assert!(exclusions(&p).0.is_empty());
}

#[test]
fn unpivot_of_a_dynamic_value_binds_dynamic_keys() {
    // Its keys may be of any type (a map's, say): only a struct's are strings.
    assert_eq!(
        ty("SELECT k, v FROM anything AS a, UNPIVOT a AS v AT k"),
        bag(row(&[
            ("k", PartiqlShape::Dynamic),
            ("v", PartiqlShape::Dynamic)
        ]))
    );
    assert_eq!(
        ty("SELECT VALUE k FROM opens AS o, UNPIVOT o AS v AT k"),
        bag(string())
    );
}

/// The value of the first field of the left side's projection of a set operation.
fn left_field(p: &Plan) -> &Rex {
    let RexOp::Select { input, .. } = root(p).op() else {
        panic!("{}", p.dump());
    };
    let (RelOp::Union { left, .. } | RelOp::Intersect { left, .. } | RelOp::Except { left, .. }) =
        input.op()
    else {
        panic!("{}", p.dump());
    };
    let RelOp::Project { projections, .. } = left.op() else {
        panic!("{}", p.dump());
    };
    let RexOp::Struct { fields, .. } = projections[0].op() else {
        panic!("{}", p.dump());
    };
    fields[0].value()
}

#[test]
fn nested_rows_of_a_side_are_rebuilt_field_by_field() {
    // A nested row of other names: rebuilt with the merged names, not cast whole.
    let p = planned(
        "SELECT {'x': a} AS s FROM t UNION SELECT {'y': a} AS s FROM t",
        &[],
    );
    assert_eq!(root(&p).ty(), &bag(row(&[("s", row(&[("_", int())]))])));
    let RexOp::Struct { fields, .. } = left_field(&p).op() else {
        panic!("{}", p.dump());
    };
    assert!(
        matches!(fields[0].key().op(), RexOp::Lit { value: partiql_value::Value::String(s), .. } if s.as_str() == "_"),
        "{}",
        p.dump()
    );
    // A nested field of another type: that field is cast.
    let bigint = PartiqlShape::of(Static::Int64);
    let p = planned(
        "SELECT {'x': a} AS s FROM t UNION SELECT {'x': CAST(a AS BIGINT)} AS s FROM t",
        &[],
    );
    let RexOp::Struct { fields, .. } = left_field(&p).op() else {
        panic!("{}", p.dump());
    };
    assert!(
        matches!(fields[0].value().op(), RexOp::Cast { .. }),
        "{}",
        p.dump()
    );
    assert_eq!(fields[0].value().ty(), &bigint);
    // A nested row that is no constructor is not rebuilt yet.
    let (_, problems) = plan(
        "SELECT x AS s FROM t AS x UNION SELECT {'a': CAST(x.a AS BIGINT), 'b': x.b} AS s FROM t AS x",
    );
    assert_eq!(problems, [ProblemCode::NotImplemented]);
}

#[test]
fn a_select_star_side_is_coerced_too() {
    let bigint = PartiqlShape::of(Static::Int64);
    assert_eq!(
        ty("SELECT * FROM t UNION SELECT CAST(a AS BIGINT) AS a, b FROM t"),
        bag(row(&[("a", bigint), ("b", string())]))
    );
}

/// The messages of the problems `sql` reports.
fn messages(sql: &str) -> Vec<String> {
    let parsed = partiql_parser::Parser::default().parse(sql).expect(sql);
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    problems
        .problems
        .iter()
        .map(|p| p.message().to_string())
        .collect()
}

#[test]
fn a_set_operation_without_common_column_types_says_why() {
    for (sql, why) in [
        (
            "SELECT a FROM t EXCEPT SELECT a, b FROM t",
            "the sides of EXCEPT have 1 and 2 columns",
        ),
        (
            "SELECT a FROM t UNION SELECT b AS a FROM t",
            "column 1 (a) of the sides of UNION has no common type (INTEGER and STRING)",
        ),
        (
            "SELECT x.a FROM anything AS x INTERSECT SELECT a FROM t",
            "column 1 (a) of the sides of INTERSECT has type DYNAMIC",
        ),
    ] {
        let m = messages(sql);
        assert_eq!(m.first().map(String::as_str), Some(why), "{sql}: {m:?}");
    }
}

#[test]
fn exclude_paths_merge_in_either_order() {
    // A shorter path after a longer one removes the longer one.
    let p = planned(
        "SELECT * EXCLUDE x.a.b, x.a FROM [{'a': {'b': 1}, 'c': 2}] AS x",
        &[],
    );
    let (ex, _) = exclusions(&p);
    assert_eq!(ex.len(), 1);
    assert_eq!(ex[0].items().len(), 1);
    assert!(ex[0].items()[0].items().is_empty());
    assert_eq!(root(&p).ty(), &bag(row(&[("c", int())])));
}

#[test]
fn exclude_index_steps_bags_and_distinct() {
    // An index changes no type.
    let p = planned("SELECT * EXCLUDE n.arr[0] FROM nums AS n", &[]);
    assert_eq!(root(&p).ty(), &ty("SELECT * FROM nums AS n"));
    // An index on a row matches nothing.
    planned(
        "SELECT * EXCLUDE t.a[0] FROM t",
        &[ProblemCode::InvalidExcludePath],
    );
    // A wildcard over a bag applies to its elements.
    assert_eq!(
        ty("SELECT * EXCLUDE x.r[*].a FROM [{'r': <<{'a': 1, 'b': 2}>>}] AS x"),
        bag(row(&[("r", bag(row(&[("b", int())])))]))
    );
    // Under DISTINCT, the variable is typed as the result too.
    let p = planned("SELECT DISTINCT * EXCLUDE t.a FROM t", &[]);
    let RexOp::Select { input, .. } = root(&p).op() else {
        panic!("{}", p.dump());
    };
    let RelOp::Distinct { input, .. } = input.op() else {
        panic!("{}", p.dump());
    };
    let RelOp::Project { input, .. } = input.op() else {
        panic!("{}", p.dump());
    };
    let RelOp::Exclude { exclusions, .. } = input.op() else {
        panic!("{}", p.dump());
    };
    assert_eq!(exclusions[0].var().ty(), root(&p).ty());
}

#[test]
fn an_unresolved_exclude_variable_names_both_causes() {
    let m = messages("SELECT 1 AS q EXCLUDE x.b FROM t AS x, t AS X");
    assert!(m[0].contains("no such variable, or ambiguous"), "{m:?}");
}

#[test]
fn a_row_in_a_collection_of_a_side_is_not_cast_whole() {
    for sql in [
        "SELECT {'a': <<{'x': a}>>} AS s FROM t UNION SELECT {'a': <<{'y': a}>>} AS s FROM t",
        "SELECT [{'x': a}] AS s FROM t UNION SELECT [{'y': CAST(a AS BIGINT)}] AS s FROM t",
    ] {
        let (_, problems) = plan(sql);
        assert_eq!(problems, [ProblemCode::NotImplemented], "{sql}");
    }
}

#[test]
fn a_set_operation_names_the_nested_field_without_a_common_type() {
    for (sql, why) in [
        (
            "SELECT {'x': a} AS s FROM t UNION SELECT {'x': a, 'y': b} AS s FROM t",
            "column 1 (s) of the sides of UNION has rows of 1 and 2 fields",
        ),
        (
            "SELECT {'x': a} AS s FROM t UNION SELECT {'x': b} AS s FROM t",
            "column 1 (s.x) of the sides of UNION has no common type (INTEGER and STRING)",
        ),
    ] {
        let m = messages(sql);
        assert_eq!(m.first().map(String::as_str), Some(why), "{sql}: {m:?}");
    }
}

#[test]
fn an_absent_side_against_a_row_in_a_collection_plans() {
    for sql in [
        "SELECT [{'x': a}] AS s FROM t UNION SELECT NULL AS s FROM t",
        "SELECT [{'x': a}] AS s FROM t UNION SELECT MISSING AS s FROM t",
        "SELECT {'k': [{'x': a}]} AS s FROM t UNION SELECT {'k': NULL} AS s FROM t",
        "SELECT {'x': a} AS s FROM t UNION SELECT NULL AS s FROM t",
        "SELECT {'k': {'x': a}} AS s FROM t UNION SELECT {'k': NULL} AS s FROM t",
    ] {
        let (_, problems) = plan(sql);
        assert_eq!(problems, [], "{sql}");
    }
    let m = messages(
        "SELECT [{'x': a}] AS s FROM t UNION SELECT [{'x': CAST(a AS BIGINT)}] AS s FROM t",
    );
    assert!(m[0].contains("a row in a collection or map"), "{m:?}");
}

#[test]
fn an_exclude_index_past_the_int_range_is_reported() {
    let (_, problems) = plan("SELECT * EXCLUDE n.arr[2147483648] FROM nums AS n");
    assert_eq!(problems, [ProblemCode::NotImplemented]);
}

#[test]
fn an_exclude_path_message_doubles_quotes_in_names() {
    let m = messages(r#"SELECT * EXCLUDE "x""y".a, x."a""b" FROM t AS x"#);
    assert!(
        m.iter().any(|m| m.contains(r#"EXCLUDE "x""y".a:"#)),
        "{m:?}"
    );
    assert!(
        m.iter()
            .any(|m| m.contains(r#"EXCLUDE x."a""b" matches nothing"#)),
        "{m:?}"
    );
}

#[test]
fn unpivot_of_an_empty_row_binds_a_string_key_and_a_dynamic_value() {
    assert_eq!(
        ty("SELECT k, v FROM UNPIVOT {} AS v AT k"),
        bag(row(&[("k", string()), ("v", PartiqlShape::Dynamic)]))
    );
}

/// The `RelWith` under the root `SELECT VALUE` of `plan`.
fn with_rel(plan: &Plan) -> &Rel {
    let RexOp::Select { input, .. } = root(plan).op() else {
        panic!("{}", plan.dump());
    };
    assert!(matches!(input.op(), RelOp::With { .. }), "{}", plan.dump());
    input
}

#[test]
fn with_elements_are_inlined_where_referenced() {
    let p = planned("WITH q AS (SELECT a FROM t) SELECT x.a FROM q AS x", &[]);
    let want = bag(row(&[("a", int())]));
    assert_eq!(root(&p).ty(), &want);
    let with = with_rel(&p);
    let RelOp::With {
        input, elements, ..
    } = with.op()
    else {
        unreachable!()
    };
    // The RelWith is typed as the query under it.
    assert_eq!(with.ty(), input.ty());
    assert_eq!(elements.len(), 1);
    assert_eq!(elements[0].name(), "q");
    // As the reference records it, the element's own type is the statement's.
    assert_eq!(elements[0].representation().ty(), &want);
    // The FROM source `q` is the element's query itself, typed as the element's query.
    let RelOp::Project { input: scan, .. } = input.op() else {
        panic!("{}", p.dump());
    };
    let RelOp::Scan { rex, .. } = scan.op() else {
        panic!("{}", p.dump());
    };
    assert!(matches!(rex.op(), RexOp::Select { .. }), "{}", p.dump());
    assert_eq!(rex.ty(), &bag(row(&[("a", int())])));
    // An element's own type is the statement's even when they differ.
    let p = planned(
        "WITH q AS (SELECT a FROM t) SELECT VALUE x.a FROM q AS x ORDER BY x.a",
        &[],
    );
    assert_eq!(root(&p).ty(), &array(int()));
    let RelOp::With { elements, .. } = with_rel(&p).op() else {
        unreachable!()
    };
    assert_eq!(elements[0].representation().ty(), &array(int()));
}

#[test]
fn with_elements_report_their_problems_once() {
    // Referenced twice, typed once: one VAR_REF_NOT_FOUND.
    planned(
        "WITH q AS (SELECT nope FROM t) SELECT x.nope AS n FROM q AS x, q AS y",
        &[ProblemCode::VarRefNotFound],
    );
    // Not referenced: still typed.
    planned(
        "WITH q AS (SELECT nope FROM t) SELECT a FROM t",
        &[ProblemCode::VarRefNotFound],
    );
}

#[test]
fn with_elements_see_the_earlier_elements_only() {
    // `q` is not visible to `p`, which is written before it.
    planned(
        "WITH p AS (SELECT x.a FROM q AS x), q AS (SELECT a FROM t) SELECT y.a FROM p AS y",
        &[
            ProblemCode::VarRefNotFound,
            ProblemCode::PathSymbolNeverSucceeds,
        ],
    );
    let p = planned(
        "WITH q AS (SELECT a FROM t), p AS (SELECT x.a AS b FROM q AS x) SELECT y.b FROM p AS y",
        &[],
    );
    assert_eq!(root(&p).ty(), &bag(row(&[("b", int())])));
    // Nor is an element visible to itself.
    planned(
        "WITH q AS (SELECT x.a FROM q AS x) SELECT y.a FROM q AS y",
        &[
            ProblemCode::VarRefNotFound,
            ProblemCode::PathSymbolNeverSucceeds,
        ],
    );
}

#[test]
fn with_names_resolve_after_local_bindings_and_after_tables_in_from() {
    // In FROM, tables come first: `t` is the table.
    let p = planned(
        "WITH t AS (SELECT 1 AS z FROM [1]) SELECT x.a FROM t AS x",
        &[],
    );
    assert_eq!(root(&p).ty(), &bag(row(&[("a", int())])));
    // In an expression, the element comes before a table.
    assert_eq!(
        ty("WITH t AS (SELECT 1 AS z FROM [1]) SELECT VALUE t FROM [1] AS y"),
        bag(bag(row(&[("z", int())])))
    );
    // A local binding of the name comes first.
    assert_eq!(
        ty("WITH q AS (SELECT a FROM t) SELECT VALUE q FROM [1] AS q"),
        bag(int())
    );
    // A nested query block sees the elements, and a name's other parts are a path on it.
    assert_eq!(
        ty("WITH q AS (SELECT a FROM t) SELECT VALUE (SELECT VALUE z.a FROM q AS z) FROM [1] AS y"),
        bag(bag(int()))
    );
}

#[test]
fn an_inlined_with_element_reports_its_always_missing_calls_again() {
    // As in the reference typing results (`tpc_ds/query75`): once when typed, then once per
    // reference.
    planned(
        "WITH q AS (SELECT MISSING + 1 AS m FROM t) SELECT x.m FROM q AS x, q AS y",
        &[
            ProblemCode::AlwaysMissing,
            ProblemCode::AlwaysMissing,
            ProblemCode::AlwaysMissing,
        ],
    );
    // One under another call's argument, a cast's operand, a simple CASE's operand or WHEN
    // value, or an aggregation call's argument is not reached again.
    for m in [
        "ABS(MISSING + 1)",
        "CAST(MISSING + 1 AS INT)",
        "CASE MISSING + 1 WHEN 1 THEN 1 END",
        "CASE 1 WHEN MISSING + 1 THEN 1 END",
        "SUM(MISSING + 1)",
    ] {
        planned(
            &format!("WITH q AS (SELECT {m} AS m FROM t) SELECT x.m FROM q AS x, q AS y"),
            &[ProblemCode::AlwaysMissing],
        );
    }
    // An element inlined in a later element is reached again with it.
    planned(
        "WITH q AS (SELECT MISSING + 1 AS m FROM t), p AS (SELECT x.m FROM q AS x) \
         SELECT y.m FROM p AS y",
        &[
            ProblemCode::AlwaysMissing,
            ProblemCode::AlwaysMissing,
            ProblemCode::AlwaysMissing,
        ],
    );
}

#[test]
fn a_repeated_always_missing_names_its_with_element() {
    let sql = "WITH q AS (SELECT MISSING + 1 AS m FROM t) SELECT x.m FROM q AS x";
    let parsed = partiql_parser::Parser::default().parse(sql).expect(sql);
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    let messages: Vec<String> = problems
        .problems
        .iter()
        .map(|p| p.message().to_string())
        .collect();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(
        messages[1],
        "an argument of a call in the WITH element q is always MISSING"
    );
}

#[test]
fn a_with_over_a_set_operation_is_planned() {
    let p = planned(
        "WITH q AS (SELECT a FROM t) SELECT x.a FROM q AS x UNION SELECT y.a FROM q AS y",
        &[],
    );
    let RelOp::With { input, .. } = with_rel(&p).op() else {
        unreachable!()
    };
    assert!(matches!(input.op(), RelOp::Union { .. }), "{}", p.dump());
    assert_eq!(root(&p).ty(), &bag(row(&[("a", int())])));
    // Sides that do not match stop typing at the statement's SELECT.
    let (p, problems) = plan(
        "WITH q AS (SELECT a FROM t) SELECT x.a FROM q AS x UNION SELECT y.a, y.a AS b FROM q AS y",
    );
    assert_eq!(
        problems,
        [
            ProblemCode::SetOpSchemaIncompatible,
            ProblemCode::InternalError
        ]
    );
    assert!(matches!(root(&p).op(), RexOp::Error { .. }), "{}", p.dump());
}

#[test]
fn with_recursive_and_column_lists_are_reported_as_not_supported_and_planned() {
    // As the reference typing results do (`TestProvider/000`): `WITH RECURSIVE` reports
    // FEATURE_NOT_SUPPORTED once and is planned as a `WITH`, its elements not recursive.
    let plain = planned("WITH q AS (SELECT a FROM t) SELECT x.a FROM q AS x", &[]);
    let recursive = planned(
        "WITH RECURSIVE q AS (SELECT a FROM t) SELECT x.a FROM q AS x",
        &[ProblemCode::FeatureNotSupported],
    );
    assert_eq!(recursive, plain, "{}", recursive.dump());
    assert_eq!(
        messages("WITH RECURSIVE q AS (SELECT a FROM t), r AS (SELECT b FROM t) SELECT * FROM q"),
        ["not supported: WITH RECURSIVE (planned as a non-recursive WITH)"]
    );
    // An element does not see itself: its own name is resolved as without RECURSIVE.
    let (p, problems) = plan("WITH RECURSIVE q AS (SELECT r.a FROM q AS r) SELECT x.a FROM q AS x");
    let (_, without) = plan("WITH q AS (SELECT r.a FROM q AS r) SELECT x.a FROM q AS x");
    assert_eq!(
        problems,
        [&[ProblemCode::FeatureNotSupported][..], &without[..]].concat(),
        "{}",
        p.dump()
    );
    assert!(!without.contains(&ProblemCode::FeatureNotSupported));
    // A column list reports FEATURE_NOT_SUPPORTED once per element that has one, and the list
    // is ignored: the element has its query's columns.
    let listed = planned(
        "WITH q (x) AS (SELECT a FROM t) SELECT x.a FROM q AS x",
        &[ProblemCode::FeatureNotSupported],
    );
    assert_eq!(listed, plain, "{}", listed.dump());
    let sql = "WITH RECURSIVE q (x) AS (SELECT a FROM t), r AS (SELECT b FROM t), \
               s (y, z) AS (SELECT a, b FROM t) SELECT * FROM q";
    assert_eq!(
        messages(sql),
        [
            "not supported: WITH RECURSIVE (planned as a non-recursive WITH)",
            "not supported: a WITH column list (element \"q\"; the list is ignored)",
            "not supported: a WITH column list (element \"s\"; the list is ignored)",
        ]
    );
    // The listed name is not a column: the row has no field `x`.
    let (p, problems) = plan("WITH q (x) AS (SELECT a FROM t) SELECT y.x AS x FROM q AS y");
    assert_eq!(
        problems,
        [
            ProblemCode::FeatureNotSupported,
            ProblemCode::VarRefNotFound
        ],
        "{}",
        p.dump()
    );
    // An error: a strict listener stops at it.
    for sql in [
        "WITH RECURSIVE q AS (SELECT a FROM t) SELECT * FROM q",
        "WITH q (x) AS (SELECT a FROM t) SELECT * FROM q",
    ] {
        let parsed = partiql_parser::Parser::default().parse(sql).unwrap();
        let mut strict = AbortOnError::default();
        let aborted = Planner::default()
            .plan(&session(), &parsed, &mut strict)
            .unwrap_err();
        assert_eq!(
            aborted.problem.code(),
            ProblemCode::FeatureNotSupported,
            "{sql}"
        );
    }
}

#[test]
fn not_supported_with_forms_plan_as_the_plain_with() {
    // Also where the plain WITH itself gives a plan outside `validate`'s invariants: `SELECT *`
    // over a value that is not a row, the documented exception (see the crate documentation).
    for (sql, plain) in [
        (
            "WITH q (x) AS (VALUES (1)) SELECT * FROM q",
            "WITH q AS (VALUES (1)) SELECT * FROM q",
        ),
        (
            "WITH RECURSIVE q AS (VALUES (1)) SELECT * FROM q",
            "WITH q AS (VALUES (1)) SELECT * FROM q",
        ),
        (
            "WITH RECURSIVE q AS (SELECT a FROM t), q AS (SELECT b FROM t) SELECT * FROM q",
            "WITH q AS (SELECT a FROM t), q AS (SELECT b FROM t) SELECT * FROM q",
        ),
        (
            "WITH RECURSIVE q AS (SELECT a FROM t) 1 + 1",
            "WITH q AS (SELECT a FROM t) 1 + 1",
        ),
    ] {
        let (p, problems) = plan_unchecked(sql);
        let (want, want_problems) = plan_unchecked(plain);
        assert_eq!(p, want, "{sql}: {}", p.dump());
        assert_eq!(
            problems,
            [&[ProblemCode::FeatureNotSupported][..], &want_problems[..]].concat(),
            "{sql}"
        );
    }
    // The plain form fails `validate` with no WITH at all.
    let (p, problems) = plan_unchecked("SELECT * FROM <<1>> AS x");
    assert!(problems.is_empty());
    assert!(partiql_ir::validate(&p).is_err());
}

#[test]
fn column_list_problems_are_bounded() {
    // One problem per element with a list, up to MAX_PROBLEMS, then one LIMIT_EXCEEDED.
    let n = partiql_irgen::MAX_PROBLEMS + 5;
    let elements: Vec<String> = (0..n)
        .map(|i| format!("q{i} (x) AS (SELECT a FROM t)"))
        .collect();
    let sql = format!("WITH {} SELECT a FROM t", elements.join(", "));
    let (_, problems) = plan_unchecked(&sql);
    assert_eq!(problems.len(), partiql_irgen::MAX_PROBLEMS + 1);
    assert!(problems[..partiql_irgen::MAX_PROBLEMS]
        .iter()
        .all(|c| *c == ProblemCode::FeatureNotSupported));
    assert_eq!(problems.last(), Some(&ProblemCode::LimitExceeded));
    // A long element name is clipped in the message to its first 200 characters, as every
    // name in a problem message is, followed by `...`.
    let long = "n".repeat(10_000);
    let m = messages(&format!(
        "WITH {long} (x) AS (SELECT a FROM t) SELECT a FROM t"
    ));
    assert_eq!(
        m,
        [format!(
            "not supported: a WITH column list (element \"{}\"...; the list is ignored)",
            "n".repeat(200)
        )]
    );
}

#[test]
fn a_with_element_that_is_not_planned_keeps_the_plan_valid() {
    // An element that is not planned (not a query, or a query not converted yet) is an error
    // node, and the rest of the plan is kept; it stays an error node, typed dynamic, when the
    // elements are retyped for the statement (`plan` checks the plan's invariants).
    for sql in [
        "WITH q AS (<<1,2>>) SELECT a FROM t",
        "WITH q AS (<<1,2>>) SELECT x FROM q AS x",
        "WITH q AS (PIVOT x.a AT x.b FROM t AS x) SELECT a FROM t",
        "WITH q AS (PIVOT x.a AT x.b FROM t AS x) SELECT y FROM q AS y",
        "WITH q AS (SELECT x.a FROM t AS x GROUP BY x.a GROUP AS g) SELECT a FROM t",
    ] {
        let (p, problems) = plan(sql);
        assert_eq!(problems, [ProblemCode::NotImplemented], "{sql}");
        assert!(
            !matches!(root(&p).op(), RexOp::Error { .. }),
            "{sql}: {}",
            p.dump()
        );
        let RelOp::With { elements, .. } = with_rel(&p).op() else {
            unreachable!()
        };
        assert!(
            matches!(elements[0].representation().op(), RexOp::Error { .. }),
            "{sql}: {}",
            p.dump()
        );
    }
}

#[test]
fn a_with_element_nested_too_deeply_keeps_the_plan_valid() {
    // An element replaced for nesting too deeply, in a plan that is not too deep, stays an
    // error node typed dynamic.
    let nest = |over: &str| {
        let mut q = format!("SELECT a FROM {over}");
        for _ in 0..12 {
            q = format!("SELECT x.a FROM ({q}) AS x");
        }
        q
    };
    let sql = format!(
        "WITH a0 AS ({}), a1 AS ({}) SELECT a FROM t",
        nest("t"),
        nest("a0")
    );
    let (p, problems) = plan(&sql);
    assert_eq!(problems, [ProblemCode::NestingTooDeep], "{sql}");
    assert!(
        !matches!(root(&p).op(), RexOp::Error { .. }),
        "{}",
        p.dump()
    );
}

#[test]
fn a_with_name_is_looked_up_before_an_implicit_column() {
    // As in the reference typing results, an unqualified name is a binding (a WITH element among
    // them) before a table, and an implicit column of a FROM binding last.
    let col = bag(row(&[("a", int())]));
    assert_eq!(root(&planned("SELECT a FROM t", &[])).ty(), &col);
    let p = planned("WITH a AS (SELECT a FROM t) SELECT a FROM t", &[]);
    assert_eq!(root(&p).ty(), &bag(row(&[("a", col.clone())])));
    // A qualified column is still the column.
    let p = planned("WITH a AS (SELECT a FROM t) SELECT x.a FROM t AS x", &[]);
    assert_eq!(root(&p).ty(), &col);
    // In an expression, an element is a binding, so it is found before a table of its name.
    let p = planned(
        "WITH t AS (SELECT b FROM t) SELECT VALUE t FROM t AS x",
        &[],
    );
    assert_eq!(
        root(&p).ty(),
        &bag(bag(row(&[("b", PartiqlShape::of(Static::String))])))
    );
}

#[test]
fn duplicate_with_element_names_are_not_planned() {
    // Element names that a regular reference cannot tell apart (ignoring case): no record pins
    // them, so they are not planned.
    for sql in [
        "WITH q AS (SELECT a FROM t), q AS (SELECT b FROM t) SELECT y.b FROM q AS y",
        "WITH q AS (SELECT a FROM t), Q AS (SELECT b FROM t) SELECT y.b FROM q AS y",
        "WITH q AS (SELECT a FROM t), r AS (SELECT a FROM t), \"Q\" AS (SELECT b FROM t) SELECT y.a FROM r AS y",
    ] {
        let (p, problems) = plan(sql);
        assert_eq!(problems, [ProblemCode::NotImplemented], "{sql}");
        assert!(matches!(root(&p).op(), RexOp::Error { .. }), "{}", p.dump());
    }
}

#[test]
fn duplicate_with_element_names_read_as_a_clash() {
    // Two delimited names differing only in case are rejected too, on purpose, until a record
    // pins the rule: a regular reference cannot tell them apart.
    // The message names both elements as written, quoted (an embedded quote doubled).
    for (sql, names) in [
        (
            "WITH q AS (SELECT a FROM t), Q AS (SELECT b FROM t) SELECT a FROM t",
            r#""q" and "Q""#,
        ),
        (
            "WITH \"a\" AS (SELECT a FROM t), \"A\" AS (SELECT b FROM t) SELECT a FROM t",
            r#""a" and "A""#,
        ),
        (
            "WITH \"x\"\"y\" AS (SELECT a FROM t), r AS (SELECT a FROM t), \
             \"X\"\"Y\" AS (SELECT b FROM t) SELECT a FROM t",
            r#""x""y" and "X""Y""#,
        ),
        // A long name is cut, with the mark after the closing quote.
        (
            &format!(
                "WITH \"{n}\" AS (SELECT a FROM t), \"{n}\" AS (SELECT a FROM t) SELECT a FROM t",
                n = "n".repeat(300)
            ),
            &format!("\"{n}\"... and \"{n}\"...", n = "n".repeat(200)),
        ),
    ] {
        let parsed = partiql_parser::Parser::default().parse(sql).expect(sql);
        let mut problems = Collector::default();
        Planner::default()
            .plan(&session(), &parsed, &mut problems)
            .unwrap();
        let got: Vec<(ProblemCode, String)> = problems
            .problems
            .iter()
            .map(|p| (p.code(), p.message().to_string()))
            .collect();
        assert_eq!(
            got,
            [(
                ProblemCode::NotImplemented,
                format!("duplicate WITH element names are not supported yet: {names}")
            )],
            "{sql}"
        );
    }
}

#[test]
fn many_with_elements_are_checked_for_duplicates_in_linear_work() {
    let mut sql = String::from("WITH e0 AS (SELECT a FROM t)");
    for i in 1..1500 {
        sql.push_str(&format!(", e{i} AS (SELECT a FROM t)"));
    }
    sql.push_str(" SELECT a FROM t");
    planned(&sql, &[]);
}

#[test]
fn a_with_element_too_deep_where_it_sits_is_replaced_alone() {
    // The element sits under the statement's SELECT and its RelWith: past the limit there, at
    // every depth, only the element is replaced (it is not referenced, so the plan is kept).
    let nest = |over: &str, k: usize| {
        let mut q = format!("SELECT a FROM {over}");
        for _ in 0..k {
            q = format!("SELECT x.a FROM ({q}) AS x");
        }
        q
    };
    let mut replaced = 0;
    for k in 0..=13 {
        let sql = format!(
            "WITH a0 AS ({}), a1 AS ({}) SELECT a FROM t",
            nest("t", 12),
            nest("a0", k)
        );
        let (p, problems) = plan(&sql);
        assert!(
            !matches!(root(&p).op(), RexOp::Error { .. }),
            "k = {k}: {problems:?}"
        );
        if problems.is_empty() {
            assert_eq!(replaced, 0, "k = {k}: a shallower element was replaced");
        } else {
            assert_eq!(problems, [ProblemCode::NestingTooDeep], "k = {k}");
            replaced += 1;
        }
    }
    assert!(replaced > 0);
    // At the boundary: the element just within the limit where it sits is kept, the one just
    // past it is replaced alone.
    let wrap = |q: &str| {
        let mut q = q.to_string();
        for _ in 0..5 {
            q = format!("SELECT x.a FROM ({q}) AS x");
        }
        q
    };
    for (inner, expected) in [
        ("SELECT DISTINCT a FROM a0", &[][..]),
        (
            "SELECT DISTINCT a FROM a0 LIMIT 1",
            &[ProblemCode::NestingTooDeep][..],
        ),
    ] {
        let sql = format!(
            "WITH a0 AS ({}), a1 AS ({}) SELECT a FROM t",
            nest("t", 12),
            wrap(inner)
        );
        let p = planned(&sql, expected);
        assert!(!matches!(root(&p).op(), RexOp::Error { .. }), "{inner}");
    }
}

#[test]
fn with_elements_are_bounded() {
    // Each element references the previous one twice: the inlined copies double in size, and
    // the plan size limit stops them.
    let mut sql = String::from("WITH a0 AS (SELECT a FROM t)");
    for i in 1..40 {
        sql.push_str(&format!(
            ", a{i} AS (SELECT x.a FROM a{} AS x, a{} AS y)",
            i - 1,
            i - 1
        ));
    }
    sql.push_str(" SELECT z.a FROM a39 AS z");
    let (_, problems) = plan(&sql);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{problems:?}"
    );
    // Each element nests the previous one: past the nesting limit an element is an error node.
    let mut sql = String::from("WITH a0 AS (SELECT a FROM t)");
    for i in 1..200 {
        sql.push_str(&format!(", a{i} AS (SELECT x.a FROM a{} AS x)", i - 1));
    }
    sql.push_str(" SELECT z.a FROM a199 AS z");
    let (_, problems) = plan(&sql);
    assert!(
        problems.contains(&ProblemCode::NestingTooDeep),
        "{problems:?}"
    );
    // The ALWAYS_MISSING an inlined element repeats are bounded by the problem limit.
    let mut sql = String::from("WITH a0 AS (SELECT MISSING + 1 AS m FROM t)");
    for i in 1..40 {
        sql.push_str(&format!(
            ", a{i} AS (SELECT x.m FROM a{} AS x, a{} AS y)",
            i - 1,
            i - 1
        ));
    }
    sql.push_str(" SELECT z.m FROM a39 AS z");
    let (_, problems) = plan_unchecked(&sql);
    // The limit's own problem, and the NESTING_TOO_DEEP of the plan's final depth check.
    assert!(
        problems.len() <= partiql_irgen::MAX_PROBLEMS + 2,
        "{}",
        problems.len()
    );
    assert!(problems.contains(&ProblemCode::LimitExceeded));
}

#[test]
fn a_name_bound_twice_still_resolves_by_its_qualifier() {
    // `x` is bound twice by the aggregation (the aliases `x` and `X`): the root is ambiguous, and
    // `x.a` is then the key `a` qualified by `x`, as before WITH was planned.
    planned(
        "SELECT COUNT(*) AS n FROM t AS x GROUP BY x.a, x.b AS x, x.b AS X HAVING x.a > 1",
        &[],
    );
    // Nor among the WITH elements: an element of that name does not take it.
    planned(
        "WITH x AS (SELECT a FROM t) \
         SELECT COUNT(*) AS n FROM t AS x GROUP BY x.a, x.b AS x, x.b AS X HAVING x.a > 1",
        &[],
    );
}

#[test]
fn retyping_with_elements_for_the_statement_is_bounded() {
    // Each element's own type is the statement's: a wide statement type over many elements is
    // charged per element, so it stops at the plan size limit.
    let mut sql = String::from("WITH e0 AS (SELECT VALUE 1 FROM <<1>>)");
    for i in 1..3000 {
        sql.push_str(&format!(", e{i} AS (SELECT VALUE 1 FROM <<1>>)"));
    }
    sql.push_str(" SELECT VALUE {");
    for i in 0..3000 {
        if i > 0 {
            sql.push_str(", ");
        }
        sql.push_str(&format!("'f{i}': 1"));
    }
    sql.push_str("} FROM <<1>> AS z");
    let (_, problems) = plan_unchecked(&sql);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{problems:?}"
    );
}

/// The window of `sql`'s projection, which must be one.
fn window_of(plan: &Plan) -> &Rel {
    let (_, input) = projection(plan);
    assert!(
        matches!(input.op(), RelOp::Window { .. }),
        "{}",
        plan.dump()
    );
    input
}

#[test]
fn window_functions_are_typed_as_the_reference_types_them() {
    use ProblemCode::{Experimental, FeatureNotSupported, FunctionNotFound};
    // Each call reports EXPERIMENTAL twice, as the reference parser and typer do; RANK,
    // DENSE_RANK and ROW_NUMBER are BIGINT.
    for f in ["RANK", "DENSE_RANK", "ROW_NUMBER"] {
        let sql = format!("SELECT {f}() OVER (ORDER BY x.a) AS r FROM t AS x");
        let p = planned(&sql, &[Experimental, Experimental]);
        assert_eq!(
            root(&p).ty(),
            &bag(row(&[("r", PartiqlShape::of(Static::Int64))]))
        );
    }
    // PERCENT_RANK and CUME_DIST have no signature: FUNCTION_NOT_FOUND, typed DYNAMIC.
    for f in ["PERCENT_RANK", "CUME_DIST"] {
        let sql = format!("SELECT {f}() OVER () AS r FROM t AS x");
        let p = planned(&sql, &[Experimental, Experimental, FunctionNotFound]);
        assert_eq!(root(&p).ty(), &bag(row(&[("r", PartiqlShape::Dynamic)])));
    }
    // LAG without an offset or a default: a BIGINT 1 and a NULL typed DYNAMIC, so the call is
    // typed by its value.
    let p = planned(
        "SELECT LAG(x.a) OVER (PARTITION BY x.b ORDER BY x.a DESC) AS l FROM t AS x",
        &[Experimental, Experimental],
    );
    assert_eq!(root(&p).ty(), &bag(row(&[("l", int())])));
    let RelOp::Window {
        functions,
        collations,
        partitions,
        ..
    } = window_of(&p).op()
    else {
        unreachable!()
    };
    let sig = functions[0].signature();
    assert_eq!(sig.name(), "lag");
    assert_eq!(
        sig.params(),
        [
            int(),
            PartiqlShape::of(Static::Int64),
            PartiqlShape::Dynamic
        ]
    );
    assert!(!sig.is_ignore_nulls());
    let args = functions[0].args();
    assert!(matches!(args[1].op(), RexOp::Lit { .. }), "{}", p.dump());
    assert_eq!(args[1].ty(), &PartiqlShape::of(Static::Int64));
    assert_eq!(args[2].ty(), &PartiqlShape::Dynamic);
    assert_eq!(collations[0].order(), partiql_ir::Order::Desc);
    assert_eq!(collations[0].nulls(), partiql_ir::Nulls::First);
    assert_eq!(partitions[0].ty(), &string());
    // A value and a default of different types: DYNAMIC. IGNORE NULLS is not supported, and
    // the call is still typed.
    let p = planned(
        "SELECT LEAD(x.a, 2, 'none') IGNORE NULLS OVER (ORDER BY x.a) AS l FROM t AS x",
        &[Experimental, Experimental, FeatureNotSupported],
    );
    assert_eq!(root(&p).ty(), &bag(row(&[("l", PartiqlShape::Dynamic)])));
    let RelOp::Window { functions, .. } = window_of(&p).op() else {
        unreachable!()
    };
    assert!(functions[0].signature().is_ignore_nulls());
    // A call inside an expression of the projection, and SELECT VALUE.
    let p = planned(
        "SELECT VALUE RANK() OVER (ORDER BY x.a) + 1 FROM t AS x",
        &[Experimental, Experimental],
    );
    window_of(&p);
}

#[test]
fn each_window_function_call_is_a_window_over_the_next_ones() {
    use ProblemCode::Experimental;
    let p = planned(
        "SELECT RANK() OVER (ORDER BY x.a) AS r, ROW_NUMBER() OVER (ORDER BY x.b) AS n \
         FROM t AS x ORDER BY x.a LIMIT 1",
        &[Experimental; 4],
    );
    let i64 = PartiqlShape::of(Static::Int64);
    assert_eq!(
        root(&p).ty(),
        &array(row(&[("r", i64.clone()), ("n", i64)]))
    );
    let (_, limit) = projection(&p);
    let RelOp::Limit { input: sort, .. } = limit.op() else {
        panic!("{}", p.dump());
    };
    let RelOp::Sort { input: outer, .. } = sort.op() else {
        panic!("{}", p.dump());
    };
    let RelOp::Window {
        input: inner,
        functions,
        ..
    } = outer.op()
    else {
        panic!("{}", p.dump());
    };
    assert_eq!(functions[0].signature().name(), "rank");
    let names: Vec<&str> = outer.ty().fields().iter().map(|f| f.name()).collect();
    assert_eq!(names, ["x", "$window_func_1", "$window_func_0"]);
    let RelOp::Window { functions, .. } = inner.op() else {
        panic!("{}", p.dump());
    };
    assert_eq!(functions[0].signature().name(), "row_number");
}

#[test]
fn window_functions_elsewhere_are_not_implemented_yet() {
    for sql in [
        "SELECT x.a FROM t AS x WHERE RANK() OVER (ORDER BY x.a) = 1",
        "SELECT x.a FROM t AS x ORDER BY RANK() OVER (ORDER BY x.a)",
        "SELECT x.a, RANK() OVER (ORDER BY x.a) AS r FROM t AS x GROUP BY x.a",
        "SELECT COUNT(*) AS c, RANK() OVER (ORDER BY x.a) AS r FROM t AS x",
        "SELECT LAG(RANK() OVER (ORDER BY x.a)) OVER (ORDER BY x.a) AS l FROM t AS x",
        "SELECT RANK() OVER w AS r FROM t AS x",
        "SELECT RANK() OVER (w ORDER BY x.a) AS r FROM t AS x",
        "SELECT RANK() OVER (PARTITION BY x.a + 1) AS r FROM t AS x",
        "SELECT RANK() OVER (PARTITION BY @x) AS r FROM t AS x",
        "PIVOT RANK() OVER (ORDER BY x.a) AT x.b FROM t AS x",
    ] {
        let (_, problems) = plan(sql);
        assert!(
            problems.contains(&ProblemCode::NotImplemented),
            "{sql}: {problems:?}"
        );
        // The reference parser reports every call, planned or not.
        assert!(
            problems.contains(&ProblemCode::Experimental),
            "{sql}: {problems:?}"
        );
    }
}

#[test]
fn window_function_calls_are_located_as_the_reference_parser_locates_them() {
    use partiql_common::syntax::location::{BytePosition, Location};
    let sql = "SELECT y, LAG(x.a) OVER (ORDER BY x.a) AS l FROM t AS x";
    let parsed = partiql_parser::Parser::default().parse(sql).unwrap();
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    let located: Vec<_> = problems
        .problems
        .iter()
        .map(|p| (p.code(), p.location().cloned()))
        .collect();
    let start = sql.find("LAG").unwrap();
    let end = sql.find(" AS l").unwrap();
    let call = Location {
        start: BytePosition::from(start),
        end: BytePosition::from(end),
    };
    assert_eq!(
        located,
        [
            (ProblemCode::Experimental, Some(call)),
            (ProblemCode::Experimental, None),
            (ProblemCode::VarRefNotFound, None),
        ]
    );
    // Without the parser's locations, no problem has one.
    let mut problems = Collector::default();
    Planner::default()
        .plan_statement(&session(), &parsed.statements[0].node, &mut problems)
        .unwrap();
    assert_eq!(problems.problems.len(), 3);
    assert!(problems.problems.iter().all(|p| p.location().is_none()));
}

#[test]
fn many_window_function_calls_stop_at_the_nesting_limit() {
    // Each call is a window over the next one's: past the nesting limit the rest are not
    // planned, and planning neither recurses without bound nor overflows its stack.
    let items: Vec<String> = (0..100)
        .map(|i| format!("RANK() OVER () AS r{i}"))
        .collect();
    let sql = format!("SELECT {} FROM t", items.join(", "));
    let (_, problems) = plan_unchecked(&sql);
    assert!(
        problems.contains(&ProblemCode::NestingTooDeep),
        "{problems:?}"
    );
}

#[test]
fn a_window_function_call_is_reported_once_however_often_it_is_converted() {
    // ORDER BY the alias of a window function call copies the call, which the reference does
    // not plan in ORDER BY; the call in the text is reported once, as the reference parser does.
    let sql = "SELECT RANK() OVER (ORDER BY x.a) AS r FROM t AS x ORDER BY r";
    let (_, problems) = plan(sql);
    assert_eq!(
        problems,
        [
            ProblemCode::Experimental,
            ProblemCode::NotImplemented,
            ProblemCode::Experimental
        ]
    );
    assert_eq!(
        messages(sql)[1],
        "not implemented yet: window function calls in ORDER BY"
    );
}

/// Every problem of `sql` with the text it locates, the located ones only.
fn located_texts(sql: &str) -> Vec<(ProblemCode, String)> {
    let parsed = partiql_parser::Parser::default().parse(sql).expect(sql);
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    problems
        .problems
        .iter()
        .filter_map(|p| {
            let l = p.location()?;
            let (start, end) = (l.start.0.to_usize(), l.end.0.to_usize());
            Some((p.code(), sql[start..end].to_string()))
        })
        .collect()
}

#[test]
fn window_function_calls_are_located_in_nested_queries_set_operations_and_with_elements() {
    use ProblemCode::Experimental;
    let rank = |n: &str| (Experimental, format!("RANK() OVER (ORDER BY {n}.a)"));
    // In a FROM subquery, and in a subquery of the SELECT list after a multi-byte character
    // (the FROM is converted first).
    assert_eq!(
        located_texts(
            "SELECT 'é' AS e, (SELECT VALUE RANK() OVER (ORDER BY y.a) FROM t AS y) AS s \
             FROM (SELECT RANK() OVER (ORDER BY z.a) AS r FROM t AS z) AS x"
        ),
        [rank("z"), rank("y")]
    );
    // On both sides of a set operation.
    assert_eq!(
        located_texts(
            "SELECT RANK() OVER (ORDER BY y.a) AS r FROM t AS y \
             UNION ALL SELECT RANK() OVER (ORDER BY z.a) AS r FROM t AS z"
        ),
        [rank("y"), rank("z")]
    );
    // In a WITH element, converted once however often it is referenced, and in one that is
    // not referenced.
    assert_eq!(
        located_texts(
            "WITH q AS (SELECT RANK() OVER (ORDER BY y.a) AS r FROM t AS y), \
             u AS (SELECT RANK() OVER (ORDER BY z.a) AS r FROM t AS z) \
             SELECT l.r FROM q AS l, q AS m"
        ),
        [rank("y"), rank("z")]
    );
}

#[test]
fn a_window_function_calls_value_is_not_found_by_a_binding_name() {
    use ProblemCode::Experimental;
    let i64 = || PartiqlShape::of(Static::Int64);
    // A FROM binding of the name the call's window binds: each reference names the binding.
    let p = planned(
        "SELECT \"$window_func_0\".a AS q, RANK() OVER (ORDER BY \"$window_func_0\".a) AS r \
         FROM t AS \"$window_func_0\"",
        &[Experimental, Experimental],
    );
    assert_eq!(root(&p).ty(), &bag(row(&[("q", int()), ("r", i64())])));
    // Nor is a binding of that name further out shadowed by it.
    let p = planned(
        "SELECT VALUE (SELECT VALUE [RANK() OVER (ORDER BY y.a), \"$window_func_0\".b] \
         FROM t AS y) FROM t AS \"$window_func_0\"",
        &[Experimental, Experimental],
    );
    // `"$window_func_0".b` is the outer row's STRING field, one scope out.
    assert!(p.dump().contains("RexPathKey :: String"), "{}", p.dump());
    // A window of a DYNAMIC value leaves the columns of the rows found by their names.
    let p = planned(
        "SELECT PERCENT_RANK() OVER () AS p, a FROM t",
        &[Experimental, Experimental, ProblemCode::FunctionNotFound],
    );
    assert_eq!(
        root(&p).ty(),
        &bag(row(&[("p", PartiqlShape::Dynamic), ("a", int())]))
    );
}

#[test]
fn a_written_default_of_lead_and_lag_is_typed_as_written() {
    use ProblemCode::Experimental;
    // As the reference converts it: a written default is the expression as written, so a
    // NULL or MISSING is typed as that literal, not as the unwritten default (a NULL typed
    // DYNAMIC); the call is typed by its value.
    let unwritten = {
        let p = planned(
            "SELECT LAG(x.a) OVER (ORDER BY x.a) AS l FROM t AS x",
            &[Experimental, Experimental],
        );
        let RelOp::Window { functions, .. } = window_of(&p).op() else {
            unreachable!()
        };
        functions[0].signature().params()[2].clone()
    };
    assert_eq!(unwritten, PartiqlShape::Dynamic);
    for default in ["NULL", "MISSING"] {
        let sql = format!("SELECT LAG(x.a, 1, {default}) OVER (ORDER BY x.a) AS l FROM t AS x");
        let p = planned(&sql, &[Experimental, Experimental]);
        assert_eq!(root(&p).ty(), &bag(row(&[("l", int())])), "{sql}");
        let RelOp::Window { functions, .. } = window_of(&p).op() else {
            unreachable!()
        };
        let params = functions[0].signature().params();
        assert_eq!(params[2], PartiqlShape::Undefined, "{sql}");
        assert_ne!(params[2], unwritten, "{sql}");
    }
}

#[test]
fn window_function_calls_in_blocks_not_converted_are_not_reported() {
    // A call in a block that reports NOT_IMPLEMENTED before converting its projection reports
    // nothing else (the reference parser would report the call; such a statement does not
    // plan as the reference's does in any case).
    for sql in [
        "SELECT RANK() OVER () AS r",
        "SELECT RANK() OVER (ORDER BY x.a) AS r FROM t AS x GROUP BY x.a GROUP AS g",
    ] {
        let (_, problems) = plan(sql);
        assert_eq!(problems, [ProblemCode::NotImplemented], "{sql}");
    }
    // A call nested in another's arguments is not planned, with its own message.
    let sql = "SELECT LAG(RANK() OVER (ORDER BY x.a)) OVER (ORDER BY x.a) AS l FROM t AS x";
    assert!(messages(sql).contains(
        &"not implemented yet: a window function call in the arguments, partitions or \
          ordering of another"
            .to_string()
    ));
}

/// The window function call that is the first select item of `parsed`'s query, to edit.
fn first_window_call<'a>(
    parsed: &'a mut partiql_parser::Parsed<'_>,
) -> &'a mut partiql_ast::ast::AstNode<partiql_ast::ast::WindowCall> {
    use partiql_ast::ast::{Expr, ProjectItem, ProjectionKind, QuerySet, Statement};
    let Statement::Query(q) = &mut parsed.statements[0].node else {
        panic!("not a query")
    };
    let QuerySet::Select(sel) = &mut q.query.node.set.node else {
        panic!("not a SELECT")
    };
    let ProjectionKind::ProjectList(items) = &mut sel.node.project.node.kind else {
        panic!("not a SELECT list")
    };
    let ProjectItem::ProjectExpr(item) = &mut items[0].node else {
        panic!("not an expression item")
    };
    let Expr::WindowCall(w) = &mut *item.expr else {
        panic!("not a window function call")
    };
    w
}

#[test]
fn a_window_function_the_parser_does_not_name_is_not_implemented() {
    // The parser makes window function calls of its names only; a statement built otherwise
    // may name any function.
    let mut parsed = partiql_parser::Parser::default()
        .parse("SELECT RANK() OVER () AS r FROM t")
        .unwrap();
    let w = first_window_call(&mut parsed);
    w.node.call.node.func_name.value = "NTILE".to_string();
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    let codes: Vec<ProblemCode> = problems.problems.iter().map(|p| p.code()).collect();
    assert_eq!(
        codes,
        [ProblemCode::Experimental, ProblemCode::NotImplemented]
    );
    assert!(problems.problems[1]
        .message()
        .contains("this window function"));
}

#[test]
fn a_window_past_the_plan_size_limit_is_not_planned() {
    // The window's input exceeds the plan size limit: the window stops there, as the rest of
    // the typer does, and is planned as an error relation, not a window.
    let fields: Vec<String> = (0..1000).map(|i| format!("'a{i}': 1")).collect();
    let refs = vec!["x"; 3000].join(", ");
    let sql = format!(
        "SELECT RANK() OVER (PARTITION BY y.nope) AS r \
         FROM (SELECT VALUE [{refs}] FROM [{{{}}}] AS x) AS y",
        fields.join(", ")
    );
    let (p, problems) = plan_unchecked(&sql);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{problems:?}"
    );
    assert!(!p.dump().contains("RelWindow"), "{}", p.dump());
}

#[test]
fn a_window_binding_shadows_no_group_by_key_of_an_outer_block() {
    // The window's binding is found by no name, so a nested block with a window call keeps
    // substituting the outer block's GROUP BY key of that name.
    let p = planned(
        "SELECT g AS k, \
         (SELECT VALUE [RANK() OVER (ORDER BY y.a), \"$window_func_0\".a] FROM t AS y) AS s \
         FROM t AS \"$window_func_0\" GROUP BY \"$window_func_0\".a AS g",
        &[ProblemCode::Experimental, ProblemCode::Experimental],
    );
    assert!(!p.dump().contains("RexError"), "{}", p.dump());
}

#[test]
fn window_function_messages_name_the_call_and_the_operator() {
    assert_eq!(
        messages("SELECT percent_rank() OVER () AS r FROM t"),
        [
            "experimental: window function call",
            "experimental: window operator",
            "window function percent_rank is not supported (it has no signature)",
        ]
    );
}

#[test]
fn a_window_function_offset_that_is_no_literal_is_not_implemented() {
    // The parser makes LEAD and LAG calls with a literal offset only; a statement built
    // otherwise may have any expression there.
    let mut parsed = partiql_parser::Parser::default()
        .parse("SELECT LAG(x.a, 1) OVER (ORDER BY x.a) AS l FROM t AS x")
        .unwrap();
    let w = first_window_call(&mut parsed);
    let value = w.node.call.node.args[0].clone();
    w.node.call.node.args[1] = value;
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    let codes: Vec<ProblemCode> = problems.problems.iter().map(|p| p.code()).collect();
    assert_eq!(
        codes,
        [ProblemCode::Experimental, ProblemCode::NotImplemented]
    );
    assert!(problems.problems[1]
        .message()
        .contains("this offset of a window function call"));
}

#[test]
fn a_window_function_call_in_a_nested_block_has_that_blocks_message() {
    // A nested block does not keep the reason of the clause around it: a call in the WHERE of
    // a subquery in ORDER BY is outside a SELECT list, not in ORDER BY.
    let sql = "SELECT x.a FROM t AS x \
               ORDER BY (SELECT VALUE y.a FROM t AS y WHERE RANK() OVER () = 1)";
    let m = messages(sql);
    assert!(
        m.contains(
            &"not implemented yet: window function calls outside a SELECT list or SELECT VALUE"
                .to_string()
        ),
        "{m:?}"
    );
    assert!(!m.iter().any(|m| m.contains("in ORDER BY")), "{m:?}");
}
