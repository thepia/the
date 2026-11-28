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

// Start the language server once, lazily. Created on first real need so idle windows (no agent files
// open) spawn no `thepiad` process and show no status item.
async function startClient(context: vscode.ExtensionContext): Promise<void> {
  if (started) return;
  started = true;

  const command = resolveCommand(
    vscode.workspace.getConfiguration("thepia.lsp").get<string>("serverPath", "thepiad"),
  );

  // A status-bar item so it is visible that the server is alive — otherwise a clean file (no findings)
  // is indistinguishable from the extension not running. Clicking it opens the server's output log.
  status = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
  status.text = "$(loading~spin) Thepia LSP";
  status.tooltip = `Thepia agent-config language server: ${command} --lsp`;
  status.command = "thepia.lsp.showOutput";
  status.show();
  context.subscriptions.push(status);

  client = makeClient(command);
  client.onDidChangeState((e) => {
    if (!status) return;
    if (e.newState === State.Running) {
      status.text = "$(check) Thepia LSP";
    } else if (e.newState === State.Starting) {
      status.text = "$(loading~spin) Thepia LSP";
    } else {
      status.text = "$(error) Thepia LSP";
    }
  });

  try {
    await client.start();
  } catch (err) {
    if (status) status.text = "$(error) Thepia LSP";
    vscode.window.showErrorMessage(
      `Thepia Agent Config: could not start the language server (\`${command} --lsp\`). ` +
        `Set \`thepia.lsp.serverPath\` to your thepiad binary. (${err})`,
    );
  }
}

export function activate(context: vscode.ExtensionContext): void {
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

  // Language-agnostic, lazy start: begin the moment a file we lint is open — matched by PATH, not by the
  // status-bar languageId — so a re-typed (foreign-language) file still triggers us.
  const maybeStart = (doc: vscode.TextDocument) => {
    if (!started && isLintFile(doc)) void startClient(context);
  };
  vscode.workspace.textDocuments.forEach(maybeStart);
  if (vscode.window.activeTextEditor) maybeStart(vscode.window.activeTextEditor.document);
  context.subscriptions.push(vscode.workspace.onDidOpenTextDocument(maybeStart));
}

export async function deactivate(): Promise<void> {
  if (client) {
    await client.stop();
    client = undefined;
  }
}
