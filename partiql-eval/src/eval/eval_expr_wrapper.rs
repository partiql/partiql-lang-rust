use crate::error::EvaluationError;
use partiql_json::{feature, JsonError};

use crate::eval::expr::{value_type_name, BindError, EvalExpr};
use crate::eval::EvalContext;
use itertools::Itertools;

use partiql_types::{PartiqlShape, Static, StaticCategory, TYPE_DYNAMIC};
use partiql_value::Value;
use partiql_value::Value::{Missing, Null};

use std::borrow::{Borrow, Cow};
use std::fmt::{Debug, Formatter};

use std::marker::PhantomData;

use partiql_value::datum::{
    DatumCategory, DatumCategoryRef, DatumLower, DatumValueRef, RefTupleView,
};
use std::ops::ControlFlow;

/// A Trait that represents the ability to match an expected 'type' judgement against a provided value.
trait TypeSatisfier {
    /// Returns true if the provided [`Value`] satisfies this type expectation.
    fn satisfies(&self, value: &Value) -> bool;
}

/// Type subsumbtion for  [`Static`]
impl TypeSatisfier for Static {
    fn satisfies(&self, value: &Value) -> bool {
        use partiql_value::datum::RefSequenceView;
        match (self.category(), value.category()) {
            (_, DatumCategoryRef::Null) => true,
            (_, DatumCategoryRef::Missing) => true,
            (StaticCategory::Scalar(ty), DatumCategoryRef::Scalar(scalar)) => match scalar {
                DatumValueRef::Value(scalar) => {
                    matches!(
                        (ty, scalar),
                        (
                            Static::Int
                                | Static::Int8
                                | Static::Int16
                                | Static::Int32
                                | Static::Int64,
                            Value::Integer(_),
                        ) | (Static::Bool, Value::Boolean(_))
                            | (Static::Decimal | Static::DecimalP(_, _), Value::Decimal(_))
                            | (Static::Float32 | Static::Float64, Value::Real(_))
                            | (
                                Static::String | Static::StringFixed(_) | Static::StringVarying(_),
                                Value::String(_),
                            )
                            | (Static::DateTime, Value::DateTime(_))
                    )
                }
                // An Ion value inside a collection, as the value it holds
                DatumValueRef::Dynamic(ion) => ion.lower().is_ok_and(|v| self.satisfies(&v)),
                _ => false,
            },
            (StaticCategory::Sequence(shape), DatumCategoryRef::Sequence(seq)) => match shape {
                PartiqlShape::Dynamic | PartiqlShape::Undefined => true,
                shape => seq.into_iter().all(|v| shape.satisfies(&v)),
            },
            (StaticCategory::Tuple(), DatumCategoryRef::Tuple(_)) => {
                true // TODO when Static typing knows how to type a tuple
            }
            (StaticCategory::Graph(), DatumCategoryRef::Graph(_)) => {
                true // TODO when Static typing knows how to type a graph
            }
            (StaticCategory::Json(), DatumCategoryRef::Json(_)) => true,
            _ => false,
        }
    }
}

/// Type subsumbtion for  [`PartiqlShape`]
impl TypeSatisfier for PartiqlShape {
    fn satisfies(&self, value: &Value) -> bool {
        match (self, value) {
            (_, Value::Null) => true,
            (_, Value::Missing) => true,
            (PartiqlShape::Dynamic, _) => true,
            (PartiqlShape::AnyOf(anyof), val) => anyof.types().any(|typ| typ.satisfies(val)),
            (PartiqlShape::Static(s), val) => s.ty().satisfies(val),
            _ => false,
        }
    }
}

/// Convert a `Vec<Box<dyn EvalExpr>>` into a `[Box<dyn EvalExpr>; N]` or error on length mismatch
pub(crate) fn unwrap_args<const N: usize>(
    args: Vec<Box<dyn EvalExpr>>,
) -> Result<[Box<dyn EvalExpr>; N], BindError> {
    args.try_into()
        .map_err(|args: Vec<_>| BindError::ArgNumMismatch {
            expected: vec![N],
            found: args.len(),
        })
}

/// An expression that is evaluated over `N` input arguments
pub(crate) trait ExecuteEvalExpr<const N: usize>: Debug {
    /// Evaluate the expression
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        args: [Cow<'a, Value>; N],
        ctx: &'c dyn EvalContext,
    ) -> Cow<'a, Value>
    where
        'c: 'a;
}

