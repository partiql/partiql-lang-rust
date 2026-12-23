# SQL/JSON fuzz tests

***Note***: This crate is for testing only and is *not* published. CI checks that it compiles,
and the nightly fuzz workflow (`.github/workflows/fuzz_nightly.yml`) runs each target for 5 minutes. It keeps each
corpus between runs. When a nightly run fails, open an issue with the crashing input, which the run keeps as an
artifact.

## Setup

You'll need [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz), which requires nightly Rust:

```shell
rustup toolchain install nightly
cargo install cargo-fuzz
```

## Targets

- `fuzz_json_text`: any bytes as JSON text, through `parse_utf8` and, when they are UTF-8, `parse`, with unique keys
  off and on. No panic and no internal error. A parsed item has a valid tape, and `parse(write(item))` gives the
  same tape bytes. An error's offset is inside the text. `parse`, `parse_utf8` and a reused `JsonTextParser` agree.
  Unique keys on accepts only what off accepts, with the same tape, and refuses what off refuses.
- `fuzz_json_text_oracle`: UTF-8 text of up to 4 KB against serde_json, which this workspace builds with
  `arbitrary_precision` and `preserve_order`. Both accept the same texts, except for the parser's known refusals: a
  lone surrogate, a double out of range, and a limit. Text that nests past 127 levels is skipped, as serde_json refuses
  it. When
  the text has no repeated key, the strings, the structure, and each number's type and text also match.
- `fuzz_json_write`: an item built from fuzz bytes through `JsonBuilder`, written with a `max_len` from the same
  bytes. `write` fails only for a datetime. Its text is at most `max_len` units, parses, and is written the same
  way again. The limit is exact. A DECIMAL whose plain text passes the parser's 1,000-character number limit is the
  one text that doesn't parse back.
- `fuzz_path_compile`: any string as a path, with the variables it names bound. `compile` must not panic, and may
  fail only with INVALID_JSON_PATH, JSON_LIMIT_EXCEEDED or FEATURE_NOT_SUPPORTED, never INTERNAL_ERROR, at an offset
  inside the path. A path that compiles must print, bind, and compile again from its serialized form.
- `fuzz_num_ops`: two numbers from the input bytes, then every arithmetic operator, unary minus, the comparison,
  the conversions to and from DOUBLE PRECISION, and `Dec::fit`. None may panic, a DECIMAL result has at most 38
  digits, the comparison is antisymmetric, and a double's shortest decimal reads back as the same double.
- `fuzz_path_eval`: a path and a JSON text, split at the first NUL byte, then `evaluate` with a budget of
  1,000,000 steps, twice on one scratch. Nothing may panic, a call fails only with a status, JSON_LIMIT_EXCEEDED or
  FEATURE_NOT_SUPPORTED, a result stays within its budget, and the second call gives the first call's answer. Its
  seed corpus is `fuzz/inputs/eval_seed`, cases of the evaluator's and the item methods' golden files. Run it with `-timeout=1`.
  The nightly run allows 10 seconds, since its runner is shared.
- `fuzz_ops`: a path and a JSON text, split as above, with random `PASSING` arguments, through `JSON_VALUE`,
  `JSON_QUERY` and `JSON_EXISTS` with random options, twice on one scratch. Nothing may panic or fail with
  INTERNAL_ERROR, and the second call gives the first call's answer. It takes the seeds of `fuzz_path_eval`.
- `fuzz_cast`: the input bytes as a string, as datetimes and as JSON text, cast to every `RETURNING` type. No cast may panic,
  and a result must fit its type: a CHAR(n) has `n` code points, an integer is in range, and a DECIMAL has at most
  `p` digits at scale `s`.
- `fuzz_member_read`: a path and a JSON text, split at the first NUL byte, through `JSON_VALUE`, `JSON_QUERY` and
  `JSON_EXISTS`. A path of member steps is read from the text in one pass, and must give the same results and errors
  as the parser and the evaluator. It shares its seed corpus with `fuzz_path_eval`.

`fuzz/json.dict` is a dictionary for the JSON text targets.

## Running

From the `partiql-json` directory, seed each corpus. `fuzz/seed_corpus.py` writes the inputs of the golden file and
JSONTestSuite, up to 64 KB each, as seeds for the JSON text targets. `fuzz/inputs/seed` holds paths:

```shell
for t in fuzz_json_text fuzz_json_text_oracle; do python3 fuzz/seed_corpus.py fuzz/corpus/$t; done
mkdir -p fuzz/corpus/fuzz_json_write
mkdir -p fuzz/corpus/fuzz_path_compile && cp fuzz/inputs/seed/* fuzz/corpus/fuzz_path_compile
```

Then run a target, here for 30 minutes. Without `-max_len`, libFuzzer caps inputs at 4,096 bytes or at the largest seed:

```shell
cargo +nightly fuzz run -O fuzz_json_text -- -dict=fuzz/json.dict -max_total_time=1800
```

That cap never reaches the key, string or text limits, so also run each JSON text target with large inputs.
`-len_control=0` lets libFuzzer try long inputs at once instead of growing them slowly:

```shell
cargo +nightly fuzz run -O fuzz_json_text -- -dict=fuzz/json.dict -max_total_time=1800 \
  -max_len=1048576 -len_control=0 -report_slow_units=1 -timeout=10
```

For the evaluator:

```shell
mkdir -p fuzz/corpus/fuzz_path_eval && cp fuzz/inputs/eval_seed/* fuzz/corpus/fuzz_path_eval
cargo +nightly fuzz run fuzz_path_eval -- -max_total_time=3600 -timeout=1
```

A crash writes its input to `fuzz/artifacts`. Turn it into a `#[test]` in `tests/` once the cause is known.
