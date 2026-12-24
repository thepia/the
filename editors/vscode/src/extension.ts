// The Thepia Personal Flows VS Code extension (WORK-0046 #6, ST-13).
//
// A thin LSP client: it spawns `the proxy lsp` over stdio and routes SKILL.md and agent-definition
// files to it, so the-skills / the-agents lint findings show up as live editor diagnostics. The editor
// talks ONLY to the `the` CLI, never to `thepiad` directly (ADR-0008, POL-07): `the proxy lsp` owns
// backend resolution (a parent-controlled `thepiad` worker today, the resident daemon later), so the
// extension contains no lint logic and no knowledge of the backend, it merely routes. Under Remote-SSH
// it works unchanged: vscode-server runs the extension host on the remote node, so `the` is launched
// there, next to the files it lints.
//
// Coexistence (WORK-0052): the files we recognize and lint are matched by PATH (the file-kind registry),
// never by the status-bar languageId, so another extension re-typing a file (e.g. to `chatagent`) cannot
// disable us. Activation is language-agnostic and lazy: the server starts the first time a file we lint is
// actually open, so a re-typed file still triggers us and idle windows spawn nothing.

import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import * as vscode from "vscode";
import {
  LanguageClient,
  LanguageClientOptions,
  ServerOptions,
  State,
  TransportKind,
} from "vscode-languageclient/node";
import { isLintFile, lintSelector } from "./fileKinds";
import { watchBinary } from "./binaryWatch";

let client: LanguageClient | undefined;
let status: vscode.StatusBarItem | undefined;
let started = false;

// A dedicated, timestamped log channel ("Thepia Personal Flows" in the Output panel), so the extension's
// lifecycle is visible (ED4 server transparency): binary resolution, server start/ready/fail, re-lints,
// and findings summaries. It is also the language client's own channel, so LSP trace lands here too. This
// is logging, not lint logic (POL-07): it reports what the thin client does, it computes no findings.
let log: vscode.LogOutputChannel | undefined;

// Server lifecycle as the extension sees it, kept distinct from the findings state so the status bar can
// reflect both ("running, 3 issues" vs "failed to start").
// `scanning` is the honest UNKNOWN state: the server is up but has not yet published findings, so we do
// NOT yet have a verdict (showing a `check` then would assert "all clear" before we know — PRX, the
// reported icon bug). It resolves to the findings-based display once diagnostics arrive (or a short settle
// for a genuinely clean workspace).
type ServerState = "idle" | "starting" | "scanning" | "running" | "error";
let serverState: ServerState = "idle";
// Fallback: flip `scanning` -> `running` if no diagnostics arrive shortly (empty/clean workspace).
let scanSettle: NodeJS.Timeout | undefined;
// Set while WE stop/restart the client, so an unexpected Stopped (a real crash) is told apart from one
// we initiated and only the real crash surfaces the actionable warning (PRX4).
let intentionalStop = false;
// The resolved server command path, remembered so a start-failure warning can name it.
let resolvedCommand = "the";

// Resolve the server command (the `the` CLI; the editor runs `the proxy lsp`). The extension ships a
// BUNDLED `the` + `thepiad` under `bin/` so it is self-contained and immune to PATH gaps and to the
// `~/.thepia/bin/thepia` re-exec collision with the cli `.app` (a different product). Resolution:
//   - an explicit, non-default `serverPath` is honored verbatim (leading `~` expanded);
//   - in DEVELOPMENT (F5 Extension Host) always the bundled binary, never a stale `~/.thepia/bin`;
//   - otherwise prefer the installed `~/.thepia/bin/the`, falling back to the bundled binary.
// TODO(WORK-0098): make this TRUE latest-wins by version within the SAME variant (channel), comparing
// the bundled vs installed `the` and running the newer, instead of the current installed-first order.
function resolveCommand(context: vscode.ExtensionContext, configured: string): string {
  if (configured && configured !== "the") {
    return configured.startsWith("~/")
      ? path.join(os.homedir(), configured.slice(2))
      : configured;
  }
  const bundled = path.join(context.extensionUri.fsPath, "bin", "the");
  if (context.extensionMode === vscode.ExtensionMode.Development) {
    return bundled;
  }
  const installed = path.join(os.homedir(), ".thepia", "bin", "the");
  if (fs.existsSync(installed)) return installed;
  return fs.existsSync(bundled) ? bundled : "the";
}

