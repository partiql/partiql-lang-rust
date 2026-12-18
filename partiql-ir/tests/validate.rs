//! The validator accepts typed-planner output and rejects id'd, union, undefined and
//! non-nullable shapes wherever they are attached or nested.
mod common;

use common::*;
use partiql_ir::{
    validate, Exclusion, ExclusionItem, Plan, Rel, Rewriter, Rex, RoutineRef, ViolationKind,
    Visitor,
};
use partiql_types::{
    PartiqlShape, PartiqlShapeBuilder, Static, StructConstraint, StructField, StructType,
    VariantType,
};
use partiql_value::json::JsonBuilder;
use partiql_value::Value;

/// A value of type JSON: the object `{"a": 1}`.
fn json_value() -> Value {
    let mut b = JsonBuilder::new();
    b.begin_object().unwrap();
    b.key("a").unwrap();
    b.int(1).unwrap();
    b.end().unwrap();
    Value::from(b.finish().unwrap())
}

fn kinds(plan: &Plan) -> Vec<(String, ViolationKind)> {
    validate(plan)
        .expect_err("violations")
        .into_iter()
        .map(|v| (v.path().to_string(), v.kind().clone()))
        .collect()
}

#[test]
fn accepts_hand_built_plans() {
    assert_eq!(validate(&select_from_t()), Ok(()));
    assert_eq!(validate(&every_node()), Ok(()));
}

#[test]
fn rejects_a_shape_with_a_node_id() {
    let ty = PartiqlShapeBuilder::default().new_static(Static::Int32);
    let id = ty.static_type_id().expect("static").0;
    assert_ne!(id, 0);
    let plan = Plan::query(Rex::var(ty, 0, 0));
    assert_eq!(
        kinds(&plan),
        [(
            "action.rex.type".to_string(),
            ViolationKind::ShapeWithId { id }
        )]
    );
}

#[test]
fn rejects_an_id_nested_in_a_row_in_a_bag() {
    let idd = PartiqlShapeBuilder::default().new_static(Static::String);
    let id = idd.static_type_id().unwrap().0;
    let ty = bag(row(&[("a", int()), ("b", idd)]));
    let plan = Plan::query(Rex::bag(ty, vec![]));
    assert_eq!(
        kinds(&plan),
        [(
            "action.rex.type.element.fields[1:b]".to_string(),
            ViolationKind::ShapeWithId { id }
        )]
    );
}

fn any_of() -> PartiqlShape {
    let u = b().any_of([int(), string()]);
    assert!(matches!(u, PartiqlShape::AnyOf(_)));
    u
}

#[test]
fn rejects_any_of_on_a_rex_a_rel_field_and_a_cast_target() {
    let scan = Rel::scan(rel_type(&[("t", any_of())]), Rex::var(dynamic(), 0, 0));
    let cast = Rex::cast(any_of(), int_lit(1), any_of());
    let plan = Plan::query(Rex::select(any_of(), scan, cast));
    assert_eq!(
        kinds(&plan),
        [
            ("action.rex.type".to_string(), ViolationKind::AnyOf),
            (
                "action.rex.input.type.fields[0:t]".to_string(),
                ViolationKind::AnyOf
            ),
            (
                "action.rex.constructor.type".to_string(),
                ViolationKind::AnyOf
            ),
            (
                "action.rex.constructor.target".to_string(),
                ViolationKind::AnyOf
            ),
        ]
    );
}

#[test]
fn rejects_any_of_in_a_routine_signature_and_a_map_value() {
    let f = RoutineRef::new(
        partiql_ir::QualifiedName::new("$system", Vec::<String>::new(), "f"),
        "f__1",
        vec![int(), any_of()],
        int(),
    );
    let map = b().new_map(string(), any_of()).unwrap();
    let plan = Plan::query(Rex::call(map, f, vec![]));
    assert_eq!(
        kinds(&plan),
        [
            ("action.rex.type.value".to_string(), ViolationKind::AnyOf),
            (
                "action.rex.function.params[1]".to_string(),
                ViolationKind::AnyOf
            ),
        ]
    );
}

#[test]
fn rejects_non_nullable_shapes() {
    let not_null = b().new_non_nullable_static(Static::Int32);
    let plan = Plan::query(Rex::array(b().new_array_of(not_null), vec![]));
    assert_eq!(
        kinds(&plan),
        [(
            "action.rex.type.element".to_string(),
            ViolationKind::NotNullable
        )]
    );
}

/// `Undefined` is the bottom type: the type of absent-value literals and of what can only hold
/// them, also nested, in schemas and in resolved signatures.
#[test]
fn accepts_undefined_where_absent_values_flow() {
    use partiql_ir::{QualifiedName, RoutineRef};
    use partiql_value::Value;
    let undef = || PartiqlShape::Undefined;
    let upper = RoutineRef::new(
        QualifiedName::new("$system", Vec::<String>::new(), "upper"),
        "upper__Undefined",
        vec![undef()],
        string(),
    );
    let a = row(&[("a", undef())]);
    let scan = Rel::scan(rel_type(&[("t", a.clone())]), Rex::var(a.clone(), 0, 0));
    let projection = Rex::bag(
        bag(undef()),
        vec![
            Rex::lit(undef(), Value::Null),
            Rex::lit(undef(), Value::Missing),
            Rex::path_key(undef(), Rex::var(a.clone(), 0, 0), str_lit("a")),
            Rex::call(string(), upper, vec![Rex::lit(undef(), Value::Null)]),
        ],
    );
    let plan = Plan::query(Rex::select(bag(bag(undef())), scan, projection));
    assert_eq!(validate(&plan), Ok(()));
}

/// Typed plans around absent values: a `NULL` typed as the `CASE`/`COALESCE` supertype, and a
/// coercion cast whose target nests `Undefined` (`[NULL]` in a set operation).
#[test]
fn accepts_typed_absent_literals_and_nested_undefined_cast_targets() {
    use partiql_value::Value;
    let undef = || PartiqlShape::Undefined;
    let arr = || b().new_array_of(undef());
    let plan = Plan::query(Rex::coalesce(
        int(),
        vec![
            int_lit(1),
            Rex::lit(int(), Value::Null),
            Rex::cast(arr(), Rex::lit(undef(), Value::Null), arr()),
        ],
    ));
    assert_eq!(validate(&plan), Ok(()));
}

#[test]
fn rejects_undefined_where_no_absent_value_can_be() {
    use partiql_value::Value;
    let undef = || PartiqlShape::Undefined;
    let plan = Plan::query(Rex::array(
        array_of_dynamic(),
        vec![
            Rex::lit(undef(), Value::from(1)),
            Rex::from_parts(undef(), partiql_ir::Rex::error().into_parts().1),
            Rex::cast(undef(), int_lit(1), undef()),
            Rex::bag(undef(), vec![int_lit(1)]),
            Rex::struct_(undef(), vec![]),
            // A cast whose target nests Undefined still checks its type against the target.
            Rex::cast(int(), int_lit(1), b().new_array_of(undef())),
        ],
    ));
    assert_eq!(
        kinds(&plan),
        [
            (
                "action.rex.values[0].type".to_string(),
                ViolationKind::Undefined
            ),
            (
                "action.rex.values[1].type".to_string(),
                ViolationKind::ErrorNotDynamic
            ),
            (
                "action.rex.values[2].target".to_string(),
                ViolationKind::Undefined
            ),
            (
                "action.rex.values[3].type".to_string(),
                ViolationKind::Undefined
            ),
            (
                "action.rex.values[4].type".to_string(),
                ViolationKind::Undefined
            ),
            (
                "action.rex.values[5].type".to_string(),
                ViolationKind::CastTypeNotTarget
            ),
        ]
    );
}

