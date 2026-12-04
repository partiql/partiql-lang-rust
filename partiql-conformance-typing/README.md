# partiql-conformance-typing

Typing conformance for PartiQL: the reference typing results for the PartiQL typing cases,
and the tools to hold a typer to them. Not published.

- `data/suite.jsonl`: the typer suite, 351 cases, each with its reference plan, types and
  problems, and the case's own expected root type and asserted problems.
- `data/fixtures/<group>.jsonl`: 412 fixture inputs (`basics`, `schema_inferencer`,
  `subquery`, `tpc_ds`, `tpc_h`) with their reference plans, types and problems.
- `data/catalogs/`: the 55 Ion table schemas (in 7 catalogs) the cases are planned against (`default/<catalog>/..`
  and `tpc_ds/`), loaded by `catalog` with the rules described there.
- `data/MANIFEST.json`: the format id, the reference version, per-suite tallies, and every
  file's size, record count and SHA-256; `golden::load` checks all of it.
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

## Record format (`typed-plan/1`)

One JSON object per line: `id`, `suite` (`typer` or `fixtures`), `session` (current
`catalog` and namespace `path`), `sql`, `status` (`planned`, `plan_error`, `parse_error`,
`exception`, `exporter_error`; the last two do not occur in this data),
`problems` (`code`, `severity`, `kind`, `location` as `line`/`offset`/`length`,
`properties`), `types` (an interned table: each entry a `code`, its parameters, the
unspecified-parameter `metas`, and entries for element, field, key and value types that refer
only to earlier entries), `rel_types` (relation field lists and `ordered`), and `plan`. A plan
node is `{k: kind, t: type index, a: attributes, c: [[role, child], ..]}`; kinds and child
roles are partiql-ir's own (`partiql_ir::tree`). Typer cases add `expected` (`root_type`, a
type index, and `problems`). A fixture block that is not one statement has a `note` instead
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

The schema files under `data/catalogs/` are copied unchanged from the PartiQL reference test
fixtures. Copyright Amazon.com, Inc. or its affiliates. Licensed under the Apache License,
Version 2.0 (see `LICENSE`).
