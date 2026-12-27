//! Regression guard for the `the use` and `the doctor` output shape: each renders **exactly one**
//! table, with a fixed set of column headers. This locks the contract after the `use` view briefly
//! grew a second (INTEGRATIONS) table; daemon/provider liveness lives in `doctor`, not `use`.
//!
//! Two assertions per command, both through the real binary (the `execute` path):
//! - the human header row carries exactly the expected column names (the user-visible contract), and
//! - the `--format json` output is a single top-level section (one table), tty-independent.

use std::process::{Command, Output};

fn the_bin() -> &'static str {
    env!("CARGO_BIN_EXE_thepia")
}

/// Run `the <args>` with a private, non-existent daemon socket and autostart disabled, so neither
/// command touches a real daemon or spawns one (both are built-ins, so neither autostarts anyway).
fn run(args: &[&str]) -> Output {
    let dir = std::env::temp_dir().join(format!("the-tables-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    Command::new(the_bin())
        .args(args)
        .env("THEPIA_DAEMON_SOCKET", dir.join("absent.sock"))
        .env("THEPIA_NO_AUTOSTART", "1")
        .env("HOME", &dir)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("ZDOTDIR")
        .output()
        .expect("run thepia")
}

/// The whitespace-separated tokens of the first stdout line (the table header row in human output).
fn header_columns(out: &Output) -> Vec<String> {
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

/// The number of top-level sections in `--format json` output. One table section => one key => one
/// table. A second table would add a second key, so this counts tables tty-independently.
fn json_section_count(out: &Output) -> usize {
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json stdout parses");
    v.as_object().map(|o| o.len()).unwrap_or(0)
}

#[test]
fn use_renders_exactly_one_table_with_the_subject_columns() {
    let human = run(&["use"]);
    assert!(
        human.status.success(),
        "`the use` should succeed: {}",
        String::from_utf8_lossy(&human.stderr)
    );
    assert_eq!(
        header_columns(&human),
        ["SUBJECT", "KIND", "ENABLED", "STATE", "SUMMARY"],
        "use column headers"
    );

    let json = run(&["--format", "json", "use"]);
    assert_eq!(
        json_section_count(&json),
        1,
        "use renders exactly one table (one json section): {}",
        String::from_utf8_lossy(&json.stdout)
    );
}

#[test]
fn doctor_renders_exactly_one_table_with_the_snapshot_columns() {
    let human = run(&["doctor"]);
    assert_eq!(
        header_columns(&human),
        ["WHAT", "STATE", "VERSION", "DETAIL"],
        "doctor column headers"
    );

    let json = run(&["--format", "json", "doctor"]);
    assert_eq!(
        json_section_count(&json),
        1,
        "doctor renders exactly one table (one json section): {}",
        String::from_utf8_lossy(&json.stdout)
    );
}
