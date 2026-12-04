// On a phone the agent pane's typing bar is a text field: text stays in it until Return sends the text and Enter,
// it turns amber while the Agent waits for a reply, and it becomes a password field at a password prompt (#6561).
// A paired shell keeps the per-key bar, which shows the line being typed and hides it at a password prompt (#6470).

import { devices, type Locator, type Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { liveTexts, openLiveSession } from "./helpers/liveTerminal";
import { mockTerminalApis, type MockHandle, type seedSettings } from "./helpers/terminal-mocks";
import { pickPhoneView } from "./helpers/phoneViews";

test.use({ ...devices["iPhone 13"] });

const INPUT = 'textarea[aria-label="Live terminal input"]';

async function open(page: Page, sessionFields?: Record<string, unknown>) {
  const handle = await mockTerminalApis(page, sessionFields ? { sessionFields } : {});
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, { mobile: true, settings: { autoOpenKeyboard: false } });
  return handle;
}

const field = (page: Page) => page.getByRole("textbox", { name: "Message pinch-test", exact: true });
const pastes = (handle: MockHandle) =>
  liveTexts(handle)
    .filter((s) => s.includes('"type":"paste"'))
    .map((s) => JSON.parse(s) as { text: string; submit: boolean });
const typedBytes = (handle: MockHandle) => handle.liveInput.map((b) => b.toString("utf8")).join("");

test("the agent's typing field sits above the key bar, takes focus on a tap, and its chevron closes it", async ({
  page,
}) => {
  await open(page);
  const bar = page.locator("[data-terminal-typing-bar]");
  await expect(field(page)).toBeVisible();
  const box = (await bar.locator("label").boundingBox())!;
  const keys = (await page.locator("[data-terminal-toolbar]").boundingBox())!;
  expect(box.height).toBe(44);
  expect(box.y + box.height).toBeLessThanOrEqual(keys.y);
  await expect(field(page)).toHaveAttribute("enterkeyhint", "send");

  await field(page).tap();
  await expect(field(page)).toBeFocused();
  const close = page.getByRole("button", { name: "Close keyboard" });
  await close.tap();
  await expect(field(page)).not.toBeFocused();
  await expect(close).toHaveCount(0);
});

test("text stays in the agent's field until Return sends it with Enter; Return on an empty field sends Enter", async ({
  page,
}) => {
  const handle = await open(page);
  await field(page).tap();
  await page.keyboard.type("hello");
  await page.keyboard.press("Backspace");
  expect(typedBytes(handle), "nothing reaches the pane while typing").toBe("");
  await page.keyboard.press("Shift+Enter");
  await page.keyboard.type("two");
  await expect(field(page)).toHaveValue("hell\ntwo");
  await page.keyboard.press("Enter");
  await expect.poll(() => pastes(handle)).toEqual([{ type: "paste", text: "hell\ntwo", submit: true }]);
  await expect(field(page)).toHaveValue("");
  // A sent line puts the keyboard away, as Enter does in the agent's pane.
  await expect(field(page)).not.toBeFocused();

  await field(page).tap();
  await page.keyboard.press("Enter");
  await expect.poll(() => typedBytes(handle)).toBe("\r");
});

test("a tap on the agent's pane focuses the typing field", async ({ page }) => {
  await open(page);
  await page.locator("[data-live-terminal] > div").first().tap();
  await expect(field(page)).toBeFocused();
  await expect(page.locator(INPUT)).not.toBeFocused();
});

test("a Waiting Session's field reads Reply to, outlined amber, and leaves the keyboard closed", async ({ page }) => {
  await open(page, { status: "Waiting" });
  const reply = page.getByRole("textbox", {
    name: "Reply to pinch-test. pinch-test is waiting for your reply",
    exact: true,
  });
  await expect(reply).toBeVisible();
  await expect(reply).toHaveAttribute("placeholder", "Reply to pinch-test");
  const amber = await page.evaluate(() =>
    getComputedStyle(document.documentElement).getPropertyValue("--color-status-waiting").trim(),
  );
  const border = await page
    .locator("[data-terminal-typing-bar] label")
    .evaluate((el) => getComputedStyle(el).borderTopColor);
  const probe = await page.evaluate((color) => {
    const el = document.createElement("div");
    el.style.color = color;
    document.body.appendChild(el);
    const rgb = getComputedStyle(el).color;
    el.remove();
    return rgb;
  }, amber);
  expect(border).toBe(probe);
  // Mounted and showing Waiting, with no tap: the keyboard stays down.
  await expect(reply).not.toBeFocused();
  await expect(page.getByRole("button", { name: "Close keyboard" })).toHaveCount(0);
});

