#!/usr/bin/env bash
# Remember which checks passed on which code, so a hook need not repeat them.
#
#   tested.sh seen KIND            exit 0 if KIND passed on exactly what is staged
#   tested.sh fingerprint          print the fingerprint of the working tree
#   tested.sh record KIND BEFORE   remember KIND, if the tree still has fingerprint BEFORE
#   tested.sh run KIND -- CMD...   run CMD; remember KIND if it passes
#
# A fingerprint is the git tree plus the compiler version. It covers every file git tracks or would
# track, and nothing else: ignored files, environment variables and the home directory are not seen.
# Passes are kept in .git/tested, per worktree. When anything here fails, the check runs.
set -euo pipefail

toolchain() { rustc -V 2>/dev/null || echo no-rustc; }
store() { git rev-parse --git-path tested; }

# The tree a commit of everything now in the working tree would have. Uses a copy of the index.
worktree_tree() {
  local tmp tree
  tmp="$(mktemp -d)"
  cp "$(git rev-parse --git-path index)" "$tmp/index" 2>/dev/null || true
  GIT_INDEX_FILE="$tmp/index" git add -A >/dev/null 2>&1 &&
    tree="$(GIT_INDEX_FILE="$tmp/index" git write-tree 2>/dev/null)"
  rm -rf "$tmp"
  [ -n "${tree:-}" ] && echo "$tree $(toolchain)"
}

record() {
  local kind="$1" before="$2" file now
  now="$(worktree_tree)" || return 0
  if [ -z "$before" ] || [ "$now" != "$before" ]; then
    echo "tested: $kind not recorded, files changed during the run" >&2
    return 0
  fi
  file="$(store)"
  # grep finds nothing on the first record, which is not a failure.
  { { grep -vxF "$kind $now" "$file" 2>/dev/null || true; } | tail -n 49; echo "$kind $now"; } >"$file.new"
  mv "$file.new" "$file"
}

case "${1:-}" in
  seen)
    tree="$(git write-tree 2>/dev/null)" || exit 1
    grep -qxF "$2 $tree $(toolchain)" "$(store)" 2>/dev/null
    ;;
  fingerprint) worktree_tree || true ;;
  record) record "$2" "$3" ;;
  run)
    kind="$2"
    shift 2
    [ "${1:-}" = -- ] && shift
    before="$(worktree_tree || true)"
    "$@"
    record "$kind" "$before"
    ;;
  *)
    sed -n '2,12p' "$0" >&2
    exit 2
    ;;
esac
