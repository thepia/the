// Resolve which `the` binary the extension runs as the language server (`the proxy lsp`). Extracted from
// extension.ts as a PURE function (no `vscode`, no ambient `os`/`fs`) so the choice can be unit-tested
// exhaustively: the inputs that drive the decision are passed in, and the filesystem probe is injected.
//
// The extension ships a BUNDLED `the` + `thepiad` under `bin/` so it is self-contained and immune to PATH
// gaps and to the `~/.thepia/bin/thepia` re-exec collision with the cli `.app` (a different product).
//
// The contract, in priority order:
//   1. An explicit, non-default `serverPath` is honored VERBATIM (leading `~/` expanded to the home dir).
//      This is the escape hatch for a local `target/release/the`, so it must win over everything.
//   2. In DEVELOPMENT (F5 Extension Host) always the bundled binary, never a stale `~/.thepia/bin` from a
//      released install, so a developer tests exactly what they built.
//   3. Otherwise prefer the INSTALLED `~/.thepia/bin/the` if it exists, else fall back to the bundled
//      binary if it exists, else the bare name `the` (let the OS resolve it on PATH).
//
// TODO(WORK-0098): installed-first (step 3) is specified as WRONG and to be REPLACED by latest-wins within
// the same channel, decided by SNIFFING each candidate's embedded manifest (version + channel + build)
// WITHOUT running it (SPEC-0009 CAP8/CAP8.1 in thepia-app-spec; WORK-0098 change #2/#3). A `cli` build wins
// over the public one even at a lower version (by `build`); a copy whose identity cannot be sniffed counts
// as older. Not yet buildable here: the sniffable version/channel/build fields do not exist in the manifest
// yet, and the extension has no sniff path. Until that lands this stays installed-first; the tests in
// test/resolveCommand.test.ts marked "WORK-0098" pin the CURRENT behaviour and flip to the new one then.

import * as os from "os";
import * as path from "path";
import * as fs from "fs";

export interface ResolveEnv {
  /** Where the bundled `bin/` lives — `context.extensionUri.fsPath`. */
  extensionPath: string;
  /** `context.extensionMode === vscode.ExtensionMode.Development`. */
  isDevelopment: boolean;
  /** Home directory; defaults to `os.homedir()`. Injectable for tests. */
  homedir?: string;
  /** Existence probe; defaults to `fs.existsSync`. Injectable for tests. */
  exists?: (p: string) => boolean;
}

/**
 * Decide the server command. `configured` is the `thepia.lsp.serverPath` setting (default `"the"`).
 * Returns an absolute path to a binary, or the bare name `"the"` when nothing concrete is found.
 */
export function resolveServerCommand(configured: string, env: ResolveEnv): string {
  const homedir = env.homedir ?? os.homedir();
  const exists = env.exists ?? fs.existsSync;

  // (1) Explicit, non-default path wins, verbatim (with `~/` expansion).
  if (configured && configured !== "the") {
    return configured.startsWith("~/")
      ? path.join(homedir, configured.slice(2))
      : configured;
  }

  const bundled = path.join(env.extensionPath, "bin", "the");

  // (2) Development host: always the freshly-built bundled binary.
  if (env.isDevelopment) {
    return bundled;
  }

  // (3) Released host: installed-first, then bundled, then bare name.
  const installed = path.join(homedir, ".thepia", "bin", "the");
  if (exists(installed)) return installed;
  return exists(bundled) ? bundled : "the";
}
