//! The PartiQL type lattice, as pure tables over [`ShapeKind`]: coercion families, the
//! precedence orders used for function and operator resolution, the SQL type families used by
//! the builtin operators, and the table of allowed `CAST`s.
//!
//! EXPERIMENTAL: the tables, and [`common_supertype`], may change until the typed planner that
//! uses them lands; nothing in the workspace calls them yet.
//!
//! The tables are keyed by kind only: type parameters never take part.
//!
//! It also gives the common supertype of two types ([`common_supertype`]). Out of scope here, and
//! owned by the typer and the builtin signatures: the steps of function resolution (exact match,
//! dynamic dispatch, best match), the builtin operators' widening, and what the typer does around
//! the supertype (the `CASE` / `COALESCE` result step and the set operations' check that their
//! result contains no `DYNAMIC`; see [`common_supertype`]). Neither [`can_coerce`] nor
//! [`TYPE_PRECEDENCE`] is a supertype relation (`DATE` with `TIME` has no supertype; `DECIMAL(5,2)`
//! with `INTEGER` is `DECIMAL(12,2)`); use [`common_supertype`].
//!
//! The absent values `NULL` and `MISSING` are not types. Their static type is
//! [`PartiqlShape::Undefined`], whose kind is [`ShapeKind::Unknown`] (`UNKNOWN`), and every type
//! admits them. `UNKNOWN` is the bottom of the lattice: it coerces to every type without a
//! cast ([`implicit_coercion`]), and its supertype with any shape is that shape.

use crate::{
    ArrayType, BagType, IntervalFamily, IntervalQualifier, IntervalType, MapType,
    PartiqlNoIdShapeBuilder, PartiqlShape, ShapeKind, Static, StructConstraint, StructField,
    StructType, TypeParams,
};
use indexmap::IndexSet;
use std::cmp::Ordering;

/// A group of kinds whose values may be implicitly coerced to one another (SQL:1999 section
/// 4.1.2), as used by function resolution. `DATE` and `TIMESTAMP` share the `DateTimestamp`
/// family; there are no separate `DATE` or `TIMESTAMP` families.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum CoercionFamily {
    Number,
    String,
    Binary,
    Boolean,
    Structure,
    DateTimestamp,
    Time,
    Collection,
    Map,
    /// The family of `JSON` alone. EXPERIMENTAL: see [`Static::Json`].
    Json,
    /// The family of `UNKNOWN` and of `VARIANT`, which has no family of its own.
    Unknown,
    Dynamic,
    IntervalYm,
    IntervalDt,
}

/// The coercion family of a kind. `CLOB` is a `String` (not a `Binary`), `VARIANT` is in the
/// `Unknown` family, and `JSON` is alone in its own family, so no other kind coerces to it.
pub fn coercion_family(kind: ShapeKind) -> CoercionFamily {
    match kind {
        ShapeKind::TinyInt
        | ShapeKind::SmallInt
        | ShapeKind::Integer
        | ShapeKind::Numeric
        | ShapeKind::BigInt
        | ShapeKind::Real
        | ShapeKind::Double
        | ShapeKind::Decimal => CoercionFamily::Number,
        ShapeKind::String | ShapeKind::Char | ShapeKind::Varchar | ShapeKind::Clob => {
            CoercionFamily::String
        }
        ShapeKind::Bool => CoercionFamily::Boolean,
        ShapeKind::TimeTz | ShapeKind::Time => CoercionFamily::Time,
        ShapeKind::TimestampTz | ShapeKind::Timestamp | ShapeKind::Date => {
            CoercionFamily::DateTimestamp
        }
        ShapeKind::Struct | ShapeKind::Row => CoercionFamily::Structure,
        ShapeKind::Array | ShapeKind::Bag => CoercionFamily::Collection,
        ShapeKind::Map => CoercionFamily::Map,
        ShapeKind::Json => CoercionFamily::Json,
        ShapeKind::Dynamic => CoercionFamily::Dynamic,
        ShapeKind::Blob => CoercionFamily::Binary,
        ShapeKind::Unknown | ShapeKind::Variant => CoercionFamily::Unknown,
        ShapeKind::IntervalYm => CoercionFamily::IntervalYm,
        ShapeKind::IntervalDt => CoercionFamily::IntervalDt,
    }
}

/// Whether a value of kind `from` may be implicitly coerced to kind `to` when resolving a
/// function: always from `UNKNOWN`, always to `DYNAMIC`, and otherwise when both are in the same
/// [`CoercionFamily`]. The rule has no direction (`DOUBLE` coerces to `TINYINT`).
///
/// A resolver must apply it only after an exact match fails and only when no argument is
/// `DYNAMIC` or `VARIANT`: a call with such an argument is dispatched dynamically over every
/// candidate first. So `false` for a `VARIANT` argument does not mean that no overload
/// applies.
pub fn can_coerce(from: ShapeKind, to: ShapeKind) -> bool {
    from == ShapeKind::Unknown
        || to == ShapeKind::Dynamic
        || coercion_family(from) == coercion_family(to)
}

