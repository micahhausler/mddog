#!/bin/sh
# The other checks only see the repo, not the crate that crates.io will serve.
set -eu
max=1089000
target=${CARGO_TARGET_DIR:-$PWD/target}
name=mddog-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# Worktrees can share a target folder, and another one would replace the crate there.
CARGO_TARGET_DIR=$work cargo package --quiet --locked --allow-dirty --no-verify
size=$(($(wc -c < "$work/package/$name.crate")))
if [ "$size" -gt "$max" ]; then
  echo "package-check: the crate is $size bytes, the limit is $max. If the growth is meant, raise max in package-check.sh" >&2
  exit 1
fi

tar xzf "$work/package/$name.crate" -C "$work"
cd "$work/$name"

# A Mac doesn't compile the Linux-only code, so look for the files it embeds by name.
missing=$(grep -rnoE 'include_(str|bytes)!\("[^"]+"' src | while IFS=: read -r file line text; do
  path=${text#*\"}
  [ -f "$(dirname "$file")/${path%\"}" ] || echo "  $file:$line: ${path%\"}"
done)
if [ -n "$missing" ]; then
  printf 'package-check: add these files to include in Cargo.toml:\n%s\n' "$missing" >&2
  exit 1
fi
CARGO_TARGET_DIR=$target cargo test --quiet --locked
