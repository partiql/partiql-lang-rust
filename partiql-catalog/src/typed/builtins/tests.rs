//! Tests of the builtin routines: the registry (counts, names, lookup), the declared
//! signatures, and sampled instance tables of the operators and the computed functions.

use super::types::*;
use crate::typed::{
    hidden_routine_name, AggOverload, FnOverload, IdentPart, Identifier, RoutineCatalog,
    RoutineSignature, Session, SystemCatalog, TypedCatalog, HIDDEN_ROUTINE_PREFIX,
};
use partiql_types::{
    IntervalQualifier as Q, MapType, PartiqlShape, ShapeKind, Static, StructType, TypeParams,
};
use std::collections::HashSet;
use std::sync::Arc;

// ---------------------------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------------------------

/// A shape as its kind and parameters, with `{P}` (and `{L}`, `{S}`, `{F}`) for a parameter
/// flagged as unspecified.
fn r(shape: &PartiqlShape) -> String {
    let s = match shape {
        PartiqlShape::Dynamic => return "DYNAMIC".into(),
        PartiqlShape::Undefined => return "UNKNOWN".into(),
        PartiqlShape::AnyOf(_) => return "ANY_OF".into(),
        PartiqlShape::Static(s) => s,
        _ => return format!("{shape:?}"),
    };
    let base = match s.ty() {
        Static::Bool => "BOOL".into(),
        Static::Int8 => "TINYINT".into(),
        Static::Int16 => "SMALLINT".into(),
        Static::Int32 => "INTEGER".into(),
        Static::Int64 => "BIGINT".into(),
        Static::DecimalP(p, sc) => format!("DECIMAL({p},{sc})"),
        Static::NumericP(p, sc) => format!("NUMERIC({p},{sc})"),
        Static::Float32 => "REAL".into(),
        Static::Float64 => "DOUBLE".into(),
        Static::StringFixed(n) => format!("CHAR({n})"),
        Static::StringVarying(n) => format!("VARCHAR({n})"),
        Static::String => "STRING".into(),
        Static::Clob(n) => format!("CLOB({n})"),
        Static::Blob(n) => format!("BLOB({n})"),
        Static::Date => "DATE".into(),
        Static::Time(p) => format!("TIME({p})"),
        Static::TimeTz(p) => format!("TIMEZ({p})"),
        Static::Timestamp(p) => format!("TIMESTAMP({p})"),
        Static::TimestampTz(p) => format!("TIMESTAMPZ({p})"),
        Static::Interval(i) => format!(
            "INTERVAL {:?}({},{})",
            i.qualifier(),
            i.precision(),
            i.fractional_precision()
        ),
        Static::Bag(b) => format!("BAG<{}>", r(b.element_type())),
        Static::Array(a) => format!("ARRAY<{}>", r(a.element_type())),
        Static::Map(m) => format!("MAP<{},{}>", r(m.key_type()), r(m.value_type())),
        Static::Struct(st) if st.is_closed() => "ROW".into(),
        Static::Struct(_) => "STRUCT".into(),
        Static::Variant(_) => "VARIANT".into(),
        Static::Json => "JSON".into(),
        other => format!("{other:?}"),
    };
    let p = s.params();
    let flags: String = [
        (p.unspecified_length, 'L'),
        (p.unspecified_precision, 'P'),
        (p.unspecified_scale, 'S'),
        (p.unspecified_fractional_precision, 'F'),
    ]
    .iter()
    .filter(|(set, _)| *set)
    .map(|(_, c)| *c)
    .collect();
    if flags.is_empty() {
        base
    } else {
        format!("{base}{{{flags}}}")
    }
}

/// An instance as `(name: TYPE, ...) -> TYPE`, followed by its null-call and missing-call flags
/// when either is off.
fn ri(sig: &RoutineSignature) -> String {
    let params: Vec<String> = sig
        .parameters()
        .iter()
        .map(|p| format!("{}: {}", p.name(), r(p.ty())))
        .collect();
    let mut out = format!("({}) -> {}", params.join(", "), r(sig.returns()));
    if !(sig.is_null_call() && sig.is_missing_call()) {
        out.push_str(&format!(
            " nc={} mc={}",
            sig.is_null_call(),
            sig.is_missing_call()
        ));
    }
    out
}

fn system() -> SystemCatalog {
    SystemCatalog::default()
}

fn functions(name: &str) -> Vec<Arc<dyn FnOverload>> {
    system().get_functions(&Session::empty(), name)
}

/// The one overload named `name` (a hidden name if `hidden`).
fn one(name: &str, hidden: bool) -> Arc<dyn FnOverload> {
    let name = if hidden {
        hidden_routine_name(name)
    } else {
        name.to_string()
    };
    let found = functions(&name);
    assert_eq!(found.len(), 1, "{name}");
    found[0].clone()
}

/// The overload `name`'s instance for `args`, rendered, or `NONE`.
fn inst(f: &Arc<dyn FnOverload>, args: &[PartiqlShape]) -> String {
    match f.instance(args) {
        Some(sig) => {
            assert_eq!(sig.name(), instance_name(f.signature().name()));
            ri(&sig)
        }
        None => "NONE".into(),
    }
}

/// The name an instance of the routine `name` has: the routine's own name, except that the
/// collection aggregations (`coll_<agg>_<set>`) are declared under a hidden name and
/// instantiated under the unhidden one.
fn instance_name(name: &str) -> String {
    match name.strip_prefix(HIDDEN_ROUTINE_PREFIX) {
        Some(rest) if collection_aggregations().iter().any(|c| c == rest) => rest.to_string(),
        _ => name.to_string(),
    }
}

/// The sixteen collection aggregations, `coll_<agg>_<set>`.
fn collection_aggregations() -> Vec<String> {
    let mut out = vec![];
    for set in ["all", "distinct"] {
        for agg in ["any", "avg", "count", "every", "max", "min", "some", "sum"] {
            out.push(format!("coll_{agg}_{set}"));
        }
    }
    out
}

fn u() -> PartiqlShape {
    PartiqlShape::Undefined
}

fn d() -> PartiqlShape {
    PartiqlShape::Dynamic
}

fn blob(n: usize) -> PartiqlShape {
    PartiqlShape::of(Static::Blob(n))
}

fn map_of(k: PartiqlShape, v: PartiqlShape) -> PartiqlShape {
    PartiqlShape::of(Static::Map(MapType::new(k, v).unwrap()))
}

fn row() -> PartiqlShape {
    PartiqlShape::of(Static::Struct(StructType::new_row([])))
}

