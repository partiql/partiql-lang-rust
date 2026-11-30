//! Typed routine signatures: what a catalog says about its scalar functions and aggregations.
//!
//! Parameter and return types are [`PartiqlShape`]s. These types carry signatures only; choosing
//! an overload for a call is the planner's job.

use super::identifier::Name;
use partiql_types::PartiqlShape;
use std::fmt::Debug;
use std::sync::Arc;

/// A named, typed routine parameter.
///
/// Equality compares the shapes as [`partiql_types::PartiqlShape`] does, including their node
/// ids. To match overloads, compare parameter types structurally rather than with `==`.
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parameter {
    name: String,
    ty: PartiqlShape,
}

impl Parameter {
    pub fn new(name: impl Into<String>, ty: PartiqlShape) -> Self {
        Parameter {
            name: name.into(),
            ty,
        }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn ty(&self) -> &PartiqlShape {
        &self.ty
    }
}

/// The signature an overload is declared with: its name and parameter types.
///
/// Equality compares the shapes as [`partiql_types::PartiqlShape`] does, including their node
/// ids. To match overloads, compare parameter types structurally rather than with `==`.
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutineOverloadSignature {
    name: String,
    parameter_types: Vec<PartiqlShape>,
}

impl RoutineOverloadSignature {
    pub fn new(name: impl Into<String>, parameter_types: Vec<PartiqlShape>) -> Self {
        RoutineOverloadSignature {
            name: name.into(),
            parameter_types,
        }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn arity(&self) -> usize {
        self.parameter_types.len()
    }

    #[must_use]
    pub fn parameter_types(&self) -> &[PartiqlShape] {
        &self.parameter_types
    }
}

/// The concrete signature of a routine instance: its parameters, its return type, and two flags
/// (IS NULL CALL and IS MISSING CALL). With `is_null_call`, a NULL argument makes the call return
/// NULL without invoking it; with `is_missing_call`, a MISSING argument makes it return MISSING.
/// With both flags, MISSING takes precedence, as the PartiQL specification's rules for functions
/// with wrong inputs require: `f(NULL, MISSING)` is MISSING. NULL and MISSING are absent values,
/// not types.
///
/// Only scalar function calls use these flags; a typer or evaluator must not apply them to
/// aggregation calls. The same type is the instance of an aggregation, where the flags are set by
/// default but ignored: `COUNT(NULL)` is not folded to NULL.
///
/// Equality compares the shapes as [`partiql_types::PartiqlShape`] does, including their node
/// ids: shapes built with an id-generating builder are equal only if they have the same ids. To
/// match overloads, compare parameter types structurally rather than with `==`.
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutineSignature {
    name: String,
    parameters: Vec<Parameter>,
    returns: PartiqlShape,
    is_null_call: bool,
    is_missing_call: bool,
}

impl RoutineSignature {
    /// A signature that is both null-call and missing-call (RETURNS NULL ON NULL INPUT), the
    /// default, which suits the builtin routines. SQL's default for user-defined routines is
    /// CALLED ON NULL INPUT: a routine that must see NULL arguments (a COALESCE-like function,
    /// for example) calls [`RoutineSignature::with_null_call`] with `false`.
    pub fn new(name: impl Into<String>, parameters: Vec<Parameter>, returns: PartiqlShape) -> Self {
        RoutineSignature {
            name: name.into(),
            parameters,
            returns,
            is_null_call: true,
            is_missing_call: true,
        }
    }

    /// Parameters named `arg0`, `arg1`, ... of the given types.
    pub fn with_types(
        name: impl Into<String>,
        parameter_types: impl IntoIterator<Item = PartiqlShape>,
        returns: PartiqlShape,
    ) -> Self {
        let parameters = parameter_types
            .into_iter()
            .enumerate()
            .map(|(i, ty)| Parameter::new(format!("arg{i}"), ty))
            .collect();
        RoutineSignature::new(name, parameters, returns)
    }

    #[must_use]
    pub fn with_null_call(mut self, is_null_call: bool) -> Self {
        self.is_null_call = is_null_call;
        self
    }

    #[must_use]
    pub fn with_missing_call(mut self, is_missing_call: bool) -> Self {
        self.is_missing_call = is_missing_call;
        self
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn parameters(&self) -> &[Parameter] {
        &self.parameters
    }

    #[must_use]
    pub fn arity(&self) -> usize {
        self.parameters.len()
    }

    #[must_use]
    pub fn returns(&self) -> &PartiqlShape {
        &self.returns
    }

    #[must_use]
    pub fn is_null_call(&self) -> bool {
        self.is_null_call
    }

    #[must_use]
    pub fn is_missing_call(&self) -> bool {
        self.is_missing_call
    }

    /// The overload signature this instance has: its name and parameter types.
    #[must_use]
    pub fn overload_signature(&self) -> RoutineOverloadSignature {
        RoutineOverloadSignature::new(
            self.name.clone(),
            self.parameters.iter().map(|p| p.ty.clone()).collect(),
        )
    }
}

/// A scalar function overload: a declared signature and, for given argument types, an instance.
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
pub trait FnOverload: Debug + Send + Sync {
    /// The signature the overload is declared with.
    fn signature(&self) -> &RoutineOverloadSignature;

    /// The overload's specific name: the catalog's unique name for this overload, as SQL gives
    /// every SQL-invoked routine one. A plan refers to the chosen overload by it. The default is
    /// the routine's name, which is unique only for a routine with one overload; a catalog with
    /// several overloads of one name must give each its own; nothing checks this (see
    /// [`FixedFnOverload::with_specific`]).
    fn specific(&self) -> &str {
        self.signature().name()
    }

