pub use core::borrow::Borrow;

use crate::error::EvaluationError;
use crate::eval::expr::{value_type_name, BindError, BindEvalExpr, EvalExpr};
use crate::eval::EvalContext;

use partiql_value::Value::Missing;
use partiql_value::{BindingsName, Value};

use partiql_value::datum::{
    DatumCategory, DatumCategoryOwned, DatumCategoryRef, OwnedSequenceView, OwnedTupleView,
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

#[inline]
fn as_name(v: &Value) -> Option<BindingsName<'_>> {
    as_str(v).map(|key| BindingsName::CaseInsensitive(Cow::Borrowed(key)))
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

/// `value` as text, cut after [`STEP_PREVIEW_CHARS`] characters, with `...` after a cut. It
/// writes the one-line `Debug` text, which streams, so formatting stops at the limit and a large
/// value costs no more than a short one. (`Display` builds the whole pretty text first.)
fn preview(value: &Value) -> String {
    struct Bounded {
        text: String,
        chars: usize,
        cut: bool,
    }
    impl Write for Bounded {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            for c in s.chars() {
                if self.chars == STEP_PREVIEW_CHARS {
                    self.cut = true;
                    return Err(std::fmt::Error);
                }
                self.text.push(c);
                self.chars += 1;
            }
            Ok(())
        }
    }
    let mut out = Bounded {
        text: String::new(),
        chars: 0,
        cut: false,
    };
    // An error here only means the text reached the limit.
    let _ = write!(out, "{value:?}");
    if out.cut {
        out.text.push_str("...");
    }
    out.text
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
            (EvalPathComponent::Index(idx), DatumCategoryRef::Sequence(seq)) => seq.get_val(*idx),
            (EvalPathComponent::KeyExpr(ke), DatumCategoryRef::Tuple(tuple)) => {
                as_name(ke.evaluate(bindings, ctx).borrow())
                    .and_then(move |key| tuple.get_val(&key))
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
            (EvalPathComponent::Index(idx), DatumCategoryOwned::Sequence(seq)) => {
                seq.take_val(*idx)
            }
            (EvalPathComponent::KeyExpr(ke), DatumCategoryOwned::Tuple(tuple)) => {
                as_name(ke.evaluate(bindings, ctx).borrow()).and_then(|key| tuple.take_val(&key))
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
/// out of range or on a value that is not an array. A step on `NULL` gives `MISSING` with no
/// error in either mode, so a `NULL`-padded outer join variable reads as before.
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
            // Only the STRICT error reads these, so PERMISSIVE mode skips them.
            let (null_base, base_type) = if STRICT {
                let base = value.as_ref();
                (
                    matches!(base.category(), DatumCategoryRef::Null),
                    value_type_name(base),
                )
            } else {
                (false, "")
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
                    if STRICT && !null_base && !ctx.has_errors() {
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
    pub(crate) lookups: Vec<Box<dyn EvalExpr>>,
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
        let mut lookups = self.lookups.iter().filter_map(|lookup| {
            let val = lookup.evaluate(bindings, ctx);
            match val.as_ref() {
                Missing => None,
                _ => Some(val),
            }
        });

        lookups.next().unwrap_or(Cow::Owned(Value::Missing))
    }
}

/// Represents a local variable reference in a (sub)query, e.g. `b` in `SELECT t.b as a FROM T as t`.
#[derive(Debug, Clone)]
pub(crate) enum EvalVarRef {
    Local(BindingsName<'static>),
    Global(BindingsName<'static>),
}

impl BindEvalExpr for EvalVarRef {
    fn bind<const STRICT: bool>(
        self,
        _: Vec<Box<dyn EvalExpr>>,
    ) -> Result<Box<dyn EvalExpr>, BindError> {
        Ok(match self {
            EvalVarRef::Global(name) => Box::new(EvalGlobalVarRef { name: name.clone() }),
            EvalVarRef::Local(name) => Box::new(EvalLocalVarRef { name: name.clone() }),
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
