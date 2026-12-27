//! Autostart end to end (SPEC-0009 CFG6). With **no** daemon pre-started, invoking a daemon-provided
//! command (`the config …`) brings thepiad up on demand (the built-in detached-spawn launcher), so the
//! command enters the grammar and runs. And the gate: `THEPIA_NO_AUTOSTART` keeps the daemon down, so
//! the command stays honestly absent. Implementation-agnostic about *how* the daemon starts; it asserts
//! only the observable behavior.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn the_bin() -> &'static str {
    env!("CARGO_BIN_EXE_thepia")
}

/// The sibling `thepiad` (autostart resolves it next to the `the` binary); build it if absent.
fn ensure_thepiad_built() {
    let sibling = Path::new(the_bin()).with_file_name("thepiad");
    if sibling.exists() {
        return;
    }
    let ok = Command::new(env!("CARGO"))
        .args(["build", "-p", "thepiad", "--bin", "thepiad"])
        .status()
        .expect("spawn cargo build thepiad")
        .success();
    assert!(ok, "could not build the thepiad binary for the test");
}

/// An isolated run: a private socket + config file + a private `$HOME` (so the user-home bootstrap read
/// is our temp dir, never the developer's real `~/.thepia`). No daemon is started by the harness: the
/// point is that the command itself brings one up (or not, when gated).
struct Run {
    dir: PathBuf,
    socket: PathBuf,
    config: PathBuf,
    home: PathBuf,
}

impl Run {
    fn new(tag: &str) -> Self {
        ensure_thepiad_built();
        let dir = std::env::temp_dir().join(format!("the-autostart-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        Run {
            socket: dir.join("thepiad.sock"),
            config: dir.join("config.toml"),
            home,
            dir,
        }
    }

    /// Run `the <args>` against this isolated socket/config/home. `extra` adds env (e.g. the gate).
    fn the(&self, args: &[&str], extra: &[(&str, &str)]) -> Output {
        let mut cmd = Command::new(the_bin());
        cmd.args(args)
            .env("THEPIA_DAEMON_SOCKET", &self.socket)
            .env("THEPIA_CONFIG_FILE", &self.config)
            .env("HOME", &self.home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("ZDOTDIR");
        for (k, v) in extra {
            cmd.env(k, v);
        }
        cmd.output().expect("run thepia")
    }

    fn reachable(&self) -> bool {
        std::os::unix::net::UnixStream::connect(&self.socket).is_ok()
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.the(&["doctor", "daemon", "stop"], &[]);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[test]
fn a_daemon_command_autostarts_the_daemon_when_none_is_running() {
    let run = Run::new("on");
    assert!(!run.reachable(), "precondition: no daemon running yet");

    // `the config` is daemon-provided; with no daemon, it would be an unknown subcommand. Autostart
    // must bring thepiad up so the command is surfaced and runs.
    let set = run.the(&["config", "set", "track", "work"], &[]);
    assert!(
        set.status.success(),
        "config set should succeed after autostart: {}",
        String::from_utf8_lossy(&set.stderr)
    );
    assert!(
        run.reachable(),
        "the daemon must be running after autostart"
    );

    let get = run.the(&["config", "get", "track"], &[]);
    assert!(get.status.success(), "get after autostart");
    assert_eq!(stdout(&get), "work");
}

#[test]
fn the_use_run_tier_autostarts_the_hub_via_ensure_setup() {
    // `the use <path>` is an auto-setup trigger (SPEC-0009 CAP10): it must bring the hub up rather than
    // dead-ending on "thepiad is not running". /bin/echo is not a thepia daemon, so the command still
    // fails — but at the SNIFF stage ("not a thepia daemon"), not the no-daemon stage, and the hub is up
    // afterward, proving ensure_setup autostarted it.
    if !Path::new("/bin/echo").exists() {
        return;
    }
    let run = Run::new("run-tier");
    assert!(!run.reachable(), "precondition: no daemon running yet");

    let out = run.the(&["use", "/bin/echo"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("use-run-no-daemon"),
        "the run tier must not dead-end on a missing daemon; it autostarts one: {stderr}"
    );
    assert!(
        stderr.contains("use-run-not-daemon"),
        "with the hub up, /bin/echo fails at the sniff (not a thepia daemon): {stderr}"
    );
    assert!(run.reachable(), "ensure_setup must have brought the hub up");
}

#[test]
fn the_autostart_gate_keeps_the_daemon_down_and_the_command_absent() {
    let run = Run::new("gated");
    assert!(!run.reachable(), "precondition: no daemon running yet");

    // Gated off: the daemon must NOT be started, so the daemon-provided command stays absent (a clean
    // non-zero, never a silent spawn).
    let out = run.the(&["config", "get", "track"], &[("THEPIA_NO_AUTOSTART", "1")]);
    assert!(
        !out.status.success(),
        "a daemon command must fail when autostart is gated off and no daemon runs"
    );
    assert!(
        !run.reachable(),
        "the gate must prevent any daemon from being started"
    );
}
