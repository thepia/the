# Changelog

This file is what each release's description is written from, so write entries for the people who use
`the`: what they can now do, or what behaves differently.

Every pull request bumps the version and adds its section, newest first. A release is described by the
newest section's opening summary and every entry since the previous release. Group entries under `Added`,
`Changed`, `Removed`, `Fixed`, `Security` or `Internal` (nothing a user would notice, left out of the
release). `Added`, `Changed` and `Removed` need at least a minor bump. `just changelog` checks this.

Releases up to 0.6.0 are described on [GitHub](https://github.com/thepia/the/releases).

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
