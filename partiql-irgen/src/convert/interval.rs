//! The syntax rules of interval qualifiers and interval literals that the parser leaves to
//! planning (SQL:2023):
//! - 10.1 SR 2: in a range `<start field> TO <end field>`, the start field is more significant
//!   than the end field, and both are of one family: `YEAR` and `MONTH`, or `DAY`, `HOUR`,
//!   `MINUTE` and `SECOND`. `YEAR TO DAY`, `MINUTE TO HOUR` and `MONTH TO YEAR` are rejected, as
//!   an [`ProblemCode::InvalidType`](crate::ProblemCode::InvalidType), the planner's code for a
//!   type written wrong (no reference typing result records such a qualifier).
//! - 5.3 SR 42: the string of an interval literal has the fields its qualifier names, in order,
//!   with their separators, after an optional sign: `'[+|-]y-m'` for `YEAR TO MONTH`,
//!   `'[+|-]d h:m:s[.f]'` for `DAY TO SECOND`, `'[+|-]s[.f]'` for `SECOND`, and so on. Each value
//!   is unsigned digits; only a `SECOND` field has a fraction. `INTERVAL '1-2' DAY` and
//!   `INTERVAL 'abc' HOUR` are rejected as an
//!   [`ProblemCode::InternalError`](crate::ProblemCode::InternalError), as the reference typing
//!   results record it (`tpc_h/tpc-h-01`, `interval ':1' day (3)`) and as for datetime literal
//!   text that is no value of its type.
//!
//! A field value too large for its leading precision (`INTERVAL '100' DAY`) or out of its
//! range (`INTERVAL '1 24' DAY TO HOUR`) is of the form and is not checked here: the
//! partiql-tests conformance cases have such literals fail at evaluation. A qualifier of a kind
//! this module does not know (the AST's enums are non-exhaustive) is not implemented.

use partiql_ast::ast;

/// Why a written interval is not accepted.
#[derive(Debug, PartialEq)]
pub(super) enum IntervalError {
    /// A qualifier against 10.1 SR 2: an [`ProblemCode::InvalidType`](crate::ProblemCode::InvalidType).
    Invalid(String),
    /// A literal string against 5.3 SR 42: an
    /// [`ProblemCode::InternalError`](crate::ProblemCode::InternalError).
    Rejected(String),
    /// A qualifier this planner does not know.
    NotImplemented(String),
}

/// A datetime field's position from the most significant (`YEAR`) and whether it is of the
/// year-month family.
fn rank(f: ast::DatetimeField) -> Option<(u8, bool)> {
    use ast::DatetimeField as F;
    Some(match f {
        F::Year => (0, true),
        F::Month => (1, true),
        F::Day => (2, false),
        F::Hour => (3, false),
        F::Minute => (4, false),
        F::Second => (5, false),
        #[allow(unreachable_patterns)]
        _ => return None,
    })
}

fn field_name(f: ast::DatetimeField) -> &'static str {
    use ast::DatetimeField as F;
    match f {
        F::Year => "YEAR",
        F::Month => "MONTH",
        F::Day => "DAY",
        F::Hour => "HOUR",
        F::Minute => "MINUTE",
        F::Second => "SECOND",
        #[allow(unreachable_patterns)]
        _ => "this field",
    }
}