/// An EXCLUDE path must start at a variable and have a step: the constructors enforce it.
#[test]
fn exclusion_constructors_reject_malformed_paths() {
    use partiql_ir::ExclusionError;
    let step = || vec![ExclusionItem::struct_symbol("a", vec![])];
    assert!(Exclusion::new(dynamic(), 0, 0, step()).is_ok());
    assert_eq!(
        Exclusion::new(dynamic(), 0, 0, vec![]),
        Err(ExclusionError::EmptyPath)
    );
    assert_eq!(
        Exclusion::from_var(str_lit("t"), step()),
        Err(ExclusionError::NotAVariable)
    );
    let ok = Exclusion::new(int(), 1, 2, step()).unwrap();
    assert_eq!(ok.var(), &Rex::var(int(), 1, 2));
    let (var, items) = ok.clone().into_parts();
    assert_eq!(Exclusion::from_var(var, items), Ok(ok));
}

/// Every shape slot the visitor reaches is checked: replacing each attached shape by an id'd
/// one yields one violation per slot.
#[test]
fn checks_every_attached_shape() {
    struct Count(usize);
    impl Visitor for Count {
        fn visit_shape(&mut self, _: &PartiqlShape) {
            self.0 += 1;
        }
    }
    struct WithIds(PartiqlShapeBuilder);
    impl Rewriter for WithIds {
        fn rewrite_shape(&mut self, _: PartiqlShape) -> PartiqlShape {
            self.0.new_static(Static::Bool)
        }
    }
    let plan = every_node();
    let mut count = Count(0);
    count.visit_plan(&plan);
    let bad = WithIds(PartiqlShapeBuilder::default()).rewrite_plan(plan);
    let violations = validate(&bad).expect_err("violations");
    let with_id = violations
        .iter()
        .filter(|v| matches!(v.kind(), ViolationKind::ShapeWithId { .. }))
        .count();
    assert_eq!(with_id, count.0);
}

#[test]
fn rejects_shapes_outside_the_type_set() {
    let optional = b().new_struct(StructType::new_row([StructField::new_optional("o", int())]));
    let closed_set = b().new_struct(StructType::new(
        [
            StructConstraint::Open(false),
            StructConstraint::Fields([StructField::new("a", int())].into_iter().collect()),
        ]
        .into_iter()
        .collect(),
    ));
    let open_with_fields = b().new_struct(StructType::new(
        [StructConstraint::Fields(
            [StructField::new("a", int())].into_iter().collect(),
        )]
        .into_iter()
        .collect(),
    ));
    let plan = Plan::query(Rex::bag(
        bag(dynamic()),
        vec![
            Rex::lit(s(Static::Int), Value::from(1)),
            Rex::var(s(Static::Graph()), 0, 0),
            Rex::var(optional, 0, 0),
            Rex::var(closed_set, 0, 0),
            Rex::var(open_with_fields, 0, 0),
        ],
    ));
    assert_eq!(
        kinds(&plan),
        [
            (
                "action.rex.values[0].type".to_string(),
                ViolationKind::NoCanonicalForm
            ),
            (
                "action.rex.values[1].type".to_string(),
                ViolationKind::NoCanonicalForm
            ),
            (
                "action.rex.values[2].type.fields[0:o]".to_string(),
                ViolationKind::NoCanonicalForm
            ),
            (
                "action.rex.values[3].type".to_string(),
                ViolationKind::NoCanonicalForm
            ),
            (
                "action.rex.values[4].type".to_string(),
                ViolationKind::NoCanonicalForm
            ),
        ]
    );
}

#[test]
fn rejects_a_cast_or_map_whose_type_disagrees_with_its_declared_types() {
    let map = b().new_map(string(), int()).unwrap();
    let plan = Plan::query(Rex::array(
        array_of_dynamic(),
        vec![
            Rex::cast(s(Static::Int64), int_lit(1), string()),
            Rex::map(map.clone(), string(), string(), vec![]),
            Rex::map(map, string(), int(), vec![]),
        ],
    ));
    assert_eq!(
        kinds(&plan),
        [
            (
                "action.rex.values[0].type".to_string(),
                ViolationKind::CastTypeNotTarget
            ),
            (
                "action.rex.values[1].type".to_string(),
                ViolationKind::MapTypeNotDeclared
            ),
        ]
    );
}

/// A row may repeat a field name; the path tells the fields apart by position.
#[test]
fn paths_name_duplicate_fields_by_position() {
    let idd = PartiqlShapeBuilder::default().new_static(Static::Int32);
    let plan = Plan::query(Rex::var(row(&[("a", int()), ("a", idd)]), 0, 0));
    let paths: Vec<String> = kinds(&plan).into_iter().map(|(p, _)| p).collect();
    assert_eq!(paths, ["action.rex.type.fields[1:a]"]);
}

/// Window bindings taken from the last fields of the window's input, possibly fewer names than
/// functions: such a window is valid.
#[test]
fn accepts_window_bindings_from_the_input_schema() {
    let scan = Rel::scan(rel_type(&[("t", dynamic())]), Rex::var(dynamic(), 0, 0));
    let rank = || {
        partiql_ir::WindowFunction::new(
            partiql_ir::WindowSignature::new("rank", vec![], int(), false),
            vec![],
        )
    };
    let window = Rel::window(
        rel_type(&[("t", dynamic()), ("r1", int()), ("r2", int())]),
        None,
        scan,
        vec!["t".to_string()],
        vec![rank(), rank()],
        vec![],
        vec![],
    );
    let plan = Plan::query(Rex::select(
        bag(dynamic()),
        window,
        Rex::var(dynamic(), 0, 0),
    ));
    assert_eq!(validate(&plan), Ok(()));
}

#[test]
fn cast_check_sees_unspecified_flags_and_ignores_ids() {
    use partiql_types::TypeParams;
    let varchar = b().new_static_with_params(
        Static::StringVarying(1),
        TypeParams::default().with_unspecified_length(true),
    );
    let varchar_1 = s(Static::StringVarying(1));
    let plan = Plan::query(Rex::cast(varchar_1, str_lit("x"), varchar));
    assert_eq!(
        kinds(&plan),
        [(
            "action.rex.type".to_string(),
            ViolationKind::CastTypeNotTarget
        )]
    );
    // Equal kinds with node ids: only the ids are reported.
    let mut ids = PartiqlShapeBuilder::default();
    let plan = Plan::query(Rex::cast(
        ids.new_static(Static::Int64),
        int_lit(1),
        ids.new_static(Static::Int64),
    ));
    assert!(kinds(&plan)
        .iter()
        .all(|(_, k)| matches!(k, ViolationKind::ShapeWithId { .. })));
}

#[test]
fn rejects_a_dynamic_map_key() {
    let plan = Plan::query(Rex::map(dynamic(), dynamic(), int(), vec![]));
    assert_eq!(
        kinds(&plan),
        [(
            "action.rex.key_type".to_string(),
            ViolationKind::DynamicMapKey
        )]
    );
}

