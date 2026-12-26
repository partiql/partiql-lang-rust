# AGENTS.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Rust implementation of the [PartiQL](https://partiql.org/) query language. This is a Cargo workspace with ~25 crates, where `partiql` is the top-level crate re-exporting sub-crate functionality.

## Build & Test Commands

```bash
# Build everything
cargo build --workspace

# Run all tests (excludes conformance tests)
cargo test --workspace

# Run a single test
cargo test -p partiql-eval test_name

# Run conformance tests (requires git submodule init)
cargo test --package partiql-conformance-tests --features "conformance_test"

# Lint
cargo clippy --all-features --workspace -- -D warnings

# Format check
cargo fmt --all -- --check

# All CI checks at once
make ci-check
```

## Architecture

The compilation pipeline flows through these crates in order:

1. **partiql-parser** — Lexer + parser producing a concrete syntax tree. Uses `insta` for snapshot testing.
2. **partiql-ast** — AST data structures and visitor traits. Includes a proc-macro crate (`partiql-ast-macros`).
3. **partiql-ast-passes** — AST transformations (name resolution).
4. **partiql-logical-planner** — Lowers AST to a logical plan. Contains the type checker (`typer.rs`) and built-in function registry (`builtins.rs`).
5. **partiql-logical** — Graph-based logical plan representation. Nodes are `BindingsOp` (relational) and leaves are `ValueExpr` (scalar).
6. **Evaluation** — Two backends, in separate crates:
   - **partiql-eval** — Legacy tree-walker; interprets logical plan nodes via the `Evaluable` trait. Uses the planner's default `VarRefResolution::Dynamic`.
   - **partiql-vm** — Bytecode VM (unpublished); compiles the logical plan to flat `Inst` bytecode and executes it in a register-based VM with cursors. This is the actively developed path. Requires plans lowered with `VarRefResolution::Static` (`LogicalPlanner::with_var_resolution`), by a planner whose catalog knows every table the VM's `CompilationCatalog` has: the VM follows the plan's name resolution (a FROM source resolved to a variable is the variable, even when a table has its name).

### Key supporting crates

