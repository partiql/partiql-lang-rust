use super::datetime::{Date, Time, Timestamp};
use super::graph::GraphRef;
use super::value_owned::{TupleFieldOwned, TupleOwned, ValueOwned};
use crate::arena::Arena;
use crate::compare::type_name;
use crate::error::{EngineError, Result};
use ordered_float::OrderedFloat;
use rust_decimal::Decimal as RustDecimal;

/// Compact tuple representation stored in arena for zero-copy operations
#[derive(Clone, Copy, Debug)]
pub(crate) struct TupleRef<'a> {
    pub fields: &'a [TupleField<'a>],
}

/// A single field in a tuple - name and value stored contiguously
#[derive(Clone, Copy, Debug)]
pub(crate) struct TupleField<'a> {
    pub name: &'a str,
    pub value: ValueRef<'a>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ValueRef<'a> {
    Missing,
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    Decimal(RustDecimal),
    Str(&'a str),
    Bytes(&'a [u8]),
    Tuple(&'a TupleRef<'a>),
    #[allow(dead_code)]
    List(&'a [ValueRef<'a>]),
    #[allow(dead_code)]
    Bag(&'a [ValueRef<'a>]),
    Date(Date),
    Time(Time),
    Timestamp(Timestamp),
    /// A year-month or day-time interval.
    Interval(partiql_value::Interval),
    /// Ion variant literal: (raw_bytes, type_name)
    Variant(&'a [u8], &'a str),
    /// A graph, kept alive by the arena that made the reference.
    Graph(GraphRef<'a>),
    /// A value of type JSON (EXPERIMENTAL): the bytes of one SQL/JSON item's node, without the version byte a
    /// stored tape has. They are valid: they come from a JSON item, the builder, or a sub-node of a valid item.
    /// Like `Str` and `Bytes`, no one reads them after their bank is reset or rewound.
    Json(&'a [u8]),
}

impl<'a> ValueRef<'a> {
    pub fn from_owned(value: &'a ValueOwned, arena: &'a Arena) -> Self {
        match value {
            ValueOwned::Missing => ValueRef::Missing,
            ValueOwned::Null => ValueRef::Null,
            ValueOwned::Bool(v) => ValueRef::Bool(*v),
            ValueOwned::I64(v) => ValueRef::I64(*v),
            ValueOwned::F64(v) => ValueRef::F64(v.0),
            ValueOwned::Decimal(d) => ValueRef::Decimal(*d),
            ValueOwned::String(v) => ValueRef::Str(v.as_str()),
            ValueOwned::Bytes(v) => ValueRef::Bytes(v.as_slice()),
            ValueOwned::Tuple(t) => {
                // We still need arena for tuples because we need to convert
                // Vec<TupleFieldOwned> to &[TupleField] with different memory layout
                let fields: Vec<TupleField<'a>> = t
                    .fields
                    .iter()
                    .map(|f| TupleField {
                        name: f.name.as_str(),
                        value: ValueRef::from_owned(&f.value, arena),
                    })
                    .collect();

                let fields_slice = arena.alloc_slice(&fields);
                let tuple_ref = arena.alloc_tuple_ref(TupleRef {
                    fields: fields_slice,
                });
                ValueRef::Tuple(tuple_ref)
            }
            ValueOwned::List(items) => {
                // Convert Vec<ValueOwned> to &[ValueRef] by recursively converting each item
                let refs: Vec<ValueRef<'a>> = items
                    .iter()
                    .map(|item| ValueRef::from_owned(item, arena))
                    .collect();
                let refs_slice = arena.alloc_slice(&refs);
                ValueRef::List(refs_slice)
            }
            ValueOwned::Bag(items) => {
                // Convert Vec<ValueOwned> to &[ValueRef] by recursively converting each item
                let refs: Vec<ValueRef<'a>> = items
                    .iter()
                    .map(|item| ValueRef::from_owned(item, arena))
                    .collect();
                let refs_slice = arena.alloc_slice(&refs);
                ValueRef::Bag(refs_slice)
            }
            ValueOwned::Date(d) => ValueRef::Date(*d),
            ValueOwned::Time(t) => ValueRef::Time(*t),
            ValueOwned::Timestamp(t) => ValueRef::Timestamp(*t),
            ValueOwned::Interval(i) => ValueRef::Interval(*i),
            ValueOwned::Variant(bytes, type_name) => {
                ValueRef::Variant(bytes.as_slice(), type_name.as_str())
            }
            ValueOwned::Graph(g) => ValueRef::Graph(g.as_ref()),
            ValueOwned::Json(node) => ValueRef::Json(node),
        }
    }

    pub fn as_i64(&self) -> Result<i64> {
        match *self {
            ValueRef::I64(v) => Ok(v),
            _ => Err(EngineError::TypeError(format!(
                "expected INT, but received a value of type {}",
                type_name(self)
            ))),
        }
    }
    pub fn as_f64(&self) -> Result<f64> {
        match *self {
            ValueRef::F64(v) => Ok(v),
            _ => Err(EngineError::TypeError(format!(
                "expected DOUBLE PRECISION, but received a value of type {}",
                type_name(self)
            ))),
        }
    }

    pub fn as_decimal(&self) -> Result<RustDecimal> {
        match *self {
            ValueRef::Decimal(d) => Ok(d),
            _ => Err(EngineError::TypeError(format!(
                "expected DECIMAL, but received a value of type {}",
                type_name(self)
            ))),
        }
    }
}

pub(crate) fn value_get_field_ref<'a>(value: ValueRef<'a>, key: &str) -> ValueRef<'a> {
    match value {
        ValueRef::Tuple(tuple_ref) => {
            // Fast path: direct field lookup in arena-allocated tuple
            tuple_ref
                .fields
                .iter()
                .find(|field| field.name.eq_ignore_ascii_case(key))
                .map(|field| field.value)
                .unwrap_or(ValueRef::Missing)
        }
        _ => ValueRef::Missing,
    }
}

