import assert from "node:assert/strict";
import test from "node:test";
import {
  assistantMessage,
  elideOldToolOutput,
  MAX_TOOL_OUTPUT_CHARS,
  toolMessage,
  turnMessages,
} from "../src/history.ts";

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
    { kind: "text", step: 1, text: "Reading." },
    { kind: "call", step: 1, call: { toolCallId: "c1", toolName: "Read", input: { path: "a.ts" } } },
    { kind: "result", step: 1, result: { toolCallId: "c1", toolName: "Read", output: { content: "x" }, failed: false } },
    { kind: "call", step: 2, call: { toolCallId: "c2", toolName: "Edit", input: { path: "a.ts" } } },
    { kind: "result", step: 2, result: { toolCallId: "c2", toolName: "Edit", output: { ok: true }, failed: false } },
    { kind: "text", step: 3, text: "Done." },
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
    { kind: "call", step: 1, call: { toolCallId: "c1", toolName: "Read", input: { path: "a.ts" } } },
    { kind: "call", step: 1, call: { toolCallId: "c2", toolName: "Bash", input: { command: "ls" } } },
    { kind: "result", step: 1, result: { toolCallId: "c1", toolName: "Read", output: { content: "x" }, failed: false } },
  ]);
  assert.deepEqual(messages.map((message) => message.role), ["assistant", "tool"]);
  assert.deepEqual(messages[0].content, [
    { type: "tool-call", toolCallId: "c1", toolName: "Read", input: { path: "a.ts" } },
  ]);
  assert.deepEqual(messages[1].content.map((part) => part.toolCallId), ["c1"]);
});

test("an early error in a parallel step keeps the successful peer", () => {
  const messages = turnMessages([
    { kind: "call", step: 1, call: { toolCallId: "c1", toolName: "Read", input: { path: "a.ts" } } },
    { kind: "call", step: 1, call: { toolCallId: "c2", toolName: "Read", input: { path: "b.ts" } } },
    { kind: "result", step: 1, result: { toolCallId: "c1", toolName: "Read", output: "denied", failed: true } },
    // The peer's call arrives after the first result: still the same step.
    { kind: "result", step: 1, result: { toolCallId: "c2", toolName: "Read", output: { content: "b" }, failed: false } },
  ]);
  assert.deepEqual(messages.map((message) => message.role), ["assistant", "tool"]);
  assert.deepEqual(messages[0].content.map((part) => part.toolCallId), ["c1", "c2"]);
  assert.deepEqual(messages[1].content.map((part) => part.toolCallId), ["c1", "c2"]);
});

test("drops a call whose input never reached the tool", () => {
  const messages = turnMessages([
    { kind: "text", step: 1, text: "Trying." },
    { kind: "call", step: 1, call: { toolCallId: "c1", toolName: "Read", input: '{"path":' } },
    { kind: "result", step: 1, result: { toolCallId: "c1", toolName: "Read", output: "invalid input", failed: true } },
  ]);
  assert.deepEqual(messages, [
    { role: "assistant", content: [{ type: "text", text: "Trying." }] },
  ]);
});

test("a cancelled turn with no results keeps only the reply text", () => {
  const messages = turnMessages([
    { kind: "text", step: 1, text: "partial" },
    { kind: "call", step: 1, call: { toolCallId: "c1", toolName: "Read", input: {} } },
  ]);
  assert.deepEqual(messages, [
    { role: "assistant", content: [{ type: "text", text: "partial" }] },
  ]);
});

test("bounds one large tool result to a preview", () => {
  const huge = "x".repeat(MAX_TOOL_OUTPUT_CHARS * 2);
  const message = toolMessage([
    { toolCallId: "c1", toolName: "Read", output: { content: huge }, failed: false },
  ]);
  const part = message?.content[0];
  assert.equal(part?.output.type, "json");
  const value = part?.output.value as { elided: string; chars: number };
  assert.equal(value.elided, "[truncated]");
  assert.ok(value.chars > MAX_TOOL_OUTPUT_CHARS);
});

