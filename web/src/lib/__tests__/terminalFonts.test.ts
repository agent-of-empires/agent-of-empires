// @vitest-environment jsdom

import { describe, expect, it } from "vitest";
import { normalizeTerminalFontFamily } from "../terminalFonts";

describe("normalizeTerminalFontFamily", () => {
  it.each([
    ["", ""],
    ["JetBrains Mono", "JetBrains Mono"],
    ["  jetbrains mono ", "JetBrains Mono"],
    ['"Fira Code"', "Fira Code"],
    ["'menlo'", "Menlo"],
    ["meslolgs nf", "MesloLGS NF"],
    // The default by name, an unlisted font, and a font stack all fall back to the default.
    ["Geist Mono", ""],
    ["Comic Mono", ""],
    ['"Fira Code", monospace', ""],
    [undefined, ""],
    [42, ""],
  ] as [unknown, string][])("maps %j to %j", (stored, want) => {
    expect(normalizeTerminalFontFamily(stored)).toBe(want);
  });
});
