import { test, expect } from "./helpers/mockedTest";
import { openLiveSession } from "./helpers/liveTerminal";
import { devices, type Page } from "@playwright/test";
import { clickSidebarSession, openMobileSidebar } from "./helpers/sidebar";
import { mockTerminalApis, seedSettings, type MockHandle } from "./helpers/terminal-mocks";
import { pickPhoneView } from "./helpers/phoneViews";
import { CLAUDE_PROFILE } from "../src/lib/__tests__/agentProfileFixtures";

test.use({ ...devices["iPhone 13"] });

// Simulate the iOS Safari keyboard via visualViewport; innerHeight stays constant.
async function simulateKeyboardOpen(page: Page, keyboardPx: number) {
  await page.evaluate((keyboardPx) => {
    const vv = window.visualViewport;
    if (!vv) return;
    const newVvH = window.innerHeight - keyboardPx;
    Object.defineProperty(vv, "height", { get: () => newVvH, configurable: true });
    Object.defineProperty(vv, "offsetTop", { get: () => 0, configurable: true });
    vv.dispatchEvent(new Event("resize"));
  }, keyboardPx);
}

async function simulateKeyboardClose(page: Page) {
  await page.evaluate(() => {
    const vv = window.visualViewport;
    if (!vv) return;

    const vvProto = Object.getPrototypeOf(vv);
    const origHeight = Object.getOwnPropertyDescriptor(vvProto, "height");
    const origOffset = Object.getOwnPropertyDescriptor(vvProto, "offsetTop");
    if (origHeight) Object.defineProperty(vv, "height", origHeight);
    else delete (vv as Record<string, unknown>)["height"];
    if (origOffset) Object.defineProperty(vv, "offsetTop", origOffset);
    else delete (vv as Record<string, unknown>)["offsetTop"];

    vv.dispatchEvent(new Event("resize"));
  });
}

const openSession = (page: Page, handle: MockHandle, settings: Parameters<typeof seedSettings>[1] | null = null) =>
  openLiveSession(page, handle, { mobile: true, settings });

async function getKeyboardState(page: Page) {
  return page.evaluate(() => {
    const root = document.querySelector<HTMLElement>('[class*="flex-1 flex flex-col overflow-hidden relative"]');
    const termContainer = document.querySelector<HTMLElement>("[data-live-terminal]");
    return {
      rootHeight: root?.getBoundingClientRect().height ?? 0,
      rootPaddingBottom: root?.style.paddingBottom || "0",
      termHeight: termContainer?.getBoundingClientRect().height ?? 0,
      innerHeight: window.innerHeight,
      vvHeight: Math.round(window.visualViewport?.height ?? 0),
    };
  });
}

test.describe("Mobile keyboard detection and layout", () => {
  async function setupAndOpen(page: Page) {
    const handle = await mockTerminalApis(page);
    await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
    // Disable auto-open-on-select so the keyboard starts closed; this suite covers detection, layout, and the typing bar.
    await openSession(page, handle, { mobileFontSize: 10, autoOpenKeyboard: false });
  }

  test("mobile shell is fixed and rejects document-level scroll", async ({ page }) => {
    await setupAndOpen(page);

    const result = await page.evaluate(() => {
      const calls: Array<[number, number]> = [];
      const original = window.scrollTo;
      Object.defineProperty(window, "scrollTo", {
        configurable: true,
        value: (x: number, y: number) => calls.push([x, y]),
      });
      Object.defineProperty(document.documentElement, "scrollTop", { configurable: true, value: 120 });
      window.dispatchEvent(new Event("scroll"));
      Object.defineProperty(window, "scrollTo", { configurable: true, value: original });
      return { calls, rootPosition: getComputedStyle(document.getElementById("root")!).position };
    });

    expect(result.rootPosition).toBe("fixed");
    expect(result.calls).toContainEqual([0, 0]);
  });

  test("auto-resizes back when keyboard closes (occlusion releases), with no React hooks errors", async ({ page }) => {
    const errors: string[] = [];
    page.on("pageerror", (err) => errors.push(err.message));
    await setupAndOpen(page);

    // A soft keyboard only rises for a focused editable.
    await page.locator('textarea[aria-label="Live terminal input"]').focus();
    await simulateKeyboardOpen(page, 300);
    await expect
      .poll(async () => parseInt((await getKeyboardState(page)).rootPaddingBottom))
      .toBeGreaterThanOrEqual(250);
    const open = await getKeyboardState(page);
    expect(parseInt(open.rootPaddingBottom)).toBeGreaterThanOrEqual(250);

    await simulateKeyboardClose(page);
    await expect.poll(async () => parseInt((await getKeyboardState(page)).rootPaddingBottom) || 0).toBe(0);

    const after = await getKeyboardState(page);
    // #1432: occlusion releases when the keyboard dismisses.
    expect(parseInt(after.rootPaddingBottom) || 0).toBe(0);
    // Session open (pending -> ready) and the keyboard cycle must not reorder hooks.
    expect(errors.filter((e) => /hook|Rendered/i.test(e))).toEqual([]);
  });

  test("Claude terminal selection keeps the keyboard closed", async ({ page }) => {
    const handle = await mockTerminalApis(page);
    await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
    // Claude's alternate-screen startup drops the first iOS input, so the selection stays a monitoring view until the keyboard opens.
    await openSession(page, handle, { mobileFontSize: 10, autoOpenKeyboard: true });
    const field = page.getByRole("textbox", { name: "Message pinch-test" });
    await expect(field).toBeVisible();
    await expect(field).not.toBeFocused();
    await expect(page.getByRole("button", { name: "Close keyboard" })).toHaveCount(0);
  });

  test("an unknown-version profile does not keep the keyboard closed", async ({ page }) => {
    // A v2 profile is ignored, so its mobile_monitor_only must not suppress auto-open.
    const agent_profile = { ...CLAUDE_PROFILE, v: 2, mobile_monitor_only: true };
    const handle = await mockTerminalApis(page, { sessionFields: { agent_profile } });
    await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
    // App's proxy takes the keyboard within the tap and hands it to the agent's typing field once that mounts.
    const proxyFocused = () =>
      page.evaluate(
        () => document.activeElement?.matches("[data-keyboard-proxy], [data-terminal-typing-field]") ?? false,
      );

    // Workspace selection: the sidebar row.
    await openSession(page, handle, { mobileFontSize: 10, autoOpenKeyboard: true });
    await expect.poll(proxyFocused).toBe(true);

    // Session selection: the in-app notification tap.
    await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
    await expect.poll(proxyFocused).toBe(false);
    await page.evaluate(() =>
      window.dispatchEvent(new CustomEvent("aoe-open-session", { detail: { sessionId: "pinch-test" } })),
    );
    await expect.poll(proxyFocused).toBe(true);
  });

  test("the typing bar's close button tracks input focus, not viewport heuristics", async ({ page }) => {
    await setupAndOpen(page);

    const close = page.getByRole("button", { name: "Close keyboard" });
    const field = page.getByRole("textbox", { name: "Message pinch-test" });
    await expect(field).toBeVisible();
    await expect(close).toHaveCount(0);
    await field.evaluate((el) => (el as HTMLElement).focus());
    await expect(close).toBeVisible();
    await field.evaluate((el) => (el as HTMLElement).blur());
    await expect(close).toHaveCount(0);
  });

  test("orientation change resets fullHeight baseline", async ({ page }) => {
    await setupAndOpen(page);

    await page.setViewportSize({ width: 844, height: 390 });
    await expect
      .poll(() => page.locator("[data-live-terminal]").evaluate((el) => el.getBoundingClientRect().height))
      .toBeLessThan(390);

    await page.locator('textarea[aria-label="Live terminal input"]').focus();
    await simulateKeyboardOpen(page, 200);
    await expect.poll(async () => parseInt((await getKeyboardState(page)).rootPaddingBottom)).toBeGreaterThan(150);

    const state = await getKeyboardState(page);
    expect(parseInt(state.rootPaddingBottom)).toBeGreaterThan(150);
  });
});