/// Shapes that are `==` but built differently (constraint insertion order) agree; a variant
/// cast to another encoding does not (the encoding takes part in equality).
#[test]
fn cast_check_compares_shapes_not_their_construction() {
    let fields = || vec![StructField::new("a", int())];
    let row_fwd = b().new_struct(StructType::new_row(fields()));
    let row_rev = b().new_struct(StructType::new(
        [
            StructConstraint::FieldList(fields()),
            StructConstraint::DuplicateAttrs(true),
            StructConstraint::Ordered(true),
            StructConstraint::Open(false),
        ]
        .into_iter()
        .collect(),
    ));
    assert_ne!(format!("{row_fwd:?}"), format!("{row_rev:?}"));
    let ion = || s(Static::Variant(VariantType::new("ion")));
    let json = s(Static::Variant(VariantType::new("json")));
    let plan = Plan::query(Rex::array(
        array_of_dynamic(),
        vec![
            Rex::cast(row_fwd, str_lit("x"), row_rev),
            Rex::cast(ion(), str_lit("x"), ion()),
            Rex::cast(ion(), str_lit("x"), json),
        ],
    ));
    assert_eq!(
        kinds(&plan),
        [(
            "action.rex.values[2].type".to_string(),
            ViolationKind::CastTypeNotTarget
        )]
    );
}

/// Only `StructType::new_any()` stands for `STRUCT`.
#[test]
fn only_the_canonical_open_struct_is_accepted() {
    let open = b().new_struct(StructType::new(
        [StructConstraint::Open(true)].into_iter().collect(),
    ));
    let any = b().new_struct(StructType::new_any());
    let plan = Plan::query(Rex::array(
        array_of_dynamic(),
        vec![Rex::var(open, 0, 0), Rex::var(any, 0, 0)],
    ));
    assert_eq!(
        kinds(&plan),
        [(
            "action.rex.values[0].type".to_string(),
            ViolationKind::NoCanonicalForm
        )]
    );
}

/// A closed, ordered struct with extra constraints is not a `ROW`.
#[test]
fn rejects_a_row_with_extra_constraints() {
    let mixed = b().new_struct(StructType::new(
        [
            StructConstraint::Open(false),
            StructConstraint::Ordered(true),
            StructConstraint::FieldList(vec![StructField::new("a", int())]),
            StructConstraint::Fields([StructField::new("b", string())].into_iter().collect()),
        ]
        .into_iter()
        .collect(),
    ));
    let plan = Plan::query(Rex::var(mixed, 0, 0));
    assert!(kinds(&plan).contains(&(
        "action.rex.type".to_string(),
        ViolationKind::NoCanonicalForm
    )));
}

/// Members of a union are checked too.
#[test]
fn reports_problems_inside_any_of_members() {
    let mut ids = PartiqlShapeBuilder::default();
    let (x, y) = (
        ids.new_static(Static::Int32),
        ids.new_static(Static::String),
    );
    let u = ids.any_of([x, y]);
    let kinds = kinds(&Plan::query(Rex::var(u, 0, 0)));
    assert_eq!(
        kinds[0],
        ("action.rex.type".to_string(), ViolationKind::AnyOf)
    );
    assert!(kinds[1..]
        .iter()
        .all(|(p, k)| p.starts_with("action.rex.type.any_of[")
            && matches!(k, ViolationKind::ShapeWithId { .. })));
    assert_eq!(kinds.len(), 3);
}

/// Every node that always produces a present value rejects `Undefined`, and its other checks
/// still run (a map's DYNAMIC key is still reported).
#[test]
fn present_value_nodes_reject_undefined() {
    use partiql_ir::{QualifiedName, SubqueryTest};
    let u = || PartiqlShape::Undefined;
    let scan = || Rel::scan(rel_type(&[("t", dynamic())]), Rex::var(dynamic(), 0, 0));
    let nodes = vec![
        Rex::array(u(), vec![]),
        Rex::bag(u(), vec![]),
        Rex::struct_(u(), vec![]),
        Rex::map(u(), dynamic(), int(), vec![]),
        Rex::map_dynamic(u(), vec![]),
        Rex::spread(u(), vec![]),
        Rex::select(u(), scan(), Rex::var(dynamic(), 0, 0)),
        Rex::pivot(u(), scan(), str_lit("k"), Rex::var(dynamic(), 0, 0)),
        Rex::table(u(), QualifiedName::new("c", Vec::<String>::new(), "t")),
        Rex::table_ref(u(), 0, 0),
        Rex::subquery_test(u(), scan(), SubqueryTest::Exists),
        Rex::subquery(u(), scan(), Rex::var(dynamic(), 0, 0), false),
    ];
    let n = nodes.len();
    let got = kinds(&Plan::query(Rex::array(array_of_dynamic(), nodes)));
    let undefined: Vec<String> = got
        .iter()
        .filter(|(_, k)| *k == ViolationKind::Undefined)
        .map(|(p, _)| p.clone())
        .collect();
    let want: Vec<String> = (0..n)
        .map(|i| format!("action.rex.values[{i}].type"))
        .collect();
    assert_eq!(undefined, want);
    assert!(got.contains(&(
        "action.rex.values[3].key_type".to_string(),
        ViolationKind::DynamicMapKey
    )));
}

/// Nodes legitimately typed `Undefined`, or whose parts are typed `Undefined`, are accepted.
#[test]
fn accepts_legal_undefined_placements() {
    use partiql_value::Value;
    let u = || PartiqlShape::Undefined;
    let null = || Rex::lit(u(), Value::Null);
    let scan = || Rel::scan(rel_type(&[("t", dynamic())]), Rex::var(dynamic(), 0, 0));
    let nodes = vec![
        // A NULL map value: MAP<STRING, Undefined>.
        Rex::map(
            b().new_map(string(), u()).unwrap(),
            string(),
            u(),
            vec![partiql_ir::MapEntry::new(str_lit("k"), null())],
        ),
        Rex::case(
            u(),
            None,
            vec![partiql_ir::CaseBranch::new(
                Rex::lit(bool_(), Value::from(true)),
                null(),
            )],
            Some(null()),
        ),
        Rex::coalesce(u(), vec![null(), null()]),
        Rex::null_if(u(), null(), null()),
        // A MISSING branch typed as the CASE supertype.
        Rex::case(
            int(),
            None,
            vec![partiql_ir::CaseBranch::new(
                Rex::lit(bool_(), Value::from(true)),
                Rex::lit(int(), Value::Missing),
            )],
            Some(Rex::lit(int(), Value::Null)),
        ),
        // A scalar subquery over SELECT NULL.
        Rex::subquery(u(), scan(), null(), true),
    ];
    let plan = Plan::query(Rex::array(array_of_dynamic(), nodes));
    assert_eq!(validate(&plan), Ok(()));
}

/// partiql-types follows the MAP type RFC: a key that is or contains `Undefined` (NULL and
/// MISSING keys) has no map type, so a `RexMap` declaring one (e.g. for `MAP{NULL: 1}`) is
/// rejected.
#[test]
fn rejects_a_map_with_an_undefined_key() {
    use partiql_value::Value;
    let u = || PartiqlShape::Undefined;
    let plan = Plan::query(Rex::map(
        dynamic(),
        u(),
        int(),
        vec![partiql_ir::MapEntry::new(
            Rex::lit(u(), Value::Null),
            int_lit(1),
        )],
    ));
    assert_eq!(
        kinds(&plan),
        [(
            "action.rex.key_type".to_string(),
            ViolationKind::UndefinedMapKey
        )]
    );
}

