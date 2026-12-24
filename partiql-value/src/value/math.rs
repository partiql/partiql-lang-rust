use crate::util;
use crate::Value;
use rust_decimal::Decimal;
use std::ops;

/// Defines a checked operator of [`Value`], and the operator itself in terms of it.
macro_rules! arithmetic {
    ($trait:ident, $op:ident, $checked:ident, $doc:literal, $int:expr, $real:expr, $decimal:expr) => {
        impl Value {
            #[doc = $doc]
            ///
            /// `None` if there is no result: an integer or decimal result out of the range of its type, or a zero
            /// divisor of an integer or decimal. SQL:2023 calls these 22003, numeric value out of range, and
            /// 22012, division by zero. MISSING and NULL operands propagate, and an operand that is not a number
            /// gives MISSING.
            #[inline]
            pub fn $checked(&self, rhs: &Value) -> Option<Value> {
                Some(match (self, rhs) {
                    (Value::Missing, _) | (_, Value::Missing) => Value::Missing,
                    (Value::Null, _) | (_, Value::Null) => Value::Null,
                    (Value::Integer(l), Value::Integer(r)) => Value::Integer($int(*l, *r)?),
                    (Value::Real(l), Value::Real(r)) => Value::Real($real(*l, *r)),
                    (Value::Decimal(l), Value::Decimal(r)) => {
                        Value::Decimal(Box::new($decimal(**l, **r)?))
                    }
                    (Value::Integer(_), Value::Real(_)) => {
                        return util::coerce_int_to_real(self).$checked(rhs)
                    }
                    (Value::Real(_), Value::Integer(_)) => {
                        return self.$checked(&util::coerce_int_to_real(rhs))
                    }
                    (Value::Integer(_) | Value::Real(_), Value::Decimal(_)) => {
                        return util::coerce_int_or_real_to_decimal(self).$checked(rhs)
                    }
                    (Value::Decimal(_), Value::Integer(_) | Value::Real(_)) => {
                        return self.$checked(&util::coerce_int_or_real_to_decimal(rhs))
                    }
                    _ => Value::Missing, // data type mismatch => Missing
                })
            }
        }

        /// MISSING where the checked operator gives `None`.
        impl ops::$trait for &Value {
            type Output = Value;

            fn $op(self, rhs: Self) -> Self::Output {
                self.$checked(rhs).unwrap_or(Value::Missing)
            }
        }
    };
}

arithmetic!(
    Add,
    add,
    checked_add,
    "`self + rhs`.",
    i64::checked_add,
    ops::Add::add,
    Decimal::checked_add
);
arithmetic!(
    Sub,
    sub,
    checked_sub,
    "`self - rhs`.",
    i64::checked_sub,
    ops::Sub::sub,
    Decimal::checked_sub
);
arithmetic!(
    Mul,
    mul,
    checked_mul,
    "`self * rhs`.",
    i64::checked_mul,
    ops::Mul::mul,
    Decimal::checked_mul
);
arithmetic!(
    Div,
    div,
    checked_div,
    "`self / rhs`.",
    i64::checked_div,
    ops::Div::div,
    Decimal::checked_div
);
arithmetic!(
    Rem,
    rem,
    checked_rem,
    "`self % rhs`.",
    // The least integer has a remainder of 0 by -1, which `i64::checked_rem` counts as out of range
    |l: i64, r: i64| (r != 0).then(|| l.wrapping_rem(r)),
    ops::Rem::rem,
    Decimal::checked_rem
);

impl ops::AddAssign<&Value> for Value {
    fn add_assign(&mut self, rhs: &Value) {
        match (self, &rhs) {
            // TODO: edge cases dealing with overflow
            (Value::Missing, _) => {}
            (this, Value::Missing) => *this = Value::Missing,
            (Value::Null, _) => {}
            (this, Value::Null) => *this = Value::Null,

            (Value::Integer(l), Value::Integer(r)) => l.add_assign(r),

            (Value::Real(l), Value::Real(r)) => l.add_assign(r),
            (Value::Real(l), Value::Integer(i)) => l.add_assign(*i as f64),

            (Value::Decimal(l), Value::Decimal(r)) => l.add_assign(r.as_ref()),
            (Value::Decimal(l), Value::Integer(i)) => l.add_assign(Decimal::from(*i)),
            (Value::Decimal(l), Value::Real(r)) => match util::coerce_f64_to_decimal(r) {
                Some(d) => l.add_assign(d),
                None => todo!(),
            },

            (this, Value::Real(r)) => {
                *this = match &this {
                    Value::Integer(l) => Value::from((*l as f64) + r.0),
                    _ => Value::Missing,
                };
            }
            (this, Value::Decimal(r)) => {
                *this = match &this {
                    Value::Integer(l) => Value::Decimal(Box::new(Decimal::from(*l) + r.as_ref())),
                    Value::Real(l) => match util::coerce_f64_to_decimal(&l.0) {
                        None => Value::Missing,
                        Some(d) => Value::Decimal(Box::new(d + r.as_ref())),
                    },
                    _ => Value::Missing,
                };
            }
            (this, _) => *this = Value::Missing, // data type mismatch => Missing
        }
    }
}

pub trait UnaryPlus {
    type Output;

    fn positive(self) -> Self::Output;
}

impl UnaryPlus for Value {
    type Output = Self;
    fn positive(self) -> Self::Output {
        match self {
            Value::Null => Value::Null,
            Value::Missing => Value::Missing,
            Value::Integer(_) | Value::Real(_) | Value::Decimal(_) => self,
            _ => Value::Missing, // data type mismatch => Missing
        }
    }
}

impl Value {
    /// `-self`. `None` if the result is out of the range of an integer.
    pub fn checked_neg(&self) -> Option<Value> {
        Some(match self {
            Value::Null => Value::Null,
            Value::Missing => Value::Missing,
            Value::Integer(i) => Value::Integer(i.checked_neg()?),
            Value::Real(f) => Value::Real(-f),
            Value::Decimal(d) => Value::from(-d.as_ref()),
            _ => Value::Missing, // data type mismatch => Missing
        })
    }
}

/// MISSING where [`Value::checked_neg`] gives `None`.
impl ops::Neg for &Value {
    type Output = Value;

    fn neg(self) -> Self::Output {
        self.checked_neg().unwrap_or(Value::Missing)
    }
}

/// MISSING where [`Value::checked_neg`] gives `None`.
impl ops::Neg for Value {
    type Output = Value;

    fn neg(self) -> Self::Output {
        -&self
    }
}
