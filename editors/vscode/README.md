# Thepia Personal Flows (VS Code)

Looking after the data and work flowing through your Personal Devices.

## AI Assistant Health

Whether you use Claude or OpenCode to develop, it is important to keep the configuration healthy.
Do you know if,
- all the skills are correctly understood
- how much context are they eating
- do agents have the skills to match the domain
- is your skills distribution an focused

Treat your configuration like a codebase that can be checked by tools

## Live monitoring (coming)

You might use more than one machine
- Keep your configuration in sync across machines
- Use models running on other machines
- Handle configurations on remote coding servers like you do locally

## Installing or updating `the`

The extension restarts its language server when `~/.thepia/bin/the` (or the `serverPath` you set) is
installed or replaced. You do not need to reload the window.

## Settings

| Setting | Default | Meaning |
|---------|---------|---------|
| `thepia.lsp.serverPath` | `thepiad` | Path to the server binary. |
| `thepia.lsp.serverArgs` | `["--lsp"]` | Arguments; the server speaks stdio. |
| `thepia.lsp.trace.server` | `off` | Trace JSON-RPC traffic (`off` / `messages` / `verbose`). |

