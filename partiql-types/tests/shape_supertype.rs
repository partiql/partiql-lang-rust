//! Tests for `UNKNOWN` (`PartiqlShape::Undefined`, the static type of `NULL` and `MISSING`) as
//! the bottom of the lattice, and for `common_supertype`.

use partiql_types::lattice::{can_coerce, common_supertype, implicit_coercion, Coercion};
use partiql_types::{
    ArrayType, BagType, IntervalQualifier, IntervalType, PartiqlNoIdShapeBuilder, PartiqlShape,
    PartiqlShapeBuilder, ShapeKind as K, Static, StructConstraint, StructField, StructType,
    VariantType,
};

fn undefined() -> PartiqlShape {
    PartiqlShape::Undefined
}

fn row(fields: &[(&str, Static)]) -> PartiqlShape {
    PartiqlShape::of(Static::Struct(StructType::new_row(
        fields
            .iter()
            .map(|(n, t)| StructField::new(n, PartiqlShape::of(t.clone()))),
    )))
}

/// The supertype of several types, folded pairwise; `None` when a pair has none. (A typer's
/// `CASE` / `COALESCE` result adds a further step on top, see `common_supertype`.)
fn fold(types: &[PartiqlShape]) -> Option<PartiqlShape> {
    let mut it = types.iter();
    let first = it.next()?.clone();
    it.try_fold(first, |acc, t| common_supertype(&acc, t))
}

fn sample() -> Vec<PartiqlShape> {
    vec![
        PartiqlShape::Dynamic,
        PartiqlShape::of(Static::Bool),
        PartiqlShape::of(Static::Int8),
        PartiqlShape::of(Static::Int32),
        PartiqlShape::of(Static::Int64),
        PartiqlShape::of(Static::NumericP(10, 2)),
        PartiqlShape::of(Static::DecimalP(5, 2)),
        PartiqlShape::of(Static::Float32),
        PartiqlShape::of(Static::Float64),
        PartiqlShape::of(Static::StringFixed(3)),
        PartiqlShape::of(Static::StringVarying(5)),
        PartiqlShape::of(Static::String),
        PartiqlShape::of(Static::Blob(4)),
        PartiqlShape::of(Static::Clob(8)),
        PartiqlShape::of(Static::Date),
        PartiqlShape::of(Static::Time(3)),
        PartiqlShape::of(Static::TimeTz(3)),
        PartiqlShape::of(Static::Timestamp(6)),
        PartiqlShape::of(Static::TimestampTz(6)),
        PartiqlShape::of(Static::Array(ArrayType::new(Box::new(PartiqlShape::of(
            Static::Int32,
        ))))),
        PartiqlShape::of(Static::Bag(BagType::new(Box::new(PartiqlShape::of(
            Static::Int32,
        ))))),
        row(&[("a", Static::Int32)]),
        PartiqlShape::of(Static::Struct(StructType::new_any())),
    ]
}

/// An `UNKNOWN` argument coerces to every parameter, with no cast.
#[test]
fn undefined_coerces_to_every_kind_without_a_cast() {
    assert_eq!(undefined().kind(), Some(K::Unknown));
    for k in K::ALL.iter().copied() {
        assert!(can_coerce(K::Unknown, k), "{k}");
        assert_eq!(
            implicit_coercion(K::Unknown, k),
            Some(Coercion::Absent),
            "{k}"
        );
    }
}

#[test]
fn implicit_coercion_rules() {
    assert_eq!(
        implicit_coercion(K::Integer, K::Integer),
        Some(Coercion::Exact)
    );
    assert_eq!(
        implicit_coercion(K::Integer, K::BigInt),
        Some(Coercion::Cast)
    );
    assert_eq!(
        implicit_coercion(K::Double, K::TinyInt),
        Some(Coercion::Cast)
    );
    assert_eq!(
        implicit_coercion(K::Integer, K::Dynamic),
        Some(Coercion::Cast)
    );
    assert_eq!(implicit_coercion(K::Integer, K::String), None);
    assert_eq!(implicit_coercion(K::Dynamic, K::Integer), None);
}

