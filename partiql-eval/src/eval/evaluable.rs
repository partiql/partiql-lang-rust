use crate::error::EvaluationError;
use crate::eval::duplicates::{distinct, without_missing, Row};
use crate::eval::expr::{
    attribute_name, json_array_elements, refuse_json, value_type_name, CountRows, EvalExpr,
    RowCount,
};
use crate::eval::{EvalContext, EvalPlan, SubqueryContext};
use itertools::Itertools;
use partiql_json::{feature, JsonError};
use partiql_logical::GroupAsName;
use partiql_value::Value::{Boolean, Missing, Null};
use partiql_value::{
    bag, list, tuple, Bag, BindingsName, List, NullSortedValue, Tuple, Value, ValueIntoIterator,
};
use rust_decimal::prelude::FromPrimitive;
use rust_decimal::Decimal;
use rustc_hash::{FxHashMap, FxHashSet};
use std::borrow::Borrow;
use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::cmp::Ordering;
use std::collections::hash_map::Entry;
use std::fmt::{Debug, Formatter};

use partiql_value::datum::{
    Datum, DatumCategory, DatumCategoryRef, DatumLower, DatumLowerResult, DatumTupleRef,
    RefTupleView,
};
use std::rc::Rc;

#[macro_export]
macro_rules! take_input {
    ($expr:expr, $ctx:expr) => {
        match $expr {
            None => {
                $ctx.add_error($crate::error::EvaluationError::IllegalState(
                    "Error in retrieving input value".to_string(),
                ));
                return partiql_value::Value::Missing;
            }
            Some(val) => val,
        }
    };
}

/// Whether an [`Evaluable`] takes input from the plan graph or manages its own iteration.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
#[non_exhaustive]
pub enum EvalType {
    SelfManaged,
    GraphManaged,
}

/// `Evaluable` represents each evaluation operator in the evaluation plan as an evaluable entity.
pub trait Evaluable: Debug {
    fn evaluate(&self, inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value;
    fn get_vars(&self) -> Option<&[String]> {
        None
    }
    fn eval_type(&self) -> EvalType {
        EvalType::GraphManaged
    }
}

/// Represents an evaluation `Scan` operator; `Scan` operator scans the given bindings from its
/// input and the environment and outputs a bag of binding tuples for tuples/values matching the
/// scan `expr`, e.g. an SQL expression `table1` in SQL expression `FROM table1`.
pub(crate) struct EvalScan {
    pub(crate) expr: Box<dyn EvalExpr>,
    pub(crate) as_key: String,
    pub(crate) at_key: Option<String>,
    /// Whether the plan runs in strict mode, where `FROM` over a value that is no collection and `AT` over one that
    /// is no list are errors (specification section 5.1.1).
    pub(crate) strict: bool,

    // cached values
    attrs: Vec<String>,
}

impl Debug for EvalScan {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "SCAN ")?;
        self.expr.fmt(f)?;

        write!(f, " AS {}", self.as_key)?;

        if let Some(at_key) = &self.at_key {
            write!(f, " AT {at_key}")?;
        }

        Ok(())
    }
}

impl EvalScan {
    pub(crate) fn new(expr: Box<dyn EvalExpr>, as_key: &str) -> Self {
        let attrs = vec![as_key.to_string()];
        EvalScan {
            expr,
            as_key: as_key.to_string(),
            at_key: None,
            strict: false,

            attrs,
        }
    }
    /// This scan, in strict mode when `strict` is set.
    pub(crate) fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }

    pub(crate) fn new_with_at_key(expr: Box<dyn EvalExpr>, as_key: &str, at_key: &str) -> Self {
        let attrs = vec![as_key.to_string(), at_key.to_string()];
        EvalScan {
            expr,
            as_key: as_key.to_string(),
            at_key: Some(at_key.to_string()),
            strict: false,

            attrs,
        }
    }
}

/// The types a strict `FROM` takes, as PLK's `collectionExpectedException` names them.
const COLLECTION_TYPES: &[&str] = &["BAG", "ARRAY"];

/// Whether `v` is a list or a bag, or an Ion one.
fn is_collection(v: &Value) -> bool {
    matches!(v.category(), DatumCategoryRef::Sequence(_))
}

/// Records the strict mode error for the value `v`, where `site` takes only `expected`. After another error the
/// query fails already, and that error may be why `v` is MISSING.
fn wrong_type(ctx: &dyn EvalContext, site: &str, expected: &str, v: &Value) {
    if !ctx.has_errors() {
        ctx.add_error(EvaluationError::IllegalState(format!(
            "{site} expects {expected}, found `{}`",
            value_type_name(v)
        )));
    }
}

/// Whether `FROM` refuses `v`, which this records: in strict mode it takes only a collection (specification section
/// 5.1.1).
fn from_refuses(v: &Value, strict: bool, ctx: &dyn EvalContext) -> bool {
    let refuses = strict && !is_collection(v);
    if refuses {
        wrong_type(ctx, "FROM", "a collection", v);
    }
    refuses
}

impl Evaluable for EvalScan {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let input_value = inputs[0].take().unwrap_or(Missing);

        let bindings = match input_value {
            Value::Bag(t) => *t,
            Value::Tuple(t) => bag![*t],
            _ => bag![tuple![]],
        };
        let mut value = bag![];
        bindings.iter().for_each(|binding| {
            let binding_tuple = binding.as_datum_tuple_ref();
            let v = self.expr.evaluate(&binding_tuple, ctx).into_owned();
            // An SQL/JSON array is iterated in both modes, one row per element, with `AT` from 0, as PLK does
            // (`RelOpScan.kt:23`, `RelOpScanPermissive.kt:22`). Any other value of type JSON is TYPE_UNEXPECTED in
            // strict mode, as in PLK, and one row in permissive mode.
            let v = match json_array_elements(&v) {
                Some(Ok(elements)) => Value::from(List::from(elements)),
                Some(Err(e)) => {
                    ctx.add_error(EvaluationError::Json(e));
                    return;
                }
                None if self.strict && matches!(v, Value::Json(_)) => {
                    ctx.add_error(EvaluationError::Json(JsonError::type_unexpected(
                        "JSON",
                        COLLECTION_TYPES,
                    )));
                    return;
                }
                None if from_refuses(&v, self.strict, ctx) => return,
                None if self.strict && self.at_key.is_some() && !v.is_ordered() => {
                    wrong_type(ctx, "AT", "a list", &v);
                    return;
                }
                None => v,
            };
            let mut at_index_counter: i64 = 0;
            if let Some(at_key) = &self.at_key {
                let ordered = v.is_ordered();
                for t in v {
                    let mut out = Tuple::from([(self.as_key.as_str(), t)]);
                    let at_id = if ordered {
                        at_index_counter.into()
                    } else {
                        Missing
                    };
                    out.insert(at_key, at_id);
                    value.push(Value::Tuple(Box::new(out)));
                    at_index_counter += 1;
                }
            } else {
                for t in v {
                    let out = Tuple::from([(self.as_key.as_str(), t)]);
                    value.push(Value::Tuple(Box::new(out)));
                }
            }
        });

        Value::Bag(Box::new(value))
    }

    fn get_vars(&self) -> Option<&[String]> {
        Some(&self.attrs)
    }
}

/// A scan of a `GRAPH_TABLE` fused with the `GROUP BY` that is its only reader, when that
/// `GROUP BY` has no keys and no `GROUP AS`, and its aggregates are all `COUNT` of a literal
/// that is not NULL or MISSING, as `COUNT(*)` plans. It gives the one row the two operators
/// give, records the same errors and does the same graph work, but counts the matches instead
/// of building a row for each.
///
/// It gives its row also after an error. It relies on being evaluated directly by `EvalPlan`,
/// which checks for errors after each operator it evaluates, as it would have after the scan,
/// and stops there with the errors recorded so far, so the row is not read. That holds because
/// planning fuses only a scan and a `GROUP BY` joined by a plan flow, and only `EvalPlan`
/// evaluates plan flows. An operator that evaluates its own inputs, such as a join's `left`
/// and `right`, holds them inline, so it never holds a fused count.
#[derive(Debug)]
pub(crate) struct EvalGraphCount {
    pub(crate) source: GraphCountSource,
    /// The name of each `COUNT`, in order.
    pub(crate) names: Vec<String>,
    /// Whether the plan runs in strict mode, for the scan's errors.
    pub(crate) strict: bool,
}

/// What [`EvalGraphCount`] scans.
#[derive(Debug)]
pub(crate) enum GraphCountSource {
    /// A graph match that counts its rows.
    Count(Box<dyn CountRows>),
    /// An expression that did not plan, which the plan's errors report.
    Expr(Box<dyn EvalExpr>),
}

