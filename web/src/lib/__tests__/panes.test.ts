import { describe, expect, it } from "vitest";

import { isTerminalTabId, parseTerminalTabId } from "../panes";

describe("terminal tab ids", () => {
  it("rejects malformed ids strictly (no aliasing a real pane index)", () => {
    for (const bad of [
      "terminal:",
      "terminal:0",
      "terminal:s:",
      "terminal:s:1junk",
      "terminal:s:-0",
      "terminal:s: 1",
      "terminal::1",
      "diff",
      "plugin:a:b",
    ]) {
      expect(isTerminalTabId(bad)).toBe(false);
      expect(parseTerminalTabId(bad)).toBeNull();
    }
  });
});
