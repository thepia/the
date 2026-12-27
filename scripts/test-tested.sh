#!/usr/bin/env bash
# The cases of tested.sh, in a scratch repository. A wrong "skip" is the failure that matters.
set -euo pipefail
tested="$(cd "$(dirname "$0")" && pwd)/tested.sh"
unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE
dir="$(mktemp -d)"
trap 'rm -rf "$dir"' EXIT
mkdir "$dir/bin" "$dir/repo"
printf '#!/bin/sh\necho "rustc ${FAKE_RUSTC:-1}"\n' >"$dir/bin/rustc"
chmod +x "$dir/bin/rustc"
PATH="$dir/bin:$PATH"
cd "$dir/repo"
git init -q
echo 'target/' >.gitignore
echo a >lib.rs
git add -A
git -c user.name=t -c user.email=t@example.invalid -c commit.gpgsign=false commit -qm init

failed=0
expect() { # skip|run KIND WHAT
  local got=run
  bash "$tested" seen "$2" && got=skip
  if [ "$got" != "$1" ]; then
    echo "FAIL: $3: expected $1, got $got" >&2
    failed=1
  fi
}

echo b >lib.rs
echo new >new.rs
expect run tests "nothing recorded yet"
bash "$tested" run tests -- true
git add lib.rs
expect run tests "only part of the tested state staged"
git add -A
expect skip tests "the tested state staged"
expect run clippy "another kind of check"
mkdir target
echo x >target/out
expect skip tests "only ignored output changed"
echo c >lib.rs
git add -A
expect run tests "edited after the run"
echo b >lib.rs
git add -A
expect skip tests "edit undone"
FAKE_RUSTC=2 expect run tests "another compiler version"

echo d >lib.rs
git add -A
bash "$tested" run tests -- false && { echo "FAIL: a failing command reported success" >&2; failed=1; }
expect run tests "the command failed"
bash "$tested" run tests -- sh -c 'echo e >lib.rs' 2>/dev/null
git add -A
expect run tests "the command changed the files"
git reset -q HEAD
bash "$tested" run tests -- true
git add -A
expect skip tests "recorded with nothing staged, staged afterwards"

[ "$failed" = 0 ] && echo "tested.sh: all cases pass"
exit "$failed"
