import { describe, expect, it } from "vitest";
import { highlightsFreeTextOption } from "../freeTextOption";
import type { FreeTextOptions } from "../agentProfile";

// Claude's labels as `agent_profiles.rs` sends them.
const CLAUDE: FreeTextOptions = {
  selected: "❯",
  labels: [
    "Type something",
    "No, and tell Claude what to do differently",
    "Deny, and tell Claude what to do differently",
    "Tell Claude what to change",
    "No, keep planning",
    "tell Claude what to change",
  ],
};

describe("highlightsFreeTextOption", () => {
  it.each([
    { case: "a label later in an option", rows: [" ❯ 3. Skip, or Type something later"], match: false },
    { case: "a label with a suffix", rows: [" ❯ 2. No, and tell Claude what to do differently (esc)"], match: true },
    { case: "the number stripped", rows: ["  1. Yes", "❯ 4. Type something"], match: true },
    { case: "no number", rows: ["❯ Type something"], match: true },
    { case: "case counts", rows: ["❯ 4. type something"], match: false },
    { case: "a fixed option", rows: ["❯ 1. Yes", "  2. Type something"], match: false },
    {
      // At 40 columns the label only appears once the rows are joined.
      case: "an option wrapped at 40 columns",
      rows: [
        "  1. Yes",
        "❯ 2. No, and tell Claude what to do".padEnd(40),
        "     differently (esc)",
        "  3. Something else",
      ],
      match: true,
    },
    {
      case: "a wrap stops at the next option",
      rows: ["❯ 2. No, and tell Claude what to", "  3. do differently"],
      match: false,
    },
    {
      case: "plan approval drawn with a field",
      rows: ["  1. Yes, and auto-accept edits", " ❯ 3. No, keep planning, tell Claude what to change"],
      match: true,
    },
    {
      case: "plan approval drawn as its own option",
      rows: ["  1. Yes, and auto-accept edits", " ❯ 4. Tell Claude what to change"],
      match: true,
    },
    {
      case: "inside a box border",
      rows: ["│ Which database?                      │", "│ ❯ 3. Type something.                 │"],
      match: true,
    },
    {
      case: "only the lowest highlight counts",
      rows: ["❯ 3. Type something", "", "Proceed?", "❯ 1. Yes", "  2. No"],
      match: false,
    },
    { case: "no highlighted row", rows: ["  1. Yes", "  2. Type something"], match: false },
  ])("$case", ({ rows, match }) => {
    expect(highlightsFreeTextOption(rows, CLAUDE)).toBe(match);
  });

  it("matches nothing without options", () => {
    expect(highlightsFreeTextOption(["❯ 1. Type something"], null)).toBe(false);
    expect(highlightsFreeTextOption(["❯ 1. Type something"], { selected: "❯", labels: [] })).toBe(false);
  });
});