    /// The concrete instance for arguments of types `args`, or `None` if there is none. An
    /// argument with no present value, such as a NULL or MISSING literal, has the type
    /// [`PartiqlShape::Undefined`].
    fn instance(&self, args: &[PartiqlShape]) -> Option<RoutineSignature>;
}

/// An aggregation overload: a declared signature and, for given argument types, an instance.
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
pub trait AggOverload: Debug + Send + Sync {
    /// The signature the overload is declared with.
    fn signature(&self) -> &RoutineOverloadSignature;

    /// The overload's specific name: the catalog's unique name for this overload, as SQL gives
    /// every SQL-invoked routine one. A plan refers to the chosen overload by it. The default is
    /// the routine's name, which is unique only for a routine with one overload; a catalog with
    /// several overloads of one name must give each its own; nothing checks this (see
    /// [`FixedAggOverload::with_specific`]).
    fn specific(&self) -> &str {
        self.signature().name()
    }

    /// The concrete instance for arguments of types `args`, or `None` if there is none. An
    /// argument with no present value, such as a NULL or MISSING literal, has the type
    /// [`PartiqlShape::Undefined`].
    fn instance(&self, args: &[PartiqlShape]) -> Option<RoutineSignature>;
}

/// A scalar function overload with one instance for any arguments of its arity.
///
/// Equality compares the shapes as [`partiql_types::PartiqlShape`] does, including their node
/// ids. To match overloads, compare parameter types structurally rather than with `==`.
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedFnOverload {
    signature: RoutineOverloadSignature,
    instance: RoutineSignature,
    specific: Option<String>,
}

impl FixedFnOverload {
    /// The overload with one instance; its specific name is the routine's name.
    #[must_use]
    pub fn new(instance: RoutineSignature) -> Self {
        FixedFnOverload {
            signature: instance.overload_signature(),
            instance,
            specific: None,
        }
    }

    /// This overload with the specific name `specific`. Equality compares the stored name, so an
    /// overload given its routine's name explicitly is not equal to one left at the default.
    #[must_use]
    pub fn with_specific(mut self, specific: impl Into<String>) -> Self {
        self.specific = Some(specific.into());
        self
    }
}

impl FnOverload for FixedFnOverload {
    fn signature(&self) -> &RoutineOverloadSignature {
        &self.signature
    }

    fn specific(&self) -> &str {
        self.specific
            .as_deref()
            .unwrap_or_else(|| self.signature.name())
    }

    /// The one instance, if `args` has the overload's arity.
    fn instance(&self, args: &[PartiqlShape]) -> Option<RoutineSignature> {
        (args.len() == self.signature.arity()).then(|| self.instance.clone())
    }
}

/// An aggregation overload with one instance for any arguments of its arity.
///
/// Equality compares the shapes as [`partiql_types::PartiqlShape`] does, including their node
/// ids. To match overloads, compare parameter types structurally rather than with `==`.
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedAggOverload {
    signature: RoutineOverloadSignature,
    instance: RoutineSignature,
    specific: Option<String>,
}

impl FixedAggOverload {
    /// The overload with one instance; its specific name is the routine's name.
    #[must_use]
    pub fn new(instance: RoutineSignature) -> Self {
        FixedAggOverload {
            signature: instance.overload_signature(),
            instance,
            specific: None,
        }
    }

    /// This overload with the specific name `specific`. Equality compares the stored name, so an
    /// overload given its routine's name explicitly is not equal to one left at the default.
    #[must_use]
    pub fn with_specific(mut self, specific: impl Into<String>) -> Self {
        self.specific = Some(specific.into());
        self
    }
}

impl AggOverload for FixedAggOverload {
    fn signature(&self) -> &RoutineOverloadSignature {
        &self.signature
    }

    fn specific(&self) -> &str {
        self.specific
            .as_deref()
            .unwrap_or_else(|| self.signature.name())
    }

    /// The one instance, if `args` has the overload's arity.
    fn instance(&self, args: &[PartiqlShape]) -> Option<RoutineSignature> {
        (args.len() == self.signature.arity()).then(|| self.instance.clone())
    }
}

/// The errors of [`RoutineBinding::new`].
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RoutineBindingError {
    /// A part of the canonical name is empty.
    #[error("Routine binding canonical name cannot contain an empty part")]
    EmptyNamePart,
    /// There are no overloads.
    #[error("Routine binding overloads cannot be empty")]
    NoOverloads,
}

/// The overloads a routine identifier resolves to, with the routine's canonical name.
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
#[derive(Debug)]
pub struct RoutineBinding<T: ?Sized> {
    canonical_name: Name,
    overloads: Vec<Arc<T>>,
}

impl<T: ?Sized> Clone for RoutineBinding<T> {
    fn clone(&self) -> Self {
        RoutineBinding {
            canonical_name: self.canonical_name.clone(),
            overloads: self.overloads.clone(),
        }
    }
}

impl<T: ?Sized> RoutineBinding<T> {
    /// A binding of `canonical_name`, none of whose parts may be empty, to one or more overloads.
    /// The canonical name is local to the catalog that returns the binding: it does not include
    /// the catalog's name.
    pub fn new(canonical_name: Name, overloads: Vec<Arc<T>>) -> Result<Self, RoutineBindingError> {
        if canonical_name.parts().any(str::is_empty) {
            return Err(RoutineBindingError::EmptyNamePart);
        }
        if overloads.is_empty() {
            return Err(RoutineBindingError::NoOverloads);
        }
        Ok(RoutineBinding {
            canonical_name,
            overloads,
        })
    }

    #[must_use]
    pub fn canonical_name(&self) -> &Name {
        &self.canonical_name
    }

    #[must_use]
    pub fn overloads(&self) -> &[Arc<T>] {
        &self.overloads
    }
}
