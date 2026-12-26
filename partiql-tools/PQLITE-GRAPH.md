# Explore a graph with pqlite

This guide takes about five minutes. You load three small files, call the tables a graph, open the
graph page in your browser, and watch it follow your queries and your changes.

The story: a data table feeds a job, and the job writes another table. If `raw_orders` is wrong, what
else is wrong?

pqlite is EXPERIMENTAL. [The pqlite user guide](PQLITE.md) has every command and limit.

## 1. Install

```sh
cargo install --git https://github.com/partiql/partiql-lang-rust.git partiql-tools --bin pqlite
```

[Install](PQLITE.md#install) says what it needs and how to update.

## 2. Make the files

```sh
mkdir lineage-demo && cd lineage-demo

cat > tables.csv <<'END'
name,team
raw_orders,ingest
orders_clean,sales
daily_sales,sales
exec_dashboard,finance
END

cat > jobs.csv <<'END'
name
tidy_orders
sum_sales
publish_dashboard
END

cat > flows.csv <<'END'
id,job,source,target
1,tidy_orders,raw_orders,orders_clean
2,sum_sales,orders_clean,daily_sales
3,publish_dashboard,daily_sales,exec_dashboard
END
```

## 3. Open the database and its graph page

```sh
pqlite graph lineage.pqlite
```

This makes the database file if it is new, starts the pqlite prompt and opens a page in your browser. Put the two side by side. The page is
empty until there is a graph.

If no browser opens, open the address that pqlite prints. It looks like
`http://127.0.0.1:59332/98ea.../`. In a prompt that you started with `pqlite open`, enter `.graph` to
open the page.

## 4. Load the files and name the graph

Paste this at the prompt:

```sql
CREATE TABLE data_tables AS (SELECT * FROM read('tables.csv'));
CREATE TABLE jobs AS (SELECT * FROM read('jobs.csv'));
CREATE TABLE flows AS (SELECT * FROM read('flows.csv'));

CREATE PROPERTY GRAPH lineage
  VERTEX TABLES (
    data_tables KEY (name) LABEL DataTable,
    jobs KEY (name) LABEL Job)
  EDGE TABLES (
    flows AS reads KEY (id)
      SOURCE KEY (source) REFERENCES data_tables (name)
      DESTINATION KEY (job) REFERENCES jobs (name)
      LABEL readBy,
    flows AS writes KEY (id)
      SOURCE KEY (job) REFERENCES jobs (name)
      DESTINATION KEY (target) REFERENCES data_tables (name)
      LABEL writes);
```

The page now draws 7 nodes and 6 edges. Your data stays in the tables. The graph is a second way to
read them, and `read()` also takes JSON and Ion files.

## 5. Ask questions

After each query, the page lights up what the query matched.

One step: which tables does `raw_orders` feed directly? The answer is `orders_clean`.

```sql
SELECT r.name FROM GRAPH_TABLE (lineage
  MATCH (a:DataTable WHERE a.name = 'raw_orders')-[:readBy]->()-[:writes]->(b)
  COLUMNS (b.name AS name)) AS r ORDER BY r.name;
```

Every step: what does it reach in the end? The `+` repeats the part in parentheses, and `ANY` keeps
one path to each table. The answer is `daily_sales`, `exec_dashboard` and `orders_clean`.

```sql
SELECT r.name, r.team FROM GRAPH_TABLE (lineage
  MATCH ANY (a:DataTable WHERE a.name = 'raw_orders')(-[:readBy]->()-[:writes]->)+(b)
  COLUMNS (b.name AS name, b.team AS team)) AS r ORDER BY r.name;
```

The other way: what does `exec_dashboard` depend on? The arrows turn around. The answer is
`daily_sales`, `orders_clean` and `raw_orders`.

```sql
SELECT r.name FROM GRAPH_TABLE (lineage
  MATCH ANY (a:DataTable WHERE a.name = 'exec_dashboard')(<-[:writes]-()<-[:readBy]-)+(b)
  COLUMNS (b.name AS name)) AS r ORDER BY r.name;
```

A graph query is a table in `FROM`, so the rest is plain PartiQL. Which teams should hear about it?
Finance has one affected table, and sales has two.

```sql
SELECT r.team, COUNT(*) AS affected FROM GRAPH_TABLE (lineage
  MATCH ANY (a:DataTable WHERE a.name = 'raw_orders')(-[:readBy]->()-[:writes]->)+(b)
  COLUMNS (b.team AS team)) AS r
GROUP BY r.team ORDER BY r.team;
```

## 6. Change the data

Change the tables, and the page draws the new graph by itself. With very large tables you may have to
enter `.graph` to see it. [Graph page](PQLITE.md#graph-page) says when.

Add a table and a job. Two nodes appear:

```sql
INSERT INTO data_tables << {'name': 'refund_alerts', 'team': 'support'} >>;
INSERT INTO jobs << {'name': 'watch_refunds'} >>;
```

Connect them. Two arrows appear:

```sql
INSERT INTO flows << {'id': 4, 'job': 'watch_refunds', 'source': 'raw_orders', 'target': 'refund_alerts'} >>;
```

Let the job read the clean table. One arrow moves:

```sql
UPDATE flows SET source = 'orders_clean' WHERE id = 4;
```

Delete it all again, the arrows first. If a node goes while an arrow still names it, the next graph
query fails until the arrow is gone too.

```sql
DELETE FROM flows WHERE id = 4;
DELETE FROM jobs WHERE name = 'watch_refunds';
DELETE FROM data_tables WHERE name = 'refund_alerts';
```

pqlite keeps the graph in memory. After a change, it usually updates that graph from only the
rows that changed.
[Property graphs over tables](PQLITE.md#property-graphs-over-tables) lists the cases where it builds
the whole graph again.

## Around the page

- Click a node to see its properties and to add its neighbors.
- `+`, `-` and `Fit` change the zoom. In a crowded picture, hover over a node to see its name.
- The page draws at most 200 nodes at first and says how many the graph has. A query always searches
  the whole graph.
- `.graph off` closes the page's server, `.graph` starts it again, and `.graphs` shows how each graph
  is defined.
- `.quit` ends both. The tables and the graph's definition stay in `lineage.pqlite`.

The page is only for your computer: it listens on 127.0.0.1 and cannot change data. Its address has a
secret token, so don't share it.

## Use your own data

1. Load a file: `CREATE TABLE t AS (SELECT * FROM read('my.csv'));`
2. Choose the node tables. Each needs a `KEY`: one or more columns that are never empty, and that
   together differ in every row.
3. Choose the edge tables. Each needs a `KEY` too, and for each end the columns that hold that node's
   key.
4. Run `CREATE PROPERTY GRAPH`, then `.graph`.

If an edge names a node that does not exist, the query fails and says which row.
[Property graphs over tables](PQLITE.md#property-graphs-over-tables) shows how to leave such rows out.

## Read on

- [Graph queries](../docs/graph-queries.md): everything a `MATCH` can say
- [Graph page](PQLITE.md#graph-page): what lights up, and when it does not
- [Changing data](PQLITE.md#changing-data): `INSERT`, `UPDATE` and `DELETE`
