use crate::eval::eval_expr_wrapper::{
    comparison_refusal, ArgCheckControlFlow, ArgChecker, ArgShortCircuit, ArgValidateError,
    BinaryValueExpr, DefaultArgChecker, EvalExprWrapper, ExecuteEvalExpr, JsonComparisonArgChecker,
    JsonOperands, JsonRefusingArgChecker, NullArgChecker, PropagateMissing, PropagateNull,
    TernaryValueExpr, UnaryValueExpr,
};

use crate::error::EvaluationError;
use crate::eval::expr::in_list::{in_index, literal_index};
use crate::eval::expr::{refuse_json, value_type_name, BindError, BindEvalExpr, EvalExpr};
use crate::eval::EvalContext;
use partiql_common::list_index::ListIndex;
use partiql_json::feature;

use partiql_types::{
    type_bool, type_datetime, type_dynamic, type_numeric, type_string, IntervalQualifier,
    IntervalType, PartiqlNoIdShapeBuilder, PartiqlShape, ShapeBuilderExtensions, Static,
};
use partiql_value::Value::{Boolean, Missing, Null};
use partiql_value::{
    BinaryAnd, BinaryOr, Comparable, EqualityValue, NullableEq, NullableOrd, Value,
};

use rust_decimal::Decimal;
use std::borrow::{Borrow, Cow};
use std::fmt::{Debug, Formatter};

use std::marker::PhantomData;

use partiql_value::datum::{
    Datum, DatumCategory, DatumCategoryRef, DatumLower, RefTupleView, SequenceDatum, TupleDatum,
};

/// Represents a literal in (sub)query, e.g. `1` in `a + 1`.
#[derive(Clone)]
pub(crate) struct EvalLitExpr {
    pub(crate) val: Value,
}

impl EvalLitExpr {
    pub(crate) fn new(val: Value) -> Self {
        Self { val }
    }
}

impl Debug for EvalLitExpr {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.val.fmt(f)
    }
}

impl BindEvalExpr for EvalLitExpr {
    fn bind<const STRICT: bool>(
        self,
        _args: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn EvalExpr>, BindError> {
        Ok(Box::new(self))
    }
}

impl EvalExpr for EvalLitExpr {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        _bindings: &'a dyn RefTupleView<'a, Value>,
        _ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        Cow::Borrowed(&self.val)
    }

    fn literal(&self) -> Option<&Value> {
        Some(&self.val)
    }
}

impl ExecuteEvalExpr<0> for Value {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        _args: [Cow<'a, Value>; 0],
        _ctx: &'c dyn EvalContext,
    ) -> Cow<'a, Value>
    where
        'c: 'a,
    {
        Cow::Borrowed(self)
    }
}

/// A chain of operators such as `a + b + c`. Each operator takes the value of the one before it as
/// its first operand, so a long chain takes no more stack than a short one.
#[derive(Debug)]
pub(crate) struct EvalChain {
    pub(crate) first: Box<dyn EvalExpr>,
    /// The operators after the first, whose first operand is a [`ChainOperand`].
    pub(crate) links: Vec<Box<dyn EvalExpr>>,
}

impl EvalExpr for EvalChain {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        let mut value: Cow<'a, Value> = self.first.evaluate(bindings, ctx);
        for link in &self.links {
            value = link.evaluate_with_first(value, bindings, ctx);
        }
        value
    }
}

/// Stands for the first operand of an operator in an [`EvalChain`], which gives it the value. It is
/// never evaluated, so doing that is an error.
#[derive(Debug)]
pub(crate) struct ChainOperand;

