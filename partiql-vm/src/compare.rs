//! PartiQL's comparisons of values:
//! - ORDER BY's total order (spec section 12.2), also used by MIN and MAX;
//! - `eqg`, the equivalence that tells values apart for GROUP BY, DISTINCT and the set
//!   operators (spec section 7.1.1), as a total order and with a matching hash.

use crate::arena::Arena;
use crate::error::{EngineError, Result};
use crate::plan::SortOrder;
use crate::value::{variant, DatetimeKey, TupleField, TupleRef, ValueRef};
use partiql_json::{feature, JsonError};
use partiql_json_item::JsonView;
use rust_decimal::Decimal;
use rustc_hash::{FxHashMap, FxHasher};
use std::cmp::Ordering;
use std::hash::{BuildHasher, Hash, Hasher, RandomState};

impl SortOrder {
    /// Compare two sort keys as ORDER BY does, matching `partiql_value`'s
    /// `NullSortedValue`: NULL and MISSING are equal, and sort first or last (also when
    /// nested in a collection); other values follow PartiQL's total order (spec section 12.2).
    ///
    /// It is not inlined, as a sort by two strings then has more mispredicted branches.
    #[inline(never)]
    pub(crate) fn compare(&self, a: &ValueRef<'_>, b: &ValueRef<'_>) -> Ordering {
        // A descending sort reverses the comparison, NULLs included
        let nulls_low = self.desc != self.nulls_first;
        let cmp = match (a, b) {
            // The most common keys, without one more call
            (ValueRef::I64(a), ValueRef::I64(b)) => a.cmp(b),
            (ValueRef::Str(a), ValueRef::Str(b)) => a.cmp(b),
            _ => order_cmp(a, b, nulls_low, true),
        };
        if self.desc {
            cmp.reverse()
        } else {
            cmp
        }
    }
}

/// The order of two datetimes as `<` has it: none for a time and an instant.
pub(crate) fn datetime_order(a: &ValueRef<'_>, b: &ValueRef<'_>) -> Option<Ordering> {
    let (a, b) = (DatetimeKey::of(a)?, DatetimeKey::of(b)?);
    a.is_comparable_to(b).then(|| a.cmp(&b))
}

/// The place of a datetime's kind in ORDER BY.
fn datetime_kind(v: &ValueRef<'_>) -> u8 {
    match v {
        ValueRef::Date(_) => 0,
        ValueRef::Time(_) => 1,
        _ => 2,
    }
}

/// PartiQL's total order of values (NULL and MISSING first), as for MIN and MAX. Datetimes are in the order of `<`.
pub(crate) fn total_order(a: &ValueRef<'_>, b: &ValueRef<'_>) -> Ordering {
    order_cmp(a, b, true, false)
}

/// PartiQL's total order of values, with NULL and MISSING below every other value when
/// `nulls_low`, else above. With `by_kind`, dates are before times and times before timestamps, as ORDER BY
/// has them (`DateTime::sort_cmp` in `partiql_value`).
fn order_cmp(a: &ValueRef<'_>, b: &ValueRef<'_>, nulls_low: bool, by_kind: bool) -> Ordering {
    let nulls = |cmp: Ordering| if nulls_low { cmp } else { cmp.reverse() };
    match (a, b) {
        (ValueRef::Missing | ValueRef::Null, ValueRef::Missing | ValueRef::Null) => Ordering::Equal,
        (ValueRef::Missing | ValueRef::Null, _) => nulls(Ordering::Less),
        (_, ValueRef::Missing | ValueRef::Null) => nulls(Ordering::Greater),

        (ValueRef::Bool(a), ValueRef::Bool(b)) => a.cmp(b),
        (ValueRef::Str(a), ValueRef::Str(b)) => a.cmp(b),
        // As `Number` compares them, with less work
        (ValueRef::Decimal(a), ValueRef::Decimal(b)) => a.cmp(b),
        (ValueRef::F64(a), ValueRef::F64(b)) => cmp_floats(*a, *b),
        (ValueRef::Bytes(a), ValueRef::Bytes(b)) => a.cmp(b),
        (ValueRef::Date(a), ValueRef::Date(b)) => a.cmp(b),
        (ValueRef::Time(a), ValueRef::Time(b)) => a.key().cmp(&b.key()),
        (ValueRef::Timestamp(a), ValueRef::Timestamp(b)) => a.key().cmp(&b.key()),
        // Year-month intervals before day-time ones, as in the legacy evaluator
        (ValueRef::Interval(a), ValueRef::Interval(b)) => a.cmp(b),
        // Graphs by their canonical forms, as in `partiql_value` (the order has no other
        // meaning)
        (ValueRef::Graph(a), ValueRef::Graph(b)) => a.cmp(*b),
        // The items' canonical order, as in `partiql_value`. It is not an SQL order.
        (ValueRef::Json(a), ValueRef::Json(b)) => json_cmp(a, b),
        (ValueRef::List(_) | ValueRef::Tuple(_) | ValueRef::Bag(_), _) if same_type(a, b) => {
            // Nested values sort with the same NULL order; bags and tuples are put in a
            // canonical order first, which puts NULLs low
            cmp_collections(
                a,
                b,
                &|x, y| order_cmp(x, y, nulls_low, by_kind),
                &|x, y| order_cmp(x, y, true, by_kind),
            )
        }
        _ => match (Number::of(a), Number::of(b)) {
            (Some(a), Some(b)) => a.cmp(b),
            // Two datetimes share a rank, and compare by their keys
            _ => type_rank(a)
                .cmp(&type_rank(b))
                .then_with(|| match by_kind {
                    true => datetime_kind(a).cmp(&datetime_kind(b)),
                    false => Ordering::Equal,
                })
                .then_with(|| DatetimeKey::of(a).cmp(&DatetimeKey::of(b))),
        },
    }
}

/// A value as `eqg` compares it: its key. Values are `eqg` exactly when their keys compare
/// equal under `eqg_cmp`, which reads keys element by element. A key has:
/// - its Ion variants decoded, annotations dropped; one the VM has no type for (a value the VM has no type for)
///   as the canonical text of its Ion value, so that `2000-01-01T00:00Z` and
///   ` 2000-01-01T00:00+00:00` are one key;
/// - each bag's elements sorted, and each tuple's attributes sorted by name then value, leaving
///   out those whose value is MISSING (which are no attributes).
///
/// What differs from `value` is allocated in `arena`.
pub(crate) fn eqg_key<'a>(value: ValueRef<'a>, arena: &'a Arena) -> Result<ValueRef<'a>> {
    let keys = |items: &[ValueRef<'a>]| -> Result<Vec<ValueRef<'a>>> {
        items.iter().map(|item| eqg_key(*item, arena)).collect()
    };
    Ok(match variant::lower(value, arena)? {
        ValueRef::Variant(bytes, type_name) => {
            ValueRef::Variant(variant::canonical(bytes, arena)?, type_name)
        }
        // Every key is compared with others, so a value of type JSON at any depth is refused
        ValueRef::Json(_) => return Err(comparison_refused()),
        ValueRef::List(items) if items.iter().all(is_key_scalar) => ValueRef::List(items),
        ValueRef::List(items) => ValueRef::List(arena.alloc_slice(&keys(items)?)),
        ValueRef::Bag(items) => {
            let mut items = keys(items)?;
            items.sort_by(eqg_cmp);
            ValueRef::Bag(arena.alloc_slice(&items))
        }
        ValueRef::Tuple(tuple) => {
            let mut fields = Vec::with_capacity(tuple.fields.len());
            for field in tuple.fields {
                if !matches!(field.value, ValueRef::Missing) {
                    fields.push(TupleField {
                        name: field.name,
                        value: eqg_key(field.value, arena)?,
                    });
                }
            }
            fields.sort_by(|x, y| x.name.cmp(y.name).then_with(|| eqg_cmp(&x.value, &y.value)));
            ValueRef::Tuple(arena.alloc_tuple_ref(TupleRef {
                fields: arena.alloc_slice(&fields),
            }))
        }
        value => value,
    })
}

/// A value that is its own key: neither a collection, a variant, nor a value of type JSON, which `eqg_key` refuses.
fn is_key_scalar(value: &ValueRef<'_>) -> bool {
    !matches!(
        value,
        ValueRef::List(_)
            | ValueRef::Bag(_)
            | ValueRef::Tuple(_)
            | ValueRef::Variant(..)
            | ValueRef::Json(_)
    )
}

/// The refusal of a comparison that reaches a value of type JSON: RFC 0107 doesn't specify how JSON compares, with
/// JSON or with any other type. FEATURE_NOT_SUPPORTED, fatal in both modes.
pub(crate) fn comparison_refused() -> EngineError {
    EngineError::Json(JsonError::not_supported(feature::COMPARISON))
}

/// Whether `value` is of type JSON, or a list, bag or tuple that holds one at any depth. A scalar costs one tag
/// check. The walk keeps its own stack, so no nesting depth overflows it.
#[inline]
pub(crate) fn contains_json(value: &ValueRef<'_>) -> bool {
    match value {
        ValueRef::Json(_) => true,
        ValueRef::List(_) | ValueRef::Bag(_) | ValueRef::Tuple(_) => holds_json(value),
        _ => false,
    }
}

/// The walk of [`contains_json`], kept out of its callers so that the tag check is inlined.
#[inline(never)]
fn holds_json(value: &ValueRef<'_>) -> bool {
    let mut stack = vec![*value];
    while let Some(value) = stack.pop() {
        match value {
            ValueRef::Json(_) => return true,
            ValueRef::List(items) | ValueRef::Bag(items) => stack.extend_from_slice(items),
            ValueRef::Tuple(tuple) => stack.extend(tuple.fields.iter().map(|f| f.value)),
            _ => {}
        }
    }
    false
}

/// PartiQL's `=` (spec section 7.1.1): NULL if either side is NULL or MISSING, and never MISSING;
/// numbers are equal by value whatever their type (exactly: `0.1e0` is not `0.1`), and NaN
/// equals nothing; lists, bags and tuples are equal when their nested values match
/// `partiql_value`'s canonical `eqg` (`NULL` and `MISSING` apart past the top level, NaN
/// equals NaN inside a collection, and the result is never NULL); a MISSING attribute is
/// absent. Ion variants are compared as the values they hold, in `scratch`.
pub(crate) fn eq<'a>(a: ValueRef<'a>, b: ValueRef<'a>, scratch: &'a Arena) -> Result<ValueRef<'a>> {
    EqOperand::new(a, scratch)?.eq(b, scratch)
}

