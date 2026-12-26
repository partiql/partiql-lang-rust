//! `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` at runtime, through `partiql_json::ops`. The cases port PLK
//! 1.9.0's `partiql-spi/src/test/kotlin/org/partiql/spi/internal/value/json/JsonQueryOperatorsTest.kt`, on the
//! RFC's sample document. PLR has no CLOB, so the CLOB cases are not ported. The cases of `json_value_default`
//! and of the planner's instance lookup are compile-time checks, ported in `partiql-eval/tests/json_query_operators.rs`.
//! `constant arguments are checked` is not ported: PLK passes the path and the options to a function as values, and
//! here they are a compiled path and enums, so a wrong one doesn't build.

use std::time::{Duration, Instant};

use partiql_json::cast::{CastValue, SqlJsonType};
use partiql_json::ops::{
    json_exists, json_query, json_value, ExistsOutcome, JsonExistsOn, JsonOpSite, JsonOut,
    JsonQueryOn, JsonQueryOptions, JsonQuotes, JsonValueOptions, JsonWrapper, OpCx, OpScratch,
    PassingSpec, QueryOutcome, SqlIn, ValueOutcome,
};
use partiql_json::path::{compile, PathLimits};
use partiql_json::{JsonError, JsonErrorCode};
use partiql_json_item::{JsonDate, JsonItem, JsonTime};

const DOC: &str = r#"{"id": 7, "customer": {"name": "Bob", "Tier": "gold"},
    "items": [{"sku": "A1", "price": 10.5}, {"sku": "B2", "price": 4}], "note": null}"#;

const TODAY: JsonDate = JsonDate {
    year: 2026,
    month: 12,
    day: 17,
};

fn cx() -> OpCx {
    OpCx::new(PathLimits::default(), TODAY)
}

fn json(text: &str) -> JsonItem {
    partiql_json::parse(text, false).expect("JSON text")
}

/// One `PASSING` argument: its name, value and `FORMAT JSON`.
struct Arg<'a> {
    name: &'a str,
    value: SqlIn<'a>,
    spec: PassingSpec,
}

fn arg<'a>(name: &'a str, value: SqlIn<'a>) -> Arg<'a> {
    Arg {
        name,
        value,
        spec: PassingSpec::default(),
    }
}

fn format_json<'a>(name: &'a str, value: SqlIn<'a>) -> Arg<'a> {
    Arg {
        name,
        value,
        spec: PassingSpec::new(true, false, None),
    }
}

fn site(path: &str, args: &[Arg<'_>]) -> Result<JsonOpSite, JsonErrorCode> {
    let names: Vec<&str> = args.iter().map(|a| a.name).collect();
    let p = compile(path, &names).map_err(|e| match e.code() {
        partiql_json::path::PathErrorCode::InvalidJsonPath => JsonErrorCode::InvalidJsonPath,
        _ => JsonErrorCode::InternalError,
    })?;
    Ok(JsonOpSite::new(&p, &names, args.iter().map(|a| a.spec).collect()).expect("a site"))
}

/// A `JSON_VALUE` outcome as text: `NULL`, `MISSING`, `EMPTY DEFAULT`, `ERROR DEFAULT`, or the value.
fn show_value(r: Result<ValueOutcome, JsonError>) -> String {
    match r {
        Ok(ValueOutcome::Missing) => "MISSING".into(),
        Ok(ValueOutcome::Null) => "NULL".into(),
        Ok(ValueOutcome::EmptyDefault) => "EMPTY DEFAULT".into(),
        Ok(ValueOutcome::ErrorDefault) => "ERROR DEFAULT".into(),
        Ok(ValueOutcome::Value(CastValue::String(s))) => s.into_owned(),
        Ok(ValueOutcome::Value(v)) => format!("{v:?}"),
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("error {}", e.code()),
    }
}

struct Value<'a> {
    input: SqlIn<'a>,
    path: &'a str,
    returning: SqlJsonType,
    on_empty: bool,
    on_error: bool,
    args: Vec<Arg<'a>>,
}

fn v<'a>(input: SqlIn<'a>, path: &'a str) -> Value<'a> {
    Value {
        input,
        path,
        returning: SqlJsonType::String,
        on_empty: false,
        on_error: false,
        args: vec![],
    }
}

