// On a phone, Enter on an Agent's option that asks for typed text opens the keyboard in the same tap (#6437, #6561).

import { devices, type Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { openLiveSession } from "./helpers/liveTerminal";
import { mockTerminalApis } from "./helpers/terminal-mocks";
import { CLAUDE_PROFILE } from "../src/lib/__tests__/agentProfileFixtures";

test.use({ ...devices["iPhone 13"] });

const INPUT = 'textarea[aria-label="Live terminal input"]';
const PROFILE = {
  ...CLAUDE_PROFILE,
  free_text_options: { selected: "❯", labels: ["Type something", "No, and tell Claude what to do differently"] },
};

function optionFrame(highlight: number) {
  const rows = ["Which database should the cache use?", "", "1. Postgres", "2. SQLite", "3. Type something."].map(
    (row, i) => (i >= 2 ? `${i - 1 === highlight ? " ❯ " : "   "}${row}` : row),
  );
  return { content: rows.join("\n") + "\n", rows: 24, history: 0, cursor: { x: 0, y: rows.length - 1 } };
}

type Handle = Awaited<ReturnType<typeof mockTerminalApis>>;
const enters = (handle: Handle) => handle.liveInput.filter((input) => input.toString() === "\r").length;

/** Taps Enter and waits until it reached the pane: focus moves in the same handler, so by then it has or it won't. */
async function tapEnter(page: Page, handle: Handle) {
  const before = enters(handle);
  await page.getByRole("button", { name: "Enter", exact: true }).tap();
  await expect.poll(() => enters(handle)).toBe(before + 1);
}

async function open(page: Page, status: string) {
  const handle = await mockTerminalApis(page, { sessionFields: { status, agent_profile: PROFILE } });
  await openLiveSession(page, handle, { mobile: true, settings: { autoOpenKeyboard: false } });
  return handle;
}

test("Enter on a waiting Agent's free-text option opens the keyboard, and on a fixed one leaves it closed", async ({
  page,
}) => {
  const handle = await open(page, "Waiting");

  await handle.pushLiveFrame(optionFrame(1));
  await tapEnter(page, handle);
  await expect(page.locator(INPUT)).not.toBeFocused();

  await handle.pushLiveFrame(optionFrame(3));
  await tapEnter(page, handle);
  await expect(page.locator(INPUT)).toBeFocused();
  await expect(page.getByRole("button", { name: "Hide keyboard" })).toBeVisible();
});

test("Enter opens the keyboard on a free-text option the terminal wrapped mid-word, below scrollback", async ({
  page,
}) => {
  const handle = await open(page, "Waiting");
  // Two scrollback lines above a four-row screen; `wrapped` counts from the first line sent.
  const lines = ["old output", "more output", "Which database?", "  1. Postgres", " ❯ 2. Type some", "thing."];
  await handle.pushLiveFrame({
    content: lines.join("\n") + "\n",
    rows: 4,
    history: 2,
    cursor: { x: 0, y: 3 },
    wrapped: [4],
  });
  await tapEnter(page, handle);
  await expect(page.locator(INPUT)).toBeFocused();
});

test("Enter opens the keyboard on a free-text option drawn as a hyperlink", async ({ page }) => {
  const handle = await open(page, "Waiting");
  const link = (text: string) => `\x1b]8;;https://example.com/options\x1b\\${text}\x1b]8;;\x1b\\`;
  const rows = ["Which database should the cache use?", "", "   1. Postgres", `   2. ${link("SQLite")}`];
  rows.push(` ❯ 3. ${link("Type something.")}`);
  await handle.pushLiveFrame({ content: rows.join("\n") + "\n", rows: 24, history: 0, cursor: { x: 0, y: 4 } });
  await tapEnter(page, handle);
  await expect(page.locator(INPUT)).toBeFocused();
});

test("Enter on the same option while the Agent isn't waiting leaves the keyboard closed", async ({ page }) => {
  const handle = await open(page, "Running");
  await handle.pushLiveFrame(optionFrame(3));
  await tapEnter(page, handle);
  await expect(page.locator(INPUT)).not.toBeFocused();
});

test("a free-text option left in scrollback, above a screen with no option list, leaves the keyboard closed", async ({
  page,
}) => {
  const handle = await open(page, "Waiting");
  const old = optionFrame(3).content.trimEnd().split("\n");
  const screen = ["$ npm test", "all green"];
  await handle.pushLiveFrame({
    content: [...old, ...screen, ...Array(22).fill("")].join("\n") + "\n",
    rows: 24,
    history: old.length,
    cursor: { x: 0, y: 1 },
  });
  await tapEnter(page, handle);
  await expect(page.locator(INPUT)).not.toBeFocused();
});
