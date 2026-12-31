import { expect, it } from "vitest";
import { isMemoryPath } from "./memoryClassify";
import { CLAUDE_PROFILE, makeAgentProfile } from "./__tests__/agentProfileFixtures";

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
