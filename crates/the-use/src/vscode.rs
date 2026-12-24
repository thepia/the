//! The `vscode` use subject: the Thepia agent-flows VS Code extension and its thepiad backing
//! (WORK-0046 #6, ST-13).
//!
//! `thepia use +vscode` installs the `thepiad` binary onto a stable, PATH-reachable path
//! (`~/.thepia/bin/thepiad`), installs the `the` CLI beside it, and records the enable; from then on
//! the VS Code extension (`editors/vscode`, `thepia.agent-flows`) spawns `thepiad --lsp` per session,
//! so SKILL.md and agent-definition files get live diagnostics. The INSTALLED state is the **real
//! extension** (detected via `code --list-extensions`); `the use` installs the backing and enables it,
//! and the extension itself is installed from `editors/vscode` or the marketplace (the activate notes
//! give the exact step). The designed end-state is a resident daemon run as an OS service with a socket
//! transport — a later increment behind the same `thepia use +vscode` command.

use std::path::{Path, PathBuf};

use command::diag::{Diagnostic, Exit};

use crate::install::{self, Outcome};
use crate::{Subject, SubjectOutcome, SubjectProbe, UseContext, UseEnv, which};

/// The Thepia VS Code extension id (publisher.name from editors/vscode/package.json).
const VSCODE_EXT_ID: &str = "thepia.agent-flows";

/// Phrase an [`install::Outcome`] as a user note (what happened to `~/.thepia/bin/thepiad`).
fn install_note(outcome: &Outcome, dest: &std::path::Path) -> Diagnostic {
    let v = |o: &Option<String>| o.clone().unwrap_or_else(|| "?".to_string());
    match outcome {
        Outcome::Installed { version } => Diagnostic::note(
            "vsc-installed",
            format!("installed thepiad {} to {}", v(version), dest.display()),
        ),
        Outcome::Upgraded { from, to } => Diagnostic::note(
            "vsc-upgraded",
            format!(
                "upgraded thepiad {} -> {} at {}",
                v(from),
                v(to),
                dest.display()
            ),
        ),
        Outcome::Kept { dest: d, src } => Diagnostic::note(
            "vsc-kept",
            format!(
                "kept existing thepiad {} at {} (source {} is not newer)",
                v(d),
                dest.display(),
                v(src)
            ),
        ),
    }
}

/// The binary that hosts the language server (`thepiad --lsp`).
const BINARY: &str = "thepiad";

pub struct VscodeExtension;

impl VscodeExtension {
    /// The install destination: `~/.thepia/bin/thepiad`.
    fn dest(env: &UseEnv) -> PathBuf {
        env.bin_dir().join(BINARY)
    }

    /// Find an *external* `thepiad` to install from (not the destination itself, which is what we
    /// compare against): (1) a sibling of the running `thepia` executable (the two are distributed
    /// together), else (2) `thepiad` on `$PATH`. `None` if none is found.
    fn locate_source(env: &UseEnv) -> Option<PathBuf> {
        let dest = Self::dest(env);
        if let Some(exe) = env.exe()
            && let Some(sib) = exe.parent().map(|d| d.join(BINARY))
            && sib.is_file()
            && sib != dest
        {
            return Some(sib);
        }
        which(BINARY).filter(|p| *p != dest)
    }
}

