use std::borrow::Cow;

use crate::aggregate;
use crate::arena::Arena;
use crate::error::{EngineError, Result};
use crate::expr::{AggFunc, UdfRegistry};
use crate::function::{resolve, ParamType as T, Resolved, Signature};
use crate::value::ValueRef;

pub(crate) struct BuiltinFunctions {
    /// Strict mode: an argument a function can't take is an error, rather than MISSING.
    strict: bool,
}

impl BuiltinFunctions {
    pub fn new(strict: bool) -> Self {
        BuiltinFunctions { strict }
    }
}

impl UdfRegistry for BuiltinFunctions {
    fn call<'a>(
        &self,
        name: &str,
        args: &[ValueRef<'a>],
        arena: &'a Arena,
    ) -> Result<ValueRef<'a>> {
        if let Some(function) = FUNCTIONS.iter().find(|f| f.name == name) {
            let signatures = function.overloads.iter().map(|o| &o.signature);
            return match resolve(name, signatures, args, self.strict)? {
                Resolved::Call(index, args) => (function.overloads[index].body)(&args, arena),
                Resolved::Result(result) => Ok(result),
            };
        }
        match name {
            _ if name.starts_with("Extract") => match DateTimeField::named(name) {
                Some(field) => self.extract(field, args.first().copied()),
                None => Err(EngineError::UdfNotFound(name.to_string())),
            },
            _ => match coll_function(name) {
                Some((func, distinct)) => {
                    let collection = args.first().copied().unwrap_or(ValueRef::Missing);
                    aggregate::over_collection(func, distinct, collection, self.strict, arena)
                }
                None => Err(EngineError::UdfNotFound(name.to_string())),
            },
        }
    }
}

// =============================================================================
// Scalar functions, by their overloads
// =============================================================================

/// An implementation of an overload, called only with arguments of its signature's types.
/// NULL and MISSING never reach it.
type Body = for<'a> fn(&[ValueRef<'a>], &'a Arena) -> Result<ValueRef<'a>>;

struct Overload {
    signature: Signature,
    body: Body,
}

/// A function: the overloads a call of it resolves among (see [`resolve`]).
struct Function {
    /// The name the planner calls it.
    name: &'static str,
    overloads: &'static [Overload],
}

const fn overload(params: &'static [T], body: Body) -> Overload {
    Overload {
        signature: Signature::new(params),
        body,
    }
}

const FUNCTIONS: &[Function] = &[
    Function {
        name: "CharLength",
        overloads: &[overload(&[T::String], char_length)],
    },
    Function {
        name: "OctetLength",
        overloads: &[overload(&[T::String], octet_length)],
    },
    Function {
        name: "BitLength",
        overloads: &[overload(&[T::String], bit_length)],
    },
    Function {
        name: "Lower",
        overloads: &[overload(&[T::String], lower)],
    },
    Function {
        name: "Upper",
        overloads: &[overload(&[T::String], upper)],
    },
    Function {
        name: "Substring",
        overloads: &[Overload {
            signature: Signature::optional(&[T::String, T::Int64, T::Int64], 2),
            body: substring,
        }],
    },
    Function {
        name: "Position",
        overloads: &[overload(&[T::String, T::String], position)],
    },
    Function {
        name: "Overlay",
        overloads: &[Overload {
            signature: Signature::optional(&[T::String, T::String, T::Int64, T::Int64], 3),
            body: overlay,
        }],
    },
    // The characters to trim, then the string to trim them from
    Function {
        name: "LTrim",
        overloads: &[overload(&[T::String, T::String], ltrim)],
    },
    Function {
        name: "BTrim",
        overloads: &[overload(&[T::String, T::String], btrim)],
    },
    Function {
        name: "RTrim",
        overloads: &[overload(&[T::String, T::String], rtrim)],
    },
    Function {
        name: "Abs",
        overloads: &[
            overload(&[T::Int64], abs_int),
            overload(&[T::Decimal], abs_decimal),
            overload(&[T::Float64], abs_float),
        ],
    },
    Function {
        name: "Mod",
        overloads: &[
            overload(&[T::Int64, T::Int64], mod_int),
            overload(&[T::Decimal, T::Decimal], mod_decimal),
            overload(&[T::Float64, T::Float64], mod_float),
        ],
    },
    Function {
        name: "Cardinality",
        overloads: &[
            overload(&[T::List], cardinality),
            overload(&[T::Bag], cardinality),
            overload(&[T::Tuple], cardinality),
        ],
    },
    Function {
        name: "Exists",
        overloads: &[overload(&[T::Any], exists)],
    },
];

