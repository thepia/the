#!/usr/bin/env bash
# Tests check-changelog.sh against throwaway repositories.
set -euo pipefail

script="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/check-changelog.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.invalid
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.invalid
failed=0

repo() {
  rm -rf "$tmp/repo"
  git init -q "$tmp/repo"
  cd "$tmp/repo"
  printf 'version = "0.1.0"\n' >Cargo.toml
  git add Cargo.toml
  git commit -qm base
}

# check <name> <pass|fail> <version> <changelog>
check() {
  local name="$1" want="$2" got=pass
  repo
  printf 'version = "%s"\n' "$3" >Cargo.toml
  printf '%b' "$4" >CHANGELOG.md
  bash "$script" HEAD >/dev/null 2>&1 || got=fail
  if [ "$got" != "$want" ]; then
    echo "FAIL $name: wanted $want, got $got"
    failed=1
  fi
}

old='## [0.1.0]\n### Added\n- start\n'
check "fix in a patch" pass 0.1.1 "## [0.1.1]\n### Fixed\n- a\n$old"
check "internal in a patch" pass 0.1.1 "## [0.1.1]\n### Internal\n- a\n$old"
check "feature in a minor" pass 0.2.0 "## [0.2.0]\n### Added\n- a\n$old"
check "feature in a patch" fail 0.1.1 "## [0.1.1]\n### Added\n- a\n$old"
check "change in a patch" fail 0.1.1 "## [0.1.1]\n### Changed\n- a\n$old"
check "no section for the version" fail 0.1.1 "$old"
check "empty section" fail 0.1.1 "## [0.1.1]\n$old"
check "empty group" fail 0.1.1 "## [0.1.1]\n### Fixed\n### Internal\n- a\n$old"
check "unknown group" fail 0.1.1 "## [0.1.1]\n### Misc\n- a\n$old"
check "unreleased heading" fail 0.1.1 "## [Unreleased]\n### Fixed\n- a\n$old"
check "wrong order" fail 0.1.1 "## [0.1.1]\n### Fixed\n- a\n## [0.2.0]\n### Fixed\n- b\n"

# notes <name> <expected> <changelog>: the description of a release following 0.1.0
notes() {
  repo
  printf '%b' "$3" >CHANGELOG.md
  local got
  got="$(bash "$script" --notes 0.1.0)"
  if [ "$got" != "$(printf '%b' "$2")" ]; then
    echo "FAIL $1: got $got"
    failed=1
  fi
}

notes "unpublished versions read as one release" \
  'Summary.\n\n## Added\n\n- b\n- a\n\n## Fixed\n\n- c' \
  '## [0.3.1]\n### Internal\n- tidy\n## [0.3.0]\n\nSummary.\n\n### Added\n- b\n### Internal\n- hidden\n## [0.2.0]\n\nOlder summary.\n\n### Fixed\n- c\n### Added\n- a\n## [0.1.0]\n### Added\n- released\n'
notes "internal only" 'Maintenance release: nothing changes for users.' \
  '## [0.2.0]\n### Internal\n- hidden\n## [0.1.0]\n### Added\n- released\n'

[ "$failed" = 0 ] && echo "changelog check: all cases pass"
exit "$failed"
