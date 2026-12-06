//! `the config` end to end, driving the real binary (templated on `cli`'s `cli_report.rs` integration
//! style: `CARGO_BIN_EXE_*` + env-isolated temp dirs + assert on stdout and the side-effect file).
//!
//! Isolated via `THEPIA_CONFIG_FILE` (the plain config file) and `THEPIA_DAEMON_SOCKET` pointed at a
//! path with **no** daemon listening, so: reads (`get`/`list`) fall back to the direct file read (CFG4)
//! and a write (`set`) fails with a clean call-to-action. The daemon-mediated happy path for writes is
//! covered at the socket level in thepiad's `tests/socket.rs`.

use std::path::PathBuf;
use std::process::{Command, Output};

/// A fresh temp dir for one test, with a pre-written config file and a dead daemon socket path.
struct Env {
    dir: PathBuf,
    config: PathBuf,
    dead_socket: PathBuf,
}

impl Env {
    fn new(tag: &str, config_body: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("the-config-it-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        if !config_body.is_empty() {
            std::fs::write(&config, config_body).unwrap();
        }
        // A socket path that nothing listens on => the client treats the daemon as down.
        let dead_socket = dir.join("no-daemon.sock");
        Env {
            dir,
            config,
            dead_socket,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_thepia"))
            .args(args)
            .env("THEPIA_CONFIG_FILE", &self.config)
            .env("THEPIA_DAEMON_SOCKET", &self.dead_socket)
            .output()
            .expect("run thepia")
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn get_reads_the_file_directly_when_the_daemon_is_down() {
    let e = Env::new("get", "track = \"work\"\n[mesh]\nhost = true\n");

    let out = e.run(&["config", "get", "track"]);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "work");

    // A dotted key resolves too.
    let out = e.run(&["config", "get", "mesh.host"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "true");
}

#[test]
fn get_missing_key_is_a_clean_nonzero_with_empty_stdout() {
    let e = Env::new("missing", "track = \"work\"\n");
    let out = e.run(&["config", "get", "nope"]);
    assert!(!out.status.success(), "a missing key exits non-zero");
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "stdout carries no result on a miss"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("nope"),
        "stderr names the missing key"
    );
}

#[test]
fn list_reads_the_file_directly_when_the_daemon_is_down() {
    let e = Env::new("list", "track = \"work\"\n[mesh]\nhost = true\n");
    let out = e.run(&["config", "list"]);
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("track = work"), "stdout: {stdout}");
    assert!(stdout.contains("mesh.host = true"), "stdout: {stdout}");
}

#[test]
fn get_json_form_emits_a_value_object() {
    let e = Env::new("json", "track = \"work\"\n");
    let out = e.run(&["--format", "json", "config", "get", "track"]);
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "{\"value\":\"work\"}"
    );
}

#[test]
fn set_without_a_daemon_is_a_clean_call_to_action() {
    let e = Env::new("set", "");
    let out = e.run(&["config", "set", "track", "work"]);
    assert!(!out.status.success(), "a write needs the daemon");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("thepiad"),
        "stderr names the real problem (thepiad down): {stderr}"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "a failed mutation writes no stdout"
    );
    // The write did NOT happen directly (atomicity via the daemon, never a side-write).
    assert!(
        !e.config.exists()
            || !std::fs::read_to_string(&e.config)
                .unwrap()
                .contains("track"),
        "a down-daemon set must not write the file directly"
    );
}
