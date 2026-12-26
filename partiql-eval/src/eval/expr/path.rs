pub use core::borrow::Borrow;

use crate::error::EvaluationError;
use crate::eval::expr::{refuse_json, value_type_name, BindError, BindEvalExpr, EvalExpr};
use crate::eval::EvalContext;
use partiql_json::feature;

use partiql_value::Value::Missing;
use partiql_value::{BindingsName, Value};

use partiql_value::datum::{
    Datum, DatumCategory, DatumCategoryOwned, DatumCategoryRef, OwnedSequenceView, OwnedTupleView,
    RefSequenceView, RefTupleView,
};
use std::borrow::Cow;
use std::fmt::{Debug, Formatter, Write};

/// Represents an evaluation operator for path navigation expressions as outlined in Section `4` of
/// [PartiQL Specification — August 1, 2019](https://partiql.org/assets/PartiQL-Specification.pdf).
/// [`BindEvalExpr::bind`] binds it to an evaluation mode as a [`BoundEvalPath`].
pub(crate) struct EvalPath {
    pub(crate) expr: Box<dyn EvalExpr>,
    pub(crate) components: Vec<EvalPathComponent>,
}

pub(crate) enum EvalPathComponent {
    Key(BindingsName<'static>),
    KeyExpr(Box<dyn EvalExpr>),
    Index(i64),
    IndexExpr(Box<dyn EvalExpr>),
}

impl Debug for EvalPathComponent {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match &self {
            EvalPathComponent::Key(name) => match name {
                BindingsName::CaseSensitive(s) => write!(f, ".\"{s}\""),
                BindingsName::CaseInsensitive(s) => write!(f, ".{s}"),
                _ => write!(f, ".{name:?}"),
            },
            EvalPathComponent::KeyExpr(ke) => {
                write!(f, "[")?;
                ke.fmt(f)?;
                write!(f, "]")
            }
            EvalPathComponent::Index(i) => write!(f, "[{i}]"),
            EvalPathComponent::IndexExpr(ie) => {
                write!(f, "[")?;
                ie.fmt(f)?;
                write!(f, "]")
            }
        }
    }
}

impl Debug for EvalPath {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.expr.fmt(f)?;
        for cmp in &self.components {
            cmp.fmt(f)?;
        }
        Ok(())
    }
}

#[inline]
fn as_str(v: &Value) -> Option<&str> {
    match v {
        Value::String(s) => Some(s.as_ref()),
        _ => None,
    }
}

/// The attribute name a computed key gives: it matches only its own case, as `t['Id']` does.
#[inline]
fn as_name(v: &Value) -> Option<BindingsName<'_>> {
    as_str(v).map(|key| BindingsName::CaseSensitive(Cow::Borrowed(key)))
}

#[inline]
fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Integer(i) => Some(*i),
        _ => None,
    }
}

/// The most characters of a computed key or index that a Strict error message shows. The value
/// comes from the query and its data, so it can be as large as the input.
const STEP_PREVIEW_CHARS: usize = 32;

/// `value` as a Strict error message shows a computed key or index, in at most
/// [`STEP_PREVIEW_CHARS`] characters, with `...` after a cut. A string is a PartiQL string
/// literal: `'` is written `''` and a control character as its Rust escape, such as `\n`, so
/// the text stays on one line and a reader can see where the key ends. Each escape counts whole
/// toward the limit and is never split. A tuple, collection, graph, variant or JSON value shows
/// only its type, as `<STRUCT>`. Other scalars write their `Debug` text, which streams, so a
/// large value stops formatting at the limit.
fn preview(value: &Value) -> String {
    match value {
        Value::Tuple(_)
        | Value::List(_)
        | Value::Bag(_)
        | Value::Graph(_)
        | Value::Variant(_)
        | Value::Json(_) => return format!("<{}>", value_type_name(value)),
        _ => {}
    }
    let mut out = Bounded::default();
    // An error here only means the text reached the limit.
    let _ = match value {
        Value::String(s) => out.string_literal(s),
        _ => write!(out, "{value:?}"),
    };
    out.finish()
}

/// Text of at most [`STEP_PREVIEW_CHARS`] characters, for [`preview`].
#[derive(Default)]
struct Bounded {
    text: String,
    chars: usize,
    cut: bool,
}