impl Evaluable for EvalGraphCount {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        // The scan, as `EvalScan` iterates each binding's value.
        let input_value = inputs[0].take().unwrap_or(Missing);
        let bindings = match input_value {
            Value::Bag(t) => *t,
            Value::Tuple(t) => bag![*t],
            _ => bag![tuple![]],
        };
        let mut rows: usize = 0;
        for binding in bindings.iter() {
            let binding = binding.as_datum_tuple_ref();
            let found = match &self.source {
                GraphCountSource::Count(count) => match count.count_rows(&binding, ctx) {
                    RowCount::Rows(n) => n,
                    RowCount::Value(v) if from_refuses(&v, self.strict, ctx) => 0,
                    RowCount::Value(v) => v.into_iter().count(),
                },
                GraphCountSource::Expr(expr) => expr
                    .evaluate(&binding, ctx)
                    .into_owned()
                    .into_iter()
                    .count(),
            };
            rows = rows.saturating_add(found);
        }
        // The `GROUP BY`: one group, even when empty, in which each `COUNT` counts every row.
        let count = Value::from(i64::try_from(rows).unwrap_or(i64::MAX));
        let row = Tuple::from_iter(self.names.iter().map(|name| (name.as_str(), count.clone())));
        Value::from(Bag::from(vec![Value::from(row)]))
    }
}

/// Represents an evaluation `Join` operator; `Join` joins the tuples from its LHS and RHS based on a logic defined
/// by [`EvalJoinKind`]. For semantics of `PartiQL` joins and their distinction with SQL's see sections
/// 5.3 – 5.7 of [PartiQL Specification — August 1, 2019](https://partiql.org/assets/PartiQL-Specification.pdf).
pub(crate) struct EvalJoin {
    pub(crate) kind: EvalJoinKind,
    pub(crate) on: Option<Box<dyn EvalExpr>>,

    pub(crate) left: Box<dyn Evaluable>,
    pub(crate) right: Box<dyn Evaluable>,

    // in strict mode, stop once either side has reported an error
    pub(crate) strict: bool,
}

#[derive(Debug)]
pub(crate) enum EvalJoinKind {
    Inner,
    Left,
    Right,
    Full,
}

impl Debug for EvalJoin {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#?} JOIN", self.kind)?;
        if let Some(on) = &self.on {
            write!(f, " ON ")?;
            on.fmt(f)?;
        }
        Ok(())
    }
}

impl EvalJoin {
    pub(crate) fn new(
        kind: EvalJoinKind,
        left: Box<dyn Evaluable>,
        right: Box<dyn Evaluable>,
        on: Option<Box<dyn EvalExpr>>,
        strict: bool,
    ) -> Self {
        EvalJoin {
            kind,
            on,

            left,
            right,
            strict,
        }
    }
}

impl Evaluable for EvalJoin {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        /// Creates a `Tuple` with attributes `attrs`, each with value `Null`
        #[inline]
        fn tuple_with_null_vals<I, S>(attrs: I) -> Tuple
        where
            S: Into<String>,
            I: IntoIterator<Item = S>,
        {
            attrs.into_iter().map(|k| (k.into(), Null)).collect()
        }

        let mut output_bag = bag![];
        let input_env = inputs[0].take().unwrap_or_else(|| Value::from(tuple![]));
        let lhs_values = self.left.evaluate([Some(input_env.clone()), None], ctx);
        // A failed base table expression evaluates to `Missing`, which `SCAN` turns into a
        // single binding; in strict mode don't go on to evaluate the right side for it.
        if self.strict && ctx.has_errors() {
            return Missing;
        }
        let left_bindings = match lhs_values {
            Value::Bag(t) => *t,
            _ => {
                ctx.add_error(EvaluationError::IllegalState(
                    "Left side of FROM source should result in a bag of bindings".to_string(),
                ));
                return Missing;
            }
        };

        // Current implementations follow pseudocode defined in section 5.6 of spec
        // https://partiql.org/assets/PartiQL-Specification.pdf#subsection.5.6
        match self.kind {
            EvalJoinKind::Inner => {
                // for each binding b_l in eval(p0, p, l)
                for b_l in &left_bindings {
                    let env_b_l = input_env
                        .as_tuple_ref()
                        .as_ref()
                        .tuple_concat(b_l.as_tuple_ref().borrow());
                    let rhs_values = self.right.evaluate([Some(Value::from(env_b_l)), None], ctx);
                    if self.strict && ctx.has_errors() {
                        return Missing;
                    }

                    let right_bindings = match rhs_values {
                        Value::Bag(t) => *t,
                        _ => bag![tuple![]],
                    };

                    // for each binding b_r in eval (p0, (p || b_l), r)
                    for b_r in &right_bindings {
                        match &self.on {
                            None => {
                                let b_l_b_r = b_l
                                    .as_tuple_ref()
                                    .as_ref()
                                    .tuple_concat(b_r.as_tuple_ref().borrow());
                                output_bag.push(Value::from(b_l_b_r));
                            }
                            // if eval(p0, (p || b_l || b_r), c) is true, add b_l || b_r to output bag
                            Some(condition) => {
                                let b_l_b_r = b_l
                                    .as_tuple_ref()
                                    .as_ref()
                                    .tuple_concat(b_r.as_tuple_ref().borrow());
                                let env_b_l_b_r =
                                    &input_env.as_tuple_ref().as_ref().tuple_concat(&b_l_b_r);
                                let tuple_ref = DatumTupleRef::Tuple(env_b_l_b_r);
                                let cond = condition.evaluate(&tuple_ref, ctx);
                                if let Value::Boolean(true) = cond.as_ref() {
                                    output_bag.push(Value::Tuple(Box::new(b_l_b_r)));
                                }
                            }
                        }
                    }
                }
            }
            EvalJoinKind::Left => {
                // for each binding b_l in eval(p0, p, l)
                for b_l in &left_bindings {
                    // define empty bag q_r
                    let mut output_bag_left = bag![];
                    let env_b_l = input_env
                        .as_tuple_ref()
                        .as_ref()
                        .tuple_concat(b_l.as_tuple_ref().borrow());
                    let rhs_values = self.right.evaluate([Some(Value::from(env_b_l)), None], ctx);
                    if self.strict && ctx.has_errors() {
                        return Missing;
                    }

                    let right_bindings = match rhs_values {
                        Value::Bag(t) => *t,
                        _ => bag![tuple![]],
                    };

                    // for each binding b_r in eval (p0, (p || b_l), r)
                    for b_r in &right_bindings {
                        match &self.on {
                            None => {
                                let b_l_b_r = b_l
                                    .as_tuple_ref()
                                    .as_ref()
                                    .tuple_concat(b_r.as_tuple_ref().borrow());
                                output_bag_left.push(Value::from(b_l_b_r));
                            }
                            // if eval(p0, (p || b_l || b_r), c) is true, add b_l || b_r to q_r
                            Some(condition) => {
                                let b_l_b_r = b_l
                                    .as_tuple_ref()
                                    .as_ref()
                                    .tuple_concat(b_r.as_tuple_ref().borrow());
                                let env_b_l_b_r =
                                    &input_env.as_tuple_ref().as_ref().tuple_concat(&b_l_b_r);
                                let tuple_ref = DatumTupleRef::Tuple(env_b_l_b_r);
                                let cond = condition.evaluate(&tuple_ref, ctx);
                                if cond.as_ref() == &Value::Boolean(true) {
                                    output_bag_left.push(Value::Tuple(Box::new(b_l_b_r)));
                                }
                            }
                        }
                    }

                    // if q_r is the empty bag
                    if output_bag_left.is_empty() {
                        let attrs = self.right.get_vars().unwrap_or(&[]);
                        let new_binding = b_l
                            .as_tuple_ref()
                            .as_ref()
                            .tuple_concat(&tuple_with_null_vals(attrs));
                        // add b_l || <v_1_r: NULL, ..., v_n_r: NULL> to output bag
                        output_bag.push(Value::from(new_binding));
                    } else {
                        // otherwise for each binding b_r in q_r, add b_l || b_r to output bag
                        for elem in output_bag_left {
                            output_bag.push(elem);
                        }
                    }
                }
            }
            EvalJoinKind::Full | EvalJoinKind::Right => {
                ctx.add_error(EvaluationError::NotYetImplemented(
                    "FULL and RIGHT JOIN".to_string(),
                ));
                return Missing;
            }
        };
        Value::Bag(Box::new(output_bag))
    }

    fn eval_type(&self) -> EvalType {
        EvalType::SelfManaged
    }
}

/// An SQL aggregation function call that has been rewritten to be evaluated with the `GROUP BY`
/// clause. The `[name]` is the string (generated in AST lowering step) that replaces the
/// aggregation call expression. This name will be used as the field in the binding tuple output
/// by `GROUP BY`. `[expr]` corresponds to the expression within the aggregation function. And
/// `[func]` corresponds to the aggregation function that's being called (e.g. sum, count, avg).
///
/// For example, `SELECT a AS a, SUM(b) AS b FROM t GROUP BY a` is rewritten to the following form
///              `SELECT a AS a, $__agg_1 AS b FROM t GROUP BY a`
/// In the above example, `name` corresponds to '$__`agg_1`', `expr` refers to the expression within
/// the aggregation function, `b`, and `func` corresponds to the sum aggregation function,
/// `[AggSum]`.
#[derive(Debug)]
pub(crate) struct AggregateExpression {
    pub(crate) name: String,
    pub(crate) expr: Box<dyn EvalExpr>,
    pub(crate) func: Box<dyn AggregateFunction>,
    pub(crate) takes: Takes,
    pub(crate) strict: bool,
}

