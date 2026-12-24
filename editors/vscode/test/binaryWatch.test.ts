import assert from "node:assert/strict";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import { watchBinary } from "../src/binaryWatch.ts";

const sleep = (ms: number) => new Promise((done) => setTimeout(done, ms));
const fast = { interval: 20, settle: 100 };

test("reports a binary appearing and being replaced, once each, and not its removal", async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "binary-watch-"));
  const file = path.join(root, "bin", "the");
  let calls = 0;
  const watch = watchBinary(file, () => calls++, fast);
  t.after(() => {
    watch.dispose();
    fs.rmSync(root, { recursive: true, force: true });
  });

  await sleep(200);
  assert.equal(calls, 0, "nothing installed yet");

  // The folder does not exist either when watching begins.
  fs.mkdirSync(path.dirname(file));
  fs.writeFileSync(file, "one");
  await sleep(400);
  assert.equal(calls, 1, "installed");

  fs.rmSync(file);
  await sleep(400);
  assert.equal(calls, 1, "removed");

  fs.writeFileSync(file, "second");
  await sleep(400);
  assert.equal(calls, 2, "installed again");
});

test("follows a symlink to the file that is replaced", async (t) => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "binary-watch-"));
  const target = path.join(root, "app");
  const link = path.join(root, "the");
  fs.writeFileSync(target, "one");
  fs.symlinkSync(target, link);
  let calls = 0;
  const watch = watchBinary(link, () => calls++, fast);
  t.after(() => {
    watch.dispose();
    fs.rmSync(root, { recursive: true, force: true });
  });

  await sleep(200);
  assert.equal(calls, 0, "already there");
  fs.writeFileSync(target, "a newer build");
  await sleep(400);
  assert.equal(calls, 1);
});
