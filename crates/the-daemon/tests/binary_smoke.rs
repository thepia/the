//! Binary smoke tests: spawn the REAL compiled `thepiad` executable and assert it actually responds.
//!
//! These exist because every other test drives `lsp::run()` in-process over a duplex, bypassing
//! `main()` and the built binary. That left a gap where a broken/corrupt build (e.g. a bad cached
//! object producing a binary that does not match the source) shipped with a fully green suite: the
//! binary hung on `--version` and never answered `initialize`, yet no test spawned it to notice.
//! A test that runs `CARGO_BIN_EXE_thepiad` closes that gap — it fails if the binary cannot run.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

#[cfg(unix)]
use std::path::Path;

/// `thepiad --version` must print the version and exit 0, promptly. `main()` checks `--version`
/// first and only `println!`s, so a hang or empty output means the binary does not match the source.
#[test]
fn thepiad_version_prints_and_exits() {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let out = Command::new(env!("CARGO_BIN_EXE_thepiad"))
            .arg("--version")
            .output();
        let _ = tx.send(out);
    });
    let out = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("`thepiad --version` did not finish within 10s (the binary hangs at startup)")
        .expect("failed to spawn thepiad");
    assert!(
        out.status.success(),
        "--version should exit 0, got {:?}",
        out.status
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("thepiad"),
        "--version stdout should contain the version, got: {stdout:?}"
    );
}

/// `thepiad --lsp` must answer an `initialize` request with a framed LSP response, promptly. This is
/// the end-to-end proof the shipped binary serves the language server (the in-process `run()` tests
/// cannot catch a binary that does not start).
#[test]
fn thepiad_lsp_answers_initialize() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_thepiad"))
        .arg("--lsp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn thepiad --lsp");

    let body = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#;
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
        .unwrap();
    stdin.write_all(body).unwrap();
    stdin.flush().unwrap();

    let mut stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        // Accumulate across reads: a pipe read returns only what is currently available, so the
        // header frame and the JSON body commonly arrive in separate reads. Keep reading until the
        // full `Content-Length` body is in hand (or the stream ends), then send the whole frame.
        let mut acc = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let n = match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            acc.extend_from_slice(&buf[..n]);
            if let Some(hdr_end) = acc.windows(4).position(|w| w == b"\r\n\r\n") {
                let header = String::from_utf8_lossy(&acc[..hdr_end]);
                let len = header
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok());
                if let Some(len) = len
                    && acc.len() >= hdr_end + 4 + len
                {
                    break;
                }
            }
        }
        let _ = tx.send(acc);
    });

    let reply = rx.recv_timeout(Duration::from_secs(10));
    let _ = child.kill();
    let _ = child.wait(); // reap the child so no zombie is left behind
    let bytes = reply.expect("`thepiad --lsp` did not answer `initialize` within 10s (it hung)");
    let s = String::from_utf8_lossy(&bytes);
    assert!(
        s.contains("Content-Length"),
        "expected a framed LSP reply, got: {s:?}"
    );
    assert!(
        s.contains("\"id\":1") || s.contains("capabilities"),
        "expected the initialize result, got: {s:?}"
    );
}

// ---- daemon lifecycle: start / restart / stop against the real binary ----

/// Spawn the real `thepiad` daemon listening on `sock` (stdio silenced). It runs foreground (no
/// self-daemonize), so the returned child IS the daemon and can be waited on / reaped.
#[cfg(unix)]
fn spawn_daemon(sock: &Path) -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_thepiad"))
        .arg("--socket")
        .arg(sock)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn thepiad daemon")
}

