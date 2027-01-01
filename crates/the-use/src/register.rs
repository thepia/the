//! Registering the app on the machine (SPEC-0001 `IDN1`, `USE8`): what a bare `use` and `use +x` do
//! before any subject, and without attention from the user. It is not a subject: it cannot be
//! disabled and it adds no feature.
//!
//! Each task is a row in [`STEPS`]. A task that fails is reported and does not stop the others. A task
//! says something only when it changed something.

use std::io::Write;
use std::path::{Path, PathBuf};

use command::diag::Diagnostic;

use crate::install::{self, Outcome};
use crate::{SubjectOutcome, UseContext, UseEnv, which};

/// The daemon registration installs beside the CLI, when there is one to install.
pub(crate) const DAEMON: &str = "thepiad";

/// Marks the line added to a shell profile.
const PATH_MARKER: &str = "# added by thepia use";

struct Step {
    id: &'static str,
    run: fn(&UseEnv, &UseContext, &mut SubjectOutcome) -> std::io::Result<()>,
}

/// In order: the config location comes first so later writes go through the link.
const STEPS: &[Step] = &[
    Step {
        id: "config",
        run: config,
    },
    Step {
        id: "binaries",
        run: binaries,
    },
    Step {
        id: "path",
        run: path,
    },
    Step {
        id: "service",
        run: service,
    },
];

/// Run every registration task. A host that registers more calls this and adds to the outcome.
pub fn register(env: &UseEnv, cx: &UseContext) -> SubjectOutcome {
    let mut outcome = SubjectOutcome::new();
    for step in STEPS {
        if let Err(e) = (step.run)(env, cx, &mut outcome) {
            outcome.notes.push(
                Diagnostic::warning(
                    "use-register",
                    format!("the `{}` registration step did not finish", step.id),
                )
                .cause(e.to_string()),
            );
        }
    }
    outcome
}

