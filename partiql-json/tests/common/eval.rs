//! Helpers for the path evaluator's tests: PLK's `JsonPathEvaluatorTest.render` and `run`.

use std::fmt::Write;

use partiql_json::path::{
    compile, EvalError, ItemRef, JsonPath, PassingValue, PathLimits, PathResult, PathScratch,
};
use partiql_json_item::{JsonItem, JsonKind, JsonScalar, JsonView};

use super::{java_double, plain_decimal};

/// Renders an item as PLK's `render` does (`JsonPathEvaluatorTest.kt:38-53`), with each number's PartiQL type.
pub fn render(r: ItemRef<'_>) -> String {
    render_with(r, false)
}

/// `render`, with each DOUBLE as its bits, as the evaluator's golden file writes it.
pub fn render_with(r: ItemRef<'_>, bits: bool) -> String {
    let mut out = String::new();
    match r {
        ItemRef::View(v) => render_view(v, bits, &mut out),
        ItemRef::Double(d) if bits => write!(out, "0x{:016x}e", d.to_bits()).unwrap(),
        ItemRef::Int(i) => write!(out, "{i}").unwrap(),
        ItemRef::BigInt(i) => write!(out, "{i}L").unwrap(),
        ItemRef::Double(d) => write!(out, "{}e", java_double(d)).unwrap(),
        ItemRef::Bool(b) => write!(out, "{b}").unwrap(),
        ItemRef::Decimal(d) => write!(out, "{d}d{},{}", d.precision(), d.scale()).unwrap(),
        other => write!(out, "{other:?}").unwrap(),
    }
    out
}

pub fn render_view(v: JsonView<'_>, bits: bool, out: &mut String) {
    match v.kind() {
        JsonKind::Null => out.push_str("null"),
        JsonKind::Array => {
            out.push('[');
            for (i, e) in v.elements().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                render_view(e, bits, out);
            }
            out.push(']');
        }
        JsonKind::Object => {
            out.push('{');
            for (i, (k, e)) in v.members().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write!(out, "\"{k}\":").unwrap();
                render_view(e, bits, out);
            }
            out.push('}');
        }
        _ => match v.scalar().expect("a scalar") {
            JsonScalar::String(s) => write!(out, "\"{s}\"").unwrap(),
            JsonScalar::Bool(b) => write!(out, "{b}").unwrap(),
            JsonScalar::Int(i) => write!(out, "{i}").unwrap(),
            JsonScalar::BigInt(i) => write!(out, "{i}L").unwrap(),
            JsonScalar::Decimal(d) => {
                write!(out, "{}d{},{}", plain_decimal(&d), d.precision(), d.scale()).unwrap()
            }
            JsonScalar::Double(d) if bits => write!(out, "0x{:016x}e", d.to_bits()).unwrap(),
            JsonScalar::Double(d) => write!(out, "{}e", java_double(d)).unwrap(),
            other => out.push_str(&format!("{other:?}").replace(' ', "")),
        },
    }
}

/// A sequence as PLK's `run` prints it: `(a b)`.
pub fn render_result(r: &PathResult<'_>) -> String {
    let items: Vec<String> = r.iter().map(render).collect();
    format!("({})", items.join(" "))
}

/// Parses JSON text as PLK's tests do, keeping repeated keys.
pub fn json(text: &str) -> JsonItem {
    partiql_json::parse(text, false).unwrap_or_else(|e| panic!("{text}: {e}"))
}

/// The variables a path uses, read by compiling it with a growing list of names.
pub fn variables_of(path: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    loop {
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        match compile(path, &refs) {
            Err(partiql_json::path::PathError::InvalidJsonPath {
                reason,
                offset: None,
                ..
            }) => names.push(
                reason
                    .trim_start_matches("no PASSING argument is named ")
                    .to_string(),
            ),
            _ => return names,
        }
    }
}

/// A variable's value: an item, or `None` for the empty sequence.
pub type Var<'a> = (&'a str, Option<&'a JsonItem>);

/// Runs `path` over `input` with `vars`, and returns the result or the error.
pub fn eval_with(
    path: &JsonPath,
    input: &JsonItem,
    vars: &[Var<'_>],
    limits: &PathLimits,
    scratch: &mut PathScratch,
    f: &mut dyn FnMut(Result<PathResult<'_>, EvalError>),
) {
    let names: Vec<&str> = vars.iter().map(|(n, _)| *n).collect();
    let bound = path.bind(&names).expect("binds");
    let values: Vec<PassingValue<'_>> = path
        .variables()
        .iter()
        .map(|v| {
            let (_, item) = vars.iter().find(|(n, _)| *n == &**v).expect("a value");
            match item {
                Some(i) => PassingValue::Json(i.view()),
                None => PassingValue::Empty,
            }
        })
        .collect();
    let r = path.evaluate(&bound, scratch, input.view(), &values, limits);
    f(r)
}

/// The rendered result, or `error <SQLSTATE>` for a status, or `fatal <code>` for a fatal error.
pub fn outcome(r: Result<PathResult<'_>, EvalError>) -> String {
    match r {
        Ok(r) => render_result(&r),
        Err(EvalError::Status(s)) => format!("error {}", s.state().code()),
        Err(EvalError::Fatal(e)) => format!("fatal {}", e.code().name()),
        Err(other) => format!("other {other}"),
    }
}

/// PLK's `run`: compiles `path` and runs it over the JSON text `input`.
pub fn run(path: &str, input: &str) -> String {
    run_vars(path, &json(input), &[])
}

pub fn run_vars(path: &str, input: &JsonItem, vars: &[Var<'_>]) -> String {
    run_limits(path, input, vars, &PathLimits::default())
}

pub fn run_limits(path: &str, input: &JsonItem, vars: &[Var<'_>], limits: &PathLimits) -> String {
    let names: Vec<&str> = vars.iter().map(|(n, _)| *n).collect();
    let p = compile(path, &names).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut scratch = PathScratch::new();
    let mut out = String::new();
    eval_with(&p, input, vars, limits, &mut scratch, &mut |r| {
        out = outcome(r)
    });
    out
}
