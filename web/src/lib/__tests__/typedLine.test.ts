import { describe, expect, it } from "vitest";
import {
  EMPTY_TYPED_LINE,
  typedLineDisplay,
  typedLineEventForKeys,
  typedLineReducer,
  type TypedLineEvent,
} from "../typedLine";

const edit = (data: string, deleted = 0): TypedLineEvent => ({ type: "edit", deleted, data });
const CLEAR: TypedLineEvent = { type: "clear" };

describe("typedLine", () => {
  it("follows what the pane received, as the typing bar shows it", () => {
    const cases: [string, TypedLineEvent[], string][] = [
      ["typing", [edit("he"), edit("llo")], "hello"],
      ["a backspace", [edit("hello"), edit("", 1)], "hell"],
      ["an autocorrect rewrite", [edit("teh"), edit("the ", 3)], "the "],
      ["deleting past the start", [edit("hi"), edit("", 5)], ""],
      ["an emoji deleted whole", [edit("ok 👍"), edit("", 1)], "ok "],
      ["an emoji with a skin tone deleted whole", [edit("ok 👍🏽"), edit("", 1)], "ok "],
      ["a letter with a combining accent deleted whole", [edit("cafe\u0301"), edit("", 1)], "caf"],
      ["a joined emoji deleted whole", [edit("hi 👩‍💻"), edit("", 1)], "hi "],
      [
        "deleting from a long run of flags removes whole flags",
        [edit("🇺🇸".repeat(10) + "x"), edit("", 2)],
        "🇺🇸".repeat(9),
      ],
      [
        "a backspace after a long paste",
        [{ type: "paste", text: "x".repeat(5000) + "\nend👍🏽" }, edit("", 2)],
        "2 lines · en",
      ],
      ["an IME composition in progress", [edit("日"), { type: "composing", text: "ほん" }], "日ほん"],
      [
        "an IME composition committed",
        [edit("日"), { type: "composing", text: "ほん" }, edit("本"), { type: "composing", text: "" }],
        "日本",
      ],
      ["a one-line paste", [edit("see "), { type: "paste", text: "a.txt" }], "see a.txt"],
      ["a multi-line paste", [edit("x"), { type: "paste", text: "one\r\ntwo\nthree" }], "3 lines · three"],
      ["typing after a multi-line paste", [{ type: "paste", text: "a\nb" }, edit("c")], "2 lines · bc"],
      ["Enter, Esc or another line-rewriting key", [edit("hello"), CLEAR], ""],
      ["typing after a clear", [edit("old"), CLEAR, edit("new")], "new"],
      [
        "a composition after a multi-line paste",
        [
          { type: "paste", text: "a\nb" },
          { type: "composing", text: "ほ" },
        ],
        "2 lines · bほ",
      ],
    ];
    for (const [name, events, shown] of cases) {
      expect(typedLineDisplay(events.reduce(typedLineReducer, EMPTY_TYPED_LINE)), name).toBe(shown);
    }
  });

  it("reads a key bar send as an edit or a rewrite", () => {
    const cases: [string, TypedLineEvent][] = [
      ["/", edit("/")],
      ["\x7f", edit("", 1)],
      ["\x7f\x7fab", edit("ab", 2)],
      ["\x1b", CLEAR],
      ["\x1b[A", CLEAR],
      ["\t", CLEAR],
      ["\r", CLEAR],
      ["\x03", CLEAR],
    ];
    for (const [data, event] of cases) expect(typedLineEventForKeys(data), JSON.stringify(data)).toEqual(event);
  });
});

describe("typedLine at a password prompt", () => {
  it("keeps nothing typed while masked, and starts over on entering and leaving", () => {
    const ON: TypedLineEvent = { type: "mask", on: true };
    const OFF: TypedLineEvent = { type: "mask", on: false };
    const cases: [string, TypedLineEvent[], string, boolean][] = [
      ["entering drops the line", [edit("sudo ls"), ON], "", true],
      [
        "typed, pasted and composed at the prompt is never stored",
        [ON, edit("hunter2"), { type: "paste", text: "hunter2" }, { type: "composing", text: "ほ" }],
        "",
        true,
      ],
      ["Enter at the prompt keeps the mask", [ON, CLEAR], "", true],
      ["leaving starts empty", [ON, edit("hunter2"), OFF], "", false],
      ["typing after leaving shows", [ON, OFF, edit("ls")], "ls", false],
    ];
    for (const [name, events, shown, masked] of cases) {
      const line = events.reduce(typedLineReducer, EMPTY_TYPED_LINE);
      expect(line.text + line.composing, name).toBe(shown);
      expect(line.masked, name).toBe(masked);
    }
  });
});