/// `supertype(T, UNKNOWN) = supertype(UNKNOWN, T) = T`.
#[test]
fn undefined_is_the_bottom_of_the_supertype() {
    for t in sample() {
        assert_eq!(common_supertype(&t, &undefined()), Some(t.clone()), "{t}");
        assert_eq!(common_supertype(&undefined(), &t), Some(t.clone()), "{t}");
    }
    assert_eq!(
        common_supertype(&undefined(), &undefined()),
        Some(undefined())
    );
}

/// `CASE WHEN c THEN 1 ELSE NULL END` is `INTEGER`: the literal `1` is `INTEGER` (it fits in 32
/// bits) and `NULL` is `UNKNOWN`, the bottom. (A typer that skips the `NULL` literal reaches the
/// same result.)
#[test]
fn case_then_1_else_null_is_integer() {
    let int = PartiqlShape::of(Static::Int32);
    assert_eq!(fold(&[int.clone(), undefined()]), Some(int.clone()));
    assert_eq!(fold(&[undefined(), int.clone()]), Some(int.clone()));
    // `COALESCE(NULL, 1, NULL)`.
    assert_eq!(fold(&[undefined(), int.clone(), undefined()]), Some(int));
    // The bottom with itself. (A typer should type a `CASE` whose branches are all absent
    // literals as `DYNAMIC`, in its result step.)
    assert_eq!(fold(&[undefined(), undefined()]), Some(undefined()));
}

#[test]
fn dynamic_absorbs() {
    for t in sample() {
        if t.kind() == Some(K::Dynamic) {
            continue;
        }
        assert_eq!(
            common_supertype(&t, &PartiqlShape::Dynamic),
            Some(PartiqlShape::Dynamic)
        );
        assert_eq!(
            common_supertype(&PartiqlShape::Dynamic, &t),
            Some(PartiqlShape::Dynamic)
        );
    }
}

#[test]
fn widening_table() {
    let cases: Vec<(Static, Static, Option<Static>)> = vec![
        // Numbers.
        (Static::Int8, Static::Int16, Some(Static::Int16)),
        (Static::Int32, Static::Int64, Some(Static::Int64)),
        (Static::Int8, Static::Float64, Some(Static::Float64)),
        (Static::Int64, Static::Float32, Some(Static::Float32)),
        (
            Static::DecimalP(5, 2),
            Static::Int32,
            Some(Static::DecimalP(12, 2)),
        ),
        (
            Static::Int32,
            Static::DecimalP(5, 2),
            Some(Static::DecimalP(12, 2)),
        ),
        (
            Static::Int8,
            Static::NumericP(2, 1),
            Some(Static::NumericP(4, 1)),
        ),
        (
            Static::NumericP(5, 2),
            Static::DecimalP(3, 1),
            Some(Static::DecimalP(5, 2)),
        ),
        (
            Static::DecimalP(10, 2),
            Static::Float32,
            Some(Static::Float32),
        ),
        (Static::Float32, Static::Float64, Some(Static::Float64)),
        // Decimal merge, capped at 38, signed when the scale exceeds the precision.
        (
            Static::DecimalP(38, 0),
            Static::DecimalP(38, 10),
            Some(Static::DecimalP(38, 10)),
        ),
        (
            Static::DecimalP(1, 2),
            Static::DecimalP(1, 2),
            Some(Static::DecimalP(1, 2)),
        ),
        (
            Static::DecimalP(1, 2),
            Static::DecimalP(3, 0),
            Some(Static::DecimalP(5, 2)),
        ),
        // Text.
        (
            Static::StringFixed(3),
            Static::StringVarying(5),
            Some(Static::StringVarying(5)),
        ),
        (
            Static::StringFixed(7),
            Static::StringVarying(5),
            Some(Static::StringVarying(7)),
        ),
        (Static::StringFixed(2), Static::String, Some(Static::String)),
        (
            Static::StringVarying(4),
            Static::Clob(2),
            Some(Static::Clob(4)),
        ),
        (
            Static::String,
            Static::Clob(10),
            Some(Static::Clob(i32::MAX as usize)),
        ),
        (Static::Blob(4), Static::Blob(9), Some(Static::Blob(9))),
        (Static::Blob(4), Static::Clob(9), None),
        // Datetime.
        (
            Static::Date,
            Static::Timestamp(3),
            Some(Static::Timestamp(3)),
        ),
        (
            Static::Date,
            Static::TimestampTz(3),
            Some(Static::TimestampTz(3)),
        ),
        (Static::Time(2), Static::TimeTz(5), Some(Static::TimeTz(5))),
        (
            Static::Timestamp(6),
            Static::TimestampTz(3),
            Some(Static::TimestampTz(6)),
        ),
        (Static::Date, Static::Time(3), None),
        (Static::Time(3), Static::Timestamp(3), None),
        (Static::TimeTz(3), Static::Time(3), Some(Static::TimeTz(3))),
        // No widening across families.
        (Static::Bool, Static::Int32, None),
        (Static::Int32, Static::String, None),
    ];
    for (a, b, expected) in cases {
        let got = common_supertype(&PartiqlShape::of(a.clone()), &PartiqlShape::of(b.clone()));
        assert_eq!(
            got,
            expected.clone().map(PartiqlShape::of),
            "{a:?} with {b:?}"
        );
    }
}

