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

# `just the ...` is `the ...` from current source, run in your directory. `thepia` and `th` are the
# same program.
alias the := run
alias thepia := run
alias th := run

# The whole `thepia` package is built so the sibling `thepia` binary `the` re-execs into
# (ensure_process_name) is current too. The `dev` feature makes `--version` report a `-dev` suffix.
# Build `the` and run it here, e.g. `just the skills list`.
[no-cd]
[positional-arguments]
run *args:
    #!/usr/bin/env bash
    set -euo pipefail
    caller="$PWD"
    cd "{{justfile_directory()}}"
    . scripts/sccache-env.sh
    cargo build --quiet -p thepia --features dev
    root="$PWD"
    cd "$caller"
    exec "$root/target/debug/the" "$@"

# Run a dev-channel `thepiad` in the foreground, on the dev track (`thepiad-dev.sock`).
[no-cd]
[positional-arguments]
thepiad *args:
    #!/usr/bin/env bash
    set -euo pipefail
    caller="$PWD"
    cd "{{justfile_directory()}}"
    . scripts/sccache-env.sh
    cargo build --quiet -p thepiad --features dev --bin thepiad
    root="$PWD"
    cd "$caller"
    exec "$root/target/debug/thepiad" "$@"

# Codebase KPIs (lines, types, tests, public surface, domain counts). Deterministic, via uv.
stats:
    @uv run scripts/stats.py


# Emit the thepiad conformance report (WORK-0047) to target/daemon-conformance-report.json, behind
# the `conformance` cargo feature (a debug/dev flag). The spec repo's `just daemon-conformance`
# reconciles it against the claim manifest. Repeatable; needs no running daemon.
conformance-report:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo run --quiet --features conformance --bin thepiad -- --emit-conformance target/daemon-conformance-report.json

# Measure thepiad latency (WORK-0047): in-process actor-call overhead + control-socket ping
# round-trip (p50/p99/max), behind the `conformance` dev feature. Then the throughput (msg/s) of requests
# routed through the hub to a provider (and MB/s for large payloads). Prints numbers; not a gate.
perf:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo run --quiet --release --features conformance --bin thepiad -- --perf
    cargo test --release -p thepiad --test throughput -- --nocapture

# Unit tests only (the pre-commit hook gate).
test-unit:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    bash scripts/tested.sh run tests -- sh -c 'cargo test --workspace --all-targets --no-run --quiet && cargo test --workspace --lib --bins'

# Full test suite (unit + integration).
test:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    bash scripts/tested.sh run tests -- cargo test --workspace

# End-to-end provider test (opt-in; `#[ignore]`d out of the default gate). Builds `chatd` WITH its
# `daemon` feature so its embedded manifest is present, then runs the one `cli_provider` e2e that spawns
# a real hub + provider and asserts the `the use` catalog and `the <cmd>` surfacing agree. Heavy and
# environment-sensitive (a stripped/feature-less chatd has no manifest), so it is not in `just test`.
test-provider: build-chatd
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo test -p thepia --test cli_provider -- --ignored --nocapture
    cargo test -p thepiad --test socket -- --ignored --nocapture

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

# thepiad-client's `cli-transitional` overlay (WORK-0096), off by default.
test-cli-transitional:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo clippy -p thepiad-client --features cli-transitional --all-targets -- -D warnings
    cargo test -p thepiad-client --features cli-transitional

# Lints, warnings as errors.
clippy:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    bash scripts/tested.sh run clippy -- cargo clippy --workspace --all-targets -- -D warnings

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

# Every file has a reviewer in .github/CODEOWNERS.
codeowners:
    ./scripts/check-codeowners.sh

# The license files are at the repository root.
licenses:
    ./scripts/check-licenses.sh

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
gate: fmt-check clippy command-channels crate-boundaries codeowners licenses unused-deps feature-test-coverage test test-runtime test-sniff test-cli-transitional test-vscode test-version-bump test-hooks changelog

# The version check's own cases: released, lower, and unreachable origin.
test-version-bump:
    bash scripts/test-version-bump.sh

# The hooks' own cases: the commit message check, and the fingerprint that skips what already passed.
test-hooks:
    bash scripts/test-commit-msg.sh
    bash scripts/test-tested.sh

