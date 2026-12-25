use crate::ast::*;
use partiql_common::pretty::{
    pretty_list, pretty_parenthesized_doc, pretty_prefixed_doc, pretty_seperated,
    pretty_seperated_doc, pretty_seq, pretty_seq_doc, PrettyDoc, PRETTY_INDENT_MINOR_NEST,
    PRETTY_INDENT_SUBORDINATE_CLAUSE_NEST,
};
use pretty::{DocAllocator, DocBuilder};
mod graph;
mod graph_ddl;

use graph_ddl::pretty_drop;

impl<T> PrettyDoc for AstNode<T>
where
    T: PrettyDoc,
{
    #[inline]
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        self.node.pretty_doc(arena)
    }
}

impl PrettyDoc for Statement {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            Statement::Query(q) => q.pretty_doc(arena),
            Statement::Ddl(ddl_op) => ddl_op.pretty_doc(arena),
            Statement::Dml(dml) => dml.pretty_doc(arena),
        }
    }
}

impl PrettyDoc for Dml {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let Dml {
            op,
            from_clause,
            where_clause,
            returning,
        } = self;
        // The grammar does not yet produce the RETURNING clause.
        if returning.is_some() {
            todo!("DML RETURNING clause")
        }
        let from = from_clause.as_ref();
        let mut clauses = match op {
            DmlOp::Delete(_) => {
                let from = from.map(|from| from.pretty_doc(arena));
                std::iter::once(arena.text("DELETE")).chain(from).collect()
            }
            DmlOp::Set(set) => {
                let table = from.map(|from| {
                    pretty_prefixed_expr("UPDATE", &from.source, PRETTY_INDENT_MINOR_NEST, arena)
                });
                table.into_iter().chain([set.pretty_doc(arena)]).collect()
            }
            _ => vec![op.pretty_doc(arena)],
        };
        clauses.extend(where_clause.as_ref().map(|condition| {
            pretty_prefixed_expr("WHERE", condition, PRETTY_INDENT_MINOR_NEST, arena)
        }));
        arena.intersperse(clauses, arena.softline()).group()
    }
}

impl PrettyDoc for DmlOp {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            DmlOp::Insert(insert) => insert.pretty_doc(arena),
            // The remaining DML operations are not yet produced by the grammar.
            DmlOp::InsertValue(_) => todo!("DmlOp::InsertValue"),
            DmlOp::Remove(_) => todo!("DmlOp::Remove"),
            DmlOp::Set(set) => set.pretty_doc(arena),
            DmlOp::Delete(_) => arena.text("DELETE"),
        }
    }
}

impl PrettyDoc for Set {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let assignments = pretty_list(&self.assignments, PRETTY_INDENT_MINOR_NEST, arena);
        pretty_prefixed_doc("SET", assignments, arena)
    }
}

impl PrettyDoc for Assignment {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let Assignment { target, value } = self;
        target
            .pretty_doc(arena)
            .append(arena.text(" = "))
            .append(value.pretty_doc(arena))
            .group()
    }
}

impl PrettyDoc for Insert {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let Insert { target, values } = self;
        // `INSERT INTO <name>`
        let insert = arena
            .text("INSERT")
            .append(arena.space())
            .append(arena.text("INTO"))
            .append(arena.space())
            .append(target.pretty_doc(arena));
        // The grammar takes the source query bare (`INSERT INTO <name> <query>`), so
        // print it without the parentheses `Expr::Query` would otherwise add.
        let source = match values.as_ref() {
            Expr::Query(query) => query.pretty_doc(arena),
            other => other.pretty_doc(arena),
        };
        arena
            .intersperse([insert, source], arena.softline())
            .group()
    }
}

impl PrettyDoc for DdlOp {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            DdlOp::CreateTable(create_table) => create_table.pretty_doc(arena),
            DdlOp::DropTable(drop) => {
                let words = match drop.if_exists {
                    true => "DROP TABLE IF EXISTS",
                    false => "DROP TABLE",
                };
                pretty_drop(words, &drop.table_name, drop.behavior, arena)
            }
            // The remaining DDL operations are not yet produced by the grammar.
            DdlOp::CreateIndex(_) => todo!("DdlOp::CreateIndex"),
            DdlOp::DropIndex(_) => todo!("DdlOp::DropIndex"),
            DdlOp::CreatePropertyGraph(create) => create.pretty_doc(arena),
            DdlOp::DropPropertyGraph(drop) => drop.pretty_doc(arena),
        }
    }
}

impl PrettyDoc for CreateTable {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let CreateTable {
            table_name,
            as_query,
        } = self;
        // `CREATE TABLE <name>`
        let create = arena
            .text("CREATE")
            .append(arena.space())
            .append(arena.text("TABLE"))
            .append(arena.space())
            .append(table_name.pretty_doc(arena));
        match as_query {
            // `CREATE TABLE <name> AS ( <query> )` (CTAS). The grammar accepts exactly
            // this form, so the emitted text re-parses cleanly on round-trip.
            Some(query) => create
                .append(arena.space())
                .append(arena.text("AS"))
                .append(arena.space())
                .append(pretty_parenthesized_doc(query.pretty_doc(arena), arena))
                .group(),
            None => create.group(),
        }
    }
}

impl PrettyDoc for TopLevelQuery {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        if self.with.is_some() {
            todo!("WITH Clause")
        }
        self.query.pretty_doc(arena)
    }
}

impl PrettyDoc for Query {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let Query {
            set,
            order_by,
            limit_offset,
        } = self;

        let clauses = [
            Some(set.pretty_doc(arena)),
            order_by.as_ref().map(|inner| inner.pretty_doc(arena)),
            limit_offset.as_ref().map(|inner| inner.pretty_doc(arena)),
        ]
        .into_iter()
        .flatten();

        arena.intersperse(clauses, arena.softline()).group()
    }
}

impl PrettyDoc for QuerySet {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            QuerySet::BagOp(op) => op.pretty_doc(arena),
            QuerySet::Select(sel) => sel.pretty_doc(arena),
            QuerySet::Expr(e) => e.pretty_doc(arena),
            QuerySet::Values(v) => pretty_prefixed_doc("VALUES", pretty_list(v, 0, arena), arena),
            QuerySet::Table(t) => pretty_prefixed_expr("TABLE", t, 0, arena),
        }
    }
}

impl PrettyDoc for BagOpExpr {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let op = match self.bag_op {
            BagOperator::Union => "UNION",
            BagOperator::Except => "EXCEPT",
            BagOperator::Intersect => "INTERSECT",
            BagOperator::OuterUnion => "OUTER UNION",
            BagOperator::OuterExcept => "OUTER EXCEPT",
            BagOperator::OuterIntersect => "OUTER INTERSECT",
        };
        let op = arena.text(op);
        let op = match self.setq {
            None => op,
            Some(SetQuantifier::All) => op.append(" ALL"),
            Some(SetQuantifier::Distinct) => op.append(" DISTINCT"),
        };

        let lhs = pretty_parenthesized_expr(&self.lhs, PRETTY_INDENT_MINOR_NEST, arena);
        let rhs = pretty_parenthesized_expr(&self.rhs, PRETTY_INDENT_MINOR_NEST, arena);

