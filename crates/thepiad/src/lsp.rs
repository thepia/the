//! The agent-config Language Server (WORK-0046 #6, ST-13; SPEC-0006) — the daemon's first editor feature.
//!
//! An LSP server that surfaces the existing `the-skills` / `the-agents` lint engines as diagnostics on
//! `SKILL.md`, agent-definition, and instruction (`CLAUDE.md` / `AGENTS.md`) files. LSP is JSON-RPC 2.0
//! with `Content-Length` framing and is **transport-agnostic**: [`run`] works over any reader/writer,
//! [`run_stdio`] over stdio (the standard VS Code model, which also covers Remote-SSH, where
//! vscode-server spawns the server on the remote node). A daemon-hosted socket transport (reachable over
//! the mesh) is a later increment; the core here is shared.
//!
//! Beyond the reactive `didOpen` / `didChange` -> `publishDiagnostics` path (full document sync), the
//! server flags the **whole local configuration** (SPEC-0006 SCOPE1/SCOPE4): on `initialized` it
//! discovers every recognized config file across the user-level roots (`~/.claude/skills`, …) and the
//! client's workspace folders, lints each, and publishes diagnostics so every file shows a badge even
//! when unopened. A **bounded** filesystem watch (PERF5) then keeps those diagnostics live, watching ONLY
//! the recognized config subtrees (`.claude/skills`, `.claude/agents`) and the root-level instruction
//! files — never a recursive watch on a workspace root, which would storm on `node_modules` / `target`.
//! Open editor buffers take precedence over on-disk content (a watch event never overwrites a buffer's
//! diagnostics). All filesystem work runs against the SERVER's own filesystem (the node the process runs
//! on), so Remote-SSH / vscode-server resolves `~` and the config locations on the remote node.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};

/// Map an engine `the_skills::rules::Severity` to an LSP diagnostic severity (1 = Error, 2 = Warning,
/// 3 = Information), 1:1 so a `Note` is no longer collapsed into a Warning (SPEC-0006 DIAG4).
fn lsp_sev_skills(code: &str) -> u64 {
    use the_skills::rules::Severity::{Error, Note, Warn};
    match the_skills::rules::rule(code).map(|r| r.severity) {
        Some(Error) => 1,
        Some(Warn) => 2,
        Some(Note) => 3,
        None => 2,
    }
}

/// Map an engine `the_agents::rules::Severity` to an LSP diagnostic severity. Shared by agent-definition
/// findings and instruction-file findings (both carry a `the_agents::rules::Severity`).
fn lsp_sev_agents(sev: Option<the_agents::rules::Severity>) -> u64 {
    use the_agents::rules::Severity::{Error, Note, Warn};
    match sev {
        Some(Error) => 1,
        Some(Warn) => 2,
        Some(Note) => 3,
        None => 2,
    }
}

/// Build an LSP `Diagnostic` from a lint finding's (1-based) line/col + LSP severity.
fn diag(
    line: Option<usize>,
    col: Option<usize>,
    severity: u64,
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
        "severity": severity,
        "code": code,
        "source": "thepia",
        "message": message,
    })
}

