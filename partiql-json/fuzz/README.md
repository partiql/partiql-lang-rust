# SQL/JSON path fuzz tests

***Note***: This crate is for testing only and is *not* published. CI does not build it.

## Setup

You'll need [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz), which requires nightly Rust:

```shell
rustup toolchain install nightly
cargo install cargo-fuzz
```

## Targets

- `fuzz_path_compile`: any string as a path, with the variables it names bound. `compile` must not panic, and may
  fail only with INVALID_JSON_PATH, JSON_LIMIT_EXCEEDED or FEATURE_NOT_SUPPORTED, never INTERNAL_ERROR, at an offset inside the path. A
  path that compiles must print, bind, and compile again from its serialized form.
- `fuzz_num_ops`: two numbers from the input bytes, then every arithmetic operator, unary minus, the comparison,
  the conversions to and from DOUBLE PRECISION, and `Dec::fit`. None may panic, a DECIMAL result has at most 38
  digits, the comparison is antisymmetric, and a double's shortest decimal reads back as the same double.
- `fuzz_path_eval`: a path and a JSON text, split at the first NUL byte, then `evaluate` with a budget of
  1,000,000 steps, twice on one scratch. Nothing may panic, a call fails only with a status, JSON_LIMIT_EXCEEDED or
  FEATURE_NOT_SUPPORTED, a result stays within its budget, and the second call gives the first call's answer. Its
  seed corpus is `fuzz/inputs/eval_seed`, cases of the evaluator's golden file. Run it with `-timeout=1`.

## Running

From the `partiql-json` directory, seed the corpus with the paths in `fuzz/inputs/seed`:

```shell
mkdir -p fuzz/corpus/fuzz_path_compile && cp fuzz/inputs/seed/* fuzz/corpus/fuzz_path_compile
```

Then run the target, here for an hour:

```shell
cargo +nightly fuzz run fuzz_path_compile -- -max_total_time=3600
```

For the evaluator:

```shell
mkdir -p fuzz/corpus/fuzz_path_eval && cp fuzz/inputs/eval_seed/* fuzz/corpus/fuzz_path_eval
cargo +nightly fuzz run fuzz_path_eval -- -max_total_time=3600 -timeout=1
```

A crash writes its input to `fuzz/artifacts`. Turn it into a `#[test]` in `tests/` once the cause is known.