impl<'a> Value<'a> {
    fn returning(mut self, ty: SqlJsonType) -> Self {
        self.returning = ty;
        self
    }
    fn defaults(mut self, on_empty: bool, on_error: bool) -> Self {
        self.on_empty = on_empty;
        self.on_error = on_error;
        self
    }
    fn args(mut self, args: Vec<Arg<'a>>) -> Self {
        self.args = args;
        self
    }
    fn run(self) -> String {
        let site = match site(self.path, &self.args) {
            Ok(s) => s,
            Err(code) => return format!("error {code}"),
        };
        let options = JsonValueOptions::new(self.returning, self.on_empty, self.on_error);
        let passing: Vec<SqlIn<'_>> = self.args.iter().map(|a| a.value).collect();
        show_value(json_value(
            &site,
            &options,
            self.input,
            &passing,
            &mut OpScratch::new(),
            &cx(),
        ))
    }
}

struct Query<'a> {
    input: SqlIn<'a>,
    path: &'a str,
    options: JsonQueryOptions,
    args: Vec<Arg<'a>>,
}

fn q<'a>(input: SqlIn<'a>, path: &'a str) -> Query<'a> {
    Query {
        input,
        path,
        options: JsonQueryOptions::new(
            None,
            JsonWrapper::Without,
            JsonQuotes::Keep,
            JsonQueryOn::Null,
            JsonQueryOn::Null,
        ),
        args: vec![],
    }
}

impl<'a> Query<'a> {
    fn returning(mut self, ty: SqlJsonType) -> Self {
        self.options.returning = Some(ty);
        self
    }
    fn wrapper(mut self, w: JsonWrapper) -> Self {
        self.options.wrapper = w;
        self
    }
    fn omit(mut self) -> Self {
        self.options.quotes = JsonQuotes::Omit;
        self
    }
    fn on_empty(mut self, b: JsonQueryOn) -> Self {
        self.options.on_empty = b;
        self
    }
    fn on_error(mut self, b: JsonQueryOn) -> Self {
        self.options.on_error = b;
        self
    }
    fn args(mut self, args: Vec<Arg<'a>>) -> Self {
        self.args = args;
        self
    }
    /// `JSON:<text>` for a value of type JSON, `STRING:<text>` for a string, `NULL`, `MISSING` or the error code.
    fn run(self) -> String {
        let site = site(self.path, &self.args).expect("a path");
        let passing: Vec<SqlIn<'_>> = self.args.iter().map(|a| a.value).collect();
        match json_query(
            &site,
            &self.options,
            self.input,
            &passing,
            &mut OpScratch::new(),
            &cx(),
        ) {
            Ok(QueryOutcome::Missing) => "MISSING".into(),
            Ok(QueryOutcome::Null) => "NULL".into(),
            Ok(QueryOutcome::Text(s)) => format!("STRING:{s}"),
            Ok(QueryOutcome::Json(out)) => {
                let view = match &out {
                    JsonOut::Input(v) | JsonOut::Passing(_, v) => *v,
                    JsonOut::Item(i) => i.view(),
                    other => panic!("{other:?}"),
                };
                format!(
                    "JSON:{}",
                    partiql_json::write(view, usize::MAX)
                        .expect("text")
                        .expect("no limit")
                )
            }
            Ok(other) => format!("{other:?}"),
            Err(e) => format!("error {}", e.code()),
        }
    }
}

fn exists(input: SqlIn<'_>, path: &str, on_error: JsonExistsOn, args: Vec<Arg<'_>>) -> String {
    let site = site(path, &args).expect("a path");
    let passing: Vec<SqlIn<'_>> = args.iter().map(|a| a.value).collect();
    match json_exists(
        &site,
        on_error,
        input,
        &passing,
        &mut OpScratch::new(),
        &cx(),
    ) {
        Ok(ExistsOutcome::Bool(b)) => b.to_string(),
        Ok(ExistsOutcome::Null) => "NULL".into(),
        Ok(ExistsOutcome::Missing) => "MISSING".into(),
        Ok(other) => format!("{other:?}"),
        Err(e) => format!("error {}", e.code()),
    }
}

