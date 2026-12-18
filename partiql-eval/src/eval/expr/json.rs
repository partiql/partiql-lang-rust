//! `JSON(text [FORMAT JSON] [WITH | WITHOUT UNIQUE [KEYS]])` (EXPERIMENTAL).

use crate::error::EvaluationError;
use crate::eval::expr::{value_type_name, EvalExpr};
use crate::eval::EvalContext;
use partiql_json::{JsonError, JsonTextParser};
use partiql_value::datum::{DatumLower, RefTupleView};
use partiql_value::Value;
use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt::{Debug, Formatter};

/// Parses its input, JSON text, into a value of type JSON, as PLK's `JSON(...)` does.
///
/// | Input | Result | Error added |
/// |---|---|---|
/// | MISSING | MISSING | None |
/// | NULL | NULL | None |
/// | A string that is JSON text | The value of type JSON | None |
/// | A string that is not, or repeats a key `WITH UNIQUE KEYS`, or holds a number too large | MISSING | In strict mode |
/// | A string over a limit, or with a lone surrogate | MISSING | Always. It is fatal in both modes |
/// | Any other value | MISSING | FUNCTION_TYPE_MISMATCH, in strict mode |
///
/// An Ion value is lowered first, so an Ion string parses. The node doesn't go through `ArgCheckEvalExpr`, which
/// would report MISSING as an error in strict mode.
pub(crate) struct EvalJsonParse {
    input: Box<dyn EvalExpr>,
    unique_keys: bool,
    strict: bool,
    /// Kept from row to row, so its buffers are reused.
    parser: RefCell<JsonTextParser>,
}

impl EvalJsonParse {
    pub(crate) fn new(input: Box<dyn EvalExpr>, unique_keys: bool, strict: bool) -> Self {
        EvalJsonParse {
            input,
            unique_keys,
            strict,
            parser: RefCell::new(JsonTextParser::new()),
        }
    }

    fn parse(&self, text: &str) -> Result<Value, JsonError> {
        let item = match self.parser.try_borrow_mut() {
            Ok(mut parser) => parser.parse(text, self.unique_keys),
            // Defensive: nothing else is evaluated while the parser is borrowed, so the borrow always succeeds. If
            // a later change breaks that, a fresh parser gives the same result.
            Err(_) => partiql_json::parse(text, self.unique_keys),
        }?;
        Ok(Value::from(item))
    }

    fn fail<'o>(&self, error: JsonError, ctx: &dyn EvalContext) -> Cow<'o, Value> {
        if self.strict || error.is_fatal() {
            ctx.add_error(EvaluationError::Json(error));
        }
        Cow::Owned(Value::Missing)
    }
}

impl Debug for EvalJsonParse {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvalJsonParse")
            .field("input", &self.input)
            .field("unique_keys", &self.unique_keys)
            .field("strict", &self.strict)
            .finish_non_exhaustive()
    }
}

impl EvalExpr for EvalJsonParse {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        // The evaluator checks for errors only after a whole operator. Once the query has failed, don't parse the
        // texts of its other rows.
        if ctx.has_errors() && (self.strict || ctx.has_fatal_error()) {
            return Cow::Owned(Value::Missing);
        }
        let input = self.input.evaluate(bindings, ctx);
        // An Ion value that fails to lower can come from data, and it isn't a string, so it is FUNCTION_TYPE_MISMATCH
        // like any other value that isn't one.
        let input = match input.as_ref().lower() {
            Ok(lowered) => lowered,
            Err(_) => {
                return self.fail(
                    JsonError::function_type_mismatch(value_type_name(input.as_ref())),
                    ctx,
                )
            }
        };
        match input.as_ref() {
            Value::Missing => Cow::Owned(Value::Missing),
            Value::Null => Cow::Owned(Value::Null),
            Value::String(text) => match self.parse(text) {
                Ok(value) => Cow::Owned(value),
                Err(error) => self.fail(error, ctx),
            },
            other => self.fail(
                JsonError::function_type_mismatch(value_type_name(other)),
                ctx,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::expr::EvalLitExpr;

    fn node() -> EvalJsonParse {
        EvalJsonParse::new(
            Box::new(EvalLitExpr {
                val: Value::from("[1]"),
            }),
            true,
            false,
        )
    }

    #[test]
    fn debug_shows_the_input_and_the_options() {
        let debug = format!("{:?}", node());
        assert!(debug.starts_with("EvalJsonParse"), "{debug}");
        assert!(debug.contains("unique_keys: true"), "{debug}");
        assert!(debug.contains("strict: false"), "{debug}");
    }

    // The defensive branch: a parser in use falls back to a fresh one.
    #[test]
    fn a_parser_in_use_falls_back_to_a_fresh_one() {
        let node = node();
        let expected = node.parse("[1]").expect("JSON text");
        let _held = node.parser.borrow_mut();
        assert_eq!(node.parse("[1]").expect("JSON text"), expected);
    }
}
