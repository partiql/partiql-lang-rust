//! The typing rules of calls, operators, casts and `CASE` forms, one test per rule, over a
//! small catalog of tables and routines.

use std::sync::Arc;

use partiql_catalog::typed::{
    AggOverload, FixedAggOverload, FixedFnOverload, FnOverload, Identifier, Name, Namespace, Path,
    RoutineBinding, RoutineCatalog, RoutineSignature, Session, Table, TypedCatalog,
};
use partiql_ir::{Plan, Rex, RexOp};
use partiql_irgen::{Collector, Planner, ProblemCode};
use partiql_parser::{LexicalError, ParseError, Parser, MAX_NESTING};
use partiql_types::{BagType, PartiqlShape, ShapeKind, Static, StructField, StructType};

fn int() -> PartiqlShape {
    PartiqlShape::of(Static::Int32)
}

fn bigint() -> PartiqlShape {
    PartiqlShape::of(Static::Int64)
}

fn string() -> PartiqlShape {
    PartiqlShape::of(Static::String)
}

fn bool_() -> PartiqlShape {
    PartiqlShape::of(Static::Bool)
}

fn row(fields: &[(&str, PartiqlShape)]) -> PartiqlShape {
    PartiqlShape::of(Static::Struct(StructType::new_row(
        fields.iter().map(|(n, t)| StructField::new(n, t.clone())),
    )))
}

fn bag(e: PartiqlShape) -> PartiqlShape {
    PartiqlShape::of(Static::Bag(BagType::new(Box::new(e))))
}

fn sig(name: &str, params: Vec<PartiqlShape>, returns: PartiqlShape) -> RoutineSignature {
    RoutineSignature::with_types(name, params, returns)
}

/// The tables `t` (`a INT, b STRING, d DECIMAL(5,2), s VARCHAR(3), c CHAR(2), x DYNAMIC`), and
/// routines: `twice(INT)`, `twice(BIGINT)`, `both_kinds(INT)` as a function and an
/// aggregation, `dup(INT)` in two bindings, 60 `mixed` overloads (some of kinds without a
/// precedence), `tie` (two overloads of one kind), `loose` (a parameter declared as an
/// unbounded INT), `ranked` (one such parameter among others), `renamed` (a binding of
/// another name) and `upper` (shadowing the builtin).
#[derive(Debug)]
struct Db;

impl TypedCatalog for Db {
    fn name(&self) -> &str {
        "db"
    }

    fn get_table(&self, _session: &Session, name: &Name) -> Option<Table> {
        (name.name() == "t").then(|| {
            Table::new(
                name.clone(),
                bag(row(&[
                    ("a", int()),
                    ("b", string()),
                    ("d", PartiqlShape::of(Static::DecimalP(5, 2))),
                    ("s", PartiqlShape::of(Static::StringVarying(3))),
                    ("c", PartiqlShape::of(Static::StringFixed(2))),
                    ("x", PartiqlShape::Dynamic),
                ])),
            )
        })
    }

    fn resolve_table(&self, _session: &Session, id: &Identifier) -> Option<Name> {
        let head = id.parts().next()?;
        head.matches("t").then(|| Name::of(["t"]).unwrap())
    }

    fn has_namespaces(&self) -> bool {
        false
    }

    fn as_routine_catalog(&self) -> Option<&dyn RoutineCatalog> {
        Some(self)
    }
}

fn binding<T: ?Sized>(name: &str, overloads: Vec<Arc<T>>) -> RoutineBinding<T> {
    RoutineBinding::new(Name::of([name]).unwrap(), overloads).unwrap()
}

impl RoutineCatalog for Db {
    fn resolve_functions(
        &self,
        _session: &Session,
        identifier: &Identifier,
    ) -> Vec<RoutineBinding<dyn FnOverload>> {
        let part = identifier.identifier();
        let f = |s: RoutineSignature| Arc::new(FixedFnOverload::new(s)) as Arc<dyn FnOverload>;
        if part.matches("twice") {
            vec![binding(
                "twice",
                vec![
                    Arc::new(
                        FixedFnOverload::new(sig("twice", vec![int()], int()))
                            .with_specific("twice_int"),
                    ) as Arc<dyn FnOverload>,
                    Arc::new(
                        FixedFnOverload::new(sig("twice", vec![bigint()], bigint()))
                            .with_specific("twice_bigint"),
                    ),
                ],
            )]
        } else if part.matches("both_kinds") {
            vec![binding(
                "both_kinds",
                vec![f(sig("both_kinds", vec![int()], int()))],
            )]
        } else if part.matches("dup") {
            vec![
                binding("dup", vec![f(sig("dup", vec![int()], int()))]),
                binding("dup", vec![f(sig("dup", vec![int()], int()))]),
            ]
        } else if part.matches("mixed") {
            // Many overloads, some of a parameter kind without a precedence (UNKNOWN), so that
            // ordering them for dispatch must still be a total order.
            let kinds = [
                bool_(),
                int(),
                PartiqlShape::Undefined,
                PartiqlShape::of(Static::Float64),
                PartiqlShape::Undefined,
                string(),
            ];
            let overloads = (0..60)
                .map(|i| {
                    Arc::new(
                        FixedFnOverload::new(sig("mixed", vec![kinds[i % 6].clone()], int()))
                            .with_specific(format!("mixed_{i}")),
                    ) as Arc<dyn FnOverload>
                })
                .collect();
            vec![binding("mixed", overloads)]
        } else if part.matches("tie") {
            // Two overloads of one kind: neither matches an INTEGER exactly, both by coercion.
            let dec = |p, s| PartiqlShape::of(Static::DecimalP(p, s));
            vec![binding(
                "tie",
                vec![
                    Arc::new(
                        FixedFnOverload::new(sig("tie", vec![dec(10, 2)], int()))
                            .with_specific("tie_first"),
                    ) as Arc<dyn FnOverload>,
                    Arc::new(
                        FixedFnOverload::new(sig("tie", vec![dec(38, 0)], int()))
                            .with_specific("tie_second"),
                    ),
                ],
            )]
        } else if part.matches("loose") {
            // A parameter declared with a type outside the typer's set (an unbounded INT).
            vec![binding(
                "loose",
                vec![f(sig("loose", vec![PartiqlShape::of(Static::Int)], int()))],
            )]
        } else if part.matches("ranked") {
            // Registered first: `(INT unbounded, BOOL)`, which is `(DYNAMIC, BOOL)` once
            // normalized; then `(DYNAMIC, INTEGER)`. Neither takes two DYNAMIC arguments exactly.
            vec![binding(
                "ranked",
                vec![
                    Arc::new(
                        FixedFnOverload::new(sig(
                            "ranked",
                            vec![PartiqlShape::of(Static::Int), bool_()],
                            int(),
                        ))
                        .with_specific("ranked_int_bool"),
                    ) as Arc<dyn FnOverload>,
                    Arc::new(
                        FixedFnOverload::new(sig(
                            "ranked",
                            vec![PartiqlShape::Dynamic, int()],
                            int(),
                        ))
                        .with_specific("ranked_dynamic_int"),
                    ),
                ],
            )]
        } else if part.matches("renamed") {
            // A catalog that answers with a routine of another name.
            vec![binding("other", vec![f(sig("other", vec![int()], int()))])]
        } else if part.matches("upper") {
            // Shadows the builtin of the same name: the current catalog is first on the path.
            vec![binding("upper", vec![f(sig("upper", vec![int()], int()))])]
        } else {
            vec![]
        }
    }

    fn resolve_aggregations(
        &self,
        _session: &Session,
        identifier: &Identifier,
    ) -> Vec<RoutineBinding<dyn AggOverload>> {
        if identifier.identifier().matches("both_kinds") {
            vec![binding(
                "both_kinds",
                vec![
                    Arc::new(FixedAggOverload::new(sig("both_kinds", vec![int()], int())))
                        as Arc<dyn AggOverload>,
                ],
            )]
        } else {
            vec![]
        }
    }
}

/// A catalog without routine resolution, whose functions are found by lower-case name.
#[derive(Debug)]
struct Plain;

impl TypedCatalog for Plain {
    fn name(&self) -> &str {
        "plain"
    }

    fn get_functions(&self, _session: &Session, name: &str) -> Vec<Arc<dyn FnOverload>> {
        if name == "shout" {
            vec![Arc::new(FixedFnOverload::new(sig(
                "shout",
                vec![string()],
                string(),
            )))]
        } else {
            vec![]
        }
    }
}