// Holds the app's live-ws onopen, as on a slow network: the socket is open, so a resize is still sent, but the view
// isn't connected until `openLive()` runs.
async function holdLiveOpen(page: Page, settings: Parameters<typeof seedSettings>[1] = {}) {
  const handle = await mockTerminalApis(page);
  // After mockTerminalApis: its routeWebSocket replaces window.WebSocket with Playwright's mock, so this wraps that.
  await page.addInitScript(() => {
    const Native = window.WebSocket;
    window.WebSocket = class extends Native {
      constructor(url: string | URL, protocols?: string | string[]) {
        super(url, protocols);
        if (!String(url).includes("live-ws")) return;
        let onopen: ((this: WebSocket, ev: Event) => unknown) | null = null;
        Object.defineProperty(this, "onopen", { configurable: true, get: () => onopen, set: (fn) => (onopen = fn) });
        (window as unknown as { openLive: () => void }).openLive = () => onopen?.call(this, new Event("open"));
      }
    };
  });
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, {
    mobile: true,
    settings: { autoOpenKeyboard: false, showArrowJoystick: false, ...settings },
    waitForLive: false,
  });
  const resizes = () =>
    handle.liveMessages
      .map((m) => m.toString("utf8"))
      .filter((s) => s.includes('"type":"resize"'))
      .map((s) => JSON.parse(s) as { rows: number });
  await expect.poll(() => resizes().length).toBeGreaterThan(0);
  return {
    handle,
    firstResize: resizes()[0]!,
    openLive: () => page.evaluate(() => (window as unknown as { openLive: () => void }).openLive()),
  };
}

// Sized before the socket opens, tmux's first size already leaves room for both bars instead of hiding rows above them.
test("the first resize, sent before the socket opens, counts the typing bar and the key bar", async ({ page }) => {
  const { firstResize, openLive } = await holdLiveOpen(page);
  const keys = page.locator("[data-terminal-toolbar]");
  await expect(keys, "the key row before the socket opens").toBeVisible();
  await expect(keys.getByRole("button", { name: "Escape" })).toBeDisabled();
  await openLive();
  await expect(keys.getByRole("button", { name: "Escape" })).toBeEnabled();
  await expect(page.locator("[data-live-content] > div:not([aria-hidden])").first()).toBeVisible();
  const { paneHeight, lineH } = await page.evaluate(() => {
    const content = document.querySelector<HTMLElement>("[data-live-content]")!;
    const row = content.querySelector<HTMLElement>(":scope > div:not([aria-hidden])")!;
    return { paneHeight: content.parentElement!.clientHeight, lineH: row.getBoundingClientRect().height };
  });
  expect(firstResize.rows).toBe(Math.floor(paneHeight / lineH));
});

test("until the socket opens the typing field holds its place off the screen edge with no key row, and keeps what Return couldn't send", async ({
  page,
}) => {
  const { handle, openLive } = await holdLiveOpen(page, { mobileToolbarKeys: [] });
  const bar = page.locator("[data-terminal-typing-bar] label");
  // No key row, so the bar keeps the row's 0.375rem gap above the bottom edge (Chromium reports no inset to add).
  const box = (await bar.boundingBox())!;
  expect(page.viewportSize()!.height - (box.y + box.height), "gap between the bar and the screen edge").toBeCloseTo(
    6,
    0,
  );
  await field(page).tap();
  await page.keyboard.type("early");
  await page.keyboard.press("Enter");
  await expect(page.getByText("Not sent: terminal not connected.")).toBeVisible();
  await expect(field(page)).toHaveValue("early");
  expect(pastes(handle)).toEqual([]);
  await openLive();
  // The notice shows only while the socket is closed, so its going marks the open.
  await expect(page.getByText("Not sent: terminal not connected.")).toBeHidden();
  await field(page).focus();
  await page.keyboard.press("Enter");
  await expect.poll(() => pastes(handle)).toEqual([{ type: "paste", text: "early", submit: true }]);
});

test("at a password prompt the agent's field is a password field, and no text crosses either way", async ({ page }) => {
  const handle = await open(page);
  await field(page).tap();
  await page.keyboard.type("draft");
  const prompt = "kate@build-01's password: ";
  await handle.pushLiveFrame({
    content: `$ ssh build-01\n${prompt}\n`,
    rows: 24,
    history: 0,
    cursor: { x: prompt.length, y: 1 },
  });
  const secret = page.getByLabel("Password for pinch-test", { exact: true });
  await expect(secret).toHaveAttribute("type", "password");
  // Focus follows the swap, so the keyboard stays up.
  await expect(secret).toBeFocused();
  await expect(secret).toHaveValue("");
  for (const [name, value] of [
    ["autocorrect", "off"],
    ["autocapitalize", "off"],
    ["autocomplete", "off"],
    ["spellcheck", "false"],
  ])
    await expect(secret).toHaveAttribute(name, value);
  await page.keyboard.type("hunter2");
  await page.keyboard.press("Enter");
  await expect.poll(() => pastes(handle)).toEqual([{ type: "paste", text: "hunter2", submit: true }]);

  await secret.focus();
  await page.keyboard.type("unsent");
  await handle.pushLiveFrame({ content: "$ ssh build-01\n$ \n", rows: 24, history: 0, cursor: { x: 2, y: 1 } });
  await expect(field(page)).toHaveValue("");
  await expect(field(page)).toBeFocused();
});

