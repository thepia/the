//! The agent-config Language Server (WORK-0046 #6, ST-13) — the daemon's first editor feature.
//!
//! An LSP server that surfaces the existing `the-skills` / `the-agents` lint engines as **live
//! diagnostics** on `SKILL.md` and agent-definition files, so editing them shows findings inline in VS
//! Code. LSP is JSON-RPC 2.0 with `Content-Length` framing and is **transport-agnostic**: [`run`] works
//! over any reader/writer, [`run_stdio`] over stdio (the standard VS Code model, which also covers
//! Remote-SSH, where vscode-server spawns the server on the remote node). A daemon-hosted socket
//! transport (reachable over the mesh) is a later increment; the core here is shared.
//!
//! Increment 1: lifecycle (`initialize` / `initialized` / `shutdown` / `exit`) + `didOpen` / `didChange`
//! → `publishDiagnostics`, wired to both lint engines (SKILL.md via the-skills, agent defs via
//! the-agents). Full document sync. Deferred: hover, completion, incremental sync, code actions.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};

/// Build an LSP `Diagnostic` from a lint finding's (1-based) line/col + severity.
fn diag(
    line: Option<usize>,
    col: Option<usize>,
    is_error: bool,
    code: &str,
    message: &str,
) -> Value {
    let l = line.map(|x| x.saturating_sub(1)).unwrap_or(0) as u64;
    let c = col.map(|x| x.saturating_sub(1)).unwrap_or(0) as u64;
    json!({
        "range": {
            "start": { "line": l, "character": c },
            "end": { "line": l, "character": c + 1 },
        },
        "severity": if is_error { 1 } else { 2 }, // 1 = Error, 2 = Warning
        "code": code,
        "source": "thepia",
        "message": message,
    })
}

/// Lint a document and return its LSP diagnostics. A file named `SKILL.md` goes through the-skills; any
/// other `.md` is treated as an agent definition and goes through the-agents (Claude rules).
fn diagnostics_for(path: &Path, text: &str) -> Vec<Value> {
    let parsed = the_skills::parse::parse(text);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let mut out = Vec::new();
    if file_name.eq_ignore_ascii_case("SKILL.md") {
        // the-skills `lint` skips when frontmatter fails to parse (it is surfaced elsewhere); the LSP
        // must report it, so emit the frontmatter error itself.
        if let Some(e) = &parsed.frontmatter_error {
            out.push(diag(e.line, e.col, e.is_error(), e.code, &e.message));
        }
        let dir_name = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("");
        for p in the_skills::parse::lint(&parsed, dir_name) {
            out.push(diag(p.line, p.col, p.is_error(), p.code, &p.message));
        }
    } else {
        let stem = path.file_stem().and_then(|n| n.to_str()).unwrap_or("");
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        for f in the_agents::lint::lint(
            &parsed,
            text,
            stem,
            parent,
            the_agents::assistants::claude(),
            false,
        ) {
            out.push(diag(f.line, f.col, f.is_error(), f.code, &f.message));
        }
    }
    out
}

fn uri_to_path(uri: &str) -> PathBuf {
    PathBuf::from(uri.strip_prefix("file://").unwrap_or(uri))
}

async fn read_message<R: AsyncBufRead + Unpin>(r: &mut R) -> io::Result<Option<Value>> {
    let mut content_len: usize = 0;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).await? == 0 {
            return Ok(None); // EOF
        }
        let line = line.trim_end();
        if line.is_empty() {
            break; // end of headers
        }
        if let Some(v) = line.strip_prefix("Content-Length:") {
            content_len = v
                .trim()
                .parse()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad Content-Length"))?;
        }
    }
    let mut body = vec![0u8; content_len];
    r.read_exact(&mut body).await?;
    Ok(Some(serde_json::from_slice(&body)?))
}

async fn write_message<W: AsyncWrite + Unpin>(w: &mut W, v: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(v)?;
    w.write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
        .await?;
    w.write_all(&body).await?;
    w.flush().await
}

/// How long to coalesce rapid `didChange` edits before re-linting (debounce). A burst of keystrokes
/// produces one lint, not one per character, so the server never does per-keystroke work or floods the
/// editor with diagnostics. 150ms is below the threshold of feeling laggy and well above a fast typist's
/// inter-keystroke gap.
const DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(150);

/// Lightweight server instrumentation to find bottlenecks and prove the server does not slow down or
/// overload the host. All counters are cheap to maintain; a `$/thepia/metrics` request returns them, and
/// (with `THEPIA_LSP_TRACE` set) each publish logs its compute time to stderr (the editor's output log).
#[derive(Default, Clone)]
struct Metrics {
    /// Diagnostics computations actually run (after debounce).
    publishes: u64,
    /// Total diagnostics emitted across all publishes.
    diagnostics_emitted: u64,
    /// Sum of compute time (parse + lint) over all publishes, microseconds.
    compute_micros_total: u64,
    /// Worst single compute time, microseconds (the bottleneck indicator).
    compute_micros_max: u64,
    /// `didChange` edits coalesced away by debouncing (work avoided).
    debounced: u64,
}

impl Metrics {
    fn as_json(&self) -> Value {
        let avg = self
            .compute_micros_total
            .checked_div(self.publishes)
            .unwrap_or(0);
        json!({
            "publishes": self.publishes,
            "diagnosticsEmitted": self.diagnostics_emitted,
            "computeMicrosTotal": self.compute_micros_total,
            "computeMicrosMax": self.compute_micros_max,
            "computeMicrosAvg": avg,
            "debounced": self.debounced,
        })
    }
}