/// Build the `textDocument/codeAction` response for `uri`/`text` from the request `msg`. The LSP holds no
/// lint-specific knowledge of which findings are fixable: for each of OUR diagnostics (`source = "thepia"`)
/// the client passes in `context.diagnostics`, it simply asks the linting crate's fix primitive
/// (`the_skills::fix::quote_value_fix`) whether the diagnostic's line has a deterministic fix. The
/// primitive decides; when it yields an edit, we emit a `quickfix` CodeAction carrying a `WorkspaceEdit`
/// that replaces that whole line (range from column 0 to the line's end in UTF-16 units, as LSP requires).
/// Because the decision lives in the crate, this works for every file kind that reuses that parser (skills
/// and agent definitions alike), with no code-string list to keep in sync here. Returns `[]` when none apply.
fn code_actions(uri: &str, text: &str, msg: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let diags = msg
        .pointer("/params/context/diagnostics")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();
    for d in &diags {
        // Only act on our own diagnostics, never another extension's (COEX); let the crate primitive,
        // not a code list here, decide whether the line is fixable.
        if d.get("source").and_then(|s| s.as_str()) != Some("thepia") {
            continue;
        }
        // LSP diagnostic line is 0-based; the fix function is 1-based.
        let Some(line0) = d.pointer("/range/start/line").and_then(Value::as_u64) else {
            continue;
        };
        let Some(edit) = the_skills::fix::quote_value_fix(text, line0 as usize + 1) else {
            continue;
        };
        // Replace the whole offending line. End character is its length in UTF-16 code units.
        let end_char = text
            .lines()
            .nth(line0 as usize)
            .map_or(0, |l| l.encode_utf16().count());
        let text_edit = json!({
            "range": {
                "start": { "line": line0, "character": 0 },
                "end": { "line": line0, "character": end_char },
            },
            "newText": edit.new_line,
        });
        // `changes` is keyed by the (runtime) document URI, so build the map explicitly (the `json!`
        // macro only takes string-literal keys).
        let mut changes = serde_json::Map::new();
        changes.insert(uri.to_string(), json!([text_edit]));
        out.push(json!({
            "title": "Quote the value (fix invalid YAML frontmatter)",
            "kind": "quickfix",
            "diagnostics": [d],
            "isPreferred": true,
            "edit": { "changes": changes },
        }));
    }
    out
}

/// Lint a document and return its LSP diagnostics, dispatched by what the file is:
/// - `SKILL.md` -> the-skills (frontmatter + spec/security lint);
/// - `CLAUDE.md` / `CLAUDE.local.md` / `AGENTS.md` -> the-agents instruction-file lint;
/// - any other `.md` -> the-agents agent-definition lint (Claude rules).
///
/// Severity is threaded 1:1 from each engine's rule registry (DIAG4). `home` resolves `@path` imports in
/// instruction files against the server's own home directory.
fn diagnostics_for(path: &Path, text: &str, home: Option<&Path>) -> Vec<Value> {
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let mut out = Vec::new();
    if file_name.eq_ignore_ascii_case("SKILL.md") {
        let parsed = the_skills::parse::parse(text);
        // the-skills `lint` skips when frontmatter fails to parse (it is surfaced elsewhere); the LSP
        // must report it, so emit the frontmatter error itself.
        if let Some(e) = &parsed.frontmatter_error {
            out.push(diag(
                e.line,
                e.col,
                lsp_sev_skills(e.code),
                e.code,
                &e.message,
            ));
        }
        let dir_name = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("");
        for p in the_skills::parse::lint(&parsed, dir_name) {
            out.push(diag(
                p.line,
                p.col,
                lsp_sev_skills(p.code),
                p.code,
                &p.message,
            ));
        }
    } else if the_agents::instructions::is_instruction_file(path) {
        for f in the_agents::instructions::lint_file(path, text, home) {
            let sev = lsp_sev_agents(the_agents::instructions::rule(f.code).map(|r| r.severity));
            out.push(diag(f.line, f.col, sev, f.code, &f.message));
        }
    } else {
        let parsed = the_skills::parse::parse(text);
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
            let sev = lsp_sev_agents(the_agents::rules::rule(f.code).map(|r| r.severity));
            out.push(diag(f.line, f.col, sev, f.code, &f.message));
        }
    }
    out
}

/// True when `path` is a config file the server flags: a `SKILL.md`, an instruction file, or a `.md`
/// agent definition (one living under an `agents` directory, so a skill's reference `.md` is not linted
/// as an agent). Gates both discovery and watch events to the recognized set.
fn is_recognized_config(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.eq_ignore_ascii_case("SKILL.md") || the_agents::instructions::is_instruction_file(path)
    {
        return true;
    }
    if path.extension().and_then(|e| e.to_str()) == Some("md") {
        return path
            .ancestors()
            .any(|a| a.file_name().and_then(|n| n.to_str()) == Some("agents"));
    }
    false
}

fn uri_to_path(uri: &str) -> PathBuf {
    PathBuf::from(uri.strip_prefix("file://").unwrap_or(uri))
}

fn path_to_uri(path: &Path) -> String {
    format!("file://{}", path.display())
}

