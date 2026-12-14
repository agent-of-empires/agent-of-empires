// On a phone, the bottom row's Type in terminal button opens the keyboard, and keys go straight into the agent's own
// prompt: nothing in the row mirrors them (#6561). It reads Reply in terminal while the Agent waits, with no highlight,
// and never opens the keyboard by itself. Compose isn't offered at a password prompt.

import { devices, type Locator, type Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { openLiveSession } from "./helpers/liveTerminal";
import { mockTerminalApis, type seedSettings } from "./helpers/terminal-mocks";

test.use({ ...devices["iPhone 13"] });

const INPUT = 'textarea[aria-label="Live terminal input"]';
const TYPE = "Type in terminal. Opens the keyboard; keys go straight to pinch-test";

test("Type in terminal sits above the key bar, opens the keyboard on a tap, and keys go to the pane unmirrored", async ({
  page,
}) => {
  const handle = await mockTerminalApis(page);
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, { mobile: true, settings: { autoOpenKeyboard: false } });

  const button = page.getByRole("button", { name: TYPE, exact: true });
  await expect(button).toBeVisible();
  const box = (await button.boundingBox())!;
  const keys = (await page.locator("[data-terminal-toolbar]").boundingBox())!;
  expect(box.height).toBe(48);
  expect(box.y + box.height).toBeLessThanOrEqual(keys.y);

  await button.tap();
  await expect(page.locator(INPUT)).toBeFocused();
  const row = page.locator("[data-terminal-typing-bar]");
  await expect(button, "the button steps aside").toHaveCount(0);
  await expect(row).toHaveText("Typing in terminalCompose");
  await page.keyboard.type("hello");
  await expect.poll(() => handle.liveMessages.map((m) => m.toString("utf8")).join("")).toContain("hello");
  await expect(row, "nothing mirrors the typed keys").toHaveText("Typing in terminalCompose");

  const hide = page.getByRole("button", { name: "Hide keyboard" });
  await hide.tap();
  await expect(page.locator(INPUT)).not.toBeFocused();
  await expect(hide).toHaveCount(0);
  await expect(page.getByRole("button", { name: TYPE, exact: true })).toBeVisible();
});