/// How an argument of kind `from` is passed to a parameter of kind `to` (see
/// [`implicit_coercion`]).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
#[non_exhaustive]
pub enum Coercion {
    /// An exact match: the argument has the parameter's kind and is passed as it is. A resolver
    /// ranks candidates by their number of exact matches. This compares kinds only,
    /// not parameters (so `VARIANT('ion')` to `VARIANT('json')` is `Exact` too).
    Exact,
    /// The argument is `UNKNOWN` (an absent value, the bottom): it is passed as it is and is not
    /// counted as an exact match.
    Absent,
    /// Passed through an implicit `CAST` to the parameter type.
    Cast,
}

/// The implicit coercion of an argument of kind `from` to a parameter of kind `to`, or `None` if
/// there is none: [`Coercion::Absent`] for an `UNKNOWN` argument (the bottom),
/// [`Coercion::Exact`] for equal kinds, and [`Coercion::Cast`] when [`can_coerce`] allows one.
///
/// This is the per-argument rule of overload matching: an `UNKNOWN` argument is skipped, an
/// argument of the parameter's kind is an exact match, and any other argument needs a coercion.
/// It applies only once dynamic dispatch has been ruled out (see [`can_coerce`]).
pub fn implicit_coercion(from: ShapeKind, to: ShapeKind) -> Option<Coercion> {
    if from == ShapeKind::Unknown {
        Some(Coercion::Absent)
    } else if from == to {
        Some(Coercion::Exact)
    } else if can_coerce(from, to) {
        Some(Coercion::Cast)
    } else {
        None
    }
}

/// The precedence of parameter kinds when ordering function overloads, lowest first. It has no
/// `UNKNOWN`, no `VARIANT` and no `JSON`, which have no precedence.
///
/// It is not part of the PartiQL specification and does not imply that a `CAST` exists.
pub const FN_PRECEDENCE: &[ShapeKind] = &[
    ShapeKind::Bool,
    ShapeKind::TinyInt,
    ShapeKind::SmallInt,
    ShapeKind::Integer,
    ShapeKind::BigInt,
    ShapeKind::Numeric,
    ShapeKind::Decimal,
    ShapeKind::Real,
    ShapeKind::Double,
    ShapeKind::Char,
    ShapeKind::Varchar,
    ShapeKind::String,
    ShapeKind::Clob,
    ShapeKind::Blob,
    ShapeKind::Date,
    ShapeKind::Time,
    ShapeKind::TimeTz,
    ShapeKind::Timestamp,
    ShapeKind::TimestampTz,
    ShapeKind::IntervalYm,
    ShapeKind::IntervalDt,
    ShapeKind::Array,
    ShapeKind::Bag,
    ShapeKind::Row,
    ShapeKind::Struct,
    ShapeKind::Map,
    ShapeKind::Dynamic,
];

/// The precedence of operand kinds used by the builtin operators to pick the wider operand
/// (e.g. `INTEGER + BIGINT` is computed as `BIGINT`), lowest first. Unlike [`FN_PRECEDENCE`] it
/// starts with `UNKNOWN` and has no `MAP` (and no `VARIANT` or `JSON`). It orders every kind it
/// lists and is not a supertype relation: it ranks `TIME` above `DATE`, which have no common
/// supertype (see [`common_supertype`]).
pub const TYPE_PRECEDENCE: &[ShapeKind] = &[
    ShapeKind::Unknown,
    ShapeKind::Bool,
    ShapeKind::TinyInt,
    ShapeKind::SmallInt,
    ShapeKind::Integer,
    ShapeKind::BigInt,
    ShapeKind::Numeric,
    ShapeKind::Decimal,
    ShapeKind::Real,
    ShapeKind::Double,
    ShapeKind::Char,
    ShapeKind::Varchar,
    ShapeKind::String,
    ShapeKind::Clob,
    ShapeKind::Blob,
    ShapeKind::Date,
    ShapeKind::Time,
    ShapeKind::TimeTz,
    ShapeKind::Timestamp,
    ShapeKind::TimestampTz,
    ShapeKind::IntervalYm,
    ShapeKind::IntervalDt,
    ShapeKind::Array,
    ShapeKind::Bag,
    ShapeKind::Row,
    ShapeKind::Struct,
    ShapeKind::Dynamic,
];

/// The position of `kind` in [`FN_PRECEDENCE`], or `None` for `UNKNOWN`, `VARIANT` and `JSON`.
pub fn fn_precedence(kind: ShapeKind) -> Option<usize> {
    FN_PRECEDENCE.iter().position(|k| *k == kind)
}

