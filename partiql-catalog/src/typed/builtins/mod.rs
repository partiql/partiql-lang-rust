//! The builtin routines that the system catalog serves: their names, overloads and signatures.
//!
//! The scalar functions include the operators (`+`, `=`, `LIKE`, `||`, ...) and the special
//! forms (`TRIM(LEADING ...)`, `EXTRACT(YEAR FROM ...)`, `x IS NULL`, ...) that a planner turns
//! into calls. Those, and the routines a query can only reach through such syntax, are registered
//! under a hidden name (see [`HIDDEN_ROUTINE_PREFIX`]); routines a query calls by name (`ABS`,
//! `LOWER`, `SUBSTRING`, the aggregations, ...) are registered under their own name.
//!
//! Every name is lowercase and has one part. Within a name the overloads keep their registration
//! order.

mod aggregate;
mod computed;
mod diadic;
mod scalar;
mod types;

#[cfg(test)]
mod tests;

use super::identifier::{Identifier, Name};
use super::routine::{AggOverload, FnOverload, RoutineBinding, RoutineOverloadSignature};
use std::sync::{Arc, OnceLock};

/// The prefix of the hidden names of builtin routines: U+FDEF, a Unicode noncharacter, which is
/// reserved for internal use and so does not occur in query text written to call a function.
/// `a + b` is a call of the routine named [`hidden_routine_name`]`("plus")`.
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
pub const HIDDEN_ROUTINE_PREFIX: &str = "\u{FDEF}";

/// The hidden name of the builtin routine `name`: `name` prefixed with
/// [`HIDDEN_ROUTINE_PREFIX`].
///
/// EXPERIMENTAL: may change until the typed-plan RFC settles.
#[must_use]
pub fn hidden_routine_name(name: &str) -> String {
    format!("{HIDDEN_ROUTINE_PREFIX}{name}")
}

fn hidden(name: &str) -> String {
    hidden_routine_name(name)
}

/// The specific name of a builtin overload: its routine name and the kinds of its declared
/// parameter types, as in `abs(TINYINT)` or `substring(DYNAMIC, INTEGER)`. Unique within the
/// system catalog (a test checks this).
fn specific_name(signature: &RoutineOverloadSignature) -> String {
    let kinds: Vec<&str> = signature
        .parameter_types()
        .iter()
        .map(|t| t.kind().map_or("?", |k| k.name()))
        .collect();
    format!("{}({})", signature.name(), kinds.join(", "))
}

/// The bindings of one kind of routine, by name, in registration order.
struct Bindings<T: ?Sized> {
    bindings: Vec<RoutineBinding<T>>,
}

impl<T: ?Sized> Bindings<T> {
    fn group(overloads: Vec<Arc<T>>, name_of: impl Fn(&T) -> &str) -> Self {
        let mut grouped: Vec<(String, Vec<Arc<T>>)> = Vec::new();
        for overload in overloads {
            let name = name_of(&overload).to_string();
            match grouped.iter_mut().find(|(n, _)| *n == name) {
                Some((_, list)) => list.push(overload),
                None => grouped.push((name, vec![overload])),
            }
        }
        let bindings = grouped
            .into_iter()
            .map(|(name, overloads)| {
                let canonical = Name::of([name]).expect("a builtin name has one part");
                RoutineBinding::new(canonical, overloads)
                    .expect("a builtin name is not empty and has an overload")
            })
            .collect();
        Bindings { bindings }
    }

    /// The binding whose one-part name `identifier` matches: a regular identifier ignoring
    /// case, a delimited one exactly.
    fn resolve(&self, identifier: &Identifier) -> Vec<RoutineBinding<T>> {
        if identifier.has_qualifier() {
            return vec![];
        }
        let part = identifier.identifier();
        self.bindings
            .iter()
            .find(|b| part.matches(b.canonical_name().name()))
            .cloned()
            .into_iter()
            .collect()
    }

    /// The overloads registered under exactly `name`.
    fn get(&self, name: &str) -> Vec<Arc<T>> {
        self.bindings
            .iter()
            .find(|b| b.canonical_name().name() == name)
            .map(|b| b.overloads().to_vec())
            .unwrap_or_default()
    }
}

/// The builtin routines.
pub(super) struct Builtins {
    functions: Bindings<dyn FnOverload>,
    aggregations: Bindings<dyn AggOverload>,
}

impl Builtins {
    /// The builtin routines, built on first use.
    pub(super) fn get() -> &'static Builtins {
        static BUILTINS: OnceLock<Builtins> = OnceLock::new();
        BUILTINS.get_or_init(|| Builtins {
            functions: Bindings::group(scalar::functions(), |f| f.signature().name()),
            aggregations: Bindings::group(aggregate::aggregations(), |a| a.signature().name()),
        })
    }

    pub(super) fn functions(&self) -> &[RoutineBinding<dyn FnOverload>] {
        &self.functions.bindings
    }

    pub(super) fn aggregations(&self) -> &[RoutineBinding<dyn AggOverload>] {
        &self.aggregations.bindings
    }

    pub(super) fn resolve_functions(
        &self,
        identifier: &Identifier,
    ) -> Vec<RoutineBinding<dyn FnOverload>> {
        self.functions.resolve(identifier)
    }

    pub(super) fn resolve_aggregations(
        &self,
        identifier: &Identifier,
    ) -> Vec<RoutineBinding<dyn AggOverload>> {
        self.aggregations.resolve(identifier)
    }

    pub(super) fn get_functions(&self, name: &str) -> Vec<Arc<dyn FnOverload>> {
        self.functions.get(name)
    }

    pub(super) fn get_aggregations(&self, name: &str) -> Vec<Arc<dyn AggOverload>> {
        self.aggregations.get(name)
    }
}