impl EvalExpr for ChainOperand {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        _bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        ctx.add_error(EvaluationError::IllegalState(
            "an operator of a chain did not take its first operand".to_string(),
        ));
        Cow::Owned(Missing)
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum EvalOpUnary {
    Pos,
    Neg,
    Not,
}

impl BindEvalExpr for EvalOpUnary {
    fn bind<const STRICT: bool>(
        self,
        args: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn EvalExpr>, BindError> {
        // use DummyShapeBuilder, as we don't care about shape Ids for evaluation dispatch
        let mut bld = PartiqlNoIdShapeBuilder::default();
        let any_num = type_numeric!(&mut bld);

        match self {
            EvalOpUnary::Pos => {
                UnaryValueExpr::create_typed::<{ STRICT }, _>([any_num], args, Value::clone)
            }
            EvalOpUnary::Neg => {
                UnaryValueExpr::create_typed::<{ STRICT }, _>([any_num], args, |operand| -operand)
            }
            EvalOpUnary::Not => {
                let bool_type = [type_bool!(bld)];
                UnaryValueExpr::create_checked::<{ STRICT }, NotArgChecker<STRICT>, _>(
                    bool_type,
                    args,
                    |operand| !operand,
                )
            }
        }
    }
}

/// `lhs + rhs` where one is a datetime or an interval: of two intervals, or a datetime and an interval in either
/// order; or why it has no value.
fn add_datetimes(lhs: &Value, rhs: &Value) -> Result<Value, String> {
    use Value::{DateTime, Interval};
    let sum = match (lhs, rhs) {
        (Interval(l), Interval(r)) => l.checked_add(r).map(Value::from),
        (DateTime(d), Interval(i)) | (Interval(i), DateTime(d)) => i.add_to(d).map(Value::from),
        _ => None,
    };
    sum.ok_or_else(|| no_result(lhs, "+", rhs))
}

/// `lhs - rhs` where one is a datetime or an interval: of two intervals, two datetimes, or a datetime and an
/// interval; or why it has no value.
fn subtract_datetimes(lhs: &Value, rhs: &Value) -> Result<Value, String> {
    use Value::{DateTime, Interval};
    let difference = match (lhs, rhs) {
        (DateTime(_) | Interval(_), Interval(i)) => i
            .checked_neg()
            .and_then(|negative| add_datetimes(lhs, &Value::from(negative)).ok()),
        (DateTime(end), DateTime(start)) => end.since(start).map(Value::from),
        _ => None,
    };
    difference.ok_or_else(|| no_result(lhs, "-", rhs))
}

fn no_result(lhs: &Value, operator: &str, rhs: &Value) -> String {
    format!(
        "{} {operator} {} is undefined or out of range",
        value_type_name(lhs),
        value_type_name(rhs)
    )
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum EvalOpBinary {
    // Logical ops. The left operand skips the right one when it decides the result, if `skip`
    // (see `ValueExpr::is_boolean_or_unknown`).
    And { skip: bool },
    Or { skip: bool },

    // Equality ops
    Eq,
    Neq,
    Gt,
    Gteq,
    Lt,
    Lteq,

    // Arithmetic ops
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Exp,
    BitwiseAnd,

    // other ops
    In,
    Concat,
}

/// An [`ArgChecker`] for `AND` and `OR`: a non-boolean is a mismatch, whatever the other operand
/// is. If `SKIP`, an operand equal to `TARGET` decides the result alone, so the operands after it
/// are not evaluated. The operator itself handles `NULL` and `MISSING`: `MISSING OR TRUE` is
/// `TRUE`, as `NULL OR TRUE` is.
#[derive(Debug)]
struct LogicalArgChecker<const TARGET: bool, const SKIP: bool> {}

impl<const TARGET: bool, const SKIP: bool> ArgChecker for LogicalArgChecker<TARGET, SKIP> {
    fn arg_check<'a>(
        _typ: &PartiqlShape,
        arg: Cow<'a, Value>,
    ) -> ArgCheckControlFlow<Value, Cow<'a, Value>> {
        match arg.borrow() {
            Boolean(b) if SKIP && *b == TARGET => ArgCheckControlFlow::ShortCircuit(Boolean(*b)),
            Boolean(_) | Null | Missing => ArgCheckControlFlow::Continue(arg),
            value => ArgCheckControlFlow::ErrorOrShortCircuit(Missing, value_type_name(value)),
        }
    }
}

/// An [`ArgChecker`] for `NOT`: `NOT MISSING` is `NULL`, as `NOT NULL` is. A non-boolean is a
/// mismatch.
#[derive(Debug)]
struct NotArgChecker<const STRICT: bool> {}

impl<const STRICT: bool> ArgChecker for NotArgChecker<STRICT> {
    fn arg_check<'a>(
        typ: &PartiqlShape,
        arg: Cow<'a, Value>,
    ) -> ArgCheckControlFlow<Value, Cow<'a, Value>> {
        match arg.borrow() {
            Missing => ArgCheckControlFlow::Propagate(Null),
            _ => DefaultArgChecker::<STRICT, PropagateMissing<true>>::arg_check(typ, arg),
        }
    }
}