fn session() -> Session {
    Session::builder()
        .catalog("db")
        .catalogs([Arc::new(Db) as Arc<dyn TypedCatalog>, Arc::new(Plain)])
        .path(Path::of([Namespace::of(["db"]), Namespace::of(["plain"])]))
        .build()
        .unwrap()
}

/// The plan of `sql` and its problem codes; every plan holds the typed plan's invariants.
fn plan(sql: &str) -> (Plan, Vec<ProblemCode>) {
    let (p, problems) = plan_validated(sql);
    (p, codes(problems))
}

fn plan_unchecked(sql: &str) -> (Plan, Vec<ProblemCode>) {
    let (p, problems) = plan_with_messages(sql);
    (p, codes(problems))
}

/// Plans `sql`, which parses, with its problems' codes and messages; the plan is not validated.
fn plan_with_messages(sql: &str) -> (Plan, Vec<(ProblemCode, String)>) {
    let parsed = partiql_parser::Parser::default().parse(sql).expect(sql);
    let mut problems = Collector::default();
    let out = Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    let problems = problems
        .problems
        .iter()
        .map(|p| (p.code(), p.message().to_string()))
        .collect();
    (out.plan, problems)
}

/// As [`plan_with_messages`], with the plan validated.
fn plan_validated(sql: &str) -> (Plan, Vec<(ProblemCode, String)>) {
    let (p, problems) = plan_with_messages(sql);
    if let Err(v) = partiql_ir::validate(&p) {
        panic!("{sql}: {v:?}\n{}", p.dump());
    }
    (p, problems)
}

fn codes(problems: Vec<(ProblemCode, String)>) -> Vec<ProblemCode> {
    problems.into_iter().map(|(code, _)| code).collect()
}

fn root(plan: &Plan) -> &Rex {
    match plan.action() {
        partiql_ir::Action::Query { rex, .. } => rex,
        #[allow(unreachable_patterns)]
        _ => panic!("not a query"),
    }
}

/// The type of `sql`'s result, which plans without problems.
fn ty(sql: &str) -> PartiqlShape {
    let (p, problems) = plan(sql);
    assert!(problems.is_empty(), "{sql}: {problems:?}\n{}", p.dump());
    root(&p).ty().clone()
}

/// The name of the routine a call node calls, without the hidden prefix, and its arguments.
fn call(rex: &Rex) -> (String, &[Rex]) {
    match rex.op() {
        RexOp::Call { function, args, .. } => (
            function
                .name()
                .name()
                .trim_start_matches('\u{FDEF}')
                .to_string(),
            args,
        ),
        _ => panic!("not a call: {rex:?}"),
    }
}

/// The operand of a cast, or the node itself.
fn uncast(rex: &Rex) -> &Rex {
    match rex.op() {
        RexOp::Cast { operand, .. } => operand,
        _ => rex,
    }
}

/// The type a node casts to, if it is a cast.
fn cast_target(rex: &Rex) -> Option<&PartiqlShape> {
    match rex.op() {
        RexOp::Cast { target, .. } => Some(target),
        _ => None,
    }
}

#[test]
fn operators_are_calls_of_hidden_builtins() {
    for (sql, name) in [
        ("1 + 2", "plus"),
        ("1 - 2", "minus"),
        ("1 * 2", "times"),
        ("1 / 2", "divide"),
        ("'a' || 'b'", "concat"),
        ("1 & 2", "bitwise_and"),
        ("1 = 2", "eq"),
        ("1 < 2", "lt"),
        ("1 <= 2", "lte"),
        ("1 > 2", "gt"),
        ("1 >= 2", "gte"),
        ("TRUE AND FALSE", "and"),
        ("TRUE OR FALSE", "or"),
        ("NOT TRUE", "not"),
        ("-CAST(1 AS INT)", "neg"),
        ("+1", "pos"),
        ("'a' LIKE 'b'", "like"),
        ("'a' LIKE 'b' ESCAPE 'c'", "like_escape"),
        ("1 BETWEEN 0 AND 2", "between"),
        ("1 IN [1, 2]", "in_collection"),
        ("1 IS NULL", "is_null"),
        ("1 IS MISSING", "is_missing"),
        ("TRUE IS TRUE", "is_true"),
        ("TRUE IS FALSE", "is_false"),
        ("1 IS INT", "is_int"),
        ("1 IS INTEGER", "is_int32"),
        ("1 IS BIGINT", "is_int64"),
        ("1 IS STRUCT", "is_struct"),
        ("1 IS TIME", "is_time"),
        ("TRIM(' a ')", "trim"),
        ("TRIM('x' FROM 'xax')", "trim_chars"),
        ("TRIM(LEADING 'x' FROM 'xa')", "trim_leading_chars"),
        ("TRIM(TRAILING 'x' FROM 'ax')", "trim_trailing_chars"),
        ("POSITION('a' IN 'bab')", "position"),
        ("EXTRACT(YEAR FROM CURRENT_DATE)", "extract_year"),
        ("DATE_ADD(DAY, 1, CURRENT_DATE)", "date_add_day"),
        ("CURRENT_USER", "current_user"),
    ] {
        let (p, problems) = plan_unchecked(sql);
        assert!(
            matches!(root(&p).op(), RexOp::Call { .. }),
            "{sql}: {problems:?}\n{}",
            p.dump()
        );
        assert_eq!(call(root(&p)).0, name, "{sql}\n{}", p.dump());
    }
    // `%` and SUBSTRING are routines looked up by name; `<>` is NOT (a = b).
    assert_eq!(call(root(&plan("5 % 2").0)).0, "mod");
    assert_eq!(
        call(root(&plan("SUBSTRING('abc' FROM 2 FOR 1)").0)).0,
        "substring"
    );
    // (`not` is declared over DYNAMIC, so its argument is cast to it.)
    let (p, _) = plan("1 <> 2");
    let (not, args) = call(root(&p));
    assert_eq!(not, "not");
    assert_eq!(call(uncast(&args[0])).0, "eq");
    // A type test with no builtin, as in the reference typing results.
    assert_eq!(
        plan("1 IS TIME WITH TIME ZONE").1,
        [ProblemCode::FunctionNotFound]
    );
    // IS NOT is NOT over the test.
    let (p, _) = plan("1 IS NOT NULL");
    let (not, args) = call(root(&p));
    assert_eq!(
        (not.as_str(), call(uncast(&args[0])).0.as_str()),
        ("not", "is_null")
    );
}

#[test]
fn a_minus_sign_before_a_number_is_part_of_the_literal() {
    let (p, problems) = plan("-5");
    assert!(problems.is_empty());
    assert!(matches!(root(&p).op(), RexOp::Lit { .. }), "{}", p.dump());
    assert_eq!(root(&p).ty(), &int());
    // Before any other expression, it is `neg`.
    assert_eq!(call(root(&plan("-CAST(5 AS INT)").0)).0, "neg");
}

#[test]
fn an_exact_match_takes_the_arguments_as_they_are() {
    let (p, problems) = plan("1 >= 2");
    assert!(problems.is_empty());
    let (_, args) = call(root(&p));
    assert!(
        args.iter().all(|a| cast_target(a).is_none()),
        "{}",
        p.dump()
    );
    assert_eq!(root(&p).ty(), &bool_());
}

#[test]
fn coercions_are_explicit_casts_to_the_parameter_types() {
    // `eq` is declared over DYNAMIC: both arguments are cast to it.
    let (p, _) = plan("1 = 'a'");
    let (_, args) = call(root(&p));
    assert!(args
        .iter()
        .all(|a| cast_target(a) == Some(&PartiqlShape::Dynamic)));
    // `INTEGER + BIGINT` is `BIGINT + BIGINT`: only the INTEGER is cast.
    let (p, _) = plan("1 + CAST(2 AS BIGINT)");
    let (_, args) = call(root(&p));
    assert_eq!(cast_target(&args[0]), Some(&bigint()));
    assert_eq!(args[1].ty(), &bigint());
    assert_eq!(root(&p).ty(), &bigint());
    // An absent argument is passed as it is.
    let (p, _) = plan("NULL IS NULL");
    assert!(cast_target(&call(root(&p)).1[0]).is_none());
}

#[test]
fn the_best_match_has_the_most_exact_arguments_then_the_highest_precedence() {
    // twice(INT) and twice(BIGINT): an INTEGER argument matches the first exactly.
    let (p, _) = plan("twice(1)");
    let RexOp::Call { function, .. } = root(&p).op() else {
        panic!()
    };
    assert_eq!(function.specific(), "twice_int");
    // A SMALLINT matches neither exactly; both take it by coercion, so the one of higher
    // precedence wins.
    let (p, _) = plan("twice(CAST(1 AS SMALLINT))");
    let RexOp::Call { function, args, .. } = root(&p).op() else {
        panic!()
    };
    assert_eq!(function.specific(), "twice_bigint");
    assert_eq!(cast_target(&args[0]), Some(&bigint()));
}

