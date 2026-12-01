//! The binary (diadic) operators: `+`, `-`, `*`, `/`, `MOD`, bitwise AND, and the comparisons
//! `<`, `<=`, `>`, `>=`.
//!
//! An operator's instance for two argument types comes from a table keyed by the two argument
//! kinds. Before the lookup, two arguments of the same [`SqlTypeFamily`] are widened to the one
//! of higher [`TYPE_PRECEDENCE`] (so `INTEGER + BIGINT` is computed as `BIGINT + BIGINT`); the
//! table entry then says which of the widened types the instance is built from. Arguments of
//! different families are not widened (`DATE + INTERVAL` stays as it is). The table is filled
//! once, in a fixed order in which a later entry replaces an earlier one for the same pair.

use super::specific_name;
use super::types::*;
use crate::typed::routine::{FnOverload, RoutineOverloadSignature, RoutineSignature};
use partiql_types::lattice::{type_precedence, SqlTypeFamily};
use partiql_types::{IntervalQualifier, PartiqlShape, ShapeKind};
use std::fmt::{Debug, Formatter};

const KINDS: usize = ShapeKind::ALL.len();

/// The instance builder a table entry calls, one per operand category.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum Hook {
    Boolean,
    String,
    Char,
    Varchar,
    Blob,
    Clob,
    Date,
    Time,
    Timez,
    Timestamp,
    Timestampz,
    TinyInt,
    SmallInt,
    Integer,
    BigInt,
    Numeric,
    Decimal,
    Real,
    Double,
    Interval,
    DateInterval,
    TimeInterval,
    TimestampInterval,
    IntervalDate,
    IntervalTime,
    IntervalTimestamp,
    NumberInterval,
    IntervalNumber,
    /// The left operand is `UNKNOWN`, the right is not.
    UnknownAny,
    /// The right operand is `UNKNOWN`, the left is not.
    AnyUnknown,
    /// Both operands are `UNKNOWN`.
    Unknown,
}

/// Which types a table entry passes to its hook, given the widened operands `(l, r)`.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum Args {
    /// `(l, r)`.
    Both,
    /// `(l, l)`: the left operand is the higher-precedence one.
    LeftLeft,
    /// `(r, r)`: the right operand is the higher-precedence one.
    RightRight,
    /// `(DECIMAL(p,0), r)`: an integer left operand as the decimal that holds it.
    DecimalLeft(usize),
    /// `(l, DECIMAL(p,0))`.
    DecimalRight(usize),
    /// `(NUMERIC(p,0), r)`.
    NumericLeft(usize),
    /// `(l, NUMERIC(p,0))`.
    NumericRight(usize),
    /// `(DECIMAL(p,s), r)` with the precision and scale of `l`.
    DecimalOfLeft,
    /// `(l, DECIMAL(p,s))` with the precision and scale of `r`.
    DecimalOfRight,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    hook: Hook,
    args: Args,
}

/// The operator an instance is built for.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum Op {
    Plus,
    Minus,
    Times,
    Divide,
    Modulo,
    BitwiseAnd,
    /// `<`, `<=`, `>` and `>=`, which have the same instances.
    Comparison,
}

impl Op {
    fn is_comparison(self) -> bool {
        self == Op::Comparison
    }
}

/// A binary operator overload: the declared signature (`DOUBLE`, `DOUBLE` for the arithmetic
/// operators, `DYNAMIC`, `DYNAMIC` for the comparisons) and the instance table.
pub(super) struct DiadicOperator {
    op: Op,
    signature: RoutineOverloadSignature,
    specific: String,
    table: Vec<Option<Entry>>,
}

impl Debug for DiadicOperator {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiadicOperator")
            .field("op", &self.op)
            .field("signature", &self.signature)
            .finish_non_exhaustive()
    }
}

/// The position of `k` in [`ShapeKind::ALL`], which has every kind.
fn idx(k: ShapeKind) -> usize {
    ShapeKind::ALL
        .iter()
        .position(|other| *other == k)
        .expect("ShapeKind::ALL lists every kind")
}

fn prec(k: ShapeKind) -> usize {
    type_precedence(k).expect("every operator operand kind has a precedence")
}

impl DiadicOperator {
    /// The operator `op` named `name` (the hidden name for an operator written with a symbol).
    pub(super) fn new(op: Op, name: &str) -> Self {
        let params = if op.is_comparison() {
            vec![dynamic(), dynamic()]
        } else {
            vec![double(), double()]
        };
        let signature = RoutineOverloadSignature::new(name, params);
        let mut this = DiadicOperator {
            op,
            specific: specific_name(&signature),
            signature,
            table: vec![None; KINDS * KINDS],
        };
        this.fill();
        this
    }