/// `row IN rows`, where `rows` is a SQL `SELECT` of several columns or of `*`: true if the values
/// of one of its rows `=` those of `row` one by one, else NULL if that is unknown for some row,
/// else false (SQL:2023 part 2, 8.4 SR 5 and 8.9 GR 2).
///
/// SQL refuses a left side with another number of values from their static types, which PartiQL
/// may not know. Such a row is not equal, as in PartiQL Kotlin.
pub(crate) fn in_rows<'a>(
    row: ValueRef<'a>,
    rows: ValueRef<'a>,
    scratch: &'a Arena,
) -> Result<ValueRef<'a>> {
    let (ValueRef::Bag(rows) | ValueRef::List(rows)) = rows else {
        return Ok(ValueRef::Null);
    };
    // Each value of the left side is prepared once, for all the rows
    let one = [EqOperand::new(row, scratch)?];
    let elements = match one[0].value {
        ValueRef::List(elements) => elements
            .iter()
            .map(|&element| EqOperand::new(element, scratch))
            .collect::<Result<Vec<_>>>()?,
        _ => vec![],
    };
    let mut found = ValueRef::Bool(false);
    for &other in rows {
        let other = variant::lower(other, scratch)?;
        let columns = match other {
            ValueRef::Tuple(tuple) => tuple.fields.len(),
            ValueRef::List(values) => values.len(),
            _ => continue,
        };
        let expected = if columns == 1 { &one[..] } else { &elements };
        if columns == 0 || columns != expected.len() {
            continue;
        }
        let mut equal = ValueRef::Bool(true);
        for (i, a) in expected.iter().enumerate() {
            let b = match other {
                ValueRef::Tuple(tuple) => tuple.fields[i].value,
                ValueRef::List(values) => values[i],
                _ => unreachable!("a tuple or a list"),
            };
            match a.eq(b, scratch)? {
                ValueRef::Bool(true) => {}
                ValueRef::Bool(false) => {
                    equal = ValueRef::Bool(false);
                    break;
                }
                _ => equal = ValueRef::Null,
            }
        }
        match equal {
            ValueRef::Bool(true) => return Ok(equal),
            ValueRef::Null => found = ValueRef::Null,
            _ => {}
        }
    }
    Ok(found)
}

/// The left side of `=`, decoded and (for a collection or tuple) keyed once, to compare with
/// many values (`IN`).
pub(crate) struct EqOperand<'a> {
    value: ValueRef<'a>,
    /// The `eqg` key of a list, bag, tuple or undecoded variant.
    key: Option<ValueRef<'a>>,
    /// Whether the value holds a value of type JSON, which no `=` compares.
    json: bool,
}

impl<'a> EqOperand<'a> {
    #[inline]
    pub(crate) fn new(value: ValueRef<'a>, scratch: &'a Arena) -> Result<Self> {
        match is_key_scalar(&value) {
            true => Ok(EqOperand {
                value,
                key: None,
                json: false,
            }),
            false => Self::of_complex(value, scratch),
        }
    }

    fn of_complex(value: ValueRef<'a>, scratch: &'a Arena) -> Result<Self> {
        let value = variant::lower(value, scratch)?;
        // A value that holds JSON is refused only when it is compared, after the NULL and MISSING rules
        let json = contains_json(&value);
        let key = match has_key(&value) && !json {
            true => Some(eqg_key(value, scratch)?),
            false => None,
        };
        Ok(EqOperand { value, key, json })
    }

    /// A hash that values which are `=` share, for a `ListIndex`: `Some(None)` if the value is NULL or MISSING, and
    /// `None` if it holds a value of type JSON, which `=` refuses only when it reaches it. Unlike the hash of
    /// [`EqgHasher`], it is the same in every run, so values can be chosen to collide.
    #[inline]
    pub(crate) fn hash(&self) -> Option<Option<u64>> {
        match self.key.as_ref().unwrap_or(&self.value) {
            _ if self.json => None,
            ValueRef::Null | ValueRef::Missing => Some(None),
            key => {
                let mut state = FxHasher::default();
                write_key(key, &mut state);
                Some(Some(state.finish()))
            }
        }
    }

    /// `self = other`.
    #[inline]
    pub(crate) fn eq(&self, other: ValueRef<'a>, scratch: &'a Arena) -> Result<ValueRef<'a>> {
        let other = variant::lower(other, scratch)?;
        Ok(match (self.value, other) {
            (ValueRef::Null | ValueRef::Missing, _) | (_, ValueRef::Null | ValueRef::Missing) => {
                ValueRef::Null
            }
            (ValueRef::Bool(a), ValueRef::Bool(b)) => ValueRef::Bool(a == b),
            (ValueRef::Str(a), ValueRef::Str(b)) => ValueRef::Bool(a == b),
            (ValueRef::Bytes(a), ValueRef::Bytes(b)) => ValueRef::Bool(a == b),
            (ValueRef::Date(a), ValueRef::Date(b)) => ValueRef::Bool(a == b),
            (ValueRef::Timestamp(a), ValueRef::Timestamp(b)) => ValueRef::Bool(a.key() == b.key()),
            (ValueRef::Time(a), ValueRef::Time(b)) => ValueRef::Bool(a.key() == b.key()),
            // Intervals of the two kinds are never equal
            (ValueRef::Interval(a), ValueRef::Interval(b)) => {
                ValueRef::Bool(a.compare(&b) == Some(Ordering::Equal))
            }
            // Graphs are equal when they are structurally equal, as in `partiql_value`
            (ValueRef::Graph(a), ValueRef::Graph(b)) => ValueRef::Bool(a.cmp(b).is_eq()),
            // RFC 0107 doesn't specify how a value of type JSON compares, at any depth. The pairs above hold none
            _ if self.json || contains_json(&other) => return Err(comparison_refused()),
            // A list's or bag's key has its elements, so lengths that differ settle it
            (ValueRef::List(a), ValueRef::List(b)) | (ValueRef::Bag(a), ValueRef::Bag(b))
                if a.len() != b.len() =>
            {
                ValueRef::Bool(false)
            }
            (ValueRef::List(_), ValueRef::List(_)) | (ValueRef::Bag(_), ValueRef::Bag(_)) => {
                ValueRef::Bool(collection_eq_cmp(&self.value, &other).is_eq())
            }
            (ValueRef::Tuple(_), ValueRef::Tuple(_)) => {
                let key = self.key.expect("a tuple's key");
                ValueRef::Bool(collection_eq_cmp(&key, &eqg_key(other, scratch)?).is_eq())
            }
            (ValueRef::Variant(..), ValueRef::Variant(..)) => {
                let key = self.key.expect("a variant's key");
                ValueRef::Bool(collection_eq_cmp(&key, &eqg_key(other, scratch)?).is_eq())
            }
            (a, b) => match number_cmp(&a, &b) {
                Some(order) => ValueRef::Bool(order == Some(Ordering::Equal)),
                None => ValueRef::Bool(datetime_order(&a, &b) == Some(Ordering::Equal)),
            },
        })
    }
}