/// Used to tell argument checking whether it should exit early or go on as usual.
///
/// Analogous to [`ControlFlow`], but with additional states to handle strict error reporting and
/// `NULL`/`MISSING` propagation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ArgCheckControlFlow<B, C, R = B> {
    /// Continue checking args; This arg is a `C`
    Continue(C),
    /// Immediately short-circuit return a `B`
    ShortCircuit(B),
    /// Immediately Error in strict mode or short-circuit return a `B` in permissive mode. The name is that of
    /// the type found, for the error.
    ErrorOrShortCircuit(B, &'static str),
    /// Continue checking args, but propagate a `R` rather than executing the function
    Propagate(R),
    /// Immediately give MISSING, and record the error in strict mode, or in both modes when it is fatal. For an
    /// operator PLK 1.9.0 has no overload for on a value of type JSON.
    Refuse(JsonError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ArgValidateError {
    pub(crate) message: String,
    pub(crate) propagate: Value,
    /// A refusal that is recorded in both modes when fatal, in place of `message`.
    pub(crate) refusal: Option<JsonError>,
}

/// A type which performs argument checking during evaluation.
pub(crate) trait ArgChecker: Debug {
    /// Check an argument against an expected type.
    fn arg_check<'a>(
        typ: &PartiqlShape,
        arg: Cow<'a, Value>,
    ) -> ArgCheckControlFlow<Value, Cow<'a, Value>>;

    /// Validate all arguments.
    fn validate_args(args: Vec<Cow<'_, Value>>) -> Result<Vec<Cow<'_, Value>>, ArgValidateError> {
        Ok(args)
    }
}

/// How to handle argument mismatch and `MISSING` propagation
pub(crate) trait ArgShortCircuit: Debug {
    /// Whether a mismatch is an error in `STRICT` mode
    fn is_strict_error() -> bool;
    /// What to propagate on mismatch/`MISSING`
    fn propagate() -> Value;
}

/// Propagate `MISSING` on argument check failure
///
/// `[IS_ERR]` determines whether `[is_strict_error]` returns true.
#[derive(Debug)]
pub(crate) struct PropagateMissing<const IS_ERR: bool> {}
impl<const IS_ERR: bool> ArgShortCircuit for PropagateMissing<IS_ERR> {
    fn is_strict_error() -> bool {
        IS_ERR
    }

    #[inline]
    fn propagate() -> Value {
        Missing
    }
}

/// Propagate `NULL` on argument check failure
///
/// `IS_ERR` determines whether `is_strict_error` returns true.
#[derive(Debug)]
pub(crate) struct PropagateNull<const IS_ERR: bool> {}
impl<const IS_ERR: bool> ArgShortCircuit for PropagateNull<IS_ERR> {
    fn is_strict_error() -> bool {
        IS_ERR
    }

    #[inline]
    fn propagate() -> Value {
        Null
    }
}

/// An [`ArgChecker`] that performs checking appropriate for the majority of expressions and
/// functions.
///
/// Specifically:
/// - `MISSING` input arguments propagate according to the [`OnMissing`] generic parameter
/// - `NULL` input arguments propagate `NULL` to expression output
/// - Upon argument mismatch:
///   - In `STRICT` mode: an error according to the [`OnMissing`] generic parameter
///   - In `PERMISSIVE` mode: a short-circuit return according to the [`OnMissing`] generic parameter
#[derive(Debug)]
pub(crate) struct DefaultArgChecker<const STRICT: bool, OnMissing: ArgShortCircuit> {
    marker: PhantomData<OnMissing>,
}

impl<const STRICT: bool, OnMissing: ArgShortCircuit> ArgChecker
    for DefaultArgChecker<STRICT, OnMissing>
{
    fn arg_check<'a>(
        typ: &PartiqlShape,
        arg: Cow<'a, Value>,
    ) -> ArgCheckControlFlow<Value, Cow<'a, Value>> {
        let err = |found: &Value| {
            if OnMissing::is_strict_error() {
                ArgCheckControlFlow::ErrorOrShortCircuit(
                    OnMissing::propagate(),
                    value_type_name(found),
                )
            } else {
                ArgCheckControlFlow::ShortCircuit(OnMissing::propagate())
            }
        };

        match arg.borrow() {
            Missing => ArgCheckControlFlow::Propagate(OnMissing::propagate()),
            Null => ArgCheckControlFlow::Propagate(Null),
            val => {
                if typ.satisfies(val) {
                    ArgCheckControlFlow::Continue(arg)
                } else {
                    err(val)
                }
            }
        }
    }
}

/// Which operands of an operator PLK 1.9.0 has no overload for on a value of type JSON, for
/// [`JsonRefusingArgChecker`].
pub(crate) trait JsonOperands: Debug {
    /// The operator as written, such as `||`.
    const OPERATOR: &'static str;
    /// Whether an operand of the expected type `typ` may not be a value of type JSON.
    fn refuses(typ: &PartiqlShape) -> bool;
}

