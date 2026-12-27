#!/usr/bin/env bash
# Fails unless .github/CODEOWNERS gives every file an owner: a `*` rule, and an owner on each rule.
set -euo pipefail
file="${1:-.github/CODEOWNERS}"

[ -f "$file" ] || { echo "codeowners: $file is missing" >&2; exit 1; }
awk '
  /^[[:space:]]*(#|$)/ { next }
  NF < 2 || $2 !~ /@/ { printf "codeowners: line %d has no owner: %s\n", NR, $0; bad = 1 }
  $1 == "*" { all = 1 }
  END {
    if (!all) { print "codeowners: no `*` rule, so some files have no owner"; bad = 1 }
    exit bad
  }
' "$file" >&2
echo "codeowners: OK"
