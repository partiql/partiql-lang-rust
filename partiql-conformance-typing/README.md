# partiql-conformance-typing

Typing conformance for PartiQL: a runner for the shared typing cases of
[partiql-tests](https://github.com/partiql/partiql-tests), the reference typed plans for the same
statements, and the tools to hold a typer to both. Not published.

Two levels are checked:
- **Result types**, from the `partiql-tests` submodule
  (`partiql-conformance-tests/partiql-tests/partiql-tests-typing`, its format described in its
  README): the cases under `cases/` and the 8 catalogs of 56 tables under `catalogs/`, read by
  `typing`. A case passes when the typer's result type is the asserted one (comparing the
  parameters the format compares), or, for a `TypeCheckFail` case, when the typer reports an
  error.
- **Whole plans**, from this crate's `data/`: each statement's reference plan, types and
  problems, compared node by node by `compare`.

- `data/suite.jsonl`: the typer suite, 351 cases, each with its reference plan, types and
  problems.
- `data/fixtures/<group>.jsonl`: 412 fixture inputs (`basics`, `schema_inferencer`,
  `subquery`, `tpc_ds`, `tpc_h`) with their reference plans, types and problems.
- `data/MANIFEST.json`: the format id, the reference version, per-suite tallies, and every
  file's size, record count and SHA-256; `golden::load` checks all of it. It also lists the
  55 source schema files the records were planned against, with their SHA-256s, as
  provenance; the files are not in this crate.
- The tables the records are planned against are the shared catalogs, loaded by `catalog`
  without the `examples` catalog, and with the source names of the 13 columns the shared
  catalogs name after their resolved type (`catalog::SOURCE_COLUMN_NAMES`). Loaded so, every
  table a reference plan scans has the type that plan gives it (`tests/data.rs`), and each of
  the 54 tables so loaded equals what its removed source schema resolved to (checked once, when the
  schemas were removed). The one other source schema in the manifest,
  `pql` `main.closed_ordered_duplicates_struct`, is not in the shared catalogs: the format does
  not distinguish ordered from unordered closed rows, so it would be written with the same type
  as `main.closed_duplicates_struct` (a known gap, not an equivalence; see the format's
  README), and no record scans it.
- `ledger/cases.txt`, `ledger/cases-pending.txt`: the shared cases the typed planner passes,
  and every other one with the reason. A case's ledger id is its name with each run of
  whitespace written `_`.
- `ledger/typer.txt`, `ledger/fixtures.txt`: per-suite pass lists of the typed planner
  (`partiql-irgen`, plugged in through `runner::Producer` by `tests/conformance.rs`), held as a
  ratchet (a listed case that fails, or a passing case that is not listed, fails the run).
- `ledger/typer-pending.txt`, `ledger/fixtures-pending.txt`: every other case, with the reason
  it does not pass yet (a pending case that passes, or a failing case that is not pending,
  fails the run).
- `ledger/round-trip.txt`: golden plans that partiql-ir cannot hold whole, with the reason.

```
cargo test -p partiql-conformance-typing
PARTIQL_TYPING_CASES=caseWhens cargo test -p partiql-conformance-typing --test conformance
```

The whole crate needs the partiql-tests submodule, not only the shared cases: the golden
records are planned against its shared catalogs too. Check it out first with
`git submodule update --init partiql-conformance-tests/partiql-tests`.

## Record format (`typed-plan/1`)

One JSON object per line: `id`, `suite` (`typer` or `fixtures`), `session` (current
`catalog` and namespace `path`), `sql`, `status` (`planned`, `plan_error`, `parse_error`,
`exception`, `exporter_error`; the last two do not occur in this data),
`problems` (`code`, `severity`, `kind`, `location` as `line`/`offset`/`length`,
`properties`; the line and the offset in it count from 1, and the length counts the tokens of
the located node, whitespace and comments between them included, as the reference parser does:
`golden::Location::of_node`), `types` (an interned table: each entry a `code`, its parameters, the
unspecified-parameter `metas`, and entries for element, field, key and value types that refer
only to earlier entries), `rel_types` (relation field lists and `ordered`), and `plan`. A plan
node is `{k: kind, t: type index, a: attributes, c: [[role, child], ..]}`; kinds and child
roles are partiql-ir's own (`partiql_ir::tree`). Typer cases add `expected` (`root_type`, a
type index, and `problems`), which is not read: the whole-plan comparison covers it, and the
shared cases carry the result types. A fixture block that is not one statement has a `note` instead
of a plan. A problem's `CAUSE` property names the kind of failure in neutral words
(`illegal state`, `lexer error`); like the other properties it is not compared.

Where the reference and partiql-ir differ in representation only, the conventions are: an
`UNKNOWN` type (the type the reference gives a NULL or MISSING literal) is
`PartiqlShape::Undefined`; a `RexError` is DYNAMIC; a table is named without its catalog, as
the reference plan names it; a routine's `specific` name is not compared.

## Provenance and regeneration

The data was generated outside this repository by a typed-plan exporter (revision
`81737124d9736edf598c868e0924f6eb438e2ed4`, format `typed-plan/1`), from the reference typing
cases of PartiQL 1.6.1 (commit `6c6e2225b1f2dbe0592c9844337bf65bedd052ee`); `MANIFEST.json`
records both. To regenerate, run that exporter's typing-suite mode against the same reference
version and replace `data/` with its output; `golden::load` then checks the new manifest, and
the ledgers say what changed.

The shared cases and catalogs are regenerated in `partiql-tests`, as its typing README
describes; a change there reaches this crate by a submodule bump, and the ledgers say what
changed.
