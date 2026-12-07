import { test } from "node:test";
import assert from "node:assert/strict";
import * as acp from "@agentclientprotocol/sdk";
import { acpFailure } from "../src/acpError.ts";

test("names the method and keeps the daemon's reason", () => {
  const outside = "path is outside session roots";
  const cases: [string, acp.RequestError, string][] = [
    [
      "fs/read_text_file",
      new acp.RequestError(-32603, "Internal error", outside),
      `fs/read_text_file failed: ${outside}`,
    ],
    [
      "fs/write_text_file",
      new acp.RequestError(-32603, "Internal error", "symlink in path"),
      "fs/write_text_file failed: symlink in path",
    ],
    [
      "terminal/create",
      new acp.RequestError(-32603, "Internal error", "no such command"),
      "terminal/create failed: no such command",
    ],
    // Object data is encoded rather than dropped.
    [
      "terminal/wait_for_exit",
      new acp.RequestError(-32603, "Internal error", { reason: "gone" }),
      'terminal/wait_for_exit failed: {"reason":"gone"}',
    ],
    // Without data the code is the only thing telling refusals apart.
    [
      "terminal/output",
      new acp.RequestError(-32603, "Internal error"),
      "terminal/output failed: Internal error (code -32603)",
    ],
    // Blank data is not a reason either.
    [
      "terminal/output",
      new acp.RequestError(-32603, "Internal error", "   "),
      "terminal/output failed: Internal error (code -32603)",
    ],
  ];
  for (const [method, err, expected] of cases) {
    const wrapped = acpFailure(method, err);
    assert.equal(wrapped.message, expected);
    assert.equal(wrapped.cause, err);
  }
});

test("passes a non-ACP error's message through", () => {
  const failure = acpFailure("terminal/create", new Error("socket closed"));
  assert.equal(failure.message, "terminal/create failed: socket closed");
  assert.equal(
    acpFailure("terminal/create", "boom").message,
    "terminal/create failed: boom",
  );
});
