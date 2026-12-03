// On a phone, the typing bar above the key bar says where typing goes and opens the keyboard (#6433). While the
// keyboard is open it shows the line being typed. It turns amber while the Agent waits for a reply, and never opens
// the keyboard by itself. At a password prompt it hides what is typed (#6470).

import { devices, type Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { openLiveSession } from "./helpers/liveTerminal";
import { mockTerminalApis } from "./helpers/terminal-mocks";

test.use({ ...devices["iPhone 13"] });

const INPUT = 'textarea[aria-label="Live terminal input"]';

test("the typing bar sits above the key bar, opens the keyboard on a tap, and closes it", async ({ page }) => {
  const handle = await mockTerminalApis(page);
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, { mobile: true, settings: { autoOpenKeyboard: false } });

  const bar = page.getByRole("button", { name: "Message pinch-test", exact: true });
  await expect(bar).toBeVisible();
  const box = (await bar.boundingBox())!;
  const keys = (await page.locator("[data-terminal-toolbar]").boundingBox())!;
  expect(box.height).toBe(44);
  expect(box.y + box.height).toBeLessThanOrEqual(keys.y);

  await bar.tap();
  await expect(page.locator(INPUT)).toBeFocused();
  const close = page.getByRole("button", { name: "Close keyboard" });
  await close.tap();
  await expect(page.locator(INPUT)).not.toBeFocused();
  await expect(close).toHaveCount(0);
});

test("while the keyboard is open the bar shows the typed line, which Enter clears", async ({ page }) => {
  const handle = await mockTerminalApis(page);
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, { mobile: true, settings: { autoOpenKeyboard: false } });

  const bar = page.getByRole("button", { name: "Message pinch-test", exact: true });
  const line = page.getByTestId("terminal-typing-line");
  await bar.tap();
  await expect(page.locator(INPUT)).toBeFocused();
  await expect(line).toHaveText("");

  await page.keyboard.type("hello");
  await expect(line).toHaveText("hello");
  await expect(bar).not.toContainText("Message pinch-test");
  // Its name stays put while typing; the focused input reads the keystrokes.
  await expect(page.getByRole("button", { name: "Message pinch-test", exact: true })).toBeVisible();
  await page.keyboard.press("Backspace");
  await expect(line).toHaveText("hell");
  await page.keyboard.press("Enter");
  await expect(line).toHaveText("");

  await page.locator(INPUT).evaluate((el) => {
    const data = new DataTransfer();
    data.setData("text/plain", "one\ntwo");
    el.dispatchEvent(new ClipboardEvent("paste", { clipboardData: data, bubbles: true, cancelable: true }));
  });
  await expect(line).toHaveText("2 lines · two");

  await page.getByRole("button", { name: "Close keyboard" }).tap();
  await expect(line).toHaveCount(0);
  await expect(bar).toContainText("Message pinch-test");
});

test("a long line keeps its end in view keystroke after keystroke", async ({ page }) => {
  const handle = await mockTerminalApis(page);
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, { mobile: true, settings: { autoOpenKeyboard: false } });

  await page.getByRole("button", { name: "Message pinch-test", exact: true }).tap();
  await expect(page.locator(INPUT)).toBeFocused();
  const line = page.getByTestId("terminal-typing-line");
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

test("a Waiting Session's bar reads Reply to, outlined amber, and leaves the keyboard closed", async ({ page }) => {
  const handle = await mockTerminalApis(page, { sessionFields: { status: "Waiting" } });
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, { mobile: true, settings: { autoOpenKeyboard: false } });

  const bar = page.getByRole("button", {
    name: "Reply to pinch-test. pinch-test is waiting for your reply",
    exact: true,
  });
  await expect(bar).toBeVisible();
  await expect(bar).toContainText("Reply to pinch-test");
  const amber = await page.evaluate(() =>
    getComputedStyle(document.documentElement).getPropertyValue("--color-status-waiting").trim(),
  );
  const border = await bar.evaluate((el) => getComputedStyle(el).borderTopColor);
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
  await expect(page.locator(INPUT)).not.toBeFocused();
  await expect(page.getByRole("button", { name: "Close keyboard" })).toHaveCount(0);
});

