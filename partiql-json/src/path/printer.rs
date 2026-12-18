//! PLK's S-expression form of a path (`JsonPathPrinter.kt`), such as `(lax (filter $ (== @ (integer 1))))`.
//! Each node prints as its kind followed by its parts, so the grouping the parser chose is explicit. The reader
//! tests compare this form with PLK's.
//!
//! The printer recurses once per IR level. A compiled path is at most [`MAX_DEPTH`](super::MAX_DEPTH) levels deep,
//! and a test prints one that deep on a 256 KB thread.

use std::fmt::Write;

use partiql_json_item::{JsonDecimal, JsonKind, JsonScalar};

use super::ir::*;

pub(crate) fn print(path: &JsonPath) -> String {
    let mut p = Printer {
        path,
        out: String::new(),
    };
    p.out.push_str(match path.mode {
        PathMode::Strict => "(strict ",
        PathMode::Lax => "(lax ",
    });
    p.expr(&path.root);
    p.out.push(')');
    p.out
}

struct Printer<'a> {
    path: &'a JsonPath,
    out: String,
}

impl Printer<'_> {
    fn expr(&mut self, e: &PathExpr) {
        match e {
            PathExpr::Context => self.out.push('$'),
            PathExpr::Current => self.out.push('@'),
            PathExpr::Last => self.out.push_str("last"),
            PathExpr::Variable(v) => self.variable(*v),
            PathExpr::Literal(r) => self.literal(*r),
            PathExpr::Member { base, key } => {
                self.out.push_str("(member ");
                self.expr(base);
                self.out.push(' ');
                quoted(&mut self.out, key);
                self.out.push(')');
            }
            PathExpr::WildcardMember { base } => {
                self.out.push_str("(member ");
                self.expr(base);
                self.out.push_str(" *)");
            }
            PathExpr::WildcardElements { base } => {
                self.out.push_str("(elements ");
                self.expr(base);
                self.out.push_str(" *)");
            }
            PathExpr::Elements { base, subscripts } => {
                self.out.push_str("(elements ");
                self.expr(base);
                for s in subscripts.iter() {
                    self.out.push(' ');
                    match &s.to {
                        None => self.expr(&s.from),
                        Some(to) => {
                            self.out.push_str("(to ");
                            self.expr(&s.from);
                            self.out.push(' ');
                            self.expr(to);
                            self.out.push(')');
                        }
                    }
                }
                self.out.push(')');
            }
            PathExpr::Filter { base, predicate } => {
                self.out.push_str("(filter ");
                self.expr(base);
                self.out.push(' ');
                self.predicate(predicate);
                self.out.push(')');
            }
            PathExpr::Method { base, method } => {
                self.out.push_str("(method ");
                self.expr(base);
                self.out.push(' ');
                self.method(*method);
                self.out.push(')');
            }
            PathExpr::Unary { op, operand } => {
                self.out.push_str(match op {
                    UnaryOp::Plus => "(+ ",
                    UnaryOp::Minus => "(- ",
                });
                self.expr(operand);
                self.out.push(')');
            }
            PathExpr::Binary { op, left, right } => {
                self.out.push('(');
                self.out.push_str(match op {
                    BinaryOp::Add => "+",
                    BinaryOp::Subtract => "-",
                    BinaryOp::Multiply => "*",
                    BinaryOp::Divide => "/",
                    BinaryOp::Modulo => "%",
                });
                self.out.push(' ');
                self.expr(left);
                self.out.push(' ');
                self.expr(right);
                self.out.push(')');
            }
        }
    }

    fn predicate(&mut self, p: &PathPredicate) {
        match p {
            PathPredicate::Exists(e) => {
                self.out.push_str("(exists ");
                self.expr(e);
                self.out.push(')');
            }
            PathPredicate::Comparison { op, left, right } => {
                self.out.push('(');
                self.out.push_str(match op {
                    CompOp::Eq => "==",
                    CompOp::Ne => "!=",
                    CompOp::Lt => "<",
                    CompOp::Gt => ">",
                    CompOp::Le => "<=",
                    CompOp::Ge => ">=",
                });
                self.out.push(' ');
                self.expr(left);
                self.out.push(' ');
                self.expr(right);
                self.out.push(')');
            }
            PathPredicate::StartsWith { whole, initial } => {
                self.out.push_str("(starts_with ");
                self.expr(whole);
                self.out.push(' ');
                match initial {
                    StartsWithInitial::Text(t) => quoted(&mut self.out, t),
                    StartsWithInitial::Variable(v) => self.variable(*v),
                }
                self.out.push(')');
            }
            PathPredicate::IsUnknown(p) => {
                self.out.push_str("(is_unknown ");
                self.predicate(p);
                self.out.push(')');
            }
            PathPredicate::Not(p) => {
                self.out.push_str("(! ");
                self.predicate(p);
                self.out.push(')');
            }
            PathPredicate::And(l, r) => {
                self.out.push_str("(&& ");
                self.predicate(l);
                self.out.push(' ');
                self.predicate(r);
                self.out.push(')');
            }
            PathPredicate::Or(l, r) => {
                self.out.push_str("(|| ");
                self.predicate(l);
                self.out.push(' ');
                self.predicate(r);
                self.out.push(')');
            }
        }
    }

    fn variable(&mut self, v: VarSlot) {
        self.out.push('$');
        self.out.push_str(self.path.variable(v).unwrap_or("?"));
    }

    fn method(&mut self, m: ItemMethod) {
        let name = match m {
            ItemMethod::Type => "type",
            ItemMethod::Size => "size",
            ItemMethod::Double => "double",
            ItemMethod::Ceiling => "ceiling",
            ItemMethod::Floor => "floor",
            ItemMethod::Abs => "abs",
            ItemMethod::KeyValue => "keyvalue",
            ItemMethod::BigInt => "bigint",
            ItemMethod::Boolean => "boolean",
            ItemMethod::Date => "date",
            ItemMethod::Integer => "integer",
            ItemMethod::Number => "number",
            ItemMethod::String => "string",
            ItemMethod::Decimal { precision, scale } => {
                self.out.push_str("decimal(");
                if let Some(p) = precision {
                    let _ = write!(self.out, "{p}");
                }
                if let Some(s) = scale {
                    let _ = write!(self.out, ",{s}");
                }
                self.out.push(')');
                return;
            }
            ItemMethod::DatetimeWithPrecision { kind, precision } => {
                self.out.push_str(match kind {
                    DatetimeKind::Time => "time(",
                    DatetimeKind::TimeTz => "time_tz(",
                    DatetimeKind::Timestamp => "timestamp(",
                    DatetimeKind::TimestampTz => "timestamp_tz(",
                });
                if let Some(p) = precision {
                    let _ = write!(self.out, "{p}");
                }
                self.out.push(')');
                return;
            }
        };
        self.out.push_str(name);
    }

    /// A literal prints as its type and value, such as `(decimal(2, 1) 1.5)` or `(string "a")`.
    fn literal(&mut self, r: LiteralRef) {
        let Some(item) = self.path.literal(r) else {
            self.out.push('?');
            return;
        };
        if item.kind() == JsonKind::Null {
            self.out.push_str("null");
            return;
        }
        let out = &mut self.out;
        match item.scalar() {
            Some(JsonScalar::String(s)) => {
                out.push_str("(string ");
                quoted(out, s);
            }
            Some(JsonScalar::Bool(b)) => {
                let _ = write!(out, "(bool {b}");
            }
            Some(JsonScalar::Int(i)) => {
                let _ = write!(out, "(integer {i}");
            }
            Some(JsonScalar::BigInt(i)) => {
                let _ = write!(out, "(bigint {i}");
            }
            Some(JsonScalar::Double(d)) => {
                out.push_str("(double ");
                java_double(out, d);
            }
            Some(JsonScalar::Decimal(d)) => decimal(out, d),
            _ => out.push_str("(?"),
        }
        out.push(')');
    }
}