function makeClient(command: string): LanguageClient {
  const cfg = vscode.workspace.getConfiguration("thepia.lsp");
  const args = cfg.get<string[]>("serverArgs", ["proxy", "lsp"]);

  // One server process, speaking stdio. `the` lint engines are synchronous, so no special env is needed.
  const serverOptions: ServerOptions = {
    run: { command, args, transport: TransportKind.stdio },
    debug: { command, args, transport: TransportKind.stdio },
  };

  // The document selector comes from the file-kind registry (path-based, language-agnostic). It matches
  // the kinds we lint by PATH, so a foreign languageId on the file does not change what we lint.
  const clientOptions: LanguageClientOptions = {
    documentSelector: lintSelector(),
    synchronize: { configurationSection: "thepia.lsp" },
    outputChannel: log,
    traceOutputChannel: log,
  };

  return new LanguageClient(
    "thepiaAgentFlows",
    "Thepia Personal Flows",
    serverOptions,
    clientOptions,
  );
}

// --- Findings aggregation (presentation only; the server computes the findings, we summarise them) -------

interface Findings {
  errors: number;
  warnings: number;
  infos: number;
  files: number;
  items: { uri: vscode.Uri; diag: vscode.Diagnostic }[];
}

// Collect every `thepia`-sourced diagnostic across the whole workspace. Because the server does
// whole-configuration discovery (SCOPE1), this is the overall workspace picture, not just open files.
function collectFindings(): Findings {
  const out: Findings = { errors: 0, warnings: 0, infos: 0, files: 0, items: [] };
  for (const [uri, diags] of vscode.languages.getDiagnostics()) {
    const ours = diags.filter((d) => d.source === "thepia");
    if (ours.length === 0) continue;
    out.files += 1;
    for (const diag of ours) {
      out.items.push({ uri, diag });
      if (diag.severity === vscode.DiagnosticSeverity.Error) out.errors += 1;
      else if (diag.severity === vscode.DiagnosticSeverity.Warning) out.warnings += 1;
      else out.infos += 1;
    }
  }
  return out;
}

const FEW = 8; // at or below this many findings, the tooltip lists them; above it, it shows stats.

function codeOf(diag: vscode.Diagnostic): string {
  const c = diag.code;
  if (c && typeof c === "object" && "value" in c) return String(c.value);
  return c === undefined ? "" : String(c);
}