fn check(f: &Arc<dyn FnOverload>, cases: &[(&[PartiqlShape], &str)]) {
    for (args, expected) in cases {
        let args_text: Vec<String> = args.iter().map(r).collect();
        assert_eq!(
            inst(f, args),
            *expected,
            "{}({})",
            f.signature().name(),
            args_text.join(", ")
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------------------------

#[test]
fn counts() {
    let fns: usize = system()
        .functions()
        .iter()
        .map(|b| b.overloads().len())
        .sum();
    let aggs: usize = system()
        .aggregations()
        .iter()
        .map(|b| b.overloads().len())
        .sum();
    assert_eq!(fns, 200);
    assert_eq!(aggs, 43);
    assert_eq!(system().functions().len(), 115);
    assert_eq!(system().aggregations().len(), 9);
}

#[test]
fn names_are_lowercase_one_part_and_distinct() {
    let mut seen = HashSet::new();
    let sys = system();
    let fn_names = sys.functions().iter().map(|b| b.canonical_name().clone());
    let agg_names = sys
        .aggregations()
        .iter()
        .map(|b| b.canonical_name().clone());
    for name in fn_names.chain(agg_names) {
        assert_eq!(name.len(), 1, "{name}");
        let text = name.name().to_string();
        assert_eq!(text, text.to_lowercase());
        assert!(seen.insert(text.clone()), "{text} registered twice");
    }
    // Each overload has the name of the binding that holds it.
    for b in system().functions() {
        for o in b.overloads() {
            assert_eq!(o.signature().name(), b.canonical_name().name());
        }
    }
    for b in system().aggregations() {
        for o in b.overloads() {
            assert_eq!(o.signature().name(), b.canonical_name().name());
        }
    }
}

#[test]
fn hidden_names() {
    let hidden: Vec<String> = system()
        .functions()
        .iter()
        .map(|b| b.canonical_name().name().to_string())
        .filter(|n| n.starts_with(HIDDEN_ROUTINE_PREFIX))
        .collect();
    assert_eq!(hidden.len(), 96);
    for op in [
        "plus",
        "minus",
        "times",
        "divide",
        "eq",
        "lt",
        "lte",
        "gt",
        "gte",
        "and",
        "or",
        "not",
        "neg",
        "pos",
        "concat",
        "like",
        "like_escape",
        "between",
        "is_null",
        "is_missing",
        "trim",
        "extract_year",
        "date_add_day",
        "coll_count_all",
        "in_collection",
    ] {
        assert!(
            hidden.contains(&hidden_routine_name(op)),
            "{op} is not hidden"
        );
    }
    // Routines called by name, MOD among them, are not hidden; no aggregation is.
    for name in [
        "abs",
        "mod",
        "lower",
        "upper",
        "char_length",
        "substring",
        "cardinality",
        "utcnow",
        "replace",
        "split",
        "map_get",
    ] {
        assert!(!functions(name).is_empty(), "{name}");
    }
    assert!(functions("plus").is_empty());
    assert!(system()
        .aggregations()
        .iter()
        .all(|b| !b.canonical_name().name().starts_with(HIDDEN_ROUTINE_PREFIX)));
    assert_eq!(hidden_routine_name("plus"), "\u{FDEF}plus");
}

#[test]
fn specific_names_are_unique() {
    let mut seen = HashSet::new();
    for b in system().functions() {
        for o in b.overloads() {
            assert!(seen.insert(o.specific().to_string()), "{}", o.specific());
        }
    }
    for b in system().aggregations() {
        for o in b.overloads() {
            assert!(seen.insert(o.specific().to_string()), "{}", o.specific());
        }
    }
    assert_eq!(seen.len(), 243);
    assert_eq!(functions("abs")[0].specific(), "abs(TINYINT)");
    assert_eq!(
        one("plus", true).specific(),
        format!("{HIDDEN_ROUTINE_PREFIX}plus(DOUBLE, DOUBLE)")
    );
}

#[test]
fn no_two_overloads_of_a_name_declare_the_same_parameters() {
    for b in system().functions() {
        let params: Vec<_> = b
            .overloads()
            .iter()
            .map(|o| o.signature().parameter_types().to_vec())
            .collect();
        for (i, p) in params.iter().enumerate() {
            assert!(!params[..i].contains(p), "{}", b.canonical_name());
        }
    }
    for b in system().aggregations() {
        let params: Vec<_> = b
            .overloads()
            .iter()
            .map(|o| o.signature().parameter_types().to_vec())
            .collect();
        for (i, p) in params.iter().enumerate() {
            assert!(!params[..i].contains(p), "{}", b.canonical_name());
        }
    }
}

#[test]
fn overloads_per_name() {
    let count = |name: &str| functions(name).len();
    let hidden = |name: &str| functions(&hidden_routine_name(name)).len();
    assert_eq!(count("abs"), 10);
    assert_eq!(count("cardinality"), 4);
    assert_eq!(count("substring"), 2);
    assert_eq!(hidden("neg"), 8);
    assert_eq!(hidden("pos"), 8);
    assert_eq!(hidden("date_add_day"), 4);
    assert_eq!(hidden("date_diff_hour"), 4);
    assert_eq!(hidden("date_diff_day"), 3);
    assert_eq!(hidden("extract_second"), 3);
    assert_eq!(hidden("extract_timezone_hour"), 2);
    assert_eq!(hidden("is_char"), 2);
    assert_eq!(hidden("is_decimal"), 2);
    let aggs = |name: &str| system().get_aggregations(&Session::empty(), name).len();
    assert_eq!(aggs("avg"), 9);
    assert_eq!(aggs("max"), 9);
    assert_eq!(aggs("min"), 9);
    assert_eq!(aggs("sum"), 9);
    assert_eq!(aggs("count"), 1);
    assert_eq!(aggs("any"), 1);
    assert_eq!(aggs("every"), 2);
    assert_eq!(aggs("some"), 2);
    assert_eq!(aggs("group_as"), 1);
}

#[test]
fn resolution_by_identifier() {
    let s = Session::empty();
    let sys = system();
    let rc: &dyn RoutineCatalog = sys.as_routine_catalog().unwrap();
    // A regular identifier matches ignoring case; a delimited one exactly.
    let abs = rc.resolve_functions(&s, &Identifier::regular("ABS"));
    assert_eq!(abs.len(), 1);
    assert_eq!(abs[0].canonical_name().name(), "abs");
    assert_eq!(abs[0].overloads().len(), 10);
    assert_eq!(
        rc.resolve_functions(&s, &Identifier::delimited("abs"))
            .len(),
        1
    );
    assert!(rc
        .resolve_functions(&s, &Identifier::delimited("ABS"))
        .is_empty());
    // A qualified identifier names no builtin.
    let qualified = Identifier::new(vec![IdentPart::regular("x")], IdentPart::regular("abs"));
    assert!(rc.resolve_functions(&s, &qualified).is_empty());
    // A hidden name is matched like any other: a regular identifier ignoring case, a delimited
    // one exactly; the name without its prefix does not match.
    let plus = rc.resolve_functions(&s, &Identifier::delimited(hidden_routine_name("plus")));
    assert_eq!(plus.len(), 1);
    let upper = rc.resolve_functions(&s, &Identifier::regular(hidden_routine_name("PLUS")));
    assert_eq!(upper.len(), 1);
    assert_eq!(
        upper[0].canonical_name().name(),
        hidden_routine_name("plus")
    );
    assert!(rc
        .resolve_functions(&s, &Identifier::delimited(hidden_routine_name("PLUS")))
        .is_empty());
    assert!(rc
        .resolve_functions(&s, &Identifier::regular("plus"))
        .is_empty());
    // Scalar functions and aggregations are looked up separately.
    assert!(rc
        .resolve_functions(&s, &Identifier::regular("count"))
        .is_empty());
    let count = rc.resolve_aggregations(&s, &Identifier::regular("COUNT"));
    assert_eq!(count.len(), 1);
    assert_eq!(count[0].overloads().len(), 1);
    assert!(rc
        .resolve_aggregations(&s, &Identifier::regular("abs"))
        .is_empty());
    // The by-text lookup matches the name exactly.
    assert_eq!(sys.get_functions(&s, "abs").len(), 10);
    assert!(sys.get_functions(&s, "ABS").is_empty());
    assert_eq!(sys.get_aggregations(&s, "sum").len(), 9);
    // The system catalog of every session is this one.
    let via_session = s
        .catalogs()
        .get_catalog(crate::typed::SYSTEM_CATALOG_NAME, false)
        .unwrap()
        .unwrap();
    let via_session = via_session.as_routine_catalog().unwrap();
    assert_eq!(
        via_session
            .resolve_functions(&s, &Identifier::regular("lower"))
            .len(),
        1
    );
}

// ---------------------------------------------------------------------------------------------
// Declared signatures and fixed instances
// ---------------------------------------------------------------------------------------------

/// The instances of every overload of `name` (the hidden name if `hidden`), each for its own
/// declared parameter types.
fn declared(name: &str, hidden: bool) -> Vec<String> {
    let name = if hidden {
        hidden_routine_name(name)
    } else {
        name.to_string()
    };
    functions(&name)
        .iter()
        .map(|f| inst(f, f.signature().parameter_types()))
        .collect()
}

#[test]
fn abs() {
    assert_eq!(
        declared("abs", false),
        [
            "(value: TINYINT) -> TINYINT",
            "(value: SMALLINT) -> SMALLINT",
            "(value: INTEGER) -> INTEGER",
            "(value: BIGINT) -> BIGINT",
            "(value: NUMERIC(38,19)) -> NUMERIC(38,19)",
            "(value: REAL) -> REAL",
            "(value: DOUBLE) -> DOUBLE",
            "(value: DECIMAL(38,19)) -> DECIMAL(39,19)",
            "(value: INTERVAL YearToMonth(9,0)) -> INTERVAL YearToMonth(9,0)",
            "(value: INTERVAL DayToSecond(9,9)) -> INTERVAL DayToSecond(9,9)",
        ]
    );
}

#[test]
fn unary_minus_and_plus() {
    let expected = [
        "(arg0: TINYINT) -> TINYINT",
        "(arg0: SMALLINT) -> SMALLINT",
        "(arg0: INTEGER) -> INTEGER",
        "(arg0: BIGINT) -> BIGINT",
        "(arg0: NUMERIC(38,19)) -> NUMERIC(38,19)",
        "(arg0: REAL) -> REAL",
        "(arg0: DOUBLE) -> DOUBLE",
        "(arg0: DECIMAL(38,19)) -> DECIMAL(38,19)",
    ];
    assert_eq!(declared("neg", true), expected);
    assert_eq!(declared("pos", true), expected);
}

#[test]
fn logical_operators_and_predicates() {
    assert_eq!(
        declared("and", true),
        ["(arg0: BOOL, arg1: BOOL) -> BOOL nc=false mc=false"]
    );
    assert_eq!(
        declared("or", true),
        ["(arg0: BOOL, arg1: BOOL) -> BOOL nc=false mc=false"]
    );
    assert_eq!(
        declared("not", true),
        ["(value: DYNAMIC) -> BOOL nc=true mc=false"]
    );
    assert_eq!(
        declared("eq", true),
        ["(arg0: DYNAMIC, arg1: DYNAMIC) -> BOOL nc=true mc=false"]
    );
    for name in ["is_true", "is_false", "is_unknown"] {
        assert_eq!(
            declared(name, true),
            ["(arg0: BOOL) -> BOOL nc=false mc=false"]
        );
    }
    assert_eq!(
        declared("is_null", true),
        ["(arg0: DYNAMIC) -> BOOL nc=false mc=false"]
    );
    assert_eq!(
        declared("is_missing", true),
        ["(value: DYNAMIC) -> BOOL nc=false mc=false"]
    );
    assert_eq!(declared("is_any", true), ["(arg0: DYNAMIC) -> BOOL"]);
    assert_eq!(
        declared("is_decimal", true),
        [
            "(arg0: INTEGER, arg1: INTEGER, arg2: DYNAMIC) -> BOOL",
            "(arg0: DYNAMIC) -> BOOL"
        ]
    );
    assert_eq!(
        declared("is_timestamp", true),
        [
            "(arg0: BOOL, arg1: INTEGER, arg2: DYNAMIC) -> BOOL",
            "(arg0: DYNAMIC) -> BOOL"
        ]
    );
    assert_eq!(
        declared("is_map", true),
        ["(arg0: INTEGER, arg1: INTEGER, arg2: DYNAMIC) -> BOOL"]
    );
    for name in ["in_collection", "sql_in_collection"] {
        assert_eq!(
            declared(name, true),
            ["(arg0: DYNAMIC, arg1: BAG<DYNAMIC>) -> BOOL nc=false mc=false"]
        );
    }
}

#[test]
fn datetime_functions() {
    assert_eq!(
        declared("date_add_hour", true),
        [
            "(arg0: INTEGER, arg1: TIME(6)) -> TIME(6)",
            "(arg0: INTEGER, arg1: TIMESTAMP(6)) -> TIMESTAMP(6)",
            "(arg0: BIGINT, arg1: TIME(6)) -> TIME(6)",
            "(arg0: BIGINT, arg1: TIMESTAMP(6)) -> TIMESTAMP(6)",
        ]
    );
    assert_eq!(
        declared("date_add_month", true),
        [
            "(arg0: INTEGER, arg1: DATE) -> DATE",
            "(arg0: INTEGER, arg1: TIMESTAMP(6)) -> TIMESTAMP(6)",
            "(arg0: BIGINT, arg1: DATE) -> DATE",
            "(arg0: BIGINT, arg1: TIMESTAMP(6)) -> TIMESTAMP(6)",
        ]
    );
    // A TIMESTAMP WITH TIME ZONE parameter written without a precision.
    assert_eq!(
        declared("date_diff_second", true),
        [
            "(arg0: TIME(6), arg1: TIME(6)) -> BIGINT",
            "(arg0: TIMEZ(6), arg1: TIMEZ(6)) -> BIGINT",
            "(arg0: TIMESTAMP(6), arg1: TIMESTAMP(6)) -> BIGINT",
            "(arg0: TIMESTAMPZ(6){P}, arg1: TIMESTAMPZ(6){P}) -> BIGINT",
        ]
    );
    assert_eq!(
        declared("extract_second", true),
        [
            "(arg0: TIME(9)) -> DECIMAL(11,9)",
            "(arg0: TIMESTAMP(6)) -> DECIMAL(11,9)",
            "(arg0: INTERVAL Day(6,0)) -> DECIMAL(11,9)",
        ]
    );
    // EXTRACT(MONTH FROM <interval>) is declared over a YEAR interval.
    assert_eq!(
        declared("extract_month", true),
        [
            "(arg0: DATE) -> INTEGER",
            "(arg0: TIMESTAMP(6)) -> INTEGER",
            "(arg0: INTERVAL Year(6,0)) -> INTEGER",
        ]
    );
    assert_eq!(
        declared("extract_timezone_minute", true),
        [
            "(arg0: TIMEZ(6)) -> INTEGER",
            "(arg0: TIMESTAMPZ(6)) -> INTEGER"
        ]
    );
    assert_eq!(declared("current_date", true), ["() -> DATE"]);
    assert_eq!(declared("current_user", true), ["() -> STRING"]);
    assert_eq!(declared("utcnow", false), ["() -> TIMESTAMPZ(6)"]);
}

#[test]
fn collection_and_map_functions() {
    let containers = [
        "(container: BAG<DYNAMIC>)",
        "(container: ARRAY<DYNAMIC>)",
        "(container: STRUCT)",
        "(container: MAP<STRING,DYNAMIC>)",
    ];
    for (name, returns) in [
        ("cardinality", "INTEGER"),
        ("size", "INTEGER"),
        ("exists", "BOOL"),
    ] {
        let expected: Vec<String> = containers
            .iter()
            .map(|c| format!("{c} -> {returns}"))
            .collect();
        assert_eq!(declared(name, false), expected, "{name}");
    }
    assert_eq!(
        declared("map_keys", false),
        ["(container: MAP<STRING,DYNAMIC>) -> BAG<DYNAMIC>"]
    );
    assert_eq!(
        declared("map_entries", false),
        ["(container: MAP<STRING,DYNAMIC>) -> ARRAY<DYNAMIC>"]
    );
    for agg in ["any", "avg", "count", "every", "max", "min", "some", "sum"] {
        for set in ["all", "distinct"] {
            assert_eq!(
                declared(&format!("coll_{agg}_{set}"), true),
                ["(value: BAG<DYNAMIC>) -> DYNAMIC"]
            );
        }
    }
}

#[test]
fn aggregations() {
    let declared = |name: &str| -> Vec<String> {
        system()
            .get_aggregations(&Session::empty(), name)
            .iter()
            .map(|a: &Arc<dyn AggOverload>| {
                let sig = a.instance(a.signature().parameter_types()).unwrap();
                assert_eq!(sig.name(), name);
                // The flags are set but do not apply to aggregation calls.
                assert!(sig.is_null_call() && sig.is_missing_call());
                format!("{} -> {}", r(sig.parameters()[0].ty()), r(sig.returns()))
            })
            .collect()
    };
    assert_eq!(
        declared("avg"),
        [
            "TINYINT -> DECIMAL(38,19)",
            "SMALLINT -> DECIMAL(38,19)",
            "INTEGER -> DECIMAL(38,19)",
            "BIGINT -> DECIMAL(38,19)",
            "NUMERIC(38,19) -> DECIMAL(38,19)",
            "DECIMAL(38,19) -> DECIMAL(38,19)",
            "REAL -> DOUBLE",
            "DOUBLE -> DOUBLE",
            "DYNAMIC -> DYNAMIC",
        ]
    );
    assert_eq!(
        declared("sum"),
        [
            "TINYINT -> BIGINT",
            "SMALLINT -> BIGINT",
            "INTEGER -> BIGINT",
            "BIGINT -> DECIMAL(38,19)",
            "NUMERIC(38,19) -> NUMERIC(38,19)",
            "DECIMAL(38,19) -> DECIMAL(38,19)",
            "REAL -> REAL",
            "DOUBLE -> DOUBLE",
            "DYNAMIC -> DYNAMIC",
        ]
    );
    let same = [
        "TINYINT -> TINYINT",
        "SMALLINT -> SMALLINT",
        "INTEGER -> INTEGER",
        "BIGINT -> BIGINT",
        "NUMERIC(38,19) -> NUMERIC(38,19)",
        "DECIMAL(38,19) -> DECIMAL(38,19)",
        "REAL -> REAL",
        "DOUBLE -> DOUBLE",
        "DYNAMIC -> DYNAMIC",
    ];
    assert_eq!(declared("max"), same);
    assert_eq!(declared("min"), same);
    assert_eq!(declared("count"), ["DYNAMIC -> BIGINT"]);
    assert_eq!(declared("any"), ["BOOL -> BOOL"]);
    assert_eq!(declared("every"), ["BOOL -> BOOL", "DYNAMIC -> BOOL"]);
    assert_eq!(declared("some"), ["BOOL -> BOOL", "DYNAMIC -> BOOL"]);
    assert_eq!(declared("group_as"), ["DYNAMIC -> DYNAMIC"]);
    // Aggregation parameters are named arg0.
    let count = &system().get_aggregations(&Session::empty(), "count")[0];
    assert_eq!(
        count.instance(&[integer()]).unwrap().parameters()[0].name(),
        "arg0"
    );
}

#[test]
fn shapes_have_no_ids_and_are_nullable() {
    fn walk(shape: &PartiqlShape) {
        if let PartiqlShape::Static(s) = shape {
            assert_eq!(s.ty_id().0, 0);
            assert!(s.is_nullable());
            match s.ty() {
                Static::Bag(b) => walk(b.element_type()),
                Static::Array(a) => walk(a.element_type()),
                Static::Map(m) => {
                    walk(m.key_type());
                    walk(m.value_type());
                }
                _ => {}
            }
        }
    }
    let split = one("split", false).instance(&[char_(3), string()]).unwrap();
    walk(split.returns());
    for b in system().functions() {
        for o in b.overloads() {
            o.signature().parameter_types().iter().for_each(walk);
            if let Some(sig) = o.instance(o.signature().parameter_types()) {
                sig.parameters().iter().for_each(|p| walk(p.ty()));
                walk(sig.returns());
            }
        }
    }
}

#[test]
fn wrong_arity_has_no_instance() {
    for b in system().functions() {
        for o in b.overloads() {
            let mut args = o.signature().parameter_types().to_vec();
            args.push(integer());
            assert!(o.instance(&args).is_none(), "{}", o.specific());
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Operator instances
// ---------------------------------------------------------------------------------------------

#[test]
fn operator_declared_signatures() {
    for name in ["plus", "minus", "times", "divide", "bitwise_and"] {
        let f = one(name, true);
        assert_eq!(
            f.signature().parameter_types(),
            &[double(), double()],
            "{name}"
        );
    }
    let m = one("mod", false);
    assert_eq!(m.signature().parameter_types(), &[double(), double()]);
    for name in ["lt", "lte", "gt", "gte"] {
        let f = one(name, true);
        assert_eq!(f.signature().parameter_types(), &[d(), d()], "{name}");
    }
}

#[test]
fn plus_integers_widen_to_the_wider_operand() {
    let plus = one("plus", true);
    check(
        &plus,
        &[
            (
                &[tinyint(), tinyint()],
                "(lhs: TINYINT, rhs: TINYINT) -> TINYINT",
            ),
            (
                &[integer(), bigint()],
                "(lhs: BIGINT, rhs: BIGINT) -> BIGINT",
            ),
            (
                &[bigint(), smallint()],
                "(lhs: BIGINT, rhs: BIGINT) -> BIGINT",
            ),
            (&[integer(), real()], "(lhs: REAL, rhs: REAL) -> REAL"),
            (&[double(), real()], "(lhs: DOUBLE, rhs: DOUBLE) -> DOUBLE"),
            (&[decimal(5, 2), real()], "(lhs: REAL, rhs: REAL) -> REAL"),
        ],
    );
}

#[test]
fn exact_numeric_precision_and_scale() {
    let plus = one("plus", true);
    let minus = one("minus", true);
    let times = one("times", true);
    let divide = one("divide", true);
    let modulo = one("mod", false);
    let d52 = || decimal(5, 2);
    let d103 = || decimal(10, 3);
    check(
        &plus,
        &[
            (
                &[d52(), d103()],
                "(lhs: DECIMAL(5,2), rhs: DECIMAL(10,3)) -> DECIMAL(11,3)",
            ),
            // An integer operand is taken as the decimal that holds it.
            (
                &[integer(), d52()],
                "(lhs: DECIMAL(10,0), rhs: DECIMAL(5,2)) -> DECIMAL(13,2)",
            ),
            (
                &[d52(), tinyint()],
                "(lhs: DECIMAL(5,2), rhs: DECIMAL(3,0)) -> DECIMAL(6,2)",
            ),
            // NUMERIC with DECIMAL is computed as the DECIMAL operand's type.
            (
                &[numeric(5, 2), d103()],
                "(lhs: DECIMAL(10,3), rhs: DECIMAL(10,3)) -> DECIMAL(11,3)",
            ),
            (
                &[numeric(5, 2), integer()],
                "(lhs: NUMERIC(5,2), rhs: NUMERIC(10,0)) -> NUMERIC(13,2)",
            ),
            (
                &[bigint(), numeric(5, 2)],
                "(lhs: NUMERIC(19,0), rhs: NUMERIC(5,2)) -> NUMERIC(22,2)",
            ),
            // The precision is capped at 38.
            (
                &[decimal(38, 0), decimal(38, 37)],
                "(lhs: DECIMAL(38,0), rhs: DECIMAL(38,37)) -> DECIMAL(38,37)",
            ),
        ],
    );
    check(
        &minus,
        &[(
            &[d52(), d103()],
            "(lhs: DECIMAL(5,2), rhs: DECIMAL(10,3)) -> DECIMAL(11,3)",
        )],
    );
    check(
        &times,
        &[
            (
                &[d52(), d103()],
                "(lhs: DECIMAL(5,2), rhs: DECIMAL(10,3)) -> DECIMAL(16,5)",
            ),
            (
                &[decimal(30, 10), decimal(20, 30)],
                "(lhs: DECIMAL(30,10), rhs: DECIMAL(20,30)) -> DECIMAL(38,40)",
            ),
        ],
    );
    check(
        &divide,
        &[
            (
                &[d52(), d103()],
                "(lhs: DECIMAL(5,2), rhs: DECIMAL(10,3)) -> DECIMAL(19,13)",
            ),
            // Over 38 digits the scale gives way to the integral digits while 6 remain...
            (
                &[decimal(38, 10), decimal(10, 2)],
                "(lhs: DECIMAL(38,10), rhs: DECIMAL(10,2)) -> DECIMAL(38,8)",
            ),
            // ... and is 6 otherwise.
            (
                &[decimal(38, 0), decimal(38, 0)],
                "(lhs: DECIMAL(38,0), rhs: DECIMAL(38,0)) -> DECIMAL(38,6)",
            ),
            (
                &[numeric(5, 2), numeric(10, 3)],
                "(lhs: NUMERIC(5,2), rhs: NUMERIC(10,3)) -> NUMERIC(19,13)",
            ),
        ],
    );
    check(
        &modulo,
        &[
            (
                &[d52(), d103()],
                "(lhs: DECIMAL(5,2), rhs: DECIMAL(10,3)) -> DECIMAL(6,3)",
            ),
            (
                &[integer(), smallint()],
                "(lhs: INTEGER, rhs: INTEGER) -> INTEGER",
            ),
        ],
    );
}

#[test]
fn datetime_arithmetic() {
    let plus = one("plus", true);
    let minus = one("minus", true);
    let year = || interval(Q::Year, 2, 0);
    let day = || interval(Q::Day, 2, 0);
    check(
        &plus,
        &[
            (
                &[date(), year()],
                "(lhs: DATE, rhs: INTERVAL Year(2,0)) -> DATE",
            ),
            (
                &[day(), date()],
                "(lhs: INTERVAL Day(2,0), rhs: DATE) -> DATE",
            ),
            // TIME takes only a day-time interval.
            (&[time(3), year()], "NONE"),
            (
                &[time(3), day()],
                "(lhs: TIME(3), rhs: INTERVAL Day(2,0)) -> TIME(3)",
            ),
            (
                &[day(), timez(2)],
                "(lhs: INTERVAL Day(2,0), rhs: TIMEZ(2)) -> TIMEZ(2)",
            ),
            (
                &[year(), timestamp(3)],
                "(lhs: INTERVAL Year(2,0), rhs: TIMESTAMP(3)) -> TIMESTAMP(3)",
            ),
            (&[date(), date()], "NONE"),
            (&[date(), integer()], "NONE"),
        ],
    );
    check(
        &minus,
        &[
            (
                &[date(), date()],
                "(lhs: DATE, rhs: DATE) -> INTERVAL Day(9,0)",
            ),
            // DATE with TIMESTAMP, and TIME with TIMEZ, are computed as the wider type.
            (
                &[timestamp(3), date()],
                "(lhs: TIMESTAMP(3), rhs: TIMESTAMP(3)) -> INTERVAL DayToSecond(9,9)",
            ),
            (
                &[date(), timestampz(2)],
                "(lhs: TIMESTAMPZ(2), rhs: TIMESTAMPZ(2)) -> INTERVAL DayToSecond(9,9)",
            ),
            (
                &[time(3), timez(2)],
                "(lhs: TIMEZ(2), rhs: TIMEZ(2)) -> INTERVAL Second(9,9)",
            ),
            (
                &[time(3), time(1)],
                "(lhs: TIME(3), rhs: TIME(1)) -> INTERVAL Second(9,9)",
            ),
            (
                &[date(), day()],
                "(lhs: DATE, rhs: INTERVAL Day(2,0)) -> DATE",
            ),
            (
                &[timestamp(3), year()],
                "(lhs: TIMESTAMP(3), rhs: INTERVAL Year(2,0)) -> TIMESTAMP(3)",
            ),
            // An interval minus a datetime has no instance.
            (&[day(), date()], "NONE"),
            (&[day(), timestamp(3)], "NONE"),
            (&[time(3), year()], "NONE"),
        ],
    );
}

#[test]
fn interval_arithmetic() {
    let plus = one("plus", true);
    let minus = one("minus", true);
    let times = one("times", true);
    let divide = one("divide", true);
    let year = || interval(Q::Year, 2, 0);
    let month = || interval(Q::Month, 4, 0);
    let day = || interval(Q::Day, 2, 0);
    let ds = || interval(Q::DayToSecond, 3, 4);
    check(
        &plus,
        &[
            (
                &[day(), ds()],
                "(lhs: INTERVAL DayToSecond(9,4), rhs: INTERVAL DayToSecond(9,4)) -> INTERVAL DayToSecond(9,4)",
            ),
            (
                &[year(), month()],
                "(lhs: INTERVAL YearToMonth(9,0), rhs: INTERVAL YearToMonth(9,0)) -> INTERVAL YearToMonth(9,0)",
            ),
            (&[year(), day()], "NONE"),
            (&[day(), integer()], "NONE"),
        ],
    );
    check(
        &minus,
        &[(
            &[ds(), interval(Q::Second, 5, 6)],
            "(lhs: INTERVAL DayToSecond(9,6), rhs: INTERVAL DayToSecond(9,6)) -> INTERVAL DayToSecond(9,6)",
        )],
    );
    check(
        &times,
        &[
            (
                &[year(), integer()],
                "(lhs: INTERVAL Year(2,0), rhs: INTEGER) -> INTERVAL Year(2,0)",
            ),
            (
                &[decimal(5, 2), day()],
                "(lhs: DECIMAL(5,2), rhs: INTERVAL Day(2,0)) -> INTERVAL Day(2,0)",
            ),
        ],
    );
    check(
        &divide,
        &[
            (
                &[ds(), double()],
                "(lhs: INTERVAL DayToSecond(3,4), rhs: DOUBLE) -> INTERVAL DayToSecond(3,4)",
            ),
            (&[integer(), day()], "NONE"),
        ],
    );
}

#[test]
fn arithmetic_with_absent_operands() {
    let plus = one("plus", true);
    let modulo = one("mod", false);
    let and = one("bitwise_and", true);
    check(
        &plus,
        &[
            // The result has the other operand's type.
            (&[u(), integer()], "(lhs: UNKNOWN, rhs: INTEGER) -> INTEGER"),
            (
                &[decimal(5, 2), u()],
                "(lhs: DECIMAL(5,2), rhs: UNKNOWN) -> DECIMAL(5,2)",
            ),
            // A datetime or interval operand is accepted too, whatever the operator.
            (&[u(), date()], "(lhs: UNKNOWN, rhs: DATE) -> DATE"),
            (&[u(), u()], "(lhs: DOUBLE, rhs: DOUBLE) -> DOUBLE"),
            (&[u(), string()], "NONE"),
            (&[bool_(), u()], "NONE"),
            (&[u(), d()], "NONE"),
        ],
    );
    check(&modulo, &[(&[string(), u()], "NONE")]);
    check(
        &and,
        &[
            (&[u(), u()], "(lhs: BIGINT, rhs: BIGINT) -> BIGINT"),
            (
                &[double(), integer()],
                "(lhs: BIGINT, rhs: BIGINT) -> BIGINT",
            ),
            (
                &[smallint(), tinyint()],
                "(lhs: SMALLINT, rhs: SMALLINT) -> SMALLINT",
            ),
            (
                &[decimal(5, 2), integer()],
                "(lhs: BIGINT, rhs: BIGINT) -> BIGINT",
            ),
        ],
    );
}

#[test]
fn arithmetic_without_an_instance() {
    let plus = one("plus", true);
    for args in [
        [d(), integer()],
        [d(), d()],
        [string(), string()],
        [bool_(), bool_()],
        [integer(), string()],
        [map_string_dynamic(), map_string_dynamic()],
        [bag(), bag()],
        [PartiqlShape::of(Static::Int), integer()],
    ] {
        assert_eq!(
            inst(&plus, &args),
            "NONE",
            "{} {}",
            r(&args[0]),
            r(&args[1])
        );
    }
}

#[test]
fn comparisons() {
    for name in ["lt", "lte", "gt", "gte"] {
        let cmp = one(name, true);
        check(
            &cmp,
            &[
                (&[integer(), bigint()], "(lhs: BIGINT, rhs: BIGINT) -> BOOL"),
                (
                    &[tinyint(), tinyint()],
                    "(lhs: TINYINT, rhs: TINYINT) -> BOOL",
                ),
                (&[real(), double()], "(lhs: DOUBLE, rhs: DOUBLE) -> BOOL"),
                // A DECIMAL compares with any number as it is.
                (
                    &[decimal(5, 2), integer()],
                    "(lhs: DECIMAL(5,2), rhs: INTEGER) -> BOOL",
                ),
                (
                    &[double(), decimal(5, 2)],
                    "(lhs: DOUBLE, rhs: DECIMAL(5,2)) -> BOOL",
                ),
                // NUMERIC compares as NUMERIC(38,19).
                (
                    &[numeric(5, 2), integer()],
                    "(lhs: NUMERIC(38,19), rhs: NUMERIC(38,19)) -> BOOL",
                ),
                (
                    &[char_(3), varchar(5)],
                    "(lhs: VARCHAR(5), rhs: VARCHAR(5)) -> BOOL",
                ),
                (&[char_(3), string()], "(lhs: STRING, rhs: STRING) -> BOOL"),
                (
                    &[varchar(5), clob(10)],
                    "(lhs: CLOB(10), rhs: CLOB(10)) -> BOOL",
                ),
                (
                    &[char_(3), char_(2)],
                    "(lhs: CHAR(3), rhs: CHAR(2)) -> BOOL",
                ),
                (&[date(), date()], "(lhs: DATE, rhs: DATE) -> BOOL"),
                (
                    &[date(), timestamp(3)],
                    "(lhs: TIMESTAMP(3), rhs: TIMESTAMP(3)) -> BOOL",
                ),
                (
                    &[time(3), timez(2)],
                    "(lhs: TIMEZ(2), rhs: TIMEZ(2)) -> BOOL",
                ),
                (&[bool_(), bool_()], "(lhs: BOOL, rhs: BOOL) -> BOOL"),
                // One absent operand: any other operand.
                (&[u(), d()], "(lhs: UNKNOWN, rhs: DYNAMIC) -> BOOL"),
                (
                    &[map_string_dynamic(), u()],
                    "(lhs: MAP<STRING,DYNAMIC>, rhs: UNKNOWN) -> BOOL",
                ),
                (&[u(), u()], "NONE"),
                (&[blob(10), blob(10)], "NONE"),
                (&[d(), d()], "NONE"),
                (&[integer(), string()], "NONE"),
                (&[interval(Q::Day, 2, 0), interval(Q::Day, 2, 0)], "NONE"),
                (&[row(), row()], "NONE"),
            ],
        );
    }
}

#[test]
fn instance_names_and_parameter_flags() {
    let plus = one("plus", true);
    let sig = plus.instance(&[integer(), integer()]).unwrap();
    assert_eq!(sig.name(), hidden_routine_name("plus"));
    assert!(sig.is_null_call() && sig.is_missing_call());
    let m = one("mod", false);
    assert_eq!(m.instance(&[integer(), integer()]).unwrap().name(), "mod");
    // An argument's unspecified-parameter flags are kept where the argument type is used.
    let ts = partiql_types::PartiqlNoIdShapeBuilder::default().new_static_with_params(
        Static::Timestamp(6),
        TypeParams::default().with_unspecified_precision(true),
    );
    check(
        &plus,
        &[(
            &[ts, interval(Q::Day, 2, 0)],
            "(lhs: TIMESTAMP(6){P}, rhs: INTERVAL Day(2,0)) -> TIMESTAMP(6){P}",
        )],
    );
}

// ---------------------------------------------------------------------------------------------
// Computed function instances
// ---------------------------------------------------------------------------------------------

#[test]
fn concatenation() {
    let concat = one("concat", true);
    check(
        &concat,
        &[
            (
                &[char_(2), char_(3)],
                "(lhs: CHAR(2), rhs: CHAR(3)) -> CHAR(5)",
            ),
            (
                &[char_(3), varchar(5)],
                "(lhs: CHAR(3), rhs: VARCHAR(5)) -> VARCHAR(8)",
            ),
            (
                &[varchar(5), clob(10)],
                "(lhs: VARCHAR(5), rhs: CLOB(10)) -> CLOB(15)",
            ),
            (
                &[string(), char_(3)],
                "(lhs: STRING, rhs: CHAR(3)) -> STRING",
            ),
            (
                &[clob(10), string()],
                "(lhs: CLOB(10), rhs: STRING) -> STRING",
            ),
            // A variable-length result is capped at the largest length; a fixed-length one has
            // no instance.
            (
                &[varchar(MAX_LENGTH), varchar(1)],
                "(lhs: VARCHAR(2147483647), rhs: VARCHAR(1)) -> VARCHAR(2147483647)",
            ),
            (&[char_(MAX_LENGTH), char_(1)], "NONE"),
            // With an absent operand the result has the left operand's type.
            (
                &[u(), char_(3)],
                "(arg0: UNKNOWN, arg1: CHAR(3)) -> UNKNOWN",
            ),
            (
                &[char_(3), u()],
                "(arg0: CHAR(3), arg1: UNKNOWN) -> CHAR(3)",
            ),
            (&[integer(), string()], "NONE"),
            (&[d(), string()], "NONE"),
        ],
    );
}

#[test]
fn string_functions() {
    for name in ["lower", "upper"] {
        check(
            &one(name, false),
            &[
                (&[varchar(5)], "(value: VARCHAR(5)) -> VARCHAR(5)"),
                (&[char_(3)], "(value: CHAR(3)) -> CHAR(3)"),
                (&[u()], "(arg0: UNKNOWN) -> STRING"),
                (&[integer()], "NONE"),
            ],
        );
    }
    for name in ["char_length", "bit_length", "octet_length"] {
        check(
            &one(name, false),
            &[
                (&[clob(10)], "(value: CLOB(10)) -> INTEGER"),
                (&[string()], "(value: STRING) -> INTEGER"),
                (&[u()], "(arg0: UNKNOWN) -> INTEGER"),
                (&[blob(10)], "NONE"),
            ],
        );
    }
    for name in ["trim", "trim_leading", "trim_trailing"] {
        check(
            &one(name, true),
            &[
                (&[char_(3)], "(value: CHAR(3)) -> VARCHAR(3)"),
                (&[clob(10)], "(value: CLOB(10)) -> CLOB(10)"),
                (&[string()], "(value: STRING) -> STRING"),
                (&[u()], "(arg0: UNKNOWN) -> STRING"),
            ],
        );
    }
    for name in ["trim_chars", "trim_leading_chars", "trim_trailing_chars"] {
        check(
            &one(name, true),
            &[
                (
                    &[varchar(5), char_(1)],
                    "(value: VARCHAR(5), chars: CHAR(1)) -> VARCHAR(5)",
                ),
                (
                    &[varchar(5), u()],
                    "(arg0: VARCHAR(5), arg1: UNKNOWN) -> VARCHAR(2147483647)",
                ),
                (&[varchar(5), integer()], "NONE"),
            ],
        );
    }
    check(
        &one("position", true),
        &[
            (
                &[char_(1), string()],
                "(probe: CHAR(1), value: STRING) -> BIGINT",
            ),
            (&[u(), string()], "(arg0: UNKNOWN, arg1: STRING) -> BIGINT"),
        ],
    );
    check(
        &one("like", true),
        &[
            (
                &[varchar(5), string()],
                "(value: VARCHAR(5), pattern: STRING) -> BOOL",
            ),
            (&[varchar(5), integer()], "NONE"),
        ],
    );
    check(
        &one("like_escape", true),
        &[(
            &[string(), string(), char_(1)],
            "(value: STRING, pattern: STRING, escape: CHAR(1)) -> BOOL",
        )],
    );
    check(
        &one("replace", false),
        &[
            (
                &[varchar(3), string(), string()],
                "(string: VARCHAR(3), from: STRING, to: STRING) -> VARCHAR(2147483647)",
            ),
            (
                &[string(), u(), string()],
                "(arg0: STRING, arg1: UNKNOWN, arg2: STRING) -> STRING",
            ),
        ],
    );
    check(
        &one("split", false),
        &[
            (
                &[char_(3), string()],
                "(string: CHAR(3), delimiter: STRING) -> ARRAY<VARCHAR(3)>",
            ),
            (
                &[string(), string()],
                "(string: STRING, delimiter: STRING) -> ARRAY<STRING>",
            ),
            (
                &[u(), string()],
                "(arg0: UNKNOWN, arg1: STRING) -> ARRAY<STRING>",
            ),
        ],
    );
}

#[test]
fn substring() {
    let overloads = functions("substring");
    let (two, three) = (&overloads[0], &overloads[1]);
    assert_eq!(two.signature().parameter_types(), &[d(), integer()]);
    assert_eq!(
        three.signature().parameter_types(),
        &[d(), integer(), integer()]
    );
    check(
        two,
        &[
            (
                &[char_(3), integer()],
                "(value: CHAR(3), start: INTEGER) -> VARCHAR(3)",
            ),
            // Only the string argument is checked.
            (
                &[string(), bigint()],
                "(value: STRING, start: INTEGER) -> STRING",
            ),
            (&[string(), u()], "(arg0: STRING, arg1: INTEGER) -> STRING"),
            (&[integer(), integer()], "NONE"),
        ],
    );
    check(
        three,
        &[
            (
                &[clob(10), integer(), integer()],
                "(value: CLOB(10), start: INTEGER, length: INTEGER) -> CLOB(10)",
            ),
            (
                &[u(), integer(), integer()],
                "(arg0: UNKNOWN, arg1: INTEGER, arg2: INTEGER) -> STRING",
            ),
        ],
    );
}

#[test]
fn map_lookups() {
    let get = one("map_get", false);
    let contains = one("map_contains_key", false);
    let m = || map_of(string(), integer());
    check(
        &get,
        &[
            (
                &[m(), varchar(3)],
                "(container: MAP<STRING,INTEGER>, key: STRING) -> INTEGER",
            ),
            // A key that cannot be coerced to the map's key type keeps its own type.
            (
                &[m(), integer()],
                "(container: MAP<STRING,INTEGER>, key: INTEGER) -> INTEGER",
            ),
            (
                &[m(), u()],
                "(container: MAP<STRING,INTEGER>, key: STRING) -> INTEGER",
            ),
            (
                &[d(), integer()],
                "(container: DYNAMIC, key: DYNAMIC) -> DYNAMIC",
            ),
            (
                &[u(), integer()],
                "(container: UNKNOWN, key: DYNAMIC) -> DYNAMIC",
            ),
            (&[struct_(), string()], "NONE"),
        ],
    );
    check(
        &contains,
        &[(
            &[m(), string()],
            "(container: MAP<STRING,INTEGER>, key: STRING) -> BOOL",
        )],
    );
}

#[test]
fn between() {
    let between = one("between", true);
    check(
        &between,
        &[
            // Numbers and strings are passed as they are.
            (
                &[integer(), decimal(5, 2), bigint()],
                "(value: INTEGER, lower: DECIMAL(5,2), upper: BIGINT) -> BOOL",
            ),
            (
                &[char_(3), string(), clob(10)],
                "(value: CHAR(3), lower: STRING, upper: CLOB(10)) -> BOOL",
            ),
            // Datetimes are compared as the first of highest precedence.
            (
                &[date(), timestamp(3), timestamp(6)],
                "(value: TIMESTAMP(3), lower: TIMESTAMP(3), upper: TIMESTAMP(3)) -> BOOL",
            ),
            (
                &[timestampz(2), date(), timestamp(3)],
                "(value: TIMESTAMPZ(2), lower: TIMESTAMPZ(2), upper: TIMESTAMPZ(2)) -> BOOL",
            ),
            (
                &[time(3), timez(2), time(1)],
                "(value: TIMEZ(2), lower: TIMEZ(2), upper: TIMEZ(2)) -> BOOL",
            ),
            (
                &[date(), date(), date()],
                "(value: DATE, lower: DATE, upper: DATE) -> BOOL",
            ),
            (&[time(1), date(), date()], "NONE"),
            (&[u(), integer(), integer()], "NONE"),
            (&[integer(), string(), integer()], "NONE"),
        ],
    );
}

#[test]
fn overlaps() {
    let overlaps = one("overlaps", true);
    check(
        &overlaps,
        &[
            (
                &[array(), bag()],
                "(period1: ARRAY<DYNAMIC>, period2: BAG<DYNAMIC>) -> BOOL",
            ),
            (
                &[u(), array_of(date())],
                "(period1: UNKNOWN, period2: ARRAY<DATE>) -> BOOL",
            ),
            (&[struct_(), array()], "NONE"),
            (&[d(), array()], "NONE"),
        ],
    );
}

#[test]
fn kinds_of_declared_parameters() {
    // Every declared parameter type has a kind, and none is UNKNOWN.
    for b in system().functions() {
        for o in b.overloads() {
            for t in o.signature().parameter_types() {
                assert!(t.kind().is_some(), "{}", o.specific());
                assert_ne!(t.kind(), Some(ShapeKind::Unknown), "{}", o.specific());
            }
        }
    }
}

#[test]
fn exact_numeric_precision_beyond_i32_has_no_instance() {
    // Precisions and scales are not validated by the shape types. Up to i32::MAX the formulas
    // apply as for any other operand; beyond it the exact result has no instance, and nothing
    // panics or wraps.
    let max = i32::MAX as usize;
    let d1 = || decimal(1, 0);
    check(
        &one("times", true),
        &[
            (
                &[decimal(max, 0), d1()],
                "(lhs: DECIMAL(2147483647,0), rhs: DECIMAL(1,0)) -> DECIMAL(38,0)",
            ),
            (&[decimal(max + 1, 0), d1()], "NONE"),
            (&[d1(), decimal(0, max + 1)], "NONE"),
        ],
    );
    check(
        &one("plus", true),
        &[
            (
                &[decimal(max, max), d1()],
                "(lhs: DECIMAL(2147483647,2147483647), rhs: DECIMAL(1,0)) -> DECIMAL(38,2147483647)",
            ),
            (&[decimal(max + 1, 0), decimal(5, 2)], "NONE"),
        ],
    );
    for name in ["minus", "divide"] {
        let f = one(name, true);
        assert_eq!(inst(&f, &[decimal(max + 1, 0), d1()]), "NONE", "{name}");
        assert_eq!(inst(&f, &[d1(), decimal(max + 1, 0)]), "NONE", "{name}");
    }
    let m = one("mod", false);
    assert_eq!(inst(&m, &[decimal(max + 1, 0), decimal(5, 2)]), "NONE");
    assert_eq!(
        inst(&m, &[decimal(max, 0), decimal(5, 2)]),
        "(lhs: DECIMAL(2147483647,0), rhs: DECIMAL(5,2)) -> DECIMAL(5,2)"
    );
}

#[test]
fn decimal_with_numeric_on_the_right() {
    // DECIMAL op NUMERIC is computed as the DECIMAL operand's type, as NUMERIC op DECIMAL is.
    check(
        &one("plus", true),
        &[(
            &[decimal(5, 2), numeric(10, 3)],
            "(lhs: DECIMAL(5,2), rhs: DECIMAL(5,2)) -> DECIMAL(6,2)",
        )],
    );
}

#[test]
fn bitwise_and_of_numeric() {
    check(
        &one("bitwise_and", true),
        &[(
            &[numeric(5, 2), integer()],
            "(lhs: BIGINT, rhs: BIGINT) -> BIGINT",
        )],
    );
}

#[test]
fn more_widening_and_absent_operands() {
    let plus = one("plus", true);
    let minus = one("minus", true);
    let lt = one("lt", true);
    check(
        &minus,
        &[(
            &[timestampz(2), timestamp(3)],
            "(lhs: TIMESTAMPZ(2), rhs: TIMESTAMPZ(2)) -> INTERVAL DayToSecond(9,9)",
        )],
    );
    check(
        &plus,
        &[
            (
                &[u(), timez(2)],
                "(lhs: UNKNOWN, rhs: TIMEZ(2)) -> TIMEZ(2)",
            ),
            (
                &[interval(Q::Day, 2, 0), u()],
                "(lhs: INTERVAL Day(2,0), rhs: UNKNOWN) -> INTERVAL Day(2,0)",
            ),
        ],
    );
    let variant = PartiqlShape::of(Static::Variant(partiql_types::VariantType::new("ion")));
    check(
        &lt,
        &[
            (&[u(), variant], "(lhs: UNKNOWN, rhs: VARIANT) -> BOOL"),
            (&[row(), u()], "(lhs: ROW, rhs: UNKNOWN) -> BOOL"),
            (&[u(), struct_()], "(lhs: UNKNOWN, rhs: STRUCT) -> BOOL"),
            (&[bag(), u()], "(lhs: BAG<DYNAMIC>, rhs: UNKNOWN) -> BOOL"),
        ],
    );
}

/// A comparison with one absent operand takes any other kind, `JSON` too. Two operands of
/// type `JSON`, or `JSON` with any other kind, have no instance.
#[test]
fn json_compares_only_with_an_absent_operand() {
    let json = || PartiqlShape::of(Static::Json);
    for name in ["lt", "lte", "gt", "gte"] {
        let cmp = one(name, true);
        check(
            &cmp,
            &[
                (&[u(), json()], "(lhs: UNKNOWN, rhs: JSON) -> BOOL"),
                (&[json(), u()], "(lhs: JSON, rhs: UNKNOWN) -> BOOL"),
                (&[json(), json()], "NONE"),
                (&[json(), string()], "NONE"),
                (&[string(), json()], "NONE"),
                (&[json(), integer()], "NONE"),
            ],
        );
    }
}

#[test]
fn registration_order_within_names() {
    let first_params = |name: &str| -> Vec<String> {
        functions(&hidden_routine_name(name))
            .iter()
            .map(|f| {
                f.signature()
                    .parameter_types()
                    .iter()
                    .map(r)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .collect()
    };
    assert_eq!(first_params("is_char"), ["INTEGER, DYNAMIC", "DYNAMIC"]);
    assert_eq!(first_params("is_string"), ["INTEGER, DYNAMIC", "DYNAMIC"]);
    assert_eq!(
        first_params("is_time"),
        ["BOOL, INTEGER, DYNAMIC", "DYNAMIC"]
    );
    for field in ["day", "month", "year"] {
        assert_eq!(
            first_params(&format!("date_add_{field}")),
            [
                "INTEGER, DATE",
                "INTEGER, TIMESTAMP(6)",
                "BIGINT, DATE",
                "BIGINT, TIMESTAMP(6)"
            ],
            "{field}"
        );
    }
    for field in ["hour", "minute", "second"] {
        assert_eq!(
            first_params(&format!("date_add_{field}")),
            [
                "INTEGER, TIME(6)",
                "INTEGER, TIMESTAMP(6)",
                "BIGINT, TIME(6)",
                "BIGINT, TIMESTAMP(6)"
            ],
            "{field}"
        );
        assert_eq!(
            first_params(&format!("date_diff_{field}")),
            [
                "TIME(6), TIME(6)",
                "TIMEZ(6), TIMEZ(6)",
                "TIMESTAMP(6), TIMESTAMP(6)",
                "TIMESTAMPZ(6){P}, TIMESTAMPZ(6){P}"
            ],
            "{field}"
        );
    }
    for field in ["day", "month", "year"] {
        assert_eq!(
            first_params(&format!("date_diff_{field}")),
            [
                "DATE, DATE",
                "TIMESTAMP(6), TIMESTAMP(6)",
                "TIMESTAMPZ(6){P}, TIMESTAMPZ(6){P}"
            ],
            "{field}"
        );
    }
    for (field, interval) in [("day", "INTERVAL Day(6,0)"), ("year", "INTERVAL Year(6,0)")] {
        assert_eq!(
            first_params(&format!("extract_{field}")),
            ["DATE", "TIMESTAMP(6)", interval],
            "{field}"
        );
    }
    for field in ["hour", "minute"] {
        assert_eq!(
            first_params(&format!("extract_{field}")),
            ["TIME(6)", "TIMESTAMP(6)", "INTERVAL Day(6,0)"],
            "{field}"
        );
    }
    assert_eq!(
        first_params("extract_timezone_hour"),
        ["TIMEZ(6)", "TIMESTAMPZ(6)"]
    );
}

#[test]
fn dynamic_arguments_are_dispatched_not_instantiated() {
    // Computed overloads have no instance for a DYNAMIC or VARIANT argument, even for their own
    // declared parameter types; a fixed overload returns its one instance for any arguments.
    let variant = PartiqlShape::of(Static::Variant(partiql_types::VariantType::new("ion")));
    for (f, args) in [
        (one("lower", false), vec![d()]),
        (one("concat", true), vec![d(), string()]),
        (one("between", true), vec![d(), integer(), integer()]),
        (one("plus", true), vec![d(), integer()]),
        (one("plus", true), vec![variant.clone(), integer()]),
        (one("lt", true), vec![d(), d()]),
        (one("trim", true), vec![variant]),
    ] {
        assert_eq!(inst(&f, &args), "NONE", "{}", f.specific());
    }
    let lower = one("lower", false);
    assert!(lower
        .instance(lower.signature().parameter_types())
        .is_none());
    assert_eq!(
        inst(&functions("abs")[0], &[d()]),
        "(value: TINYINT) -> TINYINT"
    );
}

#[test]
fn collection_aggregations_are_instantiated_under_their_unhidden_names() {
    for name in collection_aggregations() {
        let f = one(&name, true);
        assert_eq!(f.signature().name(), hidden_routine_name(&name));
        assert_eq!(f.specific(), format!("{HIDDEN_ROUTINE_PREFIX}{name}(BAG)"));
        let sig = f.instance(&[bag()]).unwrap();
        assert_eq!(sig.name(), name);
    }
    // Exactly these sixteen overloads have an instance name other than their declared name.
    // Each overload is instantiated at its declared types and, where that gives none (a
    // computed overload declaring DYNAMIC), at a sample of concrete types of its arity.
    let samples = [
        integer(),
        string(),
        decimal(5, 2),
        date(),
        timestamp(3),
        interval(Q::Day, 2, 0),
        bag(),
        map_string_dynamic(),
        PartiqlShape::Undefined,
    ];
    let mut differing = vec![];
    for b in system().functions() {
        for o in b.overloads() {
            let declared = o.signature().parameter_types().to_vec();
            let arity = declared.len();
            let mut tried = vec![declared];
            for s in &samples {
                tried.push(vec![s.clone(); arity]);
            }
            let found: Vec<_> = tried.iter().filter_map(|a| o.instance(a)).collect();
            assert!(
                !found.is_empty() || arity == 0,
                "{} has no sampled instance",
                o.specific()
            );
            for sig in found {
                if sig.name() != o.signature().name() {
                    differing.push(sig.name().to_string());
                }
                assert_eq!(sig.name(), instance_name(o.signature().name()));
            }
        }
    }
    differing.sort();
    differing.dedup();
    let mut expected = collection_aggregations();
    expected.sort();
    assert_eq!(differing, expected);
}