/// The fields a qualifier names, from the most significant (10.1 SR 2).
fn fields(q: &ast::IntervalQualifier) -> Result<Vec<ast::DatetimeField>, IntervalError> {
    use ast::DatetimeField as F;
    const ALL: [F; 6] = [F::Year, F::Month, F::Day, F::Hour, F::Minute, F::Second];
    let unknown = || IntervalError::NotImplemented("this interval qualifier".to_string());
    match q {
        ast::IntervalQualifier::Single { field, .. } => {
            rank(*field).ok_or_else(unknown)?;
            Ok(vec![*field])
        }
        ast::IntervalQualifier::Range { start, end, .. } => {
            let (s, s_ym) = rank(*start).ok_or_else(unknown)?;
            let (e, e_ym) = rank(*end).ok_or_else(unknown)?;
            let range = format!("{} TO {}", field_name(*start), field_name(*end));
            if s_ym != e_ym {
                Err(IntervalError::Invalid(format!(
                    "interval qualifier {range} mixes year-month and day-time fields"
                )))
            } else if s >= e {
                Err(IntervalError::Invalid(format!(
                    "interval qualifier {range}: the start field must be more significant than the end field"
                )))
            } else {
                Ok(ALL[usize::from(s)..=usize::from(e)].to_vec())
            }
        }
        #[allow(unreachable_patterns)]
        _ => Err(unknown()),
    }
}

/// Checks an interval qualifier (10.1 SR 2).
pub(super) fn check_qualifier(q: &ast::IntervalQualifier) -> Result<(), IntervalError> {
    fields(q).map(|_| ())
}

/// Checks the interval qualifiers in a written type, a `MAP`'s key and value types and a custom
/// type's type parameters included; the error of the first one not accepted.
pub(super) fn check_type(t: &ast::Type) -> Result<(), IntervalError> {
    match t {
        ast::Type::IntervalType(q) => check_qualifier(q),
        ast::Type::MapType(k, v) => check_type(k).and_then(|()| check_type(v)),
        ast::Type::CustomType(c) => c.parts.iter().try_for_each(|p| match p {
            ast::CustomTypePart::Parameterized(_, ps) => ps.iter().try_for_each(|p| match p {
                ast::CustomTypeParam::Type(t) => check_type(t),
                _ => Ok(()),
            }),
            _ => Ok(()),
        }),
        _ => Ok(()),
    }
}