        arena.intersperse([lhs, op, rhs], arena.hardline()).group()
    }
}

impl PrettyDoc for QueryTable {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        self.table_name.pretty_doc(arena)
    }
}

impl PrettyDoc for Select {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        fn format<'b, C, D, A>(child: &'b C, arena: &'b D) -> DocBuilder<'b, D, A>
        where
            D: DocAllocator<'b, A>,
            D::Doc: Clone,
            A: Clone,
            C: PrettyDoc,
        {
            child.pretty_doc(arena).group()
        }

        fn delegate<'b, C, D, A>(child: &'b Option<C>, arena: &'b D) -> Option<DocBuilder<'b, D, A>>
        where
            D: DocAllocator<'b, A>,
            D::Doc: Clone,
            A: Clone,
            C: PrettyDoc,
        {
            child.as_ref().map(|inner| format(inner, arena))
        }

        let Select {
            project,
            exclude,
            from,
            from_let,
            where_clause,
            group_by,
            having,
        } = self;
        let mut clauses = [
            Some(format(project, arena)),
            delegate(exclude, arena),
            delegate(from, arena),
            delegate(from_let, arena),
            delegate(where_clause, arena),
            delegate(group_by, arena),
            delegate(having, arena),
        ]
        .into_iter()
        .flatten();

        let mut result = arena.nil();
        let separator = arena.line();
        if let Some(first) = clauses.next() {
            let mut curr = first;

            for clause in clauses {
                result = result.append(curr.append(separator.clone()).group());
                curr = clause;
            }

            result = result.append(curr);
        }

        result
    }
}

impl PrettyDoc for Projection {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        projection_doc(self.setq.as_ref(), &self.kind, arena)
    }
}

/// `SELECT [DISTINCT | ALL] ...` or `PIVOT ...`.
fn projection_doc<'b, D, A>(
    setq: Option<&SetQuantifier>,
    kind: &'b ProjectionKind,
    arena: &'b D,
) -> DocBuilder<'b, D, A>
where
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    let (select, select_value) = match setq {
        None => ("SELECT", "SELECT VALUE"),
        Some(SetQuantifier::Distinct) => ("SELECT DISTINCT", "SELECT DISTINCT VALUE"),
        Some(SetQuantifier::All) => ("SELECT ALL", "SELECT ALL VALUE"),
    };
    match kind {
        ProjectionKind::ProjectStar => arena.text(select).append(" *"),
        ProjectionKind::ProjectList(l) => pretty_prefixed_doc(
            select,
            pretty_list(l, PRETTY_INDENT_MINOR_NEST, arena),
            arena,
        ),
        ProjectionKind::ProjectPivot(ProjectPivot { key, value }) => {
            let parts = [
                value.pretty_doc(arena),
                arena.text("AT"),
                key.pretty_doc(arena),
            ];
            let decl = arena.intersperse(parts, arena.space()).group();
            pretty_prefixed_doc("PIVOT", decl, arena)
        }
        ProjectionKind::ProjectValue(ctor) => {
            pretty_prefixed_expr(select_value, ctor, PRETTY_INDENT_MINOR_NEST, arena)
        }
    }
    .group()
}

impl PrettyDoc for ProjectionKind {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        projection_doc(None, self, arena)
    }
}

impl PrettyDoc for ProjectItem {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            ProjectItem::ProjectAll(_) => {
                todo!("ProjectItem::ProjectAll; remove this?")
            }
            ProjectItem::ProjectExpr(e) => e.pretty_doc(arena),
        }
    }
}

impl PrettyDoc for ProjectExpr {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        pretty_source_as_alias(&self.expr, self.as_alias.as_ref(), arena)
            .unwrap_or_else(|| self.expr.pretty_doc(arena))
    }
}

impl PrettyDoc for Exclusion {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        pretty_prefixed_doc(
            "EXCLUDE",
            pretty_list(&self.items, PRETTY_INDENT_MINOR_NEST, arena),
            arena,
        )
    }
}

impl PrettyDoc for ExcludePath {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let ExcludePath { root, steps } = self;
        let mut path = root.pretty_doc(arena);
        for step in steps {
            path = path.append(match step {
                ExcludePathStep::PathProject(e) => arena.text(".").append(e.pretty_doc(arena)),
                ExcludePathStep::PathIndex(e) => arena
                    .text("[")
                    .append(e.pretty_doc(arena))
                    .append(arena.text("]")),
                ExcludePathStep::PathForEach => arena.text("[*]"),
                ExcludePathStep::PathUnpivot => arena.text(".*"),
            });
        }

        path
    }
}

impl PrettyDoc for Expr {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            Expr::Lit(inner) => inner.pretty_doc(arena),
            Expr::VarRef(inner) => inner.pretty_doc(arena),
            Expr::BinOp(inner) => inner.pretty_doc(arena),
            Expr::UniOp(inner) => inner.pretty_doc(arena),
            Expr::Like(inner) => inner.pretty_doc(arena),
            Expr::Between(inner) => inner.pretty_doc(arena),
            Expr::In(inner) => inner.pretty_doc(arena),
            Expr::Overlaps(inner) => inner.pretty_doc(arena),
            Expr::IsType(inner) => inner.pretty_doc(arena),
            Expr::Case(inner) => inner.pretty_doc(arena),
            Expr::Struct(inner) => inner.pretty_doc(arena),
            Expr::Bag(inner) => inner.pretty_doc(arena),
            Expr::List(inner) => inner.pretty_doc(arena),
            Expr::Map(inner) => inner.pretty_doc(arena),
            Expr::Path(inner) => inner.pretty_doc(arena),
            Expr::Call(inner) => inner.pretty_doc(arena),
            Expr::CallAgg(inner) => inner.pretty_doc(arena),
            Expr::WindowCall(inner) => inner.pretty_doc(arena),
            Expr::GraphMatch(inner) => inner.pretty_doc(arena),
            Expr::GraphElementCall(inner) => inner.pretty_doc(arena),
            Expr::Json(inner) => inner.pretty_doc(arena),
            Expr::Query(inner) => {
                let inner = inner.pretty_doc(arena).group();
                arena
                    .text("(")
                    .append(inner.nest(PRETTY_INDENT_SUBORDINATE_CLAUSE_NEST))
                    .append(arena.text(")"))
            }
            Expr::Error => {
                unreachable!();
            }
        }
        .group()
    }
}