#[derive(Debug)]
pub(crate) struct ComparisonArgChecker<const STRICT: bool, OnMissing: ArgShortCircuit> {
    check: PhantomData<DefaultArgChecker<STRICT, OnMissing>>,
}

impl<const STRICT: bool, OnMissing: ArgShortCircuit> ArgChecker
    for ComparisonArgChecker<STRICT, OnMissing>
{
    #[inline]
    fn arg_check<'a>(
        typ: &PartiqlShape,
        arg: Cow<'a, Value>,
    ) -> ArgCheckControlFlow<Value, Cow<'a, Value>> {
        DefaultArgChecker::<{ STRICT }, OnMissing>::arg_check(typ, arg)
    }

    fn validate_args(args: Vec<Cow<'_, Value>>) -> Result<Vec<Cow<'_, Value>>, ArgValidateError> {
        if args.len() == 2 && args[0].is_comparable_to(&args[1]) {
            Ok(args)
        } else {
            Err(ArgValidateError {
                message: "data-type mismatch".to_string(),
                propagate: OnMissing::propagate(),
                refusal: None,
            })
        }
    }
}

/// An [`ArgChecker`] for arithmetic, `&` too. The types it takes are numbers, but a datetime or an interval
/// with a NULL is NULL, and with a MISSING is MISSING, as in PartiQL Kotlin 1.9.0 (SQL:2023 part 2, 6.42 and
/// 6.44). Without a NULL or MISSING, one is a type mismatch unless the operator takes `DATETIMES`, as `+` and `-` do.
///
/// TODO: `*` and `/` of an interval and a number.
#[derive(Debug)]
pub(crate) struct MathArgChecker<const STRICT: bool, const DATETIMES: bool> {}

impl<const STRICT: bool, const DATETIMES: bool> ArgChecker for MathArgChecker<STRICT, DATETIMES> {
    #[inline]
    fn arg_check<'a>(
        typ: &PartiqlShape,
        arg: Cow<'a, Value>,
    ) -> ArgCheckControlFlow<Value, Cow<'a, Value>> {
        match arg.as_ref() {
            // Most operands, so before the check of the type
            Value::Integer(_) | Value::Real(_) | Value::Decimal(_) => {
                ArgCheckControlFlow::Continue(arg)
            }
            // The other operand decides
            Value::DateTime(_) | Value::Interval(_) => ArgCheckControlFlow::Continue(arg),
            _ => DefaultArgChecker::<STRICT, PropagateMissing<true>>::arg_check(typ, arg),
        }
    }

    #[inline]
    fn validate_args(args: Vec<Cow<'_, Value>>) -> Result<Vec<Cow<'_, Value>>, ArgValidateError> {
        let not_a_number =
            |arg: &&Cow<'_, Value>| matches!(arg.as_ref(), Value::DateTime(_) | Value::Interval(_));
        if DATETIMES {
            return Ok(args);
        }
        match args.iter().find(not_a_number) {
            None => Ok(args),
            Some(arg) => Err(ArgValidateError {
                message: format!(
                    "no arithmetic on a value of type `{}`",
                    value_type_name(arg)
                ),
                propagate: Missing,
                refusal: None,
            }),
        }
    }
}

/// The `=` of this engine: NULL if either side is NULL or MISSING, and deep equality for collections. It
/// is never MISSING (spec section 7.1.1), unlike `<` and the other functions. NaN equals nothing, but inside a
/// collection it equals NaN, as a NULL there equals a NULL or a MISSING.
///
/// An Ion value inside a collection is not decoded, so `` [1] = [`1e0`] `` is false here and true on
/// partiql-vm. `9007199254740993` equals the float `9007199254740992e0` here, as the integer is compared as a
/// float, and not on partiql-vm.
fn equal(lhs: &Value, rhs: &Value) -> Value {
    match (lhs, rhs) {
        (Null | Missing, _) | (_, Null | Missing) => Null,
        _ => Boolean(equals(lhs, rhs)),
    }
}