impl Bounded {
    /// Adds `unit` whole, or fails and marks the text cut if it does not fit.
    fn push(&mut self, unit: &str) -> std::fmt::Result {
        let len = unit.chars().count();
        if self.chars + len > STEP_PREVIEW_CHARS {
            self.cut = true;
            return Err(std::fmt::Error);
        }
        self.text.push_str(unit);
        self.chars += len;
        Ok(())
    }

    /// Adds `c`, escaped if it is a control character.
    fn push_char(&mut self, c: char) -> std::fmt::Result {
        if c.is_control() {
            self.push(&c.escape_default().to_string())
        } else {
            self.push(c.encode_utf8(&mut [0; 4]))
        }
    }

    fn string_literal(&mut self, s: &str) -> std::fmt::Result {
        self.push("'")?;
        for c in s.chars() {
            if c == '\'' {
                self.push("''")?;
            } else {
                self.push_char(c)?;
            }
        }
        self.push("'")
    }

    fn finish(mut self) -> String {
        if self.cut {
            self.text.push_str("...");
        }
        self.text
    }
}

impl Write for Bounded {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        s.chars().try_for_each(|c| self.push_char(c))
    }
}

impl EvalPathComponent {
    /// The step as an error message shows it: `.name` for a key, and the index or the key in
    /// brackets otherwise, as `[3]` or `['c']`. A computed key or index shows its value, cut by
    /// [`preview`], so this evaluates it again; it runs once, for the error.
    fn text<'a, 'c>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> String
    where
        'c: 'a,
    {
        match self {
            EvalPathComponent::Key(_) | EvalPathComponent::Index(_) => format!("{self:?}"),
            EvalPathComponent::KeyExpr(e) | EvalPathComponent::IndexExpr(e) => {
                format!("[{}]", preview(e.evaluate(bindings, ctx).as_ref()))
            }
        }
    }

    /// What this step gives on `NULL`, in both modes. See [`BoundEvalPath`].
    #[inline]
    fn of_null(&self) -> Value {
        match self {
            EvalPathComponent::Key(_) | EvalPathComponent::KeyExpr(_) => Value::Null,
            EvalPathComponent::Index(_) | EvalPathComponent::IndexExpr(_) => Value::Missing,
        }
    }

