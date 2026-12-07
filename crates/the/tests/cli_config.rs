//! `the config` end to end — an **implementation-agnostic** integration test. It stands up a real
//! running system (a thepiad on an isolated socket, via the normal `the doctor daemon start`) and
//! asserts the **observable behavior** of `the config set|get|list|unset` through the binary. It makes
//! no assumption about *where* config is implemented (compiled-in command, daemon-provided command,
//! file, …) — only that the command works end to end. The same assertions must hold however config is
//! wired, so this test is the stable contract across moving config into the daemon.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn the_bin() -> &'static str {
    env!("CARGO_BIN_EXE_thepia")
}

/// The sibling `thepiad` next to the `the` binary; build it if absent so `the doctor daemon start` can
/// spawn it. (Under a full `cargo test --workspace` it is already built; this makes the test robust when
/// run alone.)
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

/// An isolated run: a private daemon socket + config file, and a guard that stops the daemon and
/// cleans up even if an assertion panics.
struct Run {
    dir: PathBuf,
    socket: PathBuf,
    config: PathBuf,
}

impl Run {
    fn start(tag: &str) -> Self {
        ensure_thepiad_built();
        let dir = std::env::temp_dir().join(format!("the-config-it-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let run = Run {
            socket: dir.join("thepiad.sock"),
            config: dir.join("config.toml"),
            dir,
        };
        let up = run.the(&["doctor", "daemon", "start"]);
        assert!(
            up.status.success(),
            "daemon must start: {}",
            String::from_utf8_lossy(&up.stderr)
        );
        run
    }

    /// Run `the <args>` against this isolated daemon + config.
    fn the(&self, args: &[&str]) -> Output {
        Command::new(the_bin())
            .args(args)
            .env("THEPIA_DAEMON_SOCKET", &self.socket)
            .env("THEPIA_CONFIG_FILE", &self.config)
            .output()
            .expect("run thepia")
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

#[test]
fn config_set_get_list_unset_round_trips_end_to_end() {
    let run = Run::start("roundtrip");

    // set -> succeeds
    let set = run.the(&["config", "set", "track", "work"]);
    assert!(
        set.status.success(),
        "set: {}",
        String::from_utf8_lossy(&set.stderr)
    );

    // get -> the value on stdout
    let get = run.the(&["config", "get", "track"]);
    assert!(get.status.success(), "get should succeed");
    assert_eq!(stdout(&get), "work");

    // a dotted key round-trips too
    assert!(
        run.the(&["config", "set", "mesh.host", "true"])
            .status
            .success()
    );
    assert_eq!(stdout(&run.the(&["config", "get", "mesh.host"])), "true");

    // list -> shows both keys
    let list = stdout(&run.the(&["config", "list"]));
    assert!(list.contains("track"), "list shows track: {list}");
    assert!(list.contains("mesh.host"), "list shows mesh.host: {list}");

    // unset -> removes it; a later get is a clean non-zero with empty stdout
    assert!(run.the(&["config", "unset", "track"]).status.success());
    let gone = run.the(&["config", "get", "track"]);
    assert!(!gone.status.success(), "a removed key reads back non-zero");
    assert!(
        stdout(&gone).is_empty(),
        "a missing key writes no result to stdout"
    );
}