    fn name(&self) -> &str {
        self.signature.name()
    }

    fn set(&mut self, l: ShapeKind, r: ShapeKind, hook: Hook, args: Args) {
        self.table[idx(l) * KINDS + idx(r)] = Some(Entry { hook, args });
    }

    fn get(&self, l: ShapeKind, r: ShapeKind) -> Option<Entry> {
        self.table[idx(l) * KINDS + idx(r)]
    }

    /// For `high` and each member of `families` of lower precedence, the pairs in either order
    /// are computed as `high`; then `(high, high)`.
    fn fill_prioritized(&mut self, high: ShapeKind, families: &[SqlTypeFamily], hook: Hook) {
        for member in families.iter().flat_map(|f| f.members().iter().copied()) {
            if prec(high) > prec(member) {
                self.set(high, member, hook, Args::LeftLeft);
                self.set(member, high, hook, Args::RightRight);
            }
        }
        self.set(high, high, hook, Args::Both);
    }

    fn fill(&mut self) {
        use ShapeKind as K;
        let number = [SqlTypeFamily::NUMBER];
        let text = [SqlTypeFamily::TEXT];
        let date_timestamp = [SqlTypeFamily::DATE, SqlTypeFamily::TIMESTAMP];

        self.set(K::Bool, K::Bool, Hook::Boolean, Args::Both);
        self.fill_prioritized(K::TinyInt, &number, Hook::TinyInt);
        self.fill_prioritized(K::SmallInt, &number, Hook::SmallInt);
        self.fill_prioritized(K::Integer, &number, Hook::Integer);
        self.fill_prioritized(K::BigInt, &number, Hook::BigInt);

        // DECIMAL with an integer or NUMERIC operand.
        for (int, p) in [
            (K::TinyInt, 3),
            (K::SmallInt, 5),
            (K::Integer, 10),
            (K::BigInt, 19),
        ] {
            self.set(int, K::Decimal, Hook::Decimal, Args::DecimalLeft(p));
            self.set(K::Decimal, int, Hook::Decimal, Args::DecimalRight(p));
        }
        self.set(K::Numeric, K::Decimal, Hook::Decimal, Args::DecimalOfLeft);
        self.set(K::Decimal, K::Numeric, Hook::Decimal, Args::DecimalOfRight);
        self.set(K::Decimal, K::Decimal, Hook::Decimal, Args::Both);

        // NUMERIC with an integer operand.
        for (int, p) in [
            (K::TinyInt, 3),
            (K::SmallInt, 5),
            (K::Integer, 10),
            (K::BigInt, 19),
        ] {
            self.set(int, K::Numeric, Hook::Numeric, Args::NumericLeft(p));
            self.set(K::Numeric, int, Hook::Numeric, Args::NumericRight(p));
        }
        self.set(K::Numeric, K::Numeric, Hook::Numeric, Args::Both);

        self.fill_prioritized(K::Real, &number, Hook::Real);
        self.fill_prioritized(K::Double, &number, Hook::Double);

        self.set(K::Time, K::Time, Hook::Time, Args::Both);
        self.fill_prioritized(K::TimeTz, &[SqlTypeFamily::TIME], Hook::Timez);
        self.set(K::Date, K::Date, Hook::Date, Args::Both);
        self.fill_prioritized(K::Timestamp, &date_timestamp, Hook::Timestamp);
        self.fill_prioritized(K::TimestampTz, &date_timestamp, Hook::Timestampz);

        self.fill_intervals();

        self.set(K::Blob, K::Blob, Hook::Blob, Args::Both);
        self.fill_prioritized(K::String, &text, Hook::String);
        self.fill_prioritized(K::Char, &text, Hook::Char);
        self.fill_prioritized(K::Varchar, &text, Hook::Varchar);
        self.fill_prioritized(K::Clob, &text, Hook::Clob);

        self.fill_unknown();
        self.set(K::Unknown, K::Unknown, Hook::Unknown, Args::Both);
    }