impl PrettyDoc for Path {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let Path { root, steps } = self;
        // a numeric literal or a unary operator as the root is parenthesized: `(7).a` must not
        // print as `7.a`, which reads as the decimal `7.` with the alias `a`
        let mut path = if matches!(**root, Expr::UniOp(_))
            || matches!(&**root, Expr::Lit(l) if is_numeric_lit(&l.node))
        {
            pretty_parenthesized_doc(root.pretty_doc(arena), arena)
        } else {
            root.pretty_doc(arena)
        };
        for step in steps {
            path = path.append(match step {
                PathStep::PathProject(e) => arena.text(".").append(match &*e.index {
                    // a step written as a string (`x.'a b'`) holds a case-insensitive name
                    // that need not be an identifier: print it as the string, with any `'`
                    // doubled, so that a quote or space in it cannot run on into the rest of
                    // the query. A name of identifier form prints bare, a reserved word
                    // included: `x.'select'` prints as `x.select`, which does not parse back
                    // (this crate has no list of the parser's reserved words).
                    Expr::VarRef(v)
                        if v.node.name.case == CaseSensitivity::CaseInsensitive
                            && v.node.qualifier == ScopeQualifier::Unqualified
                            && !is_unquoted_ident(&v.node.name.value) =>
                    {
                        v.node.name.value.pretty_doc(arena)
                    }
                    index => index.pretty_doc(arena),
                }),
                PathStep::PathIndex(e) => arena
                    .text("[")
                    .append(e.index.pretty_doc(arena))
                    .append(arena.text("]")),
                PathStep::PathForEach => arena.text("[*]"),
                PathStep::PathUnpivot => arena.text(".*"),
            });
        }

        path
    }
}

impl PrettyDoc for VarRef {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let name = self.name.pretty_doc(arena);
        match self.qualifier {
            ScopeQualifier::Unqualified => name,
            ScopeQualifier::Qualified => arena.text("@").append(name).group(),
        }
    }
}

impl PrettyDoc for Lit {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            Lit::Null => arena.text("NULL"),
            Lit::Missing => arena.text("MISSING"),
            Lit::Int8Lit(inner) => arena.text(inner.to_string()),
            Lit::Int16Lit(inner) => arena.text(inner.to_string()),
            Lit::Int32Lit(inner) => arena.text(inner.to_string()),
            Lit::Int64Lit(inner) => arena.text(inner.to_string()),
            // a decimal with no fractional digits prints with a trailing `.`, so that it parses
            // back to a decimal rather than an integer
            Lit::DecimalLit(inner) | Lit::NumericLit(inner) if inner.scale() == 0 => {
                arena.text(format!("{inner}."))
            }
            Lit::DecimalLit(inner) => inner.pretty_doc(arena),
            Lit::NumericLit(inner) => inner.pretty_doc(arena),
            Lit::RealLit(inner) => arena.text(inner.to_string()),
            Lit::FloatLit(inner) => arena.text(inner.to_string()),
            // exponent notation, so that the text of a finite, non-negative value parses back to
            // a `DoubleLit`
            Lit::DoubleLit(inner) => arena.text(format!("{inner:e}")),
            Lit::BoolLit(inner) => arena.text(inner.to_string()),
            Lit::EmbeddedDocLit(inner, _typ) => inner.pretty_doc(arena), // TODO better pretty for embedded doc: https://github.com/partiql/partiql-lang-rust/issues/508
            Lit::CharStringLit(inner) => inner.pretty_doc(arena),
            Lit::NationalCharStringLit(inner) => inner.pretty_doc(arena),
            Lit::BitStringLit(inner) => inner.pretty_doc(arena),
            Lit::HexStringLit(inner) => inner.pretty_doc(arena),
            Lit::StructLit(inner) => inner.pretty_doc(arena),
            Lit::BagLit(inner) => inner.pretty_doc(arena),
            Lit::ListLit(inner) => inner.pretty_doc(arena),
            Lit::TypedLit(s, Type::IntervalType(q)) => {
                let s = s.pretty_doc(arena);
                pretty_seperated_doc(
                    arena.space(),
                    [arena.text("INTERVAL"), s, q.pretty_doc(arena)],
                    0,
                    arena,
                )
            }
            Lit::TypedLit(s, ty) => {
                let ty = ty.pretty_doc(arena);
                let s = s.pretty_doc(arena);
                pretty_seperated_doc(arena.space(), [ty, s], 0, arena)
            }
        }
    }
}

impl PrettyDoc for Type {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            Type::CustomType(cty) => cty.pretty_doc(arena),
            Type::NullType => arena.text("NULL"),
            Type::BooleanType => arena.text("BOOL"),
            Type::Integer2Type => arena.text("INT2"),
            Type::Integer4Type => arena.text("INT4"),
            Type::Integer8Type => arena.text("INT8"),
            Type::DecimalType => arena.text("DECIMAL"),
            Type::NumericType => arena.text("NUMERIC"),
            Type::RealType => arena.text("REAL"),
            Type::DoublePrecisionType => arena.text("DOUBLE PRECISION"),
            Type::TimestampType => arena.text("TIMESTAMP"),
            Type::CharacterType(None) => arena.text("CHAR"),
            Type::CharacterType(Some(n)) => arena.text(format!("CHAR({n})")),
            // the two-word spelling, which cannot be read as an expression, so it parses back as
            // the type wherever a type is written (IsType prints `VARCHAR` instead, see there)
            Type::CharacterVaryingType(None) => arena.text("CHARACTER VARYING"),
            Type::CharacterVaryingType(Some(n)) => arena.text(format!("CHARACTER VARYING({n})")),
            Type::MissingType => arena.text("MISSING"),
            Type::StringType => arena.text("STRING"),
            Type::SymbolType => arena.text("SYMBOL"),
            Type::BlobType => arena.text("BLOB"),
            Type::ClobType => arena.text("CLOB"),
            Type::DateType => arena.text("DATE"),
            Type::TimeType => arena.text("TIME"),
            Type::ZonedTimestampType => arena.text("TIMESTAMPTZ"),
            Type::StructType => arena.text("STRUCT"),
            Type::TupleType => arena.text("TUPLE"),
            Type::ListType => arena.text("LIST"),
            Type::BagType => arena.text("BAG"),
            Type::AnyType => arena.text("ANY"),
            Type::IntervalType(q) => arena.text("INTERVAL ").append(q.pretty_doc(arena)),
            Type::MapType(k, v) => arena
                .text("MAP<")
                .append(k.pretty_doc(arena))
                .append(arena.text(", "))
                .append(v.pretty_doc(arena))
                .append(arena.text(">")),
        }
    }
}

impl PrettyDoc for IntervalQualifier {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let field = |f: &DatetimeField, p: &Option<u32>, s: &Option<u32>| {
            let name = match f {
                DatetimeField::Year => "YEAR",
                DatetimeField::Month => "MONTH",
                DatetimeField::Day => "DAY",
                DatetimeField::Hour => "HOUR",
                DatetimeField::Minute => "MINUTE",
                DatetimeField::Second => "SECOND",
            };
            // A fractional seconds precision needs a leading precision before it; without
            // one, print SQL's default leading precision, 2. A fractional precision on a field
            // other than SECOND (which the parser does not build) is printed too, so that the
            // text fails to parse rather than reading as a different qualifier.
            match (p, s) {
                (Some(p), Some(s)) => format!("{name}({p}, {s})"),
                (None, Some(s)) => format!("{name}(2, {s})"),
                (Some(p), None) => format!("{name}({p})"),
                (None, None) => name.to_string(),
            }
        };
        match self {
            IntervalQualifier::Single {
                field: f,
                precision,
                fractional_precision,
            } => arena.text(field(f, precision, fractional_precision)),
            IntervalQualifier::Range {
                start,
                start_precision,
                end,
                end_fractional_precision,
            } => arena.text(format!(
                "{} TO {}",
                field(start, start_precision, &None),
                field(end, end_fractional_precision, &None)
            )),
        }
    }
}

