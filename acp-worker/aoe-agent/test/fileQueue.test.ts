import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test, { after } from "node:test";
import { serializeMutation, throwIfAborted } from "../src/fileQueue.ts";

const roots: string[] = [];

function tempDir(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "aoe-agent-queue-"));
  roots.push(dir);
  return dir;
}

after(() => {
  for (const root of roots) fs.rmSync(root, { recursive: true, force: true });
});

test("mutations run in order for a host path and its mapped path", async () => {
  const order: string[] = [];
  let release: () => void = () => {};
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  let started: () => void = () => {};
  const firstStarted = new Promise<void>((resolve) => {
    started = resolve;
  });

  const first = serializeMutation(async () => {
    order.push("host-start");
    started();
    await gate;
    order.push("host-end");
  });
  await firstStarted;
  const second = serializeMutation(async () => {
    order.push("mapped-start");
  });
  await Promise.resolve();
  await Promise.resolve();
  assert.deepEqual(order, ["host-start"]);
  release();
  await Promise.all([first, second]);
  assert.deepEqual(order, ["host-start", "host-end", "mapped-start"]);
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

  const first = serializeMutation(async () => {
    await gate;
  });
  const cancelled = serializeMutation(async () => {
    throwIfAborted(controller.signal);
    fs.writeFileSync(file, "after");
  });
  controller.abort();
  release();
  await first;
  await assert.rejects(cancelled, /cancelled/);
  assert.equal(fs.readFileSync(file, "utf8"), "before");
});

test("a failed mutation does not block the next one", async () => {
  await assert.rejects(
    serializeMutation(async () => {
      throw new Error("failed");
    }),
    /failed/,
  );
  assert.equal(
    await serializeMutation(async () => "next"),
    "next",
  );
});