/** The paired shell's per-key bar and its hidden input, with the shell picked from the phone header. */
async function openShell(page: Page) {
  const handle = await open(page);
  await pickPhoneView(page, "Terminal");
  const shell = page.locator('[data-term="paired"]');
  await expect(shell).toBeVisible();
  return {
    handle,
    bar: shell.getByRole("button", { name: "Message pinch-test", exact: true }),
    input: shell.locator(INPUT),
    line: shell.getByTestId("terminal-typing-line"),
    shell,
  };
}

test("a shell's bar shows the line typed key by key, which Enter clears", async ({ page }) => {
  const { bar, input, line, shell } = await openShell(page);
  await bar.tap();
  await expect(input).toBeFocused();
  await expect(line).toHaveText("");

  await page.keyboard.type("hello");
  await expect(line).toHaveText("hello");
  await expect(bar).not.toContainText("Message pinch-test");
  // Its name stays put while typing; the focused input reads the keystrokes.
  await expect(shell.getByRole("button", { name: "Message pinch-test", exact: true })).toBeVisible();
  await page.keyboard.press("Backspace");
  await expect(line).toHaveText("hell");
  await page.keyboard.press("Enter");
  await expect(line).toHaveText("");

  await input.evaluate((el) => {
    const data = new DataTransfer();
    data.setData("text/plain", "one\ntwo");
    el.dispatchEvent(new ClipboardEvent("paste", { clipboardData: data, bubbles: true, cancelable: true }));
  });
  await expect(line).toHaveText("2 lines · two");

  await shell.getByRole("button", { name: "Close keyboard" }).tap();
  await expect(line).toHaveCount(0);
  await expect(bar).toContainText("Message pinch-test");
});

test("a shell's long line keeps its end in view keystroke after keystroke", async ({ page }) => {
  const { bar, input, line } = await openShell(page);
  await bar.tap();
  await expect(input).toBeFocused();
  let typed = "x".repeat(60);
  await page.keyboard.type(typed);
  await expect(line).toHaveText(typed);
  // Each keystroke remeasures; the end (the cursor) must stay inside the line on every one, not every other.
  for (let i = 0; i < 4; i++) {
    await page.keyboard.type("y");
    typed += "y";
    await expect(line).toHaveText(typed);
    const [box, cursor] = await line.evaluate((el) => {
      const r = (e: Element) => e.getBoundingClientRect();
      const spans = el.querySelectorAll("span");
      return [r(el).right, r(spans[spans.length - 1]!).right];
    });
    expect(cursor, `keystroke ${i + 1} past the width: cursor at ${cursor}, line ends at ${box}`).toBeLessThanOrEqual(
      box + 0.5,
    );
  }
});

test("at a password prompt a shell's bar hides what is typed, and none of it stays once the prompt is gone", async ({
  page,
}) => {
  const { handle, input, line, shell } = await openShell(page);
  const prompt = "kate@build-01's password: ";
  await handle.pushLiveFrame({
    content: `$ ssh build-01\n${prompt}\n`,
    rows: 24,
    history: 0,
    cursor: { x: prompt.length, y: 1 },
  });

  const bar: Locator = shell.getByRole("button", {
    name: "Message pinch-test. Typing is hidden at a password prompt",
    exact: true,
  });
  await bar.tap();
  await expect(input).toBeFocused();
  await page.keyboard.type("hunter2");
  await expect(line).toHaveText("Hidden while a password is typed");
  // ?livedebug's input trace, on in mocked tests, logs raw keystrokes for bug reports; nothing else may show them.
  const shown = () =>
    page.evaluate(() => {
      const body = document.body.cloneNode(true) as HTMLElement;
      for (const trace of body.querySelectorAll("[data-input-trace]")) trace.remove();
      return body.textContent ?? "";
    });
  expect(await shown()).not.toContain("hunter2");
  // The soft keyboard must not learn or suggest it: both hidden inputs keep prediction off.
  for (const hidden of [input, page.locator("[data-keyboard-proxy]")]) {
    await expect(hidden).toHaveAttribute("autocorrect", "off");
    await expect(hidden).toHaveAttribute("autocapitalize", "off");
    await expect(hidden).toHaveAttribute("autocomplete", "off");
    await expect(hidden).toHaveAttribute("spellcheck", "false");
  }

  await handle.pushLiveFrame({ content: "$ ssh build-01\n$ \n", rows: 24, history: 0, cursor: { x: 2, y: 1 } });
  await expect(shell.getByRole("button", { name: "Message pinch-test", exact: true })).toBeVisible();
  await expect(line).toHaveText("");
  const values = await page
    .locator(`[data-term="paired"] ${INPUT}, [data-keyboard-proxy]`)
    .evaluateAll((els) => els.map((el) => (el as HTMLTextAreaElement).value));
  expect(values.join("")).not.toContain("hunter2");
  await page.keyboard.type("ls");
  await expect(line).toHaveText("ls");
});