/// The position of `kind` in [`TYPE_PRECEDENCE`], or `None` for `MAP`, `VARIANT` and `JSON`.
pub fn type_precedence(kind: ShapeKind) -> Option<usize> {
    TYPE_PRECEDENCE.iter().position(|k| *k == kind)
}

/// Compares two parameter kinds of function overloads by [`FN_PRECEDENCE`]: equal kinds are
/// `Equal`, otherwise the order of their precedences. `None` when the kinds differ and one has
/// no precedence (`UNKNOWN`, `VARIANT` or `JSON`).
///
/// This is not a total order over all kinds: a caller that sorts with it must leave out
/// `UNKNOWN`, `VARIANT` and `JSON` (no builtin signature uses them as parameters) or handle
/// `None`.
/// Mapping `None` to `Equal` is not a total order either (`VARIANT` would equal both `BOOL` and
/// `DOUBLE`), and `sort_by` may panic on it. For a total order, sort by the key
/// `fn_precedence(k).unwrap_or(FN_PRECEDENCE.len())`, a total preorder that places `UNKNOWN`,
/// `VARIANT` and `JSON` last (tied with each other).
/// Equal kinds give `Equal`, whatever their parameters.
///
/// A resolver orders overloads by arity first, then by this comparison of their parameters,
/// left to right.
pub fn compare_fn_precedence(lhs: ShapeKind, rhs: ShapeKind) -> Option<Ordering> {
    if lhs == rhs {
        return Some(Ordering::Equal);
    }
    Some(fn_precedence(lhs)?.cmp(&fn_precedence(rhs)?))
}

/// A set of kinds that the builtin operators treat as one category, such as the numbers or the
/// character strings. Equality compares members.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub struct SqlTypeFamily {
    members: &'static [ShapeKind],
}

impl SqlTypeFamily {
    /// `BOOL`.
    pub const BOOLEAN: SqlTypeFamily = SqlTypeFamily {
        members: &[ShapeKind::Bool],
    };
    /// `CHAR`, `VARCHAR`, `STRING`, `CLOB`.
    pub const TEXT: SqlTypeFamily = SqlTypeFamily {
        members: &[
            ShapeKind::Char,
            ShapeKind::Varchar,
            ShapeKind::String,
            ShapeKind::Clob,
        ],
    };
    /// `ARRAY`, `BAG`.
    pub const COLLECTION: SqlTypeFamily = SqlTypeFamily {
        members: &[ShapeKind::Array, ShapeKind::Bag],
    };
    /// The eight numeric kinds.
    pub const NUMBER: SqlTypeFamily = SqlTypeFamily {
        members: &[
            ShapeKind::TinyInt,
            ShapeKind::SmallInt,
            ShapeKind::Integer,
            ShapeKind::BigInt,
            ShapeKind::Numeric,
            ShapeKind::Real,
            ShapeKind::Double,
            ShapeKind::Decimal,
        ],
    };
    /// `DATE`.
    pub const DATE: SqlTypeFamily = SqlTypeFamily {
        members: &[ShapeKind::Date],
    };
    /// `TIME`, `TIMEZ`.
    pub const TIME: SqlTypeFamily = SqlTypeFamily {
        members: &[ShapeKind::Time, ShapeKind::TimeTz],
    };
    /// `TIMESTAMP`, `TIMESTAMPZ`.
    pub const TIMESTAMP: SqlTypeFamily = SqlTypeFamily {
        members: &[ShapeKind::Timestamp, ShapeKind::TimestampTz],
    };
    /// `DATE`, `TIMESTAMP`, `TIMESTAMPZ`.
    pub const DATE_TIMESTAMP: SqlTypeFamily = SqlTypeFamily {
        members: &[
            ShapeKind::Date,
            ShapeKind::Timestamp,
            ShapeKind::TimestampTz,
        ],
    };
    /// `DATE`, `TIME`, `TIMEZ`, `TIMESTAMP`, `TIMESTAMPZ`.
    pub const DATETIME: SqlTypeFamily = SqlTypeFamily {
        members: &[
            ShapeKind::Date,
            ShapeKind::Time,
            ShapeKind::TimeTz,
            ShapeKind::Timestamp,
            ShapeKind::TimestampTz,
        ],
    };
    /// `INTERVAL_YM`, `INTERVAL_DT`.
    pub const INTERVAL: SqlTypeFamily = SqlTypeFamily {
        members: &[ShapeKind::IntervalYm, ShapeKind::IntervalDt],
    };