/// The name of a value's type, for errors that must not show the value itself. Every error
/// that names a value's type uses it, with the names [`partiql_logical::Type::name`] gives the cast
/// targets, as the legacy evaluator's `value_type_name` does.
pub(crate) fn type_name(value: &ValueRef<'_>) -> &'static str {
    match value {
        ValueRef::Missing => "MISSING",
        ValueRef::Null => "NULL",
        ValueRef::Bool(_) => "BOOL",
        ValueRef::I64(_) => "INT",
        ValueRef::F64(_) => "DOUBLE PRECISION",
        ValueRef::Decimal(_) => "DECIMAL",
        ValueRef::Str(_) => "STRING",
        ValueRef::Bytes(_) => "BLOB",
        ValueRef::Date(_) => "DATE",
        ValueRef::Time(t) if t.offset().get().is_some() => "TIME WITH TIME ZONE",
        ValueRef::Time(_) => "TIME",
        ValueRef::Timestamp(t) if t.offset().get().is_some() => "TIMESTAMP WITH TIME ZONE",
        ValueRef::Timestamp(_) => "TIMESTAMP",
        ValueRef::Interval(_) => "INTERVAL",
        ValueRef::List(_) => "LIST",
        ValueRef::Bag(_) => "BAG",
        ValueRef::Tuple(_) => "STRUCT",
        ValueRef::Variant(..) => "VARIANT",
        ValueRef::Graph(_) => "GRAPH",
        ValueRef::Json(_) => "JSON",
    }
}

/// Two SQL/JSON items in their canonical order, which agrees with their `==`.
fn json_cmp(a: &[u8], b: &[u8]) -> Ordering {
    JsonView::from_trusted(a).cmp(&JsonView::from_trusted(b))
}

/// Whether `=` compares `value` by its `eqg` key.
fn has_key(value: &ValueRef<'_>) -> bool {
    matches!(
        value,
        ValueRef::List(_) | ValueRef::Bag(_) | ValueRef::Tuple(_) | ValueRef::Variant(..)
    )
}

/// How `<`, `<=`, `>` and `>=` see two values (spec section 7.1).
pub(crate) enum Order {
    /// Either is MISSING.
    Missing,
    /// Either is NULL (and neither MISSING).
    Null,
    /// Values that are ordered: numbers by value exactly whatever their type, strings by code
    /// point, booleans (false first), blobs by byte, dates and timestamps as instants, and times in
    /// UTC.
    Ordered(Ordering),
    /// A NaN: no order holds.
    Unordered,
    /// Values of types that don't compare (`1 < 'a'`): MISSING, or an error in strict mode.
    /// So are a time and a date or timestamp, an Ion value the VM has no type for, and any two lists, bags or tuples
    /// (SQL:2023 part 2, 9.14 CR 3).
    Incomparable,
}

/// The order of `a` and `b`, as `<` and the like see it. Ion variants are compared as the
/// values they hold, decoded in `scratch`.
pub(crate) fn order<'a>(a: ValueRef<'a>, b: ValueRef<'a>, scratch: &'a Arena) -> Result<Order> {
    let (a, b) = (variant::lower(a, scratch)?, variant::lower(b, scratch)?);
    Ok(match (a, b) {
        (ValueRef::Missing, _) | (_, ValueRef::Missing) => Order::Missing,
        (ValueRef::Null, _) | (_, ValueRef::Null) => Order::Null,
        (ValueRef::Bool(a), ValueRef::Bool(b)) => Order::Ordered(a.cmp(&b)),
        (ValueRef::Str(a), ValueRef::Str(b)) => Order::Ordered(a.cmp(b)),
        (ValueRef::Bytes(a), ValueRef::Bytes(b)) => Order::Ordered(a.cmp(b)),
        (ValueRef::Date(a), ValueRef::Date(b)) => Order::Ordered(a.cmp(&b)),
        (ValueRef::Timestamp(a), ValueRef::Timestamp(b)) => Order::Ordered(a.key().cmp(&b.key())),
        (ValueRef::Time(a), ValueRef::Time(b)) => Order::Ordered(a.key().cmp(&b.key())),
        // A year-month interval and a day-time one don't compare
        (ValueRef::Interval(a), ValueRef::Interval(b)) => {
            a.compare(&b).map_or(Order::Incomparable, Order::Ordered)
        }
        // RFC 0107 doesn't specify how a value of type JSON compares, at any depth. The pairs above hold none
        _ if contains_json(&a) || contains_json(&b) => return Err(comparison_refused()),
        (a, b) => match number_cmp(&a, &b) {
            Some(Some(order)) => Order::Ordered(order),
            Some(None) => Order::Unordered,
            None => datetime_order(&a, &b).map_or(Order::Incomparable, Order::Ordered),
        },
    })
}

/// Two numbers compared by value, exactly, whatever their types: `None` unless both are
/// numbers, and `Some(None)` when either is NaN, which is unordered (not equal, less or
/// greater than anything) as `=`, `<` and `>` see it.
pub(crate) fn number_cmp(a: &ValueRef<'_>, b: &ValueRef<'_>) -> Option<Option<Ordering>> {
    let (a, b) = (Number::of(a)?, Number::of(b)?);
    let is_nan = |n: Number| matches!(n, Number::Float(f) if f.is_nan());
    Some(match is_nan(a) || is_nan(b) {
        true => None,
        false => Some(a.cmp(b)),
    })
}

/// `eqg` as a total order of keys (`eqg_key`): the order GROUP BY sorts its keys in, equal
/// exactly when the values are `eqg` (datetimes by their [`DatetimeKey`]). Unlike `=`, NULL and
/// MISSING equal themselves and each other; numbers are equal by value whatever their type (`1`,
/// `1.0` and `1e0`), and NaN equals NaN; a tuple's attributes and a bag's elements compare in any
/// order.
///
/// The PartiQL specification (7.1.1) says that NULL is `eqg` to NULL and MISSING to MISSING, and
/// nothing about NULL and MISSING. This follows PartiQL Kotlin 1.9.0, whose `Datum.comparator` has
/// them as equivalent (`distinguishNullMissing` is false): they are one value for `=` between
/// collections, `IN`, GROUP BY, DISTINCT and the set operations. GROUP BY, DISTINCT and UNION keep
/// the first of them, and INTERSECT the right side's. An attribute that is MISSING is absent, so
/// `{'a': NULL}` does not equal `{}`. The conformance test
/// `equalListDifferentTypesWithNullMissingEquivalenceTrue` expects this of `=`, with a TODO that
/// finds no support for it in the specification.
///
/// partiql-eval agrees (`duplicates.rs`). PartiQL Kotlin turns a MISSING that is itself an element of
/// an operand of INTERSECT, EXCEPT or an ALL form into NULL; here it stays MISSING.
///
/// Nested `eqg` for `=` on lists and bags, and inside tuple keys: canonical order in
/// `partiql_value` (`NULL` and `MISSING` apart, numbers compared exactly, NaN equals NaN).
fn collection_eq_cmp(a: &ValueRef<'_>, b: &ValueRef<'_>) -> Ordering {
    match (a, b) {
        (ValueRef::Null, ValueRef::Null) | (ValueRef::Missing, ValueRef::Missing) => {
            Ordering::Equal
        }
        (ValueRef::Null, ValueRef::Missing) | (ValueRef::Missing, ValueRef::Null) => Ordering::Less,
        (ValueRef::List(a), ValueRef::List(b)) => cmp_seq(a, b, &collection_eq_cmp),
        (ValueRef::Bag(a), ValueRef::Bag(b)) => cmp_seq(
            &sorted_bag(a, &collection_eq_cmp),
            &sorted_bag(b, &collection_eq_cmp),
            &collection_eq_cmp,
        ),
        (ValueRef::Tuple(a), ValueRef::Tuple(b)) => {
            let canon = &collection_eq_cmp;
            let (a, b) = (sorted_fields(a, canon), sorted_fields(b, canon));
            a.iter()
                .zip(&b)
                .map(|((xn, xv), (yn, yv))| xn.cmp(yn).then_with(|| canon(xv, yv)))
                .find(|ord| ord.is_ne())
                .unwrap_or_else(|| a.len().cmp(&b.len()))
        }
        (ValueRef::Bool(a), ValueRef::Bool(b)) => a.cmp(b),
        (ValueRef::Str(a), ValueRef::Str(b)) => a.cmp(b),
        (ValueRef::Bytes(a), ValueRef::Bytes(b)) => a.cmp(b),
        (ValueRef::Date(a), ValueRef::Date(b)) => a.cmp(b),
        (ValueRef::Time(a), ValueRef::Time(b)) => a.key().cmp(&b.key()),
        (ValueRef::Timestamp(a), ValueRef::Timestamp(b)) => a.key().cmp(&b.key()),
        (ValueRef::Interval(a), ValueRef::Interval(b)) => a.cmp(b),
        (ValueRef::Graph(a), ValueRef::Graph(b)) => a.cmp(*b),
        (ValueRef::Json(a), ValueRef::Json(b)) => json_cmp(a, b),
        (ValueRef::Variant(a, a_type), ValueRef::Variant(b, b_type)) => {
            (a_type, a).cmp(&(b_type, b))
        }
        _ => match (Number::of(a), Number::of(b)) {
            (Some(a), Some(b)) => a.cmp(b),
            _ => collection_type_rank(a)
                .cmp(&collection_type_rank(b))
                .then_with(|| DatetimeKey::of(a).cmp(&DatetimeKey::of(b))),
        },
    }
}