    fn fill_intervals(&mut self) {
        use ShapeKind as K;
        let intervals = SqlTypeFamily::INTERVAL.members();
        for &number in SqlTypeFamily::NUMBER.members() {
            for &interval in intervals {
                self.set(interval, number, Hook::IntervalNumber, Args::Both);
                self.set(number, interval, Hook::NumberInterval, Args::Both);
            }
        }
        for &interval in intervals {
            self.set(interval, K::Date, Hook::IntervalDate, Args::Both);
            self.set(K::Date, interval, Hook::DateInterval, Args::Both);
            for time in [K::Time, K::TimeTz] {
                self.set(interval, time, Hook::IntervalTime, Args::Both);
                self.set(time, interval, Hook::TimeInterval, Args::Both);
            }
            for timestamp in [K::Timestamp, K::TimestampTz] {
                self.set(interval, timestamp, Hook::IntervalTimestamp, Args::Both);
                self.set(timestamp, interval, Hook::TimestampInterval, Args::Both);
            }
            for &other in intervals {
                self.set(interval, other, Hook::Interval, Args::Both);
            }
        }
    }

    /// The pairs with one `UNKNOWN` operand: for an arithmetic operator, the other operand must
    /// be a number, a datetime or an interval (so `MOD('a', NULL)` has no instance); a comparison
    /// accepts any other operand.
    fn fill_unknown(&mut self) {
        let others: Vec<ShapeKind> = if self.op.is_comparison() {
            ShapeKind::ALL
                .iter()
                .copied()
                .filter(|k| *k != ShapeKind::Unknown)
                .collect()
        } else {
            [
                SqlTypeFamily::NUMBER,
                SqlTypeFamily::DATETIME,
                SqlTypeFamily::INTERVAL,
            ]
            .iter()
            .flat_map(|f| f.members().iter().copied())
            .collect()
        };
        for other in others {
            self.set(ShapeKind::Unknown, other, Hook::UnknownAny, Args::Both);
            self.set(other, ShapeKind::Unknown, Hook::AnyUnknown, Args::Both);
        }
    }

    /// The operands widened to the higher-precedence one when both are in one family; `None`
    /// when they are in one family and either has no precedence (`MAP`, `VARIANT`).
    fn widen(l: &PartiqlShape, r: &PartiqlShape) -> Option<(PartiqlShape, PartiqlShape)> {
        let (lk, rk) = (kind(l)?, kind(r)?);
        if !SqlTypeFamily::of(lk).contains(rk) {
            return Some((l.clone(), r.clone()));
        }
        let (lp, rp) = (type_precedence(lk)?, type_precedence(rk)?);
        Some(match lp.cmp(&rp) {
            std::cmp::Ordering::Less => (r.clone(), r.clone()),
            std::cmp::Ordering::Equal => (l.clone(), r.clone()),
            std::cmp::Ordering::Greater => (l.clone(), l.clone()),
        })
    }

    fn table_instance(&self, l: &PartiqlShape, r: &PartiqlShape) -> Option<RoutineSignature> {
        let entry = self.get(kind(l)?, kind(r)?)?;
        let (wl, wr) = Self::widen(l, r)?;
        let (a, b) = match entry.args {
            Args::Both => (wl, wr),
            Args::LeftLeft => (wl.clone(), wl),
            Args::RightRight => (wr.clone(), wr),
            Args::DecimalLeft(p) => (decimal(p, 0), wr),
            Args::DecimalRight(p) => (wl, decimal(p, 0)),
            Args::NumericLeft(p) => (numeric(p, 0), wr),
            Args::NumericRight(p) => (wl, numeric(p, 0)),
            Args::DecimalOfLeft => {
                let (p, s) = precision_scale(&wl)?;
                (decimal(p, s), wr)
            }
            Args::DecimalOfRight => {
                let (p, s) = precision_scale(&wr)?;
                (wl, decimal(p, s))
            }
        };
        self.hook(entry.hook, a, b)
    }

    /// `(lhs: l, rhs: r) -> returns`.
    fn basic(&self, returns: PartiqlShape, l: PartiqlShape, r: PartiqlShape) -> RoutineSignature {
        sig(self.name(), [("lhs", l), ("rhs", r)], returns)
    }

    /// `(lhs: t, rhs: t) -> t`.
    fn same(&self, t: PartiqlShape) -> RoutineSignature {
        self.basic(t.clone(), t.clone(), t)
    }

    fn hook(&self, hook: Hook, l: PartiqlShape, r: PartiqlShape) -> Option<RoutineSignature> {
        if self.op.is_comparison() {
            self.comparison_hook(hook, l, r)
        } else {
            self.arithmetic_hook(hook, l, r)
        }
    }

