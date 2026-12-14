import assert from "node:assert/strict";
import test from "node:test";
import { assistantMessage, toolMessage, turnMessages } from "../src/history.ts";

test("keeps the reply text and the tool calls it made", () => {
  const message = assistantMessage("Looking now.", [
    { toolCallId: "c1", toolName: "Read", input: { path: "a.ts" } },
  ]);
  assert.ok(message);
  assert.equal(message.role, "assistant");
  assert.deepEqual(message.content, [
    { type: "text", text: "Looking now." },
    { type: "tool-call", toolCallId: "c1", toolName: "Read", input: { path: "a.ts" } },
  ]);
});

test("drops a blank assistant turn", () => {
  assert.equal(assistantMessage("", []), null);
});

test("answers each call with a result", () => {
  const message = toolMessage([
    { toolCallId: "c1", toolName: "Read", output: { content: "x" }, failed: false },
    { toolCallId: "c2", toolName: "Bash", output: "boom", failed: true },
  ]);
  assert.ok(message);
  assert.equal(message.role, "tool");
  assert.deepEqual(message.content, [
    { type: "tool-result", toolCallId: "c1", toolName: "Read", output: { type: "json", value: { content: "x" } } },
    { type: "tool-result", toolCallId: "c2", toolName: "Bash", output: { type: "error-text", value: "boom" } },
  ]);
});

test("has no tool message when nothing ran", () => {
  assert.equal(toolMessage([]), null);
});

test("keeps one message pair per tool step, in stream order", () => {
  const messages = turnMessages([
    { kind: "text", text: "Reading." },
    { kind: "call", call: { toolCallId: "c1", toolName: "Read", input: { path: "a.ts" } } },
    { kind: "result", result: { toolCallId: "c1", toolName: "Read", output: { content: "x" }, failed: false } },
    { kind: "call", call: { toolCallId: "c2", toolName: "Edit", input: { path: "a.ts" } } },
    { kind: "result", result: { toolCallId: "c2", toolName: "Edit", output: { ok: true }, failed: false } },
    { kind: "text", text: "Done." },
  ]);
  assert.deepEqual(
    messages.map((message) => [message.role, message.content.map((part) => part.type)]),
    [
      ["assistant", ["text", "tool-call"]],
      ["tool", ["tool-result"]],
      ["assistant", ["tool-call"]],
      ["tool", ["tool-result"]],
      ["assistant", ["text"]],
    ],
  );
  const last = messages.at(-1);
  assert.ok(last && last.role === "assistant");
  assert.deepEqual(last.content, [{ type: "text", text: "Done." }]);
});

test("drops a call that a cut-off turn never answered", () => {
  const messages = turnMessages([
    { kind: "call", call: { toolCallId: "c1", toolName: "Read", input: { path: "a.ts" } } },
    { kind: "call", call: { toolCallId: "c2", toolName: "Bash", input: { command: "ls" } } },
    { kind: "result", result: { toolCallId: "c1", toolName: "Read", output: { content: "x" }, failed: false } },
  ]);
  assert.deepEqual(messages.map((message) => message.role), ["assistant", "tool"]);
  assert.deepEqual(messages[0].content, [
    { type: "tool-call", toolCallId: "c1", toolName: "Read", input: { path: "a.ts" } },
  ]);
  assert.deepEqual(messages[1].content.map((part) => part.toolCallId), ["c1"]);
});

test("a cancelled turn with no results keeps only the reply text", () => {
  const messages = turnMessages([
    { kind: "text", text: "partial" },
    { kind: "call", call: { toolCallId: "c1", toolName: "Read", input: {} } },
  ]);
  assert.deepEqual(messages, [
    { role: "assistant", content: [{ type: "text", text: "partial" }] },
  ]);
});
