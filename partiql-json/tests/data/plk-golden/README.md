# The PLK golden file

`text-golden.jsonl` holds 564 JSON texts and PLK 1.9.0's result for each. `tests/golden.rs` checks that
`partiql-json` gives the same result: the same item, or the same error code, REASON, OFFSET, LIMIT, MAX, VALUE,
TYPE and FEATURE_NAME. `src/java_ident.rs` comes from the same run.

PLK's own `JsonTextParser` and `JsonTextWriter` produced both files, not a copy of them. The generator is
`JsonTextGolden.kt`, a JUnit test in PLK's `partiql-spi` test sources.

| | |
|---|---|
| PLK | `v1.9.0`, commit `4b392736` |
| Jackson | jackson-core 2.17.3, the version PLK pins |
| JDK | Amazon Corretto 17.0.19 |

## The format

The first line names the generator, the versions and the number of cases. Each other line is one case:

- `name`: what the case tests.
- `entry`: `text` for `parse`, or `utf8` for `parse_utf8`.
- `unique`: whether keys must be unique.
- `input`: parts, joined in order. A part is `{"text": ...}` or `{"hex": ...}` (bytes, for `utf8` only), with an
  optional `repeat` count, so long inputs stay short in the file.
- `result`: `{"ok": true, "item": ...}`, with the item rendered as PLK's `JsonTextParserTest.render` does,
  except that a DOUBLE shows its bits; or `{"ok": false, "code": ...}` with PLK's error properties in lower case.
  A result longer than 2,000 characters is stored as its UTF-16 length and an FNV-1a hash of its UTF-8.
  `written` is `JsonTextWriter.write`'s text, which `tests/writer_golden.rs` checks.

Each case runs on a new thread, so Jackson's thread-local buffer pool starts empty. A text longer than 32,768
characters is then read in chunks of 4,000 characters, and the `chunked:` cases pin where a number that crosses a
boundary is reported. On a thread that has parsed other texts, Jackson can reuse a larger buffer.

## To rerun

```sh
git -C partiql-lang-kotlin worktree add --detach ../plk-golden v1.9.0
cp JsonTextGolden.kt ../plk-golden/partiql-spi/src/test/kotlin/org/partiql/spi/internal/value/json/
cd ../plk-golden
GOLDEN_OUT=/tmp/golden ./gradlew --no-build-cache :partiql-spi:cleanTest :partiql-spi:test \
    --tests 'org.partiql.spi.internal.value.json.JsonTextGolden'
cp /tmp/golden/text-golden.jsonl <this directory>/
cp /tmp/golden/java_ident.rs <partiql-json>/src/
```

Gradle doesn't see the environment variables as inputs, so `--no-build-cache` and `cleanTest` make it run the
generator again. Two other modes write other files:

- `JSON_TEST_SUITE=<JSONTestSuite checkout>/test_parsing` writes each JSONTestSuite file and PLK's result for it,
  without the `written` fields. The output is `../JSONTestSuite/test_parsing.jsonl`.
- `RANDOM_CASES=40000 RANDOM_SEED=11` writes random texts: JSON values with up to two edits. Copy the output over
  `text-golden.jsonl` and run `cargo test -p partiql-json --test golden` to compare. With these settings, all
  40,000 matched when the parser was added.