#[test]
fn collections_and_rows() {
    let int = || PartiqlShape::of(Static::Int32);
    let array = |e: PartiqlShape| PartiqlShape::of(Static::Array(ArrayType::new(Box::new(e))));
    let bag = |e: PartiqlShape| PartiqlShape::of(Static::Bag(BagType::new(Box::new(e))));
    // Element-wise.
    assert_eq!(
        common_supertype(&array(int()), &array(PartiqlShape::of(Static::Int64))),
        Some(array(PartiqlShape::of(Static::Int64)))
    );
    assert_eq!(
        common_supertype(&array(int()), &array(PartiqlShape::of(Static::String))),
        None
    );
    // `ARRAY` widens to a `BAG` of its element, and the bag merge computes the element
    // supertype.
    assert_eq!(
        common_supertype(&array(int()), &bag(int())),
        Some(bag(int()))
    );
    assert_eq!(
        common_supertype(&array(int()), &bag(PartiqlShape::of(Static::Int64))),
        Some(bag(PartiqlShape::of(Static::Int64)))
    );
    // Rows merge field by field; differing names become `_`.
    assert_eq!(
        common_supertype(&row(&[("a", Static::Int32)]), &row(&[("b", Static::Int64)])),
        Some(row(&[("_", Static::Int64)]))
    );
    assert_eq!(
        common_supertype(
            &row(&[("a", Static::Int32), ("b", Static::String)]),
            &row(&[("a", Static::Int8), ("b", Static::String)])
        ),
        Some(row(&[("a", Static::Int32), ("b", Static::String)]))
    );
    assert_eq!(
        common_supertype(&row(&[("a", Static::Int32)]), &row(&[])),
        None
    );
    // A closed struct with an unordered field set merges with another closed struct by field
    // name, also when the sets were built in another order.
    let closed = |fields: Vec<StructField>| {
        PartiqlShape::of(Static::Struct(StructType::new(
            [
                StructConstraint::Open(false),
                StructConstraint::Fields(fields.into_iter().collect()),
            ]
            .into(),
        )))
    };
    let ab = closed(vec![
        StructField::new("a", int()),
        StructField::new("b", PartiqlShape::of(Static::String)),
    ]);
    let ba = closed(vec![
        StructField::new("b", PartiqlShape::of(Static::String)),
        StructField::new("a", int()),
    ]);
    assert_eq!(common_supertype(&ab, &ba), Some(ab.clone()));
    assert_eq!(
        common_supertype(
            &closed(vec![StructField::new("a", int())]),
            &row(&[("a", Static::Int64)])
        ),
        Some(closed(vec![StructField::new(
            "a",
            PartiqlShape::of(Static::Int64)
        )]))
    );
    // Different field names: no supertype.
    assert_eq!(
        common_supertype(
            &closed(vec![StructField::new("a", int())]),
            &closed(vec![StructField::new("b", int())])
        ),
        None
    );
    // Equal structs from an id-generating builder, or differing only in a field's
    // nullability, merge structurally (node ids and nullability are not compared).
    let mut ids = PartiqlShapeBuilder::default();
    let with_ids = |b: &mut PartiqlShapeBuilder, nn: bool| {
        let a = if nn {
            b.new_non_nullable_static(Static::Int32)
        } else {
            b.new_static(Static::Int32)
        };
        let fields = [StructField::new("a", a)].into_iter().collect();
        b.new_struct(StructType::new(
            [
                StructConstraint::Open(false),
                StructConstraint::Fields(fields),
            ]
            .into(),
        ))
    };
    let (x, y) = (with_ids(&mut ids, false), with_ids(&mut ids, false));
    assert_ne!(x, y);
    assert_eq!(
        common_supertype(&x, &y),
        Some(closed(vec![StructField::new("a", int())]))
    );
    let (nn, n) = (with_ids(&mut ids, true), with_ids(&mut ids, false));
    assert_eq!(
        common_supertype(&nn, &n),
        Some(closed(vec![StructField::new("a", int())]))
    );
    // An optional field stays optional.
    let opt = PartiqlShape::of(Static::Struct(StructType::new_row([
        StructField::new_optional("a", int()),
    ])));
    let merged = common_supertype(&opt, &row(&[("a", Static::Int64)])).unwrap();
    assert_eq!(
        merged,
        PartiqlShape::of(Static::Struct(StructType::new_row([
            StructField::new_optional("a", PartiqlShape::of(Static::Int64))
        ])))
    );
    // `ROW` and `STRUCT` have no supertype; two open structs give an open struct with no
    // declared fields.
    let open = PartiqlShape::of(Static::Struct(StructType::new_any()));
    assert_eq!(common_supertype(&row(&[]), &open), None);
    assert_eq!(common_supertype(&open, &open), Some(open.clone()));
}

