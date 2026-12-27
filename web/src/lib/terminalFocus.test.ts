// @vitest-environment jsdom
import { describe, it, expect, beforeEach } from "vitest";
import { consumePendingTerminalFocus, setPendingTerminalFocus } from "./terminalFocus";

describe("terminalFocus pending intent", () => {
  beforeEach(() => {
    consumePendingTerminalFocus("agent");
    consumePendingTerminalFocus("paired");
  });

  it("an intent naming a terminal is taken only by that one; one naming none by any", () => {
    setPendingTerminalFocus("paired", 2);
    expect(consumePendingTerminalFocus("paired", 1)).toBe(false);
    expect(consumePendingTerminalFocus("paired", 2)).toBe(true);
    setPendingTerminalFocus("paired");
    expect(consumePendingTerminalFocus("paired", 1)).toBe(true);
  });
});
