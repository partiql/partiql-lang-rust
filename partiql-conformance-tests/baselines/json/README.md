# JSON conformance baseline

`cases.tsv` lists every JSON case in partiql-tests, once per evaluation mode the case runs in: the 233 cases in
`eval/primitives/json/` and the 15 in `fail/static-analysis/primitives/json.ion`. Two eval cases run in one mode
only, so there are 464 eval rows and 479 rows in all. Each row records how PartiQL Kotlin (PLK) 1.9.0 and PartiQL
Rust (PLR) did on the case when the file was made, at partiql-tests `7bfe4cb`.

`tests/json_baseline.rs` checks that the rows match the cases in the submodule, so it names the rows to add or
remove when the submodule moves. It also checks the values in each column, that the notes agree with the results,
and that the totals in this file match its `COUNTS` table. It does not run PLR. The `legacy` and `vm` columns are a
snapshot, and the CI conformance comparison reports PLR's current results. A PR that changes a row's result updates
the row, `COUNTS` and this file.

## The target

The rows with the `target` note are the cases PLR must pass to match PLK 1.9.0. That is a floor, not the whole goal
for the `JSON` type. The other rows stay in this file with their notes: the rows PLK fails, and the rows PLK passes
only on an error the case does not test. Most of them wait for PLK to add the feature, and a PR that makes one pass
changes its row.

## Columns

| Column | Values |
|---|---|
| `file` | The test file, relative to `partiql-tests/partiql-tests-data` |
| `name` | The case name |
| `mode` | `permissive` or `strict`. `-` for a static-analysis case |
| `assert` | `success` (EvaluationSuccess), `fail` (EvaluationFail) or `static-fail` (StaticAnalysisFail) |
| `plk` | `pass` or `fail` on PLK 1.9.0. `not-run` for `fail/`, which PLK's runner does not run |
| `plk_code` | For an EvaluationFail case PLK passes, the code of the error PLK raises. Otherwise `-` |
| `plk_phase` | Whether that error comes at `compile` time or at `runtime`. Otherwise `-` |
| `legacy` | `pass` or `fail` on PLR's `partiql-eval` |
| `vm` | `pass` or `fail` on `partiql-vm` |
| `note` | Comma-separated notes, or `-` |

PLK's runner passes an EvaluationFail case on any error. A PLK pass therefore has exactly one of these notes:

| Note | Rows | Meaning |
|---|---|---|
| `target` | 200 | PLK passes the case for the reason the case tests |
| `plk-refusal` | 11 | PLK refuses a feature with FEATURE_NOT_SUPPORTED: `ERROR ON ERROR` and `ERROR ON EMPTY` at compile time (10 rows), and a path step on a value of type JSON at runtime (1 row) |
| `plk-lacks-feature` | 13 | PLK 1.9.0 lacks the feature, so it fails to parse (UNEXPECTED_TOKEN) or to find a function (FUNCTION_NOT_FOUND) |
| `plk-cast-bug` | 1 | `CAST(x AS JSON)` fails with INTERNAL_ERROR at compile time for every `x`, a PLK bug |

`plr-accidental` marks the 10 rows PLR passes without supporting what they test:
- 9 static-analysis cases. PLK's runner does not run `fail/`, so they can't be `target` rows. "JSON(...) rejects an
  INT" passes for the reason it tests: lowering reports TYPE_UNEXPECTED, as PLK does. The other 8 pass because
  lowering fails on a function, a `CAST` or a clause PLR does not know.
- "no member on a value whose type is not known follows each row" in strict mode, on both engines. A path step on a
  value of type JSON is FEATURE_NOT_SUPPORTED, as on PLK, and the case expects an error for another reason.

`plr-rfc` marks 7 rows PLR passes because it follows RFC 0107's CAST table, where PLK 1.9.0 fails them with its
INTERNAL_ERROR for every `CAST(x AS JSON)`: "json cast JSON to JSON", "json cast NULL to JSON" and "json cast an
input whose type is not known to JSON", each in both modes, and the static-analysis case "CAST rejects JSON to
STRING". On the strict row of the third, PLK passes on its bug, so the row also keeps `plk-cast-bug`.

`plk-parity-drop` marks 19 rows that PLR passed only by accident and now fails, because PLR follows PLK 1.9.0:
- 5 static-analysis rows, which PLK compiles: the `COALESCE`, `CASE`, `NULLIF`, `UNION ALL` and `SUM` cases. They
  pass again once PLK rejects them and PLR follows.
- 14 accessor rows, which passed because a path step on a value of type JSON gave MISSING, and the matcher counts
  MISSING as equal to an expected `null` that holds no JSON. A path step on a value of type JSON is now
  FEATURE_NOT_SUPPORTED in both modes on both engines, as on PLK. The cases are "unquoted key matches exact case",
  "no member gives NULL in both modes", "bracket key matches exact case", "index out of range gives NULL", "index
  that is not a number gives NULL", "a step on a value whose type is not known follows each row" and "no member on a
  value whose type is not known gives NULL", each in both modes. The legacy engine passed the 7 permissive rows,
  and the VM passed all 14. They pass again once PLK implements the simplified accessor (SQL:2023 §6.36) and PLR
  follows.

