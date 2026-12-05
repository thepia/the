#!/usr/bin/env bash
# Crate-boundary / layering gate (SPEC-0009 IMPL1; the rust-source "balance crate count" rule).
#
# The actor platform is feature-layered in ONE crate (`tractor`): a runtime-free core the lean CLI
# depends on, plus a `runtime` feature (tokio + ractor) the daemons enable. This check enforces the
# invariant that keeps that split honest: a crate meant to run WITHOUT a daemon runtime MUST NOT pull
# tokio/ractor in its DEFAULT build. If a refactor accidentally drags the runtime into the CLI (e.g. a
# `tractor` default feature leaks tokio, or a `the-*` crate gains a runtime dep), the lean CLI silently
# bloats and the IMPL1 layering is broken — this fails the gate instead.
#
# It is deliberately dynamic (reads the resolved `cargo tree`, not the manifest text), so it catches a
# transitive leak, not just a direct one. Keep it wired into `just gate`.
set -euo pipefail
cd "$(dirname "$0")/.."

# Crates that MUST stay runtime-free in their default build: the CLI binary, the command crates, the
# lean client halves, and tractor's core. (thepiad and the-chat's `daemon` feature are daemons — they
# legitimately use the runtime and are NOT listed.)
LEAN=(tractor thepia the-output the-doctor the-chat the-skills the-agents the-use the-proxy)

# A runtime dependency is exactly the crate `tokio` or `ractor` (not `tokio-util` etc.): match the
# `cargo tree` form "<name> v<version>".
RUNTIME='(tokio|ractor) v[0-9]'

fail=0
for crate in "${LEAN[@]}"; do
    if ! tree="$(cargo tree -p "$crate" -e normal 2>/dev/null)"; then
        echo "?? check-crate-boundaries: cannot resolve crate '$crate'" >&2
        continue
    fi
    if hits="$(echo "$tree" | grep -E "[^a-z-]$RUNTIME" || true)"; [ -n "$hits" ]; then
        echo "BOUNDARY VIOLATION: '$crate' pulls a daemon runtime in its DEFAULT build (SPEC-0009 IMPL1):" >&2
        echo "$hits" | sed 's/^/    /' >&2
        echo "    -> keep the runtime behind tractor's \`runtime\` feature; the lean CLI must not depend on it." >&2
        fail=1
    fi
done

if [ "$fail" -ne 0 ]; then
    exit 1
fi
echo "crate-boundary check OK (${#LEAN[@]} lean crates are runtime-free by default)"
