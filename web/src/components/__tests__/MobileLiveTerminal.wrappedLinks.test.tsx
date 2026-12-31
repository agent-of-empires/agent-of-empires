// @vitest-environment jsdom
// A URL spread over several rows links as one target on every row it covers. 240px holds 28 columns.

import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { alt, installResizeObserver, linesFrame, renderLiveTerminal, stubElementSize } from "./liveTerminalHarness";

vi.mock("../../hooks/useWebSettings", () => ({
  useWebSettings: () => ({ settings: { mobileFontSize: 14, desktopFontSize: 14 }, update: vi.fn() }),
}));

let width = 240;
stubElementSize({ clientWidth: () => width, clientHeight: () => 600 });
const observers = installResizeObserver();

beforeEach(() => {
  vi.useFakeTimers();
  observers.clear();
  width = 240;
});
afterEach(() => vi.useRealTimers());

const osc8 = (uri: string, text: string) => `\x1b]8;;${uri}\x1b\\${text}\x1b]8;;\x1b\\`;
const HREF = "https://example.com/abcd-efgh/ijkl";

it.each([
  ["a soft wrap the server flagged", ["see https://example.com/abcd", "-efgh/ijkl done"], [0]],
  [
    "a hard wrap carrying OSC 8 on each row",
    [`● ${osc8(HREF, "https://example.com/abcd")}`, `  ${osc8(HREF, "-efgh/ijkl")} thanks`],
    [],
  ],
])("links every row of %s to the whole URL", (_name, lines, wrapped) => {
  const view = renderLiveTerminal({ frame: linesFrame([...lines, "$ "], { rows: 3, wrapped }) });
  observers.settle();
  const anchors = [...view.container.querySelectorAll("a")];
  expect(anchors.map((a) => a.getAttribute("href"))).toEqual([HREF, HREF]);
  expect(anchors.map((a) => a.textContent).join("")).toBe(HREF);
});

it("links a URL Claude Code broke in its prompt, the cursor's row included", () => {
  // Claude Code draws a pasted URL two cells short of the edge and parks the cursor after it.
  const href = "https://ex.com/aaa/bbbb/cccc/dddd/eeee/ffff/ggggend";
  const lines = [
    "\u2500".repeat(28),
    "\u276f\u00a0https://ex.com/aaa/bbbb/",
    "  cccc/dddd/eeee/ffff/gggg",
    "  end",
    "\u2500".repeat(28),
  ];
  const view = renderLiveTerminal({ frame: linesFrame(lines, { rows: 5, cursor: { x: 5, y: 3 }, ...alt }) });
  observers.settle();
  expect(view.container.querySelector("[data-live-cursor]")?.textContent).toBe(" ");
  const anchors = [...view.container.querySelectorAll("a")];
  expect(anchors.map((a) => [a.textContent, a.getAttribute("href")])).toEqual([
    ["https://ex.com/aaa/bbbb/", href],
    ["cccc/dddd/eeee/ffff/gggg", href],
    ["end", href],
  ]);
});

it("joins a broken URL at the screen's width in a view that does not size the pane", () => {
  const lines = ["see https://example.com/abcd", "  end", "$ "];
  width = 480;
  const view = renderLiveTerminal({ frame: linesFrame(lines, { rows: 3 }), isOwner: false });
  observers.settle();
  width = 240;
  observers.settle();
  const anchors = [...view.container.querySelectorAll("a")];
  expect(anchors.map((a) => a.getAttribute("href"))).toEqual(Array(2).fill("https://example.com/abcdend"));
});

it("uses the screen's width for a frame from before the view lost the pane's size, also once it has it again", () => {
  width = 480;
  const view = renderLiveTerminal({ frame: linesFrame(["$ "], { rows: 3 }) });
  observers.settle();
  // Another view takes the size, and its resized frame comes before this view hears of it.
  const frame = linesFrame(["see https://example.com/abcd", "  end", "$ "], { rows: 3 });
  view.rerenderWith({ frame });
  view.rerenderWith({ frame, isOwner: false });
  width = 240;
  observers.settle();
  const hrefs = () => [...view.container.querySelectorAll("a")].map((a) => a.getAttribute("href"));
  expect(hrefs()).toEqual(Array(2).fill("https://example.com/abcdend"));
  width = 480;
  observers.settle();
  view.rerenderWith({ frame, isOwner: true });
  width = 240;
  observers.settle();
  expect(hrefs()).toEqual(Array(2).fill("https://example.com/abcdend"));
});

it("keeps the target of a URL while a narrower screen still shows the wider frame's rows", () => {
  const lines = ["see https://example.com/abcd", "  run the tests next", "$ "];
  width = 480;
  const view = renderLiveTerminal({ frame: linesFrame(lines, { rows: 3 }) });
  observers.settle();
  width = 240;
  observers.settle();
  const anchors = [...view.container.querySelectorAll("a")];
  expect(anchors.map((a) => a.getAttribute("href"))).toEqual(["https://example.com/abcd"]);
});