// Build the status-bar tooltip: a useful summary of the overall workspace findings (req 1). None -> say
// so; a few -> list them; many -> stats. Rendered as trusted markdown so the action links are clickable.
function buildTooltip(f: Findings): vscode.MarkdownString {
  const md = new vscode.MarkdownString();
  md.isTrusted = true;
  md.supportThemeIcons = true;

  if (serverState === "error") {
    md.appendMarkdown("$(circle-slash) **Thepia** — the language server failed to start.\n\n");
    md.appendMarkdown("Set `thepia.lsp.serverPath`, or run `thepia use +vscode`.\n\n");
  } else if (serverState === "starting") {
    md.appendMarkdown("$(loading~spin) **Thepia** — the language server is starting…\n\n");
  } else if (serverState === "idle") {
    md.appendMarkdown("$(circle-outline) **Thepia** — idle. Open a `SKILL.md` or `.claude/agents/*.md`.\n\n");
  } else {
    const total = f.errors + f.warnings + f.infos;
    if (total === 0) {
      md.appendMarkdown("$(check) **Thepia** — no issues in the workspace agent configuration.\n\n");
    } else if (total <= FEW) {
      md.appendMarkdown(`**Thepia** — ${summaryLine(f)}\n\n`);
      for (const { uri, diag } of f.items.slice(0, FEW)) {
        const rel = vscode.workspace.asRelativePath(uri, false);
        const line = diag.range.start.line + 1;
        const code = codeOf(diag);
        md.appendMarkdown(`- ${sevIcon(diag.severity)} \`${rel}:${line}\`${code ? ` **${code}**` : ""} — ${trim(diag.message, 80)}\n`);
      }
      md.appendMarkdown("\n");
    } else {
      md.appendMarkdown(`**Thepia** — ${summaryLine(f)}\n\n`);
      md.appendMarkdown(`Across **${f.files}** file${f.files === 1 ? "" : "s"}. Top issues:\n`);
      for (const [code, n] of topCodes(f, 3)) {
        md.appendMarkdown(`- **${code || "(no code)"}** — ${n}\n`);
      }
      md.appendMarkdown("\n");
    }
  }

  md.appendMarkdown(
    "[$(checklist) Problems](command:workbench.actions.view.problems) · " +
      "[$(sync) Re-lint](command:thepia.lsp.relint) · " +
      "[$(output) Output](command:thepia.lsp.showOutput)\n\n" +
      "_Click the status item for all actions._",
  );
  return md;
}

function summaryLine(f: Findings): string {
  const parts: string[] = [];
  if (f.errors) parts.push(`${f.errors} error${f.errors === 1 ? "" : "s"}`);
  if (f.warnings) parts.push(`${f.warnings} warning${f.warnings === 1 ? "" : "s"}`);
  if (f.infos) parts.push(`${f.infos} note${f.infos === 1 ? "" : "s"}`);
  return parts.join(", ");
}

function topCodes(f: Findings, n: number): [string, number][] {
  const counts = new Map<string, number>();
  for (const { diag } of f.items) {
    const c = codeOf(diag);
    counts.set(c, (counts.get(c) ?? 0) + 1);
  }
  return [...counts.entries()].sort((a, b) => b[1] - a[1]).slice(0, n);
}

function sevIcon(s: vscode.DiagnosticSeverity): string {
  if (s === vscode.DiagnosticSeverity.Error) return "$(error)";
  if (s === vscode.DiagnosticSeverity.Warning) return "$(warning)";
  return "$(info)";
}

function trim(s: string, n: number): string {
  const one = s.replace(/\s+/g, " ").trim();
  return one.length > n ? `${one.slice(0, n - 1)}…` : one;
}

// Update the status-bar icon, text, colour, and tooltip from the server state + the overall findings
// (reqs 1 & 2). The icon indicates the overall state; the count rides alongside; the tooltip summarises.
function updateStatusBar(): void {
  if (!status) return;
  const errBg = new vscode.ThemeColor("statusBarItem.errorBackground");
  const warnBg = new vscode.ThemeColor("statusBarItem.warningBackground");

  if (serverState === "idle") {
    status.text = "$(circle-outline) Thepia";
    status.backgroundColor = undefined;
  } else if (serverState === "starting") {
    status.text = "$(loading~spin) Thepia";
    status.backgroundColor = undefined;
  } else if (serverState === "scanning") {
    // Unknown-yet: up but no verdict in. A distinct spinner, never a `check`/`warning`.
    status.text = "$(sync~spin) Thepia";
    status.backgroundColor = undefined;
  } else if (serverState === "error") {
    status.text = "$(circle-slash) Thepia";
    status.backgroundColor = errBg;
  } else {
    const f = collectFindings();
    const total = f.errors + f.warnings + f.infos;
    if (f.errors > 0) {
      status.text = `$(error) Thepia ${total}`;
      status.backgroundColor = errBg;
    } else if (f.warnings > 0) {
      status.text = `$(warning) Thepia ${total}`;
      status.backgroundColor = warnBg;
    } else {
      status.text = total > 0 ? `$(info) Thepia ${total}` : "$(check) Thepia";
      status.backgroundColor = undefined;
    }
  }
  status.tooltip = buildTooltip(collectFindings());
}

