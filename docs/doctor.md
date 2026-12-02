# `the doctor`

`the doctor` tells you whether thepia is healthy: the version of the CLI you are running and the live
state of the `thepiad` daemon that backs the editor integration and other daemon-served features. It is
read-only, so it is always safe to run.

## What it reports

Bare `the doctor` prints a snapshot table (`WHAT` / `STATE` / `VERSION` / `DETAIL`):

- **`thepia (CLI)`**: the command you invoked and its version.
- **`thepiad`**: `running` with its version, short build id, pid, and uptime, or `stopped` with where
  the binary is installed (or "not installed"). If the running daemon was built from an older binary
  than the one on disk, the detail flags it as stale (a restart is due).

`--format json` emits the same snapshot as a machine-readable payload.

## Daemons are managed for you

You do not normally start or stop `thepiad`: thepia manages its lifecycle, and `the doctor` just
reports the state. There is **no** public `thepia daemon` command. For development and maintenance only,
a hidden (excluded from `--help`) verb group manages the daemon over its control socket:

- `the doctor daemon status` — the daemon's liveness.
- `the doctor daemon start` — start it if it is not running.
- `the doctor daemon stop` — stop it gracefully (over the socket, never a hard kill).
- `the doctor daemon restart` — stop if running, then start.

These are not part of the public surface; the supported path is that the daemon starts on use and is
registered as an OS service. See `the doctor --help`.