fn collection_type_rank(v: &ValueRef<'_>) -> u8 {
    match v {
        ValueRef::Null => 0,
        ValueRef::Missing => 1,
        other => type_rank(other),
    }
}

/// See `null_and_missing_in_a_collection_are_one_value` in `partiql-vm/tests/vm_tests.rs`.
pub(crate) fn eqg_cmp(a: &ValueRef<'_>, b: &ValueRef<'_>) -> Ordering {
    match (a, b) {
        (ValueRef::Bool(a), ValueRef::Bool(b)) => a.cmp(b),
        (ValueRef::Str(a), ValueRef::Str(b)) => a.cmp(b),
        (ValueRef::Bytes(a), ValueRef::Bytes(b)) => a.cmp(b),
        (ValueRef::List(a), ValueRef::List(b)) | (ValueRef::Bag(a), ValueRef::Bag(b)) => {
            cmp_seq(a, b, &eqg_cmp)
        }
        (ValueRef::Tuple(a), ValueRef::Tuple(b)) => a
            .fields
            .iter()
            .zip(b.fields)
            .map(|(x, y)| x.name.cmp(y.name).then_with(|| eqg_cmp(&x.value, &y.value)))
            .find(|ord| ord.is_ne())
            .unwrap_or_else(|| a.fields.len().cmp(&b.fields.len())),
        (ValueRef::Date(a), ValueRef::Date(b)) => a.cmp(b),
        (ValueRef::Time(a), ValueRef::Time(b)) => a.key().cmp(&b.key()),
        (ValueRef::Timestamp(a), ValueRef::Timestamp(b)) => a.key().cmp(&b.key()),
        (ValueRef::Interval(a), ValueRef::Interval(b)) => a.cmp(b),
        (ValueRef::Variant(a, a_type), ValueRef::Variant(b, b_type)) => {
            (a_type, a).cmp(&(b_type, b))
        }
        // Structural, so two graphs built from the same data are one key
        (ValueRef::Graph(a), ValueRef::Graph(b)) => a.cmp(*b),
        // The items' canonical order, which agrees with their `==`, as in `partiql_value`
        (ValueRef::Json(a), ValueRef::Json(b)) => json_cmp(a, b),
        _ => match (Number::of(a), Number::of(b)) {
            (Some(a), Some(b)) => a.cmp(b),
            // NULL and MISSING share a rank
            // Two datetimes share a rank, and compare by their keys
            _ => type_rank(a)
                .cmp(&type_rank(b))
                .then_with(|| DatetimeKey::of(a).cmp(&DatetimeKey::of(b))),
        },
    }
}

/// [`eqg_cmp`] of two rows with as many keys, the first key first.
pub(crate) fn eqg_rows_cmp(a: &[ValueRef<'_>], b: &[ValueRef<'_>]) -> Ordering {
    a.iter()
        .zip(b)
        .map(|(x, y)| eqg_cmp(x, y))
        .find(|cmp| cmp.is_ne())
        .unwrap_or(Ordering::Equal)
}

/// Whether two rows of keys, the attributes of tuples with the same names, make tuples that are `eqg`. A MISSING
/// attribute is absent, so it is not `eqg` to one that is NULL.
pub(crate) fn eqg_attributes(a: &[ValueRef<'_>], b: &[ValueRef<'_>]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|pair| match pair {
            (ValueRef::Missing, ValueRef::Missing) => true,
            (ValueRef::Missing, _) | (_, ValueRef::Missing) => false,
            (x, y) => eqg_cmp(x, y).is_eq(),
        })
}

/// Whether two rows of keys are `eqg`, key by key.
pub(crate) fn eqg_rows(a: &[ValueRef<'_>], b: &[ValueRef<'_>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| eqg_cmp(x, y).is_eq())
}

/// `items` without duplicates under `eqg`, each first occurrence in order (for
/// `COLL_*(DISTINCT ...)`). The keys are made in `arena`.
pub(crate) fn distinct<'a>(items: &[ValueRef<'a>], arena: &'a Arena) -> Result<Vec<ValueRef<'a>>> {
    let hasher = EqgHasher::new();
    let mut seen: FxHashMap<u64, Vec<usize>> = FxHashMap::default();
    let (mut kept, mut kept_keys) = (Vec::new(), Vec::new());
    for item in items {
        let key = eqg_key(*item, arena)?;
        let indexes = seen.entry(hasher.hash(&key)).or_default();
        if !indexes
            .iter()
            .any(|&i| eqg_cmp(&kept_keys[i], &key).is_eq())
        {
            indexes.push(kept.len());
            kept.push(*item);
            kept_keys.push(key);
        }
    }
    Ok(kept)
}

/// A hash of keys (`eqg_key`) consistent with `eqg`: `eqg` values hash alike. It is keyed
/// afresh for each hasher, so a query's data can't be chosen to make its values collide.
#[derive(Debug, Default)]
pub(crate) struct EqgHasher {
    keys: RandomState,
}

impl EqgHasher {
    pub(crate) fn new() -> Self {
        EqgHasher::default()
    }

    pub(crate) fn hash(&self, key: &ValueRef<'_>) -> u64 {
        let mut state = self.keys.build_hasher();
        write_key(key, &mut state);
        state.finish()
    }

    /// The hash of a row of keys, in order.
    pub(crate) fn hash_row(&self, row: &[ValueRef<'_>]) -> u64 {
        let mut state = self.keys.build_hasher();
        for key in row {
            write_key(key, &mut state);
        }
        state.finish()
    }

    /// The hash of a row of keys that [`eqg_attributes`] compares.
    pub(crate) fn hash_attributes(&self, row: &[ValueRef<'_>]) -> u64 {
        let mut state = self.keys.build_hasher();
        for key in row {
            match key {
                // No tag of `write_key`
                ValueRef::Missing => state.write_u8(0),
                _ => write_key(key, &mut state),
            }
        }
        state.finish()
    }
}

fn write_key(key: &ValueRef<'_>, state: &mut impl Hasher) {
    match key {
        ValueRef::Missing | ValueRef::Null => state.write_u8(1),
        ValueRef::Bool(b) => {
            state.write_u8(2);
            b.hash(state);
        }
        ValueRef::I64(_) | ValueRef::F64(_) | ValueRef::Decimal(_) => {
            match Number::of(key).expect("a number").canonical() {
                // Without the tag of `Canonical`, as most keys are integers
                Canonical::Int(n) => {
                    state.write_u8(3);
                    state.write_i64(n);
                }
                number => {
                    state.write_u8(16);
                    number.hash(state);
                }
            }
        }
        ValueRef::Str(s) => {
            state.write_u8(4);
            s.hash(state);
        }
        ValueRef::Bytes(b) => {
            state.write_u8(5);
            b.hash(state);
        }
        // A key's bags and tuples are sorted, so they hash in order like lists
        ValueRef::List(items) | ValueRef::Bag(items) => {
            state.write_u8(if matches!(key, ValueRef::List(_)) {
                6
            } else {
                7
            });
            state.write_usize(items.len());
            for item in *items {
                write_key(item, state);
            }
        }
        ValueRef::Tuple(tuple) => {
            state.write_u8(8);
            state.write_usize(tuple.fields.len());
            for field in tuple.fields {
                field.name.hash(state);
                write_key(&field.value, state);
            }
        }
        ValueRef::Date(_) | ValueRef::Time(_) | ValueRef::Timestamp(_) => {
            state.write_u8(10);
            // The number alone: a time and an instant rarely share one
            if let Some(DatetimeKey::TimeOfDay(micros) | DatetimeKey::Instant(micros)) =
                DatetimeKey::of(key)
            {
                state.write_i64(micros);
            }
        }
        ValueRef::Interval(i) => {
            state.write_u8(13);
            i.hash(state);
        }
        ValueRef::Variant(bytes, type_name) => {
            state.write_u8(9);
            type_name.hash(state);
            bytes.hash(state);
        }
        ValueRef::Graph(g) => {
            state.write_u8(14);
            g.hash(state);
        }
        ValueRef::Json(node) => {
            state.write_u8(15);
            JsonView::from_trusted(node).hash(state);
        }
    }
}

/// Compares two values.
type Cmp<'c> = &'c dyn Fn(&ValueRef<'_>, &ValueRef<'_>) -> Ordering;

fn same_type(a: &ValueRef<'_>, b: &ValueRef<'_>) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
}

/// Two lists, tuples or bags of the same type, their elements compared with `cmp`:
/// - lists element by element, a prefix first;
/// - bags as lists of their elements sorted by `canon`;
/// - tuples field by field, each tuple's fields sorted by name then value (by `canon`):
///   names first, then values.
fn cmp_collections(a: &ValueRef<'_>, b: &ValueRef<'_>, cmp: Cmp<'_>, canon: Cmp<'_>) -> Ordering {
    match (a, b) {
        (ValueRef::List(a), ValueRef::List(b)) => cmp_seq(a, b, cmp),
        (ValueRef::Bag(a), ValueRef::Bag(b)) => {
            cmp_seq(&sorted_bag(a, canon), &sorted_bag(b, canon), cmp)
        }
        (ValueRef::Tuple(a), ValueRef::Tuple(b)) => {
            let (a, b) = (sorted_fields(a, canon), sorted_fields(b, canon));
            a.iter()
                .zip(&b)
                .map(|((xn, xv), (yn, yv))| xn.cmp(yn).then_with(|| cmp(xv, yv)))
                .find(|ord| ord.is_ne())
                .unwrap_or_else(|| a.len().cmp(&b.len()))
        }
        _ => type_rank(a).cmp(&type_rank(b)),
    }
}

fn cmp_seq(a: &[ValueRef<'_>], b: &[ValueRef<'_>], cmp: Cmp<'_>) -> Ordering {
    a.iter()
        .zip(b)
        .map(|(x, y)| cmp(x, y))
        .find(|ord| ord.is_ne())
        .unwrap_or_else(|| a.len().cmp(&b.len()))
}

fn sorted_bag<'a>(bag: &[ValueRef<'a>], canon: Cmp<'_>) -> Vec<ValueRef<'a>> {
    let mut elems = bag.to_vec();
    elems.sort_by(|x, y| canon(x, y));
    elems
}