/// Send one framed JSON request (4-byte big-endian length + body) to the control socket and return the
/// framed reply as a string. `None` if it cannot connect or read a reply.
#[cfg(unix)]
fn send_recv(sock: &Path, req: &str) -> Option<String> {
    use std::os::unix::net::UnixStream;
    let mut s = UnixStream::connect(sock).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let body = req.as_bytes();
    s.write_all(&(body.len() as u32).to_be_bytes()).ok()?;
    s.write_all(body).ok()?;
    s.flush().ok()?;
    let mut len_buf = [0u8; 4];
    s.read_exact(&mut len_buf).ok()?;
    let len = u32::from_be_bytes(len_buf) as usize;
    let mut resp = vec![0u8; len];
    s.read_exact(&mut resp).ok()?;
    String::from_utf8(resp).ok()
}

/// Poll until the socket is connectable (`up = true`) or no longer connectable (`up = false`), up to ~5s.
#[cfg(unix)]
fn wait_socket(sock: &Path, up: bool) -> bool {
    use std::os::unix::net::UnixStream;
    for _ in 0..100 {
        if UnixStream::connect(sock).is_ok() == up {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    UnixStream::connect(sock).is_ok() == up
}

/// The full lifecycle on the shipped binary: START (listens, reports its version + build-id over
/// `status`, writes the singleton pidfile), a second start is REFUSED by the singleton, RESTART (the
/// `shutdown` edge stops it, then a fresh start serves again), and STOP (graceful shutdown releases the
/// socket and removes the pidfile). This is the daemon analogue of `the doctor daemon start/restart/stop`.
#[cfg(unix)]
#[test]
fn thepiad_daemon_starts_restarts_and_stops() {
    let dir = std::env::temp_dir().join(format!("thepiad-lifecycle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("thepiad.sock");
    let pidf = dir.join("thepiad.pid"); // pid_path() = sock.with_extension("pid")

    // ---- START ----
    let mut d1 = spawn_daemon(&sock);
    assert!(wait_socket(&sock, true), "daemon started and is listening");
    let status = send_recv(&sock, r#"{"op":"status"}"#).expect("status reply");
    assert!(
        status.contains("\"name\":\"thepiad\""),
        "status names thepiad: {status}"
    );
    assert!(
        status.contains(&format!("\"version\":\"{}\"", env!("CARGO_PKG_VERSION"))),
        "status reports the crate version: {status}"
    );
    assert!(
        status.contains("build_id"),
        "status carries a build id: {status}"
    );
    assert!(pidf.exists(), "singleton pidfile written on start");

    // ---- SINGLETON: a second start on the same socket is refused, first keeps serving ----
    let second = Command::new(env!("CARGO_BIN_EXE_thepiad"))
        .arg("--socket")
        .arg(&sock)
        .output()
        .expect("spawn second thepiad");
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("already running"),
        "second instance refused by the singleton: {stderr:?}"
    );
    assert!(
        send_recv(&sock, r#"{"op":"status"}"#).is_some(),
        "the first daemon still serves after the refused second start"
    );

    // ---- RESTART (graceful stop of the old, then a fresh start, as `restart` does) ----
    let ack = send_recv(&sock, r#"{"op":"shutdown"}"#).expect("shutdown ack");
    assert!(
        ack.contains("shutting down"),
        "shutdown acknowledged: {ack}"
    );
    assert!(wait_socket(&sock, false), "old daemon released the socket");
    let _ = d1.wait(); // reap the exited daemon

    let mut d2 = spawn_daemon(&sock);
    assert!(
        wait_socket(&sock, true),
        "daemon restarted and is listening again"
    );
    let status2 = send_recv(&sock, r#"{"op":"status"}"#).expect("status after restart");
    assert!(
        status2.contains("\"name\":\"thepiad\""),
        "restarted daemon answers status: {status2}"
    );

    // ---- STOP ----
    let _ = send_recv(&sock, r#"{"op":"shutdown"}"#);
    assert!(wait_socket(&sock, false), "daemon stopped on shutdown");
    let _ = d2.wait();
    assert!(!pidf.exists(), "singleton pidfile removed on graceful stop");

    let _ = std::fs::remove_dir_all(&dir);
}
