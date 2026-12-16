use crate::{Bag, DateTime, EdgeDirection, GElem, Graph, List, Tuple, Value};
use partiql_common::pretty::{
    pretty_prefixed_doc, pretty_seq, pretty_seq_doc, pretty_surrounded, PrettyDoc,
    PRETTY_INDENT_MINOR_NEST,
};
use pretty::{DocAllocator, DocBuilder};

impl PrettyDoc for Value {
    #[inline]
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            Value::Null => arena.text("NULL"),
            Value::Missing => arena.text("MISSING"),
            Value::Boolean(inner) => arena.text(inner.to_string()),
            Value::Integer(inner) => arena.text(inner.to_string()),
            Value::Real(inner) => arena.text(inner.0.to_string()),
            Value::Decimal(inner) => inner.pretty_doc(arena),
            Value::String(inner) => inner.pretty_doc(arena),
            Value::Blob(inner) => pretty_string(inner, arena),
            Value::DateTime(inner) => inner.pretty_doc(arena),
            Value::Interval(inner) => arena.text(inner.to_string()),
            Value::List(inner) => inner.pretty_doc(arena),
            Value::Bag(inner) => inner.pretty_doc(arena),
            Value::Tuple(inner) => inner.as_ref().pretty_doc(arena),
            Value::Graph(inner) => inner.pretty_doc(arena),
            Value::Variant(inner) => inner.pretty_doc(arena),
        }
    }
}

impl PrettyDoc for DateTime {
    #[inline]
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        match self {
            DateTime::Date(d) => pretty_prefixed_doc("DATE", format!("'{d:?}'"), arena),

            DateTime::Time(t) => pretty_prefixed_doc("TIME", format!("'{t:?}'"), arena),
            DateTime::TimeWithTz(t, tz) => {
                pretty_prefixed_doc("TIME WITH TIME ZONE", format!("'{t:?} {tz:?}'"), arena)
            }
            DateTime::Timestamp(dt) => pretty_prefixed_doc("TIMESTAMP", format!("'{dt:?}'"), arena),
            DateTime::TimestampWithTz(dt) => {
                pretty_prefixed_doc("TIMESTAMP WITH TIME ZONE", format!("'{dt:?}'"), arena)
            }
        }
    }
}

impl PrettyDoc for List {
    #[inline]
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        pretty_seq(self.iter(), "[", "]", ",", PRETTY_INDENT_MINOR_NEST, arena)
    }
}

impl PrettyDoc for Bag {
    #[inline]
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        pretty_seq(
            self.iter(),
            "<<",
            ">>",
            ",",
            PRETTY_INDENT_MINOR_NEST,
            arena,
        )
    }
}

impl PrettyDoc for Tuple {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let seq = self.pairs().map(|(k, v)| {
            let k = k.pretty_doc(arena);
            let v = v.pretty_doc(arena);
            let sep = arena.text(": ");

            k.append(sep).group().append(v).group()
        });
        pretty_seq_doc(seq, "{", None, "}", ",", PRETTY_INDENT_MINOR_NEST, arena)
    }
}

/// Prints a graph in the shape of the Ion `$graph::` literal, with labels sorted. Ids print as
/// quoted symbols and labels as strings.
impl PrettyDoc for Graph {
    fn pretty_doc<'b, D, A>(&'b self, arena: &'b D) -> DocBuilder<'b, D, A>
    where
        D: DocAllocator<'b, A>,
        D::Doc: Clone,
        A: Clone,
    {
        let Graph::Simple(g) = self;
        let symbol = |s: &str| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"));
        let labels = |e: &'b GElem| {
            let names: Vec<String> = g
                .label_names(e)
                .into_iter()
                .map(|l| format!("{:?}", l.unwrap_or("")))
                .collect();
            format!("labels: [{}]", names.join(", "))
        };
        let elem = |e: &'b GElem, ends: Option<String>| {
            let mut head = format!("{{id: {}, {}", symbol(&e.id), labels(e));
            if let Some(ends) = ends {
                head.push_str(", ends: ");
                head.push_str(&ends);
            }
            match &e.value {
                Some(v) => arena
                    .text(head)
                    .append(arena.text(", payload: "))
                    .append(v.pretty_doc(arena))
                    .append(arena.text("}")),
                None => arena.text(head).append(arena.text("}")),
            }
        };
        let (ends, _) = g.edge_ends();
        let node_id = |idx: usize| match g.nodes.get(idx) {
            Some(n) => symbol(&n.id),
            None => format!("<node #{idx}>"),
        };
        let nodes = g.nodes.iter().map(|n| elem(n, None));
        let edges = g.edges.iter().zip(ends).map(|(e, es)| {
            let ends = es
                .into_iter()
                .map(|(d, from, to)| {
                    let arrow = match d {
                        EdgeDirection::Directed => "->",
                        EdgeDirection::Undirected => "--",
                    };
                    format!("({} {arrow} {})", node_id(from), node_id(to))
                })
                .collect::<Vec<_>>()
                .join(" ");
            elem(e, Some(ends))
        });
        let nodes = pretty_seq_doc(nodes, "[", None, "]", ",", PRETTY_INDENT_MINOR_NEST, arena);
        let edges = pretty_seq_doc(edges, "[", None, "]", ",", PRETTY_INDENT_MINOR_NEST, arena);
        arena
            .text("$graph::{nodes: ")
            .append(nodes)
            .append(arena.text(", edges: "))
            .append(edges)
            .append(arena.text("}"))
            .group()
    }
}

fn pretty_string<'b, P, D, A>(contents: &'b P, arena: &'b D) -> DocBuilder<'b, D, A>
where
    P: PrettyDoc + 'b,
    D: DocAllocator<'b, A>,
    D::Doc: Clone,
    A: Clone,
{
    pretty_surrounded(contents, "'", "'", arena)
}
