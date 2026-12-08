//! Resolving a call to a scalar routine overload, as in the reference typing results.
//!
//! **Lookup.** A call's routine is looked up along the session's routine path
//! ([`Session::path`]): each entry names a catalog and a namespace in it. A routine catalog
//! ([`RoutineCatalog`]) resolves the identifier itself (with the namespace prepended); any other
//! catalog is asked for the routines named like the call, in lower case. Only overloads of the
//! call's arity count. The first entry with scalar functions of that name and arity, and the
//! first with aggregations of it, decide what the name is: both is ambiguous, an aggregation
//! only is no scalar function (aggregations are not planned here), neither is not found.
//!
//! **Choice.** Then, entry by entry, the first entry with one routine of that name whose
//! overloads accept the arguments wins (two routines in one entry are ambiguous):
//! 1. an overload whose instance for the argument types has exactly their kinds, in
//!    registration order;
//! 2. else, if an argument is `DYNAMIC` or `VARIANT`, a dispatch at run time over every
//!    overload, ordered by fewest parameters, then by the precedence of their parameter kinds
//!    left to right ([`partiql_types::lattice::FN_PRECEDENCE`]);
//! 3. else the overloads whose instance takes each argument as it is (an absent argument), as
//!    an exact match, or by an implicit coercion ([`partiql_types::lattice::can_coerce`]): one
//!    of them, else those with the most exact matches, and among those the one of highest
//!    precedence (the order of step 2, from its end), the first registered of overloads that
//!    rank equal. A coerced argument is cast to the parameter's type.
//!
//! The parameter and return types a catalog declares are normalized to the typer's type set, as
//! table schemas are ([`super::shapes::normalize`]).
//!
//! No entry accepting the arguments is a type mismatch (with the first entry's overloads as
//! the candidates).

use std::cmp::Ordering;
use std::sync::Arc;

use partiql_catalog::typed::{
    AggOverload, FnOverload, IdentPart, Identifier, RoutineSignature, Session, TypedCatalog,
    HIDDEN_ROUTINE_PREFIX,
};
use partiql_ir::{QualifiedName, RoutineRef};
use partiql_types::lattice::{can_coerce, fn_precedence, FN_PRECEDENCE};
use partiql_types::{PartiqlShape, ShapeKind};

use super::shapes::normalize;

/// The scalar routines a name resolves to in one entry of the routine path.
struct Found {
    catalog: String,
    /// The routine's canonical namespace and name in its catalog.
    namespace: Vec<String>,
    name: String,
    overloads: Vec<Arc<dyn FnOverload>>,
}

/// The aggregations a name resolves to in one entry of the routine path.
struct FoundAgg {
    catalog: String,
    namespace: Vec<String>,
    name: String,
    overloads: Vec<Arc<dyn AggOverload>>,
}

/// What a path entry holds for a name: its scalar routines and aggregations.
struct Location {
    scalars: Vec<Found>,
    aggregations: Vec<FoundAgg>,
}

impl Location {
    fn aggregation_count(&self) -> usize {
        self.aggregations.iter().map(|a| a.overloads.len()).sum()
    }
}

/// The outcome of resolving a call.
pub(crate) enum Resolution {
    /// One overload: its reference (instance parameters and return type), the type each
    /// argument is coerced to (`None`: passed as it is), and whether a `MISSING` argument makes
    /// the call `MISSING`.
    Static {
        routine: Box<RoutineRef>,
        coercions: Vec<Option<PartiqlShape>>,
        returns: PartiqlShape,
        missing_call: bool,
    },
    /// A dispatch at run time over these overloads (declared parameters, `DYNAMIC` returns).
    Dynamic {
        name: String,
        candidates: Vec<RoutineRef>,
    },
    NotFound,
    /// The name has overloads of this arity, but none accepts the arguments; the candidates'
    /// declared signatures, for the message.
    TypeMismatch(Vec<String>),
    /// The name is ambiguous; what it could be, for the message.
    Ambiguous(Vec<String>),
}

