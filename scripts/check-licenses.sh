#!/usr/bin/env bash
# Fails unless each license named in Cargo.toml has its file at the repository root, which is where
# GitHub and OpenSSF Scorecard look for it.
set -euo pipefail
cd "${1:-$(dirname "$0")/..}"

declared="$(sed -n 's/^license = "\(.*\)"$/\1/p' Cargo.toml)"
if [ "$declared" != "MIT OR Apache-2.0" ]; then
  echo "licenses: Cargo.toml declares '$declared'; update this check and the license files" >&2
  exit 1
fi
bad=0
for file in LICENSE-MIT LICENSE-APACHE; do
  [ -s "$file" ] || { echo "licenses: $file is missing from the repository root" >&2; bad=1; }
done
[ "$bad" -eq 0 ] || exit 1
echo "licenses: OK"
