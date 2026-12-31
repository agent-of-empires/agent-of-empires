import { describe, expect, it } from "vitest";

import { hasAnsi, parseAnsi, stripAnsi, type AnsiStyle } from "./ansi";

const ESC = String.fromCharCode(0x1b);
const link = (url: string, text: string, terminator = `${ESC}\\`) =>
  `${ESC}]8;;${url}${terminator}${text}${ESC}]8;;${terminator}`;

it.each([
  [`${ESC}[01;34mfoo${ESC}[0m`, true, "foo"],
  [`${ESC}[1;31mbold red${ESC}[0m`, true, "bold red"],
  [`${ESC}[2K${ESC}[1Aredraw`, true, "redraw"],
  ["plain text", false, "plain text"],
  [`docs say: prefix is "${ESC}[" then params`, false, undefined],
  [link("https://x.com", "click"), true, "click"],
  [` ❯ 3. ${link("https://x.com", "Type something.", "\x07")}`, true, " ❯ 3. Type something."],
  [`${ESC}]0;title${ESC}\\`, true, ""],
  // An OSC cut off by the row's end matches nothing, and its payload stops at the next ESC, so it keeps the text after it.
  [`1. Postgres ${ESC}]8;;https://x.com`, false, `1. Postgres ${ESC}]8;;https://x.com`],
  [
    `${ESC}]8;;https://x.com Type something.${ESC}]8;;${ESC}\\ more`,
    true,
    `${ESC}]8;;https://x.com Type something. more`,
  ],
])("hasAnsi/stripAnsi(%j)", (text, has, stripped) => {
  expect(hasAnsi(text)).toBe(has);
  if (stripped !== undefined) expect(stripAnsi(text)).toBe(stripped);
});

describe("OSC 8 hyperlinks and other OSC sequences", () => {
  it.each<[string, string, { text: string; style: AnsiStyle; url?: string }[]]>([
    [
      "tags the link's visible text",
      `Created PR ${link("https://github.com/x/y/pull/8", "here")}, done`,
      [
        { text: "Created PR ", style: {} },
        { text: "here", style: {}, url: "https://github.com/x/y/pull/8" },
        { text: ", done", style: {} },
      ],
    ],
    [
      "keeps SGR inside a link",
      link("https://x.com", `${ESC}[31mred link${ESC}[0m`),
      [{ text: "red link", style: { fg: "var(--term-color-1, #cd3131)" }, url: "https://x.com" }],
    ],
    [
      "supports a BEL terminator",
      link("https://x.com", "click", "\x07"),
      [{ text: "click", style: {}, url: "https://x.com" }],
    ],
    [
      "skips an id= parameter",
      `${ESC}]8;id=k16z3m;https://x.com/pull/8${ESC}\\click${ESC}]8;;${ESC}\\`,
      [{ text: "click", style: {}, url: "https://x.com/pull/8" }],
    ],
    [
      "runs an unterminated link to the end",
      `${ESC}]8;;https://x.com${ESC}\\trailing text`,
      [{ text: "trailing text", style: {}, url: "https://x.com" }],
    ],
    [
      "anchors a link opened after color",
      `Styled: ${ESC}[31m${ESC}]8;;https://example.com/red${ESC}\\red link${ESC}[39m${ESC}]8;;${ESC}\\`,
      [
        { text: "Styled: ", style: {} },
        { text: "red link", style: { fg: "var(--term-color-1, #cd3131)" }, url: "https://example.com/red" },
      ],
    ],
    [
      "keeps the link off trailing text",
      `${ESC}[32m${ESC}]8;;https://example.com${ESC}\\link${ESC}]8;;${ESC}\\ tail`,
      [
        { text: "link", style: { fg: "var(--term-color-2, #0dbc79)" }, url: "https://example.com" },
        { text: " tail", style: { fg: "var(--term-color-2, #0dbc79)" } },
      ],
    ],
    [
      "drops other OSC sequences",
      `${ESC}]0;window title${ESC}\\before${ESC}]52;c;aGk=\x07after`,
      [{ text: "beforeafter", style: {} }],
    ],
  ])("%s", (_name, text, expected) => {
    expect(parseAnsi(text)).toEqual(expected);
  });
});
