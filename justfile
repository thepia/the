# `the` dev tasks. Run `just` (or `just --list`) to see everything.
#
# Toolchain: pinned in rust-toolchain.toml. On Nix, `nix develop` provides it; elsewhere rustup reads
# the pin. Prefer these targets over hand-rolled cargo lines.

# List recipes (default).
default:
    @just --list

# Debug build.
build:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo build --workspace

# Release build.
build-release:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo build --workspace --release

# Debug build WITHOUT sccache, into an ISOLATED target dir (`target-nocache/`). Use when a
# sccache-built binary misbehaves (e.g. a bad cached object producing a broken binary): this gives a
# trustworthy binary built from fresh objects. It does NOT touch, use, wipe, or poison the shared
# sccache cache, and it does NOT mix configs into the shared `target/` (which would corrupt it). See
# .claude/rules/sccache-is-sacred.md. Example: `just build-nocache -p thepiad --bin thepiad`.
build-nocache *args="--workspace":
    #!/usr/bin/env bash
    set -euo pipefail
    export CARGO_TARGET_DIR="target-nocache" RUSTC_WRAPPER="" CARGO_INCREMENTAL=0
    echo "building WITHOUT sccache into target-nocache/ (shared sccache + target/ untouched)"
    cargo build {{args}}

# Run `the` with arguments, e.g. `just run skills list` or, with a provider daemon up
# (`just chat-start`), `just run chat ping`. Built with the dev-only `spike` feature so daemon-
# provided commands (e.g. `chat`) are present; the whole `thepia` package is built so the sibling
# `thepia` binary `the` re-execs into (ensure_process_name) carries the feature too.
run *args:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo build --quiet -p thepia --features spike
    exec target/debug/the {{args}}

# Emit the thepiad conformance report (WORK-0047) to target/daemon-conformance-report.json, behind
# the `conformance` cargo feature (a debug/dev flag). The spec repo's `just daemon-conformance`
# reconciles it against the claim manifest. Repeatable; needs no running daemon.
conformance-report:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo run --quiet --features conformance --bin thepiad -- --emit-conformance target/daemon-conformance-report.json

# Measure thepiad latency (WORK-0047): in-process actor-call overhead + control-socket ping
# round-trip (p50/p99/max), behind the `conformance` dev feature. Prints numbers; not a gate.
perf:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo run --quiet --release --features conformance --bin thepiad -- --perf

# Unit tests only (the pre-commit hook gate).
test-unit:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo test --workspace --lib --bins

# Full test suite (unit + integration).
test:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo test --workspace

# tractor's daemon-side runtime tests (the router actor + capability-actor contract, SPEC-0009 IMPL3).
# They live behind the `runtime` feature, which a default `--workspace` run does NOT enable, so they
# would otherwise never run in the gate. (The hub half is also covered end-to-end by thepiad's socket
# integration tests, which DO run under `--workspace`.)
test-runtime:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo test -p tractor --features runtime

# tractor's `sniff` feature tests (the static manifest sniffer, SPEC-0009 CAP3 identify layer). Like
# test-runtime, behind a feature a default `--workspace` run does not enable. In CI this runs on both
# the ubuntu and macOS matrix legs, proving the embed-macro + sniff on real ELF and real Mach-O.
test-sniff:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo test -p tractor --features sniff

# Lints, warnings as errors.
clippy:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo clippy --workspace --all-targets -- -D warnings

# Format the code.
fmt:
    cargo fmt --all

# Check formatting without changing files.
fmt-check:
    cargo fmt --all -- --check

# Offline doc link check (needs lychee).
links:
    lychee --offline --no-progress "*.md" "docs/**/*.md"

# Channel discipline: command crates must render through `Results`, never write output directly.
command-channels:
    ./scripts/check-command-channels.sh

# Crate-boundary / layering: the lean CLI stays runtime-free; tractor's runtime is feature-gated
# (SPEC-0009 IMPL1). Fails if a default build drags tokio/ractor into a lean crate.
crate-boundaries:
    ./scripts/check-crate-boundaries.sh

# Unused dependencies (catches a dep left dead after moving code between crates). Install once with
# `cargo install cargo-machete --locked`. False positives (macro-only deps) go in a crate's
# `[package.metadata.cargo-machete] ignored = [...]`.
unused-deps:
    cargo machete

# Feature-gated test coverage: a `#[cfg(feature)]` test module does NOT run under `cargo test
# --workspace` unless a `test-<feature>` run enables it. Fails if such a module has no `--features`
# test wired into this justfile or CI (so feature-layered tests can't silently never run).
feature-test-coverage:
    ./scripts/check-feature-test-coverage.py

# Supply-chain + dependency audit (cargo-deny: advisories, licenses, bans, sources). Config: deny.toml.
# Install once with `brew install cargo-deny` (or `cargo install --locked cargo-deny`). CI enforces the
# same check as a blocking job; this is the local parity. Advisories fetch the RustSec DB (needs network).
audit:
    cargo deny check

# Bump the workspace version (and internal path-dep pins) in lockstep: `just bump patch|minor|major`.
bump level:
    ./scripts/bump-version.sh {{level}}

# Everything CI checks on Rust: fmt-check + clippy + the static checks (channel discipline, crate
# boundaries, unused deps, feature-gated test coverage) + full tests + the runtime-feature tests.
gate: fmt-check clippy command-channels crate-boundaries unused-deps feature-test-coverage test test-runtime test-sniff