#[test]
fn a_dynamic_argument_is_dispatched_over_every_overload_in_precedence_order() {
    let (p, problems) = plan("SELECT VALUE twice(r.x) FROM t AS r");
    assert!(problems.is_empty());
    assert!(matches!(root(&p).op(), RexOp::Select { .. }));
    let dump = p.dump();
    assert!(dump.contains("Dispatch"), "{dump}");
    let mut dispatch = None;
    struct Find<'a>(&'a mut Option<Vec<String>>);
    impl partiql_ir::Visitor for Find<'_> {
        fn visit_rex(&mut self, rex: &Rex) {
            if let RexOp::Dispatch { functions, .. } = rex.op() {
                *self.0 = Some(functions.iter().map(|f| f.specific().to_string()).collect());
                assert_eq!(rex.ty(), &PartiqlShape::Dynamic);
            }
            partiql_ir::visit::walk_rex(self, rex);
        }
    }
    partiql_ir::Visitor::visit_plan(&mut Find(&mut dispatch), &p);
    assert_eq!(dispatch.unwrap(), ["twice_int", "twice_bigint"]);
    // The builtins too: `abs` over DYNAMIC has one candidate per number and interval kind.
    let (p, _) = plan("SELECT VALUE abs(r.x) FROM t AS r");
    let mut dispatch = None;
    partiql_ir::Visitor::visit_plan(&mut Find(&mut dispatch), &p);
    assert_eq!(dispatch.unwrap().len(), 10);
}

#[test]
fn routines_are_looked_up_along_the_path() {
    // The current catalog comes first and shadows the builtin `upper`.
    assert_eq!(ty("upper(1)"), int());
    // A catalog without routine resolution is asked by lower-case name.
    let (p, problems) = plan("SHOUT('a')");
    assert!(problems.is_empty());
    let RexOp::Call { function, .. } = root(&p).op() else {
        panic!()
    };
    assert_eq!(function.name().catalog(), "plain");
    // The builtins come last.
    let (p, _) = plan("lower('A')");
    let RexOp::Call { function, .. } = root(&p).op() else {
        panic!()
    };
    assert_eq!(function.name().catalog(), "$system");
}

#[test]
fn call_failures_are_reported_and_planned_as_errors() {
    for (sql, code) in [
        ("no_such_fn(1)", ProblemCode::FunctionNotFound),
        // A name only operators may use.
        ("\"\u{FDEF}plus\"(1, 2)", ProblemCode::FunctionNotFound),
        ("twice(1, 2)", ProblemCode::FunctionNotFound),
        ("1 & 'x'", ProblemCode::FunctionTypeMismatch),
        ("twice('x')", ProblemCode::FunctionTypeMismatch),
        ("both_kinds(1)", ProblemCode::FunctionAmbiguous),
        ("dup(1)", ProblemCode::FunctionAmbiguous),
    ] {
        let (p, problems) = plan(sql);
        assert_eq!(problems, [code], "{sql}");
        assert!(matches!(root(&p).op(), RexOp::Error { .. }), "{sql}");
    }
}

#[test]
fn an_argument_that_is_always_missing_is_reported() {
    let (p, problems) = plan("MISSING IS BOOL");
    assert_eq!(problems, [ProblemCode::AlwaysMissing]);
    assert!(matches!(root(&p).op(), RexOp::Call { .. }));
    // Not for a routine that sees MISSING itself.
    let (_, problems) = plan("MISSING IS NULL");
    assert!(problems.is_empty(), "{problems:?}");
    // A failed argument is always missing too.
    let (_, problems) = plan("nope IS BOOL");
    assert_eq!(
        problems,
        [ProblemCode::VarRefNotFound, ProblemCode::AlwaysMissing]
    );
    // So is a variable bound to one when it is ranged over as itself.
    let (_, problems) = plan("SELECT VALUE v IS BOOL FROM nope AS v");
    assert_eq!(
        problems,
        [ProblemCode::VarRefNotFound, ProblemCode::AlwaysMissing]
    );
    // Not once cast: `eq` casts its arguments to DYNAMIC.
    let (_, problems) = plan("MISSING = 1");
    assert!(problems.is_empty(), "{problems:?}");
    // NULL is not.
    let (_, problems) = plan("NULL IS BOOL");
    assert!(problems.is_empty());
}

/// A value read from a row field typed as always MISSING is always MISSING too, as the reference
/// typing results record (`tpc_ds/query59` and `query80`): the field of a FROM source, a
/// subquery's column, a WITH element's field.
#[test]
fn a_value_read_from_a_field_that_is_always_missing_is_reported() {
    let am = [ProblemCode::AlwaysMissing];
    for sql in [
        // A field of a subquery's row, by its binding or unqualified.
        "SELECT VALUE q.a IS BOOL FROM (SELECT MISSING AS a FROM <<1>>) AS q",
        "SELECT VALUE a IS BOOL FROM (SELECT MISSING AS a FROM <<1>>) AS q",
        // Through a join, a filter, an order and a limit.
        "SELECT VALUE q.a IS BOOL FROM <<1>> AS x, (SELECT MISSING AS a FROM <<1>>) AS q \
         WHERE TRUE ORDER BY 1 LIMIT 1",
        // A WITH element's field.
        "WITH w AS (SELECT MISSING AS a FROM <<1>>) SELECT VALUE v.a IS BOOL FROM w AS v",
        // A SELECT VALUE of a row.
        "SELECT VALUE q.a IS BOOL FROM (SELECT VALUE {'a': MISSING} FROM <<1>>) AS q",
        // A struct constructor's field, and a nested one.
        "{'a': MISSING}.a IS BOOL",
        "{'a': {'b': MISSING}}.a.b IS BOOL",
        "{'a': MISSING}['a'] IS BOOL",
        // The column of a scalar subquery.
        "(SELECT MISSING AS a FROM <<1>>) IS BOOL",
        // The element of an array read by its index.
        "(SELECT VALUE MISSING FROM <<1>> AS x ORDER BY x)[0] IS BOOL",
        // A field of a collection constructor's element (the element itself is not marked).
        "SELECT VALUE v.a IS BOOL FROM <<{'a': MISSING}>> AS v",
        // A `SELECT *` over such a field.
        "SELECT VALUE q.a IS BOOL FROM (SELECT * FROM (SELECT MISSING AS a FROM <<1>>) AS r) AS q",
        // A GROUP BY key keeps its marks.
        "SELECT VALUE q.k IS BOOL FROM (SELECT k FROM <<1>> AS x GROUP BY MISSING AS k) AS q",
        // Next to an aggregation call, whose binding comes first.
        "SELECT VALUE q.k IS BOOL \
         FROM (SELECT COUNT(*) AS c, k FROM <<1>> AS x GROUP BY MISSING AS k) AS q",
        // A field kept by an EXCLUDE of another one.
        "SELECT VALUE q.a IS BOOL \
         FROM (SELECT * EXCLUDE r.b FROM (SELECT MISSING AS a, 1 AS b FROM <<1>>) AS r) AS q",
    ] {
        let (_, problems) = plan(sql);
        assert_eq!(problems, am, "{sql}");
    }
    // A scalar subquery of several columns is typed as its first column, which keeps its mark.
    let (_, problems) = plan("(SELECT MISSING AS a, 1 AS b FROM <<1>>) IS BOOL");
    assert_eq!(
        problems,
        [
            ProblemCode::DegreeViolationScalarSubquery,
            ProblemCode::AlwaysMissing
        ]
    );
    // A failed projection is always missing too.
    let (_, problems) = plan("SELECT VALUE q.a IS BOOL FROM (SELECT nope AS a FROM <<1>>) AS q");
    assert_eq!(
        problems,
        [ProblemCode::VarRefNotFound, ProblemCode::AlwaysMissing]
    );
    for sql in [
        // A field of another type, or of a row whose matching fields differ in type.
        "SELECT VALUE q.b + 1 FROM (SELECT MISSING AS a, 1 AS b FROM <<1>>) AS q",
        "SELECT VALUE q.a IS BOOL FROM (SELECT MISSING AS a, 1 AS \"A\" FROM <<1>>) AS q",
        // A value read from a collection's element, or a cast one.
        "SELECT VALUE v IS BOOL FROM <<MISSING>> AS v",
        "SELECT VALUE CAST(q.a AS INT) + 1 FROM (SELECT MISSING AS a FROM <<1>>) AS q",
        // A struct whose keys are not all literals is not a row.
        "SELECT VALUE {'a': MISSING, x: 1}.a IS BOOL FROM <<'k'>> AS x",
        // An aggregation call's result, alone or next to an always-MISSING group key.
        "SELECT VALUE q.c + 1 FROM (SELECT COUNT(MISSING) AS c FROM <<1>>) AS q",
        "SELECT VALUE q.c + 1 \
         FROM (SELECT COUNT(*) AS c, k FROM <<1>> AS x GROUP BY MISSING AS k) AS q",
        // The field after an excluded always-MISSING one (a call that would report it).
        "SELECT VALUE q.b + 1 \
         FROM (SELECT * EXCLUDE r.a FROM (SELECT MISSING AS a, 1 AS b FROM <<1>>) AS r) AS q",
        "SELECT VALUE q.b + 1 \
         FROM (SELECT VALUE r EXCLUDE r.a FROM (SELECT MISSING AS a, 1 AS b FROM <<1>>) AS r) AS q",
        // A field of a collection collapsed from rows of several types.
        "SELECT VALUE v.a IS BOOL FROM <<{'a': MISSING}, {'a': 1}>> AS v",
    ] {
        let (_, problems) = plan(sql);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
    }
}

