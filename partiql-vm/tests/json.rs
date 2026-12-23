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
use partiql_json::{feature, JsonError};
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
        .map_err(|e| {
            let errors: Vec<String> = e.errors.iter().map(ToString::to_string).collect();
            format!("compile {}", errors.join("; "))
        })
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
            Some(EvaluationError::Json(e)) => json_error(e),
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
            Err(EngineError::Json(e)) => return json_error(&e),
            Err(e) => return format!("error {e}"),
        }
    }
    show(&match shape {
        Shape::Bag(_) => Value::from(Bag::from(values)),
        Shape::List(_) => Value::from(List::from(values)),
        Shape::Single(_) => values.into_iter().next().unwrap_or(Value::Missing),
    })
}

/// A JSON error as its code, with the feature name of a refusal of a value of type JSON.
fn json_error(e: &JsonError) -> String {
    let message = e.to_string();
    match [feature::PATH_STEP, feature::UNPIVOT, feature::SELECT_STAR]
        .into_iter()
        .find(|f| message.ends_with(f))
    {
        Some(f) => format!("error {} ({f})", e.code().name()),
        None => format!("error {}", e.code().name()),
    }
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
        // An item that holds a datetime has no JSON text
        Value::Json(j) => match partiql_json::write(j.view(), usize::MAX) {
            Ok(text) => format!("JSON:{}", text.expect("no limit")),
            Err(_) => j.to_string(),
        },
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

// An Ion timestamp may have an offset that an SQL/JSON item can't hold. An SQL literal stops at 18 hours.
#[test]
fn a_passing_offset_past_18_hours_is_not_supported() {
    both(
        "JSON_VALUE('{}', 'lax $t.type()' PASSING `2024-01-27T01:02:03+18:00` AS t)",
        "STRING:timestamp with time zone",
    );
    for offset in ["+18:01", "-23:59"] {
        both(
            &format!(
                "JSON_VALUE('{{}}', 'lax $t.type()' PASSING `2024-01-27T01:02:03{offset}` AS t)"
            ),
            "error FEATURE_NOT_SUPPORTED",
        );
    }
}

#[test]
fn starts_with_reads_a_computed_string() {
    both(
        r#"JSON_QUERY('{"abc": 1, "x": 2}', 'lax $.keyvalue() ? (@.key starts with "ab").value')"#,
        "STRING:1",
    );
    both(
        "JSON_EXISTS('[12]', 'lax $[*] ? (@.string() starts with \"1\")')",
        "BOOL:true",
    );
}

// A strict error names the type of a value it can't take, not the bytes of its tape.
#[test]
fn a_strict_error_names_the_type_not_the_tape() {
    for query in [
        "SELECT SUM(x) AS s FROM <<JSON('1')>> AS x",
        "SELECT EVERY(x) AS s FROM <<JSON('true')>> AS x",
        "COLL_SUM(JSON('1'))",
        "SELECT x FROM <<1>> AS x LIMIT JSON('1')",
    ] {
        let error = vm(query, true, None);
        assert!(error.starts_with("error "), "{query}: {error}");
        assert!(error.contains("JSON"), "{query}: {error}");
        assert!(!error.contains("Json(["), "{query}: {error}");
    }
}

#[test]
fn inputs_of_another_type_at_runtime() {
    let rows = r#"<<{'v': '{"id": 7}'}, {'v': 5}, {'v': `{id: 7}`}>>"#;
    for (op, expected) in [
        (
            "JSON_VALUE(x.v, 'lax $.id')",
            "<<MISSING, MISSING, STRING:7>>",
        ),
        (
            "JSON_QUERY(x.v, 'lax $.id')",
            "<<MISSING, MISSING, STRING:7>>",
        ),
        (
            "JSON_EXISTS(x.v, 'lax $.id')",
            "<<BOOL:true, MISSING, MISSING>>",
        ),
    ] {
        let query = format!("SELECT VALUE {op} FROM {rows} AS x");
        let [permissive, strict] = agree(&query);
        assert_eq!(permissive, expected, "{query}");
        assert_eq!(strict, "error TYPE_UNEXPECTED", "{query}");
    }
    both("JSON_VALUE(`\"abc\"`, 'lax $')", "NULL");
    assert_eq!(
        agree("JSON_VALUE(`{id: 7}`, 'lax $.id')")[0],
        "MISSING".to_string()
    );
}

/// A `PASSING` value is a scalar of SQL/JSON or a value of type JSON.
#[test]
fn passing_refuses_values_that_are_no_item() {
    for value in [
        "<<1>>",
        "{'a': 1}",
        "[1]",
        "INTERVAL '1' DAY",
        "`{{aGk=}}`",
        "`(1 2)`",
    ] {
        let query = format!("JSON_EXISTS('{{}}', 'lax $v' PASSING {value} AS v)");
        assert_eq!(agree(&query), ["error FEATURE_NOT_SUPPORTED"; 2], "{query}");
    }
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

/// The two engines against each other, on random operators, and against PartiQL Kotlin 1.9.0 where they differ from it
/// on purpose.
mod parity {
    use super::*;

    /// A splitmix64 generator, so that every run tries the same queries.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }

        fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
            of[self.below(of.len())]
        }
    }

    const SCALARS: &[&str] = &[
        "0",
        "1",
        "-7",
        "2147483647",
        "9223372036854775807",
        "12345678901234567890",
        "1.50",
        "0.1",
        "2.5e0",
        "1e300",
        "true",
        "false",
        "null",
        "\"\"",
        "\"ab\"",
        "\"12\"",
        "\"2024-01-31\"",
        "\"10:20:30.25\"",
        "\"2024-01-31 10:20:30+01:00\"",
        "\"caf\u{e9} \u{1F600}\"",
    ];

    fn document(rng: &mut Rng, depth: usize) -> String {
        if depth == 0 || rng.below(4) == 0 {
            return rng.pick(SCALARS).to_string();
        }
        let n = rng.below(4);
        let object = rng.below(2) == 0;
        let parts: Vec<String> = (0..n)
            .map(|_| {
                let value = document(rng, depth - 1);
                match object {
                    true => format!("\"{}\": {value}", rng.pick(&["a", "b", "c"])),
                    false => value,
                }
            })
            .collect();
        match object {
            true => format!("{{{}}}", parts.join(", ")),
            false => format!("[{}]", parts.join(", ")),
        }
    }

    fn steps(rng: &mut Rng, start: &str) -> String {
        let mut path = start.to_string();
        for _ in 0..rng.below(4) {
            path.push_str(rng.pick(&[
                ".a", ".b", ".c", ".*", "[*]", "[0]", "[last]", "[1 to 2]", "[$v]",
            ]));
        }
        path
    }

    fn path(rng: &mut Rng) -> String {
        let mut path = format!("{} {}", rng.pick(&["lax", "strict"]), steps(rng, "$"));
        if rng.below(3) == 0 {
            let left = steps(rng, "@");
            let right = rng.pick(&["1", "\"ab\"", "$v", "$w", "null", "true", "1.5"]);
            path.push_str(&match rng.below(4) {
                0 => format!(" ? ({left} == {right})"),
                1 => format!(" ? (!({left} < {right}))"),
                2 => format!(" ? (exists ({left}) && @ <> {right})"),
                _ => format!(" ? (({left} starts with $w) is unknown)"),
            });
        }
        path.push_str(rng.pick(&[
            "",
            "",
            "",
            "",
            ".type()",
            ".size()",
            ".double()",
            ".string()",
            ".number()",
            ".boolean()",
            ".date()",
            ".abs()",
            ".keyvalue()",
            ".keyvalue().id",
            " + 1",
            " * $v",
        ]));
        path
    }

    fn operator(rng: &mut Rng) -> String {
        let mut text = document(rng, 3);
        if rng.below(12) == 0 {
            text.pop();
        }
        let input = match rng.below(12) {
            0 => "NULL".to_string(),
            1 => "MISSING".to_string(),
            2..=6 => format!("JSON('{text}')"),
            _ => format!("'{text}'"),
        };
        let passing = |rng: &mut Rng| {
            rng.pick(&[
                "0",
                "1",
                "CAST(2 AS BIGINT)",
                "1.5",
                "2.5e0",
                "'ab'",
                "'[1, 2]' FORMAT JSON",
                "JSON('{\"a\": 1}')",
                "NULL",
                "MISSING",
                "true",
                "DATE '2024-01-31'",
                "TIME '10:20:30.25'",
                "TIMESTAMP '2024-01-31 10:20:30.25'",
            ])
        };
        let (v, w) = (passing(rng), passing(rng));
        let head = format!("{input}, '{}' PASSING {v} AS v, {w} AS w", path(rng));
        match rng.below(3) {
            0 => {
                let returning = rng.pick(&[
                    "",
                    " RETURNING INT",
                    " RETURNING BIGINT",
                    " RETURNING DECIMAL(10, 2)",
                    " RETURNING DOUBLE PRECISION",
                    " RETURNING BOOLEAN",
                    " RETURNING VARCHAR(3)",
                    " RETURNING CHAR(5)",
                    " RETURNING DATE",
                    " RETURNING TIMESTAMP",
                ]);
                let empty = rng.pick(&["", " NULL ON EMPTY", " DEFAULT NULL ON EMPTY"]);
                let error = rng.pick(&["", " NULL ON ERROR", " DEFAULT NULL ON ERROR"]);
                format!("JSON_VALUE({head}{returning}{empty}{error})")
            }
            1 => {
                let returning = rng.pick(&["", "", " RETURNING STRING", " RETURNING VARCHAR(20)"]);
                let wrapper = rng.pick(&[
                    "",
                    " WITH WRAPPER",
                    " WITH CONDITIONAL WRAPPER",
                    " WITHOUT WRAPPER",
                    " OMIT QUOTES",
                    " KEEP QUOTES",
                ]);
                let on = &["NULL", "EMPTY ARRAY", "EMPTY OBJECT"];
                let (empty, error) = (rng.pick(on), rng.pick(on));
                format!("JSON_QUERY({head}{returning}{wrapper} {empty} ON EMPTY {error} ON ERROR)")
            }
            _ => {
                let error = rng.pick(&["TRUE", "FALSE", "UNKNOWN"]);
                format!("JSON_EXISTS({head} {error} ON ERROR)")
            }
        }
    }

    /// One operator per query, so that the first error of both engines comes from the same call. With a budget near
    /// what the call needs, both run out at the same step, so they count the same steps.
    #[test]
    fn the_engines_agree_on_random_operators() {
        const QUERIES: usize = 4_000;
        let mut rng = Rng(0x5eed_2020);
        let (mut values, mut errors, mut limits) = (0, 0, 0);
        for _ in 0..QUERIES {
            let query = operator(&mut rng);
            let [permissive, strict] = agree(&query);
            for outcome in [&permissive, &strict] {
                let known = !outcome.starts_with("parse") && !outcome.starts_with("bind");
                assert!(known, "{query}: {outcome}");
                assert!(
                    outcome.starts_with("compile") || !outcome.contains("INTERNAL_ERROR"),
                    "{query}: {outcome}"
                );
            }
            match permissive.as_str() {
                "NULL" | "MISSING" => {}
                o if o.starts_with("error") || o.starts_with("compile") => errors += 1,
                _ => values += 1,
            }
            let budget = Some(rng.below(24) as u64);
            let (l, v) = (legacy(&query, false, budget), vm(&query, false, budget));
            assert_eq!(l, v, "{query} with {budget:?} steps");
            limits += usize::from(v == "error JSON_LIMIT_EXCEEDED");
        }
        // The queries reach results, errors and the budget often enough to mean something
        for (what, n) in [("values", values), ("errors", errors), ("limits", limits)] {
            assert!(n > QUERIES / 50, "{n} {what} in {QUERIES} queries");
        }
    }

    /// `RETURNING` casts a scalar as each engine's own `CAST` casts the literal the scalar is typed as, but for two
    /// differences. `CAST` to a DECIMAL with a precision is not implemented, so it is not here.
    #[test]
    fn returning_casts_as_cast_does() {
        let literals = [
            "0",
            "1",
            "-7",
            "300",
            "2147483648",
            "1.5",
            "2.50",
            "-0.05",
            "1.5e0",
            "2.5e0",
            "-3e2",
            "1e10",
            "true",
            "false",
            "'12'",
            "' 12 '",
            "'1.5'",
            "'ab'",
            "''",
            "'true'",
            "'FALSE'",
            "'2024-01-31'",
            "'2024-02-30'",
            "'10:20:30'",
            "'10:20:30.25'",
            "'2024-01-31 10:20:30'",
        ];
        let types = [
            "STRING",
            "VARCHAR(3)",
            "CHAR(3)",
            "SMALLINT",
            "INT",
            "BIGINT",
            "DOUBLE PRECISION",
            "BOOLEAN",
            "DATE",
            "TIME",
            "TIMESTAMP",
        ];
        let mut differences = vec![];
        for literal in literals {
            let json = literal.replace('\'', "\"");
            for ty in types {
                let returning = agree(&format!("JSON_VALUE('{json}', 'strict $' RETURNING {ty})"));
                for (name, cast) in [
                    (
                        "partiql-eval",
                        legacy(&format!("CAST({literal} AS {ty})"), false, None),
                    ),
                    (
                        "partiql-vm",
                        vm(&format!("CAST({literal} AS {ty})"), false, None),
                    ),
                ] {
                    // A failed cast is NULL ON ERROR here, and MISSING there
                    let cast = if cast == "MISSING" {
                        "NULL".to_string()
                    } else {
                        cast
                    };
                    if cast != returning[0] {
                        differences.push(format!(
                            "{name} {literal} AS {ty}: RETURNING {}, CAST {cast}",
                            returning[0]
                        ));
                    }
                }
            }
        }
        // PartiQL Kotlin 1.9.0's cast drops the fraction of a double, and writes a double as Java does. `CAST` rounds, and
        // writes a double as Rust does.
        let mut expected = vec![];
        for (literal, ty, returning, cast) in [
            ("1.5e0", "SMALLINT", "INTEGER:1", "INTEGER:2"),
            ("1.5e0", "INT", "INTEGER:1", "INTEGER:2"),
            ("1.5e0", "BIGINT", "INTEGER:1", "INTEGER:2"),
            ("1e10", "STRING", "STRING:1.0E10", "STRING:10000000000.0"),
            ("1e10", "VARCHAR(3)", "STRING:1.0", "STRING:100"),
            ("1e10", "CHAR(3)", "STRING:1.0", "STRING:100"),
        ] {
            for engine in ["partiql-eval", "partiql-vm"] {
                expected.push(format!(
                    "{engine} {literal} AS {ty}: RETURNING {returning}, CAST {cast}"
                ));
            }
        }
        assert_eq!(differences, expected);
    }

    /// PartiQL's NULL has no type when a query runs, so a NULL of type JSON is one only where lowering sees it. PLK
    /// types it at runtime, gives `false` for the first row here, and refuses the step.
    #[test]
    fn a_null_of_type_json_known_only_at_runtime_is_a_plain_null() {
        both(
            "JSON_EXISTS('{}', 'lax $v' PASSING JSON(NULL) AS v)",
            "BOOL:false",
        );
        both(
            "SELECT VALUE JSON_EXISTS('{}', 'lax $v' PASSING x AS v) FROM <<JSON(NULL), NULL>> AS x",
            "<<BOOL:true, BOOL:true>>",
        );
        assert_eq!(
            agree("SELECT VALUE x.a FROM <<JSON(NULL), {'a': 1}>> AS x")[0],
            "<<INTEGER:1, MISSING>>"
        );
    }

    /// The width of an integer whose type lowering doesn't know comes from its size. PLK keeps the BIGINT and gives
    /// 2147483648.
    #[test]
    fn an_integer_of_unknown_type_takes_its_width_from_its_size() {
        both(
            "SELECT VALUE JSON_VALUE('{}', 'lax $v + 2147483647' PASSING x AS v) FROM <<CAST(1 AS BIGINT)>> AS x",
            "<<NULL>>",
        );
        both(
            "JSON_VALUE('{}', 'lax $v + 2147483647' PASSING CAST(1 AS BIGINT) AS v)",
            "STRING:2147483648",
        );
    }

    /// The VM keeps a datetime to the microsecond, rounded, so a `RETURNING` result differs past it.
    #[test]
    fn the_vm_rounds_a_returning_datetime_to_microseconds() {
        let query = r#"JSON_VALUE('"10:20:30.123456789"', 'lax $.time(9)' RETURNING TIME)"#;
        assert_eq!(legacy(query, false, None), "TIME '10:20:30.123456789'");
        assert_eq!(vm(query, false, None), "TIME '10:20:30.123457'");
    }

    /// Each object keeps its own id when a wrapper copies the items into one array.
    #[test]
    fn keyvalue_ids_stay_after_a_wrapper() {
        both(
            r#"JSON_QUERY('[{"a": 1, "b": 2}, {"a": 3}]', 'lax $[*].keyvalue().id' WITH WRAPPER)"#,
            "STRING:[0,0,1]",
        );
        both(
            r#"JSON_QUERY(JSON('[{"a": 1, "b": 2}, {"a": 3}]'), 'lax $[*].keyvalue()' WITH WRAPPER)"#,
            r#"JSON:[{"key":"a","value":1,"id":0},{"key":"b","value":2,"id":0},{"key":"a","value":3,"id":1}]"#,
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

/// The compile error that refuses `feature` on a value lowering knows has type JSON, in both modes.
fn compile_refusal(feature: &str) -> String {
    format!("compile FEATURE_NOT_SUPPORTED: {feature}")
}

/// The fatal runtime error that refuses `feature` on a value of type JSON, in both modes.
fn runtime_refusal(feature: &str) -> String {
    format!("error FEATURE_NOT_SUPPORTED ({feature})")
}

// The cases of PLK 1.9.0's `JsonFromTest.kt`, with PLK's expected values. A case where PLR differs names why.
mod json_from {
    use super::*;

    #[test]
    fn from_iterates_an_sql_json_array_one_row_per_element_of_type_json() {
        both(
            r#"SELECT VALUE i FROM JSON('[10, "a", [1], {"k": 1}, null]') AS i"#,
            r#"<<JSON:"a", JSON:10, JSON:[1], JSON:null, JSON:{"k":1}>>"#,
        );
    }

    #[test]
    fn at_counts_from_0_as_for_a_partiql_array() {
        both(
            "SELECT VALUE n FROM JSON('[10, 20, 30]') AS i AT n",
            "<<INTEGER:0, INTEGER:1, INTEGER:2>>",
        );
    }

    #[test]
    fn an_empty_sql_json_array_gives_no_rows() {
        both("SELECT VALUE i FROM JSON('[]') AS i", "<<>>");
        both("SELECT VALUE n FROM JSON('[]') AS i AT n", "<<>>");
    }

    #[test]
    fn from_iterates_each_rows_array_in_a_lateral_join() {
        both(
            "SELECT VALUE i FROM << {'v': '[1, 2]'}, {'v': '[3]'} >> AS o, JSON(o.v) AS i",
            "<<JSON:1, JSON:2, JSON:3>>",
        );
    }

    // PLK runs these in permissive mode only.
    #[test]
    fn at_of_a_later_rows_array_is_not_turned_off_by_an_earlier_row() {
        for query in [
            "SELECT VALUE n FROM << {'v': 5}, {'v': [1, 2]} >> AS o, o.v AS i AT n",
            "SELECT VALUE n FROM << {'v': '{}'}, {'v': '[1, 2]'} >> AS o, JSON(o.v) AS i AT n",
        ] {
            for outcome in [legacy(query, false, None), vm(query, false, None)] {
                assert_eq!(outcome, "<<INTEGER:0, INTEGER:1, MISSING>>", "{query}");
            }
        }
    }

    #[test]
    fn an_element_that_is_an_sql_json_array_is_iterated_again() {
        both(
            "SELECT VALUE e FROM JSON('[[1, 2], [3]]') AS i, i AS e",
            "<<JSON:1, JSON:2, JSON:3>>",
        );
    }

    #[test]
    fn a_source_known_only_at_runtime_iterates_both_kinds_of_array() {
        both(
            "SELECT VALUE n FROM << JSON('[1, 2]'), [3] >> AS x, x AS i AT n",
            "<<INTEGER:0, INTEGER:0, INTEGER:1>>",
        );
    }

    #[test]
    fn a_value_of_type_json_that_is_not_an_array_is_one_row_or_an_error() {
        for (json, row) in [
            (r#"JSON('{"a": 1}')"#, r#"<<JSON:{"a":1}>>"#),
            ("JSON('5')", "<<JSON:5>>"),
            ("JSON('null')", "<<JSON:null>>"),
        ] {
            for query in [
                format!("SELECT VALUE i FROM {json} AS i"),
                format!("SELECT VALUE n FROM {json} AS i AT n"),
            ] {
                let [permissive, strict] = agree(&query);
                let expected = if query.contains("AT n") {
                    "<<MISSING>>"
                } else {
                    row
                };
                assert_eq!(permissive, expected, "{query}");
                assert_eq!(strict, "error TYPE_UNEXPECTED", "{query}");
            }
        }
    }

    // In strict mode PLK fails both with TYPE_UNEXPECTED. The legacy engine's scan has no strict check for a value
    // that is not a collection, so it gives one row (partiql/partiql-lang-rust#887), and the VM fails with its own
    // strict mode violation. Only the permissive results are compared.
    #[test]
    fn sql_null_and_missing_keep_the_existing_from_rules() {
        for (query, expected) in [
            ("SELECT VALUE i FROM JSON(NULL) AS i", "<<NULL>>"),
            ("SELECT VALUE i FROM MISSING AS i", "<<MISSING>>"),
            ("SELECT VALUE n FROM JSON(NULL) AS i AT n", "<<MISSING>>"),
            ("SELECT VALUE n FROM MISSING AS i AT n", "<<MISSING>>"),
        ] {
            assert_eq!(legacy(query, false, None), expected, "{query}");
            assert_eq!(vm(query, false, None), expected, "{query}");
        }
    }

    // On a root lowering knows has type JSON, the refusal is a compile error. `i.a` where `i` comes from `FROM
    // JSON(...)` is one in PLK too, which types `i` from its source. PLR has no typer, so it refuses `i.a` when the
    // query runs, with the same code and feature.
    #[test]
    fn a_path_step_on_a_value_of_type_json_is_not_implemented_yet() {
        for query in [
            r#"JSON('{"a": 1}').a"#,
            r#"JSON('{"a": 1}')['a']"#,
            "JSON('[1]')[0]",
            r#"(JSON('{"a": [1]}')).a"#,
            r#"SELECT VALUE i FROM JSON('{"a": [1]}').a AS i"#,
            "JSON('[1, 2]')[*]",
            r#"JSON('{"a": 1}').*"#,
            r#"JSON('{"a": 1}')[CAST('a' AS STRING)]"#,
            "JSON('[1]')[1 + 0]",
            "JSON(NULL).a",
        ] {
            both(query, &compile_refusal(feature::PATH_STEP));
        }
        both(
            "SELECT VALUE n FROM JSON('[1]') AS i, i.a AS n",
            &runtime_refusal(feature::PATH_STEP),
        );
    }

    // `x.*` in an expression has no lowering in PLR yet, for any `x`, so it is a compile error, not PLK's runtime
    // refusal.
    #[test]
    fn a_path_step_on_a_value_known_only_at_runtime_is_not_implemented_either() {
        for query in [
            r#"SELECT VALUE x.a FROM << JSON('{"a": 1}'), 5 >> AS x"#,
            "SELECT VALUE x[0] FROM << JSON('[1]'), 5 >> AS x",
            r#"SELECT VALUE x['a'] FROM << JSON('{"a": 1}'), 5 >> AS x"#,
            r#"SELECT VALUE x[CAST('a' AS STRING)] FROM << JSON('{"a": 1}'), 5 >> AS x"#,
            "SELECT VALUE x[1 + 0] FROM << JSON('[1, 2]'), 5 >> AS x",
        ] {
            both(query, &runtime_refusal(feature::PATH_STEP));
        }
        let [permissive, strict] = agree(r#"SELECT VALUE x.* FROM << JSON('{"a": 1}'), 5 >> AS x"#);
        assert!(permissive.starts_with("compile "), "{permissive}");
        assert_eq!(permissive, strict);
    }

    // PLR has no lowering for `[*]` or `.*` on a value whose type isn't known, so these four PLK cases are compile
    // errors in PLR for any value, not runtime refusals.
    #[test]
    fn a_wildcard_step_on_a_value_known_only_at_runtime_has_no_lowering() {
        for query in [
            "SELECT VALUE x[*] FROM << JSON('[1, 2]'), [3] >> AS x",
            r#"SELECT VALUE x.* FROM << JSON('{"a": 1}'), {'b': 2} >> AS x"#,
            "SELECT VALUE x[*] FROM << JSON(NULL), [3] >> AS x",
            "SELECT VALUE x[*] FROM << [1, 2], <<3>>, 5, NULL, MISSING >> AS x",
        ] {
            let [permissive, strict] = agree(query);
            assert!(permissive.starts_with("compile "), "{query}: {permissive}");
            assert_eq!(permissive, strict, "{query}");
        }
    }

    // PLK's planner reports these, and the plan fails again at runtime when the listener doesn't throw. PLR has no
    // such listener, so the compile error is the outcome.
    #[test]
    fn an_error_the_planner_reports_is_a_compile_error() {
        both(
            "SELECT VALUE i FROM JSON('[1]')[*] AS i",
            &compile_refusal(feature::PATH_STEP),
        );
        both(
            r#"SELECT VALUE i FROM JSON('{"a": 1}').* AS i"#,
            &compile_refusal(feature::PATH_STEP),
        );
        both(
            "SELECT k FROM UNPIVOT JSON('{}') AS v AT k",
            &compile_refusal(feature::UNPIVOT),
        );
    }

    // The compile error and the runtime error name the same feature. Of PLK's four pairs, PLR runs only the path
    // step one at runtime: it has no lowering for `[*]` or `.*` on an unknown type, and a lateral `UNPIVOT` gives no
    // rows on the legacy engine and has no plan on the VM, for any value. An `UNPIVOT` whose root has a type known
    // only at runtime runs on the legacy engine only, as the VM has no `UNPIVOT` yet.
    #[test]
    fn the_compile_and_runtime_refusals_name_the_same_feature() {
        both(
            r#"JSON('{"a": 1}').a"#,
            &compile_refusal(feature::PATH_STEP),
        );
        both(
            r#"SELECT VALUE x.a FROM << JSON('{"a": 1}'), 5 >> AS x"#,
            &runtime_refusal(feature::PATH_STEP),
        );
        let query = "SELECT k FROM UNPIVOT COALESCE(JSON('{}'), 5) AS v AT k";
        for strict in [false, true] {
            assert_eq!(
                legacy(query, strict, None),
                runtime_refusal(feature::UNPIVOT)
            );
        }
    }

    // PLK refuses both at compile time, as it types `i` and `j` from their sources. PLR has no lowering for
    // `SELECT x.*` yet, so both are compile errors of another kind.
    #[test]
    fn select_x_star_on_a_value_of_type_json() {
        for query in [
            r#"SELECT i.* FROM JSON('[{"a": 1}]') AS i"#,
            "SELECT j.* FROM << {'v': 1} >> AS t, JSON('{}') AS j",
        ] {
            let [permissive, strict] = agree(query);
            assert!(permissive.starts_with("compile "), "{query}: {permissive}");
            assert_eq!(permissive, strict, "{query}");
        }
        both(
            "SELECT JSON('{}').* FROM <<1>> AS t",
            &compile_refusal(feature::SELECT_STAR),
        );
    }

    // The lateral case gives no rows on the legacy engine and has no plan on the VM, for any value, so only the
    // two with a root of known type JSON run.
    #[test]
    fn unpivot_of_a_value_of_type_json_is_not_specified_yet() {
        for query in [
            r#"SELECT k, v FROM UNPIVOT JSON('{"a": 1}') AS v AT k"#,
            "SELECT k, v FROM UNPIVOT JSON(NULL) AS v AT k",
        ] {
            both(query, &compile_refusal(feature::UNPIVOT));
        }
    }
}

// Set operations, `IN`, `||`, `CAST` and the clauses that take a value of type JSON as it is.
mod json_clauses {
    use super::*;

    #[test]
    fn a_set_operation_operand_iterates_an_sql_json_array() {
        both(
            "JSON('[1,2]') OUTER UNION ALL <<3>>",
            "<<INTEGER:3, JSON:1, JSON:2>>",
        );
        both("JSON('[1,2]') OUTER EXCEPT ALL <<JSON('1')>>", "<<JSON:2>>");
        both(
            "JSON('[1,2,2]') OUTER INTERSECT ALL <<JSON('2')>>",
            "<<JSON:2>>",
        );
        let [permissive, strict] = agree("JSON('5') OUTER UNION ALL <<3>>");
        assert_eq!(permissive, "<<INTEGER:3, JSON:5>>");
        assert_eq!(strict, "error TYPE_UNEXPECTED");
    }

    // PLK has no overload of `in_collection` or `concat` for a value of type JSON: FUNCTION_TYPE_MISMATCH, before
    // the NULL rules. `IN` doesn't iterate an SQL/JSON array.
    #[test]
    fn in_and_concat_have_no_overload_for_json() {
        for (query, permissive) in [
            ("1 IN JSON('[1]')", "MISSING"),
            (
                "SELECT VALUE 1 IN x FROM <<JSON('[1]'), [1]>> AS x",
                "<<BOOL:true, MISSING>>",
            ),
            (
                "SELECT VALUE NULL IN x FROM <<JSON('[1]')>> AS x",
                "<<MISSING>>",
            ),
            (
                "SELECT VALUE x || 'a' FROM <<JSON('1')>> AS x",
                "<<MISSING>>",
            ),
            (
                "SELECT VALUE NULL || x FROM <<JSON('1'), 'b'>> AS x",
                "<<MISSING, NULL>>",
            ),
        ] {
            assert_eq!(
                agree(query),
                [permissive, "error FUNCTION_TYPE_MISMATCH"],
                "{query}"
            );
        }
    }

    // PLK has no cast from JSON. When the operand's type is known at compile time, every row is UNDEFINED_CAST, an
    // SQL NULL of type JSON included. Otherwise NULL and MISSING keep their rules.
    #[test]
    fn a_cast_from_json_is_undefined() {
        for query in [
            "CAST(JSON('1') AS INT)",
            "CAST(JSON(NULL) AS INT)",
            "CAST(JSON(MISSING) AS STRING)",
            "CAST(JSON_QUERY(JSON('[1]'), 'lax $[0]') AS INT)",
        ] {
            assert_eq!(agree(query), ["MISSING", "error UNDEFINED_CAST"], "{query}");
        }
        assert_eq!(
            agree("SELECT VALUE CAST(x AS INT) FROM <<JSON('1'), 5, JSON(NULL)>> AS x"),
            ["<<INTEGER:5, MISSING, NULL>>", "error UNDEFINED_CAST"]
        );
    }

    // PLK 1.9.0 fails `CAST(x AS JSON)` at compile time with INTERNAL_ERROR, for any `x`.
    #[test]
    fn a_cast_to_json_is_an_internal_error_as_in_plk() {
        for query in [
            "CAST('{}' AS JSON)",
            "CAST(NULL AS JSON)",
            "CAST(JSON('1') AS json)",
        ] {
            both(
                query,
                "compile INTERNAL_ERROR: CAST to JSON is not supported",
            );
        }
    }

    // `WHERE`, `HAVING` and `ON` take a value of type JSON as not true, and `COUNT` counts an SQL/JSON null.
    // `IS STRUCT`, `IS LIST` and `IS STRING` have no lowering yet, for any value.
    #[test]
    fn other_clauses_take_json_as_it_is() {
        both("SELECT VALUE 1 FROM <<1>> AS x WHERE JSON('true')", "<<>>");
        both(
            "SELECT VALUE COUNT(*) FROM <<1>> AS x GROUP BY x HAVING JSON('true')",
            "<<>>",
        );
        both(
            "SELECT VALUE 1 FROM <<1>> AS x JOIN <<2>> AS y ON JSON('true')",
            "<<>>",
        );
        both(
            "SELECT VALUE COUNT(j) FROM <<JSON('null'), JSON('1')>> AS j",
            "<<INTEGER:2>>",
        );
    }
}