pub(crate) fn value_ref_to_owned(value: ValueRef<'_>) -> ValueOwned {
    match value {
        ValueRef::Missing => ValueOwned::Missing,
        ValueRef::Null => ValueOwned::Null,
        ValueRef::Bool(b) => ValueOwned::Bool(b),
        ValueRef::I64(n) => ValueOwned::I64(n),
        ValueRef::F64(f) => ValueOwned::F64(OrderedFloat(f)),
        ValueRef::Decimal(d) => ValueOwned::Decimal(d),
        ValueRef::Str(s) => ValueOwned::String(s.to_string()),
        ValueRef::Bytes(b) => ValueOwned::Bytes(b.to_vec()),
        ValueRef::Tuple(t) => ValueOwned::Tuple(TupleOwned {
            fields: t
                .fields
                .iter()
                .map(|f| TupleFieldOwned {
                    name: f.name.to_string(),
                    value: value_ref_to_owned(f.value),
                })
                .collect(),
        }),
        ValueRef::List(items) => {
            ValueOwned::List(items.iter().map(|i| value_ref_to_owned(*i)).collect())
        }
        ValueRef::Bag(items) => {
            ValueOwned::Bag(items.iter().map(|i| value_ref_to_owned(*i)).collect())
        }
        ValueRef::Date(d) => ValueOwned::Date(d),
        ValueRef::Time(t) => ValueOwned::Time(t),
        ValueRef::Timestamp(t) => ValueOwned::Timestamp(t),
        ValueRef::Interval(i) => ValueOwned::Interval(i),
        ValueRef::Variant(bytes, type_name) => {
            ValueOwned::Variant(bytes.to_vec(), type_name.to_string())
        }
        ValueRef::Graph(g) => ValueOwned::Graph(g.to_handle()),
        ValueRef::Json(node) => ValueOwned::Json(node.into()),
    }
}

#[cfg(test)]
mod size_tests {
    use super::ValueRef;
    use crate::value::ValueOwned;

    /// An interval (16 bytes) is smaller than an Ion variant's two slices, so a register is
    /// as large as before intervals, and as aligned.
    #[test]
    fn values_stay_small() {
        assert_eq!(std::mem::size_of::<partiql_value::Interval>(), 16);
        assert_eq!(std::mem::align_of::<ValueRef<'_>>(), 8);
        // Pointers and lengths are 4 bytes on 32-bit targets, so values there are smaller
        #[cfg(target_pointer_width = "64")]
        let (value_ref, value_owned) = (40, 48);
        #[cfg(target_pointer_width = "32")]
        let (value_ref, value_owned) = (24, 24);
        assert_eq!(std::mem::size_of::<ValueRef<'_>>(), value_ref);
        assert_eq!(std::mem::size_of::<ValueOwned>(), value_owned);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The instructions check the types first, so no query reaches these errors
    #[test]
    fn a_type_error_names_the_type_not_the_value() {
        let item = ValueRef::Json(&[4, 1, 0, 0, 0]);
        let text = ValueRef::Str("secret");
        for (error, expected) in [
            (
                item.as_i64().map(drop),
                "expected INT, but received a value of type JSON",
            ),
            (
                text.as_f64().map(drop),
                "expected DOUBLE PRECISION, but received a value of type STRING",
            ),
            (
                text.as_decimal().map(drop),
                "expected DECIMAL, but received a value of type STRING",
            ),
        ] {
            let error = error.expect_err(expected).to_string();
            assert!(error.ends_with(expected), "{error}");
        }
    }
}
