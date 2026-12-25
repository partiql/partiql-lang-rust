//! Pretty printing of `CREATE PROPERTY GRAPH` and `DROP PROPERTY GRAPH`.
//!
//! The layout is canonical: `VERTEX` and `EDGE` for the synonyms, no `ARE`, and one element
//! table per line when the statement does not fit. The printed text parses back to the same
//! tree, up to node ids.

use crate::ast::*;
use partiql_common::pretty::{pretty_parenthesized_doc, PrettyDoc, PRETTY_INDENT_MINOR_NEST};
use pretty::{DocAllocator, DocBuilder};

/// `( a, b, c )` for a column name list.
fn column_list<'b, D, A>(columns: &'b [SymbolPrimitive], arena: &'b D) -> DocBuilder<'b, D, A>
where
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    let sep = arena.text(",").append(arena.softline());
    let cols = arena.intersperse(columns.iter().map(|c| c.pretty_doc(arena)), sep);
    pretty_parenthesized_doc(cols, arena)
}

/// `<keyword> ( <column list> )`, such as `KEY (id)`.
fn keyword_columns<'b, D, A>(
    keyword: &'static str,
    columns: &'b [SymbolPrimitive],
    arena: &'b D,
) -> DocBuilder<'b, D, A>
where
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    arena
        .text(keyword)
        .append(arena.space())
        .append(column_list(columns, arena))
}

/// `<kind> TABLES ( <element>, ... )`, one element per line when it does not fit.
fn element_tables<'b, D, A>(
    kind: &'static str,
    tables: &'b [AstNode<ElementTable>],
    arena: &'b D,
) -> DocBuilder<'b, D, A>
where
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    let sep = arena.text(",").append(arena.line());
    let elements = arena.intersperse(tables.iter().map(|t| t.pretty_doc(arena)), sep);
    arena
        .text(kind)
        .append(arena.space())
        .append(arena.text("TABLES"))
        .append(arena.space())
        .append(arena.text("("))
        .append(
            arena
                .line_()
                .append(elements)
                .nest(PRETTY_INDENT_MINOR_NEST),
        )
        .append(arena.line_())
        .append(arena.text(")"))
        .group()
}

impl PrettyDoc for CreatePropertyGraph {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let CreatePropertyGraph {
            name,
            vertex_tables,
            edge_tables,
        } = self;
        let head = arena
            .text("CREATE PROPERTY GRAPH")
            .append(arena.space())
            .append(name.pretty_doc(arena));
        // A graph without tables has no content (G921). The parser builds no edge tables
        // without vertex tables, but a hand-built tree can; its EDGE TABLES clause is printed,
        // so the text fails to parse rather than mean another graph.
        if vertex_tables.is_empty() && edge_tables.is_empty() {
            return head.group();
        }
        let mut clauses = vec![];
        if !vertex_tables.is_empty() {
            clauses.push(element_tables("VERTEX", vertex_tables, arena));
        }
        if !edge_tables.is_empty() {
            clauses.push(element_tables("EDGE", edge_tables, arena));
        }
        let body = arena
            .line()
            .append(arena.intersperse(clauses, arena.line()))
            .nest(PRETTY_INDENT_MINOR_NEST);
        head.append(body).group()
    }
}

impl PrettyDoc for DropPropertyGraph {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        pretty_drop("DROP PROPERTY GRAPH", &self.name, self.behavior, arena)
    }
}

/// `<drop> <name> [RESTRICT | CASCADE]`.
pub(super) fn pretty_drop<'b, D, A>(
    drop: &'static str,
    name: &'b SymbolPrimitive,
    behavior: Option<DropBehavior>,
    arena: &'b D,
) -> DocBuilder<'b, D, A>
where
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    let drop = arena
        .text(drop)
        .append(arena.space())
        .append(name.pretty_doc(arena));
    match behavior {
        Some(DropBehavior::Restrict) => drop.append(arena.space()).append("RESTRICT"),
        Some(DropBehavior::Cascade) => drop.append(arena.space()).append("CASCADE"),
        None => drop,
    }
    .group()
}

