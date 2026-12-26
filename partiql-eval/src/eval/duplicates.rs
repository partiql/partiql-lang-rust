//! Which rows are duplicates, for `DISTINCT`, `GROUP BY` and the set operators.

use partiql_value::{Bag, List, Tuple, Value};
use rustc_hash::FxHashMap;
use std::borrow::{Borrow, Cow};
use std::collections::hash_map::Entry;
use std::hash::{Hash, Hasher};

/// A value that is equal to another when the two are duplicates: as `==` has it, but a NULL and a MISSING are one
/// value, however nested. An attribute that is MISSING is absent, so `{'a': MISSING}` is `{}`, and not `{'a': NULL}`.
///
/// The PartiQL specification puts NULL and MISSING in one group (section 11.1), and does not say whether `eqg` tells
/// them apart inside a collection (section 7.1.1). This follows PartiQL Kotlin 1.9.0.
#[derive(Debug, Clone)]
pub(crate) struct Row<V> {
    pub(crate) value: V,
    /// What `value` is compared as, if that is another value. It is made once, as a hash table hashes and compares a
    /// row more than once.
    key: Option<Value>,
}

impl<V: Borrow<Value>> Row<V> {
    pub(crate) fn new(value: V) -> Self {
        let key = match without_missing(value.borrow()) {
            Cow::Owned(key) => Some(key),
            Cow::Borrowed(_) => None,
        };
        Row { value, key }
    }

    fn key(&self) -> &Value {
        self.key.as_ref().unwrap_or(self.value.borrow())
    }
}

impl<V: Borrow<Value>> PartialEq for Row<V> {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl<V: Borrow<Value>> Eq for Row<V> {}

impl<V: Borrow<Value>> Hash for Row<V> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

/// The rows without duplicates, in order. The first of each is kept, and only that one is copied.
pub(crate) fn distinct(rows: impl IntoIterator<Item = Value>) -> impl Iterator<Item = Value> {
    let mut seen = FxHashMap::default();
    rows.into_iter()
        .filter_map(move |row| match seen.entry(Row::new(row)) {
            Entry::Occupied(_) => None,
            Entry::Vacant(new) => {
                let row = new.key().value.clone();
                new.insert(());
                Some(row)
            }
        })
}

/// `value` with each MISSING in it made NULL, and the attributes that are MISSING left out.
pub(crate) fn without_missing(value: &Value) -> Cow<'_, Value> {
    match value {
        Value::Missing => Cow::Owned(Value::Null),
        Value::List(_) | Value::Bag(_) | Value::Tuple(_) if holds_missing(value) => {
            Cow::Owned(replace_missing(value))
        }
        _ => Cow::Borrowed(value),
    }
}

fn holds_missing(value: &Value) -> bool {
    match value {
        Value::Missing => true,
        Value::List(l) => l.iter().any(holds_missing),
        Value::Bag(b) => b.iter().any(holds_missing),
        Value::Tuple(t) => t.values().any(holds_missing),
        _ => false,
    }
}

fn replace_missing(value: &Value) -> Value {
    match value {
        Value::Missing => Value::Null,
        Value::List(l) => Value::from(l.iter().map(replace_missing).collect::<List>()),
        Value::Bag(b) => Value::from(b.iter().map(replace_missing).collect::<Bag>()),
        Value::Tuple(t) => {
            let present = t.pairs().filter(|(_, v)| !matches!(v, Value::Missing));
            Value::from(Tuple::from_iter(
                present.map(|(name, v)| (name.as_str(), replace_missing(v))),
            ))
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_value::{bag, list, tuple};
    use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};

    /// Each line is one value, and no value is on two lines.
    #[test]
    fn null_and_missing_are_one_value() {
        let (null, missing) = (Value::Null, Value::Missing);
        let classes: Vec<Vec<Value>> = vec![
            vec![null.clone(), missing.clone()],
            vec![list![null.clone()].into(), list![missing.clone()].into()],
            vec![list![].into()],
            vec![
                bag![null.clone(), 1].into(),
                bag![1, missing.clone()].into(),
            ],
            vec![bag![null.clone(), null.clone(), 1].into()],
            vec![tuple![].into(), tuple![("a", missing.clone())].into()],
            vec![tuple![("a", null.clone())].into()],
            vec![
                list![tuple![("a", 1.0), ("b", missing.clone())], bag![missing]].into(),
                list![tuple![("a", 1)], bag![null]].into(),
            ],
            vec![list![1].into(), list![1.0].into()],
        ];
        let hasher = BuildHasherDefault::<DefaultHasher>::default();
        for (i, a_class) in classes.iter().enumerate() {
            for (j, b_class) in classes.iter().enumerate() {
                for (a, b) in a_class
                    .iter()
                    .flat_map(|a| b_class.iter().map(move |b| (a, b)))
                {
                    assert_eq!(Row::new(a) == Row::new(b), i == j, "{a:?} and {b:?}");
                    if i == j {
                        let hashes = (hasher.hash_one(Row::new(a)), hasher.hash_one(Row::new(b)));
                        assert_eq!(hashes.0, hashes.1, "{a:?} and {b:?}");
                    }
                }
            }
        }
    }
}