#[test]
fn shapes_without_a_kind_have_no_supertype_except_with_the_bottom() {
    let int = PartiqlShape::of(Static::Int32);
    let union =
        PartiqlNoIdShapeBuilder::default().any_of([int.clone(), PartiqlShape::of(Static::String)]);
    assert_eq!(common_supertype(&union, &int), None);
    assert_eq!(common_supertype(&PartiqlShape::of(Static::Int), &int), None);
    // The bottom holds for every shape.
    assert_eq!(
        common_supertype(&PartiqlShape::of(Static::Decimal), &undefined()),
        Some(PartiqlShape::of(Static::Decimal))
    );
    assert_eq!(common_supertype(&undefined(), &union), Some(union.clone()));
}

/// The supertype's kind does not depend on the order of the operands (widening is tried in
/// both directions).
#[test]
fn supertype_kind_is_symmetric() {
    let all = sample();
    for a in &all {
        for b in &all {
            let ab = common_supertype(a, b).map(|t| t.kind());
            let ba = common_supertype(b, a).map(|t| t.kind());
            assert_eq!(ab, ba, "{a} with {b}");
        }
    }
}

/// Every type admits the absent values, so every supertype is nullable, whatever the inputs.
#[test]
fn supertypes_are_nullable() {
    let mut b = PartiqlNoIdShapeBuilder::default();
    let non_null_int = b.new_non_nullable_static(Static::Int32);
    let non_null_bool = b.new_non_nullable_static(Static::Bool);
    let nullable = |t: Option<PartiqlShape>| match t {
        Some(PartiqlShape::Static(st)) => st.is_nullable(),
        other => panic!("{other:?}"),
    };
    assert!(nullable(common_supertype(&non_null_int, &undefined())));
    assert!(nullable(common_supertype(&undefined(), &non_null_int)));
    assert!(nullable(common_supertype(
        &non_null_bool,
        &PartiqlShape::of(Static::Bool)
    )));
    assert!(nullable(common_supertype(
        &PartiqlShape::of(Static::Bool),
        &non_null_bool
    )));
    assert!(nullable(common_supertype(&non_null_int, &non_null_int)));
    assert!(nullable(common_supertype(
        &non_null_int,
        &PartiqlShape::of(Static::Int64)
    )));
}

/// `JSON` is its own supertype and has none with any other kind but the bottom and `DYNAMIC`.
#[test]
fn json_supertype() {
    let json = PartiqlShape::of(Static::Json);
    assert_eq!(common_supertype(&json, &json), Some(json.clone()));
    let non_null = PartiqlShapeBuilder::default().new_non_nullable_static(Static::Json);
    assert_eq!(common_supertype(&non_null, &non_null), Some(json.clone()));
    for other in sample() {
        if other == PartiqlShape::Dynamic {
            continue;
        }
        assert_eq!(common_supertype(&json, &other), None, "{other}");
        assert_eq!(common_supertype(&other, &json), None, "{other}");
    }
    assert_eq!(
        common_supertype(
            &json,
            &PartiqlShape::of(Static::Variant(VariantType::new("json")))
        ),
        None
    );
    assert_eq!(common_supertype(&json, &undefined()), Some(json.clone()));
    assert_eq!(common_supertype(&undefined(), &json), Some(json.clone()));
    assert_eq!(
        common_supertype(&json, &PartiqlShape::Dynamic),
        Some(PartiqlShape::Dynamic)
    );
    assert_eq!(implicit_coercion(K::Json, K::Json), Some(Coercion::Exact));
    assert_eq!(implicit_coercion(K::String, K::Json), None);
}

