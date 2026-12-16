//! Conversion of operators, predicates, function calls and their special forms.
//!
//! Operators and special forms become calls of builtin routines under their hidden names, as
//! in the reference typing results:
//! - `+ - * /` are `plus`, `minus`, `times`, `divide`; `%` is the routine `mod`, looked up by
//!   name; `||` is `concat` and `&` is `bitwise_and`; unary `+` and `-` are `pos` and `neg`;
//! - `= < <= > >=` are `eq`, `lt`, `lte`, `gt`, `gte`, and `a <> b` is `NOT (a = b)`; `AND`,
//!   `OR` and `NOT` are `and`, `or` and `not`;
//! - `x LIKE p [ESCAPE e]` is `like` (`like_escape`), `x BETWEEN a AND b` is `between`,
//!   `x IN c` is `in_collection` (`sql_in_collection` over a SELECT list);
//! - `x IS NULL`, `IS MISSING`, `IS TRUE`, `IS FALSE`, `IS UNKNOWN` and `IS <type>` are
//!   `is_null`, `is_missing`, `is_true`, `is_false`, `is_unknown` and `is_<type>`, a length,
//!   precision or scale written in the type passed first;
//! - `TRIM`, `POSITION`, `EXTRACT`, `DATE_ADD`, `DATE_DIFF` and `COLL_<agg>` are routines named
//!   by their form (`trim_leading_chars`, `extract_year`, `date_add_day`, `coll_sum_distinct`,
//!   ...); `SUBSTRING(x FROM s [FOR l])` is the routine `substring(x, s [, l])` and
//!   `SUBSTRING(x FOR l)` is `substring(x, 1, l)`;
//! - `CURRENT_USER` and `CURRENT_DATE` are `current_user()` and `current_date()`.
//!
//! `TRIM(<spec> FROM x)` without characters, `SUBSTRING(x FOR l)` and `IS TIME(p)` or
//! `IS TIMESTAMP(p)` follow the reference's planner source: no typing record has these forms
//! yet.
//!
//! `CAST`, `CASE`, `COALESCE` and `NULLIF` have their own plan nodes. Any other call is a call
//! of the routine its name names.

use partiql_ast::ast;

use super::{int_lit, is_regular, is_sql_select, part, types, Converter, Position};
use crate::internal::{builtin, not, Callee, CollKind, LitType, Rex};
use crate::problems::{Problem, ProblemCode};
use partiql_value::Value;

