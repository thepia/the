//! End-to-end tests for `the agents` sync behavior (induction), run against a throwaway HOME so the
//! real `~/.agents` / `~/.claude` are never touched.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

/// A throwaway HOME with a source repo (`~/.agents`) and a user-scope Claude agents dir. Each test gets
/// its own, and the binary runs with HOME pinned to it (child-process env only, so tests never race on
/// the process-global environment).
struct Sandbox {
    home: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let base = std::env::temp_dir().join(format!(
            "the-agents-it-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&base);
        let home = base.join("home");
        fs::create_dir_all(home.join(".agents/agents")).unwrap();
        fs::create_dir_all(home.join(".claude/agents")).unwrap();
        Self {
            home: fs::canonicalize(&home).unwrap(),
        }
    }

    /// Write a user-scope Claude agent definition (a real file, so it classifies as stranded).
    fn claude_agent(&self, stem: &str, body: &str) -> PathBuf {
        let p = self.home.join(".claude/agents").join(format!("{stem}.md"));
        fs::write(&p, body).unwrap();
        p
    }

    fn run(&self, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_the"));
        c.args(args).env("HOME", &self.home).current_dir(&self.home);
        for k in [
            "XDG_CONFIG_HOME",
            "THEPIA_AGENTS_SOURCE",
            "THEPIA_CONFIG_FILE",
            "GOOSE_PATH_ROOT",
            "OPENCODE_CONFIG_DIR",
            "NO_COLOR",
            "CLICOLOR_FORCE",
            "FORCE_COLOR",
        ] {
            c.env_remove(k);
        }
        c.env("CLAUDE_CODE_DISABLE_POLICY_SKILLS", "1");
        c.output().unwrap()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(base) = self.home.parent() {
            let _ = fs::remove_dir_all(base);
        }
    }
}

fn out(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

const AGENT: &str = "---\nname: stray\ndescription: A stranded helper that reviews diffs and surfaces the riskiest changes.\n---\n# body\n";

#[cfg(unix)]
#[test]
fn induct_dry_run_changes_nothing_then_apply_moves_and_links() {
    let sb = Sandbox::new();
    let from = sb.claude_agent("stray", AGENT);
    let dest = sb.home.join(".agents/agents/stray.md");

    // Dry-run: reports the plan, nothing on disk changes.
    let o = sb.run(&["agents", "induct", "stray"]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(out(&o).contains("would move `stray`"), "{}", out(&o));
    assert!(!dest.exists(), "dry-run must not create the source file");
    assert!(
        !fs::symlink_metadata(&from)
            .unwrap()
            .file_type()
            .is_symlink(),
        "dry-run must not replace the original with a link"
    );

    // Apply: the file moves into the source and the original becomes a symlink to it.
    let o = sb.run(&["agents", "induct", "stray", "--apply"]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(out(&o).contains("moved `stray`"), "{}", out(&o));
    assert_eq!(fs::read_link(&from).unwrap(), dest);
    assert!(dest.is_file());

    // It is no longer stranded: a user-scope lint is clean.
    let o = sb.run(&["agents", "lint", "--scope", "user"]);
    assert!(!out(&o).contains("agent-stranded"), "{}", out(&o));
}

#[test]
fn bare_agents_shows_a_known_assistants_install_state_table() {
    let sb = Sandbox::new();
    // The sandbox home has ~/.claude (installed) but no ~/.goose.
    let o = sb.run(&["agents"]);
    assert!(o.status.success(), "{}", out(&o));
    let text = out(&o);
    assert!(
        text.contains("INSTALLED"),
        "second table header present: {text}"
    );
    // claude's config dir exists -> installed; goose's does not.
    let claude = text
        .lines()
        .find(|l| l.trim_start().starts_with("claude"))
        .unwrap_or("");
    assert!(claude.contains("yes"), "claude installed: {claude:?}");
    let goose = text
        .lines()
        .find(|l| l.trim_start().starts_with("goose"))
        .unwrap_or("");
    assert!(goose.contains("no"), "goose not installed: {goose:?}");
}

#[test]
fn audit_reports_claude_unavailable_and_exits_clean() {
    let sb = Sandbox::new();
    // The audit always runs; Claude has no list command, so it is reported unavailable regardless of
    // which assistant CLIs happen to be installed on the test machine. Exit is clean (a report, AUD3).
    let o = sb.run(&["agents", "audit"]);
    assert!(o.status.success(), "{}", out(&o));
    assert!(
        out(&o).contains("claude") && out(&o).contains("no list of loaded"),
        "claude reported unavailable: {}",
        out(&o)
    );
}

#[cfg(unix)]
#[test]
fn induct_refuses_to_clobber_an_existing_source_item() {
    let sb = Sandbox::new();
    sb.claude_agent("stray", AGENT);
    // An item already present in the source at the destination.
    fs::write(sb.home.join(".agents/agents/stray.md"), "existing").unwrap();

    let o = sb.run(&["agents", "induct", "stray", "--apply"]);
    assert!(!o.status.success(), "must refuse: {}", out(&o));
    assert!(
        out(&o).contains("induct-failed") || out(&o).contains("already"),
        "{}",
        out(&o)
    );
    // The existing source item is untouched.
    assert_eq!(
        fs::read_to_string(sb.home.join(".agents/agents/stray.md")).unwrap(),
        "existing"
    );
}