/// Checks an interval literal: its qualifier (10.1 SR 2), then its string against the
/// qualifier (5.3 SR 42). `text` is the literal's string value (a written `''` is one `'`).
pub(super) fn check_literal(text: &str, q: &ast::IntervalQualifier) -> Result<(), IntervalError> {
    use ast::DatetimeField as F;
    let fields = fields(q)?;
    let mismatch = || {
        // As written: clipped, with `'` doubled.
        let quoted = format!("'{}'", crate::typer::clip(text).replace('\'', "''"));
        let qualifier = match fields.as_slice() {
            [f] => field_name(*f).to_string(),
            [s, .., e] => format!("{} TO {}", field_name(*s), field_name(*e)),
            [] => String::new(),
        };
        IntervalError::Rejected(format!(
            "interval string {quoted} does not match its qualifier {qualifier}"
        ))
    };
    let rest = text.strip_prefix(['+', '-']).unwrap_or(text).as_bytes();
    let digits = |from: usize| {
        rest[from..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count()
    };
    let mut pos = 0;
    for (i, field) in fields.iter().enumerate() {
        if i > 0 {
            let sep = match field {
                F::Month => b'-',
                F::Hour => b' ',
                _ => b':',
            };
            if rest.get(pos) != Some(&sep) {
                return Err(mismatch());
            }
            pos += 1;
        }
        let n = digits(pos);
        if n == 0 {
            return Err(mismatch());
        }
        pos += n;
        if *field == F::Second && rest.get(pos) == Some(&b'.') {
            pos += 1;
            pos += digits(pos);
        }
    }
    if pos == rest.len() {
        Ok(())
    } else {
        Err(mismatch())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ast::DatetimeField as F;

    fn single(field: F) -> ast::IntervalQualifier {
        ast::IntervalQualifier::Single {
            field,
            precision: None,
            fractional_precision: None,
        }
    }

    fn range(start: F, end: F) -> ast::IntervalQualifier {
        ast::IntervalQualifier::Range {
            start,
            start_precision: None,
            end,
            end_fractional_precision: None,
        }
    }

    #[test]
    fn qualifier_field_order_and_family() {
        let all = [F::Year, F::Month, F::Day, F::Hour, F::Minute, F::Second];
        for (i, s) in all.iter().enumerate() {
            for (j, e) in all.iter().enumerate() {
                let same_family = (i < 2) == (j < 2);
                let ok = check_qualifier(&range(*s, *e)).is_ok();
                assert_eq!(ok, i < j && same_family, "{s:?} TO {e:?}");
            }
            assert!(check_qualifier(&single(*s)).is_ok(), "{s:?}");
        }
        assert_eq!(
            check_qualifier(&range(F::Year, F::Day)),
            Err(IntervalError::Invalid(
                "interval qualifier YEAR TO DAY mixes year-month and day-time fields".to_string()
            ))
        );
        assert_eq!(
            check_qualifier(&range(F::Month, F::Year)),
            Err(IntervalError::Invalid(
                "interval qualifier MONTH TO YEAR: the start field must be more significant than the end field".to_string()
            ))
        );
    }

    #[test]
    fn literal_strings() {
        let ok: &[(&str, ast::IntervalQualifier)] = &[
            ("10", single(F::Year)),
            ("+5", single(F::Year)),
            ("-11", single(F::Month)),
            ("100", single(F::Day)),
            ("0.5", single(F::Second)),
            ("-3.750", single(F::Second)),
            ("10.", single(F::Second)),
            ("1.1234567899", single(F::Second)),
            ("+2-6", range(F::Year, F::Month)),
            ("100-11", range(F::Year, F::Month)),
            ("5 12", range(F::Day, F::Hour)),
            ("1 24", range(F::Day, F::Hour)),
            ("3 8:45", range(F::Day, F::Minute)),
            ("1 2:30:45.123", range(F::Day, F::Second)),
            ("14:25", range(F::Hour, F::Minute)),
            ("-10:15:30.456789", range(F::Hour, F::Second)),
            ("59:59.999999", range(F::Minute, F::Second)),
        ];
        for (text, q) in ok {
            assert_eq!(check_literal(text, q), Ok(()), "{text} {q:?}");
        }
        let bad: &[(&str, ast::IntervalQualifier)] = &[
            ("1-2", single(F::Day)),
            ("abc", single(F::Hour)),
            ("", single(F::Hour)),
            ("+", single(F::Hour)),
            ("+-1", single(F::Hour)),
            (" 1", single(F::Hour)),
            ("1 ", single(F::Hour)),
            ("1.5", single(F::Minute)),
            ("1:30", single(F::Hour)),
            ("1", range(F::Year, F::Month)),
            ("1-", range(F::Year, F::Month)),
            ("1-2-3", range(F::Year, F::Month)),
            ("1:2", range(F::Day, F::Hour)),
            ("1  2", range(F::Day, F::Hour)),
            ("1 2:3", range(F::Day, F::Second)),
            ("1:2.5", range(F::Hour, F::Minute)),
            (".5", single(F::Second)),
            ("1.2.3", single(F::Second)),
            ("\u{0661}", single(F::Day)),
        ];
        for (text, q) in bad {
            assert!(
                matches!(check_literal(text, q), Err(IntervalError::Rejected(_))),
                "{text:?} {q:?}"
            );
        }
        assert_eq!(
            check_literal("1-2", &single(F::Day)),
            Err(IntervalError::Rejected(
                "interval string '1-2' does not match its qualifier DAY".to_string()
            ))
        );
        // The qualifier is checked first.
        assert!(matches!(
            check_literal("1", &range(F::Month, F::Year)),
            Err(IntervalError::Invalid(_))
        ));
        // The text as written: `'` doubled, and clipped.
        assert_eq!(
            check_literal("it's", &single(F::Day)),
            Err(IntervalError::Rejected(
                "interval string 'it''s' does not match its qualifier DAY".to_string()
            ))
        );
        let long = "x".repeat(100_000);
        let Err(IntervalError::Rejected(m)) = check_literal(&long, &single(F::Day)) else {
            panic!("not rejected")
        };
        assert!(m.len() < 1_000, "{}", m.len());
    }
}
