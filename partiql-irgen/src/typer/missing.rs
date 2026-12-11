//! Which parts of a value always evaluate to `MISSING`, as the reference typing results track
//! it: the value itself, or fields of a row and the element of a collection, at any depth.
//!
//! The mark travels with a value's type wherever the reference typer (release 1.6.1) keeps the
//! type as it is: a projection's and a join's bindings, an aggregation's keys, a filter, sort,
//! limit, offset, distinct or EXCLUDE over them, a variable, a struct constructor's fields (when
//! it is a `ROW`), a `SELECT VALUE`'s element, the element of a FROM source (or the source itself
//! when it is no collection), a field read by a symbol or key step, an array element read by an
//! index step, the column of a scalar subquery, the fields `TUPLEUNION` concatenates, a WITH
//! element, a collection constructor's element when its values have one type (the element
//! keeps the marks of its fields, but is not marked itself), `UNPIVOT`'s value when the fields
//! have one type, and the result of `CASE`, `COALESCE` and `NULLIF` when its values have one type
//! other than `DECIMAL` or text (see [`super::calls::Accumulator`]). Everywhere else (a call's,
//! cast's or aggregation call's result, a set operation's bindings, `PIVOT`, a window function
//! call) a value is unmarked, as the typer had it before fields were tracked.

use std::rc::Rc;

use partiql_types::PartiqlShape;

use super::shapes;

/// Which parts of a value always evaluate to `MISSING` (see the module documentation).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) enum Missing {
    /// No part is known to be always `MISSING`.
    #[default]
    No,
    /// The value itself always evaluates to `MISSING`.
    Always,
    /// A row whose fields (each name with its mark, in the row's order) are marked, one at least.
    Row(Rc<[(String, Missing)]>),
    /// A collection whose element is marked.
    Element(Rc<Missing>),
}

impl Missing {
    /// [`Missing::Always`] when `always`, else [`Missing::No`].
    pub(crate) fn always(always: bool) -> Missing {
        if always {
            Missing::Always
        } else {
            Missing::No
        }
    }

    /// Whether the value itself always evaluates to `MISSING`.
    pub(crate) fn is_always(&self) -> bool {
        matches!(self, Missing::Always)
    }

    /// The marks of a row of `fields`, unmarked when none of them is.
    pub(crate) fn row(fields: impl IntoIterator<Item = (String, Missing)>) -> Missing {
        let fields: Vec<(String, Missing)> = fields.into_iter().collect();
        if fields.iter().all(|(_, m)| *m == Missing::No) {
            Missing::No
        } else {
            Missing::Row(fields.into())
        }
    }

    /// The marks of a collection whose element is marked `element`.
    pub(crate) fn of_element(element: Missing) -> Missing {
        match element {
            Missing::No => Missing::No,
            element => Missing::Element(Rc::new(element)),
        }
    }

    /// The marks of this collection's element.
    pub(crate) fn element(&self) -> Missing {
        match self {
            Missing::Element(e) => (**e).clone(),
            _ => Missing::No,
        }
    }

    /// The marks of the parts of this value, the value itself unmarked: a type that wraps
    /// another keeps what is inside it, not the flag of the value.
    pub(crate) fn inside(&self) -> Missing {
        match self {
            Missing::Always => Missing::No,
            other => other.clone(),
        }
    }

    /// The marks of each field of `row` (a value of this mark), in order. The marks were made
    /// for the row's type when it was built; an EXCLUDE since may have removed fields from it,
    /// so each field takes the next mark of its name. A field without one is unmarked.
    pub(crate) fn fields(&self, row: &PartiqlShape) -> Vec<Missing> {
        let Some(names) = shapes::row_fields(row) else {
            return Vec::new();
        };
        let Missing::Row(marks) = self else {
            return vec![Missing::No; names.len()];
        };
        let mut next = marks.iter();
        names
            .iter()
            .map(|(name, _)| {
                next.by_ref()
                    .find(|(n, _)| n == name)
                    .map_or(Missing::No, |(_, m)| m.clone())
            })
            .collect()
    }

    /// The marks of the fields of `row` that `matched` selects by position, when their types
    /// are all the same: then the first one's (the reference reads the first of equal types).
    /// Fields of different types are read as `DYNAMIC`, unmarked.
    pub(crate) fn field(&self, row: &PartiqlShape, matched: &[usize]) -> Missing {
        if *self == Missing::No {
            return Missing::No;
        }
        let Some(types) = shapes::row_fields(row) else {
            return Missing::No;
        };
        let Some(&first) = matched.first() else {
            return Missing::No;
        };
        let same = matched
            .iter()
            .all(|&i| types.get(i).map(|(_, t)| *t) == types.get(first).map(|(_, t)| *t));
        if !same {
            return Missing::No;
        }
        self.fields(row).into_iter().nth(first).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_types::{Static, StructField};

    fn row(names: &[&str]) -> PartiqlShape {
        shapes::builder().new_row(
            names
                .iter()
                .map(|n| StructField::new(n, PartiqlShape::of(Static::Int32))),
        )
    }

    #[test]
    fn unmarked_parts_make_an_unmarked_value() {
        assert_eq!(Missing::row([("a".to_string(), Missing::No)]), Missing::No);
        assert_eq!(Missing::of_element(Missing::No), Missing::No);
        assert_eq!(Missing::Always.inside(), Missing::No);
        assert_eq!(Missing::Always.element(), Missing::No);
    }

    #[test]
    fn fields_take_the_next_mark_of_their_name() {
        let marks = Missing::row([
            ("a".to_string(), Missing::Always),
            ("b".to_string(), Missing::No),
            ("a".to_string(), Missing::No),
        ]);
        assert_eq!(
            marks.fields(&row(&["a", "b", "a"])),
            [Missing::Always, Missing::No, Missing::No]
        );
        // The first `a` excluded since: the row's `b` and `a` are the marks' last two.
        assert_eq!(marks.fields(&row(&["b", "a"])), [Missing::No, Missing::No]);
        // A field the marks do not know is unmarked.
        assert_eq!(marks.fields(&row(&["c"])), [Missing::No]);
        assert_eq!(
            marks.field(&row(&["a", "b", "a"]), &[0, 2]),
            Missing::Always
        );
        assert_eq!(marks.field(&row(&["a", "b", "a"]), &[2]), Missing::No);
    }
}
