//! Function signatures and overload resolution.
//!
//! A function is a set of overloads, each a [`Signature`] (the types of the arguments it takes)
//! and an implementation. A call resolves to the overload whose parameters its arguments fit at
//! the least cost: an argument of a parameter's own type costs nothing, one the parameter widens
//! (an integer to a decimal) a step per widening, and one only [`ParamType::Any`] takes more than
//! any widening. Ties go to the overload declared first.
//!
//! [`resolve`] resolves a call at runtime, from the type of each argument value
//! ([`ParamType::of`]). The costs are a property of the types alone, so a compile-time resolver
//! working from static types picks the same overload for values of those types.

use std::borrow::Cow;

use rust_decimal::prelude::ToPrimitive;
use rust_decimal::Decimal;

use crate::compare;
use crate::error::{EngineError, Result};
use crate::value::ValueRef;

/// The type of a function parameter, or of an argument value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParamType {
    /// Any value: as a parameter, takes every argument; no value is of it.
    Any,
    Bool,
    Int64,
    Decimal,
    Float64,
    String,
    Bytes,
    Date,
    Time,
    Timestamp,
    List,
    Bag,
    Tuple,
    /// An Ion value the VM holds undecoded. Only [`ParamType::Any`] takes it.
    Ion,
}

impl ParamType {
    /// The type of a runtime value, or `None` for NULL and MISSING, which fit any parameter.
    pub(crate) fn of(value: &ValueRef<'_>) -> Option<ParamType> {
        Some(match value {
            ValueRef::Missing | ValueRef::Null => return None,
            ValueRef::Bool(_) => ParamType::Bool,
            ValueRef::I64(_) => ParamType::Int64,
            ValueRef::Decimal(_) => ParamType::Decimal,
            ValueRef::F64(_) => ParamType::Float64,
            ValueRef::Str(_) => ParamType::String,
            ValueRef::Bytes(_) => ParamType::Bytes,
            ValueRef::Date(_) => ParamType::Date,
            ValueRef::Time(_) => ParamType::Time,
            ValueRef::Timestamp(_) => ParamType::Timestamp,
            ValueRef::List(_) => ParamType::List,
            ValueRef::Bag(_) => ParamType::Bag,
            ValueRef::Tuple(_) => ParamType::Tuple,
            ValueRef::Variant(..) => ParamType::Ion,
        })
    }

    /// What it costs to pass an argument of type `arg` for a parameter of this type, or `None`
    /// if the parameter doesn't take it.
    fn cost(self, arg: ParamType) -> Option<u32> {
        use ParamType as T;
        match (self, arg) {
            (param, arg) if param == arg => Some(0),
            (T::Decimal, T::Int64) | (T::Float64, T::Decimal) => Some(1),
            (T::Float64, T::Int64) => Some(2),
            (T::Any, _) => Some(ANY_COST),
            _ => None,
        }
    }
}

/// The cost of an argument only [`ParamType::Any`] takes: more than any widening.
const ANY_COST: u32 = 3;

/// The arguments an overload takes: one type per parameter, of which the first `required` must
/// be passed and the rest may be left off.
#[derive(Debug)]
pub(crate) struct Signature {
    params: &'static [ParamType],
    required: usize,
}

impl Signature {
    /// A signature of parameters that must all be passed.
    pub(crate) const fn new(params: &'static [ParamType]) -> Self {
        Signature {
            params,
            required: params.len(),
        }
    }

    /// A signature whose parameters after the first `required` may be left off.
    pub(crate) const fn optional(params: &'static [ParamType], required: usize) -> Self {
        Signature { params, required }
    }

