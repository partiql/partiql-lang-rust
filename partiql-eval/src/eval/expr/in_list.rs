//! `x IN [1, 2, 3]`, whose list is a literal: it is indexed once.

use super::operators::{equals, lowered};
use partiql_common::list_index::ListIndex;
use partiql_value::datum::Datum;
use partiql_value::Value;
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
use rustc_hash::FxHasher;
use std::hash::{Hash, Hasher};

/// The index of a literal list or bag, if it is worth one.
pub(crate) fn literal_index(list: &Value) -> Option<ListIndex> {
    ListIndex::new(list.sequence_iter()?.size_hint().0)
}

/// `value IN list`, for a `value` that is neither NULL nor MISSING, by the `index` of `list`. `None` if it isn't made,
/// or if only a comparison with each element can tell.
pub(crate) fn in_index(value: &Value, list: &Value, index: &ListIndex) -> Option<Value> {
    let hashes = index.get(|| {
        list.iter().map(|element| {
            let element = lowered(element);
            match element.is_absent() {
                true => Some(None),
                false => equality_hash(&element).map(Some),
            }
        })
    })?;
    let value = lowered(value);
    let mut candidates = hashes.candidates(equality_hash(&value)?);
    let found = candidates.any(|position| {
        let element = list.iter().nth(position);
        element.is_some_and(|element| equals(&lowered(element), &value))
    });
    Some(match found {
        true => Value::Boolean(true),
        false if hashes.has_absent() => Value::Null,
        false => Value::Boolean(false),
    })
}

/// A hash that two scalars which are `=` share. `None` for a value that is given none, such as one of
/// type JSON, which `IN` refuses only when it reaches it.
///
/// The `=` of this engine rounds one of two numbers to the type of the other: `9007199254740993 = 9007199254740992e0`,
/// and a float equals each decimal that it rounds to. So a number is hashed as the integer or the decimal that it
/// rounds to, and a large float, which equals many integers, has no hash.
fn equality_hash(value: &Value) -> Option<u64> {
    /// Integral floats below this are the same number as an integer and as a decimal.
    const EXACT_FLOAT: f64 = 1e15;
    let mut state = FxHasher::default();
    match value {
        Value::Integer(i) => i.hash(&mut state),
        Value::Decimal(d) => hash_decimal(d, &mut state),
        Value::Real(f) if f.fract() != 0.0 => hash_decimal(&Decimal::from_f64(f.0)?, &mut state),
        Value::Real(f) if f.abs() < EXACT_FLOAT => (f.0 as i64).hash(&mut state),
        Value::Boolean(_)
        | Value::String(_)
        | Value::Blob(_)
        | Value::DateTime(_)
        | Value::Interval(_) => value.hash(&mut state),
        _ => return None,
    }
    Some(state.finish())
}

/// Hashes `d`, as an integer if it is one.
fn hash_decimal(d: &Decimal, state: &mut FxHasher) {
    match d.is_integer().then(|| d.to_i64()).flatten() {
        Some(i) => i.hash(state),
        None => d.hash(state),
    }
}