impl PrettyDoc for ElementTable {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let ElementTable {
            source,
            alias,
            key,
            ends,
            labels,
        } = self;
        let mut head = source.pretty_doc(arena);
        if let Some(alias) = alias {
            head = head
                .append(arena.space())
                .append(arena.text("AS"))
                .append(arena.space())
                .append(alias.pretty_doc(arena));
        }
        let mut parts = vec![head];
        if let Some(key) = key {
            parts.push(keyword_columns("KEY", key, arena));
        }
        if let Some(EdgeEnds {
            source,
            destination,
        }) = ends
        {
            parts.push(edge_end("SOURCE", source, arena));
            parts.push(edge_end("DESTINATION", destination, arena));
        }
        match labels {
            None => {}
            Some(ElementLabels::Properties(properties)) => parts.push(properties.pretty_doc(arena)),
            Some(ElementLabels::Labels(labels)) => {
                parts.extend(labels.iter().map(|l| l.pretty_doc(arena)));
            }
        }
        arena
            .intersperse(parts, arena.line())
            .nest(PRETTY_INDENT_MINOR_NEST)
            .group()
    }
}

/// `SOURCE [KEY (...) REFERENCES] <alias> [(...)]`, and the same for `DESTINATION`.
fn edge_end<'b, D, A>(keyword: &'static str, end: &'b EdgeEnd, arena: &'b D) -> DocBuilder<'b, D, A>
where
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    let EdgeEnd {
        key,
        alias,
        columns,
    } = end;
    let mut doc = arena.text(keyword).append(arena.space());
    if let Some(key) = key {
        doc = doc
            .append(keyword_columns("KEY", key, arena))
            .append(arena.space())
            .append(arena.text("REFERENCES"))
            .append(arena.space());
    }
    doc = doc.append(alias.pretty_doc(arena));
    if let Some(columns) = columns {
        doc = doc
            .append(arena.space())
            .append(column_list(columns, arena));
    }
    doc.group()
}

impl PrettyDoc for ElementTableSource {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            ElementTableSource::Table(name) => name.pretty_doc(arena),
            ElementTableSource::Subquery(query) => {
                pretty_parenthesized_doc(query.pretty_doc(arena), arena)
            }
        }
    }
}

impl PrettyDoc for LabelAndProperties {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let LabelAndProperties { label, properties } = self;
        let label = match label {
            Some(name) => arena
                .text("LABEL")
                .append(arena.space())
                .append(name.pretty_doc(arena)),
            None => arena.text("DEFAULT LABEL"),
        };
        match properties {
            Some(properties) => label
                .append(arena.line())
                .append(properties.pretty_doc(arena))
                .nest(PRETTY_INDENT_MINOR_NEST)
                .group(),
            None => label,
        }
    }
}

impl PrettyDoc for ElementProperties {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            ElementProperties::NoProperties => arena.text("NO PROPERTIES"),
            ElementProperties::AllColumns { except } => {
                let all = arena.text("PROPERTIES ALL COLUMNS");
                if except.is_empty() {
                    all
                } else {
                    all.append(arena.space())
                        .append(keyword_columns("EXCEPT", except, arena))
                        .group()
                }
            }
            ElementProperties::List(properties) => {
                let sep = arena.text(",").append(arena.line());
                let list = arena.intersperse(properties.iter().map(|p| p.pretty_doc(arena)), sep);
                arena
                    .text("PROPERTIES")
                    .append(arena.space())
                    .append(pretty_parenthesized_doc(
                        list.nest(PRETTY_INDENT_MINOR_NEST),
                        arena,
                    ))
                    .group()
            }
        }
    }
}

impl PrettyDoc for DerivedProperty {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let DerivedProperty { expr, name } = self;
        let expr = expr.pretty_doc(arena);
        match name {
            Some(name) => expr
                .append(arena.space())
                .append(arena.text("AS"))
                .append(arena.space())
                .append(name.pretty_doc(arena))
                .group(),
            None => expr,
        }
    }
}