#[test]
fn case_coalesce_nullif_and_unpivot_keep_the_marks_of_their_one_type() {
    let am = [ProblemCode::AlwaysMissing];
    for sql in [
        // A result of the one type of its values is the first of them.
        "COALESCE({'a': MISSING}).a IS BOOL",
        "COALESCE({'a': MISSING}, {'a': MISSING}).a IS BOOL",
        "(CASE WHEN 1 = 1 THEN {'a': MISSING} ELSE {'a': MISSING} END).a IS BOOL",
        "NULLIF({'a': MISSING}, {'a': 1}).a IS BOOL",
        "SELECT VALUE COALESCE(q.a) IS BOOL FROM (SELECT MISSING AS a FROM <<1>>) AS q",
        // Even when another value of that type may be taken instead, so that the value at run
        // time can be NULL: the reference typer types the result as the first value, its flag
        // included. No typing record has this shape; it is kept for parity with that typer.
        "SELECT VALUE COALESCE(q.a, q.b) IS BOOL \
         FROM (SELECT MISSING AS a, NULL AS b FROM <<1>>) AS q",
        "SELECT VALUE (CASE WHEN x = 1 THEN q.a ELSE q.b END) IS BOOL \
         FROM <<1>> AS x, (SELECT MISSING AS a, NULL AS b FROM <<1>>) AS q",
        // A CASE that is its first branch is that value.
        "(CASE WHEN TRUE THEN {'a': MISSING} ELSE 1 END).a IS BOOL",
        // UNPIVOT's value, when the fields share one type.
        "SELECT VALUE v IS BOOL FROM UNPIVOT {'a': MISSING} AS v AT k",
    ] {
        let (_, problems) = plan(sql);
        assert_eq!(problems, am, "{sql}");
    }
    for sql in [
        // Values of different types.
        "COALESCE({'a': MISSING}, {'a': 1}).a IS BOOL",
        "SELECT VALUE v IS BOOL FROM UNPIVOT {'a': MISSING, 'b': 1} AS v AT k",
        // An absent literal retyped to the result is of that type.
        "(CASE WHEN TRUE THEN MISSING ELSE 1 END) IS BOOL",
    ] {
        let (_, problems) = plan(sql);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
    }
}

#[test]
fn casts_follow_the_cast_table() {
    assert_eq!(ty("CAST(1 AS STRING)"), string());
    assert_eq!(ty("CAST('1' AS INT)"), int());
    assert_eq!(ty("CAST(1 AS INT8)"), bigint());
    assert_eq!(
        ty("CAST(1 AS DECIMAL(5, 2))"),
        PartiqlShape::of(Static::DecimalP(5, 2))
    );
    assert_eq!(
        ty("CAST(1 AS VARCHAR(3))"),
        PartiqlShape::of(Static::StringVarying(3))
    );
    assert_eq!(
        ty("CAST('12:00' AS TIME(3) WITH TIME ZONE)"),
        PartiqlShape::of(Static::TimeTz(3))
    );
    assert_eq!(ty("CAST(<<1>> AS LIST)").kind(), Some(ShapeKind::Array));
    // No cast exists from a bag to a number.
    let (p, problems) = plan("CAST(<<1>> AS INT)");
    assert_eq!(problems, [ProblemCode::UndefinedCast]);
    assert!(matches!(root(&p).op(), RexOp::Error { .. }));
}

#[test]
fn unwritten_type_parameters_take_defaults_marked_unspecified() {
    for (sql, want) in [
        ("CAST(1 AS DECIMAL)", Static::DecimalP(38, 0)),
        ("CAST(1 AS DECIMAL(5))", Static::DecimalP(5, 0)),
        ("CAST(1 AS NUMERIC)", Static::DecimalP(38, 0)),
        ("CAST('a' AS CHAR)", Static::StringFixed(1)),
        ("CAST('a' AS VARCHAR)", Static::StringVarying(1)),
        ("CAST('a' AS TIMESTAMP)", Static::Timestamp(6)),
        ("CAST('a' AS TIME)", Static::Time(0)),
    ] {
        let t = ty(sql);
        assert_eq!(t, PartiqlShape::of(want), "{sql}");
        let PartiqlShape::Static(st) = &t else {
            panic!()
        };
        assert!(!st.params().is_default(), "{sql}: {:?}", st.params());
    }
    // A written parameter is not marked.
    let PartiqlShape::Static(st) = ty("CAST(1 AS DECIMAL(38, 0))") else {
        panic!()
    };
    assert!(st.params().is_default());
}

/// A character string length of 0 parses and is an invalid type, in a `CAST` target, after `IS`
/// and in a `MAP` key or value type, with the operand still planned; a call with a type argument
/// is not planned yet and reports not implemented.
#[test]
fn a_zero_character_string_length_is_an_invalid_type() {
    for (sql, message) in [
        (
            "CAST(5 AS VARCHAR(0))",
            "the length of VARCHAR must be from 1 to 2147483647",
        ),
        (
            "CAST(5 AS CHAR VARYING(0))",
            "the length of VARCHAR must be from 1 to 2147483647",
        ),
        (
            "CAST(5 AS CHAR(0))",
            "the length of CHAR must be from 1 to 2147483647",
        ),
        (
            "5 IS VARCHAR(0)",
            "the length of VARCHAR must be from 1 to 2147483647",
        ),
        (
            "5 IS NOT CHAR(0)",
            "the length of CHAR must be from 1 to 2147483647",
        ),
    ] {
        let problems = plan_messages(sql);
        assert_eq!(
            problems.first(),
            Some(&(ProblemCode::InvalidType, message.to_string())),
            "{sql}: {problems:?}"
        );
    }
    // in a MAP key or value type too, as an invalid interval qualifier is
    for (sql, message) in [
        (
            "5 IS MAP<VARCHAR(0), INT>",
            "the length of VARCHAR must be from 1 to 2147483647",
        ),
        (
            "CAST(5 AS MAP<STRING, MAP<CHAR(0), INT>>)",
            "the length of CHAR must be from 1 to 2147483647",
        ),
    ] {
        let problems = plan_messages(sql);
        assert_eq!(
            problems.first(),
            Some(&(ProblemCode::InvalidType, message.to_string())),
            "{sql}: {problems:?}"
        );
    }
    // a call with a type argument is not planned yet, so a 0 there is reported with it as not
    // implemented (pinned until such calls are planned)
    for sql in [
        "CAN_CAST(5 AS VARCHAR(0))",
        "CAN_LOSSLESS_CAST(5 AS CHAR(0))",
        "TRY_CAST(5 AS VARCHAR(0))",
        "f(t: CHARACTER(0))",
    ] {
        let codes: Vec<_> = plan_messages(sql).into_iter().map(|(c, _)| c).collect();
        assert_eq!(codes, [ProblemCode::NotImplemented], "{sql}");
    }
    let codes: Vec<_> = plan_messages("no_such_fn(1) IS VARCHAR(0)")
        .into_iter()
        .map(|(c, _)| c)
        .collect();
    assert_eq!(
        codes,
        [ProblemCode::InvalidType, ProblemCode::FunctionNotFound]
    );
}

