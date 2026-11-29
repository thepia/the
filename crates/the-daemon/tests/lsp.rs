//! Integration test for the agent-config language server (WORK-0046 #6): drive it over an in-memory
//! duplex — initialize, didOpen a malformed SKILL.md, and assert `publishDiagnostics` reports findings.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

async fn write_msg<W: AsyncWriteExt + Unpin>(w: &mut W, v: &Value) {
    let body = serde_json::to_vec(v).unwrap();
    w.write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
        .await
        .unwrap();
    w.write_all(&body).await.unwrap();
    w.flush().await.unwrap();
}

async fn read_msg<R: AsyncBufReadExt + Unpin>(r: &mut R) -> Value {
    let mut len = 0usize;
    loop {
        let mut line = String::new();
        r.read_line(&mut line).await.unwrap();
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(v) = line.strip_prefix("Content-Length:") {
            len = v.trim().parse().unwrap();
        }
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn lsp_publishes_diagnostics_for_a_malformed_skill() {
    let (client, server) = tokio::io::duplex(1 << 16);
    let (sr, sw) = tokio::io::split(server);
    let handle = tokio::spawn(the_daemon::lsp::run(sr, sw));

    let (cr, mut cw) = tokio::io::split(client);
    let mut cr = BufReader::new(cr);

    write_msg(
        &mut cw,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    let init = read_msg(&mut cr).await;
    assert_eq!(init.get("id").and_then(|v| v.as_u64()), Some(1));
    assert!(
        init.pointer("/result/capabilities/textDocumentSync")
            .is_some()
    );

    // A SKILL.md with no YAML frontmatter is a lint error.
    write_msg(
        &mut cw,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": "file:///tmp/demo/SKILL.md", "text": "just prose, no frontmatter" } },
        }),
    )
    .await;
    let note = read_msg(&mut cr).await;
    assert_eq!(
        note.get("method").and_then(|m| m.as_str()),
        Some("textDocument/publishDiagnostics")
    );
    let diags = note
        .pointer("/params/diagnostics")
        .and_then(|d| d.as_array())
        .expect("diagnostics array");
    assert!(!diags.is_empty(), "expected at least one diagnostic");

    write_msg(
        &mut cw,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "shutdown", "params": null }),
    )
    .await;
    let _ = read_msg(&mut cr).await;
    write_msg(
        &mut cw,
        &json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
    )
    .await;

    drop(cw);
    let _ = handle.await;
}

/// Read the next `textDocument/publishDiagnostics` whose `uri` equals `want`, skipping any other
/// message (other files' publishes stream in from whole-configuration discovery of the real home dirs).
/// Returns its diagnostics array, or `None` if `deadline` elapses first.
async fn next_publish_for<R: AsyncBufReadExt + Unpin>(
    r: &mut R,
    want: &str,
    deadline: Duration,
) -> Option<Vec<Value>> {
    tokio::time::timeout(deadline, async {
        loop {
            let msg = read_msg(r).await;
            if msg.get("method").and_then(|m| m.as_str()) == Some("textDocument/publishDiagnostics")
                && msg.pointer("/params/uri").and_then(|u| u.as_str()) == Some(want)
            {
                return msg
                    .pointer("/params/diagnostics")
                    .and_then(|d| d.as_array())
                    .cloned()
                    .unwrap_or_default();
            }
        }
    })
    .await
    .ok()
}