impl PrettyDoc for CustomType {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        pretty_seperated(arena.space(), &self.parts, 0, arena)
    }
}

impl PrettyDoc for CustomTypePart {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            CustomTypePart::Name(sym) => sym.pretty_doc(arena),
            CustomTypePart::Parameterized(sym, param) => {
                let sym = sym.pretty_doc(arena);
                let list = pretty_list(param, 0, arena);
                let list = pretty_parenthesized_doc(list, arena);
                sym.append(list)
            }
        }
    }
}

impl PrettyDoc for CustomTypeParam {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            CustomTypeParam::Lit(l) => l.pretty_doc(arena),
            CustomTypeParam::Type(ty) => ty.pretty_doc(arena),
        }
    }
}

impl PrettyDoc for BinOp {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        pretty_parenthesized_doc(bin_op_doc(self, arena), arena).group()
    }
}

/// Whether the operator binds more tightly than `IN`, so that it may stand unparenthesized on
/// the right of `IN`.
fn binds_tighter_than_in(kind: &BinOpKind) -> bool {
    matches!(
        kind,
        BinOpKind::Concat
            | BinOpKind::Ampersand
            | BinOpKind::Add
            | BinOpKind::Sub
            | BinOpKind::Mul
            | BinOpKind::Div
            | BinOpKind::Mod
            | BinOpKind::Exp
    )
}

/// A binary operation, without the parentheses around it.
fn bin_op_doc<'b, D, A>(op: &'b BinOp, arena: &'b D) -> DocBuilder<'b, D, A>
where
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    let BinOp { kind, lhs, rhs } = op;
    let (nest, sym) = match kind {
        BinOpKind::Add => (0, "+"),
        BinOpKind::Div => (0, "/"),
        BinOpKind::Exp => (0, "^"),
        BinOpKind::Mod => (0, "%"),
        BinOpKind::Mul => (0, "*"),
        BinOpKind::Sub => (0, "-"),
        BinOpKind::And => (PRETTY_INDENT_MINOR_NEST, "AND"),
        BinOpKind::Or => (PRETTY_INDENT_MINOR_NEST, "OR"),
        BinOpKind::Concat => (0, "||"),
        BinOpKind::Ampersand => (0, "&"),
        BinOpKind::Eq => (0, "="),
        BinOpKind::Gt => (0, ">"),
        BinOpKind::Gte => (0, ">="),
        BinOpKind::Lt => (0, "<"),
        BinOpKind::Lte => (0, "<="),
        BinOpKind::Ne => (0, "<>"),
        BinOpKind::Is => (0, "IS"),
    };
    let op = arena.text(sym);
    let lhs = lhs.pretty_doc(arena).nest(nest);
    let rhs = rhs.pretty_doc(arena).nest(nest);
    let sep = if nest == 0 {
        arena.space()
    } else {
        arena.softline()
    };
    arena.intersperse([lhs, op, rhs], sep).group()
}

impl PrettyDoc for UniOp {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        // TODO NOT LIKE, NOT IN, NOT BETWEEN?
        let UniOp { kind, expr } = self;
        let (sym, paren) = match kind {
            UniOpKind::Pos => ("+", false),
            UniOpKind::Neg => ("-", false),
            UniOpKind::Not => ("NOT ", true),
        };
        let op = arena.text(sym);
        // an operand that prints with a leading sign is parenthesized after `-` or `+`, so that
        // `-(-7)` does not print as `--7`, a line comment
        let paren = paren || (!matches!(kind, UniOpKind::Not) && starts_with_sign(expr));
        let expr = expr.pretty_doc(arena);
        if paren {
            let open = arena.text("(");
            let close = arena.text(")");
            arena.concat([op, open, expr, close]).group()
        } else {
            arena.concat([op, expr]).group()
        }
    }
}

/// Whether `name` has the form of an unquoted identifier, `[a-zA-Z_$][a-zA-Z0-9_$]*`.
fn is_unquoted_ident(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// Whether `lit` is a numeric literal.
fn is_numeric_lit(lit: &Lit) -> bool {
    matches!(
        lit,
        Lit::Int8Lit(_)
            | Lit::Int16Lit(_)
            | Lit::Int32Lit(_)
            | Lit::Int64Lit(_)
            | Lit::DecimalLit(_)
            | Lit::NumericLit(_)
            | Lit::RealLit(_)
            | Lit::FloatLit(_)
            | Lit::DoubleLit(_)
    )
}

/// Whether `expr` pretty-prints starting with a `-` or `+`: a unary sign operator, or a negative
/// numeric literal.
fn starts_with_sign(expr: &Expr) -> bool {
    match expr {
        Expr::UniOp(u) => matches!(u.node.kind, UniOpKind::Neg | UniOpKind::Pos),
        Expr::Lit(l) => match &l.node {
            Lit::Int8Lit(n) => *n < 0,
            Lit::Int16Lit(n) => *n < 0,
            Lit::Int32Lit(n) => *n < 0,
            Lit::Int64Lit(n) => *n < 0,
            Lit::DecimalLit(d) | Lit::NumericLit(d) => d.is_sign_negative(),
            Lit::RealLit(f) | Lit::FloatLit(f) => f.is_sign_negative(),
            Lit::DoubleLit(f) => f.is_sign_negative(),
            _ => false,
        },
        _ => false,
    }
}

impl PrettyDoc for Like {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let Like {
            value,
            pattern,
            escape,
        } = self;

        let sep = arena.space();
        let value = value.pretty_doc(arena);
        let kw_like = arena.text("LIKE");
        let pattern = pattern.pretty_doc(arena);
        if let Some(escape) = escape {
            let kw_esc = arena.text("ESCAPE");
            let escape = escape.pretty_doc(arena);
            arena.intersperse([value, kw_like, pattern, kw_esc, escape], sep)
        } else {
            arena.intersperse([value, kw_like, pattern], sep)
        }
        .group()
    }
}

impl PrettyDoc for Overlaps {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let Overlaps { lhs, rhs } = self;
        let expr = arena
            .intersperse(
                [
                    lhs.pretty_doc(arena),
                    arena.text("OVERLAPS"),
                    rhs.pretty_doc(arena),
                ],
                arena.space(),
            )
            .group();
        pretty_parenthesized_doc(expr, arena).group()
    }
}

impl PrettyDoc for JsonExpr {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            JsonExpr::Parse(parse) => parse.pretty_doc(arena),
            JsonExpr::Value(value) => value.pretty_doc(arena),
            JsonExpr::Query(query) => query.pretty_doc(arena),
            JsonExpr::Exists(exists) => exists.pretty_doc(arena),
        }
    }
}

impl PrettyDoc for JsonParse {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let JsonParse { input, unique_keys } = self;
        let mut inner = input.pretty_doc(arena);
        if *unique_keys {
            inner = inner.append(arena.text(" WITH UNIQUE KEYS"));
        }
        arena
            .text("JSON(")
            .append(inner.nest(PRETTY_INDENT_MINOR_NEST))
            .append(arena.text(")"))
            .group()
    }
}

