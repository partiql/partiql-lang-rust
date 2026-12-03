//! Builtin scalar functions whose instance depends on the argument types: the character string
//! functions, the map lookups, `BETWEEN` and `OVERLAPS`.

use super::types::*;
use super::{hidden, specific_name};
use crate::typed::routine::{FnOverload, RoutineOverloadSignature, RoutineSignature};
use partiql_types::lattice::{can_coerce, type_precedence, SqlTypeFamily};
use partiql_types::{PartiqlShape, ShapeKind, Static};

/// How a [`Computed`] overload builds its instance.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum Rule {
    /// `char_length`, `bit_length`, `octet_length`: a string to `INTEGER`.
    TextLength,
    /// `lower`, `upper`: the result has the argument's type, length included. Known issue:
    /// case mapping is not length-preserving (`'\u{130}'`, LATIN CAPITAL LETTER I WITH DOT
    /// ABOVE, lowercases to two characters), so the folded value of a `CHAR(n)` or `VARCHAR(n)`
    /// argument can be longer than `n`.
    CaseFold,
    /// `||`.
    Concat,
    /// `LIKE` without and with `ESCAPE`, and `POSITION`: strings to a fixed type.
    Like,
    LikeEscape,
    Position,
    Replace,
    Split,
    /// `TRIM` of spaces, from both ends or one.
    Trim,
    /// `TRIM` of given characters, from both ends or one.
    TrimChars,
    /// `SUBSTRING(value FROM start)` and `SUBSTRING(value FROM start FOR length)`.
    Substring,
    SubstringFor,
    MapGet,
    MapContainsKey,
    Between,
    Overlaps,
}

/// A scalar function overload whose instance is computed from the argument types.
#[derive(Debug)]
pub(super) struct Computed {
    signature: RoutineOverloadSignature,
    specific: String,
    rule: Rule,
}

impl Computed {
    fn new(rule: Rule, name: &str, params: Vec<PartiqlShape>) -> Self {
        let signature = RoutineOverloadSignature::new(name, params);
        Computed {
            specific: specific_name(&signature),
            signature,
            rule,
        }
    }

    fn name(&self) -> &str {
        self.signature.name()
    }
}

fn any_unknown(args: &[PartiqlShape]) -> bool {
    args.iter().any(|a| is_kind(a, ShapeKind::Unknown))
}

fn all_text_or_unknown(args: &[PartiqlShape]) -> bool {
    args.iter().all(is_text_or_unknown)
}

fn in_family(family: SqlTypeFamily) -> impl Fn(&PartiqlShape) -> bool {
    move |s| kind(s).is_some_and(|k| family.contains(k))
}

/// The rank of a string kind when two different ones are concatenated: the result has the
/// higher-ranked kind (`STRING` > `CLOB` > `VARCHAR` > `CHAR`).
fn coercibility(k: ShapeKind) -> Option<u8> {
    match k {
        ShapeKind::String => Some(4),
        ShapeKind::Clob => Some(3),
        ShapeKind::Varchar => Some(2),
        ShapeKind::Char => Some(1),
        _ => None,
    }
}

/// The first argument of the highest [`type_precedence`].
fn highest_precedence(args: &[PartiqlShape]) -> Option<&PartiqlShape> {
    let mut best: Option<(&PartiqlShape, usize)> = None;
    for a in args {
        let p = type_precedence(kind(a)?)?;
        if best.is_none_or(|(_, bp)| p > bp) {
            best = Some((a, p));
        }
    }
    best.map(|(a, _)| a)
}

impl Computed {
    fn concat(&self, l: &PartiqlShape, r: &PartiqlShape) -> Option<RoutineSignature> {
        let (lk, rk) = (kind(l)?, kind(r)?);
        let result = if lk != rk && coercibility(lk)? < coercibility(rk)? {
            rk
        } else {
            lk
        };
        let returns = match result {
            ShapeKind::String => string(),
            // A fixed-length result must hold both operands: a total length that does not fit
            // has no instance.
            ShapeKind::Char => {
                let n = length(l)?.checked_add(length(r)?)?;
                if n > MAX_LENGTH {
                    return None;
                }
                char_(n)
            }
            // A variable-length result is an upper bound, capped at the largest length.
            ShapeKind::Varchar => varchar(length(l)?.saturating_add(length(r)?).min(MAX_LENGTH)),
            ShapeKind::Clob => clob(length(l)?.saturating_add(length(r)?).min(MAX_LENGTH)),
            _ => return None,
        };
        Some(sig(
            self.name(),
            [("lhs", l.clone()), ("rhs", r.clone())],
            returns,
        ))
    }

