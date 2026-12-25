//! Values that a host makes for the payloads of a graph.

use super::graph::from_owned_value;
use super::value_owned::{TupleFieldOwned, TupleOwned, ValueOwned};
use partiql_value::Value;
use std::sync::Arc;

/// The payload of a graph element, or a value in one, as the VM holds it (EXPERIMENTAL).
///
/// It is for a host that builds a graph from data of its own with
/// [`VmGraph::try_from_payloads`](super::VmGraph::try_from_payloads), without a
/// `partiql_value::Value` for each payload. It is `Send`, so that threads can share the work.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PayloadValue(pub(super) ValueOwned);

const _: () = {
    const fn send_sync<T: Send + Sync>() {}
    send_sync::<PayloadValue>();
};

impl PayloadValue {
    /// NULL.
    pub const NULL: PayloadValue = PayloadValue(ValueOwned::Null);
    /// MISSING.
    pub const MISSING: PayloadValue = PayloadValue(ValueOwned::Missing);

    /// A list of `items`.
    #[must_use]
    pub fn list(items: Vec<PayloadValue>) -> Self {
        PayloadValue(ValueOwned::List(items.into_iter().map(|v| v.0).collect()))
    }

    /// A bag of `items`.
    #[must_use]
    pub fn bag(items: Vec<PayloadValue>) -> Self {
        PayloadValue(ValueOwned::Bag(items.into_iter().map(|v| v.0).collect()))
    }

    /// A struct with these attributes, in order. Structs that share the memory of a name keep it
    /// once.
    #[must_use]
    pub fn tuple(attributes: impl IntoIterator<Item = (Arc<str>, PayloadValue)>) -> Self {
        let field = |(name, PayloadValue(value))| TupleFieldOwned { name, value };
        PayloadValue(ValueOwned::Tuple(TupleOwned {
            fields: attributes.into_iter().map(field).collect(),
        }))
    }
}

impl From<bool> for PayloadValue {
    fn from(value: bool) -> Self {
        PayloadValue(ValueOwned::Bool(value))
    }
}

impl From<i64> for PayloadValue {
    fn from(value: i64) -> Self {
        PayloadValue(ValueOwned::I64(value))
    }
}

impl From<f64> for PayloadValue {
    fn from(value: f64) -> Self {
        PayloadValue(ValueOwned::F64(value.into()))
    }
}

impl From<String> for PayloadValue {
    fn from(value: String) -> Self {
        PayloadValue(ValueOwned::String(value))
    }
}

/// Why the VM cannot hold the value exactly, as
/// [`VmGraph::try_from_simple`](super::VmGraph::try_from_simple) lists.
impl TryFrom<Value> for PayloadValue {
    type Error = String;

    fn try_from(value: Value) -> Result<Self, String> {
        from_owned_value(value).map(PayloadValue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_value::{bag, list, tuple};

    #[test]
    fn it_is_what_the_value_converts_to() {
        let name: Arc<str> = "a".into();
        let made = PayloadValue::tuple([
            (Arc::clone(&name), PayloadValue::from(1i64)),
            (name, PayloadValue::NULL),
            (
                "l".into(),
                PayloadValue::list(vec![true.into(), PayloadValue::MISSING]),
            ),
            (
                "b".into(),
                PayloadValue::bag(vec![1.5.into(), "x".to_string().into()]),
            ),
        ]);
        let value = Value::from(tuple![
            ("a", 1),
            ("a", Value::Null),
            ("l", list![true, Value::Missing]),
            ("b", bag![1.5, "x"]),
        ]);
        assert_eq!(PayloadValue::try_from(value), Ok(made));
    }
}
