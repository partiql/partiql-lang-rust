# Test data

- `plk-golden/`: JSON texts and PLK 1.9.0's result for each, and the generator. See `plk-golden/README.md`.
- `cast_golden.tsv`: casts of SQL/JSON scalars to `RETURNING` types, with PLK 1.9.0's answers, and
  `cast_differences.tsv`: PLR's answer where PLK throws or returns a DECIMAL PLR can't hold. See
  `../plk-oracle/README.md`.
- `double_cases.tsv` and `double_random.txt`: PLK 1.9.0's JSON text for doubles. See `../plk-oracle/README.md`.
- `JSONTestSuite/test_parsing.jsonl`: the 318 `test_parsing` files of
  [nst/JSONTestSuite](https://github.com/nst/JSONTestSuite) at commit `1ef36fa01286573e846ac449e8683f8833c5b26a`,
  under its MIT license (`JSONTestSuite/LICENSE`), each with PLK 1.9.0's result. The golden generator's
  `JSON_TEST_SUITE` mode wrote it, in the format of `plk-golden/text-golden.jsonl`. A file's bytes are hex parts, and
  a long run of a repeated unit is one part with a count.

`partiql-json/Cargo.toml` excludes this directory from the published crate.