/// Whether [`equal`] is true.
#[inline]
pub(crate) fn equals(lhs: &Value, rhs: &Value) -> bool {
    match (lhs, rhs) {
        // The most common pairs, without a `Value` for the result
        (Value::Integer(l), Value::Integer(r)) => l == r,
        (Value::String(l), Value::String(r)) => l == r,
        // `OrderedFloat` has NaN equal to NaN
        (Value::Real(l), Value::Real(r)) => l.0 == r.0,
        // As `EqualityValue` converts them
        (Value::Integer(i), Value::Real(f)) | (Value::Real(f), Value::Integer(i)) => {
            *i as f64 == f.0
        }
        (Value::Integer(i), Value::Decimal(d)) | (Value::Decimal(d), Value::Integer(i)) => {
            Decimal::from(*i) == **d
        }
        _ => {
            let wrap = EqualityValue::<false, true, Value>;
            NullableEq::eq(&wrap(lhs), &wrap(rhs)) == Boolean(true)
        }
    }
}

/// `lhs IN rhs`, with the `index` of a literal `rhs`.
fn in_collection(
    lhs: &Value,
    rhs: &Value,
    index: Option<&ListIndex>,
    ctx: &dyn EvalContext,
) -> Value {
    // TODO apply the changes once we clarify the rules of coercion for `IN` RHS.
    // See also:
    // - https://github.com/partiql/partiql-docs/pull/13
    // - https://github.com/partiql/partiql-lang-kotlin/issues/524
    // - https://github.com/partiql/partiql-lang-kotlin/pull/621#issuecomment-1147754213
    let Some(mut elements) = rhs.sequence_iter() else {
        return Null;
    };
    // A NULL or MISSING `lhs` is compared with nothing in an empty collection, so `IN` is false, as `= ANY` over
    // no rows is (SQL:2023 part 2, 8.4 SR 5 and 8.9 GR 2). Any comparison with it is unknown.
    if lhs.is_absent() {
        return elements.next().map_or(Boolean(false), |_| Null);
    }
    if let Some(found) = index.and_then(|index| in_index(lhs, rhs, index)) {
        return found;
    }
    // Each element, decoded, is compared with `lhs` as `=` compares them: a NULL or MISSING element is skipped,
    // and a compared pair that holds a value of type JSON is refused, as RFC 0107 doesn't specify how JSON compares.
    let lhs_json = lhs.contains_json();
    let mut found = Boolean(false);
    let mut compared = 0;
    for element in elements {
        compared += 1;
        let decoded;
        let element = match element {
            Value::Variant(_) => {
                decoded = lowered(element);
                &*decoded
            }
            element => element,
        };
        match element {
            Null | Missing => found = Null,
            x if lhs_json || x.contains_json() => {
                refuse_json(ctx, feature::COMPARISON);
                return Missing;
            }
            x if equals(x, lhs) => {
                found = Boolean(true);
                break;
            }
            _ => {}
        }
    }
    if let Some(index) = index {
        index.add_compared(compared);
    }
    found
}