    /// The family of a kind: [`Self::NUMBER`], [`Self::TEXT`] or [`Self::COLLECTION`] for their
    /// members, otherwise a family whose only member is `kind`.
    pub fn of(kind: ShapeKind) -> SqlTypeFamily {
        if Self::NUMBER.contains(kind) {
            Self::NUMBER
        } else if Self::TEXT.contains(kind) {
            Self::TEXT
        } else if Self::COLLECTION.contains(kind) {
            Self::COLLECTION
        } else {
            SqlTypeFamily {
                members: std::slice::from_ref(&ShapeKind::ALL[kind as usize]),
            }
        }
    }

    /// The kinds in this family, in a fixed order.
    #[inline]
    pub fn members(&self) -> &'static [ShapeKind] {
        self.members
    }

    /// Whether `kind` is in this family.
    #[inline]
    pub fn contains(&self, kind: ShapeKind) -> bool {
        self.members.contains(&kind)
    }
}

/// Whether the planner accepts a `CAST` from kind `operand` to kind `target`. This is the
/// planner's table, used to resolve a `CAST`; an evaluator's runtime casts are a separate
/// matter.
///
/// A cast is either allowed or not. Only `UNKNOWN`, `VARIANT` and `DYNAMIC` cast to `DYNAMIC`.
///
/// `JSON` casts to nothing. `CHAR`, `VARCHAR`, `STRING` and `CLOB` still cast to `JSON` here,
/// since they cast to every kind but six. No `CAST` can name `JSON` as its target type yet, so
/// no query reaches these entries.
///
/// Known limits, kept as they are for now: `BLOB` casts to nothing, not even to `BLOB`, and
/// `DATE` casts to `TIMEZ` but not to `TIME`. SQL:2023 6.13 SR 7 allows `BLOB` to `BLOB` and
/// allows neither `DATE` to `TIME` nor `DATE` to `TIMEZ`.
pub fn can_cast(operand: ShapeKind, target: ShapeKind) -> bool {
    use ShapeKind as K;
    // Rows of `BOOL` and of every number.
    const BOOL_AND_NUMBERS: &[ShapeKind] = &[
        K::Bool,
        K::TinyInt,
        K::SmallInt,
        K::Integer,
        K::BigInt,
        K::Numeric,
        K::Decimal,
        K::Real,
        K::Double,
        K::Char,
        K::String,
        K::Varchar,
    ];
    // Row of `TIME` and `TIMEZ`.
    const TIMES: &[ShapeKind] = &[
        K::TimestampTz,
        K::Timestamp,
        K::TimeTz,
        K::Time,
        K::String,
        K::Varchar,
        K::Char,
        K::Clob,
    ];
    // Row of `TIMESTAMP` and `TIMESTAMPZ`.
    const TIMESTAMPS: &[ShapeKind] = &[
        K::TimestampTz,
        K::Timestamp,
        K::Date,
        K::TimeTz,
        K::Time,
        K::String,
        K::Varchar,
        K::Char,
        K::Clob,
    ];
    // Row of `DATE`.
    const DATE: &[ShapeKind] = &[
        K::TimestampTz,
        K::Timestamp,
        K::TimeTz,
        K::Date,
        K::String,
        K::Varchar,
        K::Char,
        K::Clob,
    ];
    let targets: &[ShapeKind] = match operand {
        // `UNKNOWN`, `VARIANT` and `DYNAMIC` cast to every kind.
        K::Unknown | K::Variant | K::Dynamic => return true,
        K::Bool
        | K::TinyInt
        | K::SmallInt
        | K::Integer
        | K::BigInt
        | K::Numeric
        | K::Decimal
        | K::Real
        | K::Double => BOOL_AND_NUMBERS,
        // Every kind except `BLOB`, `UNKNOWN`, `DYNAMIC`, `ARRAY`, `BAG`, `ROW`.
        // TODO: decide whether text casts to `JSON` when a `CAST` can name `JSON` as its target.
        // The evaluator has no cast to `JSON`.
        K::Char | K::String | K::Varchar | K::Clob => {
            return !matches!(
                target,
                K::Blob | K::Unknown | K::Dynamic | K::Array | K::Bag | K::Row
            )
        }
        K::Blob | K::Json => &[],
        K::Date => DATE,
        K::Time | K::TimeTz => TIMES,
        K::Timestamp | K::TimestampTz => TIMESTAMPS,
        K::Bag | K::Array => &[K::Bag, K::Array],
        K::Struct => &[K::Struct, K::Map],
        K::Map => &[K::Map],
        K::IntervalYm => &[K::IntervalYm],
        K::IntervalDt => &[K::IntervalDt],
        K::Row => &[K::Row, K::Map],
    };
    targets.contains(&target)
}