impl Converter<'_> {
    /// A binary operator.
    pub(super) fn bin_op(&mut self, b: &ast::BinOp) -> Rex {
        use ast::BinOpKind as K;
        let name = match b.kind {
            K::Add => "plus",
            K::Sub => "minus",
            K::Mul => "times",
            K::Div => "divide",
            K::Concat => "concat",
            K::Ampersand => "bitwise_and",
            K::Eq => "eq",
            K::Gt => "gt",
            K::Gte => "gte",
            K::Lt => "lt",
            K::Lte => "lte",
            K::And => "and",
            K::Or => "or",
            K::Mod => {
                let args = vec![self.expr(&b.lhs), self.expr(&b.rhs)];
                return Rex::Call(
                    Callee::Named(partiql_catalog::typed::Identifier::delimited("mod")),
                    args,
                );
            }
            K::Ne => {
                // `NOT (a = b)`: the operands are a level deeper.
                let eq = self.nested(1, |c| {
                    let args = c.operands(b);
                    builtin("eq", args)
                });
                return negate(eq);
            }
            K::Is => return self.is(&b.lhs, &b.rhs),
            K::Exp => return self.not_implemented("the ^ operator"),
            #[allow(unreachable_patterns)]
            _ => return self.not_implemented("this operator"),
        };
        let args = self.operands(b);
        builtin(name, args)
    }

    /// The operands of a binary operator. Of a comparison of an array constructor `[..]` with a
    /// SELECT list or `SELECT *` (either way round), the query is coerced to a row value
    /// ([`Rex::RowSubquery`]), as in the reference typing results; every other query used as an
    /// operand is coerced to a scalar.
    fn operands(&mut self, b: &ast::BinOp) -> Vec<Rex> {
        use ast::BinOpKind as K;
        let compares = matches!(b.kind, K::Eq | K::Ne | K::Lt | K::Lte | K::Gt | K::Gte);
        let (lhs, rhs) = (self.expr(&b.lhs), self.expr(&b.rhs));
        if !compares {
            return vec![lhs, rhs];
        }
        let row = |e: &ast::Expr, r: Rex| match r {
            Rex::Subquery(rel) if is_sql_select_expr(e) => Rex::RowSubquery(rel),
            r => r,
        };
        if is_array_constructor(&b.lhs) {
            vec![lhs, row(&b.rhs, rhs)]
        } else if is_array_constructor(&b.rhs) {
            vec![row(&b.lhs, lhs), rhs]
        } else {
            vec![lhs, rhs]
        }
    }

    /// A unary operator. A minus sign before a numeric literal is part of the literal, as the
    /// reference typing results read it (`-5` is the literal `-5`, not `neg(5)`).
    pub(super) fn uni_op(&mut self, u: &ast::UniOp) -> Rex {
        if u.kind == ast::UniOpKind::Neg {
            if let ast::Expr::Lit(l) = &*u.expr {
                if let Some(negated) = negate_literal(&l.node) {
                    return self.lit(&negated);
                }
            }
        }
        let name = match u.kind {
            ast::UniOpKind::Pos => "pos",
            ast::UniOpKind::Neg => "neg",
            ast::UniOpKind::Not => "not",
            #[allow(unreachable_patterns)]
            _ => return self.not_implemented("this operator"),
        };
        let arg = self.expr(&u.expr);
        builtin(name, vec![arg])
    }

    pub(super) fn like(&mut self, l: &ast::Like) -> Rex {
        let mut args = vec![self.expr(&l.value), self.expr(&l.pattern)];
        match &l.escape {
            None => builtin("like", args),
            Some(e) => {
                args.push(self.expr(e));
                builtin("like_escape", args)
            }
        }
    }

    pub(super) fn overlaps(&mut self, o: &ast::Overlaps) -> Rex {
        let args = vec![self.expr(&o.lhs), self.expr(&o.rhs)];
        builtin("overlaps", args)
    }

    pub(super) fn between(&mut self, b: &ast::Between) -> Rex {
        let args = vec![self.expr(&b.value), self.expr(&b.from), self.expr(&b.to)];
        builtin("between", args)
    }

    /// `x IN c`: the collection is not coerced to a scalar; over a SELECT list (a bag of
    /// structs) the routine compares the structs' values.
    pub(super) fn in_(&mut self, i: &ast::In) -> Rex {
        let lhs = self.expr(&i.lhs);
        match &*i.rhs {
            ast::Expr::Query(q) if matches!(q.node.set.node, ast::QuerySet::BagOp(_)) => {
                self.not_implemented("IN with a set operation")
            }
            ast::Expr::Query(q) => {
                let sql_select = is_sql_select(&q.node);
                let rhs = self.nested(1, |c| c.query(&q.node, Position::From));
                let name = if sql_select {
                    "sql_in_collection"
                } else {
                    "in_collection"
                };
                builtin(name, vec![lhs, rhs])
            }
            rhs => {
                let rhs = self.expr(rhs);
                builtin("in_collection", vec![lhs, rhs])
            }
        }
    }

    /// `value IS <rhs>`, as the parser writes it: `NULL`, `MISSING`, `TRUE`, `FALSE` or a type.
    fn is(&mut self, value: &ast::Expr, rhs: &ast::Expr) -> Rex {
        let name = match rhs {
            ast::Expr::Lit(l) => match l.node {
                ast::Lit::Null => "is_null",
                ast::Lit::Missing => "is_missing",
                ast::Lit::BoolLit(true) => "is_true",
                ast::Lit::BoolLit(false) => "is_false",
                _ => return self.not_implemented("this IS predicate"),
            },
            ast::Expr::VarRef(v)
                if is_regular(&v.node.name)
                    && v.node.name.value.eq_ignore_ascii_case("UNKNOWN") =>
            {
                "is_unknown"
            }
            ast::Expr::VarRef(v) if is_regular(&v.node.name) => {
                return self.is_type(value, &v.node.name.value, &[]);
            }
            ast::Expr::Call(c) if is_regular(&c.node.func_name) => {
                // A type argument (`foo(INT, INTERVAL YEAR TO DAY)`) may hold an interval
                // qualifier: an invalid one is reported with the operand planned.
                if let Some(why) = super::interval::invalid_in_type_call(&c.node) {
                    return self.invalid_type(why, value);
                }
                let mut params = Vec::with_capacity(c.node.args.len());
                for a in &c.node.args {
                    match &a.node {
                        ast::CallArg::Positional(p) => match &**p {
                            ast::Expr::Lit(l) => match int_lit(&l.node) {
                                Some(n) => params.push(Some(n)),
                                None => return self.not_implemented("this IS predicate"),
                            },
                            _ => return self.not_implemented("this IS predicate"),
                        },
                        _ => return self.not_implemented("this IS predicate"),
                    }
                }
                return self.is_type(value, &c.node.func_name.value, &params);
            }
            _ => return self.not_implemented("this IS predicate"),
        };
        let arg = self.expr(value);
        builtin(name, vec![arg])
    }

    /// `value IS [NOT] <type>` written with the type as a type.
    pub(super) fn is_type_node(&mut self, t: &ast::IsType) -> Rex {
        use ast::Type as T;
        let (name, params): (&str, Vec<Option<i64>>) = match &t.ty {
            // An invalid length is reported with the operand planned, as for an invalid
            // `TIME(p)` below.
            T::CharacterType(n) => match char_test_params(n) {
                Ok(params) => ("CHAR", params),
                Err(why) => return self.invalid_type(why, &t.value),
            },
            T::CharacterVaryingType(n) => match char_test_params(n) {
                Ok(params) => ("VARCHAR", params),
                Err(why) => return self.invalid_type(why, &t.value),
            },
            T::BooleanType => ("BOOLEAN", vec![]),
            T::Integer2Type => ("SMALLINT", vec![]),
            T::Integer4Type => ("INTEGER", vec![]),
            T::Integer8Type => ("BIGINT", vec![]),
            T::DecimalType => ("DECIMAL", vec![]),
            T::NumericType => ("NUMERIC", vec![]),
            T::RealType => ("REAL", vec![]),
            T::DoublePrecisionType => ("DOUBLE PRECISION", vec![]),
            T::TimestampType => ("TIMESTAMP", vec![]),
            T::ZonedTimestampType => ("TIMESTAMP WITH TIME ZONE", vec![]),
            T::StringType => ("STRING", vec![]),
            T::SymbolType => ("SYMBOL", vec![]),
            T::BlobType => ("BLOB", vec![]),
            T::ClobType => ("CLOB", vec![]),
            T::DateType => ("DATE", vec![]),
            T::TimeType => ("TIME", vec![]),
            T::StructType => ("STRUCT", vec![]),
            T::TupleType => ("TUPLE", vec![]),
            T::ListType => ("LIST", vec![]),
            T::BagType => ("BAG", vec![]),
            T::CustomType(c) => {
                // A type parameter may hold an interval qualifier, checked first, as for an
                // interval or `MAP` type below.
                if let Some(why) = super::interval::invalid_in_type(&t.ty) {
                    return self.invalid_type(why, &t.value);
                }
                // `TIME(p)` and `TIMESTAMP(p)`, with no time zone clause or `WITHOUT TIME ZONE`:
                // the reference tests the type without its precision, whatever it is. A
                // precision out of range or not an integer is rejected here as in a `CAST`
                // target, which is this planner's own choice; only an AST built by hand has
                // one, since the parser rejects them. The operand is still planned, so that its
                // own problems are reported.
                let parts = match c.parts.split_first() {
                    Some((ast::CustomTypePart::Parameterized(n, ps), rest))
                        if is_regular(n)
                            && (n.value.eq_ignore_ascii_case("TIME")
                                || n.value.eq_ignore_ascii_case("TIMESTAMP")) =>
                    {
                        match ps.as_slice() {
                            [ast::CustomTypeParam::Lit(l)] => match types::time_precision(l) {
                                Ok(_) => {}
                                Err(types::TypeError::Invalid(why)) => {
                                    self.report(Problem::new(ProblemCode::InvalidType, why));
                                    return Rex::Failed(Box::new(self.expr(&t.value)));
                                }
                                // As for a `CAST` target; the shared check reports only invalid
                                // precisions today.
                                Err(types::TypeError::NotImplemented(why)) => {
                                    self.not_implemented(&format!("IS {why}"));
                                    return Rex::Failed(Box::new(self.expr(&t.value)));
                                }
                            },
                            // A type, not a literal (`TIME(INT)`), or more than one.
                            _ => {
                                self.not_implemented("this IS predicate");
                                return Rex::Failed(Box::new(self.expr(&t.value)));
                            }
                        }
                        std::iter::once(ast::CustomTypePart::Name(n.clone()))
                            .chain(rest.iter().cloned())
                            .collect()
                    }
                    _ => c.parts.clone(),
                };
                let words: Option<Vec<&str>> = parts
                    .iter()
                    .map(|p| match p {
                        ast::CustomTypePart::Name(n) if is_regular(n) => Some(n.value.as_str()),
                        _ => None,
                    })
                    .collect();
                match words.map(|w| w.join(" ").to_ascii_uppercase()) {
                    Some(w) => {
                        let rex = self.is_type(&t.value, &w, &[]);
                        return if t.not { negate(rex) } else { rex };
                    }
                    None => return self.not_implemented("this IS predicate"),
                }
            }
            T::IntervalType(_) | T::MapType(..) => {
                // Not handled yet, once their interval qualifiers are checked. An invalid one is
                // reported with the operand planned, so that its own problems are reported too,
                // as for an invalid `TIME(p)` above.
                if let Some(why) = super::interval::invalid_in_type(&t.ty) {
                    return self.invalid_type(why, &t.value);
                }
                return self.not_implemented("this IS predicate");
            }
            _ => return self.not_implemented("this IS predicate"),
        };
        let rex = self.is_type(&t.value, name, &params);
        if t.not {
            negate(rex)
        } else {
            rex
        }
    }

    /// A type test whose type is invalid (`why`): reported as `INVALID_TYPE`, with the operand
    /// still planned so that its own problems are reported too.
    fn invalid_type(&mut self, why: String, value: &ast::Expr) -> Rex {
        self.report(Problem::new(ProblemCode::InvalidType, why));
        Rex::Failed(Box::new(self.expr(value)))
    }

    /// `value IS <name>(<params>)`: the routine `is_<type>`, the type's parameters first. The
    /// routine names are the reference typing results' own; some have no builtin
    /// (`is_varchar`, `is_real`, `is_symbol`, `is_sexp`, `is_timeWithTz`,
    /// `is_timestampWithTz`), so those tests report `FUNCTION_NOT_FOUND`, as there.
    fn is_type(&mut self, value: &ast::Expr, name: &str, params: &[Option<i64>]) -> Rex {
        let upper = name.to_ascii_uppercase();
        // A routine and how many parameters it takes ahead of the value.
        let (routine, lengths): (&'static str, &[usize]) = match upper.as_str() {
            "CHAR" | "CHARACTER" => ("is_char", &[0, 1]),
            "VARCHAR" | "CHARACTER VARYING" | "CHAR VARYING" => ("is_varchar", &[0, 1]),
            "CLOB" => ("is_clob", &[0]),
            "STRING" => ("is_string", &[0, 1]),
            "SYMBOL" => ("is_symbol", &[0]),
            "BLOB" => ("is_blob", &[0]),
            "NUMERIC" | "DEC" | "DECIMAL" => ("is_decimal", &[0, 1, 2]),
            "BIGINT" | "INT8" | "INTEGER8" => ("is_int64", &[0]),
            "INT4" | "INTEGER4" | "INTEGER" => ("is_int32", &[0]),
            "INT" => ("is_int", &[0]),
            "INT2" | "INTEGER2" | "SMALLINT" => ("is_int16", &[0]),
            "TINYINT" => ("is_int8", &[0]),
            "FLOAT" => ("is_float32", &[0]),
            "REAL" => ("is_real", &[0]),
            "DOUBLE PRECISION" => ("is_float64", &[0]),
            "BOOL" | "BOOLEAN" => ("is_bool", &[0]),
            "DATE" => ("is_date", &[0]),
            "TIME" | "TIME WITHOUT TIME ZONE" => ("is_time", &[0]),
            "TIME WITH TIME ZONE" => ("is_timeWithTz", &[0]),
            "TIMESTAMP" | "TIMESTAMP WITHOUT TIME ZONE" => ("is_timestamp", &[0]),
            "TIMESTAMP WITH TIME ZONE" => ("is_timestampWithTz", &[0]),
            "STRUCT" | "TUPLE" => ("is_struct", &[0]),
            "LIST" => ("is_list", &[0]),
            "BAG" => ("is_bag", &[0]),
            "SEXP" => ("is_sexp", &[0]),
            _ => return self.not_implemented(&format!("IS {}", crate::typer::clip(&upper))),
        };
        if !lengths.contains(&params.len()) {
            return self.not_implemented(&format!("IS {upper} with these parameters"));
        }
        let mut args: Vec<Rex> = match (routine, params) {
            // `IS CHAR` / `IS VARCHAR` pass their length, NULL when none is written.
            ("is_char" | "is_varchar", []) => vec![null_integer()],
            // `IS DECIMAL(p)` is `IS DECIMAL(p, 0)`.
            ("is_decimal", [p]) => vec![integer(*p), integer(Some(0))],
            _ => params.iter().map(|p| integer(*p)).collect(),
        };
        args.push(self.expr(value));
        builtin(routine, args)
    }

    /// A function call: `CAST`, `COALESCE`, `NULLIF` and the special forms, else a call of the
    /// routine the name names.
    pub(super) fn call(&mut self, c: &ast::Call) -> Rex {
        let name = &c.func_name;
        let special = if is_regular(name) {
            name.value.to_ascii_uppercase()
        } else {
            String::new()
        };
        let args = &c.args;
        match special.as_str() {
            "CAST" => self.cast(args),
            "COALESCE" => match self.positional(args) {
                Some(values) if !values.is_empty() => Rex::Coalesce(values),
                _ => self.not_implemented("this COALESCE form"),
            },
            "NULLIF" => match self.positional(args).map(<[Rex; 2]>::try_from) {
                Some(Ok([v1, v2])) => Rex::NullIf(Box::new(v1), Box::new(v2)),
                _ => self.not_implemented("this NULLIF form"),
            },
            "TRIM" => self.trim(args),
            "POSITION" => match args.as_slice() {
                [a, b] => match (&a.node, &b.node) {
                    (ast::CallArg::Positional(x), ast::CallArg::Named(n))
                        if n.name.value.eq_ignore_ascii_case("IN") =>
                    {
                        let args = vec![self.expr(x), self.expr(&n.value)];
                        builtin("position", args)
                    }
                    _ => self.with_call_args(|cv| cv.routine(c)),
                },
                _ => self.with_call_args(|cv| cv.routine(c)),
            },
            "SUBSTRING" => self.substring(c),
            "EXTRACT" => self.extract(args),
            // `MOD(a, b)` is the operator `a % b`, not a function call.
            "MOD" if args.len() == 2 => self.routine(c),
            "DATE_ADD" | "DATE_DIFF" => self.with_call_args(|cv| cv.date_fn(&special, c)),
            "OVERLAY" => self.not_implemented("OVERLAY"),
            s if s.starts_with("COLL_") && COLL_AGGS.contains(&&s[5..]) => {
                self.with_call_args(|cv| cv.coll_agg(&s[5..].to_ascii_lowercase(), args))
            }
            _ => self.with_call_args(|cv| cv.routine(c)),
        }
    }

    /// A call of the routine its name names, with positional arguments. The arguments of
    /// `SIZE` and `EXISTS` are not coerced to scalars (a query is the collection itself).
    fn routine(&mut self, c: &ast::Call) -> Rex {
        // A type argument of its own with an invalid character string length is an invalid type
        // (`CAN_CAST(x AS VARCHAR(0))`, `f(t: CHAR(1.5))`), reported with the positional
        // arguments still planned, so that their own problems are reported too, as for `CAST`
        // and `IS`. A named value is not planned: it may be a type written as an expression
        // (`TRY_CAST(x AS INT)`). The callee is not resolved, as for a valid length: a call with
        // a type argument has no routine here yet (it reports NOT_IMPLEMENTED, never
        // FUNCTION_NOT_FOUND), so the invalid type is its own one problem; a nested call is
        // planned as an argument and reports its own.
        if let Some(why) = super::interval::invalid_char_length_in_call(c) {
            self.report(Problem::new(ProblemCode::InvalidType, why));
            let values = c
                .args
                .iter()
                .filter_map(|a| match &a.node {
                    ast::CallArg::Positional(e) => Some(&**e),
                    _ => None,
                })
                .map(|e| self.expr(e))
                .collect();
            return Rex::Failed(Box::new(Rex::Collection(CollKind::Array, values)));
        }
        let name = part(&c.func_name);
        let args = if name.matches("SIZE") || name.matches("EXISTS") {
            let exprs: Option<Vec<&ast::Expr>> = c
                .args
                .iter()
                .map(|a| match &a.node {
                    ast::CallArg::Positional(e) => Some(&**e),
                    _ => None,
                })
                .collect();
            exprs.map(|es| es.into_iter().map(|e| self.expr_uncoerced(e)).collect())
        } else {
            self.positional(&c.args)
        };
        match args {
            Some(args) => Rex::Call(
                Callee::Named(partiql_catalog::typed::Identifier::new(
                    vec![],
                    part(&c.func_name),
                )),
                args,
            ),
            None => self.not_implemented("named or type arguments of a function call"),
        }
    }

    /// The arguments if they are all positional expressions.
    fn positional(&mut self, args: &[ast::AstNode<ast::CallArg>]) -> Option<Vec<Rex>> {
        let mut out = Vec::with_capacity(args.len());
        for a in args {
            match &a.node {
                ast::CallArg::Positional(e) => out.push(self.expr(e)),
                _ => return None,
            }
        }
        Some(out)
    }

    /// `CAST(x AS <type>)`.
    fn cast(&mut self, args: &[ast::AstNode<ast::CallArg>]) -> Rex {
        let [operand, target] = args else {
            return self.not_implemented("this CAST form");
        };
        let ast::CallArg::Positional(operand) = &operand.node else {
            return self.not_implemented("this CAST form");
        };
        let target = match &target.node {
            ast::CallArg::Named(n) if n.name.value.eq_ignore_ascii_case("AS") => {
                types::of_expr(&n.value)
            }
            ast::CallArg::NamedType(n) if n.name.value.eq_ignore_ascii_case("AS") => {
                types::of_type(&n.ty)
            }
            _ => return self.not_implemented("this CAST form"),
        };
        match target {
            Ok(target) => {
                let operand = self.expr(operand);
                Rex::Cast(Box::new(operand), target)
            }
            // The operand is still planned, so that its own problems are reported.
            Err(types::TypeError::NotImplemented(what)) => {
                self.not_implemented(&format!("CAST to {what}"));
                Rex::Failed(Box::new(self.expr(operand)))
            }
            Err(types::TypeError::Invalid(why)) => {
                self.report(Problem::new(ProblemCode::InvalidType, why));
                Rex::Failed(Box::new(self.expr(operand)))
            }
        }
    }

    /// `TRIM([LEADING | TRAILING | BOTH] [chars] FROM x)` and `TRIM(x)`.
    fn trim(&mut self, args: &[ast::AstNode<ast::CallArg>]) -> Rex {
        match args {
            [x] => match &x.node {
                ast::CallArg::Positional(x) => {
                    let x = self.expr(x);
                    builtin("trim", vec![x])
                }
                // `TRIM(FROM x)`.
                ast::CallArg::Named(n) if n.name.value.eq_ignore_ascii_case("FROM") => {
                    let x = self.expr(&n.value);
                    builtin("trim", vec![x])
                }
                _ => self.not_implemented("this TRIM form"),
            },
            [chars, x] => {
                let Some(x) = named_arg(x, "FROM") else {
                    return self.not_implemented("this TRIM form");
                };
                let (routine, chars) = match &chars.node {
                    ast::CallArg::Positional(chars) => ("trim_chars", chars),
                    ast::CallArg::Named(n) => {
                        // `TRIM(<spec> FROM x)`: the parser writes the default characters, a
                        // `' '` of no width; the reference plans the routine without them. This
                        // relies on the preprocessor giving its synthesized tokens no width (see
                        // `the_default_trim_characters_have_no_width`, which pins it).
                        let unwritten = self.is_synthesized(&n.value);
                        match (n.name.value.to_ascii_uppercase().as_str(), unwritten) {
                            ("LEADING", true) => {
                                return builtin("trim_leading", vec![self.expr(x)])
                            }
                            ("TRAILING", true) => {
                                return builtin("trim_trailing", vec![self.expr(x)])
                            }
                            ("BOTH", true) => return builtin("trim", vec![self.expr(x)]),
                            ("LEADING", false) => ("trim_leading_chars", &n.value),
                            ("TRAILING", false) => ("trim_trailing_chars", &n.value),
                            ("BOTH", false) => ("trim_chars", &n.value),
                            _ => return self.not_implemented("this TRIM form"),
                        }
                    }
                    _ => return self.not_implemented("this TRIM form"),
                };
                let args = vec![self.expr(x), self.expr(chars)];
                builtin(routine, args)
            }
            _ => self.not_implemented("this TRIM form"),
        }
    }

    /// Whether `e` is the `' '` literal the parser writes into `TRIM(<spec> FROM x)`: a literal
    /// of no width in the text. Without the parser's locations, it is taken as written.
    fn is_synthesized(&self, e: &ast::Expr) -> bool {
        let ast::Expr::Lit(l) = e else {
            return false;
        };
        matches!(&l.node, ast::Lit::CharStringLit(s) if s == " ")
            && self
                .locations
                .and_then(|m| m.get(&l.id))
                .is_some_and(|loc| loc.start == loc.end)
    }

    /// `SUBSTRING(x FROM s [FOR l])` and `SUBSTRING(x FOR l)`, which starts at 1. The start
    /// of `SUBSTRING(x FOR l)` is a literal 1 typed `DECIMAL(38, 0)`, the type the reference's
    /// planner gives it (no typing record has this form yet); its value is a decimal, where
    /// the reference holds an integer, so that the value is of its type. Other forms are calls
    /// of `substring` by name.
    fn substring(&mut self, c: &ast::Call) -> Rex {
        let parts = match c.args.as_slice() {
            [x, arg] => match (&x.node, named_arg(arg, "FROM"), named_arg(arg, "FOR")) {
                (ast::CallArg::Positional(x), Some(s), _) => Some((x, Some(s), None)),
                (ast::CallArg::Positional(x), _, Some(l)) => Some((x, None, Some(l))),
                _ => None,
            },
            [x, from, len] => match (&x.node, named_arg(from, "FROM"), named_arg(len, "FOR")) {
                (ast::CallArg::Positional(x), Some(s), Some(l)) => Some((x, Some(s), Some(l))),
                _ => None,
            },
            _ => None,
        };
        let Some((x, s, l)) = parts else {
            return self.with_call_args(|cv| cv.routine(c));
        };
        let x = self.expr(x);
        let start = match s {
            Some(s) => self.expr(s),
            None => Rex::Lit(
                Value::from(rust_decimal::Decimal::ONE),
                LitType::Decimal {
                    precision: types::MAX_DECIMAL_PRECISION as usize,
                    scale: 0,
                },
            ),
        };
        let mut args = vec![x, start];
        if let Some(l) = l {
            args.push(self.expr(l));
        }
        Rex::Call(
            Callee::Named(partiql_catalog::typed::Identifier::regular("substring")),
            args,
        )
    }

    /// `EXTRACT(<field> FROM x)`: `extract_<field>(x)`.
    fn extract(&mut self, args: &[ast::AstNode<ast::CallArg>]) -> Rex {
        let [field, from] = args else {
            return self.not_implemented("this EXTRACT form");
        };
        let (ast::CallArg::Named(field), ast::CallArg::Named(from)) = (&field.node, &from.node)
        else {
            return self.not_implemented("this EXTRACT form");
        };
        let field = field.name.value.to_ascii_lowercase();
        if !from.name.value.eq_ignore_ascii_case("FROM") || !EXTRACT_FIELDS.contains(&&*field) {
            return self.not_implemented("this EXTRACT form");
        }
        let x = self.expr(&from.value);
        Rex::Call(Callee::BuiltinNamed(format!("extract_{field}")), vec![x])
    }

    /// `DATE_ADD(<field>, n, x)` and `DATE_DIFF(<field>, a, b)`: `date_add_<field>(n, x)` and
    /// `date_diff_<field>(a, b)`.
    fn date_fn(&mut self, special: &str, c: &ast::Call) -> Rex {
        let field = match c.args.first().map(|a| &a.node) {
            Some(ast::CallArg::Positional(f)) => match &**f {
                ast::Expr::VarRef(v) if is_regular(&v.node.name) => {
                    Some(v.node.name.value.to_ascii_lowercase())
                }
                _ => None,
            },
            _ => None,
        };
        let Some(field) = field.filter(|f| DATE_FIELDS.contains(&f.as_str())) else {
            return self.routine(c);
        };
        let Some(args) = self.positional(&c.args[1..]) else {
            return self.not_implemented("named or type arguments of a function call");
        };
        let prefix = if special == "DATE_ADD" {
            "date_add"
        } else {
            "date_diff"
        };
        Rex::Call(Callee::BuiltinNamed(format!("{prefix}_{field}")), args)
    }

    /// `COLL_<agg>([ALL | DISTINCT] x)`: `coll_<agg>_all(x)` or `coll_<agg>_distinct(x)`.
    fn coll_agg(&mut self, agg: &str, args: &[ast::AstNode<ast::CallArg>]) -> Rex {
        let [arg] = args else {
            return self.not_implemented("this collection aggregation form");
        };
        let (quantifier, x) = match &arg.node {
            ast::CallArg::Positional(x) => ("all", &**x),
            ast::CallArg::Named(n) if n.name.value.eq_ignore_ascii_case("DISTINCT") => {
                ("distinct", &*n.value)
            }
            ast::CallArg::Named(n) if n.name.value.eq_ignore_ascii_case("ALL") => {
                ("all", &*n.value)
            }
            _ => return self.not_implemented("this collection aggregation form"),
        };
        let x = self.expr(x);
        Rex::Call(
            Callee::BuiltinNamed(format!("coll_{agg}_{quantifier}")),
            vec![x],
        )
    }

    /// `CASE`: a simple `CASE` keeps its operand once; the typer compares it with each `WHEN`
    /// value.
    pub(super) fn case(&mut self, c: &ast::Case) -> Rex {
        let (operand, cases, default) = match c {
            ast::Case::SimpleCase(s) => (Some(&*s.expr), &s.cases, &s.default),
            ast::Case::SearchedCase(s) => (None, &s.cases, &s.default),
            #[allow(unreachable_patterns)]
            _ => return self.not_implemented("this CASE form"),
        };
        // A simple CASE's operand is an argument of each branch's `eq`: a level deeper.
        let operand = operand.map(|o| std::rc::Rc::new(self.nested(1, |c| c.expr(o))));
        let branches = cases
            .iter()
            .map(|p| {
                let when = match operand {
                    Some(_) => self.nested(1, |c| c.expr(&p.first)),
                    None => self.expr(&p.first),
                };
                (when, self.expr(&p.second))
            })
            .collect();
        let default = match default {
            Some(d) => self.expr(d),
            // The implicit `ELSE NULL` is typed `DYNAMIC`, as in the reference typing results.
            None => Rex::Lit(Value::Null, LitType::DynamicNull),
        };
        Rex::Case(operand, branches, Box::new(default))
    }

    /// `CURRENT_USER` or `CURRENT_DATE`.
    pub(super) fn session_attribute(&mut self, v: &ast::VarRef) -> Rex {
        let name = if v.name.value.eq_ignore_ascii_case("CURRENT_USER") {
            "current_user"
        } else {
            "current_date"
        };
        builtin(name, vec![])
    }
}

