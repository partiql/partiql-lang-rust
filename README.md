# PartiQL Rust

[![Crate](https://img.shields.io/crates/v/partiql.svg)](https://crates.io/crates/partiql)
[![Docs](https://docs.rs/partiql/badge.svg)](https://docs.rs/partiql)
[![License](https://img.shields.io/hexpm/l/plug.svg)](https://github.com/partiql/partiql-lang-rust/blob/main/LICENSE)
[![CI Build](https://github.com/partiql/partiql-lang-rust/workflows/CI%20Build/badge.svg)](https://github.com/partiql/partiql-lang-rust/actions?query=workflow%3A%22CI+Build%22)
[![codecov](https://codecov.io/gh/partiql/partiql-lang-rust/branch/main/graph/badge.svg?token=PDCNQZPVBD)](https://codecov.io/gh/partiql/partiql-lang-rust)
[![Conformance (partiql-eval)](https://img.shields.io/endpoint?url=https%3A%2F%2Fpartiql.org%2Fpartiql-lang-rust%2Fconformance%2Fpartiql-eval.json)](https://github.com/partiql/partiql-lang-rust/actions/workflows/ci_build_test.yml?query=branch%3Amain)
[![Conformance (partiql-vm, experimental)](https://img.shields.io/endpoint?url=https%3A%2F%2Fpartiql.org%2Fpartiql-lang-rust%2Fconformance%2Fpartiql-vm.json)](https://github.com/partiql/partiql-lang-rust/actions/workflows/ci_build_test.yml?query=branch%3Amain)

A Rust implementation of [PartiQL][partiql], a SQL-compatible query language that also works with
nested and semi-structured data.

The conformance badges count the PartiQL conformance suite and part of the extended test data, which covers behavior
beyond the specification (see [Extended Tests](partiql-conformance-tests/README.md#extended-tests)).

```sql
SELECT e.name, p.title
FROM employees AS e, e.projects AS p
WHERE p.status = 'active'
```

> **Status:** these crates are experimental and under active development. APIs may change
> between releases.

## Try PartiQL

- **In your browser:** the [PartiQL Playground][playground] runs queries with nothing to install.
- **Learn the language:** [partiql.org][partiql] has the specification, tutorials, and docs.
- **On your machine:** install [`pqlite`](#pqlite), the command-line shell built from this repository.

## What's in this repository

This repository provides PartiQL as a set of Rust libraries (crates). Each stage of a PartiQL
implementation is its own crate, and you can use them however you like: embed the whole
pipeline in an application, use only the parser to build tooling, or put your own planner,
storage, or execution engine on top of them.

Each crate name links to its API documentation on docs.rs.

| Crate | What it does |
|---|---|
| [`partiql-parser`](https://docs.rs/partiql-parser) | Parses PartiQL text into an AST |
| [`partiql-ast`](https://docs.rs/partiql-ast) | AST data structures and visitors |
| [`partiql-logical-planner`](https://docs.rs/partiql-logical-planner) | Lowers an AST to a logical plan |
| [`partiql-logical`](https://docs.rs/partiql-logical) | Logical plan model |
| [`partiql-eval`](https://docs.rs/partiql-eval) | Evaluates logical plans |
| [`partiql-graph`](https://docs.rs/partiql-graph) | Graph pattern matching, used by `partiql-eval` (EXPERIMENTAL) |
| [`partiql-graph-store`](https://docs.rs/partiql-graph-store) | `GraphStore`, the trait of a graph that PartiQL matches but does not own (EXPERIMENTAL) |
| [`partiql-value`](https://docs.rs/partiql-value) | Runtime values: bags, lists, tuples, date/time, … |
| [`partiql-types`](https://docs.rs/partiql-types) | Static type definitions |
| [`partiql-catalog`](https://docs.rs/partiql-catalog) | Catalog of tables and functions, used for name resolution |
| `partiql-extension-*` | Optional extensions: Ion and CSV data, DDL, extra functions, plan visualization |

`pqlite` is one implementation of PartiQL built from these crates. It is a demonstration and a
handy tool, not the only way to use them. It runs queries on `partiql-vm`, an experimental bytecode
engine that is not yet published to crates.io, rather than on `partiql-eval`, so its results can
differ from the library example below. pqlite, including its database file format, may change
between builds.

## Installation

### pqlite

`pqlite` is an interactive PartiQL shell and one-shot query runner, with an optional on-disk
database. It isn't published to crates.io; both options below build the latest development
version from the `main` branch. To build it you need:

- a Rust toolchain ([rustup](https://rustup.rs/)), version 1.88.0 or newer
- a C compiler, because the LMDB storage library is compiled from source (on Windows, the MSVC
  build tools)

Install it straight from GitHub:

```bash
cargo install --git https://github.com/partiql/partiql-lang-rust partiql-tools --bin pqlite
```

Or, from a clone of the repository:

```bash
git clone https://github.com/partiql/partiql-lang-rust.git
cd partiql-lang-rust
cargo install --path partiql-tools --bin pqlite
```

Either way, `pqlite` is installed into `~/.cargo/bin`, which needs to be on your `PATH`. When you
report a bug, include the commit you installed from (`cargo install --list` shows it for `--git`
installs).

Run a query:

```bash
pqlite exec "SELECT t.a FROM << {'a': 1}, {'a': 2} >> AS t WHERE t.a > 1"
```

Or work with a database file:

```bash
pqlite exec --db scratch.pqlite "CREATE TABLE users"
pqlite exec --db scratch.pqlite "INSERT INTO users SELECT * FROM << {'id': 1, 'name': 'alice'} >>"
pqlite open scratch.pqlite   # interactive shell
```

Run `pqlite --help` for all options. [partiql-tools/PQLITE.md](partiql-tools/PQLITE.md) covers
shell completions and more.

### Rust libraries

Add the crates you need to your project. The example below targets the 0.15 release; `main` has
unreleased breaking changes, listed in the [CHANGELOG](CHANGELOG.md).

```bash
cargo add partiql-parser@0.15 partiql-catalog@0.15 partiql-logical-planner@0.15 partiql-eval@0.15 partiql-value@0.15
```

Then parse, plan, and evaluate a query:

```rust
use partiql_catalog::catalog::PartiqlCatalog;
use partiql_catalog::context::SystemContext;
use partiql_eval::env::basic::MapBindings;
use partiql_eval::eval::BasicContext;
use partiql_eval::plan::{EvaluationMode, EvaluatorPlanner};
use partiql_logical_planner::LogicalPlanner;
use partiql_parser::Parser;
use partiql_value::{DateTime, Value};

fn main() {
    let query = "SELECT p.name FROM << {'name': 'alice', 'age': 30}, {'name': 'bob', 'age': 25} >> AS p WHERE p.age > 26";

    let catalog = PartiqlCatalog::default().to_shared_catalog();

    // Parse, lower to a logical plan, then compile to an evaluation plan.
    let parsed = Parser::default().parse(query).expect("parse");
    let logical = LogicalPlanner::new(&catalog).lower(&parsed).expect("lower");
    let plan = EvaluatorPlanner::new(EvaluationMode::Permissive, &catalog)
        .compile(&logical)
        .expect("compile");

    // Evaluate with no external bindings.
    let ctx = BasicContext::new(
        MapBindings::<Value>::default(),
        SystemContext { now: DateTime::from_system_now_utc() },
    );
    let result = plan.execute(&ctx).expect("evaluate");
    println!("{:?}", result.result);
    assert_eq!(format!("{:?}", result.result), "<<{ 'name': 'alice' }>>");
}
```

To query property graphs with SQL/PGQ `GRAPH_TABLE`, see [Graph queries](docs/graph-queries.md).

To query JSON with `JSON_VALUE`, `JSON_QUERY` and `JSON_EXISTS`, see [SQL/JSON](docs/json.md).

## Getting help

- Questions and bug reports: [GitHub issues](https://github.com/partiql/partiql-lang-rust/issues)
- Language reference: [partiql.org][partiql]

## Contributing

Contributions are welcome. See [CONTRIBUTING](CONTRIBUTING.md) for guidelines and
[DEVELOPMENT](DEVELOPMENT.md) for building, testing, and running the conformance suite.

## Security

See [CONTRIBUTING](CONTRIBUTING.md#security-issue-notifications) for how to report security issues.

## License

This project is licensed under the Apache-2.0 License.

[partiql]: https://partiql.org/
[playground]: https://partiql.org/playground