/// The common supertype of two shapes, or `None` if they have none.
///
/// This is the pairwise supertype only. A typer must do more around it: for `CASE` and
/// `COALESCE` it skips `NULL` and `MISSING` literals, types the result `DYNAMIC` when no branch
/// is left or no supertype exists, and then gives the union of the branch types (one type, or
/// `DYNAMIC`) when the supertype is a row, struct or collection, `DECIMAL(max p, max s)` when
/// every branch is a `DECIMAL`, and its own rule for text. A set operation is an error when the
/// supertype is `None` or contains `DYNAMIC`.
///
/// The rules, in order:
/// 1. `UNKNOWN` ([`PartiqlShape::Undefined`], the bottom) gives the other shape, for every
///    shape, also one without a kind; apart from that, shapes without a kind (see
///    [`PartiqlShape::kind`]) have no supertype.
/// 2. Shapes of the same kind merge their parameters, whatever the order of the operands:
///    - the larger length or precision;
///    - decimals: `DECIMAL(min(38, max(p1 - s1, p2 - s2) + max(s1, s2)), max(s1, s2))`;
///    - intervals: from the more significant start field to the less significant end field,
///      with the larger precisions (`INTERVAL DAY` with `INTERVAL HOUR TO MINUTE` is
///      `INTERVAL DAY TO MINUTE`);
///    - collections: the supertype of the elements; maps: of the keys and of the values;
///    - rows ([`crate::StructType::is_row`]) of equal arity: field by field, by position (a
///      field whose names differ is named `_`); any other closed structs: by field name, when
///      both have the same unique names; two open structs: an open struct with no declared
///      fields (declared fields are not part of the `STRUCT` kind);
///    - `VARIANT`s: only if their encodings are equal, since the encoding is part of the type.
/// 3. `DYNAMIC` on either side gives `DYNAMIC`.
/// 4. Otherwise one side is widened to the other's kind (in either direction) along
///    `TINYINT < SMALLINT < INTEGER < BIGINT < NUMERIC/DECIMAL(p,0) < REAL < DOUBLE`,
///    `NUMERIC < DECIMAL`, `CHAR < VARCHAR < STRING < CLOB`, `DATE < TIMESTAMP(0)`,
///    `DATE < TIMESTAMPZ(0)`, `TIME < TIMEZ`, `TIMESTAMP < TIMESTAMPZ` and `ARRAY < BAG` (to a
///    bag of the array's element), and the result merged as in 2.
///
/// A merged field is optional if either input field is. Every result is nullable at the top
/// level, since every type admits the absent values; a nested element, key, value or field is
/// non-nullable only if both inputs are (SQL:2023 7.17 SR 19). Node ids and nullability are not
/// compared. A result may be one of the inputs (with its node id and unspecified-parameter
/// flags), e.g. for the bottom; a shape built here is fresh, with no node id and no flags.
///
/// Known limits: the decimal rule caps the precision at 38 but keeps the full scale, so
/// `DECIMAL(38,38)` with `DECIMAL(38,0)` is `DECIMAL(38,38)` (SQL:2023 9.5 SR 3c lets an
/// implementation choose how to reduce it). When both shapes nest more than 128 levels along a
/// common path the result is `None`, which bounds the merge recursion; the bottom still gives
/// the other shape however deep that shape is.
pub fn common_supertype(lhs: &PartiqlShape, rhs: &PartiqlShape) -> Option<PartiqlShape> {
    supertype(lhs, rhs, 0).map(|t| with_nullable(t, true))
}

/// How deeply both shapes may nest along a common path (collection elements, map keys and
/// values, struct fields) before [`common_supertype`] gives up and returns `None`, which bounds
/// the depth of its merge recursion.
const MAX_SUPERTYPE_DEPTH: usize = 128;

/// The largest precision of a `DECIMAL` or `NUMERIC`.
const MAX_DECIMAL_PRECISION: usize = 38;

/// `shape` with the given top-level nullability; shapes that are not static are returned as
/// they are.
fn with_nullable(shape: PartiqlShape, nullable: bool) -> PartiqlShape {
    let PartiqlShape::Static(st) = &shape else {
        return shape;
    };
    if st.is_nullable() == nullable {
        return shape;
    }
    let mut builder = PartiqlNoIdShapeBuilder::default();
    if nullable {
        builder.new_static_with_params(st.ty().clone(), *st.params())
    } else {
        builder.as_non_nullable(&shape).unwrap_or(shape)
    }
}

/// Whether `shape` is a static shape that does not admit `NULL`.
fn is_non_nullable(shape: &PartiqlShape) -> bool {
    matches!(shape, PartiqlShape::Static(st) if st.is_not_nullable())
}

/// The supertype of two nested shapes (elements, keys, values or fields): non-nullable only if
/// both are, as for the columns of a set operation (SQL:2023 7.17 SR 19).
fn nested_supertype(a: &PartiqlShape, b: &PartiqlShape, depth: usize) -> Option<PartiqlShape> {
    let t = supertype(a, b, depth + 1)?;
    Some(with_nullable(
        t,
        !(is_non_nullable(a) && is_non_nullable(b)),
    ))
}