/// `name(` the parts, separated by spaces, `)`.
fn pretty_json_operator<'b, D, A>(
    name: &'static str,
    parts: Vec<DocBuilder<'b, D, A>>,
    arena: &'b D,
) -> DocBuilder<'b, D, A>
where
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    let inner = arena.intersperse(parts, arena.text(" "));
    arena
        .text(name)
        .append(arena.text("("))
        .append(inner.nest(PRETTY_INDENT_MINOR_NEST))
        .append(arena.text(")"))
        .group()
}

impl JsonApiCommon {
    /// The input, `FORMAT JSON`, the path and the `PASSING` clause, as parts separated by spaces.
    fn pretty_parts<'b, D, A>(&'b self, arena: &'b D) -> Vec<DocBuilder<'b, D, A>>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let mut input = self.input.pretty_doc(arena);
        if self.input_format_json {
            input = input.append(arena.text(" FORMAT JSON"));
        }
        let mut parts = vec![input.append(arena.text(",")), self.path.pretty_doc(arena)];
        if !self.passing.is_empty() {
            let args = self.passing.iter().map(|p| {
                let mut value = p.value.pretty_doc(arena);
                if p.format_json {
                    value = value.append(arena.text(" FORMAT JSON"));
                }
                value
                    .append(arena.text(" AS "))
                    .append(p.name.pretty_doc(arena))
            });
            parts.push(
                arena
                    .text("PASSING ")
                    .append(arena.intersperse(args, arena.text(", "))),
            );
        }
        parts
    }
}

impl PrettyDoc for JsonValue {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let mut parts = self.common.pretty_parts(arena);
        if let Some(ty) = &self.returning {
            parts.push(arena.text("RETURNING ").append(ty.pretty_doc(arena)));
        }
        let behavior = |b: &'b JsonValueBehavior, on: &'static str| match b {
            JsonValueBehavior::Error => arena.text("ERROR").append(arena.text(on)),
            JsonValueBehavior::Null => arena.text("NULL").append(arena.text(on)),
            JsonValueBehavior::Default(e) => arena
                .text("DEFAULT ")
                .append(e.pretty_doc(arena))
                .append(arena.text(on)),
        };
        if let Some(b) = &self.on_empty {
            parts.push(behavior(b, " ON EMPTY"));
        }
        if let Some(b) = &self.on_error {
            parts.push(behavior(b, " ON ERROR"));
        }
        pretty_json_operator("JSON_VALUE", parts, arena)
    }
}

impl PrettyDoc for JsonQuery {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let mut parts = self.common.pretty_parts(arena);
        if let Some(ty) = &self.returning {
            let mut returning = arena.text("RETURNING ").append(ty.pretty_doc(arena));
            if self.returning_format_json {
                returning = returning.append(arena.text(" FORMAT JSON"));
            }
            parts.push(returning);
        }
        if let Some(w) = self.wrapper {
            parts.push(arena.text(match w {
                JsonWrapper::Without => "WITHOUT WRAPPER",
                JsonWrapper::Conditional => "WITH CONDITIONAL WRAPPER",
                JsonWrapper::Unconditional => "WITH UNCONDITIONAL WRAPPER",
            }));
        }
        if let Some(q) = self.quotes {
            parts.push(arena.text(match q {
                JsonQuotes::Keep => "KEEP QUOTES",
                JsonQuotes::Omit => "OMIT QUOTES",
            }));
        }
        let behavior = |b: JsonQueryBehavior| match b {
            JsonQueryBehavior::Error => "ERROR",
            JsonQueryBehavior::Null => "NULL",
            JsonQueryBehavior::EmptyArray => "EMPTY ARRAY",
            JsonQueryBehavior::EmptyObject => "EMPTY OBJECT",
        };
        if let Some(b) = self.on_empty {
            parts.push(arena.text(behavior(b)).append(arena.text(" ON EMPTY")));
        }
        if let Some(b) = self.on_error {
            parts.push(arena.text(behavior(b)).append(arena.text(" ON ERROR")));
        }
        pretty_json_operator("JSON_QUERY", parts, arena)
    }
}

impl PrettyDoc for JsonExists {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let mut parts = self.common.pretty_parts(arena);
        if let Some(b) = self.on_error {
            let b = match b {
                JsonExistsBehavior::True => "TRUE",
                JsonExistsBehavior::False => "FALSE",
                JsonExistsBehavior::Unknown => "UNKNOWN",
                JsonExistsBehavior::Error => "ERROR",
            };
            parts.push(arena.text(b).append(arena.text(" ON ERROR")));
        }
        pretty_json_operator("JSON_EXISTS", parts, arena)
    }
}

impl PrettyDoc for Between {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let Between { value, from, to } = self;

        let value = value.pretty_doc(arena);
        let kw_b = arena.text("BETWEEN");
        let kw_a = arena.text("AND");
        let from = from.pretty_doc(arena);
        let to = to.pretty_doc(arena);
        let sep = arena.space();
        let expr = arena
            .intersperse([value, kw_b, from, kw_a, to], sep)
            .group();
        expr.group()
    }
}

/// On the right of `IN`, an operation that binds more tightly than `IN` prints without
/// parentheses, and a graph match on its own prints in two pairs, so that the text parses back
/// to the tree the parser produced. A right side the parser cannot produce there, an operation
/// that binds more loosely than `IN` (`a = b`, `a AND b`, `a IS NULL`, `a LIKE b`) built in
/// code, prints in parentheses and so parses back as a list of that one value. Not handled: an
/// `IN`, `BETWEEN` or `LIKE` as an operand there, a graph match nested in an operation
/// (`x IN ((g MATCH (n))) || y`) and `x IN (VALUES (1))` print as text that does not parse back
/// to the tree.
impl PrettyDoc for In {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let In { lhs, rhs } = self;

        let kw_in = arena.text("IN");
        let lhs = lhs.pretty_doc(arena);
        // a value alone in parentheses on the right of `IN` is a list of that value: `x IN a || b`
        // must not print as `x IN (a || b)`; a graph match, which prints in parentheses of its
        // own, takes a second pair there, as the grammar asks
        let rhs = match &**rhs {
            Expr::BinOp(op) if binds_tighter_than_in(&op.kind) => bin_op_doc(op, arena).group(),
            Expr::GraphMatch(_) => pretty_parenthesized_doc(rhs.pretty_doc(arena), arena),
            rhs => rhs.pretty_doc(arena),
        };
        let sep = arena.space();
        let expr = arena.intersperse([lhs, kw_in, rhs], sep).group();
        expr.group()
    }
}

impl PrettyDoc for Case {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            Case::SimpleCase(inner) => inner.pretty_doc(arena),
            Case::SearchedCase(inner) => inner.pretty_doc(arena),
        }
    }
}

impl PrettyDoc for SimpleCase {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let SimpleCase {
            expr,
            cases,
            default,
        } = self;

        let search = expr.pretty_doc(arena);
        let branches = case_branches(arena, cases, default);
        pretty_seq_doc(
            branches,
            "CASE",
            Some(search),
            "END",
            " ",
            PRETTY_INDENT_MINOR_NEST,
            arena,
        )
    }
}

