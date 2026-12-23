use crate::Lit;

use partiql_value::{Bag, List, Tuple, Value};

impl From<Value> for Lit {
    /// # Panics
    ///
    /// Panics for value variants this conversion does not support: a blob, a graph, a
    /// variant, a value of type JSON (PartiQL has no JSON literal), and variants introduced
    /// by newer versions of `partiql-value`.
    fn from(value: Value) -> Self {
        match value {
            Value::Null => Lit::Null,
            Value::Missing => Lit::Missing,
            Value::Boolean(b) => Lit::Bool(b),
            Value::Integer(n) => Lit::Int64(n),
            Value::Real(f) => Lit::Double(f),
            Value::Decimal(d) => Lit::Decimal(*d),
            Value::String(s) => Lit::String(*s),
            Value::Blob(_bytes) => {
                todo!("Value to Lit: Blob")
            }
            Value::DateTime(dt) => Lit::DateTime(*dt),
            Value::Interval(i) => Lit::Interval(*i),
            Value::List(list) => (*list).into(),
            Value::Bag(bag) => (*bag).into(),
            Value::Tuple(tuple) => (*tuple).into(),
            Value::Graph(_) => todo!("Value to Lit: Graph"),
            Value::Variant(_) => {
                todo!("Value to Lit: Variant")
            }
            // Not a `todo!`: PartiQL has no literal of type JSON
            Value::Json(_) => panic!("Value to Lit: JSON"),
            _ => unimplemented!("Value to Lit: unsupported value variant"),
        }
    }
}

impl From<List> for Lit {
    fn from(list: List) -> Self {
        Lit::List(list.into_iter().map(Lit::from).collect())
    }
}

impl From<Bag> for Lit {
    fn from(bag: Bag) -> Self {
        Lit::Bag(bag.into_iter().map(Lit::from).collect())
    }
}

impl From<Tuple> for Lit {
    fn from(tuple: Tuple) -> Self {
        Lit::Struct(tuple.into_iter().map(|(k, v)| (k, Lit::from(v))).collect())
    }
}

impl From<bool> for Lit {
    #[inline]
    fn from(b: bool) -> Self {
        Lit::Bool(b)
    }
}

impl From<String> for Lit {
    #[inline]
    fn from(s: String) -> Self {
        Lit::String(s)
    }
}

impl From<&str> for Lit {
    #[inline]
    fn from(s: &str) -> Self {
        Lit::String(s.to_string())
    }
}

impl From<i64> for Lit {
    #[inline]
    fn from(n: i64) -> Self {
        Lit::Int64(n)
    }
}

impl From<i32> for Lit {
    #[inline]
    fn from(n: i32) -> Self {
        i64::from(n).into()
    }
}

impl From<i16> for Lit {
    #[inline]
    fn from(n: i16) -> Self {
        i64::from(n).into()
    }
}

impl From<i8> for Lit {
    #[inline]
    fn from(n: i8) -> Self {
        i64::from(n).into()
    }
}

impl From<usize> for Lit {
    #[inline]
    fn from(n: usize) -> Self {
        // TODO overflow to bigint/decimal
        Lit::Int64(n as i64)
    }
}

impl From<u8> for Lit {
    #[inline]
    fn from(n: u8) -> Self {
        (n as usize).into()
    }
}

impl From<u16> for Lit {
    #[inline]
    fn from(n: u16) -> Self {
        (n as usize).into()
    }
}

impl From<u32> for Lit {
    #[inline]
    fn from(n: u32) -> Self {
        (n as usize).into()
    }
}

impl From<u64> for Lit {
    #[inline]
    fn from(n: u64) -> Self {
        (n as usize).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_value::json::JsonBuilder;
    use partiql_value::{DateTime, Interval};
    use std::num::NonZeroU8;

    #[test]
    fn datetimes_and_intervals_convert() {
        let date = DateTime::from_ymd(2023, NonZeroU8::new(1).unwrap(), 31);
        assert_eq!(Lit::from(Value::from(date.clone())), Lit::DateTime(date));
        let months = Interval::from_months(-14);
        assert_eq!(Lit::from(Value::from(months)), Lit::Interval(months));
        let nanos = Interval::from_nanos(1_500_000_000).unwrap();
        assert_eq!(
            Lit::from(Value::from(partiql_value::List::from(vec![Value::from(
                nanos
            )]))),
            Lit::List(vec![Lit::Interval(nanos)])
        );
    }

    #[test]
    #[should_panic(expected = "Value to Lit: JSON")]
    fn a_value_of_type_json_is_no_literal() {
        let mut item = JsonBuilder::new();
        item.null().unwrap();
        let _ = Lit::from(Value::from(item.finish().unwrap()));
    }
}
