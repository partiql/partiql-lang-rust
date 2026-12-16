//! The datetime type of `<expr> IS [NOT] DATE | TIME | TIMESTAMP`. (Typed datetime literals are
//! read in `literal`.)

use partiql_ast::ast::{self, CustomTypeParam, CustomTypePart};
use partiql_logical::Type;

/// What a datetime type is, by the name it starts with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    Date,
    Time,
    Timestamp,
}

/// The time zone clause after a datetime type's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Zone {
    Unwritten,
    With,
    Without,
}

/// A datetime type: its form, whether a precision is written, and its time zone clause.
struct Written {
    form: Form,
    precision: bool,
    zone: Zone,
}

/// Why an `IS` type has no plan.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum DatetimeError {
    /// A form that has no plan yet; the text names it.
    NotYetImplemented(String),
    /// A malformed datetime type (a precision outside 0 to 9, or `DATE` with a precision or a
    /// time zone); the text says why. A type that is no datetime type is `Ok(None)` instead.
    Invalid(&'static str),
}

/// The written datetime type `parts`, or `None` when it is not `DATE`, `TIME` or `TIMESTAMP`.
fn written(parts: &[CustomTypePart]) -> Result<Option<Written>, DatetimeError> {
    let (head, params) = match parts.first() {
        Some(CustomTypePart::Name(n)) => (n, None),
        Some(CustomTypePart::Parameterized(n, ps)) => (n, Some(ps.as_slice())),
        _ => return Ok(None),
    };
    if head.case != ast::CaseSensitivity::CaseInsensitive {
        return Ok(None);
    }
    let form = match head.value.to_ascii_uppercase().as_str() {
        "DATE" => Form::Date,
        "TIME" => Form::Time,
        "TIMESTAMP" => Form::Timestamp,
        _ => return Ok(None),
    };
    let words: Option<Vec<String>> = parts[1..]
        .iter()
        .map(|p| match p {
            CustomTypePart::Name(n) if n.case == ast::CaseSensitivity::CaseInsensitive => {
                Some(n.value.to_ascii_uppercase())
            }
            _ => None,
        })
        .collect();
    // A quoted or parameterized word after the name makes no datetime type.
    let Some(words) = words else {
        return Ok(None);
    };
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let zone = match words.as_slice() {
        [] => Zone::Unwritten,
        ["WITH", "TIME", "ZONE"] => Zone::With,
        ["WITHOUT", "TIME", "ZONE"] => Zone::Without,
        _ => return Ok(None),
    };
    let precision = match params {
        None => false,
        // As for a literal's type, so that both read the same precisions.
        Some([CustomTypeParam::Lit(l)]) if super::literal::precision(l).is_some() => true,
        Some(_) => {
            return Err(DatetimeError::Invalid(
                "a datetime type takes one precision, from 0 to 9",
            ))
        }
    };
    if form == Form::Date && (precision || zone != Zone::Unwritten) {
        return Err(DatetimeError::Invalid(
            "DATE takes no precision and no time zone",
        ));
    }
    Ok(Some(Written {
        form,
        precision,
        zone,
    }))
}