/// The routine the identifier `routine` names, for arguments of types `args`.
pub(crate) fn resolve(session: &Session, routine: &IdentPart, args: &[PartiqlShape]) -> Resolution {
    let locations: Vec<Location> = session
        .path()
        .namespaces()
        .iter()
        .filter_map(|entry| locate(session, entry.levels(), routine, args.len()))
        .collect();

    // Classify: the first entry with scalar functions, and the first with aggregations.
    let scalars = locations.iter().find(|l| !l.scalars.is_empty());
    let aggregations = locations.iter().find(|l| l.aggregation_count() > 0);
    match (scalars, aggregations) {
        (None, _) => return Resolution::NotFound,
        (Some(s), Some(a)) => {
            let mut what: Vec<String> = s.scalars.iter().map(|f| describe("scalar", f)).collect();
            what.push(format!(
                "an aggregation ({} overloads)",
                a.aggregation_count()
            ));
            return Resolution::Ambiguous(what);
        }
        (Some(_), None) => {}
    }

    let mut first: Option<&Found> = None;
    for location in &locations {
        match location.scalars.as_slice() {
            [] => continue,
            [found] => {
                first.get_or_insert(found);
                if let Some(r) = choose(found, args) {
                    return r;
                }
            }
            several => {
                let mut what: Vec<String> = several.iter().map(|f| describe("scalar", f)).collect();
                what.sort();
                what.dedup();
                return Resolution::Ambiguous(what);
            }
        }
    }
    match first {
        None => Resolution::NotFound,
        Some(found) => Resolution::TypeMismatch(
            found
                .overloads
                .iter()
                .map(|o| declared_text(&found.name, o.signature().parameter_types()))
                .collect(),
        ),
    }
}

/// What the path entry `levels` (a catalog, then a namespace in it) holds for `routine` with
/// `arity` arguments; `None` for an entry that names no catalog.
fn locate(
    session: &Session,
    levels: &[String],
    routine: &IdentPart,
    arity: usize,
) -> Option<Location> {
    let (catalog_name, namespace) = levels.split_first()?;
    let catalog = session
        .catalogs()
        .get_catalog(catalog_name, false)
        .ok()
        .flatten()?;
    // `COUNT()` counts as an aggregation of one argument (`COUNT(*)`).
    let agg_arity = if arity == 0 && routine.matches("count") {
        1
    } else {
        arity
    };
    let location = match catalog.as_routine_catalog() {
        Some(rc) => {
            let id = Identifier::new(
                namespace
                    .iter()
                    .map(|n| IdentPart::delimited(n.clone()))
                    .collect(),
                routine.clone(),
            );
            let scalars = rc
                .resolve_functions(session, &id)
                .into_iter()
                // A binding must name the routine called (the catalog answers for this name).
                .filter(|b| {
                    b.canonical_name().name() == routine.text()
                        || (routine.is_regular() && routine.matches(b.canonical_name().name()))
                })
                .filter_map(|b| {
                    let overloads: Vec<_> = b
                        .overloads()
                        .iter()
                        .filter(|o| o.signature().arity() == arity)
                        .cloned()
                        .collect();
                    (!overloads.is_empty()).then(|| Found {
                        catalog: catalog.name().to_string(),
                        namespace: b.canonical_name().namespace().levels().to_vec(),
                        name: b.canonical_name().name().to_string(),
                        overloads,
                    })
                })
                .collect();
            let aggregations = rc
                .resolve_aggregations(session, &id)
                .into_iter()
                .filter(|b| {
                    b.canonical_name().name() == routine.text()
                        || (routine.is_regular() && routine.matches(b.canonical_name().name()))
                })
                .filter_map(|b| {
                    let overloads: Vec<_> = b
                        .overloads()
                        .iter()
                        .filter(|o| o.signature().arity() == agg_arity)
                        .cloned()
                        .collect();
                    (!overloads.is_empty()).then(|| FoundAgg {
                        catalog: catalog.name().to_string(),
                        namespace: b.canonical_name().namespace().levels().to_vec(),
                        name: b.canonical_name().name().to_string(),
                        overloads,
                    })
                })
                .collect();
            Location {
                scalars,
                aggregations,
            }
        }
        None => legacy(session, &catalog, routine, arity, agg_arity),
    };
    Some(location)
}