/// An [`ArgChecker`] that gives FUNCTION_TYPE_MISMATCH for a value of type JSON where `J` says so, before any NULL
/// or MISSING rule, as PLK 1.9.0's dispatch does: `NULL || JSON('1')` is MISSING. Any other argument goes to
/// `Inner`.
#[derive(Debug)]
pub(crate) struct JsonRefusingArgChecker<Inner: ArgChecker, J: JsonOperands> {
    marker: PhantomData<(Inner, J)>,
}

impl<Inner: ArgChecker, J: JsonOperands> ArgChecker for JsonRefusingArgChecker<Inner, J> {
    fn arg_check<'a>(
        typ: &PartiqlShape,
        arg: Cow<'a, Value>,
    ) -> ArgCheckControlFlow<Value, Cow<'a, Value>> {
        if matches!(arg.as_ref(), Value::Json(_)) && J::refuses(typ) {
            return ArgCheckControlFlow::Refuse(JsonError::operator_type_mismatch(J::OPERATOR));
        }
        Inner::arg_check(typ, arg)
    }

    fn validate_args(args: Vec<Cow<'_, Value>>) -> Result<Vec<Cow<'_, Value>>, ArgValidateError> {
        Inner::validate_args(args)
    }
}

/// An [`ArgChecker`] for a comparison: after the NULL and MISSING rules of `Inner`, an argument that holds a value
/// of type JSON at any depth refuses the comparison, a fatal FEATURE_NOT_SUPPORTED. RFC 0107 doesn't specify how
/// JSON compares, with JSON or with any other type. The check comes before `Inner`'s own validation, so `<` on JSON
/// is refused, not a type mismatch.
#[derive(Debug)]
pub(crate) struct JsonComparisonArgChecker<Inner: ArgChecker> {
    marker: PhantomData<Inner>,
}

impl<Inner: ArgChecker> ArgChecker for JsonComparisonArgChecker<Inner> {
    fn arg_check<'a>(
        typ: &PartiqlShape,
        arg: Cow<'a, Value>,
    ) -> ArgCheckControlFlow<Value, Cow<'a, Value>> {
        Inner::arg_check(typ, arg)
    }

    fn validate_args(args: Vec<Cow<'_, Value>>) -> Result<Vec<Cow<'_, Value>>, ArgValidateError> {
        if args.iter().any(|arg| arg.contains_json()) {
            return Err(comparison_refusal());
        }
        Inner::validate_args(args)
    }
}

/// The refusal of a comparison that reaches a value of type JSON.
pub(crate) fn comparison_refusal() -> ArgValidateError {
    ArgValidateError {
        message: String::new(),
        propagate: Value::Missing,
        refusal: Some(JsonError::not_supported(feature::COMPARISON)),
    }
}

/// An [`ArgChecker`] that performs no checking.
#[derive(Debug)]
pub(crate) struct NullArgChecker {}

impl ArgChecker for NullArgChecker {
    fn arg_check<'a>(
        _typ: &PartiqlShape,
        arg: Cow<'a, Value>,
    ) -> ArgCheckControlFlow<Value, Cow<'a, Value>> {
        ArgCheckControlFlow::Continue(arg)
    }
}

/// An [`EvalExpr`] which checks its `N` input arguments using `ArgC` and then delegates to an
/// [`ExecuteEvalExpr`].
///
/// Bridges between [`EvalExpr`] and [`ExecuteEvalExpr`]
///
///
pub(crate) struct ArgCheckEvalExpr<
    const STRICT: bool,
    const N: usize,
    E: ExecuteEvalExpr<N>,
    ArgC: ArgChecker,
> {
    /// The expected type of expression's positional arguments
    pub(crate) types: [PartiqlShape; N],
    /// The expression's positional arguments
    pub(crate) args: [Box<dyn EvalExpr>; N],
    /// the expression
    pub(crate) expr: E,
    pub(crate) arg_check: PhantomData<ArgC>,
}

impl<const STRICT: bool, const N: usize, E: ExecuteEvalExpr<N>, ArgC: ArgChecker> Debug
    for ArgCheckEvalExpr<STRICT, N, E, ArgC>
{
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.expr.fmt(f)?;
        write!(f, "(")?;
        let mut sep = "";
        for arg in &self.args {
            write!(f, "{sep}")?;
            arg.fmt(f)?;
            sep = ", ";
        }
        write!(f, ")")?;
        Ok(())
    }
}

