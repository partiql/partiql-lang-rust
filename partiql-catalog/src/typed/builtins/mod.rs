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
//!
//! The table is fixed on purpose: every overload, parameter type, flag and instance rule is the
//! one the typed planner's expected plans are built against, and the tests pin them. Where it
//! differs from what SQL:2023 would give, it is kept so that planned types stay the same; such a
//! difference is a later, separate change. The known ones:
//! - exact numeric overloads declared for any precision and scale use `DECIMAL(38,19)` /
//!   `NUMERIC(38,19)` (`ABS(DECIMAL)` returns `DECIMAL(39,19)`; `ABS`, unary `-` and `+`,
//!   `SUM`, `AVG`, `MAX` and `MIN` have fixed instances rather than the argument's type);
//! - `NUMERIC op DECIMAL` takes the `DECIMAL` operand's precision and scale; the 38-digit cap
//!   of `+`, `-`, `*` and `MOD` keeps the full scale (so `*` can give a scale above the
//!   precision); a comparison compares `NUMERIC` operands as `NUMERIC(38,19)`;
//! - binary operators widen to the higher-precedence operand's type, parameters included;
//! - no comparison instance for two intervals or two absent operands; an absent operand of an
//!   arithmetic operator is accepted with any number, datetime or interval;
//! - `BETWEEN` is null-call and has no instance for an absent argument;
//! - `EXTRACT(HOUR | MINUTE | SECOND)` is declared over `INTERVAL DAY` and `EXTRACT(MONTH)`
//!   over `INTERVAL YEAR`; `date_add_*` has no `TIMESTAMP WITH TIME ZONE` overload;
//! - `LOWER` / `UPPER` keep the argument's length (see below); `ANY` has no `DYNAMIC`
//!   overload while `EVERY` and `SOME` do; `coll_*` routines return `DYNAMIC`.
//!
//! The table is closed: a routine not registered here has no builtin. In particular there is no
//! routine for `<>` / `!=`, `CHARACTER_LENGTH`, `CURRENT_TIME`, `CURRENT_TIMESTAMP`, `LOCALTIME`
//! or `LOCALTIMESTAMP`; a planner that accepts that syntax must express it with the routines
//! that are here, or report it.
//!
//! An overload with one fixed instance (`ABS(TINYINT)`, `=`, `IS NULL`, the aggregations, ...)
//! returns it for any arguments of its arity; choosing among such overloads is the planner's
//! job. An overload whose instance is computed from the argument types (the binary operators,
//! the string functions, `BETWEEN`, `OVERLAPS`, the map lookups) has no instance for an argument
//! of type `DYNAMIC` or `VARIANT`, even where it declares the parameter `DYNAMIC`
//! (`lower(DYNAMIC)`, `DYNAMIC + INTEGER`, `DYNAMIC < DYNAMIC`): a planner types such a call by
//! dispatching it at run time over the candidate overloads, not through `instance`.
//!
//! An instance has its overload's name, with one exception: the sixteen collection
//! aggregations `coll_<agg>_<set>` (`<agg>` one of `any`, `avg`, `count`, `every`, `max`, `min`,
//! `some`, `sum`; `<set>` one of `all`, `distinct`) are registered and declared under their
//! hidden name, and their instance has the name without [`HIDDEN_ROUTINE_PREFIX`]. A planner
//! that refers to a routine by name takes it from the overload's signature, not its instance.
//!
//! The null-call and missing-call flags of an aggregation instance are set but carry no meaning:
//! an aggregation sees absent values itself (see [`super::RoutineSignature`]).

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

/// The prefix of the hidden names of builtin routines: U+FDEF, a Unicode noncharacter, reserved
/// for internal use, so that an ordinary function call does not name a hidden routine by
/// accident. `a + b` is a call of the routine named [`hidden_routine_name`]`("plus")`.
///
/// The prefix hides a name only by convention: [`super::SystemCatalog`] resolves a hidden name
/// like any other, so an identifier whose text starts with U+FDEF (a delimited one, or a
/// regular one ignoring case) reaches it. A planner that must keep operators out of reach of
/// query text rejects such identifiers.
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
