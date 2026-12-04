//! Shape constructors and accessors shared by the builtin routine signatures.
//!
//! Every shape is built without node ids and nullable, so that two signatures compare equal when
//! their types do.

use crate::typed::routine::{Parameter, RoutineSignature};
use partiql_types::{
    ArrayType, BagType, IntervalFamily, IntervalQualifier, IntervalType, MapType,
    PartiqlNoIdShapeBuilder, PartiqlShape, ShapeKind, Static, StructType, TypeParams,
};

/// The largest leading field precision of an interval, and the precision builtins give interval
/// results whose precision is implementation-defined (SQL:2023 6.44 SR 2c).
pub(super) const INTERVAL_MAX_PRECISION: usize = 9;
/// The largest fractional seconds precision (nanoseconds).
pub(super) const NANO_MAX_PRECISION: usize = 9;
/// The largest length of a character string or large object type: `i32::MAX`.
pub(super) const MAX_LENGTH: usize = i32::MAX as usize;
/// The largest precision of an exact numeric result of an operator.
pub(super) const MAX_EXACT_PRECISION: usize = 38;
/// The smallest scale of an exact numeric quotient.
pub(super) const MIN_DIVIDE_SCALE: usize = 6;
/// The precision and scale the exact numeric overloads declared for any precision and scale
/// use: `DECIMAL(38,19)` and `NUMERIC(38,19)`.
pub(super) const ANY_EXACT_PRECISION: usize = 38;
pub(super) const ANY_EXACT_SCALE: usize = 19;
/// The precision of the exact numeric that holds every value of each integer kind.
pub(super) const INTEGER_PRECISIONS: [(ShapeKind, usize); 4] = [
    (ShapeKind::TinyInt, 3),
    (ShapeKind::SmallInt, 5),
    (ShapeKind::Integer, 10),
    (ShapeKind::BigInt, 19),
];

pub(super) fn dynamic() -> PartiqlShape {
    PartiqlShape::Dynamic
}

pub(super) fn bool_() -> PartiqlShape {
    PartiqlShape::of(Static::Bool)
}

pub(super) fn tinyint() -> PartiqlShape {
    PartiqlShape::of(Static::Int8)
}

pub(super) fn smallint() -> PartiqlShape {
    PartiqlShape::of(Static::Int16)
}

pub(super) fn integer() -> PartiqlShape {
    PartiqlShape::of(Static::Int32)
}

pub(super) fn bigint() -> PartiqlShape {
    PartiqlShape::of(Static::Int64)
}

pub(super) fn decimal(p: usize, s: usize) -> PartiqlShape {
    PartiqlShape::of(Static::DecimalP(p, s))
}

pub(super) fn numeric(p: usize, s: usize) -> PartiqlShape {
    PartiqlShape::of(Static::NumericP(p, s))
}

/// `DECIMAL(38,19)`, see [`ANY_EXACT_PRECISION`].
pub(super) fn decimal_any() -> PartiqlShape {
    decimal(ANY_EXACT_PRECISION, ANY_EXACT_SCALE)
}

/// `NUMERIC(38,19)`, see [`ANY_EXACT_PRECISION`].
pub(super) fn numeric_any() -> PartiqlShape {
    numeric(ANY_EXACT_PRECISION, ANY_EXACT_SCALE)
}

pub(super) fn real() -> PartiqlShape {
    PartiqlShape::of(Static::Float32)
}

pub(super) fn double() -> PartiqlShape {
    PartiqlShape::of(Static::Float64)
}

pub(super) fn char_(n: usize) -> PartiqlShape {
    PartiqlShape::of(Static::StringFixed(n))
}

pub(super) fn varchar(n: usize) -> PartiqlShape {
    PartiqlShape::of(Static::StringVarying(n))
}

pub(super) fn string() -> PartiqlShape {
    PartiqlShape::of(Static::String)
}

pub(super) fn clob(n: usize) -> PartiqlShape {
    PartiqlShape::of(Static::Clob(n))
}

pub(super) fn date() -> PartiqlShape {
    PartiqlShape::of(Static::Date)
}

pub(super) fn time(p: usize) -> PartiqlShape {
    PartiqlShape::of(Static::Time(p))
}

pub(super) fn timez(p: usize) -> PartiqlShape {
    PartiqlShape::of(Static::TimeTz(p))
}

pub(super) fn timestamp(p: usize) -> PartiqlShape {
    PartiqlShape::of(Static::Timestamp(p))
}

pub(super) fn timestampz(p: usize) -> PartiqlShape {
    PartiqlShape::of(Static::TimestampTz(p))
}

/// `TIMESTAMP WITH TIME ZONE` written without a precision: precision 6, flagged unspecified.
pub(super) fn timestampz_unspecified() -> PartiqlShape {
    PartiqlNoIdShapeBuilder::default().new_static_with_params(
        Static::TimestampTz(TypeParams::DEFAULT_TIMESTAMP_PRECISION),
        TypeParams::default().with_unspecified_precision(true),
    )
}

pub(super) fn interval(q: IntervalQualifier, p: usize, fp: usize) -> PartiqlShape {
    PartiqlShape::of(Static::Interval(IntervalType::new(q, p, fp)))
}

