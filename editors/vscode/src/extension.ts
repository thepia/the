// The Thepia Agent Config VS Code extension (WORK-0046 #6, ST-13).
//
// A thin LSP client: it spawns `thepiad --lsp` over stdio and routes SKILL.md and agent-definition
// files to it, so the-skills / the-agents lint findings show up as live editor diagnostics. All the
// language-server logic lives in the daemon (crates/the-daemon/src/lsp.rs); this is only the VS Code
// transport glue. Under Remote-SSH it works unchanged: vscode-server runs the extension host on the
// remote node, so `thepiad` is launched there, next to the files it lints.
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

let client: LanguageClient | undefined;
let status: vscode.StatusBarItem | undefined;
let started = false;

// Resolve the server command. `thepia use +language-server` installs thepiad to ~/.thepia/bin, which
// is not necessarily on a GUI VS Code's PATH, so when the setting is left at the default `thepiad` we
// prefer that known install path and fall back to a PATH lookup. An explicit serverPath is honored
// verbatim (with a leading `~` expanded).
function resolveCommand(configured: string): string {
  if (configured !== "thepiad") {
    return configured.startsWith("~/")
      ? path.join(os.homedir(), configured.slice(2))
      : configured;
  }
  const installed = path.join(os.homedir(), ".thepia", "bin", "thepiad");
  return fs.existsSync(installed) ? installed : "thepiad";
}

function makeClient(command: string): LanguageClient {
  const cfg = vscode.workspace.getConfiguration("thepia.lsp");
  const args = cfg.get<string[]>("serverArgs", ["--lsp"]);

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
  };

  return new LanguageClient(
    "thepiaAgentConfig",
    "Thepia Agent Config",
    serverOptions,
    clientOptions,
  );
}

// Create the status-bar item on activation so the extension's presence is always visible (and a clean
// file — no findings — is never mistaken for a dead server). It starts in an idle state and is updated
// as the server starts / runs / errors.
function ensureStatusBar(context: vscode.ExtensionContext): void {
  if (status) return;
  status = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
  status.text = "$(circle-outline) Thepia";
  status.tooltip = "Thepia agent-config language server (idle — open a SKILL.md or .claude/agents/*.md)";
  status.command = "thepia.lsp.showOutput";
  status.show();
  context.subscriptions.push(status);
}

// Start the language server once, lazily. The status item is created up-front (ensureStatusBar); here we
// only flip it through starting → running / error so idle windows still show the extension is present.
async function startClient(context: vscode.ExtensionContext): Promise<void> {
  if (started) return;
  started = true;

  const command = resolveCommand(
    vscode.workspace.getConfiguration("thepia.lsp").get<string>("serverPath", "thepiad"),
  );

  ensureStatusBar(context);
  if (status) {
    status.text = "$(loading~spin) Thepia";
    status.tooltip = `Thepia agent-config language server: ${command} --lsp`;
  }

  client = makeClient(command);
  client.onDidChangeState((e) => {
    if (!status) return;
    if (e.newState === State.Running) {
      status.text = "$(check) Thepia";
    } else if (e.newState === State.Starting) {
      status.text = "$(loading~spin) Thepia";
    } else {
      status.text = "$(error) Thepia";
    }
  });

  try {
    await client.start();
  } catch (err) {
    if (status) status.text = "$(error) Thepia";
    vscode.window.showErrorMessage(
      `Thepia Agent Config: could not start the language server (\`${command} --lsp\`). ` +
        `Set \`thepia.lsp.serverPath\` to your thepiad binary. (${err})`,
    );
  }
}

export function activate(context: vscode.ExtensionContext): void {
  // Presence is visible immediately, before any server start, so "is it even running?" is answerable.
  ensureStatusBar(context);

  // Commands are registered up-front (not only after the server starts) so the editor-title "Analyze
  // with Thepia" button works even before the server has lazily started.
  context.subscriptions.push(
    vscode.commands.registerCommand("thepia.lsp.showOutput", () => client?.outputChannel.show()),
    vscode.commands.registerCommand("thepia.lsp.analyze", async () => {
      // Our analysis is continuous (we re-lint on every edit); this button guarantees the server is
      // running and surfaces the findings. It also starts us on demand on a file we would lint.
      if (!started) await startClient(context);
      await vscode.commands.executeCommand("workbench.actions.view.problems");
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