    fn comparison_hook(
        &self,
        hook: Hook,
        l: PartiqlShape,
        r: PartiqlShape,
    ) -> Option<RoutineSignature> {
        let b = bool_;
        Some(match hook {
            Hook::Boolean => self.same(bool_()),
            Hook::TinyInt => self.basic(b(), tinyint(), tinyint()),
            Hook::SmallInt => self.basic(b(), smallint(), smallint()),
            Hook::Integer => self.basic(b(), integer(), integer()),
            Hook::BigInt => self.basic(b(), bigint(), bigint()),
            Hook::Numeric => self.basic(b(), numeric(38, 19), numeric(38, 19)),
            Hook::Real => self.basic(b(), real(), real()),
            Hook::Double => self.basic(b(), double(), double()),
            Hook::String => self.basic(b(), string(), string()),
            Hook::Date => self.basic(b(), date(), date()),
            Hook::Char
            | Hook::Varchar
            | Hook::Clob
            | Hook::Time
            | Hook::Timez
            | Hook::Timestamp
            | Hook::Timestampz
            | Hook::UnknownAny
            | Hook::AnyUnknown => self.basic(b(), l, r),
            _ => return None,
        })
    }

    fn arithmetic_hook(
        &self,
        hook: Hook,
        l: PartiqlShape,
        r: PartiqlShape,
    ) -> Option<RoutineSignature> {
        use Op::*;
        let op = self.op;
        match hook {
            Hook::UnknownAny => return Some(self.basic(r.clone(), l, r)),
            Hook::AnyUnknown => return Some(self.basic(l.clone(), l, r)),
            Hook::Unknown => return self.arithmetic_hook(Hook::Double, double(), double()),
            _ => {}
        }
        if op == BitwiseAnd {
            return Some(match hook {
                Hook::TinyInt => self.same(tinyint()),
                Hook::SmallInt => self.same(smallint()),
                Hook::Integer => self.same(integer()),
                Hook::BigInt | Hook::Numeric | Hook::Decimal | Hook::Real | Hook::Double => {
                    self.same(bigint())
                }
                _ => return None,
            });
        }
        Some(match hook {
            Hook::TinyInt => self.same(tinyint()),
            Hook::SmallInt => self.same(smallint()),
            Hook::Integer => self.same(integer()),
            Hook::BigInt => self.same(bigint()),
            Hook::Real => self.same(real()),
            Hook::Double => self.same(double()),
            Hook::Numeric => {
                let (p, s) = self.exact_precision_scale(&l, &r)?;
                self.basic(numeric(p, s), l, r)
            }
            Hook::Decimal => {
                let (p, s) = self.exact_precision_scale(&l, &r)?;
                self.basic(decimal(p, s), l, r)
            }
            Hook::Interval if matches!(op, Plus | Minus) => {
                if is_day_time(&l) && is_day_time(&r) {
                    let fp = interval_of(&l)?
                        .fractional_precision()
                        .max(interval_of(&r)?.fractional_precision());
                    self.same(interval(
                        IntervalQualifier::DayToSecond,
                        INTERVAL_MAX_PRECISION,
                        fp,
                    ))
                } else if is_year_month(&l) && is_year_month(&r) {
                    self.same(interval(
                        IntervalQualifier::YearToMonth,
                        INTERVAL_MAX_PRECISION,
                        0,
                    ))
                } else {
                    return None;
                }
            }
            // DATE +/- any interval; INTERVAL + DATE.
            Hook::DateInterval if matches!(op, Plus | Minus) => {
                interval_of(&r)?;
                self.basic(date(), l, r)
            }
            Hook::IntervalDate if op == Plus => {
                interval_of(&l)?;
                self.basic(date(), l, r)
            }
            // TIME +/- a day-time interval; a day-time interval + TIME.
            Hook::TimeInterval if matches!(op, Plus | Minus) && is_day_time(&r) => {
                self.basic(l.clone(), l, r)
            }
            Hook::IntervalTime if op == Plus && is_day_time(&l) => self.basic(r.clone(), l, r),
            // TIMESTAMP +/- any interval; INTERVAL + TIMESTAMP.
            Hook::TimestampInterval if matches!(op, Plus | Minus) => {
                interval_of(&r)?;
                self.basic(l.clone(), l, r)
            }
            Hook::IntervalTimestamp if op == Plus => {
                interval_of(&l)?;
                self.basic(r.clone(), l, r)
            }
            // The difference of two datetimes is an interval.
            Hook::Date if op == Minus => self.basic(
                interval(IntervalQualifier::Day, INTERVAL_MAX_PRECISION, 0),
                l,
                r,
            ),
            Hook::Time | Hook::Timez if op == Minus => self.basic(
                interval(
                    IntervalQualifier::Second,
                    INTERVAL_MAX_PRECISION,
                    NANO_MAX_PRECISION,
                ),
                l,
                r,
            ),
            Hook::Timestamp | Hook::Timestampz if op == Minus => self.basic(
                interval(
                    IntervalQualifier::DayToSecond,
                    INTERVAL_MAX_PRECISION,
                    NANO_MAX_PRECISION,
                ),
                l,
                r,
            ),
            // An interval times or divided by a number keeps the interval's type.
            Hook::IntervalNumber if matches!(op, Times | Divide) => self.basic(l.clone(), l, r),
            Hook::NumberInterval if op == Times => self.basic(r.clone(), l, r),
            _ => return None,
        })
    }

