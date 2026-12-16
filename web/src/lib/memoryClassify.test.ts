import { expect, it } from "vitest";
import { classifyMemory, isMemoryPath } from "./memoryClassify";
import type { ToolCall } from "./acpTypes";
import { CLAUDE_PROFILE, makeAgentProfile } from "./__tests__/agentProfileFixtures";

const DIR = "/Users/jules/.claude/projects/-Users-jules-foo/memory";
const tool = (name: string, kind: ToolCall["kind"], args: Record<string, unknown>): ToolCall => ({
  id: "tc-1",
  name,
  kind,
  args_preview: JSON.stringify(args),
  started_at: "2026-01-01T00:00:00Z",
});

it("keeps a long valid built-in path and bounds a plugin regex", () => {
  const nested = `${"d".repeat(220)}/`.repeat(6);
  const long = `/home/${nested}.claude/projects/p/memory/${nested}a.md`;
  expect(long.length).toBeGreaterThan(2000);
  expect(isMemoryPath(long, CLAUDE_PROFILE)).toBe(true);
  // A plugin pattern sees the whole path, never a sliced start, and none over the bound.
  const plugin = makeAgentProfile({ memory_path_regex: "^/home/.*a\\.md$", memory_path_bounded: true });
  expect(isMemoryPath("/home/x/a.md", plugin)).toBe(true);
  expect(isMemoryPath(long, plugin)).toBe(false);
});

it.each<[string, ToolCall, ReturnType<typeof classifyMemory>]>([
  [
    "a Read as recalled",
    tool("Read", "read", { file_path: `${DIR}/feedback_testing.md` }),
    expect.objectContaining({ isMemory: true, verb: "recalled", basename: "feedback_testing.md", isIndex: false }),
  ],
  [
    "a Write as saved",
    tool("Write", "edit", { file_path: `${DIR}/a.md` }),
    expect.objectContaining({ isMemory: true, verb: "saved" }),
  ],
  [
    "an Edit as updated",
    tool("Edit", "edit", { file_path: `${DIR}/a.md` }),
    expect.objectContaining({ isMemory: true, verb: "updated" }),
  ],
  [
    "MEMORY.md as the index",
    tool("Read", "read", { file_path: `${DIR}/MEMORY.md` }),
    expect.objectContaining({ isMemory: true, isIndex: true, basename: "MEMORY.md" }),
  ],
  ["the `path` arg", tool("Read", "read", { path: `${DIR}/a.md` }), expect.objectContaining({ isMemory: true })],
  [
    "a file outside the memory dir",
    tool("Read", "read", { file_path: "/Users/jules/foo.md" }),
    expect.objectContaining({ isMemory: false }),
  ],
  [
    "an unmappable tool",
    tool("Glob", "search", { file_path: `${DIR}/a.md` }),
    expect.objectContaining({ isMemory: false }),
  ],
])("classifyMemory: %s", (_name, call, expected) => {
  expect(classifyMemory(call, CLAUDE_PROFILE)).toEqual(expected);
});