impl PrettyDoc for SearchedCase {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let SearchedCase { cases, default } = self;

        let branches = case_branches(arena, cases, default);
        pretty_seq_doc(
            branches,
            "CASE",
            None,
            "END",
            " ",
            PRETTY_INDENT_MINOR_NEST,
            arena,
        )
    }
}

impl PrettyDoc for Struct {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let fields = self.fields.iter().map(|expr_pair| {
            let k = expr_pair.first.pretty_doc(arena);
            let v = expr_pair.second.pretty_doc(arena);
            let sep = arena.text(": ");

            k.append(sep).group().append(v).group()
        });
        pretty_seq_doc(fields, "{", None, "}", ",", PRETTY_INDENT_MINOR_NEST, arena)
    }
}

impl PrettyDoc for Map {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let entries = self.entries.iter().map(|expr_pair| {
            let k = expr_pair.first.pretty_doc(arena);
            let v = expr_pair.second.pretty_doc(arena);
            let sep = arena.text(": ");

            k.append(sep).group().append(v).group()
        });
        let entries = pretty_seq_doc(
            entries,
            "{",
            None,
            "}",
            ",",
            PRETTY_INDENT_MINOR_NEST,
            arena,
        );
        arena.text("MAP ").append(entries)
    }
}

impl PrettyDoc for IsType {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let IsType { value, ty, not } = self;
        // after IS, a varying character string type prints as one word: two words there read as
        // a type and an alias
        let ty_doc = match ty {
            Type::CharacterVaryingType(None) => arena.text("VARCHAR"),
            Type::CharacterVaryingType(Some(n)) => arena.text(format!("VARCHAR({n})")),
            ty => ty.pretty_doc(arena),
        };
        let expr = arena
            .intersperse(
                [
                    value.pretty_doc(arena),
                    arena.text(if *not { "IS NOT" } else { "IS" }),
                    ty_doc,
                ],
                arena.space(),
            )
            .group();
        pretty_parenthesized_doc(expr, arena).group()
    }
}

impl PrettyDoc for StructLit {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let fields = self.fields.iter().map(|expr_pair| {
            let k = expr_pair.first.pretty_doc(arena);
            let v = expr_pair.second.pretty_doc(arena);
            let sep = arena.text(": ");

            k.append(sep).group().append(v).group()
        });
        pretty_seq_doc(fields, "{", None, "}", ",", PRETTY_INDENT_MINOR_NEST, arena)
    }
}

impl PrettyDoc for Bag {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        pretty_seq(
            &self.values,
            "<<",
            ">>",
            ",",
            PRETTY_INDENT_MINOR_NEST,
            arena,
        )
    }
}

impl PrettyDoc for List {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let (start, end) = list_delimiters(self.kind, self.values.len());
        pretty_seq(
            &self.values,
            start,
            end,
            ",",
            PRETTY_INDENT_MINOR_NEST,
            arena,
        )
    }
}

/// The delimiters a list is printed in: `[..]` for an array; `(..)` for a row, `(a,)` for a
/// row of one value (`(a)` is the value itself). A row of no values cannot be written, so it
/// prints as an empty array.
fn list_delimiters(kind: ListKind, len: usize) -> (&'static str, &'static str) {
    match (kind, len) {
        (ListKind::Row, 1) => ("(", ",)"),
        (ListKind::Row, n) if n > 1 => ("(", ")"),
        _ => ("[", "]"),
    }
}

impl PrettyDoc for BagLit {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        pretty_seq(
            &self.values,
            "<<",
            ">>",
            ",",
            PRETTY_INDENT_MINOR_NEST,
            arena,
        )
    }
}

impl PrettyDoc for ListLit {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let (start, end) = list_delimiters(self.kind, self.values.len());
        pretty_seq(
            &self.values,
            start,
            end,
            ",",
            PRETTY_INDENT_MINOR_NEST,
            arena,
        )
    }
}

impl PrettyDoc for Call {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        // An unquoted `json(x)` with one argument parses as the `JSON(...)` operator, and an
        // unquoted query operator name with two arguments, the second a string literal, as that
        // operator.
        let shadowed = if self.func_name.value.eq_ignore_ascii_case("json") {
            matches!(self.args.as_slice(), [arg] if !matches!(arg.node, CallArg::Star()))
        } else {
            matches!(self.args.as_slice(), [_, path]
                if matches!(&path.node, CallArg::Positional(e)
                    if matches!(&**e, Expr::Lit(l) if matches!(l.node, Lit::CharStringLit(_)))))
        };
        pretty_call(&self.func_name, &self.args, shadowed, arena)
    }
}

/// The function names a JSON operator can shadow.
const SHADOWED_NAMES: [&str; 4] = ["json", "json_value", "json_query", "json_exists"];

/// `name(args)`. With `shadowed`, a case-insensitive name `json` prints as `"json"`, which
/// reads back as a call rather than as the `JSON(...)` operator. The name comes back
/// case-sensitive and lowercase; lowering lowercases function names, so it names the same
/// function.
fn pretty_call<'b, D, A>(
    func_name: &'b SymbolPrimitive,
    args: &'b [AstNode<CallArg>],
    shadowed: bool,
    arena: &'b D,
) -> DocBuilder<'b, D, A>
where
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    let quote = shadowed
        && func_name.case == CaseSensitivity::CaseInsensitive
        && SHADOWED_NAMES
            .iter()
            .any(|n| func_name.value.eq_ignore_ascii_case(n));
    let lower = func_name.value.to_ascii_lowercase();
    let name = if quote {
        arena.text(format!("\"{lower}\""))
    } else {
        func_name.pretty_doc(arena)
    };
    let list = pretty_list(args, 0, arena);
    name.append(arena.text("("))
        .append(list.nest(PRETTY_INDENT_MINOR_NEST))
        .append(arena.text(")"))
}

impl PrettyDoc for CallAgg {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        // An unquoted `json(` never starts an aggregate call.
        pretty_call(&self.func_name, &self.args, true, arena)
    }
}

impl PrettyDoc for WindowCall {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let WindowCall {
            call,
            null_treatment,
            window,
        } = self;
        let mut parts = vec![call.pretty_doc(arena)];
        match null_treatment {
            Some(NullTreatment::RespectNulls) => parts.push(arena.text("RESPECT NULLS")),
            Some(NullTreatment::IgnoreNulls) => parts.push(arena.text("IGNORE NULLS")),
            None => {}
        }
        parts.push(arena.text("OVER"));
        parts.push(match window {
            WindowNameOrSpec::Name(name) => name.pretty_doc(arena),
            WindowNameOrSpec::Spec(spec) => spec.pretty_doc(arena),
        });
        arena.intersperse(parts, arena.space()).group()
    }
}

impl PrettyDoc for WindowFunction {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            // An unquoted `json(` never starts a window call.
            WindowFunction::Call(call) => pretty_call(&call.func_name, &call.args, true, arena),
            WindowFunction::CallAgg(call) => call.pretty_doc(arena),
        }
    }
}

