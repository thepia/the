# Changelog

This file is what each release's description is written from, so write entries for the people who use
`the`: what they can now do, or what behaves differently.

Every pull request bumps the version and adds its section, newest first. A release is described by the
newest section's opening summary and every entry since the previous release. Group entries under `Added`,
`Changed`, `Removed`, `Fixed`, `Security` or `Internal` (nothing a user would notice, left out of the
release). `Added`, `Changed` and `Removed` need at least a minor bump. `just changelog` checks this.

Releases up to 0.6.0 are described on [GitHub](https://github.com/thepia/the/releases).

## [0.9.2]

### Internal

- The `use` subject registry now lives in thepiad as ONE registry, and subjects run there (SPEC-0007
  SUBJ1/SUBJ6, SPEC-0009 CAP13/RES6). thepiad seeds `with_builtins()` and applies a host bin's
  `extend_subjects` (`run_with_defaults_extend`), so `the` contributes the public built-ins and a private
  consumer (the cli's `thepiad`) registers its own subjects (identity / icloud / mesh) into that same one
  registry, not a second one in client code. Each subject is an in-process capability on the router;
  `probe`, `activate` and `deactivate` are invoked over the actor protocol, and a subject's outcome or
  error diagnostic crosses the wire (diagnostics are now serializable). `the use` / `doctor` route a
  subject's lifecycle to thepiad and degrade honestly when the hub is down, instead of running it in the
  client.

## [0.9.1]

### Internal

- The `use` subject registry moves toward thepiad. `the-use`'s daemon calls are inverted behind a `Hub`
  port so the crate compiles into both the binary and thepiad with no control-socket transport dependency
  (ports and adapters), and thepiad now owns the registry and serves the subject catalog over a
  `subjects` control-socket op (SPEC-0007 SUBJ6/SUBJ7/SUBJ8). No change to `the use` behaviour yet.
- Tests run under cargo-nextest: faster, and a test past the slow-timeout is flagged (`SLOW`) for
  investigation. `skills_matrix` is isolated from the real `~/.agents` so it is deterministic and no
  longer takes ~46s.

## [0.9.0]

Sync skills and agents with a shared source repo (`~/.agents`): see what each assistant shares, pull
stray content back in, grant assistants access to it, and check what they actually load.

### Added

- `the skills` shows, per skill, whether it is `managed` (shared from the source repo), `local`, or
  `foreign` (linked from elsewhere); `the skills show` reports it per location. With no source repo
  configured, the output is unchanged.
- `the agents lint` reports stranded (assistant-only) and foreign agent definitions when a source repo is
  configured, each with the command that resolves it.
- `the agents induct <name>` promotes a stranded definition into the source repo and links it back
  (dry-run by default; `--apply` to perform it).
- `the skills audit` cross-checks what an assistant actually loads, via its own CLI, against the source
  and reports the difference. Gemini is supported (`gemini skills list`); Claude Code exposes no skills
  list today, so it is reported as unavailable. (Agent definitions are not CLI-auditable on any
  assistant, so the audit is skills-only.)
- `the use claude` and `the use gemini` grant the assistant read access to the shared source repo, so the
  skills and agents linked from it are readable; `the use -claude` / `-gemini` revoke it.
- `the agents` now prints a second table of the known assistants and their install state (config dir
  present, how many definitions were found, and whether its loaded set can be audited).

### Internal

- The source-repo model (resolution, managed/local/foreign classification, induction) lives in the
  `the-skills` `sync` module, shared by `the-agents` and `the-use`. The source defaults to `~/.agents`,
  overridable by `$THEPIA_AGENTS_SOURCE` or the `agents.source` user-config key.

## [0.8.1]

The Nix install commands point at the right repository.

### Fixed

- `nix run` and `nix profile install`, as shown in the READMEs and by the npm wrapper, used
  `github:Thepia/thepia`, which does not exist. They now use `github:Thepia/the`.

### Internal

- `just the` and `just thepiad` run from source.
- The pre-commit hook skips tests that already passed on the staged code.
- The hooks scan for secrets, check doc links, commit messages, the version and the changelog.

## [0.8.0]

`the use` now registers Thepia on your machine, providers can declare their own typed commands, and the
daemon restarts more reliably.

### Added

- `the use` and `the use +subject` register the app on the machine: the config in the OS location with
  `~/.thepia/config.toml` linking to it, `thepia`, `the`, `th` and `thepiad` in `~/.thepia/bin`, that
  folder on `PATH`, and a systemd user service on Linux.
- A host can build on `use` with its own subjects, registration, flags, aliases and release track.

### Changed

- Bare `the use` repairs the subjects you have enabled and adds no feature.
- `the use vscode` is the same as `the use +vscode`.
- Disabling `vscode` leaves `thepiad` running.
- Large messages pass through `thepiad` about 1.5 to 2 times as fast on macOS.

### Fixed

- A slow or stalled stream caller no longer stalls the router.
- A prompt that cannot be delivered is cancelled at the provider.
- Command arguments are read at the level that declares them.
- I/O errors from a provider are no longer reported as a missing daemon.
- A restarted `thepiad` adopts a sibling daemon that is already running.
- Requests that overlap no longer make `thepiad` drop the provider or time out.

### Internal

- Release descriptions come from this file, and a check requires a section for each version.
- The license files are at the repository root, where GitHub and scanners find them.

## [0.7.0]

Not published on its own.

### Added

- A provider can declare a nested command grammar, which `the` presents as typed subcommands.
- `thepiad` starts the daemons listed in its `daemons` config key and relaunches them if they crash.
- `the doctor` shows one table of checks, including those of registered daemons.
- Config keys can be typed and validated, including string lists.
- The VS Code extension restarts the language server when `the` is installed or updated.

### Changed

- The `the-output` crate is renamed to `command`.

### Fixed

- `the skills lint --fix` repairs every broken frontmatter line, not one per run.
- It rewrites angle brackets in a description where the meaning is clear.
