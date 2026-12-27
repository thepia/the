//! Linux systemd `--user` service registration for `thepiad` (WORK-0055).
//!
//! On macOS, `thepiad` is registered with launchd so it is resident and auto-started; that path lives
//! in `cli`. Linux has no launchd, so `thepia use` registers `thepiad` as a per-user **systemd
//! `--user` service** (the LaunchAgent equivalent: per-user, no root). Installing a thepiad-backed
//! subject (the language server) therefore leaves `thepiad` a **managed, always-available** daemon:
//! started at login, restarted on crash, running without an active session (lingering).
//!
//! The capability is split so it is testable off-Linux and without touching the real session:
//!
//! - [`unit_path`] / [`unit_contents`] / [`plan`] are **pure** — any platform unit-tests the unit-file
//!   location and content (the structure) and the exact commands (ship-the-check).
//! - [`apply`] / [`unregister`] are **side-effecting and Linux-only** — they write the unit and drive
//!   `systemctl --user` / `loginctl`. They run only on a real Linux install.
//!
//! Registration is **best-effort**: a systemd that is absent or refuses (a container, no user session,
//! a non-systemd distro) downgrades to a warning, never a failed install. This mirrors `cli`'s
//! start-on-use being non-blocking.

use std::path::{Path, PathBuf};

/// The systemd user unit file name for `thepiad`.
pub const UNIT_NAME: &str = "thepiad.service";

/// The user unit path under `home`: `~/.config/systemd/user/thepiad.service` (the per-user location
/// systemd reads for `--user` services).
pub fn unit_path(home: &Path) -> PathBuf {
    home.join(".config")
        .join("systemd")
        .join("user")
        .join(UNIT_NAME)
}

/// The systemd `--user` unit content for a `thepiad` installed at `exec`. `Restart=on-failure` is the
/// crash-restart the macOS launchd `KeepAlive` provides; `WantedBy=default.target` + lingering (applied
/// separately) is the `RunAtLoad` + session-independent equivalent.
pub fn unit_contents(exec: &Path) -> String {
    format!(
        "[Unit]\n\
         Description=Thepia communications-hub daemon (thepiad)\n\
         Documentation=https://thepia.com\n\
         After=default.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec}\n\
         Restart=on-failure\n\
         RestartSec=2\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        exec = exec.display()
    )
}

/// One command in the registration plan: the program and its arguments.
pub type Cmd = (String, Vec<String>);

/// The planned registration: where the unit is written, what it contains, and the exact commands that
/// enable it. Pure data so the whole plan is inspectable and unit-testable without running anything,
/// and the single source of truth [`apply`] consumes (no inline command re-listing that could drift).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// `~/.config/systemd/user/thepiad.service`.
    pub unit_path: PathBuf,
    /// The unit file content to write.
    pub unit_contents: String,
    /// Required commands, run in order after writing the unit; a failure of any is fatal (the service
    /// is not registered): reload the user manager, then enable + start the service.
    pub enable: Vec<Cmd>,
    /// Best-effort command enabling lingering so the service runs without an active login session; a
    /// failure is non-fatal (it can need privileges), it only means "no service without a login".
    pub linger: Cmd,
}

/// Compute the registration [`Plan`] for a `thepiad` at `exec`, writing its unit under `home`.
pub fn plan(home: &Path, exec: &Path) -> Plan {
    let cmd =
        |p: &str, a: &[&str]| -> Cmd { (p.to_string(), a.iter().map(|s| s.to_string()).collect()) };
    Plan {
        unit_path: unit_path(home),
        unit_contents: unit_contents(exec),
        enable: vec![
            cmd("systemctl", &["--user", "daemon-reload"]),
            cmd("systemctl", &["--user", "enable", "--now", UNIT_NAME]),
        ],
        linger: cmd("loginctl", &["enable-linger"]),
    }
}

/// What [`apply`] achieved, for honest reporting.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    /// The service was enabled and started.
    pub unit_path: PathBuf,
    /// Lingering was enabled (the service survives logout). Best-effort: `loginctl enable-linger` can
    /// need privileges, so this may be `false` while the service is still enabled for the session.
    pub lingering: bool,
}