impl BindEvalExpr for EvalOpBinary {
    #[inline]
    fn bind<const STRICT: bool>(
        self,
        args: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn EvalExpr>, BindError> {
        type AndCheck<const SKIP: bool> = LogicalArgChecker<false, SKIP>;
        type OrCheck<const SKIP: bool> = LogicalArgChecker<true, SKIP>;
        type InCheck<const STRICT: bool> = JsonRefusingArgChecker<InArgChecker<STRICT>, InJson>;
        type ConcatCheck<const STRICT: bool> =
            JsonRefusingArgChecker<DefaultArgChecker<STRICT, PropagateMissing<true>>, ConcatJson>;
        type EqCheck<const STRICT: bool> =
            JsonComparisonArgChecker<DefaultArgChecker<STRICT, PropagateNull<false>>>;
        type CompCheck<const STRICT: bool> =
            JsonComparisonArgChecker<ComparisonArgChecker<STRICT, PropagateMissing<true>>>;

        // use DummyShapeBuilder, as we don't care about shape Ids for evaluation dispatch
        let mut bld = PartiqlNoIdShapeBuilder::default();

        macro_rules! create {
            ($check: ty, $types: expr, $f:expr) => {
                BinaryValueExpr::create_checked::<{ STRICT }, $check, _>($types, args, $f)
            };
        }

        macro_rules! logical {
            ($check: ty, $f:expr) => {
                create!($check, [type_bool!(bld), type_bool!(bld)], $f)
            };
        }

        macro_rules! equality {
            ($f:expr) => {
                create!(
                    EqCheck<STRICT>,
                    [PartiqlShape::Dynamic, PartiqlShape::Dynamic],
                    $f
                )
            };
        }

        macro_rules! comparison {
            ($f:expr) => {
                create!(
                    CompCheck<STRICT>,
                    [PartiqlShape::Dynamic, PartiqlShape::Dynamic],
                    $f
                )
            };
        }

        macro_rules! math {
            ($f:expr) => {{
                let nums = type_numeric!(&mut bld);
                create!(MathArgChecker<STRICT, false>, [nums.clone(), nums], $f)
            }};
        }

        // As `math`, with `$datetimes` when one is a datetime or an interval
        macro_rules! math_or_datetime {
            ($f:expr, $datetimes:expr) => {{
                let interval = IntervalType::new(IntervalQualifier::DayToSecond, 2, 6);
                let types = [
                    type_numeric!(&mut bld),
                    type_datetime!(bld),
                    // Any interval satisfies it, of either kind
                    bld.new_static(Static::Interval(interval)),
                ]
                .into_union(&mut bld);
                EvalExprWrapper::create_checked::<{ STRICT }, 2, MathArgChecker<STRICT, true>>(
                    BinaryValueExpr::default(),
                    [types.clone(), types],
                    args,
                    |lhs: &Value, rhs: &Value, ctx: &dyn EvalContext| match (lhs, rhs) {
                        (Value::DateTime(_) | Value::Interval(_), _)
                        | (_, Value::DateTime(_) | Value::Interval(_)) => $datetimes(lhs, rhs)
                            .unwrap_or_else(|why| {
                                if STRICT {
                                    ctx.add_error(EvaluationError::IllegalState(why));
                                }
                                Missing
                            }),
                        _ => $f(lhs, rhs),
                    },
                )
            }};
        }

        match self {
            EvalOpBinary::And { skip: true } => logical!(AndCheck<true>, BinaryAnd::and),
            EvalOpBinary::And { skip: false } => logical!(AndCheck<false>, BinaryAnd::and),
            EvalOpBinary::Or { skip: true } => logical!(OrCheck<true>, BinaryOr::or),
            EvalOpBinary::Or { skip: false } => logical!(OrCheck<false>, BinaryOr::or),
            EvalOpBinary::Eq => equality!(equal),
            EvalOpBinary::Neq => equality!(|lhs, rhs| !equal(lhs, rhs)),
            EvalOpBinary::Gt => comparison!(NullableOrd::gt),
            EvalOpBinary::Gteq => comparison!(NullableOrd::gteq),
            EvalOpBinary::Lt => comparison!(NullableOrd::lt),
            EvalOpBinary::Lteq => comparison!(NullableOrd::lteq),
            EvalOpBinary::Add => math_or_datetime!(|lhs, rhs| lhs + rhs, add_datetimes),
            EvalOpBinary::Sub => math_or_datetime!(|lhs, rhs| lhs - rhs, subtract_datetimes),
            EvalOpBinary::Mul => math!(|lhs, rhs| lhs * rhs),
            EvalOpBinary::Div => math!(|lhs, rhs| lhs / rhs),
            EvalOpBinary::Mod => math!(|lhs, rhs| lhs % rhs),
            EvalOpBinary::Exp => Err(BindError::NotYetImplemented("exp".to_string())),
            EvalOpBinary::BitwiseAnd => {
                // NULL and MISSING propagate and a non-number is a mismatch, as for the other
                // arithmetic operators.
                // TODO: the reference results coerce a DECIMAL, REAL or DOUBLE PRECISION operand
                // to a BIGINT (a DECIMAL rounded half to even, out of range an error) and AND the
                // BIGINTs; until a case pins that, such an operand is not implemented.
                let nums = type_numeric!(&mut bld);
                EvalExprWrapper::create_checked::<{ STRICT }, 2, MathArgChecker<STRICT, false>>(
                    BinaryValueExpr::default(),
                    [nums.clone(), nums],
                    args,
                    |lhs: &Value, rhs: &Value, ctx: &dyn EvalContext| match (lhs, rhs) {
                        (Value::Integer(l), Value::Integer(r)) => Value::Integer(l & r),
                        _ => {
                            ctx.add_error(EvaluationError::NotYetImplemented(
                                "`&` of a DECIMAL, REAL or DOUBLE PRECISION operand".to_string(),
                            ));
                            Missing
                        }
                    },
                )
            }
            EvalOpBinary::In => {
                let types = [
                    type_dynamic!(bld),
                    [bld.new_array_of_dyn(), bld.new_bag_of_dyn()].into_any_of(&mut bld),
                ];
                let index = args.get(1).and_then(|list| literal_index(list.literal()?));
                EvalExprWrapper::create_checked::<{ STRICT }, 2, InCheck<STRICT>>(
                    BinaryValueExpr::default(),
                    types,
                    args,
                    move |lhs, rhs, ctx| in_collection(lhs, rhs, index.as_ref(), ctx),
                )
            }
            EvalOpBinary::Concat => {
                create!(
                    ConcatCheck<STRICT>,
                    [type_string!(bld), type_string!(bld)],
                    |lhs, rhs| match (lhs, rhs) {
                        (Value::String(l), Value::String(r)) => Value::from(format!("{l}{r}")),
                        // The check lets no other value through
                        _ => Missing,
                    }
                )
            }
        }
    }
}

/// `x IN c` with a value of type JSON as `c`: PLK 1.9.0 has no `in_collection` overload for it, so it doesn't
/// iterate an SQL/JSON array.
#[derive(Debug)]
pub(crate) struct InJson;

impl JsonOperands for InJson {
    const OPERATOR: &'static str = "IN";
    fn refuses(typ: &PartiqlShape) -> bool {
        // The collection operand is the one with an expected type.
        !matches!(typ, PartiqlShape::Dynamic)
    }
}

/// The [`ArgChecker`] of `x IN c`. A NULL or MISSING `x` is passed on, as the result then depends on whether `c` is
/// empty. A `c` that is NULL or MISSING gives NULL. Any other `c` that is no collection is a type mismatch,
/// whatever `x` is: MISSING, or an error in strict mode.
#[derive(Debug)]
pub(crate) struct InArgChecker<const STRICT: bool>;

impl<const STRICT: bool> ArgChecker for InArgChecker<STRICT> {
    #[inline]
    fn arg_check<'a>(
        typ: &PartiqlShape,
        arg: Cow<'a, Value>,
    ) -> ArgCheckControlFlow<Value, Cow<'a, Value>> {
        match typ {
            // `x`: the collection operand is the one with an expected type.
            PartiqlShape::Dynamic => ArgCheckControlFlow::Continue(arg),
            _ => match arg.as_ref() {
                Missing => ArgCheckControlFlow::Propagate(Null),
                _ => DefaultArgChecker::<{ STRICT }, PropagateMissing<true>>::arg_check(typ, arg),
            },
        }
    }
}

