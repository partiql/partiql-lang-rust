//! The builtin scalar function overloads, in registration order.

use super::computed::{overload as computed, Rule};
use super::diadic::{DiadicOperator, Op};
use super::types::*;
use super::{hidden, specific_name};
use crate::typed::routine::{
    FixedFnOverload, FnOverload, RoutineOverloadSignature, RoutineSignature,
};
use partiql_types::{IntervalQualifier as Q, PartiqlShape};
use std::sync::Arc;

/// An overload with one instance, given its specific name.
fn fixed(instance: RoutineSignature) -> Arc<dyn FnOverload> {
    let overload = FixedFnOverload::new(instance);
    let specific = specific_name(overload.signature());
    Arc::new(overload.with_specific(specific))
}

/// A function written by name, with named parameters.
fn named<const N: usize>(
    name: &str,
    params: [(&str, PartiqlShape); N],
    returns: PartiqlShape,
) -> Arc<dyn FnOverload> {
    fixed(sig(name, params, returns))
}

/// A function or operator under its hidden name, with parameters `arg0`, `arg1`, ...
fn hidden_fn<const N: usize>(
    name: &str,
    params: [PartiqlShape; N],
    returns: PartiqlShape,
) -> Arc<dyn FnOverload> {
    fixed(RoutineSignature::with_types(hidden(name), params, returns))
}

/// As [`hidden_fn`], with the given null-call and missing-call flags.
fn hidden_flags<const N: usize>(
    name: &str,
    params: [PartiqlShape; N],
    returns: PartiqlShape,
    null_call: bool,
    missing_call: bool,
) -> Arc<dyn FnOverload> {
    fixed(
        RoutineSignature::with_types(hidden(name), params, returns)
            .with_null_call(null_call)
            .with_missing_call(missing_call),
    )
}

fn op(op: Op, name: &str) -> Arc<dyn FnOverload> {
    Arc::new(DiadicOperator::new(op, &hidden(name)))
}

fn c(rule: Rule, name: &str) -> Arc<dyn FnOverload> {
    Arc::new(computed(rule, name))
}

fn interval_ym_max() -> PartiqlShape {
    interval(Q::YearToMonth, INTERVAL_MAX_PRECISION, 0)
}

fn interval_dt_max() -> PartiqlShape {
    interval(Q::DayToSecond, INTERVAL_MAX_PRECISION, NANO_MAX_PRECISION)
}

/// `NUMERIC` and `DECIMAL` of precision 38 and scale 19, the types of the numeric overloads
/// that are declared for any precision and scale.
fn numeric_any() -> PartiqlShape {
    numeric(38, 19)
}

fn decimal_any() -> PartiqlShape {
    decimal(38, 19)
}

/// `date_add_<field>(interval, datetime)` over `INTEGER` and `BIGINT` amounts, in the order
/// (INTEGER, a), (INTEGER, b), (BIGINT, a), (BIGINT, b).
fn date_add(out: &mut Vec<Arc<dyn FnOverload>>, field: &str, a: PartiqlShape, b: PartiqlShape) {
    let name = format!("date_add_{field}");
    for amount in [integer(), bigint()] {
        for datetime in [a.clone(), b.clone()] {
            out.push(hidden_fn(
                &name,
                [amount.clone(), datetime.clone()],
                datetime,
            ));
        }
    }
}

/// `date_diff_<field>(datetime1, datetime2)` for each of `types`.
fn date_diff(out: &mut Vec<Arc<dyn FnOverload>>, field: &str, types: Vec<PartiqlShape>) {
    let name = format!("date_diff_{field}");
    for t in types {
        out.push(hidden_fn(&name, [t.clone(), t], bigint()));
    }
}

/// `extract_<field>(datetime)` for each of `types`.
fn extract(
    out: &mut Vec<Arc<dyn FnOverload>>,
    field: &str,
    types: Vec<PartiqlShape>,
    returns: PartiqlShape,
) {
    let name = format!("extract_{field}");
    for t in types {
        out.push(hidden_fn(&name, [t], returns.clone()));
    }
}

/// `is_<type>(value)`.
fn is_type(name: &str) -> Arc<dyn FnOverload> {
    hidden_fn(&format!("is_{name}"), [dynamic()], bool_())
}

/// `coll_<agg>_<set>(value: BAG<DYNAMIC>) -> DYNAMIC`, an aggregation over a collection value: declared
/// under its hidden name, while its one instance has the unhidden name.
#[derive(Debug)]
struct CollectionAggregation {
    signature: RoutineOverloadSignature,
    specific: String,
    instance: RoutineSignature,
}

