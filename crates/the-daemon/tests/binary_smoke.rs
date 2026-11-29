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