impl Subject for VscodeExtension {
    fn id(&self) -> &'static str {
        "vscode"
    }

    fn kind(&self) -> &'static str {
        "extension"
    }

    fn summary(&self) -> &'static str {
        "Thepia agent-flows VS Code extension (thepiad backing)"
    }

    /// INSTALLED reflects the **real extension** (via `code --list-extensions`), not the backing
    /// binary: the extension is the thing that delivers live diagnostics. A missing `code` CLI or a
    /// missing extension is `installed: false` with an honest detail.
    fn probe(&self, _env: &UseEnv) -> SubjectProbe {
        let (installed, detail) = detect_extension();
        SubjectProbe {
            installed,
            detail: Some(detail),
        }
    }

    /// Nothing to set up on a machine without VS Code.
    fn applies(&self, _env: &UseEnv) -> bool {
        which("code").is_some()
    }

    /// The extension itself is installed by hand.
    fn pending(&self, env: &UseEnv) -> Option<String> {
        (self.applies(env) && !self.probe(env).installed)
            .then(|| "the VS Code extension is not installed".to_string())
    }

    fn activate(&self, env: &UseEnv, cx: &UseContext) -> Result<SubjectOutcome, Diagnostic> {
        let dest = Self::dest(env);

        // 1. Install the binary to ~/.thepia/bin, version-aware: install if absent, upgrade only when
        // the source is strictly newer, never overwrite a newer-or-equal destination.
        let installed_note = match Self::locate_source(env) {
            Some(source) => {
                let outcome = install::ensure(&source, &dest).map_err(|e| {
                    Diagnostic::error("vsc-install", "could not install thepiad")
                        .cause(format!(
                            "install {} -> {}: {e}",
                            source.display(),
                            dest.display()
                        ))
                        .exit(Exit::Generic)
                })?;
                install_note(&outcome, &dest)
            }
            // No external source. If a thepiad is already installed, that is fine (nothing to
            // upgrade from); otherwise there is nothing to install.
            None if dest.is_file() => Diagnostic::note(
                "vsc-kept",
                format!("thepiad already installed at {}", dest.display()),
            ),
            None => {
                return Err(Diagnostic::error(
                    "thepiad-not-found",
                    "cannot find a `thepiad` binary to install",
                )
                .cause("not beside the `thepia` executable, and not on PATH")
                .help(
                    "build it with `just build` (or `cargo build --release -p thepiad`) and \
                     ensure `thepiad` is on PATH, then re-run `thepia use +vscode`",
                )
                .exit(Exit::NotFound));
            }
        };

        // 1b. Install the `the`-family CLI too. The editor runs `the proxy lsp` (ADR-0008), which
        // resolves thepiad as its sibling, so a GUI VS Code with no shell PATH must find it at
        // ~/.thepia/bin. The running executable IS a `the`-family binary, and `the`/`th` re-exec into
        // `thepia`, so install EVERY name — the canonical `thepia` + the aliases — coherently (INS7).
        let cli_notes = install_cli(env);

        // 2. Record the enable in ~/.thepia/config.toml.
        env.set_enabled(self.id(), true).map_err(|e| {
            Diagnostic::error(
                "vsc-enable",
                "could not record the enable in ~/.thepia/config.toml",
            )
            .cause(e.to_string())
            .exit(Exit::Generic)
        })?;

        let mut outcome = SubjectOutcome::new();
        if cx.attention || installed_note.code != "vsc-kept" {
            outcome = outcome.note(installed_note);
        }
        for note in cli_notes {
            outcome = outcome.note(note);
        }

        // 3. PATH guidance: the editor extension defaults to `thepiad` on PATH, so ~/.thepia/bin
        // must be reachable. Only warn when it is not already there.
        if !dir_on_path(&env.bin_dir()) {
            outcome = outcome.note(
                Diagnostic::warning(
                    "vsc-path",
                    format!("{} is not on PATH", env.bin_dir().display()),
                )
                .cause("VS Code's default `thepia.lsp.serverPath` is `thepiad`, resolved via PATH")
                .help(format!(
                    "add it to your shell profile: export PATH=\"{}:$PATH\" \
                     (or set `thepia.lsp.serverPath` to {} in VS Code settings)",
                    env.bin_dir().display(),
                    dest.display()
                )),
            );
        }

        // 3b. On Linux, register thepiad as a managed systemd --user service so it is resident and
        // always-available (WORK-0055), the launchd equivalent (that path lives in cli). No-op on
        // macOS/Windows. Best-effort: a systemd that refuses downgrades to a warning, never a failure.
        outcome = register_service(env, &dest, cx.attention, outcome);

        // 4. The editor extension (the piece that actually spawns the server per session). Point at
        // the right next step; tailor it to whether the `code` CLI is present.
        let ext_help = if which("code").is_some() {
            "install the VS Code extension from editors/vscode: \
             `cd editors/vscode && pnpm install && pnpm run compile`, then press F5 to try it, \
             or package it (`vsce package`) and `code --install-extension agent-flows-*.vsix`"
        } else {
            "in VS Code, install the Thepia Personal Flows extension (editors/vscode); it spawns \
             `thepiad --lsp` for SKILL.md and .claude/agents/*.md files"
        };
        if cx.attention {
            outcome = outcome.note(
                Diagnostic::note("vsc-editor", "enable live diagnostics in your editor")
                    .help(ext_help),
            );
        }

        Ok(outcome)
    }

    fn deactivate(&self, env: &UseEnv) -> Result<SubjectOutcome, Diagnostic> {
        env.set_enabled(self.id(), false).map_err(|e| {
            Diagnostic::error("vsc-disable", "could not update ~/.thepia/config.toml")
                .cause(e.to_string())
                .exit(Exit::Generic)
        })?;
        let mut outcome = SubjectOutcome::new().note(
            Diagnostic::note(
                "vsc-disabled",
                "vscode extension disabled; the installed binary was left in place",
            )
            .help("remove the Thepia Personal Flows extension in VS Code to stop live diagnostics"),
        );
        // On Linux, stop managing the systemd --user service (the unit file is left in place, mirroring
        // "the install is left in place"). No-op elsewhere.
        outcome = unregister_service(env, outcome);
        Ok(outcome)
    }
}