    #[inline]
    fn get_val<'a, 'c>(
        &'a self,
        value: &'a Value,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Option<Cow<'a, Value>>
    where
        'c: 'a,
    {
        let category = value.category();
        match (self, category) {
            (EvalPathComponent::Key(k), DatumCategoryRef::Tuple(tuple)) => tuple.get_val(k),
            (_, DatumCategoryRef::Null) => Some(Cow::Owned(self.of_null())),
            (EvalPathComponent::Index(idx), DatumCategoryRef::Sequence(seq)) => seq.get_val(*idx),
            (EvalPathComponent::KeyExpr(ke), DatumCategoryRef::Tuple(tuple)) => {
                match ke.evaluate(bindings, ctx).borrow() {
                    // As in partiql-lang-kotlin's `ExprPathKeyStruct`
                    Value::Null => Some(Cow::Owned(Value::Null)),
                    key => as_name(key).and_then(|key| tuple.get_val(&key)),
                }
            }
            (EvalPathComponent::IndexExpr(ie), DatumCategoryRef::Sequence(seq)) => {
                as_int(ie.evaluate(bindings, ctx).borrow()).and_then(|i| seq.get_val(i))
            }
            _ => None,
        }
    }

    #[inline]
    fn take_val<'a, 'c>(
        &'a self,
        value: Value,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Option<Cow<'a, Value>>
    where
        'c: 'a,
    {
        let category = value.into_category();
        match (self, category) {
            (EvalPathComponent::Key(k), DatumCategoryOwned::Tuple(tuple)) => tuple.take_val(k),
            (_, DatumCategoryOwned::Null) => Some(self.of_null()),
            (EvalPathComponent::Index(idx), DatumCategoryOwned::Sequence(seq)) => {
                seq.take_val(*idx)
            }
            (EvalPathComponent::KeyExpr(ke), DatumCategoryOwned::Tuple(tuple)) => {
                match ke.evaluate(bindings, ctx).borrow() {
                    Value::Null => Some(Value::Null),
                    key => as_name(key).and_then(|key| tuple.take_val(&key)),
                }
            }
            (EvalPathComponent::IndexExpr(ie), DatumCategoryOwned::Sequence(seq)) => {
                as_int(ie.evaluate(bindings, ctx).borrow()).and_then(|i| seq.take_val(i))
            }
            _ => None,
        }
        .map(Cow::Owned)
    }
}

impl BindEvalExpr for EvalPath {
    fn bind<const STRICT: bool>(
        self,
        _: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn EvalExpr>, BindError> {
        let EvalPath { expr, components } = self;
        Ok(Box::new(BoundEvalPath::<STRICT> { expr, components }))
    }
}

/// An [`EvalPath`] bound to an evaluation mode.
///
/// A step that finds no value gives `MISSING`. In STRICT mode it is also an error, as the
/// specification's type checking mode requires for path navigation on wrongly typed data: a key
/// step on a tuple without the attribute or on a value that is not a tuple, and an index step
/// out of range or on a value that is not an array.
///
/// A key step on `NULL` gives `NULL` in both modes, as SQL:2023 part 2, 6.16 GR 2 says for a field
/// of a NULL row, and as PLK 1.9.0 does for a value of a type it does not know. So a column of an outer
/// join's missing side is `NULL`. The PartiQL specification gives `MISSING` for a value that is not a tuple.
///
/// An index step on `NULL` gives `MISSING` in both modes. PLK 1.9.0 reads the type of the NULL: a step on
/// a NULL list gives `NULL`, and one on any other NULL is an error in STRICT mode. A NULL has no type here.
///
/// A step on a value of type JSON is a fatal FEATURE_NOT_SUPPORTED in both modes, as in PLK 1.9.0.
pub(crate) struct BoundEvalPath<const STRICT: bool> {
    expr: Box<dyn EvalExpr>,
    components: Vec<EvalPathComponent>,
}

impl<const STRICT: bool> Debug for BoundEvalPath<STRICT> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.expr.fmt(f)?;
        for cmp in &self.components {
            cmp.fmt(f)?;
        }
        Ok(())
    }
}

impl<const STRICT: bool> EvalExpr for BoundEvalPath<STRICT> {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        let mut value = self.expr.evaluate(bindings, ctx);
        for step in &self.components {
            // A path step on a value of type JSON is SQL:2023's simplified accessor (§6.36), which PLK 1.9.0
            // doesn't implement. It refuses the step with FEATURE_NOT_SUPPORTED in both modes, rather than give a
            // result the RFC doesn't give (`JsonValues.rejectPathStep`), and so does this engine.
            if matches!(value.as_ref(), Value::Json(_)) {
                refuse_json(ctx, feature::PATH_STEP);
                return Cow::Owned(Value::Missing);
            }
            // Only the STRICT error reads it, so PERMISSIVE mode skips it.
            let base_type = match STRICT {
                true => value_type_name(value.as_ref()),
                false => "",
            };
            let next = match value {
                Cow::Borrowed(borrowed) => step.get_val(borrowed, bindings, ctx),
                Cow::Owned(owned) => step.take_val(owned, bindings, ctx),
            };
            match next {
                Some(next) => value = next,
                None => {
                    // One error is enough to fail the query, so a step that fails on every row
                    // of a large input adds only the first.
                    if STRICT && !ctx.has_errors() {
                        ctx.add_error(EvaluationError::IllegalState(format!(
                            "path step `{}` found no value in a value of type `{base_type}`",
                            step.text(bindings, ctx)
                        )));
                    }
                    return Cow::Owned(Value::Missing);
                }
            }
        }
        value
    }
}

/// Represents an operator for dynamic variable name resolution of a (sub)query.
#[derive(Debug)]
pub(crate) struct EvalDynamicLookup {
    pub(crate) lookups: Vec<LookupCandidate>,
    /// The name, if it is an error that no candidate has it.
    pub(crate) required: Option<BindingsName<'static>>,
}

/// One thing a name may read.
#[derive(Debug)]
pub(crate) struct LookupCandidate {
    pub(crate) value: Box<dyn EvalExpr>,
    /// The variable whose attribute `value` is, if it is one.
    pub(crate) base: Option<Box<dyn EvalExpr>>,
}

impl EvalExpr for EvalDynamicLookup {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        let mut absent = Missing;
        for LookupCandidate { value, base } in &self.lookups {
            let val = value.evaluate(bindings, ctx);
            match (val.as_ref(), base) {
                (Missing, _) => {}
                // An attribute of a variable that is NULL is NULL, which must not hide what a later
                // candidate finds: `w` in `a LEFT JOIN b ON .. JOIN c ON ..` may be an attribute of `c`.
                (Value::Null, Some(base)) if base.evaluate(bindings, ctx).is_null() => {
                    absent = Value::Null;
                }
                _ => return val,
            }
        }
        if let (Missing, Some(name)) = (&absent, &self.required) {
            // One error is enough to fail the query
            if !ctx.has_errors() {
                let name = match name {
                    BindingsName::CaseSensitive(s) => format!("\"{s}\""),
                    BindingsName::CaseInsensitive(s) => s.to_string(),
                    name => format!("{name:?}"),
                };
                ctx.add_error(EvaluationError::IllegalState(format!(
                    "`{name}` is no variable, no table and no attribute"
                )));
            }
        }
        Cow::Owned(absent)
    }
}

