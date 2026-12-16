import { describe, expect, it } from "vitest";
import { globalDefaultLabel, moreOptionsSummary, type MoreOptionsValues } from "./projectMoreOptions";

const none: MoreOptionsValues = {
  baseBranch: "",
  worktree: "inherit",
  container: "inherit",
  rename: "inherit",
  agent: "",
  mcpAccess: "inherit",
};

describe("moreOptionsSummary", () => {
  it.each([
    { values: none, line: "worktree, container and rename: global" },
    { values: { ...none, worktree: "on" }, line: "worktree on · container and rename: global" },
    {
      values: { ...none, worktree: "on", container: "off", rename: "on" },
      line: "worktree on · container off · rename on",
    },
    { values: { ...none, baseBranch: " main " }, line: "base main · worktree, container and rename: global" },
    {
      values: { ...none, baseBranch: "  ", container: "off", rename: "on" },
      line: "container off · rename on · worktree: global",
    },
    {
      values: { ...none, worktree: "on", mcpAccess: "tree" },
      line: "worktree on · tools own tree · container and rename: global",
    },
    {
      values: { ...none, rename: "on", agent: "codex", mcpAccess: "tree" },
      line: "rename on · agent codex · tools own tree · worktree and container: global",
    },
    {
      values: { ...none, rename: "off", mcpAccess: "profile" },
      line: "rename off · tools whole profile · worktree and container: global",
    },
    {
      values: { ...none, worktree: "on", container: "on", rename: "on", mcpAccess: "full" },
      line: "worktree on · container on · rename on · tools everything",
    },
  ] as { values: MoreOptionsValues; line: string }[])("$line", ({ values, line }) => {
    expect(moreOptionsSummary(values)).toBe(line);
  });

  it("names the global value only when it is known", () => {
    expect([globalDefaultLabel(true), globalDefaultLabel(false), globalDefaultLabel(undefined)]).toEqual([
      "Global default (on)",
      "Global default (off)",
      "Global default",
    ]);
  });
});