fn sorted_fields<'a>(tuple: &TupleRef<'a>, canon: Cmp<'_>) -> Vec<(&'a str, ValueRef<'a>)> {
    let mut fields: Vec<_> = tuple.fields.iter().map(|f| (f.name, f.value)).collect();
    fields.sort_by(|(xn, xv), (yn, yv)| xn.cmp(yn).then_with(|| canon(xv, yv)));
    fields
}

/// The rank of a value's type in PartiQL's order. Numbers share a rank, and so do NULL and MISSING.
fn type_rank(v: &ValueRef<'_>) -> u8 {
    match v {
        ValueRef::Missing | ValueRef::Null => 0,
        ValueRef::Bool(_) => 1,
        ValueRef::I64(_) | ValueRef::F64(_) | ValueRef::Decimal(_) => 2,
        // Datetimes after numbers, as in the legacy evaluator
        ValueRef::Date(_) | ValueRef::Time(_) | ValueRef::Timestamp(_) => 3,
        ValueRef::Interval(_) => 6,
        ValueRef::Str(_) => 7,
        ValueRef::Bytes(_) => 8,
        ValueRef::List(_) => 9,
        ValueRef::Tuple(_) => 10,
        ValueRef::Bag(_) => 11,
        // After every other complex value, as in `partiql_value`
        ValueRef::Graph(_) => 12,
        // Not decoded: an Ion variant orders after every other type but JSON
        ValueRef::Variant(_, _) => 13,
        // Last, as in `partiql_value`
        ValueRef::Json(_) => 14,
    }
}

/// A number, compared by value across types.
#[derive(Clone, Copy)]
enum Number {
    Int(i64),
    Float(f64),
    Decimal(Decimal),
}

/// A number written one way for each value, so that equal numbers hash alike: an integer
/// that fits an `i64` as one, else a decimal that holds it exactly, else a float.
#[derive(Hash)]
enum Canonical {
    Int(i64),
    /// A normalized decimal's mantissa and scale.
    Decimal(i128, u32),
    /// A float that is neither an integer nor a decimal: an infinity, NaN (one for all of
    /// them), or one whose exact value has more digits than a decimal holds.
    Float(u64),
}

impl Number {
    fn of(v: &ValueRef<'_>) -> Option<Self> {
        match v {
            ValueRef::I64(n) => Some(Number::Int(*n)),
            ValueRef::F64(n) => Some(Number::Float(*n)),
            ValueRef::Decimal(n) => Some(Number::Decimal(*n)),
            _ => None,
        }
    }

    /// Exact, so a total order: NaN sorts before every other number (then -inf, the finite
    /// numbers, +inf).
    fn cmp(self, other: Self) -> Ordering {
        match (self, other) {
            (Number::Int(a), Number::Int(b)) => a.cmp(&b),
            (Number::Decimal(a), Number::Decimal(b)) => a.cmp(&b),
            (Number::Float(a), Number::Float(b)) => cmp_floats(a, b),
            (Number::Int(a), Number::Decimal(b)) => Decimal::from(a).cmp(&b),
            (Number::Decimal(a), Number::Int(b)) => a.cmp(&Decimal::from(b)),
            // Every i64 is a decimal: `as f64` would round it
            (Number::Int(a), Number::Float(b)) => cmp_float_decimal(b, Decimal::from(a)).reverse(),
            (Number::Float(a), Number::Int(b)) => cmp_float_decimal(a, Decimal::from(b)),
            (Number::Float(a), Number::Decimal(b)) => cmp_float_decimal(a, b),
            (Number::Decimal(a), Number::Float(b)) => cmp_float_decimal(b, a).reverse(),
        }
    }

    /// Numbers `cmp` finds equal have the same canonical form.
    fn canonical(self) -> Canonical {
        match self {
            Number::Int(n) => Canonical::Int(n),
            Number::Decimal(d) => canonical_decimal(d),
            Number::Float(f) if f.is_nan() => Canonical::Float(f64::NAN.to_bits()),
            Number::Float(f) if f.is_infinite() => Canonical::Float(f.to_bits()),
            Number::Float(f) => match exact_decimal(f) {
                Some(d) => canonical_decimal(d),
                None => Canonical::Float(f.to_bits()),
            },
        }
    }
}

fn canonical_decimal(d: Decimal) -> Canonical {
    let d = d.normalize();
    match (d.scale(), i64::try_from(d.mantissa())) {
        (0, Ok(n)) => Canonical::Int(n),
        _ => Canonical::Decimal(d.mantissa(), d.scale()),
    }
}

/// The decimal equal to a finite float, if one is: a float is `m / 2^k` (`m` odd), whose
/// decimal digits are `m * 5^k / 10^k`, so it is one when `k` is at most a decimal's 28
/// digits of scale and `m * 5^k` fits its 96 bits.
fn exact_decimal(f: f64) -> Option<Decimal> {
    if f == 0.0 {
        return Some(Decimal::ZERO);
    }
    let bits = f.to_bits();
    let biased_exp = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1 << 52) - 1);
    let (mut mant, mut exp) = match biased_exp {
        0 => (fraction as u128, -1074),
        _ => ((fraction | 1 << 52) as u128, biased_exp - 1075),
    };
    while mant % 2 == 0 && exp < 0 {
        mant /= 2;
        exp += 1;
    }
    const DECIMAL_MAX: u128 = (1 << 96) - 1;
    let (digits, scale) = if exp >= 0 {
        // `mant < 2^53`, so it fits 96 bits shifted by at most 43
        if exp > 43 {
            return None;
        }
        (mant << exp, 0)
    } else {
        let scale = u32::try_from(-exp).ok().filter(|&s| s <= 28)?;
        // `5^28 < 2^66`, so this fits 128 bits
        (mant * 5u128.pow(scale), scale)
    };
    if digits > DECIMAL_MAX {
        return None;
    }
    let signed = i128::try_from(digits).ok()?;
    let signed = if f < 0.0 { -signed } else { signed };
    Decimal::try_from_i128_with_scale(signed, scale).ok()
}

/// NaN first; otherwise IEEE order (-0 equals 0).
fn cmp_floats(a: f64, b: f64) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
    }
}

/// Compare a float with a decimal exactly. Converting either to the other's type rounds,
/// which breaks transitivity (and makes `sort_by` panic).
fn cmp_float_decimal(a: f64, b: Decimal) -> Ordering {
    if a.is_nan() || a == f64::NEG_INFINITY {
        return Ordering::Less;
    }
    if a == f64::INFINITY {
        return Ordering::Greater;
    }
    let sign = |negative: bool, zero: bool| match (zero, negative) {
        (true, _) => 0,
        (false, true) => -1,
        (false, false) => 1,
    };
    let (sign_a, sign_b) = (
        sign(a < 0.0, a == 0.0),
        sign(b.is_sign_negative(), b.is_zero()),
    );
    if sign_a != sign_b {
        return sign_a.cmp(&sign_b);
    }
    let magnitude = cmp_magnitudes(a.abs(), b.mantissa().unsigned_abs(), b.scale());
    if sign_a < 0 {
        magnitude.reverse()
    } else {
        magnitude
    }
}