/// The type an overload's body was resolved for, and the argument isn't of it: the function's
/// signature and body disagree.
fn mismatch<V>(index: usize, arg: Option<&ValueRef<'_>>) -> Result<V> {
    Err(EngineError::IllegalState(format!(
        "builtin argument {index} is not of its parameter's type: {arg:?}"
    )))
}

fn str_arg<'a>(args: &[ValueRef<'a>], index: usize) -> Result<&'a str> {
    match args.get(index) {
        Some(ValueRef::Str(s)) => Ok(s),
        other => mismatch(index, other),
    }
}

fn int_arg(args: &[ValueRef<'_>], index: usize) -> Result<i64> {
    match args.get(index) {
        Some(ValueRef::I64(n)) => Ok(*n),
        other => mismatch(index, other),
    }
}

fn decimal_arg(args: &[ValueRef<'_>], index: usize) -> Result<rust_decimal::Decimal> {
    match args.get(index) {
        Some(ValueRef::Decimal(d)) => Ok(*d),
        other => mismatch(index, other),
    }
}

fn float_arg(args: &[ValueRef<'_>], index: usize) -> Result<f64> {
    match args.get(index) {
        Some(ValueRef::F64(n)) => Ok(*n),
        other => mismatch(index, other),
    }
}

/// `s` as a string value, borrowed if it is, else copied to the arena.
fn str_value<'a>(s: Cow<'a, str>, arena: &'a Arena) -> ValueRef<'a> {
    match s {
        Cow::Borrowed(s) => ValueRef::Str(s),
        Cow::Owned(s) => {
            let bytes = arena.alloc_slice(s.as_bytes());
            // SAFETY: the bytes were copied from a `str`
            ValueRef::Str(unsafe { std::str::from_utf8_unchecked(bytes) })
        }
    }
}

fn overflow() -> EngineError {
    EngineError::Arithmetic("overflow".to_string())
}

fn char_length<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    Ok(ValueRef::I64(str_arg(args, 0)?.chars().count() as i64))
}

fn octet_length<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    Ok(ValueRef::I64(str_arg(args, 0)?.len() as i64))
}

fn bit_length<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    Ok(ValueRef::I64((str_arg(args, 0)?.len() * 8) as i64))
}

fn lower<'a>(args: &[ValueRef<'a>], arena: &'a Arena) -> Result<ValueRef<'a>> {
    Ok(str_value(
        Cow::Owned(str_arg(args, 0)?.to_lowercase()),
        arena,
    ))
}

fn upper<'a>(args: &[ValueRef<'a>], arena: &'a Arena) -> Result<ValueRef<'a>> {
    Ok(str_value(
        Cow::Owned(str_arg(args, 0)?.to_uppercase()),
        arena,
    ))
}

/// `SUBSTRING(s FROM offset [FOR length])`, positions from 1.
fn substring<'a>(args: &[ValueRef<'a>], arena: &'a Arena) -> Result<ValueRef<'a>> {
    let s = str_arg(args, 0)?;
    let offset = int_arg(args, 1)?;
    let substring: String = match args.get(2) {
        None => s.chars().skip((offset.max(1) - 1) as usize).collect(),
        Some(_) => {
            let length = int_arg(args, 2)?;
            let (skip, take) = if length < 1 {
                (0, 0)
            } else if offset < 1 {
                (0, (offset + (length - 1)).max(0) as usize)
            } else {
                ((offset - 1) as usize, length as usize)
            };
            s.chars().skip(skip).take(take).collect()
        }
    };
    Ok(str_value(Cow::Owned(substring), arena))
}

/// `POSITION(needle IN haystack)`: where `needle` starts in `haystack`, from 1, or 0.
fn position<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    let (needle, haystack) = (str_arg(args, 0)?, str_arg(args, 1)?);
    Ok(ValueRef::I64(
        haystack.find(needle).map_or(0, |l| l + 1) as i64
    ))
}