fn supertype(lhs: &PartiqlShape, rhs: &PartiqlShape, depth: usize) -> Option<PartiqlShape> {
    // The bottom first, so that it holds also for shapes without a kind and however deep the
    // other shape is (and `UNKNOWN` with `UNKNOWN` is `UNKNOWN`, as a same-kind merge would
    // give).
    if lhs.is_undefined() {
        return Some(rhs.clone());
    }
    if rhs.is_undefined() {
        return Some(lhs.clone());
    }
    if depth > MAX_SUPERTYPE_DEPTH {
        return None;
    }
    let (lk, rk) = (lhs.kind()?, rhs.kind()?);
    if lk == rk {
        return merge_parameterized(lhs, rhs, depth);
    }
    if lk == ShapeKind::Dynamic || rk == ShapeKind::Dynamic {
        return Some(PartiqlShape::Dynamic);
    }
    if let Some(coerced) = coerce_type_base(lhs, rk) {
        return supertype(&coerced, rhs, depth);
    }
    if let Some(coerced) = coerce_type_base(rhs, lk) {
        return supertype(lhs, &coerced, depth);
    }
    None
}

fn static_of(shape: &PartiqlShape) -> Option<&Static> {
    match shape {
        PartiqlShape::Static(s) => Some(s.ty()),
        _ => None,
    }
}

/// `source` widened to kind `target` along the directed widening relation, or `None`.
fn coerce_type_base(source: &PartiqlShape, target: ShapeKind) -> Option<PartiqlShape> {
    use ShapeKind as K;
    if source.kind()? == target {
        return Some(source.clone());
    }
    let ty = match (static_of(source)?, target) {
        (Static::Int8, K::SmallInt) => Static::Int16,
        (Static::Int8 | Static::Int16, K::Integer) => Static::Int32,
        (Static::Int8 | Static::Int16 | Static::Int32, K::BigInt) => Static::Int64,
        (Static::Int8, K::Numeric) => Static::NumericP(3, 0),
        (Static::Int8, K::Decimal) => Static::DecimalP(3, 0),
        (Static::Int16, K::Numeric) => Static::NumericP(5, 0),
        (Static::Int16, K::Decimal) => Static::DecimalP(5, 0),
        (Static::Int32, K::Numeric) => Static::NumericP(10, 0),
        (Static::Int32, K::Decimal) => Static::DecimalP(10, 0),
        (Static::Int64, K::Numeric) => Static::NumericP(19, 0),
        (Static::Int64, K::Decimal) => Static::DecimalP(19, 0),
        (Static::NumericP(p, s), K::Decimal) => Static::DecimalP(*p, *s),
        (
            Static::Int8
            | Static::Int16
            | Static::Int32
            | Static::Int64
            | Static::NumericP(..)
            | Static::DecimalP(..),
            K::Real,
        ) => Static::Float32,
        (
            Static::Int8
            | Static::Int16
            | Static::Int32
            | Static::Int64
            | Static::NumericP(..)
            | Static::DecimalP(..)
            | Static::Float32,
            K::Double,
        ) => Static::Float64,
        (Static::StringFixed(n), K::Varchar) => Static::StringVarying(*n),
        (Static::StringFixed(_) | Static::StringVarying(_), K::String) => Static::String,
        (Static::StringFixed(n) | Static::StringVarying(n), K::Clob) => Static::Clob(*n),
        (Static::String, K::Clob) => Static::Clob(TypeParams::DEFAULT_LOB_LENGTH),
        (Static::Date, K::Timestamp) => Static::Timestamp(0),
        (Static::Date, K::TimestampTz) => Static::TimestampTz(0),
        (Static::Time(p), K::TimeTz) => Static::TimeTz(*p),
        (Static::Timestamp(p), K::TimestampTz) => Static::TimestampTz(*p),
        // The bag keeps the array's element, so that the bag merge computes the element
        // supertype (SQL:2023 9.5 SR 3h, 3i).
        (Static::Array(a), K::Bag) => Static::Bag(BagType::new(Box::new(a.element_type().clone()))),
        _ => return None,
    };
    Some(PartiqlShape::of(ty))
}

/// The start and end fields of an interval qualifier, numbered from the most significant field
/// of its family (`YEAR`, `MONTH`; `DAY`, `HOUR`, `MINUTE`, `SECOND`).
fn interval_fields(q: IntervalQualifier) -> (u8, u8) {
    use IntervalQualifier as Q;
    match q {
        Q::Year | Q::Day => (0, 0),
        Q::Month | Q::Hour => (1, 1),
        Q::Minute => (2, 2),
        Q::Second => (3, 3),
        Q::YearToMonth | Q::DayToHour => (0, 1),
        Q::DayToMinute => (0, 2),
        Q::DayToSecond => (0, 3),
        Q::HourToMinute => (1, 2),
        Q::HourToSecond => (1, 3),
        Q::MinuteToSecond => (2, 3),
    }
}

