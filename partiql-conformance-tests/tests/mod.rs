use partiql_ast_passes::error::{AstTransformError, AstTransformationError};
#[cfg(not(feature = "eval_vm"))]
use partiql_eval as eval;
use std::ops::Deref;

use partiql_eval::error::{EvalErr, PlanErr};
#[cfg(not(feature = "eval_vm"))]
use partiql_eval::eval::{BasicContext, EvalContext, EvalPlan, EvalResult};
use partiql_logical as logical;
use partiql_parser::{Parsed, ParserError, ParserResult};
#[cfg(not(feature = "eval_vm"))]
use partiql_value::DateTime;
use partiql_value::Value;

use partiql_catalog::catalog::{PartiqlCatalog, PartiqlSharedCatalog, SharedCatalog};
#[cfg(not(feature = "eval_vm"))]
use partiql_catalog::context::SystemContext;
use thiserror::Error;

mod test_value;
pub(crate) use test_value::TestValue;

#[cfg(feature = "eval_vm")]
#[path = "support/eval_vm.rs"]
mod eval_vm;

use once_cell::sync::Lazy;
pub(crate) static SHARED_CATALOG: Lazy<PartiqlSharedCatalog> = Lazy::new(init_shared_catalog);

fn init_shared_catalog() -> PartiqlSharedCatalog {
    PartiqlCatalog::default().to_shared_catalog()
}

#[derive(Debug, Copy, Clone)]
#[allow(dead_code)]
pub(crate) enum EvaluationMode {
    Coerce,
    Error,
}

#[cfg(not(feature = "eval_vm"))]
impl From<EvaluationMode> for eval::plan::EvaluationMode {
    fn from(value: EvaluationMode) -> Self {
        match value {
            EvaluationMode::Coerce => eval::plan::EvaluationMode::Permissive,
            EvaluationMode::Error => eval::plan::EvaluationMode::Strict,
        }
    }
}

#[cfg(feature = "eval_vm")]
impl From<EvaluationMode> for partiql_vm::EvaluationMode {
    fn from(value: EvaluationMode) -> Self {
        match value {
            EvaluationMode::Coerce => partiql_vm::EvaluationMode::Permissive,
            EvaluationMode::Error => partiql_vm::EvaluationMode::Strict,
        }
    }
}

#[track_caller]
#[inline]
pub(crate) fn parse(statement: &str) -> ParserResult<'_> {
    let result = partiql_parser::Parser::default().parse(statement);

    #[cfg(feature = "test_pretty_print")]
    if let Ok(result) = &result {
        use partiql_common::pretty::ToPretty;
        let pretty = result.statements[0].to_pretty_string(80);
        if let Ok(pretty) = pretty {
            println!("{pretty}");
        } else {
            panic!("failed pretty print");
        }
    }

    result
}

#[track_caller]
#[inline]
pub(crate) fn lower(
    catalog: &dyn SharedCatalog,
    parsed: &Parsed<'_>,
) -> Result<logical::LogicalPlan<logical::BindingsOp>, AstTransformationError> {
    let planner = partiql_logical_planner::LogicalPlanner::new(catalog);
    planner.lower(parsed)
}

#[cfg(not(feature = "eval_vm"))]
#[track_caller]
#[inline]
pub(crate) fn compile(
    mode: EvaluationMode,
    catalog: &dyn SharedCatalog,
    logical: logical::LogicalPlan<logical::BindingsOp>,
) -> Result<EvalPlan, PlanErr> {
    let mut planner = eval::plan::EvaluatorPlanner::new(mode.into(), catalog);
    planner.compile(&logical)
}

#[cfg(not(feature = "eval_vm"))]
#[track_caller]
#[inline]
pub(crate) fn evaluate(plan: EvalPlan, ctx: &dyn EvalContext) -> EvalResult {
    plan.execute(ctx)
}

#[track_caller]
#[inline]
#[allow(dead_code)]
pub(crate) fn fail_syntax(statement: &str) {
    let res = parse(statement);
    assert!(
        res.is_err(),
        "When parsing `{statement}`, expected `Err(_)`, but was `{res:#?}`"
    );
}

#[track_caller]
#[inline]
#[allow(dead_code)]
pub(crate) fn pass_syntax(statement: &str) -> Parsed<'_> {
    let res = parse(statement);
    assert!(
        res.is_ok(),
        "When parsing `{statement}`, expected `Ok(_)`, but was `{res:#?}`"
    );
    res.unwrap()
}

/// Passes when the statement does not parse, or when lowering fails for any reason, not only
/// for the failure the test names. So a test can pass on an unrelated limitation, and fail once
/// that is lifted: `set op static analysis UNION INT and DATE` passed while lowering rejected
/// the `DATE` literal, and fails now that typed literals lower, as lowering does not check the
/// schemas of a set operation's sides.
#[track_caller]
#[inline]
#[allow(dead_code)]
pub(crate) fn fail_semantics(statement: &str) {
    let catalog: &PartiqlSharedCatalog = SHARED_CATALOG.deref();
    if let Ok(parsed) = parse(statement) {
        let lowered = lower(catalog, &parsed);

        assert!(
            lowered.is_err(),
            "When semantically verifying `{statement}`, expected `Err(_)`, but was `{lowered:#?}`"
        );
    }
}