impl<const STRICT: bool, const N: usize, E: ExecuteEvalExpr<N>, ArgC: ArgChecker>
    ArgCheckEvalExpr<STRICT, N, E, ArgC>
{
    pub fn new(types: [PartiqlShape; N], args: [Box<dyn EvalExpr>; N], expr: E) -> Self {
        Self {
            types,
            args,
            expr,
            arg_check: PhantomData {},
        }
    }

    /// Evaluates the expression. `first` is the value of the first argument when it is already
    /// known.
    #[inline]
    fn evaluate_from<'a, 'c>(
        &'a self,
        first: Option<Cow<'a, Value>>,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'a, Value>
    where
        'c: 'a,
    {
        if STRICT && (ctx.has_errors()) {
            return Cow::Owned(Missing);
        }
        let args = self.evaluate_args(first, bindings, ctx);
        // An operand that failed is not an unknown: `<error> OR TRUE` must not keep a row
        if STRICT && ctx.has_errors() {
            return Cow::Owned(Missing);
        }
        match args {
            ControlFlow::Continue(args) => self.expr.evaluate(args, ctx),
            ControlFlow::Break(short_circuit) => Cow::Owned(short_circuit),
        }
    }

    /// Evaluate the input argument expressions in [`self.args`] in the environment, type check them,
    /// and convert them into an array of `N` `Cow<'_, Value>`s.
    ///
    /// If type-checking fails, the appropriate failure case of [`ArgCheckControlFlow`] is returned,
    /// else [`ArgCheckControlFlow::Continue`] is returned containing the `N` values.
    ///
    /// `first` is the value of the first argument when it is already known.
    pub fn evaluate_args<'a, 'c>(
        &'a self,
        first: Option<Cow<'a, Value>>,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> ControlFlow<Value, [Cow<'a, Value>; N]>
    where
        'c: 'a,
    {
        let err_arg_count_mismatch = |args: Vec<_>| {
            if STRICT {
                ctx.add_error(EvaluationError::IllegalState(format!(
                    "# of evaluated arguments ({}) does not match expectation {}",
                    args.len(),
                    N
                )));
            }
            ControlFlow::Break(Missing)
        };

        match evaluate_and_validate_args::<{ STRICT }, ArgC, _>(
            &self.args,
            first,
            |n| &self.types[n],
            bindings,
            ctx,
        ) {
            ControlFlow::Continue(result) => match result.try_into() {
                Ok(a) => ControlFlow::Continue(a),
                Err(args) => err_arg_count_mismatch(args),
            },
            ControlFlow::Break(v) => ControlFlow::Break(v),
        }
    }
}

pub(crate) fn evaluate_and_validate_args<
    'a,
    'c,
    't,
    const STRICT: bool,
    ArgC: ArgChecker,
    F: Fn(usize) -> &'t PartiqlShape,
>(
    args: &'a [Box<dyn EvalExpr>],
    mut first: Option<Cow<'a, Value>>,
    types: F,
    bindings: &'a dyn RefTupleView<'a, Value>,
    ctx: &'c dyn EvalContext,
) -> ControlFlow<Value, Vec<Cow<'a, Value>>>
where
    'c: 'a,
{
    let mut result = Vec::with_capacity(args.len());

    let mut propagate = None;

    // Only the argument itself is evaluated here, as this recurses for each level of an
    // expression: what checking it needs is then not on the stack once per level.
    for (idx, arg) in args.iter().enumerate() {
        let arg = match first.take() {
            Some(first) => first,
            None => arg.evaluate(bindings, ctx),
        };
        let checked =
            check_arg::<{ STRICT }, ArgC, _>(arg, idx, args.len(), &types, &mut propagate, ctx);
        match checked {
            ControlFlow::Continue(Some(arg)) => result.push(arg),
            ControlFlow::Continue(None) => {}
            ControlFlow::Break(v) => return ControlFlow::Break(v),
        }
    }

    if let Some(v) = propagate {
        // If `propagate` is a `Some`, then argument type checking failed, propagate the value
        ControlFlow::Break(v)
    } else {
        // If `propagate` is `None`, then return result
        match ArgC::validate_args(result) {
            Ok(result) => ControlFlow::Continue(result),
            Err(err) => ControlFlow::Break(report_invalid_args::<{ STRICT }>(err, ctx)),
        }
    }
}

/// Checks the value of the argument `idx` of `count`. Gives it when it is to be used, and sets
/// `propagate` when the operator gives that value instead of running.
#[inline]
fn check_arg<'a, 't, const STRICT: bool, ArgC: ArgChecker, F: Fn(usize) -> &'t PartiqlShape>(
    arg: Cow<'a, Value>,
    idx: usize,
    count: usize,
    types: &F,
    propagate: &mut Option<Value>,
    ctx: &dyn EvalContext,
) -> ControlFlow<Value, Option<Cow<'a, Value>>> {
    let arg = match arg {
        Cow::Borrowed(arg) => arg.lower(),
        Cow::Owned(arg) => arg.into_lower().map(Cow::Owned),
    };
    let arg = match arg {
        Ok(arg) => arg,
        Err(e) => {
            // As a CAST of an Ion value that cannot be read reports it.
            ctx.add_error(EvaluationError::IllegalState(format!(
                "the Ion literal cannot be read: {e}"
            )));
            return ControlFlow::Break(Missing);
        }
    };
    match ArgC::arg_check(types(idx), arg) {
        ArgCheckControlFlow::Continue(v) => {
            if propagate.is_none() {
                return ControlFlow::Continue(Some(v));
            }
        }
        ArgCheckControlFlow::Propagate(v) => {
            *propagate = match propagate.take() {
                None => Some(v),
                Some(prev) => match (prev, v) {
                    (Null, Missing) => Missing,
                    (Missing, _) => Missing,
                    (Null, _) => Null,
                    (_, new) => new,
                }
                .into(),
            };
        }
        ArgCheckControlFlow::ShortCircuit(v) => return ControlFlow::Break(v),
        ArgCheckControlFlow::Refuse(e) => {
            if STRICT || e.is_fatal() {
                ctx.add_error(EvaluationError::Json(e));
            }
            return ControlFlow::Break(Missing);
        }
        ArgCheckControlFlow::ErrorOrShortCircuit(v, found) => {
            if STRICT {
                let msg = mismatch_message(idx, count, types, found);
                ctx.add_error(EvaluationError::IllegalState(msg));
            }
            return ControlFlow::Break(v);
        }
    }
    ControlFlow::Continue(None)
}

