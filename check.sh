#!/bin/sh
set -e
node rules.mjs
tests/install.sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
TMPDIR=$(mktemp -d)
export TMPDIR
trap 'rm -rf "$TMPDIR"' EXIT
./package-check.sh
# The slowest tests mostly wait, so CI's 3 or 4 cores can run 8 at once.
cores=$(getconf _NPROCESSORS_ONLN)
export RUST_TEST_THREADS=$((cores > 8 ? cores : 8))
# package-check.sh ran the unit tests, on the crate as published.
cargo test --locked --test '*'
left=$(find "$TMPDIR" -maxdepth 1 -name '*mddog*' ! -name mddog-test-cache)
if [ -n "$left" ]; then
  printf 'check: the tests left these behind:\n%s\n' "$left" >&2
  exit 1
fi
plugins/claude-code/check.sh