/// Absent literals with a concrete type occur in several places, so they are accepted anywhere:
/// e.g. the INT length NULL of `x IS VARCHAR`, and a CASE folded into its first branch, leaving
/// a retyped NULL with no CASE parent.
#[test]
fn accepts_typed_absent_literals_anywhere() {
    use partiql_ir::{QualifiedName, RoutineRef};
    use partiql_value::Value;
    let is_varchar = RoutineRef::new(
        QualifiedName::new("$system", Vec::<String>::new(), "is_varchar"),
        "is_varchar__Int32_String",
        vec![int(), string()],
        bool_(),
    );
    let plan = Plan::query(Rex::array(
        array_of_dynamic(),
        vec![
            Rex::call(
                bool_(),
                is_varchar,
                vec![Rex::lit(int(), Value::Null), str_lit("x")],
            ),
            Rex::lit(int(), Value::Null),
        ],
    ));
    assert_eq!(validate(&plan), Ok(()));
}

fn chain(depth: usize) -> Plan {
    // `depth` nested Rex nodes: depth - 1 path symbols over a variable.
    let mut rex = Rex::var(dynamic(), 0, 0);
    for _ in 1..depth {
        rex = Rex::path_symbol(dynamic(), rex, "a");
    }
    Plan::query(rex)
}

/// A plan at the depth limit validates and prints on a test thread's stack; a deeper one is
/// rejected without recursing (even far deeper, which would otherwise overflow).
#[test]
fn depth_is_bounded() {
    use partiql_ir::MAX_DEPTH;
    let at = chain(MAX_DEPTH);
    assert_eq!(validate(&at), Ok(()));
    assert!(at.dump().lines().count() > MAX_DEPTH);
    let over = kinds(&chain(MAX_DEPTH + 1));
    assert_eq!(
        over,
        [(
            "action".to_string(),
            ViolationKind::TooDeep { max: MAX_DEPTH }
        )]
    );
    // A caller with more stack can raise the limit.
    assert_eq!(
        partiql_ir::validate_with_max_depth(&chain(MAX_DEPTH + 1), MAX_DEPTH + 1),
        Ok(())
    );
    // A very deep plan, validated and printed on a small (1 MiB) stack: both stop at the limit
    // instead of recursing. The plan is leaked, because dropping it recurses.
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(|| {
            let deep = std::mem::ManuallyDrop::new(chain(200_000));
            assert!(matches!(
                validate(&deep).unwrap_err()[0].kind(),
                ViolationKind::TooDeep { .. }
            ));
            assert!(deep.dump().starts_with("<plan nested deeper than"));
        })
        .unwrap()
        .join()
        .unwrap();
}

/// Nested shapes and EXCLUDE paths count toward the depth limit, so a plan with few nodes but a
/// very deep type or exclusion path is rejected instead of overflowing the shape and path checks.
#[test]
fn deep_shapes_and_exclusion_paths_are_bounded() {
    use partiql_ir::{ExclusionItem, MAX_DEPTH};
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(|| {
            let mut ty = int();
            for _ in 0..100_000 {
                ty = b().new_array_of(ty);
            }
            let plan = std::mem::ManuallyDrop::new(Plan::query(Rex::var(ty, 0, 0)));
            assert!(matches!(
                validate(&plan).unwrap_err()[0].kind(),
                ViolationKind::TooDeep { .. }
            ));
            let mut items = vec![];
            for _ in 0..100_000 {
                items = vec![ExclusionItem::struct_symbol("a", items)];
            }
            let scan = Rel::scan(rel_type(&[("t", dynamic())]), Rex::var(dynamic(), 0, 0));
            let exclude = Rel::exclude(
                rel_type(&[("t", dynamic())]),
                scan,
                vec![Exclusion::new(dynamic(), 0, 0, items).unwrap()],
            );
            let plan = std::mem::ManuallyDrop::new(Plan::query(Rex::select(
                bag(dynamic()),
                exclude,
                Rex::var(dynamic(), 0, 0),
            )));
            assert!(matches!(
                validate(&plan).unwrap_err()[0].kind(),
                ViolationKind::TooDeep { .. }
            ));
        })
        .unwrap()
        .join()
        .unwrap();
    // A shape nested within the limit is fine.
    let mut ty = int();
    for _ in 0..(MAX_DEPTH - 2) {
        ty = b().new_array_of(ty);
    }
    assert_eq!(validate(&Plan::query(Rex::var(ty, 0, 0))), Ok(()));
}

/// Literal values nest too: a deeply nested list literal is rejected by `validate`, and `dump`
/// prints the notice instead of recursing into it (on a 1 MiB stack; the plan is leaked because
/// dropping it recurses).
#[test]
fn deep_literal_values_are_bounded() {
    use partiql_ir::MAX_DEPTH;
    use partiql_value::{List, Value};
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(|| {
            let mut v = Value::from(1);
            for _ in 0..100_000 {
                v = Value::from(List::from(vec![v]));
            }
            let plan = std::mem::ManuallyDrop::new(Plan::query(Rex::lit(dynamic(), v)));
            assert!(matches!(
                validate(&plan).unwrap_err()[0].kind(),
                ViolationKind::TooDeep { .. }
            ));
            assert!(plan.dump().starts_with("<plan nested deeper than"));
        })
        .unwrap()
        .join()
        .unwrap();
    // A literal nested within the limit validates and prints.
    let mut v = Value::from(1);
    for _ in 0..(MAX_DEPTH - 2) {
        v = Value::from(List::from(vec![v]));
    }
    let plan = Plan::query(Rex::lit(dynamic(), v));
    assert_eq!(validate(&plan), Ok(()));
    assert!(plan.dump().contains("RexLit"));
}

/// `dump_with_max_depth` follows a raised limit, as `validate_with_max_depth` does.
#[test]
fn dump_follows_a_raised_depth_limit() {
    use partiql_ir::{render_shape, validate_with_max_depth, MAX_DEPTH};
    let deeper = chain(MAX_DEPTH + 10);
    assert!(deeper.dump().starts_with("<plan nested deeper than"));
    assert_eq!(validate_with_max_depth(&deeper, MAX_DEPTH + 10), Ok(()));
    let dump = deeper.dump_with_max_depth(MAX_DEPTH + 10, &render_shape);
    assert!(dump.lines().count() > MAX_DEPTH);
}

fn graph_with_node_value(v: partiql_value::Value) -> partiql_value::Value {
    use partiql_value::{Graph, SimpleGraph, Value};
    use std::collections::HashSet;
    let g = SimpleGraph::try_from_spec(
        (vec!["n".to_string()], vec![HashSet::new()], vec![Some(v)]),
        (vec![], vec![], vec![], vec![]),
    )
    .expect("valid graph");
    Value::Graph(Box::new(Graph::Simple(std::rc::Rc::new(g))))
}

