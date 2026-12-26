# pqlite user guide

pqlite is a small local database that speaks PartiQL. It keeps tables in one file, reads CSV, JSON and
Ion, and answers graph queries over your tables. It is EXPERIMENTAL: its commands and its file format
may change between builds.

- [Install](#install)
- [Two-minute start](#two-minute-start)
- [Good to know](#good-to-know)
- [Commands](#commands)
- [Shell completions](#shell-completions)
- [For developers](#for-developers)

## Install

```
cargo install --git https://github.com/partiql/partiql-lang-rust.git partiql-tools --bin pqlite
```

This builds the latest `main`, in a few minutes. It needs [Rust](https://rustup.rs/) 1.88.0 or newer and
a C compiler. The command goes to `~/.cargo/bin`. If cargo warns that this directory is not on your
`PATH`, add it, for example with `export PATH="$HOME/.cargo/bin:$PATH"` in `~/.zshrc` or `~/.bashrc`.

To update, run the same line with `--force`. To remove pqlite, run `cargo uninstall partiql-tools`. Your
database files stay.

From a checkout of this repository, use `cargo install --path partiql-tools --bin pqlite`.

## Two-minute start

Make two small CSV files, of people and of who knows whom:

```
cat > people.csv <<'END'
id,name,city
1,Ada,London
2,Bob,Paris
3,Cy,London
END

cat > knows.csv <<'END'
id,src,dst
1,1,2
2,2,3
END
```

Open a database. pqlite makes the file if it is new:

```
pqlite open friends.pqlite
```

Load the files, look at the tables, and ask a question. A statement ends with `;`:

```
CREATE TABLE person AS (SELECT * FROM read('people.csv'));
CREATE TABLE knows AS (SELECT * FROM read('knows.csv'));

.schema

SELECT p.name FROM person AS p WHERE p.city = 'London' ORDER BY p.name;
```

Call the tables a graph, and follow its edges:

```
CREATE PROPERTY GRAPH friends
  VERTEX TABLES (person KEY (id) LABEL Person)
  EDGE TABLES (knows KEY (id)
    SOURCE KEY (src) REFERENCES person (id)
    DESTINATION KEY (dst) REFERENCES person (id)
    LABEL Knows);

SELECT r.reached FROM GRAPH_TABLE (friends
  MATCH (a:Person WHERE a.name = 'Ada')-[:Knows]->{1,3}(b:Person)
  COLUMNS (b.name AS reached)) AS r ORDER BY r.reached;
```

To see the graph in the browser, with what each query matched lit up, enter `.graph`.
[Explore a graph with pqlite](PQLITE-GRAPH.md) is a five-minute tour of it, and [Graph page](#graph-page)
has the details.

Add a row, then leave. The next `pqlite open friends.pqlite` has all of it:

```
INSERT INTO person << {'id': 4, 'name': 'Di', 'city': 'Rome'} >>;
.quit
```

From a shell script, run statements with `exec`:

```
pqlite exec --db friends.pqlite --format csv "SELECT p.id, p.name FROM person AS p ORDER BY p.id"
echo 'SELECT COUNT(*) AS people FROM person;' > report.sql
pqlite exec --db friends.pqlite --file report.sql
```

[Graph queries](../docs/graph-queries.md) explains what a `MATCH` can say.

## Good to know

- A string is in single quotes: `WHERE p.name = 'Ada'`. Double quotes make a name, so
  `p.name = "Ada"` looks for a column called `Ada`.
- A table has no fixed columns, so a misspelled column is not an error. It is MISSING, and a WHERE on it
  keeps no row. `.schema` shows the names.
- A label that no table has is not an error either, and matches nothing. Labels are case-sensitive:
  `:person` does not match `LABEL Person`. `.graphs` shows them.
- `CREATE TABLE` takes a query in parentheses, or nothing: `CREATE TABLE t;`. It has no column list.
- `INSERT INTO t` takes a query or a bag of rows, `<< {...}, {...} >>`, not `VALUES`.
- An API often wraps its rows, as in `{"total": 2, "items": [...]}`. That is one row. Unwrap it in the
  FROM: `SELECT i.title FROM curl('https://...') AS r, r.items AS i`.
- `1 + 1;` alone is a query. A `SELECT` needs a FROM.

## Commands

```
pqlite open [--no-color] <db>                 # REPL against <db>
pqlite open <db> < script.sql                 # run a script of statements and REPL commands
pqlite graph [--no-open] [--no-color] <db> [<name>]  # REPL, with a property graph in the browser
pqlite exec [--db <path>] [--format text|ion|json|csv|none] "<stmt>[; <stmt>...]"
pqlite exec [--db <path>] --file script.sql   # run the statements in a file, no REPL commands
pqlite --max-db-size 200G open <db>           # let the file grow past 64 GiB
pqlite --version
pqlite --debug ast,plan,program ...           # or --debug all (alias '*')
pqlite completions <shell>                    # print a shell completion script (see Shell completions)
```

### Multiple statements

`exec` and the REPL both accept several `;`-separated statements in one input
(`"CREATE TABLE t; INSERT INTO t SELECT * FROM << {'a': 1} >>; SELECT * FROM t"`).
In the REPL an entry runs once it ends with `;`, so a script can span several lines.

- Splitting is done by the PartiQL parser, so a `;` inside a string, quoted
  identifier, or comment does not split. A trailing `;` is optional; an empty
  statement (`;;`) is a parse error.
- A syntax error anywhere rejects the whole input before any statement runs. Each error shows its
  line and column in the input, and its source line with the spot underlined:

  ```
  Parse error: line 1, column 14: unexpected `tables`
    CREATE TABLE tables AS (SELECT 1 AS a)
                 ^^^^^^
    `tables` is a keyword. To use it as a name, put it in double quotes: "tables"
  ```
  At most 10 errors are shown. A control character in the source line is shown as `�`.
- Otherwise statements run in order. The first failing statement stops the run
  and, if there are several, its error is labeled `Statement N: ...`. Earlier statements' output and
  writes are kept. `exec` then exits 1; the REPL skips the rest of that entry and
  keeps the session open.
- When stdin is not a terminal, `pqlite open` runs it as a script and exits, with 1 at the first
  failure. A REPL command such as `.match-work 5000000` goes on a line of its own, after a `;`.
  `.graph` works only in the REPL. `Statement N` counts from the last REPL command.

### Output formats (`exec --format`)

```
text   (default) rows on stdout; per-statement summary and timing on stderr
ion    one Ion envelope per statement on stdout; stderr silent on success
json   one JSON text per row and line (JSON Lines); stderr silent on success
csv    a header, then one line per row; stderr silent on success. Each query of several writes
       its own header, so run one query per file
none   runs every statement to completion (all rows drained) but writes nothing
       to stdout; timing and --debug output still go to stderr. For benchmarking.
```

JSON and CSV have fewer types than PartiQL:

- A decimal is a JSON number with all its digits, a bag is an array, and a datetime is a string in
  ISO 8601 form. JSON leaves out a MISSING column. Binary data and graphs need `--format ion`.
- `read()` reads the output back if each row is a tuple, but not each type: a DOUBLE such as `1.5` comes
  back as a DECIMAL, and a datetime as a STRING.
- In CSV, NULL, MISSING and an empty string are all an empty field, which `read()` reads as NULL. A
  tuple or a list is JSON text. Quotes follow RFC 4180, and lines end in `\n`. A text that starts with `=`, `+`, `-` or `@` is
  written as it is, and a spreadsheet may run it as a formula.
- The CSV header has the columns of the SELECT list. With `SELECT *` or `SELECT VALUE`, it has those of
  the first row, and a later row with another column is an error. Then name the columns.

```
pqlite exec --db shop.pqlite --format csv "SELECT o.id, o.total FROM orders AS o" > orders.csv
```

On a terminal, a control character in a name, a value or an error is shown as `�`, except a line break
and a tab. So is a mark that changes the direction of text. A file or a pipe gets it as it is.

In `text` and `none` mode, timing is printed to stderr, one line per statement. The
input is parsed once up front, so parse time appears only on the total line. Rows are
rows returned (queries), written (CTAS / INSERT) or changed (UPDATE / DELETE), and the total sums them:

```
Statement 1: (3 rows in 0.5ms, lower: 0.3ms, compile: 0.1ms, exec: 0.1ms)
Statement 2: (2 rows in 0.3ms, lower: 0.1ms, compile: 0.1ms, exec: 0.1ms)
Total Timing: (5 rows in 0.9ms, parse: 0.1ms, lower: 0.4ms, compile: 0.2ms, exec: 0.2ms)
```

A single statement prints only the `Total Timing:` line.

### REPL meta commands

```
.help
.tables           list the tables, each with its number of rows
.schema [table]   show the columns and their types, of one table or of every table
.graphs           show the definition of every property graph
.budget [N]       show the graph work budget per statement, or set it up to --max-query-budget
.match-work [N]   show the graph match limit per statement, or set it up to its cap
.graph [NAME]     show a property graph in the browser (--no-open: only print the address)
.graph off        stop the page
.quit             (alias .exit)
```

A table declares no columns, so `.schema` finds them in a sample, its first 1,000 rows, and says so for a
larger table:

```
person (3 rows)
  id    INTEGER
  name  STRING or NULL
  city  STRING or MISSING
```

A script stops at a REPL command that fails, or that pqlite does not know.

`help`, `exit` and `quit` on a line of their own work without the dot too. With a `;`, as in `help;`,
the word is a query that reads the table of that name. Ctrl-C stops the statement that runs. What it
wrote is undone, and the session goes on. It takes effect at the next row the statement reads, so a
statement that works on one row for long goes on until a second Ctrl-C, which ends pqlite. LMDB
undoes an unfinished write then too.

### REPL syntax highlighting

The REPL colors keywords, literals, Ion literals, comments, and function calls as you
type, using the parser's own lexer. An unclosed string or comment stays colored to the
end of the entry. It's off when stdout isn't a terminal, `NO_COLOR` is set, `TERM=dumb`,
or with `pqlite open --no-color <db>`.

### Table names and variables

A name resolves as [PartiQL's scoping rules](https://partiql.org/concepts/scopes) have it:

- In a FROM source, a table comes first: in `FROM t, t.arr AS v`, `t.arr` is the table's.
  `@` names the variable instead: `FROM t, @t.arr AS v` ranges over each row's `arr`.
  The graph of a match works the same way. With a graph in each row's `g`,
  `FROM t, GRAPH_TABLE (t.g MATCH ...)` reads `g` of the whole table, which is `MISSING`, and
  gives one row with no error. Write `@t.g`, or give the table another name:

  ```sql
  SELECT r.id FROM t, GRAPH_TABLE (@t.g MATCH (a) COLUMNS (ELEMENT_ID(a) AS id)) AS r;
  SELECT r.id FROM t AS s, GRAPH_TABLE (s.g MATCH (a) COLUMNS (ELEMENT_ID(a) AS id)) AS r;
  ```
- Elsewhere, a variable comes first: `SELECT u.a FROM t AS u` reads the variable `u`.
- With a single FROM source, a name that is no variable is an attribute of it
  (`SELECT a FROM t` reads `t.a`), since pqlite's tables have no schema. With several, it is
  a table (`SELECT COLL_COUNT(t) FROM u, v` reads table `t`). Known deviation: pqlite's
  planner currently resolves a table's name to the table before an attribute even with a
  single source, so creating a table can change what such a name means
  ([#745](https://github.com/partiql/partiql-lang-rust/issues/745)).
- A bare name is the table of its name in lowercase (`T` is `t`); a quoted one, of its name
  as written (`"T"`).

### Table functions

```
mem(rows, cols)      generated integer data (cols named 'a', 'b'; use cols<=2)
read(path[, options])  JSON, Ion, CSV or TSV from a file
stdin()              JSON or Ion from stdin
exec(command)        sh -c <command>, read stdout
curl(url)            HTTP GET, read body
```

`read()` reads a file whose name ends in `.csv` or `.tsv` as CSV (see below), and any other as JSON or
Ion. `stdin()`, `exec()` and `curl()` read JSON or Ion. Their input is a
stream of objects (as in JSON Lines) or a top-level array of them, each object a row. A null holds no row; any other value
where a row should be is an error. Values nest at most 128 levels deep.

An unquoted name reads a field of any case, so `t.id` reads `Id` or `ID`. A quoted name,
`t."id"`, reads only `id`. A field that comes twice in a row reads as its first value.

### CSV files

```
pqlite exec --db shop.pqlite "CREATE TABLE orders AS (SELECT * FROM read('orders.csv'))"
```

The first row of a CSV file has the names of the columns. Spaces around a name are dropped, and a
column without one is `_1`, `_2` and so on, by its position. Quotes follow RFC 4180, so a value in
double quotes may hold the delimiter, a line break, or a double quote written twice. This holds for TSV
too. Two columns can have the same name: `t.a` reads the first, and `SELECT *` has both. A row can have at
most 65,536 columns and 64 MiB.

CSV has no types, so each column gets one from all of its values:

| The values | The type |
|---|---|
| each is an integer of 64 bits | INTEGER |
| each is an integer or a decimal | DECIMAL |
| each is `true` or `false`, in any case | BOOLEAN |
| anything else | STRING, each value with its spaces |

A number only counts if pqlite prints it back the same. A column with `02139`, `+15551234` or `1e5` is
STRING, so no zero or sign is lost. Values of one column never get different types. A date is a
STRING, and dates such as `2024-01-31` sort and compare in date order as strings.
`CAST` of a string to DATE gives MISSING for now.

An empty field is NULL, quoted or not, because a CSV file cannot say which of the two it means. Write
`COALESCE(t.note, '')` where you need the empty string.

`read(path, options)` takes a struct of options:

| Option | Values |
|---|---|
| `type` | `'csv'`, `'tsv'`, `'json'` or `'ion'`, whatever the name of the file |
| `delimiter` | one ASCII character, as `';'` |
| `header` | `false` if the first row has values. The columns are then `_1`, `_2` and so on |
| `conversion` | `'none'` reads every value as a STRING; `'auto'` is the default |

```
SELECT * FROM read('export.txt', {'type': 'csv', 'delimiter': ';', 'conversion': 'none'})
```

`read()` goes over a CSV file twice, first for the types, and keeps one row in memory at a time. So it
needs a file, not a pipe. The file must be UTF-8. A row with too few or too many values is an error
that names the line, and so is a quote that is not closed.

### Graphs and JSON values in a file

A struct annotated `$graph` in a field is a graph value, in the shape of the Ion `$graph::`
literal (see `docs/graph-queries.md`). Its payloads are always PartiQL-encoded Ion, so
`$bag::`, `$missing::null` and datetimes keep their meaning. Every value in a graph, its own
lists and structs included, nests at most 128 levels deep, so a payload has 3 fewer levels
than a plain field. A payload may hold a `$json::` value, kept exactly, nanoseconds included.
It cannot hold an `$ion::` value, or a time or timestamp outside `$json` with more than 6
fractional digits (`node 0's payload has a time with 9 fractional digits; the VM keeps 6`). A
graph cannot be a top-level value of `read()` and friends.

Graph queries (`GRAPH_TABLE` and `(g MATCH ...)`) run on the bytecode engine. The matching of one
statement may do 1,000,000 units of work, about one per node or edge it reads or keeps in a match.
Past that, the query fails with `the query's graph matching reached its work limit
(--max-match-work N)`. This limit is apart from `--max-graph-bindings` below. To raise it, pass
`--max-match-work N`, or enter `.match-work N` in the REPL for the statements that follow.
`.match-work` shows it. Its cap is `--max-query-budget` (536,870,912 by
default), but at least 1,000,000:

```
pqlite open --max-match-work 10000000 my.pqlite
```

A higher limit costs nothing until a query uses it, but it is also what bounds the memory of a
query's matches. Measured on a property graph of 200,000 nodes and 399,012 edges, whose build alone
peaks at about 0.54 GB:

| Query | Units used | Peak memory |
|---|---|---|
| everything reachable from one node, counted | 1,539,412 | 0.55 GB |
| every walk of 5 edges, one row each with all 11 elements | about 25,500,000 | 5.3 GB |

The second query takes about 190 bytes per unit, so a limit of 100,000,000 can let a query like it
take about 19 GB, and the cap about 100 GB. Raise the limit in steps, and lower `--max-query-budget`
to bound what a REPL session may set, down to 1,000,000.

Tables store graphs, as fields and as whole rows (`INSERT INTO t SELECT VALUE s.g FROM ...`).
Three settings cap a graph when pqlite stores it, each at most 4,294,967,295:

| Option | Default | Caps |
|---|---|---|
| `--max-graph-nodes` | 4,194,304 (2^22) | nodes |
| `--max-graph-edges` | 4,194,304 (2^22) | edges |
| `--max-graph-bytes` | 134,217,728 (128 MiB) | bytes the graph takes in its row |

A graph also holds at most 65,536 distinct labels and 1,024 labels per element, and ids and
label names of at most 1 MiB each. A graph past a cap is refused when it is written, with an
error that names the setting. Only the writer checks the caps: a reader takes any stored graph,
whatever caps wrote it, so a file never needs its writer's settings to be read. The reader
checks each count against the bytes left before it allocates anything for it, and reserves room
for no more elements than the budget can still admit, so a large count in a small file cannot
make a low budget allocate much.

The defaults come from memory. Decoding a graph builds it twice for a moment, which peaks at
about 675 bytes per element for small tuple payloads, such as `{id: 1, w: 2}`, and keeps about
406. A graph of that shape takes about 48 bytes per element in its row, so 128 MiB is about 2.8
million elements: about 1.8 GiB at the peak and 1.1 GiB kept. 128 MiB is also an eighth of the
database's 1 GiB map. Other shapes cost more memory per byte: a NULL in a payload list takes 1
byte in its row and a 16-byte value once decoded, before the second copy, so a 128 MiB graph of
them is about 2 GiB. A file from someone you do not trust can hold such a graph, so lower
`--max-graph-bindings` before you read one. An id costs one unit at any length up to 1 MiB, so
the budget does not bound the bytes a graph's ids copy.

Reading a stored graph charges one unit of graph work per node, edge and payload value it
decodes, nested values and graphs included, before it reads each one. A statement's reads must
fit the budget together, and a statement charges each stored graph, by its table, row and place
in the row, once: a join that reads a table again for each outer row charges each of its graphs
once, not once per outer row. Past the budget, the query fails with `the statement's stored-graph
reads passed the limit of N units of graph work (--max-graph-bindings)`, at the same point every
time.

Writing counts the same units, and refuses a graph that needs more than the budget on its own:
raise `--max-graph-bindings` together with `--max-graph-bytes`. So a graph stored with some
settings reads back with the same ones when a statement reads it alone. A statement that reads
several graphs needs their sum, and may need a raised `--max-graph-bindings`.

pqlite declares a default budget and a cap, as a graph store does. The cap bounds what
`--max-graph-bindings` and the REPL's `.budget N` may set, so a REPL session started with a cap
cannot raise its budget past it:

| Option | Default | Sets |
|---|---|---|
| `--max-graph-bindings` | 134,217,728 | the budget of each statement |
| `--max-query-budget` | 536,870,912 (4 times the default) | the most the budget, and `--max-match-work`, may be raised to |

The default budget equals the byte cap: every unit reads at least one byte, so a graph within the
default caps always fits when a statement reads it alone. A 1M-edge graph with 100,000 nodes and
small tuple payloads charges 3,400,000 units. A graph a pqlite before these settings wrote has at
most 65,536 nodes and 65,536 edges, but no byte cap, so one over 128 MiB of small values needs a
raised budget. A budget may be lowered, or raised up to the cap. pqlite refuses to start with
`--max-graph-bindings` above `--max-query-budget`. In the REPL, `.budget` shows the budget and
`.budget N` sets it for the statements that follow, up to the cap. `--max-graph-bindings` and
`.budget` bound the decode of stored graphs and the building of property graphs, not graph matching,
which `--max-match-work` and `.match-work` bound.

The first graph written stamps the file with schema version 2, and the first with more than
65,536 nodes or edges stamps version 3, so an older pqlite refuses to open it rather than failing
on the first row with a graph. The layout is the same in both versions: a pqlite that knows
version 3 reads every graph a version 2 file holds. The stamp is permanent: dropping the graphs
does not make the file readable by an older pqlite again. An older pqlite that already has the
file open when the stamp happens still fails on each row with a graph it cannot read (`stored
graph is corrupt: it has 70000 nodes; the limit is 65536`).

pqlite keeps decoded stored graphs between statements, so a graph read again is not decoded again.
`--graph-cache-bytes` caps the memory they keep (default 1,073,741,824, 1 GiB; 0 keeps none), and
the least recently used go first. The cap also covers the property graphs that pqlite keeps, see
below. A stored graph counts as whichever is larger of 9 bytes per byte in its row and 48 bytes per
unit, an estimate from the measured decode: a 1M-edge graph of small tuple payloads counts about 490
MB. A graph larger than the cap is not kept. A kept stored graph is known by its database, table,
row, place in the row and the number of writes to the table that its read saw, so a write to the
table, by this pqlite or another process, makes its kept stored graphs unreachable. A pqlite from
before these counts adds rows without counting them, which leaves the graphs of the other rows as they
were. This pqlite also drops all of them when it commits rows.
A kept graph charges the units its decode charged, so the budget and the point a query fails at are
the same with or without it.

`--format ion` writes a graph back in the `$graph::` shape, which reads back equal. Text output
prints a graph in its debug form, as `Simple(SimpleGraph { ... })`, so use `--format ion` to
read one.

### Changing data

#### INSERT

`INSERT INTO t <source>` stores the rows of a SELECT. If the source is a bag, it stores one row
per element:

| Source | Rows added |
|---|---|
| `SELECT ...` | one per result row |
| `<< {'a': 1}, {'a': 2} >>`, with or without parentheses | 2 |
| `<< >>` | 0 |
| `u`, the name of a table | one per row of `u`. `INSERT INTO t t` doubles `t` |
| `[ {'a': 1}, {'a': 2} ]`, an array | 1, the array |
| `{'a': 1}` or `5`, a tuple or a scalar | 1 |

A source that is a bag is in memory as a whole. For a large table `u`,
`INSERT INTO t SELECT VALUE x FROM u AS x` stores the same rows with less than half the memory of
`INSERT INTO t u`. Parentheses around a source change nothing.

#### CREATE TABLE

`CREATE TABLE t AS (<< ... >>)` stores the bag as one row. To store its elements, write
`CREATE TABLE t AS (SELECT VALUE x FROM << ... >> AS x)`.

#### UPDATE and DELETE

`DELETE FROM t [AS a] [WHERE condition]` removes rows, and
`UPDATE t [AS a] SET path = expression [, ...] [WHERE condition]` changes them:

```
pqlite exec --db repos.pqlite "UPDATE issues SET state = 'closed', meta.by = 'me' WHERE number = 7"
pqlite exec --db repos.pqlite "DELETE FROM issues WHERE state = 'closed'"
```

- They change the rows for which the condition is true. Without WHERE they change every row. A
  condition that is FALSE, NULL or MISSING leaves its row alone. The count they print includes a row
  that UPDATE sets to the values it had.
- Every expression reads the rows from before the statement, so `SET a = b, b = a` swaps two
  attributes, and a subquery on the same table sees no change. A statement that fails changes
  nothing.
- A path starts with an attribute of the row, not with the table or its alias, and goes on with
  names, `['Name']` and list indexes, as in `SET a.b[0]."C" = 1`. An attribute that the row does not
  have is added at its end, and so is an element at the index one past the end of a list. A step into
  anything that is not a tuple or a list is an error, also when it is NULL or absent.
- `SET a = MISSING` removes the attribute `a`. An expression whose value is MISSING does too, such as
  `b + 1` when `b` is a string or the row has no `b`.
- An unquoted name matches any case. If a row has several attributes that match, `SET a = 1` changes
  the first, and `SET a = MISSING` removes them all.
- Two paths of one UPDATE may not overlap, as in `SET a = 1, a.b = 2`. One UPDATE sets at most 1023.
- Rows keep their order. The system tables can't be changed.
- `RETURNING`, `SET (a, b) = ...`, `DEFAULT` and a qualified table name are not supported.

The statement keeps its changes in memory until it has read the whole table: about 16 bytes per
deleted row, and about 32 bytes plus the new values per updated row. If another connection writes to
the table meanwhile, the statement runs again. After 3 runs it fails. A write to another table that
a subquery reads does not make it run again. A file does not get smaller when rows are deleted, and
grows while many rows change. Later writes use the free space, but the first write after the delete
cannot yet.

#### DROP TABLE

`DROP TABLE [IF EXISTS] t [RESTRICT]` removes a table and its rows. `DROP TABLE t` means the same as
with RESTRICT: a table that a property graph reads stays, and the error names the graph. Drop the
graph first. `CASCADE` is not supported. The name is free for a new table. The file does not get
smaller, as after a DELETE.

With `IF EXISTS`, a table that does not exist is not an error, and the file does not change. The Ion
output is then `{dropped_table: null}`. A system table or the name of a property graph is still an
error. `IF EXISTS` is an extension: SQL:2023 does not have it.

The first DROP TABLE that removes a table, or UPDATE or DELETE that changes a row, stamps the file
with schema version 6, so an older pqlite refuses to open it. An older pqlite that already has the
file open does not count the writes, so it can keep using a graph from before the change. Close it
first.

### Property graphs over tables

`CREATE PROPERTY GRAPH` (SQL/PGQ §11.19) names a graph whose
vertices and edges are the rows of tables:

```
CREATE PROPERTY GRAPH social
  VERTEX TABLES (person KEY (id) LABEL Person PROPERTIES (name, age))
  EDGE TABLES (
    knows KEY (id)
      SOURCE KEY (src) REFERENCES person (id)
      DESTINATION KEY (dst) REFERENCES person (id)
      LABEL Knows PROPERTIES ALL COLUMNS EXCEPT (src, dst)
  );

SELECT * FROM GRAPH_TABLE (social MATCH (a:Person)-[:Knows]->(b)
  COLUMNS (a.name AS a, b.name AS b));

DROP PROPERTY GRAPH social RESTRICT;
```

Tables have no declared keys, so each element table needs `KEY (...)`, and each edge end needs
`KEY (...) REFERENCES <vertex table> (...)` with all the `KEY` columns of that vertex table. An
element table can also be a query, `(SELECT ...) AS v KEY (id)`. A definition reads tables only.
It cannot call `read()`, `exec()`, `curl()`, `stdin()` or `mem()`, match a graph or name a system
table. A table and a property graph cannot share a name.

pqlite stores the definition, not the graph. A statement that names the graph uses the graph that
its tables' rows make in the statement's snapshot, and has it before it runs. The property graphs of
one statement, and the tables that it also reads directly, all come from that one snapshot.

A session keeps the graphs it builds, so in the REPL the second query of a graph costs only its
match. Each statement checks a kept graph in its own snapshot. It builds the graph again if the
definition is another one, or if a table that the definition reads, in a subquery too, was written
to since, in this process or another one. The file counts the writes to each table for this. A write
to any other table keeps the graph.

A definition can read today's date in only one way: `JSON_VALUE(... RETURNING TIMESTAMP)` of a TIME
value adds today's date, in UTC. pqlite builds the graph of such a definition again on the first
query of each day.

After an `INSERT`, `UPDATE` or `DELETE` in this session, the next query makes the new graph from
the kept one and the rows that changed. It does not read the other rows again. It builds the graph
from all rows after a write by another process, if `UPDATE` changed more than half of the rows of the
graph's tables, and for a graph that the engine builds (see below). It also does so if the writes
since the last query changed or deleted more rows in all than there were. The result, the graph work
and the errors are the same either way. After an `INSERT` of more rows than there were, making the
new graph takes more memory than building it from all rows, since the old one stays until then.

The session keeps a record of the changed rows until the graph is used again, 24 bytes for each and
about 130 for each write. The record only gets the part of `--graph-cache-bytes` that the graphs
leave. If it does not fit there, the next query builds the graph from all rows.

If the changed rows make no graph, such as after a `DELETE` of a vertex that an edge names, the query
fails. The error comes from the changed rows, and the session keeps the graph of before. Queries fail
with the same error until another write corrects the rows, which then updates that graph. This holds
for a NULL, MISSING or repeated key and for an edge without its vertex. Any other error, such as a
key of a type that no key can have, drops the kept graph.

These graphs are built for every statement:

- One that is larger than `--graph-cache-bytes`. A kept property graph counts about the memory it
  takes, and so do the indexes that later queries add to a kept graph of either kind. After a
  write it also counts the keys that the next write needs, if those fit too. This is an
  estimate that was measured on macOS, so leave some room elsewhere. The indexes count when each
  statement ends, so a statement can go past the limit while it runs. Then a graph that does not fit
  with its own indexes goes, and the least recently used graphs go until the others fit. If a graph
  fits only without its indexes, the queries that add them build it again and again. Raise
  `--graph-cache-bytes` to avoid that. The REPL and a script on stdin name such a graph once, with a
  value that keeps it, and again when it has grown a lot or was made again.
- One whose tables have graph values in the rows it reads.

The first query of a graph waits for the build. The build reads the rows on several threads if each
row of an element table comes from one row of a stored table, and the keys are INTEGER or STRING. So
an element table can be a table by name, or a query of one table with only `SELECT` and `WHERE`,
also nested. A property can be an expression over its row. `--graph-build-threads N` sets how many,
1 to 64. The default is one for each core and at most 8, and 1 uses no other thread. A program that
uses pqlite as a library builds on one thread unless it calls `GraphSettings::with_build_threads`.
The number changes no result, error or charge. For any other element table, such as one with a join,
`DISTINCT`, `GROUP BY`, `ORDER BY` or a subquery in an expression, the engine runs a query for each
element table on one thread, which is slower. It also does so if a key is a DECIMAL, FLOAT, BOOLEAN,
binary or date and time value. Such a graph is built from all rows again after each write to its
tables.

The rows must make a graph, and an error names the graph, the table and the row, not its data:

| SQLSTATE | The row |
|---|---|
| `22004` | has a NULL or MISSING `KEY` column |
| `22G0L` | is an edge whose source or destination key matches no vertex, or is NULL or MISSING |
| `22000` | has the `KEY` of an earlier row of its table, a key of a type other than a number, string, boolean, blob or datetime, or a key that makes an id over 4,096 bytes |

Keys compare as `=` does: `1`, `1.0` and `1e0` are one key, and a `DATE` key matches the `TIMESTAMP`
at its midnight. `DATE` and `TIMESTAMP` values compare as instants, and a value without a time zone
is in UTC. A definition's expressions run in permissive mode, so a property is MISSING when its column
is MISSING or its expression fails, and NULL when it is NULL. `ELEMENT_ID` gives an element table's
alias and the key as Ion text, such as `["person",1]`.

Labels are case-sensitive in a match, quoted or not: `LABEL Person` matches
`(a:Person)` and not `(a:person)`. Two element tables can share a label only if both list its
properties, with the same names. `PROPERTIES ALL COLUMNS`, which is the default, is not a list.

In `GRAPH_TABLE (g MATCH ...)` and `(g MATCH ...)`, `g` is the property graph of that name before it
is a variable. Write `@g` for the variable. Anywhere else, a graph's name hides nothing.

After a `22G0L`, copy the edges that have both vertices to a new table, and create the graph over
that one:

```
CREATE TABLE knows_ok AS (
  SELECT VALUE k FROM knows AS k, person AS s, person AS d WHERE k.src = s.id AND k.dst = d.id);
DROP PROPERTY GRAPH social RESTRICT;
CREATE PROPERTY GRAPH social ...
```

Building charges the statement's `--max-graph-bindings`, together with its stored graphs: two units
per vertex and edge, one per property value, nested values included, one per started 64 bytes of
each table read, one per row and per 4 KiB of it each time an element table's query reads it, one
per attribute that `EXCEPT` leaves out, and one per full 64 bytes of an element's text. A kept graph
charges what its build charged, once per statement, so a statement fails at the same budget with or
without it. A build holds a copy of each table it reads in memory. The largest row a definition's
expressions could build, by a rough estimate from its text and its tables' largest row, must fit 64
bytes for each unit left. The estimate leaves out some functions, such as a `JSON_QUERY` whose path
repeats a subscript many times. The budget does not bound the time or memory that property
expressions and element table queries use beyond that and the rows they read from tables. For
example, a query can join a row's nested lists with each other and sort the result. Read
`_property_graphs` before you use a graph in a file from someone you do not trust.

A definition has at most 1,024 element tables, and each of those at most 1,024 labels, key columns,
and properties and `EXCEPT` columns of all its labels together. It may nest at most 128 levels.
Each operator, keyword and bracket counts as a level until its bracket closes or a comma ends its
list item. From its FROM on, a query counts as one item, so about 40 conditions in one WHERE reach
the limit.

The definitions are in the read-only system table `_property_graphs`. The first property graph
stamps the file with schema version 5, so an older pqlite refuses to open it, and the stamp is
permanent. A file that already has a table named `_property_graphs` cannot have property graphs,
and that table can be read but not inserted into. Copy it to another name in a new database.

#### Graph page

`pqlite graph my.pqlite`, or `.graph` in the REPL, opens a page in the browser that shows a
property graph. Put it beside the terminal. After each entry the page shows the last statement, its
rows, its timing and what it matched:

```
pqlite graph lineage.pqlite
pqlite> SELECT r.name FROM GRAPH_TABLE (lineage
     ->   MATCH ANY (a WHERE a.name = 'raw_orders') -[]->+ (b)
     ->   COLUMNS (b.name AS name)) AS r;
```

- Name the graph when the database has several. A name in lowercase needs no quotes. If there is no
  property graph yet, the page waits for the first `CREATE PROPERTY GRAPH`. A graph named `off` is
  written `"off"`.
- If the browser finds no file, open the printed address by hand. On Linux, a browser from snap or
  flatpak may not read the file in `/tmp` that leads it to the page.
- The page lights up every node and edge on the paths that the query matched, one step at a time.
  pqlite runs the query a second time in the background to find them, so they are exact: a match that
  the outer `WHERE` or `LIMIT` drops stays dark. So does one in a subquery in `FROM` that the outer
  query drops.
- With `GROUP BY`, an aggregate or `DISTINCT`, every match before grouping, `HAVING` and `LIMIT`
  lights up, and the page says so. The same goes for:
  - the arms of a set operation, other than `OUTER UNION ALL` with no `LIMIT` and a pattern in each arm,
  - `ORDER BY r LIMIT 1`, where `r` is a whole match, or a whole row of a subquery in `FROM`, and not
    one of its columns,
  - a subquery that is the first item in `FROM`, and groups, has no list in its `SELECT`, or is used as
    a whole.
- The page says why when it lights nothing, or not all. A query must have at least one graph pattern
  on that graph in its `FROM` or in a subquery there, and read nothing else. Patterns in a subquery in
  `WHERE` or `SELECT` do not light up. A query that took over 5 seconds is not run again, and the
  second run stops after 5 seconds.
- A query lights nothing when it uses a whole match in `FROM`, `LET` or `WHERE`, as in `WHERE r = s`,
  when a subquery returns, groups or sorts by one, or when it uses a match outside a `FROM`. The
  columns of the query itself may show one, as in `SELECT r`. A subquery that is the first item in
  `FROM` may group by one or return it as `SELECT VALUE r`, if no other pattern is beside it.
- A picture has at most 200 nodes and 400 edges, and says how many the graph has. When nodes are
  close together only some show their names. Hover over a node or zoom in to see the others. The
  picture starts from the nodes that the last query matched, or from a sample. Click a node to see
  its properties and add up to 100 of its neighbors, until the page has 400 nodes.
- After a write the page draws the graph again by itself if its tables have at most 250,000 rows, or
  if the session can make the new graph from the kept one and the changed rows. If the changed rows
  make no graph, the page says why.
- With more rows, the page keeps the old picture and says so after a write by another process, after
  an `UPDATE` of more than half of the rows, for a graph larger than `--graph-cache-bytes`, and for
  one that the engine builds (see [Property graphs](#property-graphs-over-tables)). `.graph` draws
  it again. So does the next query on the graph, unless the graph is larger than the limit.
- The terminal never waits for the page. The page keeps the graph in memory until it shows another.

The page only reads, and it is only for this computer. pqlite listens on 127.0.0.1, on a port that
the system picks, and only while the REPL runs. `exec` never does. The address has a random token,
new for each run, so other users of the computer cannot read the page without it. Don't share the
address. The page is one file inside pqlite and loads nothing from the network.

### Values of type JSON

A value annotated `$json`, in a field or a list, is a value of type JSON (EXPERIMENTAL), in the
shape of PartiQL-encoded Ion: a struct is an object, with its members in order and repeated
keys kept, a list is an array, `null` is SQL/JSON null, and `$date::`, `$time::` and
`$timestamp::` structs are datetimes. `$json` must be the first annotation, and a value that
breaks a rule, such as `$json::nan`, is an error that starts `Invalid $json value`. An item's
own arrays and objects nest at most 255 levels, wherever it is in the row. A value of type
JSON cannot be a top-level value of `read()` and friends.

Text output prints a value of type JSON in a form that reads back as it: as a query, or for an
item that holds a datetime, through `read()` and friends:

| The item | Prints as |
|---|---|
| Holds no datetime | `JSON('{"a": [1, 2.50, 1.5e0]}')`: a DOUBLE always has an exponent, a DECIMAL keeps its scale, and a `'` is doubled |
| A datetime | `JSON_QUERY(JSON('{}'), 'lax $d' PASSING DATE '2024-01-01' AS d)` |
| An array or object that holds a datetime | its `$json` Ion form between backticks, `` `$json::{d: $date::{year: 2024, month: 1, day: 1}}` ``, with each backtick in it written `\x60`. `read()` and friends read it back. Run as a query, it is an Ion literal, which a table can't store yet |

A datetime with digits past microseconds prints in its Ion form too, since the VM keeps a
`PASSING` datetime to the microsecond and an item keeps nanoseconds.
`--format ion` writes `$json::` values.

Tables store values of type JSON, as fields, in containers and as whole rows. A stored item
nests at most 128 levels, counted from its own root, and takes at most 1 MiB (1,048,576 bytes,
its version byte included) in its row; an item past either is refused when it is written. These
are the caps pqlite's other stored values have. Only writing checks them, and reading takes
items up to their own caps (255 levels and 256 MiB), so a later pqlite can raise the caps for
writing, and this version still reads its files. The first value of type JSON written stamps
the file with schema version 4. A pqlite from before values of type JSON refuses to open it.

### stdin, exec and curl

`stdin()` reads piped input only (`cat rows.json | pqlite exec "SELECT * FROM stdin()"`); it
is an error when stdin is a terminal, as in the REPL.

`curl()` is a plain GET, with no options (headers, methods, auth): it follows redirects,
times out after 30 s for the whole request, and reads at most 1 GiB of body. To send more,
run `curl` itself through `exec()`. An `https://` URL is never redirected to plain `http://`.
HTTPS trusts the OS's root certificates; `SSL_CERT_FILE` (a PEM bundle) or `SSL_CERT_DIR`
picks others. If none are found (a container without a CA bundle), HTTPS fails with `no root
certificates found in the OS's store`: install one (`ca-certificates`) or set
`SSL_CERT_FILE`. They are loaded once per process.

A `LEFT`, `INNER`, `RIGHT` or `FULL JOIN` whose `ON` is an equality between its two sides, or an
`AND` with one, is a hash join, and reads each side a few times. So is `FROM t, s WHERE t.a = s.a`,
also with more sources, such as `FROM t, s, u WHERE t.a = s.a AND s.b = u.b`. Every other join is a
nested loop, which reads its inner side once per outer row and can take very long on large tables. An
equality does not count if:

- its right side refers to the left one, as in `FROM t, t.arr AS a`;
- a source after its two sources is not a table of the database or a literal of constants;
- a condition in front of it has a subquery, or computes a value from both sides or from a later
  source and another one, such as `t.a + s.a > 3`. In strict mode, `t.a < s.a` is such a condition too;
- a condition of the same `AND` is no boolean by its form, such as `s.v` in `s.v AND t.a = s.a`.

If a condition in front of it raises an error for some row, the join can be a nested loop as well.

From about 6 outer rows on, a hash join keeps the rows of its inner side in memory. All joins of a query share
1 GiB. Past its share, a join reads its inner side once per batch of outer rows.

`stdin()`, `exec()` and `curl()` read their source only once, and replay its bytes for a later
read: `exec()` and `curl()` within the statement, `stdin()` for the whole process. They keep up
to 64 MiB for this; past that, or if the first read stopped early (`LIMIT`), a second read is
an error. Load such a source into a table first to read it more than once (`CREATE TABLE t AS
(SELECT * FROM stdin())`).

### Queries run commands

`exec()` runs any shell command and `curl()` fetches any URL, as
the user running pqlite, from the text of a query alone. Treat a query you did not write,
such as one that a script or an agent builds, as you would a shell script.

### Examples

```
pqlite exec "SELECT * FROM mem(5, 2)"

pqlite exec "SELECT id, author.login FROM read('issues.json')"

curl -s https://api.github.com/repos/partiql/partiql-lang-rust/issues \
  | pqlite exec "SELECT number, state, title FROM stdin()"

pqlite exec "SELECT * FROM exec('gh issue list --json number,state,title')"

pqlite exec --db repos.pqlite \
  "CREATE TABLE issues AS (SELECT number, state FROM curl('https://api.github.com/repos/partiql/partiql-lang-rust/issues'))"

pqlite exec --db repos.pqlite "SELECT COUNT(*) FROM issues WHERE state = 'open'"

pqlite exec --db repos.pqlite "INSERT INTO issues SELECT * FROM read('more.json')"

pqlite exec --db repos.pqlite "SELECT * FROM _tables"

pqlite open repos.pqlite
```

### Size of a database

A database file grows as it is used, up to `--max-db-size`: 1 GiB by default, and 64 GiB on 64-bit
Unix, such as macOS and Linux. On 64-bit Unix, pqlite reserves this much address space, not disk
space or memory. On other systems the file may take the whole size at once. A write that would
pass the limit, or that fills the disk, fails as a whole, and the rows from before stay. The size is
not stored in the file, so give the option each time, as in
`pqlite --max-db-size 200G open big.pqlite`. A file larger than the limit still opens for reading.
A session can use at most 512 tables, the system tables and the tables it dropped
included. The file can hold more: open it again to use others.

### Snapshots

Each statement reads one snapshot of the file: all its tables, however often it scans them, are as
they were when it started. A write by another process during the statement does not change its rows
and does not wait for it. While a statement is open, the file cannot reuse the space that writes
free, so a query that runs long, or waits in the pager, can make the file grow. Quit the pager to
close it. A file can have at most 126 statements open at once, in all processes together.

A program that uses pqlite as a library uses a database file from the thread that opened it. To use
it from several threads, keep the session on one and send that one the work.

### Files

```
<name>.pqlite         LMDB env
<name>.pqlite-lock    LMDB lock file
~/.pqlite_history     REPL history
```

## Shell completions

`pqlite completions <bash|zsh|fish|powershell|elvish>` prints a
[`clap_complete`](https://crates.io/crates/clap_complete) completion script to stdout.
Completions cover subcommands, flags, `--format`/`--debug` values, shell names, and file
paths for `open <db>` and `exec --db`. Add the line for your shell to its startup file:

```
# bash (~/.bashrc)
source <(pqlite completions bash)

# zsh (~/.zshrc, after `compinit`)
source <(pqlite completions zsh)

# fish (~/.config/fish/config.fish)
pqlite completions fish | source

# PowerShell ($PROFILE)
pqlite completions powershell | Out-String | Invoke-Expression

# elvish (~/.config/elvish/rc.elv)
eval (pqlite completions elvish | slurp)
```

The script is regenerated every time a shell starts, so it always matches the installed
`pqlite`: after `cargo install` picks up new flags, open a new shell. Completions apply to
the `pqlite` command, not to `cargo run --bin pqlite --`.

To install a file once instead, write it to the shell's completion directory, e.g.
`pqlite completions fish > ~/.config/fish/completions/pqlite.fish` or
`pqlite completions zsh > ~/.zfunc/_pqlite` (with `~/.zfunc` on `$fpath`), and regenerate it
after upgrading pqlite.

## For developers

### File structure

```
partiql-tools/
├── src/
│   ├── bin/
│   │   └── pqlite.rs           # CLI entry point (open / exec subcommands)
│   ├── session.rs              # re-export hub: PqliteSession, Commands, OutputFormat, DebugFlags
│   ├── session/
│   │   ├── bootstrap.rs        # schema versioning, _tables self-registration
│   │   ├── engine_error.rs     # the text of an engine error, with how to raise the match limit
│   │   ├── exec.rs             # dispatch, exec_ctas, exec_create_table
│   │   ├── graph_rows.rs       # building a property graph from stored rows, on several threads
│   │   ├── planner.rs          # compilation catalog, drain_source_rows
│   │   ├── property_graph.rs   # CREATE PROPERTY GRAPH storage, and building graphs from tables
│   │   ├── render.rs           # text / ion output formatting (both query rows and outcomes)
│   │   ├── export.rs           # query rows as JSON Lines and CSV
│   │   ├── describe.rs         # .tables, .schema and .graphs
│   │   ├── suggest.rs          # hints in errors: the closest name, the form of a statement
│   │   ├── matches.rs          # runs a query again for the nodes and edges it matched
│   │   ├── outcome.rs          # StatementOutcome, StatementTiming, DebugCapture
│   │   ├── ion_output.rs       # Ion envelope for non-query outcomes + shared escape helper
│   │   ├── value.rs            # VM register rows -> partiql_value::Value; Ion encoder adapter
│   │   ├── debug.rs            # --debug ast|plan|program capture
│   │   ├── script.rs           # parse `;`-separated input once into a Script (via the parser)
│   │   ├── syntax_error.rs     # the text of a syntax error: its place, source line and cause
│   │   └── naming.rs           # table-name canonicalization
│   ├── bootstrap/
│   │   └── v1.pql              # v1 DDL script, embedded via include_str!
│   ├── viewer.rs               # the graph page: what it says after each statement
│   ├── viewer/
│   │   ├── server.rs           # its HTTP server, on 127.0.0.1 only
│   │   ├── picture.rs          # which nodes and edges it draws, as JSON
│   │   ├── browser.rs          # opens the browser
│   │   └── page.html           # the page, embedded via include_str!
│   ├── storage.rs              # HeedDB: LMDB env, tables, writers
│   ├── catalog.rs              # HeedTableSource (chunked reader), metadata
│   ├── row_codec.rs            # tagged binary row format
│   ├── snapshot.rs             # one read snapshot of the file for each statement
│   ├── row_edit.rs             # changes one value of an encoded row, for UPDATE
│   ├── common.rs               # parse/lower helpers; mem, table-function stubs
│   ├── ingest.rs               # read, stdin, exec, curl: JSON/Ion decoder and byte sources
│   ├── ingest/csv.rs           # read() of CSV and TSV
│   ├── interrupt.rs            # Ctrl-C stops the statement
│   └── lib.rs
└── tests/
    ├── pqlite_cli.rs           # CLI integration tests via subprocess
    ├── pqlite_e2e.rs           # harness entry point (#[rstest] + #[files(...)])
    ├── pqlite_e2e/             # harness code (loader.rs, runner.rs)
    ├── pqlite/cases/           # .test.ion case files under catalog/, errors/, query/
    └── pqlite_ingestion.rs     # ingestion-function integration tests

partiql-vm/src/                # bytecode VM
├── lower_ir.rs                 # logical plan → resolved IR (registers, cursors)
├── compile.rs                  # IR → Inst stream
├── expr.rs                     # Inst enum
├── plan.rs                     # CompiledPlan, agg_step, sorter
├── arena.rs                    # register arena 
└── value/shape.rs              # RowShape { Struct, Register }

```


### Overview

Currently supports INSERT INTO with a SELECT or a single value (a bag is one row per element), CREATE TABLE AS with a SELECT or a single value (stored as one row), UPDATE, DELETE and DROP TABLE

The CLI orchestrates writes from the Session. `exec.rs::dispatch_write` reads a `LogicalStatement`, and routes CTAS/INSERT/UPDATE/DELETE/CREATE TABLE/DROP TABLE statements to their handler functions. After that, each handler will drain rows through the engine and open an LMDB write and commit.

LMDB (Lightning Memory-Mapped Database) was used for storage via the heed crate. It was chosen because of its ability to have multiple concurrent readers at the same time. It gives us atomic writes, and a single file memory-mapped database.

`row_codec.rs` contains on-disk format. It is a self-describing tagged binary with 8 scalar tags (0x00 to 0x07) and 3 container tags (0x08 to 0x0A). `tag>=TAG_TUPLE` is used to distinguish container rows from scalar rows, so do not add scalar tags at 0x08 or above.

pqlite starts with a `CREATE TABLE _tables` bootstrap command in v1.pql. This is the system catalog containing names of all tables on disk.

### How the code is organized

- The row codec functions are meant for serialization/deserialization of row bytes only
- Storage methods like `HeedDB::create_table` are LMDB primitives. They accept byte slices. \_tables registration happens here because it is an operation done by LMDB but the decision to register a table happens in the session.
- Session functions are for orchestrating. They own the engine, write transaction lifetime and ingestion functions. Anything that the user faces (parsing, planning, errors, output rendering) is within session.

### Local development

Prerequisites:

- Rust toolchain (MSRV 1.88.0 per AGENTS.md)
- git submodules initialized: `git submodule update --init --recursive` (for conformance tests)

```bash
Build and run:
    cargo build --release --bin pqlite      # builds ./target/release/pqlite
    ./target/release/pqlite open demo.pqlite    # REPL
    ./target/release/pqlite exec --db demo.pqlite "SELECT * FROM _tables"

Iterate:
    cargo build --release --bin pqlite && ./target/release/pqlite open demo.pqlite

CI checks (run before every push):
    cargo test --workspace                          # all tests except conformance
    cargo clippy --all-features --workspace -- -D warnings
    cargo fmt --all -- --check
    make ci-check                                   # runs build + test + fmt + clippy + cargo-deny

Running a single test:
    cargo test -p partiql-tools --test pqlite_cli test_name
    cargo test -p partiql-tools --test pqlite_e2e   # file-driven e2e harness
```

### Writing tests
Every test is a  `.test.ion`  file in  `partiql-tools/tests/pqlite/cases`  and can be represented as shown below:

```
// Setup script: `;`-separated statements that must all succeed; nothing else is asserted.
'''
  CREATE TABLE orders;
  INSERT INTO orders SELECT * FROM << {'a': 1}, {'a': 2} >>;
'''

{
  sql: '''
    SELECT *
    FROM orders
    WHERE a > 1
  ''',
  expect: $bag::[
    { a: 2 }
  ]
}

// Assert on DDL/DML outcomes only when that is what the test is about.
{
  sql: '''
    INSERT INTO orders SELECT * FROM << {'a': 3} >>
  ''',
  expect: { affected_rows: 1 }
}
```
A bare string step is a setup script. In a struct step, `expect: $bag::[...]` is shorthand for `expect: { rows: $bag::[...] }`; the struct form of `expect:` holds either `error: "<substring>"` or one of the success keys `rows` / `affected_rows` / `created_table` / `dropped_table` / `created_property_graph` / `dropped_property_graph`. A step can be prefixed with the `skip::` annotation to load but not execute it.

### Common issues

- `the database is full: it reached the size limit that --max-db-size sets`: see "Size of a database" above.
- `No space left on device` on macOS, with space on the disk: the system has no semaphores left. Each
  database uses two while it is open. An older pqlite never gave them back. A kill, Ctrl-C in
  `pqlite exec` or a script, and a second Ctrl-C at the prompt still leave those of a new file behind.
  A restart frees them.

### Next steps

- Application-owned transactions - The write path currently buffers all source rows in RAM before opening the LMDB write transaction. Problem is `Box<dyn DataSource>` requires `'static` but `heed::RoTxn<'env>` borrows, so a live read txn can't be held inside a trait. Fix is a LazyHeedSource that owns its own RoTxn for reads, and the pqlite session owns a separate RwTxn so CTAS and row writes commit atomically as one write txn.
- Storage trait - HeedDB is concrete so a Storage trait that would abstract Env / RwTxn / RoTxn / Database / Cursor, would allow for other non-LMDB backends. Deferred until a second backend is needed.