/// Compare a finite `x >= 0` with `m / 10^scale` (a decimal's magnitude: `m < 2^96`,
/// `scale <= 28`) exactly, as `mant * 2^exp * 10^scale` against `m`.
fn cmp_magnitudes(x: f64, m: u128, scale: u32) -> Ordering {
    let bits = x.to_bits();
    let biased_exp = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1 << 52) - 1);
    let (mant, exp) = match biased_exp {
        0 => (fraction as u128, -1074),
        _ => ((fraction | 1 << 52) as u128, biased_exp - 1075),
    };
    let pow10 = 10u128.pow(scale);
    let bit_len = |n: u128| 128 - n.leading_zeros() as i32;
    if exp >= 0 {
        // `mant * 2^exp` needs `bit_len(mant) + exp` bits; `m` fewer than 97
        if bit_len(mant) + exp > 127 {
            return Ordering::Greater;
        }
        match (mant << exp).checked_mul(pow10) {
            Some(lhs) => lhs.cmp(&m),
            None => Ordering::Greater,
        }
    } else {
        // `mant * 10^scale` against `m * 2^-exp`, in 256 bits
        let k = -exp;
        if m == 0 {
            return mant.cmp(&0);
        }
        if bit_len(m) + k > 256 {
            return Ordering::Less;
        }
        mul_wide(mant, pow10).cmp(&shl_wide(m, k as u32))
    }
}

/// `a * b` as (high, low) 128-bit words, for `a < 2^64`.
fn mul_wide(a: u128, b: u128) -> (u128, u128) {
    let (b_hi, b_lo) = (b >> 64, b & u64::MAX as u128);
    let (lo, hi) = (a * b_lo, a * b_hi);
    let (low, carry) = lo.overflowing_add(hi << 64);
    ((hi >> 64) + carry as u128, low)
}