/// The inputs an aggregate takes, NULL and MISSING aside, which every aggregate skips.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Takes {
    /// COUNT, any value.
    Any,
    /// MIN and MAX, any value. They compare each input with the result so far.
    Compared,
    /// The named aggregate, SUM or AVG, only numbers.
    Numbers(&'static str),
    /// The named aggregate, ANY, SOME or EVERY, only booleans.
    Booleans(&'static str),
}

impl Takes {
    /// `value` as the aggregate reads it. SUM, AVG, ANY, SOME and EVERY take an Ion value as the value it holds.
    pub(crate) fn input(self, value: Cow<'_, Value>) -> Cow<'_, Value> {
        match (self, value.as_ref()) {
            (Takes::Numbers(_) | Takes::Booleans(_), Value::Variant(ion)) => match ion.lower() {
                Ok(held) => Cow::Owned(held.into_owned()),
                Err(_) => value,
            },
            _ => value,
        }
    }

    /// The error for `value`, if it is a value the aggregate doesn't take.
    pub(crate) fn refusal(self, value: &Value) -> Option<EvaluationError> {
        let (name, expected) = match self {
            Takes::Numbers(name) if !value.is_number() => (name, "numbers"),
            Takes::Booleans(name) if !matches!(value, Boolean(_)) => (name, "booleans"),
            _ => return None,
        };
        value.is_present().then(|| {
            EvaluationError::IllegalState(format!(
                "{name} takes {expected}, got a value of type {}",
                value_type_name(value)
            ))
        })
    }
}

impl AggregateExpression {
    /// Whether `input`, which may be a value the aggregate doesn't take, is done with. Such a value is an error in
    /// strict mode. In permissive mode it makes the result MISSING, which `state` holds from then on. No
    /// aggregate keeps a MISSING state of its own, since every one skips a MISSING input.
    fn refuses(&self, input: &Value, state: &mut Option<Value>, ctx: &dyn EvalContext) -> bool {
        if matches!(state, Some(Missing)) {
            return true;
        }
        let Some(error) = self.takes.refusal(input) else {
            return false;
        };
        if self.strict {
            ctx.add_error(error);
        }
        *state = Some(Missing);
        true
    }
}

impl AggregateFunction for AggregateExpression {
    #[inline]
    fn next_distinct(
        &self,
        input_value: &Value,
        state: &mut Option<Value>,
        seen: &mut FxHashMap<Value, ()>,
    ) {
        if input_value.is_present() {
            self.func.next_distinct(input_value, state, seen);
        }
    }

    #[inline]
    fn next_value(&self, input_value: &Value, state: &mut Option<Value>) {
        if input_value.is_present() {
            self.func.next_value(input_value, state);
        }
    }

    #[inline]
    fn next_repeated(&self, input_value: &Value, times: i64, state: &mut Option<Value>) {
        if input_value.is_present() {
            self.func.next_repeated(input_value, times, state);
        }
    }

    #[inline]
    fn finalize(&self, state: Option<Value>) -> Result<Value, EvaluationError> {
        match state {
            // An input the aggregate doesn't take
            Some(Missing) => Ok(Missing),
            state => self.func.finalize(state),
        }
    }
}

/// Represents an SQL aggregation function computed on a collection of input values.
pub trait AggregateFunction: Debug {
    #[inline]
    fn next_distinct(
        &self,
        input_value: &Value,
        state: &mut Option<Value>,
        seen: &mut FxHashMap<Value, ()>,
    ) {
        match seen.entry(without_missing(input_value).into_owned()) {
            Entry::Occupied(_) => {}
            Entry::Vacant(v) => {
                v.insert(());
                self.next_value(input_value, state);
            }
        }
    }
    /// Provides the next value for the given `group`.
    fn next_value(&self, input_value: &Value, state: &mut Option<Value>);
    /// Provides the same value `times` times, at least one, for the given `group`. `times` may be billions, so an
    /// implementation should override this to do it in one step, as every function here does.
    fn next_repeated(&self, input_value: &Value, times: i64, state: &mut Option<Value>) {
        for _ in 0..times {
            self.next_value(input_value, state);
        }
    }
    /// Returns the result of the aggregation function for a given `group`.
    fn finalize(&self, state: Option<Value>) -> Result<Value, EvaluationError>;
}

/// Adds `input`, a number, to `total`, the state of SUM and AVG.
///
/// SQL:2023 Part 2, 10.9, leaves the type of SUM of integers to the implementation. Here the total is exact: an
/// INTEGER if it fits, and a DECIMAL if not. partiql-lang-kotlin 1.9.0 gives the same number, but as a DECIMAL whenever
/// an input is a BIGINT.
///
/// While the total doesn't fit, the state is a list of the two halves of an `i128`, so it doesn't depend on the order
/// of the inputs. A decimal total out of range leaves an empty list, and [`finish_total`] makes that an error in both
/// modes, so an input of the wrong type decides first wherever it is.
///
/// Only numbers reach this function, since [`Takes::refusal`] stops every other input first. So a list here is always
/// one of these two states, and never an input.
pub(crate) fn add_to_total(total: &mut Value, input: &Value) {
    // In place while it fits
    match (&mut *total, input) {
        (Value::Integer(sum), Value::Integer(i)) => {
            match sum.checked_add(*i) {
                Some(exact) => *sum = exact,
                None => *total = integer_total(i128::from(*sum) + i128::from(*i)),
            }
            return;
        }
        (Value::Decimal(sum), Value::Decimal(d)) => {
            if let Some(exact) = sum.checked_add(**d) {
                **sum = exact;
                return;
            }
        }
        _ => {}
    }
    let sum = match (wide_total(total), input) {
        // No number of inputs that fits in memory or in a count passes an `i128`
        (Some(wide), Value::Integer(i)) => Ok(integer_total(wide + i128::from(*i))),
        (Some(wide), Value::Real(f)) => Ok(Value::from(wide as f64 + f.0)),
        (Some(wide), _) => decimal_total(wide).and_then(|wide| add_decimals(&wide, input)),
        (None, _) if is_out_of_range(total) => return,
        (None, _) if matches!(total, Value::Decimal(_)) || matches!(input, Value::Decimal(_)) => {
            add_decimals(total, input)
        }
        // A float, or MISSING after one with no decimal value
        (None, _) => Ok(&*total + input),
    };
    *total = sum.unwrap_or_else(|_| Value::from(list![]));
}

/// Adds `input` to `total` as [`add_to_total`] does `times` times. The total of integers is exact, so the order of the
/// inputs doesn't change it, and one product gives it.
///
/// A grouped graph match adds up nothing but integers. Any other number leaves the state of a total out of range, an
/// error in both modes, since a step for each time could take hours.
fn add_repeated(total: &mut Value, input: &Value, times: i64) {
    let sum = match &*total {
        Value::Integer(sum) => Some(i128::from(*sum)),
        total => wide_total(total),
    };
    if let (Some(sum), Value::Integer(i)) = (sum, input) {
        let product = i128::from(*i) * i128::from(times);
        *total = match sum.checked_add(product) {
            Some(exact) => integer_total(exact),
            None => Value::from(list![]),
        };
    } else if times > 0 {
        *total = Value::from(list![]);
    }
}

/// Adds `more` to `count`. A count out of range is the state that [`finish_total`] makes an error,
/// the same one as for a total.
fn add_count(count: &mut Value, more: i64) {
    match count {
        Value::Integer(n) => match n.checked_add(more) {
            Some(sum) => *n = sum,
            None => *count = Value::from(list![]),
        },
        _ => *count = Value::from(list![]),
    }
}

/// The result of SUM from the state that [`add_to_total`] left.
pub(crate) fn finish_total(total: &Value) -> Result<Value, EvaluationError> {
    match wide_total(total) {
        Some(wide) => decimal_total(wide),
        None if is_out_of_range(total) => Err(EvaluationError::TotalOutOfRange),
        None => Ok(total.clone()),
    }
}

/// The result of AVG from the state that [`add_to_total`] left. The average of integers is a decimal.
pub(crate) fn average(total: &Value, count: &Value) -> Result<Value, EvaluationError> {
    let count = &finish_total(count)?;
    Ok(match finish_total(total)? {
        Value::Integer(n) => &Value::from(Decimal::from(n)) / count,
        total => &total / count,
    })
}

/// The sum of two numbers as decimals. It is MISSING if one is a float with no decimal value.
fn add_decimals(total: &Value, input: &Value) -> Result<Value, EvaluationError> {
    let decimal = |number: &Value| match number {
        Value::Integer(i) => Some(Decimal::from(*i)),
        Value::Real(f) => Decimal::from_f64(f.0),
        Value::Decimal(d) => Some(**d),
        _ => None,
    };
    match (decimal(total), decimal(input)) {
        (Some(total), Some(input)) => total
            .checked_add(input)
            .map(Value::from)
            .ok_or(EvaluationError::TotalOutOfRange),
        _ => Ok(Missing),
    }
}

fn integer_total(n: i128) -> Value {
    match i64::try_from(n) {
        Ok(n) => Value::from(n),
        Err(_) => Value::from(list![(n >> i64::BITS) as i64, n as i64]),
    }
}

fn wide_total(total: &Value) -> Option<i128> {
    let Value::List(halves) = total else {
        return None;
    };
    match (halves.get(0), halves.get(1)) {
        (Some(Value::Integer(high)), Some(Value::Integer(low))) => {
            Some(i128::from(*high) << i64::BITS | i128::from(*low as u64))
        }
        _ => None,
    }
}

fn is_out_of_range(total: &Value) -> bool {
    matches!(total, Value::List(halves) if halves.is_empty())
}

fn decimal_total(n: i128) -> Result<Value, EvaluationError> {
    Decimal::try_from_i128_with_scale(n, 0)
        .map(Value::from)
        .map_err(|_| EvaluationError::TotalOutOfRange)
}

/// Represents SQL's `AVG` aggregation function
#[derive(Debug)]
pub(crate) struct Avg {}

impl AggregateFunction for Avg {
    fn next_value(&self, input_value: &Value, state: &mut Option<Value>) {
        match state {
            None => *state = Some(Value::from(list![Value::from(1), input_value.clone()])),
            Some(Value::List(list)) => {
                if let Some(count) = list.get_mut(0) {
                    add_count(count, 1);
                }
                if let Some(total) = list.get_mut(1) {
                    add_to_total(total, input_value);
                }
            }
            _ => unreachable!(),
        };
    }

    fn next_repeated(&self, input_value: &Value, times: i64, state: &mut Option<Value>) {
        if times < 1 {
            return;
        }
        self.next_value(input_value, state);
        if let Some(Value::List(list)) = state {
            if let Some(count) = list.get_mut(0) {
                add_count(count, times - 1);
            }
            if let Some(total) = list.get_mut(1) {
                add_repeated(total, input_value, times - 1);
            }
        }
    }

    fn finalize(&self, state: Option<Value>) -> Result<Value, EvaluationError> {
        match state {
            None => Ok(Null),
            Some(Value::List(list)) => {
                let vals = list.to_vec();
                if let [count, total] = &vals[..] {
                    average(total, count)
                } else {
                    Err(EvaluationError::IllegalState(
                        "Bad finalize state for Avg".to_string(),
                    ))
                }
            }
            _ => unreachable!(),
        }
    }
}

/// Represents SQL's `COUNT` aggregation function
#[derive(Debug)]
pub(crate) struct Count {}

impl AggregateFunction for Count {
    fn next_value(&self, input_value: &Value, state: &mut Option<Value>) {
        self.next_repeated(input_value, 1, state);
    }

    fn next_repeated(&self, _: &Value, times: i64, state: &mut Option<Value>) {
        match state {
            None => *state = Some(Value::from(times)),
            Some(count) => add_count(count, times),
        }
    }

    fn finalize(&self, state: Option<Value>) -> Result<Value, EvaluationError> {
        state.map_or(Ok(Value::from(0)), |count| finish_total(&count))
    }
}

/// Represents SQL's `MAX` aggregation function
#[derive(Debug)]
pub(crate) struct Max {}

impl AggregateFunction for Max {
    fn next_value(&self, input_value: &Value, state: &mut Option<Value>) {
        match state {
            None => *state = Some(input_value.clone()),
            Some(max) => {
                if &*max < input_value {
                    *max = input_value.clone();
                }
            }
        };
    }

    fn next_repeated(&self, input_value: &Value, _: i64, state: &mut Option<Value>) {
        self.next_value(input_value, state);
    }

    fn finalize(&self, state: Option<Value>) -> Result<Value, EvaluationError> {
        Ok(state.unwrap_or(Null))
    }
}

/// Represents SQL's `MIN` aggregation function
#[derive(Debug)]
pub(crate) struct Min {}

impl AggregateFunction for Min {
    fn next_value(&self, input_value: &Value, state: &mut Option<Value>) {
        match state {
            None => *state = Some(input_value.clone()),
            Some(min) => {
                if &*min > input_value {
                    *min = input_value.clone();
                }
            }
        };
    }

    fn next_repeated(&self, input_value: &Value, _: i64, state: &mut Option<Value>) {
        self.next_value(input_value, state);
    }

    fn finalize(&self, state: Option<Value>) -> Result<Value, EvaluationError> {
        Ok(state.unwrap_or(Null))
    }
}

/// Represents SQL's `SUM` aggregation function
#[derive(Debug)]
pub(crate) struct Sum {}

impl AggregateFunction for Sum {
    fn next_value(&self, input_value: &Value, state: &mut Option<Value>) {
        match state {
            None => *state = Some(input_value.clone()),
            Some(total) => add_to_total(total, input_value),
        };
    }

    fn next_repeated(&self, input_value: &Value, times: i64, state: &mut Option<Value>) {
        if times < 1 {
            return;
        }
        self.next_value(input_value, state);
        if let Some(total) = state {
            add_repeated(total, input_value, times - 1);
        }
    }

    fn finalize(&self, state: Option<Value>) -> Result<Value, EvaluationError> {
        state.map_or(Ok(Null), |total| finish_total(&total))
    }
}

/// Represents SQL's `ANY`/`SOME` aggregation function
#[derive(Debug)]
pub(crate) struct Any {}

impl AggregateFunction for Any {
    fn next_value(&self, input_value: &Value, state: &mut Option<Value>) {
        match state {
            None => {
                *state = Some(match input_value {
                    Boolean(b) => Value::Boolean(*b),
                    _ => Missing,
                });
            }
            Some(ref mut acc) => {
                *acc = match (&acc, input_value) {
                    (Boolean(acc), Boolean(new)) => Boolean(*acc || *new),
                    _ => Missing,
                }
            }
        };
    }

    fn next_repeated(&self, input_value: &Value, _: i64, state: &mut Option<Value>) {
        self.next_value(input_value, state);
    }

    fn finalize(&self, state: Option<Value>) -> Result<Value, EvaluationError> {
        Ok(state.unwrap_or(Null))
    }
}

/// Represents SQL's `EVERY` aggregation function
#[derive(Debug)]
pub(crate) struct Every {}

impl AggregateFunction for Every {
    fn next_value(&self, input_value: &Value, state: &mut Option<Value>) {
        match state {
            None => {
                *state = Some(match input_value {
                    Boolean(b) => Value::Boolean(*b),
                    _ => Missing,
                });
            }
            Some(ref mut acc) => {
                *acc = match (&acc, input_value) {
                    (Boolean(acc), Boolean(new)) => Boolean(*acc && *new),
                    _ => Missing,
                }
            }
        };
    }

    fn next_repeated(&self, input_value: &Value, _: i64, state: &mut Option<Value>) {
        self.next_value(input_value, state);
    }

    fn finalize(&self, state: Option<Value>) -> Result<Value, EvaluationError> {
        Ok(state.unwrap_or(Null))
    }
}

/// Represents an evaluation `GROUP BY` operator. For `GROUP BY` operational semantics, see section
/// `11` of
/// [PartiQL Specification — August 1, 2019](https://partiql.org/assets/PartiQL-Specification.pdf).
/// `aggregate_exprs` represents the set of aggregate expressions to compute.
#[derive(Debug)]
pub(crate) struct EvalGroupBy {
    pub(crate) strategy: EvalGroupingStrategy,
    pub(crate) group: Vec<Box<dyn EvalExpr>>,
    pub(crate) aliases: Vec<String>,
    pub(crate) aggs: Vec<AggregateExpression>,
    pub(crate) distinct_aggs: Vec<AggregateExpression>,
    pub(crate) group_as_alias: Option<String>,
    /// The names in a row of the input of the variables that a row of `GROUP AS` has another name for,
    /// each with that name.
    pub(crate) group_as_names: FxHashMap<String, String>,
    /// How many input rows a row stands for, when a graph match gives one row for many. Each of
    /// `aggs` takes its input that many times.
    pub(crate) weight: Option<Box<dyn EvalExpr>>,
}

// TODO: a key that is a bare number uses `Value`'s derived equality, so `1` and `1e0` are two
// groups; spec section 7.1.1 groups them with `eqg`, as it does numbers nested in a key.
type GroupKey = Vec<Row<Value>>;
type AggState = Vec<Option<Value>>;
type DAggState = Vec<(Option<Value>, FxHashMap<Value, ()>)>;
#[derive(Clone)]
struct CombinedState(AggState, DAggState, Option<Vec<Value>>);

/// Represents the grouping qualifier: ALL or PARTIAL.
#[derive(Debug)]
pub(crate) enum EvalGroupingStrategy {
    GroupFull,
    GroupPartial,
}

impl EvalGroupBy {
    #[inline]
    pub(crate) fn new(
        strategy: EvalGroupingStrategy,
        group: Vec<Box<dyn EvalExpr>>,
        aliases: Vec<String>,
        aggs: Vec<AggregateExpression>,
        distinct_aggs: Vec<AggregateExpression>,
        group_as_alias: Option<String>,
        group_as_names: Vec<GroupAsName>,
    ) -> Self {
        Self {
            strategy,
            group,
            aliases,
            aggs,
            distinct_aggs,
            group_as_alias,
            group_as_names: group_as_names
                .into_iter()
                .map(|renamed| (renamed.row_name, renamed.name))
                .collect(),
            weight: None,
        }
    }

    /// The operator, where `weight` is how many input rows a row stands for.
    pub(crate) fn with_weight(mut self, weight: Option<Box<dyn EvalExpr>>) -> Self {
        self.weight = weight;
        self
    }

    /// The name in a row of `GROUP AS` of the variable that is `name` in a row of the input.
    fn group_as_name(&self, name: String) -> String {
        self.group_as_names.get(&name).cloned().unwrap_or(name)
    }

    #[inline]
    fn group_key<'a, 'c>(
        &'a self,
        bindings: &'a DatumTupleRef<'a>,
        ctx: &'c dyn EvalContext,
    ) -> GroupKey
    where
        'c: 'a,
    {
        self.group
            .iter()
            .map(|expr| match expr.evaluate(bindings, ctx).as_ref() {
                Missing => Row::new(Value::Null),
                val => Row::new(val.clone()),
            })
            .collect()
    }
}

impl Evaluable for EvalGroupBy {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let group_as_alias = &self.group_as_alias;
        let input_value = take_input!(inputs[0].take(), ctx);

        match self.strategy {
            EvalGroupingStrategy::GroupPartial => {
                ctx.add_error(EvaluationError::NotYetImplemented(
                    "GROUP PARTIAL".to_string(),
                ));
                Missing
            }
            EvalGroupingStrategy::GroupFull => {
                let mut grouped: FxHashMap<GroupKey, CombinedState> = FxHashMap::default();
                let state = std::iter::repeat_n(None, self.aggs.len()).collect_vec();
                let distinct_state = std::iter::repeat_with(|| (None, FxHashMap::default()))
                    .take(self.distinct_aggs.len())
                    .collect_vec();
                let group_as = group_as_alias.as_ref().map(|_| vec![]);

                let combined = CombinedState(state, distinct_state, group_as);

                for v in input_value {
                    let v_as_tuple = v.as_datum_tuple_ref();
                    let group_key = self.group_key(&v_as_tuple, ctx);
                    // A key that holds a value of type JSON would be compared with the others
                    if refuse_json_rows(group_key.iter().map(|key| &key.value), ctx) {
                        return Missing;
                    }
                    let weight = match &self.weight {
                        Some(weight) => match weight.evaluate(&v_as_tuple, ctx).as_ref() {
                            Value::Integer(n) => *n,
                            _ => 1,
                        },
                        None => 1,
                    };
                    let CombinedState(state, distinct_state, group_as) =
                        grouped.entry(group_key).or_insert_with(|| combined.clone());

                    // Compute next aggregation result for each of the aggregation expressions
                    for (agg_expr, state) in self.aggs.iter().zip(state.iter_mut()) {
                        let evaluated = agg_expr
                            .takes
                            .input(agg_expr.expr.evaluate(&v_as_tuple, ctx));
                        // MIN and MAX compare each input with the result so far
                        if matches!(agg_expr.takes, Takes::Compared)
                            && evaluated.is_present()
                            && state.as_ref().is_some_and(|s| s.is_present())
                            && refuse_json_rows(
                                [evaluated.as_ref()].into_iter().chain(state.as_ref()),
                                ctx,
                            )
                        {
                            return Missing;
                        }
                        if !agg_expr.refuses(evaluated.as_ref(), state, ctx) {
                            match weight {
                                1 => agg_expr.next_value(evaluated.as_ref(), state),
                                n => agg_expr.next_repeated(evaluated.as_ref(), n, state),
                            }
                        }
                    }

                    // Compute next aggregation result for each of the distinct aggregation expressions
                    for (distinct_expr, (state, seen)) in
                        self.distinct_aggs.iter().zip(distinct_state.iter_mut())
                    {
                        let evaluated = distinct_expr
                            .takes
                            .input(distinct_expr.expr.evaluate(&v_as_tuple, ctx));
                        // DISTINCT tells inputs apart by comparing them, even in a one-row input
                        if evaluated.is_present() && refuse_json_rows([evaluated.as_ref()], ctx) {
                            return Missing;
                        }
                        if !distinct_expr.refuses(evaluated.as_ref(), state, ctx) {
                            distinct_expr.next_distinct(evaluated.as_ref(), state, seen);
                        }
                    }

                    // Add tuple to `GROUP AS` if applicable
                    if let Some(ref mut tuples) = group_as {
                        let row = v.coerce_into_tuple();
                        tuples.push(Value::from(match self.group_as_names.is_empty() {
                            true => row,
                            false => row
                                .into_pairs()
                                .map(|(k, v)| (self.group_as_name(k), v))
                                .collect(),
                        }));
                    }
                }

                // Without keys the input is one group, even when empty
                if self.group.is_empty() && grouped.is_empty() {
                    grouped.insert(GroupKey::default(), combined);
                }

                let vals = grouped
                    .into_iter()
                    .map(|(group_key, state)| {
                        let CombinedState(agg_state, distinct_state, group_as) = state;
                        let keys = group_key.into_iter().map(|key| key.value);
                        let group = self.aliases.iter().cloned().zip(keys);

                        // finalize all aggregates
                        let aggs_with_state = self.aggs.iter().zip(agg_state);
                        let daggs_with_state = self
                            .distinct_aggs
                            .iter()
                            .zip(distinct_state.into_iter().map(|(state, _)| state));
                        let agg_data = aggs_with_state.chain(daggs_with_state).map(
                            |(aggregate_expr, state)| {
                                let val = match aggregate_expr.finalize(state) {
                                    Ok(agg_result) => agg_result,
                                    Err(err) => {
                                        ctx.add_error(err);
                                        Missing
                                    }
                                };

                                (aggregate_expr.name.to_string(), val)
                            },
                        );

                        let mut tuple = Tuple::from_iter(group.chain(agg_data));

                        // insert `GROUP AS` if applicable
                        if let Some(tuples) = group_as {
                            tuple.insert(
                                group_as_alias.as_ref().unwrap(),
                                Value::from(Bag::from(tuples)),
                            );
                        }

                        Value::from(tuple)
                    })
                    .collect_vec();

                Value::from(Bag::from(vals))
            }
        }
    }
}

/// Represents an evaluation `Pivot` operator; the `Pivot` enables turning a collection into a
/// tuple. For `Pivot` operational semantics, see section `6.2` of
/// [PartiQL Specification — August 1, 2019](https://partiql.org/assets/PartiQL-Specification.pdf).
#[derive(Debug)]
pub(crate) struct EvalPivot {
    pub(crate) key: Box<dyn EvalExpr>,
    pub(crate) value: Box<dyn EvalExpr>,
    pub(crate) strict: bool,
}

impl Evaluable for EvalPivot {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let input_value = take_input!(inputs[0].take(), ctx);

        let tuple: Tuple = input_value
            .into_iter()
            .filter_map(|binding| {
                let binding = binding.as_datum_tuple_ref();
                let key = self.key.evaluate(&binding, ctx);
                let name = attribute_name(key, self.strict, ctx)?;
                let value = self.value.evaluate(&binding, ctx);
                Some((name, value.into_owned()))
            })
            .collect();
        Value::from(tuple)
    }
}

