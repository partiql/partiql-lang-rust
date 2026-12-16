## Running the Tests

Running `cargo test` from the `partiql-lang-rust` root will not run the conformance tests by default.

To run all the tests (including conformance tests), you will need to run `cargo test` with the "conformance_test" `--features` flag:

```shell
cargo test --features "conformance_test"
```

Or to run just the conformance tests:

```shell
cargo test --package partiql-conformance-tests --features "conformance_test"
```

---

Conformance tests are generated from the [PartiQL Test Data](partiql-tests/README.md).

### Default Tests
The default tests can be run with:
```shell
cargo test --package partiql-conformance-tests --features "conformance_test" 
```

Which is equivalent to
```shell
cargo test --package partiql-conformance-tests --no-default-features --features "base,conformance_test" 
```

### Extended Tests
Besides the conformance suite (`partiql-tests-data`, module `partiql_tests`), the `conformance_test` feature also runs
part of the extended test data (`partiql-tests-data-extended`, module `partiql_tests_extended`): its
`eval/primitives/operators` cases. The extended data covers behavior beyond the PartiQL specification. CI's
conformance reports and the README conformance badges count these tests together with the conformance suite, on
purpose: they measure the implementation against all the shared PartiQL test data it runs. So the extended cases move
those numbers too, and generating more of the extended data will move them again. Their names all start with
`partiql_tests_extended::`, so a tool or reader can separate them. To run only those tests,
or all but those:
```shell
cargo test --package partiql-conformance-tests --features "conformance_test" -- partiql_tests_extended
cargo test --package partiql-conformance-tests --features "conformance_test" -- --skip partiql_tests_extended
```

### Test Categories
It is also possible to run subsets of the tests. See the set of test categories in [Cargo.toml](Cargo.toml)

To run only `semantic` analysis tests:
```shell
cargo test --package partiql-conformance-tests --no-default-features --features "semantic,conformance_test" 
```


To run only `strict` tests:
```shell
cargo test --package partiql-conformance-tests --no-default-features --features "strict,conformance_test" 
```

To run `experimental` tests in addition to all default tests:
```shell
cargo test --package partiql-conformance-tests --features "experimental, conformance_test" 
```


### Individual Tests

Running an individual test (or subset of tests) can vary by the IDE being used. Using CLion, you may need to first edit
the test run configuration and enable the "Use all features in test" checkbox or explicitly add the 
`--features "conformance_test"` test option.

Using the command line, you can run an individual test with the following:
```shell
cargo test --package partiql-conformance-tests --test <test name or full mod path> --features "conformance_test" -- --exact
```