/// The error of the argument `idx` of `count`, which is a `found`, not the type expected.
#[cold]
fn mismatch_message<'t>(
    idx: usize,
    count: usize,
    types: impl Fn(usize) -> &'t PartiqlShape,
    found: &str,
) -> String {
    let signature = (0..count).map(types).map(|typ| format!("{typ}")).join(",");
    let before = (0..idx).map(|_| "_");
    let after = (idx + 1..count).map(|_| "_");
    let arg_pattern = before.chain(std::iter::once(found)).chain(after).join(",");
    format!("expected `({signature})`, found `({arg_pattern})`")
}

/// Records the error of arguments that are not valid together, and returns what the operator is.
#[cold]
fn report_invalid_args<const STRICT: bool>(err: ArgValidateError, ctx: &dyn EvalContext) -> Value {
    match err.refusal {
        // One fatal error stops the query after the operator, so a refusal on every row of a large
        // input records only the first
        Some(e) if e.is_fatal() => {
            if !ctx.has_fatal_error() {
                ctx.add_error(EvaluationError::Json(e));
            }
        }
        Some(e) if STRICT => ctx.add_error(EvaluationError::Json(e)),
        Some(_) => {}
        None if STRICT => ctx.add_error(EvaluationError::IllegalState(format!(
            "Arguments failed validation: {}",
            err.message
        ))),
        None => {}
    }
    err.propagate
}

impl<const STRICT: bool, const N: usize, E: ExecuteEvalExpr<N>, ArgC: ArgChecker> EvalExpr
    for ArgCheckEvalExpr<STRICT, N, E, ArgC>
{
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        self.evaluate_from(None, bindings, ctx)
    }

    fn evaluate_with_first<'a, 'c>(
        &'a self,
        first: Cow<'a, Value>,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'a, Value>
    where
        'c: 'a,
    {
        self.evaluate_from(Some(first), bindings, ctx)
    }
}

/// Wraps an `Fn` for use as an [`ExecuteEvalExpr`] executed by an [`ArgCheckEvalExpr`].
pub(crate) struct EvalExprWrapper<E, F> {
    pub ident: E,
    pub f: F,
}

impl<E, F> Debug for EvalExprWrapper<E, F>
where
    E: Debug,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.ident.fmt(f)
    }
}

impl<E: 'static, F: 'static> EvalExprWrapper<E, F> {
    #[inline]
    pub(crate) fn create_checked<const STRICT: bool, const N: usize, ArgC: 'static + ArgChecker>(
        ident: E,
        types: [PartiqlShape; N],
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        EvalExprWrapper<E, F>: ExecuteEvalExpr<N>,
    {
        let args = unwrap_args(args)?;
        let expr = Self { ident, f };
        let expr = ArgCheckEvalExpr::<STRICT, N, _, ArgC>::new(types, args, expr);
        Ok(Box::new(expr))
    }

