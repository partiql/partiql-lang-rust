# Developing PartiQL Rust

This guide is for people working on this repository. If you just want to use PartiQL,
start with the [README](README.md).

See [CONTRIBUTING](CONTRIBUTING.md) for how to report issues and submit pull requests.

## Repository layout

This project uses [Cargo workspaces](https://doc.rust-lang.org/stable/cargo/reference/workspaces.html)
to manage its crates. Each stage of the PartiQL implementation (parser, planner, evaluator, …)
is its own crate, so an application can depend on only the parts it needs. For example, an
application that only parses PartiQL can depend on `partiql-parser` alone.

The minimum supported Rust version (MSRV) is 1.88.0. The "MSRV build check" CI job builds the workspace with it. If it fails,
the change needs a newer Rust: use an older dependency release or an older API, or raise `rust-version` in the root
`Cargo.toml` in a separate PR.

## Getting the source

This project uses a [git submodule](https://git-scm.com/book/en/v2/Git-Tools-Submodules) to pull in
[partiql-tests](https://github.com/partiql/partiql-tests). The easiest way to pull everything in is to clone the
repository recursively:

```bash
git clone --recursive https://github.com/partiql/partiql-lang-rust.git
```

If you already cloned without `--recursive`, initialize the submodules with:

```bash
git submodule update --init --recursive
```

## Building and testing

```bash
cargo build --workspace
cargo test --workspace
```

### Local CI checks

To run the same checks that GitHub Actions CI runs locally, use the provided Makefile:

```bash
# Run all core CI checks (build, test, format, clippy, security)
make ci-check

# Or run individual checks
make build        # Build the workspace
make test         # Run tests
make fmt          # Check code formatting
make clippy       # Run clippy lints
make deny         # Run cargo-deny security/license checks
make conformance  # Run conformance tests (slower)
make coverage     # Generate code coverage report
make help         # Show all available targets
```

The `ci-check` target runs the essential checks that must pass for CI, equivalent to:

```bash
cargo build --workspace && cargo test --workspace && cargo fmt --all -- --check && cargo clippy --all-features --workspace -- -D warnings && cargo deny check advisories && cargo deny check bans licenses sources
```

CI measures coverage after a merge, not on a pull request. To see the coverage of your change before that, run `make coverage`.

**Note:** The `deny` target requires [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) to be installed:

```bash
cargo install cargo-deny
```

### Conformance tests

Running `cargo test` from the repository root does not run the conformance tests by default.

To run all the tests (including conformance tests), pass the `conformance_test` feature:

```bash
cargo test --features "conformance_test"
```

Or to run just the conformance tests:

```bash
cargo test --package partiql-conformance-tests --features "conformance_test"
```

More details on running individual tests can be found in the `partiql-conformance-tests` crate
[README](partiql-conformance-tests/README.md).

### README quick start

The README's Rust example runs as a doctest of the `partiql` crate (`cargo test -p partiql --doc`), so it builds
against the workspace, i.e. `main`. The README pins its `cargo add` line to the latest release (`@0.15`). At each
release, bump those pins and the "targets the 0.15 release" sentence together.

### pqlite

Developer notes for `pqlite`, including its end-to-end test harness, live in
[partiql-tools/PQLITE.md](partiql-tools/PQLITE.md).

## Conventions

Library conventions, such as marking public enums `#[non_exhaustive]`, are in
[CONTRIBUTING](CONTRIBUTING.md#public-enum-compatibility).
