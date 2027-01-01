# Developing & contributing to `thepia` (`the`)

How to build, test, and contribute to `the`. Contributions are welcome — **bugfixes, typos, and
clarifications to user-facing docs** are especially appreciated. For anything larger, open an issue to
discuss first.

## Setup

[`rust-toolchain.toml`](../rust-toolchain.toml) pins the Rust compiler. Run `nix develop` (or use
`rustup`) to enter the pinned environment with `just` and `lychee`.

## Build, test, lint (`just`)

Run `just` (or `just --list`) for all tasks in [`justfile`](../justfile):

| Command | Description |
|---|---|
| `just test-unit` | Fast unit tests (`--lib --bins`), also run by the `.githooks/pre-commit` hook |
| `just test` | Full unit + integration test suite |
| `just clippy` | Clippy across workspace and all targets with `-D warnings` |
| `just fmt` / `just fmt-check` | Format or verify formatting with `rustfmt` |
| `just links` | Offline markdown link check via `lychee` |
| `just gate` | Everything CI checks on Rust: `fmt-check` + `clippy` + `test` |
| `just perf` | `thepiad` latency, and messages and MB per second routed through it (optimised build) |
| `just nix-check` | Build the Nix package and run flake checks |
| `just install-hooks` | Point `git config core.hooksPath` to `.githooks` |

## Build cache (sccache)

