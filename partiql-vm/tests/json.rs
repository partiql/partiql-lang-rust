//! `JSON(...)`, `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` on the VM (EXPERIMENTAL). Most cases run on both
//! engines, each called directly, and must agree: on the value, and on the code of the first error. The cases are
//! those of `partiql-eval/tests/json_parse.rs` and `json_query_operators.rs` that need no table.
//!
//! Left out on purpose:
//! - `JSON_VALUE(NULL, 'lax $x' PASSING 'a' + 1 AS x)`. In permissive mode, the VM's `+` on a value that is not a
//!   number fails, where the legacy engine gives MISSING. That is not about JSON.
//! - A `RETURNING TIME` or `TIMESTAMP` result with more than 6 fractional digits. The VM rounds it to
//!   microseconds, as it rounds every datetime it takes in.

use partiql_catalog::catalog::PartiqlCatalog;
use partiql_catalog::context::SystemContext;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::error::EvaluationError;
use partiql_eval::eval::BasicContext;
use partiql_eval::plan::EvaluatorPlanner;
use partiql_logical::{BindingsOp, ExprQuery, JsonExpr, LogicalPlan, ValueExpr};
use partiql_logical_planner::{LogicalPlanner, VarRefResolution};
use partiql_value::{Bag, DateTime, List, Tuple, Value};
use partiql_vm::value::{RegisterReader, RowShape, Shape, ValueType, ValueView};
use partiql_vm::{
    CompilationContext, EngineError, EvaluationMode, ExecutionContext, ExecutionResult, PartiQLVM,
    PlanCompiler,
};

const PAYLOAD: &str = r#"{"id": 7, "customer": {"name": "Bob", "Tier": "gold"}, "items": [{"sku": "A1", "price": 10.5}, {"sku": "B2", "price": 4}], "note": null}"#;

/// The payload as a string literal.
fn p() -> String {
    format!("'{}'", PAYLOAD.replace('\'', "''"))
}

/// A fixed query clock, so that both engines take the same date for `RETURNING TIMESTAMP` of a TIME.
fn clock() -> DateTime {
    DateTime::from_ymdhms_nano_offset_minutes(
        2024,
        std::num::NonZeroU8::new(3).expect("a month"),
        15,
        23,
        30,
        0,
        0,
        Some(-120),
    )
}

fn lower(query: &str, resolution: VarRefResolution) -> Result<LogicalPlan<BindingsOp>, String> {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = partiql_parser::Parser::default()
        .parse(query)
        .map_err(|e| format!("parse {e:?}"))?;
    LogicalPlanner::with_var_resolution(&catalog, resolution)
        .lower(&parsed)
        .map_err(|e| format!("compile {:?}", e.errors))
}

/// The legacy engine's outcome.
fn legacy(query: &str, strict: bool, steps: Option<u64>) -> String {
    legacy_at(query, strict, steps, clock())
}

/// The legacy engine's outcome, with the query clock `now`.
fn legacy_at(query: &str, strict: bool, steps: Option<u64>, now: DateTime) -> String {
    use partiql_eval::plan::EvaluationMode as Mode;
    let logical = match lower(query, VarRefResolution::Dynamic) {
        Ok(logical) => logical,
        Err(e) => return e,
    };
    let mode = if strict {
        Mode::Strict
    } else {
        Mode::Permissive
    };
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let plan = match EvaluatorPlanner::new(mode, &catalog).compile(&logical) {
        Ok(plan) => plan,
        Err(e) => return format!("plan {e:?}"),
    };
    let sys = SystemContext { now };
    let mut ctx = BasicContext::new(MapBindings::default(), sys);
    if let Some(steps) = steps {
        ctx = ctx.with_max_json_steps(steps);
    }
    match plan.execute(&ctx) {
        Ok(evaluated) => show(&evaluated.result),
        Err(e) => match e.errors.first() {
            Some(EvaluationError::Json(e)) => format!("error {}", e.code().name()),
            other => format!("error {other:?}"),
        },
    }
}