/// Graph element values nest too: a graph literal whose node holds a deeply nested list is
/// rejected, and `dump` prints the notice instead of recursing into it (1 MiB stack; leaked).
#[test]
fn deep_graph_element_values_are_bounded() {
    use partiql_value::{List, Value};
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(|| {
            let mut v = Value::from(1);
            for _ in 0..100_000 {
                v = Value::from(List::from(vec![v]));
            }
            let plan = std::mem::ManuallyDrop::new(Plan::query(Rex::lit(
                dynamic(),
                graph_with_node_value(v),
            )));
            assert!(matches!(
                validate(&plan).unwrap_err()[0].kind(),
                ViolationKind::TooDeep { .. }
            ));
            assert!(plan.dump().starts_with("<plan nested deeper than"));
        })
        .unwrap()
        .join()
        .unwrap();
    // A shallow graph literal validates and prints its element values.
    let plan = Plan::query(Rex::lit(dynamic(), graph_with_node_value(Value::from(7))));
    assert_eq!(validate(&plan), Ok(()));
    assert!(
        plan.dump().contains(
            "Graph #0 {nodes: [0 [] Integer 7], edges: [], directed: [], undirected: []}"
        ),
        "{}",
        plan.dump()
    );
}

/// Graph literals that differ only in labels or edge direction dump differently.
#[test]
fn graph_labels_and_edges_are_printed() {
    use partiql_value::{EdgeSpec, Graph, SimpleGraph, Value};
    use std::collections::HashSet;
    let graph = |label: &str, dir: (&str, &str)| {
        let g = SimpleGraph::try_from_spec(
            (
                vec!["a".to_string(), "b".to_string()],
                vec![HashSet::from([label.to_string()]), HashSet::new()],
                vec![Some(Value::from(1)), Some(Value::from(2))],
            ),
            (
                vec!["e".to_string()],
                vec![HashSet::new()],
                vec![EdgeSpec::Directed(dir.0.to_string(), dir.1.to_string())],
                vec![None],
            ),
        )
        .expect("valid graph");
        let v = Value::Graph(Box::new(Graph::Simple(std::rc::Rc::new(g))));
        Plan::query(Rex::lit(dynamic(), v)).dump()
    };
    let base = graph("x", ("a", "b"));
    let want = r#"Graph #0 {nodes: [0 ["x"] Integer 1, 1 [] Integer 2], edges: [0 [] _], directed: [(0 -[0]-> 1)], undirected: []}"#;
    assert!(base.contains(want), "{base}");
    assert_ne!(base, graph("y", ("a", "b")));
    assert_ne!(base, graph("x", ("b", "a")));
}

/// Nodes that print an intermediate tree level (a CASE branch) use more stack per level; a
/// CASE chain at the limit still validates and prints on a default (2 MiB) test thread.
#[test]
fn case_chain_at_the_limit_fits() {
    use partiql_ir::{CaseBranch, MAX_DEPTH};
    let mut rex = int_lit(1);
    // Each CASE adds one Rex level (its branch result).
    for _ in 1..MAX_DEPTH {
        rex = Rex::case(
            int(),
            None,
            vec![CaseBranch::new(Rex::var(bool_(), 0, 0), rex)],
            None,
        );
    }
    let plan = Plan::query(rex);
    assert_eq!(validate(&plan), Ok(()));
    assert!(plan.dump().lines().count() > 2 * MAX_DEPTH);
}

/// Directed and undirected edges print as links.
#[test]
fn graph_links_print_in_full() {
    use partiql_value::{EdgeSpec, Graph, SimpleGraph, Value};
    use std::collections::HashSet;
    let build = |spec: EdgeSpec| {
        let g = SimpleGraph::try_from_spec(
            (
                vec!["a".to_string(), "b".to_string()],
                vec![HashSet::new(), HashSet::new()],
                vec![None, None],
            ),
            (
                vec!["e".to_string()],
                vec![HashSet::new()],
                vec![spec],
                vec![None],
            ),
        )
        .expect("valid graph");
        let v = Value::Graph(Box::new(Graph::Simple(std::rc::Rc::new(g))));
        Plan::query(Rex::lit(dynamic(), v)).dump()
    };
    let undirected = build(EdgeSpec::Undirected("a".to_string(), "b".to_string()));
    assert!(
        undirected.contains("directed: [], undirected: [(0 -[0]- 1)]"),
        "{undirected}"
    );
    let directed = build(EdgeSpec::Directed("b".to_string(), "a".to_string()));
    assert!(
        directed.contains("directed: [(1 -[0]-> 0)], undirected: []"),
        "{directed}"
    );
}

/// Graph literals share their graphs (`Rc`), so a small plan can hold exponentially many
/// paths. The depth walk and the printer handle each distinct graph once (repeats print as
/// `Graph #n`), so both stay linear: 40 levels of doubly shared graphs, and one large graph
/// shared by thousands of literals, validate and print quickly.
#[test]
fn shared_graph_literals_are_walked_once() {
    use partiql_value::{Graph, List, SimpleGraph, Value};
    use std::collections::HashSet;
    let graph = |values: Vec<Option<Value>>| {
        let names = (0..values.len()).map(|i| format!("n{i}")).collect();
        let labels = values.iter().map(|_| HashSet::new()).collect();
        let g =
            SimpleGraph::try_from_spec((names, labels, values), (vec![], vec![], vec![], vec![]))
                .expect("valid graph");
        Value::Graph(Box::new(Graph::Simple(std::rc::Rc::new(g))))
    };
    let start = std::time::Instant::now();
    let mut v = Value::from(1);
    for _ in 0..40 {
        v = graph(vec![Some(v.clone()), Some(v)]);
    }
    let plan = Plan::query(Rex::lit(dynamic(), v));
    assert_eq!(validate(&plan), Ok(()));
    let dump = plan.dump();
    assert!(dump.len() < 100_000, "{} bytes", dump.len());
    assert!(dump.contains("Graph #1"));
    // One graph of 10000 value-less nodes, in 5000 list elements and 100 literals.
    let big = graph(vec![None; 10_000]);
    let lits = (0..100)
        .map(|_| Rex::lit(dynamic(), Value::from(List::from(vec![big.clone(); 5_000]))))
        .collect();
    let plan = Plan::query(Rex::array(array_of_dynamic(), lits));
    assert_eq!(validate(&plan), Ok(()));
    // Linear: the graph once (~150 KB) plus 500000 short back-references; printing the graph
    // at every reference would be ~75 GB.
    let dump = plan.dump();
    assert!(dump.len() < 20_000_000, "{} bytes", dump.len());
    assert_eq!(dump.matches("Graph #0 {").count(), 1);
    assert!(start.elapsed() < std::time::Duration::from_secs(20));
}

/// A large flat literal is fine: no size cap applies, only the depth bound.
#[test]
fn large_flat_literals_validate() {
    use partiql_value::{List, Value};
    let v = Value::from(List::from(
        (0..200_000).map(Value::from).collect::<Vec<_>>(),
    ));
    assert_eq!(validate(&Plan::query(Rex::lit(dynamic(), v))), Ok(()));
}

