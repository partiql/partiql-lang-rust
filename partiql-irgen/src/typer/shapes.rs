//! Shape construction and the collapsing rules of the typer.
//!
//! The typer's shapes have no unions and no nullability: a set of several distinct types
//! collapses to `DYNAMIC`. Every shape is built without a node id, so equality is structural.

use partiql_types::{
    ArrayType, BagType, MapType, PartiqlNoIdShapeBuilder, PartiqlShape, ShapeKind, Static,
    StructField,
};

/// A builder of shapes without node ids (so equality is structural).
pub(crate) fn builder() -> PartiqlNoIdShapeBuilder {
    PartiqlNoIdShapeBuilder::default()
}

/// Whether the shape's kind is `DYNAMIC` or `VARIANT`: one whose values are only known at
/// run time.
pub(crate) fn is_dynamic(shape: &PartiqlShape) -> bool {
    matches!(shape.kind(), Some(ShapeKind::Dynamic | ShapeKind::Variant))
}

/// The fields of a `ROW`, in order; `None` for any other shape.
pub(crate) fn row_fields(shape: &PartiqlShape) -> Option<Vec<(&str, &PartiqlShape)>> {
    match (shape.kind(), shape) {
        (Some(ShapeKind::Row), PartiqlShape::Static(st)) => match st.ty() {
            Static::Struct(s) => Some(s.fields().map(|f| (f.name(), f.ty())).collect()),
            _ => None,
        },
        _ => None,
    }
}

/// The type of one value a FROM source ranges over: a collection's element; `DYNAMIC` for
/// `DYNAMIC`; any other value is ranged over as itself.
pub(crate) fn source_element(shape: &PartiqlShape) -> PartiqlShape {
    match shape.kind() {
        Some(ShapeKind::Dynamic) => PartiqlShape::Dynamic,
        Some(ShapeKind::Array | ShapeKind::Bag) => shape
            .element_type()
            .cloned()
            .unwrap_or(PartiqlShape::Dynamic),
        _ => shape.clone(),
    }
}

/// A catalog schema in the typer's type set: built without ids and nullable; a union collapses
/// to its single (normalized) member or `DYNAMIC`; a closed struct without optional fields is a
/// `ROW` of its fields in order, any other struct a `STRUCT`; a type without a counterpart in
/// the set (unbounded `INT`, unparameterized `DECIMAL`, the legacy `DateTime`, graphs) is
/// `DYNAMIC`. Shapes already in the set (rows built with `StructType::new_row`, for one) come
/// back equal, unspecified-parameter flags kept.
pub(crate) fn normalize(shape: &PartiqlShape) -> PartiqlShape {
    let st = match shape {
        PartiqlShape::Static(st) => st,
        PartiqlShape::AnyOf(any) => {
            let members: Vec<PartiqlShape> = any.types().map(normalize).collect();
            return any_of(&members);
        }
        PartiqlShape::Undefined => return PartiqlShape::Undefined,
        _ => return PartiqlShape::Dynamic,
    };
    let ty = match st.ty() {
        Static::Int | Static::Decimal | Static::DateTime | Static::Graph() => {
            return PartiqlShape::Dynamic
        }
        Static::Struct(s) if s.is_closed() && s.fields().all(|f| !f.is_optional()) => {
            let fields: Vec<(String, PartiqlShape)> = s
                .fields()
                .map(|f| (f.name().to_string(), normalize(f.ty())))
                .collect();
            return builder().new_row(fields.iter().map(|(n, t)| StructField::new(n, t.clone())));
        }
        Static::Struct(_) => return builder().new_struct_of_dyn(),
        Static::Array(a) => Static::Array(ArrayType::new(Box::new(normalize(a.element_type())))),
        Static::Bag(b) => Static::Bag(BagType::new(Box::new(normalize(b.element_type())))),
        Static::Map(m) => match MapType::new(normalize(m.key_type()), normalize(m.value_type())) {
            Ok(m) => Static::Map(m),
            Err(_) => return PartiqlShape::Dynamic,
        },
        other => other.clone(),
    };
    builder().new_static_with_params(ty, *st.params())
}

