#!/usr/bin/env bash
# The cases of the commit-msg hook.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
hook="$here/../.githooks/commit-msg"
[ -f "$hook" ] || hook="$here/commit-msg"
msg="$(mktemp)"
trap 'rm -f "$msg"' EXIT

failed=0
expect() { # ok|refused MESSAGE
  local got=ok
  printf '%b\n' "$2" >"$msg"
  bash "$hook" "$msg" >/dev/null 2>&1 || got=refused
  if [ "$got" != "$1" ]; then
    echo "FAIL: expected $1: $2" >&2
    failed=1
  fi
}

expect ok 'feat: add a thing'
expect ok 'fix(use)!: change a thing\n\nBody text.'
expect ok '# comment first\nchore: after a comment'
expect ok 'Merge branch main into topic'
expect ok 'fixup! feat: add a thing'
expect ok 'docs: x\n# ------------------------ >8 ------------------------\nCo-Authored-By: only in the diff below the scissors'
expect refused 'added a thing'
expect refused 'feature: unknown type'
expect refused 'fix:no space'
expect refused ''
expect refused 'fix: x\n\nCo-Authored-By: Someone <a@b.c>'
expect refused 'fix: x\n\n🤖 Generated with [Tool](https://example.invalid)'

[ "$failed" = 0 ] && echo "commit-msg: all cases pass"
exit "$failed"