/// `OVERLAY(value PLACING replacement FROM offset [FOR length])`; the length is the
/// replacement's if left off.
fn overlay<'a>(args: &[ValueRef<'a>], arena: &'a Arena) -> Result<ValueRef<'a>> {
    let (value, replacement, offset) = (str_arg(args, 0)?, str_arg(args, 1)?, int_arg(args, 2)?);
    let length = match args.get(3) {
        None => replacement.len(),
        Some(_) => int_arg(args, 3)?.max(0) as usize,
    };
    let mut result = value.to_string();
    let start = (offset - 1).max(0) as usize;
    if start > result.len() {
        result += replacement;
    } else {
        let end = (start + length).min(result.len());
        result.replace_range(start..end, replacement);
    }
    Ok(str_value(Cow::Owned(result), arena))
}

fn trim<'a>(args: &[ValueRef<'a>], f: fn(&'a str, &[char]) -> &'a str) -> Result<ValueRef<'a>> {
    let chars: Vec<char> = str_arg(args, 0)?.chars().collect();
    Ok(ValueRef::Str(f(str_arg(args, 1)?, &chars)))
}

fn ltrim<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    trim(args, |s, chars| s.trim_start_matches(chars))
}

fn btrim<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    trim(args, |s, chars| s.trim_matches(chars))
}

fn rtrim<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    trim(args, |s, chars| s.trim_end_matches(chars))
}

fn abs_int<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    let n = int_arg(args, 0)?;
    n.checked_abs().map(ValueRef::I64).ok_or_else(overflow)
}

fn abs_decimal<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    Ok(ValueRef::Decimal(decimal_arg(args, 0)?.abs()))
}

fn abs_float<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    Ok(ValueRef::F64(float_arg(args, 0)?.abs()))
}

/// `MOD(a, b)`; MISSING for a zero `b`.
fn mod_int<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    let (a, b) = (int_arg(args, 0)?, int_arg(args, 1)?);
    match b {
        0 => Ok(ValueRef::Missing),
        _ => a.checked_rem(b).map(ValueRef::I64).ok_or_else(overflow),
    }
}

/// `MOD(a, b)`; MISSING for a zero `b`.
fn mod_decimal<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    let (a, b) = (decimal_arg(args, 0)?, decimal_arg(args, 1)?);
    match b.is_zero() {
        true => Ok(ValueRef::Missing),
        false => a.checked_rem(b).map(ValueRef::Decimal).ok_or_else(overflow),
    }
}

fn mod_float<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    Ok(ValueRef::F64(float_arg(args, 0)? % float_arg(args, 1)?))
}

/// The number of elements of a list or bag, or of fields of a tuple.
fn cardinality<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    let len = match args.first() {
        Some(ValueRef::List(items) | ValueRef::Bag(items)) => items.len(),
        Some(ValueRef::Tuple(t)) => t.fields.len(),
        other => return mismatch(0, other),
    };
    Ok(ValueRef::I64(len as i64))
}

/// Whether a collection or tuple has any elements or fields; false for any other value.
fn exists<'a>(args: &[ValueRef<'a>], _: &'a Arena) -> Result<ValueRef<'a>> {
    Ok(ValueRef::Bool(match args.first() {
        Some(ValueRef::Tuple(t)) => !t.fields.is_empty(),
        Some(ValueRef::List(items) | ValueRef::Bag(items)) => !items.is_empty(),
        _ => false,
    }))
}

/// A field `EXTRACT` reads of a datetime.
#[derive(Clone, Copy, Debug)]
enum DateTimeField {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
    TimezoneHour,
    TimezoneMinute,
}

impl DateTimeField {
    /// The field of an `EXTRACT` function, by the name the planner calls it.
    fn named(name: &str) -> Option<DateTimeField> {
        Some(match name {
            "ExtractYear" => DateTimeField::Year,
            "ExtractMonth" => DateTimeField::Month,
            "ExtractDay" => DateTimeField::Day,
            "ExtractHour" => DateTimeField::Hour,
            "ExtractMinute" => DateTimeField::Minute,
            "ExtractSecond" => DateTimeField::Second,
            "ExtractTimezoneHour" => DateTimeField::TimezoneHour,
            "ExtractTimezoneMinute" => DateTimeField::TimezoneMinute,
            _ => return None,
        })
    }
}