/// A shared graph is measured once but checked at every occurrence: one first seen at a
/// shallow position and again under a deep expression is rejected when the deep occurrence
/// would exceed the limit (the printer may print it in full there).
#[test]
fn shared_graph_is_checked_at_every_occurrence() {
    use partiql_value::{Graph, List, SimpleGraph, Value};
    use std::collections::HashSet;
    let mut tall = Value::from(1);
    for _ in 0..60 {
        tall = Value::from(List::from(vec![tall]));
    }
    let g = SimpleGraph::try_from_spec(
        (
            vec!["n".to_string()],
            vec![HashSet::new()],
            vec![Some(tall)],
        ),
        (vec![], vec![], vec![], vec![]),
    )
    .expect("valid graph");
    let g = Value::Graph(Box::new(Graph::Simple(std::rc::Rc::new(g))));
    let shallow = Rex::lit(dynamic(), g.clone());
    let mut deep = Rex::lit(dynamic(), g);
    for _ in 0..100 {
        deep = Rex::path_symbol(dynamic(), deep, "a");
    }
    // Either occurrence alone fits only if shallow; together the deep one exceeds the limit.
    assert_eq!(validate(&Plan::query(shallow.clone())), Ok(()));
    let plan = Plan::query(Rex::array(array_of_dynamic(), vec![shallow, deep]));
    assert!(matches!(
        validate(&plan).unwrap_err()[0].kind(),
        ViolationKind::TooDeep { .. }
    ));
}

/// Paths are built only for violations: a valid plan with a long field name over a wide row
/// validates quickly (each nested shape used to copy its parent's whole path, escaped name
/// included).
#[test]
fn shape_paths_are_not_built_for_valid_shapes() {
    let inner: Vec<(String, PartiqlShape)> =
        (0..200_000).map(|i| (format!("c{i}"), int())).collect();
    let inner: Vec<(&str, PartiqlShape)> =
        inner.iter().map(|(n, t)| (n.as_str(), t.clone())).collect();
    let long = "n".repeat(1 << 20);
    let ty = row(&[(long.as_str(), row(&inner))]);
    let plan = Plan::query(Rex::var(ty, 0, 0));
    let start = std::time::Instant::now();
    assert_eq!(validate(&plan), Ok(()));
    let took = start.elapsed();
    // Before the fix: ~24 s in a debug build; after: ~1 s. The bound leaves room for slow CI.
    assert!(
        took < std::time::Duration::from_secs(12),
        "validate took {took:?}"
    );
}

/// Nodes whose operator fixes their type's kind are checked against it: EXISTS/IN/comparison
/// subqueries are BOOL, struct/spread/pivot constructors are structs (a spread may be DYNAMIC
/// when an argument is not a struct), array and bag constructors are ARRAY and BAG, SELECT is a
/// BAG or ARRAY, and a present-value literal's type holds its value.
#[test]
fn rejects_types_of_the_wrong_kind() {
    use partiql_ir::{Comparison, ExpectedKind as K, Quantifier, SubqueryTest};
    use partiql_value::{Bag, DateTime, List, Tuple, Value};
    let scan = || Rel::scan(rel_type(&[("t", dynamic())]), Rex::var(dynamic(), 0, 0));
    let tuple = || {
        let mut t = Tuple::new();
        t.insert("a", Value::from(1));
        Value::from(t)
    };
    let int_map = b().new_map(int(), int()).unwrap();
    let (nodes, want): (Vec<Rex>, Vec<K>) = [
        (
            Rex::subquery_test(string(), scan(), SubqueryTest::Exists),
            K::Bool,
        ),
        (
            Rex::subquery_test(int(), scan(), SubqueryTest::Unique),
            K::Bool,
        ),
        (
            Rex::subquery_in(b().new_array_of(int()), scan(), vec![int_lit(1)]),
            K::Bool,
        ),
        (
            Rex::subquery_comp(
                int(),
                scan(),
                vec![int_lit(1)],
                Comparison::Eq,
                Quantifier::Any,
            ),
            K::Bool,
        ),
        (Rex::struct_(bool_(), vec![]), K::Struct),
        (Rex::spread(bool_(), vec![]), K::Struct),
        // Only a spread may be DYNAMIC, and only when an argument is not a struct: an open
        // struct counts as a struct too.
        (Rex::struct_(dynamic(), vec![]), K::Struct),
        (Rex::spread(dynamic(), vec![]), K::Struct),
        (
            Rex::spread(
                dynamic(),
                vec![Rex::struct_(
                    row(&[("a", int())]),
                    vec![partiql_ir::StructEntry::new(str_lit("a"), int_lit(1))],
                )],
            ),
            K::Struct,
        ),
        (
            Rex::spread(
                dynamic(),
                vec![Rex::struct_(b().new_struct(StructType::new_any()), vec![])],
            ),
            K::Struct,
        ),
        (
            Rex::pivot(dynamic(), scan(), str_lit("k"), int_lit(1)),
            K::Struct,
        ),
        (
            Rex::pivot(int(), scan(), str_lit("k"), int_lit(1)),
            K::Struct,
        ),
        (Rex::array(bag(int()), vec![]), K::Array),
        (Rex::bag(b().new_array_of(int()), vec![]), K::Bag),
        // DYNAMIC does not stand in for a fixed kind either.
        (Rex::bag(dynamic(), vec![]), K::Bag),
        (
            Rex::select(int(), scan(), Rex::var(dynamic(), 0, 0)),
            K::Collection,
        ),
        (Rex::lit(string(), Value::from(1)), K::LiteralValue),
        (Rex::lit(int(), Value::from(true)), K::LiteralValue),
        (
            Rex::lit(bag(int()), Value::from(List::from(vec![Value::from(1)]))),
            K::LiteralValue,
        ),
        (
            Rex::lit(
                b().new_array_of(int()),
                Value::from(Bag::from(vec![Value::from(1)])),
            ),
            K::LiteralValue,
        ),
        (
            Rex::lit(s(Static::Float64), Value::from(12345i128)),
            K::LiteralValue,
        ),
        (
            Rex::lit(s(Static::DecimalP(38, 0)), Value::from(1.0)),
            K::LiteralValue,
        ),
        (
            Rex::lit(string(), Value::Blob(Box::new(vec![1]))),
            K::LiteralValue,
        ),
        (Rex::lit(array_of_dynamic(), tuple()), K::LiteralValue),
        // A datetime value has one datetime kind: a TIME is not a DATE.
        (
            Rex::lit(s(Static::Date), Value::from(DateTime::from_hms(1, 2, 3))),
            K::LiteralValue,
        ),
        // A tuple's keys are strings, so it is no MAP<INT, INT>.
        (Rex::lit(int_map, tuple()), K::LiteralValue),
        // A value of type JSON is typed `JSON`, and only a value of type JSON is.
        (Rex::lit(string(), json_value()), K::LiteralValue),
        (
            Rex::lit(s(Static::Struct(StructType::new_any())), json_value()),
            K::LiteralValue,
        ),
        (
            Rex::lit(s(Static::Json), Value::from("{}")),
            K::LiteralValue,
        ),
    ]
    .into_iter()
    .unzip();
    let got = kinds(&Plan::query(Rex::array(array_of_dynamic(), nodes)));
    let expected: Vec<(String, ViolationKind)> = want
        .iter()
        .enumerate()
        .map(|(i, e)| {
            (
                format!("action.rex.values[{i}].type"),
                ViolationKind::KindMismatch { expected: *e },
            )
        })
        .collect();
    assert_eq!(got, expected);
}