/// A syntax tree built by hand (or deserialized) can hold a length past 2147483647, which the
/// parser never builds; after `IS` it is the same invalid type as a length of 0, as in a `CAST`
/// target.
#[test]
fn a_hand_built_character_string_length_past_the_largest_is_an_invalid_type() {
    use partiql_ast::ast;
    for (sql, n, message) in [
        (
            "5 IS VARCHAR(1)",
            2_147_483_648u32,
            "the length of VARCHAR must be from 1 to 2147483647",
        ),
        (
            "5 IS NOT CHAR(1)",
            u32::MAX,
            "the length of CHAR must be from 1 to 2147483647",
        ),
        (
            "CAST(5 AS VARCHAR(1))",
            2_147_483_648u32,
            "the length of VARCHAR must be from 1 to 2147483647",
        ),
    ] {
        let mut parsed = partiql_parser::Parser::default().parse(sql).unwrap();
        let ast::Statement::Query(q) = &mut parsed.statements[0].node else {
            panic!("not a query")
        };
        let ast::QuerySet::Expr(e) = &mut q.query.node.set.node else {
            panic!("not an expression")
        };
        let ty = match &mut **e {
            ast::Expr::IsType(is) => &mut is.node.ty,
            ast::Expr::Call(c) => match &mut c.node.args[1].node {
                ast::CallArg::NamedType(t) => &mut t.ty,
                other => panic!("not a type argument: {other:?}"),
            },
            other => panic!("not IS or CAST: {other:?}"),
        };
        *ty = match ty {
            ast::Type::CharacterType(_) => ast::Type::CharacterType(Some(n)),
            _ => ast::Type::CharacterVaryingType(Some(n)),
        };
        let mut problems = Collector::default();
        Planner::default()
            .plan_statement(&session(), &parsed.statements[0].node, &mut problems)
            .unwrap();
        let first = problems
            .problems
            .first()
            .map(|p| (p.code(), p.message().to_string()));
        assert_eq!(
            first,
            Some((ProblemCode::InvalidType, message.to_string())),
            "{sql} with {n}"
        );
    }
    // in a MAP key type too, through the type walk; and the largest length is no invalid type
    for (n, invalid) in [(2_147_483_648u32, true), (2_147_483_647u32, false)] {
        for sql in ["5 IS MAP<VARCHAR(1), INT>", "5 IS VARCHAR(1)"] {
            let mut parsed = partiql_parser::Parser::default().parse(sql).unwrap();
            let ast::Statement::Query(q) = &mut parsed.statements[0].node else {
                panic!("not a query")
            };
            let ast::QuerySet::Expr(e) = &mut q.query.node.set.node else {
                panic!("not an expression")
            };
            let ast::Expr::IsType(is) = &mut **e else {
                panic!("not IS: {e:?}")
            };
            match &mut is.node.ty {
                ast::Type::MapType(k, _) => **k = ast::Type::CharacterVaryingType(Some(n)),
                ty => *ty = ast::Type::CharacterVaryingType(Some(n)),
            }
            let mut problems = Collector::default();
            Planner::default()
                .plan_statement(&session(), &parsed.statements[0].node, &mut problems)
                .unwrap();
            let has_invalid = problems
                .problems
                .iter()
                .any(|p| p.code() == ProblemCode::InvalidType);
            assert_eq!(has_invalid, invalid, "{sql} with {n}");
        }
    }
}

#[test]
fn type_parameters_out_of_range_are_reported() {
    for sql in [
        "CAST(1 AS DECIMAL(2, 3))",
        "CAST(1 AS DECIMAL(0))",
        "CAST(1 AS DECIMAL(39))",
        "CAST('a' AS TIMESTAMP(10))",
        "CAST(1 AS INT(3))",
    ] {
        let (p, problems) = plan(sql);
        assert_eq!(problems, [ProblemCode::InvalidType], "{sql}");
        assert!(matches!(root(&p).op(), RexOp::Error { .. }), "{sql}");
    }
}

#[test]
fn case_is_typed_by_the_supertype_of_its_results() {
    // One type.
    assert_eq!(ty("CASE WHEN TRUE = FALSE THEN 1 ELSE 2 END"), int());
    // Numbers widen.
    assert_eq!(
        ty("CASE WHEN TRUE = FALSE THEN 1 ELSE CAST(2 AS BIGINT) END"),
        bigint()
    );
    // Decimals: the largest precision and the largest scale.
    assert_eq!(
        ty("SELECT VALUE CASE WHEN r.a = 1 THEN r.d ELSE CAST(1 AS DECIMAL(3, 1)) END FROM t AS r"),
        bag(PartiqlShape::of(Static::DecimalP(5, 2)))
    );
    // Text: VARCHAR over CHAR, of the largest length; STRING over both.
    assert_eq!(
        ty("SELECT VALUE CASE WHEN r.a = 1 THEN r.s ELSE r.c END FROM t AS r"),
        bag(PartiqlShape::of(Static::StringVarying(3)))
    );
    assert_eq!(
        ty("SELECT VALUE CASE WHEN r.a = 1 THEN r.s ELSE r.b END FROM t AS r"),
        bag(string())
    );
    // No supertype: DYNAMIC.
    assert_eq!(
        ty("CASE WHEN TRUE = FALSE THEN 1 ELSE 'a' END"),
        PartiqlShape::Dynamic
    );
    // A DYNAMIC result: DYNAMIC.
    assert_eq!(
        ty("SELECT VALUE CASE WHEN r.a = 1 THEN r.x ELSE 1 END FROM t AS r"),
        bag(PartiqlShape::Dynamic)
    );
}

#[test]
fn absent_results_take_the_case_type() {
    // NULL and MISSING literals do not take part, and are retyped to the result.
    let (p, _) = plan("CASE WHEN TRUE = FALSE THEN 1 ELSE NULL END");
    assert_eq!(root(&p).ty(), &int());
    let RexOp::Case { default, .. } = root(&p).op() else {
        panic!("{}", p.dump())
    };
    assert_eq!(default.as_ref().unwrap().ty(), &int());
    // Only absent results: DYNAMIC, and they keep their type.
    assert_eq!(
        ty("CASE WHEN TRUE = FALSE THEN NULL ELSE MISSING END"),
        PartiqlShape::Dynamic
    );
    // The implicit ELSE is a NULL typed DYNAMIC, unless retyped.
    let (p, _) = plan("CASE WHEN TRUE = FALSE THEN {'a': 1} END");
    let RexOp::Case { default, .. } = root(&p).op() else {
        panic!()
    };
    assert_eq!(default.as_ref().unwrap().ty(), &PartiqlShape::Dynamic);
    assert_eq!(root(&p).ty(), &row(&[("a", int())]));
}

#[test]
fn case_drops_branches_that_cannot_be_taken_and_stops_at_a_true_one() {
    // A condition that cannot be a boolean drops its branch.
    let (p, _) = plan("CASE WHEN 1 THEN 'a' WHEN TRUE = FALSE THEN 2 ELSE 3 END");
    let RexOp::Case { branches, .. } = root(&p).op() else {
        panic!("{}", p.dump())
    };
    assert_eq!(branches.len(), 1);
    assert_eq!(root(&p).ty(), &int());
    // A first branch whose condition is TRUE is the whole CASE.
    let (p, _) = plan("CASE WHEN TRUE THEN 'a' ELSE 3 END");
    assert!(matches!(root(&p).op(), RexOp::Lit { .. }), "{}", p.dump());
    // No branch left: the default.
    let (p, _) = plan("CASE WHEN 1 THEN 'a' ELSE 3 END");
    assert!(matches!(root(&p).op(), RexOp::Lit { .. }), "{}", p.dump());
    assert_eq!(root(&p).ty(), &int());
}

#[test]
fn a_simple_case_compares_its_operand_with_each_value() {
    let (p, problems) = plan("CASE 1 WHEN 1 THEN 'a' WHEN 2 THEN 'b' END");
    assert!(problems.is_empty());
    let RexOp::Case { branches, .. } = root(&p).op() else {
        panic!()
    };
    for b in branches {
        assert_eq!(call(b.condition()).0, "eq");
    }
    // The operand's problems are reported once per branch.
    let (_, problems) = plan("CASE nope WHEN 1 THEN 'a' WHEN 2 THEN 'b' END");
    assert_eq!(problems, [ProblemCode::VarRefNotFound; 2]);
}

#[test]
fn coalesce_and_nullif() {
    assert_eq!(ty("COALESCE(1)"), int());
    assert_eq!(ty("COALESCE(NULL, 1, MISSING)"), int());
    assert_eq!(
        ty("COALESCE(1, 1.23)"),
        PartiqlShape::of(Static::DecimalP(12, 2))
    );
    assert_eq!(ty("COALESCE(1, 'a')"), PartiqlShape::Dynamic);
    // NULLIF is typed by its first argument.
    assert_eq!(ty("NULLIF(1, 'a')"), int());
    assert_eq!(ty("NULLIF(NULL, 1)"), PartiqlShape::Dynamic);
}