/// `m << k` as (high, low) 128-bit words, for a result under `2^256`.
fn shl_wide(m: u128, k: u32) -> (u128, u128) {
    match k {
        0 => (0, m),
        1..=127 => (m >> (128 - k), m << k),
        _ => (m << (k - 128), 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::Arena;
    use crate::value::{Date, Offset, Time, Timestamp};
    use partiql_logical::Type;
    use partiql_value::Interval;
    use std::str::FromStr;

    // `contains_json` finds a value of type JSON at any depth, with its own stack, so a value nested 100,000 levels
    // deep doesn't overflow it. `eqg_key` refuses such a value, and `=` refuses it only after the NULL rules.
    #[test]
    fn contains_json_at_any_depth() {
        let arena = Arena::default();
        let json = ValueRef::Json(&[1]);
        let mut deep = json;
        for _ in 0..100_000 {
            deep = ValueRef::List(arena.alloc_slice(&[deep]));
        }
        assert!(contains_json(&deep));
        assert!(!contains_json(&ValueRef::List(
            arena.alloc_slice(&[ValueRef::I64(1)])
        )));
        let nested = ValueRef::List(arena.alloc_slice(&[ValueRef::I64(1), json]));
        assert!(matches!(
            eqg_key(nested, &arena),
            Err(EngineError::Json(e)) if e.is_fatal()
        ));
        assert!(matches!(
            eq(nested, ValueRef::Null, &arena),
            Ok(ValueRef::Null)
        ));
        assert!(eq(nested, ValueRef::I64(1), &arena).is_err());
    }

    /// A value's type has the name of its cast target, so that errors name a type one way.
    #[test]
    fn type_names() {
        let arena = Arena::default();
        let graph = crate::value::GraphHandle::from(
            crate::value::VmGraph::try_from_simple(
                &partiql_value::GraphBuilder::new().build().unwrap(),
            )
            .unwrap(),
        );
        let tuple = ValueRef::Tuple(arena.alloc_tuple_ref(TupleRef { fields: &[] }));
        let utc = Offset::minutes(0).unwrap();
        let date = Date::from_ymd(2000, 1, 1).unwrap();
        let time = |offset| Time::from_hms_micro(0, 0, 0, 0, offset, 0).unwrap();
        let timestamp = |offset| Timestamp::from_local(date, time(offset), offset, 0).unwrap();
        for (value, target) in [
            (ValueRef::Bool(true), Type::BooleanType),
            (ValueRef::I64(1), Type::Integer4Type),
            (ValueRef::F64(1.0), Type::DoublePrecisionType),
            (dec("1"), Type::DecimalType),
            (ValueRef::Str("a"), Type::StringType),
            (ValueRef::Date(date), Type::DateType),
            (ValueRef::Time(time(Offset::NONE)), Type::TimeType),
            (
                ValueRef::Timestamp(timestamp(Offset::NONE)),
                Type::TimestampType,
            ),
            (
                ValueRef::Timestamp(timestamp(utc)),
                Type::ZonedTimestampType,
            ),
            (ValueRef::List(&[]), Type::ListType),
            (ValueRef::Bag(&[]), Type::BagType),
            (tuple, Type::StructType),
        ] {
            assert_eq!(type_name(&value), target.name(), "{value:?}");
        }
        for (value, name) in [
            (ValueRef::Missing, "MISSING"),
            (ValueRef::Null, "NULL"),
            (ValueRef::Bytes(b"a"), "BLOB"),
            (ValueRef::Time(time(utc)), "TIME WITH TIME ZONE"),
            (ValueRef::Interval(Interval::from_months(1)), "INTERVAL"),
            (ValueRef::Variant(b"", "ion"), "VARIANT"),
            (ValueRef::Graph(graph.as_ref()), "GRAPH"),
        ] {
            assert_eq!(type_name(&value), name, "{value:?}");
        }
    }

    fn dec(s: &str) -> ValueRef<'static> {
        ValueRef::Decimal(Decimal::from_str(s).unwrap())
    }

    /// Numbers near where conversions round: 2^53 (f64's integer precision), decimals
    /// that floats approximate, and the ends of each type's range.
    fn numbers() -> Vec<ValueRef<'static>> {
        let mut v = vec![
            ValueRef::I64(9_007_199_254_740_992),
            ValueRef::I64(9_007_199_254_740_993),
            ValueRef::F64(9_007_199_254_740_992.0),
            dec("9007199254740992.5"),
            ValueRef::I64(i64::MAX),
            ValueRef::I64(i64::MIN),
            ValueRef::F64(i64::MAX as f64),
            ValueRef::F64(i64::MIN as f64),
            dec("9223372036854775808"),
            dec("-9223372036854775808"),
            ValueRef::F64(0.1),
            dec("0.1"),
            dec("0.1000000000000000055511151231"),
            ValueRef::F64(0.5),
            dec("0.5"),
            dec("0.50"),
            ValueRef::F64(1e-300),
            ValueRef::F64(-1e-300),
            dec("0.0000000000000000000000000001"),
            ValueRef::F64(1e20),
            dec("100000000000000000000"),
            ValueRef::F64(1e300),
            ValueRef::F64(-1e300),
            ValueRef::Decimal(Decimal::MAX),
            ValueRef::Decimal(Decimal::MIN),
            ValueRef::F64(0.0),
            ValueRef::F64(-0.0),
            ValueRef::I64(0),
            dec("0"),
            dec("-0.0"),
            dec("1.0"),
            ValueRef::F64(1.0),
            dec("-1.5"),
            ValueRef::F64(-1.5),
            ValueRef::F64(f64::NAN),
            ValueRef::F64(-f64::NAN),
            ValueRef::F64(f64::INFINITY),
            ValueRef::F64(f64::NEG_INFINITY),
        ];
        v.extend((-3..=3).map(ValueRef::I64));
        v
    }

    /// Values of every type, numbers among them, nested in collections and tuples.
    fn values(arena: &Arena) -> Vec<ValueRef<'_>> {
        use crate::value::TupleField;
        let tuple = |fields: &[(&'static str, ValueRef<'static>)]| {
            let fields: Vec<_> = fields
                .iter()
                .map(|&(name, value)| TupleField { name, value })
                .collect();
            ValueRef::Tuple(arena.alloc_tuple_ref(TupleRef {
                fields: arena.alloc_slice(&fields),
            }))
        };
        let one = [ValueRef::I64(1), ValueRef::F64(1.0), dec("1.00")];
        let mut v = numbers();
        v.extend([
            ValueRef::Missing,
            ValueRef::Null,
            ValueRef::Bool(true),
            ValueRef::Bool(false),
            ValueRef::Str("a"),
            ValueRef::Str("b"),
            ValueRef::Bytes(b"a"),
            ValueRef::Variant(b"2000T", "Ion"),
            ValueRef::Variant(b"2000-01-01T", "Ion"),
        ]);
        // Intervals of both kinds, alone and in bags in either order
        let day = ValueRef::Interval(Interval::from_nanos(86_400_000_000_000).expect("in range"));
        let month = ValueRef::Interval(Interval::from_months(1));
        v.extend([
            day,
            month,
            ValueRef::Interval(Interval::from_months(0)),
            ValueRef::Interval(Interval::from_nanos(0).expect("in range")),
            ValueRef::Interval(Interval::from_nanos(-1).expect("in range")),
            ValueRef::Bag(arena.alloc_slice(&[day, month])),
            ValueRef::Bag(arena.alloc_slice(&[month, day])),
        ]);
        for n in one {
            v.push(ValueRef::List(arena.alloc_slice(&[n, ValueRef::Null])));
            v.push(ValueRef::List(arena.alloc_slice(&[ValueRef::Null, n])));
            v.push(ValueRef::Bag(arena.alloc_slice(&[n, ValueRef::Null])));
            v.push(ValueRef::Bag(arena.alloc_slice(&[ValueRef::Null, n])));
            v.push(ValueRef::Bag(arena.alloc_slice(&[n, ValueRef::Missing])));
            v.push(tuple(&[("a", n), ("b", ValueRef::Null)]));
            v.push(tuple(&[("b", ValueRef::Null), ("a", n)]));
            v.push(tuple(&[("a", n), ("b", ValueRef::Missing)]));
            v.push(tuple(&[("a", n)]));
            v.push(tuple(&[("a", n), ("a", ValueRef::Str("x"))]));
            v.push(tuple(&[("a", ValueRef::Str("x")), ("a", n)]));
        }
        v.push(ValueRef::List(&[]));
        v.push(ValueRef::Bag(&[]));
        v.push(tuple(&[]));
        // Graphs: two equal ones in different `Arc`s, one that differs, and graphs nested in
        // a bag, so the graph rank sits between bags and Ion values
        let graph = |payload: i64| {
            let g = partiql_value::GraphBuilder::new()
                .node("a", ["A"], Some(partiql_value::Value::from(payload)))
                .build()
                .unwrap();
            let g = crate::value::VmGraph::try_from_simple(&g).unwrap();
            ValueRef::Graph(arena.alloc_graph(crate::value::GraphHandle::from(g)))
        };
        let (g1, g1_again, g2) = (graph(1), graph(1), graph(2));
        v.extend([g1, g1_again, g2]);
        v.push(ValueRef::Bag(arena.alloc_slice(&[g1, g2])));
        v.push(ValueRef::Bag(arena.alloc_slice(&[g2, g1_again])));
        v
    }

    fn cmp(a: &ValueRef<'_>, b: &ValueRef<'_>) -> Ordering {
        order_cmp(a, b, true, false)
    }

    fn keys<'a>(values: &[ValueRef<'a>], arena: &'a Arena) -> Vec<ValueRef<'a>> {
        values
            .iter()
            .map(|v| eqg_key(*v, arena).expect("valid Ion"))
            .collect()
    }

    fn eqg(a: &ValueRef<'_>, b: &ValueRef<'_>) -> bool {
        let arena = Arena::default();
        let (a, b) = (eqg_key(*a, &arena).unwrap(), eqg_key(*b, &arena).unwrap());
        eqg_cmp(&a, &b).is_eq()
    }

    #[test]
    fn number_order_is_total() {
        let v = numbers();
        for a in &v {
            for b in &v {
                assert_eq!(cmp(a, b), cmp(b, a).reverse(), "{a:?} vs {b:?}");
                for c in &v {
                    if cmp(a, b).is_le() && cmp(b, c).is_le() {
                        assert!(cmp(a, c).is_le(), "{a:?} <= {b:?} <= {c:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn numbers_compare_exactly() {
        let lt = |a: ValueRef<'_>, b: ValueRef<'_>| assert_eq!(cmp(&a, &b), Ordering::Less);
        let eq = |a: ValueRef<'_>, b: ValueRef<'_>| assert_eq!(cmp(&a, &b), Ordering::Equal);
        lt(
            ValueRef::F64(9_007_199_254_740_992.0),
            ValueRef::I64(9_007_199_254_740_993),
        );
        eq(
            ValueRef::F64(9_007_199_254_740_992.0),
            ValueRef::I64(9_007_199_254_740_992),
        );
        // 0.1 as a float is 0.1000000000000000055511151231257827…
        lt(dec("0.1"), ValueRef::F64(0.1));
        lt(ValueRef::F64(0.1), dec("0.1000000000000000055511151232"));
        lt(ValueRef::F64(0.0), ValueRef::F64(1e-300));
        lt(ValueRef::F64(1e-300), dec("0.0000000000000000000000000001"));
        lt(ValueRef::Decimal(Decimal::MAX), ValueRef::F64(1e300));
        lt(ValueRef::F64(f64::NAN), ValueRef::F64(f64::NEG_INFINITY));
        lt(ValueRef::F64(f64::NEG_INFINITY), ValueRef::I64(i64::MIN));
        eq(ValueRef::F64(-0.0), dec("0"));
        eq(ValueRef::F64(-1.5), dec("-1.5"));
    }

    #[test]
    fn eqg_order_is_total() {
        let arena = Arena::default();
        let v = keys(&values(&arena), &arena);
        for a in &v {
            for b in &v {
                assert_eq!(eqg_cmp(a, b), eqg_cmp(b, a).reverse(), "{a:?} vs {b:?}");
                for c in &v {
                    if eqg_cmp(a, b).is_le() && eqg_cmp(b, c).is_le() {
                        assert!(eqg_cmp(a, c).is_le(), "{a:?} <= {b:?} <= {c:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn eqg_values_hash_alike() {
        let arena = Arena::default();
        let v = keys(&values(&arena), &arena);
        let hasher = EqgHasher::new();
        for a in &v {
            for b in &v {
                if eqg_cmp(a, b).is_eq() {
                    assert_eq!(hasher.hash(a), hasher.hash(b), "{a:?} eqg {b:?}");
                }
            }
        }
    }

    /// Over random values: `eqg` is equality of a form written without it, and equal keys hash alike.
    #[test]
    fn random_keys_compare_and_hash_alike() {
        /// A value, and its form: numbers by value, no MISSING attributes, bags and tuples sorted.
        fn random<'a>(
            below: &mut impl FnMut(usize) -> usize,
            depth: usize,
            arena: &'a Arena,
        ) -> (ValueRef<'a>, String) {
            let kinds = if depth == 0 { 10 } else { 16 };
            let (value, form) = match below(kinds) {
                0 | 1 => (ValueRef::Null, "absent"),
                2 | 3 => (ValueRef::Missing, "absent"),
                4 => (ValueRef::F64(f64::NAN), "nan"),
                5 => (ValueRef::I64(1), "1"),
                6 => (ValueRef::F64(1.0), "1"),
                7 => (dec("1.00"), "1"),
                8 => (ValueRef::F64(0.5), "0.5"),
                9 => (dec("0.50"), "0.5"),
                kind => {
                    let items: Vec<_> = (0..below(4))
                        .map(|_| random(below, depth - 1, arena))
                        .collect();
                    let values: Vec<_> = items.iter().map(|(value, _)| *value).collect();
                    let mut forms: Vec<_> = items.iter().map(|(_, form)| form.clone()).collect();
                    let (value, name) = match kind {
                        10 | 11 => (ValueRef::List(arena.alloc_slice(&values)), "list"),
                        12 | 13 => (ValueRef::Bag(arena.alloc_slice(&values)), "bag"),
                        _ => {
                            let names: Vec<_> =
                                items.iter().map(|_| ["a", "b"][below(2)]).collect();
                            let field = |(&name, &value)| TupleField { name, value };
                            let fields: Vec<_> = names.iter().zip(&values).map(field).collect();
                            forms = (names.iter().zip(&items))
                                .filter(|(_, (value, _))| !matches!(value, ValueRef::Missing))
                                .map(|(name, (_, form))| format!("{name}: {form}"))
                                .collect();
                            let fields = arena.alloc_slice(&fields);
                            let tuple = arena.alloc_tuple_ref(TupleRef { fields });
                            (ValueRef::Tuple(tuple), "tuple")
                        }
                    };
                    if name != "list" {
                        forms.sort();
                    }
                    return (value, format!("{name}({})", forms.join(", ")));
                }
            };
            (value, form.to_string())
        }

        let arena = Arena::default();
        let mut state = 7u64;
        let mut below = |n: usize| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize % n
        };
        let hasher = EqgHasher::new();
        let keys: Vec<_> = (0..600)
            .map(|_| {
                let (value, form) = random(&mut below, 3, &arena);
                let key = eqg_key(value, &arena).unwrap();
                (key, hasher.hash(&key), form)
            })
            .collect();
        let mut equal = 0;
        for (i, (a, a_hash, a_form)) in keys.iter().enumerate() {
            for (b, b_hash, b_form) in &keys[..i] {
                let order = eqg_cmp(a, b);
                assert_eq!(order.is_eq(), a_form == b_form, "{a:?} and {b:?}");
                assert_eq!(order, eqg_cmp(b, a).reverse(), "{a:?} and {b:?}");
                if order.is_eq() {
                    assert_eq!(a_hash, b_hash, "{a:?} and {b:?}");
                    equal += usize::from(a_form.contains('('));
                }
            }
        }
        assert!(equal > 500, "{equal} pairs of equal collections");
    }

    /// A hash join looks a value up by its key's hash, so it must not miss a value
    /// that `=` finds, nor find another.
    #[test]
    fn equal_values_share_a_key() {
        let arena = Arena::default();
        let mut v = values(&arena);
        let offsets = [None, Some(0), Some(60), Some(-90)]
            .map(|minutes| minutes.map_or(Offset::NONE, |m| Offset::minutes(m).unwrap()));
        const HOUR: i64 = 3_600_000_000;
        for offset in offsets {
            for precision in [0, 6] {
                for micros in [0, HOUR, 3 * HOUR / 2, 23 * HOUR] {
                    v.extend(Time::from_parts(micros, offset, precision).map(ValueRef::Time));
                    let at = Timestamp::from_parts(micros, offset, precision);
                    v.extend(at.map(ValueRef::Timestamp));
                }
            }
        }
        v.extend([0, 1].map(|days| ValueRef::Date(Date::from_days(days).unwrap())));
        let hasher = EqgHasher::new();
        let mut equal = 0;
        for a in &v {
            for b in &v {
                if let Ok(ValueRef::Bool(true)) = eq(*a, *b, &arena) {
                    let (x, y) = (eqg_key(*a, &arena).unwrap(), eqg_key(*b, &arena).unwrap());
                    assert_eq!(hasher.hash(&x), hasher.hash(&y), "{a:?} = {b:?}");
                    assert!(
                        matches!(eq(x, y, &arena), Ok(ValueRef::Bool(true))),
                        "{a:?} = {b:?}"
                    );
                    equal += 1;
                }
                // And a key it finds is of an equal value
                if let (Ok(x), Ok(y)) = (eqg_key(*a, &arena), eqg_key(*b, &arena)) {
                    if let Ok(ValueRef::Bool(true)) = eq(x, y, &arena) {
                        let values = eq(*a, *b, &arena);
                        assert!(
                            matches!(values, Ok(ValueRef::Bool(true))),
                            "{a:?} and {b:?}"
                        );
                    }
                }
            }
        }
        assert!(equal > v.len(), "few values are equal to another");
    }

    #[test]
    fn eqg_tells_values_apart() {
        let arena = Arena::default();
        let same = |a: ValueRef<'_>, b: ValueRef<'_>| assert!(eqg(&a, &b), "{a:?} eqg {b:?}");
        let apart = |a: ValueRef<'_>, b: ValueRef<'_>| assert!(!eqg(&a, &b), "{a:?} vs {b:?}");
        same(ValueRef::I64(1), ValueRef::F64(1.0));
        same(ValueRef::I64(1), dec("1.00"));
        same(ValueRef::F64(0.5), dec("0.50"));
        same(ValueRef::F64(1e20), dec("100000000000000000000"));
        same(ValueRef::F64(f64::NAN), ValueRef::F64(-f64::NAN));
        same(ValueRef::F64(-0.0), ValueRef::I64(0));
        same(ValueRef::Null, ValueRef::Null);
        same(ValueRef::Missing, ValueRef::Missing);
        same(ValueRef::Null, ValueRef::Missing);
        apart(ValueRef::F64(0.1), dec("0.1"));
        apart(ValueRef::I64(1), ValueRef::Str("1"));
        apart(ValueRef::Bool(true), ValueRef::I64(1));
        let bag = |items: &[ValueRef<'static>]| ValueRef::Bag(arena.alloc_slice(items));
        let list = |items: &[ValueRef<'static>]| ValueRef::List(arena.alloc_slice(items));
        same(
            bag(&[ValueRef::I64(1), ValueRef::I64(2)]),
            bag(&[ValueRef::F64(2.0), ValueRef::I64(1)]),
        );
        apart(
            list(&[ValueRef::I64(1), ValueRef::I64(2)]),
            list(&[ValueRef::I64(2), ValueRef::I64(1)]),
        );
        apart(list(&[ValueRef::I64(1)]), bag(&[ValueRef::I64(1)]));
        // Intervals are eqg by kind and amount: a day is 24 hours, never a month
        let hours =
            |h: i128| ValueRef::Interval(Interval::from_nanos(h * 3_600_000_000_000).unwrap());
        same(hours(24), hours(24));
        same(bag(&[hours(24), hours(1)]), bag(&[hours(1), hours(24)]));
        apart(hours(24), hours(25));
        apart(
            ValueRef::Interval(Interval::from_months(0)),
            ValueRef::Interval(Interval::from_nanos(0).unwrap()),
        );
        apart(list(&[hours(1), hours(2)]), list(&[hours(2), hours(1)]));
        same(list(&[ValueRef::Null]), list(&[ValueRef::Missing]));
        apart(list(&[ValueRef::Null]), list(&[]));
        // An Ion value is the value it holds, its annotations dropped; one the VM has no type
        // for is its Ion value, however written
        let ion = |text: &'static str| ValueRef::Variant(text.as_bytes(), "Ion");
        same(ion("a::1"), ValueRef::I64(1));
        same(
            ion("[a::1, 2e0]"),
            list(&[ValueRef::I64(1), ValueRef::I64(2)]),
        );
        same(ion("2000-01-01T00:00Z"), ion(" 2000-01-01T00:00+00:00"));
        same(ion("2000-01-01T00:00Z"), ion("a::2000-01-01T00:00Z"));
        same(
            list(&[ion("2000-01-01T00:00Z")]),
            ion("[2000-01-01T00:00Z]"),
        );
        apart(ion("2000-01-01T00:00Z"), ion("2000-01-01T00:01Z"));
    }

    /// `=` on collections uses canonical nested `eqg`; at the top NULL and MISSING give NULL,
    /// and bare NaN equals nothing.
    #[test]
    fn eq_on_collections_uses_canonical_nested_eqg() {
        let arena = Arena::default();
        let v = values(&arena);
        for a in &v {
            for b in &v {
                let result = eq(*a, *b, &arena).unwrap();
                let expected = match (a, b) {
                    (ValueRef::Null | ValueRef::Missing, _)
                    | (_, ValueRef::Null | ValueRef::Missing) => ValueRef::Null,
                    _ if [a, b]
                        .iter()
                        .any(|v| matches!(v, ValueRef::F64(f) if f.is_nan())) =>
                    {
                        ValueRef::Bool(false)
                    }
                    (ValueRef::List(_), ValueRef::List(_))
                    | (ValueRef::Bag(_), ValueRef::Bag(_)) => {
                        ValueRef::Bool(super::collection_eq_cmp(a, b).is_eq())
                    }
                    (ValueRef::Tuple(_), ValueRef::Tuple(_))
                    | (ValueRef::Variant(..), ValueRef::Variant(..)) => ValueRef::Bool(
                        super::collection_eq_cmp(
                            &eqg_key(*a, &arena).unwrap(),
                            &eqg_key(*b, &arena).unwrap(),
                        )
                        .is_eq(),
                    ),
                    _ => ValueRef::Bool(
                        super::eqg_cmp(
                            &eqg_key(*a, &arena).unwrap(),
                            &eqg_key(*b, &arena).unwrap(),
                        )
                        .is_eq(),
                    ),
                };
                assert_eq!(
                    format!("{result:?}"),
                    format!("{expected:?}"),
                    "{a:?} = {b:?}"
                );
            }
        }
    }

    #[test]
    fn distinct_keeps_first_occurrences_in_order() {
        let items = [
            ValueRef::I64(2),
            ValueRef::F64(1.0),
            ValueRef::Null,
            ValueRef::I64(1),
            dec("2.0"),
            ValueRef::Missing,
            ValueRef::Null,
            ValueRef::Str("a"),
        ];
        let arena = Arena::default();
        let kept = distinct(&items, &arena).unwrap();
        assert_eq!(format!("{kept:?}"), r#"[I64(2), F64(1.0), Null, Str("a")]"#);
    }
}
