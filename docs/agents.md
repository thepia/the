# `the agents`

`the agents` finds the subagent definitions each coding assistant can load from where you stand,
reports what they declare (runtime, model, tools, description), and lints them for the problems that
make an assistant silently drop or misroute one. It reuses the same lint core as `the skills`, applied
to agent definitions rather than skills.

## Commands

- **`the agents list`** (also the bare `the agents`): every agent definition found from the current
  directory, with its runtime, model, declared tools, and description. A trailing PATH (`the agents
  ../other`) scans that directory or project additively.
- **`the agents show <name>`**: one definition in full: its metadata, its lint findings, and the
  instruction body. `<name>` is the frontmatter `name` or the file name.
- **`the agents lint [<name>|<path>]`**: the problems that make an assistant drop a definition or route
  to it badly: invalid or out-of-range frontmatter, weak delegation descriptions, broken links to
  bundled files, and security hazards such as leaked keys or over-broad tool grants. Each finding says
  what is wrong, why, and how to fix it, and it exits `1` on any error or warning. `--all` shows every
  issue (not just the five most urgent); `--fix` applies the safe, lossless fixes in place (today:
  quoting an invalid-YAML frontmatter value), then reports what changed.
- **`the agents rules`**: the lint-rule registry `the agents lint` draws on: each rule's code,
  severity, whether it gates, and what it checks.

All of them share the scan-scope flags `--dir` (search another directory or project, repeatable),
`--scope` (`project` / `user` / `dir`), and `--no-user` (exclude `~/.claude/agents`); `lint` adds
`--beta` for the experimental rules. The global `--format human|json` controls serialization. Results
go to stdout and diagnostics to stderr, so output pipes cleanly; see `the agents --help`.