impl PrettyDoc for WindowSpec {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let WindowSpec {
            existing_name,
            partition_by,
            order_by,
        } = self;
        let mut parts = vec![];
        if let Some(name) = existing_name {
            parts.push(name.pretty_doc(arena));
        }
        if !partition_by.is_empty() {
            parts.push(pretty_prefixed_doc(
                "PARTITION BY",
                pretty_list(partition_by, PRETTY_INDENT_MINOR_NEST, arena),
                arena,
            ));
        }
        if let Some(order_by) = order_by {
            parts.push(order_by.pretty_doc(arena));
        }
        let inner = arena.intersperse(parts, arena.space());
        arena
            .text("(")
            .append(inner)
            .append(arena.text(")"))
            .group()
    }
}

impl PrettyDoc for CallArg {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            CallArg::Star() => arena.text("*"),
            CallArg::Positional(arg) => arg.pretty_doc(arena),
            CallArg::PositionalType(ty) => ty.pretty_doc(arena),
            CallArg::Named(arg) => arg.pretty_doc(arena),
            CallArg::NamedType(CallArgNamedType { name, ty }) => pretty_seperated_doc(
                ":",
                [name.pretty_doc(arena), ty.pretty_doc(arena)],
                0,
                arena,
            ),
        }
    }
}

impl PrettyDoc for CallArgNamed {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let CallArgNamed { name, value } = self;
        let name = name.pretty_doc(arena);
        let value = value.pretty_doc(arena);
        pretty_seperated_doc(":", [name, value], 0, arena)
    }
}

impl PrettyDoc for SymbolPrimitive {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self.case {
            // a `"` inside a quoted identifier is written `""`
            CaseSensitivity::CaseSensitive => arena
                .text("\"")
                .append(arena.text(self.value.replace('"', "\"\"")))
                .append(arena.text("\"")),
            CaseSensitivity::CaseInsensitive => arena.text(self.value.as_str()),
        }
    }
}

impl PrettyDoc for FromClause {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        pretty_prefixed_expr("FROM", &self.source, PRETTY_INDENT_MINOR_NEST, arena)
    }
}

impl PrettyDoc for FromSource {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            FromSource::FromLet(fl) => fl.pretty_doc(arena),
            FromSource::Join(join) => join.pretty_doc(arena),
        }
    }
}

impl PrettyDoc for FromLet {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let FromLet {
            expr,
            kind,
            as_alias,
            at_alias,
            by_alias,
        } = self;

        let expr = expr.pretty_doc(arena);
        let as_alias = pretty_as_alias(as_alias.as_ref(), arena);
        let at_alias = pretty_at_alias(at_alias.as_ref(), arena);
        let by_alias = pretty_by_alias(by_alias.as_ref(), arena);
        let aliases: Vec<_> = [as_alias, at_alias, by_alias]
            .into_iter()
            .flatten()
            .collect();

        let clause = match kind {
            FromLetKind::Scan => expr,
            FromLetKind::Unpivot => pretty_prefixed_doc("UNPIVOT", expr, arena),
            FromLetKind::GraphTable => pretty_prefixed_doc("GRAPH_TABLE", expr, arena),
        };

        if aliases.is_empty() {
            clause
        } else {
            clause.append(arena.concat(aliases).group())
        }
        .group()
    }
}

impl PrettyDoc for Join {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let Join {
            kind,
            left,
            right,
            predicate,
        } = self;

        let arms = [left.as_ref(), right.as_ref()];
        let kw_join = match kind {
            JoinKind::Cross => " CROSS JOIN ",
            JoinKind::Inner => " INNER JOIN ",
            JoinKind::Left => " LEFT JOIN ",
            JoinKind::Right => " RIGHT JOIN ",
            JoinKind::Full => " FULL JOIN ",
        };

        match (kind, predicate) {
            (JoinKind::Cross, Some(_)) => {
                todo!("CROSS JOIN with predicate")
            }
            (JoinKind::Cross, None) => pretty_list(arms, 0, arena),
            (_, None) => pretty_seperated(kw_join, arms, 0, arena),
            (_, Some(pred)) => match &pred.node {
                JoinSpec::Natural => {
                    let kw = arena.text(" NATURAL").append(kw_join);
                    pretty_seperated(kw, arms, 0, arena)
                }
                JoinSpec::On(on) => {
                    let join = pretty_seperated(kw_join, arms, 0, arena);
                    let pred = arena
                        .softline()
                        .append(arena.text("ON"))
                        .append(arena.softline())
                        .append(on.pretty_doc(arena).nest(PRETTY_INDENT_MINOR_NEST));
                    join.append(pred)
                }
                JoinSpec::Using(using) => {
                    let join = pretty_seperated(kw_join, arms, 0, arena);
                    let using = pretty_list(using, PRETTY_INDENT_MINOR_NEST, arena);
                    let pred = arena
                        .softline()
                        .append(arena.text("USING"))
                        .append(arena.softline())
                        .append(using);
                    join.append(pred)
                }
            },
        }
        .group()
    }
}

impl PrettyDoc for Let {
    fn pretty_doc<'b, D, A>(&'b self, _arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        todo!("LET")
    }
}

impl PrettyDoc for WhereClause {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        pretty_prefixed_expr("WHERE", &self.expr, PRETTY_INDENT_MINOR_NEST, arena)
    }
}

impl PrettyDoc for GroupByExpr {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let GroupByExpr {
            strategy,
            keys,
            group_as_alias,
        } = self;

        let mut doc = match strategy {
            None => arena.text("GROUP"),
            Some(GroupingStrategy::GroupFull) => arena.text("GROUP ALL"),
            Some(GroupingStrategy::GroupPartial) => arena.text("GROUP PARTIAL"),
        };

        if !keys.is_empty() {
            doc = doc.append(arena.space()).append(arena.text("BY")).group();
            doc = doc.append(arena.softline()).append(pretty_list(
                keys,
                PRETTY_INDENT_MINOR_NEST,
                arena,
            ));
        }

        match group_as_alias {
            None => doc,
            Some(gas) => {
                let gas = pretty_source_as_alias("GROUP", Some(gas), arena);
                doc.append(gas)
            }
        }
        .group()
    }
}

impl PrettyDoc for GroupKey {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        pretty_source_as_alias(&self.expr, self.as_alias.as_ref(), arena)
            .unwrap_or_else(|| self.expr.pretty_doc(arena))
    }
}

impl PrettyDoc for HavingClause {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        pretty_prefixed_expr("HAVING", &self.expr, PRETTY_INDENT_MINOR_NEST, arena)
    }
}

impl PrettyDoc for OrderByExpr {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        if self.sort_specs.is_empty() {
            arena.text("ORDER BY PRESERVE")
        } else {
            pretty_prefixed_doc(
                "ORDER BY",
                pretty_list(&self.sort_specs, PRETTY_INDENT_MINOR_NEST, arena),
                arena,
            )
        }
        .group()
    }
}

