// Range math for the composer's `/` picker (#3418). The bug these lock
// down: the old insert appended `/<cmd>` to the end of the buffer and
// never looked at the caret, so a command picked mid-message landed in
// the wrong place and the typed token was left behind.

import { describe, expect, it } from "vitest";

import { replaceSlashCommand } from "./slashCompletion";

describe("replaceSlashCommand", () => {
  it("replaces the caret's token and parks the caret past the boundary", () => {
    // [value, selectionStart, selectionEnd, expected text, expected cursor]
    const cases: [string, number, number, string, number][] = [
      ["", 0, 0, "/help ", 6],
      ["/h", 2, 2, "/help ", 6],
      // The mid-buffer case from the report: the command lands where the
      // user was typing, not at the end.
      ["fix /he the bug", 7, 7, "fix /help the bug", 10],
      ["fix /he", 7, 7, "fix /help ", 10],
      ["/addrXYZ", 5, 5, "/help ", 6],
      ["a\n/he", 5, 5, "a\n/help ", 8],
      // An existing whitespace boundary is reused rather than doubled,
      // and a newline stays a newline.
      ["/he\nnext", 3, 3, "/help\nnext", 6],
      ["/he next", 3, 3, "/help next", 6],
    ];
    for (const [value, start, end, text, cursor] of cases) {
      expect(replaceSlashCommand(value, start, end, "help"), JSON.stringify(value)).toEqual({ text, cursor });
    }
  });
});