// Holds the app's live-ws onopen, as on a slow network: the socket is open, so a resize is still sent, but the view
// isn't connected until `openLive()` runs.
async function holdLiveOpen(page: Page) {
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
    settings: { autoOpenKeyboard: false, showArrowJoystick: false },
    waitForLive: false,
  });
  const resizes = () =>
    handle.liveMessages
      .map((m) => m.toString("utf8"))
      .filter((s) => s.includes('"type":"resize"'))
      .map((s) => JSON.parse(s) as { rows: number });
  await expect.poll(() => resizes().length).toBeGreaterThan(0);
  return {
    firstResize: resizes()[0]!,
    openLive: () => page.evaluate(() => (window as unknown as { openLive: () => void }).openLive()),
  };
}

// Sized before the socket opens, tmux's first size already leaves room for the bar instead of hiding rows above it.
test("the first resize, sent before the socket opens, counts the typing bar", async ({ page }) => {
  const { firstResize, openLive } = await holdLiveOpen(page);
  const typingBar = page.locator("[data-terminal-typing-bar]");
  const barBefore = (await typingBar.boundingBox())!.height;
  await openLive();
  const keys = page.locator("[data-terminal-toolbar]");
  await expect(keys).toBeVisible();
  await expect(page.locator("[data-live-content] > div:not([aria-hidden])").first()).toBeVisible();
  // At connect the key bar mounts and the typing bar hands it the bottom gap, so before it the pane was this tall.
  const { paneHeight, lineH } = await page.evaluate(() => {
    const content = document.querySelector<HTMLElement>("[data-live-content]")!;
    const row = content.querySelector<HTMLElement>(":scope > div:not([aria-hidden])")!;
    return { paneHeight: content.parentElement!.clientHeight, lineH: row.getBoundingClientRect().height };
  });
  const keysHeight = (await keys.boundingBox())!.height;
  const gapHandedOver = barBefore - (await typingBar.boundingBox())!.height;
  expect(firstResize.rows).toBe(Math.floor((paneHeight + keysHeight - gapHandedOver) / lineH));
});

test("until the socket opens the typing bar holds its place, off the screen edge, but a tap does nothing", async ({
  page,
}) => {
  const { openLive } = await holdLiveOpen(page);
  const bar = page.getByRole("button", { name: "Message pinch-test", exact: true });
  await expect(bar).toHaveAttribute("aria-disabled", "true");
  // No key row yet, so the bar keeps the row's 0.375rem gap above the bottom edge (Chromium reports no inset to add).
  const box = (await bar.boundingBox())!;
  expect(page.viewportSize()!.height - (box.y + box.height), "gap between the bar and the screen edge").toBeCloseTo(
    6,
    0,
  );
  // Playwright waits for an aria-disabled element to become enabled, so force the tap the user can still make.
  await bar.tap({ force: true });
  await expect(page.locator(INPUT)).not.toBeFocused();
  await openLive();
  await expect(bar).not.toHaveAttribute("aria-disabled");
  await bar.tap();
  await expect(page.locator(INPUT)).toBeFocused();
});

test("at a password prompt the bar hides what is typed, and none of it stays once the prompt is gone", async ({
  page,
}) => {
  const handle = await mockTerminalApis(page);
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, { mobile: true, settings: { autoOpenKeyboard: false } });
  const prompt = "kate@build-01's password: ";
  await handle.pushLiveFrame({
    content: `$ ssh build-01\n${prompt}\n`,
    rows: 24,
    history: 0,
    cursor: { x: prompt.length, y: 1 },
  });

  const bar = page.getByRole("button", {
    name: "Message pinch-test. Typing is hidden at a password prompt",
    exact: true,
  });
  const line = page.getByTestId("terminal-typing-line");
  await bar.tap();
  await expect(page.locator(INPUT)).toBeFocused();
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
  for (const input of [page.locator(INPUT), page.locator("[data-keyboard-proxy]")]) {
    await expect(input).toHaveAttribute("autocorrect", "off");
    await expect(input).toHaveAttribute("autocapitalize", "off");
    await expect(input).toHaveAttribute("autocomplete", "off");
    await expect(input).toHaveAttribute("spellcheck", "false");
  }

  await handle.pushLiveFrame({ content: "$ ssh build-01\n$ \n", rows: 24, history: 0, cursor: { x: 2, y: 1 } });
  await expect(page.getByRole("button", { name: "Message pinch-test", exact: true })).toBeVisible();
  await expect(line).toHaveText("");
  const values = await page
    .locator(`${INPUT}, [data-keyboard-proxy]`)
    .evaluateAll((els) => els.map((el) => (el as HTMLTextAreaElement).value));
  expect(values.join("")).not.toContain("hunter2");
  await page.keyboard.type("ls");
  await expect(line).toHaveText("ls");
});
