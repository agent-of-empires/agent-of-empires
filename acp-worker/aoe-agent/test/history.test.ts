import assert from "node:assert/strict";
import test from "node:test";
import { assistantMessage, completedToolRound, toolMessage } from "../src/history.ts";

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

test("drops a call that a cut-off turn never answered", () => {
  const round = completedToolRound(
    [
      { toolCallId: "c1", toolName: "Read", input: { path: "a.ts" } },
      { toolCallId: "c2", toolName: "Bash", input: { command: "ls" } },
    ],
    [{ toolCallId: "c1", toolName: "Read", output: { content: "x" }, failed: false }],
  );
  assert.deepEqual(round.calls.map((call) => call.toolCallId), ["c1"]);
  assert.deepEqual(round.results.map((result) => result.toolCallId), ["c1"]);
});

test("a cancelled turn with no results keeps only the reply text", () => {
  const round = completedToolRound(
    [{ toolCallId: "c1", toolName: "Read", input: {} }],
    [],
  );
  const message = assistantMessage("partial", round.calls);
  assert.ok(message);
  assert.deepEqual(message.content, [{ type: "text", text: "partial" }]);
  assert.equal(toolMessage(round.results), null);
});
