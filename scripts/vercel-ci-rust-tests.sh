#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

mkdir -p target
archive=target/ci-tests.tar
build=$(mktemp -d "$PWD/target/ci-tests.XXXXXXXX")
trap 'rm -rf "$build"' EXIT

run_test() {
  cargo test --locked -Zchecksum-freshness --target-dir "$build" -p "$@"
}

if [[ $1 == compile ]]; then
  # Match each consumer's feature resolution, sharing common dependencies.
  run_test turborepo-engine --no-run
  run_test turborepo-query --no-run
  # Cargo checks dependency mtimes even with checksum freshness enabled.
  # Keep the timestamps together and omit build-only Ghostty scratch files.
  tar -cf "$archive" -C "$build" --exclude=incremental --exclude=.cargo-lock \
    --exclude=ghostty-src --exclude=zig-cache debug
else
  tar -xf "$archive" -C "$build"
  run_test "$@"
fi