/// The plan-size units of `len` bytes of text ([`crate::TEXT_UNIT_BYTES`] bytes a unit).
pub(crate) fn text_units(len: usize) -> usize {
    len / crate::TEXT_UNIT_BYTES
}

/// The plan-size units of looking a name of `name_len` bytes up among `bindings` bindings: a
/// comparison with each, up to the name's length. It saturates.
pub(crate) fn lookup_units(bindings: usize, name_len: usize) -> usize {
    bindings.saturating_mul(text_units(name_len).saturating_add(1))
}

/// The plan-size units of a string key literal of `name`: its text and the node. It saturates.
pub(super) fn key_units(name: &str) -> usize {
    text_units(name.len()).saturating_add(1)
}

/// The plan-size units of a cast to a type of size `size`: the node, and its target held twice
/// (its type and its target). It saturates.
pub(super) fn cast_units(size: usize) -> usize {
    size.saturating_mul(2).saturating_add(1)
}

/// The size of a shape: the number of shapes it is made of (itself, its fields, elements, keys,
/// values and union members, at any depth). The unit of [`crate::MAX_PLAN_SIZE`] for types.
/// It saturates (a shape that fits in memory does not reach `usize::MAX`, but the sum is not
/// left to wrap); `Typer::charge` saturates the total too.
pub(crate) fn size(shape: &PartiqlShape) -> usize {
    match shape {
        PartiqlShape::Static(st) => match st.ty() {
            // A field also counts its name's length, in text units.
            Static::Struct(s) => s.fields().fold(1, |n, f| {
                n.saturating_add(size(f.ty()))
                    .saturating_add(text_units(f.name().len()))
            }),
            Static::Array(a) => size(a.element_type()).saturating_add(1),
            Static::Bag(b) => size(b.element_type()).saturating_add(1),
            Static::Map(m) => size(m.key_type())
                .saturating_add(size(m.value_type()))
                .saturating_add(1),
            _ => 1,
        },
        PartiqlShape::AnyOf(any) => any.types().fold(1, |n, t| n.saturating_add(size(t))),
        _ => 1,
    }
}

/// The distinct shapes of `types`, in first-seen order (linear: shapes hash consistently with
/// their equality, which ignores unspecified-parameter flags).
fn distinct<'a>(types: impl IntoIterator<Item = &'a PartiqlShape>) -> Vec<&'a PartiqlShape> {
    let mut seen: std::collections::HashSet<&PartiqlShape> = std::collections::HashSet::new();
    let mut out: Vec<&PartiqlShape> = Vec::new();
    for t in types {
        if seen.insert(t) {
            out.push(t);
        }
    }
    out
}

/// One type for several: the type when they are all equal, else `DYNAMIC` (also for none).
pub(crate) fn any_of<'a>(types: impl IntoIterator<Item = &'a PartiqlShape>) -> PartiqlShape {
    match distinct(types).as_slice() {
        [one] => (*one).clone(),
        _ => PartiqlShape::Dynamic,
    }
}

