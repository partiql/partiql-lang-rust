# Test data

- `plk-golden/`: JSON texts and PLK 1.9.0's result for each, and the generator. See `plk-golden/README.md`.
- `JSONTestSuite/`: the `test_parsing` files of [nst/JSONTestSuite](https://github.com/nst/JSONTestSuite) at
  commit `1ef36fa01286573e846ac449e8683f8833c5b26a`, under its MIT license (`JSONTestSuite/LICENSE`).
  `plk-results.jsonl` is PLK 1.9.0's result for each file, from the golden generator.

`partiql-json/Cargo.toml` excludes this directory from the published crate.