    /// `map_get` (`returns_value`) and `map_contains_key`: a `MAP`, `DYNAMIC` or `UNKNOWN`
    /// first argument. The key parameter has the map's key type if the key argument can be
    /// coerced to it, and otherwise the argument's own type (so the call resolves and fails when
    /// evaluated). A key or map key type with no kind (such as a union) has no instance.
    fn map_lookup(
        &self,
        map: &PartiqlShape,
        key: &PartiqlShape,
        returns_value: bool,
    ) -> Option<RoutineSignature> {
        let (key_type, value_type) = match kind(map)? {
            ShapeKind::Map => match static_of(map)? {
                Static::Map(m) => (m.key_type().clone(), m.value_type().clone()),
                _ => return None,
            },
            ShapeKind::Dynamic | ShapeKind::Unknown => (dynamic(), dynamic()),
            _ => return None,
        };
        let compatible = can_coerce(kind(key)?, kind(&key_type)?);
        let key_param = if compatible { key_type } else { key.clone() };
        let returns = if returns_value { value_type } else { bool_() };
        Some(sig(
            self.name(),
            [("container", map.clone()), ("key", key_param)],
            returns,
        ))
    }

    fn between(&self, args: &[PartiqlShape]) -> Option<RoutineSignature> {
        let named = |a: &PartiqlShape, b: &PartiqlShape, c: &PartiqlShape| {
            sig(
                self.name(),
                [
                    ("value", a.clone()),
                    ("lower", b.clone()),
                    ("upper", c.clone()),
                ],
                bool_(),
            )
        };
        let [v, lo, hi] = args else { return None };
        if args.iter().all(in_family(SqlTypeFamily::NUMBER))
            || args.iter().all(in_family(SqlTypeFamily::TEXT))
        {
            return Some(named(v, lo, hi));
        }
        // Datetimes are compared as the one of highest precedence.
        if args.iter().all(in_family(SqlTypeFamily::DATE_TIMESTAMP))
            || args.iter().all(in_family(SqlTypeFamily::TIME))
        {
            let target = highest_precedence(args)?;
            return Some(named(target, target, target));
        }
        None
    }
}

impl FnOverload for Computed {
    fn signature(&self) -> &RoutineOverloadSignature {
        &self.signature
    }

    fn specific(&self) -> &str {
        &self.specific
    }