#[test]
fn a_star_over_a_value_that_is_not_a_row_tests_it() {
    // `x.*` over a DYNAMIC value: CASE WHEN x IS STRUCT THEN x ELSE {'_1': x} END.
    let (p, problems) = plan("SELECT r.x.* FROM t AS r");
    assert!(problems.is_empty(), "{problems:?}");
    let dump = p.dump();
    assert!(dump.contains("is_struct"), "{dump}");
    assert!(dump.contains("\"_1\""), "{dump}");
    // The generated name counts the item's position in the list.
    let (p, _) = plan("SELECT r.a, r.x.* FROM t AS r");
    assert!(p.dump().contains("\"_2\""), "{}", p.dump());
}

#[test]
fn nested_simple_cases_stay_within_the_plan_size_limit() {
    // Each level compares its operand (the level below) once per branch, so the typed plan
    // grows exponentially with the depth: the budget stops it.
    let mut sql = "1".to_string();
    for _ in 0..20 {
        sql = format!("CASE {sql} WHEN 1 THEN 1 WHEN 2 THEN 2 WHEN 3 THEN 3 WHEN 4 THEN 4 END");
    }
    let started = std::time::Instant::now();
    let (_, problems) = plan_unchecked(&sql);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{problems:?}"
    );
    assert!(started.elapsed().as_secs() < 30);
}

#[test]
fn copies_of_star_operands_stay_within_the_plan_size_limit() {
    // A star over a value that is not a row reads its operand three times (`CASE WHEN x IS
    // STRUCT THEN x ELSE {'_n': x} END`). The two copies are charged to the plan size, which
    // stops many stars over a large operand. (In this part of the planner a star operand cannot
    // hold another star item: a SELECT list in an expression is a subquery, not planned yet.)
    let operand = format!("[{}]", vec!["1"; 2000].join(", "));
    let items = vec![format!("{operand}.*"); 300].join(", ");
    let started = std::time::Instant::now();
    let (_, problems) = plan_unchecked(&format!("SELECT {items} FROM t AS x"));
    assert!(started.elapsed().as_secs() < 60);
    assert!(
        problems.contains(&ProblemCode::LimitExceeded),
        "{problems:?}"
    );
}

#[test]
fn deeply_nested_calls_are_reported() {
    let sql = format!("{}1{}", "abs(".repeat(200), ")".repeat(200));
    let (_, problems) = plan_unchecked(&sql);
    assert_eq!(problems, [ProblemCode::NestingTooDeep]);
}

#[test]
fn dispatch_orders_overloads_whose_kinds_have_no_precedence() {
    // Kinds without a precedence sort after every other kind, in registration order.
    let (p, problems) = plan("SELECT VALUE mixed(r.x) FROM t AS r");
    assert!(problems.is_empty(), "{problems:?}");
    let mut order = None;
    struct Find<'a>(&'a mut Option<Vec<String>>);
    impl partiql_ir::Visitor for Find<'_> {
        fn visit_rex(&mut self, rex: &Rex) {
            if let RexOp::Dispatch { functions, .. } = rex.op() {
                *self.0 = Some(functions.iter().map(|f| f.specific().to_string()).collect());
            }
            partiql_ir::visit::walk_rex(self, rex);
        }
    }
    partiql_ir::Visitor::visit_plan(&mut Find(&mut order), &p);
    // Overload `i` has the parameter kind `i % 6`: BOOL, INTEGER, UNKNOWN, DOUBLE, UNKNOWN,
    // STRING; by precedence BOOL, INTEGER, DOUBLE, STRING, then the UNKNOWN ones.
    let want: Vec<String> = [0, 1, 3, 5, 2]
        .iter()
        .flat_map(|k| {
            (0..60)
                .filter(move |i| i % 6 == *k || (*k == 2 && i % 6 == 4))
                .map(|i| format!("mixed_{i}"))
        })
        .collect();
    assert_eq!(order.expect("a dispatch"), want);
}

#[test]
fn a_binding_of_another_name_is_not_the_routine_called() {
    let (_, problems) = plan("renamed(1)");
    assert_eq!(problems, [ProblemCode::FunctionNotFound]);
}

#[test]
fn nested_simple_cases_repeat_problems_up_to_the_limit() {
    // Each level types its operand once per WHEN, repeating the operand's problems.
    let mut sql = "nope".to_string();
    for _ in 0..12 {
        sql = format!("CASE {sql} WHEN 1 THEN 1 WHEN 2 THEN 2 WHEN 3 THEN 3 WHEN 4 THEN 4 END");
    }
    let (_, problems) = plan_unchecked(&sql);
    assert!(
        problems.len() <= partiql_irgen::MAX_PROBLEMS + 1,
        "{} problems",
        problems.len()
    );
    assert_eq!(
        problems
            .iter()
            .filter(|c| **c == ProblemCode::LimitExceeded)
            .count(),
        1
    );
}

#[test]
fn overloads_of_equal_precedence_resolve_to_the_first_registered() {
    let (p, _) = plan("tie(1)");
    let RexOp::Call { function, .. } = root(&p).op() else {
        panic!("{}", p.dump())
    };
    assert_eq!(function.specific(), "tie_first");
}

#[test]
fn a_cast_to_a_bad_type_still_reports_its_operand() {
    let (p, problems) = plan("CAST(nope AS DECIMAL(0))");
    assert_eq!(
        problems,
        [ProblemCode::InvalidType, ProblemCode::VarRefNotFound]
    );
    assert!(matches!(root(&p).op(), RexOp::Error { .. }));
    let (_, problems) = plan("CAST(nope AS SYMBOL)");
    assert_eq!(
        problems,
        [ProblemCode::NotImplemented, ProblemCode::VarRefNotFound]
    );
}

#[test]
fn a_star_over_a_scalar_is_a_dynamic_spread() {
    // As in the reference typing results: the CASE over `1` and `{'_1': 1}` has no supertype.
    let (p, problems) = plan("SELECT * FROM <<1>> AS x");
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(root(&p).ty(), &bag(PartiqlShape::Dynamic), "{}", p.dump());
}

#[test]
fn a_parameter_outside_the_type_set_takes_any_argument() {
    // Declared `INT` (unbounded) is DYNAMIC once normalized: the argument is coerced to it.
    let (p, problems) = plan("loose(1)");
    assert!(problems.is_empty(), "{problems:?}\n{}", p.dump());
    let (_, args) = call(root(&p));
    assert_eq!(cast_target(&args[0]), Some(&PartiqlShape::Dynamic));
}

#[test]
fn a_failed_cast_in_a_path_step_adds_no_problem_of_its_own() {
    let (_, problems) = plan("[1, 2][CAST(1 AS DECIMAL(0))]");
    assert_eq!(problems, [ProblemCode::InvalidType]);
}

#[test]
fn is_char_without_a_length_passes_null() {
    let (p, problems) = plan("'a' IS CHAR");
    assert!(problems.is_empty(), "{problems:?}");
    let (name, args) = call(root(&p));
    assert_eq!(name, "is_char");
    assert_eq!(args.len(), 2);
}

#[test]
fn dispatch_ranks_overloads_by_their_normalized_parameter_types() {
    // An unbounded INT parameter ranks as the DYNAMIC it is planned as: the first parameters
    // tie, and BOOL ranks before INTEGER.
    let (p, problems) = plan("SELECT VALUE ranked(r.x, r.x) FROM t AS r");
    assert!(problems.is_empty(), "{problems:?}");
    let mut order = None;
    struct Find<'a>(&'a mut Option<Vec<String>>);
    impl partiql_ir::Visitor for Find<'_> {
        fn visit_rex(&mut self, rex: &Rex) {
            if let RexOp::Dispatch { functions, .. } = rex.op() {
                *self.0 = Some(functions.iter().map(|f| f.specific().to_string()).collect());
            }
            partiql_ir::visit::walk_rex(self, rex);
        }
    }
    partiql_ir::Visitor::visit_plan(&mut Find(&mut order), &p);
    assert_eq!(
        order.expect("a dispatch"),
        ["ranked_int_bool", "ranked_dynamic_int"]
    );
}

#[test]
fn an_ambiguous_name_lists_each_candidate_once() {
    // `dup` has two bindings of one name in one catalog: one candidate in the message.
    let parsed = partiql_parser::Parser::default().parse("dup(1)").unwrap();
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    let message = problems.problems[0].message();
    assert_eq!(message.matches("\"db\".\"dup\"").count(), 1, "{message}");
}