/// The qualifier of `family` from field `start` to field `end` (see [`interval_fields`]).
fn interval_qualifier(family: IntervalFamily, start: u8, end: u8) -> Option<IntervalQualifier> {
    use IntervalQualifier as Q;
    let q = match (family, start, end) {
        (IntervalFamily::YearMonth, 0, 0) => Q::Year,
        (IntervalFamily::YearMonth, 1, 1) => Q::Month,
        (IntervalFamily::YearMonth, 0, 1) => Q::YearToMonth,
        (IntervalFamily::DayTime, 0, 0) => Q::Day,
        (IntervalFamily::DayTime, 1, 1) => Q::Hour,
        (IntervalFamily::DayTime, 2, 2) => Q::Minute,
        (IntervalFamily::DayTime, 3, 3) => Q::Second,
        (IntervalFamily::DayTime, 0, 1) => Q::DayToHour,
        (IntervalFamily::DayTime, 0, 2) => Q::DayToMinute,
        (IntervalFamily::DayTime, 0, 3) => Q::DayToSecond,
        (IntervalFamily::DayTime, 1, 2) => Q::HourToMinute,
        (IntervalFamily::DayTime, 1, 3) => Q::HourToSecond,
        (IntervalFamily::DayTime, 2, 3) => Q::MinuteToSecond,
        _ => return None,
    };
    Some(q)
}

/// Two intervals of one family: from the more significant start field to the less significant
/// end field, with the larger precisions (SQL:2023 9.5 SR 3e).
fn merge_intervals(x: &IntervalType, y: &IntervalType) -> Option<IntervalType> {
    let ((xs, xe), (ys, ye)) = (
        interval_fields(x.qualifier()),
        interval_fields(y.qualifier()),
    );
    let q = interval_qualifier(x.family(), xs.min(ys), xe.max(ye))?;
    Some(IntervalType::new(
        q,
        x.precision().max(y.precision()),
        x.fractional_precision().max(y.fractional_precision()),
    ))
}

/// Two closed structs merged by field name: both must have unique names and the same set of
/// names; each merged field is the supertype of the two, optional if either is. The fields are
/// built in name order, so the result does not depend on the order of the operands.
fn merge_fields_by_name(x: &StructType, y: &StructType, depth: usize) -> Option<StructType> {
    let unique = |s: &StructType| {
        let mut names: Vec<&str> = s.fields().map(|f| f.name()).collect();
        let n = names.len();
        names.sort_unstable();
        names.dedup();
        names.len() == n
    };
    if !unique(x) || !unique(y) || x.fields().count() != y.fields().count() {
        return None;
    }
    let mut xs: Vec<&StructField> = x.fields().collect();
    xs.sort_unstable_by(|a, b| a.name().cmp(b.name()));
    let mut fields = IndexSet::new();
    for f in xs {
        let g = y.fields().find(|g| g.name() == f.name())?;
        let ty = nested_supertype(f.ty(), g.ty(), depth)?;
        fields.insert(if f.is_optional() || g.is_optional() {
            StructField::new_optional(f.name(), ty)
        } else {
            StructField::new(f.name(), ty)
        });
    }
    Some(StructType::new(
        [
            StructConstraint::Open(false),
            StructConstraint::Fields(fields),
        ]
        .into(),
    ))
}