/// Register `thepiad` as a systemd `--user` service on Linux (WORK-0055), appending a note describing
/// what happened. Gated on [`UseEnv::manage_services`] so unit tests never touch the real session.
#[cfg(target_os = "linux")]
fn register_service(
    env: &UseEnv,
    dest: &Path,
    attention: bool,
    outcome: SubjectOutcome,
) -> SubjectOutcome {
    if !env.manage_services() {
        return outcome;
    }
    match crate::service::apply(env.home(), dest, attention) {
        Ok(reg) => {
            let linger = if reg.lingering {
                " and lingering (runs without an active login session)"
            } else {
                " (enable lingering with `loginctl enable-linger` to run without a login session)"
            };
            outcome.note(Diagnostic::note(
                "vsc-service",
                format!(
                    "registered thepiad as a systemd --user service at {}; enabled, started{linger}",
                    reg.unit_path.display()
                ),
            ))
        }
        Err(e) => outcome.note(
            Diagnostic::warning(
                "vsc-service",
                "could not register the thepiad systemd --user service",
            )
            .cause(e)
            .help(
                "the binary is installed and usable regardless; register it manually once systemd \
                 --user is available (e.g. a non-systemd distro or container has no user manager)",
            ),
        ),
    }
}

/// Non-Linux: `thepiad` service management is launchd on macOS (that path lives in `cli`); nothing to
/// do here. Kept as a same-signature no-op so the call site is platform-agnostic.
#[cfg(not(target_os = "linux"))]
fn register_service(
    _env: &UseEnv,
    _dest: &Path,
    _attention: bool,
    outcome: SubjectOutcome,
) -> SubjectOutcome {
    outcome
}

/// Stop managing the systemd `--user` service on Linux, appending a note. No-op elsewhere.
#[cfg(target_os = "linux")]
fn unregister_service(env: &UseEnv, outcome: SubjectOutcome) -> SubjectOutcome {
    if !env.manage_services() {
        return outcome;
    }
    match crate::service::unregister() {
        Ok(()) => outcome.note(Diagnostic::note(
            "vsc-service",
            "stopped the thepiad systemd --user service (the unit file was left in place)",
        )),
        Err(e) => outcome.note(
            Diagnostic::warning(
                "vsc-service",
                "could not stop the thepiad systemd --user service",
            )
            .cause(e),
        ),
    }
}

/// Non-Linux no-op (see [`register_service`]).
#[cfg(not(target_os = "linux"))]
fn unregister_service(_env: &UseEnv, outcome: SubjectOutcome) -> SubjectOutcome {
    outcome
}

/// Install the running `the`-family executable (the/thepia/th are one binary) as `~/.thepia/bin/the`,
/// so the editor, which runs `the proxy lsp` (ADR-0008), finds it without the shell PATH. Returns a
/// note, or `None` when there is no known executable to install from (a test env) or it would install
/// over itself.
/// Install the running `the`-family binary under **every name the product runs** (SPEC-0007 `INS7`):
/// the canonical **re-exec target `thepia`** (version-aware, never downgrade) plus the `the` / `th`
/// aliases that re-exec into it (refreshed to mirror it exactly). This is the fix for the stale-re-exec
/// bug: installing only `the` left `the proxy lsp` re-exec'ing into a stale `thepia` (a symlink to an
/// old `.app`), which hung the LSP. Returns a note per name acted on (or a warning on failure).
fn install_cli(env: &UseEnv) -> Vec<Diagnostic> {
    let Some(exe) = env.exe() else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    let canonical = env.bin_dir().join("thepia");

    // 1. The canonical re-exec target, version-aware. (Skip if we are already running it.)
    if exe != canonical.as_path() {
        match install::ensure(exe, &canonical) {
            Ok(Outcome::Kept { .. }) => {}
            Ok(_) => notes.push(Diagnostic::note(
                "vsc-cli",
                format!("installed `thepia` to {}", canonical.display()),
            )),
            Err(e) => {
                notes.push(
                    Diagnostic::warning("vsc-cli", "could not install `thepia`")
                        .cause(e.to_string())
                        .help("the editor runs `the proxy lsp`, which re-execs `thepia`; ensure it is fresh in ~/.thepia/bin"),
                );
                return notes; // no canonical to mirror the aliases from
            }
        }
    }

    // 2. The `the` / `th` aliases only re-exec into `thepia`; refresh them to mirror the canonical
    //    exactly so a stale alias can never shadow the update (coherent variant set, INS7).
    for alias in ["the", "th"] {
        let dest = env.bin_dir().join(alias);
        if dest == canonical || exe == dest.as_path() {
            continue;
        }
        if let Err(e) = install::mirror(&canonical, &dest) {
            notes.push(
                Diagnostic::warning("vsc-cli", format!("could not refresh the `{alias}` alias"))
                    .cause(e.to_string()),
            );
        }
    }
    notes
}

