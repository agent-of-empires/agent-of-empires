import { describe, expect, it } from "vitest";
import { messageToMarkdown, type MessagePart } from "./messageMarkdown";
const tool = (toolName: string, argsText: string, content?: string): MessagePart => ({
  type: "tool-call",
  toolName,
  argsText,
  result: content === undefined ? undefined : { content },
});

describe("carried structured diffs", () => {
  const diff = (path: string, old_text: string | null, new_text: string | null) => ({
    path,
    old_text,
    new_text,
    created_at: "2026-10-21T00:00:00Z",
  });
  // The producer's shape: bookkeeping keys beside the real input, and an empty textual result.
  const write = (args: Record<string, unknown>, content = "") =>
    tool("Write", JSON.stringify({ _aoe_title: "Write /tmp/out.sh", ...args }), content);

  it("copies a write's file content, which the input does not carry", () => {
    const md = messageToMarkdown(
      [write({ file_path: "/tmp/out.sh", _aoe_diffs: [diff("/tmp/out.sh", null, "echo hi\n")] })],
      { includeTools: true },
    );
    expect(md).toContain("**Write /tmp/out.sh**");
    expect(md).toContain("```diff\n--- /dev/null\n+++ /tmp/out.sh\n");
    expect(md).toContain("\n+echo hi\n");
    expect(md).not.toContain("_aoe_diffs");
  });
});