# CHANGELOG.md has a section for this version, and the bump is large enough for it.
changelog:
    bash scripts/test-changelog.sh
    bash scripts/check-changelog.sh

# The VS Code extension's own tests (plain Node, no install needed; Node 22.18 or later).
test-vscode:
    cd editors/vscode && node --test test/*.test.ts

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

# WORK-0070 / SPEC-0009 CAP3/VERB6: build the reference provider-daemon artifacts — thepiad (the hub,
# whose `register`/`invoke`/`commands`/`launch` edges are a real, always-on capability) and the `chatd`
# reference provider (dev `daemon` feature). Dev-only; chatd is never shipped in a release. Exercise the
# run tier with `just run use ./target/debug/chatd`: the resident thepiad spawns chatd as a supervised
# child, which connects + registers. (Surfacing a provider's command on `the` is dynamic-grammar work,
# SPEC-0009 CAP4/CAP7, not yet built; a provider's command is NOT compiled into the shipping binary.)
chatd:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo build -p thepiad --bin thepiad
    cargo build -p chatd --features daemon --bin chatd

# Dev loop (SPEC-0009 CFG2): build a DEV-channel `the` + `thepiad` and (re)start the dev daemon on the
# dev track (`thepiad-dev.sock`). It matches a `just run` CLI (also dev channel) and leaves any
# production daemon on `thepiad.sock` untouched. Use this, then `just run <cmd>`, for the dev loop.
daemon-dev: build-chatd
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo build --quiet -p thepia --features dev
    cargo build --quiet -p thepiad --features dev
    # A dev `the` dials the dev socket; restart spawns the sibling dev thepiad there (SUP: graceful).
    target/debug/the doctor daemon restart

# Build the dev-only `chatd` demo provider (needs its `daemon` feature; never in a release build, see
# crates/chatd/Cargo.toml). Dev special-case: the dev loop (`daemon-dev`) builds it in addition so
# `the use ./target/debug/chatd` has a provider to launch; `just test-provider` and the e2e tests build
# it the same way. A plain `just build` / release build deliberately omits it.
build-chatd:
    #!/usr/bin/env bash
    set -euo pipefail
    . scripts/sccache-env.sh
    cargo build -p chatd --bin chatd --features daemon

# OpenSSF Scorecard (ossf/scorecard) on demand — the same supply-chain / security posture the hosted
# securityscorecards.dev badge reports (and .github/workflows/scorecard.yml runs in CI), run locally.
# Needs the CLI: `brew install scorecard`. The full scan is API-backed (branch protection, code review,
# signed releases, …) so it needs a token; `just openssf local` runs only the file-based checks offline.
#   just openssf          # full remote-backed scan of github.com/thepia/the (needs a token)
#   just openssf local    # offline subset (Binary-Artifacts, Token-Permissions, Pinned-Deps, Dangerous-Workflow)
openssf mode="remote":
    #!/usr/bin/env bash
    set -euo pipefail
    command -v scorecard >/dev/null || { echo "scorecard not found — install it with: brew install scorecard" >&2; exit 127; }
    if [ "{{mode}}" = "local" ]; then
        scorecard --local . --show-details
    else
        export GITHUB_AUTH_TOKEN="${GITHUB_AUTH_TOKEN:-$(gh auth token 2>/dev/null || true)}"
        [ -n "${GITHUB_AUTH_TOKEN}" ] || { echo "no token — set GITHUB_AUTH_TOKEN or run 'gh auth login' (the API-backed checks need one); or use 'just openssf local'" >&2; exit 1; }
        scorecard --repo=github.com/thepia/the --show-details
    fi

# Everything a new clone needs: the pinned toolchain and the git hooks.
setup: install-hooks
    rustup toolchain install

# Use the repo's git hooks (.githooks/).
install-hooks:
    git config core.hooksPath .githooks

# Measure test coverage (cargo-llvm-cov; needs `rustup component add llvm-tools-preview`
# and `cargo install cargo-llvm-cov`). Per-file line/region/function coverage.
coverage:
    cargo llvm-cov --summary-only