/// The element type of a collection constructor over values of `types` (not empty):
///
/// 1. one distinct type: that type;
/// 2. else, ignoring absent values (`Undefined`): none left is `Undefined`, one is that type;
/// 3. all arrays, or all bags: an `ARRAY` of the collapsed element types (also for bags);
/// 4. all rows with the same field names in the same order: the row of the collapsed field
///    types; rows with other names: `STRUCT`;
/// 5. else `DYNAMIC`.
pub(crate) fn collapse_literals(types: &[&PartiqlShape]) -> PartiqlShape {
    let unique = distinct(types.iter().copied());
    if let [one] = unique.as_slice() {
        return (*one).clone();
    }
    let unique: Vec<&PartiqlShape> = unique
        .into_iter()
        .filter(|t| t.kind() != Some(ShapeKind::Unknown))
        .collect();
    match unique.as_slice() {
        [] => return PartiqlShape::Undefined,
        [one] => return (*one).clone(),
        _ => {}
    }
    let all = |k: ShapeKind| unique.iter().all(|t| t.kind() == Some(k));
    // Bags collapse to an ARRAY too: kept to match the reference typing results.
    if all(ShapeKind::Array) || all(ShapeKind::Bag) {
        let elements: Vec<&PartiqlShape> = unique
            .iter()
            .map(|t| t.element_type().unwrap_or(&PartiqlShape::Dynamic))
            .collect();
        return builder().new_array_of(collapse_literals(&elements));
    }
    if all(ShapeKind::Row) {
        return collapse_rows(&unique);
    }
    PartiqlShape::Dynamic
}

