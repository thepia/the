# `the use`

`the use` is the one place you turn Thepia features on and off. A feature is a *use subject*: an editor
extension, a plugin, or a provider daemon that adds commands to `the`. Bare `the use` registers Thepia on
your machine and lists every subject; `+<subject>` installs and enables one; `-<subject>` disables it.

Running `the use` also brings the base directory (`~/.thepia`) and the `thepiad` daemon up if they are
not already (unless autostart is disabled), so the first thing you run is also the thing that sets
Thepia up.

## Bare `the use`

```
the use
```

registers Thepia on your machine, repairs the subjects you have enabled, then lists them all. It asks
nothing of you (no permission dialog, password or prompt) and it adds no feature. Anything that needs you
is named in a note on stderr with the command that does it, e.g. `the use +vscode`.

## Registration

Bare `the use` and `the use +<subject>` first make sure that:

| task | what happens |
|---|---|
| config | the file lives in `~/Library/Application Support/com.thepia/` (macOS) or `$XDG_CONFIG_HOME/thepia/` (Linux, default `~/.config`), and `~/.thepia/config.toml` is a link to it. An existing file is moved there. |
| binaries | `thepia`, `the`, `th` and, when there is one to install, `thepiad` are in `~/.thepia/bin`. A newer install is never replaced by an older one. |
| `PATH` | if `~/.thepia/bin` is not on it, one line ending `# added by thepia use` goes in your shell's profile (zsh, bash or fish). |
| service | on Linux, `thepiad` runs as a systemd `--user` service. On macOS the public build does not set one up. |

Registration is not a subject, so there is nothing to disable. A task says something only when it
changed something. With `THEPIA_CONFIG_FILE` set, the config is left where you put it; with
`THEPIA_NO_AUTOSTART` set, no service is registered.

The list is a single catalog table across every kind of thing you can enable:

| column | meaning |
|---|---|
| `SUBJECT` | the token you pass to `+`/`-` (e.g. `vscode`) |
| `KIND` | `extension` · `plugin` · `provider` (a running daemon) |
| `ENABLED` | `yes` if configured to run, `no` otherwise |
| `STATE` | the kind-appropriate liveness: an extension is `installed` / `not installed`; a provider is `running` / `stopped` |
| `SUMMARY` | a one-line description |

`ENABLED` and `STATE` are independent: a feature can be installed but disabled, or enabled but not yet
installed, and the table shows both. Provider rows are the daemons `thepiad` has been asked to run; if
the daemon is not reachable they simply do not appear (the listing never fails on a down hub).

`--format json` emits the same catalog as a machine-readable payload.

## Enabling and disabling a subject

```
the use +vscode      # install the backing binary and configure it to run from then on
the use vscode       # the same
the use -vscode      # stop configuring it to run (the install is left in place)
```

Enabling is **idempotent**: re-running `+vscode` on an already-enabled subject re-verifies and reports,
it does not error. The result (the new state, as the catalog table) goes to **stdout**; the operational
notes (what was installed, PATH guidance, any manual next step) go to **stderr**, so a piped
`the use +vscode > state` captures clean data while you still see the narration.

The current built-in subject is **`vscode`**, the Thepia agent-flows VS Code extension. Enabling it
makes sure `thepiad` is in `~/.thepia/bin`, so the editor's language server runs the current build.
Disabling it leaves the daemon running. See [docs/doctor.md](doctor.md) for checking that state
and [SECURITY.md](SECURITY.md) for the trust boundary.

## Enabled state lives in your config

Your choices are recorded in `~/.thepia/config.toml` under `[use]`, edited in place so your own keys and
comments survive. `enabled` holds what is configured to run, `disabled` what a bare `the use` must not set
up again:

```toml
[use]
enabled = ["vscode"]
disabled = []
```

A missing or malformed file reads as "nothing enabled" rather than an error, so the listing always
works. The file is owned by `thepiad` (atomic writes), but it is plain TOML you can read and edit.

## Running a provider daemon

A positional that looks like a path is the **run** tier: `the use` sniffs the binary's embedded manifest
and asks the running `thepiad` to spawn it as a supervised child, which then registers its commands.

```
the use ./chatd          # run this provider under thepiad
the chat "hello"         # the command it registered is now available on `the`
```

This is ephemeral: the provider lives with the hub, and a bare name (no path separator) is always a
subject, never a path, so `the use vscode` can never be mistaken for "run the file ./vscode". A binary
that carries no Thepia manifest is refused (there is nothing to run); the persistent, OS-service-hosted
install is a separate, managed path.

## Inspecting a candidate before you run it

```
the use --inspect ./chatd
```

reads the binary's embedded manifest **without running it** and prints the protocol version and the
commands it declares, or reports that it is not a Thepia daemon. A file that is not a Thepia daemon is a
normal result (exit 0), not an error; an unreadable or missing path is a diagnostic. Use it to see what
a daemon would add before handing it to `thepiad`.

## See also

- [docs/doctor.md](doctor.md) — check the CLI and `thepiad` daemon health.
- `the use --help` — the full flag reference.