/// `BAG` of any element type.
pub(super) fn bag() -> PartiqlShape {
    PartiqlShape::of(Static::Bag(BagType::new_any()))
}

/// `ARRAY` of any element type.
pub(super) fn array() -> PartiqlShape {
    PartiqlShape::of(Static::Array(ArrayType::new_any()))
}

pub(super) fn array_of(element: PartiqlShape) -> PartiqlShape {
    PartiqlShape::of(Static::Array(ArrayType::new_of(element)))
}

/// `STRUCT`: an open struct with no known fields.
pub(super) fn struct_() -> PartiqlShape {
    PartiqlShape::of(Static::Struct(StructType::new_any()))
}

/// `MAP<STRING, DYNAMIC>`, the parameter type of the map routines.
pub(super) fn map_string_dynamic() -> PartiqlShape {
    let map = MapType::new(string(), dynamic()).expect("a STRING map key is valid");
    PartiqlShape::of(Static::Map(map))
}

/// The static type of a shape, if it is one.
pub(super) fn static_of(shape: &PartiqlShape) -> Option<&Static> {
    match shape {
        PartiqlShape::Static(s) => Some(s.ty()),
        _ => None,
    }
}

/// The precision and scale of a `DECIMAL(p,s)` or `NUMERIC(p,s)`.
pub(super) fn precision_scale(shape: &PartiqlShape) -> Option<(usize, usize)> {
    match static_of(shape)? {
        Static::DecimalP(p, s) | Static::NumericP(p, s) => Some((*p, *s)),
        _ => None,
    }
}

/// The length of a `CHAR(n)`, `VARCHAR(n)`, `CLOB(n)` or `BLOB(n)`.
pub(super) fn length(shape: &PartiqlShape) -> Option<usize> {
    match static_of(shape)? {
        Static::StringFixed(n) | Static::StringVarying(n) | Static::Clob(n) | Static::Blob(n) => {
            Some(*n)
        }
        _ => None,
    }
}

pub(super) fn interval_of(shape: &PartiqlShape) -> Option<&IntervalType> {
    match static_of(shape)? {
        Static::Interval(i) => Some(i),
        _ => None,
    }
}

pub(super) fn is_day_time(shape: &PartiqlShape) -> bool {
    interval_of(shape).is_some_and(|i| i.family() == IntervalFamily::DayTime)
}

pub(super) fn is_year_month(shape: &PartiqlShape) -> bool {
    interval_of(shape).is_some_and(|i| i.family() == IntervalFamily::YearMonth)
}

/// The kind of a shape; `None` for a shape without one (see [`PartiqlShape::kind`]).
pub(super) fn kind(shape: &PartiqlShape) -> Option<ShapeKind> {
    shape.kind()
}

pub(super) fn is_kind(shape: &PartiqlShape, k: ShapeKind) -> bool {
    kind(shape) == Some(k)
}

/// A character string kind (`CHAR`, `VARCHAR`, `STRING`, `CLOB`) or `UNKNOWN`.
pub(super) fn is_text_or_unknown(shape: &PartiqlShape) -> bool {
    matches!(
        kind(shape),
        Some(
            ShapeKind::Char
                | ShapeKind::Varchar
                | ShapeKind::String
                | ShapeKind::Clob
                | ShapeKind::Unknown
        )
    )
}

/// The result type of a string function over an argument of type `arg`: `VARCHAR(n)` for a
/// `CHAR` or `VARCHAR` argument, `CLOB(n)` for a `CLOB` argument, otherwise `STRING`; `n` is
/// `length`, or [`MAX_LENGTH`] if none is given.
pub(super) fn string_fn_return_type(arg: &PartiqlShape, length: Option<usize>) -> PartiqlShape {
    match kind(arg) {
        Some(ShapeKind::Char | ShapeKind::Varchar) => varchar(length.unwrap_or(MAX_LENGTH)),
        Some(ShapeKind::Clob) => clob(length.unwrap_or(MAX_LENGTH)),
        _ => string(),
    }
}

/// The length a string function whose result is never longer than its argument passes to
/// [`string_fn_return_type`]: the argument's length, or none for an argument without one.
pub(super) fn preserved_length(arg: &PartiqlShape) -> Option<usize> {
    length(arg)
}

/// A signature with the named parameters `params`; null-call and missing-call.
pub(super) fn sig<const N: usize>(
    name: &str,
    params: [(&str, PartiqlShape); N],
    returns: PartiqlShape,
) -> RoutineSignature {
    RoutineSignature::new(
        name,
        params
            .into_iter()
            .map(|(n, ty)| Parameter::new(n, ty))
            .collect(),
        returns,
    )
}

/// The instance for a call with an argument of type `UNKNOWN`: parameters `arg0`, `arg1`, ... of
/// the argument types, and the result type `returns`. The call is null-call and missing-call, so
/// an absent argument makes the result absent without the routine being invoked.
pub(super) fn null_resolution(
    name: &str,
    returns: PartiqlShape,
    args: &[PartiqlShape],
) -> RoutineSignature {
    RoutineSignature::with_types(name, args.iter().cloned(), returns)
}