/// A catalog without routine resolution: its routines named like the call, in lower case.
fn legacy(
    session: &Session,
    catalog: &Arc<dyn TypedCatalog>,
    routine: &IdentPart,
    arity: usize,
    agg_arity: usize,
) -> Location {
    let name = routine.text().to_lowercase();
    let overloads: Vec<_> = catalog
        .get_functions(session, &name)
        .into_iter()
        .filter(|o| o.signature().arity() == arity)
        .collect();
    let agg_overloads: Vec<_> = catalog
        .get_aggregations(session, &name)
        .into_iter()
        .filter(|o| o.signature().arity() == agg_arity)
        .collect();
    let aggregations = if agg_overloads.is_empty() {
        vec![]
    } else {
        vec![FoundAgg {
            catalog: catalog.name().to_string(),
            namespace: vec![],
            name: name.clone(),
            overloads: agg_overloads,
        }]
    };
    let scalars = if overloads.is_empty() {
        vec![]
    } else {
        vec![Found {
            catalog: catalog.name().to_string(),
            namespace: vec![],
            name,
            overloads,
        }]
    };
    Location {
        scalars,
        aggregations,
    }
}

/// The overload of `found` for `args` (steps 1 to 3 of the module docs), or `None`.
fn choose(found: &Found, args: &[PartiqlShape]) -> Option<Resolution> {
    // 1. An exact match.
    for overload in &found.overloads {
        if let Some(instance) = instance(overload, args) {
            let exact = instance
                .parameters()
                .iter()
                .zip(args)
                .all(|(p, a)| normalize(p.ty()).kind() == a.kind());
            if exact {
                return Some(fixed(found, overload, instance, vec![None; args.len()]));
            }
        }
    }

    // 2. A dispatch at run time.
    let dynamic = args.iter().any(|a| {
        matches!(
            a.kind(),
            Some(ShapeKind::Dynamic | ShapeKind::Variant) | None
        )
    });
    if dynamic {
        let mut ordered: Vec<&Arc<dyn FnOverload>> = found.overloads.iter().collect();
        ordered.sort_by(|a, b| precedence(a.as_ref(), b.as_ref()));
        let candidates = ordered
            .into_iter()
            .map(|o| {
                RoutineRef::new(
                    qualified(found),
                    o.specific(),
                    o.signature()
                        .parameter_types()
                        .iter()
                        .map(normalize)
                        .collect(),
                    PartiqlShape::Dynamic,
                )
            })
            .collect();
        return Some(Resolution::Dynamic {
            name: found.name.clone(),
            candidates,
        });
    }

    // 3. The best match with coercions.
    struct Match<'a> {
        overload: &'a Arc<dyn FnOverload>,
        instance: RoutineSignature,
        coercions: Vec<Option<PartiqlShape>>,
        exact: usize,
    }
    let mut matches: Vec<Match<'_>> = Vec::new();
    'candidates: for overload in &found.overloads {
        let Some(instance) = instance(overload, args) else {
            continue;
        };
        let mut coercions = vec![None; args.len()];
        let mut exact = 0;
        for (i, (a, p)) in args.iter().zip(instance.parameters()).enumerate() {
            let param = normalize(p.ty());
            let (Some(ak), Some(pk)) = (a.kind(), param.kind()) else {
                continue 'candidates;
            };
            if ak == ShapeKind::Unknown {
                continue;
            }
            if ak == pk {
                exact += 1;
            } else if can_coerce(ak, pk) {
                coercions[i] = Some(param);
            } else {
                continue 'candidates;
            }
        }
        matches.push(Match {
            overload,
            instance,
            coercions,
            exact,
        });
    }
    if matches.len() > 1 {
        let most = matches.iter().map(|m| m.exact).max().unwrap_or(0);
        matches.retain(|m| m.exact == most);
    }
    // The highest in precedence order; a stable sort keeps the first registered of equals.
    matches.sort_by(|a, b| precedence(b.overload.as_ref(), a.overload.as_ref()));
    let m = matches.into_iter().next()?;
    Some(fixed(found, m.overload, m.instance, m.coercions))
}