/// Write the user unit and register the service (Linux only). Best-effort for lingering; a failure to
/// write the unit, reload, or enable is a hard error (returned as a string the caller renders as a
/// warning). Idempotent: `enable --now` on an already-enabled unit is a no-op.
#[cfg(target_os = "linux")]
pub fn apply(home: &Path, exec: &Path, attention: bool) -> Result<Registration, String> {
    use std::fs;

    let p = plan(home, exec);
    if let Some(dir) = p.unit_path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    }
    fs::write(&p.unit_path, &p.unit_contents)
        .map_err(|e| format!("write {}: {e}", p.unit_path.display()))?;

    for (prog, args) in &p.enable {
        run(prog, args)?;
    }
    // Lingering may require elevated privileges; its absence only means "no service without a login
    // session", not a failed registration, so it never fails the whole operation.
    let mut linger = p.linger.1.clone();
    if !attention {
        // Never raise a password prompt from a bare `use`.
        linger.insert(0, "--no-ask-password".to_string());
    }
    let lingering = run(&p.linger.0, &linger).is_ok();

    Ok(Registration {
        unit_path: p.unit_path,
        lingering,
    })
}

/// Disable and stop the user service (Linux only), leaving the unit file in place. Best-effort: a
/// `disable --now` on an absent/already-disabled unit is not treated as an error.
#[cfg(target_os = "linux")]
pub fn unregister() -> Result<(), String> {
    // Not fatal if the unit is already gone; the caller just reports that management stopped.
    let _ = run("systemctl", &["--user", "disable", "--now", UNIT_NAME]);
    Ok(())
}

/// Run a command, mapping a non-zero exit (or a spawn failure) to a one-line error. Generic over the
/// argument type so both the plan's `Vec<String>` and `&str` literals pass. Linux-only: the only
/// callers are [`apply`] / [`unregister`].
#[cfg(target_os = "linux")]
fn run<S: AsRef<std::ffi::OsStr>>(cmd: &str, args: &[S]) -> Result<(), String> {
    let out = std::process::Command::new(cmd)
        .args(args)
        .output()
        .map_err(|e| format!("{cmd}: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let argline: Vec<String> = args
        .iter()
        .map(|a| a.as_ref().to_string_lossy().into_owned())
        .collect();
    Err(format!("{cmd} {}: {}", argline.join(" "), err.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_path_is_the_per_user_systemd_location() {
        let p = unit_path(Path::new("/home/me"));
        assert_eq!(
            p,
            PathBuf::from("/home/me/.config/systemd/user/thepiad.service")
        );
    }

    #[test]
    fn unit_contents_carry_the_required_directives() {
        let u = unit_contents(Path::new("/home/me/.thepia/bin/thepiad"));
        // The structure this unit must have (ship-the-check): a typed service that runs the installed
        // binary, restarts on crash, and installs into the login target.
        assert!(u.contains("ExecStart=/home/me/.thepia/bin/thepiad"));
        assert!(u.contains("Type=simple"));
        assert!(u.contains("Restart=on-failure"));
        assert!(u.contains("WantedBy=default.target"));
        assert!(u.contains("Description=Thepia communications-hub daemon (thepiad)"));
    }

    #[test]
    fn plan_lists_the_unit_and_the_enable_commands_in_order() {
        let p = plan(
            Path::new("/home/me"),
            Path::new("/home/me/.thepia/bin/thepiad"),
        );
        assert_eq!(
            p.unit_path,
            PathBuf::from("/home/me/.config/systemd/user/thepiad.service")
        );
        // Required steps, in order: reload the user manager, then enable + start.
        let names: Vec<&str> = p.enable.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(names, vec!["systemctl", "systemctl"]);
        assert_eq!(p.enable[0].1, vec!["--user", "daemon-reload"]);
        assert_eq!(p.enable[1].1, vec!["--user", "enable", "--now", UNIT_NAME]);
        // Lingering (best-effort) makes it session-independent (the RunAtLoad equivalent).
        assert_eq!(
            p.linger,
            ("loginctl".to_string(), vec!["enable-linger".to_string()])
        );
    }
}
