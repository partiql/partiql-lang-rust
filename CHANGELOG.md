# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).


## [Unreleased]
### Changed
- *BREAKING* partiql-value, partiql-vm (EXPERIMENTAL): `=` on a list, bag or tuple compares nested elements with the same canonical `eqg` order as `DISTINCT` and `PartialEq`, not through scalar coercion and with `NULL` distinct from `MISSING` ([#866](https://github.com/partiql/partiql-lang-rust/issues/866)).
- *BREAKING* partiql-logical-planner, partiql-eval, partiql-vm (EXPERIMENTAL): a bare name of two variables of one FROM, as in `FROM t AS e, s AS e`, is a table or attribute with that name, else MISSING, or an error in strict mode, as in PartiQL Kotlin. Over two FROM items, partiql-vm refuses it with `AstTransformError::AmbiguousVariable` ([#1049](https://github.com/partiql/partiql-lang-rust/pull/1049)).
- *BREAKING* partiql-logical (EXPERIMENTAL): `GroupBy` has the field `group_as_names`, the variables that have another name in a `GROUP AS` row ([#1049](https://github.com/partiql/partiql-lang-rust/pull/1049)).
- *BREAKING* partiql-eval: in strict mode, a bare name that is no variable, table or attribute is an error, as `t.a` is and as in partiql-vm and PartiQL Kotlin. It was MISSING ([#1049](https://github.com/partiql/partiql-lang-rust/pull/1049)).
- *BREAKING* partiql-logical-planner, partiql-eval: in a subquery, a bare name reads a variable of an enclosing query before an attribute of the subquery's rows, as in partiql-vm and PartiQL Kotlin. For the attribute, qualify it with its FROM variable ([#1049](https://github.com/partiql/partiql-lang-rust/pull/1049)).
- pqlite (EXPERIMENTAL): a property graph whose properties are expressions, or whose element tables are queries of one table with `WHERE`, is built on several threads, and a write updates it from the changed rows. Results and `used()` are unchanged ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- pqlite (EXPERIMENTAL): a query that fails on the changed rows of a property graph keeps the graph of before, so the query after the correction is fast. A graph that can read today's date is kept for that day, and an updated graph keeps its index of names ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- partiql-eval, partiql-vm (EXPERIMENTAL): `x IN` a literal list of four or more values finds `x` in an index and no longer compares it with each value. Results are unchanged ([#1046](https://github.com/partiql/partiql-lang-rust/pull/1046)).
- partiql-vm (EXPERIMENTAL): `FROM t, s WHERE t.a = s.a`, and `FULL JOIN` with an equality in the `ON`, use a hash join, as the other joins do ([#1037](https://github.com/partiql/partiql-lang-rust/pull/1037)).
- *BREAKING* partiql-eval, partiql-vm (EXPERIMENTAL): a key step on a NULL value, as in `t.a.b` where `t.a` is NULL, is NULL. It was MISSING. A step on the literal NULL and an index step on NULL stay MISSING ([#1042](https://github.com/partiql/partiql-lang-rust/pull/1042)).
- *BREAKING* partiql-eval, partiql-vm (EXPERIMENTAL): `=` and `<>` with a MISSING operand are NULL. They were MISSING ([#1042](https://github.com/partiql/partiql-lang-rust/pull/1042)).
- *BREAKING* partiql-value, partiql-eval, partiql-vm (EXPERIMENTAL): `<`, `<=`, `>` and `>=` of two collections or tuples, `||` with an operand that is no string, and `x IN y` where `y` is no collection are MISSING, or an error in strict mode. `Comparable` and `NullableOrd` follow this ([#1042](https://github.com/partiql/partiql-lang-rust/pull/1042)).
- *BREAKING* partiql-eval: in strict mode, `FROM`, `AT`, `UNPIVOT`, the name in `PIVOT`, set operators and `EXTRACT` over a value they do not take are errors, as in PartiQL Kotlin ([#1042](https://github.com/partiql/partiql-lang-rust/pull/1042)).
- *BREAKING* partiql-eval: an Ion string or symbol names an attribute in `{v: 1}` and `PIVOT`, as in partiql-vm. The attribute was left out ([#1042](https://github.com/partiql/partiql-lang-rust/pull/1042)).
- *BREAKING* partiql-vm (EXPERIMENTAL): `[1, 2][NULL]` is MISSING, or an error in strict mode. It was NULL. `'a' || MISSING` is MISSING, as in partiql-eval ([#1042](https://github.com/partiql/partiql-lang-rust/pull/1042)).
- *BREAKING* partiql-eval: `DISTINCT`, `GROUP BY`, `UNION`, `INTERSECT` and `EXCEPT` take a NULL and a MISSING as one value, bare or nested, as PartiQL Kotlin does ([#1042](https://github.com/partiql/partiql-lang-rust/pull/1042)).
- *BREAKING* partiql-eval: arithmetic and `&` on a datetime or interval and NULL is NULL. It was MISSING, or an error in strict mode ([#1042](https://github.com/partiql/partiql-lang-rust/pull/1042)).
- *BREAKING* partiql-eval: `OUTER EXCEPT` without `ALL` drops every row that is in the right side, not one row for each ([#1042](https://github.com/partiql/partiql-lang-rust/pull/1042)).
- *BREAKING* partiql-logical-planner, partiql-eval, partiql-vm (EXPERIMENTAL): a SQL `SELECT` subquery is its single value in every expression, also as a function argument, an element, a `CASE` branch, a path root and before `IS`. For its rows, use `SELECT VALUE` ([#1042](https://github.com/partiql/partiql-lang-rust/pull/1042)).
- *BREAKING* partiql-eval, partiql-vm (EXPERIMENTAL): a scalar subquery with more than one row or column is an error in strict mode. It stays MISSING in permissive mode ([#1042](https://github.com/partiql/partiql-lang-rust/pull/1042)).
- *BREAKING* partiql-eval: `EXISTS` of a value that is no collection, such as `EXISTS(1)`, is MISSING, and an error in strict mode. It was FALSE ([#1042](https://github.com/partiql/partiql-lang-rust/pull/1042)).
- *BREAKING* partiql-logical-planner, partiql-eval, partiql-vm (EXPERIMENTAL): an expression that is a `GROUP BY` key reads the key in every clause after `GROUP BY`, in larger expressions and in subqueries. It was MISSING or an error ([#1023](https://github.com/partiql/partiql-lang-rust/pull/1023)).
- partiql-graph, partiql-eval, partiql-vm (EXPERIMENTAL): a path pattern with `ANY` or `ANY SHORTEST` that is read only through its two ends no longer builds each path. Results and their order are unchanged, and `used()` drops ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- *BREAKING* partiql-graph (EXPERIMENTAL): a graph `WHERE` is charged for the variables it reads, not for all the pattern declares, so `used()` can drop. `ValueFilter` holds a `Where`, and `GraphHost::declared_variables` is removed ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- *BREAKING* partiql-logical, partiql-graph (EXPERIMENTAL): `PathGroup` has the field `outside`, the variables that its `WHERE` reads from outside it ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- partiql-graph, partiql-eval, partiql-vm (EXPERIMENTAL): with several path patterns, one that starts at a variable already bound is matched from those nodes only, unless it has a `WHERE` past its first node. Rows and their order are unchanged, and `used()` can drop ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- *BREAKING* partiql-graph (EXPERIMENTAL): matching a quantified path keeps less state, and paths are kept in shared buffers: `PathPatternBinding::bindings` and `GraphFilter::filter_path_nodes` have a `Paths`, and `PathPatternNodes` is a view of one path ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- partiql-graph, partiql-vm (EXPERIMENTAL): `EXISTS`, `NOT EXISTS` and `IN` over a graph match run the match once. An `EXISTS` that reads only one of its elements reads each element once. Results are unchanged, and the work charged can drop ([#1038](https://github.com/partiql/partiql-lang-rust/pull/1038)).
- partiql-graph (EXPERIMENTAL): a query that reads only the two ends of its paths, such as `COUNT(DISTINCT b.id)`, no longer rebuilds each path. `used()` drops ([#1039](https://github.com/partiql/partiql-lang-rust/pull/1039)).
- *BREAKING* partiql-vm (EXPERIMENTAL): a NULL and a MISSING are one value for `DISTINCT`, `GROUP BY` and set operations, and inside a list or bag for `=`, `<=` and the like: `[NULL] = [MISSING]` is true ([#1031](https://github.com/partiql/partiql-lang-rust/pull/1031)).
- partiql-vm (EXPERIMENTAL): `COLUMNS (a.name)`, and a `WHERE` that is not tested in place, read one property of an element where they built its whole payload. Results and the work a query is charged are unchanged ([#1034](https://github.com/partiql/partiql-lang-rust/pull/1034)).
- pqlite (EXPERIMENTAL): after an `INSERT`, the next query of a kept property graph adds the new rows to the graph and does not read the others again. Results and `used()` are unchanged ([#1041](https://github.com/partiql/partiql-lang-rust/pull/1041)).
- pqlite (EXPERIMENTAL): after an `UPDATE` or a `DELETE` too, the next query of a kept property graph reads only the rows that changed. Results and `used()` are unchanged ([#1043](https://github.com/partiql/partiql-lang-rust/pull/1043)).
- partiql-graph, partiql-eval, partiql-vm (EXPERIMENTAL): a path `WHERE` that compares properties is tested as soon as its variables are bound, and fixed-length paths are matched without storing the shorter ones. The work a query is charged can drop ([#1030](https://github.com/partiql/partiql-lang-rust/pull/1030)).
- partiql-value, partiql-vm (EXPERIMENTAL): loading a graph with `GraphBuilder` takes less time and memory. So does reading a stored graph in pqlite ([#1032](https://github.com/partiql/partiql-lang-rust/pull/1032)).
- partiql-vm (EXPERIMENTAL): `ORDER BY` with a `LIMIT` drops rows that cannot be in the result as it reads them, when it can, so it keeps fewer rows. Results are unchanged ([#1028](https://github.com/partiql/partiql-lang-rust/pull/1028)).
- partiql-vm (EXPERIMENTAL): `LEFT`, `INNER` and `RIGHT JOIN` with an equality in the `ON`, and `IN` over a subquery, use a hash join, so one side is read a few times, not once per row ([#1024](https://github.com/partiql/partiql-lang-rust/pull/1024)).
- partiql-vm (EXPERIMENTAL): `GROUP BY` over many rows aggregates them as it reads them when enough keys repeat, so it no longer keeps every row. Results and their order are unchanged ([#1012](https://github.com/partiql/partiql-lang-rust/pull/1012)).
- *BREAKING* partiql-logical-planner, partiql-eval, partiql-vm: `_1`, `_2`, ... name the SELECT items that have no name, and items with a name no longer count: `SELECT a, COUNT(*)` gives `a` and `_1`, where it gave `a` and `_2` ([#1020](https://github.com/partiql/partiql-lang-rust/pull/1020)).
- *BREAKING* partiql-eval, partiql-vm (EXPERIMENTAL): a scalar `SELECT` subquery without rows is NULL, as in SQL, where it was MISSING ([#1019](https://github.com/partiql/partiql-lang-rust/pull/1019)).
- partiql-vm (EXPERIMENTAL): the compiler's error for a name that nothing binds is `unresolved variable x`, without the scope's debug form ([#1010](https://github.com/partiql/partiql-lang-rust/pull/1010)).
- pqlite (EXPERIMENTAL): a database may grow to 64 GiB on 64-bit Unix, set with `--max-db-size`, and a session can use 512 tables. The limits were 1 GiB and 128 ([#1010](https://github.com/partiql/partiql-lang-rust/pull/1010)).
- pqlite (EXPERIMENTAL): Ctrl-C in the REPL stops the statement that runs, not pqlite, and undoes what it wrote ([#1010](https://github.com/partiql/partiql-lang-rust/pull/1010)).
- pqlite (EXPERIMENTAL): errors print plain text, not a Rust debug form, and suggest the closest table, property graph or function for a misspelled one ([#1010](https://github.com/partiql/partiql-lang-rust/pull/1010)).
- *BREAKING* partiql-eval, partiql-vm (EXPERIMENTAL): `OVERLAPS` over a start plus months is MISSING, or an error in strict mode, when the month does not have the day, as in `(DATE '2023-01-31', INTERVAL '1' MONTH)`. It used the last day of the month ([#1044](https://github.com/partiql/partiql-lang-rust/pull/1044)).
- partiql-vm (EXPERIMENTAL): `EXISTS` and `NOT EXISTS` with an equality to the outer row use a hash join, so the subquery runs a few times, not once per row. `PartiQLVM::graph_work_used` drops when it matches a graph ([#1003](https://github.com/partiql/partiql-lang-rust/pull/1003)).
- pqlite (EXPERIMENTAL): the first query of a property graph is faster when the graph's keys are INTEGER or STRING columns. `--graph-build-threads`, or `GraphSettings::with_build_threads` in a library, sets how many threads build it. Results and `used()` are unchanged ([#1013](https://github.com/partiql/partiql-lang-rust/pull/1013)).
- partiql-eval, partiql-vm (EXPERIMENTAL): `(g MATCH ...)` finds the start of a path in an index and tests an element's `WHERE` in place, as `GRAPH_TABLE` does. `used()` is unchanged ([#1009](https://github.com/partiql/partiql-lang-rust/pull/1009)).
- pqlite, partiql-graph (EXPERIMENTAL): building a property graph copies each id and property once, and takes less memory ([#1008](https://github.com/partiql/partiql-lang-rust/pull/1008)).
- partiql-eval, partiql-vm (EXPERIMENTAL): `SUM`, `AVG`, `MIN`, `MAX` and `COUNT` of a node's property over a graph match read it once per node, not once per match, when the graph's values allow it. Results are unchanged, and `used()` usually drops ([#1001](https://github.com/partiql/partiql-lang-rust/pull/1001)).
- partiql-value (EXPERIMENTAL): building a graph takes less time and memory. Its index is built without a sort of all its edges, and its elements are sorted by id only when it is first compared or hashed ([#1005](https://github.com/partiql/partiql-lang-rust/pull/1005)).
- *BREAKING* partiql-logical-planner, partiql-eval, partiql-vm: `x IN (SELECT a ...)` compares `x` with the values of `a`, not with structs, and a `SELECT a` on the left is its value. For whole rows, use `SELECT VALUE` ([#1011](https://github.com/partiql/partiql-lang-rust/pull/1011)).
- *BREAKING* partiql-ast: `ast::Set` holds a list of `assignments`, not one `assignment` ([#1007](https://github.com/partiql/partiql-lang-rust/pull/1007)).
- *BREAKING* partiql-tools: a database file is used from one thread, and pqlite now checks it. `PqliteSession` is not `Send`, `StorageError` has more variants and is `#[non_exhaustive]`, and the `HeedDB` methods for read transactions are private ([#1035](https://github.com/partiql/partiql-lang-rust/pull/1035)).
- *BREAKING* partiql-tools: `OutputFormat` has the variants `Json` and `Csv` and is `#[non_exhaustive]` ([#1022](https://github.com/partiql/partiql-lang-rust/pull/1022)).
- *BREAKING* partiql-tools: `StatementOutcome` has the variants `Delete` and `Update`, and `StorageError` has `CannotChange`. The fields of `storage::TableVersion` are private ([#1007](https://github.com/partiql/partiql-lang-rust/pull/1007)).
- *BREAKING* partiql-ast: `ast::DropTable` has a `behavior` and `if_exists`. partiql-tools: `StatementOutcome` has the variant `DropTable` ([#1014](https://github.com/partiql/partiql-lang-rust/pull/1014), [#1018](https://github.com/partiql/partiql-lang-rust/pull/1018)).
- partiql-value (EXPERIMENTAL): a graph finds the edges of a node with one label without a hash lookup, and usually keeps less memory. Results and `used()` are unchanged ([#994](https://github.com/partiql/partiql-lang-rust/pull/994)).
- pqlite (EXPERIMENTAL): a session keeps the property graphs it builds within `--graph-cache-bytes`, which counts the indexes that queries add too, and builds one again only when its tables or its definition change ([#993](https://github.com/partiql/partiql-lang-rust/pull/993), [#997](https://github.com/partiql/partiql-lang-rust/pull/997)).
- pqlite (EXPERIMENTAL): the file counts the writes to each table, and a kept graph is used only while the counts of its tables stay the same ([#1002](https://github.com/partiql/partiql-lang-rust/pull/1002)).
- partiql-graph (EXPERIMENTAL): a count of the matches of a path pattern counts its last step as soon as a path reaches it, and no longer keeps those paths. Results and `used()` are unchanged ([#992](https://github.com/partiql/partiql-lang-rust/pull/992)).
- partiql-eval, partiql-vm (EXPERIMENTAL): a path that starts with a label and an equality, such as `(a:Person WHERE a.id = 4)`, finds its start in the index too ([#987](https://github.com/partiql/partiql-lang-rust/pull/987)).
- partiql-eval, partiql-vm (EXPERIMENTAL): a path whose first node has a WHERE that cannot raise an error, such as `t.w < 100` over integers, tests it with less work per node ([#991](https://github.com/partiql/partiql-lang-rust/pull/991)).
- partiql-eval, partiql-vm (EXPERIMENTAL): a node pattern with one label, such as `(t:Table)`, starts from the graph's list of that label's nodes. Nodes without the label are no longer charged, so `used()` drops ([#987](https://github.com/partiql/partiql-lang-rust/pull/987)).
- *BREAKING* partiql-graph (EXPERIMENTAL): `kernel::NodePayloads` gives a property by its position, in `property_position` and `property_at`. `kernel::Proven` is private ([#987](https://github.com/partiql/partiql-lang-rust/pull/987)).
- partiql-eval, partiql-vm: a `GROUP BY` that counts the matches of a graph pattern by columns of one element counts them per element while it matches, and reads each key once per element. `used()` usually drops ([#983](https://github.com/partiql/partiql-lang-rust/pull/983)).
- partiql-graph: `ANY`, `ANY SHORTEST` and `ALL SHORTEST` between two fixed nodes over one quantified edge search from both ends when the graph can count a node's edges. Results are unchanged, and `used()` usually drops ([#986](https://github.com/partiql/partiql-lang-rust/pull/986)).
- partiql-graph-store (EXPERIMENTAL): a store that answers `GraphStore::degree` opts in to that search, which may read edges backward. The budget charges each edge counted, unless `GraphStore::degree_reads_edges` says that the store reads none for it. An engine opts in with the new `GraphExpand::steps_to_read` ([#986](https://github.com/partiql/partiql-lang-rust/pull/986), [#988](https://github.com/partiql/partiql-lang-rust/pull/988)).
- *BREAKING* partiql-logical-planner: `ORDER BY` keys that repeat large SELECT expressions now fail with a planning error past a size limit ([#999](https://github.com/partiql/partiql-lang-rust/pull/999)).
- *BREAKING* partiql-parser: a query that nests more than `MAX_NESTING` (200) levels deep, or has a chain past `MAX_CHAIN` (6,144 operators, 1,024 `UNION`s, or 256 joins, `INTERSECT`s or `EXCEPT`s), is a parse error ([#827](https://github.com/partiql/partiql-lang-rust/issues/827)).
- *BREAKING* partiql-graph (EXPERIMENTAL): `And` and `Or` of `kernel::Kernel` and `kernel::Proven` hold a list of operands, not two ([#972](https://github.com/partiql/partiql-lang-rust/pull/972)).
- *BREAKING* partiql-ast, partiql-logical: `BinOp` and `ValueExpr` implement `Drop`, so their fields cannot be moved out of them. Match them by reference, or clone the fields ([#972](https://github.com/partiql/partiql-lang-rust/pull/972)).
- *BREAKING* partiql-eval, partiql-vm: SUM and AVG of integers use the exact total, and SUM is a DECIMAL when the total does not fit an INTEGER. A total out of the range of a DECIMAL is an error in both modes, and COLL_AVG of floats is a float ([#982](https://github.com/partiql/partiql-lang-rust/pull/982)).
- *BREAKING* partiql-logical-planner: a bare variable in brackets, as in `t[v]`, is a list index, where it read the field named `v`. To read a field, write `t.v`, `t['v']` or `t[CAST(v AS STRING)]` ([#975](https://github.com/partiql/partiql-lang-rust/pull/975)).
- *BREAKING* partiql-logical-planner, partiql-ast-passes: `SELECT t[v]` without `AS` names its column `_1`, not `v`. `x[name]` on a graph element variable is an error ([#975](https://github.com/partiql/partiql-lang-rust/pull/975)).
- *BREAKING* partiql-vm (EXPERIMENTAL): a row now borrows its `QueryIterator`, so it must be read or copied before the next one. `QueryIterator` is no longer an `Iterator`: replace `for row in rows` with `while let Some(row) = rows.next()` ([#976](https://github.com/partiql/partiql-lang-rust/pull/976)).
- *BREAKING* partiql-tools: `render_query_text` and `render_query_ion` take the rows as `&mut CountingRows` ([#976](https://github.com/partiql/partiql-lang-rust/pull/976)).
- partiql-eval, partiql-vm: a `COUNT(*)` of nodes, or of one step, that tests only labels reads counts by label that a graph value keeps, so `used()` usually drops. `COUNT(*)` over `(g MATCH ...)` counts without building rows, as over `GRAPH_TABLE` ([#979](https://github.com/partiql/partiql-lang-rust/pull/979)).
- *BREAKING* partiql-logical-planner: a string in brackets, as in `t['Id']`, matches only an attribute of that case, as `t."Id"` does. It matched any case ([#961](https://github.com/partiql/partiql-lang-rust/pull/961)).
- *BREAKING* partiql-vm (EXPERIMENTAL): `DataSourceMetadata::resolve`, `ScanSource::field` and `ScanSourceType::FieldPath` take a `BindingsName`, which says whether case matters. `source::field_matches` compares one with a field, and a source calls `RegisterWriter::mark_null_row` for a NULL row ([#961](https://github.com/partiql/partiql-lang-rust/pull/961)).
- *BREAKING* partiql-json-item (EXPERIMENTAL): a real datetime past what an SQL/JSON item holds is `BuildError::DatetimeRange`. It was `Datetime`, which now means a date or time that is not a real one ([#961](https://github.com/partiql/partiql-lang-rust/pull/961)).
- *BREAKING* partiql-graph (EXPERIMENTAL): `GraphHost` names nodes and edges by `u64` keys, and `GraphAccess` is gone. `SimpleGraphEngine::new` borrows its graph, and `GraphEvaluator::eval` and `element::call` take what reads properties ([#966](https://github.com/partiql/partiql-lang-rust/pull/966)).
- *BREAKING* partiql-value (EXPERIMENTAL): `GElemBinding` holds an element key and its payload, and `GPathBinding` has no lifetime and no `graph()`. The label, id and edge-end reads moved to `GraphStore` ([#966](https://github.com/partiql/partiql-lang-rust/pull/966)).
- partiql-vm: a query whose graph store or table function panics gives no more rows, if the caller catches the panic ([#966](https://github.com/partiql/partiql-lang-rust/pull/966)).
- *BREAKING* partiql-eval, partiql-vm: in strict mode, a non-boolean operand of `AND` or `OR` is an error, as is one of `NOT` in partiql-vm. This holds on the right too when the left operand decides, as in `FALSE AND 1` ([#968](https://github.com/partiql/partiql-lang-rust/pull/968)).
- *BREAKING* partiql-eval: in permissive mode, `FALSE AND 1`, `1 AND FALSE`, `TRUE OR 1` and `1 OR TRUE` are `MISSING`, as in partiql-vm ([#968](https://github.com/partiql/partiql-lang-rust/pull/968)).
- *BREAKING* partiql-eval, partiql-vm: `NULL` or `MISSING` `IN` an empty collection is false and `NOT IN` is true, as in SQL:2023. Both were `NULL` ([#981](https://github.com/partiql/partiql-lang-rust/pull/981)).
- pqlite: a planner error prints its text, not its Rust debug form.
- pqlite: a syntax error prints its line and column, the source line with the spot underlined, and what was unexpected, not its Rust debug form. A keyword used as a name gets a hint to quote it ([#996](https://github.com/partiql/partiql-lang-rust/pull/996)).
- partiql-json (EXPERIMENTAL): `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` read a path of member steps, such as `lax $.a.b`, from JSON text in one pass that still checks the whole text. Results and errors are unchanged ([#959](https://github.com/partiql/partiql-lang-rust/pull/959)).
- pqlite (EXPERIMENTAL): `_property_graphs` is a system table name. A table that already has it can be read but not inserted into, and its file cannot have property graphs.
- partiql-vm (EXPERIMENTAL): `COUNT`, `SUM`, `AVG`, `ANY` and `EVERY` without `GROUP BY` no longer keep the rows they read, unless the query also has `MIN`, `MAX` or a `DISTINCT` aggregate ([#980](https://github.com/partiql/partiql-lang-rust/pull/980)).
- partiql-vm (EXPERIMENTAL): `GROUP BY` and `ORDER BY` keep their rows without an allocation for each. Grouping by an integer uses about 28% less memory ([#990](https://github.com/partiql/partiql-lang-rust/pull/990)).
- partiql-vm (EXPERIMENTAL): a comparison, and a `WHERE` or `ON` that is one comparison or an `AND` of them, runs fewer instructions per row. `WHERE t.a >= 0` on an integer takes about 43% fewer ([#985](https://github.com/partiql/partiql-lang-rust/pull/985)).
- partiql-vm (EXPERIMENTAL): scans and filters run fewer instructions per row. Reading one integer field of a table takes about 18% fewer ([#977](https://github.com/partiql/partiql-lang-rust/pull/977)).
- partiql-eval: ORDER BY evaluates each row's sort keys at most once, the first time the sort compares them, where it evaluated them in every comparison ([#953](https://github.com/partiql/partiql-lang-rust/pull/953)).
- partiql-vm: a query stops at its first error, so reading on after it gives no more rows ([#953](https://github.com/partiql/partiql-lang-rust/pull/953)).
- partiql-eval (EXPERIMENTAL): an SQL/JSON array element outside its array's tape is INTERNAL_ERROR, not a MISSING row ([#953](https://github.com/partiql/partiql-lang-rust/pull/953)).
- partiql-vm: a graph head seeds from an index of its WHERE equality, and a node WHERE runs as a proven kernel, as in partiql-eval, with the same rows and work.
- partiql-eval: a graph value keeps the facts behind node `WHERE` kernel proofs, so a new plan over the same graph does not prove them again ([#945](https://github.com/partiql/partiql-lang-rust/pull/945)).
- The minimum supported Rust version is raised from 1.86.0 to 1.88.0, and every crate now declares it ([#943](https://github.com/partiql/partiql-lang-rust/pull/943)).
- partiql-vm (EXPERIMENTAL): a graph payload may hold a value of type JSON, and `PartiQLVM::new` refuses a query clock that is a TIME ([#948](https://github.com/partiql/partiql-lang-rust/pull/948)).
- partiql-json, partiql-json-item, partiql-value (EXPERIMENTAL): `ops::today_utc`, `ClockDate` and `From<&DateTime> for ClockDate` give both engines the same clock date, and `cast::padded_default` the same bounded `CHAR(n)` padding ([#948](https://github.com/partiql/partiql-lang-rust/pull/948), [#953](https://github.com/partiql/partiql-lang-rust/pull/953)).
- pqlite: a stored graph may have more than 65,536 nodes and edges. The first such graph stamps the file with schema version 3, which an older pqlite refuses to open ([#930](https://github.com/partiql/partiql-lang-rust/pull/930)).
- pqlite: reading stored graphs counts against `--max-graph-bindings`, one unit per node, edge and payload value. A statement's reads fit it together, each stored graph charged once, and writing refuses a graph that needs more ([#930](https://github.com/partiql/partiql-lang-rust/pull/930), [#946](https://github.com/partiql/partiql-lang-rust/pull/946)).
- partiql-eval: seed indexes are kept with the graph value, so a new plan over the same graph reuses them ([#939](https://github.com/partiql/partiql-lang-rust/pull/939)).
- partiql-json (EXPERIMENTAL): `parse` reads JSON text in one fast pass, and reads it again only if the text has an error or passes a limit. Rows of about 300 bytes parse about 2.7 times faster ([#910](https://github.com/partiql/partiql-lang-rust/pull/910)).
- partiql-eval: a node `WHERE` that reads only its own variable is evaluated once per node. A two-step `COUNT(*)` from every node now also counts per middle node when that node has such a `WHERE`, and charges the work it does, so its `used()` drops ([#929](https://github.com/partiql/partiql-lang-rust/pull/929)).
- partiql-eval: a node `WHERE` that compares properties with integer or string literals runs as a direct comparison when every node its pattern's label admits has a property of that type ([#931](https://github.com/partiql/partiql-lang-rust/pull/931)).
- *BREAKING* partiql-graph (EXPERIMENTAL): `GraphTypes::NodeId` must be `Ord`, and `GraphExpand` has a new `work_done`. Node order breaks ties between shortest paths ([#933](https://github.com/partiql/partiql-lang-rust/pull/933)).
- partiql-graph: `ANY`, `ANY SHORTEST` and `ALL SHORTEST` run as one breadth-first search, in batches of up to 512 sources, when no WHERE or path mode needs the path so far ([#933](https://github.com/partiql/partiql-lang-rust/pull/933)).
- partiql-graph: the same search runs one quantified directed edge, such as `ANY SHORTEST TRAIL (a) -[e]->+ (b)`, under TRAIL, SIMPLE or `DIFFERENT EDGES`, and any direction under ACYCLIC ([#934](https://github.com/partiql/partiql-lang-rust/pull/934)).
- partiql-eval: a path pattern read only through its endpoints, under `SELECT DISTINCT`, `COUNT(DISTINCT ...)`, `GROUP BY` or `EXISTS`, runs as the search for `ANY`. Results are unchanged and `used()` drops.
- partiql-ast-passes: the errors for an unbounded quantifier also suggest `ANY SHORTEST` ([#921](https://github.com/partiql/partiql-lang-rust/pull/921)).
- partiql-ast-passes: new errors for KEEP over a search prefix, DIFFERENT EDGES with a selective path pattern, and joins or references a selective path pattern does not allow ([#917](https://github.com/partiql/partiql-lang-rust/pull/917)).
- pqlite: the first graph written to a file stamps it with schema version 2, which an older pqlite refuses to open ([#924](https://github.com/partiql/partiql-lang-rust/pull/924)).
- partiql-extension-ion: a `$graph` id may be a string, and a payload `null` or `$missing::null`. Errors say what is wrong and name elements by position, not by id ([#919](https://github.com/partiql/partiql-lang-rust/pull/919)).
- pqlite: `read()`, `stdin()`, `exec()` and `curl()` read a field annotated `$graph` as a graph value, where they read a struct. A top-level `$graph` is an error ([#919](https://github.com/partiql/partiql-lang-rust/pull/919)).
- *BREAKING* partiql-parser: an unquoted `json_value`, `json_query` or `json_exists` call whose second argument is a string literal followed by `)` or a clause is now the operator. Quote the name to call a function ([#909](https://github.com/partiql/partiql-lang-rust/pull/909)).
- *BREAKING* partiql-ast (EXPERIMENTAL): `JsonExpr` has new `Value`, `Query` and `Exists` variants for `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` ([#909](https://github.com/partiql/partiql-lang-rust/pull/909)).
- *BREAKING* partiql-logical (EXPERIMENTAL): `JsonExpr` has new `Value`, `Query` and `Exists` variants. Their options are partiql-json types, which partiql-logical re-exports. A serialized plan may hold them, and `JsonExpr::validate` checks a deserialized one ([#909](https://github.com/partiql/partiql-lang-rust/pull/909)).
- *BREAKING* partiql-ast-passes (EXPERIMENTAL): a new `AstTransformError::Json` variant carries partiql-lang-kotlin's error code for a JSON operator that lowering refuses ([#909](https://github.com/partiql/partiql-lang-rust/pull/909)).
- *BREAKING* partiql-eval: in `Strict` mode, a path step that finds no value, graph property reads included, is now an error. A `(g MATCH ...)` group variable lists `MISSING`, not `NULL`, for an element with no payload ([#878](https://github.com/partiql/partiql-lang-rust/pull/878)).
- partiql-eval: a `COUNT(*)` over a `GRAPH_TABLE` whose columns cannot fail counts the matches without building rows, with the same errors. A counted last step charges one unit per path it extends, and a two-step count three units per node, instead of the work of their paths, so `used()` can be lower or, on a sparse graph, higher. One quantified edge `{m,n}` with `1 <= m <= n <= 4`, in `WALK` or `TRAIL`, is counted level by level, at the work it does ([#911](https://github.com/partiql/partiql-lang-rust/pull/911), [#914](https://github.com/partiql/partiql-lang-rust/pull/914), [#926](https://github.com/partiql/partiql-lang-rust/pull/926), [#935](https://github.com/partiql/partiql-lang-rust/pull/935)).
- *BREAKING* partiql-logical (EXPERIMENTAL): a new `ValueExpr::Json(JsonExpr)` holds `JSON(...)` as `JsonExpr::Parse(JsonParseExpr)`. A serialized plan may hold it ([#900](https://github.com/partiql/partiql-lang-rust/pull/900)).
- *BREAKING* partiql-ast-passes (EXPERIMENTAL): a new `AstTransformError::JsonTypeUnexpected` variant, whose `operator` field names the operator, such as `JSON(...)` ([#900](https://github.com/partiql/partiql-lang-rust/pull/900), [#906](https://github.com/partiql/partiql-lang-rust/pull/906)).
- *BREAKING* partiql-eval (EXPERIMENTAL): a new `EvaluationError::Json(JsonError)` variant. It is fatal when its `JsonError` is ([#900](https://github.com/partiql/partiql-lang-rust/pull/900)).
- *BREAKING* partiql-eval: `BasicContext` has a private field, so build it with `BasicContext::new` ([#900](https://github.com/partiql/partiql-lang-rust/pull/900)).
- *BREAKING* partiql-extension-ion (EXPERIMENTAL): in PartiQL-encoded Ion, a `$json` value decodes to `Value::Json` and encodes back, and `$json` that is not the first annotation is an error. `IonDecodeError::InvalidJson` is new ([#896](https://github.com/partiql/partiql-lang-rust/pull/896)).
- *BREAKING* partiql-types (EXPERIMENTAL): new `Static::Json`, `StaticCategory::Json`, `ShapeKind::Json` and `CoercionFamily::Json` for the JSON type. `ShapeKind::ALL` has 30 kinds ([#895](https://github.com/partiql/partiql-lang-rust/pull/895)).
- *BREAKING* partiql-value (EXPERIMENTAL): a new `Value::Json(Box<JsonItem>)` variant holds a value of type JSON, so a wildcard arm over `Value` now catches it. `partiql_value::json` re-exports partiql-json-item, and `JsonItem` converts into `Value` ([#892](https://github.com/partiql/partiql-lang-rust/pull/892)).
- *BREAKING* partiql-value (EXPERIMENTAL): `DatumCategoryRef::Json` and `DatumCategoryOwned::Json` are new categories, so a value of type JSON is not a scalar, sequence or tuple ([#892](https://github.com/partiql/partiql-lang-rust/pull/892)).
- *BREAKING* partiql-parser: an unquoted `json(x)` with one argument is now the `JSON(...)` operator. Write `"json"(x)` to call a function named `json` ([#891](https://github.com/partiql/partiql-lang-rust/pull/891)).
- *BREAKING* partiql-parser: a window call `json(a, b) OVER w` is now a syntax error. Write `"json"(a, b) OVER w` ([#891](https://github.com/partiql/partiql-lang-rust/pull/891)).
- *BREAKING* partiql-ast: a new `Expr::Json` variant holds `JSON(...)` (`JsonExpr::Parse`). A serialized AST may hold it ([#891](https://github.com/partiql/partiql-lang-rust/pull/891)).
- partiql-ast: the pretty printer writes `"json"` for a call of `json` with one argument, and in window and aggregate calls, so it reads back as a call ([#891](https://github.com/partiql/partiql-lang-rust/pull/891)).
- *BREAKING* partiql-value: `SimpleGraph` is a shared `GraphTopology` plus one payload per element, with private fields. Read it with `topology()`, `payload(elem)` and `payloads()` ([#889](https://github.com/partiql/partiql-lang-rust/pull/889)).
- *BREAKING* partiql-value: `GNodeId` and `GEdgeId` hold a private `u32`, not a public `usize`. Use `new(u32)` and `index()` ([#889](https://github.com/partiql/partiql-lang-rust/pull/889)).
- *BREAKING* partiql-value: `GLabelId(pub Spur)` and `GLabels` are replaced by `GLabelId(u32)` and the topology's sorted label table (`labels`, `label_id`, `label_name`) ([#889](https://github.com/partiql/partiql-lang-rust/pull/889)).
- *BREAKING* partiql-value: `GElem` and `GElem::new` are removed. Read ids and labels through `GraphTopology`, and payloads through `SimpleGraph` ([#889](https://github.com/partiql/partiql-lang-rust/pull/889)).
- partiql-value, partiql-eval: a graph index takes 8 bytes per step, not 16, and `partiql-eval` no longer keeps an index cache per match ([#889](https://github.com/partiql/partiql-lang-rust/pull/889)).
- partiql-value, partiql-eval: no longer depend on `lasso` ([#889](https://github.com/partiql/partiql-lang-rust/pull/889)).
- partiql-logical: drops its unused `ion-rs` dependency.
- *BREAKING* partiql-value: `PartialEq` and `Hash` on `DateTime`, and so on `Value`, follow its order: two `TIME WITH TIME ZONE` values at the same UTC time are now `==` whatever their offsets ([#876](https://github.com/partiql/partiql-lang-rust/issues/876)).
- *BREAKING* partiql-value: a new `Value::Interval(Box<Interval>)` variant holds an interval value (`partiql_value::Interval`, a year-month interval of months or a day-time interval of nanoseconds; `IntervalKind`). `Value` is `#[non_exhaustive]`, but code that matched every variant with a wildcard now sends intervals to that arm. `Value`'s order puts intervals after datetimes and before strings ([#765](https://github.com/partiql/partiql-lang-rust/issues/765)).
- *BREAKING* partiql-logical: new `Lit::DateTime(DateTime)` and `Lit::Interval(Interval)` literals, and `ValueExpr::OverlapsExpr(OverlapsExpr { lhs, rhs })` (`OverlapsExpr` is `#[non_exhaustive]`, built with `OverlapsExpr::new`); a serialized plan may hold them. `From<Value> for Lit` converts datetimes and intervals, where it panicked for a datetime ([#765](https://github.com/partiql/partiql-lang-rust/issues/765)).
- *BREAKING* partiql-extension-ion: in PartiQL-encoded Ion, structs annotated `$interval_ym` or `$interval_dt` (the partiql-tests form) now decode to an interval instead of a struct, and intervals encode to that form; plain Ion cannot encode an interval ([#765](https://github.com/partiql/partiql-lang-rust/issues/765)).
- *BREAKING* partiql-value: `GElem::new(value, labels)` is now `GElem::new(id, value, labels)`. Build graphs with `GraphBuilder` or `SimpleGraph::try_from_spec` ([#843](https://github.com/partiql/partiql-lang-rust/pull/843)).
- *BREAKING* partiql-value: a node and an edge in one graph can no longer share an id (SQL/PGQ §6.6), and Ion `$graph::` literals that do this fail to decode. Give the edge its own id ([#843](https://github.com/partiql/partiql-lang-rust/pull/843)).
- *BREAKING* partiql-value: `SimpleGraph` keeps the sort order from `GraphBuilder::build`, so graph comparison and hashing no longer sort the elements on each call. It has a private field, so build it with `GraphBuilder`, not a struct literal ([#845](https://github.com/partiql/partiql-lang-rust/issues/845), [#871](https://github.com/partiql/partiql-lang-rust/pull/871)).
- *BREAKING* partiql-logical: `GraphMatchExpr` is `#[non_exhaustive]` with a new `output` field, so serialized plans change shape. Build it with `GraphMatchExpr::new` ([#852](https://github.com/partiql/partiql-lang-rust/pull/852)).
- *BREAKING* partiql-ast-passes: `GRAPH_TABLE` without `COLUMNS` is not supported. Add `COLUMNS (x.owner AS owner)`, or write `(g MATCH (x))` ([#852](https://github.com/partiql/partiql-lang-rust/pull/852)).
- *BREAKING* partiql-ast-passes: a node and an edge can no longer share a variable name, as in `(x)-[x]->(y)`. Rename one ([#859](https://github.com/partiql/partiql-lang-rust/pull/859)).
- *BREAKING* partiql-logical-planner, partiql-eval: the label wildcard `%` no longer matches an element with no labels (SQL/PGQ §9.4 NOTE 58). To match any element, leave out the label ([#856](https://github.com/partiql/partiql-lang-rust/pull/856)).
- *BREAKING* partiql-parser: `(x IS LABELED)` and `x IS labeled` are syntax errors. Write `(x:LABELED)` or quote the name ([#856](https://github.com/partiql/partiql-lang-rust/pull/856)).
- *BREAKING* partiql-parser: `(x IS DIRECTED)` is a syntax error. Write `(x:DIRECTED)` ([#859](https://github.com/partiql/partiql-lang-rust/pull/859)).
- *BREAKING* partiql-eval: graph patterns stop after `EvalContext::max_graph_bindings` units of work per query, 1,000,000 by default. The error is fatal, also in PERMISSIVE mode ([#859](https://github.com/partiql/partiql-lang-rust/pull/859), [#860](https://github.com/partiql/partiql-lang-rust/pull/860)).
- *BREAKING* partiql-eval: an `EvalContext` whose `errors` returns a copy, rather than taking the errors, must override the new `EvalContext::has_fatal_error` ([#861](https://github.com/partiql/partiql-lang-rust/pull/861)).
- *BREAKING* partiql-logical-planner: a path mode on a part, as in `(TRAIL (a)-[e]->(b))-[f]->(c)`, applies to that part only. To restrict the whole path, write the mode before the path pattern ([#860](https://github.com/partiql/partiql-lang-rust/pull/860)).
- *BREAKING* partiql-ast-passes: an aggregate in `GRAPH_TABLE` must aggregate a variable declared under a quantifier, such as `COUNT(e.id)` ([#860](https://github.com/partiql/partiql-lang-rust/pull/860)).
- *BREAKING* partiql-ast-passes: an aggregate in a WHERE clause of `(g MATCH ...)` is an error. Use `GRAPH_TABLE` ([#860](https://github.com/partiql/partiql-lang-rust/pull/860)).
- partiql-eval: graph paths expand through an adjacency index, so each step reads only the current node's edges ([#859](https://github.com/partiql/partiql-lang-rust/pull/859)).
- partiql-ast: visitors now visit the expressions of a graph match's `COLUMNS` ([#852](https://github.com/partiql/partiql-lang-rust/pull/852)).
- partiql-eval, partiql-vm: errors name a value's type as `CAST` does (`INT`, `STRING`, `STRUCT`), where the VM wrote `int`, `string`, `tuple` ([#853](https://github.com/partiql/partiql-lang-rust/issues/853)).
- partiql-vm, pqlite: a result row leaves out an attribute whose value is MISSING (`{x: MISSING}` is now `{}`), so CTAS and INSERT store `{}`; tables written by an earlier build keep `x: MISSING` ([#751](https://github.com/partiql/partiql-lang-rust/pull/751)).
- partiql-irgen (EXPERIMENTAL): an interval literal whose string does not match its qualifier (`INTERVAL '1-2' DAY`) is now reported as `INTERNAL_ERROR`, as the reference typing results do, where it was `NOT_IMPLEMENTED` ([#768](https://github.com/partiql/partiql-lang-rust/issues/768)).
- *BREAKING* partiql-ast: `ast::List` and `ast::ListLit` gain a `kind: ListKind` field (`Array` for `[a, b]`, `Row` for `(a, b)`). Code that builds either with a struct literal must set it; a serialized AST without the field reads as `Array`.
- partiql-ast: the pretty printer writes a row value as a row, `(a, b)` (a row of one value as `(a,)`), no longer as `[a, b]`.
- *BREAKING* partiql-parser: on the right of `IN`, a lone parenthesized value is now a one-element list, as in the reference: `x IN (e)` parses as `x IN [e]` (`In.rhs` is an `Expr::List`). Queries, arrays and bags written as such, and `x IN (a, b)`, are unchanged; a row is a value (`x IN ((1, 2))` is `x IN [(1, 2)]`). Write `x IN e` for the old meaning.
- partiql-ast: the pretty printer writes an operation that binds more tightly than `IN` on its right without parentheses, and a graph match on its own there in two pairs.
- *BREAKING* partiql-parser: `Parsed`'s `ast` field replaced by `statements: Vec<AstNode<Statement>>`. The `Item` enum is renamed to `Statement` with bare variants (`Statement::Query(TopLevelQuery)`, `Statement::Ddl(DdlOp)`, `Statement::Dml(Dml)`). The single-field `Ddl` wrapper struct is removed; `DdlOp` is held directly. Code that accessed `parsed.ast` must now use `parsed.statements[0]` and match on `Statement` variants.
- *BREAKING* partiql-parser: `INSERT` and `INTO` are now reserved keywords (per SQL:2003), so they can no longer be used as bare identifiers. A query such as `SELECT x AS into FROM t` must now quote the identifier (`"into"`).
- *BREAKING* partiql-catalog: `ReadOnlyCatalog` gains a required `fn name(&self) -> &str`. External implementors must add it.
- *BREAKING* partiql-ast-passes: removes the `name_resolver` module (`NameResolver`, `KeyRegistry`). The logical planner now resolves names while lowering, clause by clause.
- partiql-logical-planner: lowering rewritten as per-clause functions with explicit scopes; FROM aliases and lateral joins resolve per the spec. With `VarRefResolution::Static`, an unqualified name with several candidate FROM bindings is a new `AstTransformError::AmbiguousReference`; `Dynamic` still picks the first non-`MISSING` candidate at evaluation time.
- partiql-logical-planner: aggregate arguments resolve against the names visible before `GROUP BY` (`SUM(c) ... GROUP BY c` sums the input's `c`).
- *BREAKING* partiql-eval: the experimental bytecode VM added in 0.15.0-alpha.1 has moved to the new `partiql-vm` crate. `partiql-eval` is back to only the tree-walking evaluator, with the same public API as 0.15.0.
- *BREAKING* partiql-parser: `INTERVAL` is now a reserved keyword, so `interval` must be quoted wherever it names something, including a path step (`t."interval"`) and a type (`CAST(x AS "INTERVAL")`, which was a custom type); a variable named `interval` would make `INTERVAL -'1' DAY` read as a subtraction. `TO` is now a non-reserved keyword. It still names a variable, a path step in an expression (`t.to`) and a function argument (`f(to: 1)`), also inside special forms such as `CAST(t.to AS INT)`. Like the other non-reserved keywords, it can no longer be, unless quoted, an alias (`AS to`, an implicit alias, `AT to`, `BY to`, `GROUP AS to`), an `EXCLUDE` path step (`EXCLUDE t.to`), a table name in `CREATE TABLE` or `INSERT INTO`, or the name of a `WITH` query; write `"to"`.
- *BREAKING* partiql-parser: `OVERLAPS` is now a non-reserved keyword. SQL:2023 lists it as reserved; it is non-reserved here on purpose, so that queries which use `overlaps` as a variable, a path step or a function name keep parsing. It still names a variable, a path step in an expression (`t.overlaps`), a function (`overlaps(1, 2)`) and a function argument (`f(overlaps: 1)`), also inside special forms such as `CAST(t.overlaps AS INT)`. Like the other non-reserved keywords, it can no longer be, unless quoted, an alias (`AS overlaps`, an implicit alias, `AT overlaps`, `BY overlaps`, `GROUP AS overlaps`), an `EXCLUDE` path step (`EXCLUDE t.overlaps`), a table name in `CREATE TABLE` or `INSERT INTO`, or the name of a `WITH` query. For example, `SELECT x AS overlaps FROM t` parsed before and is now a syntax error; write `SELECT x AS "overlaps" FROM t`.
- *BREAKING* partiql-parser: a numeric literal with an exponent (e.g. `1.5E3`) is now an approximate `Lit::DoubleLit`, as in SQL, instead of an exact `Lit::DecimalLit`; values beyond the range of a decimal (e.g. `1.7976931348623157E308`) now parse. One larger than the largest finite `f64` (e.g. `1e309`) is a syntax error, since no finite value represents it; one smaller than the smallest subnormal rounds to `0` (`1e-400` is `DoubleLit(0.0)`). Results change too, as lowering maps a `DoubleLit` to a double: `SELECT VALUE 1e2` returns the float `100e0` where it returned the decimal `100`. To keep a decimal, write the literal without an exponent (`100`, `0.0015`) or cast it (`CAST(1e2 AS DECIMAL)`).
- *BREAKING* partiql-parser: a double-quoted identifier now follows SQL: `""` is an escaped `"` (`"a""b"` names `a"b`) and a backslash stands for itself (`"a\b"` names `a\b`). Before, `"a""b"` lexed as two adjacent identifiers (so `SELECT "a""b"` meant `"a" AS "b"`), `\"` did not end the identifier (`"a\"b"` named `a\"b`) and backslash sequences other than `\"`, `\t`, `\n` and `\u` failed to lex; now `"a\"` names `a\`. To put a `"` in an identifier, write `""` (`"a""b"`, not `"a\"b"`). Code that builds quoted identifiers by escaping `"` as `\"` must switch to doubling it: otherwise input can end the identifier early, e.g. a name `x\" FROM secret --` quoted that way gives `SELECT "x\" FROM secret --" FROM t`, which now reads `SELECT "x\" FROM secret` with the rest commented out.
- partiql-ast: a case-sensitive `SymbolPrimitive` containing `"` pretty-prints with it doubled (`"a""b"`), so that it parses back. Names in graph patterns now print the same way as other names: quoted when case-sensitive, so `MATCH ("X":"L")` and `MATCH ("a b":L)` keep their case and spaces (they printed as `MATCH (X:L)` and `MATCH (a b:L)`), bare otherwise.
- partiql-ast: a `Lit::DecimalLit` or `Lit::NumericLit` with no fractional digits pretty-prints with a trailing `.` (`7.`, `9223372036854775808.`), so that it parses back to a decimal rather than an integer; before, `7.` printed as `7`, an integer. A unary `-` or `+` whose operand prints with a sign parenthesizes it (`-(-7)`, which printed as `--7`, a line comment), and a path whose root is a numeric literal or a unary operator parenthesizes the root (`(7).a` and `(-9223372036854775808).a`, which printed as `7.a`, read back as the decimal `7.` with the alias `a`).
- partiql-ast: `Lit::DoubleLit` pretty-prints in exponent notation (`1.7e3`) so that a finite, non-negative value parses back to a `DoubleLit`.
- *BREAKING* partiql-parser: `''` inside a single-quoted string now stands for one `'`, as in SQL: `'it''s'` is the 4-character string `it's`, where it was the 5-character `it''s`. This holds wherever such a string appears: a string literal, a struct key, a typed literal (`DATE '...'`), an `INTERVAL` literal, a path step (`x.'...'`) and an `EXCLUDE` step (`['...']`). A backslash still stands for itself. Fixes [#679](https://github.com/partiql/partiql-lang-rust/issues/679) and [#731](https://github.com/partiql/partiql-lang-rust/issues/731).
- *BREAKING* partiql-common, partiql-ast, partiql-value: a string containing `'` pretty-prints with it doubled (`'it''s'`), so the text parses back. This changes `Display` (`to_string()`) of such a `Value`: `<< 'it''s' >>`, which printed as `<< 'it's' >>`. `Debug` is unchanged.
- partiql-ast: a path step written as a string that is not an identifier (`x.'a b'`, `x.'it''s'`) pretty-prints as that string instead of bare; `x.'a'` still prints as `x.a`.
- *BREAKING* partiql-parser: in a single-quoted string, `''` is now the only escape and a backslash stands for itself, as in SQL. A backslash was never an escape sequence (`'a\nb'` holds a backslash and `n`, as before), but `\'` used to keep the string open. A backslash is kept as written in the literal's value. By kind of change:
  - Now parses: a string that ends in a backslash followed later by another quote, which was a lexing error (`REPLACE(s, '\', '/')`, `SELECT 'C:\dir\' AS p FROM t`).
  - Now an error: input that relied on `\'` (`'it\'s'`, `SELECT 'O\'Brien' AS v FROM t`), which parsed with the backslash kept in the value (`it\'s`, never `it's`); write `'it''s'`.
  - Changes meaning without an error: a later quote inside a line comment no longer continues the string, so `SELECT '\' FROM t --'`, one string before, is now a query over `t`. Code that builds string literals by escaping `'` as `\'` must switch to doubling it: otherwise input can end the literal early, e.g. a value `x\' OR 1=1 --` quoted that way gives `SELECT * FROM t WHERE name = 'x\' OR 1=1 --'`, one literal before and now a condition with a live `OR 1=1`.
  - Changes value without an error: the token no longer drops quotes at its ends, and `''` now stands for one `'` (see the `''` entry above), so `'a'''` holds `a'` (it held `a`), `'''a'` holds `'a` (it held `a`) and `''''` holds `'` (it held the empty string). So the escape of `x LIKE p ESCAPE ''''`, which was the empty string, is now `'`.
- *BREAKING* partiql-parser: `OVER` and `PARTITION` are now non-reserved keywords. They still name a variable, a path step in an expression (`t.over`) and a function argument (`f(over: 1)`), also inside special forms such as `CAST(t.over AS INT)`. Like the other non-reserved keywords, they can no longer be, unless quoted, an alias (`AS over`, an implicit alias, `AT over`, `BY over`, `GROUP AS over`), an `EXCLUDE` path step (`EXCLUDE t.over`), a table name in `CREATE TABLE` or `INSERT INTO`, or the name of a `WITH` query; write `"over"`. `IGNORE` and `RESPECT` stay identifiers: only `IGNORE NULLS` and `RESPECT NULLS` not followed by `FIRST` or `LAST` are a null treatment, so `ORDER BY ignore NULLS FIRST` still sorts by `ignore`.
- *BREAKING* partiql-ast, partiql-parser: `Type::CharacterType` and `Type::CharacterVaryingType` now carry the length, `Option<u32>`, so code that matches the unit variants must change. Every spelling (`CHAR`, `CHARACTER`, `VARCHAR`, `CHAR VARYING`, `CHARACTER VARYING`, each with an optional `(n)`; unquoted, any case) parses to them as the target of `CAST`, `CAN_CAST`, `CAN_LOSSLESS_CAST` and `TRY_CAST`, as a named argument of any call, and in `MAP<k, v>`, and the one-word spellings also after `IS` (two words there read as a type and an alias); before, most of these were expressions (a variable `VARCHAR`, a call `VARCHAR(3)`) or a `CustomType`. A length that is not one unsigned integer up to 2147483647 is a syntax error; `VARCHAR(0)` parses and is rejected in planning. An unquoted `varchar` or `char` as the value of a named argument is now the type, even where it named a variable or a function: quote it (`"varchar"`) to keep the name. The value operands of the other special forms, which the parser writes as named arguments (`COUNT(DISTINCT char)`, `TRIM(BOTH FROM varchar)`, `SUBSTRING(s FROM char)`, ...), stay values, and so do positional arguments. Lowering a call with a type argument other than `CAST` reports `NotYetImplemented`.
- *BREAKING* partiql-parser: `MAP` is now a reserved keyword, so that `MAP<...>` after `IS` or in `CAST(... AS ...)` cannot also read as `map < ...`; `map` must be quoted wherever it names something: a variable (`SELECT "map" FROM t`), a path step (`t."map"`), a function (`"map"(1)`), a table (`FROM "map"`), an alias (`AS "map"`) or the name of a function argument (`f("map": 1)`; a quoted argument name matches case-sensitively). Identifiers that merely start with `map`, such as `map_keys`, are unaffected. A bare `MAP` after `IS` (`x IS MAP`, `NULL IS MAP`, `x IS NOT MAP`) still parses, with the tree it had before (`IS <expr>` with the name `MAP`, as for `x IS INT`); only `MAP<...>` makes an `IsType`.
- *BREAKING* partiql-logical: `Type::CharacterType` and `Type::CharacterVaryingType` now carry the length, `Option<u32>` (`None` when none is written), so code that matches the unit variants must change; a serialized plan changes shape too. A new `ValueExpr::CastExpr(CastExpr { expr, as_type })` is the plan of a `CAST` (`CastExpr` is `#[non_exhaustive]`, built with `CastExpr::new`) ([#787](https://github.com/partiql/partiql-lang-rust/issues/787)).
- *BREAKING* partiql-value: `PartialEq` on `List`, `Bag` and `Tuple` follows `eqg`: a nested NULL no longer equals a nested MISSING, and nested numbers compare by exact value.
- *BREAKING* partiql-eval: in a subquery, `FROM t` reads the table `t` before an enclosing query's variable `t`. To read the variable, write `FROM @t` ([#1004](https://github.com/partiql/partiql-lang-rust/pull/1004)).
- *BREAKING* partiql-eval: an `EvalContext` that wraps another must pass on the new `EvalContext::session_binding` ([#1004](https://github.com/partiql/partiql-lang-rust/pull/1004)).
- *BREAKING* partiql-value, partiql-eval, partiql-vm (EXPERIMENTAL): `DATE` and `TIMESTAMP` values compare as instants, and a value without a time zone is in UTC, as in partiql-lang-kotlin 1.9.0. `DATE '2020-01-02' = TIMESTAMP '2020-01-02 00:00:00'` was false ([#1044](https://github.com/partiql/partiql-lang-rust/pull/1044)).
- *BREAKING* partiql-value: `==`, `Hash` and `Ord` of `DateTime` follow the same rule, so sorted or hashed values can move. A `TIME` equals the same `TIME WITH TIME ZONE` in UTC and sorts before every other datetime ([#1044](https://github.com/partiql/partiql-lang-rust/pull/1044)).
- *BREAKING* partiql-eval: `<` of a `TIME` and a value with a date is MISSING, or an error in strict mode. `DATE '2020-01-02' < TIME '10:00:00'` was true ([#1044](https://github.com/partiql/partiql-lang-rust/pull/1044)).
- *BREAKING* partiql-value: `Interval::add_to` is `None` when the month does not have the day, or the year is not 1 to 9999. It used the last day of the month ([#1044](https://github.com/partiql/partiql-lang-rust/pull/1044)).
- *BREAKING* partiql-json, partiql-eval, partiql-vm (EXPERIMENTAL): `JSON_VALUE ... RETURNING` a datetime type reads a string as `CAST` does. It was an error for `ON ERROR` ([#1044](https://github.com/partiql/partiql-lang-rust/pull/1044)).

### Added
- partiql-value: `RefTupleView::tuple_fields_named`, with a default, gives the fields with the given names. partiql-eval binds only the names that a subquery reads ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- partiql-ast-passes (EXPERIMENTAL): `GraphAnalysis::where_places` and `unreadable`, `WherePlace`, `GraphVariable::other_spellings` and `find_graph_name` tell a planner where a `WHERE` runs and what a name reads ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- partiql-graph (EXPERIMENTAL): `plan::Where` is a `WHERE` and the work of testing it once. `PathPatternMatch::SelectiveEnds` and `reach::ends_only` are for a match that is read only through the ends of its paths ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- partiql-graph (EXPERIMENTAL): `seed::SeedEdits` updates a graph's index of names from the changed elements ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- partiql-eval, partiql-vm (EXPERIMENTAL): text casts to `DATE`, `TIME`, `TIMESTAMP` and `TIMESTAMP WITH TIME ZONE`, as in `CAST('2020-01-02' AS DATE)`. Text that is not one is `MISSING`, or an error in strict mode ([#1044](https://github.com/partiql/partiql-lang-rust/pull/1044)).
- pqlite (EXPERIMENTAL): the REPL and a script on stdin say once when a property graph is too large for the graph cache, with a `--graph-cache-bytes` that keeps it ([#1041](https://github.com/partiql/partiql-lang-rust/pull/1041)).
- partiql-value, partiql-vm (EXPERIMENTAL): `TopologyBuilder::nodes_of`, `edges_of` and `edge_count`, and `VmGraph::into_payloads` with `GraphPayloads`, make a graph from another one ([#1041](https://github.com/partiql/partiql-lang-rust/pull/1041)).
- partiql-graph (EXPERIMENTAL): `GraphExpand::known_node_count`, with a default, gives the number of nodes that match a node pattern when the graph knows it without a scan ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- partiql-graph (EXPERIMENTAL): `lower::distinct_graph_match`, so that an engine gives one row per element for an `EXISTS` over a graph match ([#1038](https://github.com/partiql/partiql-lang-rust/pull/1038)).
- partiql-graph (EXPERIMENTAL): `GraphEvaluator::with_ends_only` is for a caller that reads no whole path, so fewer paths are built ([#1039](https://github.com/partiql/partiql-lang-rust/pull/1039)).
- partiql-value, partiql-vm (EXPERIMENTAL): `GraphPayloads::try_replace` and `try_remove` change the payloads of a graph, and `ElementIds::iter` gives the ids ([#1043](https://github.com/partiql/partiql-lang-rust/pull/1043)).
- partiql-graph (EXPERIMENTAL): `GraphHost::property` gives a host's property to the new `ValueFilter::Compare`, a comparison in a path `WHERE`. By default it gives none ([#1030](https://github.com/partiql/partiql-lang-rust/pull/1030)).
- pqlite (EXPERIMENTAL): `read()` reads CSV and TSV files. Each column gets one type from all of its values, and a second argument has the options ([#1022](https://github.com/partiql/partiql-lang-rust/pull/1022)).
- pqlite (EXPERIMENTAL): `exec --format json` writes JSON Lines and `--format csv` writes CSV. A closed output pipe ends pqlite quietly, also after `.help` ([#1022](https://github.com/partiql/partiql-lang-rust/pull/1022), [#1033](https://github.com/partiql/partiql-lang-rust/pull/1033)).
- pqlite (EXPERIMENTAL): `.tables`, `.schema` and `.graphs` show what is in a database. A script stops at a REPL command that fails. A terminal shows a control character as `�` ([#1022](https://github.com/partiql/partiql-lang-rust/pull/1022)).
- partiql-tools (EXPERIMENTAL): `render_query_json`, `render_query_csv`, `closest`, and `PqliteSession::show_tables`, `show_schema` and `show_graphs` ([#1022](https://github.com/partiql/partiql-lang-rust/pull/1022)).
- pqlite (EXPERIMENTAL): `exec --file script.sql` runs the statements in a file, and `pqlite open db < script.sql` runs a script and exits, where it ran nothing. `help`, `exit` and `quit` work without a dot ([#1010](https://github.com/partiql/partiql-lang-rust/pull/1010)).
- partiql-value (EXPERIMENTAL): `DateTime::parse_date`, `parse_time` and `parse_timestamp` with `TextForm`, `DateTime::since` and `compare`, and `Interval::checked_add` ([#1044](https://github.com/partiql/partiql-lang-rust/pull/1044)).
- partiql-json-item, partiql-json (EXPERIMENTAL): `parse_date`, `parse_time` and `parse_timestamp` with `TextForm`, and `CastError::InvalidDatetime` ([#1044](https://github.com/partiql/partiql-lang-rust/pull/1044)).
- partiql-eval, partiql-vm (EXPERIMENTAL): a datetime minus a datetime is an interval, as in `DATE '2025-03-01' - DATE '2025-02-01'` ([#1044](https://github.com/partiql/partiql-lang-rust/pull/1044)).
- partiql-eval, partiql-vm (EXPERIMENTAL): `+` and `-` add an interval to a datetime or another interval, and subtract it. A day that the month does not have, as in `DATE '2025-01-31' + INTERVAL '1' MONTH`, gives MISSING, or an error in strict mode ([#1044](https://github.com/partiql/partiql-lang-rust/pull/1044)).
- partiql-logical: `CallName::InRows` is `IN` over a SQL `SELECT` of several columns or of `*` ([#1011](https://github.com/partiql/partiql-lang-rust/pull/1011)).
- partiql-tools (EXPERIMENTAL): `GraphSettings::build_threads`, `default_build_threads` and `MAX_GRAPH_BUILD_THREADS`, for the threads that build a property graph ([#1013](https://github.com/partiql/partiql-lang-rust/pull/1013)).
- partiql-vm, partiql-value (EXPERIMENTAL): `VmGraph::try_from_payloads` takes `PayloadValue`s, and `TopologyBuilder` takes many `ElementIds` at once and has `reserve` and `edge_id` ([#1013](https://github.com/partiql/partiql-lang-rust/pull/1013)).
- partiql-graph (EXPERIMENTAL): `materialize` has `ElementId`, `ElementCost` and `has_distinct_aliases`, for a builder that makes the ids and charges that `Materializer` makes ([#1013](https://github.com/partiql/partiql-lang-rust/pull/1013)).
- pqlite (EXPERIMENTAL): `pqlite graph DB`, or `.graph` in the REPL, shows a property graph in the browser and lights up the nodes and edges that each query matched. The page is on 127.0.0.1 only and never writes ([#1006](https://github.com/partiql/partiql-lang-rust/pull/1006)).
- pqlite (EXPERIMENTAL): the graph page also lights up patterns in `FROM` subqueries and `OUTER UNION`, and draws graphs of up to 250,000 rows again after a write ([#1015](https://github.com/partiql/partiql-lang-rust/pull/1015)).
- partiql-vm (EXPERIMENTAL): `ExecutionContext::with_match_elements` and `MATCH_ELEMENTS` give each row of a graph match the elements of its paths, and `VmGraph::with_payload` reads an element's properties ([#1006](https://github.com/partiql/partiql-lang-rust/pull/1006)).
- pqlite (EXPERIMENTAL): `UPDATE t [AS a] SET path = expr, ... [WHERE cond]` and `DELETE FROM t [AS a] [WHERE cond]` change and remove rows. The first one that changes a row stamps the file with schema version 6 ([#1007](https://github.com/partiql/partiql-lang-rust/pull/1007)).
- partiql-parser, partiql-logical-planner: `UPDATE` and `DELETE` parse, and `lower_statement` lowers them to `LogicalStatement::Update` and `Delete`. `DELETE`, `UPDATE` and `SET` stay usable as names. One `UPDATE` has at most 1023 assignments, and its targets may not overlap in any case ([#1007](https://github.com/partiql/partiql-lang-rust/pull/1007), [#1014](https://github.com/partiql/partiql-lang-rust/pull/1014)).
- partiql-logical: `UpdateTarget`, `UpdateStep` and `ROW_POSITION`. partiql-ast-passes: `AstTransformError::InvalidDml` ([#1007](https://github.com/partiql/partiql-lang-rust/pull/1007)).
- partiql-value, partiql-vm (EXPERIMENTAL): `TopologyBuilder` builds a graph's topology from tables of elements, and `VmGraph::try_from_owned` converts a graph without copying its text ([#1008](https://github.com/partiql/partiql-lang-rust/pull/1008)).
- partiql-parser, partiql-logical-planner, partiql-logical: `DROP TABLE [IF EXISTS] t [RESTRICT | CASCADE]` parses, and `lower_statement` lowers it to `LogicalStatement::DropTable`. `CASCADE` is not implemented yet ([#1014](https://github.com/partiql/partiql-lang-rust/pull/1014), [#1018](https://github.com/partiql/partiql-lang-rust/pull/1018)).
- pqlite (EXPERIMENTAL): `DROP TABLE [IF EXISTS] t [RESTRICT]` removes a table and its rows. A table that a property graph reads stays, and the error names the graph ([#1014](https://github.com/partiql/partiql-lang-rust/pull/1014), [#1018](https://github.com/partiql/partiql-lang-rust/pull/1018)).
- partiql-value, partiql-graph, partiql-vm (EXPERIMENTAL): `GraphTopology::heap_bytes`, `SeedIndexes::heap_bytes`, `VmGraph::heap_bytes` and `VmGraph::index_bytes` give about how much memory a graph and its indexes take, and `seed::allocated_bytes` what one allocation takes ([#997](https://github.com/partiql/partiql-lang-rust/pull/997)).
- partiql-vm (EXPERIMENTAL): `ExecutionContext::with_max_join_memory` limits the memory of a query's hash joins, 1 GiB by default. Past it, the inner side runs once per batch of outer rows ([#1003](https://github.com/partiql/partiql-lang-rust/pull/1003)).
- partiql-graph (EXPERIMENTAL): `GraphWork::restore` takes back the work of matches that an engine drops and runs again ([#1003](https://github.com/partiql/partiql-lang-rust/pull/1003)).
- pqlite (EXPERIMENTAL): `--max-match-work N`, and `.match-work N` in the REPL, set how much work the graph matching of a statement may do. The error of a query that reaches the limit says how to raise it ([#995](https://github.com/partiql/partiql-lang-rust/pull/995)).
- partiql-graph (EXPERIMENTAL): `plan::TripleStepMatch::has_no_where` tells an engine whether expanding a step evaluates no WHERE ([#994](https://github.com/partiql/partiql-lang-rust/pull/994)).
- partiql-graph (EXPERIMENTAL): `GraphHost::proven_where` and `kernel::proven_where` give an engine one test for a proven WHERE, to run at every node of a scan ([#991](https://github.com/partiql/partiql-lang-rust/pull/991)).
- partiql-value: `Tuple::attr_position`, `Tuple::value_at` and `GraphTopology::labeled_nodes` ([#987](https://github.com/partiql/partiql-lang-rust/pull/987)).
- partiql-graph (EXPERIMENTAL): `lower::grouped_graph_match`, `MatchGroup`, `GroupedScan` and `GraphEvaluator::visit_groups`, so that an engine counts the matches of a `GROUP BY` per element ([#983](https://github.com/partiql/partiql-lang-rust/pull/983)).
- partiql-vm (EXPERIMENTAL): `RegisterReader::to_value` copies a row to a `Value` that outlives it ([#976](https://github.com/partiql/partiql-lang-rust/pull/976)).
- partiql-vm: `CASE`, searched and simple. A branch runs only when it is taken ([#961](https://github.com/partiql/partiql-lang-rust/pull/961)).
- partiql-logical-planner, partiql-eval, partiql-vm: `<expr> IS [NOT] STRING`, `STRUCT` and `LIST` ([#961](https://github.com/partiql/partiql-lang-rust/pull/961)).
- partiql-graph-store (EXPERIMENTAL): a new crate with `GraphStore`, the trait a graph that PartiQL does not own implements. Its `testkit` feature has `check_store`, which checks a store against the trait's rules. A store may also keep counts by label and a list of the nodes of each label ([#966](https://github.com/partiql/partiql-lang-rust/pull/966), [#979](https://github.com/partiql/partiql-lang-rust/pull/979), [#987](https://github.com/partiql/partiql-lang-rust/pull/987)).
- partiql-eval, partiql-vm (EXPERIMENTAL): graph matching runs over a graph store, bound as `Graph::Store` or `GraphHandle::Store`. A store that fails is a fatal error in both modes ([#966](https://github.com/partiql/partiql-lang-rust/pull/966)).
- partiql-logical: `ValueExpr::is_boolean_or_unknown` tells whether an expression can only be a boolean, `NULL` or `MISSING` ([#968](https://github.com/partiql/partiql-lang-rust/pull/968)).
- pqlite (EXPERIMENTAL): `CREATE PROPERTY GRAPH` and `DROP PROPERTY GRAPH` run, and `MATCH` reads the graph by name, built from its tables' rows for each statement. The first one stamps schema version 5.
- partiql-logical, partiql-logical-planner (EXPERIMENTAL): `LogicalStatement::CreatePropertyGraph` and `DropPropertyGraph` plan the two statements, and `PropertyGraphDef` holds the checked definition.
- partiql-graph (EXPERIMENTAL): `materialize` builds the graph of a `PropertyGraphDef` from rows, with errors 22004, 22G0L and 22000 for rows that make no graph.
- partiql-catalog: `ReadOnlyCatalog::is_property_graph` tells the planner which names are property graphs. It defaults to none.
- partiql-graph (EXPERIMENTAL): `kernel` and `seed` hold the node WHERE kernels and seed indexes both engines use, over any graph that implements `kernel::NodePayloads`. partiql-value's `Derived` keeps them with a graph value.
- pqlite (EXPERIMENTAL): `read()` and friends read `$json` Ion as a value of type JSON, text output prints it in a form that reads back, and tables store it. The first one stored stamps schema version 4 ([#951](https://github.com/partiql/partiql-lang-rust/pull/951)).
- partiql-extension-ion (EXPERIMENTAL): new `is_json` and `decode_json` read one `$json` value from any Ion reader ([#951](https://github.com/partiql/partiql-lang-rust/pull/951)).
- partiql-eval, partiql-vm (EXPERIMENTAL): every comparison that reaches a value of type JSON at any depth is FEATURE_NOT_SUPPORTED, fatal, as RFC 0107 leaves comparison for later: `=`, `<`, `BETWEEN`, `IN`, joins, `DISTINCT`, `GROUP BY`, `ORDER BY`, `MIN`, `MAX` and the matching set operations ([#953](https://github.com/partiql/partiql-lang-rust/pull/953)).
- partiql-logical: `Type::name` gives the name of a `CAST` target, such as `DOUBLE PRECISION`, that lowering and both engines use in their messages ([#953](https://github.com/partiql/partiql-lang-rust/pull/953)).
- partiql-value, partiql-json (EXPERIMENTAL): `Value::contains_json`, and `feature::COMPARISON` names the refusal ([#953](https://github.com/partiql/partiql-lang-rust/pull/953)).
- pqlite: decoded stored graphs are kept between statements, within `--graph-cache-bytes` (default 1 GiB), and a commit drops them ([#946](https://github.com/partiql/partiql-lang-rust/pull/946)).
- partiql-vm: `EngineError::Graph` for a graph match that stops ([#940](https://github.com/partiql/partiql-lang-rust/pull/940)).
- partiql-vm, pqlite: run `GRAPH_TABLE` and `(g MATCH ...)` with partiql-eval's matcher, so results, errors and graph work match. `ExecutionContext::with_max_graph_bindings` sets the budget and `PartiQLVM::graph_work_used` reads the work ([#940](https://github.com/partiql/partiql-lang-rust/pull/940)).
- partiql-graph (EXPERIMENTAL): `reach`, `GraphEvaluator::visit_rows`, which also passes each row's paths, and `lower::counted_graph_match`, `node_only_reads` and their helpers, so the VM plans graph matches as partiql-eval does ([#940](https://github.com/partiql/partiql-lang-rust/pull/940)).
- partiql-eval, partiql-vm (EXPERIMENTAL): `FROM` and set-operation operands iterate an SQL/JSON array, one row of type JSON per element, with `AT` from 0 ([#948](https://github.com/partiql/partiql-lang-rust/pull/948)).
- partiql-logical-planner, partiql-eval, partiql-vm (EXPERIMENTAL): a path step, `UNPIVOT` and `SELECT x.*` on a value of type JSON are FEATURE_NOT_SUPPORTED, as in partiql-lang-kotlin 1.9.0, and `||`, and `IN` with JSON on the right, are FUNCTION_TYPE_MISMATCH ([#948](https://github.com/partiql/partiql-lang-rust/pull/948)).
- partiql-logical-planner, partiql-eval, partiql-vm (EXPERIMENTAL): `CAST` into and out of JSON follows RFC 0107. `CAST(j AS JSON)` gives `j` and `CAST(NULL AS JSON)` gives NULL, and other such casts are refused, at compile time when lowering knows the types ([#953](https://github.com/partiql/partiql-lang-rust/pull/953)).
- partiql-json, partiql-logical (EXPERIMENTAL): `feature` names those refusals, `JsonError` has `UndefinedCast` and `OperatorTypeMismatch`, and `Type::JsonType` is the target of a `CAST` to JSON ([#948](https://github.com/partiql/partiql-lang-rust/pull/948), [#953](https://github.com/partiql/partiql-lang-rust/pull/953)).
- docs: a [guide to SQL/JSON](docs/json.md), with the forms that are not supported and what to write instead ([#963](https://github.com/partiql/partiql-lang-rust/pull/963)).
- partiql-eval (EXPERIMENTAL): new `PlanningError::InvalidPlan`, for a plan that holds a JSON operator lowering would not build ([#963](https://github.com/partiql/partiql-lang-rust/pull/963)).
- pqlite: `--max-graph-nodes`, `--max-graph-edges` and `--max-graph-bytes` cap a graph when it is stored. `--max-graph-bindings` and `--max-query-budget` set the graph work budget and its cap, and `.budget` changes it in the REPL ([#930](https://github.com/partiql/partiql-lang-rust/pull/930)).
- partiql-value (EXPERIMENTAL): `SimpleGraph::derived` keeps one value per type that a caller derives from a graph value ([#939](https://github.com/partiql/partiql-lang-rust/pull/939)).
- partiql-logical-planner, partiql-logical: plan path search prefixes such as `ANY SHORTEST` as `PathPatternMatch::Selective`. `KEEP` and explicit `ALL` with a path mode run too ([#917](https://github.com/partiql/partiql-lang-rust/pull/917)).
- pqlite: tables store graph values, as fields and as whole rows ([#924](https://github.com/partiql/partiql-lang-rust/pull/924)).
- partiql-extension-ion: PartiQL-encoded Ion writes graphs as `$graph::` values that read back equal. `decode::decode_graph` and `decode::is_graph` read one from any Ion reader, and under its depth limit a value too deep is `IonDecodeError::TooDeep` and an `$ion::` payload `IonDecodeError::BoxedUnderDepthLimit` ([#919](https://github.com/partiql/partiql-lang-rust/pull/919)).
- partiql-vm (EXPERIMENTAL): values of type JSON (`ValueType::Json`), and `JSON(...)`, `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` run on the VM. `ExecutionContext::with_max_json_steps` sets the budget, and `with_now` the clock ([#941](https://github.com/partiql/partiql-lang-rust/pull/941)).
- partiql-vm: graph values (`ValueType::Graph`, now `#[non_exhaustive]`). `VmGraph::try_from_simple` and `to_simple` convert from and to `SimpleGraph`, sharing its topology, and `visit_payloads` visits each element's payload as a value view ([#913](https://github.com/partiql/partiql-lang-rust/pull/913), [#924](https://github.com/partiql/partiql-lang-rust/pull/924)).
- partiql-vm: graph values compare as in `partiql-eval`, structurally, for `=`, `DISTINCT`, `GROUP BY` and `ORDER BY`, where a graph sorts after a bag ([#913](https://github.com/partiql/partiql-lang-rust/pull/913)).
- partiql-value: `SimpleGraph::try_from_parts` builds a graph from a shared topology and its payloads, or fails with `GraphBuildError::PayloadCountMismatch` ([#913](https://github.com/partiql/partiql-lang-rust/pull/913)).
- partiql-parser, partiql-logical-planner, partiql-eval: EXPERIMENTAL `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` parse and lower with every clause, and lowering refuses what partiql-lang-kotlin 1.9.0 refuses ([#909](https://github.com/partiql/partiql-lang-rust/pull/909)). partiql-eval runs them, with a work budget per path call that `BasicContext::with_max_json_steps` sets ([#932](https://github.com/partiql/partiql-lang-rust/pull/932)).
- partiql-logical-planner, partiql-eval: EXPERIMENTAL `JSON(...)` runs on the legacy engine. An input of a known non-string type, such as `JSON(42)`, is a lowering error ([#900](https://github.com/partiql/partiql-lang-rust/pull/900)).
- partiql-eval (EXPERIMENTAL): in `Strict` mode, `FROM` over a value of type JSON that is not an array is TYPE_UNEXPECTED ([#932](https://github.com/partiql/partiql-lang-rust/pull/932)).
- partiql-json (EXPERIMENTAL): a new crate that parses JSON text, with partiql-lang-kotlin 1.9.0's error codes, reasons and offsets, and writes it ([#897](https://github.com/partiql/partiql-lang-rust/pull/897), [#899](https://github.com/partiql/partiql-lang-rust/pull/899)).
- partiql-json (EXPERIMENTAL): SQL/JSON paths compile once and run in lax and strict mode, with the item methods, exact numbers, a step budget and memory caps ([#894](https://github.com/partiql/partiql-lang-rust/pull/894), [#907](https://github.com/partiql/partiql-lang-rust/pull/907), [#927](https://github.com/partiql/partiql-lang-rust/pull/927)).
- partiql-json (EXPERIMENTAL): `ops` runs `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS`, and `cast::json_value_cast` is the `RETURNING` cast. `SqlIn::UnsupportedDatetime` is a datetime that an SQL/JSON item can't hold. `JsonError` carries partiql-lang-kotlin's codes ([#900](https://github.com/partiql/partiql-lang-rust/pull/900), [#905](https://github.com/partiql/partiql-lang-rust/pull/905), [#909](https://github.com/partiql/partiql-lang-rust/pull/909), [#932](https://github.com/partiql/partiql-lang-rust/pull/932)).
- partiql-parser, partiql-ast: EXPERIMENTAL `JSON(text [FORMAT JSON] [WITH | WITHOUT UNIQUE [KEYS]])` parses and pretty-prints. `json`, `format`, `unique` and `keys` stay names ([#891](https://github.com/partiql/partiql-lang-rust/pull/891)).
- partiql-json-item (EXPERIMENTAL): a new crate that holds SQL/JSON items as a validated byte tape, with a builder, `==`, `Hash`, a canonical `Ord` that is not an SQL order, and the `$json` Ion form as `Display` ([#888](https://github.com/partiql/partiql-lang-rust/pull/888), [#892](https://github.com/partiql/partiql-lang-rust/pull/892), [#910](https://github.com/partiql/partiql-lang-rust/pull/910), [#932](https://github.com/partiql/partiql-lang-rust/pull/932)).
- partiql-value: `GraphTopology` holds a graph's ids, labels, edge ends, adjacency index and order, built once per graph; read it with `SimpleGraph::topology()` ([#889](https://github.com/partiql/partiql-lang-rust/pull/889)).
- partiql-value: `GraphBuilder<P>` builds graphs of any payload type that implements `GraphPayload`, and rejects one past a `u32` limit with `GraphBuildError::TooLarge` ([#889](https://github.com/partiql/partiql-lang-rust/pull/889)).
- partiql-eval: `EvaluationError::Graph` holds a graph error kind with no variant of its own, and is fatal when that kind is ([#889](https://github.com/partiql/partiql-lang-rust/pull/889)).
- partiql-parser, partiql-ast: `CREATE PROPERTY GRAPH` and `DROP PROPERTY GRAPH` parse and pretty-print (SQL/PGQ §11.19, §11.27). No keyword becomes reserved.
- partiql-logical-planner: both statements report missing `KEY`, `KEY ... REFERENCES` or `RESTRICT`, then "not yet implemented"; `CASCADE` reports not yet implemented (G980).
- partiql-logical-planner, partiql-eval, partiql-vm: `<expr> IS [NOT] DATE | TIME | TIMESTAMP` lowers and evaluates; `IS TIME | TIMESTAMP WITH TIME ZONE` and `IS TIME | TIMESTAMP (p)` report `NotYetImplemented` ([#784](https://github.com/partiql/partiql-lang-rust/issues/784)).
- partiql-logical-planner, partiql-eval, partiql-vm: `&` is the bitwise AND of two integers (new `partiql_logical::BinaryOp::BitwiseAnd`) ([#784](https://github.com/partiql/partiql-lang-rust/issues/784)).
- partiql-logical-planner, partiql-eval, partiql-vm: the `OVERLAPS` predicate (SQL:2023 8.14) is lowered and evaluated by both evaluators ([#765](https://github.com/partiql/partiql-lang-rust/issues/765)); a period is an array `[a, b]`, a row value `(a, b)` or a bag of two values, a start datetime and an end datetime or an interval. Below a microsecond the VM's results can differ, as its datetimes hold microseconds.
- partiql-logical-planner, partiql-eval, partiql-vm: `DATE`, `TIME`, `TIMESTAMP` and `INTERVAL` literals are lowered and evaluated ([#730](https://github.com/partiql/partiql-lang-rust/issues/730), [#765](https://github.com/partiql/partiql-lang-rust/issues/765)); a literal whose text is no value of its type is an `AstTransformError::Literal`. A datetime literal's written precision is checked but not applied yet.
- partiql-parser, partiql-logical-planner, partiql-eval: `GRAPH_TABLE (g MATCH ... COLUMNS (...)) [AS] r` (SQL/PGQ §7.1). An absent property `x.p` is MISSING ([#852](https://github.com/partiql/partiql-lang-rust/pull/852)).
- partiql-value: graphs keep element ids and compare, hash, order and serialize structurally. Build them with `GraphBuilder` or `SimpleGraph::try_from_spec` ([#843](https://github.com/partiql/partiql-lang-rust/pull/843)).
- partiql-parser, partiql-logical-planner, partiql-eval: the graph functions `ELEMENT_ID`, `SAME`, `ALL_DIFFERENT` and `PROPERTY_EXISTS`, and the predicates `IS [NOT] LABELED`, `IS [NOT] DIRECTED`, `IS [NOT] SOURCE OF` and `IS [NOT] DESTINATION OF`, in `GRAPH_TABLE` ([#856](https://github.com/partiql/partiql-lang-rust/pull/856), [#859](https://github.com/partiql/partiql-lang-rust/pull/859)).
- partiql-logical-planner, partiql-eval: several path patterns in one MATCH, joined on shared variables, and the match modes `REPEATABLE ELEMENTS` and `DIFFERENT EDGES` ([#859](https://github.com/partiql/partiql-lang-rust/pull/859)).
- partiql-eval: a graph work budget, `EvalContext::max_graph_bindings`. Set it with `BasicContext::with_max_graph_bindings` ([#859](https://github.com/partiql/partiql-lang-rust/pull/859), [#860](https://github.com/partiql/partiql-lang-rust/pull/860)).
- partiql-graph (EXPERIMENTAL): a new crate for graph pattern matching; partiql-eval runs it through `GraphHost` ([#881](https://github.com/partiql/partiql-lang-rust/pull/881)). `GraphEvaluator::count_rows` counts matches without building rows ([#911](https://github.com/partiql/partiql-lang-rust/pull/911), [#914](https://github.com/partiql/partiql-lang-rust/pull/914), [#935](https://github.com/partiql/partiql-lang-rust/pull/935)), and `GraphHost::seed` seeds a head from an index of its WHERE equality ([#912](https://github.com/partiql/partiql-lang-rust/pull/912), [#914](https://github.com/partiql/partiql-lang-rust/pull/914)); path search prefixes run per first and last node (SQL/PGQ §9.8), and `ANY k` keeps the `k` shortest paths ([#921](https://github.com/partiql/partiql-lang-rust/pull/921)). `GraphHost::node_where` lets a host answer a node WHERE once per node ([#929](https://github.com/partiql/partiql-lang-rust/pull/929)). `lower`, `element`, `SimpleGraphEngine::over_topology` and `GraphHost::failed` give another engine the plan, the element functions and the matcher ([#936](https://github.com/partiql/partiql-lang-rust/pull/936)). A store can implement the defaulted `GraphExpand::count_steps_except` for the unrolled count ([#935](https://github.com/partiql/partiql-lang-rust/pull/935)).
- partiql-logical-planner, partiql-eval: graph quantifiers such as `{m,n}`, `*` and `+`, path modes on parenthesized paths, and aggregates over group variables, such as `SUM(e.w)`. Bounds are at most 1000 ([#860](https://github.com/partiql/partiql-lang-rust/pull/860)).
- partiql-parser, partiql-logical-planner, partiql-eval: path variables, as in `MATCH p = (a) -[e]-> (b)`, and `PATH_LENGTH(p)` in `GRAPH_TABLE` `COLUMNS` (G004, G802). Path variables in `(g MATCH ...)` and subpath variables are errors ([#872](https://github.com/partiql/partiql-lang-rust/pull/872)).
- partiql-ast, partiql-common, partiql-logical, partiql-value, partiql-eval: public types for graph syntax, plans, bindings and limits, such as `ast::Expr::GraphElementCall`, `MAX_GRAPH_QUANTIFIER_BOUND`, `PathPatternMatch::Graph`, `PathPatternMatch::Group`, `ValueExpr::GraphElementCall`, `GraphPathVariable`, `RefTupleView::graph_element`, `GraphIndex` and `GraphLimitContext` ([#856](https://github.com/partiql/partiql-lang-rust/pull/856), [#859](https://github.com/partiql/partiql-lang-rust/pull/859), [#860](https://github.com/partiql/partiql-lang-rust/pull/860), [#872](https://github.com/partiql/partiql-lang-rust/pull/872)).
- partiql: a graph criterion suite over pinned power-law graphs of 10k, 100k and 1M edges, with a pinned count and budget per query, checked against an oracle. B9 times the graph build, which builds the index ([#889](https://github.com/partiql/partiql-lang-rust/pull/889)).
- pqlite: table functions `read(path)`, `stdin()`, `exec(command)` and `curl(url)` read JSON or Ion rows from a file, stdin, a shell command or an HTTP GET; queries can run commands and make network requests through them ([#851](https://github.com/partiql/partiql-lang-rust/pull/851)).
- partiql-vm: index paths, `a[0]` and `a[expr]`, on lists; a missing element is MISSING, or an error in strict mode ([#751](https://github.com/partiql/partiql-lang-rust/pull/751)).
- partiql-vm: `FROM ... AT i`, each row's position in a list source ([#751](https://github.com/partiql/partiql-lang-rust/pull/751)).
- partiql-logical-planner, partiql-eval, partiql-vm: `CAST(x AS <type>)` is lowered and evaluated by both evaluators for the scalar, text, datetime and collection types ([#787](https://github.com/partiql/partiql-lang-rust/issues/787)). A value that does not convert is MISSING, or in strict mode an evaluation error; a zoned datetime cast to text keeps its offset. Other targets, and `CAN_CAST`, `CAN_LOSSLESS_CAST` and `TRY_CAST`, still report `NotYetImplemented`.
- partiql-conformance-typing (new, not published): reference typed plans for the PartiQL typing cases, a plan comparator, a runner for the shared `partiql-tests-typing` cases, and ratchet ledgers.
- partiql-types (EXPERIMENTAL): `PartiqlShape::of(Static)`, a nullable static shape without a node id (as `PartiqlNoIdShapeBuilder` builds it), `PartiqlShape::element_type()`, the element of an `ARRAY` or `BAG`, and `StructType::constraints()`, the constraints a struct was built with (read-only).
- partiql-irgen (EXPERIMENTAL): first part of the typed planner. `Planner::plan` lowers a parsed statement to a typed `partiql_ir::Plan` against a `partiql_catalog::typed::Session` and reports problems to a `ProblemListener`; other constructs report `NOT_IMPLEMENTED`. Planning is bounded on untrusted text by `MAX_NESTING`, `MAX_PROBLEMS` and `MAX_PLAN_SIZE`.
- partiql-irgen (EXPERIMENTAL): second part of the typed planner: function calls, operators and special forms, routine lookup and overload resolution, `CAST`, `CASE`, `COALESCE` and `NULLIF`; new problem codes `FUNCTION_NOT_FOUND`, `FUNCTION_AMBIGUOUS`, `ALWAYS_MISSING` (also for a value read from an always-`MISSING` row field, collection element or scalar subquery column, [#803](https://github.com/partiql/partiql-lang-rust/issues/803)), `UNDEFINED_CAST` and `INVALID_TYPE`.
- partiql-irgen (EXPERIMENTAL): third part of the typed planner, first half: joins, GROUP BY and aggregation calls, HAVING, ORDER BY, LIMIT/OFFSET, `SELECT DISTINCT` and scalar subqueries; FROM sources without an alias are numbered per query block ([#789](https://github.com/partiql/partiql-lang-rust/issues/789)); new problem codes `TYPE_UNEXPECTED`, `DEGREE_VIOLATION_SCALAR_SUBQUERY` and `VAR_REF_AMBIGUOUS`.
- partiql-irgen (EXPERIMENTAL): third part of the typed planner, second half: `UNION`, `INTERSECT` and `EXCEPT` of SELECT lists (typed by the supertypes of their columns, with casts), EXCLUDE, `PIVOT`, `UNPIVOT ... AT` and `FROM ... AT`; new problem codes `SET_OP_SCHEMA_INCOMPATIBLE` and `INVALID_EXCLUDE_PATH`.
- partiql-irgen (EXPERIMENTAL): third part of the typed planner, last part: non-recursive `WITH`, each reference inlined as the element's typed query, or planned as a variable of the `RelWith`'s scope with `PlannerOptions::inline_with` set to `false` ([#807](https://github.com/partiql/partiql-lang-rust/issues/807)); new problem codes `FEATURE_NOT_SUPPORTED` and `EXPERIMENTAL` (not reported yet); `WITH RECURSIVE` and `WITH` column lists report `FEATURE_NOT_SUPPORTED` and are planned as a plain `WITH`, as the reference typing results (release 1.6.1) record.
- partiql-irgen (EXPERIMENTAL): a SELECT list or `SELECT *` compared with an array constructor (`[1, 'x'] = (SELECT a, b FROM t)`, either way round, with `=`, `<>`, `<`, `<=`, `>` or `>=`) is coerced to a row value, typed `ARRAY`, as in the reference typing results; compared with the row value `(1, 'x')` it is still coerced to a scalar ([#794](https://github.com/partiql/partiql-lang-rust/issues/794)).
- partiql-irgen (EXPERIMENTAL): `Problem::location`/`with_location`, the byte range of the query text a problem is about (set by `Planner::plan` for the problems the reference parser locates); window function calls in the SELECT list or `SELECT VALUE` planned as `RelWindow`s, as the reference typing results (release 1.6.1) record, each reporting `EXPERIMENTAL`.
- partiql-irgen (EXPERIMENTAL): `OUTER UNION`, `OUTER INTERSECT` and `OUTER EXCEPT` of SELECT lists ([#800](https://github.com/partiql/partiql-lang-rust/issues/800)), typed without column checks or casts; an enclosing set operation casts their sides where a CAST is allowed.
- partiql-irgen (EXPERIMENTAL): `DATE`, `TIME [(p)] [WITH | WITHOUT TIME ZONE]` and `TIMESTAMP [(p)] [WITH | WITHOUT TIME ZONE]` literals are planned and typed as in the reference typing results; interval literals still report `NOT_IMPLEMENTED` ([#802](https://github.com/partiql/partiql-lang-rust/issues/802)).
- partiql-irgen (EXPERIMENTAL): `TRIM(<spec> FROM x)` without characters, `IS TIME(p)` and `IS TIMESTAMP(p)` (with no time zone clause or `WITHOUT TIME ZONE`), and `SUBSTRING(x FOR l)` are planned as the reference's planner plans them ([#802](https://github.com/partiql/partiql-lang-rust/issues/802)).
- partiql-irgen (EXPERIMENTAL): `WITH` elements that share a name are planned (first match when inlined, `VAR_REF_NOT_FOUND` as variables); each inlined reference to an element with an `EXCLUDE` reports `INVALID_EXCLUDE_PATH` again per exclusion. Repeated warnings of inlined elements, `ALWAYS_MISSING` too, stop at half of `MAX_PROBLEMS` instead of failing the statement.
- partiql-parser: a non-reserved keyword (e.g. `any`, `simple`) may now name a function argument, as an identifier may (`f(any: 1)`).
- partiql-parser: Parsing support for the `OVERLAPS` predicate, `<period> OVERLAPS <period>` (new `Expr::Overlaps` holding an `ast::Overlaps { lhs, rhs }`, a predicate node of its own like `Between`, with visitor hooks `enter_overlaps` / `exit_overlaps`). It sits at the precedence of `BETWEEN`, `IN` and `LIKE`, left-associative with a right operand at the level of `||`, so like those predicates it binds tighter than comparisons and `IS`: `x = (a, b) OVERLAPS (c, d)` is `x = ((a, b) OVERLAPS (c, d))`. A period is any expression, e.g. `(DATE '2023-01-01', DATE '2023-01-10')`.
- partiql-parser: Parsing support for interval literals, `INTERVAL '<string>' <qualifier>` (a `Lit::TypedLit` of the new `Type::IntervalType`), and the interval type `INTERVAL <qualifier>` as a `CAST` target. A qualifier (new `ast::IntervalQualifier` and `ast::DatetimeField`) is a single field, `YEAR`, `MONTH`, `DAY`, `HOUR` or `MINUTE` with an optional precision, or `SECOND` with an optional precision and fractional seconds precision, or a range `<field> [(<p>)] TO <field>` whose end field `SECOND` may take a fractional seconds precision. The precisions are bounded: a leading field precision is 1 to 9 and a fractional seconds precision 0 to 9, for a single field and a range alike. The parser does not check the order of a range's fields (`MONTH TO YEAR` parses) or that the string matches the qualifier (`INTERVAL '1-2' DAY` parses); partiql-irgen checks both when planning ([#768](https://github.com/partiql/partiql-lang-rust/issues/768)), and so does partiql-logical-planner. `IS INTERVAL ...` is not supported. A minus sign before the string applies to the literal (`INTERVAL -'1' DAY` is `-(INTERVAL '1' DAY)`, the same as `-INTERVAL '1' DAY`); a plus sign is dropped. The field names stay ordinary identifiers.
- partiql-parser: an integer literal that does not fit in `i64` (e.g. `9223372036854775808`) parses as an exact `Lit::DecimalLit` with scale 0 instead of failing, so such literals stay exact. The AST does not tell such an integer from the exact numeric `9223372036854775808.` (both are a `DecimalLit`), and one beyond the range of a decimal (above 79228162514264337593543950335) is still a syntax error. A unary minus applied to the literal `9223372036854775808` written as plain digits (`-9223372036854775808`, `- 9223372036854775808`) makes `Lit::Int64Lit(i64::MIN)`, so the smallest BIGINT can be written as a literal; other negative literals stay `UniOp(Neg, ...)`.
- partiql-parser: Parsing support for window functions, `<function> [RESPECT NULLS | IGNORE NULLS] OVER <window>` (new `Expr::WindowCall` / `ast::WindowCall`, `ast::NullTreatment`, `ast::WindowNameOrSpec`, `ast::WindowSpec`; `WindowCall` and `WindowSpec` are `#[non_exhaustive]`, built with `new`), where the window is a name or `( [<existing window name>] [PARTITION BY <expr>, ...] [ORDER BY ...] )`. The function is any call or aggregation call (`SUM(a) OVER (...)`, `NTILE(4) OVER (...)`), held as an `ast::WindowFunction`; partiql-irgen reports the ones it does not plan as `NOT_IMPLEMENTED` or `FUNCTION_NOT_FOUND` ([#783](https://github.com/partiql/partiql-lang-rust/issues/783)). `PARTITION BY` takes any expression, not only column references. The parser does not check where a window call appears (it also parses in `WHERE`, `GROUP BY`, inside an aggregate or another window) or that a spec naming an existing window has no `PARTITION BY`; SQL rules these out, and planning is to reject them. The `WINDOW` clause is not supported, so a window named with `OVER w` cannot be defined yet; window frames are not supported either. Lowering does not support window functions yet.
- partiql-catalog: the map builtins `map_keys`, `map_values`, `map_entries`, `map_contains_key` and `map_get` name their map parameter `container`, as `exists` and `size` do, instead of `map`, which is now a reserved keyword; so `map_keys(container: m)` needs no quotes.
- partiql-parser: Parsing support for the following (lowering does not support them yet, [#784](https://github.com/partiql/partiql-lang-rust/issues/784)):
  - the `MAP { <key>: <value>, ... }` constructor (new `Expr::Map` / `ast::Map`);
  - the `MAP<key, value>` type (new `Type::MapType`) in `CAST` and `IS`. Its key and value types are any type a `CAST` target may name: `DATE`, `TIME` or `TIMESTAMP`, an `INTERVAL` type, a two-word type, another `MAP`, or a type name (unquoted, quoted or `ANY`) with optional parameters, such as `MAP<STRING, DYNAMIC>` or `MAP<INT, BAG>`. The parser does not check which types a key may have; that is left to planning;
  - `<expr> IS [NOT] <type>` (new `Expr::IsType` / `ast::IsType`, whose `not` flag marks `IS NOT`) for `DATE`, `TIME` and `TIMESTAMP` (with a precision of 0 to 9, with or without time zone), the character string types `CHAR [(n)]`, `CHARACTER [(n)]` and `VARCHAR [(n)]` (see the entry above), and `MAP<k, v>`. This is partial: other types keep the existing `IS <expr>` tree (`x IS INT` is `BinOp(Is, x, VarRef(INT))`), `IS INTERVAL <qualifier>` is not supported as a type test (`x IS INTERVAL '1' DAY` keeps the existing `IS <expr>` tree), and `x IS DOUBLE PRECISION` still reads `PRECISION` as an alias, as before;
  - the two-word type names `CHARACTER VARYING [(n)]` and `DOUBLE PRECISION` in `CAST`, as `Type::CharacterVaryingType` (with its length, see above) and `Type::DoublePrecisionType`. `CHAR VARYING [(n)]`, SQL's other spelling, is accepted too;
  - the `&` operator (new `BinOpKind::Ampersand`), at the precedence of `||`, left-associative. PartiQL does not define what `&` means; the variant names the operator and leaves its meaning to operator resolution. A prefix form (`& a`) and longer operators such as `&&` are not supported.
- partiql-parser: Parsing support for `CREATE TABLE <name>` and `CREATE TABLE <name> AS (<query>)` (CTAS). DDL lowering/evaluation is not yet implemented and surfaces a `NotYetImplemented` error.
- partiql-parser: Parsing support for `INSERT INTO <name> <query>` (INSERT ... SELECT), lowered to `LogicalStatement::InsertInto`. Other DML forms surface a `NotYetImplemented` error.
- partiql-parser: `Parser::parse_statements` parses a `;`-separated script into multiple statements (optional trailing `;`). Single-statement `Parser::parse` is unchanged and still rejects `;`.
- partiql-logical: `LogicalStatement` (`Query`, `CreateTable`, `CreateTableAs`, `InsertInto`; `#[non_exhaustive]`) plus `LogicalPlanner::lower_statement`, which lowers a single statement while keeping its category.
- partiql-logical: `ValueExpr::DBRef(DBRef)`, a reference to a catalog-registered database object, emitted by `VarRefResolution::Static`.
- partiql-logical-planner: `VarRefResolution` (`#[non_exhaustive]`) and `LogicalPlanner::with_var_resolution`. The default is `Dynamic`, which keeps the existing `DynamicLookup` lowering. `Static` resolves variable references at plan time, emitting `VarRef`, `Path`, or `DBRef`; the VM needs this mode.
- New unpublished (`publish = false`) crates: `partiql-vm`, the experimental bytecode VM, and `partiql-tools`, the `pqlite` CLI.
- partiql-types: new `Static` kinds (`NULL` and `MISSING` are absent values, not kinds; the type of their literals is the existing `PartiqlShape::Undefined`, whose docs now say so):
  - `NumericP(p, s)`, distinct from `DecimalP(p, s)`
  - `Blob(n)` and `Clob(n)`
  - `Date`, `Time(p)`, `TimeTz(p)`, `Timestamp(p)` and `TimestampTz(p)`
  - `Interval(IntervalType)`, with `IntervalQualifier` (the 13 SQL qualifiers) and `IntervalFamily`; the fractional precision is 0 for qualifiers without SECOND
  - `Variant(VariantType)`; EXPERIMENTAL; the encoding (stored lowercase) takes part in equality
  - `Map(MapType)`, with `StaticCategory::Map`; EXPERIMENTAL, see the MAP type RFC ([partiql-lang RFC 0104](https://github.com/partiql/partiql-lang/blob/main/RFCs/0104-RFC-Map-Type.md)). `MapType::new` and `ShapeBuilder::new_map` reject a key that is or contains `Dynamic` with the new `ShapeResultError::DynamicMapKey`, and a key that is or contains `Undefined` (the RFC disallows NULL and MISSING keys) with the new `ShapeResultError::UndefinedMapKey`.
- partiql-types: EXPERIMENTAL `StructType::new_row` / `ShapeBuilder::new_row` build a closed, ordered struct that keeps field order and duplicate names, held in the new `StructConstraint::FieldList`; `StructType::is_row` recognizes them and they display as `Row{..}`. `fields()` and `fields_set()` include `FieldList` fields; names may repeat.
- partiql-types: EXPERIMENTAL `TypeParams` (`#[non_exhaustive]`, built with its `with_*` methods), `StaticType::params` and `ShapeBuilder::new_static_with_params` record which type parameters were left unspecified (e.g. `VARCHAR` vs `VARCHAR(1)`). A flag is kept only where the payload holds one of the defaults listed in the `TypeParams` docs (and its `DEFAULT_*` constants, next entry) (e.g. `BLOB` length `i32::MAX`; `TIME` 0 or 6; any interval's fractional precision). The flags do not take part in equality or hashing, and `Debug` shows them only when set.
- partiql-types: EXPERIMENTAL associated constants on `TypeParams` for those defaults: `DEFAULT_CHAR_LENGTH`, `DEFAULT_LOB_LENGTH`, `DEFAULT_DECIMAL_PRECISION`, `DEFAULT_DECIMAL_SCALE`, `DEFAULT_TIME_PRECISION`, `TIME_MICROSECOND_PRECISION`, `DEFAULT_TIMESTAMP_PRECISION`, `DEFAULT_INTERVAL_PRECISION` and `DEFAULT_INTERVAL_FRACTIONAL_PRECISION`.
- partiql-types: EXPERIMENTAL `ShapeKind`, a field-less discriminant with one value per PartiQL type kind, and `kind()` on `PartiqlShape`, `StaticType` and `Static`. Every closed struct is a `Row` and every open one a `Struct`; `Undefined`, the static type of the absent values `NULL` and `MISSING`, is `Unknown`. `kind()` is `None` for `Int` (unbounded), `Decimal` (no precision), `DateTime` and `Graph`, and for `AnyOf` (the lattice has no union kind; a set of several types is typed `DYNAMIC`).
- partiql-types: EXPERIMENTAL `lattice` module, the PartiQL type lattice: `CoercionFamily`, `coercion_family`, `can_coerce` and `implicit_coercion` (implicit coercion for function resolution; `UNKNOWN` coerces to every type without a cast), `FN_PRECEDENCE` / `fn_precedence` / `compare_fn_precedence` (overload ordering), `TYPE_PRECEDENCE` / `type_precedence` (operand widening), `SqlTypeFamily`, `can_cast` (the planner's `CAST` table), and `common_supertype` (the common supertype of two types, with `Undefined` as the bottom; independent of operand order; every result is nullable, nested parts only if either input is). `implicit_coercion` tells an exact match from an absent (`UNKNOWN`) argument, since overloads are ranked by exact matches.
  Known limits: `BLOB` does not cast to `BLOB` and `DATE` casts to `TIMEZ` but not `TIME` (both differ from SQL:2023 6.13); the decimal supertype caps the precision at 38 but keeps the full scale; the legacy logical-planner typer's output is not lattice input yet (its literals are unbounded `Int`/`Decimal`, and it uses `Undefined` for failures).
- partiql-catalog: EXPERIMENTAL new `typed` module, behind the new non-default `experimental` feature, a catalog, session and routine-signature API for typed planning with `PartiqlShape` types: `Identifier`/`IdentPart` (a regular part matches ignoring case by per-character simple case mapping, a delimited part exactly), `Name`, `Namespace`, `Path`, `TypedCatalog`, `RoutineCatalog`, `Table`, `Catalogs`, `Session` (with a `$system` catalog), `FnOverload`/`AggOverload`/`RoutineSignature`/`RoutineBinding`, `resolve_table` (current catalog and namespace, then schema-qualified, then catalog-qualified), and `LegacyCatalogAdapter`, which presents any `SharedCatalog` as a `TypedCatalog`. Known limits of the adapter: it matches by the inner catalog's case rules (over `PartiqlCatalog`, a delimited `"ORDERS"` also finds `orders`), the resolved name is the registered name when the inner catalog reports it (as `PartiqlCatalog` does) and otherwise the text as written, and it matches only the first identifier part.
- partiql-catalog: EXPERIMENTAL builtin routine signatures served by the `typed` module's `SystemCatalog` (`$system`): 200 scalar function overloads in 115 routines, operators included, and 43 aggregation overloads in 9 routines, with `SystemCatalog::functions` / `aggregations` to list them. Operators and the routines a query reaches only through syntax (`+`, `=`, `LIKE`, `||`, `BETWEEN`, `IS NULL`, `EXTRACT`, `TRIM(LEADING ...)`, `date_add_*`, ...) have a hidden name, `HIDDEN_ROUTINE_PREFIX` (U+FDEF) followed by the operator's name (`hidden_routine_name("plus")`); `ABS`, `LOWER`, `SUBSTRING`, `MOD`, the aggregations and the other routines called by name have their own name. Each overload's `instance()` gives the concrete parameter and return types for given argument types: the binary operators widen operands of one type family to the higher-precedence one and compute exact numeric results' precision and scale; the string functions keep or sum lengths; most also give an instance for an absent (`NULL` or `MISSING`, typed `Undefined`) argument, whose call is null-call and missing-call; `BETWEEN` and the comparison of two absent operands do not. Each overload has a unique specific name, its routine name and declared parameter kinds (`abs(TINYINT)`). Signatures only: choosing an overload for a call and evaluating it are not part of this.
  Known limits: no routine for `<>` / `!=`, `CHARACTER_LENGTH`, `CURRENT_TIME`, `CURRENT_TIMESTAMP`, `LOCALTIME` or `LOCALTIMESTAMP`; computed overloads (operators, string functions, `BETWEEN`, `OVERLAPS`, map lookups) give no instance for a `DYNAMIC` or `VARIANT` argument, which a planner dispatches at run time; hidden names are hidden by convention only (a delimited, or ignoring case a regular, identifier starting with U+FDEF resolves to one); the 16 `coll_*` aggregation instances carry the unhidden name; and the typing rules that differ from SQL:2023 listed in the `typed` builtins module docs (the fixed `(38,19)` exact numeric overloads, the 38-digit cap keeping the full scale, widening by copying one operand's parameters, no interval comparison, `BETWEEN` null-call, `EXTRACT` interval qualifiers, `LOWER`/`UPPER` keeping the length).
- partiql-catalog: `ReadOnlyCatalog::type_entry_name`, a defaulted method that reports the name a type entry was registered under; `PartiqlCatalog` and `PartiqlSharedCatalog` implement it. Other existing catalog APIs are unchanged.
- partiql-extension-ddl: DDL output for `CHAR(n)`, `VARCHAR(n)` and the new kinds except `Variant`; parameters flagged as unspecified are omitted (also for `DECIMAL(p, s)`), and `TIME` is bare only for the default precision 0. Known limits: `Variant` has no DDL form yet (no syntax is agreed); `String`, `DateTime` and `Decimal` print `VARCHAR`, `TIMESTAMP` and `DECIMAL`, the same text as their unspecified parameterized forms; rows print as `STRUCT<...>`.
- partiql-ir: a typed plan beside `partiql-logical`'s `LogicalPlan`: `Rex` (an expression and its `PartiqlShape`), `Rel` (a relational operator and its schema) and `Plan`, with 26 expression and 18 relational-operator kinds including window, EXCLUDE and WITH. Set operations carry an `outer` flag (`Rel::outer_union`, `outer_intersect`, `outer_except`). Nodes are immutable and refer to catalog objects by name and resolved signature. Includes a `Visitor`, a fold-style `Rewriter`, an EXPERIMENTAL tree view and printer (`tree`, `Plan::dump`) and `validate`, which checks a typed planner's output, including that each node's type has the kind its operator fixes (a spread with an argument that is not a struct may be `DYNAMIC`; see its docs for the rules). An `Exclusion` is built from a variable and a non-empty path (`Exclusion::new` returns `Result`). Not yet produced by any planner. Known limits:
  - `validate` rejects plans nested deeper than `MAX_DEPTH` (128) and `Plan::dump` prints a notice for them; `validate_with_max_depth` / `dump_with_max_depth` raise it. `tree`, the walks and the derived `Clone`/`==`/`Debug`/`Drop` are not bounded.
  - `validate` and `Plan::dump` take time linear in the plan's size, also for deeply nested rows; `==` on shapes is not linear (it is quadratic in nesting depth).
  - `validate` does not yet check variable scopes.
  - The dump is order-preserving, not canonical.
  - Plans are not `Send`/`Sync`.

### Deprecated
- partiql-value: `SimpleGraph::from_spec`, which panics on invalid input; use `SimpleGraph::try_from_spec` ([#843](https://github.com/partiql/partiql-lang-rust/pull/843)).

### Fixed
- partiql-logical-planner, partiql-eval, partiql-vm (EXPERIMENTAL): in `FROM t AS m, k` and in a subquery's `FROM k`, `k` is the attribute `m.k` when there is no table or variable `k`, as in PartiQL Kotlin. It was MISSING, or an error in strict mode ([#1049](https://github.com/partiql/partiql-lang-rust/pull/1049)).
- *BREAKING* partiql-logical-planner, partiql-eval, partiql-vm (EXPERIMENTAL): each key of `GROUP BY t.a, u.a` keeps its own value. They all had the value of the last one. A bare `a` that names several keys is MISSING in partiql-eval, or an error in strict mode, and an `AstTransformError::AmbiguousGroupKey` in partiql-vm ([#1047](https://github.com/partiql/partiql-lang-rust/pull/1047)).
- *BREAKING* partiql-eval, partiql-vm (EXPERIMENTAL): after `GROUP BY t.k AS g GROUP AS g`, a bare `g` is neither the key nor the group. partiql-eval gave the key. partiql-vm refused every such query and now runs those without a bare `g` ([#1047](https://github.com/partiql/partiql-lang-rust/pull/1047)).
- *BREAKING* partiql-vm (EXPERIMENTAL): after `GROUP BY u.b`, a column `t.b` that is no key is an error. It was the value of `u.b` ([#1047](https://github.com/partiql/partiql-lang-rust/pull/1047)).
- *BREAKING* partiql-logical-planner, partiql-eval, partiql-vm (EXPERIMENTAL): a `SELECT` subquery as a `GROUP BY` key is its single value, not a bag of rows ([#1023](https://github.com/partiql/partiql-lang-rust/pull/1023)).
- partiql-logical-planner, partiql-eval, partiql-vm (EXPERIMENTAL): `GROUP BY x` groups by the aliased expression of `SELECT e AS x` when the query is not valid SQL without the alias ([#1023](https://github.com/partiql/partiql-lang-rust/pull/1023)).
- *BREAKING* partiql-eval: a name that differs from a FROM variable only in case, such as `t` with `AS T`, reads the variable before an attribute of another FROM item, as in partiql-vm. It read the attribute, also in queries without a graph ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- partiql-eval: a subquery next to two names that differ only in case, as in `(g MATCH ("x") -> ("X") WHERE EXISTS (...))` or `AS "t", ... AS "T"`, reads each by its quoted name, as in partiql-vm ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- *BREAKING* partiql-logical-planner, partiql-eval, partiql-vm (EXPERIMENTAL): a name next to a graph match is read alike on both engines: a variable or a column of the match before an attribute of another FROM item. Inside a pattern it is never a property of an element: use `x.name` ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- *BREAKING* partiql-ast-passes, partiql-logical-planner (EXPERIMENTAL): in a graph pattern, a quoted and an unquoted name that are equal ignoring case are one variable in either order. `(x) -> ("X")` had two. A name that equals two variables is an error ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- *BREAKING* partiql-graph, partiql-graph-store (EXPERIMENTAL): over a graph store, an unquoted property name reads the first property of the element that matches, as over a graph value. It was an error when the store had two, and `GraphError::AmbiguousProperty` is gone ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- *BREAKING* partiql-ast-passes, partiql-eval, partiql-vm (EXPERIMENTAL): a `WHERE` inside a graph pattern can read variables declared outside it. In `(g MATCH ...)` such a variable was `MISSING`, and `GRAPH_TABLE` refused it ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- *BREAKING* partiql-ast-passes, partiql-eval, partiql-vm (EXPERIMENTAL): in `(g MATCH ...)`, a subquery in the `WHERE` after the pattern reads a variable under a quantifier as its list. It was `MISSING` in `partiql-eval`. In a `WHERE` inside the pattern it is an error, as without a subquery ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- partiql-ast-passes (EXPERIMENTAL): a graph match inside a pattern or `COLUMNS` of another can use the same names for its own variables, and so can a subquery in `(g MATCH ...)`. Some were refused ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- partiql-eval: in `(g MATCH ...)`, a subquery that reads a pattern variable without a payload gets `MISSING`, not an outer variable with the same name ([#1045](https://github.com/partiql/partiql-lang-rust/pull/1045)).
- *BREAKING* partiql-logical-planner: a query can no longer read a FROM item without a name as `_1`, `_2`, ... These generated names, also of GROUP BY keys, no longer replace a name of the query ([#1036](https://github.com/partiql/partiql-lang-rust/pull/1036)).
- partiql-eval: in the `(g MATCH ...)` form, `a.id` in the `WHERE` of a path reads the element `a` when it has no payload, not a global table named `a` ([#1030](https://github.com/partiql/partiql-lang-rust/pull/1030)).
- pqlite (EXPERIMENTAL): a statement reads all its tables, and the graphs built from them, in one snapshot. A write by another process in between could change its result ([#1033](https://github.com/partiql/partiql-lang-rust/pull/1033)).
- pqlite (EXPERIMENTAL): a database closes with its last session. On macOS each new file left two of the system's semaphores behind until a restart ([#1027](https://github.com/partiql/partiql-lang-rust/pull/1027)).
- pqlite (EXPERIMENTAL): the graph page names lit nodes that have others close by, and messages say `1 row`, not `1 rows` ([#1026](https://github.com/partiql/partiql-lang-rust/pull/1026)).
- *BREAKING* partiql-eval: `IN` compares as `=` does, so `1.0 IN (1)` is true. `=` and `<>` treat NaN as partiql-vm does: equal to nothing at the top level, and to NaN inside a collection ([#1021](https://github.com/partiql/partiql-lang-rust/pull/1021)).
- partiql-logical-planner: an aggregate in `FROM`, `ON`, `WHERE`, `GROUP BY`, `LIMIT` or another aggregate, such as `WHERE SUM(t.a) = 1`, is now a planning error, the new `AstTransformError::AggregateNotAllowed`. A debug build panicked ([#1016](https://github.com/partiql/partiql-lang-rust/pull/1016)).
- partiql-logical-planner, pqlite (EXPERIMENTAL): `INSERT INTO t (SELECT a FROM u ORDER BY a)` stores one row per result. The parentheses made it store one array ([#1010](https://github.com/partiql/partiql-lang-rust/pull/1010)).
- pqlite (EXPERIMENTAL): a write that fills the database or the disk says so, and the earlier rows stay ([#1010](https://github.com/partiql/partiql-lang-rust/pull/1010)).
- pqlite (EXPERIMENTAL): opening a file that is not a database says so, and leaves no lock file next to it ([#1010](https://github.com/partiql/partiql-lang-rust/pull/1010)).
- partiql-vm (EXPERIMENTAL): `ValueView::container_size` takes lists and bags, not only tuples ([#1010](https://github.com/partiql/partiql-lang-rust/pull/1010)).
- *BREAKING* partiql-extension-ion: PartiQL-encoded Ion reads a `$date` or `$timestamp` struct as a DATE or TIMESTAMP, where it was a struct, and a `$time` with an `offset` in minutes, where it was an error ([#1017](https://github.com/partiql/partiql-lang-rust/pull/1017)).
- partiql-graph (EXPERIMENTAL): `Materializer::finish` refuses a definition with two element tables of one alias, which could give two elements one id ([#1013](https://github.com/partiql/partiql-lang-rust/pull/1013)).
- *BREAKING* partiql-eval, partiql-vm (EXPERIMENTAL): `ORDER BY x` sorts by the SELECT alias `x`, whatever its expression, even where a FROM variable or GROUP BY key has that name. In partiql-eval, the alias also wins over an attribute `x` inside a larger key, such as `x + 0` ([#999](https://github.com/partiql/partiql-lang-rust/pull/999)).
- pqlite: a write checks in its own transaction that no newer pqlite stamped the file meanwhile ([#1014](https://github.com/partiql/partiql-lang-rust/pull/1014)).
- partiql-eval: in the `(g MATCH ...)` form, `a.id` in the `WHERE` of a node or edge `a` with no payload reads the element, as in `GRAPH_TABLE`. It read a global table named `a` if there was one ([#1009](https://github.com/partiql/partiql-lang-rust/pull/1009)).
- partiql-vm (EXPERIMENTAL), partiql-eval: an alias hides the table's name. In `SELECT (SELECT o.id FROM t AS o WHERE o.id <> t.id) FROM t`, the inner `t` read the wrong row or no row ([#1004](https://github.com/partiql/partiql-lang-rust/pull/1004)).
- pqlite: `INSERT INTO t` stores one row per element when its source is a bag, such as `<< 1, 2 >>` or a table's name. It stored the bag as one row ([#1000](https://github.com/partiql/partiql-lang-rust/pull/1000)).
- partiql-vm (EXPERIMENTAL): an aggregation without `GROUP BY` whose sorter is not bound is an error, where it skipped the aggregate's error ([#985](https://github.com/partiql/partiql-lang-rust/pull/985)).
- partiql-eval: SUM, AVG, ANY and EVERY of a value they don't take, such as `SUM(<<'a'>>)`, is MISSING, or an error in strict mode, as in partiql-vm. It could return the value itself ([#961](https://github.com/partiql/partiql-lang-rust/pull/961)).
- partiql-vm (EXPERIMENTAL): arithmetic on a value of the wrong type, such as `'a' + 1`, is MISSING in permissive mode, where it was an error. `+'a'`, which gave `'a'`, is MISSING, or an error in strict mode ([#961](https://github.com/partiql/partiql-lang-rust/pull/961)).
- *BREAKING* partiql-eval: a computed key in a logical plan (`PathComponent::KeyExpr`) matches only an attribute of its own case, as `t['Id']` does ([#973](https://github.com/partiql/partiql-lang-rust/pull/973)).
- partiql-logical-planner, partiql-eval, partiql-vm: a key that is a `CAST` to `STRING`, as in `t[CAST(v AS STRING)]`, reads the field it names. It was MISSING, or an error in strict mode ([#975](https://github.com/partiql/partiql-lang-rust/pull/975)).
- partiql-eval: `CASE WHEN` takes an Ion `true` as true ([#961](https://github.com/partiql/partiql-lang-rust/pull/961)).
- *BREAKING* partiql-vm: a quoted name in a path step, as in `t."Id"`, matches only its own case ([#961](https://github.com/partiql/partiql-lang-rust/pull/961)).
- pqlite: an unquoted name reads a field of any case from a JSON or Ion file, where it read only the exact name. A field that comes twice in a row reads as its first value, not its last ([#961](https://github.com/partiql/partiql-lang-rust/pull/961)).
- *BREAKING* partiql-vm: in strict mode, a path step that finds no value is an error, as in partiql-eval, a field of a scanned row included ([#961](https://github.com/partiql/partiql-lang-rust/pull/961)).
- partiql-eval: the strict mode error for an operand of the wrong type names the type it found, not always `MISSING` ([#969](https://github.com/partiql/partiql-lang-rust/pull/969)).
- partiql-vm (EXPERIMENTAL): a subquery runs only when its value is read. One on the right of `AND` or `OR`, or in a later argument of `COALESCE`, is skipped, with its errors, when the operands before it decide the result ([#969](https://github.com/partiql/partiql-lang-rust/pull/969)).
- partiql-eval: `MISSING OR TRUE` is `TRUE`, `MISSING AND FALSE` is `FALSE` and `NOT MISSING` is `NULL`, as with `NULL`. `NULL AND 1` and `NULL OR 1` are now `MISSING` ([#958](https://github.com/partiql/partiql-lang-rust/pull/958)).
- partiql-vm (EXPERIMENTAL): `AND` and `OR` skip a comparison or another predicate on the right when the left operand decides the result, as in partiql-eval ([#958](https://github.com/partiql/partiql-lang-rust/pull/958), [#968](https://github.com/partiql/partiql-lang-rust/pull/968)).
- partiql-ast: pretty-printing `SELECT DISTINCT` and `SELECT ALL` no longer panics.
- partiql-vm, pqlite: a field a row doesn't have reads as MISSING, not as the previous row's value ([#957](https://github.com/partiql/partiql-lang-rust/pull/957)).
- partiql-vm: a clone of a compiled plan reads its own string constants, not those of the plan it was cloned from, which could be freed first ([#940](https://github.com/partiql/partiql-lang-rust/pull/940)).
- partiql-graph: a selective path pattern with a group WHERE or a restrictive path mode now charges the work of building its search keys ([#933](https://github.com/partiql/partiql-lang-rust/pull/933)).
- partiql-tools: pqlite ingest reads a decimal out of range, such as `1d9223372036854775807`, as an error, and a zero with any positive exponent as 0. It used to panic ([#904](https://github.com/partiql/partiql-lang-rust/pull/904)).
- partiql-extension-ion, partiql-eval: an Ion decimal out of the decimal range, such as `` `1d100000` ``, is an error, or MISSING in PERMISSIVE mode. It used to panic.
- partiql-extension-ion: after a value fails to decode inside a container, decoding goes on with the next top-level value. It used to read the rest of the failed container and lose the values after it ([#901](https://github.com/partiql/partiql-lang-rust/pull/901)).
- partiql-parser: invalid graph quantifier and search prefix bounds, such as `{0}`, `{3,1}`, `ANY 0` or a bound above `u32::MAX`, are syntax errors. From v0.12.0 most panicked, and `{3,1}` and `SHORTEST 0 GROUP` parsed.
- partiql-value: `TIME WITH TIME ZONE` values compare, hash and sort by their UTC time of day, wrapping at midnight, so `10:00:00+01:00` equals `09:00:00+00:00` ([#876](https://github.com/partiql/partiql-lang-rust/issues/876)).
- partiql-logical-planner: a graph pattern WHERE on a single node pattern, as in `MATCH (x) WHERE x.owner = 'Jay'`, now filters; it returned every node ([#869](https://github.com/partiql/partiql-lang-rust/issues/869)).
- partiql-logical-planner: `(a)-[e]->((b)-[f]->(c))` and a filtered parenthesized path with several parts dropped a part in release builds; results change ([#859](https://github.com/partiql/partiql-lang-rust/pull/859)).
- partiql-logical-planner: `(a)()`, `(a)(a)` and `-[e]->-[f]->` now run; debug builds panicked on them ([#859](https://github.com/partiql/partiql-lang-rust/pull/859)).
- partiql-eval, partiql-logical-planner: graph WHERE clauses can read earlier FROM items, as in `FROM t, (g MATCH (x WHERE x.owner = t.o))`, also by an unqualified name with dynamic name resolution; they returned no rows ([#852](https://github.com/partiql/partiql-lang-rust/pull/852)).
- partiql-eval: in strict mode, a graph `MATCH` over a value that is not a graph reports the value's type (``expected a graph, found `STRING` ``), where it named `MISSING` ([#852](https://github.com/partiql/partiql-lang-rust/pull/852)).
- partiql-value: graph `==`, hashing, ordering, serde and pretty-printing no longer panic, nor does ordering a float beyond the decimal range against a decimal ([#843](https://github.com/partiql/partiql-lang-rust/pull/843)).
- partiql-extension-ion: a malformed `$graph::` literal is a decode error instead of a panic, and encoding a graph as plain Ion returns `IonEncodeError::UnsupportedType` ([#843](https://github.com/partiql/partiql-lang-rust/pull/843)).
- partiql-value: comparing or hashing nested bags and tuples sorts each one once, so the cost no longer grows 4x per nesting level, and deep lists, bags and tuples no longer overflow the stack in `==`, `cmp` or `hash` ([#846](https://github.com/partiql/partiql-lang-rust/issues/846)).
- partiql-value: equal numbers nested in a tuple, bag or list (`1`, `1e0`, `1.00`) now hash alike, so DISTINCT, GROUP BY and the set operators keep one ([#847](https://github.com/partiql/partiql-lang-rust/issues/847)).
- partiql-value: hashing a bag or tuple that holds both a float outside the decimal range and a decimal (DISTINCT or GROUP BY over `<<1e300, 1.5>>`) no longer panics.
- partiql-irgen (EXPERIMENTAL): an interval qualifier out of order or mixing year-month and day-time fields (`MONTH TO YEAR`, `YEAR TO DAY`) now reports `INVALID_TYPE` instead of `NOT_IMPLEMENTED` ([#768](https://github.com/partiql/partiql-lang-rust/issues/768)).
- partiql-parser: a special form (`CAST`, `TRIM`, `SUBSTRING`, `EXTRACT`, `POSITION`, `OVERLAY`) or aggregation call nested in the arguments of another is no longer dropped; `SUM(CAST(a AS INT))` read as `SUM(cast)` and `SUM(COUNT(a))` was a syntax error. Some `POSITION` inputs that were syntax errors, such as `POSITION(COUNT(a) IN 'a')`, now read as a one-argument `IN` test, as `POSITION(CASE .. END IN s)` already did ([#826](https://github.com/partiql/partiql-lang-rust/issues/826)).
- partiql-parser: many special forms in one argument are rewritten in linear time; `CAST([<20,000 casts>] AS INT)` took seconds.
- partiql-parser: a long string literal, quoted identifier, number literal, block comment or embedded (backtick) doc no longer overflows the stack in debug builds (some 10,000 to 40,000 characters overflowed a 2 MiB thread stack).
- partiql-types: `Display` for `Static::StringFixed` and `Static::StringVarying` no longer panics (`todo!()`); they print `Char(n)` and `Varchar(n)`.
- partiql-extension-ddl: a shape with no DDL form (e.g. `Graph`) returns `ShapeEncodingError::UnsupportedEncoding` instead of panicking.
- partiql-extension-ddl: a field name containing `"` or `\` is an `UnsupportedEncoding` error; a name such as `a" INT,"b` used to produce an extra column. Other characters, including control characters, are written as before.
- partiql-types: the hash of an `IndexSet` (struct constraints, struct fields, `AnyOf` members) no longer depends on insertion order, matching `IndexSet` equality. Equal sets built in different orders now hash equally, and sets nested in other sets (e.g. a reordered `Fields` constraint) now also compare equal.
- partiql-parser: a lexing error right after an identifier or a non-reserved keyword such as `any` (e.g. the unterminated string in `SELECT a ' FROM t`) is now reported; before, the look-ahead for special forms such as `TRIM(` dropped it and the query parsed as if it ended there, or, after a function argument's name (`f(foo<invalid character>: 1)`), as if the character were not there ([#766](https://github.com/partiql/partiql-lang-rust/issues/766)).
- partiql-ast: a type argument of a function call (`CallArg::PositionalType`, `CallArg::NamedType`, e.g. the target of `CAST(x AS DATE)`) now pretty-prints instead of panicking with `todo!`.

### Removed
- *BREAKING* pqlite: the `rand()` and `scan_ion()` table functions are removed; use `read(path)` in place of `scan_ion(path)` ([#851](https://github.com/partiql/partiql-lang-rust/pull/851)).

## [0.15.0]
### Changed
- *BREAKING* Marked public enums across the workspace as `#[non_exhaustive]`.
  Matches in other crates must include a catch-all arm for future variants.
  Updated planners, evaluators, encoders, and visualization to handle unsupported variants.
- partiql-logical: Added `CallName::CollToScalar` for subquery coercion.
- partiql-eval: Fixed strict-mode `JOIN` evaluation continuing after an error.
  A left-side failure now prevents evaluation of the right side, and a right-side
  failure is no longer repeated for each left binding.
- Registered scalar functions now accept strings, integers, and other values under a
  `DYNAMIC` argument constraint instead of rejecting non-struct arguments.
  `tupleunion` and `tupleconcat` now require tuple arguments, returning `MISSING` in
  permissive mode or an error in strict mode for non-tuples.
- Updated GitHub Actions versions, Rust toolchain configuration, and workflow token
  permissions, and switched CI to run workspace Clippy checks directly.
- Updated code for stricter Clippy lints.
- partiql-types: Removed trailing semicolons from the `type_bag!` and `type_array!`
  macros so they can be used in expression positions on current Rust toolchains.
- Pinned `ion-rs` to `=1.0.0-rc.11` in the Ion, Ion-functions, and CSV extensions and
  updated the Ion corpus snapshot to restore the expected test output.
- Updated dependency license policy to allow `Unicode-3.0`, removing obsolete
  `ICU` and `Unicode-DFS-2016` allowances and the `unicode-ident` exception.
- Corrected the commit ID recorded when CI regenerates the target branch's
  conformance report.

### Added
- partiql-logical-planner: Added lowering for SQL `SELECT` subqueries in projection
  expressions, struct values, function-call arguments, and other scalar expressions.
  Set-operation (`UNION`/`EXCEPT`/`INTERSECT`) subqueries in scalar positions remain
  unsupported.
- partiql-logical-planner: Added scalar coercion for SQL `SELECT` subqueries in
  arithmetic, logical, comparison, and concatenation operands, `BETWEEN`/`LIKE`,
  projection-list items, and `WHERE`/`HAVING`/`ORDER BY`/`LIMIT`/`OFFSET` clauses.
  A single-row, single-column result yields that value; empty, multi-row, or
  multi-column results yield `MISSING`. Direct subquery arguments in collection
  constructors, `CASE`, function calls, and `IN` retain their collections.
  The uncoerced `IN` left-hand side remains a known limitation. `SELECT VALUE`
  subqueries are never scalar-coerced.
- Added Makefile targets for local build, test, format, Clippy, dependency,
  conformance, and coverage checks, with usage instructions in the README.
- partiql-ast: Added `IdAnnotated<NodeId>` support for `FromSource` to expose node IDs
  through the AST API.
- Added contributor guidance to keep public enums non-exhaustive until version `1.x`.

### Removed

## [0.15.0-alpha.1]
### Added
- Added an experimental PartiQLVM evaluator. This exhibits significant performance improvements with the ability to
zero-copy data, however, it is notably **experimental** and subject to changes.

## [0.14.0]
### Changed
- Changed many internal `HashMap`s to use `rustc-hash`'s `FxHash`
- *BREAKING* Refactors `Catalog` to allow `Send`+`Sync` for re-use.

### Added

### Removed

## [0.13.0]
### Changed
- *BREAKING* Heavily refactors evaluation to be stateless
- *BREAKING* Heavily refactors Session & Evaluation Contexts to no longer require lifetime parameters
- *BREAKING* partiql-ast: Removes disused `Sexp` AST node

### Added
- Added lowering and evaluation of graph `MATCH` label negation, conjunction, and disjunction
- Added lowering and evaluation of graph `MATCH` `WHERE` clauses
- Added lowering and evaluation of graph `MATCH` modes (i.e., `WALK`, `TRAIL`, `ACYCLIC`, `SIMPLE`)

### Removed

## [0.12.0]
### Changed
- *BREAKING* partiql-parser: Added a source location to `ParseError::UnexpectedEndOfInput`
- *BREAKING* partiql-ast: Changed the modelling of parsed literals.
- *BREAKING* partiql-logical: Changed the modelling of logical plan literals.
- *BREAKING* partiql-eval: Fixed behavior of comparison and `BETWEEN` operations w.r.t. type mismatches
- *BREAKING* partiql-eval: `BindEvalExpr::bind` takes `self` rather than `&self`
- *BREAKING* Changed modeling of Ion Literals to be evaluated to Boxed Variants rather than eagerly transformed to PartiQL Values.
- *BREAKING* partiql-logical: Change the modeling of `ProjectAll`
- Fix some query evaluation edges cases.

### Added
- partiql-value: Pretty-printing of `Value` via `ToPretty` trait
- Added `Datum`, an interface to introspecting `Value`s
- Added graph `MATCH` expressions and `GRAPH_TABLE` expression conformant with SQL 2023 Property Graph Query
  - Parsing and pretty-printing are intended to be conformant
  - Only a subset of planning and evaluation are supported currently
- Added extension `scan_csv`

### Removed

## [0.11.0]
### Changed
- *BREAKING* partiql-catalog: refactored structure of crate; module paths have changes

### Added
- Added `partiql-common`.
- Added `NodeId` to `StaticType`.
- *BREAKING* Added thread-safe `PartiqlShapeBuilder` and automatic `NodeId` generation for the `StaticType`.
- Added a static thread safe `shape_builder` function that provides a convenient way for using `PartiqlShapeBuilder` for creating new shapes.
- Added `partiql_common::meta::PartiqlMetadata`
- Added ability for crate importers to add scalar *U*ser *D*efined *F*unctions (UDFs) to the catalog
- Added `extension/partiql-extension-value-functions` crate demonstrating use of scalar UDFs
- Added `TUPLEUNION` and `TUPLECONCAT` functions in the `extension/partiql-extension-value-functions` crate

### Removed
- *BREAKING* Removed `partiql-source-map`.
- *BREAKING* Removed `const` PartiQL types under `partiql-types` in favor of `PartiqlShapeBuilder`.
- *BREAKING* Removed `StaticType`'s `new`, `new_non_nullable`, and `as_non-nullable` APIs in favor of `PartiqlShapeBuilder`.


## [0.10.1]
### Changed
- partiql-ast: fixed pretty-printing of `PIVOT`
- partiql-ast: improved pretty-printing of `CASE` and various clauses

### Added

### Fixed

## [0.10.0]
### Changed
- *BREAKING:* partiql-ast: added modeling of `EXCLUDE`
- *BREAKING:* partiql-ast: added pretty-printing of `EXCLUDE`
- *BREAKING* Moved some of the `PartiqlShape` APIs to the `PartiqlShapeBuilder`.
- *BREAKING* Prepended existing type macros with `type` to make macro names more friendly: e.g., `type_int!`
- *BREAKING* Moved node id generation and `partiql-source-map` to it.
- *BREAKING* Changed `AutoNodeIdGenerator` to a thread-safe version

### Added
- *BREAKING:* partiql-parser: added parsing of `EXCLUDE`

### Fixed


## [0.9.0]
### Changed
- *BREAKING:* partiql-ast: changed modeling of `BagOpExpr` `setq` field to be an `Option`
- *BREAKING:* partiql-ast: changed modeling of `GroupByExpr` `strategy` field to be an `Option`
- *BREAKING:* partiql-ast: changed modeling of `PathStep` to split `PathExpr` to `PathIndex` (e.g., `[2]`) and `PathProject` (e.g., `.a`)
- *BREAKING:* partiql-ast: changed modeling of `PathStep` to rename `PathWildcard` to `PathForEach` (for `[*]`)
- *BREAKING:* partiql-types: changed type ordering to match specification order
- *BREAKING:* partiql-types: changed some interfaces to reduce clones and be more ergonomic

### Added
- partiql-ast: Pretty-printing of AST via `ToPretty` trait
- partiql-ast: Added `NodeBuilder` to make building ASTs easier

### Fixed
- Minor documentation issues

## [0.8.0]
### Changed
- *BREAKING:* Adds `optionality` to `StructField` in `partiql-types`
- *BREAKING:* Removed `NULL` and `MISSING` types from `partiql_types::PartiQLType`
- *BREAKING:* Removed `partiql_ast_passes::partiql_type`

### Added
- *BREAKING:* Introduces `PartiqlShape` and removes `PartiqlType`
- Adds `partiql-extension-ddl` that allows generation of PartiQL Basic DDL Syntax for a PartiQL Shape.

### Fixed

## [0.7.2] - 2024-04-12
### Changed

### Added

### Fixed
- partiql-types: Fixed handling of struct fields to be resilient to field order w.r.t. equality and hashing 

## [0.7.1] - 2024-03-15
### Changed

### Added

### Fixed
- partiql-eval: Fixed propagation of errors in subqueries to outer query
- partiql-eval: Fixed handling of nested binding environments in subqueries

## [0.7.0] - 2024-03-12
### Changed
- Adds quotes to the attributes of PartiQL tuple's debug output so it can be read and transformed using Kotlin `partiql-cli`
- *BREAKING:*  partiql-eval: Changes the interface to `EvalPlan` to accept an `EvalContext`
- *BREAKING:*  partiql-eval: Changes `EvaluationError` to not implement `Clone` 
- *BREAKING:*  partiql-eval: Changes the structure of `EvalPlan`

### Added
- partiql-extension-visualize: Add `partiql-extension-visualize` for visualizing AST and logical plan
- partiql-eval: Add a `SessionContext` containing both a system-level and a user-level context object usable by expression evaluation 

### Fixed
- partiql-logical-planner: Fixed `ORDER BY`'s ability to see into projection aliases
- partiql-eval: Fixed errors in `BaseTableExpr`s get added to the evaluation context
- partiql-eval: Fixed certain errors surfacing in Permissive evaluation mode, when they should only be present in Strict mode

## [0.6.0] - 2023-10-31
### Changed
- *BREAKING:* partiql-value: `BindingsName` changed to hold `Cow<str>` rather than  `String`
- *BREAKING:* partiql-eval: Construction of expression evaluators changed to separate binding from evaluation of expression. & implement strict eval
- *BREAKING:* partiql-value: `Value` trait's `is_null_or_missing` renamed to `is_absent`
- *BREAKING:* partiql-value: `Value` trait's `coerce_to_tuple`, `coerece_to_bag`, and `coerce_to_list` methods renamed to `coerce_into_tuple`, `coerece_into_bag`, and `coerece_into_list`.
- *BREAKING:* partiql-value: `Tuple`'s `pairs` and `into_pairs` changed to return concrete `Iterator` types.
- *BREAKING:* partiql-eval: `EvaluatorPlanner` construction now takes an `EvaluationMode` parameter.
- *BREAKING:* partiql-eval: `like_to_re_pattern` is no longer public.
- *BREAKING:* partiql-value: Box Decimals in `Value` to assure `Value` fits in 16 bytes.
- *BREAKING:* partiql-logical-planner: moves `NameResolver` to `partiql-ast-passes`
- *BREAKING:* partiql-value: removes `partiql` from value macro_rules; e.g. `partiql_bag` renames to `bag`.
- *BREAKING:* partiql-ast: changed modeling of `Query` and `SetExpr` nodes to support `ORDER BY`, `LIMIT`, `OFFSET` in children of set operators
  - Affects the AST and visitor
- *BREAKING:* partiql-ast: rename of `SetExpr` to `BagOpExpr` and `SetOp` to `BagOp`
  - Affects the AST and visitor
- *BREAKING:* partiql-parser: `Parsed` struct's `ast` field is now an `ast::AstNode<ast::TopLevelQuery>`
- *BREAKING:* partiql-eval: `Evaluable` trait's `update_input` fn now also takes in an `EvalContext`
- *BREAKING:* partiql-eval: changed modeling of `Project` `exprs` to be a `Vec<(String, ValueExpr)>` rather than a `HashMap<String, ValueExpr>` to support multiple project items with the same alias
- *BREAKING:* partiql-logical: changed modeling of `VarRef` to include a `VarRefType` to indicate whether to do a local vs global binding lookup

### Added
- Strict mode evaluation partial support added.
- Add interface for `STRICT` mode evalution to `EvaluatorPlanner`.
- Add ability for partiql-extension-ion extension encoding/decoding of `Value` to/from Ion `Element`
- Add `partiql-types` crate that includes data models for PartiQL Types.
- Add `partiql_ast_passes::static_typer` for type annotating the AST.
- Add ability to parse `ORDER BY`, `LIMIT`, `OFFSET` in children of set operators
- Add `OUTER` bag operator (`OUTER UNION`, `OUTER INTERSECT`, `OUTER EXCEPT`) implementation
- Add experimental `partiql_logical_planner::typer` for typing PartiQL queries with the initial support for simple SFW queries with `SELECT` and `FROM` clauses only with no operators, JOINs, etc.
- Add `NullSortedValue` to specify ordering null or missing values `partiql_value::Value`s before or after all other values
- Implements the aggregation functions `ANY`, `SOME`, `EVERY` and their `COLL_` versions
- Add `COUNT(*)` implementation
- Add `to_vec` method to `List` and `Bag` to convert to a `Vec`

### Fixed
- Fixes parsing of multiple consecutive path wildcards (e.g. `a[*][*][*]`), unpivot (e.g. `a.*.*.*`), and path expressions (e.g. `a[1 + 2][3 + 4][5 + 6]`)—previously these would not parse correctly.
- partiql-parser set quantifier for bag operators fixed to `DISTINCT`
- partiql-parser set quantifier for bag operators fixed to be `DISTINCT` when unspecified
- partiql-logical-planner add error for when a `HAVING` is included without `GROUP BY`
- Fixes variable resolution lookup order and excessive lookups
- Fixes variable resolution of some ORDER BY variables
- Fixes nested list/bag/tuple type ordering for when `ASC NULLS LAST` and `DESC NULLS FIRST` are specified
- partiql-value fix deep equality of list, bags, and tuples
- Fixes bug when using multiple aggregations without a `GROUP BY`
- Performance improvements to grouping/evaluation

## [0.5.0] - 2023-06-06
### Changed
- *BREAKING:* partiql-eval: `evaluate` on `Evaluable` returns a `Value` rather than an `Option<Value>`
- *BREAKING:* partiql-ast: changes the modeling of Bag/List/Tuple literals
### Added
- Ability to add and view errors during evaluation with partiql-eval's `EvalContext`
- AST sub-trees representing literal values are lowered to `Value`s during planning
### Fixed

## [0.4.1] - 2023-05-25
### Changed
- partiql-extension-ion-functions : Made `IonExtension` `pub`
### Added
### Fixed

## [0.4.0] - 2023-05-24
### Changed
- *BREAKING:* partiql-eval: modifies visibility of types implementing `EvalExpr` and `Evaluable`
- *BREAKING:* removed `from_ion` method on `Value`
- *BREAKING:* partiql-ast: `visit` fn returns a `partiql-ast::Recurse` type to indicate if visitation of children nodes should continue
- *BREAKING:* partiql-logical-planner: modifies `lower(parsed: &Parsed)` to return a Result type of `Result<logical::LogicalPlan<logical::BindingsOp>, LoweringError>` rather than a `logical::LogicalPlan<logical::BindingsOp>`
- *BREAKING:* partiql-eval: modifies `compile(&mut self, plan: &LogicalPlan<BindingsOp>)` to return a Result type of `Result<EvalPlan, PlanErr>` rather than an `EvalPlan`
  - This is part of an effort to replace `panic`s with `Result`s
- *BREAKING:* partiql-logical-planner: Adds a `LogicalPlanner` to encapsulate the `lower` method
- *BREAKING:* partiql-eval: Adds a `EvaluatorPlanner` now requires a `Catalog` to be supplied at initialization
- *BREAKING:* partiql-logical-planner: `CallDef` and related types moved to partiql-catalog
### Added
- Implements built-in function `EXTRACT`
- Add `partiql-extension-ion` extension for encoding/decoding `Value` to/from Ion data
- Add `partiql-extension-ion-functions` extension which contains an extension function for reading from an Ion file
- Add `partiql-catalog` including an experimental `Catalog` interface and implementation
- Implements the `COLL_*` functions -- `COLL_AVG`, `COLL_COUNT`, `COLL_MAX`, `COLL_MIN`, `COLL_SUM`
- Adds AST to logical plan lowering for `IN` expressions
### Fixed
- Fix parsing of `EXTRACT` datetime parts `YEAR`, `TIMEZONE_HOUR`, and `TIMEZONE_MINUTE`
- Fix logical plan to eval plan conversion for `EvalOrderBySortSpec` with arguments `DESC` and `NULLS LAST`
- Fix parsing of `EXTRACT` to allow keywords after the `FROM`

## [0.3.0] - 2023-04-11
### Changed
- `EvalExpr.evaluate` function now returns a [Cow](https://doc.rust-lang.org/std/borrow/enum.Cow.html) of `Value`
- `Evaluable` trait's `get_vars` function returns by ref
- Refactor of `partiql-eval` crate
  - Operators previously implementing `Evaluable` (e.g. `EvalScan`, `EvalFilter`) are under the `eval::evaluable` module
  - Expressions previously implementing `EvalExpr` (e.g. `EvalBinOpExpr`, `EvalLitExpr`) are under the `eval::expr` module
- Refactor `CallAgg` `partiql-ast` node

### Added
- Adds some benchmarks for parsing, compiling, planning, & evaluation
- Implements more built-in functions -- `POSITION`, `OCTET_LEN`, `BIT_LEN`, `ABS`, `MOD`, `CARDINALITY`, `OVERLAY`
- Implements `PIVOT` operator in evaluator
- Implements `LIKE` for non-string, non-literals
- `serde` feature to `partiql-value` and `partiql-logical` with `Serialize` and `Deserialize` traits
- Adds `Display` for `LogicalPlan`
- Expose `partiql_value::parse_ion` as a public API
- Adds some convenience methods on `Value`
  - Add `Extend` implementations for `List` and `Bag`
  - Add methods to iterate a `Tuple`'s values without zipping its names
  - Allow `collect()` into a `Tuple` with any `Into<String>`
- Parse `OUTER UNION`/`INTERSECT`/`EXCEPT`
- Parse `WITH` clause
- Implements `LIMIT` and `OFFSET` operators in evaluator
- `DATE`/`TIME`/`TIMESTAMP` values
- Parse `TABLE <id>` references
- Implements `GROUP BY` operator in evaluator
- Implements `HAVING` operator in evaluator
- Implements `ORDER BY` operator in evaluator
- Implements SQL aggregation functions (`AVG`, `COUNT`, `MAX`, `MIN`, `SUM`) in evaluator

### Fixed
- Some performance improvements from removing extraneous `clone`s and tweaking buffer sizes
- Fix off by one error when checking preconditions to lower join `ON`
- Recognize aggregate fn names in parser
- Pass-through comments when processing special forms
- Make `BY <x>` optional in `GROUP` clause
- Fix `JOIN` parsing by defaulting to `INNER` and allowing elision of keywords
- Allow un-parenthesized subquery as the only argument of a function in parser
- Fix handling of List/Bag/Tuple in keyword argument preprocessing in parser
- Fixes Tuple value duplicate equality and hashing
- Properly skip comments when parsing

## [0.2.0] - 2023-01-10
### Changed
- *BREAKING:* Refactors the AST
  - Removes Location from the AST, replacing with a 'node id' that gives the AST node identity; the id can be used to retrieve Location
  - Removes redundancies and extraneous nesting
  - Refactor some AST nodes (including `FROM`, `WHERE`, and `HAVING` clauses) for better visitation
  - Refactor `FromSource` to not wrap in `AstNode`

### Added
- Adds end-to-end PartiQL query evaluation with the following supported features
  - SELECT-FROM-WHERE
  - LATERAL LEFT, INNER, CROSS JOINs
  - UNPIVOT
  - SELECT VALUE
  - Query expressions
  - List, Bag, Tuple constructors
  - Path expressions (wildcard & unpivot path are not yet supported)
  - Subquery (supported in logical and eval plan; not yet in AST to plan conversion)
  - DISTINCT
  - Variable references
  - Literals
  - Arithmetic operators (+, -, *, /, %)
  - Logical operators (AND, OR, NOT)
  - Equality operators (= , !=)
  - Comparison operators (<, >, <=, >=)
  - IS [NOT] MISSING, IS [NOT] NULL
  - IN
  - BETWEEN
  - LIKE
  - Searched and simple case expressions
  - COALESCE and NULLIF
  - CONCAT
  - And the following functions
    - LOWER
    - UPPER
    - CHARACTER_LENGTH
    - LTRIM
    - BTRIM
    - RTRIM
    - SUBSTRING
    - EXISTS
- Adds `Visit` and `Visitor` traits for visiting AST
- Add AST node `Visit` impls via `proc_macro`s
- Adds PartiQL `Value`, an in-memory representation of PartiQL values
  - Supports PartiQL values other than `DATE`, `TIME`, s-expressions
  - Supports basic arithmetic, logical, equality, and comparison operators
  - Supports partiql parsing of Ion into `Value`
- Defines logical plan and evaluation DAG
- AST lowering to logical plan with name resolution
- `partiql-conformance-tests` support for parsing and running evaluation tests from `partiql-tests`

## [0.1.0] - 2022-08-05
### Added
- Lexer & Parser for the majority of PartiQL query capabilities—see syntax [success](https://github.com/partiql/partiql-tests/tree/main/partiql-tests-data/success/syntax)
  and [fail](https://github.com/partiql/partiql-tests/tree/main/partiql-tests-data/fail/syntax) tests for more details.
- AST for the currently parsed subset of PartiQL
- Tracking of locations in source text for ASTs and Errors
- Parser fuzz tester
- Conformance tests via test generation from [partiql-tests](https://github.com/partiql/partiql-tests/)
- PartiQL Playground proof of concept (POC)
- PartiQL CLI with REPL and query visualization features

[Unreleased]: https://github.com/partiql/partiql-lang-rust/compare/v0.15.0...HEAD
[0.15.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.15.0
[0.15.0-alpha.1]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.15.0-alpha.1
[0.14.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.14.0
[0.13.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.13.0
[0.12.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.12.0
[0.11.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.11.0
[0.10.1]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.10.1
[0.10.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.10.0
[0.9.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.9.0
[0.8.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.8.0
[0.7.2]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.7.2
[0.7.1]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.7.1
[0.7.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.7.0
[0.6.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.6.0
[0.5.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.5.0
[0.4.1]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.4.1
[0.4.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.4.0
[0.3.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.3.0
[0.2.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.2.0
[0.1.0]: https://github.com/partiql/partiql-lang-rust/releases/tag/v0.1.0