/// Workspace roots declared by the client on `initialize`: `rootUri` plus every `workspaceFolders[].uri`,
/// each with the `file://` scheme stripped. Taken as-is (the client's paths on the server's node); the
/// server never asks the client to enumerate or watch (PERF5 / remote-awareness).
fn collect_roots(params: &Value) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push = |uri: &str| {
        let p = uri_to_path(uri);
        if !out.contains(&p) {
            out.push(p);
        }
    };
    if let Some(u) = params.get("rootUri").and_then(|v| v.as_str()) {
        push(u);
    }
    if let Some(folders) = params.get("workspaceFolders").and_then(|v| v.as_array()) {
        for f in folders {
            if let Some(u) = f.get("uri").and_then(|v| v.as_str()) {
                push(u);
            }
        }
    }
    out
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

/// How long to coalesce rapid `didChange` edits (and bursts of filesystem events) before re-linting
/// (debounce). A burst of keystrokes, or a burst of FS events for one file, produces one lint, not one
/// per character / event, so the server never does per-keystroke work, never floods the editor, and a
/// watch burst costs one lint per file. 150ms is below the threshold of feeling laggy and well above a
/// fast typist's inter-keystroke gap.
const DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(150);

/// What a pending (debounced) re-lint should lint for a URI.
enum Pending {
    /// Lint this in-memory buffer text (from a `didChange`): the editor's authoritative content.
    Buffer(String),
    /// Re-read the file from disk and lint it (from a watch create/modify); if it is gone, clear.
    Disk,
}

/// Lightweight server instrumentation to find bottlenecks and prove the server does not slow down or
/// overload the host. All counters are cheap to maintain; a `$/thepia/metrics` request returns them, and
/// (with `THEPIA_LSP_TRACE` set) each publish logs its compute time to stderr (the editor's output log).
#[derive(Default, Clone)]
struct Metrics {
    /// Diagnostics computations actually run (after debounce), plus cleared-badge publishes.
    publishes: u64,
    /// Total diagnostics emitted across all publishes.
    diagnostics_emitted: u64,
    /// Sum of compute time (parse + lint) over all publishes, microseconds.
    compute_micros_total: u64,
    /// Worst single compute time, microseconds (the bottleneck indicator).
    compute_micros_max: u64,
    /// `didChange` edits (and watch events) coalesced away by debouncing (work avoided).
    debounced: u64,
    /// Config files flagged by whole-configuration discovery on `initialized` (SCOPE1).
    discovered: u64,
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
            "discovered": self.discovered,
        })
    }
}

/// Compute diagnostics for one document, timing the work and recording it, then publish. The compute
/// (`diagnostics_for`: parse + lint) is the only non-trivial CPU on the server, so it is what is timed.
async fn publish_timed<W: AsyncWrite + Unpin>(
    w: &mut W,
    uri: &str,
    text: &str,
    home: Option<&Path>,
    metrics: &mut Metrics,
    trace: bool,
) -> io::Result<()> {
    let t0 = std::time::Instant::now();
    let diags = diagnostics_for(&uri_to_path(uri), text, home);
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
    publish(w, uri, diags).await
}

/// Publish an empty diagnostics array for `uri`, clearing its badge (a deleted / vanished file).
async fn publish_empty<W: AsyncWrite + Unpin>(
    w: &mut W,
    uri: &str,
    metrics: &mut Metrics,
) -> io::Result<()> {
    metrics.publishes += 1;
    publish(w, uri, Vec::new()).await
}