`the`'s debug and release builds (macOS and Linux, local and CI) run through
[sccache](https://github.com/mozilla/sccache) sharing the same Bunny S3 bucket as `cli`
(`thepia-cli-build`); sccache keys are content-hashed, so the repos coexist. Locally the `just`
build/test recipes and the pre-commit hook source [`scripts/sccache-env.sh`](../scripts/sccache-env.sh),
which reads the `SCCACHE_BUNNY_SECRET` from the macOS Keychain
(`com.thepia.SCCACHE_BUNNY_SECRET`) or env; with no secret it falls back to sccache's local disk cache,
and with no sccache installed it is a no-op (uncached). CI installs `mozilla-actions/sccache-action` and
points at the same bucket when the `SCCACHE_BUNNY_SECRET` secret is present. This is the platform-wide
policy (see the spec repo's Rust-build-cache policy). `cargo install` / Nix builds by external users are
unaffected (they do not use the `just` recipes). Store the secret once per Mac:
`security add-generic-password -U -s com.thepia.SCCACHE_BUNNY_SECRET -a thepia-cli-build -w '<secret>'`.

## Binaries

The release package `thepia` ships three command names from one compiled binary: **`the`** (primary),
**`thepia`** (full name), and **`th`** (shorthand). [`src/lib.rs`](../crates/the/src/lib.rs) holds the
implementation and exports `run()`; `main.rs`, `bin/the.rs`, and `bin/th.rs` are 3-line entrypoints.
Invoking `the`/`th` re-execs as `thepia`, so `ps`/Activity Monitor show the process as `thepia`.

## npm / PyPI distribution (definition here, published by `cli`)

The `thepia` npm launcher (`npx thepia …`) and the PyPI wheels (`pip install thepia`) wrap the prebuilt
binaries (no CDN, no postinstall download; per **ADR-0004** they ship over the registry channel, so they
install behind registry-proxying corporate firewalls). `the` keeps the **package definitions** for
transparency but does **not** publish them — the `cli` repo is the publisher (it consumes these at a pinned
`the` revision, injects its own version + binaries, and runs the credentialed push). `the` itself ships via
Homebrew / Nix / cdn.thepia.com + the GitHub Release.

The definitions live under [`packaging/`](../packaging/) (see [packaging/README.md](../packaging/README.md)):

- `packaging/npm/thepia/` — the launcher package: no binary, just `bin/the.js` (a Node shim) and a
  `package.json` whose `bin` maps `thepia`/`the`/`th` to the shim and whose `optionalDependencies` list the
  per-platform packages. At install npm pulls **only** the platform package whose `os`/`cpu` match
  (optional-dep gating); the shim resolves the binary via `require.resolve` and execs it. Unsupported
  platforms print a `cargo` / Nix install message.
- `packaging/build-npm.mjs` — the single source of truth for the target set; parameterized by `--from` so a
  consumer points it at its own built-binary layout. Pins every version to the `Cargo.toml` workspace version.
- `packaging/pyproject.toml` — the PyPI package identity (name, version-from-crate, license, classifiers,
  console scripts). Its maturin block is a reference build that recompiles; `cli` reads the identity and
  hand-assembles the wheel around already-built binaries instead.

There are no `just npm-*` / `just pypi-*` targets here and no publish step in CI: publishing is cli's.

## Codebase layout

```text
crates/the/
├── Cargo.toml          # Package `thepia`, bins `thepia`, `the`, `th`
├── src/
│   ├── lib.rs          # Entrypoint `run()`, process-name handoff, top-level dispatch
│   ├── main.rs         # `thepia` binary entrypoint
│   ├── bin/
│   │   ├── the.rs      # `the` binary entrypoint
│   │   └── th.rs       # `th` binary entrypoint
│   ├── cli.rs          # Clap CLI surface (`Cli`, `Command`, subcommand args)
│   ├── diag.rs         # `Diagnostic`, `Level`, semantic `Exit` codes
│   ├── output.rs       # `Format` (`Human` | `Json`) and pipe-safe stdout writer
│   ├── style.rs        # TTY & color detection (`Term`) and `anstyle` palette
│   ├── table.rs        # `Report`, `Table`, `Record`, `Cell`, human & JSON renderers
│   └── skills/         # `the skills` subcommand implementation
│       ├── cmd.rs      # `list`, `show`, `dirs` report builders
│       ├── locate.rs   # Per-agent directory search plans (Claude, OpenCode, Goose)
│       ├── scan.rs     # Filesystem traversal, depth rules, symlink tracking
│       ├── parse.rs    # SKILL.md YAML frontmatter parser & Agent Skills format linter
│       ├── resolve.rs  # Per-agent precedence, shadowing, and conflict resolution
│       └── installed.rs# Detection of installed agent CLIs
└── tests/
    └── skills_cli.rs   # End-to-end integration tests in an isolated HOME & git sandbox
```

## Making a change

### Adding a subcommand
1. Define the subcommand variant and arguments in [`src/cli.rs`](../crates/the/src/cli.rs) under
   `enum Command`.
2. Create a module `src/<subcommand>/` that builds a [`table::Report`](../crates/command/src/table.rs) and
   emits any [`Diagnostic`](../crates/command/src/diag.rs)s via `diag.emit(format)`.
3. Wire the variant in [`src/lib.rs`](../crates/the/src/lib.rs).
4. Add hermetic integration tests in `crates/the/tests/` covering both human and `--format json` output,
   diagnostics on `stderr`, and exit codes.

## Conventions

`the` follows strict output discipline: `stdout` carries only the result, `stderr` carries diagnostics,
one global `--format human|json` governs both, and errors are rustc-style (what / why / fix) with stable
kebab codes and semantic exit codes. Commands build a declarative
[`Report`](../crates/command/src/table.rs) rather than printing directly, so formatting stays uniform. Keep
new commands consistent with the existing ones.

## CI gates

- **PR CI** ([ci.yml](../.github/workflows/ci.yml)): `fmt` + `clippy` + `test` (ubuntu + macOS), Nix
  flake check, doc links, and a **version-bump** check.
- **Version bump every PR** ([scripts/check-version-bump.sh](../scripts/check-version-bump.sh)): the
  `[workspace.package]` version must be strictly higher than `main` once a version has been released
  (the first, untagged release is allowed). Enforced authoritatively in PR CI and, for fast local
  feedback, by the `.githooks/pre-push` hook. Bump at least a patch before merging.
- **A changelog section for every version** ([CHANGELOG.md](../CHANGELOG.md)): it is what the release is
  described with, so write it for users. `just changelog` checks it, locally and in CI.
- **Release dry-run on every PR** ([release.yml](../.github/workflows/release.yml)): PRs run the whole
  release pipeline as a forced dry-run (cross-build all 4 targets, binary smoke tests, Nix build), so a
  clean release is proven before merge. The publish/tag/CDN steps stay gated on `dry_run == 'false'`, so a
  PR never publishes. Note: a dry-run does not authenticate, so it cannot verify publish credentials or signing.
  To dry-run manually on a branch: dispatch **Release** with `dry_run=true` (the default).

## Contributing

Open a PR against `main`. Run `just gate` before pushing and follow the existing commit style. Good
first contributions: **bugfixes, typos, and clarifications to user-facing documentation**.