impl BuiltinFunctions {
    /// `EXTRACT(field FROM value)`: NULL for NULL, MISSING for MISSING. A value that is no
    /// datetime, or whose type has no such field (the hour of a date, the time zone of a
    /// timestamp without one), is MISSING too, or an error in strict mode. Fields are local, as written; SECOND is a decimal with the
    /// fractional digits the value was written with.
    fn extract<'a>(
        &self,
        field: DateTimeField,
        value: Option<ValueRef<'a>>,
    ) -> Result<ValueRef<'a>> {
        use DateTimeField as F;
        let int = |n: i64| ValueRef::I64(n);
        let (date, time) = match value.unwrap_or(ValueRef::Missing) {
            ValueRef::Null => return Ok(ValueRef::Null),
            ValueRef::Missing => return Ok(ValueRef::Missing),
            ValueRef::Date(date) => (Some(date), None),
            ValueRef::Time(time) => (None, Some(time)),
            ValueRef::Timestamp(ts) => {
                let (date, time) = ts.local();
                (Some(date), Some(time))
            }
            other if self.strict => {
                return Err(EngineError::TypeError(format!(
                    "EXTRACT({field:?}) of a value that is no datetime: {}",
                    crate::compare::type_name(&other)
                )))
            }
            _ => return Ok(ValueRef::Missing),
        };
        let zoned = time.is_some_and(|t| t.offset().get().is_some());
        let has_field = match field {
            F::Year | F::Month | F::Day => date.is_some(),
            F::Hour | F::Minute | F::Second => time.is_some(),
            F::TimezoneHour | F::TimezoneMinute => zoned,
        };
        // As SQL has it, a field the value's type doesn't have (the year of a TIME, the time
        // zone of a TIMESTAMP without one) is a type error: MISSING, or in strict mode an error
        if !has_field {
            return match self.strict {
                true => Err(EngineError::TypeError(format!(
                    "EXTRACT({field:?}) of a value without it: {}",
                    crate::compare::type_name(&value.unwrap_or(ValueRef::Missing))
                ))),
                false => Ok(ValueRef::Missing),
            };
        }
        let ymd = date.map(|d| d.ymd());
        let hms = time.map(|t| t.hms_micro());
        let offset = time.and_then(|t| t.offset().get()).map(i64::from);
        Ok(match field {
            F::Year => ymd.map_or(ValueRef::Missing, |(y, _, _)| int(i64::from(y))),
            F::Month => ymd.map_or(ValueRef::Missing, |(_, m, _)| int(i64::from(m))),
            F::Day => ymd.map_or(ValueRef::Missing, |(_, _, d)| int(i64::from(d))),
            F::Hour => hms.map_or(ValueRef::Missing, |(h, _, _, _)| int(i64::from(h))),
            F::Minute => hms.map_or(ValueRef::Missing, |(_, m, _, _)| int(i64::from(m))),
            F::Second => match (hms, time) {
                (Some((_, _, s, micros)), Some(time)) => {
                    ValueRef::Decimal(seconds(s, micros, time.precision()))
                }
                _ => ValueRef::Missing,
            },
            // An offset's hours and minutes both have its sign (-08:09 is -8 and -9)
            F::TimezoneHour => offset.map_or(ValueRef::Missing, |m| int(m / 60)),
            F::TimezoneMinute => offset.map_or(ValueRef::Missing, |m| int(m % 60)),
        })
    }
}

/// `second.micros` as a decimal with `precision` fractional digits, which the microseconds
/// fit (a time or timestamp has no more digits than its precision).
fn seconds(second: u8, micros: u32, precision: u8) -> rust_decimal::Decimal {
    let mut seconds =
        rust_decimal::Decimal::new(i64::from(second) * 1_000_000 + i64::from(micros), 6);
    seconds.rescale(u32::from(precision));
    seconds
}

/// The aggregate a `COLL_*` function name (as the planner calls it) computes, and whether
/// over distinct values.
fn coll_function(name: &str) -> Option<(AggFunc, bool)> {
    let (func, quantifier) = name.strip_suffix(')')?.split_once('(')?;
    let func = match func {
        "CollCount" => AggFunc::Count,
        "CollSum" => AggFunc::Sum,
        "CollAvg" => AggFunc::Avg,
        "CollMin" => AggFunc::Min,
        "CollMax" => AggFunc::Max,
        "CollAny" => AggFunc::Any,
        "CollEvery" => AggFunc::Every,
        _ => return None,
    };
    match quantifier {
        "All" => Some((func, false)),
        "Distinct" => Some((func, true)),
        _ => None,
    }
}