/// A numeric literal negated, or `None` for any other literal (or one whose negation does not
/// fit its type).
fn negate_literal(l: &ast::Lit) -> Option<ast::Lit> {
    use ast::Lit as L;
    Some(match l {
        L::Int8Lit(n) => L::Int8Lit(n.checked_neg()?),
        L::Int16Lit(n) => L::Int16Lit(n.checked_neg()?),
        L::Int32Lit(n) => L::Int32Lit(n.checked_neg()?),
        L::Int64Lit(n) => L::Int64Lit(n.checked_neg()?),
        L::DecimalLit(d) => L::DecimalLit(-*d),
        L::NumericLit(d) => L::NumericLit(-*d),
        L::RealLit(f) => L::RealLit(-*f),
        L::FloatLit(f) => L::FloatLit(-*f),
        L::DoubleLit(f) => L::DoubleLit(-*f),
        _ => return None,
    })
}

/// The value of a named argument `name` (ignoring case).
fn named_arg<'a>(a: &'a ast::AstNode<ast::CallArg>, name: &str) -> Option<&'a ast::Expr> {
    match &a.node {
        ast::CallArg::Named(n) if n.name.value.eq_ignore_ascii_case(name) => Some(&n.value),
        _ => None,
    }
}

/// `NOT rex`, unless `rex` failed.
fn negate(rex: Rex) -> Rex {
    match rex {
        Rex::Error => Rex::Error,
        rex => not(rex),
    }
}