/// The type `ty` tests in `<expr> IS [NOT] <ty>`, for `DATE`, `TIME` and `TIMESTAMP`. In the
/// plan, [`Type::TimeType`] and [`Type::TimestampType`] in an `IS` match a value with or without
/// a time zone, as in the reference results. `Err` names a type that has no plan yet.
///
/// An explicit `WITHOUT TIME ZONE` on the tested type is the same as the bare type, so it too
/// matches a value with a time zone: the reference results plan `IS TIME WITHOUT TIME ZONE` as
/// the same test as `IS TIME`. No shared case covers that form yet.
pub(super) fn is_type(ty: &ast::Type) -> Result<Type, DatetimeError> {
    let nyi = |what: &str| Err(DatetimeError::NotYetImplemented(what.to_string()));
    let ast::Type::CustomType(custom) = ty else {
        return nyi("IS <type> for a type other than DATE, TIME or TIMESTAMP");
    };
    let Some(w) = written(&custom.parts)? else {
        return nyi("IS <type> for a type other than DATE, TIME or TIMESTAMP");
    };
    let name = match w.form {
        Form::Date => "DATE",
        Form::Time => "TIME",
        Form::Timestamp => "TIMESTAMP",
    };
    // TODO: the reference results plan `IS TIME | TIMESTAMP WITH TIME ZONE` as a call of its own
    // that nothing defines yet, so no shared case asserts it; once one does, plan it as that case
    // expects.
    if w.zone == Zone::With {
        return nyi(&format!("IS {name} WITH TIME ZONE"));
    }
    // TODO: the reference results ignore a written precision (`IS TIME (3)` tests as `IS TIME`);
    // its meaning is not settled, so it is not planned yet.
    if w.precision {
        return nyi(&format!("IS {name} (<precision>)"));
    }
    Ok(match w.form {
        Form::Date => Type::DateType,
        Form::Time => Type::TimeType,
        Form::Timestamp => Type::TimestampType,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use partiql_ast::ast::Lit;

    fn word(value: &str, case: ast::CaseSensitivity) -> CustomTypePart {
        CustomTypePart::Name(ast::SymbolPrimitive {
            value: value.to_string(),
            case,
        })
    }

    fn custom(parts: Vec<CustomTypePart>) -> ast::Type {
        ast::Type::CustomType(ast::CustomType { parts })
    }

    // A quoted or parameterized word after the name makes no datetime type (the parser builds
    // neither; an AST built by hand can).
    #[test]
    fn a_quoted_or_parameterized_zone_word_is_no_datetime_type() {
        use ast::CaseSensitivity::{CaseInsensitive, CaseSensitive};
        let quoted = vec![
            word("TIME", CaseInsensitive),
            word("WITHOUT", CaseSensitive),
            word("TIME", CaseInsensitive),
            word("ZONE", CaseInsensitive),
        ];
        let parameterized = vec![
            word("TIME", CaseInsensitive),
            CustomTypePart::Parameterized(
                ast::SymbolPrimitive {
                    value: "WITHOUT".to_string(),
                    case: CaseInsensitive,
                },
                vec![],
            ),
        ];
        for parts in [quoted, parameterized] {
            let ty = custom(parts);
            assert!(
                matches!(is_type(&ty), Err(DatetimeError::NotYetImplemented(_))),
                "{ty:?}"
            );
        }
        let plain = custom(vec![
            word("TIME", CaseInsensitive),
            word("WITHOUT", CaseInsensitive),
            word("TIME", CaseInsensitive),
            word("ZONE", CaseInsensitive),
        ]);
        assert_eq!(is_type(&plain), Ok(Type::TimeType));
    }

    // A malformed datetime type: a precision out of range, or DATE with a time zone (the parser
    // builds neither; an AST built by hand can).
    #[test]
    fn a_malformed_datetime_type_is_invalid() {
        use ast::CaseSensitivity::CaseInsensitive;
        let precision_12 = custom(vec![CustomTypePart::Parameterized(
            ast::SymbolPrimitive {
                value: "TIME".to_string(),
                case: CaseInsensitive,
            },
            vec![CustomTypeParam::Lit(Lit::Int64Lit(12))],
        )]);
        assert_eq!(
            is_type(&precision_12),
            Err(DatetimeError::Invalid(
                "a datetime type takes one precision, from 0 to 9"
            ))
        );
        let zoned_date = custom(vec![
            word("DATE", CaseInsensitive),
            word("WITH", CaseInsensitive),
            word("TIME", CaseInsensitive),
            word("ZONE", CaseInsensitive),
        ]);
        assert_eq!(
            is_type(&zoned_date),
            Err(DatetimeError::Invalid(
                "DATE takes no precision and no time zone"
            ))
        );
    }

    // A precision is read as for a literal: any integer literal from 0 to 9, whatever its width
    // (the parser builds an `Int64Lit`; an AST built by hand may hold another).
    #[test]
    fn a_precision_of_any_integer_width_is_a_precision() {
        use ast::CaseSensitivity::CaseInsensitive;
        let time = |l: Lit| {
            custom(vec![CustomTypePart::Parameterized(
                ast::SymbolPrimitive {
                    value: "TIME".to_string(),
                    case: CaseInsensitive,
                },
                vec![CustomTypeParam::Lit(l)],
            )])
        };
        for l in [
            Lit::Int8Lit(3),
            Lit::Int16Lit(3),
            Lit::Int32Lit(3),
            Lit::Int64Lit(3),
        ] {
            let ty = time(l);
            assert_eq!(
                is_type(&ty),
                Err(DatetimeError::NotYetImplemented(
                    "IS TIME (<precision>)".to_string()
                )),
                "{ty:?}"
            );
        }
        assert_eq!(
            is_type(&time(Lit::Int32Lit(12))),
            Err(DatetimeError::Invalid(
                "a datetime type takes one precision, from 0 to 9"
            ))
        );
    }
}