/// Represents an evaluation `Unpivot` operator; the `Unpivot` enables ranging over the
/// attribute-value pairs of a tuple. For `Unpivot` operational semantics, see section `5.2` of
/// [PartiQL Specification — August 1, 2019](https://partiql.org/assets/PartiQL-Specification.pdf).
#[derive(Debug)]
pub(crate) struct EvalUnpivot {
    pub(crate) expr: Box<dyn EvalExpr>,
    pub(crate) as_key: String,
    pub(crate) at_key: Option<String>,
    /// Whether the plan runs in strict mode, where a value that is no tuple is an error.
    strict: bool,

    // cached values
    attrs: Vec<String>,
}

impl EvalUnpivot {
    pub(crate) fn new(expr: Box<dyn EvalExpr>, as_key: &str, at_key: Option<String>) -> Self {
        let attrs = if let Some(at_key) = &at_key {
            vec![as_key.to_string(), at_key.clone()]
        } else {
            vec![as_key.to_string()]
        };

        EvalUnpivot {
            expr,
            as_key: as_key.to_string(),
            at_key,
            strict: false,

            attrs,
        }
    }

    /// This operator, in strict mode when `strict` is set.
    pub(crate) fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }
}

impl Evaluable for EvalUnpivot {
    fn evaluate(&self, _inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let tuple = match self.expr.evaluate(&DatumTupleRef::Empty, ctx).into_owned() {
            // `UNPIVOT` of a value of type JSON is refused in both modes, as in PLK 1.9.0
            // (`JsonValues.rejectUnpivot`): the RFC doesn't specify it.
            Value::Json(_) => {
                refuse_json(ctx, feature::UNPIVOT);
                return Value::from(Bag::default());
            }
            Value::Tuple(tuple) => *tuple,
            other if self.strict && !matches!(other.category(), DatumCategoryRef::Tuple(_)) => {
                wrong_type(ctx, "UNPIVOT", "a tuple", &other);
                return Value::from(Bag::default());
            }
            other => other.coerce_into_tuple(),
        };

        let as_key = self.as_key.as_str();
        let pairs = tuple;
        let unpivoted = if let Some(at_key) = &self.at_key {
            pairs
                .map(|(k, v)| Tuple::from([(as_key, v), (at_key.as_str(), k.into())]))
                .collect::<Bag>()
        } else {
            pairs
                .map(|(_, v)| Tuple::from([(as_key, v)]))
                .collect::<Bag>()
        };
        Value::from(unpivoted)
    }