// Create the status-bar item on activation so the extension's presence is always visible (and a clean
// file — no findings — is never mistaken for a dead server). Clicking it opens the action menu (req 3).
function ensureStatusBar(context: vscode.ExtensionContext): void {
  if (status) return;
  status = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
  status.name = "Thepia Personal Flows";
  status.command = "thepia.lsp.menu";
  context.subscriptions.push(status);
  updateStatusBar();
  status.show();
}

// Start the language server once, lazily. The status item is created up-front (ensureStatusBar); here we
// only flip serverState so idle windows still show the extension is present.
async function startClient(context: vscode.ExtensionContext): Promise<void> {
  if (started) return;
  started = true;

  const command = resolveCommand(
    context,
    vscode.workspace.getConfiguration("thepia.lsp").get<string>("serverPath", "the"),
  );
  resolvedCommand = command;

  ensureStatusBar(context);
  serverState = "starting";
  updateStatusBar();
  log?.info(`Starting language server: ${command} ${(vscode.workspace.getConfiguration("thepia.lsp").get<string[]>("serverArgs", ["proxy", "lsp"])).join(" ")}`);

  client = makeClient(command);
  client.onDidChangeState((e) => {
    if (e.newState === State.Running) {
      // Up, but findings are not in yet -> the honest `scanning` (unknown) state, not a premature verdict.
      serverState = "scanning";
      const info = client?.initializeResult?.serverInfo;
      log?.info(`Language server ready${info ? `: ${info.name} ${info.version ?? ""}`.trimEnd() : ""}.`);
      const f = collectFindings();
      log?.info(`Workspace findings: ${f.errors + f.warnings + f.infos === 0 ? "none" : summaryLine(f)} (${f.files} file${f.files === 1 ? "" : "s"}).`);
      // Resolve to the verdict once diagnostics arrive (onDidChangeDiagnostics), or after a short settle
      // so a genuinely clean/empty workspace stops spinning and shows `check`.
      if (scanSettle) clearTimeout(scanSettle);
      scanSettle = setTimeout(() => {
        if (serverState === "scanning") {
          serverState = "running";
          updateStatusBar();
        }
      }, 1500);
    } else if (e.newState === State.Starting) {
      serverState = "starting";
    } else {
      serverState = "error";
      if (intentionalStop) {
        log?.info("Language server stopped (restart requested).");
      } else {
        // An UNEXPECTED stop (the crash-loop that VS Code eventually gives up on) gets an actionable
        // warning naming the most common cause — a stale/mismatched installed binary (PRX4).
        log?.warn("Language server stopped unexpectedly.");
        warnStartFailure(resolvedCommand, "the language server stopped unexpectedly (it may be crash-looping)");
      }
    }
    updateStatusBar();
  });

  try {
    await client.start();
  } catch (err) {
    serverState = "error";
    updateStatusBar();
    warnStartFailure(command, `could not start the language server (${err})`);
  }
}

// An actionable start-failure / crash diagnostic (PRX4): name the most common cause — a stale or
// mismatched installed binary — and the fix (reinstall + reload), with the resolved command in the log,
// rather than leaning on VS Code's generic "server crashed N times" notice.
function warnStartFailure(command: string, reason: string): void {
  log?.error(`${reason}. Resolved server command: \`${command} proxy lsp\`.`);
  void vscode.window
    .showErrorMessage(
      `Thepia Personal Flows: ${reason}. This is most often a stale or mismatched installed binary — ` +
        `reinstall with \`thepia use +vscode\`, then reload the window. Server: \`${command}\`.`,
      "Show Output",
    )
    .then((sel) => {
      if (sel === "Show Output") log?.show();
    });
}

