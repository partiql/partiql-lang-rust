//! Aggregate functions, shared by SQL aggregates (GROUP BY's `AggStep` / `AggFinal`) and the
//! `COLL_*` functions, as in the legacy evaluator:
//! - NULL and MISSING inputs are skipped; COUNT counts the others.
//! - SUM and AVG add numbers, widening an int to the other operand's type and a float with a
//!   decimal to a decimal. AVG of ints is a decimal.
//! - MIN and MAX compare with PartiQL's total order of values, across types.
//! - ANY (SOME) and EVERY combine booleans.
//! - An input the aggregate can't take (a string to SUM, a number to ANY) makes the result
//!   MISSING, or in strict mode is an error.
//! - With no input, COUNT is 0 and the others are NULL.

use crate::arena::Arena;
use crate::compare::{self, type_name};
use crate::error::{EngineError, Result};
use crate::expr::AggFunc;
use crate::value::{variant, ValueRef};
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;
use std::cmp::Ordering;

// An accumulator is MISSING before its first input, and NULL once it has taken an input it
// can't use: no input of its own is NULL, as NULL inputs are skipped.
const EMPTY: ValueRef<'static> = ValueRef::Missing;
const INVALID: ValueRef<'static> = ValueRef::Null;
// A sum whose decimal total is out of range. It is an error of `finish`, so an input of the wrong type decides first
// wherever it is.
const OUT_OF_RANGE: ValueRef<'static> = ValueRef::List(&[]);

/// The registers of SUM's accumulator: the sum so far, and its carry. A sum of integers wraps, and the carry counts
/// the 2^64s it lost, so the total is exact and doesn't depend on the order of the inputs. The carry is written
/// only when a sum wraps.
pub(crate) const SUM_REGS: usize = 2;
const CARRY: usize = 1;

/// How many accumulators a step of `func` folds into.
pub(crate) fn accums(func: AggFunc) -> usize {
    match func {
        AggFunc::Sum | AggFunc::Avg => SUM_REGS,
        _ => 1,
    }
}

/// Fold `input` into the accumulator at the start of `accum`, `times` times, at least one. The work is one step.
#[inline]
pub(crate) fn step_times<'a>(
    func: AggFunc,
    accum: &mut [ValueRef<'a>],
    input: ValueRef<'a>,
    times: i64,
    strict: bool,
) -> Result<()> {
    match times {
        1 => step(func, accum, input, strict),
        _ => step_repeated(func, accum, input, times, strict),
    }
}

fn step_repeated<'a>(
    func: AggFunc,
    accum: &mut [ValueRef<'a>],
    input: ValueRef<'a>,
    times: i64,
    strict: bool,
) -> Result<()> {
    match (func, accum[0], input) {
        (_, _, ValueRef::Null | ValueRef::Missing) => Ok(()),
        (AggFunc::Count, count, _) => {
            let count = match count {
                ValueRef::I64(n) => n,
                _ => 0,
            };
            accum[0] = ValueRef::I64(count.checked_add(times).ok_or_else(out_of_range)?);
            Ok(())
        }
        // The total of integers is exact, so the order of the inputs doesn't change it
        (AggFunc::Sum | AggFunc::Avg, ValueRef::Missing | ValueRef::I64(_), ValueRef::I64(i)) => {
            let total = match accum[0] {
                ValueRef::I64(low) => integer_total(low, accum),
                _ => 0,
            };
            let product = i128::from(i) * i128::from(times);
            let total = total.checked_add(product).ok_or_else(out_of_range)?;
            let low = total as i64;
            let carry = (total - i128::from(low)) >> i64::BITS;
            accum[0] = ValueRef::I64(low);
            if carry != i128::from(carried(accum)) {
                accum[CARRY] = ValueRef::I64(carry as i64);
            }
            Ok(())
        }
        // The same input again changes nothing
        (AggFunc::Min | AggFunc::Max | AggFunc::Any | AggFunc::Every, ..) => {
            step(func, accum, input, strict)
        }
        // A grouped graph match adds up nothing but integers. A step for each time could take hours
        _ => Err(EngineError::IllegalState(format!(
            "{func:?} takes {input:?} {times} times"
        ))),
    }
}

