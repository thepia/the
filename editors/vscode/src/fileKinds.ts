// The file-kind registry (WORK-0052): one table of the agent-config file kinds we recognize. It drives
// the document selector (what we lint), language-agnostic activation (by PATH, never the status-bar
// languageId), and — later — type-conflict detection and the coexistence notices. Recognizing a kind is
// decoupled from linting it: the broader set is recognized now, linting is scoped to `lint: true`.
//
// Matching is PATH-based (`vscode.languages.match` over scheme+pattern filters), so a file re-typed to a
// foreign language (e.g. another extension associating `.claude/agents/*.md` with `chatagent`) is still
// recognized and still linted — the type never gates us.

import * as vscode from "vscode";

export interface FileKind {
  /** Stable id. */
  id: string;
  /** Path globs that identify this kind (language-agnostic). */
  globs: string[];
  /** The canonical languageId VS Code would use (markdown / json). For future conflict detection. */
  languageId: string;
  /** Whether we publish diagnostics for it today (vs recognize-only, for coexistence). */
  lint: boolean;
  /** Known competing extension ids on this kind (for the coexistence notice, a later increment). */
  competitors?: string[];
}

export const FILE_KINDS: FileKind[] = [
  { id: "skill", globs: ["**/SKILL.md"], languageId: "markdown", lint: true, competitors: ["avifenesh.agnix"] },
  { id: "claude-agent", globs: ["**/.claude/agents/**/*.md"], languageId: "markdown", lint: true, competitors: ["avifenesh.agnix", "agentlint.agentlint"] },
  // Recognized for coexistence / conflict handling; not linted yet.
  { id: "agents-md", globs: ["**/AGENTS.md"], languageId: "markdown", lint: false, competitors: ["avifenesh.agnix"] },
  { id: "claude-md", globs: ["**/CLAUDE.md"], languageId: "markdown", lint: false },
  { id: "cursor-rule", globs: ["**/.cursorrules", "**/.cursor/rules/**/*.mdc"], languageId: "markdown", lint: false, competitors: ["nedcodes.cursor-lint"] },
  { id: "mcp-config", globs: ["**/.vscode/mcp.json"], languageId: "jsonc", lint: false },
];

/** A path-based document filter (no `language`, so matching ignores the status-bar type). The plain
 * `{ scheme, pattern }` shape satisfies both `vscode.languages.match` and the language client's selector. */
type PathFilter = { scheme: string; pattern: string };

function filters(kind: FileKind): PathFilter[] {
  return kind.globs.map((pattern) => ({ scheme: "file", pattern }));
}

/** The document selector the language client lints: every `lint: true` kind's path filters. */
export function lintSelector(): PathFilter[] {
  return FILE_KINDS.filter((k) => k.lint).flatMap(filters);
}

/** The recognized kind for a document (by path), or undefined. Recognizes the full set, not just lint kinds. */
export function kindOf(doc: vscode.TextDocument): FileKind | undefined {
  return FILE_KINDS.find((k) => vscode.languages.match(filters(k), doc) > 0);
}

/** Whether a document is a file we lint today (path-based, language-agnostic). */
export function isLintFile(doc: vscode.TextDocument): boolean {
  const k = kindOf(doc);
  return !!k && k.lint;
}
