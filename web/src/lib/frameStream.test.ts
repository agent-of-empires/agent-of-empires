// @vitest-environment node
//
// Client half of the compressed live-frame stream. The server side is a
// connection-lifetime raw-deflate stream sync-flushed per frame
// (FrameDeflater in src/server/live_ws.rs, unit-tested there); node's zlib
// speaks the same format, so these tests produce real sync-flushed chunks
// and assert the inflater re-splits the plaintext records correctly.

import { describe, expect, it, vi } from "vitest";
import zlib from "node:zlib";
import { createFrameInflater } from "./frameStream";

function toArrayBuffer(u8: Uint8Array): ArrayBuffer {
  return u8.buffer.slice(u8.byteOffset, u8.byteOffset + u8.byteLength) as ArrayBuffer;
}

function makeDeflater() {
  const stream = zlib.createDeflateRaw();
  const pending: Buffer[] = [];
  stream.on("data", (c: Buffer) => pending.push(c));
  return (json: string): Promise<Uint8Array> => {
    const body = Buffer.from(json, "utf8");
    const len = Buffer.alloc(4);
    len.writeUInt32LE(body.length, 0);
    stream.write(Buffer.concat([len, body]));
    return new Promise((resolve) => {
      stream.flush(zlib.constants.Z_SYNC_FLUSH, () => {
        resolve(new Uint8Array(Buffer.concat(pending.splice(0))));
      });
    });
  };
}

describe("frameStream", () => {
  it("decodes sequential frames in order through one stream", async () => {
    const deflate = makeDeflater();
    const frames: string[] = [];
    const onError = vi.fn();
    const inflater = createFrameInflater((f) => frames.push(f), onError);
    const f1 = JSON.stringify({ type: "frame", content: "line one\n".repeat(50), rows: 24 });
    const f2 = JSON.stringify({ type: "frame", content: "line one\n".repeat(49) + "line two\n", rows: 24 });
    inflater.push(toArrayBuffer(await deflate(f1)));
    inflater.push(toArrayBuffer(await deflate(f2)));
    await vi.waitFor(() => expect(frames).toEqual([f1, f2]));
    expect(onError).not.toHaveBeenCalled();
    inflater.dispose();
  });

  it("reassembles a record split across pushed chunks", async () => {
    const deflate = makeDeflater();
    const frames: string[] = [];
    const inflater = createFrameInflater(
      (f) => frames.push(f),
      () => {},
    );
    const f1 = JSON.stringify({ type: "frame", content: "x".repeat(4000) });
    const compressed = await deflate(f1);
    const mid = Math.floor(compressed.length / 2);
    inflater.push(toArrayBuffer(compressed.subarray(0, mid)));
    inflater.push(toArrayBuffer(compressed.subarray(mid)));
    await vi.waitFor(() => expect(frames).toEqual([f1]));
    inflater.dispose();
  });
});
