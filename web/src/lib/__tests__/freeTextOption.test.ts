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
    {
      case: "a later, indented list's highlight",
      rows: ["❯ 1. earlier", "", "  ❯ 2. Type something"],
      match: true,
    },
    {
      case: "a highlight at an earlier option's text column after a row that ends that option",
      rows: ["❯ 1. Old", "Question?", "     ❯ 1. Type something"],
      match: true,
    },
  ])("$case", ({ rows, match }) => {
    expect(highlightsFreeTextOption(rows, CLAUDE)).toBe(match);
  });

  // `wrapped` lists the rows the terminal wrapped onto the next, as the live frame sends them.
  it.each([
    {
      case: "a word split by the terminal's wrap",
      rows: ["  1. Postgres", "❯ 2. Type some", "thing."],
      wrapped: [1],
      match: true,
    },
    {
      case: "a terminal wrap that continues at column 0",
      rows: ["  1. Yes", " ❯ 2. No, and tell Claude what to ", "do differently"],
      wrapped: [1],
      match: true,
    },
  ])("$case", ({ rows, wrapped, match }) => {
    expect(highlightsFreeTextOption(rows, CLAUDE, wrapped)).toBe(match);
  });

  // A box is a run of rows bordered at both ends in the same columns, two or more or meeting a frame edge spanning
  // them; any other row is matched as drawn.
  it.each([
    { case: "a border marker on an unboxed row", rows: ["  1. Yes", "│ 2. Type something"], match: true },
    {
      case: "a border marker on an unboxed row, none highlighted",
      rows: ["  1. Yes", "  2. Type something"],
      match: false,
    },
    {
      case: "a border marker never takes a box's left border for the highlight",
      rows: ["│ Which database?        │", "│   1. Yes               │", "│   2. Type something    │"],
      match: false,
    },
    {
      case: "a border marker inside a box",
      rows: ["│ Which database?        │", "│   1. Yes               │", "│ │ 2. Type something    │"],
      match: true,
    },
  ])("$case", ({ rows, match }) => {
    expect(highlightsFreeTextOption(rows, { selected: "│", labels: ["Type something"] })).toBe(match);
  });

  // A `│` marker and a label ending in `│` on one row read like a box's two borders.
  it.each([
    { case: "on a lone row, matched as drawn", rows: ["  1. Yes", "│ 2. Enter name│"], match: true },
    {
      case: "inside a box, with its borders removed",
      rows: ["│ Your name?            │", "│   1. Yes              │", "│ │ 2. Enter name│      │"],
      match: true,
    },
    {
      case: "on a lone row inside a frame, with its borders removed",
      rows: ["╭───────────────────────╮", "│ │ 2. Enter name│      │", "╰───────────────────────╯"],
      match: true,
    },
    {
      case: "on rows whose right edges differ, matched as drawn",
      rows: ["│ 1. Yes│", "│ 2. Enter name│"],
      match: true,
    },
    {
      case: "on a lone row beside a frame edge of another width, matched as drawn",
      rows: ["╭──────╮", "│ 2. Enter name│"],
      match: true,
    },
    {
      case: "a box's left border is never the highlight",
      rows: ["│ Your name?            │", "│   1. Yes              │", "│   2. Enter name│      │"],
      match: false,
    },
  ])("a border marker and a label ending in │ $case", ({ rows, match }) => {
    expect(highlightsFreeTextOption(rows, { selected: "│", labels: ["Enter name│"] })).toBe(match);
  });

  it("keeps a label's trailing │ on an unboxed row", () => {
    expect(highlightsFreeTextOption(["  1. Yes", "❯ 2. Enter name│"], { selected: "❯", labels: ["Enter name│"] })).toBe(
      true,
    );
  });

  // API 38 allows a digit marker, which an unhighlighted option's own number can start with.
  it.each([
    { case: "an option number below is not the marker", rows: ["2 1. Type something", "  2. Yes"], match: true },
    { case: "the highlighted fixed option still counts", rows: ["  1. Type something", "2 2. Yes"], match: false },
    { case: "rows that don't line up", rows: ["2  1. Type something", "  2. Yes"], match: true },
  ])("a digit marker: $case", ({ rows, match }) => {
    expect(highlightsFreeTextOption(rows, { selected: "2", labels: ["Type something"] })).toBe(match);
  });

  // A marker as long as an option number ("2." over "2. Yes") is told apart by column: an unhighlighted option's
  // number sits where the highlighted row's option number does, past the marker.
  it.each([
    { case: "an option number below is not the marker", rows: ["2. 1. Type something", "   2. Yes"], match: true },
    { case: "the highlighted fixed option still counts", rows: ["   1. Type something", "2. 2. Yes"], match: false },
  ])("a marker as long as an option number: $case", ({ rows, match }) => {
    expect(highlightsFreeTextOption(rows, { selected: "2.", labels: ["Type something"] })).toBe(match);
  });

  // The terminal draws a keycap emoji two cells wide, so this row's right border meets the frame's corner.
  it("measures a frame's edges in terminal cells", () => {
    expect(
      highlightsFreeTextOption(["╭─────────╮", "│ ❯ 1. 1️⃣ │", "╰─────────╯"], { selected: "❯", labels: ["1️⃣"] }),
    ).toBe(true);
  });

  // A row at an option's text column, counted in terminal cells, continues that option whatever it starts with.
  it.each([
    { case: "a letter marker", selected: "t", rows: ["t 2. Enter", "     text"], label: "Enter text" },
    { case: "a wide marker", selected: "界", rows: ["界 1. Enter", "      界 value"], label: "Enter 界 value" },
    {
      case: "a row starting with a number",
      selected: "2.",
      rows: ["2. 1. Enter", "      2. text"],
      label: "Enter 2. text",
    },
  ])("a text-column continuation: $case", ({ selected, rows, label }) => {
    expect(highlightsFreeTextOption(rows, { selected, labels: [label] })).toBe(true);
  });

  it("matches nothing without options", () => {
    expect(highlightsFreeTextOption(["❯ 1. Type something"], null)).toBe(false);
    expect(highlightsFreeTextOption(["❯ 1. Type something"], { selected: "❯", labels: [] })).toBe(false);
  });
});