#[test]
fn problems_found_while_converting_stop_at_the_limit_too() {
    let items = vec!["CAST(1 AS DECIMAL(0))"; partiql_irgen::MAX_PROBLEMS + 50].join(", ");
    let (_, problems) = plan_unchecked(&format!("[{items}]"));
    assert!(
        problems.len() <= partiql_irgen::MAX_PROBLEMS + 1,
        "{} problems",
        problems.len()
    );
    assert_eq!(
        problems
            .iter()
            .filter(|c| **c == ProblemCode::LimitExceeded)
            .count(),
        1
    );
}

#[test]
fn messages_name_operators_as_written() {
    let parsed = partiql_parser::Parser::default().parse("1 & 'x'").unwrap();
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    let message = problems.problems[0].message();
    assert!(message.starts_with("no overload of & takes"), "{message}");
    let parsed = partiql_parser::Parser::default()
        .parse("twice(1, 2)")
        .unwrap();
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    assert!(problems.problems[0].message().ends_with("for 2 arguments"));
    let parsed = partiql_parser::Parser::default()
        .parse("1 IS VARCHAR")
        .unwrap();
    let mut problems = Collector::default();
    Planner::default()
        .plan(&session(), &parsed, &mut problems)
        .unwrap();
    let message = problems.problems[0].message();
    assert_eq!(message, "function IS VARCHAR not found for 2 arguments");
}

#[test]
fn trim_from_alone_trims_spaces() {
    let (p, problems) = plan("TRIM(FROM ' a ')");
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(call(root(&p)).0, "trim");
}

/// `TRIM(LEADING | TRAILING | BOTH FROM x)` trims spaces as the routine without characters, as
/// the reference's planner plans it; the parser writes the default `' '` into the call, a
/// literal of no width. Written characters keep the routine that takes them.
#[test]
fn trim_without_characters_is_the_routine_without_them() {
    for (sql, routine, arity) in [
        ("TRIM(BOTH FROM ' a ')", "trim", 1),
        ("TRIM(LEADING FROM ' a ')", "trim_leading", 1),
        ("TRIM(TRAILING FROM ' a ')", "trim_trailing", 1),
        ("trim(both from ' a ')", "trim", 1),
        ("TRIM(BOTH ' ' FROM ' a ')", "trim_chars", 2),
        ("TRIM(LEADING ' ' FROM ' a ')", "trim_leading_chars", 2),
        ("TRIM(TRAILING ' ' FROM ' a ')", "trim_trailing_chars", 2),
    ] {
        let (p, problems) = plan(sql);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
        let (name, args) = call(root(&p));
        assert_eq!((name.as_str(), args.len()), (routine, arity), "{sql}");
    }
}

/// Without the parser's locations, the default characters cannot be told from written ones.
#[test]
fn a_statement_planned_without_locations_trims_the_default_characters() {
    let parsed = partiql_parser::Parser::default()
        .parse("TRIM(LEADING FROM ' a ')")
        .unwrap();
    let mut problems = Collector::default();
    let out = Planner::default()
        .plan_statement(&session(), &parsed.statements[0].node, &mut problems)
        .unwrap();
    assert!(problems.problems.is_empty(), "{:?}", problems.problems);
    let (name, args) = call(root(&out.plan));
    assert_eq!((name.as_str(), args.len()), ("trim_leading_chars", 2));
}

/// The parser's default characters of `TRIM(BOTH FROM x)` are a `' '` literal of no width, at
/// the position of `FROM`; written characters span their text. The planner tells them apart by
/// this.
#[test]
fn the_default_trim_characters_have_no_width() {
    use partiql_ast::ast;
    fn chars_span(sql: &str) -> (usize, usize) {
        let parsed = partiql_parser::Parser::default().parse(sql).unwrap();
        let ast::Statement::Query(q) = &parsed.statements[0].node else {
            panic!("{sql}");
        };
        let ast::QuerySet::Expr(e) = &q.query.node.set.node else {
            panic!("{sql}");
        };
        let ast::Expr::Call(c) = &**e else {
            panic!("{sql}");
        };
        let ast::CallArg::Named(n) = &c.node.args[0].node else {
            panic!("{sql}");
        };
        let ast::Expr::Lit(l) = &*n.value else {
            panic!("{sql}");
        };
        assert!(
            matches!(&l.node, ast::Lit::CharStringLit(s) if s == " "),
            "{sql}"
        );
        let loc = parsed.locations.get(&l.id).expect("located");
        (loc.start.0.to_usize(), loc.end.0.to_usize())
    }
    assert_eq!(chars_span("TRIM(BOTH FROM x)"), (10, 10));
    assert_eq!(chars_span("TRIM(LEADING FROM x)"), (13, 13));
    assert_eq!(chars_span("TRIM(TRAILING FROM x)"), (14, 14));
    assert_eq!(chars_span("TRIM(BOTH ' ' FROM x)"), (10, 13));
}

/// A precision the parser does not take is reported and the operand is still planned; the text
/// cannot write such a precision, so the test edits the parsed statement. One out of range or
/// not an integer is an invalid type, with the message of a `CAST` target; a type for a
/// precision (`TIME(INT)`) or two precisions are not implemented.
#[test]
fn a_datetime_type_test_with_a_bad_precision_is_an_invalid_type() {
    use partiql_ast::ast;
    let lit = ast::CustomTypeParam::Lit;
    let cases = [
        (
            vec![lit(ast::Lit::Int32Lit(10))],
            ProblemCode::InvalidType,
            "the precision of a time or timestamp type must be from 0 to 9",
        ),
        (
            vec![lit(ast::Lit::DecimalLit(rust_decimal::Decimal::new(15, 1)))],
            ProblemCode::InvalidType,
            "a type parameter must be an integer",
        ),
        (
            vec![ast::CustomTypeParam::Type(ast::Type::Integer4Type)],
            ProblemCode::NotImplemented,
            "not implemented yet: this IS predicate",
        ),
        (
            vec![lit(ast::Lit::Int32Lit(3)), lit(ast::Lit::Int32Lit(4))],
            ProblemCode::NotImplemented,
            "not implemented yet: this IS predicate",
        ),
    ];
    for sql in ["nope IS TIME(3)", "nope IS TIMESTAMP(3)"] {
        for (bad, code, message) in &cases {
            let mut parsed = partiql_parser::Parser::default().parse(sql).unwrap();
            let ast::Statement::Query(q) = &mut parsed.statements[0].node else {
                panic!("not a query")
            };
            let ast::QuerySet::Expr(e) = &mut q.query.node.set.node else {
                panic!("not an expression")
            };
            let ast::Expr::IsType(is) = &mut **e else {
                panic!("not IS: {e:?}")
            };
            let ast::Type::CustomType(ty) = &mut is.node.ty else {
                panic!("not a custom type")
            };
            let Some(ast::CustomTypePart::Parameterized(_, params)) = ty.parts.first_mut() else {
                panic!("no precision")
            };
            *params = bad.clone();
            let mut problems = Collector::default();
            Planner::default()
                .plan_statement(&session(), &parsed.statements[0].node, &mut problems)
                .unwrap();
            let codes: Vec<_> = problems.problems.iter().map(|p| p.code()).collect();
            assert_eq!(
                codes,
                [*code, ProblemCode::VarRefNotFound],
                "{sql}: {bad:?}"
            );
            assert_eq!(problems.problems[0].message(), *message, "{sql}: {bad:?}");
        }
    }
}

/// `IS TIME(p)` and `IS TIMESTAMP(p)`, with no time zone clause or `WITHOUT TIME ZONE`, test
/// the type without its precision, as the reference's planner does. (The parser rejects a
/// precision out of 0 to 9.)
#[test]
fn a_datetime_type_test_ignores_the_precision() {
    for (sql, routine) in [
        ("1 IS TIME(3)", "is_time"),
        ("1 IS TIME(0) WITHOUT TIME ZONE", "is_time"),
        ("1 IS TIMESTAMP(9)", "is_timestamp"),
        ("1 IS TIMESTAMP(6) WITHOUT TIME ZONE", "is_timestamp"),
        // The type's name and its zone clause match in any case.
        ("1 is timestamp(3)", "is_timestamp"),
        ("1 is time(3) without time zone", "is_time"),
    ] {
        let (p, problems) = plan(sql);
        assert!(problems.is_empty(), "{sql}: {problems:?}");
        let (name, args) = call(root(&p));
        assert_eq!((name.as_str(), args.len()), (routine, 1), "{sql}");
    }
    let (p, problems) = plan("1 IS NOT TIME(3)");
    assert!(problems.is_empty(), "{problems:?}");
    let (not, args) = call(root(&p));
    assert_eq!(
        (not.as_str(), call(uncast(&args[0])).0.as_str()),
        ("not", "is_time")
    );
    // No builtin, as for `IS TIME WITH TIME ZONE`.
    assert_eq!(
        plan("1 IS TIME(3) WITH TIME ZONE").1,
        [ProblemCode::FunctionNotFound]
    );
    assert!(partiql_parser::Parser::default()
        .parse("1 IS TIME(10)")
        .is_err());
}