    fn get_vars(&self) -> Option<&[String]> {
        Some(&self.attrs)
    }
}

/// Represents an evaluation `Filter` operator; for an input bag of binding tuples the `Filter`
/// operator filters out the binding tuples that does not meet the condition expressed as `expr`,
/// e.g.`a > 2` in `WHERE a > 2` expression.
#[derive(Debug)]
pub(crate) struct EvalFilter {
    pub(crate) expr: Box<dyn EvalExpr>,
}

impl EvalFilter {
    pub(crate) fn new(expr: Box<dyn EvalExpr>) -> Self {
        EvalFilter { expr }
    }

    #[inline]
    fn eval_filter<'a, 'c>(
        &'a self,
        bindings: &'a DatumTupleRef<'a>,
        ctx: &'c dyn EvalContext,
    ) -> bool
    where
        'c: 'a,
    {
        let result = self.expr.evaluate(bindings, ctx);
        match result.as_ref() {
            Boolean(bool_val) => *bool_val,
            // Alike SQL, when the expression of the WHERE clause expression evaluates to
            // absent value or a value that is not a Boolean, PartiQL eliminates the corresponding
            // binding. PartiQL Specification August 1, 2019 Draft, Section 8. `WHERE clause`
            _ => false,
        }
    }
}

impl Evaluable for EvalFilter {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let input_value = take_input!(inputs[0].take(), ctx);

