//! CLI-through integration test for `the doctor daemon` (SPEC-0007 DOC2): run the REAL `the` binary and
//! assert the commands are parsed, translated to daemon operations, and that the daemon reacts. This is
//! the "testing a run of the commands interpreted by translating the cli" path (vs the daemon-binary
//! lifecycle test in `thepiad`). An isolated control socket (`THEPIA_DAEMON_SOCKET`, honored by both
//! `the doctor` and the `thepiad` it spawns) keeps it off any real daemon.

#![cfg(unix)]

use std::process::Command;

fn run(sock: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_the"))
        .args(args)
        .env("THEPIA_DAEMON_SOCKET", sock)
        .output()
        .expect("run `the`")
}

#[test]
fn the_doctor_daemon_start_status_stop_translates_to_daemon_ops() {
    let dir = std::env::temp_dir().join(format!("the-doctor-it-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("thepiad.sock");

    // START: the CLI interprets `doctor daemon start`, spawns thepiad on the isolated socket.
    let start = run(&sock, &["doctor", "daemon", "start"]);
    assert!(start.status.success(), "start exit: {:?}", start.status);
    let start_out = String::from_utf8_lossy(&start.stdout);
    let start_err = String::from_utf8_lossy(&start.stderr);
    assert!(
        start_out.contains("thepiad") && start_out.contains("pid"),
        "start snapshot should show thepiad running (a pid + uptime in DETAIL):\n{start_out}"
    );
    assert!(
        start_err.contains("started thepiad"),
        "start should note it started the daemon (stderr):\n{start_err}"
    );

    // STATUS: a separate CLI run reaches the same resident daemon over the socket.
    let status = run(&sock, &["doctor", "daemon", "status"]);
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_out.contains("pid"),
        "status should show the daemon running (a pid + uptime in DETAIL):\n{status_out}"
    );
    // The snapshot reports the daemon's version (DOC1) — the resident build answered the status edge.
    assert!(
        status_out.contains(env!("CARGO_PKG_VERSION")),
        "status should report the daemon version:\n{status_out}"
    );

    // STOP: graceful shutdown over the socket; the daemon releases it.
    let stop = run(&sock, &["doctor", "daemon", "stop"]);
    let stop_out = String::from_utf8_lossy(&stop.stdout);
    assert!(
        stop_out.contains("not running"),
        "stop snapshot should show the daemon not running:\n{stop_out}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