/// `SUBSTRING(x FOR l)` starts at 1: the reference's planner plans `substring(x, 1, l)`, the
/// start a literal typed `DECIMAL(38, 0)` (no typing record has this form yet).
#[test]
fn substring_for_a_length_alone_starts_at_one() {
    let (p, problems) = plan("SUBSTRING('abc' FOR 2)");
    assert!(problems.is_empty(), "{problems:?}\n{}", p.dump());
    let (name, args) = call(root(&p));
    assert_eq!(
        (name.as_str(), args.len()),
        ("substring", 3),
        "{problems:?}\n{}",
        p.dump()
    );
    let start = uncast(&args[1]);
    assert!(
        matches!(start.op(), RexOp::Lit { value, .. } if *value == partiql_value::Value::from(rust_decimal::Decimal::ONE)),
        "{}",
        p.dump()
    );
    assert_eq!(
        *start.ty(),
        PartiqlShape::of(Static::DecimalP(38, 0)),
        "{}",
        p.dump()
    );
}

/// The problems `sql` reports, each with its message.
fn plan_messages(sql: &str) -> Vec<(ProblemCode, String)> {
    plan_validated(sql).1
}

/// An interval qualifier whose range is out of order or mixes the year-month and day-time
/// fields (SQL:2023 10.1 SR 2) is an invalid type, and an interval literal whose string does not
/// match its qualifier (5.3 SR 42) an internal error, as the reference typing results record it
/// (`tpc_h/tpc-h-01`); the parser accepts both (issue #768). A valid interval is still not
/// implemented, and the operand of a `CAST` or `IS` with an invalid qualifier is still planned.
#[test]
fn interval_qualifiers_and_literal_strings_are_checked() {
    let reported = |code: ProblemCode, sql: &str, message: &str, more: &[ProblemCode]| {
        let problems = plan_messages(sql);
        assert_eq!(
            problems.first(),
            Some(&(code, message.to_string())),
            "{sql}: {problems:?}"
        );
        let rest: Vec<_> = problems[1..].iter().map(|(c, _)| *c).collect();
        assert_eq!(rest, more, "{sql}: {problems:?}");
    };
    let invalid = |sql: &str, message: &str, more: &[ProblemCode]| {
        reported(ProblemCode::InvalidType, sql, message, more)
    };
    let rejected =
        |sql: &str, message: &str| reported(ProblemCode::InternalError, sql, message, &[]);
    let mixed = "interval qualifier YEAR TO DAY mixes year-month and day-time fields";
    let order = |r: &str| {
        format!(
            "interval qualifier {r}: the start field must be more significant than the end field"
        )
    };
    invalid("INTERVAL '1' YEAR TO DAY", mixed, &[]);
    invalid("INTERVAL '1' MINUTE TO HOUR", &order("MINUTE TO HOUR"), &[]);
    invalid("INTERVAL '1' MONTH TO YEAR", &order("MONTH TO YEAR"), &[]);
    invalid("-INTERVAL '1' MONTH TO YEAR", &order("MONTH TO YEAR"), &[]);
    rejected(
        "INTERVAL '1-2' DAY",
        "interval string '1-2' does not match its qualifier DAY",
    );
    rejected(
        "INTERVAL 'abc' HOUR",
        "interval string 'abc' does not match its qualifier HOUR",
    );
    rejected(
        "INTERVAL '1 2' DAY TO MINUTE",
        "interval string '1 2' does not match its qualifier DAY TO MINUTE",
    );
    rejected(
        "INTERVAL 'it''s' DAY",
        "interval string 'it''s' does not match its qualifier DAY",
    );
    // As a `CAST` target, also in a `MAP` type; the operand is planned after the check.
    invalid(
        "CAST(nope AS INTERVAL YEAR TO DAY)",
        mixed,
        &[ProblemCode::VarRefNotFound],
    );
    invalid(
        "CAST(nope AS MAP<STRING, INTERVAL YEAR TO DAY>)",
        mixed,
        &[ProblemCode::VarRefNotFound],
    );
    // In a type test, in a `MAP` type (the parser takes no `IS INTERVAL ...`).
    invalid(
        "nope IS NOT MAP<INTERVAL YEAR TO DAY, INT>",
        mixed,
        &[ProblemCode::VarRefNotFound],
    );
    // The message gives the qualifier as written, its precisions included.
    rejected(
        "INTERVAL ':1' DAY (3)",
        "interval string ':1' does not match its qualifier DAY(3)",
    );
    rejected(
        "INTERVAL '1' DAY(2) TO SECOND(3)",
        "interval string '1' does not match its qualifier DAY(2) TO SECOND(3)",
    );
    invalid(
        "INTERVAL '1' MINUTE(2) TO HOUR",
        &order("MINUTE(2) TO HOUR"),
        &[],
    );
    // In a type parameter of a custom type, as a `CAST` target and in a type test.
    invalid(
        "CAST(nope AS foo(INTERVAL YEAR TO DAY))",
        mixed,
        &[ProblemCode::VarRefNotFound],
    );
    invalid(
        "nope IS foo(INTERVAL YEAR TO DAY)",
        mixed,
        &[ProblemCode::VarRefNotFound],
    );
    // Any type argument is checked, after a valid one, named, or in a call among the
    // arguments; the first invalid qualifier in written order is reported.
    for target in [
        "foo(INT, INTERVAL YEAR TO DAY)",
        "foo(a, INTERVAL YEAR TO DAY)",
        "foo(a: INTERVAL YEAR TO DAY)",
        "foo(bar(INTERVAL YEAR TO DAY))",
        "foo(INTERVAL YEAR TO DAY, INTERVAL MONTH TO YEAR)",
    ] {
        invalid(
            &format!("CAST(nope AS {target})"),
            mixed,
            &[ProblemCode::VarRefNotFound],
        );
        invalid(
            &format!("nope IS {target}"),
            mixed,
            &[ProblemCode::VarRefNotFound],
        );
    }
    // A valid qualifier or string is still not implemented, with no other problem; so is a
    // value out of its range, which the conformance cases have fail at evaluation.
    for sql in [
        "INTERVAL '1-2' YEAR TO MONTH",
        "INTERVAL '-1 2:30:45.5' DAY TO SECOND",
        "INTERVAL '100' DAY",
        "INTERVAL '1 24' DAY TO HOUR",
        "-INTERVAL '1' DAY",
    ] {
        let problems = plan_messages(sql);
        assert_eq!(
            problems,
            [(
                ProblemCode::NotImplemented,
                "not implemented yet: interval literals".to_string()
            )],
            "{sql}"
        );
    }
    let (_, problems) = plan("CAST(nope AS INTERVAL YEAR TO MONTH)");
    assert_eq!(
        problems,
        [ProblemCode::NotImplemented, ProblemCode::VarRefNotFound]
    );
}

/// A `MAP` type nested as deep as the parser takes plans, and the qualifier inside it is still
/// checked. One level more is a parse error.
#[test]
fn interval_qualifiers_in_deeply_nested_map_types_are_checked() {
    // The bracket of the CAST is a level too
    const LEVELS: usize = MAX_NESTING - 1;
    let nested = |innermost: &str, levels: usize| {
        format!(
            "CAST(1 AS {}{innermost}{})",
            "MAP<INT, ".repeat(levels),
            " >".repeat(levels)
        )
    };
    let problems = plan_messages(&nested("INTERVAL YEAR TO DAY", LEVELS));
    assert_eq!(
        problems,
        [(
            ProblemCode::InvalidType,
            "interval qualifier YEAR TO DAY mixes year-month and day-time fields".to_string()
        )]
    );
    let (_, problems) = plan(&nested("INT", LEVELS));
    assert_eq!(problems, [ProblemCode::NotImplemented]);
    let sql = nested("INT", LEVELS + 1);
    let too_deep = Parser::default().parse(&sql);
    let errors = too_deep.expect_err("nested too deeply").errors;
    let [ParseError::LexicalError(error)] = &errors[..] else {
        panic!("{errors:?}");
    };
    assert_eq!(error.inner, LexicalError::NestingTooDeep);
}