/// Fold `input` into the accumulator at the start of `accum`.
pub(crate) fn step<'a>(
    func: AggFunc,
    accum: &mut [ValueRef<'a>],
    input: ValueRef<'a>,
    strict: bool,
) -> Result<()> {
    if matches!(input, ValueRef::Null | ValueRef::Missing) {
        return Ok(());
    }
    if let AggFunc::Count = func {
        accum[0] = match accum[0] {
            ValueRef::I64(n) => ValueRef::I64(n.checked_add(1).ok_or_else(out_of_range)?),
            _ => ValueRef::I64(1),
        };
        return Ok(());
    }
    if matches!(accum[0], ValueRef::Null) {
        return Ok(());
    }
    let taken = match func {
        AggFunc::Sum | AggFunc::Avg => match (accum[0], is_number(input)) {
            (_, false) => None,
            (ValueRef::Missing, true) => Some(input),
            (_, true) => Some(add(accum, input, strict)?),
        },
        AggFunc::Min | AggFunc::Max => Some(match accum[0] {
            ValueRef::Missing => input,
            // Comparing the input with the result so far would reach a value of type JSON
            accum if compare::contains_json(&input) || compare::contains_json(&accum) => {
                return Err(compare::comparison_refused())
            }
            accum => {
                let keep = match func {
                    AggFunc::Min => Ordering::Less,
                    _ => Ordering::Greater,
                };
                match compare::total_order(&input, &accum) == keep {
                    true => input,
                    false => accum,
                }
            }
        }),
        AggFunc::Any | AggFunc::Every => match (accum[0], input) {
            (ValueRef::Missing, ValueRef::Bool(b)) => Some(ValueRef::Bool(b)),
            (ValueRef::Bool(a), ValueRef::Bool(b)) => Some(ValueRef::Bool(match func {
                AggFunc::Any => a || b,
                _ => a && b,
            })),
            _ => None,
        },
        AggFunc::Count => unreachable!("counted above"),
    };
    accum[0] = match taken {
        Some(value) => value,
        None if strict => {
            return Err(EngineError::TypeError(format!(
                "{} cannot aggregate a value of type {}",
                name(func),
                type_name(&input)
            )))
        }
        None => INVALID,
    };
    Ok(())
}

/// The result of an aggregate from its accumulator. AVG keeps its count after its sum.
///
/// SQL:2023 Part 2, 10.9, leaves the type of SUM of integers to the implementation. Here it is an INTEGER if the total
/// fits, and a DECIMAL if not. partiql-lang-kotlin 1.9.0 gives a DECIMAL whenever an input is a BIGINT. A total out of
/// the range of a DECIMAL is an error in both modes.
pub(crate) fn finish<'a>(func: AggFunc, accum: &[ValueRef<'a>]) -> Result<ValueRef<'a>> {
    Ok(match (func, accum[0]) {
        (AggFunc::Count, ValueRef::Missing) => ValueRef::I64(0),
        (AggFunc::Count, count) => count,
        (_, ValueRef::Missing) => ValueRef::Null,
        (_, ValueRef::Null) => ValueRef::Missing,
        (AggFunc::Sum | AggFunc::Avg, ValueRef::List(_)) => return Err(out_of_range()),
        (AggFunc::Sum, ValueRef::I64(low)) => {
            let total = integer_total(low, accum);
            match i64::try_from(total) {
                Ok(total) => ValueRef::I64(total),
                Err(_) => ValueRef::Decimal(decimal(total)?),
            }
        }
        (AggFunc::Avg, sum) => {
            let ValueRef::I64(count) = accum[SUM_REGS] else {
                return Err(EngineError::IllegalState(format!(
                    "AVG count {:?}",
                    accum[SUM_REGS]
                )));
            };
            let average = |total: Decimal| {
                let average = total.checked_div(Decimal::from(count));
                average.map(ValueRef::Decimal).ok_or_else(out_of_range)
            };
            match sum {
                ValueRef::I64(low) => average(decimal(integer_total(low, accum))?)?,
                ValueRef::Decimal(total) => average(total)?,
                ValueRef::F64(f) => ValueRef::F64(f / count as f64),
                other => other,
            }
        }
        (_, result) => result,
    })
}