/// `a || b` with a value of type JSON as either operand: PLK 1.9.0 has no `concat` overload for it.
#[derive(Debug)]
pub(crate) struct ConcatJson;

impl JsonOperands for ConcatJson {
    const OPERATOR: &'static str = "||";
    fn refuses(_: &PartiqlShape) -> bool {
        true
    }
}

#[derive(Debug)]
pub(crate) struct BetweenArgChecker<const STRICT: bool> {
    check: PhantomData<NullArgChecker>,
}

impl<const STRICT: bool> ArgChecker for BetweenArgChecker<STRICT> {
    #[inline]
    fn arg_check<'a>(
        typ: &PartiqlShape,
        arg: Cow<'a, Value>,
    ) -> ArgCheckControlFlow<Value, Cow<'a, Value>> {
        NullArgChecker::arg_check(typ, arg)
    }

    fn validate_args(args: Vec<Cow<'_, Value>>) -> Result<Vec<Cow<'_, Value>>, ArgValidateError> {
        // `x BETWEEN a AND b` compares `x` with `a` and with `b`. A pair with NULL or MISSING at the top is not
        // compared, as for `<`, and a compared pair that holds a value of type JSON is refused.
        let compared_json = |a: &Value, b: &Value| {
            a.is_present() && b.is_present() && (a.contains_json() || b.contains_json())
        };
        if args.len() == 3
            && (compared_json(&args[0], &args[1]) || compared_json(&args[0], &args[2]))
        {
            return Err(comparison_refusal());
        }
        if args.len() == 3
            && args[0].is_comparable_to(&args[1])
            && args[0].is_comparable_to(&args[2])
        {
            Ok(args)
        } else {
            Err(ArgValidateError {
                message: "data-type mismatch".to_string(),
                propagate: Value::Missing,
                refusal: None,
            })
        }
    }
}