/// SPEC-0006 SCOPE1: on `initialize` (with a workspace `rootUri`) + `initialized`, the server flags the
/// WHOLE local configuration — it publishes diagnostics for a `SKILL.md` and an agent definition inside
/// the workspace WITHOUT either file ever being opened — and a subsequent on-disk edit (picked up by the
/// bounded filesystem watch) triggers a fresh publish for the changed file.
#[tokio::test]
async fn whole_configuration_is_flagged_on_initialized_and_watched() {
    // A hermetic workspace: a project root with a skill and an agent definition, each with a violation.
    // Canonicalize the root so the discovery URIs and the (canonicalized) macOS FSEvents paths agree
    // (on macOS `std::env::temp_dir()` is under a `/var -> /private/var` symlink).
    let raw = std::env::temp_dir().join(format!("the-lsp-scope1-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&raw);
    std::fs::create_dir_all(&raw).unwrap();
    let ws = std::fs::canonicalize(&raw).unwrap();
    let skill_md = ws.join(".claude/skills/demo/SKILL.md");
    let agent_md = ws.join(".claude/agents/reviewer.md");
    std::fs::create_dir_all(skill_md.parent().unwrap()).unwrap();
    std::fs::create_dir_all(agent_md.parent().unwrap()).unwrap();
    // SKILL.md with no frontmatter -> the-skills `no-frontmatter`. Agent def with no frontmatter ->
    // the-agents `agent-no-frontmatter`. Neither file is ever sent via didOpen.
    std::fs::write(&skill_md, "just prose, no frontmatter\n").unwrap();
    std::fs::write(&agent_md, "no frontmatter here\n").unwrap();

    let skill_uri = format!("file://{}", skill_md.display());
    let agent_uri = format!("file://{}", agent_md.display());

    let (client, server) = tokio::io::duplex(1 << 16);
    let (sr, sw) = tokio::io::split(server);
    let handle = tokio::spawn(the_daemon::lsp::run(sr, sw));

    let (cr, mut cw) = tokio::io::split(client);
    let mut cr = BufReader::new(cr);

    // initialize with the workspace root, read its result, then send initialized to trigger discovery.
    write_msg(
        &mut cw,
        &json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "rootUri": format!("file://{}", ws.display()) },
        }),
    )
    .await;
    let _ = read_msg(&mut cr).await; // initialize result
    write_msg(
        &mut cw,
        &json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }),
    )
    .await;

    // Both the skill and the agent definition are flagged without being opened.
    let skill_diags = next_publish_for(&mut cr, &skill_uri, Duration::from_secs(30))
        .await
        .expect("a publishDiagnostics for the unopened SKILL.md");
    assert!(
        !skill_diags.is_empty(),
        "the unopened SKILL.md must be flagged"
    );
    let agent_diags = next_publish_for(&mut cr, &agent_uri, Duration::from_secs(30))
        .await
        .expect("a publishDiagnostics for the unopened agent definition");
    assert!(
        !agent_diags.is_empty(),
        "the unopened agent definition must be flagged"
    );

    // An on-disk edit to the skill (not an editor buffer) is picked up by the bounded watch and
    // re-published. Wait briefly so the watcher is established before writing.
    tokio::time::sleep(Duration::from_millis(300)).await;
    std::fs::write(Path::new(&skill_md), "edited, still no frontmatter\n").unwrap();
    let repub = next_publish_for(&mut cr, &skill_uri, Duration::from_secs(30)).await;
    assert!(
        repub.is_some(),
        "an on-disk edit to a watched config file must re-publish its diagnostics"
    );

    write_msg(
        &mut cw,
        &json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
    )
    .await;
    drop(cw);
    let _ = handle.await;
    let _ = std::fs::remove_dir_all(&raw);
}

#[tokio::test]
async fn rapid_edits_are_debounced_to_one_lint_and_metrics_report_it() {
    let (client, server) = tokio::io::duplex(1 << 16);
    let (sr, sw) = tokio::io::split(server);
    let handle = tokio::spawn(the_daemon::lsp::run(sr, sw));

    let (cr, mut cw) = tokio::io::split(client);
    let mut cr = BufReader::new(cr);

    write_msg(
        &mut cw,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    let _ = read_msg(&mut cr).await; // initialize result

    let uri = "file:///tmp/demo/SKILL.md";
    // didOpen → one immediate publish (instant first paint).
    write_msg(
        &mut cw,
        &json!({
            "jsonrpc": "2.0", "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "text": "no frontmatter" } },
        }),
    )
    .await;
    let open_note = read_msg(&mut cr).await;
    assert_eq!(
        open_note.get("method").and_then(|m| m.as_str()),
        Some("textDocument/publishDiagnostics")
    );

    // Four rapid edits to the same document: these must coalesce into ONE debounced lint.
    for i in 0..4 {
        write_msg(
            &mut cw,
            &json!({
                "jsonrpc": "2.0", "method": "textDocument/didChange",
                "params": {
                    "textDocument": { "uri": uri },
                    "contentChanges": [ { "text": format!("edit {i} still no frontmatter") } ],
                },
            }),
        )
        .await;
    }

    // Exactly one publish arrives for the whole burst (after the debounce window).
    let change_note = read_msg(&mut cr).await;
    assert_eq!(
        change_note.get("method").and_then(|m| m.as_str()),
        Some("textDocument/publishDiagnostics")
    );

    // Metrics confirm it: 2 publishes total (open + one debounced flush), 3 edits coalesced away.
    write_msg(
        &mut cw,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "$/thepia/metrics", "params": null }),
    )
    .await;
    let m = read_msg(&mut cr).await;
    assert_eq!(
        m.pointer("/result/publishes").and_then(|v| v.as_u64()),
        Some(2),
        "one publish per didOpen + one debounced flush, not one per keystroke"
    );
    assert_eq!(
        m.pointer("/result/debounced").and_then(|v| v.as_u64()),
        Some(3),
        "4 rapid edits → 3 coalesced away"
    );

    write_msg(
        &mut cw,
        &json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
    )
    .await;
    drop(cw);
    let _ = handle.await;
}