/// An `INTEGER` literal, or an `INTEGER`-typed `NULL` for `None`.
fn integer(n: Option<i64>) -> Rex {
    match n {
        Some(n) => match i32::try_from(n) {
            Ok(_) => Rex::Lit(Value::from(n), LitType::Integer),
            Err(_) => Rex::Lit(Value::from(n), LitType::BigInt),
        },
        None => null_integer(),
    }
}

fn null_integer() -> Rex {
    Rex::Lit(Value::Null, LitType::NullInteger)
}

/// The aggregations of the `COLL_<agg>` routines.
const COLL_AGGS: [&str; 8] = ["ANY", "AVG", "COUNT", "EVERY", "MAX", "MIN", "SOME", "SUM"];

/// The fields of `EXTRACT`.
const EXTRACT_FIELDS: [&str; 8] = [
    "year",
    "month",
    "day",
    "hour",
    "minute",
    "second",
    "timezone_hour",
    "timezone_minute",
];

/// The fields of `DATE_ADD` and `DATE_DIFF`.
pub(super) const DATE_FIELDS: [&str; 6] = ["year", "month", "day", "hour", "minute", "second"];

/// Whether `e` is an array constructor written `[..]` (not the row value `(..)`), its values
/// literals or not.
fn is_array_constructor(e: &ast::Expr) -> bool {
    match e {
        ast::Expr::List(l) => l.node.kind == ast::ListKind::Array,
        ast::Expr::Lit(l) => {
            matches!(&l.node, ast::Lit::ListLit(l) if l.node.kind == ast::ListKind::Array)
        }
        _ => false,
    }
}

/// Whether `e` is a query that is a SELECT list or `SELECT *`.
fn is_sql_select_expr(e: &ast::Expr) -> bool {
    matches!(e, ast::Expr::Query(q) if is_sql_select(&q.node))
}

/// The parameters of a type test of a character string type with the length `n`, if
/// one is written: the length, or why it is invalid.
fn char_test_params(n: &Option<ast::CharLength>) -> Result<Vec<Option<i64>>, String> {
    let length = n.as_ref().map(types::char_length).transpose()?;
    Ok(vec![length.and_then(|n| i64::try_from(n).ok())])
}