/// The encoding is part of a `VARIANT` type, so two encodings have no common supertype; one
/// encoding is its own supertype, and the bottom still gives the other side.
#[test]
fn variant_supertype_follows_its_encoding() {
    let ion = PartiqlShape::of(Static::Variant(VariantType::new("ion")));
    let json = PartiqlShape::of(Static::Variant(VariantType::new("json")));
    assert_ne!(ion, json);
    assert_eq!(common_supertype(&ion, &ion), Some(ion.clone()));
    assert_eq!(common_supertype(&ion, &json), None);
    assert_eq!(common_supertype(&json, &ion), None);
    assert_eq!(common_supertype(&ion, &undefined()), Some(ion.clone()));
    assert_eq!(
        common_supertype(&ion, &PartiqlShape::Dynamic),
        Some(PartiqlShape::Dynamic)
    );
}

fn map(k: Static, v: Static) -> PartiqlShape {
    PartiqlNoIdShapeBuilder::default()
        .new_map(PartiqlShape::of(k), PartiqlShape::of(v))
        .unwrap()
}

fn interval(q: IntervalQualifier, p: usize, f: usize) -> PartiqlShape {
    PartiqlShape::of(Static::Interval(IntervalType::new(q, p, f)))
}

fn open(fields: &[(&str, Static)]) -> PartiqlShape {
    PartiqlShape::of(Static::Struct(StructType::new(
        [
            StructConstraint::Open(true),
            StructConstraint::Fields(
                fields
                    .iter()
                    .map(|(n, t)| StructField::new(n, PartiqlShape::of(t.clone())))
                    .collect(),
            ),
        ]
        .into(),
    )))
}

/// `common_supertype(a, b) == expected` and `common_supertype(b, a) == expected`.
fn both_orders(a: &PartiqlShape, b: &PartiqlShape, expected: Option<PartiqlShape>) {
    assert_eq!(common_supertype(a, b), expected, "{a} with {b}");
    assert_eq!(common_supertype(b, a), expected, "{b} with {a}");
}

/// Same-kind shapes merge their parameters whatever the order of the operands: a MAP merges its
/// key and value types, an interval takes the widest qualifier and the larger precisions, and two
/// open structs give an open struct with no declared fields.
#[test]
fn same_kind_supertype_merges_parameters_in_either_order() {
    use IntervalQualifier as Q;
    both_orders(
        &map(Static::String, Static::Int32),
        &map(Static::String, Static::Int64),
        Some(map(Static::String, Static::Int64)),
    );
    both_orders(
        &map(Static::String, Static::Int32),
        &map(Static::String, Static::String),
        None,
    );
    both_orders(
        &interval(Q::Day, 2, 0),
        &interval(Q::HourToMinute, 3, 0),
        Some(interval(Q::DayToMinute, 3, 0)),
    );
    both_orders(
        &interval(Q::Minute, 2, 0),
        &interval(Q::Second, 2, 6),
        Some(interval(Q::MinuteToSecond, 2, 6)),
    );
    both_orders(
        &interval(Q::Year, 4, 0),
        &interval(Q::Month, 2, 0),
        Some(interval(Q::YearToMonth, 4, 0)),
    );
    both_orders(
        &open(&[("a", Static::Int32)]),
        &open(&[("b", Static::String)]),
        Some(PartiqlShape::of(Static::Struct(StructType::new_any()))),
    );
}