/// The instance of `overload` for `args`, if it has one with as many parameters.
fn instance(overload: &Arc<dyn FnOverload>, args: &[PartiqlShape]) -> Option<RoutineSignature> {
    overload
        .instance(args)
        .filter(|i| i.parameters().len() == args.len())
}

fn fixed(
    found: &Found,
    overload: &Arc<dyn FnOverload>,
    instance: RoutineSignature,
    coercions: Vec<Option<PartiqlShape>>,
) -> Resolution {
    let params = instance
        .parameters()
        .iter()
        .map(|p| normalize(p.ty()))
        .collect();
    let returns = normalize(instance.returns());
    Resolution::Static {
        routine: Box::new(RoutineRef::new(
            qualified(found),
            overload.specific(),
            params,
            returns.clone(),
        )),
        coercions,
        returns,
        missing_call: instance.is_missing_call(),
    }
}

/// The order of overloads for dispatch: fewer parameters first, then by the precedence of the
/// kinds of the normalized parameter types (the types matching and the plan use), left to right.
/// A kind without a precedence (`UNKNOWN`, `VARIANT`) ranks after every other, so that this is a
/// total order, as sorting needs.
fn precedence(a: &dyn FnOverload, b: &dyn FnOverload) -> Ordering {
    let rank = |t: &PartiqlShape| {
        normalize(t)
            .kind()
            .and_then(fn_precedence)
            .unwrap_or(FN_PRECEDENCE.len())
    };
    let (pa, pb) = (
        a.signature().parameter_types(),
        b.signature().parameter_types(),
    );
    pa.len()
        .cmp(&pb.len())
        .then_with(|| pa.iter().map(rank).cmp(pb.iter().map(rank)))
}

fn qualified(found: &Found) -> QualifiedName {
    QualifiedName::new(
        found.catalog.clone(),
        found.namespace.iter().cloned(),
        found.name.clone(),
    )
}

fn describe(kind: &str, found: &Found) -> String {
    format!("{kind} {}", qualified(found))
}

fn declared_text(name: &str, params: &[PartiqlShape]) -> String {
    let kinds: Vec<&str> = params
        .iter()
        .map(|t| t.kind().map_or("?", |k| k.name()))
        .collect();
    format!(
        "{}({})",
        name.replace(HIDDEN_ROUTINE_PREFIX, ""),
        kinds.join(", ")
    )
}

/// The outcome of resolving an aggregation call.
pub(crate) enum AggResolution {
    /// One overload: its reference (instance parameters and return type) and the type each
    /// argument is cast to (`None`: passed as it is).
    Static {
        routine: Box<RoutineRef>,
        casts: Vec<Option<PartiqlShape>>,
        returns: PartiqlShape,
    },
    NotFound,
    /// The name has aggregations of this arity, but none accepts the arguments.
    TypeMismatch,
    Ambiguous(Vec<String>),
}

