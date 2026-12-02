//! Shape construction and the collapsing rules of the typer.
//!
//! The typer's shapes have no unions and no nullability: a set of several distinct types
//! collapses to `DYNAMIC`. Every shape is built without a node id, so equality is structural.

use partiql_types::{
    ArrayType, BagType, PartiqlNoIdShapeBuilder, PartiqlShape, ShapeKind, Static, StructField,
    StructType,
};

pub(crate) fn of(ty: Static) -> PartiqlShape {
    PartiqlNoIdShapeBuilder::default().new_static(ty)
}

/// `ROW(fields)`: closed, ordered, field order and duplicate names kept.
pub(crate) fn row<'a>(fields: impl IntoIterator<Item = (&'a str, PartiqlShape)>) -> PartiqlShape {
    of(Static::Struct(StructType::new_row(
        fields
            .into_iter()
            .map(|(name, ty)| StructField::new(name, ty)),
    )))
}

/// `STRUCT`: a struct of unknown fields.
pub(crate) fn any_struct() -> PartiqlShape {
    of(Static::Struct(StructType::new_any()))
}

pub(crate) fn bag(element: PartiqlShape) -> PartiqlShape {
    of(Static::Bag(BagType::new(Box::new(element))))
}

pub(crate) fn array(element: PartiqlShape) -> PartiqlShape {
    of(Static::Array(ArrayType::new(Box::new(element))))
}

/// The shape's kind; `None` for shapes outside the typer's type set.
pub(crate) fn kind(shape: &PartiqlShape) -> Option<ShapeKind> {
    shape.kind()
}

/// Whether the shape's kind is `DYNAMIC` or `VARIANT`: one whose values are only known at
/// run time.
pub(crate) fn is_dynamic(shape: &PartiqlShape) -> bool {
    matches!(kind(shape), Some(ShapeKind::Dynamic | ShapeKind::Variant))
}

/// Whether the shape is a struct (`ROW` or `STRUCT`).
pub(crate) fn is_struct(shape: &PartiqlShape) -> bool {
    matches!(kind(shape), Some(ShapeKind::Row | ShapeKind::Struct))
}

/// The fields of a `ROW`, in order; `None` for any other shape.
pub(crate) fn row_fields(shape: &PartiqlShape) -> Option<Vec<(&str, &PartiqlShape)>> {
    match (kind(shape), shape) {
        (Some(ShapeKind::Row), PartiqlShape::Static(st)) => match st.ty() {
            Static::Struct(s) => Some(s.fields().map(|f| (f.name(), f.ty())).collect()),
            _ => None,
        },
        _ => None,
    }
}

/// The element of an `ARRAY` or `BAG`.
pub(crate) fn element(shape: &PartiqlShape) -> Option<&PartiqlShape> {
    match shape {
        PartiqlShape::Static(st) => match st.ty() {
            Static::Array(a) => Some(a.element_type()),
            Static::Bag(b) => Some(b.element_type()),
            _ => None,
        },
        _ => None,
    }
}

/// The type of one value a FROM source ranges over: a collection's element; `DYNAMIC` for
/// `DYNAMIC`; any other value is ranged over as itself.
pub(crate) fn source_element(shape: &PartiqlShape) -> PartiqlShape {
    match kind(shape) {
        Some(ShapeKind::Dynamic) => PartiqlShape::Dynamic,
        Some(ShapeKind::Array | ShapeKind::Bag) => {
            element(shape).cloned().unwrap_or(PartiqlShape::Dynamic)
        }
        _ => shape.clone(),
    }
}

/// The distinct shapes of `types`, in first-seen order.
fn distinct<'a>(types: impl IntoIterator<Item = &'a PartiqlShape>) -> Vec<&'a PartiqlShape> {
    let mut out: Vec<&PartiqlShape> = Vec::new();
    for t in types {
        if !out.contains(&t) {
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
        .filter(|t| kind(t) != Some(ShapeKind::Unknown))
        .collect();
    match unique.as_slice() {
        [] => return PartiqlShape::Undefined,
        [one] => return (*one).clone(),
        _ => {}
    }
    let all = |k: ShapeKind| unique.iter().all(|t| kind(t) == Some(k));
    if all(ShapeKind::Array) || all(ShapeKind::Bag) {
        let elements: Vec<&PartiqlShape> = unique
            .iter()
            .map(|t| element(t).unwrap_or(&PartiqlShape::Dynamic))
            .collect();
        return array(collapse_literals(&elements));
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
        return any_struct();
    }
    let collapsed: Vec<PartiqlShape> = (0..names.len())
        .map(|i| {
            let at: Vec<&PartiqlShape> = fields.iter().map(|f| f[i].1).collect();
            collapse_literals(&at)
        })
        .collect();
    row(names.into_iter().zip(collapsed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn int() -> PartiqlShape {
        of(Static::Int32)
    }

    fn string() -> PartiqlShape {
        of(Static::String)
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
        let a = array(int());
        let b = array(string());
        assert_eq!(collapse_literals(&[&a, &b]), array(PartiqlShape::Dynamic));
        // Bags of different elements collapse to an ARRAY, as the reference typing does.
        let (x, y) = (bag(int()), bag(PartiqlShape::Undefined));
        assert_eq!(collapse_literals(&[&x, &y]), array(int()));
        assert_eq!(collapse_literals(&[&a, &x]), PartiqlShape::Dynamic);
    }

    #[test]
    fn rows_collapse_by_position_when_names_agree() {
        let r1 = row([("a", int()), ("b", int())]);
        let r2 = row([("a", string()), ("b", int())]);
        assert_eq!(
            collapse_literals(&[&r1, &r2]),
            row([("a", PartiqlShape::Dynamic), ("b", int())])
        );
        let r3 = row([("b", int()), ("a", int())]);
        assert_eq!(collapse_literals(&[&r1, &r3]), any_struct());
    }

    #[test]
    fn source_elements() {
        assert_eq!(source_element(&bag(int())), int());
        assert_eq!(source_element(&array(string())), string());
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