test("a Waiting Session's button reads Reply in terminal, with no highlight, and leaves the keyboard closed", async ({
  page,
}) => {
  const handle = await mockTerminalApis(page, { sessionFields: { status: "Waiting" } });
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, { mobile: true, settings: { autoOpenKeyboard: false } });

  const button = page.getByRole("button", {
    name: "Reply in terminal. Opens the keyboard; keys go straight to pinch-test. pinch-test is waiting for your reply",
    exact: true,
  });
  await expect(button).toHaveText("Reply in terminal");
  const amber = await page.evaluate(() => {
    const el = document.createElement("div");
    el.style.color = getComputedStyle(document.documentElement).getPropertyValue("--color-status-waiting").trim();
    document.body.appendChild(el);
    const rgb = getComputedStyle(el).color;
    el.remove();
    return rgb;
  });
  expect(await button.evaluate((el) => getComputedStyle(el).borderTopColor)).not.toBe(amber);
  // Mounted and showing Waiting, with no tap: the keyboard stays down.
  await expect(page.locator(INPUT)).not.toBeFocused();
  await expect(page.getByRole("button", { name: "Hide keyboard" })).toHaveCount(0);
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

test("until the socket opens the row holds its place, off the screen edge with no key row, but a tap does nothing", async ({
  page,
}) => {
  const { openLive } = await holdLiveOpen(page, { mobileToolbarKeys: [] });
  const bar = page.getByRole("button", { name: TYPE, exact: true });
  await expect(bar).toHaveAttribute("aria-disabled", "true");
  // No key row, so the bar keeps the row's 0.375rem gap above the bottom edge (Chromium reports no inset to add).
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

test("at a password prompt Compose isn't offered, and nothing typed there stays once the prompt is gone", async ({
  page,
}) => {
  const handle = await mockTerminalApis(page);
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, { mobile: true, settings: { autoOpenKeyboard: false } });
  const row = page.locator("[data-terminal-typing-bar]");
  await expect(row.getByRole("button", { name: "Compose" })).toBeVisible();
  const prompt = "dev@build-01's password: ";
  await handle.pushLiveFrame({
    content: `$ ssh build-01\n${prompt}\n`,
    rows: 24,
    history: 0,
    cursor: { x: prompt.length, y: 1 },
  });
  await expect(row.getByRole("button", { name: "Compose" })).toHaveCount(0);

  await page.getByRole("button", { name: TYPE, exact: true }).tap();
  await expect(page.locator(INPUT)).toBeFocused();
  await page.keyboard.type("hunter2");
  // Sent, and still held as context, so the check after the prompt shows that leaving it clears the textarea.
  await expect.poll(() => handle.liveMessages.map((m) => m.toString("utf8")).join("")).toContain("hunter2");
  await expect(page.locator(INPUT)).toHaveValue(/hunter2/);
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
  await expect(row.getByRole("button", { name: "Compose" })).toBeVisible();
  const values = await page
    .locator(`${INPUT}, [data-keyboard-proxy]`)
    .evaluateAll((els) => els.map((el) => (el as HTMLTextAreaElement).value));
  expect(values.join("")).not.toContain("hunter2");
});

// Below 390px, or 360px with the joystick off, the labels have too little room beside a worded Compose, so Compose
// keeps only its icon. The word stays for the accessible name, visually hidden in a 1px box rather than clipped.
const wordHidden = (button: Locator) =>
  button.locator("span:not([aria-hidden])").evaluate((el) => {
    const r = el.getBoundingClientRect();
    return r.width <= 1 && r.height <= 1;
  });

for (const { width, waiting, joystick } of [
  ...[320, 360, 375, 390].flatMap((width) => [false, true].map((waiting) => ({ width, waiting, joystick: true }))),
  ...[320, 360, 375].map((width) => ({ width, waiting: false, joystick: false })),
]) {
  const iconOnly = width < (joystick ? 390 : 360);
  test(`at ${width}px the ${waiting ? "Reply" : "Type"} and Typing labels fit beside Compose${joystick ? " and the joystick" : ", joystick off"}`, async ({
    page,
  }) => {
    await page.setViewportSize({ width, height: 844 });
    const handle = await mockTerminalApis(page, waiting ? { sessionFields: { status: "Waiting" } } : {});
    await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
    await openLiveSession(page, handle, {
      mobile: true,
      settings: { autoOpenKeyboard: false, showArrowJoystick: joystick },
    });

    const row = page.locator("[data-terminal-typing-bar]");
    const compose = row.getByRole("button", { name: "Compose", exact: true });
    const check = async (label: string) => {
      await expect(row.locator(".truncate")).toHaveText(label);
      const fits = await row.locator(".truncate").evaluate((el) => el.scrollWidth <= el.clientWidth);
      expect(fits, `${label} untruncated`).toBe(true);
      expect((await compose.boundingBox())!.width, "Compose's width").toBe(iconOnly ? 48 : 118);
      expect(await compose.evaluate((el) => el.scrollWidth <= el.clientWidth), "Compose's content fits").toBe(true);
      expect(await wordHidden(compose), "Compose's word hidden").toBe(iconOnly);
    };
    await expect(row.locator("[data-arrow-joystick]")).toHaveCount(joystick ? 1 : 0);
    await check(waiting ? "Reply in terminal" : "Type in terminal");
    await row.getByRole("button", { name: /^(Type|Reply) in terminal/ }).tap();
    await expect(page.getByRole("button", { name: "Hide keyboard" })).toBeVisible();
    await check("Typing in terminal");
  });
}

test("at 320px a Draft keeps Compose a 48px square, with its dot inside, and the labels still fit", async ({
  page,
}) => {
  await page.setViewportSize({ width: 320, height: 844 });
  const handle = await mockTerminalApis(page);
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  await openLiveSession(page, handle, { mobile: true, settings: { autoOpenKeyboard: false } });
  await page.getByRole("button", { name: "Compose", exact: true }).tap();
  await page.keyboard.type("keep this");
  await page.getByRole("button", { name: "Minimize. Your draft is kept" }).tap();

  const row = page.locator("[data-terminal-typing-bar]");
  const draft = row.getByRole("button", { name: "Compose, draft saved. Tap to continue", exact: true });
  const layout = () =>
    row.evaluate((bar) => {
      const button = bar.querySelector('[aria-label="Compose, draft saved. Tap to continue"]')!;
      const r = button.getBoundingClientRect();
      const dot = button.querySelector("span[aria-hidden]")!.getBoundingClientRect();
      const label = bar.querySelector(".truncate") as HTMLElement;
      const word = button.querySelector("span:not([aria-hidden])")!.getBoundingClientRect();
      return {
        width: r.width,
        dotInside: dot.width > 0 && dot.left >= r.left && dot.right <= r.right,
        labelFits: label.scrollWidth <= label.clientWidth,
        wordHidden: word.width <= 1 && word.height <= 1,
      };
    });
  await expect(draft).toBeVisible();
  expect(await layout(), "keyboard closed").toEqual({ width: 48, dotInside: true, labelFits: true, wordHidden: true });
  await row.getByRole("button", { name: /^Type in terminal/ }).tap();
  await expect(page.getByRole("button", { name: "Hide keyboard" })).toBeVisible();
  expect(await layout(), "keyboard up").toEqual({ width: 48, dotInside: true, labelFits: true, wordHidden: true });
});
