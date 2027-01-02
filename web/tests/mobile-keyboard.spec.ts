import { test, expect } from "./helpers/mockedTest";
import { openLiveSession } from "./helpers/liveTerminal";
import { devices, type Page } from "@playwright/test";
import { clickSidebarSession, openMobileSidebar } from "./helpers/sidebar";
import { mockTerminalApis, seedSettings, type MockHandle } from "./helpers/terminal-mocks";
import { CLAUDE_PROFILE, CODEX_PROFILE } from "../src/lib/__tests__/agentProfileFixtures";
import { agentMessageChunk, mockAcpSession } from "./helpers/acpMock";
import { mockSessionsList } from "./helpers/sessions";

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
    const handle = await mockTerminalApis(page, { tool: "claude" });
    await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
    // Claude's alternate-screen startup drops the first iOS input, so the selection stays a monitoring view until the keyboard opens.
    await openSession(page, handle, { mobileFontSize: 10, autoOpenKeyboard: true });
    await expect(page.getByRole("button", { name: /^Type in terminal\./ })).toBeVisible();
    await expect(page.getByRole("button", { name: "Hide keyboard" })).toHaveCount(0);
  });

  test("an unknown-version profile does not keep the keyboard closed", async ({ page }) => {
    // A profile with another version is ignored, so its mobile_monitor_only must not suppress auto-open.
    const agent_profile = { ...CLAUDE_PROFILE, v: 0, mobile_monitor_only: true };
    const handle = await mockTerminalApis(page, { sessionFields: { agent_profile } });
    await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
    const proxyFocused = () =>
      page.evaluate(() => document.activeElement?.hasAttribute("data-keyboard-proxy") ?? false);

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

  test("Hide keyboard tracks input focus, not viewport heuristics", async ({ page }) => {
    await setupAndOpen(page);

    const close = page.getByRole("button", { name: "Hide keyboard" });
    await expect(page.getByRole("button", { name: /^Type in terminal\./ })).toBeVisible();
    await expect(close).toHaveCount(0);
    await page.evaluate(() => {
      document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Live terminal input"]')?.focus();
    });
    await expect(close).toBeVisible();
    await page.evaluate(() => {
      document.querySelector<HTMLTextAreaElement>('textarea[aria-label="Live terminal input"]')?.blur();
    });
    await expect(close).toHaveCount(0);
  });

  test("orientation change resets fullHeight baseline", async ({ page }) => {
    await setupAndOpen(page);

    const uprightInput = (await page.locator('textarea[aria-label="Live terminal input"]').elementHandle())!;
    await page.setViewportSize({ width: 844, height: 390 });
    // The wide layout mounts a new terminal; a focus set before that is lost.
    await expect.poll(() => uprightInput.evaluate((el) => el.isConnected)).toBe(false);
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

test.describe("Mobile surface selection", () => {
  test("a pane that resolves to feed-only cards blurs the waiting keyboard proxy", async ({ page }) => {
    let answer!: (document: unknown) => void;
    const surfaces = new Promise((resolve) => (answer = resolve));
    await page.addInitScript(() => {
      localStorage.setItem("aoe-web-surface-preference", "structured");
      localStorage.setItem("aoe-web-settings", JSON.stringify({ mobileFontSize: 10, autoOpenKeyboard: true }));
    });
    await mockAcpSession(page, {
      title: "pane-cards",
      initialEvents: [agentMessageChunk("hello")],
      sessionFields: { view: "terminal", agent_profile: CODEX_PROFILE },
    });
    await page.route("**/api/sessions/*/surfaces", async (r) => r.fulfill({ json: await surfaces }));
    const proxyFocused = () =>
      page.evaluate(() => document.activeElement?.hasAttribute("data-keyboard-proxy") ?? false);

    await page.goto("/");
    await openMobileSidebar(page);
    await clickSidebarSession(page, "pane-cards");
    // The unseen pane predicts its own terminal while the capability read is pending.
    await expect.poll(proxyFocused).toBe(true);

    answer({
      runtime: "pane",
      terminal: { keys: true, live_send: "single", attachment: "many" },
      structured: {
        transcript: "plugin",
        prompt: "none",
        plan: "none",
        approvals: "none",
        keys: false,
      },
    });
    await expect(page.getByTestId("acp-viewport")).toBeVisible();
    await expect.poll(proxyFocused).toBe(false);
  });

  test("a stale pane tap keeps the keyboard proxy focused through a terminal answer", async ({ page }) => {
    let revision = 0;
    let paneAReads = 0;
    let paneBReads = 0;
    let paneBHasFeed = true;
    let answerA!: (document: unknown) => void;
    const feed = {
      runtime: "pane",
      terminal: { keys: true, live_send: "single", attachment: "many" },
      structured: { transcript: "plugin", prompt: "none", plan: "none", approvals: "none", keys: false },
    };
    const withoutFeed = { ...feed, structured: { ...feed.structured, transcript: "none" } };
    await page.addInitScript(() => {
      localStorage.setItem("aoe-web-surface-preference", "structured");
      localStorage.setItem("aoe-web-settings", JSON.stringify({ mobileFontSize: 10, autoOpenKeyboard: true }));
    });
    await mockTerminalApis(page);
    await mockAcpSession(page, {
      title: "pane-a",
      initialEvents: [agentMessageChunk("hello")],
      sessionFields: { view: "terminal", agent_profile: CODEX_PROFILE },
    });
    await mockSessionsList(page, () => [
      { id: "sess-1", title: "pane-a", status: "Running", view: "terminal", agent_profile: CODEX_PROFILE },
      { id: "pane-b", title: "pane-b", status: "Running", view: "terminal", agent_profile: CODEX_PROFILE },
    ]);
    await page.route("**/api/plugins/ui-state", (r) =>
      r.fulfill({ json: { entries: [], notifications: [], registry_revision: revision } }),
    );
    await page.route("**/api/sessions/*/surfaces", async (r) => {
      if (r.request().url().includes("/sess-1/")) {
        paneAReads += 1;
        if (paneAReads === 1) return r.fulfill({ json: feed });
        return r.fulfill({ json: await new Promise((resolve) => (answerA = resolve)) });
      }
      paneBReads += 1;
      return r.fulfill({ json: paneBHasFeed ? feed : withoutFeed });
    });
    const proxyFocused = () =>
      page.evaluate(() => document.activeElement?.hasAttribute("data-keyboard-proxy") ?? false);

    await page.goto("/");
    await openMobileSidebar(page);
    await clickSidebarSession(page, "pane-a");
    await expect(page.getByTestId("acp-viewport")).toBeVisible();
    await expect.poll(proxyFocused).toBe(false);

    await openMobileSidebar(page);
    await clickSidebarSession(page, "pane-b");
    await expect.poll(() => paneBReads).toBe(1);
    await expect(page.getByTestId("acp-viewport")).toBeVisible();

    // A capability revision moves B to its terminal while A's cards stay remembered.
    revision = 1;
    paneBHasFeed = false;
    await expect.poll(() => paneBReads, { timeout: 15_000 }).toBe(2);
    await expect(page.locator("[data-live-terminal]").first()).toBeVisible();

    await openMobileSidebar(page);
    await clickSidebarSession(page, "pane-a");
    await expect.poll(() => paneAReads).toBe(2);
    // A's stale prediction is unknown, so the tap focuses the proxy and the pending read holds it.
    await expect.poll(proxyFocused).toBe(true);

    answerA(withoutFeed);
    await expect(page.getByTestId("acp-viewport")).toHaveCount(0);
    await expect.poll(proxyFocused).toBe(true);
  });
});

test.describe("Mobile proxy input keydown handling", () => {
  async function setupProxySession(page: Page) {
    const handle = await mockTerminalApis(page);
    await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
    await openSession(page, handle);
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

  test("Enter and Backspace on the proxy send CR and DEL (0x7f)", async ({ page }) => {
    const handle = await setupProxySession(page);
    await sendProxyKey(page, "Enter", "Enter");
    await expect.poll(() => handle.liveInput.map((input) => input.toString())).toContain("\r");
    // No soft keyboard occludes the page here, so Enter keeps focus. A plain Backspace edits the proxy natively and
    // reaches the pane as its diff.
    await page.keyboard.press("Backspace");
    await expect.poll(() => handle.liveInput.map((input) => input.toString())).toContain("\x7f");
  });

  test("reselecting the active session preserves keyboard-proxy input", async ({ page }) => {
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
    // An unprevented event also leaves the text in the proxy textarea as IME context.
    expect(input).toEqual({ data: "reselected", delivered: true, inputType: "insertText" });
    await expect
      .poll(() => terminal.liveMessages.map((message) => message.toString()).join("\n"))
      .toContain("reselected");
  });
});
