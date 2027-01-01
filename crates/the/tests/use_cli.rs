//! End-to-end test for the `use claude` / `use gemini` subjects: granting and revoking the shared
//! source's read access in the real assistant settings files, run against a throwaway HOME.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

fn sandbox() -> PathBuf {
    static N: AtomicUsize = AtomicUsize::new(0);
    let base = std::env::temp_dir().join(format!(
        "the-use-it-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&base);
    let home = base.join("home");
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
    fs::canonicalize(&home).unwrap()
}

fn run(home: &Path, args: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_the"));
    c.args(args)
        .env("HOME", home)
        .env("THEPIA_NO_AUTOSTART", "1")
        .current_dir(home);
    for k in [
        "XDG_CONFIG_HOME",
        "THEPIA_AGENTS_SOURCE",
        "THEPIA_CONFIG_FILE",
        "NO_COLOR",
    ] {
        c.env_remove(k);
    }
    c.output().unwrap()
}

fn json(home: &Path, rel: &str) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(home.join(rel)).unwrap()).unwrap()
}

#[test]
fn use_claude_and_gemini_grant_then_revoke_source_read_access() {
    let home = sandbox();
    let source = home.join(".agents");

    // Grant: Claude gets the directory + allow rule; Gemini trusts the folder. Existing settings survive.
    assert!(run(&home, &["use", "+claude"]).status.success());
    assert!(run(&home, &["use", "+gemini"]).status.success());

    let claude = json(&home, ".claude/settings.json");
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
        json(&home, ".gemini/trustedFolders.json")[source.display().to_string()],
        "TRUST_FOLDER"
    );

    // Revoke: the source grant is removed, the user's own rule stays.
    assert!(run(&home, &["use", "-claude"]).status.success());
    let allow = json(&home, ".claude/settings.json")["permissions"]["allow"]
        .as_array()
        .unwrap()
        .clone();
    assert!(allow.iter().any(|v| v == "Read(//tmp/**)"));
    assert!(
        !allow
            .iter()
            .any(|v| v.as_str() == Some(&format!("Read(/{}/**)", source.display())))
    );

    let _ = fs::remove_dir_all(home.parent().unwrap());
}
