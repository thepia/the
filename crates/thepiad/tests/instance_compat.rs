//! Daemon instance-strategy compatibility (ADR-0008 invariant #5): `thepiad --lsp` (the transient,
//! editor-spawned stdio language server) MUST NOT bind the control socket or the single-instance lock.
//! That is what lets a fallback editor server coexist with the resident singleton daemon without
//! contention. This guards against a future change routing `--lsp` through `run_daemon`/`socket::bind`.

use std::process::{Command, Stdio};

#[test]
fn lsp_mode_does_not_bind_the_control_socket() {
    let dir = std::env::temp_dir().join(format!("thepiad-compat-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let probe = dir.join("probe.sock");

    // `--lsp` ignores `--socket` (it goes straight to the stdio server); we pass a probe path so that if
    // it ever DID bind, the socket file would appear here and fail the test.
    let mut child = Command::new(env!("CARGO_BIN_EXE_thepiad"))
        .args(["--lsp", "--socket", probe.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn thepiad --lsp");

    // Closing stdin is EOF, so the stdio LSP loop exits cleanly without us sending any messages.
    drop(child.stdin.take());
    let status = child.wait().expect("wait for thepiad --lsp");
    assert!(
        status.success(),
        "thepiad --lsp should exit cleanly on stdin EOF"
    );

    // The single-instance control socket must never have been created by the `--lsp` path.
    assert!(
        !probe.exists(),
        "`thepiad --lsp` must not bind the control socket ({}) — ADR-0008 invariant #5",
        probe.display()
    );
    let _ = std::fs::remove_dir_all(&dir);
}