/// A `COLL_*` function over `collection`: NULL for NULL, MISSING for MISSING, and MISSING (or
/// in strict mode an error) for a value that is no collection.
///
/// DISTINCT tells the elements apart by `eqg`, with their keys made in `arena`.
pub(crate) fn over_collection<'a>(
    func: AggFunc,
    distinct: bool,
    collection: ValueRef<'a>,
    strict: bool,
    arena: &'a Arena,
) -> Result<ValueRef<'a>> {
    let items = match collection {
        ValueRef::List(items) | ValueRef::Bag(items) => items,
        ValueRef::Null => return Ok(ValueRef::Null),
        ValueRef::Missing => return Ok(ValueRef::Missing),
        other if strict => {
            return Err(EngineError::TypeError(format!(
                "{} of a value that is no collection: {}",
                name(func),
                type_name(&other)
            )))
        }
        _ => return Ok(ValueRef::Missing),
    };
    // An element that is an Ion value is aggregated as the value it holds
    let items = items
        .iter()
        .map(|item| variant::lower(*item, arena))
        .collect::<Result<Vec<_>>>()?;
    let items = match distinct {
        true => compare::distinct(&items, arena)?,
        false => items,
    };
    let mut accum = [EMPTY; SUM_REGS + 1];
    for item in items {
        step(func, &mut accum, item, strict)?;
        step(AggFunc::Count, &mut accum[SUM_REGS..], item, strict)?;
    }
    finish(func, &accum)
}

fn is_number(v: ValueRef<'_>) -> bool {
    matches!(
        v,
        ValueRef::I64(_) | ValueRef::Decimal(_) | ValueRef::F64(_)
    )
}

/// The aggregate's SQL name. AVG steps as a SUM (with a count beside it).
fn name(func: AggFunc) -> &'static str {
    match func {
        AggFunc::Count => "COUNT",
        AggFunc::Sum | AggFunc::Avg => "SUM or AVG",
        AggFunc::Min => "MIN",
        AggFunc::Max => "MAX",
        AggFunc::Any => "ANY",
        AggFunc::Every => "EVERY",
    }
}

/// The sum of the accumulator `accum` and `input`, two numbers. A float with no decimal value (NaN, infinity) meeting
/// a decimal makes the sum invalid (MISSING), or in strict mode is an error, as in the legacy evaluator.
fn add<'a>(accum: &mut [ValueRef<'a>], input: ValueRef<'a>, strict: bool) -> Result<ValueRef<'a>> {
    let checked = |sum: Option<Decimal>| sum.map_or(OUT_OF_RANGE, ValueRef::Decimal);
    Ok(match (accum[0], input) {
        (ValueRef::I64(a), ValueRef::I64(b)) => {
            let (sum, wrapped) = a.overflowing_add(b);
            if wrapped {
                carry(accum, b)
            }
            ValueRef::I64(sum)
        }
        (ValueRef::F64(a), ValueRef::F64(b)) => ValueRef::F64(a + b),
        (ValueRef::I64(low), ValueRef::F64(f)) => {
            ValueRef::F64(integer_total(low, accum) as f64 + f)
        }
        (ValueRef::F64(f), ValueRef::I64(i)) => ValueRef::F64(f + i as f64),
        (ValueRef::I64(low), ValueRef::Decimal(d)) => {
            let total = decimal(integer_total(low, accum)).ok();
            checked(total.and_then(|total| total.checked_add(d)))
        }
        (ValueRef::Decimal(d), ValueRef::I64(i)) => checked(d.checked_add(Decimal::from(i))),
        (ValueRef::Decimal(a), ValueRef::Decimal(b)) => checked(a.checked_add(b)),
        (ValueRef::F64(f), ValueRef::Decimal(d)) | (ValueRef::Decimal(d), ValueRef::F64(f)) => {
            match Decimal::from_f64(f).filter(|_| f.is_finite()) {
                Some(f) => checked(d.checked_add(f)),
                None if strict => {
                    return Err(EngineError::Arithmetic(format!("{f} has no decimal value")))
                }
                None => INVALID,
            }
        }
        (ValueRef::List(_), _) => OUT_OF_RANGE,
        (a, b) => {
            return Err(EngineError::IllegalState(format!(
                "adding non-numbers {a:?} and {b:?}"
            )))
        }
    })
}