impl PrettyDoc for SortSpec {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let SortSpec {
            expr,
            ordering_spec,
            null_ordering_spec,
        } = self;
        let mut doc = expr.pretty_doc(arena);
        if let Some(os) = ordering_spec {
            let os = arena.space().append(os.pretty_doc(arena)).group();
            doc = doc.append(os)
        };
        if let Some(nos) = null_ordering_spec {
            let nos = arena.space().append(nos.pretty_doc(arena)).group();
            doc = doc.append(nos)
        };

        doc.group()
    }
}

impl PrettyDoc for OrderingSpec {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        arena.text(match self {
            OrderingSpec::Asc => "ASC",
            OrderingSpec::Desc => "DESC",
        })
    }
}

impl PrettyDoc for NullOrderingSpec {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        arena.text(match self {
            NullOrderingSpec::First => "NULLS FIRST",
            NullOrderingSpec::Last => "NULLS LAST",
        })
    }
}

impl PrettyDoc for LimitOffsetClause {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let limit = self
            .limit
            .as_ref()
            .map(|l| pretty_prefixed_expr("LIMIT", l, PRETTY_INDENT_MINOR_NEST, arena));

        let offset = self
            .offset
            .as_ref()
            .map(|o| pretty_prefixed_expr("OFFSET", o, PRETTY_INDENT_MINOR_NEST, arena));

        match (limit, offset) {
            (None, None) => unreachable!(),
            (Some(limit), None) => limit,
            (None, Some(offset)) => offset,
            (Some(limit), Some(offset)) => limit.append(arena.softline()).append(offset),
        }
    }
}

fn case_branches<'b, D, A>(
    arena: &'b D,
    cases: &'b [ExprPair],
    default: &'b Option<Box<Expr>>,
) -> impl Iterator<Item = DocBuilder<'b, D, A>>
where
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone + 'b,
{
    cases
        .iter()
        .map(|ExprPair { first, second }| {
            let kw_when = arena.text("WHEN");
            let test = first.pretty_doc(arena);
            let kw_then = arena.text("THEN");
            let then = second.pretty_doc(arena);
            arena
                .intersperse([kw_when, test, kw_then, then], arena.space())
                .group()
        })
        .chain(
            default
                .iter()
                .map(|d| arena.text("ELSE ").append(d.pretty_doc(arena)).group()),
        )
}

fn pretty_prefixed_expr<'b, P, D, A>(
    annot: &'static str,
    expr: &'b P,
    nest: isize,
    arena: &'b D,
) -> DocBuilder<'b, D, A>
where
    P: PrettyDoc,
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    pretty_prefixed_doc(annot, expr.pretty_doc(arena).nest(nest), arena)
}

fn pretty_parenthesized_expr<'b, P, D, A>(
    expr: &'b P,
    nest: isize,
    arena: &'b D,
) -> DocBuilder<'b, D, A>
where
    P: PrettyDoc,
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    pretty_parenthesized_doc(expr.pretty_doc(arena).nest(nest), arena)
}

fn pretty_alias_helper<'b, D, A>(
    kw: &'static str,
    sym: Option<&'b SymbolPrimitive>,
    arena: &'b D,
) -> Option<DocBuilder<'b, D, A>>
where
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    sym.map(|sym| {
        arena
            .space()
            .append(arena.text(kw))
            .append(arena.space())
            .append(sym.pretty_doc(arena))
            .group()
    })
}

fn pretty_source_as_alias<'b, S, D, A>(
    source: &'b S,
    as_alias: Option<&'b SymbolPrimitive>,
    arena: &'b D,
) -> Option<DocBuilder<'b, D, A>>
where
    S: PrettyDoc + ?Sized,
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    pretty_as_alias(as_alias, arena).map(|alias| {
        let expr = source.pretty_doc(arena);
        arena.concat([expr, alias]).group()
    })
}

fn pretty_as_alias<'b, D, A>(
    sym: Option<&'b SymbolPrimitive>,
    arena: &'b D,
) -> Option<DocBuilder<'b, D, A>>
where
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    pretty_alias_helper("AS", sym, arena)
}

fn pretty_at_alias<'b, D, A>(
    sym: Option<&'b SymbolPrimitive>,
    arena: &'b D,
) -> Option<DocBuilder<'b, D, A>>
where
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    pretty_alias_helper("AT", sym, arena)
}

fn pretty_by_alias<'b, D, A>(
    sym: Option<&'b SymbolPrimitive>,
    arena: &'b D,
) -> Option<DocBuilder<'b, D, A>>
where
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    pretty_alias_helper("BY", sym, arena)
}

#[cfg(test)]
mod numeric_lit_print_tests {
    use super::*;
    use partiql_common::pretty::ToPretty;

    // A scale-0 exact numeric prints with a trailing `.`, as a scale-0 decimal does.
    #[test]
    fn scale_zero_numeric_prints_trailing_dot() {
        let lit = Lit::NumericLit(rust_decimal::Decimal::from(7));
        assert_eq!(lit.to_pretty_string(80).unwrap(), "7.");
    }
}

#[cfg(test)]
mod interval_qualifier_print_tests {
    use super::*;
    use partiql_common::pretty::ToPretty;

    fn print(q: IntervalQualifier) -> String {
        q.to_pretty_string(80).unwrap()
    }

    // A fractional seconds precision without a leading precision prints with the default
    // leading precision 2, as the syntax needs one before it.
    #[test]
    fn single_second_fractional_precision_only() {
        let q = IntervalQualifier::Single {
            field: DatetimeField::Second,
            precision: None,
            fractional_precision: Some(3),
        };
        assert_eq!(print(q), "SECOND(2, 3)");
    }

    #[test]
    fn single_field_precisions() {
        let single = |field, precision, fractional_precision| {
            print(IntervalQualifier::Single {
                field,
                precision,
                fractional_precision,
            })
        };
        assert_eq!(single(DatetimeField::Day, None, None), "DAY");
        assert_eq!(single(DatetimeField::Day, Some(5), None), "DAY(5)");
        assert_eq!(
            single(DatetimeField::Second, Some(4), Some(6)),
            "SECOND(4, 6)"
        );
    }

    // A precision that only SECOND takes is printed, not dropped, on any field: such a
    // qualifier prints text the parser rejects rather than a different qualifier.
    #[test]
    fn fractional_precision_on_other_fields_is_kept() {
        let q = IntervalQualifier::Single {
            field: DatetimeField::Day,
            precision: None,
            fractional_precision: Some(3),
        };
        assert_eq!(print(q), "DAY(2, 3)");
        let q = IntervalQualifier::Range {
            start: DatetimeField::Day,
            start_precision: None,
            end: DatetimeField::Hour,
            end_fractional_precision: Some(3),
        };
        assert_eq!(print(q), "DAY TO HOUR(3)");
    }

    #[test]
    fn range_precisions() {
        let q = IntervalQualifier::Range {
            start: DatetimeField::Day,
            start_precision: Some(3),
            end: DatetimeField::Second,
            end_fractional_precision: Some(6),
        };
        assert_eq!(print(q), "DAY(3) TO SECOND(6)");
        let q = IntervalQualifier::Range {
            start: DatetimeField::Year,
            start_precision: None,
            end: DatetimeField::Month,
            end_fractional_precision: None,
        };
        assert_eq!(print(q), "YEAR TO MONTH");
    }
}