/// The full supertype, not only its kind, does not depend on the order of the operands, also for
/// maps, intervals, open structs with declared fields and closed field sets.
#[test]
fn supertype_is_symmetric() {
    use IntervalQualifier as Q;
    let mut all = sample();
    all.extend([
        map(Static::String, Static::Int32),
        map(Static::String, Static::Int64),
        map(Static::String, Static::String),
        interval(Q::Day, 2, 0),
        interval(Q::HourToMinute, 3, 0),
        interval(Q::Second, 2, 6),
        interval(Q::YearToMonth, 4, 0),
        open(&[("a", Static::Int32)]),
        open(&[("b", Static::String)]),
        PartiqlShape::of(Static::Struct(StructType::new(
            [
                StructConstraint::Open(false),
                StructConstraint::Fields(
                    [StructField::new("a", PartiqlShape::of(Static::Int8))].into(),
                ),
            ]
            .into(),
        ))),
        row(&[("b", Static::Int64)]),
        PartiqlShape::of(Static::Variant(VariantType::new("ion"))),
        PartiqlShape::of(Static::Variant(VariantType::new("json"))),
        undefined(),
    ]);
    for a in &all {
        for b in &all {
            assert_eq!(
                common_supertype(a, b),
                common_supertype(b, a),
                "{a} with {b}"
            );
        }
    }
}

/// A nested element or field stays non-nullable when both inputs are (SQL:2023 7.17 SR 19); the
/// top level is always nullable.
#[test]
fn nested_nullability_follows_the_inputs() {
    let mut b = PartiqlNoIdShapeBuilder::default();
    let nn = b.new_non_nullable_static(Static::Int32);
    let row_of = |t: PartiqlShape| {
        PartiqlShape::of(Static::Struct(StructType::new_row([StructField::new(
            "a", t,
        )])))
    };
    let array_of = |t: PartiqlShape| PartiqlShape::of(Static::Array(ArrayType::new(Box::new(t))));
    assert_eq!(
        common_supertype(&row_of(nn.clone()), &row_of(nn.clone())),
        Some(row_of(nn.clone()))
    );
    assert_eq!(
        common_supertype(
            &row_of(nn.clone()),
            &row_of(PartiqlShape::of(Static::Int32))
        ),
        Some(row_of(PartiqlShape::of(Static::Int32)))
    );
    assert_eq!(
        common_supertype(&array_of(nn.clone()), &array_of(nn.clone())),
        Some(array_of(nn.clone()))
    );
    // A non-nullable element with the bottom is nullable: the bottom is an absent value.
    assert_eq!(
        common_supertype(&array_of(nn.clone()), &array_of(undefined())),
        Some(array_of(PartiqlShape::of(Static::Int32)))
    );
}

/// Deeply nested shapes give `None` instead of overflowing the stack.
#[test]
fn deep_nesting_gives_none() {
    let nest = |depth: usize| {
        let mut t = PartiqlShape::of(Static::Int32);
        for _ in 0..depth {
            t = PartiqlShape::of(Static::Array(ArrayType::new(Box::new(t))));
        }
        t
    };
    let shallow = nest(100);
    assert_eq!(common_supertype(&shallow, &shallow), Some(shallow.clone()));
    let deep = nest(1_000);
    assert_eq!(common_supertype(&deep, &deep), None);
    // The bottom gives the other shape however deep it is, also as a nested element.
    assert_eq!(common_supertype(&deep, &undefined()), Some(deep.clone()));
    let array_of = |t: PartiqlShape| PartiqlShape::of(Static::Array(ArrayType::new(Box::new(t))));
    assert_eq!(
        common_supertype(&array_of(deep.clone()), &array_of(undefined())),
        Some(array_of(deep.clone()))
    );
}

/// A by-name merge of closed field sets prints the same in either order.
#[test]
fn by_name_merge_is_canonical() {
    let closed = |fields: &[(&str, Static)]| {
        PartiqlShape::of(Static::Struct(StructType::new(
            [
                StructConstraint::Open(false),
                StructConstraint::Fields(
                    fields
                        .iter()
                        .map(|(n, t)| StructField::new(n, PartiqlShape::of(t.clone())))
                        .collect(),
                ),
            ]
            .into(),
        )))
    };
    let ab = closed(&[("a", Static::Int32), ("b", Static::String)]);
    let ba = closed(&[("b", Static::String), ("a", Static::Int64)]);
    let (x, y) = (
        common_supertype(&ab, &ba).unwrap(),
        common_supertype(&ba, &ab).unwrap(),
    );
    assert_eq!(format!("{x:?}"), format!("{y:?}"));
}