    fn instance(&self, args: &[PartiqlShape]) -> Option<RoutineSignature> {
        if args.len() != self.signature.arity() {
            return None;
        }
        let name = self.name();
        let first = &args[0];
        let text = all_text_or_unknown(args);
        Some(match self.rule {
            Rule::TextLength if text => match any_unknown(args) {
                true => null_resolution(name, integer(), args),
                false => sig(name, [("value", first.clone())], integer()),
            },
            Rule::CaseFold if text => match any_unknown(args) {
                true => null_resolution(name, string(), args),
                false => sig(name, [("value", first.clone())], first.clone()),
            },
            Rule::Concat if text => match any_unknown(args) {
                true => null_resolution(name, first.clone(), args),
                false => return self.concat(first, &args[1]),
            },
            Rule::Like | Rule::LikeEscape | Rule::Position if text => {
                let returns = if self.rule == Rule::Position {
                    bigint()
                } else {
                    bool_()
                };
                if any_unknown(args) {
                    null_resolution(name, returns, args)
                } else if self.rule == Rule::LikeEscape {
                    sig(
                        name,
                        [
                            ("value", first.clone()),
                            ("pattern", args[1].clone()),
                            ("escape", args[2].clone()),
                        ],
                        returns,
                    )
                } else {
                    let names = if self.rule == Rule::Position {
                        ["probe", "value"]
                    } else {
                        ["value", "pattern"]
                    };
                    sig(
                        name,
                        [(names[0], first.clone()), (names[1], args[1].clone())],
                        returns,
                    )
                }
            }
            Rule::Replace if text => {
                let returns = string_fn_return_type(first, None);
                match any_unknown(args) {
                    true => null_resolution(name, returns, args),
                    false => sig(
                        name,
                        [
                            ("string", first.clone()),
                            ("from", args[1].clone()),
                            ("to", args[2].clone()),
                        ],
                        returns,
                    ),
                }
            }
            Rule::Split if text => match any_unknown(args) {
                true => null_resolution(name, array_of(string_fn_return_type(first, None)), args),
                false => sig(
                    name,
                    [("string", first.clone()), ("delimiter", args[1].clone())],
                    array_of(string_fn_return_type(first, preserved_length(first))),
                ),
            },
            Rule::Trim if text => match any_unknown(args) {
                true => null_resolution(name, string_fn_return_type(first, None), args),
                false => sig(
                    name,
                    [("value", first.clone())],
                    string_fn_return_type(first, preserved_length(first)),
                ),
            },
            Rule::TrimChars if text => match any_unknown(args) {
                true => null_resolution(name, string_fn_return_type(first, None), args),
                false => sig(
                    name,
                    [("value", first.clone()), ("chars", args[1].clone())],
                    string_fn_return_type(first, preserved_length(first)),
                ),
            },
            // Only the string argument is checked: the others have the declared INTEGER type.
            Rule::Substring | Rule::SubstringFor if is_text_or_unknown(first) => {
                let for_length = self.rule == Rule::SubstringFor;
                if any_unknown(args) {
                    let mut types = vec![first.clone(), integer()];
                    if for_length {
                        types.push(integer());
                    }
                    null_resolution(name, string_fn_return_type(first, None), &types)
                } else {
                    let returns = string_fn_return_type(first, preserved_length(first));
                    if for_length {
                        sig(
                            name,
                            [
                                ("value", first.clone()),
                                ("start", integer()),
                                ("length", integer()),
                            ],
                            returns,
                        )
                    } else {
                        sig(
                            name,
                            [("value", first.clone()), ("start", integer())],
                            returns,
                        )
                    }
                }
            }
            Rule::MapGet => return self.map_lookup(first, &args[1], true),
            Rule::MapContainsKey => return self.map_lookup(first, &args[1], false),
            Rule::Between => return self.between(args),
            Rule::Overlaps => {
                let period = |a: &PartiqlShape| {
                    matches!(
                        kind(a),
                        Some(ShapeKind::Array | ShapeKind::Bag | ShapeKind::Unknown)
                    )
                };
                if !(period(first) && period(&args[1])) {
                    return None;
                }
                sig(
                    name,
                    [("period1", first.clone()), ("period2", args[1].clone())],
                    bool_(),
                )
            }
            _ => return None,
        })
    }
}

/// The computed overloads, by name, each with its declared parameter types.
pub(super) fn overload(rule: Rule, name: &str) -> Computed {
    let d = dynamic;
    let (name, params): (String, Vec<PartiqlShape>) = match rule {
        Rule::TextLength | Rule::CaseFold => (name.into(), vec![d()]),
        Rule::Trim => (hidden(name), vec![d()]),
        Rule::Concat | Rule::Like | Rule::Position | Rule::TrimChars | Rule::Overlaps => {
            (hidden(name), vec![d(), d()])
        }
        Rule::LikeEscape | Rule::Between => (hidden(name), vec![d(), d(), d()]),
        Rule::Replace => (name.into(), vec![d(), d(), d()]),
        Rule::Split => (name.into(), vec![d(), d()]),
        Rule::Substring => (name.into(), vec![d(), integer()]),
        Rule::SubstringFor => (name.into(), vec![d(), integer(), integer()]),
        Rule::MapGet | Rule::MapContainsKey => (name.into(), vec![map_string_dynamic(), d()]),
    };
    Computed::new(rule, &name, params)
}