test.describe("Mobile proxy input keydown handling", () => {
  // The agent's typing field takes the proxy over, so per-key proxy typing is a paired shell's.
  async function setupProxySession(page: Page) {
    const handle = await mockTerminalApis(page);
    await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
    await openSession(page, handle);
    await pickPhoneView(page, "Terminal");
    await expect(page.locator('[data-term="paired"]')).toBeVisible();
    return handle;
  }

  async function sendProxyKey(page: Page, key: string, code: string) {
    await page.evaluate(
      ({ key, code }) => {
        const proxy = document.querySelector<HTMLTextAreaElement>("[data-keyboard-proxy]");
        if (!proxy) throw new Error("proxy input not found");
        proxy.focus();
        proxy.dispatchEvent(new KeyboardEvent("keydown", { key, code, bubbles: true }));
      },
      { key, code },
    );
  }

  test("Enter and Backspace on the proxy send a shell CR and DEL (0x7f)", async ({ page }) => {
    const handle = await setupProxySession(page);
    await sendProxyKey(page, "Enter", "Enter");
    await expect.poll(() => handle.liveInput.map((input) => input.toString())).toContain("\r");
    // No soft keyboard occludes the page here, so Enter keeps focus. A plain Backspace edits the proxy natively and
    // reaches the pane as its diff.
    await page.keyboard.press("Backspace");
    await expect.poll(() => handle.liveInput.map((input) => input.toString())).toContain("\x7f");
  });

  test("reselecting the active session keeps keyboard-proxy input, in the agent's typing field, unsent", async ({
    page,
  }) => {
    const terminal = await mockTerminalApis(page, { tool: "codex" });
    await openSession(page, terminal);

    await openMobileSidebar(page);
    await clickSidebarSession(page, "pinch-test");
    await page.locator("[data-live-terminal]").waitFor({ state: "visible", timeout: 10_000 });

    const input = await page.evaluate(() => {
      const proxy = document.querySelector<HTMLTextAreaElement>("[data-keyboard-proxy]");
      if (!proxy) throw new Error("keyboard proxy not found");
      const event = new InputEvent("beforeinput", {
        bubbles: true,
        cancelable: true,
        inputType: "insertText",
        data: "reselected",
      });
      const delivered = proxy.dispatchEvent(event);
      proxy.setRangeText("reselected", proxy.value.length, proxy.value.length, "end");
      proxy.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: "reselected" }));
      return { data: event.data, delivered, inputType: event.inputType };
    });
    expect(input).toEqual({ data: "reselected", delivered: true, inputType: "insertText" });
    await expect(page.getByRole("textbox", { name: "Message pinch-test" })).toHaveValue(/reselected/);
    expect(terminal.liveMessages.map((message) => message.toString()).join("\n")).not.toContain("reselected");
  });
});