#[track_caller]
#[inline]
#[allow(dead_code)]
pub(crate) fn pass_semantics(statement: &str) {
    let catalog: &PartiqlSharedCatalog = SHARED_CATALOG.deref();
    let parsed = pass_syntax(statement);
    let lowered = lower(catalog, &parsed);
    assert!(
        lowered.is_ok(),
        "When semantically verifying `{statement}`, expected `Ok(_)`, but was `{lowered:#?}`"
    );
}

#[derive(Error, Debug)]
enum TestError<'a> {
    #[error("Parse error: {0:?}")]
    Parse(ParserError<'a>),
    #[error("Lower error: {0:?}")]
    Lower(AstTransformationError),
    #[error("Plan error: {0:?}")]
    Plan(PlanErr),
    #[error("Evaluation error: {0:?}")]
    Eval(EvalErr),
}

impl<'a> From<ParserError<'a>> for TestError<'a> {
    fn from(err: ParserError<'a>) -> Self {
        TestError::Parse(err)
    }
}

impl From<AstTransformationError> for TestError<'_> {
    fn from(err: AstTransformationError) -> Self {
        TestError::Lower(err)
    }
}

impl From<PlanErr> for TestError<'_> {
    fn from(err: PlanErr) -> Self {
        TestError::Plan(err)
    }
}

impl From<EvalErr> for TestError<'_> {
    fn from(err: EvalErr) -> Self {
        TestError::Eval(err)
    }
}

#[track_caller]
#[inline]
#[allow(dead_code)]
pub(crate) fn eval<'a>(
    statement: &'a str,
    mode: EvaluationMode,
    env: &Option<TestValue>,
) -> Result<Value, TestError<'a>> {
    #[cfg(feature = "eval_vm")]
    {
        eval_vm::eval_via_vm(statement, mode, env)
    }
    #[cfg(not(feature = "eval_vm"))]
    {
        eval_legacy(statement, mode, env)
    }
}

#[cfg(not(feature = "eval_vm"))]
#[track_caller]
#[inline]
fn eval_legacy<'a>(
    statement: &'a str,
    mode: EvaluationMode,
    env: &Option<TestValue>,
) -> Result<Value, TestError<'a>> {
    let catalog: &PartiqlSharedCatalog = SHARED_CATALOG.deref();

    let parsed = parse(statement)?;
    let lowered = lower(catalog, &parsed)?;

    let bindings = env.as_ref().map(|e| (&e.value).into()).unwrap_or_default();
    let sys = SystemContext {
        now: DateTime::from_system_now_utc(),
    };
    let ctx = BasicContext::new(bindings, sys);
    let plan = compile(mode, catalog, lowered)?;

    Ok(evaluate(plan, &ctx)?.result)
}

#[track_caller]
#[inline]
#[allow(dead_code)]
pub(crate) fn fail_eval(statement: &str, mode: EvaluationMode, env: &Option<TestValue>) {
    let result = eval(statement, mode, env);

    match result {
        Ok(result) => panic!("When evaluating (mode = {mode:#?}) `{statement}`, expected `Err(_)`, but was `{result:#?}`"),
        Err(TestError::Parse(_)) => panic!("When evaluating (mode = {mode:#?}) `{statement}`, unexpected parse error"),
        // A planner that resolves names statically rejects an ambiguous name while lowering
        // rather than at evaluation; that is an error in the query, so it satisfies an expected
        // failure. Other lowering errors (e.g. an unsupported feature) do not.
        // TODO: `partiql-eval` gives MISSING for such a name in strict mode, where it should be an error.
        Err(TestError::Lower(err))
            if !err.errors.is_empty()
                && err.errors.iter().all(|e| matches!(e, AstTransformError::AmbiguousReference { .. } | AstTransformError::AmbiguousGroupKey { .. })) => {}
        Err(TestError::Lower(err)) => panic!("When evaluating (mode = {mode:#?}) `{statement}`, unexpected lowering error `{err:?}`"),
        Err(TestError::Plan(_)) | Err(TestError::Eval(_)) => {}
    }
}

#[track_caller]
#[inline]
#[allow(dead_code)]
pub(crate) fn pass_eval(
    statement: &str,
    mode: EvaluationMode,
    env: &Option<TestValue>,
    expected: &TestValue,
) {
    match eval(statement, mode, env) {
        Ok(v) => {
            let actual = TestValue::from(v);
            assert_eq!(&actual, expected)
        }
        Err(TestError::Parse(err)) => {
            panic!("When evaluating (mode = {mode:#?}) `{statement}`, unexpected parse error: {err:#?}")
        }
        Err(TestError::Lower(err)) => panic!("When evaluating (mode = {mode:#?}) `{statement}`, unexpected lowering error `{err:?}`"),
        Err(TestError::Plan(err)) => panic!("When evaluating (mode = {mode:#?}) `{statement}`, unexpected planning error `{err:?}`"),
        Err(TestError::Eval(err)) => panic!(
            "When evaluating (mode = {mode:#?}) `{statement}`, expected `Ok(_)`, but was `Err({err:#?})`"
        )
    }
}

#[allow(dead_code)]
pub(crate) fn environment() -> Option<TestValue> {
    None
}

// The `partiql_tests` and `partiql_tests_extended` modules will be generated by `build.rs` build
// script, which formats them. `cargo fmt` skips them, so that it runs on a checkout where the
// modules have not been generated.
#[cfg(feature = "conformance_test")]
#[rustfmt::skip]
mod partiql_tests;
#[cfg(feature = "conformance_test")]
#[rustfmt::skip]
mod partiql_tests_extended;