/// Represents an evaluation `PartiQL` `BETWEEN` operator, e.g. `x BETWEEN 10 AND 20`.
#[derive(Debug, Default, Clone)]
pub(crate) struct EvalBetweenExpr {}

impl BindEvalExpr for EvalBetweenExpr {
    fn bind<const STRICT: bool>(
        self,
        args: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn EvalExpr>, BindError> {
        let types = [
            PartiqlShape::Dynamic,
            PartiqlShape::Dynamic,
            PartiqlShape::Dynamic,
        ];
        TernaryValueExpr::create_checked::<{ STRICT }, BetweenArgChecker<{ STRICT }>, _>(
            types,
            args,
            |value, from, to| value.gteq(from).and(&value.lteq(to)),
        )
    }
}

/// Represents an `EXISTS` function, e.g. `exists(`(1)`)`.
#[derive(Debug, Default, Clone)]
pub(crate) struct EvalFnExists {}

impl BindEvalExpr for EvalFnExists {
    fn bind<const STRICT: bool>(
        self,
        args: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn EvalExpr>, BindError> {
        // use DummyShapeBuilder, as we don't care about shape Ids for evaluation dispatch
        let mut bld = PartiqlNoIdShapeBuilder::default();
        let collections = [
            bld.new_array_of_dyn(),
            bld.new_bag_of_dyn(),
            bld.new_struct_of_dyn(),
        ]
        .into_any_of(&mut bld);
        UnaryValueExpr::create_typed::<{ STRICT }, _>([collections], args, |v| match v.category() {
            DatumCategoryRef::Tuple(tuple) => Value::from(!tuple.is_empty()),
            DatumCategoryRef::Sequence(seq) => Value::from(!seq.is_empty()),
            _ => Missing,
        })
    }
}

/// Represents an `ABS` function, e.g. `abs(-1)`.
#[derive(Debug, Default, Clone)]
pub(crate) struct EvalFnAbs {}

impl BindEvalExpr for EvalFnAbs {
    fn bind<const STRICT: bool>(
        self,
        args: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn EvalExpr>, BindError> {
        // use DummyShapeBuilder, as we don't care about shape Ids for evaluation dispatch
        let mut bld = PartiqlNoIdShapeBuilder::default();
        let nums = type_numeric!(&mut bld);
        UnaryValueExpr::create_typed::<{ STRICT }, _>([nums], args, |v| {
            match NullableOrd::lt(v, &Value::from(0)) {
                Null => Null,
                Missing => Missing,
                Value::Boolean(true) => -v,
                _ => v.clone(),
            }
        })
    }
}

/// Represents an `CARDINALITY` function, e.g. `cardinality([1,2,3])`.
#[derive(Debug, Default, Clone)]
pub(crate) struct EvalFnCardinality {}

impl BindEvalExpr for EvalFnCardinality {
    fn bind<const STRICT: bool>(
        self,
        args: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn EvalExpr>, BindError> {
        // use DummyShapeBuilder, as we don't care about shape Ids for evaluation dispatch
        let mut bld = PartiqlNoIdShapeBuilder::default();
        let collections = [
            bld.new_array_of_dyn(),
            bld.new_bag_of_dyn(),
            bld.new_struct_of_dyn(),
        ]
        .into_any_of(&mut bld);

        UnaryValueExpr::create_typed::<{ STRICT }, _>([collections], args, |v| match v.category() {
            DatumCategoryRef::Tuple(tuple) => Value::from(tuple.len()),
            DatumCategoryRef::Sequence(seq) => Value::from(seq.len()),
            _ => Missing,
        })
    }
}

/// `row IN rows`, whose right side is a SQL `SELECT` of several columns or of `*`: true if the
/// values of a row equal those of the left side one by one, else NULL if that is unknown for some
/// row, else false (SQL:2023 part 2, 8.4 SR 5 and 8.9 GR 2).
///
/// SQL refuses a left side with another number of values from their static types, which PartiQL
/// may not know. Such a row is not equal, as in PartiQL Kotlin.
#[derive(Debug, Default, Clone)]
pub(crate) struct EvalFnInRows {}

impl BindEvalExpr for EvalFnInRows {
    fn bind<const STRICT: bool>(
        self,
        args: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn EvalExpr>, BindError> {
        EvalExprWrapper::create_checked::<{ STRICT }, 2, InArgChecker<STRICT>>(
            BinaryValueExpr::default(),
            [PartiqlShape::Dynamic, PartiqlShape::Dynamic],
            args,
            |lhs, rows, ctx| {
                let Some(rows) = rows.sequence_iter() else {
                    return Null;
                };
                // The operands are decoded already, but not the values in them
                let one = [with_json(Cow::Borrowed(lhs))];
                let elements: Vec<_> = match lhs {
                    Value::List(elements) => elements.iter().map(lowered).map(with_json).collect(),
                    _ => vec![],
                };
                let mut found = Boolean(false);
                for row in rows {
                    let row = &*lowered(row);
                    let columns = match row {
                        Value::Tuple(tuple) => tuple.len(),
                        Value::List(list) => list.len(),
                        _ => continue,
                    };
                    let expected = if columns == 1 { &one[..] } else { &elements };
                    if columns == 0 || columns != expected.len() {
                        continue;
                    }
                    let equal = match row {
                        Value::Tuple(tuple) => row_equal(expected, tuple.values(), ctx),
                        _ => row_equal(expected, row.iter(), ctx),
                    };
                    match equal {
                        Boolean(true) | Missing => return equal,
                        Null => found = Null,
                        _ => {}
                    }
                }
                found
            },
        )
    }
}

/// `value`, with a variant decoded as the value it holds.
pub(crate) fn lowered(value: &Value) -> Cow<'_, Value> {
    value.lower().unwrap_or(Cow::Borrowed(value))
}

/// `value`, with whether it holds a value of type JSON.
fn with_json(value: Cow<'_, Value>) -> (Cow<'_, Value>, bool) {
    let json = value.contains_json();
    (value, json)
}

/// Whether the values of a row equal `expected` one by one: true, false, or NULL if that is
/// unknown. MISSING if a pair holds a value of type JSON, which no `=` compares. `expected` has
/// each value with whether it holds one.
fn row_equal<'a>(
    expected: &[(Cow<'_, Value>, bool)],
    row: impl Iterator<Item = &'a Value>,
    ctx: &dyn EvalContext,
) -> Value {
    let mut found = Boolean(true);
    for ((a, a_json), b) in expected.iter().zip(row.map(lowered)) {
        if a.is_absent() || b.is_absent() {
            found = Null;
        } else if *a_json || b.contains_json() {
            refuse_json(ctx, feature::COMPARISON);
            return Missing;
        } else if equal(a, &b) != Boolean(true) {
            return Boolean(false);
        }
    }
    found
}

/// Represents PartiQL's `COLL_TO_SCALAR` coercion (spec §9.1): a collection consisting of a
/// single tuple with a single attribute coerces to that attribute's value. An empty collection
/// coerces to `NULL`, as SQL:2023 part 2, 7.19 GR 3b says; the PartiQL spec says `MISSING`. Every
/// other input (multiple elements, an element that is not a single-attribute tuple, or a
/// non-collection) is `MISSING`, or an error in strict mode (SQL:2023 part 2, 7.19 GR 3a: a cardinality
/// violation).
#[derive(Debug, Default, Clone)]
pub(crate) struct EvalFnCollToScalar {}

impl BindEvalExpr for EvalFnCollToScalar {
    fn bind<const STRICT: bool>(
        self,
        args: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn EvalExpr>, BindError> {
        // `NullArgChecker` so NULL/MISSING reach the closure and coerce to MISSING rather than
        // propagating NULL.
        UnaryValueExpr::create_checked_with_ctx::<{ STRICT }, NullArgChecker, _>(
            [PartiqlShape::Dynamic; 1],
            args,
            |v, ctx| {
                let elem = match v {
                    Value::List(l) if l.is_empty() => return Null,
                    Value::Bag(b) if b.is_empty() => return Null,
                    Value::List(l) if l.len() == 1 => l.get(0),
                    Value::Bag(b) if b.len() == 1 => b.iter().next(),
                    _ => None,
                };
                if let Some(Value::Tuple(t)) = elem {
                    if t.len() == 1 {
                        return t.values().next().cloned().unwrap_or(Missing);
                    }
                }
                // One error is enough to fail the query, however many rows it has
                if STRICT && !ctx.has_errors() {
                    ctx.add_error(EvaluationError::IllegalState(
                        "a scalar subquery gives more than one row, or a row that is not one value"
                            .into(),
                    ));
                }
                Missing
            },
        )
    }
}