async fn publish<W: AsyncWrite + Unpin>(w: &mut W, uri: &str, diags: Vec<Value>) -> io::Result<()> {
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

/// Every recognized config file across the user-level roots (always included) and the client's workspace
/// roots, deduplicated. Reuses the engines' own root planning so discovery matches `the skills lint` /
/// `the agents lint`: the-skills catalog (SKILL.md), the-agents definitions, and the-agents instruction
/// files. All reads are on the server's filesystem.
fn discover_config_files(env: &the_skills::locate::Env, roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut push = |p: PathBuf, out: &mut Vec<PathBuf>| {
        if seen.insert(p.clone()) {
            out.push(p);
        }
    };

    // Skills: the-skills default root plan across all agents (so the user-level roots like
    // `~/.claude/skills` are included) plus the workspace roots as additional scan dirs.
    let plan = the_skills::locate::plan(env, roots);
    for s in the_skills::resolve::build(&plan).skills {
        push(s.path, &mut out);
    }

    // Agent definitions across every assistant's project/user roots and the workspace roots.
    let agent_roots = the_agents::discover::roots(env, roots, false);
    let (defs, _errors) = the_agents::discover::discover(&agent_roots);
    for d in defs {
        push(d.path, &mut out);
    }

    // Instruction files (CLAUDE.md / CLAUDE.local.md / AGENTS.md).
    for f in the_agents::instructions::discover(env, roots, false) {
        push(f.path, &mut out);
    }
    out
}

/// The recognized config locations to watch (PERF5): the `.claude/skills` and `.claude/agents` subtrees
/// and the root-level instruction files, per workspace root AND per user-level root (`~/.claude/...`).
/// Returns (recursive-directory watches, single-file watches). A workspace root itself is NEVER returned,
/// so no recursive watch lands on `node_modules` / `target`.
fn watch_targets(home: Option<&Path>, roots: &[PathBuf]) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut dirs = Vec::new();
    let mut files = Vec::new();

    // The user-level base (`~`) is always included alongside the workspace roots.
    let bases: Vec<PathBuf> = home
        .into_iter()
        .map(Path::to_path_buf)
        .chain(roots.iter().cloned())
        .collect();

    for base in &bases {
        for sub in [".claude/skills", ".claude/agents"] {
            let d = base.join(sub);
            if d.is_dir() && !dirs.contains(&d) {
                dirs.push(d);
            }
        }
    }
    // Root-level instruction files (and the user memory file) are watched individually when they exist;
    // a file created mid-session is picked up on the next discovery/restart (a deliberate bound).
    for base in roots {
        for name in ["CLAUDE.md", "CLAUDE.local.md", "AGENTS.md"] {
            let f = base.join(name);
            if f.is_file() && !files.contains(&f) {
                files.push(f);
            }
        }
    }
    if let Some(h) = home {
        let f = h.join(".claude").join("CLAUDE.md");
        if f.is_file() && !files.contains(&f) {
            files.push(f);
        }
    }
    (dirs, files)
}

/// Install a bounded filesystem watch over the recognized config locations, forwarding each changed path
/// into `tx`. Returns the watcher (kept alive by the caller for the session) or `None` if no backend /
/// no targets. Never watches a workspace root recursively (PERF5).
fn install_watch(
    home: Option<&Path>,
    roots: &[PathBuf],
    tx: tokio::sync::mpsc::UnboundedSender<PathBuf>,
    trace: bool,
) -> Option<notify::RecommendedWatcher> {
    use notify::{Event, RecursiveMode, Watcher};

    let (dirs, files) = watch_targets(home, roots);
    if dirs.is_empty() && files.is_empty() {
        return None;
    }

    let handler = move |res: notify::Result<Event>| {
        if let Ok(ev) = res {
            for p in ev.paths {
                // Non-blocking send from the watcher's own thread into the async loop; a closed channel
                // (server exiting) just drops the event.
                let _ = tx.send(p);
            }
        }
    };
    let mut watcher = match notify::recommended_watcher(handler) {
        Ok(w) => w,
        Err(e) => {
            if trace {
                eprintln!("thepiad-lsp: watch init failed: {e}");
            }
            return None;
        }
    };
    for d in &dirs {
        if let Err(e) = watcher.watch(d, RecursiveMode::Recursive)
            && trace
        {
            eprintln!("thepiad-lsp: watch {} failed: {e}", d.display());
        }
    }
    for f in &files {
        if let Err(e) = watcher.watch(f, RecursiveMode::NonRecursive)
            && trace
        {
            eprintln!("thepiad-lsp: watch {} failed: {e}", f.display());
        }
    }
    if trace {
        eprintln!(
            "thepiad-lsp: watching {} config subtree(s) + {} file(s)",
            dirs.len(),
            files.len()
        );
    }
    Some(watcher)
}

