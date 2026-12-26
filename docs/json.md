# SQL/JSON

PartiQL Rust has a type JSON and the SQL/JSON query operators of SQL:2023. They are EXPERIMENTAL, and both engines,
`partiql-eval` and `partiql-vm`, run them. This page describes the `main` branch. See the
[CHANGELOG](../CHANGELOG.md) for what a release has.

- [The type JSON](#the-type-json)
- [Query JSON](#query-json)
- [Paths](#paths)
- [Rows from an array](#rows-from-an-array)
- [Errors](#errors)
- [What is not supported](#what-is-not-supported)
- [Limits](#limits)

## The type JSON

`JSON(text)` parses JSON text and gives a value of type JSON. A JSON object keeps the order of its members and its
repeated keys. `WITH UNIQUE KEYS` refuses repeated keys. A number keeps every digit.

```sql
JSON('{"id": 7, "tags": ["a", "b"]}')
JSON('{"a": 1, "a": 2}' WITH UNIQUE KEYS)   -- an error
```

A value of type JSON is not a PartiQL tuple or array. Read it with the operators below, not with `.` or `[]`. The JSON
`null` is a value of type JSON and is not the SQL `NULL`.

## Query JSON

Each operator takes JSON text or a value of type JSON, and a path. Text is parsed on each call, so parse it once with
`JSON(...)` when a query reads it several times.

| Operator | Gives | When the path finds nothing, or fails |
|---|---|---|
| `JSON_VALUE(j, path)` | one scalar, as a string unless `RETURNING` names a type | `NULL`, or `DEFAULT value` |
| `JSON_QUERY(j, path)` | an object, an array or a scalar, as JSON | `NULL`, `EMPTY ARRAY` or `EMPTY OBJECT` |
| `JSON_EXISTS(j, path)` | whether the path finds an item | `FALSE`; on an error also `TRUE` or `UNKNOWN` |

```sql
JSON_VALUE('{"id": 7}', 'lax $.id' RETURNING INT)                        -- 7
JSON_VALUE('{"id": 7}', 'lax $.age' RETURNING INT DEFAULT -1 ON EMPTY)   -- -1
JSON_QUERY('{"tags": ["a", "b"]}', 'lax $.tags[*]' WITH WRAPPER)         -- ["a","b"]
JSON_EXISTS('{"id": 7}', 'lax $.id ? (@ > $min)' PASSING 5 AS "min")     -- true
```

`JSON_QUERY` gives a value of type JSON when its input is one, and a string when its input is a string. `RETURNING` with
a string type always gives a string.

## Paths

A path is a string literal. It must start with `lax` or `strict`. In `lax` mode a missing member is
an empty result, and a step on an array applies to its elements. In `strict` mode both are errors, which go to `ON ERROR`.

- Members and elements: `$.a`, `$."a b"`, `$.*`, `$[0]`, `$[last]`, `$[1 to 3]`, `$[*]`.
- Filters: `? (@.price > 5 && @.name starts with "A")`, `exists (...)`, `(...) is unknown`.
- Arithmetic: `+`, `-`, `*`, `/`, `%`.
- Methods, such as `.size()`, `.type()`, `.double()`, `.keyvalue()` and `.timestamp()`.
- Variables: `$min` reads the `PASSING` argument named `min`. Names are case-sensitive, and an unquoted name in
  `PASSING` keeps its case.

## Rows from an array

`FROM` over a value of type JSON gives one row of type JSON per element of an array:

```sql
SELECT VALUE JSON_VALUE(item, 'lax $.sku')
FROM JSON('[{"sku": "A1"}, {"sku": "B2"}]') AS item
```

In `Permissive` mode, a value of type JSON that is not an array is one row. In `Strict` mode it is an error.

## Errors

`ON EMPTY` and `ON ERROR` handle a path that finds nothing or fails, JSON text that does not parse, and a value that the
`RETURNING` type can't hold. A few errors are not handled by either clause. They stop the query in both modes, so one bad
row fails the whole query:

- JSON text with an escaped lone surrogate, such as `"\ud800"`.
- Text or a path that passes one of the [limits](#limits).

`JSON(text)` has no `ON ERROR`. Text that does not parse is `MISSING` in `Permissive` mode and an error in `Strict` mode.

## What is not supported

These forms are errors. Most of them fail when the query is planned.

| Instead of | Write |
|---|---|
| `j.a`, `j[0]`, `j.*` on a value of type JSON | `JSON_VALUE(j, 'lax $.a')` or `JSON_QUERY(j, 'lax $[0]')` |
| `UNPIVOT j` | `FROM` over `JSON_QUERY(j, 'lax $.keyvalue()' WITH WRAPPER)`, with `JSON(text)` for `j` when it is JSON text |
| `CAST(text AS JSON)`, for text or a number | `JSON(text)` |
| `CAST(j AS INT)` | `JSON_VALUE(j, 'lax $' RETURNING INT)` |
| `CAST(j AS STRING)` | `JSON_QUERY(j, 'lax $' RETURNING STRING)` |
| `j = 1`, `ORDER BY j`, `GROUP BY j`, `DISTINCT` and other comparisons of JSON | the same on the member to compare, as in `JSON_VALUE(j, 'lax $.price' RETURNING DECIMAL(10, 2)) = 1` |
| `RETURNING JSON` in `JSON_QUERY` | `JSON_QUERY(JSON(text), ...)`, which gives a value of type JSON |
| `ERROR ON EMPTY`, `ERROR ON ERROR` | `DEFAULT` with a value the data never has, as in `RETURNING INT DEFAULT -1 ON ERROR`, and a `WHERE` that looks for it; or `JSON_EXISTS(... UNKNOWN ON ERROR)` |
| `like_regex` and `.datetime()` in a path | `LIKE` on a `JSON_VALUE`, and `.date()`, `.time()` or `.timestamp()` |
| a path that is not a string literal | `PASSING` for the parts that change |

`JSON_TABLE`, `JSON_SERIALIZE`, `IS JSON`, and the constructors `JSON_OBJECT` and `JSON_ARRAY` are not in PartiQL Rust.

## Limits

A path call may use 100,000,000 steps, roughly one per item it visits. Change it with `BasicContext::with_max_json_steps`
in `partiql-eval` and `ExecutionContext::with_max_json_steps` in `partiql-vm`. Each call on each row has its own steps,
and no engine can cancel a running statement. If your users write the paths, set a lower number, and run a statement
where you can stop it from outside, such as in its own process.

A path call also stops at 10,000,000 items in one sequence, at 512 MiB of sequences in memory, and at 256 MiB for the
values it computes: see the `DEFAULT_MAX_PATH_*` constants in
[`partiql_json::path::eval`](../partiql-json/src/path/eval/mod.rs).

JSON text has a limit on its length, its nesting depth, and the length of a string, a key and a number: see the
[`partiql-json`](../partiql-json/src/lib.rs) constants `MAX_TEXT_LENGTH`, `MAX_DEPTH`, `MAX_STRING_LENGTH`,
`MAX_KEY_LENGTH` and `MAX_NUMBER_LENGTH`.

`RETURNING DATE`, `TIME` and `TIMESTAMP` read a string as `CAST` does, such as `'2024-01-31'` or `'2024-01-31T10:00:00Z'`.
Another string is an error, which `ON ERROR` handles.

The two engines keep a different number of fraction digits for a `RETURNING TIME` or `TIMESTAMP` value: `partiql-eval`
keeps nanoseconds, and `partiql-vm` rounds to microseconds.

When the planner does not know the type of an integer in `PASSING`, the integer is an INT if it fits one, even when the
data declares a BIGINT. So `$v + 2147483647` with a BIGINT 1 for `$v` overflows. `PASSING CAST(x AS BIGINT)` keeps it a
BIGINT.

A row that holds a NULL of type JSON is a row that holds NULL. A path step on it, as in `x.a`, gives `MISSING` and not
the error that a value of type JSON gives.

A string with a control character, in a value of type JSON written as text Ion, does not read back. Binary Ion keeps it.