    #[inline]
    pub(crate) fn create_checked_with_ctx<
        const STRICT: bool,
        const N: usize,
        ArgC: 'static + ArgChecker,
    >(
        ident: E,
        types: [PartiqlShape; N],
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        EvalExprWrapper<E, F>: ExecuteEvalExpr<N>,
    {
        let args = unwrap_args(args)?;
        let expr = Self { ident, f };
        let expr = ArgCheckEvalExpr::<STRICT, N, _, ArgC>::new(types, args, expr);
        Ok(Box::new(expr))
    }
}

/// An [`ExecuteEvalExpr`] over a single [`Value`] argument
#[derive(Debug, Default, Copy, Clone)]
pub(crate) struct UnaryValueExpr {}

impl<F> ExecuteEvalExpr<1> for EvalExprWrapper<UnaryValueExpr, F>
where
    F: Fn(&Value, &dyn EvalContext) -> Value,
{
    #[inline]
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        args: [Cow<'a, Value>; 1],
        ctx: &'c dyn EvalContext,
    ) -> Cow<'a, Value>
    where
        'c: 'a,
    {
        let [arg] = args;
        Cow::Owned((self.f)(arg.borrow(), ctx))
    }
}

impl UnaryValueExpr {
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn create_with_any<const STRICT: bool, F>(
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        F: 'static + Fn(&Value) -> Value,
    {
        Self::create_typed::<STRICT, F>([PartiqlShape::Dynamic; 1], args, f)
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn create_typed<const STRICT: bool, F>(
        types: [PartiqlShape; 1],
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        F: 'static + Fn(&Value) -> Value,
    {
        Self::create_typed_with_ctx::<{ STRICT }, _>(types, args, move |val, _| f(val))
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn create_typed_with_ctx<const STRICT: bool, F>(
        types: [PartiqlShape; 1],
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        F: 'static + Fn(&Value, &dyn EvalContext) -> Value,
    {
        type Check<const STRICT: bool> = DefaultArgChecker<STRICT, PropagateMissing<true>>;
        Self::create_checked_with_ctx::<{ STRICT }, Check<STRICT>, F>(types, args, f)
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn create_checked<const STRICT: bool, ArgC, F>(
        types: [PartiqlShape; 1],
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        F: 'static + Fn(&Value) -> Value,
        ArgC: 'static + ArgChecker,
    {
        Self::create_checked_with_ctx::<{ STRICT }, ArgC, _>(types, args, move |val, _| f(val))
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn create_checked_with_ctx<const STRICT: bool, ArgC, F>(
        types: [PartiqlShape; 1],
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        F: 'static + Fn(&Value, &dyn EvalContext) -> Value,
        ArgC: 'static + ArgChecker,
    {
        EvalExprWrapper::create_checked_with_ctx::<{ STRICT }, 1, ArgC>(
            Self::default(),
            types,
            args,
            f,
        )
    }
}

/// An [`ExecuteEvalExpr`] over a pair of [`Value`] arguments
#[derive(Debug, Default, Copy, Clone)]
pub(crate) struct BinaryValueExpr {}

impl<F> ExecuteEvalExpr<2> for EvalExprWrapper<BinaryValueExpr, F>
where
    F: Fn(&Value, &Value, &dyn EvalContext) -> Value,
{
    #[inline]
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        args: [Cow<'a, Value>; 2],
        ctx: &'c dyn EvalContext,
    ) -> Cow<'a, Value>
    where
        'c: 'a,
    {
        let [arg1, arg2] = args;
        Cow::Owned((self.f)(arg1.borrow(), arg2.borrow(), ctx))
    }
}

impl BinaryValueExpr {
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn create_with_any<const STRICT: bool, F>(
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        F: 'static + Fn(&Value, &Value) -> Value,
    {
        Self::create_typed::<STRICT, F>([TYPE_DYNAMIC; 2], args, f)
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn create_typed<const STRICT: bool, F>(
        types: [PartiqlShape; 2],
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        F: 'static + Fn(&Value, &Value) -> Value,
    {
        type Check<const STRICT: bool> = DefaultArgChecker<STRICT, PropagateMissing<true>>;
        Self::create_checked::<{ STRICT }, Check<STRICT>, F>(types, args, f)
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn create_checked<const STRICT: bool, ArgC, F>(
        types: [PartiqlShape; 2],
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        F: 'static + Fn(&Value, &Value) -> Value,
        ArgC: 'static + ArgChecker,
    {
        EvalExprWrapper::create_checked::<{ STRICT }, 2, ArgC>(
            Self::default(),
            types,
            args,
            move |v1, v2, _| f(v1, v2),
        )
    }
}

/// An [`ExecuteEvalExpr`] over a trio of [`Value`] arguments
#[derive(Debug, Default, Copy, Clone)]
pub(crate) struct TernaryValueExpr {}

impl<F> ExecuteEvalExpr<3> for EvalExprWrapper<TernaryValueExpr, F>
where
    F: Fn(&Value, &Value, &Value, &dyn EvalContext) -> Value,
{
    #[inline]
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        args: [Cow<'a, Value>; 3],
        ctx: &'c dyn EvalContext,
    ) -> Cow<'a, Value>
    where
        'c: 'a,
    {
        let [arg1, arg2, arg3] = args;
        Cow::Owned((self.f)(arg1.borrow(), arg2.borrow(), arg3.borrow(), ctx))
    }
}

impl TernaryValueExpr {
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn create_with_any<const STRICT: bool, F>(
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        F: 'static + Fn(&Value, &Value, &Value) -> Value,
    {
        Self::create_typed::<STRICT, F>([TYPE_DYNAMIC; 3], args, f)
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn create_typed<const STRICT: bool, F>(
        types: [PartiqlShape; 3],
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        F: 'static + Fn(&Value, &Value, &Value) -> Value,
    {
        type Check<const STRICT: bool> = DefaultArgChecker<STRICT, PropagateMissing<true>>;
        Self::create_checked::<{ STRICT }, Check<STRICT>, F>(types, args, f)
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn create_checked<const STRICT: bool, ArgC, F>(
        types: [PartiqlShape; 3],
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        F: 'static + Fn(&Value, &Value, &Value) -> Value,
        ArgC: 'static + ArgChecker,
    {
        EvalExprWrapper::create_checked::<{ STRICT }, 3, ArgC>(
            Self::default(),
            types,
            args,
            move |v1, v2, v3, _| f(v1, v2, v3),
        )
    }
}

/// An [`ExecuteEvalExpr`] over a quartet of [`Value`] arguments
#[derive(Debug, Default, Copy, Clone)]
pub(crate) struct QuaternaryValueExpr {}

impl<F> ExecuteEvalExpr<4> for EvalExprWrapper<QuaternaryValueExpr, F>
where
    F: Fn(&Value, &Value, &Value, &Value, &dyn EvalContext) -> Value,
{
    #[inline]
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        args: [Cow<'a, Value>; 4],
        ctx: &'c dyn EvalContext,
    ) -> Cow<'a, Value>
    where
        'c: 'a,
    {
        let [arg1, arg2, arg3, arg4] = args;
        Cow::Owned((self.f)(
            arg1.borrow(),
            arg2.borrow(),
            arg3.borrow(),
            arg4.borrow(),
            ctx,
        ))
    }
}

impl QuaternaryValueExpr {
    #[allow(dead_code)]
    #[inline]
    pub(crate) fn create_with_any<const STRICT: bool, F>(
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        F: 'static + Fn(&Value, &Value, &Value, &Value) -> Value,
    {
        Self::create_typed::<STRICT, F>([TYPE_DYNAMIC; 4], args, f)
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn create_typed<const STRICT: bool, F>(
        types: [PartiqlShape; 4],
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        F: 'static + Fn(&Value, &Value, &Value, &Value) -> Value,
    {
        type Check<const STRICT: bool> = DefaultArgChecker<STRICT, PropagateMissing<true>>;
        Self::create_checked::<{ STRICT }, Check<STRICT>, F>(types, args, f)
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn create_checked<const STRICT: bool, ArgC, F>(
        types: [PartiqlShape; 4],
        args: Vec<Box<dyn EvalExpr>>,
        f: F,
    ) -> Result<Box<dyn EvalExpr>, BindError>
    where
        F: 'static + Fn(&Value, &Value, &Value, &Value) -> Value,
        ArgC: 'static + ArgChecker,
    {
        EvalExprWrapper::create_checked::<{ STRICT }, 4, ArgC>(
            Self::default(),
            types,
            args,
            move |v1, v2, v3, v4, _| f(v1, v2, v3, v4),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{TypeSatisfier, UnaryValueExpr};
    use crate::env::basic::MapBindings;
    use crate::error::EvaluationError;
    use crate::eval::expr::{BindEvalExpr, EvalExpr, EvalLitExpr, EvalOpBinary};
    use crate::eval::{BasicContext, EvalContext};
    use partiql_catalog::context::SystemContext;
    use partiql_types::{ArrayType, PartiqlShape, Static, StructType, VariantType};
    use partiql_value::datum::{DatumTupleRef, RefTupleView};
    use partiql_value::json::JsonBuilder;
    use partiql_value::Value;
    use partiql_value::{DateTime, Tuple};
    use std::borrow::Cow;

    fn json_value() -> Value {
        let mut b = JsonBuilder::new();
        b.begin_object().unwrap();
        b.key("a").unwrap();
        b.int(1).unwrap();
        b.end().unwrap();
        Value::from(b.finish().unwrap())
    }

    /// A `JSON` parameter accepts a value of type JSON and the absent values, and nothing else.
    #[test]
    fn json_parameter_accepts_only_a_value_of_type_json() {
        let json = Static::Json;
        assert!(json.satisfies(&json_value()));
        assert!(json.satisfies(&Value::Null));
        assert!(json.satisfies(&Value::Missing));
        assert!(!json.satisfies(&Value::from("{\"a\": 1}")));
        assert!(!json.satisfies(&Value::from(1)));
        assert!(PartiqlShape::of(Static::Json).satisfies(&json_value()));
    }

    /// No other static type accepts a value of type JSON, not even a string or a struct.
    /// `VARIANT` refuses it too, as it refuses every value that is not a variant. The plan
    /// validator in `partiql-ir` is looser: a `VARIANT` literal there may hold any value.
    #[test]
    fn other_types_refuse_a_value_of_type_json() {
        for ty in [
            Static::String,
            Static::Int32,
            Static::Struct(StructType::new_any()),
            Static::Array(ArrayType::new_any()),
            Static::Variant(VariantType::new("json")),
        ] {
            assert!(!ty.satisfies(&json_value()), "{ty}");
        }
    }

    /// Records an error, and gives TRUE.
    #[derive(Debug)]
    struct Fails;

    impl EvalExpr for Fails {
        fn evaluate<'a, 'c, 'o>(
            &'a self,
            _bindings: &'a dyn RefTupleView<'a, Value>,
            ctx: &'c dyn EvalContext,
        ) -> Cow<'o, Value>
        where
            'c: 'a,
            'a: 'o,
        {
            ctx.add_error(EvaluationError::IllegalState("fails".into()));
            Cow::Owned(Value::Boolean(true))
        }
    }

    /// In strict mode an operator whose operand failed is MISSING, not a result made from what the
    /// operand gave.
    #[test]
    fn strict_mode_does_not_apply_an_operator_to_an_operand_that_failed() {
        let same = |v: &Value| v.clone();
        let args = || vec![Box::new(Fails) as Box<dyn EvalExpr>];
        let strict = UnaryValueExpr::create_with_any::<true, _>(args(), same).unwrap();
        let permissive = UnaryValueExpr::create_with_any::<false, _>(args(), same).unwrap();
        for (expr, expected) in [(strict, Value::Missing), (permissive, Value::Boolean(true))] {
            let sys = SystemContext {
                now: DateTime::from_system_now_utc(),
            };
            let ctx = BasicContext::new(MapBindings::default(), sys);
            let row = Tuple::new();
            assert_eq!(
                expr.evaluate(&DatumTupleRef::Tuple(&row), &ctx)
                    .into_owned(),
                expected
            );
            assert_eq!(ctx.errors().len(), 1);
        }
    }

    #[test]
    fn a_strict_mismatch_names_the_type_it_found() {
        let lit = |v: Value| Box::new(EvalLitExpr::new(v)) as Box<dyn EvalExpr>;
        // `And` checks its arguments with `LogicalArgChecker`, and `Add` with `DefaultArgChecker`
        for (op, args, found) in [
            (
                EvalOpBinary::And { skip: false },
                [Value::Boolean(false), Value::from("secret")],
                "(_,STRING)",
            ),
            (
                EvalOpBinary::Add,
                [Value::from("secret"), Value::from(1)],
                "(STRING,_)",
            ),
        ] {
            let expr = op.bind::<true>(args.map(lit).into()).unwrap();
            let sys = SystemContext {
                now: DateTime::from_system_now_utc(),
            };
            let ctx = BasicContext::new(MapBindings::default(), sys);
            let row = Tuple::new();
            expr.evaluate(&DatumTupleRef::Tuple(&row), &ctx);
            let errors = ctx.errors();
            assert_eq!(errors.len(), 1);
            let message = errors[0].to_string();
            assert!(message.ends_with(&format!("found `{found}`")), "{message}");
            assert!(!message.contains("secret"), "{message}");
        }
    }
}