/// Keep the config in the OS location, with `~/.thepia/config.toml` as a link to it.
#[cfg(unix)]
fn config(env: &UseEnv, _: &UseContext, out: &mut SubjectOutcome) -> std::io::Result<()> {
    let Some(real) = env.os_config_path() else {
        return Ok(());
    };
    let link = env.config_path();
    let found = std::fs::symlink_metadata(&link).ok();
    match found {
        // A link is left as it is; only a missing target of our own is created.
        Some(m) if m.file_type().is_symlink() => {
            if !link.exists() && std::fs::read_link(&link)? == real {
                create_empty(&real)?;
            }
        }
        Some(_) => {
            if real.exists() {
                if real.canonicalize()? != link.canonicalize()? {
                    out.notes.push(
                        Diagnostic::warning("use-config", "there are two config files")
                            .cause(format!("{} and {}", link.display(), real.display()))
                            .help(format!(
                                "keep one as {} and remove the other, then run `use` again",
                                real.display()
                            )),
                    );
                }
                return Ok(());
            }
            create_parent(&real)?;
            std::fs::copy(&link, &real)?;
            // Swap the file for the link in one rename, so there is never a moment with neither.
            let tmp = link.with_extension("thepia-link-tmp");
            let _ = std::fs::remove_file(&tmp);
            std::os::unix::fs::symlink(&real, &tmp)?;
            std::fs::rename(&tmp, &link)?;
            out.notes.push(Diagnostic::note(
                "use-config",
                format!(
                    "moved your config to {}; {} now links to it",
                    real.display(),
                    link.display()
                ),
            ));
        }
        None => {
            if !real.exists() {
                create_empty(&real)?;
            }
            create_parent(&link)?;
            std::os::unix::fs::symlink(&real, &link)?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn config(_: &UseEnv, _: &UseContext, _: &mut SubjectOutcome) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn create_parent(path: &Path) -> std::io::Result<()> {
    path.parent().map_or(Ok(()), std::fs::create_dir_all)
}

#[cfg(unix)]
fn create_empty(path: &Path) -> std::io::Result<()> {
    create_parent(path)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map(drop)
}

/// A `thepiad` to install from, other than the installed one: beside the running executable (the two
/// are distributed together), else on `$PATH`.
pub(crate) fn daemon_source(env: &UseEnv) -> Option<PathBuf> {
    let dest = env.bin_dir().join(DAEMON);
    if let Some(exe) = env.exe()
        && let Some(sibling) = exe.parent().map(|d| d.join(DAEMON))
        && sibling.is_file()
        && sibling != dest
    {
        return Some(sibling);
    }
    which(DAEMON).filter(|p| *p != dest)
}

/// Put the running CLI under all its names, and `thepiad`, in `~/.thepia/bin` (SPEC-0007 `INS7`).
/// `thepia` is the version-aware install; `the` and `th` mirror it, so a stale alias cannot shadow it.
fn binaries(env: &UseEnv, _: &UseContext, out: &mut SubjectOutcome) -> std::io::Result<()> {
    let Some(exe) = env.exe() else {
        return Ok(());
    };
    let mut installed = Vec::new();
    let canonical = env.bin_dir().join("thepia");
    if exe != canonical && !matches!(install::ensure(exe, &canonical)?, Outcome::Kept { .. }) {
        installed.push("thepia");
    }
    for alias in ["the", "th"] {
        let dest = env.bin_dir().join(alias);
        if exe != dest && canonical.is_file() {
            let missing = !dest.exists();
            install::mirror(&canonical, &dest)?;
            if missing {
                installed.push(alias);
            }
        }
    }
    if let Some(source) = daemon_source(env) {
        let dest = env.bin_dir().join(DAEMON);
        if !matches!(install::ensure(&source, &dest)?, Outcome::Kept { .. }) {
            installed.push(DAEMON);
        }
    }
    if !installed.is_empty() {
        out.notes.push(Diagnostic::note(
            "use-binaries",
            format!(
                "installed {} to {}",
                installed.join(", "),
                env.bin_dir().display()
            ),
        ));
    }
    Ok(())
}

/// Put `~/.thepia/bin` on `PATH` with one marked line in the shell's profile.
fn path(env: &UseEnv, _: &UseContext, out: &mut SubjectOutcome) -> std::io::Result<()> {
    let bin = env.bin_dir();
    // The release's folder is the one on PATH, so a tracked build adds none.
    if env.track().is_some() || !bin.is_dir() || env.on_path(&bin) {
        return Ok(());
    }
    let Some(shell) = env.shell() else {
        return Ok(());
    };
    let posix = format!("export PATH=\"$HOME/.thepia/bin:$PATH\" {PATH_MARKER}");
    let (profile, line) = match shell {
        "zsh" => (env.zsh_dir().join(".zshrc"), posix),
        "bash" => {
            // A login shell on macOS reads `.bash_profile`; creating one would hide `.profile`.
            let name = if !cfg!(target_os = "macos") {
                ".bashrc"
            } else if env.home().join(".bash_profile").is_file() {
                ".bash_profile"
            } else {
                ".profile"
            };
            (env.home().join(name), posix)
        }
        "fish" => (
            env.home().join(".config/fish/conf.d/thepia.fish"),
            format!("fish_add_path \"$HOME/.thepia/bin\" {PATH_MARKER}"),
        ),
        other => {
            out.notes.push(
                Diagnostic::warning("use-path", format!("{} is not on PATH", bin.display()))
                    .cause(format!("`{other}` has no profile this command knows"))
                    .help("add the folder to PATH in your shell's profile"),
            );
            return Ok(());
        }
    };
    let text = match std::fs::read_to_string(&profile) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    if text.contains(".thepia/bin") {
        return Ok(());
    }
    if let Some(dir) = profile.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let gap = if text.is_empty() || text.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&profile)?;
    writeln!(file, "{gap}{line}")?;
    out.notes.push(
        Diagnostic::note(
            "use-path",
            format!("added {} to PATH in {}", bin.display(), profile.display()),
        )
        .help("open a new shell to pick it up"),
    );
    Ok(())
}

/// Run `thepiad` as a systemd `--user` service (WORK-0055). On macOS the launchd registration lives in
/// the private variant, so there is nothing to do here.
#[cfg(target_os = "linux")]
fn service(env: &UseEnv, cx: &UseContext, out: &mut SubjectOutcome) -> std::io::Result<()> {
    let daemon = env.bin_dir().join(DAEMON);
    // The unit has one name, so a tracked build would take over the release's: its host registers it.
    if env.track().is_some() || !env.manage_services() || !daemon.is_file() {
        return Ok(());
    }
    let plan = crate::service::plan(env.home(), &daemon);
    let current =
        std::fs::read_to_string(&plan.unit_path).is_ok_and(|text| text == plan.unit_contents);
    match crate::service::apply(env.home(), &daemon, cx.attention) {
        Ok(_) if current => {}
        Ok(reg) => {
            let linger = if reg.lingering {
                " and lingering (runs without an active login session)"
            } else {
                " (enable lingering with `loginctl enable-linger` to run without a login session)"
            };
            out.notes.push(Diagnostic::note(
                "use-service",
                format!(
                    "registered thepiad as a systemd --user service at {}; enabled, started{linger}",
                    reg.unit_path.display()
                ),
            ));
        }
        Err(e) => out.notes.push(
            Diagnostic::warning(
                "use-service",
                "could not register the thepiad systemd --user service",
            )
            .cause(e)
            .help("the binaries are usable regardless; a container or a non-systemd distro has no user manager"),
        ),
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn service(_: &UseEnv, _: &UseContext, _: &mut SubjectOutcome) -> std::io::Result<()> {
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn temp_env(tag: &str) -> UseEnv {
        let home =
            std::env::temp_dir().join(format!("the-use-register-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        UseEnv::at(home)
    }

    fn run(env: &UseEnv) -> Vec<String> {
        register(env, &UseContext::default())
            .notes
            .iter()
            .map(|n| n.code.to_string())
            .collect()
    }

    fn is_link_to_os_config(env: &UseEnv) -> bool {
        std::fs::read_link(env.config_path()).ok() == env.os_config_path()
    }

    #[test]
    fn a_new_machine_gets_the_config_in_the_os_location() {
        let env = temp_env("new");
        assert!(run(&env).is_empty());
        assert!(env.os_config_path().unwrap().is_file());
        assert!(is_link_to_os_config(&env));
        // A write through the link keeps the link.
        env.set_enabled("vscode", true).unwrap();
        assert!(is_link_to_os_config(&env));
        assert_eq!(env.enabled_subjects(), ["vscode"]);
    }

    #[test]
    fn an_existing_config_moves_and_keeps_its_contents() {
        let env = temp_env("move");
        std::fs::create_dir_all(env.thepia_dir()).unwrap();
        std::fs::write(env.config_path(), "# mine\n").unwrap();
        assert_eq!(run(&env), ["use-config".to_string()]);
        assert!(is_link_to_os_config(&env));
        assert_eq!(
            std::fs::read_to_string(env.os_config_path().unwrap()).unwrap(),
            "# mine\n"
        );
        assert!(run(&env).is_empty(), "a second run changes nothing");
    }

    #[test]
    fn two_config_files_are_reported_and_both_kept() {
        let env = temp_env("two");
        let real = env.os_config_path().unwrap();
        std::fs::create_dir_all(env.thepia_dir()).unwrap();
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(env.config_path(), "a").unwrap();
        std::fs::write(&real, "b").unwrap();
        assert_eq!(run(&env), ["use-config".to_string()]);
        assert_eq!(std::fs::read_to_string(env.config_path()).unwrap(), "a");
        assert_eq!(std::fs::read_to_string(real).unwrap(), "b");
    }

    #[test]
    fn the_cli_is_installed_under_all_names_and_put_on_path_once() {
        let env = temp_env("bin");
        let exe = env.home().join("build/thepia");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "#!/bin/sh\necho thepia 1.0.0\n").unwrap();
        std::fs::write(env.home().join(".zshrc"), "alias x=y").unwrap();
        let env = env.with_exe(&exe).with_shell("zsh");

        let codes = run(&env);
        assert!(codes.iter().any(|c| c == "use-binaries") && codes.iter().any(|c| c == "use-path"));
        for name in ["thepia", "the", "th"] {
            assert!(env.bin_dir().join(name).is_file(), "{name}");
        }
        assert!(run(&env).is_empty(), "a second run changes nothing");
        let profile = std::fs::read_to_string(env.home().join(".zshrc")).unwrap();
        assert!(profile.starts_with("alias x=y\nexport PATH="), "{profile}");
        assert_eq!(profile.matches(".thepia/bin").count(), 1);
    }

    /// SPEC-0007 `INS7`: a stale `thepia` symlink into an old app bundle is replaced, never written
    /// through, so `the proxy lsp` re-execs current code.
    #[test]
    fn a_stale_thepia_symlink_is_replaced_not_written_through() {
        use std::os::unix::fs::PermissionsExt;
        let env = temp_env("stale");
        let script = |path: &Path, version: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("#!/bin/sh\necho \"thepia {version}\"\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let exe = env.home().join("dist/thepia");
        let old = env.home().join("OldApp.bin");
        script(&exe, "0.6.0");
        script(&old, "0.2.0");
        std::fs::create_dir_all(env.bin_dir()).unwrap();
        let installed = env.bin_dir().join("thepia");
        std::os::unix::fs::symlink(&old, &installed).unwrap();

        run(&env.clone().with_exe(&exe));

        assert!(!std::fs::symlink_metadata(&installed).unwrap().is_symlink());
        assert_eq!(
            std::fs::read(&installed).unwrap(),
            std::fs::read(&exe).unwrap()
        );
        assert!(std::fs::read_to_string(&old).unwrap().contains("0.2.0"));
    }

    #[test]
    fn a_tracked_build_keeps_to_its_own_folders_and_off_path() {
        let release = temp_env("track");
        let exe = release.home().join("build/thepia");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "#!/bin/sh\necho thepia 1.0.0\n").unwrap();
        let env = release
            .clone()
            .with_exe(&exe)
            .with_shell("zsh")
            .with_track("dev");

        run(&env);

        assert!(env.home().join(".thepia.dev/bin/thepia").is_file());
        assert!(is_link_to_os_config(&env));
        assert!(
            env.os_config_path()
                .unwrap()
                .parent()
                .unwrap()
                .to_string_lossy()
                .ends_with(".dev")
        );
        assert!(!release.thepia_dir().exists(), "the release is untouched");
        assert!(!env.home().join(".zshrc").exists(), "PATH is left alone");
        assert!(release.with_track("").track().is_none());
    }

    #[test]
    fn registration_enables_nothing() {
        let env = temp_env("nothing");
        run(&env);
        assert!(env.enabled_subjects().is_empty());
    }
}
