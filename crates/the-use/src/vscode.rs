//! The `vscode` use subject: the Thepia agent-flows VS Code extension and its thepiad backing
//! (WORK-0046 #6, ST-13).
//!
//! `thepia use +vscode` installs the `thepiad` binary onto a stable, PATH-reachable path
//! (`~/.thepia/bin/thepiad`) and records the enable; the CLI, `PATH` and the service are
//! [registration](crate::register), which has already run. From then on the VS Code extension (`editors/vscode`, `thepia.agent-flows`) spawns `thepiad --lsp` per session,
//! so SKILL.md and agent-definition files get live diagnostics. The INSTALLED state is the **real
//! extension** (detected via `code --list-extensions`); `the use` installs the backing and enables it,
//! and the extension itself is installed from `editors/vscode` or the marketplace (the activate notes
//! give the exact step). The designed end-state talks to the resident daemon over a socket, a later
//! increment behind the same `thepia use +vscode` command.

use std::path::PathBuf;

use command::diag::{Diagnostic, Exit};

use crate::install::{self, Outcome};
use crate::register;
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
const BINARY: &str = register::DAEMON;

pub struct VscodeExtension;

impl VscodeExtension {
    /// The install destination: `~/.thepia/bin/thepiad`.
    fn dest(env: &UseEnv) -> PathBuf {
        env.bin_dir().join(BINARY)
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
        locate_code().is_some()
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
        let installed_note = match register::daemon_source(env) {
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
                .help(format!(
                    "build it with `just build` (or `cargo build --release -p thepiad`) and \
                     ensure `thepiad` is on PATH, then re-run `{} use +vscode`",
                    env.program()
                ))
                .exit(Exit::NotFound));
            }
        };

        // 2. Record the enable in ~/.thepia/config.toml.
        env.set_enabled(self.id(), true).map_err(|e| {
            Diagnostic::error(
                "vsc-enable",
                format!(
                    "could not record the enable in {}",
                    env.config_path().display()
                ),
            )
            .cause(e.to_string())
            .exit(Exit::Generic)
        })?;

        let mut outcome = SubjectOutcome::new();
        if cx.attention || installed_note.code.as_ref() != "vsc-kept" {
            outcome = outcome.note(installed_note);
        }
        // 3. Install the editor extension — the piece that spawns `thepiad --lsp` per session — from the
        // marketplace via the located `code` CLI (headless; SUBJ5 path A). Only in a real run
        // (`manage_services`, the same gate the systemd registration uses), so a unit test never shells
        // out; and non-fatal: no `code`, or a `code`/marketplace failure, leaves an honest note and never
        // fails onboarding. The track+version-matched CDN vsix (WORK-0098) is the richer future source.
        if cx.attention {
            let note = if !env.manage_services() {
                Diagnostic::note("vsc-editor", "enable live diagnostics in your editor").help(
                    format!(
                        "install `{VSCODE_EXT_ID}` from the VS Code Extensions view, or \
                     `code --install-extension {VSCODE_EXT_ID}`"
                    ),
                )
            } else {
                match locate_code() {
                    None => Diagnostic::note(
                        "vsc-no-code",
                        "VS Code CLI not found, so the extension was not installed",
                    )
                    .help(format!(
                        "install VS Code (or put `code` on PATH) and re-run `{} use +vscode`, or add \
                         `{VSCODE_EXT_ID}` from the Extensions view",
                        env.program()
                    )),
                    Some(code) => match install_extension(&code, cx.force || cx.update) {
                        Ok(summary) => Diagnostic::note(
                            "vsc-extension",
                            format!("VS Code extension: {summary}"),
                        ),
                        Err(reason) => Diagnostic::note(
                            "vsc-extension-skipped",
                            "could not install the VS Code extension automatically",
                        )
                        .cause(reason)
                        .help(format!(
                            "add `{VSCODE_EXT_ID}` from the VS Code Extensions view, or run \
                             `code --install-extension {VSCODE_EXT_ID}`"
                        )),
                    },
                }
            };
            outcome = outcome.note(note);
        }

        Ok(outcome)
    }

    fn deactivate(&self, env: &UseEnv) -> Result<SubjectOutcome, Diagnostic> {
        env.set_enabled(self.id(), false).map_err(|e| {
            Diagnostic::error(
                "vsc-disable",
                format!("could not update {}", env.config_path().display()),
            )
            .cause(e.to_string())
            .exit(Exit::Generic)
        })?;
        let outcome = SubjectOutcome::new().note(
            Diagnostic::note(
                "vsc-disabled",
                "vscode extension disabled; the installed binary was left in place",
            )
            .help("remove the Thepia Personal Flows extension in VS Code to stop live diagnostics"),
        );
        Ok(outcome)
    }
}