# Nix: build the package and run the flake checks (fmt, clippy, tests).
nix-check:
    nix flake check -L

# Local release dry-run: gate, audit, release binaries (`thepia`, `the`, `th`), and cargo package check.
release-dry-run: gate audit build-release
    cargo package --list -p thepia --allow-dirty
    ./target/release/thepia --version
    ./target/release/the --version
    ./target/release/th --version

# Build the host-platform npm platform package from a release build, then pack the launcher + it into
# npm/dist (local verification of the `npx thepia` channel; see ADR-0004 / docs/DEVELOP.md).
npm-pack: build-release
    node scripts/build-npm.mjs assemble
    node scripts/build-npm.mjs pack

# Pin the launcher's version + optionalDependencies to the Cargo.toml workspace version.
npm-sync:
    node scripts/build-npm.mjs sync

# Private end-to-end smoke test: publish the launcher + this platform's package to a throwaway local
# verdaccio and run `npx thepia@<pre> skills list` against it. Nothing touches npmjs.org. Needs node/npx.
npm-smoke:
    bash scripts/npm-smoke.sh

# Dev-machine npm publish of an already-built release: download the RC's Stage-1 binaries from the
# GitHub Release and publish the launcher + platform packages to npmjs.org (local `npm login` supplies
# the 2FA OTP that CI can't). e.g. `just npm-publish-release 0.1.0` or `... 0.1.0 --tag rc --dry-run`.
npm-publish-release *args:
    bash scripts/npm-publish-release.sh {{args}}

# SPIKE (WORK-0020): dev-machine Stage 2. Sign (+ notarize) the latest RC's macOS binaries into a
# universal and publish it to the GitHub Release + CDN. Reuses the cli Developer-ID identity + notary
# profile. e.g. `just finish-sign`, `just finish-sign 0.1.0 --dry-run`, `... 0.1.0 --no-notarize`.
finish-sign *args:
    bash scripts/finish-sign.sh {{args}}

# PyPI dry-run (WORK-0032): build the binary wheel via maturin (bin bindings) and validate it, no upload.
# Proves the `pip install thepia` / `uvx thepia` / `uv tool install thepia` channel. The REAL publish is
# the release workflow via PyPI Trusted Publishing (OIDC, no token). Needs uv (uvx maturin / uvx twine).
pypi-dry-run:
    uvx maturin build --bindings bin -o dist
    uvx twine check dist/*.whl
    uvx --from dist/thepia-*.whl thepia --version

# WORK-0070 / SPEC-0009 CAP3/VERB6: build the daemon-provided-command artifacts — thepiad (the hub
# `register`/`invoke`/`commands` edges are a real, always-on capability now), the `chatd` reference
# provider (dev `daemon` feature), and a `the` with the `chat` example command compiled in (dev `spike`
# feature). thepiad ships the hub; the `chat` command + provider stay dev-only examples.
spike:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo build -p thepiad --bin thepiad
    cargo build -p chatd --features daemon --bin chatd
    # All bins of `thepia`: `the` re-execs into its sibling `thepia`, so both must carry the feature.
    cargo build -p thepia --features spike

# SPIKE: run the full three-process loop (hub + provider + `the chat`) on an isolated socket, proving
# a daemon-provided command end to end, then stop both daemons gracefully. See scripts/spike-chat-demo.sh.
spike-demo:
    bash scripts/spike-chat-demo.sh

# SPIKE: start the hub (thepiad) + the chat provider (chatd) as background daemons on the DEFAULT
# socket, so you can iterate with `just run chat <msg>`. Idempotent; builds the spike artifacts first.
# thepiad starts via its graceful lifecycle (`the doctor daemon start`); chatd is tracked by a pidfile.
chat-start: spike
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    # Restart thepiad so you always test the freshly-built binary (the dev loop; `the` has no
    # ensure-fresh yet, so a bare `start` would keep a stale resident daemon — ADR-0008).
    target/debug/the doctor daemon restart
    # Restart chatd too: kill any stale one, then start fresh, detached (survives this shell).
    if [ -f target/chatd.pid ]; then
        kill -TERM "$(cat target/chatd.pid)" 2>/dev/null || true
        rm -f target/chatd.pid
    fi
    nohup target/debug/chatd >target/chatd.log 2>&1 &
    echo $! > target/chatd.pid
    disown
    echo "started chatd (pid $(cat target/chatd.pid)); log: target/chatd.log" >&2

# SPIKE: stop the chat provider + the hub, gracefully (SIGTERM, never -9; daemon-lifecycle rule).
chat-stop:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    if [ -f target/chatd.pid ]; then
        kill -TERM "$(cat target/chatd.pid)" 2>/dev/null || true
        rm -f target/chatd.pid
        echo "stopped chatd" >&2
    fi
    if [ -x target/debug/the ]; then
        target/debug/the doctor daemon stop || true
    fi

# Use the repo's git hooks (.githooks/).
install-hooks:
    git config core.hooksPath .githooks

# Measure test coverage (cargo-llvm-cov; needs `rustup component add llvm-tools-preview`
# and `cargo install cargo-llvm-cov`). Per-file line/region/function coverage.
coverage:
    cargo llvm-cov --summary-only
