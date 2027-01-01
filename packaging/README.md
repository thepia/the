# packaging/ — public package definitions (the recipe, not the publisher)

These are the **declarative packaging definitions** for the distributed `thepia` npm and PyPI packages.
They live here in the public `the` repo for **transparency**: anyone can read exactly what
`npm install thepia` / `pip install thepia` delivers and how it is shaped. No secrets live here.

**`the` does not publish.** There is deliberately no publish step, credential, or CI job here. The
actual publishing is done by the **`cli`** repo, which pins a `the` revision, consumes these definitions,
injects **its own version and binaries**, and runs the credentialed push (npm 2FA / PyPI OIDC). `the`
itself ships via Homebrew / Nix / cdn.thepia.com + the GitHub Release.

## Contents

| File | What it is | Who uses it |
|---|---|---|
| `npm/thepia/` | The launcher package (`thepia`, with `bin` `the`/`th`/`thepia` and platform `optionalDependencies`) | assemble logic below |
| `build-npm.mjs` | Single-source assemble logic: built binaries → launcher + per-platform packages → `npm pack` | run by **cli** with `--from <its binary dir>` |
| `pyproject.toml` | The PyPI package **identity** (name, version-from-crate, license, classifiers, console scripts) | cli reads the identity |

## npm vs PyPI (how cli consumes each)

- **npm:** cli runs `build-npm.mjs` directly (it is parameterized by `--from`, so cli points it at its own
  `target/<triple>/dist` layout). One source of truth for the target set and the launcher/platform split.
- **PyPI:** `pyproject.toml` is the declared **identity**. Its `[tool.maturin]` block is a *reference* build
  that recompiles; cli does **not** recompile — it hand-assembles the wheel around already-built binaries,
  reading the identity (name, entry points, classifiers, license) from this file. So the metadata is shared,
  the build mechanism is not.

## Follow-ups (not done yet)

- cli currently carries its own copies of the npm/wheel assembly; it should drop them and consume these at
  the pinned `the` revision (the single-source move).
- cli's wheel assembly should read its metadata from this `pyproject.toml` rather than hard-coding it.
