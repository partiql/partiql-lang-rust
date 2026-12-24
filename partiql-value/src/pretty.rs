use crate::{Bag, DateTime, EdgeDirection, GElemRef, Graph, List, Tuple, Value};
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
            // The `$json` Ion form. The JSON text writer is in `partiql-json`, which this crate can't use.
            Value::Json(inner) => arena.text(inner.to_string()),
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
        let g = match self {
            Graph::Simple(g) => g,
            Graph::Store(_) => return arena.text("<graph store>"),
        };
        let symbol = |s: &str| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"));
        let t = g.topology();
        let labels = |e: GElemRef| {
            let names: Vec<String> = t.label_names(e).map(|l| format!("{l:?}")).collect();
            format!("labels: [{}]", names.join(", "))
        };
        let elem = |e: GElemRef, ends: Option<String>| {
            let mut head = format!(
                "{{id: {}, {}",
                symbol(t.id(e).unwrap_or_default()),
                labels(e)
            );
            if let Some(ends) = ends {
                head.push_str(", ends: ");
                head.push_str(&ends);
            }
            match g.payload(e) {
                Some(v) => arena
                    .text(head)
                    .append(arena.text(", payload: "))
                    .append(v.pretty_doc(arena))
                    .append(arena.text("}")),
                None => arena.text(head).append(arena.text("}")),
            }
        };
        let node_id = |n| symbol(t.id(GElemRef::Node(n)).unwrap_or_default());
        let nodes = t.nodes().map(|n| elem(GElemRef::Node(n), None));
        let edges = t.edges().map(|e| {
            let ends = t.ends(e).map(|ends| {
                let arrow = match ends.direction {
                    EdgeDirection::Directed => "->",
                    EdgeDirection::Undirected => "--",
                };
                format!("({} {arrow} {})", node_id(ends.from), node_id(ends.to))
            });
            elem(GElemRef::Edge(e), Some(ends.unwrap_or_default()))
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
