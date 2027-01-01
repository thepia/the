//! `thepia` (`the`): the Thepia command line for nurturing local AI agents.
//!
//! Output contract (same as thepia/cli): stdout carries only the command's result; diagnostics,
//! warnings and notes go to stderr. `--format human|json` is the single switch for both.

mod cli;
mod onboarding;
mod providers;

use std::collections::HashSet;
use std::io;
use std::process::ExitCode;

use command::{Registry, StreamState, dispatch};

/// The built-in command registry: every command group is its own crate, registered here as a
/// [`command::Target`]. Adding a group is a `register` + a crate dep, not a dispatch arm.
/// Static and I/O-free (the drift tests build it); daemon-provided commands are folded on separately
/// at runtime by [`with_live_providers`].
fn registry() -> Registry {
    Registry::new()
        .register(Box::new(the_skills::Skills))
        .register(Box::new(the_agents::Agents))
        .register(Box::new(
            the_use::Use::default()
                // The binary is the composition root: it injects the auto-setup trigger (CAP10 hub
                // autostart) and the control-socket `Hub` adapter, so `the-use` itself stays off the
                // transport (SPEC-0007 SUBJ7).
                .setup(|| {
                    let _ = thepiad_client::ensure_setup();
                })
                .hub(|| Box::new(thepiad_client::SocketHub)),
        ))
        .register(Box::new(the_proxy::Proxy))
        .register(Box::new(the_doctor::Doctor::new(subject_health)))
}

/// The enabled `use` subjects' doctor checks (SPEC-0007 DOC9), composed here so `the-doctor` stays
/// independent of `the-use` (ADR-0011): the binary is the only place that knows both. A plain `fn`
/// (keeps `registry()` I/O-free); `doctor` calls it at execute time, so it reflects current state.
fn subject_health() -> Vec<command::check::Check> {
    let env = the_use::UseEnv::detect();
    the_use::SubjectRegistry::with_builtins().intended_checks(&env)
}

/// Fold daemon-provided commands from the live hub onto the static registry (SPEC-0009 `CAP4`, opaque
/// passthrough). The hub being down or empty leaves the registry unchanged (honest absence, never an
/// error that blocks the built-in CLI). A dynamic command whose name collides with a built-in is
/// skipped: built-ins always win, so a provider can never shadow `the`'s own commands.
fn with_live_providers(mut reg: Registry) -> Registry {
    let builtin: HashSet<String> = reg
        .augment_root(cli::root_command())
        .get_subcommands()
        .map(|c| c.get_name().to_string())
        .collect();
    // If the invoked token is not a built-in, it can only be a daemon-provided command (e.g. `config`),
    // which must be surfaced from a live hub. Bring the daemon up on demand (SPEC-0009 CFG6; gated, via
    // the user-home launch template) so the command enters the grammar instead of failing as unknown.
    if invoked_token_needs_daemon(&builtin) {
        thepiad_client::ensure_running();
    }
    let route = providers::provider_route();
    for pc in providers::live_commands() {
        if builtin.contains(&pc.name) {
            continue;
        }
        reg = reg.register(pc.into_target(route.clone()));
    }
    reg
}

/// Whether the invoked argv names something that is **not** a built-in command, so it can only be
/// served by a daemon-provided command and the daemon must be up to surface it. Returns false for a
/// bare `the` / a global-flag-only invocation, for `help`, and for any built-in (those dispatch
/// offline, no daemon needed). The only value-taking global flag is `--format`, so its value is skipped.
fn invoked_token_needs_daemon(builtin: &HashSet<String>) -> bool {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--format" || a == "-f" {
            let _ = args.next(); // skip the flag's value
            continue;
        }
        if a.starts_with('-') {
            continue; // any other flag
        }
        return a != "help" && !builtin.contains(&a);
    }
    false
}