/// A `frontmatter-invalid` diagnostic (an unquoted value containing `: `) offers a `quickfix` code
/// action that quotes the value (SPEC-0006 DIAG7). Drives the full round-trip: initialize (asserting the
/// `codeActionProvider` capability), didOpen the bad file, read its diagnostic, then request the action
/// and assert the returned `WorkspaceEdit` quotes the offending line.
#[tokio::test]
async fn lsp_offers_a_quickfix_to_quote_invalid_frontmatter() {
    let (client, server) = tokio::io::duplex(1 << 16);
    let (sr, sw) = tokio::io::split(server);
    let handle = tokio::spawn(the_daemon::lsp::run(sr, sw));
    let (cr, mut cw) = tokio::io::split(client);
    let mut cr = BufReader::new(cr);

    write_msg(
        &mut cw,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }),
    )
    .await;
    let init = read_msg(&mut cr).await;
    assert!(
        init.pointer("/result/capabilities/codeActionProvider")
            .is_some(),
        "the server must advertise codeActionProvider"
    );

    // Line 3 (0-based 2) has an unquoted value with a `: ` — the mapping-values error.
    let uri = "file:///tmp/demo/SKILL.md";
    let text = "---\nname: demo\ndescription: Use when the user says: hi\n---\n\n# Demo\n";
    write_msg(
        &mut cw,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": { "textDocument": { "uri": uri, "text": text } },
        }),
    )
    .await;
    let diags = next_publish_for(&mut cr, uri, Duration::from_secs(5))
        .await
        .expect("diagnostics for the opened file");
    let inv = diags
        .iter()
        .find(|d| d.get("code").and_then(|c| c.as_str()) == Some("frontmatter-invalid"))
        .expect("a frontmatter-invalid diagnostic");
    assert_eq!(
        inv.pointer("/range/start/line").and_then(Value::as_u64),
        Some(2),
        "the diagnostic points at line 3 (0-based 2), not the top of the file"
    );

    // Request code actions for that diagnostic's range, passing the diagnostic as context.
    write_msg(
        &mut cw,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/codeAction",
            "params": {
                "textDocument": { "uri": uri },
                "range": inv.get("range").unwrap(),
                "context": { "diagnostics": [inv] },
            },
        }),
    )
    .await;
    let resp = read_msg(&mut cr).await;
    let actions = resp
        .pointer("/result")
        .and_then(|r| r.as_array())
        .expect("code-action array");
    let fix = actions
        .iter()
        .find(|a| a.get("kind").and_then(|k| k.as_str()) == Some("quickfix"))
        .expect("a quickfix action");
    let new_text = fix
        .pointer("/edit/changes")
        .and_then(|c| c.get(uri))
        .and_then(|e| e.as_array())
        .and_then(|a| a.first())
        .and_then(|e| e.get("newText"))
        .and_then(|t| t.as_str())
        .expect("a text edit for the file");
    assert_eq!(new_text, "description: \"Use when the user says: hi\"");

    write_msg(
        &mut cw,
        &json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
    )
    .await;
    drop(cw);
    let _ = handle.await;
}