        let filtered = input_value
            .into_iter()
            .filter(|v| self.eval_filter(&v.as_datum_tuple_ref(), ctx));
        Value::from(filtered.collect::<Bag>())
    }
}

/// Represents an evaluation `Having` operator; for an input bag of binding tuples the `Having`
/// operator filters out the binding tuples that does not meet the condition expressed as `expr`,
/// e.g. `a = 10` in `HAVING a = 10` expression.
#[derive(Debug)]
pub(crate) struct EvalHaving {
    pub(crate) expr: Box<dyn EvalExpr>,
}

impl EvalHaving {
    pub(crate) fn new(expr: Box<dyn EvalExpr>) -> Self {
        EvalHaving { expr }
    }

    #[inline]
    fn eval_having<'a, 'c>(
        &'a self,
        bindings: &'a DatumTupleRef<'a>,
        ctx: &'c dyn EvalContext,
    ) -> bool
    where
        'c: 'a,
    {
        let result = self.expr.evaluate(bindings, ctx);
        match result.as_ref() {
            Boolean(bool_val) => *bool_val,
            // Alike SQL, when the expression of the HAVING clause expression evaluates to
            // absent value or a value that is not a Boolean, PartiQL eliminates the corresponding
            // binding. PartiQL Specification August 1, 2019 Draft, Section 11.1.
            // > HAVING behaves identical to a WHERE, once groups are already formulated earlier
            // See Section 8 on WHERE semantics
            _ => false,
        }
    }
}

impl Evaluable for EvalHaving {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let input_value = take_input!(inputs[0].take(), ctx);

        let filtered = input_value
            .into_iter()
            .filter(|v| self.eval_having(&v.as_datum_tuple_ref(), ctx));
        Value::from(filtered.collect::<Bag>())
    }
}

#[derive(Debug)]
pub(crate) struct EvalOrderBySortCondition {
    pub(crate) expr: Box<dyn EvalExpr>,
    pub(crate) spec: EvalOrderBySortSpec,
}

#[derive(Debug)]
pub(crate) enum EvalOrderBySortSpec {
    AscNullsFirst,
    AscNullsLast,
    DescNullsFirst,
    DescNullsLast,
}

/// Represents an evaluation `Order By` operator; e.g. `ORDER BY a DESC NULLS LAST` in `SELECT a FROM t ORDER BY a DESC NULLS LAST`.
#[derive(Debug)]
pub(crate) struct EvalOrderBy {
    pub(crate) cmp: Vec<EvalOrderBySortCondition>,
}

impl EvalOrderBySortSpec {
    /// The order of two keys, as this sort condition orders them.
    fn compare(&self, l: &Value, r: &Value) -> Ordering {
        match self {
            EvalOrderBySortSpec::AscNullsFirst => {
                let wrap = NullSortedValue::<true, Value>;
                wrap(l).cmp(&wrap(r))
            }
            EvalOrderBySortSpec::AscNullsLast => {
                let wrap = NullSortedValue::<false, Value>;
                wrap(l).cmp(&wrap(r))
            }
            EvalOrderBySortSpec::DescNullsFirst => {
                let wrap = NullSortedValue::<false, Value>;
                wrap(r).cmp(&wrap(l))
            }
            EvalOrderBySortSpec::DescNullsLast => {
                let wrap = NullSortedValue::<true, Value>;
                wrap(r).cmp(&wrap(l))
            }
        }
    }
}

/// One row to sort. Each key is evaluated the first time the sort compares it, and then kept with whether it holds
/// a value of type JSON. So a key runs at most once per row, and only when the sort needs it, as it did when the
/// comparator evaluated it: a row the sort never compares, such as the only row, evaluates no key.
struct SortRow {
    value: Value,
    keys: Vec<OnceCell<(Value, bool)>>,
}

impl EvalOrderBy {
    /// Key `i` of `row`, evaluated the first time it is read, with whether it holds a value of type JSON.
    fn sort_key<'r>(&self, row: &'r SortRow, i: usize, ctx: &dyn EvalContext) -> &'r (Value, bool) {
        row.keys[i].get_or_init(|| {
            let tuple = row.value.as_datum_tuple_ref();
            let key = self.cmp[i].expr.evaluate(&tuple, ctx).into_owned();
            let json = key.contains_json();
            (key, json)
        })
    }
}

impl Evaluable for EvalOrderBy {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let input_value = take_input!(inputs[0].take(), ctx);

        let values: DatumLowerResult<Vec<_>> =
            input_value.into_iter().map(|v| v.into_lower()).collect();
        let values = match values {
            Ok(values) => values,
            Err(e) => {
                ctx.add_error(EvaluationError::IllegalState(format!(
                    "ORDER BY: the Ion literal cannot be read: {e}"
                )));
                return Missing;
            }
        };
        let mut rows: Vec<SortRow> = values
            .into_iter()
            .map(|value| SortRow {
                value,
                keys: self.cmp.iter().map(|_| OnceCell::new()).collect(),
            })
            .collect();
        // RFC 0107 doesn't specify how a value of type JSON compares. Two keys that are not NULL or MISSING, one
        // holding JSON, are refused when the sort compares them. The comparator still returns the existing total
        // order, because `sort_by` may panic on one that isn't total, and the refusal is recorded afterwards. A
        // later key is compared only between rows tied on the earlier ones.
        let refused = Cell::new(false);
        rows.sort_by(|l, r| {
            for (i, spec) in self.cmp.iter().enumerate() {
                let ((lk, lj), (rk, rj)) = (self.sort_key(l, i, ctx), self.sort_key(r, i, ctx));
                if (*lj || *rj) && lk.is_present() && rk.is_present() {
                    refused.set(true);
                }
                let order = spec.spec.compare(lk, rk);
                if order.is_ne() {
                    return order;
                }
            }
            Ordering::Equal
        });
        if refused.get() {
            refuse_json(ctx, feature::COMPARISON);
            return Missing;
        }
        Value::from(List::from_iter(rows.into_iter().map(|row| row.value)))
    }
}

