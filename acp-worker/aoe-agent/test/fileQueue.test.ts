import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test, { after } from "node:test";
import { fileKey, perFile, throwIfAborted } from "../src/fileQueue.ts";

const roots: string[] = [];

function tempDir(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "aoe-agent-queue-"));
  roots.push(dir);
  return dir;
}

after(() => {
  for (const root of roots) fs.rmSync(root, { recursive: true, force: true });
});

test("aliases of one file share a queue key", () => {
  const dir = tempDir();
  const file = path.join(dir, "a.txt");
  fs.writeFileSync(file, "x");
  const hard = path.join(dir, "hard.txt");
  fs.linkSync(file, hard);
  const symlink = path.join(dir, "sym.txt");
  fs.symlinkSync(file, symlink);

  assert.equal(fileKey(hard), fileKey(file));
  assert.equal(fileKey(symlink), fileKey(file));
});

test("a new file keys by its resolved parent directory", () => {
  const dir = tempDir();
  const real = path.join(dir, "real");
  fs.mkdirSync(real);
  const link = path.join(dir, "link");
  fs.symlinkSync(real, link);

  assert.equal(
    fileKey(path.join(link, "new.txt")),
    fileKey(path.join(real, "new.txt")),
  );
});

test("queued tasks for two spellings of one file run in order", async () => {
  const dir = tempDir();
  const file = path.join(dir, "a.txt");
  fs.writeFileSync(file, "x");
  const alias = path.join(dir, "alias.txt");
  fs.linkSync(file, alias);
  const order: string[] = [];
  let release: () => void = () => {};
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });

  const first = perFile(fileKey(file), async () => {
    order.push("first-start");
    await gate;
    order.push("first-end");
  });
  const second = perFile(fileKey(alias), async () => {
    order.push("second-start");
  });
  release();
  await Promise.all([first, second]);
  assert.deepEqual(order, ["first-start", "first-end", "second-start"]);
});

test("a cancelled queued task does not touch the file", async () => {
  const dir = tempDir();
  const file = path.join(dir, "a.txt");
  fs.writeFileSync(file, "before");
  const controller = new AbortController();
  let release: () => void = () => {};
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });

  const first = perFile(fileKey(file), async () => {
    await gate;
  });
  const cancelled = perFile(fileKey(file), async () => {
    throwIfAborted(controller.signal);
    fs.writeFileSync(file, "after");
  });
  controller.abort();
  release();
  await first;
  await assert.rejects(cancelled, /cancelled/);
  assert.equal(fs.readFileSync(file, "utf8"), "before");
});