// Rebuild the client from scratch (PRX5). Recovers even from the terminal `startFailed` state, where
// `client.restart()`/`stop()` throw ("Client is not running and can't be stopped. … state is:
// startFailed") and leave the indicator stuck — so recovery never needs a window reload. Dispose the
// dead client and construct a NEW one.
async function restartClient(context: vscode.ExtensionContext): Promise<void> {
  intentionalStop = true;
  if (client) {
    try {
      await client.stop();
    } catch {
      /* may be in a startFailed/stopped state; ignore and rebuild */
    }
    try {
      await client.dispose();
    } catch {
      /* dispose is best-effort */
    }
  }
  client = undefined;
  started = false;
  serverState = "idle";
  updateStatusBar();
  intentionalStop = false;
  await startClient(context);
}

// Re-lint the whole workspace (req 4). Today this re-runs the server's whole-configuration discovery by
// restarting the client, which also refreshes cross-file findings (name collisions, skills references).
// A lighter server-side `$/thepia/relint` request is the planned optimisation (see WORK-0051 / the
// re-lint-triggering plan); the extension only asks, it never lints.
async function relint(context: vscode.ExtensionContext): Promise<void> {
  // No live client, or it died (`error`): build a fresh one rather than restart a dead object (PRX5).
  if (!started || !client || serverState === "error") {
    await restartClient(context);
    return;
  }
  serverState = "scanning";
  updateStatusBar();
  log?.info("Re-linting the workspace (restarting the server to re-run whole-config discovery).");
  intentionalStop = true;
  try {
    await client.restart();
  } catch (err) {
    // The client was in a terminal state after all — recreate it (never leave the indicator stuck).
    log?.warn(`restart() failed (${err}); recreating the language client.`);
    await restartClient(context);
  } finally {
    intentionalStop = false;
  }
}

// The status-bar click menu (req 3): the available actions in one place.
async function showMenu(context: vscode.ExtensionContext): Promise<void> {
  const f = collectFindings();
  const total = f.errors + f.warnings + f.infos;
  type Item = vscode.QuickPickItem & { run: () => unknown };
  const items: Item[] = [
    {
      label: "$(checklist) Show problems",
      description: total > 0 ? summaryLine(f) : "no issues",
      run: () => vscode.commands.executeCommand("workbench.actions.view.problems"),
    },
    {
      label: "$(sync) Re-lint workspace",
      description: "re-check every recognized config file",
      run: () => relint(context),
    },
    {
      label: "$(output) Show server output",
      description: "the language server's log channel",
      run: () => client?.outputChannel.show(),
    },
    {
      label: "$(debug-restart) Restart language server",
      run: () => relint(context),
    },
    {
      label: "$(gear) Settings",
      description: "thepia.lsp.*",
      run: () => vscode.commands.executeCommand("workbench.action.openSettings", "thepia.lsp"),
    },
  ];
  const picked = await vscode.window.showQuickPick(items, {
    title: "Thepia Personal Flows",
    placeHolder: serverState === "running" ? (total > 0 ? summaryLine(f) : "no issues in the workspace") : `server ${serverState}`,
  });
  await picked?.run();
}

// Restart when `the` is installed or updated, so nobody has to ask: the installed `~/.thepia/bin/the`,
// or an explicit `serverPath`. A development host runs the bundled binary and watches nothing.
function watchServerBinary(context: vscode.ExtensionContext): void {
  if (context.extensionMode === vscode.ExtensionMode.Development) return;
  const configured = vscode.workspace.getConfiguration("thepia.lsp").get<string>("serverPath", "the");
  const file =
    configured && configured !== "the"
      ? resolveCommand(context, configured)
      : path.join(os.homedir(), ".thepia", "bin", "the");
  if (!path.isAbsolute(file)) return;

  const reload = () => {
    if (serverState === "starting") {
      setTimeout(reload, 1000);
      return;
    }
    // With nothing started and no folder open there is no server to have; opening a file starts one.
    if (!started && !vscode.workspace.workspaceFolders?.length) return;
    log?.info(`${file} was installed or updated; restarting the language server.`);
    void restartClient(context);
  };
  context.subscriptions.push(watchBinary(file, reload));
}