/// Represents an evaluation `LIMIT` and/or `OFFSET` operator.
#[derive(Debug)]
pub(crate) struct EvalLimitOffset {
    pub(crate) limit: Option<Box<dyn EvalExpr>>,
    pub(crate) offset: Option<Box<dyn EvalExpr>>,
}

impl Evaluable for EvalLimitOffset {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let input_value = take_input!(inputs[0].take(), ctx);

        let empty_bindings = DatumTupleRef::Empty;

        let offset = match &self.offset {
            None => 0,
            Some(expr) => match expr.evaluate(&empty_bindings, ctx).as_ref() {
                Value::Integer(i) if *i >= 0 => *i as usize,
                _ => 0,
            },
        };

        let limit = match &self.limit {
            None => None,
            Some(expr) => match expr.evaluate(&empty_bindings, ctx).as_ref() {
                Value::Integer(i) => {
                    if *i >= 0 {
                        Some(*i as usize)
                    } else {
                        None
                    }
                }
                _ => None,
            },
        };

        let ordered = input_value.is_ordered();
        fn collect(values: impl Iterator<Item = Value>, ordered: bool) -> Value {
            match ordered {
                true => Value::from(values.collect::<List>()),
                false => Value::from(values.collect::<Bag>()),
            }
        }

        let offsetted = input_value.into_iter().skip(offset);
        match limit {
            Some(n) => collect(offsetted.take(n), ordered),
            None => collect(offsetted, ordered),
        }
    }
}

/// Represents an evaluation `SelectValue` operator; `SelectValue` implements `PartiQL` Core's
/// `SELECT VALUE` clause semantics. For `SelectValue` operational semantics, see section `6.1` of
/// [PartiQL Specification — August 1, 2019](https://partiql.org/assets/PartiQL-Specification.pdf).
#[derive(Debug)]
pub(crate) struct EvalSelectValue {
    pub(crate) expr: Box<dyn EvalExpr>,
}

impl EvalSelectValue {
    pub(crate) fn new(expr: Box<dyn EvalExpr>) -> Self {
        EvalSelectValue { expr }
    }
}

impl Evaluable for EvalSelectValue {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let input_value = take_input!(inputs[0].take(), ctx);

        let ordered = input_value.is_ordered();

        let values = input_value.into_iter().map(|v| {
            let v_as_tuple = v.as_datum_tuple_ref();
            self.expr.evaluate(&v_as_tuple, ctx).into_owned()
        });

        match ordered {
            true => Value::from(values.collect::<List>()),
            false => Value::from(values.collect::<Bag>()),
        }
    }
}

/// Represents an evaluation `Project` operator; for a given bag of input binding tuples as input
/// the `Project` selects attributes as specified by expressions in `exprs`. For `Project`
/// operational semantics, see section `6` of
/// [PartiQL Specification — August 1, 2019](https://partiql.org/assets/PartiQL-Specification.pdf).
pub(crate) struct EvalSelect {
    pub(crate) exprs: Vec<(String, Box<dyn EvalExpr>)>,
}

impl EvalSelect {
    pub(crate) fn new(exprs: Vec<(String, Box<dyn EvalExpr>)>) -> Self {
        EvalSelect { exprs }
    }
}

impl Debug for EvalSelect {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "SELECT ")?;
        let mut sep = "";
        for (alias, expr) in &self.exprs {
            write!(f, "{sep}")?;
            expr.fmt(f)?;
            write!(f, " AS {alias}")?;
            sep = ", ";
        }

        Ok(())
    }
}

impl Evaluable for EvalSelect {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let input_value = take_input!(inputs[0].take(), ctx);

        let ordered = input_value.is_ordered();

        let values = input_value.into_iter().map(|v| {
            let v_as_tuple = v.as_datum_tuple_ref();

            let tuple_pairs = self.exprs.iter().filter_map(|(alias, expr)| {
                let evaluated_val = expr.evaluate(&v_as_tuple, ctx);
                match evaluated_val.as_ref() {
                    Missing => None,
                    _ => Some((alias.as_str(), evaluated_val.into_owned())),
                }
            });

            tuple_pairs.collect::<Tuple>()
        });

        match ordered {
            true => Value::from(values.collect::<List>()),
            false => Value::from(values.collect::<Bag>()),
        }
    }
}

/// Represents an evaluation `ProjectAll` operator; `ProjectAll` implements SQL's `SELECT *`
/// semantics.
#[derive(Debug, Default)]
pub(crate) struct EvalSelectAll {
    pub(crate) passthrough: bool,
}

impl EvalSelectAll {
    pub(crate) fn new(passthrough: bool) -> Self {
        Self { passthrough }
    }
}

impl Evaluable for EvalSelectAll {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let input_value = take_input!(inputs[0].take(), ctx);

        let ordered = input_value.is_ordered();

        let values = input_value.into_iter().map(|val| {
            if self.passthrough {
                val.coerce_into_tuple()
            } else {
                val.coerce_into_tuple()
                    .into_values()
                    .flat_map(|v| v.coerce_into_tuple().into_pairs())
                    .collect::<Tuple>()
            }
        });

        match ordered {
            true => Value::from(values.collect::<List>()),
            false => Value::from(values.collect::<Bag>()),
        }
    }
}

/// Represents an evaluation `ExprQuery` operator; in `PartiQL` as opposed to SQL, the following
/// expression by its own is valid: `2 * 2`. Considering this, evaluation plan designates an operator
/// for evaluating such stand-alone expressions.
#[derive(Debug)]
pub(crate) struct EvalExprQuery {
    pub(crate) expr: Box<dyn EvalExpr>,
}

impl EvalExprQuery {
    pub(crate) fn new(expr: Box<dyn EvalExpr>) -> Self {
        EvalExprQuery { expr }
    }
}

impl Evaluable for EvalExprQuery {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let input = inputs[0].take().unwrap_or(Value::Null);
        let input = input.as_tuple_ref();
        let input = input.as_ref();
        let input = DatumTupleRef::Tuple(input);
        self.expr.evaluate(&input, ctx).into_owned()
    }
}

/// Records the refusal of a comparison if any of `values` holds a value of type JSON at any depth, and says so. RFC
/// 0107 doesn't specify how a value of type JSON compares, so every site that compares rows or keys refuses it,
/// fatal in both modes, and the operator stops.
fn refuse_json_rows<'v>(
    values: impl IntoIterator<Item = &'v Value>,
    ctx: &dyn EvalContext,
) -> bool {
    if values.into_iter().any(Value::contains_json) {
        refuse_json(ctx, feature::COMPARISON);
        true
    } else {
        false
    }
}

/// Represents an SQL `DISTINCT` operator, e.g. in `SELECT DISTINCT a FROM t`.
#[derive(Debug, Default)]
pub(crate) struct EvalDistinct {}

impl EvalDistinct {
    pub(crate) fn new() -> Self {
        Self::default()
    }
}

impl Evaluable for EvalDistinct {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let input_value = take_input!(inputs[0].take(), ctx);
        let ordered = input_value.is_ordered();

        // DISTINCT tells rows apart by comparing them, which RFC 0107 doesn't specify for JSON
        if refuse_json_rows(input_value.iter(), ctx) {
            return Missing;
        }
        let values = distinct(input_value);
        match ordered {
            true => Value::from(values.collect::<List>()),
            false => Value::from(values.collect::<Bag>()),
        }
    }
}

/// Represents an operator that captures the output of a (sub)query in the plan.
pub(crate) struct EvalSink {}

impl Evaluable for EvalSink {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], _ctx: &dyn EvalContext) -> Value {
        inputs[0].take().unwrap_or(Missing)
    }
}

impl Debug for EvalSink {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "SINK")
    }
}

/// Represents an evaluation operator for sub-queries, e.g. `SELECT a FROM b` in
/// `SELECT b.c, (SELECT a FROM b) FROM books AS b`.
#[derive(Debug)]
pub(crate) struct EvalSubQueryExpr {
    pub(crate) plan: Rc<RefCell<EvalPlan>>,
    /// The names that the subquery, or one inside it, reads from outside it. A run binds only these.
    outer_names: Vec<BindingsName<'static>>,
}

impl EvalSubQueryExpr {
    pub(crate) fn new(plan: EvalPlan, outer_names: Vec<BindingsName<'static>>) -> Self {
        EvalSubQueryExpr {
            plan: Rc::new(RefCell::new(plan)),
            outer_names,
        }
    }
}

impl EvalExpr for EvalSubQueryExpr {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        let value = {
            let nested_ctx = SubqueryContext {
                vars: bindings.tuple_fields_named(&self.outer_names),
                parent: ctx,
            };

            let plan = RefCell::borrow(&self.plan);

            match plan.execute(&nested_ctx) {
                Ok(evaluated) => evaluated.result,
                Err(err) => {
                    for e in err.errors {
                        ctx.add_error(e);
                    }
                    Missing
                }
            }
        };
        Cow::Owned(value)
    }
}