/// `(decimal(p, s) plain)`, as PLK prints `PType.toString()` and `BigDecimal.toPlainString()`.
fn decimal(out: &mut String, d: JsonDecimal<'_>) {
    let (negative, digits, scale, precision) = match d {
        JsonDecimal::Small {
            mantissa,
            scale,
            precision,
            ..
        } => (
            mantissa < 0,
            mantissa.unsigned_abs().to_string(),
            scale,
            precision,
        ),
        JsonDecimal::Exact {
            negative,
            digits,
            scale,
            precision,
            ..
        } => (negative, digits.to_string(), scale, precision),
        _ => (false, String::from("?"), 0, 0),
    };
    let _ = write!(out, "(decimal({precision}, {scale}) ");
    if negative {
        out.push('-');
    }
    let scale = usize::from(scale);
    if scale == 0 {
        out.push_str(&digits);
    } else if let Some(int_len) = digits.len().checked_sub(scale).filter(|&n| n > 0) {
        out.push_str(digits.get(..int_len).unwrap_or_default());
        out.push('.');
        out.push_str(digits.get(int_len..).unwrap_or_default());
    } else {
        out.push_str("0.");
        for _ in digits.len()..scale {
            out.push('0');
        }
        out.push_str(&digits);
    }
}

/// Java's `Double.toString`, which PLK's printer uses: plain from 10^-3 up to 10^7, with at least one digit after
/// the point, and otherwise `d.dddE±n`. The digits are the shortest that read back as the same double.
pub(crate) fn java_double(out: &mut String, d: f64) {
    if d.is_nan() {
        out.push_str("NaN");
        return;
    }
    if d.is_infinite() {
        out.push_str(if d < 0.0 { "-Infinity" } else { "Infinity" });
        return;
    }
    if d == 0.0 {
        out.push_str(if d.is_sign_negative() { "-0.0" } else { "0.0" });
        return;
    }
    if d < 0.0 {
        out.push('-');
    }
    let a = d.abs();
    let plain = (1e-3..1e7).contains(&a);
    // `{:e}` gives the shortest digits, as `d.ddde<exp>`. In the `d.dddE±n` form Java prints at least two digits,
    // and when the shortest has one it takes the two-digit decimal closest to the exact value, as `{:.1e}`
    // rounds: `1e23` is `1.0E23` and `5e-324` is `4.9E-324` (JDK 19 and later, JDK-4511638).
    let mut sci = format!("{a:e}");
    if !plain && !sci.contains('.') {
        sci = format!("{a:.1e}");
    }
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    if plain {
        if exp >= 0 {
            let int_len = usize::try_from(exp).unwrap_or(0).saturating_add(1);
            if digits.len() <= int_len {
                out.push_str(&digits);
                for _ in digits.len()..int_len {
                    out.push('0');
                }
                out.push_str(".0");
            } else {
                out.push_str(digits.get(..int_len).unwrap_or_default());
                out.push('.');
                out.push_str(digits.get(int_len..).unwrap_or_default());
            }
        } else {
            out.push_str("0.");
            for _ in 1..exp.unsigned_abs() {
                out.push('0');
            }
            out.push_str(&digits);
        }
    } else {
        out.push_str(digits.get(..1).unwrap_or_default());
        out.push('.');
        let rest = digits.get(1..).unwrap_or_default();
        out.push_str(if rest.is_empty() { "0" } else { rest });
        let _ = write!(out, "E{exp}");
    }
}

/// A key or string in double quotes, with `"` and `\` escaped and control and line separator characters as
/// `\uxxxx`.
fn quoted(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\0'..='\u{1F}' | '\u{7F}'..='\u{9F}' | '\u{2028}' | '\u{2029}' => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            _ => out.push(c),
        }
    }
    out.push('"');
}