/// Locate the VS Code CLI (`code`). A LaunchAgent / systemd `--user` service (how thepiad runs) inherits
/// launchd's **minimal** PATH (`/usr/bin:/bin:/usr/sbin:/sbin`), not the user's shell PATH, so a bare
/// `$PATH` search misses `code` even when VS Code is installed. Search PATH first, then VS Code's
/// well-known install locations, so the `vscode` subject works from thepiad's environment, not only a
/// login shell. `code --install-extension` / `--list-extensions` are headless, so once located they run
/// fine in the user's LaunchAgent session.
fn locate_code() -> Option<PathBuf> {
    if let Some(p) = which("code") {
        return Some(p);
    }
    let mut candidates: Vec<PathBuf> = [
        // macOS: the app bundle's bundled CLI, and the usual symlink targets.
        "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code",
        "/usr/local/bin/code",
        "/opt/homebrew/bin/code",
        // Linux: distro package, snap.
        "/usr/bin/code",
        "/snap/bin/code",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        candidates
            .push(home.join("Applications/Visual Studio Code.app/Contents/Resources/app/bin/code"));
        candidates.push(home.join(".local/bin/code"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Install the Thepia extension from the marketplace via the located `code` CLI
/// (`code --install-extension thepia.agent-flows`, headless — no GUI needed). `force` reinstalls/updates
/// an already-present one (`--force`). Returns a one-line human result, or an error string. Non-fatal at
/// the call site: the caller turns an error into a note, never failing onboarding (the marketplace entry
/// may be absent, or `code` may error). SUBJ5 path A; the track+version-matched CDN vsix is WORK-0098.
fn install_extension(code: &std::path::Path, force: bool) -> Result<String, String> {
    let mut cmd = std::process::Command::new(code);
    cmd.args(["--install-extension", VSCODE_EXT_ID]);
    if force {
        cmd.arg("--force");
    }
    let out = cmd
        .output()
        .map_err(|e| format!("could not run `code`: {e}"))?;
    if out.status.success() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        Ok(stdout
            .lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty())
            .unwrap_or("installed")
            .to_string())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Detect the Thepia VS Code extension via the `code` CLI (`code --list-extensions --show-versions`).
/// Returns `(installed, detail)`. A missing `code` CLI or a failed query is `installed: false` with an
/// honest detail (the extension simply is not detectable, never a crash).
fn detect_extension() -> (bool, String) {
    let Some(code) = locate_code() else {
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
        // finds the daemon sibling.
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
        assert!(out.notes.iter().any(|n| n.code.as_ref() == "vsc-installed"));
        assert!(out.notes.iter().any(|n| n.code.as_ref() == "vsc-editor"));

        // Idempotent: re-activate keeps the equal-version binary, stays enabled.
        let out2 = VscodeExtension.activate(&env, &asked()).unwrap();
        assert!(
            out2.notes
                .iter()
                .any(|n| n.code.as_ref() == "vsc-kept" || n.code.as_ref() == "vsc-installed")
        );
        assert_eq!(env.enabled_subjects(), vec!["vscode".to_string()]);

        // Deactivate clears the enable but leaves the installed binary.
        VscodeExtension.deactivate(&env).unwrap();
        assert!(env.enabled_subjects().is_empty());
        assert!(VscodeExtension::dest(&env).is_file(), "binary kept");

        let _ = std::fs::remove_dir_all(&home);
    }

    /// `install_extension` runs the located `code` with `--install-extension <id>` and reports its
    /// result; a non-zero `code` is an `Err` (non-fatal at the call site). Driven by fake `code` scripts
    /// so it never touches real VS Code.
    #[cfg(unix)]
    #[test]
    fn install_extension_runs_code_and_reports_the_result() {
        use std::os::unix::fs::PermissionsExt;
        let home = temp_home("code-install");
        let write_fake = |name: &str, body: &str| {
            let p = home.join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };

        let ok = write_fake(
            "code-ok",
            "#!/bin/sh\necho \"Extension 'thepia.agent-flows' v0.5.0 was successfully installed.\"\n",
        );
        let summary = install_extension(&ok, false).expect("success");
        assert!(
            summary.contains("successfully installed"),
            "reports code's result line: {summary}"
        );

        // A non-zero exit (e.g. the marketplace entry is absent) is an Err the caller notes, not a panic.
        let bad = write_fake("code-bad", "#!/bin/sh\necho 'not found' 1>&2\nexit 1\n");
        assert!(
            install_extension(&bad, true).is_err(),
            "a `code` failure is an Err"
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
        assert_eq!(err.code.as_ref(), "thepiad-not-found");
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