- **partiql-value** — Runtime value types (`Value`, `Bag`, `List`, `Tuple`, `DateTime`).
- **partiql-types** — Static type system.
- **partiql-catalog** — Catalog trait for schema/function resolution, used by both planner and eval.
- **partiql-common** — Shared utilities (syntax locations, `ObjectId`).
- **partiql-conformance-tests** — Test runner for the [partiql-tests](https://github.com/partiql/partiql-tests) submodule (feature-gated).

### Extensions (`extension/`)

Plugin crates for Ion, CSV, DDL, and additional scalar functions. Each registers with the catalog system.

### Binaries (`partiql-tools`)

- `pqlite` — Interactive REPL / one-shot exec runner for the bytecode engine backed by an LMDB store. See "pqlite: testing & debugging" below.

## pqlite: testing & debugging

`pqlite` is the fastest way to poke at the bytecode engine end-to-end. It has two main subcommands: `open` (interactive REPL against a db file) and `exec` (single-shot, script-friendly). `pqlite completions <bash|zsh|fish|powershell|elvish>` prints a shell-completion script (install steps in `partiql-tools/PQLITE.md`).

### One-shot execution

```bash
# db-free query — no file is created
cargo run --bin pqlite -- exec "SELECT t.a FROM mem(3, 2) t"

# persistent db — parent dir must exist; the file is created on first CREATE TABLE
cargo run --bin pqlite -- exec --db /tmp/scratch.pqlite "CREATE TABLE users"
cargo run --bin pqlite -- exec --db /tmp/scratch.pqlite \
    "INSERT INTO users SELECT * FROM << {'id':1,'name':'alice'} >>"
cargo run --bin pqlite -- exec --db /tmp/scratch.pqlite "SELECT * FROM users"

# Ion output — pipe stdout to another Ion consumer; stderr is silent on success
cargo run --bin pqlite -- exec --format ion "SELECT * FROM << {'a': 1}, {'a': 2} >>"

# several `;`-separated statements run in order; `--format none` drains rows but prints only timing
cargo run --bin pqlite -- exec --format none "SELECT t.a FROM mem(1000, 2) t; SELECT t.a FROM mem(10, 2) t"
```

Query rows and Ion output go to **stdout**; the timing lines (`Statement N: (...)` per statement when there are several, then `Total Timing: (...)`), debug dumps, and errors go to **stderr**. That split is load-bearing for scripting — `2>/dev/null` gets you clean data.

Built-in table functions available inside queries: `mem(rows, cols)` (sequential ints), and JSON/Ion readers `read(path)` (file), `stdin()`, `exec(command)` (`sh -c` stdout), `curl(url)` (HTTP GET body).

### `--debug` pipeline dumps

`--debug` is a global flag (goes before the subcommand). Values are comma-separated; each value prints one stage of the compile pipeline to stderr before the result:

| Flag | Emits |
|---|---|
| `--debug ast` | Parsed AST (`[AST] Parsed { ... }`) |
| `--debug plan` | Logical plan graph (`[Plan] LogicalPlan { nodes, edges }`) |
| `--debug program` | Compiled bytecode: `CompiledPlan` with slot count, registers, cursors, constants, and the `Inst` stream |
| `--debug '*'` | All three |
| `--debug ast,plan` | Any comma-separated subset |

```bash
cargo run --bin pqlite -- --debug program exec "SELECT t.a FROM mem(3, 2) t"
cargo run --bin pqlite -- --debug ast,plan exec "1 + 1"
```

Inside the REPL, pass `--debug` at launch (`pqlite --debug plan open db.pqlite`); every subsequent statement prints its stage dump.

### End-to-end test harness

Golden-file tests live under `partiql-tools/tests/pqlite/cases/**/*.test.ion`. Each `.test.ion` file is a sequence of steps. A bare string (usually a `'''...'''` long string) is a setup script of `;`-separated statements that must all succeed, with no other assertion — use it for the CREATE/INSERT a query test needs. A struct `{ sql: '''...''', expect: ... }` is an asserted step: `expect: $bag::[...]` is shorthand for `expect: { rows: $bag::[...] }`; the struct form also supports `affected_rows`, `created_table` (only assert these when the test is about DDL/DML), or `error: "substring"`. Annotate a step with `skip::` to keep a known-broken case in tree. Format each struct across lines with the SQL indented in a long string (see existing fixtures). The `partiql_tools::pqlite_e2e::case` test runs them via `rstest` file globbing.

```bash
# Run every fixture (each file is its own test case)
cargo test -p partiql-tools --test pqlite_e2e

# Run one fixture by name-substring
cargo test -p partiql-tools --test pqlite_e2e select_projection

# CLI-contract tests (spawn the built binary as a subprocess)
cargo test -p partiql-tools --test pqlite_cli
```

When adding a new engine feature, the usual loop is: write a `.test.ion` under `cases/query/`, run it with `cargo test -p partiql-tools --test pqlite_e2e <name>`, and when it fails inspect the pipeline with `pqlite --debug '*' exec "<your sql>"` to see where the compile pipeline diverges from expectation.

## Bytecode VM (`partiql-vm`)

The VM lives in `partiql-vm/src/`:
- `lower_ir.rs` — Compiler pass 1: lowers the `LogicalPlan` to a resolved IR (every register and cursor assigned, expressions lowered to register references).
- `compile.rs` — Compiler pass 2: emits bytecode (`Inst` stream) from the IR; `PlanCompiler` is the entry point.
- `expr.rs` — Defines `Inst` (typed register-machine instructions) and `Expr` (expression tree for fallback).
- `plan.rs` — `CompiledPlan` struct holding the program, scan metadata, cursor info, constants.
- `hash_join.rs`, `plan/join_run.rs` — `EXISTS` and `IN` as hash joins: the kept keys and rows, and how the VM runs them.
- `join_plan.rs`, `row_join.rs`, `plan/row_join_run.rs` — the same for the joins of a FROM clause: which joins, by which conditions, and how they run.
- `arena.rs` — Slot-based register arena for VM execution.
- `value/` — `ValueRef`, `ValueOwned`, `Shape` (row schema known at compile time).
- `source/` — Data source abstraction (`DataSourceImpl`, `RegisterWriter`, `ScanLayout`).

## Commit & PR Workflow

- Always run `make ci-check` before committing.
- Commit messages follow conventional commits: `type(scope): description`
  - Types: `feat`, `fix`, `refactor`, `test`, `docs`, `chore`, `perf`
  - Scope is the crate or module affected, e.g. `feat(eval): add OFFSET support`

## Conventions

- MSRV: Rust 1.88.0
- All crates use `#![deny(rust_2018_idioms)]` and `#![deny(clippy::all)]`.
- The logical plan is a DAG: nodes are `OpId`, edges are flows `(src, dst, branch)`.
- `EvaluationMode::Permissive` vs `Strict` controls runtime error handling (coerce-to-MISSING vs error).
- Snapshot tests use `insta` (run `cargo insta review` to update snapshots).
- The conformance test suite lives in a git submodule at `partiql-conformance-tests/partiql-tests/`. Initialize with `git submodule update --init --recursive`.
