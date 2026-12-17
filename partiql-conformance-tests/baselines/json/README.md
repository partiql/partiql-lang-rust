# JSON conformance baseline

`cases.tsv` lists every JSON case in the pinned partiql-tests (`7bfe4cb`), once per evaluation mode. That is 233
cases in `eval/primitives/json/` and 15 in `fail/static-analysis/primitives/json.ion`, or 479 rows. Each row records
how PartiQL Kotlin (PLK) 1.9.0 and PartiQL Rust (PLR) do on the case today.

The target for PLR's `JSON` type is the set of rows with the `target` note. PLK passes 225 rows. The target is those
rows less the 24 that PLK's runner passes only because of a compile-time error, which leaves 201.

`tests/json_baseline.rs` checks that the rows match the cases in partiql-tests. When the submodule moves, it names
the rows to add or remove.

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
| `target` | 201 | PLK passes the case for the reason the case tests. PLR must pass it |
| `plk-refusal` | 10 | PLK refuses `ERROR ON ERROR` or `ERROR ON EMPTY` at compile time with FEATURE_NOT_SUPPORTED. PLR's runner fails a lowering error on an EvaluationFail case, so these don't count against the target |
| `plk-lacks-feature` | 13 | PLK 1.9.0 lacks the feature, so it fails to parse (UNEXPECTED_TOKEN) or to find a function (FUNCTION_NOT_FOUND). These wait for PLK |
| `plk-cast-bug` | 1 | `CAST(x AS JSON)` fails with INTERNAL_ERROR at compile time for every `x`, a PLK bug |

`plr-accidental` marks the 17 rows PLR passes today without a `JSON` type. In `accessor.ion`, "json accessor no
member on a value whose type is not known gives NULL" passes in both modes. PLR reads the `$json` value as a tuple, so
`x.age` gives MISSING, and the matcher counts MISSING as equal to the expected `null`. Each of the 15 static-analysis
cases passes because lowering fails on a function or a `CAST` PLR does not know. One more PLR pass is real: "json
accessor a string is not parsed" in permissive mode, a path step on a string, which gives MISSING. The legacy engine
and the VM pass the same 18 rows.

## Counts

| File | Rows | PLK pass | Target | PLR pass (legacy and VM) |
|---|---|---|---|---|
| `accessor.ion` | 48 | 3 | 3 | 3 |
| `clauses.ion` | 32 | 26 | 26 | 0 |
| `constructors.ion` | 106 | 9 | 0 | 0 |
| `parse.ion` | 94 | 62 | 58 | 0 |
| `query-operators.ion` | 128 | 124 | 114 | 0 |
| `testing.ion` | 56 | 1 | 0 | 0 |
| `fail/static-analysis/primitives/json.ion` | 15 | not run | 0 | 15 |
| Total | 479 | 225 | 201 | 18 |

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

## How the baseline was made

- **PLK.** At tag `v1.9.0` (`4b392736`), `./gradlew :test:partiql-tests-runner:generateTestReport` ran with
  `PARTIQL_TESTS_DATA` set to this crate's `partiql-tests/partiql-tests-data`. Its report gives the `plk` column. A
  throwaway JUnit test in the same checkout ran each JSON case through the runner's `VMEvalExecutor`, as `TestRunner`
  does, and recorded the `PError` code and phase of each error. Its pass list equals the report's.
- **PLR.** `cargo test -p partiql-conformance-tests --test mod` ran with `--features "conformance_test, experimental"`
  for `legacy`, and with `eval_vm` added for `vm`.

A PR that changes a row's result updates this file in the same PR.