/// Represents a local variable reference in a (sub)query, e.g. `b` in `SELECT t.b as a FROM T as t`.
#[derive(Debug, Clone)]
pub(crate) enum EvalVarRef {
    Local(BindingsName<'static>),
    Global(BindingsName<'static>),
    /// A binding of the session, which no variable of an enclosing query hides.
    Session(BindingsName<'static>),
}

impl BindEvalExpr for EvalVarRef {
    fn bind<const STRICT: bool>(
        self,
        _: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn EvalExpr>, BindError> {
        Ok(match self {
            EvalVarRef::Global(name) => Box::new(EvalGlobalVarRef { name: name.clone() }),
            EvalVarRef::Local(name) => Box::new(EvalLocalVarRef { name: name.clone() }),
            EvalVarRef::Session(name) => Box::new(EvalSessionVarRef { name }),
        })
    }
}

/// Represents a local variable reference in a (sub)query, e.g. `b` in `SELECT t.b as a FROM T as t`.
#[derive(Clone)]
pub(crate) struct EvalLocalVarRef {
    pub(crate) name: BindingsName<'static>,
}

impl EvalExpr for EvalLocalVarRef {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        bindings: &'a dyn RefTupleView<'a, Value>,
        _ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        match bindings.get_val(&self.name) {
            None => Cow::Owned(Value::Missing),
            Some(v) => v,
        }
    }
}

impl Debug for EvalLocalVarRef {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match &self.name {
            BindingsName::CaseSensitive(s) => write!(f, "@\"{s}\"",),
            BindingsName::CaseInsensitive(s) => write!(f, "@{s}",),
            name => write!(f, "@{name:?}"),
        }
    }
}

/// Represents a global variable reference in a (sub)query, e.g. `T` in `SELECT t.b as a FROM T as t`.
#[derive(Clone)]
pub(crate) struct EvalGlobalVarRef {
    pub(crate) name: BindingsName<'static>,
}

impl Debug for EvalGlobalVarRef {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match &self.name {
            BindingsName::CaseSensitive(s) => write!(f, "^\"{s}\"",),
            BindingsName::CaseInsensitive(s) => write!(f, "^{s}",),
            name => write!(f, "^{name:?}"),
        }
    }
}

impl EvalExpr for EvalGlobalVarRef {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        _bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        match ctx.get(&self.name) {
            None => Cow::Owned(Value::Missing),
            Some(v) => v,
        }
    }
}

/// A binding of the session, which no enclosing query's variable hides. It is the first candidate
/// of a `FROM t` when an enclosing query also binds `t`.
#[derive(Clone)]
pub(crate) struct EvalSessionVarRef {
    name: BindingsName<'static>,
}

impl Debug for EvalSessionVarRef {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match &self.name {
            BindingsName::CaseSensitive(s) => write!(f, "^^\"{s}\""),
            BindingsName::CaseInsensitive(s) => write!(f, "^^{s}"),
            name => write!(f, "^^{name:?}"),
        }
    }
}

impl EvalExpr for EvalSessionVarRef {
    fn evaluate<'a, 'c, 'o>(
        &'a self,
        _bindings: &'a dyn RefTupleView<'a, Value>,
        ctx: &'c dyn EvalContext,
    ) -> Cow<'o, Value>
    where
        'c: 'a,
        'a: 'o,
    {
        ctx.session_binding(&self.name)
            .unwrap_or(Cow::Owned(Value::Missing))
    }
}

#[cfg(test)]
mod tests {
    use super::preview;
    use partiql_value::Value;

    #[test]
    fn preview_escapes_quotes_and_control_characters() {
        // A query's string literal cannot hold a control character, but data can.
        assert_eq!(preview(&Value::from("a\nb'c")), r"'a\nb''c'");
        assert_eq!(preview(&Value::from("\t")), r"'\t'");
        assert_eq!(preview(&Value::from(7)), "7");
    }
}