export function activate(context: vscode.ExtensionContext): void {
  // Create the log channel first so every later step (status bar, resolution, start) can report to it.
  log = vscode.window.createOutputChannel("Thepia Personal Flows", { log: true });
  context.subscriptions.push(log);
  log.info("Thepia Personal Flows extension activated.");

  // Presence is visible immediately, before any server start, so "is it even running?" is answerable.
  ensureStatusBar(context);

  // Commands are registered up-front (not only after the server starts) so the editor-title "Analyze
  // with Thepia" button and the status-bar menu work even before the server has lazily started.
  context.subscriptions.push(
    vscode.commands.registerCommand("thepia.lsp.showOutput", () => log?.show()),
    vscode.commands.registerCommand("thepia.lsp.menu", () => showMenu(context)),
    vscode.commands.registerCommand("thepia.lsp.relint", () => relint(context)),
    vscode.commands.registerCommand("thepia.lsp.restart", () => relint(context)),
    vscode.commands.registerCommand("thepia.lsp.analyze", async () => {
      // Our analysis is continuous (we re-lint on every edit); this button guarantees the server is
      // running and surfaces the findings. It also starts us on demand on a file we would lint.
      if (!started) await startClient(context);
      await vscode.commands.executeCommand("workbench.actions.view.problems");
    }),
  );

  watchServerBinary(context);

  // Keep the status bar's summary live as the server publishes findings.
  let pending: NodeJS.Timeout | undefined;
  context.subscriptions.push(
    vscode.languages.onDidChangeDiagnostics(() => {
      // First findings in -> the unknown `scanning` state resolves to the real verdict.
      if (serverState === "scanning") serverState = "running";
      if (pending) clearTimeout(pending);
      pending = setTimeout(() => updateStatusBar(), 200);
    }),
  );

  // Language-agnostic, lazy start: begin whenever a file we lint is open / visible / focused — matched by
  // PATH, not the status-bar languageId. We cover every way a lint file can already be present (restored
  // on reload) or appear later, so a pre-open file on reload is never missed.
  const maybeStart = (doc: vscode.TextDocument | undefined) => {
    if (!started && doc && isLintFile(doc)) void startClient(context);
  };
  vscode.workspace.textDocuments.forEach((d) => maybeStart(d));
  vscode.window.visibleTextEditors.forEach((e) => maybeStart(e.document));
  maybeStart(vscode.window.activeTextEditor?.document);
  context.subscriptions.push(
    vscode.workspace.onDidOpenTextDocument((d) => maybeStart(d)),
    vscode.window.onDidChangeActiveTextEditor((e) => maybeStart(e?.document)),
    vscode.window.onDidChangeVisibleTextEditors((es) => es.forEach((e) => maybeStart(e.document))),
  );

  // Eager start: when a workspace is open, start the server on activation even if no lint file is open,
  // so the whole configuration (user-level ~/.claude + the workspace roots) is discovered and every
  // recognized config file is flagged — the SCOPE1 behaviour. An empty window (no workspace folder)
  // still spawns nothing.
  if (!started && (vscode.workspace.workspaceFolders?.length ?? 0) > 0) void startClient(context);
  context.subscriptions.push(
    vscode.workspace.onDidChangeWorkspaceFolders(() => {
      if (!started && (vscode.workspace.workspaceFolders?.length ?? 0) > 0) void startClient(context);
    }),
  );
}

export async function deactivate(): Promise<void> {
  if (client) {
    await client.stop();
    client = undefined;
  }
}