#[test]
fn accepts_types_of_the_right_kind() {
    use partiql_types::StructType;
    use partiql_value::{DateTime, Value};
    let scan = || Rel::scan(rel_type(&[("t", dynamic())]), Rex::var(dynamic(), 0, 0));
    let open = b().new_struct(StructType::new_any());
    let nodes = vec![
        Rex::subquery_in(bool_(), scan(), vec![int_lit(1)]),
        // The typer may refine STRUCT to a row.
        Rex::struct_(
            row(&[("a", int())]),
            vec![partiql_ir::StructEntry::new(str_lit("a"), int_lit(1))],
        ),
        Rex::spread(open.clone(), vec![]),
        // A spread with an argument that is not a struct (DYNAMIC, or a scalar) may be DYNAMIC,
        // one beside a row too.
        Rex::spread(dynamic(), vec![Rex::lit(dynamic(), Value::from("any"))]),
        Rex::spread(dynamic(), vec![int_lit(1)]),
        Rex::spread(
            dynamic(),
            vec![
                Rex::struct_(
                    row(&[("a", int())]),
                    vec![partiql_ir::StructEntry::new(str_lit("a"), int_lit(1))],
                ),
                int_lit(1),
            ],
        ),
        Rex::select(b().new_array_of(int()), scan(), int_lit(1)),
        Rex::lit(s(Static::Int64), Value::from(1)),
        Rex::lit(s(Static::DecimalP(38, 0)), Value::from(1)),
        Rex::lit(dynamic(), Value::from("any")),
        Rex::lit(s(Static::Time(0)), Value::from(DateTime::from_hms(1, 2, 3))),
        Rex::lit(
            s(Static::Date),
            Value::from(DateTime::from_ymd(
                2020,
                std::num::NonZeroU8::new(1).unwrap(),
                2,
            )),
        ),
        // A scalar subquery's type is its value's, so any kind fits.
        Rex::subquery(int(), scan(), int_lit(1), true),
        // An absent literal may carry any type.
        Rex::lit(string(), Value::Null),
    ];
    assert_eq!(
        validate(&Plan::query(Rex::array(array_of_dynamic(), nodes))),
        Ok(())
    );
}

/// Literals a typer may type more broadly than their value's own kind are accepted: an integer
/// as a float, a tuple as a map.
#[test]
fn accepts_literals_typed_more_broadly() {
    use partiql_value::{Tuple, Value};
    let mut t = Tuple::new();
    t.insert("a", Value::from(1));
    let map = b().new_map(string(), int()).unwrap();
    let nodes = vec![
        Rex::lit(s(Static::Float64), Value::from(1)),
        Rex::lit(map, Value::from(t)),
        Rex::lit(
            s(Static::Variant(partiql_types::VariantType::new("ion"))),
            Value::from(1),
        ),
        Rex::lit(s(Static::Json), json_value()),
        Rex::lit(dynamic(), json_value()),
        // A VARIANT may hold any value, a value of type JSON too.
        Rex::lit(s(Static::Variant(VariantType::new("json"))), json_value()),
    ];
    assert_eq!(
        validate(&Plan::query(Rex::array(array_of_dynamic(), nodes))),
        Ok(())
    );
}

/// A union may hold any literal, a value of type JSON too: the only violation is the union.
#[test]
fn a_json_literal_typed_as_a_union_is_only_a_union_violation() {
    let union = b().any_of([s(Static::Json), string()]);
    let plan = Plan::query(Rex::array(
        array_of_dynamic(),
        vec![Rex::lit(union, json_value())],
    ));
    assert_eq!(
        kinds(&plan),
        [(
            "action.rex.values[0].type".to_string(),
            ViolationKind::AnyOf
        )]
    );
}

/// A non-scalar subquery builds a collection.
#[test]
fn rejects_a_non_scalar_subquery_of_the_wrong_kind() {
    let scan = Rel::scan(rel_type(&[("t", dynamic())]), Rex::var(dynamic(), 0, 0));
    let plan = Plan::query(Rex::subquery(int(), scan, int_lit(1), false));
    assert_eq!(
        kinds(&plan),
        [(
            "action.rex.type".to_string(),
            ViolationKind::KindMismatch {
                expected: partiql_ir::ExpectedKind::Collection
            }
        )]
    );
}

/// `OUTER` set operations validate, with and without `ALL`.
#[test]
fn accepts_outer_set_operations() {
    assert_eq!(validate(&outer_set_ops(true)), Ok(()));
    assert_eq!(validate(&outer_set_ops(false)), Ok(()));
}

/// `ROW<a: ROW<a: ... INT>>`, `depth` rows deep.
fn deep_row(depth: usize) -> PartiqlShape {
    (0..depth).fold(int(), |t, _| row(&[("a", t)]))
}

/// Validating is linear in the plan's size, also when its rows nest deeply: checking that each
/// nested struct is a row used to compare the whole subtree below it, at every level (about 0.6 s
/// for one 120-deep row in a debug build, so a minute for this plan). The bound fails the old
/// code by a wide margin; this validate takes some 20 ms. The shape comparison's linearity is
/// pinned deterministically, by counting its steps, in `validate.rs`'s unit tests.
#[test]
fn deep_rows_validate_in_linear_time() {
    let deep = deep_row(120);
    let values = (0..100).map(|_| Rex::var(deep.clone(), 0, 0)).collect();
    let plan = Plan::query(Rex::array(array_of_dynamic(), values));
    let start = std::time::Instant::now();
    assert_eq!(validate(&plan), Ok(()));
    let elapsed = start.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "validate took {elapsed:?}"
    );
}

/// Only a struct with exactly the constraints of `StructType::new_row` is a row: a field list
/// that is open, unordered, without `DuplicateAttrs(true)` or with another constraint added is
/// not, nor are the row's flags with a field set instead of a field list, also when nested in a
/// row.
#[test]
fn only_the_canonical_row_is_accepted() {
    use StructConstraint::*;
    let fields = || vec![StructField::new("a", int())];
    let with =
        |cs: Vec<StructConstraint>| b().new_struct(StructType::new(cs.into_iter().collect()));
    let no_dup = with(vec![Open(false), Ordered(true), FieldList(fields())]);
    let dup_false = with(vec![
        Open(false),
        Ordered(true),
        DuplicateAttrs(false),
        FieldList(fields()),
    ]);
    let extra = with(vec![
        Open(false),
        Ordered(true),
        DuplicateAttrs(true),
        FieldList(fields()),
        Fields([StructField::new("b", int())].into_iter().collect()),
    ]);
    let open = with(vec![
        Open(true),
        Ordered(true),
        DuplicateAttrs(true),
        FieldList(fields()),
    ]);
    let unordered = with(vec![
        Open(false),
        Ordered(false),
        DuplicateAttrs(true),
        FieldList(fields()),
    ]);
    let field_set = with(vec![
        Open(false),
        Ordered(true),
        DuplicateAttrs(true),
        Fields(fields().into_iter().collect()),
    ]);
    let nested = row(&[("x", no_dup.clone())]);
    let plan = Plan::query(Rex::array(
        array_of_dynamic(),
        vec![
            Rex::var(no_dup, 0, 0),
            Rex::var(dup_false, 0, 0),
            Rex::var(extra, 0, 0),
            Rex::var(open, 0, 0),
            Rex::var(unordered, 0, 0),
            Rex::var(field_set, 0, 0),
            Rex::var(nested, 0, 0),
            Rex::var(deep_row(3), 0, 0),
        ],
    ));
    assert_eq!(
        kinds(&plan),
        [
            ("action.rex.values[0].type", ViolationKind::NoCanonicalForm),
            ("action.rex.values[1].type", ViolationKind::NoCanonicalForm),
            ("action.rex.values[2].type", ViolationKind::NoCanonicalForm),
            ("action.rex.values[3].type", ViolationKind::NoCanonicalForm),
            ("action.rex.values[4].type", ViolationKind::NoCanonicalForm),
            ("action.rex.values[5].type", ViolationKind::NoCanonicalForm),
            (
                "action.rex.values[6].type.fields[0:x]",
                ViolationKind::NoCanonicalForm
            ),
        ]
        .map(|(p, k)| (p.to_string(), k))
    );
}