pub fn run() -> ExitCode {
    ensure_process_name();
    // Bare `the` (no arguments at all) is the onboarding surface (SPEC-0009 CAP10), not help: a
    // read-only readiness checklist + next step. `the --help` / `the <cmd>` still go through dispatch.
    if std::env::args_os().nth(1).is_none() {
        return onboarding::render();
    }
    let reg = with_live_providers(registry());
    let mut out = io::stdout().lock();
    let mut err = io::stderr().lock();
    let code = dispatch(
        &reg,
        cli::root_command(),
        std::env::args_os(),
        StreamState::stdout(),
        StreamState::stderr(),
        &mut out,
        &mut err,
    );
    ExitCode::from(code)
}

/// Ensure the running process appears as `thepia` in OS process lists (`ps`, `top`, Activity Monitor)
/// even when invoked via the `the` or `th` command names.
fn ensure_process_name() {
    #[cfg(target_os = "linux")]
    let _ = std::fs::write("/proc/self/comm", "thepia\n");

    #[cfg(unix)]
    {
        let Some(arg0) = std::env::args_os().next() else {
            return;
        };
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        if let Some(target) = rename_target(std::path::Path::new(&arg0), &exe) {
            use std::os::unix::process::CommandExt;
            let _ = std::process::Command::new(&target)
                .args(std::env::args_os().skip(1))
                .exec();
        }
    }
}

/// Decide whether to re-exec as the sibling `thepia` binary, and to which path. Returns `None` when
/// we were already invoked as `thepia` or no sibling `thepia` file exists next to `exe` (directly or
/// after resolving symlinks). Split from [`ensure_process_name`] so the resolution is testable without
/// the `exec` that replaces the process.
#[cfg(unix)]
fn rename_target(arg0: &std::path::Path, exe: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    if arg0.file_name().and_then(|s| s.to_str()) == Some("thepia") {
        return None;
    }
    let sibling = |dir: &std::path::Path| -> Option<PathBuf> {
        let p = dir.join("thepia");
        p.is_file().then_some(p)
    };
    exe.parent()
        .and_then(sibling)
        .or_else(|| sibling(exe.canonicalize().ok()?.parent()?))
}

#[cfg(all(test, unix))]
mod rename_target_tests {
    use super::rename_target;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("the-rename-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn already_invoked_as_thepia_needs_no_reexec() {
        let dir = tmp("noop");
        fs::write(dir.join("thepia"), b"x").unwrap();
        // Even with a sibling present, arg0 == thepia short-circuits to None.
        assert_eq!(
            rename_target(Path::new("/usr/bin/thepia"), &dir.join("thepia")),
            None
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_sibling_thepia_next_to_exe() {
        let dir = tmp("sibling");
        let thepia = dir.join("thepia");
        fs::write(&thepia, b"x").unwrap();
        // Invoked as `the`, exe lives beside a real `thepia` file.
        assert_eq!(
            rename_target(Path::new("the"), &dir.join("the")),
            Some(thepia)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_sibling_means_no_reexec() {
        let dir = tmp("absent");
        // `the` with no `thepia` beside it (and no resolvable symlink target) -> None.
        assert_eq!(rename_target(Path::new("th"), &dir.join("th")), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_sibling_thepia_after_canonicalizing_a_symlinked_exe() {
        // exe is a symlink in a dir with no `thepia`; its canonical target's dir holds `thepia`. This
        // exercises the canonicalize fallback (the second arm of `or_else`).
        let dir = tmp("canon");
        let real = dir.join("real");
        fs::create_dir_all(&real).unwrap();
        let thepia = real.join("thepia");
        fs::write(&thepia, b"x").unwrap();
        fs::write(real.join("the"), b"x").unwrap();
        let exe = dir.join("the");
        std::os::unix::fs::symlink(real.join("the"), &exe).unwrap();
        assert_eq!(
            rename_target(Path::new("the"), &exe),
            Some(real.canonicalize().unwrap().join("thepia"))
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
