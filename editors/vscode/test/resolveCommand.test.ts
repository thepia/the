// Exhaustive coverage of the "which `the` binary do we run" decision (resolveServerCommand). The function
// is pure and takes an injected `exists` probe, so every branch is tested deterministically with no real
// filesystem and no vscode host. If the choice is ever wrong in production, it is wrong here first.

import assert from "node:assert/strict";
import * as path from "node:path";
import { test } from "node:test";
import { resolveServerCommand, type ResolveEnv } from "../src/resolveCommand.ts";

const HOME = "/home/dev";
const EXT = "/ext/thepia-vscode";
const bundled = path.join(EXT, "bin", "the");
const installed = path.join(HOME, ".thepia", "bin", "the");

// A base released-host environment: not development, fixed home, and an injected filesystem listing the
// paths that "exist". Each test overrides what it needs.
function env(over: Partial<ResolveEnv> & { present?: string[] } = {}): ResolveEnv {
  const present = new Set(over.present ?? []);
  return {
    extensionPath: EXT,
    isDevelopment: over.isDevelopment ?? false,
    homedir: over.homedir ?? HOME,
    exists: over.exists ?? ((p: string) => present.has(p)),
  };
}

// --- (1) explicit, non-default serverPath wins, verbatim ------------------------------------------------

test("explicit absolute serverPath is honored verbatim, even in development and even if it does not exist", () => {
  const p = "/opt/builds/target/release/the";
  assert.equal(resolveServerCommand(p, env({ present: [] })), p);
  assert.equal(resolveServerCommand(p, env({ isDevelopment: true })), p);
});

test("explicit serverPath with a leading ~/ expands to the home dir", () => {
  assert.equal(
    resolveServerCommand("~/code/the/target/release/the", env()),
    path.join(HOME, "code/the/target/release/the"),
  );
});

test("a relative explicit serverPath is returned as-is (OS/PATH resolves it, not us)", () => {
  assert.equal(resolveServerCommand("the-nightly", env()), "the-nightly");
});

test("an explicit path wins over an installed binary (the escape hatch must not be overridden)", () => {
  const p = "/custom/the";
  assert.equal(resolveServerCommand(p, env({ present: [installed, bundled] })), p);
});

// --- (2) development host: always the bundled binary ----------------------------------------------------

test("development host uses the bundled binary, never a stale installed one", () => {
  // installed exists, but development must ignore it and run exactly what was built.
  assert.equal(
    resolveServerCommand("the", env({ isDevelopment: true, present: [installed, bundled] })),
    bundled,
  );
});

test("development host returns the bundled path even when the bundled binary is absent (F5, pre-build)", () => {
  assert.equal(resolveServerCommand("the", env({ isDevelopment: true, present: [] })), bundled);
});

// --- (3) released host: installed-first, then bundled, then bare name -----------------------------------

test("released host prefers the installed ~/.thepia/bin/the when it exists", () => {
  assert.equal(resolveServerCommand("the", env({ present: [installed] })), installed);
});

test("released host prefers installed over bundled when BOTH exist (current installed-first contract)", () => {
  // WORK-0098 will change THIS case to latest-wins by version; until then, installed wins. When the
  // version-aware selection lands, update this assertion to the newer of the two.
  assert.equal(resolveServerCommand("the", env({ present: [installed, bundled] })), installed);
});

test("released host falls back to the bundled binary when nothing is installed", () => {
  assert.equal(resolveServerCommand("the", env({ present: [bundled] })), bundled);
});

test("released host falls back to the bare name `the` when neither installed nor bundled exists", () => {
  assert.equal(resolveServerCommand("the", env({ present: [] })), "the");
});

// --- default-equivalent inputs behave like the "the" default -------------------------------------------

test("an empty serverPath is treated as the default (not an explicit path)", () => {
  // `configured && configured !== "the"` is false for "", so it takes the default resolution path.
  assert.equal(resolveServerCommand("", env({ present: [installed] })), installed);
  assert.equal(resolveServerCommand("", env({ present: [] })), "the");
});

test("the literal default `the` takes the resolution path, not the verbatim branch", () => {
  assert.equal(resolveServerCommand("the", env({ present: [bundled] })), bundled);
});
