#!/usr/bin/env bash
# Builds the pinned DuckPGQ extension, with its DuckDB submodule, as a release build.
#
#   build_duckpgq.sh <engines-dir>
#
# The extension lands in <engines-dir>/duckpgq/build/release/extension/duckpgq/. It is built
# with the version string v2.0.1, so the duckdb Python package 2.0.1, which is built from the
# same commit, can load it. Needs git, a C++ compiler, cmake and ninja.
set -euo pipefail

DUCKPGQ_COMMIT=90a4426f3883d44e68b1c319866b351fc9f344c9
DUCKDB_COMMIT=8d78114e90a53823803660bf821f6073ac87da8c
DUCKDB_VERSION=v2.0.1

engines=${1:?usage: build_duckpgq.sh <engines-dir>}
mkdir -p "$engines"
cd "$engines"
if [ ! -d duckpgq ]; then
  git clone https://github.com/cwida/duckpgq-extension.git duckpgq
fi
cd duckpgq
git fetch -q origin
git checkout -q "$DUCKPGQ_COMMIT"
# The submodules use SSH URLs; HTTPS needs no key.
git config submodule.duckdb.url https://github.com/duckdb/duckdb.git
git config submodule.extension-ci-tools.url https://github.com/duckdb/extension-ci-tools.git
git submodule update --init --recursive

actual=$(git -C duckdb rev-parse HEAD)
if [ "$actual" != "$DUCKDB_COMMIT" ]; then
  echo "the duckdb submodule is at $actual, not $DUCKDB_COMMIT" >&2
  exit 1
fi

OVERRIDE_GIT_DESCRIBE=$DUCKDB_VERSION GEN=ninja make release
ls -l build/release/extension/duckpgq/duckpgq.duckdb_extension
