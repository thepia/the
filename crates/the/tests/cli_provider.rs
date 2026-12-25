//! End-to-end provider integration (SPEC-0009 CAP10), through the real `the` + `chatd` binaries:
//! `the use <daemon>` autostarts the hub and launches the provider, which registers; then `the
//! <command>` resolves and replies, and `the use` reports the provider `running`.
//!
//! This is the regression guard for the reported inconsistency: `the use` once showed `chat` as
//! `running` while `the chat` was an "unrecognized subcommand". The invariant locked here is: **if the
//! catalog says a provider is `running`, the command resolves** — the catalog view and the
//! command-surfacing view must agree, end to end.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

fn the_bin() -> &'static str {
    env!("CARGO_BIN_EXE_thepia")
}

/// A sibling binary of `the` (target/debug/<name>); build it if absent so the test is robust alone.
fn ensure_built(name: &str) -> PathBuf {
    let p = Path::new(the_bin()).with_file_name(name);
    if !p.exists() {
        let mut args = vec!["build", "-p", name, "--bin", name];
        // chatd's binary is feature-gated (the dev-only `daemon` feature); a plain
        // `cargo build -p chatd --bin chatd` errors with "requires the features: daemon",
        // so build it with that feature on. (Other siblings like thepiad need no feature.)
        if name == "chatd" {
            args.extend(["--features", "daemon"]);
        }
        let ok = Command::new(env!("CARGO"))
            .args(&args)
            .status()
            .expect("spawn cargo build")
            .success();
        assert!(ok, "could not build {name} for the test");
    }
    p
}

/// Isolated run: private socket + config + `$HOME`, a guard that stops the daemon (reaping the launched
/// provider as an owned child) on drop.
struct Run {
    dir: PathBuf,
    socket: PathBuf,
    config: PathBuf,
    home: PathBuf,
}

impl Run {
    fn new(tag: &str) -> Self {
        ensure_built("thepiad"); // autostart resolves the sibling thepiad
        let dir = std::env::temp_dir().join(format!("the-provider-{}-{tag}", std::process::id()));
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

    fn the(&self, args: &[&str]) -> Output {
        Command::new(the_bin())
            .args(args)
            .env("THEPIA_DAEMON_SOCKET", &self.socket)
            .env("THEPIA_CONFIG_FILE", &self.config)
            .env("HOME", &self.home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("ZDOTDIR")
            // A bare `use` installs for the editors it finds; give it none.
            .env("PATH", "/usr/bin:/bin")
            .output()
            .expect("run thepia")
    }

    /// Whether `the use --format json` currently lists `chat` with STATE `running`.
    fn chat_is_running(&self) -> bool {
        let out = self.the(&["--format", "json", "use"]);
        let v: serde_json::Value = match serde_json::from_slice(&out.stdout) {
            Ok(v) => v,
            Err(_) => return false,
        };
        v.get("subjects")
            .and_then(|s| s.as_array())
            .map(|rows| {
                rows.iter().any(|r| {
                    r.get("subject").and_then(|x| x.as_str()) == Some("chat")
                        && r.get("state").and_then(|x| x.as_str()) == Some("running")
                })
            })
            .unwrap_or(false)
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = self.the(&["doctor", "daemon", "stop"]);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

// Opt-in (not in the default `cargo test --workspace` / `nix flake check`): this is a heavy end-to-end
// test that spawns a real hub + provider and, crucially, needs a `chatd` whose compile-time
// `embed_manifest!` section is intact. A clean release/sandbox build may ship a stripped or
// feature-less `chatd` (no manifest), which is an environment limitation, not a product defect, so it
// must not block the gate. Run it deliberately: `just test-provider` (builds chatd with its `daemon`
// feature first) or `cargo test -p thepia --test cli_provider -- --ignored`.
#[test]
#[ignore = "heavy e2e; needs a manifest-embedded chatd + live daemon — run via `just test-provider`"]
fn the_use_runs_a_provider_that_resolves_and_the_catalog_agrees() {
    let chatd = ensure_built("chatd");
    let run = Run::new("chat");

    // `the use <chatd>` autostarts the hub and launches chatd as a supervised child.
    let up = run.the(&["use", &chatd.to_string_lossy()]);
    let up_err = String::from_utf8_lossy(&up.stderr);
    assert!(
        up.status.success() || up_err.contains("now available"),
        "the use <chatd> should launch the provider: {up_err}"
    );

    // chatd connects + registers asynchronously; wait until the catalog reports it running.
    let mut running = false;
    for _ in 0..50 {
        if run.chat_is_running() {
            running = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        running,
        "the use must report `chat` running once chatd registers"
    );

    // The invariant: a provider the catalog calls `running` MUST resolve as a command (never the
    // "unrecognized subcommand" inconsistency) and reply.
    let chat = run.the(&["chat", "hello"]);
    let chat_err = String::from_utf8_lossy(&chat.stderr);
    assert!(
        !chat_err.contains("unrecognized subcommand"),
        "`the chat` must resolve when the catalog says chat is running: {chat_err}"
    );
    assert!(
        chat.status.success(),
        "`the chat hello` should succeed: {chat_err}"
    );
    assert!(
        !stdout(&chat).is_empty(),
        "the provider replies on stdout, got empty"
    );
}