///
/// Coercion function F for bag operators described in RFC-0007
/// - `F(absent_value`) -> << >>
/// - `F(scalar_value`) -> << `scalar_value` >> # singleton bag
/// - `F(tuple_value`)  -> << `tuple_value` >>  # singleton bag, see future extensions
/// - `F(array_value`)  -> `bag_value`          # discard ordering
/// - `F(bag_value`)    -> `bag_value`          # identity
///
/// In strict mode a value that is no collection is an error, as in PLK.
#[inline]
fn bagop_iter(v: Value, strict: bool, ctx: &dyn EvalContext) -> ValueIntoIterator {
    // An SQL/JSON array is iterated, as `FROM` iterates it, and any other value of type JSON is TYPE_UNEXPECTED
    // in strict mode, as in PLK.
    match json_array_elements(&v) {
        Some(Ok(elements)) => return Value::from(List::from(elements)).into_iter(),
        Some(Err(e)) => {
            ctx.add_error(EvaluationError::Json(e));
            return ValueIntoIterator::Single(None);
        }
        None => {}
    }
    match v {
        Value::Json(_) if strict => {
            ctx.add_error(EvaluationError::Json(JsonError::type_unexpected(
                "JSON",
                COLLECTION_TYPES,
            )));
            ValueIntoIterator::Single(None)
        }
        v if strict && !is_collection(&v) => {
            wrong_type(ctx, "a set operator", "a collection", &v);
            ValueIntoIterator::Single(None)
        }
        Value::Null | Value::Missing => ValueIntoIterator::Single(None),
        other => other.into_iter(),
    }
}

/// Represents the `OUTER UNION` bag operator.
#[derive(Debug, PartialEq)]
pub(crate) struct EvalOuterUnion {
    pub(crate) setq: SetQuantifier,
    pub(crate) strict: bool,
}

impl EvalOuterUnion {
    pub(crate) fn new(setq: SetQuantifier) -> Self {
        EvalOuterUnion {
            setq,
            strict: false,
        }
    }

    /// This operator, in strict mode when `strict` is set.
    pub(crate) fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }
}

impl Evaluable for EvalOuterUnion {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let lhs = bagop_iter(inputs[0].take().unwrap_or(Missing), self.strict, ctx);
        let rhs = bagop_iter(inputs[1].take().unwrap_or(Missing), self.strict, ctx);
        let chained = lhs.chain(rhs);
        let vals = match self.setq {
            SetQuantifier::All => chained.collect_vec(),
            SetQuantifier::Distinct => {
                // Removing duplicates compares rows, which RFC 0107 doesn't specify for JSON
                let rows = chained.collect_vec();
                if refuse_json_rows(rows.iter(), ctx) {
                    return Missing;
                }
                distinct(rows).collect_vec()
            }
        };
        Value::from(Bag::from(vals))
    }
}

/// Represents the `OUTER INTERSECT` bag operator.
#[derive(Debug, PartialEq)]
pub(crate) struct EvalOuterIntersect {
    pub(crate) setq: SetQuantifier,
    pub(crate) strict: bool,
}

impl EvalOuterIntersect {
    pub(crate) fn new(setq: SetQuantifier) -> Self {
        EvalOuterIntersect {
            setq,
            strict: false,
        }
    }

    /// This operator, in strict mode when `strict` is set.
    pub(crate) fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }
}

impl Evaluable for EvalOuterIntersect {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let lhs = bagop_iter(inputs[0].take().unwrap_or(Missing), self.strict, ctx).collect_vec();
        let rhs = bagop_iter(inputs[1].take().unwrap_or(Missing), self.strict, ctx).collect_vec();
        // Matching rows compares them, which RFC 0107 doesn't specify for JSON
        if refuse_json_rows(lhs.iter().chain(&rhs), ctx) {
            return Missing;
        }
        let bag: Bag = match self.setq {
            SetQuantifier::All => {
                let mut lhs = lhs.iter().map(Row::new).counts();
                let both = rhs
                    .iter()
                    .filter(|elem| match lhs.get_mut(&Row::new(*elem)) {
                        Some(count) if *count > 0 => {
                            *count -= 1;
                            true
                        }
                        _ => false,
                    });
                both.cloned().collect()
            }
            SetQuantifier::Distinct => {
                let lhs: FxHashSet<_> = lhs.iter().map(Row::new).collect();
                let both = rhs.iter().filter(|elem| lhs.contains(&Row::new(*elem)));
                both.unique_by(|elem| Row::new(*elem)).cloned().collect()
            }
        };
        Value::from(bag)
    }
}

/// Represents the `OUTER EXCEPT` bag operator.
#[derive(Debug, PartialEq)]
pub(crate) struct EvalOuterExcept {
    pub(crate) setq: SetQuantifier,
    pub(crate) strict: bool,
}

impl EvalOuterExcept {
    pub(crate) fn new(setq: SetQuantifier) -> Self {
        EvalOuterExcept {
            setq,
            strict: false,
        }
    }

    /// This operator, in strict mode when `strict` is set.
    pub(crate) fn with_strict(mut self, strict: bool) -> Self {
        self.strict = strict;
        self
    }
}

impl Evaluable for EvalOuterExcept {
    fn evaluate(&self, mut inputs: [Option<Value>; 2], ctx: &dyn EvalContext) -> Value {
        let lhs = bagop_iter(inputs[0].take().unwrap_or(Missing), self.strict, ctx).collect_vec();
        let rhs = bagop_iter(inputs[1].take().unwrap_or(Missing), self.strict, ctx).collect_vec();
        // Matching rows compares them, which RFC 0107 doesn't specify for JSON
        if refuse_json_rows(lhs.iter().chain(&rhs), ctx) {
            return Missing;
        }
        let mut exclude = rhs.iter().map(Row::new).counts();
        let vals = match self.setq {
            // Each row of `rhs` takes away one that is equal
            SetQuantifier::All => lhs
                .iter()
                .filter(|elem| match exclude.get_mut(&Row::new(*elem)) {
                    Some(count) if *count > 0 => {
                        *count -= 1;
                        false
                    }
                    _ => true,
                })
                .cloned()
                .collect_vec(),
            // and here all of them (SQL:2023 part 2, 7.17)
            SetQuantifier::Distinct => lhs
                .iter()
                .filter(|elem| !exclude.contains_key(&Row::new(*elem)))
                .unique_by(|elem| Row::new(*elem))
                .cloned()
                .collect_vec(),
        };
        Value::from(Bag::from(vals))
    }
}

/// Indicates if a set should be reduced to its distinct elements or not.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(crate) enum SetQuantifier {
    All,
    Distinct,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_input_taken_many_times_gives_what_it_gives_one_at_a_time() {
        let funcs: [&dyn AggregateFunction; 5] = [&Sum {}, &Avg {}, &Min {}, &Max {}, &Count {}];
        for rows in [
            vec![
                (Value::from(3), 2),
                (Value::from(-7), 5),
                (Value::from(0), 1),
            ],
            vec![(Value::from(i64::MAX), 3), (Value::from(i64::MIN), 7)],
            vec![(Value::from(i64::MIN), 5), (Value::from(i64::MAX), 5)],
        ] {
            for func in funcs {
                let (mut once, mut many) = (None, None);
                for (input, times) in &rows {
                    for _ in 0..*times {
                        func.next_value(input, &mut once);
                    }
                    func.next_repeated(input, *times, &mut many);
                }
                let result = |state| format!("{:?}", func.finalize(state));
                assert_eq!(result(many), result(once), "{func:?} of {rows:?}");
            }
        }
    }

    /// With a step for each time, this test would not end.
    #[test]
    fn an_input_taken_very_many_times_is_one_step_or_an_error() {
        let (int, float, bool) = (Value::from(2), Value::from(0.1), Value::from(true));
        for (func, inputs, taken) in [
            (&Sum {} as &dyn AggregateFunction, vec![&int], true),
            (&Avg {}, vec![&int], true),
            (&Count {}, vec![&float], true),
            (&Min {}, vec![&float], true),
            (&Max {}, vec![&float], true),
            (&Any {}, vec![&bool], true),
            (&Every {}, vec![&bool], true),
            (&Sum {}, vec![&float], false),
            (&Avg {}, vec![&float], false),
            (&Sum {}, vec![&float, &int], false),
        ] {
            let mut state = None;
            if let [first, _] = inputs[..] {
                func.next_value(first, &mut state);
            }
            func.next_repeated(inputs[inputs.len() - 1], i64::MAX, &mut state);
            let result = func.finalize(state);
            assert_eq!(result.is_ok(), taken, "{func:?} of {inputs:?}: {result:?}");
        }
    }

    #[test]
    fn a_count_out_of_range_is_an_error() {
        let one = Value::from(1);
        for func in [&Count {} as &dyn AggregateFunction, &Avg {}] {
            let mut state = None;
            func.next_repeated(&one, i64::MAX, &mut state);
            func.next_repeated(&one, 2, &mut state);
            let error = func.finalize(state).expect_err("an error");
            assert!(matches!(error, EvaluationError::TotalOutOfRange));
        }
    }
}
