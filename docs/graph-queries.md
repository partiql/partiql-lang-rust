# Graph queries

PartiQL Rust can query property graphs with `GRAPH_TABLE`, the graph table of SQL/PGQ
(ISO/IEC 9075-16). A query matches a pattern of nodes and edges in a graph value and returns
one row per match.

```sql
SELECT r.who, r.knows
FROM GRAPH_TABLE (g MATCH (a:Person) -[:Knows]-> (b:Person)
                  COLUMNS (a.name AS who, b.name AS knows)) AS r
```

To try them at a prompt, use [`pqlite`](../partiql-tools/PQLITE.md#two-minute-start), which makes a
graph from tables. [Explore a graph with pqlite](../partiql-tools/PQLITE-GRAPH.md) shows them in the
browser. From Rust, they run on `partiql-eval` and on `partiql-vm` (EXPERIMENTAL). This page
describes the `main` branch: `GRAPH_TABLE` evaluation and the APIs shown here are listed under
Unreleased in the [CHANGELOG](../CHANGELOG.md), and the 0.15 crates do not have them.

- [Graph values](#graph-values)
- [Build a graph](#build-a-graph)
- [Run a query](#run-a-query)
- [COLUMNS and the correlation name](#columns-and-the-correlation-name)
- [Labels](#labels)
- [Edge directions](#edge-directions)
- [WHERE clauses](#where-clauses)
- [Element functions and predicates](#element-functions-and-predicates)
- [Several path patterns](#several-path-patterns)
- [Match modes](#match-modes)
- [Path modes](#path-modes)
- [Quantifiers and path modes](#quantifiers-and-path-modes)
- [Path variables](#path-variables)
- [The work budget](#the-work-budget)
- [The `(g MATCH ...)` form](#the-g-match--form)
- [Common errors](#common-errors)
- [Coming soon](#coming-soon)

## Graph values

A graph is a PartiQL value, like a bag or a tuple. It has nodes and edges. Each node and each
edge has:

- an id, a string that is unique across all nodes and edges of the graph;
- a set of labels, which may be empty;
- an optional payload, any PartiQL value. A tuple payload holds the element's properties. With
  no payload or a payload that is not a tuple, the element has no properties. A property the
  element does not have is `MISSING` in `Permissive` mode. In `Strict` mode it is an error, as
  any PartiQL path step that finds no value is, even under `IS MISSING`. A `NULL` payload is the
  exception: every property of it is `NULL`, with no error in either mode.

An edge also has two end nodes. It is directed, from a source to a destination, or undirected.

The examples on this page use this graph. Alice, Bob and Carol are people. Carol is also an
admin. Seattle is a city. Edge `v1` has no label.

```text
alice --k1:Knows--> bob --k2:Knows--> carol
alice ---f1:Friend--- carol           (undirected)
alice --l1:LivesIn--> sea
carol --l2:LivesIn--> sea
bob   --v1--> sea                     (no label)
```

## Build a graph

A query reads a graph from a name in its environment. The examples bind the graph to the global
name `g`. You can build the graph from an Ion literal or in Rust code.

### From an Ion literal

The `partiql-extension-ion` crate decodes a `$graph::` Ion value into a graph:

```ion
$graph::{
  nodes: [
    { id: alice, labels: ["Person"], payload: { name: "Alice", age: 34 } },
    { id: bob, labels: ["Person"], payload: { name: "Bob", age: 29 } },
    { id: carol, labels: ["Person", "Admin"], payload: { name: "Carol" } },
    { id: sea, labels: ["City"], payload: { name: "Seattle" } },
  ],
  edges: [
    { id: k1, labels: ["Knows"], ends: (alice -> bob), payload: { since: 2019 } },
    { id: k2, labels: ["Knows"], ends: (bob -> carol), payload: { since: 2021 } },
    { id: f1, labels: ["Friend"], ends: (alice -- carol) },
    { id: l1, labels: ["LivesIn"], ends: (alice -> sea) },
    { id: l2, labels: ["LivesIn"], ends: (carol -> sea) },
    { id: v1, ends: (bob -> sea) },
  ],
}
```

Both `nodes` and `edges` are required, even when empty. Each element needs an `id`, a symbol
or a string. `labels` and `payload` are optional, and a payload may be `null` or
`$missing::null`; an element without one has no payload, which differs from both. `ends` is required on an edge and is one of:

- `(a -> b)`: a directed edge from `a` to `b`;
- `(a <- b)`: a directed edge from `b` to `a`;
- `(a -- b)`: an undirected edge.

Decode it with the PartiQL encoding of Ion:

```rust
use partiql_extension_ion::decode::{IonDecoderBuilder, IonDecoderConfig};
use partiql_extension_ion::Encoding;
use partiql_value::Value;

fn graph_from_ion(text: &str) -> Value {
    let reader = ion_rs::ReaderBuilder::new().build(text).expect("Ion text");
    let config = IonDecoderConfig::default().with_mode(Encoding::PartiqlEncodedAsIon);
    let mut values = IonDecoderBuilder::new(config).build(reader).expect("decoder");
    values.next().expect("one value").expect("a valid graph")
}
```

`ion_rs` here is the `ion-rs` crate at version 0.18, the version `partiql-extension-ion` reads
from. A literal that breaks the rules fails to decode, with a message that names elements by
position, never by id. For example, two nodes with one id give
`invalid graph: node 0 and node 1 have the same id`, and an edge to an unknown node gives
`invalid graph: edge 0 names an endpoint that is not a node`.

The PartiQL encoding of Ion also writes a graph, as a `$graph::` value in this shape that reads
back equal. Ids are written as symbols, labels sorted, and an element with no payload has no
`payload` field.

### With `GraphBuilder`

<!-- partiql/tests/graph_people.rs copies this graph. Keep the two in sync. -->

`GraphBuilder` in `partiql-value` builds the same graph in code. `build` checks the ids and the
edge ends and returns a `GraphBuildError`. Its messages name the ids, as in
`graph has two elements with id 'a'`.

```rust
use partiql_value::{tuple, EdgeDirection, Graph, GraphBuilder, Value};

fn people_graph() -> Value {
    use EdgeDirection::{Directed, Undirected};
    let props = |t| Some(Value::from(t));
    let graph = GraphBuilder::new()
        .node("alice", ["Person"], props(tuple![("name", "Alice"), ("age", 34)]))
        .node("bob", ["Person"], props(tuple![("name", "Bob"), ("age", 29)]))
        .node("carol", ["Person", "Admin"], props(tuple![("name", "Carol")]))
        .node("sea", ["City"], props(tuple![("name", "Seattle")]))
        .edge("k1", "alice", "bob", ["Knows"], props(tuple![("since", 2019)]), Directed)
        .edge("k2", "bob", "carol", ["Knows"], props(tuple![("since", 2021)]), Directed)
        .edge("f1", "alice", "carol", ["Friend"], None, Undirected)
        .edge("l1", "alice", "sea", ["LivesIn"], None, Directed)
        .edge("l2", "carol", "sea", ["LivesIn"], None, Directed)
        .edge("v1", "bob", "sea", Vec::<String>::new(), None, Directed)
        .build()
        .expect("a valid graph");
    Value::from(Graph::from(graph))
}
```

### With a graph store

An application whose graph is somewhere else, such as in its own tables, does not have to copy it
into a graph value. It implements `GraphStore` from the `partiql-graph-store` crate
(EXPERIMENTAL), and a query reads the nodes, edges and properties it needs through that. This
store has people, each with a name, and who knows whom:

<!-- partiql/tests/graph_store_example.rs copies this code. Keep the two in sync. -->

```rust
use partiql_graph_store::Elem::{Edge, Node};
use partiql_graph_store::{
    Adjacent, EdgeDirection, EdgeEnds, ElemKind, GraphStore, GraphStoreHandle, NoNative, PropRead,
    ScalarRef, StoreElem, StoreError,
};
use partiql_value::{Graph, Value};
use std::borrow::Cow;
use std::ops::ControlFlow;

/// People, by position, and who knows whom. An edge's key is its position too.
struct People {
    names: Vec<String>,
    knows: Vec<(u32, u32)>,
}

impl GraphStore for People {
    type Node = u32;
    type Edge = u32;
    type Label = u32;
    type Prop = u32;
    type Native = NoNative;

    fn node_count(&self) -> u64 {
        self.names.len() as u64
    }

    // Every node is a Person and every edge is a Knows, so one key does for both kinds.
    fn label(&self, name: &str, kind: ElemKind) -> Result<Option<u32>, StoreError> {
        let has = match kind {
            ElemKind::Node => name == "Person",
            ElemKind::Edge => name == "Knows",
        };
        Ok(has.then_some(0))
    }

    fn has_label(&self, _: StoreElem<Self>, _: u32) -> Result<bool, StoreError> {
        Ok(true)
    }

    fn has_any_label(&self, _: StoreElem<Self>) -> Result<bool, StoreError> {
        Ok(true)
    }

    fn prop(&self, name: &str) -> Result<Option<u32>, StoreError> {
        Ok((name == "name").then_some(0))
    }

    fn for_each_prop_name<F>(&self, mut f: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, u32) -> ControlFlow<()>,
    {
        let _ = f("name", 0);
        Ok(())
    }

    fn ends(&self, edge: u32) -> Result<EdgeEnds<u32>, StoreError> {
        let (from, to) = *self.knows.get(edge as usize).ok_or(StoreError::Failed)?;
        Ok(EdgeEnds {
            from,
            to,
            direction: EdgeDirection::Directed,
        })
    }

    fn for_each_node<F>(&self, f: F) -> Result<(), StoreError>
    where
        F: FnMut(u32) -> ControlFlow<()>,
    {
        let _ = (0..self.names.len() as u32).try_for_each(f);
        Ok(())
    }

    fn for_each_neighbor<F>(
        &self,
        node: u32,
        dir: Adjacent,
        _: Option<u32>,
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(u32, u32) -> ControlFlow<()>,
    {
        for (edge, (from, to)) in (0..).zip(&self.knows) {
            let other = match dir {
                Adjacent::Out if *from == node => *to,
                Adjacent::In if *to == node => *from,
                _ => continue,
            };
            if f(edge, other).is_break() {
                break;
            }
        }
        Ok(())
    }

    fn read(&self, elem: StoreElem<Self>, _: u32) -> Result<PropRead<'_, NoNative>, StoreError> {
        Ok(match elem {
            Node(n) => PropRead::Scalar(ScalarRef::Str(Cow::Borrowed(&self.names[n as usize]))),
            Edge(_) => PropRead::Missing,
        })
    }

    fn for_each_prop<F>(&self, elem: StoreElem<Self>, mut f: F) -> Result<(), StoreError>
    where
        F: FnMut(&str, PropRead<'_, NoNative>) -> ControlFlow<()>,
    {
        if let Node(_) = elem {
            let _ = f("name", self.read(elem, 0)?);
        }
        Ok(())
    }

    fn element_id(&self, elem: StoreElem<Self>) -> Result<Cow<'_, str>, StoreError> {
        Ok(Cow::Owned(match elem {
            Node(n) => format!("person {n}"),
            Edge(e) => format!("knows {e}"),
        }))
    }
}

fn people_store() -> Value {
    let names = ["Alice", "Bob", "Carol"].map(String::from).to_vec();
    let store = People {
        names,
        knows: vec![(0, 1), (1, 2)],
    };
    Value::from(Graph::Store(GraphStoreHandle::new(store)))
}
```

Bind the value like any graph. The rules a store must keep are in the documentation of
`GraphStore`. A query checks only some of them, and a store that breaks another gives wrong rows
with no error. `check_store`, behind the crate's `testkit` feature, checks them all over a small
graph, so call it in a test of your store.

A query over a store differs from one over a graph value in these ways:

- Looking up an unquoted property name charges one unit of the
  [work budget](#the-work-budget) for each property name in the store, each time the match runs. A quoted
  name charges nothing.
- A store equals only itself, for `=` and for `DISTINCT`. Two stores with the same content are
  not equal.
- A store may answer `property = literal` from an index of its own (`GraphStore::seed`). A query
  asks it only in `Permissive` mode, for a `WHERE` that is that one comparison. The match then
  charges only for the nodes the index gives.
- A store may keep a list of the nodes of each label (`GraphStore::for_each_labeled_node`). A first
  node with one label then reads only that list and charges only for its nodes. The match does not test
  their labels, so the list must be exact and in the order of `for_each_node`. `check_store` checks it.
- A store that fails stops the query with an error in both modes.
- A store cannot be written as Ion, and prints as `<graph store>`.

## Run a query

Bind the graph to a name in the evaluation context, then parse, plan and evaluate as usual:

```rust
use partiql_catalog::catalog::PartiqlCatalog;
use partiql_catalog::context::SystemContext;
use partiql_eval::eval::BasicContext;
use partiql_eval::plan::{EvaluationMode, EvaluatorPlanner};
use partiql_logical_planner::LogicalPlanner;
use partiql_parser::Parser;
use partiql_value::{tuple, DateTime, Value};

fn run(query: &str, graph: Value) -> Value {
    let catalog = PartiqlCatalog::default().to_shared_catalog();
    let parsed = Parser::default().parse(query).expect("parse");
    let logical = LogicalPlanner::new(&catalog).lower(&parsed).expect("lower");
    let plan = EvaluatorPlanner::new(EvaluationMode::Strict, &catalog)
        .compile(&logical)
        .expect("compile");

    // The graph is the global `g`.
    let sys = SystemContext { now: DateTime::from_system_now_utc() };
    let ctx = BasicContext::new(tuple![("g", graph)].into(), sys);
    plan.execute(&ctx).expect("evaluate").result
}
```

`run` uses `Strict` mode. A few examples below read a property that some element does not
have. They say so, and give their rows in `Permissive` mode only.

The bytecode engine, `partiql-vm`, runs the same queries with the same matcher, so it gives
the same rows and spends the same graph work, except in an `EXISTS`, `IN` or join that it runs
as a hash join (see [the budget](#the-work-budget)). Register the graph as a catalog object that is
a single value, and set the budget with `ExecutionContext::with_max_graph_bindings`. pqlite
runs graph queries this way. One gap of the VM that is not about graphs remains: a name that neither
the pattern nor the catalog declares is an error in the VM, and in partiql-eval MISSING, or an error in `Strict` mode.

A first query lists the people:

```sql
SELECT r.name FROM GRAPH_TABLE (g MATCH (p:Person) COLUMNS (p.name AS name)) AS r
```

```text
<< { 'name': 'Alice' }, { 'name': 'Bob' }, { 'name': 'Carol' } >>
```

`(p:Person)` is a node pattern. It declares the element variable `p` and matches nodes with the
label `Person`. An edge pattern such as `-[k:Knows]->` declares an edge variable:

```sql
SELECT *
FROM GRAPH_TABLE (g MATCH (a:Person) -[k:Knows]-> (b:Person)
                  COLUMNS (a.name AS who, b.name AS knows, k.since AS since)) AS r
```

```text
<<
  { 'who': 'Alice', 'knows': 'Bob', 'since': 2019 },
  { 'who': 'Bob', 'knows': 'Carol', 'since': 2021 }
>>
```

Matches have no order (SQL/PGQ §9.1), so the result is a bag. Your rows may come in another
order than the rows on this page.

The graph can also come from an earlier `FROM` item, as in `t.gr` here:

```sql
SELECT r.n FROM << {'gr': g} >> AS t, GRAPH_TABLE (t.gr MATCH (c:City) COLUMNS (c.name AS n)) AS r
```

```text
<< { 'n': 'Seattle' } >>
```

## COLUMNS and the correlation name

`COLUMNS` lists the output columns, one row per match (SQL/PGQ §7.1). Each item is an expression
with a name:

- `p.name AS name` names the column explicitly.
- A property reference such as `p.name` alone names its column after the property, `name`.
- Any other expression needs `AS`.

```sql
SELECT * FROM GRAPH_TABLE (g MATCH (p:Person) COLUMNS (p.name, p.age, p.name || '!' AS shout)) AS r
```

```text
<<
  { 'name': 'Bob', 'age': 29, 'shout': 'Bob!' },
  { 'name': 'Alice', 'age': 34, 'shout': 'Alice!' },
  { 'name': 'Carol', 'shout': 'Carol!' }
>>
```

Carol has no `age`, so in `Permissive` mode `p.age` is `MISSING` and her row has no `age`
column. In `Strict` mode the query fails with
``Illegal State: path step `.age` found no value in a value of type `STRUCT` ``. SQL/PGQ gives
`NULL` here. PartiQL Rust gives `MISSING`, the same as path access on a tuple elsewhere in
PartiQL. A property that is present with the value `NULL` stays `NULL`.

In `COLUMNS` and in `WHERE`, an element variable can only appear in a property reference such as
`p.name` or as an argument of an element function. The variables are not visible outside
`GRAPH_TABLE`. Only the columns are.

`AS r` names the result. `AS` is optional, and so is the name:

```sql
SELECT r.name FROM GRAPH_TABLE (g MATCH (p:Person) COLUMNS (p.name AS name)) r
SELECT name FROM GRAPH_TABLE (g MATCH (p:Person) COLUMNS (p.name AS name))
```

Both give the same rows as the first query. You may also write `ONE ROW PER MATCH` before
`COLUMNS`. It is the default.

## Labels

A label expression after `:` or `IS` filters elements by their labels (SQL/PGQ §9.4):

| Pattern | Matches | Result |
|---|---|---|
| `(x)` | every node | `<< 'Alice', 'Bob', 'Carol', 'Seattle' >>` |
| `(x:Person & Admin)` | nodes with both labels | `<< 'Carol' >>` |
| `(x:Admin \| City)` | nodes with either label | `<< 'Carol', 'Seattle' >>` |
| `(x IS Admin \| City)` | the same; `IS` is the same as `:` | `<< 'Carol', 'Seattle' >>` |
| `(x:!Person)` | nodes without the label | `<< 'Seattle' >>` |

Each row comes from `SELECT VALUE r.n FROM GRAPH_TABLE (g MATCH <pattern> COLUMNS (x.name AS n)) AS r`.
Group label expressions with parentheses, as in `(x:(Admin | City) & !Person)`.

Labels compare by their exact text, case included, whether quoted or not. This differs from
variable and property names, where an unquoted name ignores case. So `(x:person)` matches no
node of this graph, and `(x:"Person")` matches the same nodes as `(x:Person)`. This rule may
change in a later release.

The wildcard `%` matches an element with at least one label, and `!%` matches an element with
none. Edge `v1` has no label:

```sql
SELECT VALUE r.id FROM GRAPH_TABLE (g MATCH () -[e:%]-> () COLUMNS (ELEMENT_ID(e) AS id)) AS r
```

```text
<< 'k1', 'k2', 'l1', 'l2' >>
```

```sql
SELECT VALUE r.id FROM GRAPH_TABLE (g MATCH () -[e:!%]-> () COLUMNS (ELEMENT_ID(e) AS id)) AS r
```

```text
<< 'v1' >>
```

`()` is a node pattern with no variable and no label. It matches any node.

## Edge directions

An edge pattern's arrows say which edges it matches:

| Edge pattern | Short form | Matches |
|---|---|---|
| `-[e]->` | `->` | directed edges, left to right |
| `<-[e]-` | `<-` | directed edges, right to left |
| `~[e]~` | `~` | undirected edges |
| `<~[e]~` | `<~` | undirected edges, or directed right to left |
| `~[e]~>` | `~>` | undirected edges, or directed left to right |
| `<-[e]->` | `<->` | directed edges in either direction |
| `-[e]-` | `-` | any edge |

The short forms have no variable and no label. For example, the edges at Alice:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH (a WHERE a.name = 'Alice') -[e]- (b)
                           COLUMNS (ELEMENT_ID(e) AS e, b.name AS b)) AS r
```

```text
<<
  { 'e': 'k1', 'b': 'Bob' },
  { 'e': 'f1', 'b': 'Carol' },
  { 'e': 'l1', 'b': 'Seattle' }
>>
```

With `~[e]~` in place of `-[e]-`, only the undirected edge matches:

```text
<< { 'e': 'f1', 'b': 'Carol' } >>
```

## WHERE clauses

A `WHERE` inside a node or edge pattern filters that element. This query reads Carol's `age`,
which she does not have, so it gives these rows in `Permissive` mode and fails in `Strict` mode:

```sql
SELECT *
FROM GRAPH_TABLE (g MATCH (a:Person WHERE a.age > 30) -[k:Knows WHERE k.since < 2020]-> (b)
                  COLUMNS (a.name AS a, b.name AS b)) AS r
```

```text
<< { 'a': 'Alice', 'b': 'Bob' } >>
```

The `WHERE` after the whole pattern, before `COLUMNS`, can read every variable:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH (a:Person) -[k:Knows]-> (b) WHERE k.since > a.age COLUMNS (a.name AS a)) AS r
```

```text
<< { 'a': 'Alice' }, { 'a': 'Bob' } >>
```

So can a `WHERE` inside the pattern, on an element or on a part in parentheses. This is the same
query:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH (a:Person) -[k:Knows WHERE k.since > a.age]-> (b) COLUMNS (a.name AS a)) AS r
```

Under a [quantifier](#quantifiers-and-path-modes), a `WHERE` has to be true in each repetition.
Here each edge of a longer path needs a `since` above Alice's `age`, the `age` of the first node, not
Bob's:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH (a:Person WHERE a.name = 'Alice') -[k:Knows WHERE k.since > a.age]->{1,2} (b)
                           COLUMNS (b.name AS b)) AS r
```

```text
<< { 'b': 'Bob' }, { 'b': 'Carol' } >>
```

A `WHERE` inside the pattern can read only single elements from outside it. A variable declared
under a quantifier elsewhere is a list there, and is an error. A path pattern with a
[search prefix](#search-prefixes) can read only its own variables.

A `WHERE` can read an earlier `FROM` item. A name in a pattern that no variable has, such as `k`, is a
column of such an item, also when an element has a property `k`: write `x.k` for the property. So a
`GRAPH_TABLE` can run once per row:

```sql
SELECT t.who, r.knows
FROM << {'who': 'Alice'}, {'who': 'Bob'} >> AS t,
     GRAPH_TABLE (g MATCH (a WHERE a.name = t.who) -[:Knows]-> (b) COLUMNS (b.name AS knows)) AS r
```

```text
<< { 'who': 'Alice', 'knows': 'Bob' }, { 'who': 'Bob', 'knows': 'Carol' } >>
```

### Finding the start of a path

A path whose first node has one `WHERE` of the form `a.key = literal` or
`ELEMENT_ID(a) = literal`, with an integer or string literal, can find its start in an index
instead of testing every node. The equality can also be one conjunct of an `AND`, when every
other conjunct is a test that cannot raise an error: a boolean, `NULL` or `MISSING` literal, `a IS LABELED L`,
`PROPERTY_EXISTS(a, key)`, `ELEMENT_ID(a)` compared with a literal (ordered comparisons with a
string literal only), or `NOT`, `AND` and `OR` of these. A conjunct that compares a property,
such as `a.w > 3`, keeps the scan. So does a `WHERE` that compares with a column of an earlier
`FROM` item, such as `a.name = t.who` above, since the value is not a literal. The index is
built the second time any plan starts such a path over the same graph value, and the graph value
keeps it, so a query that runs more than once, a new plan of it, or a query that runs once per row
of an earlier `FROM` item gains from it. The results, the errors and the work budget are the same
either way. The first node may have a label expression, as in `(a:Person WHERE a.id = 4)`: the path
tests it on the nodes the index gives. A graph value keeps the indexes of at most 16 reads per
mode, and frees them when the value is dropped. A read past that, or of a property name longer than
1,024 bytes, scans. All of this holds for the `(g MATCH ...)` form too. There a first node whose
`WHERE` reads another variable or a whole payload also scans.

Here the `GRAPH_TABLE` runs once per row of `t`, and from the second row on, its start comes from
the index of `name`:

```sql
SELECT t.n, r.knows
FROM << {'n': 1}, {'n': 2} >> AS t,
     GRAPH_TABLE (g MATCH (a WHERE a.name = 'Alice') -[:Knows]-> (b) COLUMNS (b.name AS knows)) AS r
```

```text
<< { 'n': 1, 'knows': 'Bob' }, { 'n': 2, 'knows': 'Bob' } >>
```

The index is used only if every node of the graph, whatever its label, gives the same kind of value
as the literal, or `NULL`, or no value at all. In `Strict` mode every node must have the property.
Otherwise the path tests every node, or every node of its label.

## Element functions and predicates

These take element variables as arguments. They work in `COLUMNS` and in the `WHERE` clauses of
a `GRAPH_TABLE`.

| Function or predicate | Result | SQL/PGQ |
|---|---|---|
| `ELEMENT_ID(x)` | the element's id, a string | §6.6 |
| `x IS [NOT] LABELED <label expression>` | whether `x` has the labels | §8.3 |
| `SAME(x, y, ...)` | whether all the arguments are the same element | §8.5 |
| `ALL_DIFFERENT(x, y, ...)` | whether no two arguments are the same element | §8.6 |
| `PROPERTY_EXISTS(x, name)` | whether `x` has the property, whatever its value | §8.8 |
| `e IS [NOT] DIRECTED` | whether edge `e` is directed | §8.2 |
| `x IS [NOT] SOURCE OF e` | whether node `x` is the source of edge `e` | §8.4 |
| `x IS [NOT] DESTINATION OF e` | whether node `x` is the destination of edge `e` | §8.4 |

### ELEMENT_ID

```sql
SELECT * FROM GRAPH_TABLE (g MATCH (a:Person) -[k:Knows]-> (b)
                           COLUMNS (ELEMENT_ID(a) AS a, ELEMENT_ID(k) AS k)) AS r
```

```text
<< { 'a': 'alice', 'k': 'k1' }, { 'a': 'bob', 'k': 'k2' } >>
```

### IS LABELED

`IS LABELED` takes the same label expressions as a pattern.

```sql
SELECT * FROM GRAPH_TABLE (g MATCH (p:Person) COLUMNS (p.name AS name, p IS LABELED Admin AS admin)) AS r
```

```text
<<
  { 'name': 'Alice', 'admin': false },
  { 'name': 'Bob', 'admin': false },
  { 'name': 'Carol', 'admin': true }
>>
```

### SAME and ALL_DIFFERENT

Both take two or more element variables.

```sql
SELECT *
FROM GRAPH_TABLE (g MATCH (a:Person) ~[f]~ (b) ~[h]~ (c)
                  COLUMNS (a.name AS a, c.name AS c,
                           SAME(a, c) AS a_is_c, ALL_DIFFERENT(a, b, c) AS no_repeats)) AS r
```

```text
<<
  { 'a': 'Alice', 'c': 'Alice', 'a_is_c': true, 'no_repeats': false },
  { 'a': 'Carol', 'c': 'Carol', 'a_is_c': true, 'no_repeats': false }
>>
```

The only undirected edge is `f1`, so each match goes over it and back.

### PROPERTY_EXISTS

The second argument is a property name, not a string. An unquoted name ignores case, as in a
path such as `p.age`.

```sql
SELECT * FROM GRAPH_TABLE (g MATCH (p:Person) COLUMNS (p.name AS name, PROPERTY_EXISTS(p, age) AS has_age)) AS r
```

```text
<<
  { 'name': 'Carol', 'has_age': false },
  { 'name': 'Alice', 'has_age': true },
  { 'name': 'Bob', 'has_age': true }
>>
```

### IS DIRECTED, IS SOURCE OF and IS DESTINATION OF

```sql
SELECT *
FROM GRAPH_TABLE (g MATCH (a WHERE a.name = 'Alice') -[e]- (b)
                  COLUMNS (ELEMENT_ID(e) AS e, e IS DIRECTED AS is_directed,
                           a IS SOURCE OF e AS src, a IS DESTINATION OF e AS dst)) AS r
```

```text
<<
  { 'e': 'f1', 'is_directed': false, 'src': false, 'dst': false },
  { 'e': 'k1', 'is_directed': true, 'src': true, 'dst': false },
  { 'e': 'l1', 'is_directed': true, 'src': true, 'dst': false }
>>
```

An undirected edge has no source and no destination. In a `WHERE`:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH (a WHERE a.name = 'Bob') -[e]- (b) WHERE a IS DESTINATION OF e
                           COLUMNS (ELEMENT_ID(e) AS e, b.name AS b)) AS r
```

```text
<< { 'e': 'k1', 'b': 'Alice' } >>
```

## Several path patterns

`MATCH` takes several path patterns, separated by commas. Each is matched on its own, and the
results are joined on the variables they share (SQL/PGQ §4.7.6). Here `a` is in both:

```sql
SELECT *
FROM GRAPH_TABLE (g MATCH (a:Person) -[:Knows]-> (b), (a) -[:LivesIn]-> (c:City)
                  COLUMNS (a.name AS person, b.name AS knows, c.name AS city)) AS r
```

```text
<< { 'person': 'Alice', 'knows': 'Bob', 'city': 'Seattle' } >>
```

The `WHERE` after the last path pattern sees the variables of all of them:

```sql
SELECT *
FROM GRAPH_TABLE (g MATCH (a:Person) -[:LivesIn]-> (c), (b:Person) -[:LivesIn]-> (c)
                  WHERE a.name < b.name
                  COLUMNS (a.name AS a, b.name AS b, c.name AS city)) AS r
```

```text
<< { 'a': 'Alice', 'b': 'Carol', 'city': 'Seattle' } >>
```

Path patterns that share no variable give every combination of their matches, a cross
product. Write them with care: the work grows with the product of the match counts. See
[the work budget](#the-work-budget).

## Match modes

A match mode after `MATCH` says whether a match may bind the same element twice (SQL/PGQ
§10.4):

- `REPEATABLE ELEMENTS`, the default: a match may bind the same node or edge more than once.
- `DIFFERENT EDGES`: no edge is bound twice in one match. This includes edges with no variable
  and edges in different path patterns. Nodes may still repeat.

Two steps from Alice along any edge go back to Alice three ways, once over each of her edges:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH (a WHERE a.name = 'Alice') - (b) - (c) COLUMNS (b.name AS b, c.name AS c)) AS r
```

```text
<<
  { 'b': 'Bob', 'c': 'Alice' },
  { 'b': 'Bob', 'c': 'Carol' },
  { 'b': 'Bob', 'c': 'Seattle' },
  { 'b': 'Carol', 'c': 'Alice' },
  { 'b': 'Carol', 'c': 'Bob' },
  { 'b': 'Carol', 'c': 'Seattle' },
  { 'b': 'Seattle', 'c': 'Alice' },
  { 'b': 'Seattle', 'c': 'Bob' },
  { 'b': 'Seattle', 'c': 'Carol' }
>>
```

With `MATCH DIFFERENT EDGES`, the second step cannot reuse the first edge:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH DIFFERENT EDGES (a WHERE a.name = 'Alice') - (b) - (c)
                           COLUMNS (b.name AS b, c.name AS c)) AS r
```

```text
<<
  { 'b': 'Bob', 'c': 'Carol' },
  { 'b': 'Bob', 'c': 'Seattle' },
  { 'b': 'Carol', 'c': 'Bob' },
  { 'b': 'Carol', 'c': 'Seattle' },
  { 'b': 'Seattle', 'c': 'Bob' },
  { 'b': 'Seattle', 'c': 'Carol' }
>>
```

## Path modes

A path mode before a path pattern says which elements a match of that path may repeat
(SQL/PGQ §4.7.7):

- `WALK`, the default: nodes and edges may repeat.
- `TRAIL`: no edge repeats.
- `ACYCLIC`: no node repeats.
- `SIMPLE`: no node repeats, except that the last node may be the first.

This section covers path patterns without quantifiers. For path modes with quantifiers, and
for a path mode on part of a pattern, see
[Quantifiers and path modes](#quantifiers-and-path-modes).

Three steps from Alice along any edge give a different number of matches in each mode. The
table comes from this query with `TRAIL` replaced by each mode:

```sql
SELECT COUNT(*) AS n
FROM GRAPH_TABLE (g MATCH TRAIL (a WHERE a.name = 'Alice') - (b) - (c) - (d) COLUMNS (1 AS k)) AS r
```

| Path mode | `n` |
|---|---|
| `WALK` | 27 |
| `TRAIL` | 12 |
| `ACYCLIC` | 6 |
| `SIMPLE` | 12 |

`TRAIL` and `SIMPLE` agree here: both keep the 6 acyclic paths and the 6 that return to Alice.
They differ on the two-step paths in the [WALK](#walk) and [SIMPLE](#simple) examples, which go
out and back over one edge: `SIMPLE` keeps them and `TRAIL` does not.

### WALK

Two steps from Alice and back to Alice go out and back over each of her edges:

```sql
SELECT *
FROM GRAPH_TABLE (g MATCH WALK (a WHERE a.name = 'Alice') -[e]- (b) -[f]- (c) WHERE SAME(a, c)
                  COLUMNS (ELEMENT_ID(e) AS e, ELEMENT_ID(f) AS f)) AS r
```

```text
<<
  { 'e': 'f1', 'f': 'f1' },
  { 'e': 'k1', 'f': 'k1' },
  { 'e': 'l1', 'f': 'l1' }
>>
```

### TRAIL

With `TRAIL`, the query above returns `<<  >>`, since each match uses one edge twice. Three
steps can come back to Alice without a repeated edge:

```sql
SELECT *
FROM GRAPH_TABLE (g MATCH TRAIL (a WHERE a.name = 'Alice') - (b) - (c) - (d) WHERE SAME(a, d)
                  COLUMNS (b.name AS b, c.name AS c)) AS r
```

```text
<<
  { 'b': 'Carol', 'c': 'Seattle' },
  { 'b': 'Carol', 'c': 'Bob' },
  { 'b': 'Bob', 'c': 'Carol' },
  { 'b': 'Bob', 'c': 'Seattle' },
  { 'b': 'Seattle', 'c': 'Carol' },
  { 'b': 'Seattle', 'c': 'Bob' }
>>
```

### ACYCLIC

With `ACYCLIC`, the `TRAIL` query returns `<<  >>`, since each match visits Alice twice. Three
steps from Alice with no repeated node visit every node once:

```sql
SELECT *
FROM GRAPH_TABLE (g MATCH ACYCLIC (a WHERE a.name = 'Alice') - (b) - (c) - (d)
                  COLUMNS (b.name AS b, c.name AS c, d.name AS d)) AS r
```

```text
<<
  { 'b': 'Carol', 'c': 'Seattle', 'd': 'Bob' },
  { 'b': 'Carol', 'c': 'Bob', 'd': 'Seattle' },
  { 'b': 'Bob', 'c': 'Carol', 'd': 'Seattle' },
  { 'b': 'Bob', 'c': 'Seattle', 'd': 'Carol' },
  { 'b': 'Seattle', 'c': 'Carol', 'd': 'Bob' },
  { 'b': 'Seattle', 'c': 'Bob', 'd': 'Carol' }
>>
```

### SIMPLE

`SIMPLE` allows a path that ends where it starts. With `SIMPLE`, the `TRAIL` query returns the
same six rows. `SIMPLE` lets the last node be the first and does not check edges, so the `WALK`
query also keeps its rows:

```sql
SELECT *
FROM GRAPH_TABLE (g MATCH SIMPLE (a WHERE a.name = 'Alice') -[e]- (b) -[f]- (c) WHERE SAME(a, c)
                  COLUMNS (ELEMENT_ID(e) AS e, ELEMENT_ID(f) AS f)) AS r
```

```text
<<
  { 'e': 'f1', 'f': 'f1' },
  { 'e': 'k1', 'f': 'k1' },
  { 'e': 'l1', 'f': 'l1' }
>>
```

### Writing a path mode

You may write `PATH` or `PATHS` after the mode, as in `TRAIL PATH`. Each path pattern has its
own mode, as in `MATCH TRAIL (a) - (b), ACYCLIC (b) - (c)`, and each mode checks only its own
pattern. In one `ACYCLIC` pattern, two steps from Alice cannot come back to her:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH ACYCLIC (a WHERE a.name = 'Alice') - (b) - (c) WHERE SAME(a, c)
                           COLUMNS (b.name AS b)) AS r
```

```text
<<  >>
```

With two `ACYCLIC` patterns that share `b`, each mode checks one step, so the second step may
end at Alice:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH ACYCLIC (a WHERE a.name = 'Alice') - (b), ACYCLIC (b) - (c) WHERE SAME(a, c)
                           COLUMNS (b.name AS b)) AS r
```

```text
<< { 'b': 'Carol' }, { 'b': 'Bob' }, { 'b': 'Seattle' } >>
```

A path mode works the same way in the `(g MATCH ...)` form:

```sql
SELECT b.name AS b, c.name AS c
FROM (g MATCH TRAIL (a WHERE a.name = 'Alice') - (b) - (c) - (d) WHERE a.name = d.name)
```

```text
<<
  { 'b': 'Carol', 'c': 'Seattle' },
  { 'b': 'Carol', 'c': 'Bob' },
  { 'b': 'Bob', 'c': 'Carol' },
  { 'b': 'Bob', 'c': 'Seattle' },
  { 'b': 'Seattle', 'c': 'Carol' },
  { 'b': 'Seattle', 'c': 'Bob' }
>>
```

The element function `SAME` is not allowed in this form, so `a.name = d.name` takes its place.
It finds the same matches as the `TRAIL` example because no two nodes of this graph share a
name.

`ALL M` is the same as the mode `M`, so `ALL TRAIL` is `TRAIL`. `KEEP M` after the path
patterns applies `M` to each of them, as in `MATCH (a) -> (b), (b) -> (c) KEEP TRAIL`, and a
path pattern's own mode still applies inside it.

## Quantifiers and path modes

A quantifier after an edge pattern or a parenthesized path repeats it (SQL/PGQ §10.7):
`{m,n}` repeats it from `m` to `n` times, `{n}` exactly `n` times, and `{,n}` up to `n` times.
`*`, `+` and `{m,}` have no upper bound. Every bound is at most 1,000.

From Alice, one or two `Knows` edges reach Bob and Carol:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH (a WHERE a.name = 'Alice') -[:Knows]->{1,2} (b) COLUMNS (b.name AS b)) AS r
```

```text
<< { 'b': 'Bob' }, { 'b': 'Carol' } >>
```

Zero repetitions bind the nodes on both sides to one node, so `{,1}` also finds Alice herself:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH (a WHERE a.name = 'Alice') -[:Knows]->{,1} (b) COLUMNS (b.name AS b)) AS r
```

```text
<< { 'b': 'Alice' }, { 'b': 'Bob' } >>
```

The [path modes](#path-modes) apply to quantified paths too. An unbounded quantifier needs
`TRAIL`, `ACYCLIC` or `SIMPLE` before the path pattern, or around the quantified part,
`MATCH DIFFERENT EDGES`, or a [search prefix](#search-prefixes), so that the search ends:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH TRAIL (a WHERE a.name = 'Alice') -[:Knows]->* (b) COLUMNS (b.name AS b)) AS r
```

```text
<< { 'b': 'Alice' }, { 'b': 'Bob' }, { 'b': 'Carol' } >>
```

A path mode inside parentheses applies to that part only, and to each repetition of it when the
part is quantified:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH (a WHERE a.name = 'Alice') -[:Knows]-> (ACYCLIC (b) -[:Knows]->{1,2} (c))
                           COLUMNS (b.name AS b, c.name AS c)) AS r
```

```text
<< { 'b': 'Bob', 'c': 'Carol' } >>
```

### Group variables

A variable under a quantifier binds the list of its elements, in path order. In `COLUMNS` and
in the `WHERE` clauses outside the quantifier, use it in an aggregate: `COUNT`, `SUM`, `AVG`,
`MIN`, `MAX`, `ANY`, `SOME` or `EVERY`, with `DISTINCT` if you want. Each aggregate reads one
variable's list for each match:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH (a WHERE a.name = 'Alice') -[k:Knows]->{1,2} (b)
                           COLUMNS (b.name AS b, COUNT(k.since) AS hops, MIN(k.since) AS earliest)) AS r
```

```text
<<
  { 'b': 'Bob', 'hops': 1, 'earliest': 2019 },
  { 'b': 'Carol', 'hops': 2, 'earliest': 2019 }
>>
```

Over no repetitions, `COUNT` is 0 and the other aggregates are `NULL`, as in SQL. In the
`(g MATCH ...)` form, a group variable is the list of its elements' payloads, `MISSING` for an
element with none:

```sql
SELECT m.k FROM (g MATCH (a WHERE a.name = 'Alice') -[k:Knows]->{2} (b)) AS m
```

```text
<< { 'k': [ { 'since': 2019 }, { 'since': 2021 } ] } >>
```

## Path variables

A path variable names the path that a path pattern matches (SQL/PGQ §10.4). Declare it before
the path pattern, and before its path mode: `MATCH p = TRAIL (a) -> (b)`. In `COLUMNS`,
`PATH_LENGTH(p)` returns the number of edges in the path, as an `INT8`, the type `COUNT`
returns:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH p = (a WHERE a.name = 'Alice') -[:Knows]->{0,2} (b)
                           COLUMNS (b.name AS b, PATH_LENGTH(p) AS hops)) AS r
```

```text
<<
  { 'b': 'Alice', 'hops': 0 },
  { 'b': 'Bob', 'hops': 1 },
  { 'b': 'Carol', 'hops': 2 }
>>
```

A path of one node has length 0. With several path patterns, each path variable names the
path of its own pattern, and a name can be declared only once.

A path variable can appear only in `COLUMNS`, and only as the argument of `PATH_LENGTH`. It
cannot appear in a `WHERE` clause of the pattern, or in a subquery in `COLUMNS`. To filter on
the length, return it as a column and filter outside the `GRAPH_TABLE`:

```sql
SELECT r.b FROM GRAPH_TABLE (g MATCH p = (a WHERE a.name = 'Alice') -[:Knows]->{0,2} (b)
                             COLUMNS (b.name AS b, PATH_LENGTH(p) AS hops)) AS r
WHERE r.hops > 1
```

```text
<< { 'b': 'Carol' } >>
```

## Search prefixes

A search prefix before a path pattern keeps only some of its paths (SQL/PGQ §9.8). It groups
the paths into partitions, one per first node and last node, and keeps from each:

| Prefix | Keeps from each partition |
|---|---|
| `ANY SHORTEST` | one shortest path |
| `ALL SHORTEST` | every shortest path |
| `SHORTEST k` | the `k` shortest paths |
| `SHORTEST k GROUP` | every path of the `k` smallest lengths; `SHORTEST GROUP` is `SHORTEST 1 GROUP` |
| `ANY` and `ANY k` | one path, or `k` paths |
| `ALL` | every path, as with no prefix |

A length is a number of edges. With a prefix, an unbounded quantifier needs no path mode,
since each partition keeps finitely many paths:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH p = ANY SHORTEST (a WHERE a.name = 'Alice') -[:Knows]->* (b)
                           COLUMNS (b.name AS b, PATH_LENGTH(p) AS hops)) AS r
```

```text
<<
  { 'b': 'Alice', 'hops': 0 },
  { 'b': 'Bob', 'hops': 1 },
  { 'b': 'Carol', 'hops': 2 }
>>
```

Alice reaches Carol in one step through the `Friend` edge, and in two through Bob, so
`SHORTEST 2` keeps both:

```sql
SELECT * FROM GRAPH_TABLE (g MATCH p = SHORTEST 2 (a WHERE a.name = 'Alice') -[:Knows|Friend]-+ (b WHERE b.name = 'Carol')
                           COLUMNS (PATH_LENGTH(p) AS hops)) AS r
```

```text
<< { 'hops': 1 }, { 'hops': 2 } >>
```

A path mode can follow the prefix, as in `ANY SHORTEST TRAIL`, and for groups before `GROUP`,
as in `SHORTEST 2 TRAIL GROUP`. The count is a positive integer literal.

When several paths tie, the search keeps one of them in a fixed order: node order for the
breadth-first search below, and the order it reaches them otherwise. `ANY k` keeps the `k`
shortest paths, as `SHORTEST k` does, so the two give the same lengths. Which of several tied
paths a query returns is not promised across releases.

The pattern's own `WHERE` clauses, inside node, edge or parenthesized patterns, run before the
selection, so a path that fails them is never kept. The graph pattern's `WHERE`, after the last
path pattern, runs after it: it can remove a partition's only kept path, and then that
partition returns nothing.

`KEEP` after the path patterns applies one prefix to each of them:
`MATCH (a) -[:Knows]->* (b), (b) -[:LivesIn]-> (c) KEEP ANY SHORTEST`. A path pattern under
`KEEP` cannot have its own search prefix.

A path pattern with a search prefix runs on its own, so it has these rules:

- Only the variables of its first and last node pattern can join another path pattern.
- Its `WHERE` clauses can reference only its own variables. Put a condition on another path
  pattern's variables in the graph pattern's `WHERE`.
- Under `MATCH DIFFERENT EDGES`, it must be the only path pattern.

Inside a parenthesized `WHERE` of a WALK pattern with a prefix, an aggregate can read only a
bounded group variable, such as `e` in `ANY SHORTEST ((a) -[e]->{1,5} (b) WHERE SUM(e.w) < 10)`.

`ANY`, `ANY SHORTEST` and `ALL SHORTEST`, with a count of 1, run as one breadth-first search
over all their sources, which reads each node and edge once per source and quantifier count.
This holds when the pattern has no `WHERE` on a parenthesized part, no variable bound twice, no
unbounded repetition of a part that can match no edge, no `DIFFERENT EDGES`, and no TRAIL,
ACYCLIC or SIMPLE mode. The one exception is a single quantified edge with a lower bound of 0
or 1, as in `ANY SHORTEST TRAIL (a) -[e]->+ (b)`: it runs as the same search under those modes
and `DIFFERENT EDGES`, if the edge is directed (`->` or `<-`) or the mode is ACYCLIC. Other
prefixes, and the patterns this paragraph leaves out, use a search that walks its paths again
for each length it tries, so it can spend more than the default work budget on
a large graph. A label or a `WHERE` on the last node pattern lets each source stop as soon as it
has found its paths. Otherwise, raise `max_graph_bindings`.

### Reachability: write `ANY`, or let the planner do it

To ask which nodes a path reaches, and not how many paths there are, write `ANY` before the
path pattern. It keeps one path per first and last node, and runs on the breadth-first search
above, so each node is reached once per source:

```sql
SELECT r.b FROM GRAPH_TABLE (g MATCH ANY (a WHERE a.name = 'Alice') -[:Knows]->+ (b)
                             COLUMNS (b.name AS b)) AS r
```

When a query reads only the first and last node of each path it selects, as this one does, the search
does not build the paths, and the work drops. The rows, their order and the errors stay the same. A
path variable, a variable between the two nodes, `ALL SHORTEST`, `DIFFERENT EDGES`, or `ANY k` or
`SHORTEST k` with a `k` above 1 keeps the whole paths.

The planner runs the same search for a query that reads only the first and last node of a path and
removes duplicate rows anyway. Its results, errors and MISSING values are those of matching
every path; only the work spent drops. It applies when all of these hold:

- The query removes duplicates with `SELECT DISTINCT`, with a `GROUP BY` whose aggregates are
  `DISTINCT`, `MIN` or `MAX`, as in `COUNT(DISTINCT r.b)`, or is the subquery of `EXISTS`.
  Between the `GRAPH_TABLE` and that point there is only a `WHERE` or a `SELECT` list. The
  query has no `ORDER BY`, `LIMIT` or `OFFSET`, except that `ORDER BY` is fine under `EXISTS`.
- The `COLUMNS` read only the first and last node variables: no path variable, no
  `PATH_LENGTH`, no edge, no group variable and no node in between. In the `(g MATCH ...)`
  form, only those two nodes are named.
- No `WHERE` tests an element after the first node, and the graph pattern has no `WHERE`. The
  first node's `WHERE` reads only that node.
- It is one path pattern under the default match mode, and the breadth-first search for `ANY`
  applies to it, as the paragraph above says. Under TRAIL, ACYCLIC or SIMPLE that is a single
  quantified edge with a lower bound of 0 or 1, directed or under ACYCLIC, where a shortest
  walk keeps the mode. Other patterns match every path, as written.

```sql
SELECT COUNT(DISTINCT r.b) AS reached
FROM GRAPH_TABLE (g MATCH TRAIL (a WHERE a.name = 'Alice') -[:Knows]->+ (b)
                  COLUMNS (b.name AS b)) AS r
```

Here the planner runs the search for `ANY`, though the query enumerates every trail as
written. Writing `ANY` yourself says what you mean and does not depend on these rules.

## The work budget

A graph pattern can have many more matches than the graph has elements. To keep a query from
running too long, each query has a work budget for its graph matching, `max_graph_bindings`.
Work is counted in units: nodes tested, edges read, paths kept, element `WHERE` clauses
evaluated, join rows built and probed, and the lists that aggregates read. The default is 1,000,000 units
(`partiql_eval::eval::DEFAULT_MAX_GRAPH_BINDINGS`).

A `WHERE` costs one unit for each variable of the pattern that it reads, each time it is evaluated,
and at least one. A variable that a subquery in it reads counts too. A group variable costs one unit
more for each of its elements.

A first node with one label, such as `(t:Table)`, tests only the nodes with that label, over a
graph value or a store that lists its nodes by label. One with no label, or with a label expression
such as `A|B` or `!A`, tests every node.

`BasicContext::with_max_graph_bindings` takes the `BasicContext` by value and returns a
`GraphLimitContext` that wraps it with the given budget. `GraphLimitContext::inner` returns a
reference to the wrapped `BasicContext`. In `run` above, build the context like this:

```rust
let ctx = BasicContext::new(tuple![("g", graph)].into(), sys).with_max_graph_bindings(30);
match plan.execute(&ctx) {
    Ok(evaluated) => println!("{}", evaluated.result),
    Err(err) => {
        for e in err.errors {
            println!("{e}");
        }
    }
}
```

With a budget of 30, three unrelated path patterns run out:

```sql
SELECT COUNT(*) AS n FROM GRAPH_TABLE (g MATCH (a:Person), (b:Person), (c:Person) COLUMNS (1 AS k)) AS r
```

```text
the query's graph matching passed its limit of 30 units of work (max_graph_bindings) at path pattern 2 of 3
```

With a budget of 1,000 the same query gives `<< { 'n': 27 } >>`.

The error is `EvaluationError::GraphBindingLimitExceeded`, or
`EvaluationError::GraphAggregateLimitExceeded` when an aggregate over a group variable passes
the limit. Both are fatal: the query stops in both
`Strict` and `Permissive` mode, since its result would be incomplete. `EvaluationError::is_fatal`
returns `true` for them. To fix it, make the pattern more selective with labels and `WHERE`
clauses, share variables between path patterns, or raise the budget.

The budget is per query. A `GRAPH_TABLE` in a subquery, or one that reads an earlier `FROM`
item and runs once per row of it, spends the same budget each time. With a budget of 40, two
path patterns of people fit once, giving `<< { 'n': 9 } >>`, but three rows of them do not:

```sql
SELECT COUNT(*) AS n FROM << 1, 2, 3 >> AS t, GRAPH_TABLE (g MATCH (a:Person), (b:Person) COLUMNS (1 AS k)) AS r
```

```text
the query's graph matching passed its limit of 40 units of work (max_graph_bindings) at path pattern 2 of 2
```

`partiql-vm` spends less for an `EXISTS` or `IN` whose subquery's `WHERE` has an equality with the
outer row, and for a join whose `ON` is an equality of its two sides, or an `AND` with one. `FROM a, b
WHERE a.x = b.y` counts too ([PQLITE.md](../partiql-tools/PQLITE.md#stdin-exec-and-curl) says what
more sources need). It reads the inner side a few times and keeps its keys or rows. A graph match in
an `EXISTS` or `IN` is matched once if its keys fit in memory. Such a query can finish on the VM
where it reaches the limit on `partiql-eval`.

A query whose only aggregates are `COUNT(*)` or `COUNT` of a literal that is not `NULL` or
`MISSING`, over a single `GRAPH_TABLE` `FROM` item with no `AT`, no outer `WHERE`, no `GROUP BY`
keys and no `GROUP AS`, counts the matches without building their rows. That holds when every
column cannot raise an error: a literal; `ELEMENT_ID`, `IS LABELED` or
`PROPERTY_EXISTS` of one element variable, when the pattern has no quantified or parenthesized
part; and, in `Permissive` mode only, a property read such as `a.id`. In `Strict` mode a property
read can be an error, so the rows are built. Such a count raises the same errors as building the
rows, except where it runs out of the work budget at another point, as below. Other forms, such as
`COUNT(r.k)`, `COUNT(DISTINCT 1)` or a column `a.id + 1`, build the rows.

When the last step of a path has nothing to test, such as `-[:E]-> (b)` in
`(a:A) -[:E]-> (m) -[:E]-> (b)`, the count reads the number of steps from each path that reaches
it, without matching them. That holds when the step has one direction, at most one edge label,
no `WHERE` on its edge or last node, no label on its last node, no variable repeats, and the
path mode is `WALK`. Such a count charges one unit for each path the last step extends, not the
work of the paths it counts, and nothing for an edge label the graph does not have. Every other
step is charged as matching charges it. So it can pass a budget that matching the paths would
not, or, when most paths have no step to extend them, fail a budget that matching would pass.

A counted `COUNT(*)` over a `GRAPH_TABLE` whose pattern is two steps from every node, such as
`(a) -[:E]-> (m) -[:E]-> (b)`, counts the paths through each middle node `m` from the number of
steps into and out of it, without matching them. That holds when nothing is tested but the
middle node: the first node has no label and no `WHERE`, each step has one direction and at most
one edge label of the graph, no edge has a `WHERE`, the last node has no label and no `WHERE`, no
variable repeats, and the path mode is `WALK`. Such a count charges the work it does, three units
per node of the graph, not the work of the paths it counts. So it can pass a budget that matching
the paths would not, or, on a graph with few steps per node, fail a budget that matching would
pass. A count of more paths than a graph pattern join can hold is the same error
as for matching them.

The middle node may have a label, and a `WHERE` that reads only its own variable and literals,
such as `(m:A WHERE m.w < 50)`, as described for kept `WHERE` clauses below. The `WHERE` is then
tested once at each middle node that a step reaches and the label admits, and each test is
charged as one `WHERE`. If it raises an error at any of those nodes, as `m.w` does in `Strict`
mode for a node with no `w`, the paths are matched one at a time, so the error is raised as often
as building the rows raises it.

A `GROUP BY` over a single graph match counts the matches of each element first, and then reads
each key and each aggregate's input once per element, not once per match. That holds when the
pattern has no quantified or parenthesized part, when the keys and inputs all read one element
variable, and when no other column can raise an error. `SUM` and `AVG` need an integer at every node
that the variable's label admits, and `MIN` and `MAX` an integer at every one of them or a string at
every one. `COUNT` allows any value in `Permissive` mode. In `Strict` mode, a property that a key or
a `COUNT` reads needs what `MIN` and `MAX` need. The graph value keeps the result of this check, as
described below for a `WHERE`. Over any other graph, a graph store or an edge's property, such a
query reads each match. Either way the results and errors are the same, and only the work differs.

`partiql-vm` does the same for a graph match in an `EXISTS` that reads one element of each match
through properties, operators and literals, such as `EXISTS (SELECT 1 FROM GRAPH_TABLE (g MATCH
(a)-[:E]->(b) COLUMNS (b.id AS id)) AS r WHERE r.id = t.id)`. It then has one row per element.

In any match, a node `WHERE` that reads only its own variable and literals is evaluated once
per node. It may use comparison, arithmetic, logical and string operators, `BETWEEN`,
`IS [NOT] NULL` and the other `IS` tests, property reads with constant steps, and the graph
element functions. A `WHERE` with any other function call, `LIKE` or a subquery is evaluated
at every test. The kept result serves the node's later tests in the same evaluation. Each test
is still charged as a `WHERE`, so this changes no result, error or work. The result is not kept
at a node where the `WHERE` raises an error, nor once the query has recorded any error.

Such a `WHERE` that only compares properties of its node with integer or string literals, tests
its labels with `IS LABELED`, and combines these with `NOT`, `AND` and `OR`, runs as a direct
comparison when the graph value allows it. That holds when every node the pattern's label admits
has a struct payload whose property is an integer, for an integer literal, or a string, for a
string literal. A node pattern with no label admits every node, and a label the graph does not
have admits none. Then the comparison cannot raise an error or give `NULL` or `MISSING`, in either
mode. The graph value keeps the result of the check for each label, property and type, so a new
plan over the same graph value does not check again. It keeps the first 64 results and never
drops one; a new plan checks any other label, property and type again. A label expression with a form the check does
not know, or a very long label expression or property name, is checked for each plan and not
kept. Otherwise the `WHERE` is evaluated as written. Either way the results, errors and work are
the same.

A path pattern with no quantified part may have a `WHERE` that only compares properties, with each
other or with integer or string literals, joined with `AND`, such as `x.since < y.since`. Each path
is tested as soon as the last variable that the `WHERE` reads is bound. A path that fails before
its last step costs one kept path, and nothing for the paths it would have become. Every other path
costs what it costs when the `WHERE` is evaluated at the end. From the first path where a
comparison may raise an error, or reads a value other than an integer, a string or `NULL`, the
`WHERE` is evaluated at the end for the paths not rejected before their last step.

When the next node of a step is already bound, as the last `a` in `(a) -[:E]-> (b) -[:E]-> (a)`,
the step may read the edges at either node. It reads those of the bound node, for one unit and one
for each edge, only when that is less than reading the others. With several edges between the two
nodes, it may then read those of the other node too, for their order, at the cost of reading only
those. So such a query never needs a larger budget than matching whole paths first. The results,
their order and the errors are the same, unless the budget runs out.

A counted `COUNT(*)` over a path pattern with one quantified edge, such as
`TRAIL (a WHERE a.id = 3) -[:E]->{1,3} (b)`, counts its paths level by level instead of
searching them. That holds when the quantifier is `{m,n}` with `1 <= m <= n <= 4`, the path mode
is `WALK` or `TRAIL`, nothing has a `WHERE` but the first node, no node but the first has a
label, and no variable repeats. Each level keeps its paths. When the edge has one direction and
at most one edge label, as in `-[:E]->`, `<-[]-` or `~[:E]~`, the last level is counted from the
number of steps at each path's end, and under `TRAIL` the path's own edges are looked up in
those steps and taken off. Other edges, such as `-[:E]-` or `-[:E|F]->`, read every step at the
last level too. Such a count charges the work it does: the first node's work as matching charges
it, one unit for each step read and each path kept below the last level, and at the last level
one unit for each step count read plus one for each edge looked up, or one for each step read.
So it can pass a budget that searching the paths would not, or, when most paths have no step to
extend them, fail a budget that searching would pass.

Because a count's charge differs from matching's, whether a query fits a budget can depend on
its columns and its mode. `(a) -[:E]-> (b) COLUMNS (a.id AS k)` is counted at one unit per path
of `(a)` in `Permissive` mode, and over the two-step shape the same column is counted at three
units per node. In `Strict` mode both build every row and charge as matching charges it.

`usize::MAX` is in effect no limit; use it only for trusted queries. `0` allows no work.

If you have your own `EvalContext`, override `EvalContext::max_graph_bindings`, or wrap the
context with `GraphLimitContext::new(ctx, limit)`.

## The `(g MATCH ...)` form

PartiQL Rust also supports the older graph match form of PartiQL RFC-0033, written
`(g MATCH ...)` with no `GRAPH_TABLE` and no `COLUMNS`. Each row has one field per named
variable, and its value is the element's payload:

```sql
SELECT * FROM (g MATCH (a:Person) -[k:Knows]-> (b))
```

```text
<<
  {
    'a': { 'name': 'Bob', 'age': 29 },
    'k': { 'since': 2021 },
    'b': { 'name': 'Carol' }
  },
  {
    'a': { 'name': 'Alice', 'age': 34 },
    'k': { 'since': 2019 },
    'b': { 'name': 'Bob', 'age': 29 }
  }
>>
```

The variables are payload values in the rest of the query:

```sql
SELECT a.name AS a, b.name AS b, k.since AS since FROM (g MATCH (a:Person) -[k:Knows]-> (b))
```

```text
<<
  { 'a': 'Alice', 'b': 'Bob', 'since': 2019 },
  { 'a': 'Bob', 'b': 'Carol', 'since': 2021 }
>>
```

With an alias, the fields are under it: `SELECT m.a.name AS a FROM (g MATCH (a:Admin)) AS m`
gives `<< { 'a': 'Carol' } >>`.

How it differs from `GRAPH_TABLE`:

- It returns payloads, not columns. You cannot write `COLUMNS`.
- Its variables are payloads, not elements, so the element functions and predicates are not
  allowed. Use `GRAPH_TABLE` for them.
- Patterns, labels, directions, several path patterns, match modes, quantifiers, path modes
  and the work budget work the same way. Aggregates over group variables and path variables
  are `GRAPH_TABLE` only.

## Common errors

All but the last four errors come from planning (`LogicalPlanner::lower`), before the query
runs.

| Query | Error | Fix |
|---|---|---|
| `GRAPH_TABLE (g MATCH (p:Person))` | ``Not yet implemented: GRAPH_TABLE without COLUMNS (SQL/PGQ feature G905); add `COLUMNS (...)`, or write `(g MATCH ...)` without GRAPH_TABLE`` | Add `COLUMNS (p.name AS name)`. |
| `COLUMNS (p AS person)` | ``element variable `p` can only be used in a property reference, such as `p.name`, or in an element function, such as `ELEMENT_ID(p)` `` | Select properties, as in `p.name AS name`. |
| `COLUMNS (p.name \|\| '!')` | ``COLUMNS item 1 needs a name: write `<expression> AS <name>` `` | Add `AS shout`. |
| `MATCH (a) -> (b) COLUMNS (a.name, b.name)` | ``COLUMNS has two columns named `name`: rename one with AS `` | Write `a.name AS a, b.name AS b`. |
| `(g MATCH (p WHERE ELEMENT_ID(p) = 'alice'))` | ``ELEMENT_ID needs element variables, so it is only allowed inside GRAPH_TABLE: write `GRAPH_TABLE (g MATCH ... COLUMNS (...))` `` | Use `GRAPH_TABLE`. |
| `(g MATCH (p:Person) COLUMNS (p.name AS name))` | ``COLUMNS is only allowed in GRAPH_TABLE: write `GRAPH_TABLE (g MATCH ... COLUMNS (...))` `` | Add `GRAPH_TABLE`, or drop `COLUMNS`. |
| `MATCH (x) -[x]-> (y)` | ``variable `x` is declared as a node and as an edge: give the node variable and the edge variable different names `` | Rename the edge, as in `-[e]->`. |
| `MATCH ("x") -> (X) -> ("X")` | ``variable `X` can be `"x"` or `"X"`, which are different variables: put the one you mean in quotes`` | Quote the name you mean, as in `("x") -> ("X") -> ("X")`. |
| `MATCH (a) -[k:Knows]->{1,2} (b) -[l WHERE l.since > k.since]-> (c)` | ``variable `k` is declared under a quantifier outside this WHERE, so it binds a list here, and a WHERE inside the pattern can read only single elements from outside; in GRAPH_TABLE, aggregate it in the WHERE after the whole pattern, such as `MAX(k.id)` `` | Write `WHERE l.since > MAX(k.since)` after the pattern. |
| `COLUMNS (a IS DIRECTED AS d)`, with `a` a node | ``argument 1 of IS DIRECTED must be an edge variable, but `a` is a node variable `` | Pass an edge variable. |
| `COLUMNS (ELEMENT_ID(p.name) AS i)` | ``argument 1 of ELEMENT_ID must be an element variable, such as `x`, but it is a path `` | Pass the variable, `ELEMENT_ID(p)`. |
| `MATCH (p:Person) COLUMNS (COUNT(p.name) AS n)` | ``an aggregate in a graph pattern must aggregate a variable declared under a quantifier, such as `COUNT(e.id)` `` | Aggregate in the outer `SELECT`, or over a group variable. |
| `MATCH (a) -[k:Knows]->{1,2} (b) COLUMNS (k.since AS s)` | ``variable `k` is declared under a quantifier, so it binds a list here; use it inside an aggregate, such as `COUNT(k.id)` `` | Aggregate it, as in `MIN(k.since) AS s`. |
| `MATCH (a) -[:Knows]->* (b)` | ``the unbounded quantifier `*` could repeat without end: write TRAIL, ACYCLIC or SIMPLE before the path pattern or inside parentheses that contain `*`, use MATCH DIFFERENT EDGES, write ANY SHORTEST before the path pattern to keep one shortest path per pair of end nodes, or give an upper bound such as `{1,10}` `` | Write `MATCH TRAIL (a) -[:Knows]->* (b)`. |
| `MATCH TRAIL (a) ((b))*` | ``the unbounded quantifier `*` repeats a path that can match no edge, so it could repeat without end: put an edge in it, or give an upper bound`` | Put an edge in the repeated part, as in `TRAIL (a) (-[:Knows]->)* (b)`. |
| `MATCH TRAIL -[:Knows]->*` | `path pattern 1 can match an empty path: give its quantifier a lower bound of at least 1, or add a node pattern outside the quantifier` | Add the end nodes, as in `TRAIL (a) -[:Knows]->* (b)`. |
| `MATCH (a) (TRAIL () -[:Knows]-> ())* (b)` | ``a path mode inside the repeated part applies to each repetition, so it does not bound `*`: put the mode around the quantified part, as in `TRAIL (a) (() -[e]-> ())* (b)`, write ANY SHORTEST before the path pattern to keep one shortest path per pair of end nodes, or give an upper bound such as `{1,10}` `` | Write `MATCH TRAIL (a) (() -[:Knows]-> ())* (b)`. |
| `MATCH (a) -[:Knows]->{1,1001} (b)` | `the graph pattern quantifier bound 1001 is above the limit of 1000` | Use a bound of at most 1,000. |
| `MATCH p = (a) -[:Knows]-> (b) WHERE PATH_LENGTH(p) > 1` | ``path variable `p` can only be used in COLUMNS: return `PATH_LENGTH(p) AS len` as a column and filter on `len` outside the GRAPH_TABLE`` | Return `PATH_LENGTH(p) AS len` and filter in the outer `WHERE`. |
| `COLUMNS (p AS route)`, with `p` a path variable | ``path variable `p` can only be used as the argument of PATH_LENGTH, such as `PATH_LENGTH(p)` `` | Return `PATH_LENGTH(p) AS len`. |
| `MATCH p = (a) -> (b) COLUMNS ((SELECT VALUE PATH_LENGTH(p) FROM << 1 >> AS x) AS n)` | `Not yet implemented: path variables in a subquery` | Return `PATH_LENGTH(p) AS len` as a column. |
| `(g MATCH p = (a) -> (b))` | ``Not yet implemented: path variables in the (g MATCH ...) form, which does not define a path result; write `GRAPH_TABLE (g MATCH p = ... COLUMNS (PATH_LENGTH(p) AS len))` `` | Use `GRAPH_TABLE`. |
| `('not a graph' MATCH (x))` | ``Illegal State: expected a graph, found `STRING` `` in `Strict` mode; `MISSING` in `Permissive` mode | Bind a graph value. |
| `MATCH (p:Person) COLUMNS (p.age AS age)`, with Carol, who has no `age` | ``Illegal State: path step `.age` found no value in a value of type `STRUCT` `` in `Strict` mode, even under `IS MISSING`; `MISSING` in `Permissive` mode | Keep only the elements that have it, as in `MATCH (p:Person WHERE PROPERTY_EXISTS(p, age)) COLUMNS (p.age AS age)`, which returns Alice's and Bob's ages in both modes. `PROPERTY_EXISTS` tests for the property without reading it. Or run in `Permissive` mode. |
| Any query over a store that fails | `the graph store failed while matching path pattern 1 of 1`, or `the graph store failed while reading a property` | Look at the store's own log. The error does not say what failed. |

Four more things to check when a query returns fewer rows than you expect:

- Labels are case-sensitive, so `:person` does not match `Person`.
- Unquoted variable names ignore case, so `(x) -> (X)` is one variable and matches only edges
  from a node to itself. Quoted names match exactly, so `("x") -> ("X")` is two variables.
- With one name quoted and one not, the two are one variable, in either order: `("x") -> (X)` and
  `(X) -> ("x")` both match only edges from a node to itself. The rows use the first spelling.
  A name that equals two different variables, as in `("x") -> (X) -> ("X")`, is an
  [error](#common-errors).
- An unquoted property name ignores case too. When an element has both `name` and `Name`, `x.name`
  reads the one it lists first, in a graph value and in a store, as a field of a row does. To read
  one of them, quote it: `x."Name"`.

## Coming soon

Questioned paths such as `(a) -[e]->? (b)` are coming soon.