/// The merge of the parameters of two shapes of one kind. Every variant is listed, so that a
/// new one must be handled here.
fn merge_parameterized(a: &PartiqlShape, b: &PartiqlShape, depth: usize) -> Option<PartiqlShape> {
    let (Some(sa), Some(sb)) = (static_of(a), static_of(b)) else {
        // One kind and no static payload: both are `DYNAMIC`.
        return Some(a.clone());
    };
    // `min(38, max(p1 - s1, p2 - s2) + max(s1, s2))`, in signed arithmetic, since a scale may
    // exceed its precision (`0.05` is `DECIMAL(1,2)`).
    let decimal = |(p1, s1): (usize, usize), (p2, s2): (usize, usize)| {
        let scale = s1.max(s2);
        let digits = (p1 as i128 - s1 as i128).max(p2 as i128 - s2 as i128) + scale as i128;
        (
            digits.clamp(0, MAX_DECIMAL_PRECISION as i128) as usize,
            scale,
        )
    };
    let ty = match (sa, sb) {
        // No parameters: the type itself, built fresh so that neither side's id is kept.
        (Static::Bool, _)
        | (Static::Int8, _)
        | (Static::Int16, _)
        | (Static::Int32, _)
        | (Static::Int64, _)
        | (Static::Float32, _)
        | (Static::Float64, _)
        | (Static::String, _)
        | (Static::Date, _)
        | (Static::Json, _) => sa.clone(),
        (Static::DecimalP(p1, s1), Static::DecimalP(p2, s2)) => {
            let (p, s) = decimal((*p1, *s1), (*p2, *s2));
            Static::DecimalP(p, s)
        }
        (Static::NumericP(p1, s1), Static::NumericP(p2, s2)) => {
            let (p, s) = decimal((*p1, *s1), (*p2, *s2));
            Static::NumericP(p, s)
        }
        (Static::StringFixed(x), Static::StringFixed(y)) => Static::StringFixed(*x.max(y)),
        (Static::StringVarying(x), Static::StringVarying(y)) => Static::StringVarying(*x.max(y)),
        (Static::Clob(x), Static::Clob(y)) => Static::Clob(*x.max(y)),
        (Static::Blob(x), Static::Blob(y)) => Static::Blob(*x.max(y)),
        (Static::Time(x), Static::Time(y)) => Static::Time(*x.max(y)),
        (Static::TimeTz(x), Static::TimeTz(y)) => Static::TimeTz(*x.max(y)),
        (Static::Timestamp(x), Static::Timestamp(y)) => Static::Timestamp(*x.max(y)),
        (Static::TimestampTz(x), Static::TimestampTz(y)) => Static::TimestampTz(*x.max(y)),
        (Static::Interval(x), Static::Interval(y)) => Static::Interval(merge_intervals(x, y)?),
        (Static::Array(x), Static::Array(y)) => {
            let e = nested_supertype(x.element_type(), y.element_type(), depth)?;
            Static::Array(ArrayType::new(Box::new(e)))
        }
        (Static::Bag(x), Static::Bag(y)) => {
            let e = nested_supertype(x.element_type(), y.element_type(), depth)?;
            Static::Bag(BagType::new(Box::new(e)))
        }
        (Static::Map(x), Static::Map(y)) => {
            let k = nested_supertype(x.key_type(), y.key_type(), depth)?;
            let v = nested_supertype(x.value_type(), y.value_type(), depth)?;
            // Map keys are never `DYNAMIC` or `UNKNOWN`, so neither is their supertype; the
            // check of `MapType::new` still applies.
            Static::Map(MapType::new(k, v).ok()?)
        }
        // VARIANTs of different encodings are different types.
        (Static::Variant(x), Static::Variant(y)) => {
            if x != y {
                return None;
            }
            sa.clone()
        }
        (Static::Struct(x), Static::Struct(y)) => {
            if !x.is_closed() && !y.is_closed() {
                // Two open structs: an open struct; declared fields are not part of the kind.
                Static::Struct(StructType::new_any())
            } else if x.is_row() && y.is_row() {
                let (xf, yf): (Vec<_>, Vec<_>) = (x.fields().collect(), y.fields().collect());
                if xf.len() != yf.len() {
                    return None;
                }
                let mut fields = Vec::with_capacity(xf.len());
                for (f, g) in xf.into_iter().zip(yf) {
                    let ty = nested_supertype(f.ty(), g.ty(), depth)?;
                    let name = if f.name() == g.name() { f.name() } else { "_" };
                    fields.push(if f.is_optional() || g.is_optional() {
                        StructField::new_optional(name, ty)
                    } else {
                        StructField::new(name, ty)
                    });
                }
                Static::Struct(StructType::new_row(fields))
            } else {
                // A closed struct whose fields are not an ordered list has no order to merge by.
                Static::Struct(merge_fields_by_name(x, y, depth)?)
            }
        }
        // Shapes without a kind never reach here; mismatched variants of one kind do not exist.
        (Static::Int, _)
        | (Static::Decimal, _)
        | (Static::DateTime, _)
        | (Static::Graph(), _)
        | (Static::DecimalP(..), _)
        | (Static::NumericP(..), _)
        | (Static::StringFixed(_), _)
        | (Static::StringVarying(_), _)
        | (Static::Clob(_), _)
        | (Static::Blob(_), _)
        | (Static::Time(_), _)
        | (Static::TimeTz(_), _)
        | (Static::Timestamp(_), _)
        | (Static::TimestampTz(_), _)
        | (Static::Interval(_), _)
        | (Static::Array(_), _)
        | (Static::Bag(_), _)
        | (Static::Map(_), _)
        | (Static::Variant(_), _)
        | (Static::Struct(_), _) => return None,
    };
    Some(PartiqlShape::of(ty))
}

#[cfg(test)]
mod tests {
    use crate::ShapeKind;

    /// `SqlTypeFamily::of` indexes `ShapeKind::ALL` by discriminant.
    #[test]
    fn all_is_in_declaration_order() {
        for (i, k) in ShapeKind::ALL.iter().enumerate() {
            assert_eq!(*k as usize, i, "{k}");
        }
        assert_eq!(ShapeKind::ALL.len(), 30);
    }
}