fn e(input: SqlIn<'_>, path: &str) -> String {
    exists(input, path, JsonExistsOn::False, vec![])
}

fn s(text: &str) -> SqlIn<'_> {
    SqlIn::String(text)
}

#[test]
fn json_value_reads_a_scalar_as_string_by_default() {
    let pj = json(DOC);
    assert_eq!(v(s(DOC), "lax $.customer.name").run(), "Bob");
    assert_eq!(v(SqlIn::Json(pj.view()), "lax $.id").run(), "7");
}

#[test]
fn json_value_casts_to_the_returning_type() {
    use SqlJsonType::*;
    assert_eq!(v(s(DOC), "lax $.id").returning(Integer).run(), "Integer(7)");
    assert_eq!(
        v(s(DOC), "lax $.items[0].price")
            .returning(Decimal {
                precision: 5,
                scale: 2
            })
            .run(),
        "Decimal { unscaled: 1050, scale: 2 }"
    );
    assert_eq!(
        v(s(DOC), "lax $.items[0].price").returning(Double).run(),
        "Double(10.5)"
    );
    assert_eq!(
        v(s(r#"{"d": "2024-01-31"}"#), "lax $.d.date()")
            .returning(Date)
            .run(),
        "Date(JsonDate { year: 2024, month: 1, day: 31 })"
    );
    assert_eq!(
        v(s(r#"{"b": " TRUE "}"#), "lax $.b")
            .returning(Boolean)
            .run(),
        "Boolean(true)"
    );
    // PartiQL's CAST: a boolean is 1 or 0, a number is true unless it is 0, and a string reads as Ion's numbers.
    assert_eq!(
        v(s(r#"{"b": true}"#), "lax $.b").returning(Integer).run(),
        "Integer(1)"
    );
    assert_eq!(
        v(s(r#"{"n": 0.0}"#), "lax $.n").returning(Boolean).run(),
        "Boolean(false)"
    );
    assert_eq!(
        v(s(r#"{"s": "0x10"}"#), "lax $.s").returning(Integer).run(),
        "Integer(16)"
    );
    assert_eq!(
        v(s(r#"{"s": "1_000"}"#), "lax $.s")
            .returning(Integer)
            .run(),
        "Integer(1000)"
    );
    assert_eq!(
        v(s(r#"{"n": -2.5e0}"#), "lax $.n").returning(Real).run(),
        "Real(-2.5)"
    );
    // CAST truncates.
    assert_eq!(
        v(s(r#"{"n": 12}"#), "lax $.n")
            .returning(Varchar(Some(1)))
            .run(),
        "1"
    );
    // CAST reads a string as a datetime, and so does a path's .date().
    assert_eq!(
        v(s(r#"{"d": "2024-01-31"}"#), "lax $.d")
            .returning(Date)
            .run(),
        "Date(JsonDate { year: 2024, month: 1, day: 31 })"
    );
    assert_eq!(
        v(s(r#"{"d": "2024-01-31"}"#), "lax $.d.date()").run(),
        "2024-01-31"
    );
    // Code points, not UTF-16 units.
    assert_eq!(
        v(s(r#"{"s": "😀😀"}"#), "lax $.s")
            .returning(Varchar(Some(1)))
            .run(),
        "😀"
    );
    // A character string result is PartiQL's CAST text, as the RFC says, not SQL:2023's (TRUE, 1.5E0).
    for (text, expected) in [
        ("true", "true"),
        ("1e3", "1000.0"),
        ("1.5e0", "1.5"),
        ("1e23", "1.0E23"),
        ("1e7", "1.0E7"),
        ("0.001e0", "0.001"),
        ("10.50", "10.50"),
        ("0.0000001", "1E-7"),
        ("-7", "-7"),
    ] {
        let doc = format!(r#"{{"b": {text}}}"#);
        assert_eq!(v(s(&doc), "lax $.b").run(), expected, "{text}");
    }
    assert_eq!(
        v(s(DOC), "lax $.id").returning(Varchar(Some(10))).run(),
        "7"
    );
    assert_eq!(
        v(s(DOC), "lax $.customer.name").returning(Char(5)).run(),
        "Bob  "
    );
}

#[test]
fn json_value_gives_null_for_sql_json_null_empty_and_errors_by_default() {
    use SqlJsonType::*;
    assert_eq!(v(s(DOC), "lax $.note").run(), "NULL");
    assert_eq!(v(s(DOC), "lax $.age").run(), "NULL"); // empty
    assert_eq!(v(s(DOC), "lax $.customer").run(), "NULL"); // 2203F, ON ERROR
    assert_eq!(v(s(DOC), "lax $.items[*].sku").run(), "NULL"); // 22034
    assert_eq!(v(s("abc"), "lax $.a").run(), "NULL"); // 22032
    assert_eq!(
        v(s(r#"{"n": 3000000000}"#), "lax $.n")
            .returning(Integer)
            .run(),
        "NULL"
    ); // 22003
    assert_eq!(
        v(s(DOC), "lax $.customer.name").returning(Integer).run(),
        "NULL"
    ); // 22018
    assert_eq!(
        v(s(r#"{"d": "2024-01-31"}"#), "lax $.d.date()")
            .returning(Time)
            .run(),
        "NULL"
    ); // 2203G
    assert_eq!(v(s(r#"{"n": 1e400}"#), "lax $.n").run(), "NULL"); // 22032: too large for DOUBLE PRECISION
    assert_eq!(
        v(s(r#"{"n": 40000}"#), "lax $.n").returning(SmallInt).run(),
        "NULL"
    ); // 22003, not wrapped
    assert_eq!(v(s(DOC), "lax $.note").returning(Integer).run(), "NULL");
}

#[test]
fn json_value_default_on_empty_and_on_error() {
    use SqlJsonType::*;
    assert_eq!(
        v(s(DOC), "lax $.age")
            .returning(Integer)
            .defaults(true, false)
            .run(),
        "EMPTY DEFAULT"
    );
    // Strict mode: a missing member is an error, so ON ERROR applies, not ON EMPTY.
    assert_eq!(
        v(s(DOC), "strict $.age")
            .returning(Integer)
            .defaults(true, true)
            .run(),
        "ERROR DEFAULT"
    );
    assert_eq!(
        v(s(DOC), "lax $.age")
            .returning(Integer)
            .defaults(true, true)
            .run(),
        "EMPTY DEFAULT"
    );
    // Only a status reaches ON ERROR: SQL/JSON null is NULL, with a default or not.
    assert_eq!(
        v(s(DOC), "lax $.note")
            .returning(Integer)
            .defaults(true, true)
            .run(),
        "NULL"
    );
}

#[test]
fn null_and_missing_inputs() {
    assert_eq!(v(SqlIn::Null, "lax $.a").run(), "NULL");
    assert_eq!(v(SqlIn::Missing, "lax $.a").run(), "MISSING");
    assert_eq!(q(SqlIn::Null, "lax $.a").run(), "NULL");
    assert_eq!(q(SqlIn::Missing, "lax $.a").run(), "MISSING");
    assert_eq!(e(SqlIn::Missing, "lax $.a"), "MISSING");
    assert_eq!(e(SqlIn::Null, "lax $.a"), "NULL");
    // Before the PASSING arguments are read.
    assert_eq!(
        v(SqlIn::Null, "lax $x")
            .args(vec![arg("x", SqlIn::Missing)])
            .run(),
        "NULL"
    );
}

#[test]
fn an_input_of_another_type_at_runtime_is_type_unexpected() {
    assert_eq!(v(SqlIn::Int(5), "lax $").run(), "error TYPE_UNEXPECTED");
    assert_eq!(
        v(SqlIn::Other("STRUCT"), "lax $").run(),
        "error TYPE_UNEXPECTED"
    );
    assert_eq!(e(SqlIn::Int(1), "lax $"), "error TYPE_UNEXPECTED");
    assert_eq!(q(SqlIn::Bool(true), "lax $").run(), "error TYPE_UNEXPECTED");
    // TYPE_UNEXPECTED is not fatal: an engine gives MISSING for it in permissive mode.
    let err = partiql_json::JsonError::type_unexpected("INT", &["STRING", "JSON"]);
    assert!(!err.is_fatal());
    assert_eq!(err.sqlstate(), None);
}

#[test]
fn a_parser_data_exception_is_a_status_a_parser_limit_is_raised() {
    assert_eq!(
        v(s("{}"), "lax $j")
            .args(vec![format_json("j", s("1e400"))])
            .run(),
        "NULL"
    );
    assert_eq!(e(s("[1e400]"), "lax $"), "false");
    let deep = format!("{}{}", "[".repeat(300), "]".repeat(300));
    assert_eq!(v(s(&deep), "lax $").run(), "error JSON_LIMIT_EXCEEDED");
    // A lone surrogate is FEATURE_NOT_SUPPORTED, raised as it is.
    assert_eq!(
        v(s(r#"["\ud800"]"#), "lax $").run(),
        "error FEATURE_NOT_SUPPORTED"
    );
}

#[test]
fn json_query_returns_json_for_a_json_input_and_json_text_for_a_string_input() {
    let pj = json(DOC);
    assert_eq!(
        q(SqlIn::Json(pj.view()), "lax $.customer").run(),
        r#"JSON:{"name":"Bob","Tier":"gold"}"#
    );
    assert_eq!(q(s(r#"{"a": [1]}"#), "lax $.a").run(), "STRING:[1]");
}

#[test]
fn json_query_shares_the_input_tape() {
    let pj = json(DOC);
    let site = site("lax $.customer", &[]).expect("a path");
    let options = q(SqlIn::Null, "").options;
    let out = json_query(
        &site,
        &options,
        SqlIn::Json(pj.view()),
        &[],
        &mut OpScratch::new(),
        &cx(),
    );
    let Ok(QueryOutcome::Json(JsonOut::Input(view))) = out else {
        panic!("{out:?}");
    };
    let sub = pj.sub_item(view).expect("a node of the input");
    assert_eq!(
        sub.to_string(),
        json(r#"{"name": "Bob", "Tier": "gold"}"#).to_string()
    );
    // A PASSING value of type JSON is shared too.
    let site = site_of("lax $j.items[1]", &["j"]);
    let empty = json("{}");
    let out = json_query(
        &site,
        &options,
        SqlIn::Json(empty.view()),
        &[SqlIn::Json(pj.view())],
        &mut OpScratch::new(),
        &cx(),
    );
    assert!(
        matches!(out, Ok(QueryOutcome::Json(JsonOut::Passing(0, _)))),
        "{out:?}"
    );
}

fn site_of(path: &str, names: &[&str]) -> JsonOpSite {
    let p = compile(path, names).expect("a path");
    JsonOpSite::new(&p, names, vec![PassingSpec::default(); names.len()]).expect("a site")
}

#[test]
fn json_query_wrappers_by_result_type() {
    use JsonWrapper::*;
    let pj = json(DOC);
    let j = || SqlIn::Json(pj.view());
    assert_eq!(q(j(), "lax $.items[*].price").run(), "NULL"); // 22034
    assert_eq!(
        q(j(), "lax $.items[*].price").wrapper(Conditional).run(),
        "JSON:[10.5,4]"
    );
    // A JSON result: one item isn't wrapped.
    assert_eq!(q(j(), "lax $.id").wrapper(Conditional).run(), "JSON:7");
    assert_eq!(q(j(), "lax $.id").wrapper(Unconditional).run(), "JSON:[7]");
    // A string result wraps a scalar.
    assert_eq!(
        q(s(r#"{"id": 7}"#), "lax $.id").wrapper(Conditional).run(),
        "STRING:[7]"
    );
    assert_eq!(
        q(s(r#"{"c": {"a": 1}}"#), "lax $.c")
            .wrapper(Conditional)
            .run(),
        r#"STRING:{"a":1}"#
    );
}

#[test]
fn json_query_quotes() {
    let pj = json(DOC);
    assert_eq!(
        q(SqlIn::Json(pj.view()), "lax $.customer.name")
            .returning(SqlJsonType::String)
            .run(),
        "STRING:\"Bob\""
    );
    assert_eq!(
        q(SqlIn::Json(pj.view()), "lax $.customer.name")
            .returning(SqlJsonType::String)
            .omit()
            .run(),
        "STRING:Bob"
    );
    // OMIT QUOTES casts the string, so VARCHAR(n) cuts it rather than going to ON ERROR.
    assert_eq!(
        q(s(DOC), "lax $.customer.name")
            .returning(SqlJsonType::Varchar(Some(2)))
            .omit()
            .run(),
        "STRING:Bo"
    );
}

#[test]
fn json_query_on_empty_and_on_error() {
    use JsonQueryOn::*;
    let pj = json(DOC);
    let j = || SqlIn::Json(pj.view());
    assert_eq!(q(j(), "lax $.age").run(), "NULL");
    assert_eq!(q(j(), "lax $.age").on_empty(EmptyArray).run(), "JSON:[]");
    assert_eq!(q(j(), "lax $.age").on_empty(EmptyObject).run(), "JSON:{}");
    assert_eq!(
        q(j(), "strict $.age")
            .on_empty(EmptyArray)
            .on_error(EmptyObject)
            .run(),
        "JSON:{}"
    );
    assert_eq!(
        q(j(), "lax $.items[*].price").on_error(EmptyArray).run(),
        "JSON:[]"
    );
    assert_eq!(q(s("abc"), "lax $.a").run(), "NULL");
    // A datetime has no JSON text (9.43), so a string result is an error, which ON ERROR handles.
    assert_eq!(
        q(s(r#"{"d": "2024-01-01"}"#), "lax $.d.date()")
            .returning(SqlJsonType::String)
            .run(),
        "NULL"
    );
    // The text doesn't fit.
    assert_eq!(
        q(j(), "lax $.customer")
            .returning(SqlJsonType::Varchar(Some(5)))
            .run(),
        "NULL"
    );
    // 3 code points.
    assert_eq!(
        q(s(r#"["😀"]"#), "lax $[0]")
            .returning(SqlJsonType::Varchar(Some(3)))
            .run(),
        "STRING:\"😀\""
    );
    // EMPTY ARRAY ON EMPTY that doesn't fit VARCHAR(1) is 22032, which goes to ON ERROR.
    assert_eq!(
        q(j(), "lax $.age")
            .returning(SqlJsonType::Varchar(Some(1)))
            .on_empty(EmptyArray)
            .run(),
        "NULL"
    );
    assert_eq!(
        q(j(), "lax $.age")
            .returning(SqlJsonType::Varchar(Some(2)))
            .on_empty(EmptyArray)
            .run(),
        "STRING:[]"
    );
    // An ON ERROR result that doesn't fit is FEATURE_NOT_SUPPORTED, since raising a status isn't built yet.
    assert_eq!(
        q(j(), "strict $.age")
            .returning(SqlJsonType::Varchar(Some(1)))
            .on_error(EmptyObject)
            .run(),
        "error FEATURE_NOT_SUPPORTED"
    );
}

#[test]
fn json_query_stops_writing_at_the_results_length() {
    // 2^21 items, whose text is millions of characters: a short result stops after its length.
    let path = format!("lax ${}", "[0,0]".repeat(21));
    let start = Instant::now();
    assert_eq!(
        q(s("[0]"), &path)
            .returning(SqlJsonType::Varchar(Some(100)))
            .wrapper(JsonWrapper::Unconditional)
            .run(),
        "NULL"
    );
    assert!(start.elapsed() < Duration::from_secs(30));
}

#[test]
fn omit_quotes_with_a_json_result_is_not_supported() {
    let pj = json(DOC);
    assert_eq!(
        q(SqlIn::Json(pj.view()), "lax $.id").omit().run(),
        "error FEATURE_NOT_SUPPORTED"
    );
}

#[test]
fn json_exists_finds_items() {
    use JsonExistsOn::*;
    assert_eq!(e(s(DOC), "lax $.note"), "true"); // SQL/JSON null is found
    assert_eq!(e(s(DOC), "lax $.age"), "false");
    assert_eq!(e(s(DOC), "strict $.age"), "false");
    assert_eq!(exists(s(DOC), "strict $.age", True, vec![]), "true");
    assert_eq!(exists(s(DOC), "strict $.age", Unknown, vec![]), "NULL");
    assert_eq!(e(s("abc"), "lax $.a"), "false");
    assert_eq!(exists(s(DOC), "strict $.age", False, vec![]), "false");
}

#[test]
fn passing_arguments() {
    let pj = json(DOC);
    let date = JsonDate {
        year: 2024,
        month: 1,
        day: 1,
    };
    assert_eq!(
        v(SqlIn::Json(pj.view()), "lax $.items[$i].sku")
            .args(vec![arg("i", SqlIn::Int(1))])
            .run(),
        "B2"
    );
    assert_eq!(
        v(s("{}"), "lax $s.type()")
            .args(vec![arg("s", s("x"))])
            .run(),
        "string"
    );
    assert_eq!(
        v(s("{}"), "lax $d.type()")
            .args(vec![arg("d", SqlIn::Date(date))])
            .run(),
        "date"
    );
    assert_eq!(
        v(s("{}"), "lax $n.type()")
            .args(vec![arg("n", SqlIn::Null)])
            .run(),
        "null"
    );
    assert_eq!(
        v(s("{}"), "lax $s.a")
            .args(vec![format_json("s", s(r#"{"a": 5}"#))])
            .run(),
        "5"
    );
    assert_eq!(
        v(s("{}"), "lax $s.a")
            .args(vec![arg("s", s(r#"{"a": 5}"#))])
            .run(),
        "NULL"
    );
    assert_eq!(
        exists(
            s("{}"),
            "lax $n",
            JsonExistsOn::False,
            vec![format_json("n", SqlIn::Null)]
        ),
        "false"
    );
    let a5 = json(r#"{"a": 5}"#);
    assert_eq!(
        v(s("{}"), "lax $j.a")
            .args(vec![arg("j", SqlIn::Json(a5.view()))])
            .run(),
        "5"
    );
    // A FORMAT JSON argument's item, returned from a JSON input.
    assert_eq!(
        q(SqlIn::Json(a5.view()), "lax $j[1]")
            .args(vec![format_json("j", s("[1, [2]]"))])
            .run(),
        "JSON:[2]"
    );
    // The RFC doesn't specify these yet.
    for value in [SqlIn::Missing, SqlIn::Other("LIST")] {
        assert_eq!(
            v(s("{}"), "lax $x").args(vec![arg("x", value)]).run(),
            "error FEATURE_NOT_SUPPORTED"
        );
    }
}

// PLR's own PASSING conversions, which PLK's test doesn't cover: each one follows `scalarOf`.
#[test]
fn passing_scalars_keep_their_sql_type() {
    let doc = s("{}");
    let typed = |value: SqlIn<'static>, spec: PassingSpec| {
        v(s("{}"), "lax $v.type()")
            .args(vec![Arg {
                name: "v",
                value,
                spec,
            }])
            .run()
    };
    assert_eq!(typed(SqlIn::Bool(true), PassingSpec::default()), "boolean");
    assert_eq!(typed(SqlIn::Double(1.5), PassingSpec::default()), "number");
    assert_eq!(
        typed(
            SqlIn::Decimal {
                mantissa: 105,
                scale: 1
            },
            PassingSpec::default()
        ),
        "number"
    );
    // A typed JSON argument's NULL is the empty sequence.
    assert_eq!(
        exists(
            doc,
            "lax $v",
            JsonExistsOn::False,
            vec![Arg {
                name: "v",
                value: SqlIn::Null,
                spec: PassingSpec::new(false, true, None)
            }]
        ),
        "false"
    );
    // The integer width decides where path arithmetic overflows.
    let plus = |spec: PassingSpec| {
        v(s("{}"), "lax $v + 2147483647")
            .args(vec![Arg {
                name: "v",
                value: SqlIn::Int(1),
                spec,
            }])
            .run()
    };
    assert_eq!(plus(PassingSpec::default()), "NULL");
    assert_eq!(
        plus(PassingSpec::new(
            false,
            false,
            Some(partiql_json::ops::IntWidth::BigInt)
        )),
        "2147483648"
    );
    // A time zone offset past 18 hours is FEATURE_NOT_SUPPORTED, as an item can't hold it.
    let (date, time) = (
        JsonDate {
            year: 2024,
            month: 1,
            day: 27,
        },
        JsonTime {
            hour: 1,
            minute: 2,
            second: 3,
            nanosecond: 0,
        },
    );
    for (minutes, time_type, timestamp_type) in [
        (1_080, "time with time zone", "timestamp with time zone"),
        (-1_080, "time with time zone", "timestamp with time zone"),
        (
            1_081,
            "error FEATURE_NOT_SUPPORTED",
            "error FEATURE_NOT_SUPPORTED",
        ),
        (
            -1_081,
            "error FEATURE_NOT_SUPPORTED",
            "error FEATURE_NOT_SUPPORTED",
        ),
    ] {
        let t = SqlIn::Time(time, Some(minutes));
        assert_eq!(typed(t, PassingSpec::default()), time_type, "{minutes}");
        let ts = SqlIn::Timestamp(date, time, Some(minutes));
        assert_eq!(
            typed(ts, PassingSpec::default()),
            timestamp_type,
            "{minutes}"
        );
    }
    // Infinity and NaN are FEATURE_NOT_SUPPORTED.
    for d in [f64::INFINITY, f64::NAN] {
        assert_eq!(
            typed(SqlIn::Double(d), PassingSpec::default()),
            "error FEATURE_NOT_SUPPORTED"
        );
    }
    // The context item comes first: an invalid one is a status, so a later PASSING MISSING is never read.
    assert_eq!(
        v(s("abc"), "lax $x")
            .args(vec![arg("x", SqlIn::Missing)])
            .run(),
        "NULL"
    );
    // An argument the path doesn't use is still converted.
    assert_eq!(
        v(s("{}"), "lax $.a")
            .args(vec![arg("x", SqlIn::Missing)])
            .run(),
        "error FEATURE_NOT_SUPPORTED"
    );
}

#[test]
fn a_bad_path_or_an_unbound_variable_is_invalid_json_path() {
    assert_eq!(v(s(DOC), "lax $.").run(), "error INVALID_JSON_PATH");
    assert_eq!(v(s(DOC), "lax $x").run(), "error INVALID_JSON_PATH");
}

#[test]
fn computed_items_are_built() {
    // A DECIMAL, a string and a .keyvalue() object the path computes.
    let a1 = json(r#"{"a": 1}"#);
    assert_eq!(q(s("[1.5]"), "lax $[0] * 2").run(), "STRING:3.0");
    assert_eq!(q(s("[1]"), "lax $[0].type()").run(), "STRING:\"number\"");
    assert_eq!(
        q(SqlIn::Json(a1.view()), "lax $.keyvalue()").run(),
        r#"JSON:{"key":"a","value":1,"id":0}"#
    );
    assert_eq!(
        q(s(r#"{"a": 1}"#), "lax $.keyvalue()")
            .wrapper(JsonWrapper::Conditional)
            .run(),
        r#"STRING:{"key":"a","value":1,"id":0}"#
    );
    assert_eq!(
        v(s("[1.25]"), "lax $[0] * 2")
            .returning(SqlJsonType::Decimal {
                precision: 5,
                scale: 1
            })
            .run(),
        "Decimal { unscaled: 25, scale: 1 }"
    );
}

#[test]
fn the_work_budget_is_per_call_and_fatal() {
    let site = site("lax $[*]", &[]).expect("a path");
    let options = q(SqlIn::Null, "").options;
    let small = OpCx::new(PathLimits::default().with_max_steps(3), TODAY);
    let mut scratch = OpScratch::new();
    let out = json_query(&site, &options, s("[1,2,3,4,5]"), &[], &mut scratch, &small);
    let Err(err) = out else { panic!("{out:?}") };
    assert_eq!(err.code(), JsonErrorCode::JsonLimitExceeded);
    assert!(err.is_fatal());
    // The next call has its own budget.
    assert_eq!(
        format!(
            "{:?}",
            json_query(&site, &options, s("[1]"), &[], &mut scratch, &small)
        ),
        "Ok(Text(\"1\"))"
    );
}