/// Compute diagnostics for one document, timing the work and recording it, then publish. The compute
/// (`diagnostics_for`: parse + lint) is the only non-trivial CPU on the server, so it is what is timed.
async fn publish_timed<W: AsyncWrite + Unpin>(
    w: &mut W,
    uri: &str,
    text: &str,
    metrics: &mut Metrics,
    trace: bool,
) -> io::Result<()> {
    let t0 = std::time::Instant::now();
    let diags = diagnostics_for(&uri_to_path(uri), text);
    let micros = t0.elapsed().as_micros() as u64;

    metrics.publishes += 1;
    metrics.diagnostics_emitted += diags.len() as u64;
    metrics.compute_micros_total += micros;
    metrics.compute_micros_max = metrics.compute_micros_max.max(micros);
    if trace {
        eprintln!(
            "thepiad-lsp: {uri} compute={micros}µs diags={} bytes={}",
            diags.len(),
            text.len()
        );
    }

    write_message(
        w,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": { "uri": uri, "diagnostics": diags },
        }),
    )
    .await
}

/// Run the language server over the given reader/writer until `exit` (or EOF).
///
/// Reading is **decoupled** from processing: a reader task forwards whole messages over a channel, so the
/// debounce timer can fire without ever cancelling a partial read, and a slow lint never stalls the input
/// side. `didOpen` publishes immediately (instant first paint); `didChange` is **debounced** per document
/// ([`DEBOUNCE`]) so a burst of keystrokes costs one lint, not one per character.
pub async fn run<R, W>(reader: R, writer: W) -> io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
    use std::collections::HashMap;
    use tokio::sync::mpsc;

    // Reader task: read complete messages and forward them. Cancellation-safe wrt the debounce timer.
    let (tx, mut rx) = mpsc::channel::<Value>(256);
    let reader_task = tokio::spawn(async move {
        let mut r = BufReader::new(reader);
        while let Ok(Some(msg)) = read_message(&mut r).await {
            if tx.send(msg).await.is_err() {
                break;
            }
        }
        // Dropping `tx` (on EOF/error) closes the channel, which breaks the main loop.
    });

    let mut w = writer;
    let trace = std::env::var_os("THEPIA_LSP_TRACE").is_some();
    let mut metrics = Metrics::default();
    // Latest text per document awaiting a debounced lint, and when to flush.
    let mut pending: HashMap<String, String> = HashMap::new();
    let mut deadline: Option<tokio::time::Instant> = None;

    loop {
        // A sleep until the debounce deadline, or a never-ready future when nothing is pending.
        let flush = async {
            match deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            biased; // drain input first so bursts coalesce before the timer fires
            maybe = rx.recv() => {
                let Some(msg) = maybe else { break }; // reader closed (EOF)
                let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => {
                        let result = json!({
                            "capabilities": { "textDocumentSync": 1 }, // 1 = Full
                            "serverInfo": { "name": "thepiad-lsp", "version": env!("CARGO_PKG_VERSION") },
                        });
                        if let Some(id) = id {
                            write_message(&mut w, &json!({ "jsonrpc": "2.0", "id": id, "result": result })).await?;
                        }
                    }
                    "initialized" => {}
                    "shutdown" => {
                        if let Some(id) = id {
                            write_message(&mut w, &json!({ "jsonrpc": "2.0", "id": id, "result": Value::Null })).await?;
                        }
                    }
                    "exit" => break,
                    // Instrumentation query: return the live counters (used by tests and the extension).
                    "$/thepia/metrics" => {
                        if let Some(id) = id {
                            write_message(&mut w, &json!({ "jsonrpc": "2.0", "id": id, "result": metrics.as_json() })).await?;
                        }
                    }
                    "textDocument/didOpen" => {
                        if let Some(td) = msg.pointer("/params/textDocument") {
                            let uri = td.get("uri").and_then(|u| u.as_str()).unwrap_or("").to_string();
                            let text = td.get("text").and_then(|t| t.as_str()).unwrap_or("");
                            pending.remove(&uri); // an open supersedes any pending change
                            publish_timed(&mut w, &uri, text, &mut metrics, trace).await?;
                        }
                    }
                    "textDocument/didChange" => {
                        let uri = msg.pointer("/params/textDocument/uri").and_then(|u| u.as_str()).unwrap_or("").to_string();
                        // Full sync: the last content change carries the whole document.
                        let text = msg.pointer("/params/contentChanges")
                            .and_then(|c| c.as_array()).and_then(|a| a.last())
                            .and_then(|c| c.get("text")).and_then(|t| t.as_str())
                            .unwrap_or("").to_string();
                        if pending.insert(uri, text).is_some() {
                            metrics.debounced += 1; // a prior un-linted edit was replaced: work avoided
                        }
                        deadline = Some(tokio::time::Instant::now() + DEBOUNCE);
                    }
                    "textDocument/didClose" => {
                        let uri = msg.pointer("/params/textDocument/uri").and_then(|u| u.as_str()).unwrap_or("").to_string();
                        pending.remove(&uri);
                    }
                    _ => {
                        // Unknown request: a polite null result; unknown notifications are ignored.
                        if let Some(id) = id {
                            write_message(&mut w, &json!({ "jsonrpc": "2.0", "id": id, "result": Value::Null })).await?;
                        }
                    }
                }
            }
            _ = flush, if deadline.is_some() => {
                deadline = None;
                for (uri, text) in std::mem::take(&mut pending) {
                    publish_timed(&mut w, &uri, &text, &mut metrics, trace).await?;
                }
            }
        }
    }

    if trace {
        let m = metrics.as_json();
        eprintln!("thepiad-lsp: metrics {m}");
    }
    reader_task.abort();
    Ok(())
}

/// Run the language server over stdio (the standard VS Code model).
pub async fn run_stdio() -> io::Result<()> {
    run(tokio::io::stdin(), tokio::io::stdout()).await
}
