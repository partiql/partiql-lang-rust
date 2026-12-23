# Ion `$json` fuzz tests

***Note***: This crate is for testing only and is *not* published. CI checks that it compiles, and the nightly fuzz workflow
(`.github/workflows/fuzz_nightly.yml`) runs the target for 5 minutes.

## Setup

You'll need [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz), which requires nightly Rust:

```shell
rustup toolchain install nightly
cargo install cargo-fuzz
```

## Targets

- `fuzz_ion_json`: arbitrary Ion text after `$json::`, through the PartiQL-encoded decoder. It must give a value of
  type JSON or an error, never a panic, and a value of type JSON must write back and read back as the same value.
  ion-rs 0.18's text reader panics on some input, such as a decimal exponent past `i64`. The target skips an input
  whose panic is inside ion-rs 0.18.

## Running

From the `extension/partiql-extension-ion` directory, seed the corpus with the Ion text in `fuzz/inputs/seed`:

```shell
mkdir -p fuzz/corpus/fuzz_ion_json && cp fuzz/inputs/seed/* fuzz/corpus/fuzz_ion_json
```

Then run the target, here for an hour:

```shell
cargo +nightly fuzz run fuzz_ion_json -- -max_total_time=3600
```

A crash writes its input to `fuzz/artifacts`. Turn it into a `#[test]` in `tests/` once the cause is known.