/// The VM's outcome, on a plan that `edit` may change first.
fn vm_with(
    query: &str,
    strict: bool,
    context: ExecutionContext,
    edit: impl FnOnce(&mut LogicalPlan<BindingsOp>),
) -> String {
    let mut logical = match lower(query, VarRefResolution::Static) {
        Ok(logical) => logical,
        Err(e) => return e,
    };
    edit(&mut logical);
    let mode = if strict {
        EvaluationMode::Strict
    } else {
        EvaluationMode::Permissive
    };
    let compiled = match PlanCompiler::new(&CompilationContext::new(), mode).compile(&logical) {
        Ok(compiled) => compiled,
        Err(e) => return format!("plan {e}"),
    };
    let mut vm = match PartiQLVM::new(compiled, &context) {
        Ok(vm) => vm,
        Err(e) => return format!("bind {e}"),
    };
    let shape = vm.shape().clone();
    let ExecutionResult::Query(rows) = vm.execute().expect("an execution");
    let mut values = vec![];
    for row in rows {
        match row {
            Ok(row) => values.push(row_to_value(&row, &shape)),
            Err(EngineError::Json(e)) => return format!("error {}", e.code().name()),
            Err(e) => return format!("error {e}"),
        }
    }
    show(&match shape {
        Shape::Bag(_) => Value::from(Bag::from(values)),
        Shape::List(_) => Value::from(List::from(values)),
        Shape::Single(_) => values.into_iter().next().unwrap_or(Value::Missing),
    })
}

fn vm(query: &str, strict: bool, steps: Option<u64>) -> String {
    let mut context = ExecutionContext::new().with_now(clock());
    if let Some(steps) = steps {
        context = context.with_max_json_steps(steps);
    }
    vm_with(query, strict, context, |_| {})
}

fn row_to_value(row: &RegisterReader<'_>, shape: &Shape) -> Value {
    match shape.row_shape() {
        RowShape::Struct(fields) => {
            let mut tuple = Tuple::new();
            for (name, value) in row.attributes(fields) {
                if let RowShape::Register(idx, _) = value {
                    if let Some(mut view) = row.get_value_view(*idx) {
                        tuple.insert(name, view_to_value(&mut view));
                    }
                }
            }
            Value::from(tuple)
        }
        RowShape::Register(idx, _) => row
            .get_value_view(*idx)
            .map_or(Value::Missing, |mut view| view_to_value(&mut view)),
    }
}

fn view_to_value(view: &mut ValueView<'_>) -> Value {
    let items = |view: &mut ValueView<'_>| {
        let mut items = vec![];
        if view.step_in().is_ok() {
            loop {
                items.push(view_to_value(view));
                if !view.advance().unwrap_or(false) {
                    break;
                }
            }
            let _ = view.step_out();
        }
        items
    };
    match view.get_type() {
        ValueType::Missing => Value::Missing,
        ValueType::Null => Value::Null,
        ValueType::Bool => Value::from(view.get_bool().expect("a bool")),
        ValueType::Integer => Value::from(view.get_i64().expect("an integer")),
        ValueType::Float => Value::from(view.get_f64().expect("a float")),
        ValueType::Decimal => Value::from(view.get_decimal().expect("a decimal")),
        ValueType::String => Value::from(view.get_str().expect("a string")),
        ValueType::Json => Value::from(view.get_json().expect("a value of type JSON")),
        ValueType::List => Value::from(List::from(items(view))),
        ValueType::Tuple => {
            let mut tuple = Tuple::new();
            if view.step_in().is_ok() {
                loop {
                    let key = view.get_field_name().expect("a field name").to_string();
                    tuple.insert(&key, view_to_value(view));
                    if !view.advance().unwrap_or(false) {
                        break;
                    }
                }
                let _ = view.step_out();
            }
            Value::from(tuple)
        }
        ValueType::Bag => Value::from(Bag::from(items(view))),
        ValueType::Date => {
            let (y, m, d) = view.get_date().expect("a date").ymd();
            Value::from(DateTime::from_ymd(
                y,
                std::num::NonZeroU8::new(m).expect("a month"),
                d,
            ))
        }
        ValueType::Time => {
            let t = view.get_time().expect("a time");
            let (h, m, s, micros) = t.hms_micro();
            let tz = t.offset().get().map(|o| (o / 60, o % 60));
            Value::from(DateTime::from_hms_nano_tz(
                h,
                m,
                s,
                micros * 1_000,
                tz.map(|(h, _)| h as i8),
                tz.map(|(_, m)| m as i8),
            ))
        }
        ValueType::Timestamp => {
            let ts = view.get_timestamp().expect("a timestamp");
            let (date, time) = ts.local();
            let (y, mo, d) = date.ymd();
            let (h, mi, s, micros) = time.hms_micro();
            Value::from(DateTime::from_ymdhms_nano_offset_minutes(
                y,
                std::num::NonZeroU8::new(mo).expect("a month"),
                d,
                h,
                mi,
                s,
                micros * 1_000,
                ts.offset().get().map(i32::from),
            ))
        }
        other => panic!("a value of type {other:?}"),
    }
}