    /// The precision and scale of the exact numeric result of `l op r`, as SQL leaves them to
    /// the implementation, capped at 38 digits:
    /// - `+`, `-`: `p = max(s1,s2) + max(p1-s1, p2-s2) + 1`, `s = max(s1,s2)`;
    /// - `*`: `p = p1 + p2 + 1`, `s = s1 + s2`;
    /// - `/`: `p = p1 - s1 + s2 + max(6, s1 + p2 + 1)`, `s = max(6, s1 + p2 + 1)`; if `p`
    ///   exceeds 38, the scale is reduced to keep the integral digits while at least 6 remain,
    ///   otherwise to 6;
    /// - `MOD`: `p = min(p1-s1, p2-s2) + max(s1,s2)`, `s = max(s1,s2)`.
    ///
    /// For every operator but `/`, the scale is then capped at the uncapped precision. `None`
    /// (no instance) when a precision or scale of `l` or `r`, the operands after widening, is
    /// above `i32::MAX`.
    fn exact_precision_scale(&self, l: &PartiqlShape, r: &PartiqlShape) -> Option<(usize, usize)> {
        let (p1, s1) = precision_scale(l)?;
        let (p2, s2) = precision_scale(r)?;
        // A precision or scale beyond `i32::MAX` has no instance; below it, the formulas cannot
        // overflow `i64`.
        let mut v = [0i64; 4];
        for (slot, x) in v.iter_mut().zip([p1, s1, p2, s2]) {
            *slot = i64::from(i32::try_from(x).ok()?);
        }
        let [p1, s1, p2, s2] = v;
        let (p, s) = match self.op {
            Op::Plus | Op::Minus => {
                let p = s1.max(s2) + (p1 - s1).max(p2 - s2) + 1;
                let s = s1.max(s2);
                (p.min(38), s.min(p))
            }
            Op::Times => {
                let p = p1 + p2 + 1;
                let s = s1 + s2;
                (p.min(38), s.min(p))
            }
            Op::Divide => {
                let s = 6.max(s1 + p2 + 1);
                let p = p1 - s1 + s2 + s;
                let capped = p.min(38);
                let remaining = 38 - (p - s);
                let scale = if p <= 38 {
                    s
                } else if remaining >= 6 {
                    s.min(remaining)
                } else {
                    6
                };
                (capped, scale.min(capped))
            }
            Op::Modulo => {
                let p = (p1 - s1).min(p2 - s2) + s1.max(s2);
                let s = s1.max(s2);
                (p.min(38), s.min(p))
            }
            Op::BitwiseAnd | Op::Comparison => return None,
        };
        Some((usize::try_from(p).ok()?, usize::try_from(s).ok()?))
    }
}

impl FnOverload for DiadicOperator {
    fn signature(&self) -> &RoutineOverloadSignature {
        &self.signature
    }

    fn specific(&self) -> &str {
        &self.specific
    }

    fn instance(&self, args: &[PartiqlShape]) -> Option<RoutineSignature> {
        let [l, r] = args else {
            return None;
        };
        if self.op.is_comparison() {
            // A comparison of two numbers either of which is a DECIMAL compares them as they are.
            let number =
                |s: &PartiqlShape| kind(s).is_some_and(|k| SqlTypeFamily::NUMBER.contains(k));
            let decimal = is_kind(l, ShapeKind::Decimal) || is_kind(r, ShapeKind::Decimal);
            if decimal && number(l) && number(r) {
                return Some(self.basic(bool_(), l.clone(), r.clone()));
            }
        }
        self.table_instance(l, r)
    }
}