fn collapse_rows(rows: &[&PartiqlShape]) -> PartiqlShape {
    let fields: Vec<Vec<(&str, &PartiqlShape)>> =
        rows.iter().filter_map(|r| row_fields(r)).collect();
    let names: Vec<&str> = fields[0].iter().map(|(n, _)| *n).collect();
    if fields
        .iter()
        .any(|f| f.iter().map(|(n, _)| *n).ne(names.iter().copied()))
    {
        return builder().new_struct_of_dyn();
    }
    let collapsed: Vec<PartiqlShape> = (0..names.len())
        .map(|i| {
            let at: Vec<&PartiqlShape> = fields.iter().map(|f| f[i].1).collect();
            collapse_literals(&at)
        })
        .collect();
    builder().new_row(names.into_iter().zip(collapsed).map(StructField::from))
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_types::StructType;

    fn int() -> PartiqlShape {
        PartiqlShape::of(Static::Int32)
    }

    fn string() -> PartiqlShape {
        PartiqlShape::of(Static::String)
    }

    #[test]
    fn sizes_count_each_shape_and_long_field_names() {
        let long = "a_field_name_of_forty_bytes_exactly_____";
        assert_eq!(long.len(), 40);
        let any = builder().any_of([int(), string()]);
        assert!(matches!(any, PartiqlShape::AnyOf(_)), "{any:?}");
        let cases = [
            ("a scalar", int(), 1),
            // 1 for the row, 1 per field type, and 40 / 32 = 1 unit for the long name.
            (
                "a row of three fields",
                builder().new_row([
                    StructField::new("a", int()),
                    StructField::new("b", string()),
                    StructField::new(long, int()),
                ]),
                5,
            ),
            ("an empty row", builder().new_row([]), 1),
            (
                "a map",
                builder().new_map(string(), int()).expect("a map"),
                3,
            ),
            (
                "an array of bags",
                builder().new_array_of(builder().new_bag_of(int())),
                3,
            ),
            (
                "a bag of rows",
                builder().new_bag_of(builder().new_row([StructField::new("x", int())])),
                3,
            ),
            ("a union of two", any, 3),
        ];
        for (what, shape, want) in cases {
            assert_eq!(size(&shape), want, "{what}: {shape:?}");
        }
    }

    #[test]
    fn cast_units_saturate() {
        assert_eq!(cast_units(3), 7);
        assert_eq!(cast_units(usize::MAX / 2 + 1), usize::MAX);
    }

    #[test]
    fn literals_collapse_to_one_type_or_dynamic() {
        assert_eq!(collapse_literals(&[&int(), &int()]), int());
        assert_eq!(
            collapse_literals(&[&int(), &string()]),
            PartiqlShape::Dynamic
        );
        // Absent values do not widen.
        let u = PartiqlShape::Undefined;
        assert_eq!(collapse_literals(&[&u, &int(), &u]), int());
        assert_eq!(collapse_literals(&[&u]), u);
    }

    #[test]
    fn collections_collapse_elementwise_to_an_array() {
        let a = builder().new_array_of(int());
        let b = builder().new_array_of(string());
        assert_eq!(
            collapse_literals(&[&a, &b]),
            builder().new_array_of(PartiqlShape::Dynamic)
        );
        // Bags of different elements collapse to an ARRAY, as the reference typing does.
        let (x, y) = (
            builder().new_bag_of(int()),
            builder().new_bag_of(PartiqlShape::Undefined),
        );
        assert_eq!(collapse_literals(&[&x, &y]), builder().new_array_of(int()));
        assert_eq!(collapse_literals(&[&a, &x]), PartiqlShape::Dynamic);
    }

    #[test]
    fn rows_collapse_by_position_when_names_agree() {
        let r1 = builder().new_row([("a", int()), ("b", int())].map(StructField::from));
        let r2 = builder().new_row([("a", string()), ("b", int())].map(StructField::from));
        assert_eq!(
            collapse_literals(&[&r1, &r2]),
            builder().new_row([("a", PartiqlShape::Dynamic), ("b", int())].map(StructField::from))
        );
        let r3 = builder().new_row([("b", int()), ("a", int())].map(StructField::from));
        assert_eq!(
            collapse_literals(&[&r1, &r3]),
            builder().new_struct_of_dyn()
        );
    }

    fn ids_int(b: &mut partiql_types::PartiqlShapeBuilder) -> PartiqlShape {
        b.new_static(Static::Int32)
    }

    #[test]
    fn catalog_schemas_are_normalized() {
        use partiql_types::{PartiqlShapeBuilder, TypeParams};
        let mut ids = PartiqlShapeBuilder::default();
        // Built with ids, nullable or not: the same shape without ids.
        let with_id = ids.new_static(Static::Int32);
        assert_ne!(with_id, ids.new_static(Static::Int32));
        assert_eq!(normalize(&with_id), int());
        // A union collapses; unbounded INT and the legacy datetime are DYNAMIC.
        let (a, b) = (ids_int(&mut ids), ids_int(&mut ids));
        let one = ids.any_of([a, b]);
        assert!(matches!(one, PartiqlShape::AnyOf(_)));
        assert_eq!(normalize(&one), int());
        assert_eq!(
            normalize(&ids.any_of([int(), string()])),
            PartiqlShape::Dynamic
        );
        assert_eq!(
            normalize(&PartiqlShape::of(Static::Int)),
            PartiqlShape::Dynamic
        );
        assert_eq!(
            normalize(&PartiqlShape::of(Static::DateTime)),
            PartiqlShape::Dynamic
        );
        // Rows stay rows; an open struct, or one with an optional field, is STRUCT.
        let r = builder()
            .new_bag_of(builder().new_row([("a", int()), ("a", string())].map(StructField::from)));
        assert_eq!(normalize(&r), r);
        let optional = PartiqlShape::of(Static::Struct(StructType::new(
            [
                partiql_types::StructConstraint::Open(false),
                partiql_types::StructConstraint::Fields(
                    [StructField::new_optional("a", int())].into(),
                ),
            ]
            .into(),
        )));
        assert_eq!(normalize(&optional), builder().new_struct_of_dyn());
        // Unspecified-parameter flags are kept.
        let flagged = PartiqlNoIdShapeBuilder::default().new_static_with_params(
            Static::DecimalP(38, 0),
            TypeParams::default().with_unspecified_precision(true),
        );
        let PartiqlShape::Static(n) = normalize(&flagged) else {
            panic!()
        };
        assert!(n.params().unspecified_precision);
    }

    #[test]
    fn source_elements() {
        assert_eq!(source_element(&builder().new_bag_of(int())), int());
        assert_eq!(source_element(&builder().new_array_of(string())), string());
        assert_eq!(
            source_element(&PartiqlShape::Dynamic),
            PartiqlShape::Dynamic
        );
        assert_eq!(source_element(&int()), int());
        assert_eq!(
            source_element(&PartiqlShape::Undefined),
            PartiqlShape::Undefined
        );
    }
}