/// The validator and the printer recognise a row by the constraints `StructType::new_row` gives
/// it (`is_canonical_struct` in `print.rs`). If `new_row` changes them, this fails: update
/// `is_canonical_struct` with it.
#[test]
fn new_row_has_the_constraints_the_row_check_expects() {
    use StructConstraint::*;
    let fields = vec![
        StructField::new("a", int()),
        StructField::new("b", string()),
    ];
    let expected = StructType::new(
        [
            Open(false),
            Ordered(true),
            DuplicateAttrs(true),
            FieldList(fields.clone()),
        ]
        .into_iter()
        .collect(),
    );
    assert_eq!(StructType::new_row(fields), expected);
    assert!(StructType::new_any().constraints().is_empty());
}

/// The cast check compares a cast's type with its target in time linear in their size, also
/// when a deep row sits in a union or in a struct that is not a row: `==` on shapes hashes the
/// whole subtree below each nested struct, so comparing two deep rows with it took time
/// quadratic in their depth (about 0.1 s per cast at 400 levels in a debug build, so tens of
/// seconds for this plan; this validate takes some 2 s).
#[test]
fn deep_cast_types_compare_in_linear_time() {
    use StructConstraint::*;
    let deep = deep_row(400);
    let in_struct = b().new_struct(StructType::new(
        [
            Open(false),
            Fields([StructField::new("w", deep.clone())].into_iter().collect()),
        ]
        .into_iter()
        .collect(),
    ));
    let in_union = b().any_of([int(), deep.clone()]);
    let casts = [deep, in_struct, in_union]
        .iter()
        .flat_map(|ty| (0..150).map(|_| Rex::cast(ty.clone(), str_lit("x"), ty.clone())))
        .collect();
    let plan = Plan::query(Rex::array(array_of_dynamic(), casts));
    let start = std::time::Instant::now();
    let violations = partiql_ir::validate_with_max_depth(&plan, 1_000).unwrap_err();
    let elapsed = start.elapsed();
    // The union and the non-row struct are reported, but no cast type differs from its target.
    assert!(violations
        .iter()
        .all(|v| *v.kind() != ViolationKind::CastTypeNotTarget));
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "validate took {elapsed:?}"
    );
}

/// The cast check agrees with `==` on every pair of a set of shapes that differ in field names,
/// field order, field count, optional fields, nullability, nesting, collection kind, struct kind
/// (row, `STRUCT`, a non-canonical struct) and the order of set elements (union members, struct
/// constraints and field sets).
#[test]
fn cast_check_agrees_with_shape_equality() {
    use StructConstraint::*;
    let nn_int = || b().new_non_nullable_static(Static::Int32);
    let fields_struct = |name: &str| {
        b().new_struct(StructType::new(
            [
                Open(false),
                Fields(
                    [StructField::new(name, row(&[("a", int())]))]
                        .into_iter()
                        .collect(),
                ),
            ]
            .into_iter()
            .collect(),
        ))
    };
    let optional_row = b().new_struct(StructType::new_row([StructField::new_optional("a", int())]));
    let fields_set = |fields: &[(&str, PartiqlShape)]| {
        b().new_struct(StructType::new(
            [
                Open(false),
                Fields(
                    fields
                        .iter()
                        .map(|(n, t)| StructField::new(n, t.clone()))
                        .collect(),
                ),
            ]
            .into_iter()
            .collect(),
        ))
    };
    let shapes = vec![
        dynamic(),
        int(),
        nn_int(),
        string(),
        row(&[]),
        row(&[("a", int())]),
        row(&[("b", int())]),
        row(&[("a", string())]),
        row(&[("a", nn_int())]),
        row(&[("a", int()), ("b", int())]),
        row(&[("b", int()), ("a", int())]),
        row(&[("a", int()), ("a", int())]),
        optional_row,
        row(&[("a", row(&[("a", int())]))]),
        row(&[("a", row(&[("b", int())]))]),
        row(&[("a", row(&[("a", row(&[("a", int())]))]))]),
        b().new_struct(StructType::new_any()),
        b().new_struct_of_dyn(),
        fields_struct("x"),
        fields_struct("y"),
        bag(int()),
        bag(row(&[("a", int())])),
        bag(row(&[("b", int())])),
        b().new_array_of(row(&[("a", int())])),
        b().new_map(string(), row(&[("a", int())])).unwrap(),
        b().new_map(string(), row(&[("b", int())])).unwrap(),
        // Sets: unions and the field set of a struct that is not a row, in either order.
        b().any_of([int(), string()]),
        b().any_of([string(), int()]),
        b().any_of([int(), row(&[("a", int())])]),
        b().any_of([int(), row(&[("b", int())])]),
        b().any_of([row(&[("a", int())]), row(&[("b", int())])]),
        b().any_of([row(&[("b", int())]), row(&[("a", int())])]),
        fields_set(&[("a", int()), ("b", string())]),
        fields_set(&[("b", string()), ("a", int())]),
        fields_set(&[("a", int()), ("b", int())]),
        fields_set(&[("a", fields_set(&[("a", int())]))]),
        fields_set(&[("a", fields_set(&[("b", int())]))]),
        // Out of order, with a set nested in an element that is itself reordered.
        fields_set(&[
            ("a", fields_set(&[("x", int()), ("y", string())])),
            ("b", int()),
        ]),
        fields_set(&[
            ("b", int()),
            ("a", fields_set(&[("y", string()), ("x", int())])),
        ]),
        b().any_of([int(), fields_set(&[("x", int()), ("y", string())])]),
        b().any_of([fields_set(&[("y", string()), ("x", int())]), int()]),
        b().new_struct(StructType::new(
            [Open(true), Ordered(true)].into_iter().collect(),
        )),
        b().new_struct(StructType::new(
            [Ordered(true), Open(true)].into_iter().collect(),
        )),
        b().new_struct(StructType::new([Open(true)].into_iter().collect())),
        // A reordered union inside an out-of-order field set.
        fields_set(&[("a", b().any_of([int(), string()])), ("b", int())]),
        fields_set(&[("b", int()), ("a", b().any_of([string(), int()]))]),
        // A row built with its constraints in another order, inside an out-of-order union.
        b().any_of([int(), row(&[("a", int())])]),
        b().any_of([
            b().new_struct(StructType::new(
                [
                    FieldList(vec![StructField::new("a", int())]),
                    DuplicateAttrs(true),
                    Ordered(true),
                    Open(false),
                ]
                .into_iter()
                .collect(),
            )),
            int(),
        ]),
    ];
    for ty in &shapes {
        for target in &shapes {
            let plan = Plan::query(Rex::cast(ty.clone(), str_lit("x"), target.clone()));
            let mismatch = validate(&plan).err().is_some_and(|v| {
                v.iter()
                    .any(|v| *v.kind() == ViolationKind::CastTypeNotTarget)
            });
            assert_eq!(mismatch, ty != target, "{ty:?} as {target:?}");
        }
    }
}
