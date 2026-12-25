use super::datetime::{Date, Time, Timestamp};
use super::graph::GraphHandle;
use ordered_float::OrderedFloat;
use partiql_graph::seed::allocated_bytes;
use rust_decimal::Decimal as RustDecimal;
use std::fmt;
use std::sync::Arc;

/// Owned tuple representation for arena-allocated value storage
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TupleOwned {
    pub fields: Vec<TupleFieldOwned>,
}

/// A single owned field in a tuple - name and value
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TupleFieldOwned {
    /// The payloads of a graph's elements can share it.
    pub name: Arc<str>,
    pub value: ValueOwned,
}

/// Owned value representation that mirrors ValueRef but with owned data
///
/// This type owns all its data (no pointers/references) and is naturally Send + Sync.
/// ValueRef can borrow from ValueOwned to provide zero-copy access patterns.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ValueOwned {
    Missing,
    Null,
    Bool(bool),
    I64(i64),
    F64(OrderedFloat<f64>),
    Decimal(RustDecimal),
    String(String),
    #[allow(dead_code)]
    Bytes(Vec<u8>),
    Tuple(TupleOwned),
    List(Vec<ValueOwned>),
    Bag(Vec<ValueOwned>),
    Date(Date),
    Time(Time),
    Timestamp(Timestamp),
    Interval(partiql_value::Interval),
    /// Ion variant literal: (raw_bytes, type_name)
    Variant(Vec<u8>, String),
    /// A graph, shared: a copy is an `Arc` clone.
    Graph(GraphHandle),
    /// A value of type JSON (EXPERIMENTAL): the bytes of one SQL/JSON item's node, as in `ValueRef::Json`.
    Json(Box<[u8]>),
}

impl ValueOwned {
    /// About how much heap memory it holds, in bytes. A graph is shared, so it counts nothing.
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            ValueOwned::Missing
            | ValueOwned::Null
            | ValueOwned::Bool(_)
            | ValueOwned::I64(_)
            | ValueOwned::F64(_)
            | ValueOwned::Decimal(_)
            | ValueOwned::Date(_)
            | ValueOwned::Time(_)
            | ValueOwned::Timestamp(_)
            | ValueOwned::Interval(_)
            | ValueOwned::Graph(_) => 0,
            ValueOwned::String(s) => allocated_bytes(s.capacity()),
            ValueOwned::Bytes(b) => allocated_bytes(b.capacity()),
            ValueOwned::Variant(b, name) => {
                allocated_bytes(b.capacity()) + allocated_bytes(name.capacity())
            }
            ValueOwned::Json(b) => allocated_bytes(b.len()),
            ValueOwned::List(items) | ValueOwned::Bag(items) => {
                let own = allocated_bytes(items.capacity() * size_of::<ValueOwned>());
                own + items.iter().map(ValueOwned::heap_bytes).sum::<usize>()
            }
            ValueOwned::Tuple(t) => {
                let own = allocated_bytes(t.fields.capacity() * size_of::<TupleFieldOwned>());
                // Each tuple that shares a name counts its part of it
                let name = |f: &TupleFieldOwned| {
                    allocated_bytes(f.name.len() + 2 * size_of::<usize>())
                        / Arc::strong_count(&f.name).max(1)
                };
                let field = |f: &TupleFieldOwned| name(f) + f.value.heap_bytes();
                own + t.fields.iter().map(field).sum::<usize>()
            }
        }
    }
}

impl fmt::Display for ValueOwned {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ValueOwned::Missing => write!(f, "Missing"),
            ValueOwned::Null => write!(f, "Null"),
            ValueOwned::Bool(b) => write!(f, "Bool({b})"),
            ValueOwned::I64(n) => write!(f, "I64({n})"),
            ValueOwned::F64(n) => write!(f, "F64({n})"),
            ValueOwned::Decimal(d) => write!(f, "Decimal({d})"),
            ValueOwned::String(s) => write!(f, "String(\"{}\")", s.escape_default()),
            ValueOwned::Bytes(b) => write!(f, "Bytes(<{} bytes>)", b.len()),
            ValueOwned::Tuple(t) => {
                write!(f, "{{ ")?;
                for (i, field) in t.fields.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "'{}': {}", field.name, field.value)?;
                }
                write!(f, " }}")
            }
            ValueOwned::List(items) => {
                write!(f, "[")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{item}")?;
                }
                write!(f, "]")
            }
            ValueOwned::Bag(items) => {
                write!(f, "<< ")?;
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{item}")?;
                }
                write!(f, " >>")
            }
            ValueOwned::Date(d) => write!(f, "{d:?}"),
            ValueOwned::Time(t) => write!(f, "{t:?}"),
            ValueOwned::Timestamp(t) => write!(f, "{t:?}"),
            ValueOwned::Interval(i) => write!(f, "{i}"),
            ValueOwned::Variant(bytes, type_name) => {
                let text = std::str::from_utf8(bytes).unwrap_or("<invalid utf8>");
                write!(f, "Variant({type_name}::{text})")
            }
            ValueOwned::Graph(g) => write!(f, "{g:?}"),
            ValueOwned::Json(node) => {
                write!(f, "{}", partiql_json_item::JsonView::from_trusted(node))
            }
        }
    }
}
