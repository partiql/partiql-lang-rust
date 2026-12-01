//! The builtin aggregation overloads, in registration order.

use super::specific_name;
use super::types::*;
use crate::typed::routine::{AggOverload, FixedAggOverload, RoutineSignature};
use partiql_types::PartiqlShape;
use std::sync::Arc;

/// `name(arg0) -> returns`.
fn agg(name: &str, param: PartiqlShape, returns: PartiqlShape) -> Arc<dyn AggOverload> {
    let overload = FixedAggOverload::new(RoutineSignature::with_types(name, [param], returns));
    let specific = specific_name(overload.signature());
    Arc::new(overload.with_specific(specific))
}

/// The aggregation overloads, in registration order.
pub(super) fn aggregations() -> Vec<Arc<dyn AggOverload>> {
    // The exact numeric types the overloads declare for any precision and scale.
    let numeric_any = || numeric(38, 19);
    let decimal_any = || decimal(38, 19);

    let mut a: Vec<Arc<dyn AggOverload>> = Vec::with_capacity(43);
    a.push(agg("any", bool_(), bool_()));

    // AVG of an exact number is a DECIMAL(38,19); of an approximate number, a DOUBLE.
    for t in [tinyint(), smallint(), integer(), bigint(), numeric_any()] {
        a.push(agg("avg", t, decimal_any()));
    }
    a.push(agg("avg", decimal_any(), decimal_any()));
    a.push(agg("avg", real(), double()));
    a.push(agg("avg", double(), double()));
    a.push(agg("avg", dynamic(), dynamic()));

    a.push(agg("count", dynamic(), bigint()));
    a.push(agg("every", bool_(), bool_()));
    a.push(agg("every", dynamic(), bool_()));

    // MAX and MIN have the argument's type.
    for name in ["max", "min"] {
        for t in [
            tinyint(),
            smallint(),
            integer(),
            bigint(),
            numeric_any(),
            decimal_any(),
            real(),
            double(),
            dynamic(),
        ] {
            a.push(agg(name, t.clone(), t));
        }
    }

    a.push(agg("some", bool_(), bool_()));
    a.push(agg("some", dynamic(), bool_()));

    // SUM of a small integer is a BIGINT; of a BIGINT or DECIMAL, a DECIMAL(38,19).
    for t in [tinyint(), smallint(), integer()] {
        a.push(agg("sum", t, bigint()));
    }
    a.push(agg("sum", bigint(), decimal_any()));
    a.push(agg("sum", numeric_any(), numeric_any()));
    a.push(agg("sum", decimal_any(), decimal_any()));
    a.push(agg("sum", real(), real()));
    a.push(agg("sum", double(), double()));
    a.push(agg("sum", dynamic(), dynamic()));

    // The group of a GROUP BY ... GROUP AS.
    a.push(agg("group_as", dynamic(), dynamic()));
    a
}