/// A result as text with its type, so that two results agree only if both match.
fn show(v: &Value) -> String {
    match v {
        Value::Missing => "MISSING".into(),
        Value::Null => "NULL".into(),
        Value::String(s) => format!("STRING:{s}"),
        Value::Integer(i) => format!("INTEGER:{i}"),
        Value::Boolean(b) => format!("BOOL:{b}"),
        Value::Json(j) => format!(
            "JSON:{}",
            partiql_json::write(j.view(), usize::MAX)
                .expect("JSON text")
                .expect("no limit")
        ),
        Value::Bag(b) => {
            let mut rows: Vec<String> = b.iter().map(show).collect();
            rows.sort();
            format!("<<{}>>", rows.join(", "))
        }
        Value::List(l) => format!("[{}]", l.iter().map(show).collect::<Vec<_>>().join(", ")),
        Value::Tuple(t) => format!(
            "{{{}}}",
            t.pairs()
                .map(|(k, v)| format!("{k}: {}", show(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        v => format!("{v:?}"),
    }
}

/// Both engines' outcomes of `query`, in both modes, must agree. Returns the outcome in each mode.
#[track_caller]
fn agree(query: &str) -> [String; 2] {
    [false, true].map(|strict| {
        let (l, v) = (legacy(query, strict, None), vm(query, strict, None));
        assert_eq!(
            l, v,
            "{query} (strict: {strict}): the legacy engine, then the VM"
        );
        v
    })
}

/// As `agree`, with the outcome `expected` in both modes.
#[track_caller]
fn both(query: &str, expected: &str) {
    assert_eq!(agree(query), [expected, expected], "{query}");
}

#[test]
fn json_parse_runs_on_the_vm() {
    let deep = format!("{}{}", "[".repeat(300), "]".repeat(300));
    both(
        r#"JSON('{"id": 7, "tags": ["a", "b"], "note": null}')"#,
        r#"JSON:{"id":7,"tags":["a","b"],"note":null}"#,
    );
    both(r#"JSON('{"a": 1, "a": 2}')"#, r#"JSON:{"a":1,"a":2}"#);
    both("JSON(CAST('1' AS CHAR(3)))", "JSON:1");
    both("JSON(NULL)", "NULL");
    both("JSON(MISSING)", "MISSING");
    both("JSON('null') IS NULL", "BOOL:false");
    both(r#"JSON(`"[1, true]"`)"#, "JSON:[1,true]");
    both("JSON(`null`)", "NULL");
    both(&format!("JSON('{deep}')"), "error JSON_LIMIT_EXCEEDED");
    both(r#"JSON('"\uD800"')"#, "error FEATURE_NOT_SUPPORTED");
    for (query, code) in [
        ("JSON('abc')", "INVALID_JSON_TEXT"),
        ("JSON('[1,]')", "INVALID_JSON_TEXT"),
        ("JSON('')", "INVALID_JSON_TEXT"),
        (
            r#"JSON('{"a": 1, "a": 2}' WITH UNIQUE KEYS)"#,
            "JSON_DUPLICATE_KEY",
        ),
        ("JSON('1e400')", "NUMERIC_VALUE_OUT_OF_RANGE"),
        ("JSON(`7`)", "FUNCTION_TYPE_MISMATCH"),
        ("JSON(`1d100000`)", "FUNCTION_TYPE_MISMATCH"),
    ] {
        assert_eq!(
            agree(query),
            ["MISSING".to_string(), format!("error {code}")],
            "{query}"
        );
    }
    agree(r#"SELECT VALUE JSON(r.v) IS MISSING FROM <<{'v': '{"a": [1, 2]}'}, {'v': 7}>> AS r"#);
    agree("SELECT VALUE JSON(r.v) FROM <<{'v': 'abc'}, {'v': '[1,]'}, {'v': '1 2'}>> AS r");
}

#[test]
fn the_rfc_examples_run_on_the_vm() {
    let p = p();
    for (query, expected) in [
        (
            format!("JSON_VALUE({p}, 'lax $.customer.name')"),
            "STRING:Bob",
        ),
        (format!("JSON_VALUE(JSON({p}), 'lax $.id')"), "STRING:7"),
        (
            format!("JSON_VALUE({p}, 'lax $.id' RETURNING INT)"),
            "INTEGER:7",
        ),
        (
            format!("JSON_VALUE({p}, 'lax $.age' RETURNING INT DEFAULT 0 ON EMPTY)"),
            "INTEGER:0",
        ),
        (
            format!("JSON_QUERY({p}, 'lax $.customer')"),
            r#"STRING:{"name":"Bob","Tier":"gold"}"#,
        ),
        (
            format!("JSON_QUERY(JSON({p}), 'lax $.customer')"),
            r#"JSON:{"name":"Bob","Tier":"gold"}"#,
        ),
        (
            format!("JSON_QUERY({p}, 'lax $.id' WITH CONDITIONAL ARRAY WRAPPER)"),
            "STRING:[7]",
        ),
        (
            format!("JSON_QUERY(JSON({p}), 'lax $.items[*].sku' WITH ARRAY WRAPPER)"),
            r#"JSON:["A1","B2"]"#,
        ),
        (
            format!("JSON_QUERY(JSON({p}), 'lax $.customer.name' RETURNING STRING OMIT QUOTES)"),
            "STRING:Bob",
        ),
        (
            format!("JSON_VALUE(JSON({p}), 'lax $.items[$i].sku' PASSING 1 AS i)"),
            "STRING:B2",
        ),
        (format!("JSON_EXISTS({p}, 'lax $.note')"), "BOOL:true"),
        (format!("JSON_EXISTS({p}, 'strict $.age')"), "BOOL:false"),
        (
            "JSON_VALUE('[1e3]', 'lax $[0].string()')".to_string(),
            "STRING:1.0E3",
        ),
        (
            "JSON_VALUE('[1e3]', 'lax $[0]')".to_string(),
            "STRING:1000.0",
        ),
    ] {
        both(&query, expected);
    }
}

#[test]
fn errors_go_to_on_error_in_both_modes() {
    let p = p();
    for query in [
        "JSON_VALUE('abc', 'lax $.a')".to_string(),
        format!("JSON_VALUE({p}, 'lax $.customer')"),
        format!("JSON_VALUE({p}, 'lax $.items[*].sku')"),
        r#"JSON_VALUE('{"n": 3000000000}', 'lax $.n' RETURNING INT)"#.to_string(),
        r#"JSON_VALUE('{"n": 1e400}', 'lax $.n')"#.to_string(),
        "JSON_VALUE('{}', 'lax $j' PASSING '[1e400]' FORMAT JSON AS j)".to_string(),
        r#"JSON_VALUE('{"d": "2024-01-31"}', 'lax $.d' RETURNING DATE)"#.to_string(),
        format!("JSON_QUERY({p}, 'lax $.items[*].price')"),
        format!("JSON_QUERY({p}, 'lax $.customer' RETURNING VARCHAR(5))"),
    ] {
        both(&query, "NULL");
    }
    both(
        "JSON_QUERY('[1, 2]', 'strict $[5]' EMPTY ARRAY ON ERROR)",
        "STRING:[]",
    );
    both(
        "JSON_QUERY(JSON('{}'), 'lax $.a' EMPTY OBJECT ON EMPTY)",
        "JSON:{}",
    );
    both(
        "JSON_EXISTS('[1]', 'strict $[5]' TRUE ON ERROR)",
        "BOOL:true",
    );
    both("JSON_EXISTS('abc', 'lax $' UNKNOWN ON ERROR)", "NULL");
}

#[test]
fn null_missing_and_passing() {
    for query in [
        "JSON_VALUE(NULL, 'lax $.a')",
        "JSON_VALUE(CAST(NULL AS STRING), 'lax $.a' RETURNING INT)",
        "JSON_QUERY(NULL, 'lax $.a')",
        "JSON_EXISTS(NULL, 'lax $.a')",
        "JSON_VALUE('{}', 'lax $x' PASSING NULL AS x)",
        "JSON_VALUE('{}', 'lax $.a' DEFAULT NULL ON EMPTY)",
        r#"JSON_VALUE('{"a": null}', 'lax $.a' RETURNING INT)"#,
    ] {
        both(query, "NULL");
    }
    for query in [
        "JSON_VALUE(MISSING, 'lax $.a')",
        "JSON_QUERY(MISSING, 'lax $.a')",
        "JSON_EXISTS(MISSING, 'lax $.a')",
    ] {
        both(query, "MISSING");
    }
    both(
        "JSON_EXISTS('{}', 'lax $x' PASSING NULL FORMAT JSON AS x)",
        "BOOL:false",
    );
    both(
        "JSON_VALUE('{}', 'lax $x' PASSING MISSING AS x)",
        "error FEATURE_NOT_SUPPORTED",
    );
    both(
        "JSON_VALUE('{}', 'lax $x + $y' PASSING 2 AS x, 2147483647 AS y RETURNING BIGINT)",
        "NULL",
    );
    both(
        "JSON_VALUE('{}', 'lax $x + $y' PASSING CAST(2 AS BIGINT) AS x, 2147483647 AS y RETURNING BIGINT)",
        "INTEGER:2147483649",
    );
    both(
        "JSON_VALUE('{}', 'lax $x' PASSING TIME '10:20:30' AS x RETURNING TIMESTAMP)",
        "TIMESTAMP \'2024-03-16 10:20:30.0\'",
    );
    both(
        "JSON_QUERY('{}', 'lax $j' PASSING JSON('[1, [2]]') AS j)",
        "STRING:[1,[2]]",
    );
    both(
        "JSON_QUERY(JSON('{}'), 'lax $j[1]' PASSING JSON('[1, [2]]') AS j)",
        "JSON:[2]",
    );
    both(
        "JSON_EXISTS('{\"s\": \"x\"}', 'lax $ ? (@.s == $v)' PASSING 'x' AS v)",
        "BOOL:true",
    );
    both(
        "JSON_VALUE('{}', 'lax $d' PASSING DATE '2024-01-31' AS d RETURNING DATE)",
        "DATE '2024-01-31'",
    );
}

#[test]
fn inputs_of_another_type_at_runtime() {
    let rows = r#"<<{'v': '{"id": 7}'}, {'v': 5}, {'v': `{id: 7}`}>>"#;
    for op in [
        "JSON_VALUE(x.v, 'lax $.id')",
        "JSON_QUERY(x.v, 'lax $.id')",
        "JSON_EXISTS(x.v, 'lax $.id')",
    ] {
        let query = format!("SELECT VALUE {op} FROM {rows} AS x");
        let [permissive, strict] = agree(&query);
        assert!(permissive.contains("MISSING"), "{query}: {permissive}");
        assert_eq!(strict, "error TYPE_UNEXPECTED", "{query}");
    }
    both("JSON_VALUE(`\"abc\"`, 'lax $')", "NULL");
    assert_eq!(
        agree("JSON_VALUE(`{id: 7}`, 'lax $.id')")[0],
        "MISSING".to_string()
    );
}

#[test]
fn defaults_and_returning_types() {
    let p = p();
    for (query, expected) in [
        (
            format!("JSON_VALUE({p}, 'lax $.age' RETURNING INT DEFAULT -1 ON EMPTY)"),
            "INTEGER:-1",
        ),
        (
            format!("JSON_VALUE({p}, 'lax $.age' RETURNING INT DEFAULT TRUE ON EMPTY)"),
            "INTEGER:1",
        ),
        (
            format!("JSON_VALUE({p}, 'lax $.customer' DEFAULT DATE '2024-01-31' ON ERROR)"),
            "STRING:2024-01-31",
        ),
        (
            format!("JSON_VALUE({p}, 'lax $.age' RETURNING CHAR(4) DEFAULT 'ab' ON EMPTY)"),
            "STRING:ab  ",
        ),
        (
            "JSON_VALUE(JSON('{\"a\": 1.5}'), 'lax $.a' RETURNING DECIMAL(5, 2))".to_string(),
            "1.50",
        ),
        (
            "JSON_VALUE('{\"a\": 1.5}', 'lax $.a' RETURNING DOUBLE PRECISION)".to_string(),
            "1.5",
        ),
        (
            "JSON_VALUE('{\"a\": true}', 'lax $.a' RETURNING BOOLEAN)".to_string(),
            "BOOL:true",
        ),
        (
            "JSON_VALUE('{}', 'lax $t' PASSING TIME WITH TIME ZONE '10:20:30+01:00' AS t RETURNING TIME WITH TIME ZONE)"
                .to_string(),
            "TIME WITH TIME ZONE '10:20:30.0 +01:00:00'",
        ),
        (
            "JSON_VALUE('{}', 'lax $t' PASSING TIMESTAMP '2024-01-31 10:20:30.25' AS t RETURNING TIMESTAMP)"
                .to_string(),
            "TIMESTAMP \'2024-01-31 10:20:30.25\'",
        ),
        (
            "JSON_VALUE('{}', 'lax $.a' RETURNING INT DEFAULT -1 ON EMPTY)".to_string(),
            "INTEGER:-1",
        ),
        ("JSON_QUERY('{}', 'lax $' OMIT QUOTES)".to_string(), "STRING:{}"),
        (
            "JSON_VALUE('{}', 'lax $FOO' PASSING 1 AS \"FOO\")".to_string(),
            "STRING:1",
        ),
    ] {
        both(&query, expected);
    }
    for query in [
        "JSON_VALUE('{}', 'lax $' RETURNING INT DEFAULT 'x' ON EMPTY)",
        "JSON_VALUE('{}', 'lax $x')",
        "JSON_VALUE(1, 'lax $')",
        "JSON_VALUE('{}', 'lax $' ERROR ON ERROR)",
    ] {
        let [permissive, strict] = agree(query);
        assert!(permissive.starts_with("compile"), "{query}: {permissive}");
        assert_eq!(permissive, strict, "{query}");
    }
}

#[test]
fn values_of_type_json_survive_the_row() {
    // GROUP BY, DISTINCT, ORDER BY and a nested call keep a value past its row, so the VM copies it into the
    // sorter's or the hash table's bank.
    let rows = r#"<<{'v': '{"a": [1, 2]}', 'k': 2}, {'v': '{"a": [3]}', 'k': 1}, {'v': '{"a": [1, 2]}', 'k': 3}>>"#;
    for (query, expected) in [
        (
            format!("SELECT DISTINCT VALUE JSON_QUERY(JSON(x.v), 'lax $.a') FROM {rows} AS x"),
            "<<JSON:[1,2], JSON:[3]>>",
        ),
        (
            format!(
                "SELECT VALUE j FROM {rows} AS x GROUP BY JSON_QUERY(JSON(x.v), 'lax $.a') AS j"
            ),
            "<<JSON:[1,2], JSON:[3]>>",
        ),
        (
            format!(
                "SELECT VALUE JSON_QUERY(JSON(x.v), 'lax $.a') FROM {rows} AS x ORDER BY x.k"
            ),
            "[JSON:[3], JSON:[1,2], JSON:[1,2]]",
        ),
        (
            format!("SELECT VALUE JSON_VALUE(JSON_QUERY(JSON(x.v), 'lax $.a'), 'lax $[0]') FROM {rows} AS x"),
            "<<STRING:1, STRING:1, STRING:3>>",
        ),
        (
            format!("SELECT VALUE COUNT(JSON(x.v)) FROM {rows} AS x"),
            "<<INTEGER:3>>",
        ),
        (
            format!(
                "SELECT VALUE JSON_QUERY(x.v, 'lax $.a') = JSON_QUERY(JSON('{{\"a\": [1, 2]}}'), 'lax $.a') FROM {rows} AS x"
            ),
            "<<BOOL:false, BOOL:false, BOOL:false>>",
        ),
    ] {
        both(&query, expected);
    }
    both("[JSON('1'), 2]", "[JSON:1, INTEGER:2]");
    both("{'a': JSON('[1]')}", "{a: JSON:[1]}");
    both("COALESCE(NULL, JSON('1'))", "JSON:1");
}

// Two objects with the same members in another order are the same item, though their bytes differ, so DISTINCT
// and GROUP BY keep one of them. That checks the hash against `==`.
#[test]
fn equal_items_encoded_differently_are_one_key() {
    let rows = r#"<<'{"a": 1, "b": 2}', '{"b": 2, "a": 1}', '{"a": 1}'>>"#;
    let distinct = agree(&format!("SELECT DISTINCT VALUE JSON(x) FROM {rows} AS x"));
    let grouped = agree(&format!(
        "SELECT j AS j, COUNT(*) AS n FROM {rows} AS x GROUP BY JSON(x) AS j"
    ));
    for strict in [0, 1] {
        assert!(
            [
                r#"<<JSON:{"a":1,"b":2}, JSON:{"a":1}>>"#,
                r#"<<JSON:{"a":1}, JSON:{"b":2,"a":1}>>"#,
            ]
            .contains(&distinct[strict].as_str()),
            "{}",
            distinct[strict]
        );
        assert!(
            [
                r#"<<{j: JSON:{"a":1,"b":2}, n: INTEGER:2}, {j: JSON:{"a":1}, n: INTEGER:1}>>"#,
                r#"<<{j: JSON:{"a":1}, n: INTEGER:1}, {j: JSON:{"b":2,"a":1}, n: INTEGER:2}>>"#,
            ]
            .contains(&grouped[strict].as_str()),
            "{}",
            grouped[strict]
        );
    }
}

// ORDER BY on values of type JSON, alone and mixed with other types. JSON sorts after every other type but NULL,
// which ASC puts last, and items sort in the canonical order of `partiql-json-item`.
#[test]
fn order_by_values_of_type_json() {
    both(
        "SELECT VALUE v FROM <<JSON('[2]'), JSON('[1]'), 1, 'a', NULL>> AS v ORDER BY v",
        "[INTEGER:1, STRING:a, JSON:[1], JSON:[2], NULL]",
    );
    both(
        "SELECT VALUE v FROM <<JSON('{}'), JSON('[1]'), JSON('null'), JSON('1')>> AS v ORDER BY v DESC",
        "[JSON:{}, JSON:[1], JSON:1, JSON:null]",
    );
}

#[test]
fn the_work_budget_is_per_call_and_fatal_in_both_modes() {
    let query =
        "SELECT VALUE JSON_EXISTS(x, 'lax $[*] ? (@ > 0)') FROM <<'[1,2,3]', '[1,2,3]'>> AS x";
    for strict in [false, true] {
        let (l, v) = (
            legacy(query, strict, Some(1_000)),
            vm(query, strict, Some(1_000)),
        );
        assert_eq!(l, v);
        assert_eq!(v, "<<BOOL:true, BOOL:true>>");
        let (l, v) = (legacy(query, strict, Some(2)), vm(query, strict, Some(2)));
        assert_eq!(l, v);
        assert_eq!(v, "error JSON_LIMIT_EXCEEDED", "strict: {strict}");
    }
}

#[test]
fn returning_timestamp_of_a_time_reads_the_query_clock() {
    let query = "JSON_VALUE('{}', 'lax $t' PASSING TIME '01:02:03' AS t RETURNING TIMESTAMP)";
    // 2024-03-15T23:30-02:00 is March 16 in UTC.
    assert_eq!(vm(query, false, None), "TIMESTAMP \'2024-03-16 1:02:03.0\'");
    let other = DateTime::from_ymd(2000, std::num::NonZeroU8::new(1).expect("a month"), 2);
    assert_eq!(
        vm_with(
            query,
            false,
            ExecutionContext::new().with_now(other),
            |_| {}
        ),
        "TIMESTAMP \'2000-01-02 1:02:03.0\'"
    );
}

// A clock whose date in UTC is past the supported range is an internal error in both engines, not a panic.
#[test]
fn a_clock_at_the_edge_of_the_range_is_an_internal_error() {
    let query = "JSON_VALUE('{}', 'lax $t' PASSING TIME '01:02:03' AS t RETURNING TIMESTAMP)";
    // 9999-12-31T23:30-01:00 is in the year 10000 in UTC.
    let edge = DateTime::from_ymdhms_nano_offset_minutes(
        9999,
        std::num::NonZeroU8::new(12).expect("a month"),
        31,
        23,
        30,
        0,
        0,
        Some(-60),
    );
    for strict in [false, true] {
        assert_eq!(
            legacy_at(query, strict, None, edge.clone()),
            "error INTERNAL_ERROR"
        );
        assert_eq!(
            vm_with(
                query,
                strict,
                ExecutionContext::new().with_now(edge.clone()),
                |_| {}
            ),
            "error INTERNAL_ERROR"
        );
    }
}

// A query clock with no date is refused when the VM binds the context, before any query reads it.
#[test]
fn a_clock_with_no_date_is_refused() {
    let time = DateTime::from_hms_nano_tz(1, 2, 3, 0, None, None);
    assert_eq!(
        vm_with("1", false, ExecutionContext::new().with_now(time), |_| {}),
        "bind type error: the query clock must be a DATE, TIMESTAMP or TIMESTAMP WITH TIME ZONE"
    );
}

// A plan that doesn't come from the logical planner, such as a deserialized one, is checked again when it
// compiles: here the PASSING name no longer matches the path's variable.
#[test]
fn an_invalid_plan_node_is_refused_when_it_compiles() {
    let query = "JSON_VALUE('{}', 'lax $x' PASSING 1 AS x)";
    for strict in [false, true] {
        let mut changed = false;
        let outcome = vm_with(query, strict, ExecutionContext::new(), |logical| {
            let ids: Vec<_> = logical.operators_by_id().map(|(id, _)| id).collect();
            for id in ids {
                if let Some(BindingsOp::ExprQuery(ExprQuery {
                    expr: ValueExpr::Json(JsonExpr::Value(v)),
                    ..
                })) = logical.operator_as_mut(id)
                {
                    v.api.passing[0].name = "y".to_string();
                    changed = true;
                }
            }
        });
        assert!(changed, "the plan has a JSON_VALUE node");
        // The prefix that `JsonExpr::validate`'s refusal gives, not the one `JsonOpSite::new` would.
        assert!(
            outcome.starts_with("plan invalid plan: INVALID_JSON_PATH: "),
            "{outcome}"
        );
    }
}