/// Run the language server over the given reader/writer until `exit` (or EOF).
///
/// Reading is **decoupled** from processing: a reader task forwards whole messages over a channel, so the
/// debounce timer can fire without ever cancelling a partial read, and a slow lint never stalls the input
/// side. `didOpen` publishes immediately (instant first paint); `didChange` is **debounced** per document
/// ([`DEBOUNCE`]). On `initialized` the server flags the whole local configuration and starts a bounded
/// filesystem watch; watch events feed the same `select!` loop via a channel (a dedicated arm), composing
/// with the reader and timer arms. Open editor buffers take precedence over on-disk content.
pub async fn run<R, W>(reader: R, writer: W) -> io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
{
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
    // The server's own home directory (resolve `~` on the node the process runs on — Remote-SSH safe).
    let home: Option<PathBuf> = std::env::var_os("HOME").map(PathBuf::from);
    // Client-declared workspace roots, captured on `initialize`.
    let mut roots: Vec<PathBuf> = Vec::new();
    // Open editor buffers (didOpen..didClose): their text wins over on-disk content.
    let mut open: HashMap<String, String> = HashMap::new();
    // Latest pending re-lint per URI (debounced), and when to flush.
    let mut pending: HashMap<String, Pending> = HashMap::new();
    let mut deadline: Option<tokio::time::Instant> = None;

    // Filesystem-watch channel + the live watcher (kept alive across the loop; created on `initialized`).
    let (watch_tx, mut watch_rx) = mpsc::unbounded_channel::<PathBuf>();
    let mut _watcher: Option<notify::RecommendedWatcher> = None;
    // Whole-configuration discovery streams its precomputed (uri, diagnostics) here from a blocking task,
    // so the potentially large initial scan never stalls the select loop (watch/edit stay responsive).
    let (disc_tx, mut disc_rx) = mpsc::unbounded_channel::<(String, Vec<Value>)>();

    loop {
        // A sleep until the debounce deadline, or a never-ready future when nothing is pending.
        let flush = async {
            match deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            biased; // drain input and watch events first so bursts coalesce before the timer fires
            maybe = rx.recv() => {
                let Some(msg) = maybe else { break }; // reader closed (EOF)
                let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
                let id = msg.get("id").cloned();
                match method {
                    "initialize" => {
                        if let Some(params) = msg.get("params") {
                            roots = collect_roots(params);
                        }
                        let result = json!({
                            "capabilities": {
                                "textDocumentSync": 1, // 1 = Full
                                "codeActionProvider": { "codeActionKinds": ["quickfix"] },
                                "workspace": {
                                    "workspaceFolders": { "supported": true }
                                }
                            },
                            "serverInfo": { "name": "thepiad-lsp", "version": env!("CARGO_PKG_VERSION") },
                        });
                        if let Some(id) = id {
                            write_message(&mut w, &json!({ "jsonrpc": "2.0", "id": id, "result": result })).await?;
                        }
                    }
                    "initialized" => {
                        // Start the bounded watch (PERF5) BEFORE the whole-configuration scan, so an edit
                        // made during the initial scan is not missed. All filesystem work is on the
                        // server's own node (Remote-SSH safe).
                        _watcher = install_watch(home.as_deref(), &roots, watch_tx.clone(), trace);
                        // Flag the whole local configuration (SCOPE1/SCOPE4) on a blocking thread, so the
                        // potentially large discovery/lint never stalls the loop; results stream back over
                        // `disc_rx` and are published by the loop (which stays responsive to watch/edits).
                        let roots2 = roots.clone();
                        let home2 = home.clone();
                        let dtx = disc_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let Ok(env) = the_skills::locate::Env::from_process() else { return };
                            for path in discover_config_files(&env, &roots2) {
                                if !is_recognized_config(&path) {
                                    continue;
                                }
                                if let Ok(text) = std::fs::read_to_string(&path) {
                                    let diags = diagnostics_for(&path, &text, home2.as_deref());
                                    if dtx.send((path_to_uri(&path), diags)).is_err() {
                                        break; // server exiting
                                    }
                                }
                            }
                        });
                    }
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
                    "textDocument/codeAction" => {
                        // Offer a quick fix for each `frontmatter-invalid` diagnostic in range whose line
                        // is the quotable shape (unquoted value with a `: `). The edit comes from the pure
                        // `the_skills::fix::quote_value_fix`; the text is the open buffer (precedence) or
                        // disk. Returns an array of `CodeAction` (empty when nothing applies).
                        if let Some(id) = id {
                            let uri = msg.pointer("/params/textDocument/uri")
                                .and_then(|u| u.as_str()).unwrap_or("").to_string();
                            let text = open.get(&uri).cloned()
                                .or_else(|| std::fs::read_to_string(uri_to_path(&uri)).ok());
                            let actions = text
                                .map(|t| code_actions(&uri, &t, &msg))
                                .unwrap_or_default();
                            write_message(&mut w, &json!({ "jsonrpc": "2.0", "id": id, "result": actions })).await?;
                        }
                    }
                    "textDocument/didOpen" => {
                        if let Some(td) = msg.pointer("/params/textDocument") {
                            let uri = td.get("uri").and_then(|u| u.as_str()).unwrap_or("").to_string();
                            let text = td.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
                            pending.remove(&uri); // an open supersedes any pending change/watch
                            open.insert(uri.clone(), text.clone());
                            publish_timed(&mut w, &uri, &text, home.as_deref(), &mut metrics, trace).await?;
                        }
                    }
                    "textDocument/didChange" => {
                        let uri = msg.pointer("/params/textDocument/uri").and_then(|u| u.as_str()).unwrap_or("").to_string();
                        // Full sync: the last content change carries the whole document.
                        let text = msg.pointer("/params/contentChanges")
                            .and_then(|c| c.as_array()).and_then(|a| a.last())
                            .and_then(|c| c.get("text")).and_then(|t| t.as_str())
                            .unwrap_or("").to_string();
                        open.insert(uri.clone(), text.clone()); // keep the buffer current (precedence)
                        if pending.insert(uri, Pending::Buffer(text)).is_some() {
                            metrics.debounced += 1; // a prior un-linted edit was replaced: work avoided
                        }
                        deadline = Some(tokio::time::Instant::now() + DEBOUNCE);
                    }
                    "textDocument/didClose" => {
                        let uri = msg.pointer("/params/textDocument/uri").and_then(|u| u.as_str()).unwrap_or("").to_string();
                        pending.remove(&uri);
                        open.remove(&uri);
                    }
                    _ => {
                        // Unknown request: a polite null result; unknown notifications are ignored.
                        if let Some(id) = id {
                            write_message(&mut w, &json!({ "jsonrpc": "2.0", "id": id, "result": Value::Null })).await?;
                        }
                    }
                }
            }
            Some((uri, diags)) = disc_rx.recv() => {
                // A file from whole-configuration discovery (SCOPE1). Skip any URI with an open buffer:
                // the buffer's live diagnostics win over the on-disk scan (open-buffer precedence).
                if !open.contains_key(&uri) {
                    metrics.publishes += 1;
                    metrics.diagnostics_emitted += diags.len() as u64;
                    metrics.discovered += 1;
                    publish(&mut w, &uri, diags).await?;
                }
            }
            Some(path) = watch_rx.recv() => {
                // A filesystem event on a watched config subtree. Only act on recognized config files, and
                // never overwrite an open buffer's diagnostics with disk content (open-buffer precedence).
                if is_recognized_config(&path) {
                    let uri = path_to_uri(&path);
                    if !open.contains_key(&uri) {
                        if pending.insert(uri, Pending::Disk).is_some() {
                            metrics.debounced += 1; // a burst of FS events for one file coalesces to one lint
                        }
                        deadline = Some(tokio::time::Instant::now() + DEBOUNCE);
                    }
                }
            }
            _ = flush, if deadline.is_some() => {
                deadline = None;
                for (uri, src) in std::mem::take(&mut pending) {
                    match src {
                        Pending::Buffer(text) => {
                            publish_timed(&mut w, &uri, &text, home.as_deref(), &mut metrics, trace).await?;
                        }
                        Pending::Disk => {
                            // Re-check precedence at flush time (a buffer may have opened since).
                            if let Some(text) = open.get(&uri) {
                                let text = text.clone();
                                publish_timed(&mut w, &uri, &text, home.as_deref(), &mut metrics, trace).await?;
                            } else if let Ok(text) = std::fs::read_to_string(uri_to_path(&uri)) {
                                publish_timed(&mut w, &uri, &text, home.as_deref(), &mut metrics, trace).await?;
                            } else {
                                // Gone from disk: clear its badge (SPEC-0006 PERF5 delete handling).
                                publish_empty(&mut w, &uri, &mut metrics).await?;
                            }
                        }
                    }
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
