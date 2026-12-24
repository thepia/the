#!/usr/bin/env bash
# Tests check-version-bump.sh against throwaway repositories with their own origin.
set -euo pipefail

script="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/check-version-bump.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.invalid
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.invalid
failed=0
n=0

# check <name> <pass|fail> <base version> <branch version> [tag on origin only, or `offline`]...
check() {
  local name="$1" want="$2" base="$3" new="$4" got=pass dir
  shift 4
  n=$((n + 1))
  dir="$tmp/$n"
  git init -q "$dir/origin"
  printf 'version = "%s"\n' "$base" >"$dir/origin/Cargo.toml"
  git -C "$dir/origin" add Cargo.toml
  git -C "$dir/origin" commit -qm base
  git clone -q "$dir/origin" "$dir/repo"
  cd "$dir/repo"
  # Tagged after the clone, so only origin has the tag.
  for tag in "$@"; do
    if [ "$tag" = offline ]; then
      git remote set-url origin "$dir/missing"
    else
      git -C "$dir/origin" tag "$tag"
    fi
  done
  printf 'version = "%s"\n' "$new" >Cargo.toml
  bash "$script" HEAD >"$dir/out" 2>&1 || got=fail
  if [ "$got" != "$want" ]; then
    echo "FAIL: $name: wanted $want, got $got: $(cat "$dir/out")" >&2
    failed=1
  fi
}

check "higher and unreleased" pass 1.0.0 1.0.1 v1.0.0
check "higher but already released" fail 1.0.0 1.0.1 v1.0.0 v1.0.1
check "first release of the base version" pass 1.0.0 1.0.0
check "base version once released" fail 1.0.0 1.0.0 v1.0.0
check "lower than the base" fail 1.1.0 1.0.0
check "origin unreachable" fail 1.0.0 1.0.1 offline

[ "$failed" = 0 ] && echo "version-bump tests OK ($n cases)"
exit "$failed"
