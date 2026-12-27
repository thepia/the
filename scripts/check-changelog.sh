#!/usr/bin/env bash
# Checks CHANGELOG.md, and prints release notes from it.
#
#   check-changelog.sh [base-ref]           the file is well formed, its top section is the workspace
#                                           version, and the bump since base-ref is large enough for
#                                           what the new sections list (default origin/main)
#   check-changelog.sh --notes <since>      a release's description: the newest summary, then
#                                           everything listed since <since> under one heading per group.
#                                           `Internal` entries are for the file only.
set -euo pipefail

file=CHANGELOG.md

fail() {
  echo "changelog: $*" >&2
  exit 1
}

# True when version $1 is higher than version $2.
newer() {
  [ "$1" != "$2" ] && [ "$(printf '%s\n%s\n' "$1" "$2" | sort -V | tail -1)" = "$1" ]
}

# The section versions, in file order.
versions() { sed -n 's/^## \[\([0-9]*\.[0-9]*\.[0-9]*\)\]$/\1/p' "$file"; }

# The body of one version's section.
section() {
  awk -v head="## [$1]" '/^## / { on = ($0 == head); next } on' "$file"
}

[ -f "$file" ] || fail "no $file"

if [ "${1:-}" = --notes ]; then
  since="${2:?usage: check-changelog.sh --notes <since>}"
  included=""
  for v in $(versions); do
    newer "$v" "$since" && included="$included $v"
  done
  # The summary is the text above the first group, from the newest section that has one.
  summary=""
  for v in $included; do
    summary="$(section "$v" | awk '/^### / { exit } { print }' | sed '/./,$!d')"
    [ -z "$summary" ] || break
  done
  body="$(
    for group in Added Changed Removed Fixed Security; do
      entries="$(for v in $included; do
        section "$v" | awk -v head="### $group" '/^### / { on = ($0 == head); next } on && NF'
      done)"
      [ -z "$entries" ] || printf '\n## %s\n\n%s\n' "$group" "$entries"
    done
  )"
  if [ -z "$summary$body" ]; then
    echo "Maintenance release: nothing changes for users."
  else
    printf '%s\n%s\n' "$summary" "$body" | sed '/./,$!d'
  fi
  exit 0
fi

base_ref="${1:-origin/main}"
version_of() { grep -m1 '^version = "' | sed -E 's/.*"([^"]+)".*/\1/'; }
current="$(version_of <Cargo.toml)"

stray="$(grep '^## ' "$file" | grep -v '^## \[[0-9]*\.[0-9]*\.[0-9]*\]$' || true)"
[ -z "$stray" ] || fail "a section heading must read '## [X.Y.Z]': $stray"
stray="$(grep '^### ' "$file" | grep -v -E '^### (Added|Changed|Removed|Fixed|Security|Internal)$' || true)"
[ -z "$stray" ] || fail "unknown group: $stray"
empty="$(awk '
  function close_group() { if (group != "" && !items) print version " " group; group = "" }
  /^## /  { close_group(); version = $2; next }
  /^### / { close_group(); group = $2; items = 0; next }
  /^- /   { items = 1 }
  END     { close_group() }' "$file")"
[ -z "$empty" ] || fail "a group with no entries: $empty"

top="$(versions | head -1)"
[ "$top" = "$current" ] || fail "the top section is '$top', but the version is $current: add '## [$current]'"
previous=""
for v in $(versions); do
  [ -z "$previous" ] || newer "$previous" "$v" || fail "sections must be newest first: $previous then $v"
  section "$v" | grep -q '^- ' || fail "section $v has no entries"
  previous="$v"
done

base="$(git show "$base_ref:Cargo.toml" 2>/dev/null | version_of || true)"
if [ -n "$base" ] && newer "$current" "$base" && [ "${current%.*}" = "${base%.*}" ]; then
  # A patch bump: nothing since the base may add, change or remove.
  for v in $(versions); do
    newer "$v" "$base" || continue
    if section "$v" | grep -q -E '^### (Added|Changed|Removed)$'; then
      fail "$base -> $current is a patch bump, but $v adds, changes or removes: bump the minor version"
    fi
  done
fi
echo "changelog: OK ($current)"
