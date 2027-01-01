//! End-to-end test for the `use claude` / `use gemini` subjects: granting and revoking the shared
//! source's read access in the real assistant settings files, run against a throwaway HOME.
//!
//! The subjects run **in thepiad** now (SPEC-0007 SUBJ6): `the use +claude` autostarts the hub (CFG6,
//! via the `use` setup hook) and routes the `activate` there, so this drives a real autostarted thepiad
//! on an isolated socket, not client-side execution. The harness mirrors `cli_autostart.rs`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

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

/// An isolated run: a private socket + config file + `$HOME` (so the subjects act on our throwaway config,
/// never the developer's real `~`), and the shared source at `$HOME/.agents`. The `use` command autostarts
/// thepiad on this socket; `Drop` stops it gracefully (never a hard kill, the daemon-lifecycle rule).
struct Run {
    dir: PathBuf,
    socket: PathBuf,
    config: PathBuf,
    home: PathBuf,
    source: PathBuf,
}

impl Run {
    fn new() -> Self {
        ensure_thepiad_built();
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "the-use-it-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        let home = dir.join("home");
        // A source repo, plus the two assistant config dirs with a pre-existing user setting each.
        fs::create_dir_all(home.join(".agents/agents")).unwrap();
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".gemini")).unwrap();
        fs::write(
            home.join(".claude/settings.json"),
            "{\"permissions\":{\"allow\":[\"Read(//tmp/**)\"]}}",
        )
        .unwrap();
        fs::write(home.join(".gemini/trustedFolders.json"), "{}").unwrap();
        let home = fs::canonicalize(&home).unwrap();
        let source = home.join(".agents");
        Run {
            socket: dir.join("thepiad.sock"),
            config: dir.join("config.toml"),
            source,
            home,
            dir,
        }
    }

    /// Run `the <args>` against this isolated socket/config/home. Autostart is left enabled so the `use`
    /// setup hook brings thepiad up; the assistant-source override is cleared so the default `$HOME/.agents`
    /// is the source.
    fn the(&self, args: &[&str]) -> Output {
        let mut c = Command::new(the_bin());
        c.args(args)
            .env("THEPIA_DAEMON_SOCKET", &self.socket)
            .env("THEPIA_CONFIG_FILE", &self.config)
            .env("HOME", &self.home)
            .current_dir(&self.home);
        for k in [
            "XDG_CONFIG_HOME",
            "THEPIA_AGENTS_SOURCE",
            "NO_COLOR",
            "ZDOTDIR",
        ] {
            c.env_remove(k);
        }
        c.output().unwrap()
    }

    fn json(&self, rel: &str) -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(self.home.join(rel)).unwrap()).unwrap()
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        // Graceful stop of the autostarted daemon (never a hard kill), then clean up the sandbox.
        let _ = self.the(&["doctor", "daemon", "stop"]);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn use_claude_and_gemini_grant_then_revoke_source_read_access() {
    let run = Run::new();
    let source = run.source.clone();

    // Grant: `use` autostarts thepiad and the subjects run there. Claude gets the directory + allow rule;
    // Gemini trusts the folder. Existing settings survive.
    let c = run.the(&["use", "+claude"]);
    assert!(
        c.status.success(),
        "use +claude: {}",
        String::from_utf8_lossy(&c.stderr)
    );
    let g = run.the(&["use", "+gemini"]);
    assert!(
        g.status.success(),
        "use +gemini: {}",
        String::from_utf8_lossy(&g.stderr)
    );

    let claude = run.json(".claude/settings.json");
    let allow = claude["permissions"]["allow"].as_array().unwrap();
    assert!(
        allow.iter().any(|v| v == "Read(//tmp/**)"),
        "existing rule preserved"
    );
    assert!(
        allow
            .iter()
            .any(|v| v.as_str() == Some(&format!("Read(/{}/**)", source.display()))),
        "source allow rule added: {allow:?}"
    );
    assert!(
        claude["permissions"]["additionalDirectories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some(&source.display().to_string()))
    );
    assert_eq!(
        run.json(".gemini/trustedFolders.json")[source.display().to_string()],
        "TRUST_FOLDER"
    );

    // Revoke: the source grant is removed, the user's own rule stays.
    assert!(run.the(&["use", "-claude"]).status.success());
    let allow = run.json(".claude/settings.json")["permissions"]["allow"]
        .as_array()
        .unwrap()
        .clone();
    assert!(allow.iter().any(|v| v == "Read(//tmp/**)"));
    assert!(
        !allow
            .iter()
            .any(|v| v.as_str() == Some(&format!("Read(/{}/**)", source.display())))
    );
}