impl CollectionAggregation {
    fn new(name: &str) -> Self {
        let signature = RoutineOverloadSignature::new(hidden(name), vec![bag()]);
        CollectionAggregation {
            specific: specific_name(&signature),
            signature,
            instance: sig(name, [("value", bag())], dynamic()),
        }
    }
}

impl FnOverload for CollectionAggregation {
    fn signature(&self) -> &RoutineOverloadSignature {
        &self.signature
    }

    fn specific(&self) -> &str {
        &self.specific
    }

    fn instance(&self, args: &[PartiqlShape]) -> Option<RoutineSignature> {
        (args.len() == 1).then(|| self.instance.clone())
    }
}

/// The scalar function overloads, in registration order.
pub(super) fn functions() -> Vec<Arc<dyn FnOverload>> {
    let mut f: Vec<Arc<dyn FnOverload>> = Vec::with_capacity(200);

    // ABS
    for t in [
        tinyint(),
        smallint(),
        integer(),
        bigint(),
        numeric_any(),
        real(),
        double(),
    ] {
        f.push(named("abs", [("value", t.clone())], t));
    }
    // The DECIMAL overload is declared with a result of precision 39, one above its parameter.
    f.push(named("abs", [("value", decimal_any())], decimal(39, 19)));
    for t in [interval_ym_max(), interval_dt_max()] {
        f.push(named("abs", [("value", t.clone())], t));
    }

    f.push(hidden_flags(
        "and",
        [bool_(), bool_()],
        bool_(),
        false,
        false,
    ));
    f.push(c(Rule::Between, "between"));
    f.push(c(Rule::Overlaps, "overlaps"));
    f.push(c(Rule::TextLength, "bit_length"));
    f.push(op(Op::BitwiseAnd, "bitwise_and"));
    for t in [bag(), array(), struct_(), map_string_dynamic()] {
        f.push(named("cardinality", [("container", t)], integer()));
    }
    f.push(c(Rule::TextLength, "char_length"));

    // Aggregations over a collection value (`SELECT VALUE` over a bag): COLL_<AGG>.
    for set in ["all", "distinct"] {
        for agg in ["any", "avg", "count", "every", "max", "min", "some", "sum"] {
            f.push(Arc::new(CollectionAggregation::new(&format!(
                "coll_{agg}_{set}"
            ))));
        }
    }
    f.push(c(Rule::Concat, "concat"));

    f.push(hidden_fn("current_date", [], date()));
    f.push(hidden_fn("current_user", [], string()));

    date_add(&mut f, "day", date(), timestamp(6));
    date_add(&mut f, "hour", time(6), timestamp(6));
    date_add(&mut f, "minute", time(6), timestamp(6));
    date_add(&mut f, "month", date(), timestamp(6));
    date_add(&mut f, "second", time(6), timestamp(6));
    date_add(&mut f, "year", date(), timestamp(6));

    let tz = timestampz_unspecified;
    date_diff(&mut f, "day", vec![date(), timestamp(6), tz()]);
    for field in ["hour", "minute", "second"] {
        date_diff(&mut f, field, vec![time(6), timez(6), timestamp(6), tz()]);
    }
    date_diff(&mut f, "year", vec![date(), timestamp(6), tz()]);
    date_diff(&mut f, "month", vec![date(), timestamp(6), tz()]);

    f.push(op(Op::Divide, "divide"));
    f.push(hidden_flags(
        "eq",
        [dynamic(), dynamic()],
        bool_(),
        true,
        false,
    ));

    let day = || interval(Q::Day, 6, 0);
    let year = || interval(Q::Year, 6, 0);
    let int = integer;
    extract(&mut f, "day", vec![date(), timestamp(6), day()], int());
    extract(&mut f, "hour", vec![time(6), timestamp(6), day()], int());
    extract(&mut f, "minute", vec![time(6), timestamp(6), day()], int());
    extract(&mut f, "month", vec![date(), timestamp(6), year()], int());
    extract(
        &mut f,
        "second",
        vec![time(9), timestamp(6), day()],
        decimal(11, 9),
    );
    extract(
        &mut f,
        "timezone_hour",
        vec![timez(6), timestampz(6)],
        int(),
    );
    extract(
        &mut f,
        "timezone_minute",
        vec![timez(6), timestampz(6)],
        int(),
    );
    extract(&mut f, "year", vec![date(), timestamp(6), year()], int());

    f.push(op(Op::Comparison, "gt"));
    f.push(op(Op::Comparison, "gte"));
    // `x IN collection` and SQL's `x IN (subquery)`, which see absent values themselves.
    for name in ["in_collection", "sql_in_collection"] {
        f.push(hidden_flags(
            name,
            [dynamic(), bag()],
            bool_(),
            false,
            false,
        ));
    }

    // IS TRUE, IS FALSE, IS UNKNOWN see absent values themselves.
    for name in ["is_true", "is_false", "is_unknown"] {
        f.push(hidden_flags(name, [bool_()], bool_(), false, false));
    }
    // IS <type>: the type parameters, if any, precede the value.
    f.push(hidden_flags("is_any", [dynamic()], bool_(), true, true));
    for name in ["bag", "binary", "blob", "bool", "byte"] {
        f.push(is_type(name));
    }
    f.push(hidden_fn("is_char", [integer(), dynamic()], bool_()));
    f.push(is_type("char"));
    f.push(is_type("clob"));
    f.push(is_type("date"));
    f.push(hidden_fn(
        "is_decimal",
        [integer(), integer(), dynamic()],
        bool_(),
    ));
    for name in [
        "decimal", "float32", "float64", "int", "int16", "int32", "int64", "int8", "interval",
        "list",
    ] {
        f.push(is_type(name));
    }
    f.push(hidden_fn(
        "is_map",
        [integer(), integer(), dynamic()],
        bool_(),
    ));
    // IS MISSING and IS NULL see absent values themselves.
    f.push(fixed(
        sig(&hidden("is_missing"), [("value", dynamic())], bool_())
            .with_null_call(false)
            .with_missing_call(false),
    ));
    f.push(hidden_flags("is_null", [dynamic()], bool_(), false, false));
    f.push(hidden_fn("is_string", [integer(), dynamic()], bool_()));
    f.push(is_type("string"));
    f.push(is_type("struct"));
    f.push(hidden_fn(
        "is_time",
        [bool_(), integer(), dynamic()],
        bool_(),
    ));
    f.push(is_type("time"));
    f.push(hidden_fn(
        "is_timestamp",
        [bool_(), integer(), dynamic()],
        bool_(),
    ));
    f.push(is_type("timestamp"));

    f.push(c(Rule::Like, "like"));
    f.push(c(Rule::LikeEscape, "like_escape"));
    f.push(c(Rule::CaseFold, "lower"));
    f.push(op(Op::Comparison, "lt"));
    f.push(op(Op::Comparison, "lte"));
    f.push(op(Op::Minus, "minus"));
    // MOD is written by name, so it is not hidden.
    f.push(Arc::new(DiadicOperator::new(Op::Modulo, "mod")));

    // Unary minus.
    for t in [
        tinyint(),
        smallint(),
        integer(),
        bigint(),
        numeric_any(),
        real(),
        double(),
        decimal_any(),
    ] {
        f.push(hidden_fn("neg", [t.clone()], t));
    }
    // NOT is null-call but sees MISSING itself.
    f.push(fixed(
        sig(&hidden("not"), [("value", dynamic())], bool_())
            .with_null_call(true)
            .with_missing_call(false),
    ));
    f.push(hidden_flags(
        "or",
        [bool_(), bool_()],
        bool_(),
        false,
        false,
    ));
    f.push(c(Rule::TextLength, "octet_length"));
    f.push(op(Op::Plus, "plus"));
    // Unary plus.
    for t in [
        tinyint(),
        smallint(),
        integer(),
        bigint(),
        numeric_any(),
        real(),
        double(),
        decimal_any(),
    ] {
        f.push(hidden_fn("pos", [t.clone()], t));
    }
    f.push(c(Rule::Position, "position"));

    f.push(c(Rule::Substring, "substring"));
    f.push(c(Rule::SubstringFor, "substring"));

    f.push(op(Op::Times, "times"));
    f.push(c(Rule::Trim, "trim"));
    f.push(c(Rule::TrimChars, "trim_chars"));
    f.push(c(Rule::Trim, "trim_leading"));
    f.push(c(Rule::TrimChars, "trim_leading_chars"));
    f.push(c(Rule::Trim, "trim_trailing"));
    f.push(c(Rule::TrimChars, "trim_trailing_chars"));
    f.push(c(Rule::CaseFold, "upper"));

    f.push(named("utcnow", [], timestampz(6)));

    // Functions that are not in SQL.
    for t in [bag(), array(), struct_(), map_string_dynamic()] {
        f.push(named("exists", [("container", t)], bool_()));
    }
    for t in [bag(), array(), struct_(), map_string_dynamic()] {
        f.push(named("size", [("container", t)], integer()));
    }
    f.push(named("map_keys", [("map", map_string_dynamic())], bag()));
    f.push(named("map_values", [("map", map_string_dynamic())], bag()));
    f.push(named(
        "map_entries",
        [("map", map_string_dynamic())],
        array(),
    ));
    f.push(c(Rule::MapContainsKey, "map_contains_key"));
    f.push(c(Rule::MapGet, "map_get"));

    f.push(c(Rule::Replace, "replace"));
    f.push(c(Rule::Split, "split"));
    f
}
