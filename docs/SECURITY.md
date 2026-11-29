# Security Policy

`thepia` (`the`) is a local developer tool that nurtures and protects your local AI assistant usage on your
machine. It runs offline with no network calls and no telemetry, but it does read files you point it
at (`SKILL.md`, bundled scripts, symlinks), so input-handling bugs are in scope.

## How this project is secured

The CLI and its supply chain are hardened and continuously audited; unless noted, each measure runs in
CI on every change.

- **Offline, no telemetry.** `the` makes no network calls and collects no usage data. It only reads the
  files and directories you point it at.
- **Audited dependencies.** Every change is gated by [`cargo-deny`](../deny.toml): RustSec advisory
  scanning, a permissive-only license allowlist, duplicate- and wildcard-version bans, and a
  crates.io-only source policy. Reproduce locally with `just audit`.
- **Monitored for new vulnerabilities.** GitHub Dependabot alerts plus grouped weekly dependency
  updates keep the lockfile current, and a `dependency-review` check blocks any PR that would introduce
  a known-vulnerable dependency.
- **Hardened CI/CD.** All GitHub Actions are pinned to full commit SHAs, workflow token permissions are
  least-privilege (read by default; write only where a job needs it), and every workflow is statically
  analyzed by [`zizmor`](https://github.com/zizmorcore/zizmor) on each change.
- **Reproducible toolchain.** The Rust compiler is pinned (`../rust-toolchain.toml`) and a Nix flake
  provides a reproducible build.
- **Verifiable releases.** Release archives ship with SHA-256 checksums (`SHA256SUMS`) and a
  `release.json` manifest. (Build provenance / artifact signing is planned, not yet in place.)
- **Public posture.** The project's [OpenSSF Scorecard](https://securityscorecards.dev/viewer/?uri=github.com/thepia/the)
  is published and tracked over time.

## Reporting a vulnerability

**Please do not open a public issue for security reports.** Use either:

1. **GitHub private vulnerability reporting** (preferred): the repository's **Security** tab ->
   **Report a vulnerability**. This opens a private advisory visible only to the maintainers.
2. **Email**: [info@thepia.net](mailto:info@thepia.net) with `SECURITY` in the subject.

Please include: the version or commit (`thepia --version`), your OS, a minimal reproduction (for example
the offending `SKILL.md` or directory layout), and the impact you observed.

We aim to acknowledge a report within **3 business days** and to agree a disclosure timeline with you.
We practice coordinated disclosure: we will credit you (unless you prefer otherwise) and publish a
fix and advisory together.

## Supported versions

Pre-1.0, only the **latest release** (and `main`) receives security fixes. Once `1.0` ships this
section will list the supported release lines.

| Version | Supported |
|---|---|
| latest release / `main` | yes |
| older | no |

## Scope

In scope: the `the` / `thepia` / `th` CLI and its skill parsing, resolution, link, and smoke checks
(for example a crafted `SKILL.md`, symlink, or bundled file that causes a panic, an escape outside the
skill directory, or a missed security-smoke hazard).

Out of scope: the deep security audit delegated to third-party scanners (`the skills audit` ->
`skill-lint`), vulnerabilities in dependencies themselves (report those upstream; we track them via
dependency updates), and issues requiring a already-compromised local machine.