/// Counts a sum of integers that wrapped when it took `input`.
#[cold]
#[inline(never)]
fn carry(accum: &mut [ValueRef<'_>], input: i64) {
    accum[CARRY] = ValueRef::I64(carried(accum) + input.signum());
}

fn carried(accum: &[ValueRef<'_>]) -> i64 {
    match accum[CARRY] {
        ValueRef::I64(carry) => carry,
        _ => 0,
    }
}

/// The exact total of an accumulator of integers whose sum so far is `low`.
fn integer_total(low: i64, accum: &[ValueRef<'_>]) -> i128 {
    (i128::from(carried(accum)) << i64::BITS) + i128::from(low)
}

fn decimal(total: i128) -> Result<Decimal> {
    Decimal::try_from_i128_with_scale(total, 0).map_err(|_| out_of_range())
}

#[cold]
fn out_of_range() -> EngineError {
    EngineError::Arithmetic("the total is out of range".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arena() -> &'static Arena {
        Box::leak(Box::default())
    }

    fn bag(items: &[ValueRef<'static>]) -> ValueRef<'static> {
        ValueRef::Bag(Box::leak(items.to_vec().into_boxed_slice()))
    }

    fn coll(func: AggFunc, items: &[ValueRef<'static>]) -> String {
        format!(
            "{:?}",
            over_collection(func, false, bag(items), false, arena()).expect("permissive")
        )
    }

    #[test]
    fn sum_and_avg_widen_numbers() {
        let (i, d) = (ValueRef::I64, |s: &str| {
            ValueRef::Decimal(s.parse().unwrap())
        });
        assert_eq!(coll(AggFunc::Sum, &[i(1), d("2.5"), i(3)]), "Decimal(6.5)");
        assert_eq!(coll(AggFunc::Sum, &[i(1), ValueRef::F64(0.5)]), "F64(1.5)");
        // Decimals compare by value, whatever their scale
        let avg = |items: &[ValueRef<'static>]| match over_collection(
            AggFunc::Avg,
            false,
            bag(items),
            false,
            arena(),
        )
        .unwrap()
        {
            ValueRef::Decimal(d) => d,
            other => panic!("{other:?}"),
        };
        assert_eq!(avg(&[i(1), i(2)]), Decimal::new(15, 1));
        assert_eq!(avg(&[d("1.0"), d("2.0"), d("3.0")]), Decimal::from(2));
    }

    #[test]
    fn an_input_taken_many_times_gives_what_it_gives_one_at_a_time() {
        let i = ValueRef::I64;
        let rows = [
            vec![(i(3), 2), (i(-7), 5), (i(0), 1)],
            vec![(i(i64::MAX), 3), (i(i64::MIN), 7), (i(1), 4)],
            vec![(i(i64::MIN), 5), (i(i64::MAX), 5)],
            vec![(ValueRef::Null, 3), (i(4), 2), (ValueRef::Missing, 2)],
        ];
        let funcs = [AggFunc::Sum, AggFunc::Avg, AggFunc::Min, AggFunc::Max];
        for (func, rows) in funcs.iter().flat_map(|f| rows.iter().map(move |r| (*f, r))) {
            let (mut once, mut many) = ([EMPTY; SUM_REGS + 1], [EMPTY; SUM_REGS + 1]);
            for &(input, times) in rows {
                for _ in 0..times {
                    step(func, &mut once, input, false).unwrap();
                    step(AggFunc::Count, &mut once[SUM_REGS..], input, false).unwrap();
                }
                step_repeated(func, &mut many, input, times, false).unwrap();
                let count = &mut many[SUM_REGS..];
                step_repeated(AggFunc::Count, count, input, times, false).unwrap();
            }
            let result = |accum| format!("{:?}", finish(func, accum));
            assert_eq!(result(&many), result(&once), "{func:?} of {rows:?}");
        }
    }

    /// With a step for each time, this test would not end.
    #[test]
    fn an_input_taken_very_many_times_is_one_step_or_an_error() {
        let (f, s) = (ValueRef::F64(0.1), ValueRef::Str("a"));
        for (func, first, input, taken) in [
            (AggFunc::Sum, EMPTY, ValueRef::I64(2), true),
            (AggFunc::Avg, EMPTY, ValueRef::I64(2), true),
            (AggFunc::Count, EMPTY, f, true),
            (AggFunc::Min, EMPTY, f, true),
            (AggFunc::Max, EMPTY, s, true),
            (AggFunc::Any, EMPTY, ValueRef::Bool(true), true),
            (AggFunc::Every, EMPTY, ValueRef::Bool(true), true),
            (AggFunc::Sum, EMPTY, f, false),
            (AggFunc::Avg, EMPTY, f, false),
            (AggFunc::Sum, f, ValueRef::I64(2), false),
        ] {
            let mut accum = [first, EMPTY];
            let result = step_repeated(func, &mut accum, input, i64::MAX, false);
            assert_eq!(
                result.is_ok(),
                taken,
                "{func:?} of {input:?} after {first:?}"
            );
        }
    }

    #[test]
    fn a_count_out_of_range_is_an_error() {
        let mut accum = [EMPTY];
        let mut count =
            |times| step_repeated(AggFunc::Count, &mut accum, ValueRef::I64(1), times, false);
        count(i64::MAX).unwrap();
        assert!(count(1).is_err());
    }

    #[test]
    fn min_and_max_order_across_types() {
        let s = ValueRef::Str;
        assert_eq!(coll(AggFunc::Min, &[s("b"), s("a"), s("c")]), "Str(\"a\")");
        assert_eq!(
            coll(AggFunc::Max, &[ValueRef::I64(1), s("x")]),
            "Str(\"x\")"
        );
        assert_eq!(
            coll(AggFunc::Max, &[ValueRef::I64(1), ValueRef::F64(1.5)]),
            "F64(1.5)"
        );
    }

    #[test]
    fn absent_inputs_are_skipped_and_mistyped_ones_are_missing() {
        let (n, m) = (ValueRef::Null, ValueRef::Missing);
        assert_eq!(coll(AggFunc::Sum, &[n, m]), "Null");
        assert_eq!(
            coll(
                AggFunc::Count,
                &[n, ValueRef::I64(1), m, ValueRef::Str("a")]
            ),
            "I64(2)"
        );
        assert_eq!(coll(AggFunc::Count, &[]), "I64(0)");
        assert_eq!(
            coll(AggFunc::Sum, &[ValueRef::I64(1), ValueRef::Str("a")]),
            "Missing"
        );
        assert_eq!(
            coll(AggFunc::Any, &[ValueRef::Bool(true), ValueRef::I64(5)]),
            "Missing"
        );
        let strict = over_collection(
            AggFunc::Sum,
            false,
            bag(&[ValueRef::Str("a")]),
            true,
            arena(),
        );
        assert!(strict.is_err());
    }

    #[test]
    fn collection_argument() {
        let f = |v, strict| {
            over_collection(AggFunc::Count, false, v, strict, arena()).map(|v| format!("{v:?}"))
        };
        assert_eq!(f(ValueRef::Null, false).unwrap(), "Null");
        assert_eq!(f(ValueRef::Missing, false).unwrap(), "Missing");
        assert_eq!(f(ValueRef::I64(1), false).unwrap(), "Missing");
        assert!(f(ValueRef::I64(1), true).is_err());
    }

    #[test]
    fn distinct() {
        let i = ValueRef::I64;
        let items = bag(&[i(1), i(1), i(3), i(1)]);
        let avg = over_collection(AggFunc::Avg, true, items, false, arena()).unwrap();
        assert_eq!(format!("{avg:?}"), "Decimal(2)");
        // Elements are told apart by `eqg`, Ion values as the values they hold
        let ion = |text: &'static str| ValueRef::Variant(text.as_bytes(), "Ion");
        let items = bag(&[i(1), ion("1"), ion("a::1.0"), ValueRef::F64(1.0), i(2)]);
        let count = over_collection(AggFunc::Count, true, items, false, arena()).unwrap();
        assert_eq!(format!("{count:?}"), "I64(2)");
        let sum = over_collection(AggFunc::Sum, false, bag(&[ion("1"), i(2)]), false, arena());
        assert_eq!(format!("{:?}", sum.unwrap()), "I64(3)");
    }
}
