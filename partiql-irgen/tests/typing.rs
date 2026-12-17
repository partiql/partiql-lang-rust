//! The typing rules of the planner, one test per rule, over a small catalog.

use std::sync::Arc;

use partiql_catalog::typed::{Identifier, Name, Session, Table, TypedCatalog};
use partiql_ir::{ExclusionItem, Plan, Rel, RelOp, Rex, RexOp};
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
    // A MAP column.
    let maps = Table::new(
        Name::of(["maps"]).unwrap(),
        bag(row(&[(
            "m",
            PartiqlShape::of(Static::Map(
                partiql_types::MapType::new(string(), int()).unwrap(),
            )),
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
            maps,
            wide("w500", 500),
            wide("w1000", 1000),
            wide("w1500", 1500),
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

/// Datetime literals are typed as in the reference typing results: the precision written, else
/// 6, and an offset in the text makes the type one with a time zone.
#[test]
fn datetime_literals() {
    use partiql_value::{DateTime, Value};
    use std::num::NonZeroU8;
    let lit = |sql: &str| {
        let (p, problems) = plan(sql);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
        let rex = root(&p).clone();
        let RexOp::Lit { value, .. } = rex.op() else {
            panic!("{sql}: not a literal: {}", p.dump());
        };
        (value.clone(), rex.ty().clone())
    };
    let jan = NonZeroU8::new(1).unwrap();
    let of = |s| PartiqlShape::of(s);
    assert_eq!(
        lit("DATE '2024-01-01'"),
        (
            Value::from(DateTime::from_ymd(2024, jan, 1)),
            of(Static::Date)
        )
    );
    assert_eq!(
        lit("TIME '12:30:00.25'"),
        (
            Value::from(DateTime::from_hms_nano(12, 30, 0, 250_000_000)),
            of(Static::Time(6))
        )
    );
    assert_eq!(lit("TIME (3) '12:30:00'").1, of(Static::Time(3)));
    assert_eq!(
        lit("TIME WITHOUT TIME ZONE '12:30:00'").1,
        of(Static::Time(6))
    );
    // `==` compares a zoned value by UTC only; Debug also shows the local time and offset.
    let same = |l: (Value, PartiqlShape), r: (Value, PartiqlShape)| {
        assert_eq!(format!("{l:?}"), format!("{r:?}"));
    };
    same(
        lit("TIME WITH TIME ZONE '12:30:00+01:00'"),
        (
            Value::from(DateTime::from_hms_nano_tz(12, 30, 0, 0, Some(1), Some(0))),
            of(Static::TimeTz(6)),
        ),
    );
    assert_eq!(lit("TIME '12:30:00-01:00'").1, of(Static::TimeTz(6)));
    assert_eq!(
        lit("TIMESTAMP '2024-01-01 00:00:00'"),
        (
            Value::from(DateTime::from_ymdhms_nano_offset_minutes(
                2024, jan, 1, 0, 0, 0, 0, None
            )),
            of(Static::Timestamp(6))
        )
    );
    same(
        lit("TIMESTAMP(0) WITH TIME ZONE '2024-01-01 00:00:00+00:00'"),
        (
            Value::from(DateTime::from_ymdhms_nano_offset_minutes(
                2024,
                jan,
                1,
                0,
                0,
                0,
                0,
                Some(0),
            )),
            of(Static::TimestampTz(0)),
        ),
    );
    assert_eq!(
        lit("TIMESTAMP '2024-01-01 00:00:00+05:45'").1,
        of(Static::TimestampTz(6))
    );
    // Inside a collection literal too.
    assert_eq!(ty("[DATE '2024-01-01']"), array(of(Static::Date)));
}

/// A datetime literal the reference rejects is an error node: text that is not a value of its
/// type is an internal error there, a precision out of range an invalid type; an interval or
/// a type form the reference does not parse is not implemented.
///
/// Only text not of the literal's form (`DATE ':2'`) has a typing record (`tpc_h/tpc-h-03`).
/// The other rows follow the reference's parser and planner source, not a record: a record
/// that disagrees with one of them is new information, not a regression.
#[test]
fn datetime_literals_the_reference_rejects() {
    for (sql, code) in [
        ("DATE '2023-02-29'", ProblemCode::InternalError),
        ("DATE ':2'", ProblemCode::InternalError),
        ("TIME '24:00:00'", ProblemCode::InternalError),
        ("TIME WITH TIME ZONE '12:00:00'", ProblemCode::InternalError),
        (
            "TIME WITHOUT TIME ZONE '12:00:00+01:00'",
            ProblemCode::InternalError,
        ),
        (
            "TIMESTAMP '2024-01-01T00:00:00'",
            ProblemCode::InternalError,
        ),
        (
            "TIMESTAMP '2024-01-01 00:00:00-00:00'",
            ProblemCode::InternalError,
        ),
        // The reference's parser rejects this as it rejects malformed text; this planner reports
        // the code of a CAST target's precision instead, on purpose (see `convert/datetime.rs`).
        ("TIME (10) '12:00:00'", ProblemCode::InvalidType),
        ("INTERVAL '1' DAY", ProblemCode::NotImplemented),
        ("DATE (3) '2024-01-01'", ProblemCode::NotImplemented),
    ] {
        let (p, problems) = plan(sql);
        assert_eq!(problems, vec![code], "{sql}");
        assert!(
            matches!(root(&p).op(), RexOp::Error { .. }),
            "{sql}: {}",
            p.dump()
        );
    }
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
    // {'_1': x} END`, and SELECT * the spread of those, typed DYNAMIC, as in the reference
    // typing results.
    let (p, problems) = plan("SELECT * FROM anything");
    assert!(problems.is_empty(), "{problems:?}");
    let (proj, _) = projection(&p);
    assert_eq!(proj.ty(), &PartiqlShape::Dynamic);
    let RexOp::Spread { args, .. } = proj.op() else {
        panic!("{}", p.dump());
    };
    assert!(matches!(args[0].op(), RexOp::Case { .. }), "{}", p.dump());
}

#[test]
fn a_star_over_a_value_that_is_not_a_row_is_a_valid_dynamic_spread() {
    // DYNAMIC, an open struct, a scalar, a VARIANT, a path from an AT binding: each star item is
    // tested by a CASE typed DYNAMIC, so the spread is DYNAMIC, as the reference typing results
    // type it, and the plan validates.
    for (sql, problems) in [
        ("SELECT * FROM anything AS x", &[][..]),
        ("SELECT x.* FROM anything AS x", &[]),
        ("SELECT * FROM opens AS x", &[]),
        ("SELECT x.* FROM opens AS x", &[]),
        ("SELECT * FROM <<1>> AS x", &[]),
        ("SELECT v.* FROM variants AS x, x.v AS v", &[]),
        ("SELECT x.a, x.* FROM anything AS x", &[]),
        (
            "SELECT i.a.* FROM t AS x AT i",
            &[
                ProblemCode::PathSymbolNeverSucceeds,
                ProblemCode::PathSymbolNeverSucceeds,
                ProblemCode::PathSymbolNeverSucceeds,
                ProblemCode::AlwaysMissing,
            ],
        ),
    ] {
        let p = planned(sql, problems);
        assert_eq!(root(&p).ty(), &bag(PartiqlShape::Dynamic), "{sql}");
        let (proj, _) = projection(&p);
        assert!(
            matches!(proj.op(), RexOp::Spread { .. }),
            "{sql}: {}",
            p.dump()
        );
        assert_eq!(proj.ty(), &PartiqlShape::Dynamic, "{sql}");
    }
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
        "INTERVAL '1' DAY",
    ] {
        let (_, problems) = plan(sql);
        assert!(problems.contains(&ProblemCode::NotImplemented), "{sql}");
    }
}

#[test]
fn listeners_decide_whether_planning_stops() {
    let parse = |sql| partiql_parser::Parser::default().parse(sql).unwrap();
    let both = parse("[nope, INTERVAL '1' DAY]");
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
    problems_in(&session, sql)
        .iter()
        .map(|(code, _)| *code)
        .collect()
}

/// The problems (code and message) of planning `sql` in `session`.
fn problems_in(session: &Session, sql: &str) -> Vec<(ProblemCode, String)> {
    let parsed = partiql_parser::Parser::default().parse(sql).unwrap();
    let mut problems = Collector::default();
    Planner::default()
        .plan(session, &parsed, &mut problems)
        .unwrap();
    problems
        .problems
        .iter()
        .map(|p| (p.code(), p.message().to_string()))
        .collect()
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

/// A catalog whose name is `default` until `renamed` is set, and `renamed` after: a session
/// built while it is `default` then has no current catalog, so every table lookup fails.
#[derive(Debug, Default)]
struct Renamed {
    renamed: std::sync::atomic::AtomicBool,
}

impl TypedCatalog for Renamed {
    fn name(&self) -> &str {
        if self.renamed.load(std::sync::atomic::Ordering::Relaxed) {
            "renamed"
        } else {
            "default"
        }
    }

    fn get_table(&self, _session: &Session, _name: &Name) -> Option<Table> {
        None
    }

    fn resolve_table(&self, _session: &Session, _id: &Identifier) -> Option<Name> {
        None
    }

    fn has_namespaces(&self) -> bool {
        false
    }
}

/// The problems of `sql` in a session whose table lookups all fail.
fn problems_with_failing_lookups(sql: &str) -> Vec<(ProblemCode, String)> {
    let catalog = Arc::new(Renamed::default());
    let session = Session::builder()
        .catalog("default")
        .catalogs([catalog.clone() as Arc<dyn TypedCatalog>])
        .build()
        .unwrap();
    catalog
        .renamed
        .store(true, std::sync::atomic::Ordering::Relaxed);
    problems_in(&session, sql)
}

#[test]
fn a_failed_table_lookup_is_an_internal_error() {
    let problems = problems_with_failing_lookups("q");
    let codes: Vec<_> = problems.iter().map(|(code, _)| *code).collect();
    assert_eq!(
        codes,
        [ProblemCode::InternalError, ProblemCode::VarRefNotFound]
    );
    // The message says why the lookup failed.
    assert_eq!(problems[0].1, "Current catalog does not exist: \"default\"");
}

#[test]
fn failed_table_lookups_are_bounded_by_the_problem_limit() {
    // Each name reports a failed lookup and an unresolved name: past the limit, the limit's
    // own problem once instead.
    let sql = format!(
        "SELECT VALUE [{}] FROM [1] AS x",
        vec!["q"; 6_000].join(", ")
    );
    let problems: Vec<_> = problems_with_failing_lookups(&sql)
        .into_iter()
        .map(|(code, _)| code)
        .collect();
    assert_eq!(problems.len(), partiql_irgen::MAX_PROBLEMS + 1);
    assert_eq!(problems.last(), Some(&ProblemCode::LimitExceeded));
    assert_eq!(
        problems
            .iter()
            .filter(|&&c| c == ProblemCode::LimitExceeded)
            .count(),
        1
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
    // A substituted key reads the grouped block's binding: a nested block that binds the alias
    // itself does not capture it, and one that binds the key's own name keeps it as written.
    let sql = "SELECT VALUE (SELECT VALUE x.a FROM t AS a) FROM t AS x GROUP BY x.a";
    assert_eq!(ty(sql), bag(bag(int())), "{sql}");
    let sql = "SELECT VALUE (SELECT VALUE x.a FROM t AS k) FROM t AS x GROUP BY x.a AS k";
    // A nested binding of the key's alias does not capture the key: it is read by position.
    assert_eq!(ty(sql), bag(bag(int())), "{sql}");
}

#[test]
fn group_keys_are_read_in_nested_blocks_that_bind_their_alias_or_have_sources() {
    // Each key is the grouped block's own, wherever the nested block reads it: in its
    // projection, its WHERE, its FROM sources, its own GROUP BY, or a block nested in it. The
    // nested `k` is its own source, and binds no name of the key `x.a`.
    for (sql, expected) in [
        (
            "SELECT VALUE (SELECT VALUE x.a FROM t AS k) FROM t AS x GROUP BY x.a AS k",
            bag(bag(int())),
        ),
        (
            "SELECT VALUE (SELECT VALUE x.a + 1 FROM t AS k) FROM t AS x GROUP BY x.a + 1 AS k",
            bag(bag(int())),
        ),
        (
            "SELECT VALUE (SELECT VALUE k.b FROM t AS k WHERE k.a = x.a) FROM t AS x \
             GROUP BY x.a AS k",
            bag(bag(string())),
        ),
        (
            "SELECT VALUE (SELECT VALUE v FROM <<x.a>> AS k, <<1>> AS v) FROM t AS x \
             GROUP BY x.a AS k",
            bag(bag(int())),
        ),
        (
            "SELECT VALUE (SELECT VALUE (SELECT VALUE x.a FROM <<1>> AS z) FROM t AS k) \
             FROM t AS x GROUP BY x.a AS k",
            bag(bag(bag(int()))),
        ),
        (
            "SELECT VALUE (SELECT VALUE COUNT(*) FROM <<1>> AS y GROUP BY x.a) FROM t AS x \
             GROUP BY x.a AS k",
            bag(bag(PartiqlShape::of(Static::Int64))),
        ),
        // A key read as an implicit attribute, `a`, in a nested block whose sources have no
        // field `a`, or in a nested FROM source, which sees no binding of its own block.
        (
            "SELECT VALUE (SELECT VALUE a FROM <<1>> AS y) FROM t AS x GROUP BY a AS k",
            bag(bag(int())),
        ),
        (
            "SELECT VALUE (SELECT VALUE a + 1 FROM <<1>> AS y) FROM t AS x GROUP BY a + 1 AS k",
            bag(bag(int())),
        ),
        (
            "SELECT VALUE (SELECT VALUE y FROM <<a>> AS y) FROM t AS x GROUP BY a AS k",
            bag(bag(int())),
        ),
    ] {
        assert_eq!(ty(sql), expected, "{sql}");
    }
}

#[test]
fn a_key_read_as_an_implicit_attribute_stays_a_field_of_a_nested_source_that_may_have_it() {
    // A nested source whose rows may have a field `a` (rows of unknown type) reads its own.
    let sql = "SELECT VALUE (SELECT VALUE a FROM anything AS y) FROM t AS x GROUP BY a AS k";
    assert_eq!(ty(sql), bag(bag(PartiqlShape::Dynamic)), "{sql}");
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
    let (p, problems) = plan(sql);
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

/// The names of the aggregation routines called in `dump`, in order.
fn agg_calls(dump: &str) -> Vec<&str> {
    dump.lines()
        .filter(|l| l.contains("agg: RoutineRef"))
        .filter_map(|l| l.split("RoutineRef {name: \"$system\".\"").nth(1))
        .filter_map(|l| l.split('"').next())
        .collect()
}

/// The input of each aggregation in `dump`, in order, trimmed.
fn agg_inputs(dump: &str) -> Vec<&str> {
    let lines: Vec<&str> = dump.lines().map(str::trim).collect();
    lines
        .windows(2)
        .filter(|w| w[0].contains("RelAggregate ::"))
        .map(|w| w[1].strip_prefix("input: ").unwrap_or(w[1]))
        .collect()
}

/// The lines of `dump` that are a relation of `kind`, trimmed.
fn rels<'d>(dump: &'d str, kind: &str) -> Vec<&'d str> {
    dump.lines()
        .map(str::trim)
        .filter(|l| l.split(" :: ").next().is_some_and(|k| k.ends_with(kind)))
        .collect()
}

#[test]
fn aggregation_calls_in_a_nested_order_by_limit_or_offset_are_the_enclosing_blocks() {
    // The enclosing block computes the calls of a nested query's ORDER BY, LIMIT and OFFSET (in
    // that order) when the nested query is in its projection, HAVING or ORDER BY; the nested
    // block reads them as `$agg_<n>`, and is not an aggregation itself.
    let sql = "SELECT VALUE (SELECT VALUE x FROM <<1, 2>> AS x \
               ORDER BY MAX(o.a) LIMIT COUNT(*) OFFSET SUM(o.a)) FROM t AS o";
    let (p, problems) = plan(sql);
    assert!(problems.is_empty(), "{problems:?}");
    let dump = p.dump();
    assert_eq!(agg_calls(&dump), ["max", "count", "sum"], "{dump}");
    assert_eq!(
        rels(&dump, "RelAggregate"),
        ["input: RelAggregate :: Rel[$agg_0: Int32, $agg_1: Int64, $agg_2: Int64]"],
        "{dump}"
    );
    // The outer block is one group; the nested block reads its calls one scope out.
    assert_eq!(root(&p).ty(), &bag(array(int())), "{dump}");
    let sort = dump.split("collations[0]").nth(1).expect("a sort key");
    assert!(
        sort.lines()
            .nth(1)
            .is_some_and(|l| l.contains("RexVar :: Int32 {scope: 1, offset: 0}")),
        "{dump}"
    );
    for (clause, offset) in [("limit", 1), ("offset", 2)] {
        let value = format!("{clause}: RexVar :: Int64 {{scope: 1, offset: {offset}}}");
        assert!(dump.lines().any(|l| l.trim() == value), "{value} {dump}");
    }

    // In HAVING and ORDER BY too, after the projection's own calls.
    let sql = "SELECT o.b AS b, SUM(o.a) AS s FROM t AS o GROUP BY o.b \
               HAVING (SELECT VALUE x FROM <<1>> AS x LIMIT COUNT(*)) IS NOT NULL \
               ORDER BY (SELECT VALUE x FROM <<1>> AS x ORDER BY MIN(o.a))";
    let (p, problems) = plan(sql);
    assert!(problems.is_empty(), "{problems:?}");
    let dump = p.dump();
    assert_eq!(agg_calls(&dump), ["sum", "count", "min"], "{dump}");
    assert_eq!(rels(&dump, "RelAggregate").len(), 1, "{dump}");

    // Within one clause the calls are numbered in the order of the text, a moved call among the
    // clause's own.
    let sql = "SELECT VALUE [(SELECT VALUE x FROM <<1>> AS x ORDER BY SUM(o.a)), MAX(o.a)] \
               FROM t AS o";
    let (p, problems) = plan(sql);
    assert!(problems.is_empty(), "{problems:?}");
    let dump = p.dump();
    assert_eq!(agg_calls(&dump), ["sum", "max"], "{dump}");
    assert_eq!(
        rels(&dump, "RelAggregate"),
        ["input: RelAggregate :: Rel[$agg_0: Int64, $agg_1: Int32]"],
        "{dump}"
    );
}

#[test]
fn a_nested_query_reached_through_another_nested_order_by_gives_its_calls_outward() {
    // The nested query's ORDER BY holds another query, whose ORDER BY call the outermost block
    // computes as well; a query in the nested projection gives its calls to the nested block.
    let sql = "SELECT VALUE (SELECT VALUE x FROM <<1>> AS x ORDER BY \
               (SELECT VALUE y FROM <<2>> AS y ORDER BY SUM(o.a))) FROM t AS o";
    let (p, problems) = plan(sql);
    assert!(problems.is_empty(), "{problems:?}");
    let dump = p.dump();
    assert_eq!(
        rels(&dump, "RelAggregate"),
        ["input: RelAggregate :: Rel[$agg_0: Int64]"],
        "{dump}"
    );
    let sql = "SELECT VALUE (SELECT VALUE (SELECT VALUE y FROM <<2>> AS y ORDER BY COUNT(*)) \
               FROM <<1>> AS x) FROM t AS o";
    let (p, problems) = plan(sql);
    assert!(problems.is_empty(), "{problems:?}");
    let dump = p.dump();
    let aggs = rels(&dump, "RelAggregate");
    assert_eq!(
        aggs,
        ["input: RelAggregate :: Rel[$agg_0: Int64]"],
        "{dump}"
    );
    // The block that computes it is the middle one, over `x`.
    let middle = dump.split("RelAggregate").nth(1).expect("an aggregation");
    assert!(
        middle
            .lines()
            .nth(1)
            .is_some_and(|l| l.contains("RelScan :: Rel[x: Int32]")),
        "{dump}"
    );
}

#[test]
fn a_moved_call_is_typed_in_the_enclosing_block_and_read_by_name() {
    // Its arguments see the enclosing block's bindings only, so a nested binding is unresolved.
    assert_eq!(
        problems_of("SELECT VALUE (SELECT VALUE 1 FROM <<1>> AS x ORDER BY SUM(x)) FROM t AS o"),
        [ProblemCode::VarRefNotFound]
    );
    // A nested block that is an aggregation binds `$agg_0` too, and its ORDER BY reads its own:
    // the query sorts by the nested `COUNT(*)`, not by `SUM(o.a)`. This is kept to match the
    // reference typer, which names the moved call before the nested block names its own.
    let sql = "SELECT VALUE (SELECT VALUE COUNT(*) FROM <<1>> AS x ORDER BY SUM(o.a)) FROM t AS o";
    let (p, problems) = plan(sql);
    assert!(problems.is_empty(), "{problems:?}");
    let dump = p.dump();
    assert_eq!(agg_calls(&dump), ["sum", "count"], "{dump}");
    let sort = dump.split("collations[0]").nth(1).expect("a sort key");
    assert!(
        sort.lines()
            .nth(1)
            .is_some_and(|l| l.contains("RexVar :: Int64 {scope: 0, offset: 0}")),
        "{dump}"
    );
}

#[test]
fn a_nested_block_keeps_its_own_calls_where_the_enclosing_block_computes_none() {
    // In WHERE the enclosing block computes no aggregation calls, so the nested query's ORDER
    // BY calls are its own; its LIMIT and OFFSET have none (`COUNT` is no scalar function).
    let sql = "SELECT VALUE o.a FROM t AS o \
               WHERE (SELECT VALUE 1 FROM <<1>> AS x ORDER BY SUM(x)) IS NOT NULL";
    let (p, problems) = plan(sql);
    assert!(problems.is_empty(), "{problems:?}");
    let dump = p.dump();
    let aggs = rels(&dump, "RelAggregate");
    assert_eq!(aggs.len(), 1, "{dump}");
    let block = dump.split("RelAggregate").nth(1).expect("an aggregation");
    assert!(
        block
            .lines()
            .nth(1)
            .is_some_and(|l| l.contains("RelScan :: Rel[x: Int32]")),
        "{dump}"
    );
    assert_eq!(
        problems_of(
            "SELECT VALUE o.a FROM t AS o WHERE (SELECT VALUE x FROM <<1>> AS x \
             LIMIT COUNT(*)) IS NOT NULL"
        ),
        [ProblemCode::FunctionNotFound, ProblemCode::TypeUnexpected]
    );
}

#[test]
fn a_call_in_a_function_argument_of_a_nested_clause_is_the_nested_blocks() {
    // The enclosing block does not look into `ABS(...)`, so a call there stays the nested
    // block's: in ORDER BY a call of its own aggregation, in LIMIT a call by name (the block
    // computes none of its LIMIT's calls), and the enclosing block is no aggregation.
    let sql = "SELECT VALUE (SELECT VALUE 1 FROM <<1, 2>> AS x ORDER BY ABS(SUM(x))) FROM t AS o";
    let (p, problems) = plan(sql);
    assert!(problems.is_empty(), "{problems:?}");
    let dump = p.dump();
    assert_eq!(agg_inputs(&dump), ["RelScan :: Rel[x: Int32]"], "{dump}");
    let sql = "SELECT VALUE (SELECT VALUE x FROM <<1>> AS x LIMIT ABS(COUNT(*))) FROM t AS o";
    let (p, problems) = plan(sql);
    assert_eq!(
        problems,
        [ProblemCode::FunctionNotFound, ProblemCode::TypeUnexpected]
    );
    assert!(agg_inputs(&p.dump()).is_empty(), "{}", p.dump());
    // A sibling call outside the function call is still the enclosing block's.
    let sql = "SELECT VALUE (SELECT VALUE x FROM <<1>> AS x ORDER BY ABS(SUM(o.a)), MAX(o.a)) \
               FROM t AS o";
    // (The nested block is an aggregation over `x`, so `o` is unresolved in `ABS(SUM(o.a))`.)
    let (p, problems) = plan_unchecked(sql);
    assert_eq!(problems, [ProblemCode::VarRefNotFound]);
    let dump = p.dump();
    assert_eq!(
        agg_inputs(&dump),
        [
            "RelScan :: Rel[o: Row{a: Int32, b: String}]",
            "RelScan :: Rel[x: Int32]"
        ],
        "{dump}"
    );
    assert_eq!(agg_calls(&dump), ["max", "sum"], "{dump}");
}

#[test]
fn a_nested_block_in_a_special_form_gives_its_calls_outward() {
    // NULLIF, TRIM, EXTRACT, POSITION ... IN and SUBSTRING ... FROM are not function calls, so
    // the enclosing block looks into them (as it does into COALESCE and MOD). The parser takes no
    // query as the operand of CAST, nor as the string before SUBSTRING's FROM.
    for sql in [
        "SELECT VALUE NULLIF((SELECT 1 AS v FROM <<1>> AS y LIMIT COUNT(*)), 0) FROM t AS o",
        "SELECT VALUE TRIM((SELECT 'a' AS v FROM <<1>> AS y LIMIT COUNT(*))) FROM t AS o",
        "SELECT VALUE EXTRACT(YEAR FROM (SELECT DATE '2020-01-01' AS v FROM <<1>> AS y \
         LIMIT COUNT(*))) FROM t AS o",
        "SELECT VALUE POSITION('a' IN (SELECT 'abc' AS v FROM <<1>> AS y LIMIT COUNT(*))) \
         FROM t AS o",
        "SELECT VALUE SUBSTRING('abc' FROM (SELECT 1 AS v FROM <<1>> AS y LIMIT COUNT(*))) \
         FROM t AS o",
    ] {
        let (p, problems) = plan(sql);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
        let dump = p.dump();
        assert_eq!(
            agg_inputs(&dump),
            ["RelScan :: Rel[o: Row{a: Int32, b: String}]"],
            "{sql}: {dump}"
        );
    }
}

#[test]
fn a_nested_block_in_a_function_argument_keeps_its_own_calls() {
    // The enclosing block does not look into a function call's arguments (an aggregation call's
    // or another function's, including the comma form of SUBSTRING, TUPLEUNION, DATE_ADD and
    // COLL_<agg>), so the nested block computes its ORDER BY call over `x`.
    for sql in [
        "SELECT VALUE SIZE((SELECT VALUE 1 FROM <<1>> AS x ORDER BY SUM(x))) FROM t AS o",
        "SELECT VALUE COUNT((SELECT VALUE 1 FROM <<1>> AS x ORDER BY SUM(x))) FROM t AS o",
        "SELECT VALUE SUBSTRING((SELECT 'abc' AS v FROM <<1>> AS x ORDER BY SUM(x) LIMIT 1), 1, 2) \
         FROM t AS o",
        "SELECT VALUE TUPLEUNION({'a': (SELECT VALUE 1 FROM <<1>> AS x ORDER BY SUM(x))}) \
         FROM t AS o",
        "SELECT VALUE DATE_ADD(day, (SELECT 1 AS v FROM <<1>> AS x ORDER BY SUM(x) LIMIT 1), \
         DATE '2020-01-01') FROM t AS o",
        "SELECT VALUE COLL_SUM((SELECT VALUE 1 FROM <<1>> AS x ORDER BY SUM(x))) FROM t AS o",
    ] {
        let (p, problems) = plan(sql);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
        let dump = p.dump();
        // (`COUNT` is the enclosing block's own call.)
        let inputs = agg_inputs(&dump);
        assert_eq!(
            inputs.last(),
            Some(&"RelScan :: Rel[x: Int32]"),
            "{sql}: {dump}"
        );
        assert_eq!(agg_calls(&dump).last(), Some(&"sum"), "{sql}: {dump}");
    }
    // Calls after the function call are the enclosing block's again; `MOD(a, b)` is the
    // operator `a % b`, which the enclosing block looks into.
    // (`%` of a bag and a number has no overload.)
    for (sql, expected) in [
        (
            "SELECT VALUE [SIZE((SELECT VALUE 1 FROM <<1>> AS x ORDER BY SUM(x))), \
             (SELECT VALUE 1 FROM <<1>> AS y ORDER BY SUM(o.a))] FROM t AS o",
            &[][..],
        ),
        (
            "SELECT VALUE MOD((SELECT VALUE 1 FROM <<1>> AS y ORDER BY SUM(o.a)), 2) FROM t AS o",
            &[ProblemCode::FunctionTypeMismatch][..],
        ),
    ] {
        let (p, problems) = plan_unchecked(sql);
        assert_eq!(problems, expected, "{sql}");
        let dump = p.dump();
        let inputs = agg_inputs(&dump);
        assert_eq!(
            inputs.first(),
            Some(&"RelScan :: Rel[o: Row{a: Int32, b: String}]"),
            "{sql}: {dump}"
        );
        assert!(
            !inputs.contains(&"RelScan :: Rel[y: Int32]"),
            "{sql}: {dump}"
        );
    }
    // POSITION without IN is a function call (of no routine): the enclosing block computes no
    // call in it, and is no aggregation.
    for sql in [
        "SELECT VALUE POSITION((SELECT 'a' AS v FROM <<1>> AS x ORDER BY SUM(x) LIMIT 1), 'abc') \
         FROM t AS o",
        "SELECT VALUE POSITION((SELECT 'a' AS v FROM <<1>> AS x ORDER BY SUM(x) LIMIT 1)) \
         FROM t AS o",
    ] {
        let (p, problems) = plan_unchecked(sql);
        assert_eq!(problems, [ProblemCode::FunctionNotFound], "{sql}");
        assert!(agg_inputs(&p.dump()).is_empty(), "{sql}: {}", p.dump());
    }
    // A special form is not a function call: the enclosing block computes the call.
    let sql = "SELECT VALUE COALESCE((SELECT VALUE x FROM <<1>> AS x LIMIT COUNT(*)), 0) \
               FROM t AS o";
    let (p, problems) = plan(sql);
    assert!(problems.is_empty(), "{problems:?}");
    let dump = p.dump();
    assert_eq!(
        rels(&dump, "RelAggregate"),
        ["input: RelAggregate :: Rel[$agg_0: Int64]"],
        "{dump}"
    );
    assert!(
        dump.lines()
            .any(|l| l.trim() == "limit: RexVar :: Int64 {scope: 1, offset: 0}"),
        "{dump}"
    );
}

#[test]
fn an_order_by_copy_of_a_nested_select_item_gives_its_calls_outward() {
    // The copy of `s` in the nested ORDER BY is the item as written, so the enclosing block
    // computes its `SUM(o.a)` too; the nested projection's own call stays the nested block's,
    // and no longer sees `o`, which the enclosing aggregation does not bind.
    let sql = "SELECT VALUE (SELECT SUM(o.a) AS s FROM <<1>> AS x ORDER BY s) FROM t AS o";
    let (p, problems) = plan_unchecked(sql);
    assert_eq!(problems, [ProblemCode::VarRefNotFound]);
    let dump = p.dump();
    assert_eq!(
        rels(&dump, "RelAggregate"),
        [
            "input: RelAggregate :: Rel[$agg_0: Int64]",
            "input: RelAggregate :: Rel[$agg_0: Dynamic]"
        ],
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
    // An OUTER UNION of one failed side has one column, as wide as the wider side: it is
    // DYNAMIC (a column on one side only), named `_0` (the column's position, from 0), and
    // the `SELECT VALUE` over it goes on typing.
    for (sql, want) in [
        (format!("SELECT a FROM t OUTER UNION {fail}"), false),
        (format!("{fail} OUTER UNION SELECT a FROM t"), false),
        (format!("SELECT a FROM t OUTER UNION ALL {fail}"), true),
        (format!("{fail} OUTER UNION ALL SELECT a FROM t"), true),
    ] {
        let p = planned(&sql, &[ProblemCode::SetOpSchemaIncompatible]);
        assert_eq!(root(&p).ty(), &bag(PartiqlShape::Dynamic), "{sql}");
        let (rel, outer, all) = set_op_of(&p);
        assert_eq!((kind_of(rel), outer, all), ("Union", true, want), "{sql}");
        assert_eq!(columns(rel), [("_0", PartiqlShape::Dynamic)], "{sql}");
    }
}

/// The names and types of a relation's columns.
fn columns(rel: &Rel) -> Vec<(&str, PartiqlShape)> {
    rel.ty()
        .fields()
        .iter()
        .map(|f| (f.name(), f.ty().clone()))
        .collect()
}

#[test]
fn outer_set_operations_name_their_columns_by_their_sides() {
    // An OUTER UNION's column is named as both sides name it, else `_0`; OUTER INTERSECT and
    // EXCEPT name theirs as the left side does. Sides of SELECT lists name their column `_1`:
    // only an OUTER UNION over a failed side names it otherwise.
    let fail = "(SELECT a FROM t UNION SELECT b FROM t)";
    let renamed = format!("(SELECT a FROM t OUTER UNION {fail})");
    for (sql, want) in [
        (
            format!("{renamed} OUTER UNION SELECT a FROM t"),
            ("_0", PartiqlShape::Dynamic),
        ),
        (
            format!("SELECT a FROM t OUTER UNION ALL {renamed}"),
            ("_0", PartiqlShape::Dynamic),
        ),
        (
            format!("{renamed} OUTER UNION {renamed}"),
            ("_0", PartiqlShape::Dynamic),
        ),
        (
            format!("{renamed} OUTER INTERSECT SELECT a FROM t"),
            ("_0", PartiqlShape::Dynamic),
        ),
        (
            format!("{renamed} OUTER EXCEPT ALL SELECT a FROM t"),
            ("_0", PartiqlShape::Dynamic),
        ),
        (
            format!("SELECT a FROM t OUTER INTERSECT ALL {renamed}"),
            ("_1", row(&[("a", int())])),
        ),
        (
            format!("SELECT a FROM t OUTER EXCEPT {renamed}"),
            ("_1", row(&[("a", int())])),
        ),
    ] {
        let failed = sql.matches(fail).count();
        let p = planned(&sql, &vec![ProblemCode::SetOpSchemaIncompatible; failed]);
        let (rel, _, _) = set_op_of(&p);
        assert_eq!(columns(rel), [want], "{sql}: {}", p.dump());
    }
    // A column named `_0` is DYNAMIC, so an enclosing set operation that is not OUTER fails.
    planned(
        &format!("{renamed} UNION SELECT a FROM t"),
        &[
            ProblemCode::SetOpSchemaIncompatible,
            ProblemCode::SetOpSchemaIncompatible,
            ProblemCode::InternalError,
        ],
    );
}

#[test]
fn an_outer_side_whose_sides_differ_is_retyped_with_them() {
    // As the reference typer does, an enclosing set operation retypes an OUTER side's sides
    // to its columns even when they differ: a value is cast where a CAST from its type to the
    // column's is allowed, and a row of as many fields is rebuilt with the column's names.
    // `b` is a STRING; `a` an INT.
    for (sql, all) in [
        (
            "(SELECT a FROM t OUTER INTERSECT SELECT b FROM t) UNION SELECT a FROM t",
            false,
        ),
        (
            "(SELECT a FROM t OUTER EXCEPT ALL SELECT b FROM t) UNION ALL SELECT a FROM t",
            true,
        ),
        (
            "SELECT a FROM t INTERSECT (SELECT a FROM t OUTER EXCEPT SELECT b FROM t)",
            false,
        ),
    ] {
        let p = planned(sql, &[]);
        assert_eq!(root(&p).ty(), &bag(row(&[("a", int())])), "{sql}");
        let (rel, outer, got_all) = set_op_of(&p);
        assert_eq!((outer, got_all), (false, all), "{sql}");
        let (left, right) = sides(rel);
        let nested = if kind_of(rel) == "Intersect" {
            right
        } else {
            left
        };
        let (l, r) = sides(nested);
        assert!(!casts(l) && casts(r), "{sql}: {}", p.dump());
        for side in [nested, l, r] {
            assert_eq!(
                columns(side),
                [("_1", row(&[("a", int())]))],
                "{sql}: {}",
                p.dump()
            );
        }
    }
    // Widened: both of the OUTER side's sides are cast.
    let p = planned(
        "(SELECT a FROM t OUTER INTERSECT SELECT b FROM t) UNION SELECT CAST(a AS BIGINT) AS a FROM t",
        &[],
    );
    let big = row(&[("a", PartiqlShape::of(Static::Int64))]);
    assert_eq!(root(&p).ty(), &bag(big.clone()));
    let (rel, _, _) = set_op_of(&p);
    let (l, r) = sides(sides(rel).0);
    assert!(casts(l) && casts(r), "{}", p.dump());
    assert_eq!(columns(r), [("_1", big)], "{}", p.dump());
    // Through an OUTER UNION of one type whose side is such an OUTER operation.
    let p = planned(
        "((SELECT a FROM t OUTER INTERSECT SELECT b FROM t) OUTER UNION SELECT a FROM t) \
         UNION SELECT a FROM t",
        &[],
    );
    let (rel, _, _) = set_op_of(&p);
    let (union, _) = sides(rel);
    let (intersect, _) = sides(union);
    let (l, r) = sides(intersect);
    assert!(!casts(l) && casts(r), "{}", p.dump());
}

#[test]
fn an_outer_side_keeps_what_cannot_be_retyped() {
    // A row of another number of fields is kept as it is, as is a value whose type no CAST
    // reaches the column's: the reference typer leaves those sides so.
    let p = planned(
        "(SELECT a FROM t OUTER EXCEPT SELECT a, b FROM t) UNION SELECT a FROM t",
        &[],
    );
    assert_eq!(root(&p).ty(), &bag(row(&[("a", int())])));
    let (rel, _, _) = set_op_of(&p);
    let (_, r) = sides(sides(rel).0);
    assert!(!casts(r), "{}", p.dump());
    assert_eq!(
        columns(r),
        [("_1", row(&[("a", int()), ("b", string())]))],
        "{}",
        p.dump()
    );
    // An ARRAY casts to no INT: the field is renamed to the column's and its value kept, and
    // the row is typed by its fields (the reference types it as the column).
    let p = planned(
        "(SELECT a FROM t OUTER INTERSECT ALL SELECT n.arr AS z FROM nums AS n) UNION ALL SELECT a FROM t",
        &[],
    );
    assert_eq!(root(&p).ty(), &bag(row(&[("a", int())])));
    let (rel, _, _) = set_op_of(&p);
    let (_, r) = sides(sides(rel).0);
    assert!(!casts(r), "{}", p.dump());
    assert_eq!(
        columns(r),
        [("_1", row(&[("a", array(int()))]))],
        "{}",
        p.dump()
    );
    let RelOp::Project { projections, .. } = r.op() else {
        panic!("{}", p.dump());
    };
    let RexOp::Struct { fields, .. } = projections[0].op() else {
        panic!("{}", p.dump());
    };
    assert_eq!(fields[0].value().ty(), &array(int()), "{}", p.dump());
}

#[test]
fn an_outer_side_retypes_rows_as_other_sides_are_retyped() {
    // A row in a collection of the column's names is cast whole, as a side of a set operation
    // that is not OUTER is.
    let p = planned(
        "(SELECT [{'q': 1}] AS a FROM t OUTER INTERSECT SELECT [{'q': CAST(1 AS BIGINT)}] AS a FROM t) \
         UNION SELECT [{'q': 1}] AS a FROM t",
        &[],
    );
    let (rel, _, _) = set_op_of(&p);
    let (l, r) = sides(sides(rel).0);
    assert!(!casts(l) && casts(r), "{}", p.dump());
    // A row that is no constructor is rebuilt from its fields read by key.
    let p = planned(
        "(SELECT x AS s FROM t AS x OUTER INTERSECT ALL SELECT a AS s FROM t) \
         UNION ALL SELECT {'a': CAST(x.a AS BIGINT), 'b': x.b} AS s FROM t AS x",
        &[],
    );
    let (rel, _, _) = set_op_of(&p);
    let (l, _) = sides(sides(rel).0);
    let RelOp::Project { projections, .. } = l.op() else {
        panic!("{}", p.dump());
    };
    let RexOp::Struct { fields, .. } = projections[0].op() else {
        panic!("{}", p.dump());
    };
    let RexOp::Struct { fields, .. } = fields[0].value().op() else {
        panic!("{}", p.dump());
    };
    assert_eq!(fields.len(), 2, "{}", p.dump());
    let RexOp::Cast { operand, .. } = fields[0].value().op() else {
        panic!("{}", p.dump());
    };
    assert!(
        matches!(operand.op(), RexOp::PathKey { .. }),
        "{}",
        p.dump()
    );
    assert!(
        matches!(fields[1].value().op(), RexOp::PathKey { .. }),
        "{}",
        p.dump()
    );
    // What those cannot retype reports its cause, as there.
    for (sql, why) in [
        (
            "(SELECT [{'x': a}] AS s FROM t OUTER EXCEPT SELECT a AS s FROM t) \
             UNION SELECT <<{'_': CAST(a AS BIGINT)}>> AS s FROM t",
            "renaming the fields of a row in a collection or map, in column \"s\" of a set operation's side",
        ),
        (
            "(SELECT x AS s FROM t AS x OUTER EXCEPT ALL SELECT a AS s FROM t) \
             UNION ALL SELECT {'a': x.a, 'c': x.b} AS s FROM t AS x",
            "renaming field \"b\" of a row that is not written as a `{...}` constructor, which the other side names differently, in column \"s\" of a set operation's side",
        ),
    ] {
        let m = messages(sql);
        assert_eq!(m, [format!("not implemented yet: {why}")], "{sql}");
    }
}

#[test]
fn an_outer_side_over_a_failed_side_is_retyped_around_it() {
    // As the reference typer does: retyping a failed side under an OUTER one reports
    // NOT_IMPLEMENTED, keeps it, and typing goes on, once for each failed side it retypes at
    // each set operation that retypes it.
    let x = "SELECT a FROM t";
    let fail = "(SELECT a FROM t UNION SELECT b FROM t)";
    let (soi, ni) = (
        ProblemCode::SetOpSchemaIncompatible,
        ProblemCode::NotImplemented,
    );
    for (sql, want) in [
        (
            format!("({x} OUTER EXCEPT {fail}) UNION {x}"),
            vec![soi, ni],
        ),
        (
            format!("({x} OUTER INTERSECT ALL {fail}) UNION ALL {x}"),
            vec![soi, ni],
        ),
        (
            format!("({x} OUTER EXCEPT {fail}) UNION ({x} OUTER EXCEPT {fail})"),
            vec![soi, soi, ni, ni],
        ),
        (
            format!("(({x} OUTER EXCEPT {fail}) OUTER EXCEPT {fail}) UNION {x}"),
            vec![soi, soi, ni, ni],
        ),
        // A set operation above retypes it again: no cascade of schema problems.
        (
            format!("(({x} OUTER EXCEPT {fail}) UNION {x}) UNION {x}"),
            vec![soi, ni, ni],
        ),
    ] {
        let p = planned(&sql, &want);
        assert_eq!(root(&p).ty(), &bag(row(&[("a", int())])), "{sql}");
        let why = message_of(&sql, ni);
        assert!(why.contains("a failed side of an OUTER"), "{sql}: {why}");
    }
}

#[test]
fn an_outer_side_is_retyped_through_its_parts() {
    // A nested row of another number of fields is kept inside the rebuilt row.
    let p = planned(
        "(SELECT {'x': a} AS r FROM t OUTER INTERSECT SELECT {'x': a, 'y': a} AS r FROM t) \
         UNION SELECT {'x': a} AS r FROM t",
        &[],
    );
    let (rel, _, _) = set_op_of(&p);
    let (_, r) = sides(sides(rel).0);
    let two = row(&[("x", int()), ("y", int())]);
    assert_eq!(
        columns(r),
        [("_1", row(&[("r", two.clone())]))],
        "{}",
        p.dump()
    );
    let RelOp::Project { projections, .. } = r.op() else {
        panic!("{}", p.dump());
    };
    let RexOp::Struct { fields, .. } = projections[0].op() else {
        panic!("{}", p.dump());
    };
    assert_eq!(fields[0].value().ty(), &two, "{}", p.dump());
    // A DISTINCT side has its input's row.
    let p = planned(
        "(SELECT a FROM t OUTER EXCEPT SELECT DISTINCT a, b FROM t) UNION SELECT a FROM t",
        &[],
    );
    let (rel, _, _) = set_op_of(&p);
    let (_, r) = sides(sides(rel).0);
    assert!(matches!(r.op(), RelOp::Distinct { .. }), "{}", p.dump());
    assert_eq!(
        columns(r),
        [("_1", row(&[("a", int()), ("b", string())]))],
        "{}",
        p.dump()
    );
    // A set operation that is not OUTER, inside the OUTER side, is retyped with its sides.
    let p = planned(
        "((SELECT a FROM t UNION SELECT a FROM t) OUTER INTERSECT SELECT b FROM t) \
         UNION SELECT CAST(a AS BIGINT) AS a FROM t",
        &[],
    );
    let big = row(&[("a", PartiqlShape::of(Static::Int64))]);
    let (rel, _, _) = set_op_of(&p);
    let (inner, r) = sides(sides(rel).0);
    assert_eq!(kind_of(inner), "Union");
    assert_eq!(columns(inner), [("_1", big.clone())], "{}", p.dump());
    let (l, rr) = sides(inner);
    assert!(casts(l) && casts(rr) && casts(r), "{}", p.dump());
}

#[test]
fn an_outer_side_casts_a_dynamic_value_to_a_collection_of_rows() {
    // A DYNAMIC value holds no names of its own, so it is cast whole to a column that holds
    // rows in a collection, as the reference typer casts it (and as NULL is).
    let p = planned(
        "(SELECT [{'q': 1}] AS a FROM t OUTER INTERSECT SELECT x.y AS a FROM anything AS x) \
         UNION SELECT [{'q': 1}] AS a FROM t",
        &[],
    );
    assert_eq!(
        root(&p).ty(),
        &bag(row(&[("a", array(row(&[("q", int())])))]))
    );
    let (rel, _, _) = set_op_of(&p);
    let (_, r) = sides(sides(rel).0);
    assert!(casts(r), "{}", p.dump());
}

#[test]
fn an_outer_side_casts_a_dynamic_row_whole() {
    // As the reference typer does (a CAST from DYNAMIC to a row is allowed): the `SELECT *` of
    // a DYNAMIC table is cast whole to the column's row.
    let p = planned(
        "(SELECT a FROM t OUTER INTERSECT SELECT * FROM anything) UNION SELECT a FROM t",
        &[],
    );
    assert_eq!(root(&p).ty(), &bag(row(&[("a", int())])));
    let (rel, _, _) = set_op_of(&p);
    let (_, r) = sides(sides(rel).0);
    let RelOp::Project { projections, .. } = r.op() else {
        panic!("{}", p.dump());
    };
    assert!(
        matches!(projections[0].op(), RexOp::Cast { .. }),
        "{}",
        p.dump()
    );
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
    // `''` in a struct key and in an EXCLUDE step is one `'`
    for q in [
        "SELECT * EXCLUDE x.\"it's\" FROM [{'it''s': 1, 'b': 2}] AS x",
        "SELECT * EXCLUDE x['it''s'] FROM [{'it''s': 1, 'b': 2}] AS x",
    ] {
        assert_eq!(ty(q), bag(row(&[("b", int())])), "{q}");
    }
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

/// A lower bound of what `plan` charges to `MAX_PLAN_SIZE`: a unit per node and per shape (each
/// field, element, key and value of a type a node owns), without text or the work of planning.
fn nodes_and_shapes(plan: &Plan) -> usize {
    fn shapes(shape: &PartiqlShape) -> usize {
        1 + match shape {
            PartiqlShape::Static(st) => match st.ty() {
                Static::Struct(s) => s.fields().map(|f| shapes(f.ty())).sum(),
                Static::Array(a) => shapes(a.element_type()),
                Static::Bag(b) => shapes(b.element_type()),
                Static::Map(m) => shapes(m.key_type()) + shapes(m.value_type()),
                _ => 0,
            },
            PartiqlShape::AnyOf(any) => any.types().map(shapes).sum(),
            _ => 0,
        }
    }
    struct Count(usize);
    impl partiql_ir::Visitor for Count {
        fn visit_rex(&mut self, rex: &Rex) {
            self.0 += 1;
            partiql_ir::visit::walk_rex(self, rex);
        }
        fn visit_rel(&mut self, rel: &Rel) {
            self.0 += 1;
            partiql_ir::visit::walk_rel(self, rel);
        }
        fn visit_shape(&mut self, shape: &PartiqlShape) {
            self.0 += shapes(shape);
        }
    }
    let mut c = Count(0);
    partiql_ir::Visitor::visit_plan(&mut c, plan);
    c.0
}

#[test]
fn a_union_of_two_wide_star_sides_is_past_the_plan_size_limit_by_its_own_size() {
    // Each `SELECT *` over 1,000 columns reads each field from a variable that owns the whole
    // 1,000-field row type, so a side's size grows with the square of its columns: one side
    // alone holds over half the limit, so two sides are past it. The limit counts what the plan
    // holds; it is not a cost of the set operation (and the UNION is no schema mismatch).
    let (side, problems) = plan("SELECT * FROM w1000");
    assert!(problems.is_empty(), "{problems:?}");
    let size = nodes_and_shapes(&side);
    assert!(size > partiql_irgen::MAX_PLAN_SIZE / 2, "{size}");
    let (_, problems) = plan("SELECT * FROM w1000 UNION SELECT * FROM w1000");
    assert_eq!(problems, [ProblemCode::LimitExceeded]);
    // Over 500 columns, a quarter of the size per side, the same UNION plans.
    let (_, problems) = plan("SELECT * FROM w500 UNION SELECT * FROM w500");
    assert!(problems.is_empty(), "{problems:?}");
    // Over 1,500 columns, a single `SELECT *` is past the limit with no set operation. This
    // records a known limitation (each path read owns the row type), not a contract: it should
    // flip to planning once the reads share the row type.
    let (_, problems) = plan("SELECT * FROM w1500");
    assert_eq!(problems, [ProblemCode::LimitExceeded]);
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
fn an_exclude_variable_not_found_is_named_as_written() {
    // A delimited variable is named in double quotes, as any variable is, so that `"T"` and `t`
    // read differently; a regular one is named bare.
    for (sql, name) in [
        ("SELECT * EXCLUDE \"T\".a FROM t", "\"T\""),
        ("SELECT * EXCLUDE s.a FROM t", "s"),
    ] {
        let found: Vec<String> = messages(sql)
            .into_iter()
            .filter(|m| m.starts_with("variable "))
            .collect();
        assert_eq!(
            found,
            [format!(
                "variable {name} not found, or ambiguous (in scope: t)"
            )],
            "{sql}"
        );
    }
}

#[test]
fn an_exclude_variable_not_found_reads_as_any_variable_not_found() {
    // The same variable, not found as an EXCLUDE root and as an expression, gets one message.
    let not_found = |sql: &str| -> Vec<String> {
        messages(sql)
            .into_iter()
            .filter(|m| m.starts_with("variable "))
            .collect()
    };
    for root in ["\"T\"", "s"] {
        let excluded = not_found(&format!("SELECT * EXCLUDE {root}.a FROM t"));
        let read = not_found(&format!("SELECT {root} FROM t"));
        assert_eq!(excluded.len(), 1, "{root}: {excluded:?}");
        assert_eq!(excluded, read, "{root}");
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
    // A VARIANT value is typed as a DYNAMIC one, and so is a catalog type the typer reads as
    // DYNAMIC (an unbounded INT): no value reaches the message without a kind.
    for sql in [
        "SELECT k, v FROM variants AS x, UNPIVOT x.v AS v AT k",
        "SELECT k, v FROM legacy AS x, UNPIVOT x.n AS v AT k",
    ] {
        assert_eq!(
            ty(sql),
            bag(row(&[
                ("k", PartiqlShape::Dynamic),
                ("v", PartiqlShape::Dynamic)
            ])),
            "{sql}"
        );
    }
}

#[test]
fn unpivot_of_a_value_that_is_not_a_struct_names_its_type() {
    for (sql, kind) in [
        ("SELECT VALUE v FROM UNPIVOT 1 AS v AT k", "INTEGER"),
        ("SELECT VALUE v FROM UNPIVOT [1] AS v AT k", "ARRAY"),
        (
            "SELECT VALUE v FROM t AS x, UNPIVOT x.b AS v AT k",
            "STRING",
        ),
        // Not implemented yet for a map either.
        (
            "SELECT VALUE v FROM maps AS x, UNPIVOT x.m AS v AT k",
            "MAP",
        ),
    ] {
        let m = messages(sql);
        assert_eq!(
            m,
            [format!(
                "not implemented yet: UNPIVOT of a value that is not a struct ({kind})"
            )],
            "{sql}"
        );
    }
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
    // A nested row that is no constructor is rebuilt from its fields read by key (see
    // `a_row_that_is_no_constructor_is_rebuilt_by_path`).
}

/// The `(key, value)` entries of a struct constructor, else a panic.
fn struct_entries(rex: &Rex) -> Vec<(&str, &Rex)> {
    let RexOp::Struct { fields, .. } = rex.op() else {
        panic!("not a struct: {rex:?}");
    };
    fields
        .iter()
        .map(|f| match f.key().op() {
            RexOp::Lit {
                value: partiql_value::Value::String(s),
                ..
            } => (s.as_str(), f.value()),
            other => panic!("not a string key: {other:?}"),
        })
        .collect()
}

#[test]
fn a_row_that_is_no_constructor_is_rebuilt_by_path() {
    // As the reference typer does: each field is read by key from the row and cast where its
    // type differs; the struct has the column's type. The row is not guarded: a NULL or MISSING
    // row is rebuilt as a struct of absent fields, as in the reference typing results' plan.
    let bigint = PartiqlShape::of(Static::Int64);
    let column = row(&[("a", bigint.clone()), ("b", string())]);
    let p = planned(
        "SELECT x AS s FROM t AS x UNION SELECT {'a': CAST(x.a AS BIGINT), 'b': x.b} AS s FROM t AS x",
        &[],
    );
    assert_eq!(root(&p).ty(), &bag(row(&[("s", column.clone())])));
    let s = left_field(&p);
    assert_eq!(s.ty(), &column, "{}", p.dump());
    let entries = struct_entries(s);
    assert_eq!(
        entries.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
        ["a", "b"]
    );
    // `a` is cast from `x.a`; `b`, of the column's type already, is `x.b` as it is.
    let RexOp::Cast {
        operand, target, ..
    } = entries[0].1.op()
    else {
        panic!("a is not cast: {}", p.dump());
    };
    assert_eq!(target, &bigint);
    assert!(
        matches!(operand.op(), RexOp::PathKey { .. }),
        "{}",
        p.dump()
    );
    assert_eq!(operand.ty(), &int());
    assert!(
        matches!(entries[1].1.op(), RexOp::PathKey { .. }),
        "{}",
        p.dump()
    );
    assert_eq!(entries[1].1.ty(), &string());
    // A row nested in a constructor, and a row nested in a row variable's field.
    planned(
        "SELECT {'k': x} AS s FROM t AS x UNION SELECT {'k': {'a': CAST(x.a AS BIGINT), 'b': x.b}} AS s FROM t AS x",
        &[],
    );
    let p = planned(
        "SELECT y.r AS s FROM (SELECT {'k': x} AS r FROM t AS x) AS y UNION \
         SELECT {'k': {'a': CAST(1 AS BIGINT), 'b': 'z'}} AS s FROM t",
        &[],
    );
    let entries = struct_entries(left_field(&p));
    assert_eq!(entries[0].0, "k");
    assert_eq!(struct_entries(entries[0].1).len(), 2, "{}", p.dump());
}

#[test]
fn a_row_that_is_no_constructor_is_not_renamed() {
    // Its fields would be read by the column's names, which it does not have; or one key would
    // read two fields of one name.
    // Each cause has a message of its own, naming the field and where it sits: the column, and
    // the path to the field when it is nested. Names are quoted and cut as other messages do.
    let long = "b".repeat(250);
    let cut = format!("\"{}\"...", "b".repeat(200));
    for (sql, why) in [
        (
            "SELECT x AS s FROM t AS x UNION SELECT {'a': x.a, 'c': x.b} AS s FROM t AS x".to_string(),
            "renaming field \"b\" of a row that is not written as a `{...}` constructor, which the other side names differently, in column \"s\" of a set operation's side".to_string(),
        ),
        (
            "SELECT x AS s FROM t AS x UNION SELECT {'A': CAST(x.a AS BIGINT), 'b': x.b} AS s FROM t AS x".to_string(),
            "renaming field \"a\" of a row that is not written as a `{...}` constructor, which the other side names differently, in column \"s\" of a set operation's side".to_string(),
        ),
        // The names are the column's, but repeat.
        (
            "SELECT y.r AS s FROM (SELECT {'a': 1, 'a': 2} AS r FROM t) AS y UNION \
             SELECT {'a': CAST(1 AS BIGINT), 'a': CAST(2 AS BIGINT)} AS s FROM t".to_string(),
            "the field name \"a\" more than once in a row that is not written as a `{...}` constructor, in column \"s\" of a set operation's side".to_string(),
        ),
        // A rename in a row that is no constructor, nested in a constructor's field.
        (
            "SELECT y.r AS s FROM (SELECT {'k': x} AS r FROM t AS x) AS y UNION \
             SELECT {'k': {'a': CAST(1 AS BIGINT), 'c': 'z'}} AS s FROM t".to_string(),
            "renaming field \"b\" of a row that is not written as a `{...}` constructor, which the other side names differently, in column \"s\" at \"s\".\"k\" of a set operation's side".to_string(),
        ),
        // A quote in a name is doubled; a long name is cut.
        (
            "SELECT y.r AS s FROM (SELECT {'a': 1, 'b\"c': 2} AS r FROM t) AS y UNION \
             SELECT {'a': CAST(1 AS BIGINT), 'z': CAST(2 AS BIGINT)} AS s FROM t".to_string(),
            "renaming field \"b\"\"c\" of a row that is not written as a `{...}` constructor, which the other side names differently, in column \"s\" of a set operation's side".to_string(),
        ),
        (
            format!(
                "SELECT y.r AS s FROM (SELECT {{'a': 1, '{long}': 2}} AS r FROM t) AS y UNION \
                 SELECT {{'a': CAST(1 AS BIGINT), 'z': CAST(2 AS BIGINT)}} AS s FROM t"
            ),
            format!("renaming field {cut} of a row that is not written as a `{{...}}` constructor, which the other side names differently, in column \"s\" of a set operation's side"),
        ),
        // An array of rows against a bag of rows of other names: the bag's rows are named `_`.
        (
            "SELECT [{'x': a}] AS s FROM t UNION SELECT <<{'_': CAST(a AS BIGINT)}>> AS s FROM t".to_string(),
            "renaming the fields of a row in a collection or map, in column \"s\" of a set operation's side".to_string(),
        ),
        (
            "SELECT {'k': [{'x': a}]} AS s FROM t UNION SELECT {'k': <<{'_': CAST(a AS BIGINT)}>>} AS s FROM t".to_string(),
            "renaming the fields of a row in a collection or map, in column \"s\" at \"s\".\"k\" of a set operation's side".to_string(),
        ),
    ] {
        let m = messages(&sql);
        assert_eq!(m, [format!("not implemented yet: {why}")], "{sql}");
    }
}

#[test]
fn a_row_in_a_collection_of_the_same_names_is_cast_whole() {
    // As the reference typer does: the collection is cast to the column's type.
    let bigint = PartiqlShape::of(Static::Int64);
    for (sql, column) in [
        (
            "SELECT [{'x': a}] AS s FROM t UNION SELECT [{'x': CAST(a AS BIGINT)}] AS s FROM t",
            array(row(&[("x", bigint.clone())])),
        ),
        // An array of rows against a bag of rows of the same names: the array is cast to the bag.
        (
            "SELECT [{'x': a}] AS s FROM t UNION SELECT <<{'x': CAST(a AS BIGINT)}>> AS s FROM t",
            bag(row(&[("x", bigint.clone())])),
        ),
        (
            "SELECT <<{'x': a, 'y': [{'z': a}]}>> AS s FROM t UNION \
             SELECT <<{'x': a, 'y': [{'z': CAST(a AS BIGINT)}]}>> AS s FROM t",
            bag(row(&[
                ("x", int()),
                ("y", array(row(&[("z", bigint.clone())]))),
            ])),
        ),
    ] {
        let p = planned(sql, &[]);
        let s = left_field(&p);
        let RexOp::Cast { target, .. } = s.op() else {
            panic!("not a cast: {}", p.dump());
        };
        assert_eq!(target, &column, "{sql}");
        assert_eq!(s.ty(), &column, "{sql}");
    }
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
fn exclude_paths_into_a_dynamic_or_variant_value_match() {
    // As in the reference typer: the value may hold what the path names, so nothing is
    // reported, and no type changes.
    for (sql, without) in [
        (
            "SELECT x.b AS b EXCLUDE x.a FROM anything AS x",
            "SELECT x.b AS b FROM anything AS x",
        ),
        (
            "SELECT x.b AS b EXCLUDE x.a.b[*].c FROM anything AS x",
            "SELECT x.b AS b FROM anything AS x",
        ),
        (
            "SELECT * EXCLUDE x.v.a FROM variants AS x",
            "SELECT * FROM variants AS x",
        ),
        (
            "SELECT * EXCLUDE x.v[*] FROM variants AS x",
            "SELECT * FROM variants AS x",
        ),
        // Through a row's field (`v` of `legacy` is a union, so DYNAMIC).
        (
            "SELECT * EXCLUDE l.v.e[*].f FROM legacy AS l",
            "SELECT * FROM legacy AS l",
        ),
        // A catalog type with no typed counterpart (`n` of `legacy` is an unbounded INT) is
        // DYNAMIC to the typer, here too. This diverges from the reference, which reports the
        // path into an INT, and is a known limitation until such INTs are typed: pinned so a
        // change to it is deliberate.
        (
            "SELECT * EXCLUDE l.n.x FROM legacy AS l",
            "SELECT * FROM legacy AS l",
        ),
    ] {
        let p = planned(sql, &[]);
        let (ex, _) = exclusions(&p);
        assert_eq!(ex.len(), 1, "{sql}");
        assert_eq!(root(&p).ty(), &ty(without), "{sql}");
    }
    // An open struct is no row: a struct step into it still matches nothing.
    planned(
        "SELECT x.a EXCLUDE x.a FROM opens AS x",
        &[ProblemCode::InvalidExcludePath],
    );
}

/// The operator, ALL and OUTER flags of each set operation under the plan's root SELECT,
/// outermost first, left side before right.
fn set_op_flags(plan: &Plan) -> Vec<(&'static str, bool, bool)> {
    fn walk(rel: &Rel, out: &mut Vec<(&'static str, bool, bool)>) {
        let (op, all, outer, left, right) = match rel.op() {
            RelOp::Union {
                left,
                right,
                all,
                outer,
                ..
            } => ("UNION", *all, *outer, left, right),
            RelOp::Intersect {
                left,
                right,
                all,
                outer,
                ..
            } => ("INTERSECT", *all, *outer, left, right),
            RelOp::Except {
                left,
                right,
                all,
                outer,
                ..
            } => ("EXCEPT", *all, *outer, left, right),
            RelOp::Project { input, .. } | RelOp::Distinct { input, .. } => {
                return walk(input, out);
            }
            _ => return,
        };
        out.push((op, all, outer));
        walk(left, out);
        walk(right, out);
    }
    let RexOp::Select { input, .. } = root(plan).op() else {
        panic!("{}", plan.dump());
    };
    let mut out = Vec::new();
    walk(input, &mut out);
    out
}

/// The exclusions of every `RelExclude` in `plan`, in plan order.
fn all_exclusions(plan: &Plan) -> Vec<&partiql_ir::Exclusion> {
    struct Find<'a>(Vec<&'a partiql_ir::Exclusion>);
    impl<'a> Find<'a> {
        fn rel(&mut self, rel: &'a Rel) {
            match rel.op() {
                RelOp::Exclude {
                    input, exclusions, ..
                } => {
                    self.0.extend(exclusions.iter());
                    self.rel(input);
                }
                RelOp::Project { input, .. } | RelOp::Distinct { input, .. } => self.rel(input),
                RelOp::Union { left, right, .. }
                | RelOp::Intersect { left, right, .. }
                | RelOp::Except { left, right, .. } => {
                    self.rel(left);
                    self.rel(right);
                }
                _ => {}
            }
        }
    }
    let RexOp::Select { input, .. } = root(plan).op() else {
        panic!("{}", plan.dump());
    };
    let mut f = Find(Vec::new());
    f.rel(input);
    f.0
}

#[test]
fn an_exclude_variable_of_a_set_operation_side_is_typed_as_its_select() {
    // As in the reference typer: a side is no SELECT of its own, so its exclusion variables are
    // typed as the SELECT over the set operation, nested sides and OUTER ones too. Each set
    // operation keeps its ALL and OUTER flags (operator, all, outer; outermost first).
    for (sql, count, ops) in [
        (
            "SELECT * EXCLUDE t.a FROM t UNION SELECT b FROM t",
            1,
            vec![("UNION", false, false)],
        ),
        (
            "SELECT b FROM t INTERSECT ALL SELECT DISTINCT * EXCLUDE t.a FROM t",
            1,
            vec![("INTERSECT", true, false)],
        ),
        (
            "(SELECT * EXCLUDE t.a FROM t EXCEPT SELECT b FROM t) UNION SELECT * EXCLUDE x.a FROM t AS x",
            2,
            vec![("UNION", false, false), ("EXCEPT", false, false)],
        ),
        (
            "SELECT * EXCLUDE t.a FROM t OUTER UNION SELECT b FROM t",
            1,
            vec![("UNION", false, true)],
        ),
        (
            "SELECT * EXCLUDE t.a FROM t OUTER INTERSECT ALL SELECT b FROM t",
            1,
            vec![("INTERSECT", true, true)],
        ),
        (
            "SELECT * EXCLUDE t.a FROM t OUTER EXCEPT SELECT b FROM t",
            1,
            vec![("EXCEPT", false, true)],
        ),
    ] {
        let p = planned(sql, &[]);
        assert_eq!(root(&p).ty(), &bag(row(&[("b", string())])), "{sql}");
        assert_eq!(set_op_flags(&p), ops, "{sql}: {}", p.dump());
        let ex = all_exclusions(&p);
        assert_eq!(ex.len(), count, "{sql}: {}", p.dump());
        for e in ex {
            assert_eq!(e.var().ty(), root(&p).ty(), "{sql}: {}", p.dump());
        }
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
fn a_renamed_row_in_a_collection_of_a_side_is_not_cast() {
    for sql in [
        "SELECT {'a': <<{'x': a}>>} AS s FROM t UNION SELECT {'a': <<{'y': a}>>} AS s FROM t",
        "SELECT [{'x': a}] AS s FROM t UNION SELECT [{'y': CAST(a AS BIGINT)}] AS s FROM t",
        // A rename in a row nested in a collection's row.
        "SELECT <<{'x': a, 'y': [{'z': a}]}>> AS s FROM t \
         UNION SELECT <<{'x': a, 'y': [{'w': CAST(a AS BIGINT)}]}>> AS s FROM t",
    ] {
        let (_, problems) = plan(sql);
        assert_eq!(problems, [ProblemCode::NotImplemented], "{sql}");
    }
    let m = messages(
        "SELECT [{'x': a}] AS s FROM t UNION SELECT [{'y': CAST(a AS BIGINT)}] AS s FROM t",
    );
    assert!(m[0].contains("a row in a collection or map"), "{m:?}");
}

#[test]
fn a_right_nested_set_operation_keeps_its_all_flag() {
    // The nested INTERSECT ALL is retyped to BIGINT and keeps its flag; the UNION has none.
    let p = planned(
        "SELECT CAST(a AS BIGINT) AS a FROM t UNION (SELECT a FROM t INTERSECT ALL SELECT a FROM t)",
        &[],
    );
    let bigint = PartiqlShape::of(Static::Int64);
    assert_eq!(root(&p).ty(), &bag(row(&[("a", bigint.clone())])));
    let RexOp::Select { input, .. } = root(&p).op() else {
        panic!("{}", p.dump());
    };
    assert!(
        matches!(input.op(), RelOp::Union { all: false, .. }),
        "{}",
        p.dump()
    );
    let (_, right) = sides(input);
    assert!(
        matches!(right.op(), RelOp::Intersect { all: true, .. }),
        "{}",
        p.dump()
    );
    assert_eq!(right.ty().fields()[0].ty(), &row(&[("a", bigint)]));
    let (l, r) = sides(right);
    assert!(casts(l) && casts(r), "{}", p.dump());
}

#[test]
fn a_set_operation_over_a_distinct_side_keeps_its_all_flag() {
    let p = planned(
        "SELECT DISTINCT a FROM t UNION ALL SELECT CAST(a AS BIGINT) AS a FROM t",
        &[],
    );
    let bigint = PartiqlShape::of(Static::Int64);
    let RexOp::Select { input, .. } = root(&p).op() else {
        panic!("{}", p.dump());
    };
    assert!(
        matches!(input.op(), RelOp::Union { all: true, .. }),
        "{}",
        p.dump()
    );
    // The DISTINCT side is retyped under its DISTINCT, which stays.
    let (left, _) = sides(input);
    let RelOp::Distinct { input: project, .. } = left.op() else {
        panic!("not a distinct: {}", p.dump());
    };
    assert_eq!(left.ty().fields()[0].ty(), &row(&[("a", bigint)]));
    assert!(casts(project), "{}", p.dump());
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
        // Nested collections name the element types that differ, by path.
        (
            "SELECT [a] AS s FROM t UNION SELECT [b] AS s FROM t",
            "column 1 (s[*]) of the sides of UNION has no common type (INTEGER and STRING)",
        ),
        (
            "SELECT <<[a]>> AS s FROM t UNION SELECT <<[b]>> AS s FROM t",
            "column 1 (s[*][*]) of the sides of UNION has no common type (INTEGER and STRING)",
        ),
        (
            "SELECT [{'x': a}] AS s FROM t UNION SELECT [{'x': b}] AS s FROM t",
            "column 1 (s[*].x) of the sides of UNION has no common type (INTEGER and STRING)",
        ),
        // An array and a bag merge into a bag: their elements are compared too.
        (
            "SELECT <<a>> AS s FROM t UNION SELECT [b] AS s FROM t",
            "column 1 (s[*]) of the sides of UNION has no common type (INTEGER and STRING)",
        ),
        (
            "SELECT {'x': <<a>>} AS s FROM t UNION SELECT {'x': [b]} AS s FROM t",
            "column 1 (s.x[*]) of the sides of UNION has no common type (INTEGER and STRING)",
        ),
        // A collection against a value that is no collection names the kinds.
        (
            "SELECT [a] AS s FROM t UNION SELECT a AS s FROM t",
            "column 1 (s) of the sides of UNION has no common type (ARRAY and INTEGER)",
        ),
    ] {
        let m = messages(sql);
        assert_eq!(m.first().map(String::as_str), Some(why), "{sql}: {m:?}");
    }
}

#[test]
fn an_absent_side_against_a_row_plans() {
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
}

/// The value of the first field of the right side's projected row, under the root's set
/// operation.
fn right_field(p: &Plan) -> &Rex {
    let RexOp::Select { input, .. } = root(p).op() else {
        panic!("{}", p.dump());
    };
    let RelOp::Project { projections, .. } = sides(input).1.op() else {
        panic!("{}", p.dump());
    };
    let RexOp::Struct { fields, .. } = projections[0].op() else {
        panic!("{}", p.dump());
    };
    fields[0].value()
}

#[test]
fn an_absent_side_is_cast_to_the_column_supertype() {
    // `NULL` or `MISSING` against a row, or against an array of rows: the absent value is cast
    // whole to the column's type, and typed as it.
    let column = row(&[("x", int())]);
    for (sql, column) in [
        (
            "SELECT {'x': a} AS s FROM t UNION SELECT NULL AS s FROM t",
            column.clone(),
        ),
        (
            "SELECT {'x': a} AS s FROM t UNION SELECT MISSING AS s FROM t",
            column.clone(),
        ),
        (
            "SELECT [{'x': a}] AS s FROM t UNION SELECT NULL AS s FROM t",
            array(column.clone()),
        ),
    ] {
        let p = planned(sql, &[]);
        assert_eq!(root(&p).ty(), &bag(row(&[("s", column.clone())])), "{sql}");
        let s = right_field(&p);
        let RexOp::Cast {
            operand, target, ..
        } = s.op()
        else {
            panic!("not a cast: {}", p.dump());
        };
        assert_eq!(target, &column, "{}", p.dump());
        assert_eq!(s.ty(), &column, "{}", p.dump());
        assert!(operand.ty().is_undefined(), "{}", p.dump());
    }
    // `{'k': NULL}` against `{'k': {'x': a}}`: the row is rebuilt and only `k`'s value is cast.
    let p = planned(
        "SELECT {'k': {'x': a}} AS s FROM t UNION SELECT {'k': NULL} AS s FROM t",
        &[],
    );
    let s = right_field(&p);
    let RexOp::Struct { fields, .. } = s.op() else {
        panic!("the row is cast whole: {}", p.dump());
    };
    assert_eq!(s.ty(), &row(&[("k", column.clone())]));
    let RexOp::Cast {
        operand, target, ..
    } = fields[0].value().op()
    else {
        panic!("k is not cast: {}", p.dump());
    };
    assert_eq!(target, &column, "{}", p.dump());
    assert_eq!(fields[0].value().ty(), &column, "{}", p.dump());
    assert!(operand.ty().is_undefined(), "{}", p.dump());
}

#[test]
fn an_exclude_index_past_the_int_range_is_reported() {
    for index in ["2147483648", "1.5"] {
        let m = messages(&format!("SELECT * EXCLUDE n.arr[{index}] FROM nums AS n"));
        assert_eq!(m, ["not implemented yet: an EXCLUDE path index that is not an integer literal in the INT range"], "{index}: {m:?}");
    }
    // The largest INT is an index, kept in the plan's path, which changes no type.
    let p = planned("SELECT * EXCLUDE n.arr[2147483647] FROM nums AS n", &[]);
    assert_eq!(root(&p).ty(), &ty("SELECT * FROM nums AS n"));
    let (ex, _) = exclusions(&p);
    let [ExclusionItem::StructSymbol { symbol, items, .. }] = ex[0].items() else {
        panic!("{}", p.dump());
    };
    assert_eq!(symbol, "arr");
    assert!(
        matches!(items.as_slice(), [ExclusionItem::CollIndex { index: 2147483647, items, .. }] if items.is_empty()),
        "{}",
        p.dump()
    );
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

/// As the reference typer (release 1.6.1) does, which no typing result records: a reference
/// retypes the element, which checks each of its exclusions (the paths of one binding) again and
/// finds that it matches nothing, a valid one too. So each reference reports
/// `INVALID_EXCLUDE_PATH` once per exclusion, as far as retyping reaches (not into the contexts
/// `Typer::opaque` lists: a call's argument, a cast's operand, a simple CASE comparison or an
/// aggregation call).
#[test]
fn an_inlined_with_element_reports_its_exclusions_again() {
    let iep = ProblemCode::InvalidExcludePath;
    // A valid path: once per reference, none where the element is typed.
    let valid = "WITH q AS (SELECT * EXCLUDE x.b FROM t AS x)";
    planned(&format!("{valid} SELECT VALUE y FROM t AS y"), &[]);
    planned(&format!("{valid} SELECT VALUE y FROM q AS y"), &[iep]);
    planned(
        &format!("{valid} SELECT VALUE y FROM q AS y, q AS z"),
        &[iep, iep],
    );
    // An invalid one: once where the element is typed, then once per reference.
    planned(
        "WITH q AS (SELECT * EXCLUDE x.nope FROM t AS x) SELECT VALUE y FROM q AS y",
        &[iep, iep],
    );
    // The paths of one binding are one exclusion; each binding's are one.
    planned(
        "WITH q AS (SELECT * EXCLUDE x.b, x.b FROM t AS x) SELECT VALUE y FROM q AS y",
        &[iep],
    );
    planned(
        "WITH q AS (SELECT x.a, z.b EXCLUDE x.b, z.a FROM t AS x, t AS z) \
         SELECT VALUE y FROM q AS y",
        &[iep, iep],
    );
    // An element inlined in a later element is reached again with it.
    planned(
        &format!("{valid}, p AS (SELECT y.a FROM q AS y) SELECT VALUE z FROM p AS z"),
        &[iep, iep],
    );
    // Not under a cast's operand.
    planned(
        &format!("{valid}, p AS (SELECT VALUE CAST(q AS BAG) FROM t) SELECT VALUE z FROM p AS z"),
        &[iep],
    );
    // A path whose variable is no binding is left out of the plan, so it is not checked again.
    // A deliberate difference: the reference typer fails here with an internal error, which is
    // no typing rule to follow.
    planned(
        "WITH q AS (SELECT * EXCLUDE nope.a FROM t AS x) SELECT VALUE y FROM q AS y",
        &[iep, ProblemCode::VarRefNotFound],
    );
    // References as variables do not retype the element.
    let (_, codes) = plan_in_mode(
        &format!("{valid} SELECT VALUE y FROM q AS y, q AS z"),
        false,
    );
    assert!(codes.is_empty(), "{codes:?}");
}

#[test]
fn repeats_of_an_inlined_with_element_stop_at_the_problem_limit() {
    // Each element reads the one before it twice, so the repeats double with each level. They
    // are copies of warnings already reported: they stop at half the problem limit, so they do
    // not make a valid statement fail, and later problems are still reported.
    let chain = |n: usize, first: &str, body: &str| {
        let mut sql = format!("WITH e0 AS ({first})");
        for i in 1..=n {
            sql.push_str(&format!(
                ", e{i} AS (SELECT y.a FROM e{p} AS y, e{p} AS z)",
                p = i - 1
            ));
        }
        sql.push_str(&format!(" SELECT VALUE {body} FROM e{n} AS w"));
        sql
    };
    let cap = partiql_irgen::MAX_PROBLEMS / 2;
    for (first, code) in [
        (
            "SELECT * EXCLUDE x.b FROM t AS x",
            ProblemCode::InvalidExcludePath,
        ),
        ("SELECT MISSING + 1 AS a FROM t", ProblemCode::AlwaysMissing),
    ] {
        for n in [12, 13] {
            // A problem of the statement's own after the repeats is reported as it is.
            let sql = chain(n, first, "MISSING + 1");
            let (_, codes) = plan(&sql);
            assert!(!codes.contains(&ProblemCode::LimitExceeded), "{sql}");
            assert_eq!(codes.last(), Some(&ProblemCode::AlwaysMissing), "{sql}");
            assert_eq!(codes.len(), cap + 1, "{sql}");
            let sql = chain(n, first, "w");
            let (_, codes) = plan(&sql);
            assert!(
                codes.iter().all(|c| *c == code),
                "{sql}: {:?}",
                codes.last()
            );
            assert_eq!(codes.len(), cap, "{sql}");
        }
    }
}

#[test]
fn a_repeated_exclusion_names_its_with_element_quoted() {
    let long = "n".repeat(250);
    for (name, shown) in [
        ("q", "\"q\"".to_string()),
        ("\"a\"\"b\"", "\"a\"\"b\"".to_string()),
        (long.as_str(), format!("\"{}\"...", "n".repeat(200))),
    ] {
        let sql = format!(
            "WITH {name} AS (SELECT * EXCLUDE x.b FROM t AS x) SELECT VALUE y FROM {name} AS y"
        );
        let problems = problems_in_mode(&sql, true);
        let messages: Vec<&str> = problems.iter().map(|(_, m)| m.as_str()).collect();
        assert_eq!(
            messages,
            [format!(
                "an EXCLUDE in the WITH element {shown} is checked again where the element is \
                 referenced"
            )],
            "{sql}"
        );
    }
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
    // Also where the plain WITH gives `SELECT *` over a value that is not a row (a spread typed
    // DYNAMIC).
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
        let (p, problems) = plan(sql);
        let (want, want_problems) = plan(plain);
        assert_eq!(p, want, "{sql}: {}", p.dump());
        assert_eq!(
            problems,
            [&[ProblemCode::FeatureNotSupported][..], &want_problems[..]].concat(),
            "{sql}"
        );
    }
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

/// Elements may share a name, as in the reference typer (release 1.6.1; no typing result has
/// such a statement). Inlined, a name finds the first element it matches: a regular name ignores
/// case, a delimited one does not. A later element of the same name is typed (seeing the earlier
/// one by that name) and kept in the `RelWith`, and reports its problems.
#[test]
fn a_with_name_shared_by_elements_finds_the_first() {
    for sql in [
        "WITH q AS (SELECT a FROM t), q AS (SELECT b FROM t) SELECT y.a FROM q AS y",
        "WITH q AS (SELECT a FROM t), Q AS (SELECT b FROM t) SELECT y.a FROM q AS y",
        "WITH q AS (SELECT a FROM t), \"q\" AS (SELECT b FROM t) SELECT y.a FROM Q AS y",
    ] {
        let p = planned(sql, &[]);
        assert_eq!(root(&p).ty(), &bag(row(&[("a", int())])), "{sql}");
        let (elements, _) = with_parts(&p);
        assert_eq!(elements.len(), 2, "{sql}");
    }
    // The second element's field is not the first's.
    planned(
        "WITH q AS (SELECT a FROM t), q AS (SELECT b FROM t) SELECT y.b FROM q AS y",
        &[ProblemCode::VarRefNotFound],
    );
    // A delimited name finds only the element of exactly that name.
    let p = planned(
        "WITH q AS (SELECT a FROM t), \"Q\" AS (SELECT b FROM t) SELECT y.b FROM \"Q\" AS y",
        &[],
    );
    assert_eq!(
        root(&p).ty(),
        &bag(row(&[("b", PartiqlShape::of(Static::String))]))
    );
    // A regular name finds the first element it matches, a delimited one first too, even when
    // a later element has exactly that name.
    let first_delimited = "WITH \"Q\" AS (SELECT b FROM t), q AS (SELECT a FROM t)";
    planned(
        &format!("{first_delimited} SELECT y.a FROM q AS y"),
        &[ProblemCode::VarRefNotFound],
    );
    let p = planned(&format!("{first_delimited} SELECT y.b FROM q AS y"), &[]);
    assert_eq!(
        root(&p).ty(),
        &bag(row(&[("b", PartiqlShape::of(Static::String))]))
    );
    // The later element sees the earlier one by their name, and reports its own problems.
    planned(
        "WITH q AS (SELECT a FROM t), q AS (SELECT y.b FROM q AS y) SELECT z.a FROM q AS z",
        &[ProblemCode::VarRefNotFound],
    );
    planned(
        "WITH q AS (SELECT a FROM t), q AS (SELECT nope FROM t) SELECT y.a FROM q AS y",
        &[ProblemCode::VarRefNotFound],
    );
}

/// With references as variables, a name shared by elements binds twice in their scope, which is
/// ambiguous, as in the reference typer (release 1.6.1) without inlining: it is not found (and
/// a field of the failed source never is). A delimited name that matches one of them finds it.
#[test]
fn a_with_name_shared_by_elements_is_ambiguous_as_variables() {
    for sql in [
        "WITH q AS (SELECT a FROM t), q AS (SELECT b FROM t) SELECT y.a FROM q AS y",
        "WITH q AS (SELECT a FROM t), Q AS (SELECT b FROM t) SELECT y.a FROM q AS y",
    ] {
        planned_with_vars(
            sql,
            &[
                ProblemCode::VarRefNotFound,
                ProblemCode::PathSymbolNeverSucceeds,
            ],
        );
    }
    // A delimited element first: the regular name matches both, so it is ambiguous too.
    planned_with_vars(
        "WITH \"Q\" AS (SELECT b FROM t), q AS (SELECT a FROM t) SELECT y.a FROM q AS y",
        &[
            ProblemCode::VarRefNotFound,
            ProblemCode::PathSymbolNeverSucceeds,
        ],
    );
    let p = planned_with_vars(
        "WITH q AS (SELECT a FROM t), \"Q\" AS (SELECT b FROM t) SELECT y.b FROM \"Q\" AS y",
        &[],
    );
    assert_eq!(
        root(&p).ty(),
        &bag(row(&[("b", PartiqlShape::of(Static::String))]))
    );
}

#[test]
fn many_with_elements_plan_in_linear_work() {
    let mut sql = String::from("WITH e0 AS (SELECT a FROM t)");
    for i in 1..1500 {
        sql.push_str(&format!(", e{i} AS (SELECT a FROM t)"));
    }
    sql.push_str(" SELECT a FROM t");
    planned(&sql, &[]);
    // Elements of one name too.
    let mut sql = String::from("WITH e AS (SELECT a FROM t)");
    for _ in 1..1500 {
        sql.push_str(", e AS (SELECT a FROM t)");
    }
    sql.push_str(" SELECT y.a FROM e AS y");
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
fn a_with_reference_too_deep_where_it_is_inlined_is_replaced_alone() {
    // `a1` sits under the statement's SELECT and its RelWith, and is referenced two levels
    // deeper (under a projection and its scan): a copy that fits where the element sits but not
    // at the reference is replaced alone, and the rest of the plan is kept.
    let nest = |inner: &str, k: usize| {
        let mut q = inner.to_string();
        for _ in 0..k {
            q = format!("SELECT x.a FROM ({q}) AS x");
        }
        q
    };
    let a0 = nest("SELECT a FROM t", 12);
    // What each depth of `a1` gives: 0, nothing replaced; 1, the reference to `a1` alone; 2, `a1`
    // itself where it sits.
    let mut seen = Vec::new();
    for k in 0..=13 {
        // One plan level apart each (a SELECT DISTINCT is a level deeper than a SELECT, a LIMIT
        // one more), and a level of `k` is three: every depth is planned.
        for inner in [
            "SELECT a FROM a0",
            "SELECT DISTINCT a FROM a0",
            "SELECT DISTINCT a FROM a0 LIMIT 1",
        ] {
            let sql = format!(
                "WITH a0 AS ({a0}), a1 AS ({}) SELECT x.a FROM a1 AS x",
                nest(inner, k)
            );
            let parsed = partiql_parser::Parser::default().parse(&sql).expect(&sql);
            let mut problems = Collector::default();
            let p = Planner::default()
                .plan(&session(), &parsed, &mut problems)
                .unwrap()
                .plan;
            partiql_ir::validate(&p).unwrap_or_else(|v| panic!("{sql}: {v:?}"));
            let problems: Vec<(ProblemCode, String)> = problems
                .problems
                .iter()
                .map(|p| (p.code(), p.message().to_string()))
                .collect();
            assert!(
                !matches!(root(&p).op(), RexOp::Error { .. }),
                "the statement is lost: {sql}: {problems:?}"
            );
            let RelOp::With {
                input, elements, ..
            } = with_rel(&p).op()
            else {
                unreachable!()
            };
            let element_replaced = matches!(elements[1].representation().op(), RexOp::Error { .. });
            let RelOp::Project { input: scan, .. } = input.op() else {
                panic!("{}", p.dump());
            };
            let RelOp::Scan { rex, .. } = scan.op() else {
                panic!("{}", p.dump());
            };
            let reference_replaced = matches!(rex.op(), RexOp::Error { .. });
            let too_deep = |name: &str| {
                vec![(
                    ProblemCode::NestingTooDeep,
                    format!(
                        "the WITH element \"{name}\" is nested too deeply where it is referenced \
                         (limit: {} plan levels)",
                        partiql_irgen::MAX_NESTING
                    ),
                )]
            };
            let outcome = if problems.is_empty() {
                assert!(!reference_replaced && !element_replaced, "{sql}");
                0
            } else if problems == too_deep("a1") {
                assert!(reference_replaced && !element_replaced, "{sql}");
                1
            } else {
                // Deeper still, `a1` is too deep where it sits: it is replaced there, and its
                // reference then fits (a plan that fits keeps every reference).
                assert_eq!(
                    problems,
                    [(
                        ProblemCode::NestingTooDeep,
                        format!(
                            "the WITH element \"a1\" is nested too deeply (limit: {} plan levels)",
                            partiql_irgen::MAX_NESTING
                        )
                    )],
                    "{sql}"
                );
                // The reference is a copy of the element, an error node now.
                assert!(element_replaced && reference_replaced, "{sql}");
                2
            };
            seen.push(outcome);
        }
    }
    // Deeper never does better, and the reference alone is replaced at exactly two depths: the
    // two levels between the element's place and the reference's.
    assert!(seen.windows(2).all(|w| w[0] <= w[1]), "{seen:?}");
    assert_eq!(seen.iter().filter(|o| **o == 1).count(), 2, "{seen:?}");
    assert!(seen.contains(&0) && seen.contains(&2), "{seen:?}");
    // The first depth replaced: `a1` is then MAX_NESTING - 3 levels high, and four levels sit
    // above its reference (the statement's SELECT, its RelWith, the projection and the scan).
    assert_eq!(seen.iter().position(|o| *o == 1), Some(15), "{seen:?}");
}

/// The problems of `sql`, with their messages, and its plan (which holds the invariants).
fn plan_messages(sql: &str) -> (Plan, Vec<(ProblemCode, String)>) {
    let parsed = partiql_parser::Parser::default().parse(sql).expect(sql);
    let mut problems = Collector::default();
    let p = Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap()
        .plan;
    partiql_ir::validate(&p).unwrap_or_else(|v| panic!("{sql}: {v:?}"));
    let problems = problems
        .problems
        .iter()
        .map(|p| (p.code(), p.message().to_string()))
        .collect();
    (p, problems)
}

/// `inner` nested `k` query blocks deep.
fn nested_blocks(inner: &str, k: usize) -> String {
    let mut q = inner.to_string();
    for _ in 0..k {
        q = format!("SELECT x.a FROM ({q}) AS x");
    }
    q
}

#[test]
fn a_with_reference_too_deep_under_a_case_is_replaced_alone() {
    // A CASE's THEN and ELSE values sit under it (when it is not one of them), and so do its
    // conditions: a copy too deep there is replaced alone, at every depth.
    let a0 = nested_blocks("SELECT a FROM t", 12);
    let reference = "(SELECT VALUE v FROM a1 AS v)";
    let values = [
        format!("CASE WHEN x.a = 1 THEN {reference} ELSE 0 END"),
        format!("CASE WHEN x.a = 1 THEN 0 ELSE {reference} END"),
        format!("CASE WHEN x.a = 1 THEN 0 WHEN x.a = 2 THEN {reference} END"),
        // The first condition, a CASE that may be a BOOL: a condition that holds a kept copy is
        // taken and no TRUE literal, so the CASE is kept above it.
        format!("CASE WHEN CASE WHEN x.a = 2 THEN {reference} ELSE TRUE END THEN 1 ELSE 0 END"),
        // A later TRUE branch is no collapse: the CASE is still kept.
        format!("CASE WHEN x.a = 1 THEN 0 WHEN TRUE THEN {reference} END"),
        format!(
            "CASE WHEN x.a = 1 THEN CASE WHEN x.a = 2 THEN \
             CASE WHEN x.a = 3 THEN {reference} END END END"
        ),
        // The second condition is a CASE that may be a BOOL, holding the copy in a value.
        format!(
            "CASE WHEN x.a = 1 THEN 0 WHEN CASE WHEN x.a = 2 THEN {reference} ELSE TRUE END \
             THEN 1 END"
        ),
    ];
    for value in &values {
        let mut replaced = 0;
        for k in 2..=5 {
            for inner in [
                "SELECT a FROM a0",
                "SELECT DISTINCT a FROM a0",
                "SELECT DISTINCT a FROM a0 LIMIT 1",
            ] {
                let a1 = nested_blocks(inner, k);
                let sql =
                    format!("WITH a0 AS ({a0}), a1 AS ({a1}) SELECT VALUE {value} FROM t AS x");
                let (p, problems) = plan_messages(&sql);
                assert!(
                    !matches!(root(&p).op(), RexOp::Error { .. }),
                    "the statement is lost: {sql}: {problems:?}"
                );
                // Deep enough, `a1` is replaced where it sits, as before.
                let replaced_alone = problems.iter().all(|(c, m)| {
                    *c == ProblemCode::NestingTooDeep && m.contains("where it is referenced")
                });
                assert!(
                    replaced_alone || with_element_replaced(&sql),
                    "{sql}: {problems:?}"
                );
                if replaced_alone && !problems.is_empty() {
                    replaced += 1;
                }
            }
        }
        assert!(replaced > 0, "never replaced: {value}");
    }
    // A CASE that is its first branch (WHEN TRUE) or its default (no condition can hold) is
    // no level: in a statement too deep for another reference, the deepest copy that fits without
    // the CASE is kept with it, and only the other reference is replaced.
    let deep =
        "(SELECT VALUE w FROM (SELECT VALUE v FROM (SELECT VALUE u FROM a1 AS u) AS v) AS w)";
    let problems_of = |a1: &str, first: &str| {
        let sql =
            format!("WITH a0 AS ({a0}), a1 AS ({a1}) SELECT VALUE [{first}, {deep}] FROM t AS x");
        plan_messages(&sql).1
    };
    let mut deepest = None;
    for k in 2..=5 {
        for inner in [
            "SELECT a FROM a0",
            "SELECT DISTINCT a FROM a0",
            "SELECT DISTINCT a FROM a0 LIMIT 1",
        ] {
            let a1 = nested_blocks(inner, k);
            // Only the deep reference replaced: the first one fits.
            if let [(_, m)] = problems_of(&a1, reference).as_slice() {
                if m.contains("where it is referenced") {
                    deepest = Some(a1);
                }
            }
        }
    }
    let deepest = deepest.expect("a copy that fits beside one that does not");
    let one = problems_of(&deepest, reference);
    for value in [
        format!("CASE WHEN TRUE THEN {reference} ELSE 0 END"),
        format!("CASE WHEN 1 THEN 0 ELSE {reference} END"),
    ] {
        assert_eq!(problems_of(&deepest, &value), one, "{value}");
    }
    // One level more, under a CASE that is kept, does not fit: the boundary is exact.
    let kept = format!("CASE WHEN x.a = 1 THEN {reference} ELSE 0 END");
    let problems = problems_of(&deepest, &kept);
    assert_eq!(problems.len(), 2, "{problems:?}");
}

/// Whether `sql` replaces the WITH element `a1` where it sits, and no reference alone.
fn with_element_replaced(sql: &str) -> bool {
    let (_, problems) = plan_messages(sql);
    problems.iter().any(|(c, m)| {
        *c == ProblemCode::NestingTooDeep
            && m == "the WITH element \"a1\" is nested too deeply (limit: 64 plan levels)"
    }) && !problems
        .iter()
        .any(|(_, m)| m.contains("where it is referenced"))
}

#[test]
fn a_too_deep_with_copy_that_the_plan_drops_changes_nothing() {
    // A copy that the plan drops (a branch that cannot be taken or that a TRUE branch hides, the
    // argument of a call that does not resolve, the root of a path that never succeeds) is no
    // part of the plan, so its depth changes nothing: the same problems as for a shallow `a1`.
    let a0 = nested_blocks("SELECT a FROM t", 12);
    let reference = "(SELECT VALUE v FROM a1 AS v)";
    for value in [
        format!("CASE WHEN 1 THEN {reference} ELSE 0 END"),
        format!("CASE WHEN TRUE THEN 0 ELSE {reference} END"),
        format!("CASE WHEN {reference} THEN 'x' ELSE 2 END"),
        format!("CASE WHEN x.a = 1 THEN 0 WHEN {reference} THEN 1 END"),
        format!("{reference}.a"),
        format!("upper({reference})"),
    ] {
        let codes = |a1: &str| {
            let sql = format!("WITH a0 AS ({a0}), a1 AS ({a1}) SELECT VALUE {value} FROM t AS x");
            let (p, problems) = plan(&sql);
            (sql, !matches!(root(&p).op(), RexOp::Error { .. }), problems)
        };
        let (_, kept, shallow) = codes("SELECT a FROM a0");
        assert!(kept, "{value}");
        for k in 2..=5 {
            for inner in [
                "SELECT a FROM a0",
                "SELECT DISTINCT a FROM a0",
                "SELECT DISTINCT a FROM a0 LIMIT 1",
            ] {
                let (sql, kept, problems) = codes(&nested_blocks(inner, k));
                assert!(kept, "{sql}");
                // Deep enough, `a1` is replaced where it sits, as before; else nothing changes.
                assert!(
                    problems == shallow || with_element_replaced(&sql),
                    "{sql}: {problems:?}"
                );
            }
        }
    }
}

#[test]
fn a_statement_lost_for_its_depth_says_so_after_a_replaced_reference() {
    // One reference is replaced alone; another, under the cast that `IS NULL` adds to its argument
    // (a level not counted: it is known only once the argument is typed), still makes the plan too
    // deep. The problems then say the whole plan was replaced, not only that the reference was.
    let a0 = nested_blocks("SELECT a FROM t", 12);
    let mut lost = 0;
    for inner in [
        "SELECT a FROM a0",
        "SELECT DISTINCT a FROM a0",
        "SELECT DISTINCT a FROM a0 LIMIT 1",
    ] {
        let a1 = nested_blocks(inner, 3);
        let sql = format!(
            "WITH a0 AS ({a0}), a1 AS ({a1}) SELECT VALUE [CASE WHEN (SELECT VALUE v FROM a1 AS \
             v) IS NULL THEN 0 END, (SELECT VALUE w FROM (SELECT VALUE v FROM (SELECT VALUE u \
             FROM a1 AS u) AS v) AS w), nv] FROM t AS x"
        );
        let (p, problems) = plan_messages(&sql);
        // Typed twice, the statement reports its problems once.
        assert_eq!(
            problems
                .iter()
                .filter(|(c, _)| *c == ProblemCode::VarRefNotFound)
                .count(),
            1,
            "{sql}: {problems:?}"
        );
        if matches!(root(&p).op(), RexOp::Error { .. }) {
            lost += 1;
            assert!(
                problems
                    .iter()
                    .any(|(_, m)| m.starts_with("the typed plan is nested too deeply")),
                "{sql}: {problems:?}"
            );
            assert!(
                problems
                    .iter()
                    .any(|(_, m)| m.ends_with("where it is referenced (limit: 64 plan levels)")),
                "{sql}: {problems:?}"
            );
        }
    }
    assert!(lost > 0, "no depth reaches the whole-plan check");
}

#[test]
fn a_replaced_with_reference_keeps_what_the_plan_drops() {
    // In a statement too deep for another reference, a too-deep copy in a part the plan drops is
    // replaced by a node of the copy's type: the plan drops the same parts, with the same type and
    // the same other problems.
    let a0 = nested_blocks("SELECT a FROM t", 12);
    // The element named in an expression is its copy itself, whose type its parent sees.
    let reference = "a1";
    let deep =
        "(SELECT VALUE w FROM (SELECT VALUE v FROM (SELECT VALUE u FROM a1 AS u) AS v) AS w)";
    for value in [
        format!("upper({reference})"),
        format!("CASE WHEN {reference} THEN 'x' ELSE 2 END"),
        format!("{reference}.a"),
    ] {
        let others = |a1: &str| {
            let sql = format!(
                "WITH a0 AS ({a0}), a1 AS ({a1}) SELECT VALUE [{value}, {deep}] FROM t AS x"
            );
            let (p, problems) = plan(&sql);
            let others: Vec<ProblemCode> = problems
                .into_iter()
                .filter(|c| *c != ProblemCode::NestingTooDeep)
                .collect();
            (sql, (root(&p).ty().clone(), others))
        };
        let (_, shallow) = others("SELECT a FROM a0");
        for k in 2..=5 {
            for inner in [
                "SELECT a FROM a0",
                "SELECT DISTINCT a FROM a0",
                "SELECT DISTINCT a FROM a0 LIMIT 1",
            ] {
                let a1 = nested_blocks(inner, k);
                let (sql, problems) = others(&a1);
                if !with_element_replaced(&sql) {
                    assert_eq!(problems, shallow, "{sql}");
                }
            }
        }
    }
}

#[test]
fn a_replaced_with_reference_under_a_set_operation_keeps_it() {
    // Both sides of a UNION hold a too-deep reference in a column whose type the union retypes.
    // A replaced reference is replaced alone: the union is kept, and the replacement needs no
    // retyping of its own.
    let a0 = nested_blocks("SELECT a FROM t", 12);
    let deep =
        "(SELECT VALUE w FROM (SELECT VALUE v FROM (SELECT VALUE u FROM a1 AS u) AS v) AS w)";
    let mut replaced = 0;
    for k in 2..=5 {
        for inner in [
            "SELECT a FROM a0",
            "SELECT DISTINCT a FROM a0",
            "SELECT DISTINCT a FROM a0 LIMIT 1",
        ] {
            let a1 = nested_blocks(inner, k);
            let sql = format!(
                "WITH a0 AS ({a0}), a1 AS ({a1}) SELECT a1 AS c, 1 AS d, {deep} AS e FROM t AS x \
                 UNION SELECT a1 AS c, 1.5e0 AS d, {deep} AS e FROM t AS x"
            );
            let (p, problems) = plan_messages(&sql);
            if !problems
                .iter()
                .any(|(_, m)| m.contains("nested too deeply where it is referenced"))
            {
                continue;
            }
            replaced += 1;
            assert!(
                problems
                    .iter()
                    .all(|(c, _)| *c == ProblemCode::NestingTooDeep),
                "{sql}: {problems:?}"
            );
            assert!(!matches!(root(&p).op(), RexOp::Error { .. }), "{sql}");
            assert!(p.dump().contains("Union"), "{sql}");
        }
    }
    assert!(
        replaced > 0,
        "no depth of a1 replaced a reference under the UNION"
    );
}

#[test]
fn a_set_operation_the_plan_drops_is_dropped_beside_a_replaced_reference() {
    // A UNION whose retyping fails is dropped the same way whether or not a reference elsewhere is
    // replaced for its depth: the same problems, and no union kept.
    let a0 = nested_blocks("SELECT a FROM t", 12);
    let deep =
        "(SELECT VALUE w FROM (SELECT VALUE v FROM (SELECT VALUE u FROM a1 AS u) AS v) AS w)";
    let mut compared = 0;
    for k in 0..=5 {
        for inner in ["SELECT a FROM a0", "SELECT DISTINCT a FROM a0"] {
            let a1 = nested_blocks(inner, k);
            for other in ["nope", "<<{'a': 1.5e0}>>", "[{'a': 1}]"] {
                let union = format!(
                    "(SELECT VALUE z FROM (SELECT a1 AS c FROM t AS x UNION SELECT {other} AS c \
                     FROM t AS x) AS z)"
                );
                let sql = |items: &str| {
                    let sql = format!(
                        "WITH a0 AS ({a0}), a1 AS ({a1}) SELECT VALUE [{items}] FROM t AS y"
                    );
                    let (p, problems) = plan_messages(&sql);
                    let others: Vec<ProblemCode> = problems
                        .iter()
                        .map(|(c, _)| *c)
                        .filter(|c| *c != ProblemCode::NestingTooDeep)
                        .collect();
                    let lost = matches!(root(&p).op(), RexOp::Error { .. });
                    (sql, lost, others, p.dump().contains("Union"))
                };
                let (_, lost, others, union_kept) = sql(&union);
                let (with_deep, deep_lost, deep_others, deep_union_kept) =
                    sql(&format!("{union}, {deep}"));
                // Only plans that are kept compare.
                if lost || deep_lost {
                    continue;
                }
                compared += 1;
                assert_eq!(deep_others, others, "{with_deep}");
                assert_eq!(deep_union_kept, union_kept, "{with_deep}");
            }
        }
    }
    assert!(
        compared > 0,
        "no UNION shape kept its plan beside the deep reference"
    );
}

#[test]
fn a_with_element_replaced_where_it_sits_stays_replaced_beside_a_deep_reference() {
    // An element too deep where it sits is replaced as without bounding references, whatever a
    // too-deep reference elsewhere: the element's own references are not bounded instead.
    let a0 = nested_blocks("SELECT a FROM t", 12);
    let mut compared = 0;
    for k in 4..=8 {
        let a1 = nested_blocks("SELECT a FROM a0", k);
        let run = |extra: &str| {
            let sql = format!(
                "WITH a0 AS ({a0}), a1 AS ({a1}) SELECT VALUE [upper(a1){extra}] FROM t AS x"
            );
            let (p, problems) = plan_messages(&sql);
            let element = problems
                .iter()
                .any(|(_, m)| m.starts_with("the WITH element \"a1\" is nested too deeply ("));
            let others: Vec<ProblemCode> = problems
                .iter()
                .map(|(c, _)| *c)
                .filter(|c| *c != ProblemCode::NestingTooDeep)
                .collect();
            let lost = matches!(root(&p).op(), RexOp::Error { .. });
            (sql, element, others, lost)
        };
        // `upper(a1)` reports a type mismatch only where `a1` is kept: the other problems show
        // whether the element was kept.
        let (_, element, others, lost) = run("");
        if lost || !element {
            continue;
        }
        for m in 4..=8 {
            let deep = format!(", ({})", nested_blocks("SELECT a FROM a0", m));
            let (sql, deep_element, deep_others, deep_lost) = run(&deep);
            if deep_lost {
                continue;
            }
            compared += 1;
            assert!(deep_element, "{sql}");
            assert_eq!(deep_others, others, "{sql}");
        }
    }
    assert!(
        compared > 0,
        "no depth of a1 was replaced where it sits with a plan kept beside the deep reference"
    );
}

#[test]
fn an_unresolved_name_in_a_set_operation_is_cast_beside_a_replaced_reference() {
    // An unresolved name's error node is cast to its column's type as without bounding
    // references: only a replaced WITH reference is kept as it is.
    let a0 = nested_blocks("SELECT a FROM t", 12);
    let a1 = nested_blocks("SELECT a FROM a0", 3);
    let deep =
        "(SELECT VALUE w FROM (SELECT VALUE v FROM (SELECT VALUE u FROM a1 AS u) AS v) AS w)";
    let union = "(SELECT VALUE z FROM (SELECT nope AS c, 1 AS d FROM <<{'a': 1}>> AS y UNION \
                 SELECT MISSING AS c, 1.5e0 AS d FROM <<{'a': 1}>> AS y) AS z)";
    let casts = |items: &str| {
        let sql = format!("WITH a0 AS ({a0}), a1 AS ({a1}) SELECT VALUE [{items}] FROM t AS x");
        // The union's own cast to `MISSING` is no valid plan, the same with or without the deep
        // reference: the plan is not checked here.
        let (p, problems) = plan_unchecked(&sql);
        assert!(!matches!(root(&p).op(), RexOp::Error { .. }), "{sql}");
        let replaced = problems.contains(&ProblemCode::NestingTooDeep);
        (p.dump().matches("RexCast").count(), replaced)
    };
    let (alone, _) = casts(union);
    let (deep_only, replaced) = casts(deep);
    assert!(
        replaced,
        "the deep reference beside the UNION was not replaced"
    );
    let (both, _) = casts(&format!("{union}, {deep}"));
    assert_eq!(both, alone + deep_only);
}

#[test]
fn a_collapsed_case_keeps_a_replaced_reference_s_type() {
    // A CASE that is its first TRUE branch, or its default, is that value: a replaced reference
    // there keeps its copy's type, so an enclosing CASE drops the branch it cannot take, as when
    // nothing is replaced.
    let a0 = nested_blocks("SELECT a FROM t", 12);
    let deep =
        "(SELECT VALUE w FROM (SELECT VALUE v FROM (SELECT VALUE u FROM a1 AS u) AS v) AS w)";
    let mut replaced = 0;
    for k in 2..=5 {
        let a1 = nested_blocks("SELECT a FROM a0", k);
        for inner in [
            "CASE WHEN TRUE THEN a1 END",
            "CASE WHEN 1 THEN 0 ELSE a1 END",
        ] {
            let sql = format!(
                "WITH a0 AS ({a0}), a1 AS ({a1}) SELECT VALUE [CASE WHEN ({inner}) THEN 1 ELSE 2 \
                 END, {deep}] FROM t AS x"
            );
            let (p, problems) = plan_messages(&sql);
            if matches!(root(&p).op(), RexOp::Error { .. }) {
                continue;
            }
            if problems
                .iter()
                .any(|(_, m)| m.contains("nested too deeply where it is referenced"))
            {
                replaced += 1;
            }
            assert!(!p.dump().contains("RexCase"), "{sql}");
        }
    }
    assert!(
        replaced > 0,
        "no depth of a1 replaced a reference beside the collapsed CASE forms"
    );
}

#[test]
fn the_whole_plan_problem_respects_the_problem_limit() {
    // The plan is lost for its depth; `n` other problems are reported first. Up to the limit the
    // whole-plan problem is reported too; past it, the limit's own problem is the last.
    let a0 = nested_blocks("SELECT a FROM t", 12);
    let a1 = nested_blocks("SELECT a FROM a0", 3);
    let deep =
        "(SELECT VALUE w FROM (SELECT VALUE v FROM (SELECT VALUE u FROM a1 AS u) AS v) AS w)";
    let first = "CASE WHEN (SELECT VALUE v FROM a1 AS v) IS NULL THEN 0 END";
    let max = partiql_irgen::MAX_PROBLEMS;
    // Each `nv` reports one problem, after the one the statement reports first.
    for (unknown, whole_plan) in [(max - 2, true), (max - 1, false), (max, false)] {
        let sql = format!(
            "WITH a0 AS ({a0}), a1 AS ({a1}) SELECT VALUE [{first}, {deep}{}] FROM t AS x",
            ", nv".repeat(unknown)
        );
        let (p, problems) = plan_messages(&sql);
        assert!(matches!(root(&p).op(), RexOp::Error { .. }), "{unknown}");
        let reported = problems
            .iter()
            .any(|(_, m)| m.starts_with("the typed plan is nested too deeply"));
        assert_eq!(
            reported,
            whole_plan,
            "{unknown}: {} problems",
            problems.len()
        );
        // Past the limit, its own problem is reported once instead.
        let limit = problems
            .iter()
            .filter(|(c, _)| *c == ProblemCode::LimitExceeded)
            .count();
        assert_eq!(limit, usize::from(!whole_plan), "{unknown}");
        assert!(problems.len() <= max + 1, "{unknown}: {}", problems.len());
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

/// The plan of `sql` and its problems (codes and messages) with WITH references inlined or not
/// (`inline_with`); every plan holds the typed plan's invariants.
fn plan_with_problems(sql: &str, inline_with: bool) -> (Plan, Vec<(ProblemCode, String)>) {
    let parsed = partiql_parser::Parser::default().parse(sql).expect(sql);
    let mut problems = Collector::default();
    let mut options = partiql_irgen::PlannerOptions::default();
    options.inline_with = inline_with;
    let out = Planner::new(options)
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    if let Err(v) = partiql_ir::validate(&out.plan) {
        panic!("{sql}: {v:?}\n{}", out.plan.dump());
    }
    let problems = problems
        .problems
        .iter()
        .map(|p| (p.code(), p.message().to_string()))
        .collect();
    (out.plan, problems)
}

/// The plan of `sql` and its problem codes with WITH references inlined or not.
fn plan_in_mode(sql: &str, inline_with: bool) -> (Plan, Vec<ProblemCode>) {
    let (plan, problems) = plan_with_problems(sql, inline_with);
    (plan, problems.into_iter().map(|(c, _)| c).collect())
}

/// The problems of `sql` (codes and messages) with WITH references inlined or not.
fn problems_in_mode(sql: &str, inline_with: bool) -> Vec<(ProblemCode, String)> {
    plan_with_problems(sql, inline_with).1
}

/// The plan of `sql` with WITH references planned as variables, with the problems `expected`.
fn planned_with_vars(sql: &str, expected: &[ProblemCode]) -> Plan {
    let (plan, codes) = plan_in_mode(sql, false);
    assert_eq!(codes, expected, "{sql}");
    plan
}

/// The `RelWith`'s elements' names and types, and its input.
fn with_parts(plan: &Plan) -> (Vec<(&str, &PartiqlShape)>, &Rel) {
    let RelOp::With {
        input, elements, ..
    } = with_rel(plan).op()
    else {
        unreachable!()
    };
    let elements = elements
        .iter()
        .map(|e| (e.name(), e.representation().ty()))
        .collect();
    (elements, input)
}

/// The expressions of the FROM sources (`RelScan`) in `rel`, outermost and leftmost first.
fn scans(rel: &Rel) -> Vec<&Rex> {
    fn walk<'a>(rel: &'a Rel, out: &mut Vec<&'a Rex>) {
        match rel.op() {
            RelOp::Scan { rex, .. } => out.push(rex),
            RelOp::Project { input, .. }
            | RelOp::Filter { input, .. }
            | RelOp::Sort { input, .. } => walk(input, out),
            RelOp::Join { left, right, .. } => {
                walk(left, out);
                walk(right, out);
            }
            other => panic!("not walked: {other:?}"),
        }
    }
    let mut out = Vec::new();
    walk(rel, &mut out);
    out
}

/// The query of the `i`-th element of the root's `RelWith`.
fn with_element_query(plan: &Plan, i: usize) -> &Rex {
    let RelOp::With { elements, .. } = with_rel(plan).op() else {
        unreachable!()
    };
    elements[i].representation()
}

/// The `(scope, offset)` of a variable, else `None`.
fn var_of(rex: &Rex) -> Option<(u32, u32)> {
    match rex.op() {
        RexOp::Var { scope, offset, .. } => Some((*scope, *offset)),
        _ => None,
    }
}

#[test]
fn with_references_are_inlined_by_default() {
    assert!(partiql_irgen::PlannerOptions::default().inline_with);
    let p = planned("WITH q AS (SELECT a FROM t) SELECT x.a FROM q AS x", &[]);
    let (_, input) = with_parts(&p);
    assert!(
        matches!(scans(input)[0].op(), RexOp::Select { .. }),
        "{}",
        p.dump()
    );
}

#[test]
fn a_with_reference_can_be_a_variable_of_the_rel_with_scope() {
    let p = planned_with_vars("WITH q AS (SELECT a FROM t) SELECT x.a FROM q AS x", &[]);
    let q = bag(row(&[("a", int())]));
    assert_eq!(root(&p).ty(), &q);
    let (elements, input) = with_parts(&p);
    // The element is typed as its own query.
    assert_eq!(elements, vec![("q", &q)]);
    assert!(
        matches!(with_element_query(&p, 0).op(), RexOp::Select { .. }),
        "{}",
        p.dump()
    );
    // The FROM source is field 0 of the RelWith's scope, out past the scan's own (empty) scope.
    let scan = scans(input)[0];
    assert_eq!(var_of(scan), Some((1, 0)), "{}", p.dump());
    assert_eq!(scan.ty(), &q);
    // The element keeps its own type when the statement's differs.
    let p = planned_with_vars(
        "WITH q AS (SELECT a FROM t) SELECT VALUE x.a FROM q AS x ORDER BY x.a",
        &[],
    );
    assert_eq!(root(&p).ty(), &array(int()));
    assert_eq!(with_parts(&p).0, vec![("q", &q)]);
}

#[test]
fn a_with_element_can_reference_an_earlier_one_as_a_variable() {
    let p = planned_with_vars(
        "WITH q AS (SELECT a FROM t), p AS (SELECT x.a AS b FROM q AS x) SELECT y.b FROM p AS y",
        &[],
    );
    let q = bag(row(&[("a", int())]));
    let pt = bag(row(&[("b", int())]));
    assert_eq!(root(&p).ty(), &pt);
    let (elements, input) = with_parts(&p);
    assert_eq!(elements, vec![("q", &q), ("p", &pt)]);
    // `p`'s FROM source is field 0 (`q`) of the same scope.
    let RexOp::Select { input: p_rel, .. } = with_element_query(&p, 1).op() else {
        panic!("{}", p.dump());
    };
    let scan = scans(p_rel)[0];
    assert_eq!(var_of(scan), Some((1, 0)), "{}", p.dump());
    assert_eq!(scan.ty(), &q);
    // The statement's FROM source is field 1 (`p`).
    let scan = scans(input)[0];
    assert_eq!(var_of(scan), Some((1, 1)), "{}", p.dump());
    assert_eq!(scan.ty(), &pt);
    // An element still sees neither itself nor a later one.
    planned_with_vars(
        "WITH q AS (SELECT x.a FROM q AS x) SELECT y.a FROM q AS y",
        &[
            ProblemCode::VarRefNotFound,
            ProblemCode::PathSymbolNeverSucceeds,
        ],
    );
    planned_with_vars(
        "WITH p AS (SELECT x.a FROM q AS x), q AS (SELECT a FROM t) SELECT y.a FROM p AS y",
        &[
            ProblemCode::VarRefNotFound,
            ProblemCode::PathSymbolNeverSucceeds,
        ],
    );
}

#[test]
fn a_with_reference_in_a_nested_query_block_counts_the_scopes_out() {
    let p = planned_with_vars(
        "WITH q AS (SELECT a FROM t) SELECT VALUE (SELECT VALUE z.a FROM q AS z) FROM [1] AS y",
        &[],
    );
    assert_eq!(root(&p).ty(), &bag(bag(int())));
    let (_, input) = with_parts(&p);
    let RelOp::Project { projections, .. } = input.op() else {
        panic!("{}", p.dump());
    };
    let RexOp::Select { input: inner, .. } = projections[0].op() else {
        panic!("{}", p.dump());
    };
    // Out past the inner scan's scope and the outer block's `y`.
    let scan = scans(inner)[0];
    assert_eq!(var_of(scan), Some((2, 0)), "{}", p.dump());
    assert_eq!(scan.ty(), &bag(row(&[("a", int())])));
    // A reference in an expression is a variable too.
    let p = planned_with_vars(
        "WITH t AS (SELECT 1 AS z FROM [1]) SELECT VALUE t FROM [1] AS y",
        &[],
    );
    assert_eq!(root(&p).ty(), &bag(bag(row(&[("z", int())]))));
    let (_, input) = with_parts(&p);
    let RelOp::Project { projections, .. } = input.op() else {
        panic!("{}", p.dump());
    };
    assert_eq!(var_of(&projections[0]), Some((1, 0)), "{}", p.dump());
}

#[test]
fn with_names_resolve_the_same_when_references_are_variables() {
    // In FROM, tables come first: `t` is the table.
    let p = planned_with_vars(
        "WITH t AS (SELECT 1 AS z FROM [1]) SELECT x.a FROM t AS x",
        &[],
    );
    assert_eq!(root(&p).ty(), &bag(row(&[("a", int())])));
    let (_, input) = with_parts(&p);
    assert!(
        matches!(scans(input)[0].op(), RexOp::Table { .. }),
        "{}",
        p.dump()
    );
    // A local binding of the name comes first.
    let p = planned_with_vars(
        "WITH q AS (SELECT a FROM t) SELECT VALUE q FROM [1] AS q",
        &[],
    );
    assert_eq!(root(&p).ty(), &bag(int()));
}

#[test]
fn a_join_of_two_with_references_is_a_join_of_two_variables() {
    let p = planned_with_vars(
        "WITH q AS (SELECT a FROM t), p AS (SELECT a AS b FROM t) \
         SELECT x.a, y.b FROM q AS x, p AS y",
        &[],
    );
    assert_eq!(root(&p).ty(), &bag(row(&[("a", int()), ("b", int())])));
    let (_, input) = with_parts(&p);
    let RelOp::Project { input: join, .. } = input.op() else {
        panic!("{}", p.dump());
    };
    // Neither side refers to the other, so it is no correlation.
    assert!(matches!(join.op(), RelOp::Join { .. }), "{}", p.dump());
    let s = scans(input);
    assert_eq!(var_of(s[0]), Some((1, 0)), "{}", p.dump());
    // The right side also sees the left side's scope.
    assert_eq!(var_of(s[1]), Some((2, 1)), "{}", p.dump());
}

#[test]
fn a_with_element_used_twice_is_typed_and_reports_once() {
    let p = planned_with_vars(
        "WITH q AS (SELECT a FROM t) SELECT x.a AS a1, y.a AS a2 FROM q AS x, q AS y",
        &[],
    );
    let (elements, input) = with_parts(&p);
    assert_eq!(elements.len(), 1);
    let s = scans(input);
    assert_eq!(var_of(s[0]), Some((1, 0)), "{}", p.dump());
    assert_eq!(var_of(s[1]), Some((2, 0)), "{}", p.dump());
    // A reference does not retype the element, so its problems are reported once.
    planned_with_vars(
        "WITH q AS (SELECT MISSING + 1 AS m FROM t) SELECT x.m FROM q AS x, q AS y",
        &[ProblemCode::AlwaysMissing],
    );
    planned_with_vars(
        "WITH q AS (SELECT nope FROM t) SELECT x.nope AS n FROM q AS x, q AS y",
        &[ProblemCode::VarRefNotFound],
    );
}

#[test]
fn a_with_element_that_is_not_planned_is_a_dynamic_variable() {
    for sql in [
        "WITH q AS (<<1,2>>) SELECT a FROM t",
        "WITH q AS (<<1,2>>) SELECT x FROM q AS x",
        "WITH q AS (PIVOT x.a AT x.b FROM t AS x) SELECT y FROM q AS y",
        "WITH q AS (SELECT x.a FROM t AS x GROUP BY x.a GROUP AS g) SELECT a FROM t",
    ] {
        let p = planned_with_vars(sql, &[ProblemCode::NotImplemented]);
        let (elements, _) = with_parts(&p);
        assert_eq!(elements, vec![("q", &PartiqlShape::Dynamic)], "{sql}");
        assert!(
            matches!(with_element_query(&p, 0).op(), RexOp::Error { .. }),
            "{sql}: {}",
            p.dump()
        );
    }
    let p = planned_with_vars(
        "WITH q AS (<<1,2>>) SELECT x FROM q AS x",
        &[ProblemCode::NotImplemented],
    );
    let (_, input) = with_parts(&p);
    let scan = scans(input)[0];
    assert_eq!(var_of(scan), Some((1, 0)), "{}", p.dump());
    assert_eq!(scan.ty(), &PartiqlShape::Dynamic);
}

#[test]
fn with_names_resolve_and_report_alike_in_both_modes() {
    for sql in [
        // An element that is not planned is not the binding of an unknown field.
        "WITH q AS (<<1,2>>) SELECT nope FROM t",
        "WITH q AS (<<1,2>>) SELECT VALUE nope FROM [1] AS v",
        "WITH q AS (PIVOT x.a AT x.b FROM t AS x) SELECT VALUE nope FROM [1] AS v",
        // Nor are the elements listed among the names in scope.
        "WITH q AS (SELECT a FROM t) SELECT VALUE x FROM nope AS x",
        "WITH q AS (SELECT a FROM t) SELECT VALUE nope FROM q AS x",
        "WITH q AS (SELECT nope FROM t) SELECT x.nope AS n FROM q AS x, q AS y",
        "WITH p AS (SELECT x.a FROM q AS x), q AS (SELECT a FROM t) SELECT y.a FROM p AS y",
        "WITH q AS (SELECT x.a FROM q AS x) SELECT y.a FROM q AS y",
        "WITH t AS (SELECT 1 AS z FROM [1]) SELECT x.a FROM t AS x",
        "WITH q AS (SELECT a FROM t) SELECT VALUE q FROM [1] AS q",
        // A name under each clause, a set operation's side and a correlated right side.
        "WITH q AS (SELECT a FROM t) SELECT x.a FROM q AS x WHERE nope > 1",
        "WITH q AS (SELECT a FROM t) SELECT x.a FROM q AS x GROUP BY x.a, nope",
        "WITH q AS (SELECT a FROM t) SELECT x.a FROM q AS x ORDER BY nope LIMIT 1 OFFSET 1",
        "WITH q AS (SELECT a FROM t) SELECT x.a FROM q AS x UNION SELECT nope FROM q AS y",
        "WITH q AS (SELECT a FROM t) SELECT x.a FROM q AS x, (SELECT VALUE nope FROM q AS z) AS y",
        "WITH q AS (SELECT a FROM t) SELECT x.a FROM t AS y, q AS x WHERE x.a = y.a",
    ] {
        assert_eq!(
            problems_in_mode(sql, false),
            problems_in_mode(sql, true),
            "{sql}"
        );
    }
    // Field lookup still finds the fields of the query blocks' bindings.
    let p = planned_with_vars(
        "WITH q AS (<<1,2>>) SELECT nope FROM t",
        &[ProblemCode::NotImplemented, ProblemCode::VarRefNotFound],
    );
    assert_eq!(
        root(&p).ty(),
        &bag(row(&[("nope", PartiqlShape::Undefined)]))
    );
}

#[test]
fn a_with_reference_as_a_variable_does_not_nest_the_element_it_refers_to() {
    // Inlined, `a1` holds `a0` and is replaced past the limit where it sits (see
    // `a_with_element_too_deep_where_it_sits_is_replaced_alone`); as a variable it holds a
    // reference only, so it is kept at every depth.
    let nest = |over: &str, k: usize| {
        let mut q = format!("SELECT a FROM {over}");
        for _ in 0..k {
            q = format!("SELECT x.a FROM ({q}) AS x");
        }
        q
    };
    let mut inlined_replaced = 0;
    for k in 0..=13 {
        let sql = format!(
            "WITH a0 AS ({}), a1 AS ({}) SELECT a FROM t",
            nest("t", 12),
            nest("a0", k)
        );
        let (_, inlined) = plan_in_mode(&sql, true);
        if inlined == [ProblemCode::NestingTooDeep] {
            inlined_replaced += 1;
        }
        let (p, codes) = plan_in_mode(&sql, false);
        assert_eq!(codes, [], "k = {k}");
        assert!(
            !matches!(with_element_query(&p, 1).op(), RexOp::Error { .. }),
            "k = {k}: {}",
            p.dump()
        );
    }
    assert!(inlined_replaced > 0);
}

#[test]
fn many_with_elements_cost_the_same_lookups_in_both_modes() {
    // A name found among a query block's bindings does not scan the elements, in either mode;
    // charged per element per lookup, these would pass the plan size limit as variables only.
    let elements: Vec<String> = (0..3000)
        .map(|i| format!("e{i} AS (SELECT VALUE v FROM [1] AS v)"))
        .collect();
    let sql = format!("WITH {} SELECT VALUE w FROM [1] AS w", elements.join(", "));
    assert_eq!(problems_in_mode(&sql, false), []);
    assert_eq!(problems_in_mode(&sql, true), []);
}

#[test]
fn a_with_element_costs_the_same_in_both_modes() {
    // The binding of an element takes its type: it is not charged again. This element sits
    // under the plan size limit when inlined, and charging its type once more would pass it.
    let fields: Vec<String> = (0..230_000).map(|i| format!("'f{i}': {i}")).collect();
    let sql = format!(
        "WITH e AS (SELECT VALUE {{{}}} FROM [1] AS v) SELECT VALUE 1 FROM [1] AS w",
        fields.join(", ")
    );
    assert_eq!(problems_in_mode(&sql, true), []);
    assert_eq!(problems_in_mode(&sql, false), []);
}

#[test]
fn a_with_chain_past_the_plan_size_limit_inlined_plans_as_variables() {
    // Each element references the one before twice, so inlined copies double in size.
    let mut elements = vec!["e0 AS (SELECT a FROM t)".to_string()];
    for i in 1..40 {
        elements.push(format!(
            "e{i} AS (SELECT x.a FROM e{} AS x, e{} AS y)",
            i - 1,
            i - 1
        ));
    }
    let sql = format!("WITH {} SELECT z.a FROM e39 AS z", elements.join(", "));
    let (_, inlined) = plan_in_mode(&sql, true);
    assert!(inlined.contains(&ProblemCode::LimitExceeded), "{inlined:?}");
    let (p, codes) = plan_in_mode(&sql, false);
    assert_eq!(codes, [], "{sql}");
    assert_eq!(root(&p).ty(), &bag(row(&[("a", int())])));
}

/// The `(scope, offset)` of every FROM source (`RelScan`) under `rel` that is a variable, in plan
/// order (nested queries and set operation sides included).
fn scan_vars(rel: &Rel) -> Vec<(u32, u32)> {
    struct Scans(Vec<(u32, u32)>);
    impl partiql_ir::Visitor for Scans {
        fn visit_rel(&mut self, rel: &Rel) {
            if let RelOp::Scan { rex, .. } = rel.op() {
                if let Some(v) = var_of(rex) {
                    self.0.push(v);
                }
            }
            partiql_ir::visit::walk_rel(self, rel);
        }
    }
    let mut scans = Scans(Vec::new());
    partiql_ir::Visitor::visit_rel(&mut scans, rel);
    scans.0
}

#[test]
fn with_variables_count_the_scopes_out_under_every_clause() {
    for (sql, want) in [
        // Each side of a set operation sees the RelWith past its scan's scope.
        (
            "WITH q AS (SELECT a FROM t) SELECT x.a FROM q AS x UNION SELECT y.a FROM q AS y",
            vec![(1, 0), (1, 0)],
        ),
        // In a correlated FROM subquery: past its scan's scope, the subquery source's scan scope
        // and the left side `y`.
        (
            "WITH q AS (SELECT a FROM t) \
             SELECT y.a FROM t AS y, (SELECT VALUE z.a FROM q AS z WHERE z.a = y.a) AS w",
            vec![(3, 0)],
        ),
        // In HAVING: past the subquery's scan scope and the aggregation's.
        (
            "WITH q AS (SELECT a FROM t) \
             SELECT x.a FROM q AS x GROUP BY x.a HAVING EXISTS (SELECT VALUE z FROM q AS z)",
            vec![(1, 0), (2, 0)],
        ),
        // In ORDER BY: past the subquery's scan scope and the sorted input's.
        (
            "WITH q AS (SELECT a FROM t) \
             SELECT VALUE x.a FROM q AS x ORDER BY (SELECT VALUE z.a FROM q AS z)",
            vec![(1, 0), (2, 0)],
        ),
    ] {
        let p = planned_with_vars(sql, &[]);
        let (_, input) = with_parts(&p);
        assert_eq!(scan_vars(input), want, "{sql}\n{}", p.dump());
    }
}

#[test]
fn with_variables_under_exclude_and_past_the_nesting_limit() {
    // EXCLUDE retypes its variable, not the element, which keeps its own query's type.
    let p = planned_with_vars(
        "WITH q AS (SELECT a, b FROM t) SELECT x.* EXCLUDE x.a FROM q AS x",
        &[],
    );
    assert_eq!(root(&p).ty(), &bag(row(&[("b", string())])));
    let (elements, input) = with_parts(&p);
    assert_eq!(
        elements,
        vec![("q", &bag(row(&[("a", int()), ("b", string())])))]
    );
    assert_eq!(scan_vars(input), vec![(1, 0)], "{}", p.dump());
    // An element whose query text nests past the limit is caught by the converter, before it is
    // typed (the statement reports NESTING_TOO_DEEP), so it is never an error node here and the
    // plan is kept.
    let mut q = "SELECT a FROM t".to_string();
    let mut deep = 0;
    for k in 0..=16 {
        if k > 0 {
            q = format!("SELECT x.a FROM ({q}) AS x");
        }
        let sql = format!("WITH a0 AS ({q}) SELECT VALUE y FROM a0 AS y");
        let (p, codes) = plan_in_mode(&sql, false);
        assert!(
            !matches!(with_element_query(&p, 0).op(), RexOp::Error { .. }),
            "k = {k}"
        );
        let (_, input) = with_parts(&p);
        assert_eq!(scan_vars(input), vec![(1, 0)], "k = {k}");
        if codes == [ProblemCode::NestingTooDeep] {
            deep += 1;
        } else {
            assert_eq!(codes, [], "k = {k}");
        }
    }
    assert!(deep > 0);
}

#[test]
fn a_lookup_charges_the_with_elements_only_where_it_reaches_them() {
    let elements: Vec<String> = (0..3000)
        .map(|i| format!("e{i} AS (SELECT VALUE v FROM [1] AS v)"))
        .collect();
    let with = elements.join(", ");
    // A name bound twice in the query block is not looked up among the elements: here `x.a` is
    // a field of `y`, found by field lookup, and the elements are charged for none of the 1,000.
    let items = vec!["x.a"; 1000].join(", ");
    let sql = format!(
        "WITH {with} SELECT VALUE [{items}] FROM [{{'x': {{'a': 1}}}}] AS y, [1] AS x, [2] AS x"
    );
    assert_eq!(problems_in_mode(&sql, false), []);
    assert_eq!(problems_in_mode(&sql, true), []);
    // A name no scope binds is looked up among the elements before the tables, and each such
    // lookup is charged for them in both modes alike: 1,000 of them pass the plan size limit.
    let items = vec!["t"; 1000].join(", ");
    let sql = format!("WITH {with} SELECT VALUE [{items}] FROM [1] AS w");
    let inlined = problems_in_mode(&sql, true);
    assert!(
        inlined
            .iter()
            .any(|(c, _)| *c == ProblemCode::LimitExceeded),
        "{inlined:?}"
    );
    assert_eq!(problems_in_mode(&sql, false), inlined);
}

#[test]
fn a_with_variable_chain_nested_too_deeply_in_its_types_replaces_the_element_alone() {
    // As variables, each element carries the one before's type, one level deeper each time,
    // while its query text stays flat: past the limit where it sits, only that element is an
    // error node (typed dynamic, so the later ones see it as such), and the plan is kept.
    let mut elements = vec!["a0 AS (SELECT VALUE v FROM [1] AS v)".to_string()];
    for i in 1..80 {
        elements.push(format!("a{i} AS (SELECT VALUE a{} FROM [1] AS v)", i - 1));
    }
    let sql = format!(
        "WITH {} SELECT VALUE z FROM [a79] AS z",
        elements.join(", ")
    );
    let (p, problems) = plan_with_problems(&sql, false);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].0, ProblemCode::NestingTooDeep);
    assert!(
        !matches!(root(&p).op(), RexOp::Error { .. }),
        "{}",
        p.dump()
    );
    let RelOp::With { elements, .. } = with_rel(&p).op() else {
        unreachable!()
    };
    let errors: Vec<usize> = elements
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e.representation().op(), RexOp::Error { .. }))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        problems[0].1.contains(&format!("\"a{}\"", errors[0])),
        "{problems:?}"
    );
    // The error element is typed DYNAMIC, and the next one, which refers to it, sees that.
    let (types, _) = with_parts(&p);
    assert_eq!(types[errors[0]].1, &PartiqlShape::Dynamic, "{}", p.dump());
    assert_eq!(
        types[errors[0] + 1].1,
        &bag(PartiqlShape::Dynamic),
        "{}",
        p.dump()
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
fn an_exclude_path_does_not_find_a_window_function_calls_value() {
    use ProblemCode::Experimental;
    let i64 = || PartiqlShape::of(Static::Int64);
    // EXCLUDE sits above the block's windows: a path rooted at the FROM binding of the name a
    // window binds finds that binding only, as every other lookup by name does.
    let p = planned(
        "SELECT \"$window_func_0\".a AS q, RANK() OVER (ORDER BY \"$window_func_0\".a) AS r \
         EXCLUDE \"$window_func_0\".b FROM t AS \"$window_func_0\"",
        &[Experimental, Experimental],
    );
    assert_eq!(root(&p).ty(), &bag(row(&[("q", int()), ("r", i64())])));
    // A path rooted at no binding lists the bindings in scope, not the window's.
    let m = messages("SELECT RANK() OVER () AS r EXCLUDE nope.b FROM t AS x");
    assert!(m.iter().any(|m| m.contains("nope")), "{m:?}");
    assert!(!m.iter().any(|m| m.contains("$window_func")), "{m:?}");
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
fn a_window_function_without_a_rule_is_not_implemented() {
    let parsed = partiql_parser::Parser::default()
        .parse("SELECT NTILE(4) OVER () AS r FROM t")
        .unwrap();
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    let codes: Vec<ProblemCode> = problems.problems.iter().map(|p| p.code()).collect();
    assert_eq!(
        codes,
        [ProblemCode::Experimental, ProblemCode::NotImplemented]
    );
    assert_eq!(
        problems.problems[1].message(),
        "not implemented yet: the window function NTILE"
    );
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
    let partiql_ast::ast::WindowFunction::Call(call) = &mut w.node.call else {
        panic!("not a call")
    };
    let value = call.node.args[0].clone();
    call.node.args[1] = value;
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

#[test]
fn a_replaced_with_reference_under_an_outer_side_is_kept_as_its_copy() {
    // Under an OUTER side, a WITH reference is kept or cast as its copy is, also where the copy
    // is replaced for its depth (k = 5 here): a BAG casts to no INT, so it is kept at every
    // depth.
    let a0 = nested_blocks("SELECT a FROM t", 12);
    for k in 0..=5 {
        let sql = format!(
            "WITH a0 AS ({a0}), a1 AS ({}) \
             (SELECT a FROM t OUTER INTERSECT SELECT a1 AS a FROM t) UNION SELECT a FROM t",
            nested_blocks("SELECT a FROM a0", k)
        );
        let parsed = partiql_parser::Parser::default().parse(&sql).expect(&sql);
        let mut problems = Collector::default();
        let p = Planner::default()
            .plan(&session(), &parsed, &mut problems)
            .unwrap()
            .plan;
        partiql_ir::validate(&p).unwrap_or_else(|v| panic!("{k}: {v:?}"));
        // Under the statement's `RelWith`.
        let RexOp::Select { input, .. } = root(&p).op() else {
            panic!("k = {k}: {}", p.dump());
        };
        let RelOp::With { input, .. } = input.op() else {
            panic!("k = {k}: {}", p.dump());
        };
        let (intersect, _) = sides(input);
        assert_eq!(kind_of(intersect), "Intersect", "k = {k}: {}", p.dump());
        let (_, right) = sides(intersect);
        assert!(!casts(right), "k = {k}: {}", p.dump());
    }
}

/// The subqueries of `plan`, each its type and whether it is coerced to a scalar.
fn subqueries(plan: &Plan) -> Vec<(PartiqlShape, bool)> {
    struct V(Vec<(PartiqlShape, bool)>);
    impl partiql_ir::Visitor for V {
        fn visit_rex(&mut self, rex: &Rex) {
            if let RexOp::Subquery { scalar, .. } = rex.op() {
                self.0.push((rex.ty().clone(), *scalar));
            }
            partiql_ir::visit::walk_rex(self, rex);
        }
    }
    let mut v = V(Vec::new());
    partiql_ir::Visitor::visit_rex(&mut v, root(plan));
    v.0
}

#[test]
fn a_select_list_compared_with_an_array_constructor_is_a_row_value() {
    let array_of_dyn = array(PartiqlShape::Dynamic);
    for sql in [
        "[1, 'x'] = (SELECT a, b FROM t)",
        "(SELECT a, b FROM t) = [1, 'x']",
        "[1, 'x'] <> (SELECT a, b FROM t)",
        "(SELECT * FROM t) = [1, 'x']",
        // Not only a literal: any array constructor.
        "SELECT VALUE [x.a, x.b] = (SELECT a, b FROM t) FROM t AS x",
        // No degree check: a row of one column is a row value too.
        "[1] = (SELECT a FROM t)",
    ] {
        let (p, problems) = plan(sql);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
        assert_eq!(subqueries(&p), [(array_of_dyn.clone(), false)], "{sql}");
    }
}

#[test]
fn a_key_that_holds_an_aggregating_query_is_substituted() {
    // The projection's copy of the query and the key's are the same as written.
    for sql in [
        "SELECT (SELECT VALUE COUNT(*) FROM x.b AS i) AS c FROM t AS x \
         GROUP BY (SELECT VALUE COUNT(*) FROM x.b AS i) AS k",
        "SELECT (SELECT VALUE COUNT(*) FROM x.arr AS i) AS c FROM nums AS x \
         GROUP BY (SELECT VALUE COUNT(*) FROM x.arr AS i) AS k",
    ] {
        let (_, problems) = plan(sql);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
    }
}

#[test]
fn a_select_list_compared_with_a_row_value_is_a_scalar() {
    // As in `basics/subquery-01`: the row `(a, b)` is not an array constructor.
    let sql = "(1, 'x') = (SELECT a, b FROM t)";
    let (p, problems) = plan(sql);
    assert_eq!(
        problems,
        [ProblemCode::DegreeViolationScalarSubquery],
        "{sql}"
    );
    assert!(subqueries(&p).iter().all(|(_, scalar)| *scalar), "{sql}");
    for sql in [
        // The query is an operand of an operand of the comparison.
        "[1] = (SELECT a FROM t) + 1",
        // Neither side an array constructor.
        "<<1>> = (SELECT a FROM t)",
        "(1,) = (SELECT a FROM t)",
    ] {
        let (p, _) = plan_unchecked(sql);
        let found = subqueries(&p);
        assert!(!found.is_empty() && found.iter().all(|(_, s)| *s), "{sql}");
    }
    // A SELECT VALUE is no subquery to coerce.
    let (p, _) = plan_unchecked("[1, 2] = (SELECT VALUE a FROM t)");
    assert!(subqueries(&p).is_empty());
}

#[test]
fn a_select_list_ordered_against_an_array_constructor_is_a_row_value() {
    // The ordering comparisons coerce it too, either way round: no routine orders arrays, so
    // the comparison is a type mismatch (planned as an error node, without its operands), and
    // only that; a query of two columns coerced to a scalar would report a degree violation.
    for sql in [
        "[1, 'x'] < (SELECT a, b FROM t)",
        "[1, 'x'] <= (SELECT a, b FROM t)",
        "(SELECT a, b FROM t) > [1, 'x']",
        "(SELECT a, b FROM t) >= [1, 'x']",
    ] {
        let (_, problems) = plan_unchecked(sql);
        assert_eq!(problems, [ProblemCode::FunctionTypeMismatch], "{sql}");
    }
    // An operator that compares nothing coerces the query to a scalar.
    let sql = "[1] || (SELECT a, b FROM t)";
    let (_, problems) = plan_unchecked(sql);
    assert!(
        problems.contains(&ProblemCode::DegreeViolationScalarSubquery),
        "{sql}: {problems:?}"
    );
}

#[test]
fn a_nested_aggregation_qualifier_is_the_nested_blocks_own() {
    // `x` is the nested block's source, hidden by its own aggregation, whose bindings `x`
    // qualifies: the outer key `x.a` does not capture `x.a` there, which is unresolved.
    for sql in [
        "SELECT VALUE (SELECT VALUE x.a FROM t AS x GROUP BY x.b) FROM t AS x GROUP BY x.a AS k",
        "SELECT VALUE (SELECT VALUE COUNT(*) FROM t AS x GROUP BY x.b HAVING x.a > 0) \
         FROM t AS x GROUP BY x.a AS k",
        "SELECT VALUE (SELECT VALUE COUNT(*) FROM t AS x GROUP BY x.b ORDER BY x.a) \
         FROM t AS x GROUP BY x.a AS k",
    ] {
        let (_, problems) = plan(sql);
        assert_eq!(
            problems.first(),
            Some(&ProblemCode::VarRefNotFound),
            "{sql}"
        );
    }
    // A nested source its own aggregation hides is still the nested block's own name.
    for sql in [
        "SELECT VALUE (SELECT VALUE x.a FROM t AS z, t AS x GROUP BY z.b) FROM t AS x \
         GROUP BY x.a AS k",
        // An implicit attribute may be a field of a hidden nested source.
        "SELECT VALUE (SELECT VALUE a FROM t AS y GROUP BY y.b) FROM t AS x GROUP BY a AS k",
    ] {
        let (_, problems) = plan(sql);
        assert_eq!(
            problems.first(),
            Some(&ProblemCode::VarRefNotFound),
            "{sql}"
        );
    }
    // Where the nested aggregation binds it, the name is the nested key.
    let sql = "SELECT VALUE (SELECT VALUE COUNT(*) FROM t AS x GROUP BY x.b \
               HAVING CHAR_LENGTH(x.b) > 0) FROM t AS x GROUP BY x.b AS k";
    let (_, problems) = plan(sql);
    assert!(problems.is_empty(), "{sql}: {problems:?}");
}

#[test]
fn a_key_read_where_no_nested_aggregation_hides_its_name_is_substituted() {
    // A nested aggregation hides its sources only from the expressions over it: a key read in
    // its FROM or WHERE, in the other side of a set operation, or naming no field a hidden
    // source may have, reads the outer key (`INT`, where the nested names would be another
    // type or not found).
    for sql in [
        // The nested `x` is bound after the FROM item that reads the key.
        "SELECT VALUE (SELECT VALUE w FROM x.a AS w, t AS x GROUP BY w) FROM t AS x \
         GROUP BY x.a AS k",
        // The hidden `y` has no field `a`.
        "SELECT VALUE (SELECT VALUE a FROM <<{'c': 'str'}>> AS y GROUP BY y.c) FROM t AS x \
         GROUP BY a AS k",
        // The hidden source is named unlike the key's variable.
        "SELECT VALUE (SELECT VALUE x.a FROM t AS q GROUP BY q.b) FROM t AS x GROUP BY x.a AS k",
    ] {
        let (_, problems) = plan(sql);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
        assert_eq!(ty(sql), bag(bag(int())), "{sql}");
    }
    // The key's type is not seen in the result here: a key read that is not found would be.
    for sql in [
        "SELECT VALUE (SELECT VALUE COUNT(*) FROM <<{'c': 1}>> AS y WHERE a > 0 GROUP BY y.c) \
         FROM t AS x GROUP BY a AS k",
        "SELECT VALUE (SELECT VALUE s FROM (SELECT x.a AS v FROM t AS y UNION ALL \
         SELECT COUNT(*) AS v FROM t AS x GROUP BY x.b) AS s) FROM t AS x GROUP BY x.a AS k",
    ] {
        let (_, problems) = plan(sql);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
    }
    // Hidden two blocks in, by an aggregation that does not qualify its bindings by `x`: the
    // source of the block around the read is still its own.
    let sql = "SELECT VALUE (SELECT VALUE (SELECT VALUE x.a FROM t AS q) FROM t AS z, t AS x \
               GROUP BY z.b) FROM t AS x GROUP BY x.a AS k";
    let (_, problems) = plan(sql);
    assert_eq!(
        problems.first(),
        Some(&ProblemCode::VarRefNotFound),
        "{sql}"
    );
}

#[test]
fn a_name_the_keys_own_query_binds_is_not_a_name_of_the_key() {
    // `i` is bound by the query in the key, so a nested block that binds `i` too does not make
    // the key its own: the key is read, as where the nested block binds another name.
    let captured = [
        "SELECT VALUE (SELECT VALUE (SELECT VALUE i FROM <<x.a>> AS i) FROM <<1>> AS i) \
         FROM t AS x GROUP BY (SELECT VALUE i FROM <<x.a>> AS i) AS k",
        "SELECT VALUE (SELECT VALUE (SELECT VALUE i.a FROM t AS i WHERE i.a = x.a) \
         FROM <<1>> AS i) FROM t AS x GROUP BY (SELECT VALUE i.a FROM t AS i WHERE i.a = x.a) AS k",
    ]
    .into_iter()
    .filter_map(|sql| {
        let (_, problems) = plan(sql);
        (!problems.is_empty()).then_some((sql, problems))
    })
    .collect::<Vec<_>>();
    assert!(captured.is_empty(), "{captured:#?}");
    let sql = "SELECT VALUE (SELECT VALUE (SELECT VALUE i FROM <<x.a>> AS i) FROM <<1>> AS i) \
               FROM t AS x GROUP BY (SELECT VALUE i FROM <<x.a>> AS i) AS k";
    assert_eq!(ty(sql), bag(bag(bag(int()))), "{sql}");
    // A name the key reads from outside its query is still the nested block's own.
    let sql = "SELECT VALUE (SELECT VALUE (SELECT VALUE i FROM <<x.a>> AS i) FROM <<1>> AS x) \
               FROM t AS x GROUP BY (SELECT VALUE i FROM <<x.a>> AS i) AS k";
    // There `x` is the nested `1`, which has no field `a`.
    let (_, problems) = plan(sql);
    assert_eq!(
        problems,
        [ProblemCode::PathSymbolNeverSucceeds],
        "{sql}: {problems:?}"
    );
}

#[test]
fn a_nested_read_of_an_alias_bound_twice_is_not_found() {
    // The aggregation binds `k` twice: the nested read is not resolved, and not left as
    // written either, where a nested binding could capture it.
    let sql = "SELECT VALUE (SELECT VALUE x.a FROM <<1>> AS y) FROM t AS x \
               GROUP BY x.a AS k, x.b AS k";
    let (_, problems) = plan(sql);
    assert_eq!(
        problems.first(),
        Some(&ProblemCode::VarRefNotFound),
        "{sql}"
    );
    let message = &messages(sql)[0];
    assert!(message.contains("variable k not found"), "{sql}: {message}");
}

#[test]
fn a_nested_name_of_a_key_matches_as_names_do() {
    // A regular name matches any case: a nested `X` is the key's `x`, so `x.a` is its own.
    let sql = "SELECT VALUE (SELECT VALUE x.a FROM <<{'a': 'str'}>> AS X) FROM t AS x \
               GROUP BY x.a AS k";
    assert_eq!(ty(sql), bag(bag(string())), "{sql}");
    // A delimited name matches exactly: a nested source with a field `A` and no `a` has no
    // field "a", so the key is read.
    let sql = "SELECT VALUE (SELECT VALUE \"a\" FROM <<{'A': 'str'}>> AS y) FROM t AS x \
               GROUP BY \"a\" AS k";
    assert_eq!(ty(sql), bag(bag(int())), "{sql}");
    // The regular `a` may be that field `A`: the read is the nested source's.
    let sql = "SELECT VALUE (SELECT VALUE a FROM <<{'A': 'str'}>> AS y) FROM t AS x \
               GROUP BY a AS k";
    assert_eq!(ty(sql), bag(bag(string())), "{sql}");
}

#[test]
fn a_group_key_read_in_a_row_value_subquery_is_the_key() {
    // A subquery coerced to a row value is a query block nested in the grouped projection, as
    // a scalar subquery is: the key read in it is the key.
    let sql = "SELECT VALUE [1, 2] = (SELECT y.c, x.a FROM <<{'c': 1}>> AS y) FROM t AS x \
               GROUP BY x.a AS k";
    let (p, problems) = plan(sql);
    assert!(problems.is_empty(), "{sql}: {problems:?}");
    assert_eq!(
        subqueries(&p),
        [(array(PartiqlShape::Dynamic), false)],
        "{sql}"
    );
}

/// Any call may stand before OVER (issue #783). A window function of SQL the planner has no
/// rule for, or an aggregation call, is not implemented, naming it; a name that is no window
/// function (a special form, a delimited name) is not found. Each after the window call itself
/// is reported as experimental.
#[test]
fn a_window_call_of_another_function_is_reported_by_name() {
    let nyi = |what: &str| {
        (
            ProblemCode::NotImplemented,
            format!("not implemented yet: {what}"),
        )
    };
    let not_found = |name: &str| {
        (
            ProblemCode::FunctionNotFound,
            format!("{name} is not a window function"),
        )
    };
    for (sql, expected) in [
        (
            "SELECT SUM(a) OVER (ORDER BY a) AS r FROM t",
            nyi("the aggregation call SUM as a window function"),
        ),
        (
            "SELECT COUNT(*) OVER (PARTITION BY a) AS r FROM t",
            nyi("the aggregation call COUNT as a window function"),
        ),
        (
            "SELECT NTILE(4) OVER (ORDER BY a) AS r FROM t",
            nyi("the window function NTILE"),
        ),
        (
            "SELECT FIRST_VALUE(a) IGNORE NULLS OVER (ORDER BY a) AS r FROM t",
            nyi("the window function FIRST_VALUE"),
        ),
        (
            "SELECT foo(a) OVER (ORDER BY a) AS r FROM t",
            not_found("foo"),
        ),
        (
            "SELECT CAST(a AS INT) OVER (ORDER BY a) AS r FROM t",
            not_found("CAST"),
        ),
        (
            r#"SELECT "rank"() OVER (ORDER BY a) AS r FROM t"#,
            not_found(r#""rank""#),
        ),
        // A delimited name is no aggregate either, whatever its text.
        (
            r#"SELECT "sum"(a) OVER (ORDER BY a) AS r FROM t"#,
            not_found(r#""sum""#),
        ),
        (
            r#"SELECT "COUNT"(*) OVER (ORDER BY a) AS r FROM t"#,
            not_found(r#""COUNT""#),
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
            [
                (
                    ProblemCode::Experimental,
                    "experimental: window function call".to_string()
                ),
                expected,
            ],
            "{sql}"
        );
    }
}

/// A call over a named window is not planned (named windows are not implemented), but its
/// positional arguments, and the partitions and sort keys of a window that names an existing
/// one, are planned for their problems.
#[test]
fn a_window_call_over_a_named_window_still_reports_the_problems_of_its_parts() {
    for (sql, unresolved) in [
        ("SELECT foo(nosuch.x) OVER w AS s FROM t", 1),
        ("SELECT SUM(nosuch.x) OVER w AS s FROM t", 1),
        (
            "SELECT LAG(nosuch.x) OVER (w ORDER BY nosuch.y) AS s FROM t",
            2,
        ),
        (
            "SELECT LAG(nosuch.x) OVER (w PARTITION BY nosuch.p) AS s FROM t",
            2,
        ),
    ] {
        let (_, problems) = plan_messages(sql);
        assert!(
            problems
                .iter()
                .any(|(c, m)| *c == ProblemCode::NotImplemented
                    && m == "not implemented yet: named windows"),
            "{sql}: {problems:?}"
        );
        let found = problems
            .iter()
            .filter(|(c, m)| *c == ProblemCode::VarRefNotFound && m.contains("nosuch"))
            .count();
        assert_eq!(found, unresolved, "{sql}: {problems:?}");
        let others = problems
            .iter()
            .filter(|(c, m)| *c == ProblemCode::VarRefNotFound && !m.contains("nosuch"))
            .count();
        assert_eq!(others, 0, "{sql}: {problems:?}");
    }
}

/// A window call that is not planned (an aggregation call, a name that is no window function,
/// a window function without a rule) still has its arguments and its window planned, so that
/// their own problems are reported too, as for a call that is planned.
#[test]
fn a_window_call_not_planned_still_reports_the_problems_of_its_parts() {
    for (sql, code) in [
        (
            "SELECT foo(nosuch.x) OVER (ORDER BY nosuch.y) AS s FROM t",
            ProblemCode::FunctionNotFound,
        ),
        (
            "SELECT SUM(nosuch.x) OVER (ORDER BY nosuch.y) AS s FROM t",
            ProblemCode::NotImplemented,
        ),
        (
            "SELECT NTILE(nosuch.x) OVER (PARTITION BY t.a ORDER BY nosuch.y) AS s FROM t",
            ProblemCode::NotImplemented,
        ),
        // A partition of a form not handled: the arguments and sort keys are still planned.
        (
            "SELECT LAG(nosuch.x) OVER (PARTITION BY t.a + 1 ORDER BY nosuch.y) AS s FROM t",
            ProblemCode::NotImplemented,
        ),
        // The field of `DATE_ADD` and `DATE_DIFF` is no variable.
        (
            "SELECT DATE_ADD(day, 1, nosuch.x) OVER (ORDER BY nosuch.y) AS s FROM t",
            ProblemCode::FunctionNotFound,
        ),
        (
            "SELECT DATE_DIFF(month, nosuch.x, t.a) OVER (ORDER BY nosuch.y) AS s FROM t",
            ProblemCode::FunctionNotFound,
        ),
    ] {
        let (_, problems) = plan_messages(sql);
        let others: Vec<_> = problems
            .iter()
            .filter(|(c, m)| *c == ProblemCode::VarRefNotFound && !m.contains("nosuch"))
            .collect();
        assert!(others.is_empty(), "{sql}: {problems:?}");
        let codes: Vec<ProblemCode> = problems.iter().map(|(c, _)| *c).collect();
        assert!(codes.contains(&code), "{sql}: {problems:?}");
        let unresolved = problems
            .iter()
            .filter(|(c, m)| *c == ProblemCode::VarRefNotFound && m.contains("nosuch"))
            .count();
        assert_eq!(unresolved, 2, "{sql}: {problems:?}");
    }
}