    /// What it costs to call with `args`, or `None` if this signature doesn't take them.
    fn cost(&self, args: &[ValueRef<'_>]) -> Option<u32> {
        if args.len() < self.required || args.len() > self.params.len() {
            return None;
        }
        self.params
            .iter()
            .zip(args)
            .try_fold(0, |total, (param, arg)| match ParamType::of(arg) {
                None => Some(total),
                Some(arg) => param.cost(arg).map(|cost| total + cost),
            })
    }
}

/// What a call resolves to.
pub(crate) enum Resolved<'b, 'a> {
    /// Call overload `.0` with the arguments `.1`, widened to its parameter types.
    Call(usize, Cow<'b, [ValueRef<'a>]>),
    /// The call's result, without calling anything: NULL or MISSING for a NULL or MISSING
    /// argument (MISSING if there are both), or, in permissive mode, MISSING for arguments no
    /// overload takes.
    Result(ValueRef<'a>),
}

/// Resolve a call of the function `name`, whose overloads have `signatures`, with `args`.
///
/// Arguments no overload takes are an error in `strict` mode, even if another argument is
/// NULL or MISSING, and MISSING otherwise. Arguments an overload takes, of which one is NULL
/// or MISSING, give that without a call.
pub(crate) fn resolve<'s, 'b, 'a>(
    name: &str,
    signatures: impl IntoIterator<Item = &'s Signature>,
    args: &'b [ValueRef<'a>],
    strict: bool,
) -> Result<Resolved<'b, 'a>> {
    let mut best: Option<(usize, &Signature, u32)> = None;
    for (index, signature) in signatures.into_iter().enumerate() {
        if let Some(cost) = signature.cost(args) {
            if best.is_none_or(|(_, _, best_cost)| cost < best_cost) {
                best = Some((index, signature, cost));
            }
        }
    }

    let Some((index, signature, cost)) = best else {
        return match strict {
            true => Err(EngineError::TypeError(format!(
                "{name}: no overload takes ({})",
                args.iter()
                    .map(compare::type_name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
            false => Ok(Resolved::Result(ValueRef::Missing)),
        };
    };

    if args.iter().any(|a| matches!(a, ValueRef::Missing)) {
        return Ok(Resolved::Result(ValueRef::Missing));
    }
    if args.iter().any(|a| matches!(a, ValueRef::Null)) {
        return Ok(Resolved::Result(ValueRef::Null));
    }

    let args = match cost {
        0 => Cow::Borrowed(args),
        _ => Cow::Owned(
            args.iter()
                .zip(signature.params)
                .map(|(arg, param)| widen(*arg, *param))
                .collect(),
        ),
    };
    Ok(Resolved::Call(index, args))
}

/// `value` as a value of type `to`, where `to` widens its type.
fn widen(value: ValueRef<'_>, to: ParamType) -> ValueRef<'_> {
    match (value, to) {
        (ValueRef::I64(n), ParamType::Decimal) => ValueRef::Decimal(Decimal::from(n)),
        (ValueRef::I64(n), ParamType::Float64) => ValueRef::F64(n as f64),
        (ValueRef::Decimal(d), ParamType::Float64) => ValueRef::F64(d.to_f64().unwrap_or(f64::NAN)),
        (value, _) => value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ParamType as T;

    const NUMERIC: &[Signature] = &[
        Signature::new(&[T::Int64, T::Int64]),
        Signature::new(&[T::Decimal, T::Decimal]),
        Signature::new(&[T::Float64, T::Float64]),
    ];

    fn call(signatures: &[Signature], args: &[ValueRef<'_>], strict: bool) -> Result<String> {
        Ok(match resolve("F", signatures, args, strict)? {
            Resolved::Call(index, args) => format!("{index}: {args:?}"),
            Resolved::Result(value) => format!("{value:?}"),
        })
    }

    #[test]
    fn exact_match_wins() {
        let args = [ValueRef::I64(1), ValueRef::I64(2)];
        assert_eq!(call(NUMERIC, &args, true).unwrap(), "0: [I64(1), I64(2)]");
    }

    #[test]
    fn mixed_arguments_widen_to_the_cheapest_overload() {
        let args = [ValueRef::I64(1), ValueRef::Decimal(Decimal::new(25, 1))];
        assert_eq!(
            call(NUMERIC, &args, true).unwrap(),
            "1: [Decimal(1), Decimal(2.5)]"
        );
        let args = [ValueRef::I64(1), ValueRef::F64(2.5)];
        assert_eq!(
            call(NUMERIC, &args, true).unwrap(),
            "2: [F64(1.0), F64(2.5)]"
        );
    }

    #[test]
    fn a_specific_parameter_beats_any() {
        const SIGS: &[Signature] = &[Signature::new(&[T::Any]), Signature::new(&[T::String])];
        assert_eq!(
            call(SIGS, &[ValueRef::Str("a")], true).unwrap(),
            "1: [Str(\"a\")]"
        );
        assert_eq!(
            call(SIGS, &[ValueRef::I64(1)], true).unwrap(),
            "0: [I64(1)]"
        );
    }

    #[test]
    fn absent_arguments_propagate_missing_over_null() {
        let args = [ValueRef::Null, ValueRef::I64(1)];
        assert_eq!(call(NUMERIC, &args, true).unwrap(), "Null");
        let args = [ValueRef::Null, ValueRef::Missing];
        assert_eq!(call(NUMERIC, &args, true).unwrap(), "Missing");
    }

    #[test]
    fn a_mismatch_is_an_error_in_strict_mode_even_beside_null() {
        let args = [ValueRef::Null, ValueRef::Str("x")];
        assert!(matches!(
            call(NUMERIC, &args, true),
            Err(EngineError::TypeError(_))
        ));
        assert_eq!(call(NUMERIC, &args, false).unwrap(), "Missing");
    }

    #[test]
    fn optional_parameters_may_be_left_off() {
        const SIGS: &[Signature] = &[Signature::optional(&[T::String, T::Int64, T::Int64], 2)];
        let two = [ValueRef::Str("a"), ValueRef::I64(1)];
        assert!(matches!(
            resolve("F", SIGS, &two, true),
            Ok(Resolved::Call(0, _))
        ));
        let one = [ValueRef::Str("a")];
        assert!(resolve("F", SIGS, &one, true).is_err());
    }
}