test("elides the output of older tool steps and keeps the recent ones", () => {
  const tool = (id: string) => ({
    role: "tool",
    content: [
      {
        type: "tool-result" as const,
        toolCallId: id,
        toolName: "Read",
        output: { type: "json" as const, value: { content: id } },
      },
    ],
  });
  const messages = [
    { role: "user", content: "go" },
    tool("old"),
    tool("new"),
  ];
  const bounded = elideOldToolOutput(messages, 1);
  assert.deepEqual(bounded[0], { role: "user", content: "go" });
  assert.deepEqual(
    (bounded[1].content as { output: { value: unknown } }[])[0].output.value,
    { elided: "[elided]" },
  );
  assert.deepEqual(
    (bounded[2].content as { output: { value: unknown } }[])[0].output.value,
    { content: "new" },
  );
  // The input array is left alone.
  assert.deepEqual(
    (messages[1].content as { output: { value: unknown } }[])[0].output.value,
    { content: "old" },
  );
});

test("elides old tool output after a legacy text assistant message", () => {
  const tool = (id: string, body: string) => ({
    role: "tool",
    content: [
      {
        type: "tool-result" as const,
        toolCallId: id,
        toolName: "Read",
        output: { type: "json" as const, value: { content: body } },
      },
    ],
  });
  const bounded = elideOldToolOutput(
    [
      { role: "assistant", content: "legacy" },
      tool("old", "x"),
      tool("recent", "y"),
    ],
    1,
  );
  assert.deepEqual(bounded[0], { role: "assistant", content: "legacy" });
  assert.deepEqual(
    (bounded[1].content as { output: { value: unknown } }[])[0].output.value,
    { elided: "[elided]" },
  );
  assert.deepEqual(
    (bounded[2].content as { output: { value: unknown } }[])[0].output.value,
    { content: "y" },
  );
});

test("drops a call the SDK marked invalid", () => {
  const messages = turnMessages([
    {
      kind: "call",
      step: 1,
      call: { toolCallId: "c1", toolName: "Read", input: { path: 123 }, invalid: true },
    },
    {
      kind: "result",
      step: 1,
      result: { toolCallId: "c1", toolName: "Read", output: "bad input", failed: true },
    },
  ]);
  assert.deepEqual(messages, []);
});

test("bounds a large tool-call input field", () => {
  const huge = "x".repeat(MAX_TOOL_OUTPUT_CHARS * 2);
  const message = assistantMessage("", [
    { toolCallId: "c1", toolName: "Write", input: { path: "a.ts", content: huge } },
  ]);
  const part = message?.content[0];
  assert.equal(part?.type, "tool-call");
  assert.deepEqual(part?.input, {
    path: "a.ts",
    content: `${huge.slice(0, MAX_TOOL_OUTPUT_CHARS)} [truncated]`,
  });
});

test("elides old tool-call inputs and keeps the recent ones", () => {
  const assistant = (id: string) => ({
    role: "assistant",
    content: [
      {
        type: "tool-call" as const,
        toolCallId: id,
        toolName: "Write",
        input: { path: `${id}.ts`, content: id },
      },
    ],
  });
  const tool = (id: string) => ({
    role: "tool",
    content: [
      {
        type: "tool-result" as const,
        toolCallId: id,
        toolName: "Write",
        output: { type: "json" as const, value: { ok: true } },
      },
    ],
  });
  const messages = [assistant("old"), tool("old"), assistant("new"), tool("new")];
  const bounded = elideOldToolOutput(messages, 1);
  assert.deepEqual(
    (bounded[0].content as { input: unknown }[])[0].input,
    { path: "old.ts", elided: "[elided]" },
  );
  assert.deepEqual(
    (bounded[2].content as { input: unknown }[])[0].input,
    { path: "new.ts", content: "new" },
  );
});
