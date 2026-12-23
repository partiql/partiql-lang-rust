# SQL/JSON item fuzz tests

***Note***: This crate is for testing only and is *not* published. CI checks that it compiles, and the nightly fuzz workflow
(`.github/workflows/fuzz_nightly.yml`) runs each target for 5 minutes.

## Setup

You'll need [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz), which requires nightly Rust:

```shell
rustup toolchain install nightly
cargo install cargo-fuzz
```

## Targets

- `fuzz_validate`: arbitrary bytes as a stored tape. If the validator accepts them, every accessor, `Display`,
  `==`, `cmp`, `Hash` and a round trip through `to_stored` must work.
- `fuzz_trusted`: arbitrary bytes through `JsonView::from_trusted`. Every accessor, `Display`, `==`, `cmp`, `Hash` and
  `JsonBuilder::item` must return without a panic, and the iterators must stay within the input.
- `fuzz_build`: a byte script of builder calls, which must give an item that validates or a `BuildError`.

## Running

From the `partiql-json-item` directory, seed the corpus with the stored tapes in `fuzz/inputs/seed`:

```shell
for t in fuzz_validate fuzz_trusted fuzz_build; do
  mkdir -p fuzz/corpus/$t && cp fuzz/inputs/seed/* fuzz/corpus/$t
done
```

Then run a target, here for an hour:

```shell
cargo +nightly fuzz run fuzz_validate -- -max_total_time=3600
```

A crash writes its input to `fuzz/artifacts`. Turn it into a `#[test]` in `tests/` once the cause is known.