The owner allows these drops as an exception to the rule that a change never drops an accidental pass: first the 6
static-analysis rows when `JSON(...)` landed (#900), of which the `CAST` row passes again, then, on 2026-12-22, the 14 accessor rows when the path-step
refusal landed. Any other row that a change makes fail still blocks it.

The other PLR passes are real. On the legacy engine, they are "json accessor a string is not parsed" in both modes,
a path step on a string, which gives MISSING in permissive mode and an error in strict mode, 78 `target` rows that
use `JSON(...)`, 110 `target` rows that use `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS`, and the clause rows. Of the operator
`target` rows, the legacy engine fails 4, which use `IS STRING`, a predicate lowering doesn't take yet.

The VM runs `JSON(...)`, `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS` with the same `partiql-json` functions, and
passes every `target` row the legacy engine passes but 4. They need VM features that are not about JSON: "a string
is not parsed" in strict mode needs a strict path step that is an error, "a value of type JSON is never converted" in
permissive mode needs `+` on a value that is not a number to give MISSING, and "CASE with a MISSING literal" in both
modes needs `CASE`.

In strict mode, the VM's key step on a value that is not a tuple, such as a string, gives MISSING where it should be
an error, as it is on the legacy engine and PLK. A TODO at the VM's key step records it. On a value of type JSON, the
step is FEATURE_NOT_SUPPORTED on the VM too. The VM pushes a key step on a scanned row into the catalog's reader, and
the conformance harness's reader refuses one on a value of type JSON in the same way.

"FROM iterates an SQL/JSON array" fails on both engines and on PLK, because it reads the array with a path step.
`FROM` and a set operation iterate an SQL/JSON array on both engines, with `AT` from 0, as `partiql-vm/tests/json.rs`
checks against PLK's `JsonFromTest`.

A JSON number compares by value, so an SQL/JSON BIGINT past 2^53 is not equal to the DOUBLE nearest to it. PLK's
matcher converts both to DOUBLE, and calls them equal. No case depends on it.

When neither the result nor the expected value holds a value of type JSON, the matcher counts MISSING as equal to
an expected `null`, at the top and nested (`tests/test_value.rs`). So a row that expects `null` with no `$json`
passes whether PLR returns NULL or MISSING. When either side holds JSON, `result_matches` (a port of PLK's
`ResultMatch.kt`) keeps NULL and MISSING apart at every depth.

## Totals

| | Rows |
|---|---|
| All rows | 479 |
| PLK passes | 225 |
| PLR passes, legacy | 211 |
| PLR passes, VM | 207 |

The EvaluationFail cases PLK passes, by error code:

| Code | Compile time | Runtime |
|---|---|---|
| FEATURE_NOT_SUPPORTED | 10 | 1 |
| UNEXPECTED_TOKEN | 10 | 0 |
| FUNCTION_NOT_FOUND | 3 | 0 |
| INTERNAL_ERROR | 1 | 0 |
| INVALID_JSON_TEXT | 0 | 6 |
| FUNCTION_TYPE_MISMATCH | 0 | 5 |
| JSON_DUPLICATE_KEY | 0 | 2 |
| TYPE_UNEXPECTED | 0 | 2 |
| NUMERIC_VALUE_OUT_OF_RANGE | 0 | 1 |

## How to regenerate

PLK, in a partiql-lang-kotlin checkout at tag `v1.9.0` (`4b392736`), with `DATA` set to this crate's
`partiql-tests/partiql-tests-data`:
1. `PARTIQL_TESTS_DATA=$DATA ./gradlew :test:partiql-tests-runner:generateTestReport` writes PLK's report to
   `test/partiql-tests-runner/build/conformance-test-report/partiqlcore/conformance_test_results.ion`. Its
   `passing` list gives the `plk` column.
2. Copy `JsonBaselineProbe.kt` into `test/partiql-tests-runner/src/test/kotlin/org/partiql/runner/probe/` and run
   `JSON_PROBE_DIR=$DATA/eval/primitives/json JSON_PROBE_OUT=/tmp/plk-probe.tsv ./gradlew
   :test:partiql-tests-runner:test --tests 'org.partiql.runner.probe.JsonBaselineProbe'`. It runs each JSON case as
   the runner does, and writes each result with the error's code and phase. Its pass list must equal the report's.
   Its `code` and `phase` columns are `plk_code` and `plk_phase`, which are set only for an EvaluationFail case PLK
   passes. The `fail/` rows are not in it.
3. Set the `note` column by hand, from the meanings above. `tests/json_baseline.rs` checks that it agrees with the
   other columns.

PLR, from the repository root:
1. `cargo test -p partiql-conformance-tests --test mod --features "conformance_test, experimental"` gives the
   `legacy` column.
2. The same with `eval_vm` added to the features gives the `vm` column.

The generated tests carry each case's name in a doc comment (`Generated test for test named ...`), which maps a test
back to its row.