/// Detect the Thepia VS Code extension via the `code` CLI (`code --list-extensions --show-versions`).
/// Returns `(installed, detail)`. A missing `code` CLI or a failed query is `installed: false` with an
/// honest detail (the extension simply is not detectable, never a crash).
fn detect_extension() -> (bool, String) {
    let Some(code) = which("code") else {
        return (
            false,
            format!("`code` CLI not on PATH; install {VSCODE_EXT_ID} (editors/vscode)"),
        );
    };
    match std::process::Command::new(code)
        .args(["--list-extensions", "--show-versions"])
        .output()
    {
        Ok(o) if o.status.success() => parse_vscode_list(&String::from_utf8_lossy(&o.stdout)),
        _ => (
            false,
            "could not query `code --list-extensions`".to_string(),
        ),
    }
}

/// Pure: find the Thepia extension in `code --list-extensions --show-versions` output.
fn parse_vscode_list(output: &str) -> (bool, String) {
    match output
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with(VSCODE_EXT_ID))
    {
        Some(line) => (true, line.to_string()),
        None => (
            false,
            format!("not installed; install {VSCODE_EXT_ID} (editors/vscode)"),
        ),
    }
}

/// Whether `dir` is one of the entries on `$PATH` (compared by canonicalized path when possible).
fn dir_on_path(dir: &Path) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let want = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    std::env::split_paths(&path).any(|p| {
        let p = p.canonicalize().unwrap_or(p);
        p == want
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked() -> UseContext {
        UseContext {
            attention: true,
            ..UseContext::default()
        }
    }

    fn temp_home(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("the-use-ls-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// activate installs the backing binary + records the enable; a second activate is idempotent;
    /// deactivate clears the enable but keeps the binary. (INSTALLED/probe tracks the *extension* via
    /// `code`, which is env-dependent, so this asserts the backing + enable state, not `probe()`.)
    #[test]
    fn activate_installs_backing_and_enables_then_deactivate_keeps_binary() {
        let home = temp_home("activate");

        // A fake versioned `thepiad` beside a real fake `thepia` exe (the running CLI), so locate_source
        // finds the daemon sibling and install_cli has a real binary to install the variant set from.
        use std::os::unix::fs::PermissionsExt;
        let fake_bin = home.join("dist");
        std::fs::create_dir_all(&fake_bin).unwrap();
        let fake_thepiad = fake_bin.join("thepiad");
        std::fs::write(&fake_thepiad, b"#!/bin/sh\necho \"thepiad 0.4.0\"\n").unwrap();
        std::fs::set_permissions(&fake_thepiad, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fake_the = fake_bin.join("thepia");
        std::fs::write(&fake_the, b"#!/bin/sh\necho \"thepia 0.4.0\"\n").unwrap();
        std::fs::set_permissions(&fake_the, std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = UseEnv::at(&home).with_exe(&fake_the);

        let out = VscodeExtension.activate(&env, &asked()).unwrap();
        assert!(VscodeExtension::dest(&env).is_file(), "backing installed");
        assert_eq!(env.enabled_subjects(), vec!["vscode".to_string()]);
        assert!(out.notes.iter().any(|n| n.code == "vsc-installed"));
        assert!(out.notes.iter().any(|n| n.code == "vsc-editor"));

        // INS7 regression: the whole variant set is installed — the canonical re-exec target `thepia`
        // AND the `the`/`th` aliases — not just `the`. (The bug: only `the` was installed, so
        // `the proxy lsp` re-exec'd into a stale `thepia`.)
        for name in ["thepia", "the", "th", "thepiad"] {
            assert!(
                env.bin_dir().join(name).is_file(),
                "`{name}` installed into ~/.thepia/bin"
            );
        }

        // Idempotent: re-activate keeps the equal-version binary, stays enabled.
        let out2 = VscodeExtension.activate(&env, &asked()).unwrap();
        assert!(
            out2.notes
                .iter()
                .any(|n| n.code == "vsc-kept" || n.code == "vsc-installed")
        );
        assert_eq!(env.enabled_subjects(), vec!["vscode".to_string()]);

        // Deactivate clears the enable but leaves the installed binary.
        VscodeExtension.deactivate(&env).unwrap();
        assert!(env.enabled_subjects().is_empty());
        assert!(VscodeExtension::dest(&env).is_file(), "binary kept");

        let _ = std::fs::remove_dir_all(&home);
    }

    /// Regression for the exact 2026-12-07 incident: a **stale `thepia` symlink into an old `.app`**
    /// already in `~/.thepia/bin` MUST be replaced by activate with the fresh binary (never written
    /// through to the old bundle), so `the proxy lsp`'s re-exec lands on current code (SPEC-0007 INS7).
    #[test]
    fn activate_replaces_a_stale_thepia_symlink_into_an_old_app() {
        use std::os::unix::fs::PermissionsExt;
        let home = temp_home("stale-symlink");
        let dist = home.join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        for (name, body) in [
            ("thepiad", "#!/bin/sh\necho \"thepiad 0.6.0\"\n"),
            ("thepia", "#!/bin/sh\necho \"thepia 0.6.0\"\n"),
        ] {
            let p = dist.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let env = UseEnv::at(&home).with_exe(dist.join("thepia"));

        // Pre-seed a STALE `thepia` as a symlink into a fake old "app binary" (0.2.0).
        let bin = env.bin_dir();
        std::fs::create_dir_all(&bin).unwrap();
        let old_app = home.join("OldApp.bin");
        std::fs::write(&old_app, b"#!/bin/sh\necho \"thepia 0.2.0\"\n").unwrap();
        std::fs::set_permissions(&old_app, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&old_app, bin.join("thepia")).unwrap();

        VscodeExtension.activate(&env, &asked()).unwrap();

        let installed = bin.join("thepia");
        assert!(
            !std::fs::symlink_metadata(&installed)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the stale `thepia` symlink was replaced by a real file"
        );
        assert_eq!(
            std::fs::read(&installed).unwrap(),
            std::fs::read(dist.join("thepia")).unwrap(),
            "`thepia` is now the fresh 0.6.0 binary"
        );
        assert_eq!(
            std::fs::read(&old_app).unwrap(),
            b"#!/bin/sh\necho \"thepia 0.2.0\"\n",
            "the old app binary was NOT written through the symlink"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// With no sibling and nothing on PATH, activate fails with a precise, fixable diagnostic.
    #[test]
    fn activate_without_a_binary_errors_clearly() {
        let home = temp_home("nobin");
        // An exe path whose parent has no `thepiad`; rely on PATH not having one either in CI.
        let env = UseEnv::at(&home).with_exe(home.join("nowhere").join("thepia"));
        if which(BINARY).is_some() {
            // A real thepiad on PATH would make this succeed; skip the negative assertion then.
            let _ = std::fs::remove_dir_all(&home);
            return;
        }
        let err = VscodeExtension.activate(&env, &asked()).unwrap_err();
        assert_eq!(err.code, "thepiad-not-found");
        assert_eq!(err.exit, Exit::NotFound);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Pure: the extension is detected (or not) from `code --list-extensions --show-versions` output.
    #[test]
    fn parse_vscode_list_detects_the_extension() {
        let (installed, detail) =
            parse_vscode_list("ms-python.python@2024.1\nthepia.agent-flows@0.5.0\n");
        assert!(installed);
        assert_eq!(detail, "thepia.agent-flows@0.5.0");

        let (installed, detail) =
            parse_vscode_list("ms-python.python@2024.1\nrust-lang.rust-analyzer@0.3\n");
        assert!(!installed);
        assert!(detail.contains("thepia.agent-flows"));
    }
}
