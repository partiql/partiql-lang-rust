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
//!
//! The walk over a written type ([`check_type`], [`check_type_call`]) also checks its character
//! string lengths ([`super::types::char_length`]), as an invalid type like a qualifier out of
//! order, so that one walk visits every `MAP` key and value and custom type parameter; a length
//! error comes back as [`IntervalError::Invalid`], the invalid-type case.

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

/// A qualifier as written, its precisions included: `DAY(3)`, `SECOND(2, 3)`,
/// `DAY(2) TO SECOND(3)`. A fractional precision without a leading one, which only an AST built
/// by hand has, is printed with SQL's default leading precision, 2, as the pretty printer does.
fn qualifier_text(q: &ast::IntervalQualifier) -> String {
    let field = |f: ast::DatetimeField, p: Option<u32>, fp: Option<u32>| match (p, fp) {
        (None, None) => field_name(f).to_string(),
        (Some(p), None) => format!("{}({p})", field_name(f)),
        (p, Some(fp)) => format!("{}({}, {fp})", field_name(f), p.unwrap_or(2)),
    };
    match q {
        ast::IntervalQualifier::Single {
            field: f,
            precision,
            fractional_precision,
        } => field(*f, *precision, *fractional_precision),
        ast::IntervalQualifier::Range {
            start,
            start_precision,
            end,
            end_fractional_precision,
        } => {
            let end = match end_fractional_precision {
                Some(fp) => format!("{}({fp})", field_name(*end)),
                None => field_name(*end).to_string(),
            };
            format!("{} TO {end}", field(*start, *start_precision, None))
        }
        #[allow(unreachable_patterns)]
        _ => "this interval qualifier".to_string(),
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
            if s_ym != e_ym {
                Err(IntervalError::Invalid(format!(
                    "interval qualifier {} mixes year-month and day-time fields",
                    qualifier_text(q)
                )))
            } else if s >= e {
                Err(IntervalError::Invalid(format!(
                    "interval qualifier {}: the start field must be more significant than the end field",
                    qualifier_text(q)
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

/// Checks the interval qualifiers and character string lengths in a written type, a `MAP`'s key
/// and value types and a custom type's type parameters included; the error of the first one not
/// accepted, in written order.
pub(super) fn check_type(t: &ast::Type) -> Result<(), IntervalError> {
    check(vec![Node::Type(t)], Qualifiers::Checked)
}

/// Checks the interval qualifiers and character string lengths in the arguments of a type
/// written as a call (`foo(INT, INTERVAL YEAR TO DAY)`): its type arguments, positional or named,
/// and those of a call among its arguments (`foo(bar(INTERVAL YEAR TO DAY))`); the error of the
/// first one not accepted, in written order.
pub(super) fn check_type_call(c: &ast::Call) -> Result<(), IntervalError> {
    check(args(c).collect(), Qualifiers::Checked)
}

/// Why a call is invalid, if a character string length in its own type arguments is, interval
/// qualifiers aside: e.g. `CAN_CAST(x AS VARCHAR(0))` or `f(t: CHAR(1.5))`. Calls among its
/// arguments are not looked into: each reports its own when it is planned.
pub(super) fn invalid_char_length_in_call(c: &ast::Call) -> Option<String> {
    let own = c.args.iter().filter_map(|a| match &a.node {
        ast::CallArg::PositionalType(t) => Some(Node::Type(t)),
        ast::CallArg::NamedType(n) => Some(Node::Type(&n.ty)),
        _ => None,
    });
    invalid(check(own.collect(), Qualifiers::Skipped))
}

/// Why a written type is invalid, if one of its interval qualifiers or character string lengths
/// is (see [`check_type`]);
/// the planners report this as an invalid type. A qualifier this planner does not know is not
/// an invalid one, and is left to the caller's own handling of the type.
pub(super) fn invalid_in_type(t: &ast::Type) -> Option<String> {
    invalid(check_type(t))
}

/// Why a type written as a call is invalid, if an interval qualifier or a character string
/// length in its arguments is (see
/// [`check_type_call`] and [`invalid_in_type`]).
pub(super) fn invalid_in_type_call(c: &ast::Call) -> Option<String> {
    invalid(check_type_call(c))
}

fn invalid(r: Result<(), IntervalError>) -> Option<String> {
    match r {
        Err(IntervalError::Invalid(why)) => Some(why),
        _ => None,
    }
}

/// Whether a walk checks interval qualifiers as well as character string lengths.
#[derive(Clone, Copy, PartialEq)]
enum Qualifiers {
    Checked,
    Skipped,
}

/// A node the check visits: a type, or a call written where a type is.
enum Node<'a> {
    Type(&'a ast::Type),
    Call(&'a ast::Call),
}

/// The type arguments of a call, and the calls among its arguments, in written order.
fn args(c: &ast::Call) -> impl DoubleEndedIterator<Item = Node<'_>> {
    c.args.iter().filter_map(|a| match &a.node {
        ast::CallArg::PositionalType(t) => Some(Node::Type(t)),
        ast::CallArg::NamedType(n) => Some(Node::Type(&n.ty)),
        ast::CallArg::Positional(e) | ast::CallArg::Named(ast::CallArgNamed { value: e, .. }) => {
            match &**e {
                ast::Expr::Call(c) => Some(Node::Call(&c.node)),
                _ => None,
            }
        }
        _ => None,
    })
}

/// Checks the character string lengths under `first` (in order), and the interval qualifiers
/// too when `qualifiers` is [`Qualifiers::Checked`]. The walk keeps its own stack rather than recursing, as types and
/// calls nest as deep as the text does.
fn check(first: Vec<Node<'_>>, qualifiers: Qualifiers) -> Result<(), IntervalError> {
    let length = |n: &ast::CharLength| {
        super::types::char_length(n)
            .map(|_| ())
            .map_err(IntervalError::Invalid)
    };
    // The stack's top is the next node in written order.
    let mut pending: Vec<Node<'_>> = first.into_iter().rev().collect();
    while let Some(node) = pending.pop() {
        match node {
            Node::Type(ast::Type::IntervalType(q)) if qualifiers == Qualifiers::Checked => {
                check_qualifier(q)?
            }
            Node::Type(
                ast::Type::CharacterType(Some(n)) | ast::Type::CharacterVaryingType(Some(n)),
            ) => length(n)?,
            // Pushed in reverse, so that the key is checked before the value.
            Node::Type(ast::Type::MapType(k, v)) => pending.extend([Node::Type(v), Node::Type(k)]),
            Node::Type(ast::Type::CustomType(c)) => {
                let params: Vec<Node<'_>> = c
                    .parts
                    .iter()
                    .flat_map(|p| match p {
                        ast::CustomTypePart::Parameterized(_, ps) => ps.as_slice(),
                        _ => &[],
                    })
                    .filter_map(|p| match p {
                        ast::CustomTypeParam::Type(t) => Some(Node::Type(t)),
                        _ => None,
                    })
                    .collect();
                pending.extend(params.into_iter().rev());
            }
            Node::Type(_) => {}
            Node::Call(c) => pending.extend(args(c).rev()),
        }
    }
    Ok(())
}

/// Checks an interval literal: its qualifier (10.1 SR 2), then its string against the
/// qualifier (5.3 SR 42). `text` is the literal's string value (a written `''` is one `'`).
pub(super) fn check_literal(text: &str, q: &ast::IntervalQualifier) -> Result<(), IntervalError> {
    use ast::DatetimeField as F;
    let fields = fields(q)?;
    let mismatch = || {
        // As written: clipped, with `'` doubled.
        let quoted = format!("'{}'", crate::typer::clip(text).replace('\'', "''"));
        let qualifier = qualifier_text(q);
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

    #[test]
    fn custom_type_parameters_are_checked_in_written_order() {
        let interval = |start, end| ast::Type::IntervalType(range(start, end));
        let custom = |params: Vec<ast::Type>| {
            ast::Type::CustomType(ast::CustomType {
                parts: vec![ast::CustomTypePart::Parameterized(
                    ast::SymbolPrimitive {
                        value: "foo".to_string(),
                        case: ast::CaseSensitivity::CaseInsensitive,
                    },
                    params.into_iter().map(ast::CustomTypeParam::Type).collect(),
                )],
            })
        };
        let message = |t: &ast::Type| match check_type(t) {
            Err(IntervalError::Invalid(why)) => why,
            other => panic!("{other:?}"),
        };
        let t = custom(vec![
            ast::Type::Integer4Type,
            interval(F::Month, F::Year),
            interval(F::Year, F::Day),
        ]);
        assert!(message(&t).contains("MONTH TO YEAR"), "{}", message(&t));
        let ok = custom(vec![ast::Type::Integer4Type, interval(F::Year, F::Month)]);
        assert!(check_type(&ok).is_ok());
    }

    #[test]
    fn qualifier_text_is_as_written() {
        let q = ast::IntervalQualifier::Single {
            field: F::Second,
            precision: None,
            fractional_precision: Some(3),
        };
        assert_eq!(qualifier_text(&q), "SECOND(2, 3)");
        let q = ast::IntervalQualifier::Range {
            start: F::Day,
            start_precision: Some(3),
            end: F::Second,
            end_fractional_precision: Some(4),
        };
        assert_eq!(qualifier_text(&q), "DAY(3) TO SECOND(4)");
    }
}