/// The aggregation the identifier `routine` names, for arguments of types `args` (`COUNT(*)`
/// passes one `INTEGER`), as in the reference typing results:
/// - the name is an aggregation when the first path entry with aggregations of that name and
///   arity comes with no scalar function of it in the first entry that has one (else it is
///   ambiguous, or not found);
/// - entry by entry, the first with one aggregation of that name (two are ambiguous) whose
///   overloads accept the arguments wins: an overload whose instance has exactly the
///   arguments' kinds, in registration order; else the **last** registered overload that takes
///   each argument as it is (its kind, or a `DYNAMIC` parameter), by a cast to the parameter's
///   type (a `DYNAMIC` argument, checked at run time) or by an implicit coercion
///   ([`partiql_types::lattice::can_coerce`]);
/// - no entry accepting the arguments is a type mismatch.
///
/// `arity` is the number of arguments written (0 for `COUNT(*)`), which the lookup goes by.
pub(crate) fn resolve_agg(
    session: &Session,
    routine: &IdentPart,
    arity: usize,
    args: &[PartiqlShape],
) -> AggResolution {
    let locations: Vec<Location> = session
        .path()
        .namespaces()
        .iter()
        .filter_map(|entry| locate(session, entry.levels(), routine, arity))
        .collect();
    let scalars = locations.iter().find(|l| !l.scalars.is_empty());
    let aggregations = locations.iter().find(|l| l.aggregation_count() > 0);
    match (scalars, aggregations) {
        (_, None) => return AggResolution::NotFound,
        (Some(s), Some(a)) => {
            let mut what: Vec<String> = s.scalars.iter().map(|f| describe("scalar", f)).collect();
            what.push(format!(
                "an aggregation ({} overloads)",
                a.aggregation_count()
            ));
            return AggResolution::Ambiguous(what);
        }
        (None, Some(_)) => {}
    }
    let mut candidates = false;
    for location in &locations {
        match location.aggregations.as_slice() {
            [] => continue,
            [found] => {
                candidates = true;
                if let Some(r) = choose_agg(found, args) {
                    return r;
                }
            }
            several => {
                let mut what: Vec<String> = several
                    .iter()
                    .map(|f| format!("aggregate {}", qualified_agg(f)))
                    .collect();
                what.sort();
                what.dedup();
                return AggResolution::Ambiguous(what);
            }
        }
    }
    if candidates {
        AggResolution::TypeMismatch
    } else {
        AggResolution::NotFound
    }
}

fn choose_agg(found: &FoundAgg, args: &[PartiqlShape]) -> Option<AggResolution> {
    let instance = |o: &Arc<dyn AggOverload>| {
        o.instance(args)
            .filter(|i| i.parameters().len() == args.len())
    };
    // 1. An exact match.
    for overload in &found.overloads {
        if let Some(i) = instance(overload) {
            let exact = i
                .parameters()
                .iter()
                .zip(args)
                .all(|(p, a)| normalize(p.ty()).kind() == a.kind());
            if exact {
                return Some(fixed_agg(found, overload, &i, vec![None; args.len()]));
            }
        }
    }
    // 2. The last overload that takes the arguments. An argument passes to a DYNAMIC parameter
    // as it is, and a DYNAMIC argument is cast to the parameter, as the reference typing results
    // record. So an UNKNOWN or VARIANT argument of a built-in aggregation takes its last,
    // DYNAMIC overload uncast (`tpc_ds/query03`, `schema_inferencer/aggs-01`).
    let mut chosen = None;
    'candidates: for overload in &found.overloads {
        let Some(i) = instance(overload) else {
            continue;
        };
        let mut casts = vec![None; args.len()];
        for (n, (a, p)) in args.iter().zip(i.parameters()).enumerate() {
            let param = normalize(p.ty());
            let (ak, pk) = (a.kind(), param.kind());
            if ak == pk {
                continue;
            }
            match (ak, pk) {
                (Some(ShapeKind::Dynamic), _) => casts[n] = Some(param),
                (_, Some(ShapeKind::Dynamic)) => {}
                (Some(ak), Some(pk)) if can_coerce(ak, pk) => casts[n] = Some(param),
                _ => continue 'candidates,
            }
        }
        chosen = Some((overload, i, casts));
    }
    let (overload, i, casts) = chosen?;
    Some(fixed_agg(found, overload, &i, casts))
}

fn fixed_agg(
    found: &FoundAgg,
    overload: &Arc<dyn AggOverload>,
    instance: &RoutineSignature,
    casts: Vec<Option<PartiqlShape>>,
) -> AggResolution {
    let params = instance
        .parameters()
        .iter()
        .map(|p| normalize(p.ty()))
        .collect();
    let returns = normalize(instance.returns());
    AggResolution::Static {
        routine: Box::new(RoutineRef::new(
            qualified_agg(found),
            overload.specific(),
            params,
            returns.clone(),
        )),
        casts,
        returns,
    }
}

fn qualified_agg(found: &FoundAgg) -> QualifiedName {
    QualifiedName::new(
        found.catalog.clone(),
        found.namespace.iter().cloned(),
        found.name.clone(),
    )
}
