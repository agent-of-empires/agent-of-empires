import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { openReviewPane } from "./helpers/panes";
import { clickSidebarSession, openMobileSidebar } from "./helpers/sidebar";
import { mockTerminalApis } from "./helpers/terminal-mocks";
import { launch, mockWizardApis, openWizard, selectProject, sessionStub } from "./helpers/wizard";

async function openSessionWhileStarting(page: Page, { narrow = false, fail = false, keyboard = false } = {}) {
  const started = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  let failed = false;
  await page.route("**/api/sessions/pinch-test/ensure", async (route) => {
    if (route.request().method() !== "POST") return route.fallback();
    started.resolve();
    await release.promise;
    if (fail && !failed) {
      failed = true;
      await route.fulfill({ status: 500, json: { message: "Terminal start failed" } });
    } else await route.fulfill({ json: { ok: true } });
  });
  await page.goto("/");
  if (narrow) await openMobileSidebar(page);
  if (keyboard) {
    await page.getByRole("link").filter({ hasText: "pinch-test" }).first().focus();
    await page.keyboard.press("Enter");
  } else await clickSidebarSession(page, "pinch-test");
  await started.promise;
  await expect(page.getByText("Starting session...")).toBeVisible();
  return release.resolve;
}

// #2115: clicking the non-focusable rendered pane must refocus the hidden input so typing reaches the pane.
test.describe("Desktop live terminal input", () => {
  test.use({ viewport: { width: 1280, height: 800 }, hasTouch: false });

  // The opened file covers the Agent terminal, so this case cannot reach the #7888 focus latch race;
  // terminalFocus.test.ts covers the latch.
  test("late session startup leaves typed text in the file editor, not in the terminal", async ({ page }) => {
    const handle = await mockTerminalApis(page);
    await page.route("**/api/app-state/web-ui-state", (route) =>
      route.request().method() === "GET"
        ? route.fulfill({ json: { "aoe-web-settings": JSON.stringify({ fileEditing: true }) } })
        : route.fulfill({ status: 204 }),
    );
    await page.route("**/api/sessions/pinch-test/acp/files", (route) =>
      route.fulfill({ json: { files: ["notes.txt"] } }),
    );
    await page.route("**/api/sessions/pinch-test/files?*", (route) =>
      route.fulfill({ json: { entries: [{ name: "notes.txt", kind: "file" }], truncated: false } }),
    );
    await page.route("**/api/sessions/pinch-test/file?*", (route) =>
      route.fulfill({ json: { content: "", version: "v1", is_binary: false, truncated: false } }),
    );

    const release = await openSessionWhileStarting(page);
    await openReviewPane(page, "files");
    await page.getByRole("button", { name: "notes.txt", exact: true }).click();
    await page.getByRole("button", { name: "Edit", exact: true }).click();
    const editor = page.getByRole("textbox", { name: "Edit notes.txt" });
    await expect(editor).toBeFocused();
    release();
    // The file covers the main area, so the hidden terminal attaches without a size to report.
    await expect(page.locator("[data-live-content]").first()).toContainText("$ ready");

    await page.keyboard.type("keep this edit");
    await expect.soft(editor).toHaveValue("keep this edit");
    await expect.soft(editor).toBeFocused();

    // Explicit Terminal still works. Send a marker on the agent socket to bound the no-input assertion.
    const agent = page.locator('[data-term="agent"]');
    const paired = page.locator('[data-term="paired"]');
    await page.keyboard.press("ControlOrMeta+Backquote");
    await expect(paired.getByRole("textbox", { name: "Live terminal input" })).toBeFocused();
    await page.keyboard.press("ControlOrMeta+Backquote");
    await expect(agent.getByRole("textbox", { name: "Live terminal input" })).toBeFocused();
    await page.keyboard.type("!");
    await expect.poll(() => Buffer.concat(handle.liveInput).toString()).toMatch(/!$/);
    expect(Buffer.concat(handle.liveInput).toString()).toBe("!");
  });

  test("late session startup focuses the terminal if focus hasn't moved", async ({ page }) => {
    const handle = await mockTerminalApis(page);
    const release = await openSessionWhileStarting(page);
    release();
    await handle.waitForLiveReady();

    const input = page.getByRole("textbox", { name: "Live terminal input" });
    await expect(input).toBeFocused();
    await page.keyboard.type("ready");
    await expect.poll(() => Buffer.concat(handle.liveInput).toString()).toBe("ready");
  });

  test("a paired terminal that is still starting leaves the focus where the user moved it", async ({ page }) => {
    const handle = await mockTerminalApis(page);
    const release = Promise.withResolvers<void>();
    await page.route("**/api/sessions/pinch-test/terminal?*", async (route) => {
      await release.promise;
      await route.fulfill({ body: "" });
    });
    await page.goto("/session/pinch-test");
    await handle.waitForLiveReady();
    await page.keyboard.press("ControlOrMeta+Backquote");
    await expect(page.getByText("Starting session...")).toBeVisible();
    const elsewhere = page.getByTestId("pane-menu-toggle");
    await elsewhere.focus();
    release.resolve();
    // The first output comes after the terminal had its chance to take the focus.
    await expect(page.locator('[data-term="paired"]')).toContainText("ready");
    await expect(elsewhere).toBeFocused();
  });

  test("a click focuses the input and marks the pane; keys reach the PTY at the desktop font size", async ({
    page,
  }) => {
    const handle = await mockTerminalApis(page);
    await page.goto("/");
    await clickSidebarSession(page, "pinch-test");
    const pane = page.locator('[data-term="agent"]').first();
    await pane.waitFor({ state: "visible", timeout: 10_000 });
    // A fine pointer uses desktopFontSize (14px), not mobileFontSize.
    const content = page.locator("[data-live-content]").first();
    await expect
      .poll(() => content.evaluate((el) => getComputedStyle(el.closest("[data-live-terminal] > div")!).fontSize))
      .toBe("14px");

    await page.locator("[data-live-terminal]").first().click();
    const input = page.locator('textarea[aria-label="Live terminal input"]').first();
    await expect(input).toBeFocused();
    // The focused pane gets the terminal-active ring, like the TUI's active border.
    await expect(pane).toHaveAttribute("data-pane-focused", "true");

    const sent = (from: number) => handle.liveMessages.slice(from).map((m) => m.toString("utf8"));
    let before = handle.liveInput.length;
    await page.keyboard.type("ls");
    await expect.poll(() => Buffer.concat(handle.liveInput.slice(before)).toString()).toBe("ls");

    // Shift+Tab is backtab (CSI Z), which Claude Code's mode cycle reads, not a plain Tab.
    before = handle.liveMessages.length;
    await page.keyboard.press("Shift+Tab");
    await expect.poll(() => sent(before)).toContainEqual("\x1b[Z");
    expect(sent(before)).not.toContainEqual("\t");

    // Codex's Alt+V image paste: ESC + v, like a native terminal.
    before = handle.liveMessages.length;
    await page.keyboard.press("Alt+KeyV");
    await expect.poll(() => sent(before)).toContainEqual("\x1bv");

    await input.blur();
    await expect(pane).not.toHaveAttribute("data-pane-focused", "true");
  });

  test("Ctrl+Shift+C copies the selection without ^C, and Ctrl+V pastes through tmux without ^V", async ({ page }) => {
    // #2384: Ctrl+Shift+C copies the DOM selection; the focused hidden input would copy nothing, and Ctrl+C stays SIGINT.
    const handle = await mockTerminalApis(page);
    await page.context().grantPermissions(["clipboard-read", "clipboard-write"]);
    await page.goto("/");
    await clickSidebarSession(page, "pinch-test");
    await page.locator("[data-live-content]").first().waitFor({ state: "visible", timeout: 10_000 });

    // A second, wider frame arrives after mount; select only once content stops changing.
    let prevContent = "";
    await expect
      .poll(
        async () => {
          const cur = await page.evaluate(() => document.querySelector("[data-live-content]")?.textContent ?? "");
          const stable = cur !== "" && cur === prevContent;
          prevContent = cur;
          return stable;
        },
        { timeout: 10_000, intervals: [200] },
      )
      .toBe(true);

    await page.locator("[data-live-terminal]").first().click();
    const selected = await page.evaluate(() => {
      const content = document.querySelector("[data-live-content]")!;
      const row = Array.from(content.querySelectorAll("div")).find((d) => (d.textContent ?? "").trim().length > 0);
      if (!row) throw new Error("no non-empty terminal row to select");
      const range = document.createRange();
      range.selectNodeContents(row);
      const sel = window.getSelection()!;
      sel.removeAllRanges();
      sel.addRange(range);
      return sel.toString();
    });
    expect(selected.trim().length).toBeGreaterThan(0);
    await expect(page.locator('textarea[aria-label="Live terminal input"]').first()).toBeFocused();

    const before = handle.liveMessages.length;
    await page.keyboard.press("Control+Shift+C");

    await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe(selected);
    const sentSigint = handle.liveMessages.slice(before).some((m) => m.toString("utf8") === "\x03");
    expect(sentSigint).toBe(false);

    // #2384: Ctrl+V falls through to the native paste event instead of sending ^V.
    await page.evaluate(() => navigator.clipboard.writeText("pasted text"));
    await page.evaluate(() => window.getSelection()?.removeAllRanges());
    await page.locator("[data-live-terminal]").first().click();
    await expect(page.locator('textarea[aria-label="Live terminal input"]').first()).toBeFocused();
    const beforePaste = handle.liveMessages.length;
    await page.keyboard.press("Control+v");
    await expect
      .poll(() => handle.liveMessages.slice(beforePaste).map((m) => m.toString("utf8")))
      .toContainEqual(JSON.stringify({ type: "paste", text: "pasted text", submit: false }));
    expect(handle.liveMessages.slice(beforePaste).some((m) => m.toString("utf8") === "\x16")).toBe(false);
  });

  test("a retained terminal cannot write the clipboard behind unlisted create progress", async ({ page }) => {
    await page.addInitScript(() => {
      localStorage.setItem("aoe-web-settings", JSON.stringify({ persistentTerminals: true }));
      let text = "";
      Object.defineProperty(navigator, "clipboard", {
        value: {
          readText: async () => text,
          writeText: async (value: string) => {
            text = value;
          },
        },
        configurable: true,
      });
    });
    const handle = await mockTerminalApis(page);
    const held = Promise.withResolvers<void>();
    await page.route("**/api/sessions/create-progress/**", (r) =>
      r.fulfill({ json: { stage: "running_hooks", hook: "npm install", session_id: "slow-session" } }),
    );
    await mockWizardApis(page, {
      sessions: [sessionStub({ id: "pinch-test", title: "seed", status: "Running", view: "terminal" })],
      onCreate: async (_body, route) => {
        await held.promise;
        await route.fulfill({ json: sessionStub({ id: "slow-session", title: "slow-one" }) });
        return true;
      },
    });
    await page.goto("/");
    await clickSidebarSession(page, "seed");
    await handle.waitForLiveReady();
    const clipboard = () => page.evaluate(() => navigator.clipboard.readText());
    handle.pushLiveClipboard("active");
    await expect.poll(clipboard).toBe("active");
    await openWizard(page);
    await selectProject(page, "/tmp/example");
    await launch(page);
    await expect(page.getByTestId("creating-session")).toBeVisible();
    handle.pushLiveClipboard("hidden");
    // A later frame on the same socket bounds the assertion; the retained view consumed both.
    await handle.pushLiveFrame({ content: "output behind progress", rows: 24, history: 0 });
    expect(await clipboard()).toBe("active");
    await clickSidebarSession(page, "seed");
    await expect(page.locator("[data-live-terminal]").first()).toBeVisible();
    handle.pushLiveClipboard("active again");
    await expect.poll(clipboard).toBe("active again");
    held.resolve();
  });

  test("hiding a retained terminal cancels its pending clipboard gesture", async ({ page }) => {
    await page.addInitScript(() => {
      localStorage.setItem("aoe-web-settings", JSON.stringify({ persistentTerminals: true }));
      Object.defineProperty(navigator, "clipboard", {
        value: {
          write: async ([item]: ClipboardItem[]) => {
            document.documentElement.dataset.clipboardArm = "armed";
            try {
              await item!.getType("text/plain");
              document.documentElement.dataset.clipboardArm = "resolved";
            } catch {
              document.documentElement.dataset.clipboardArm = "cancelled";
            }
          },
        },
        configurable: true,
      });
    });
    const handle = await mockTerminalApis(page, { extraSessions: [{ id: "another", title: "another" }] });
    await page.clock.install();
    await page.goto("/");
    await clickSidebarSession(page, "pinch-test");
    await handle.waitForLiveReady();
    await handle.pushLiveFrame({
      content: "OpenCode selection\n",
      rows: 24,
      history: 0,
      cursor: null,
      altScreen: true,
      mouse: true,
      mouseSgr: true,
    });
    const scroller = page.locator("[data-live-terminal] > div").first();
    await expect.poll(() => scroller.getAttribute("class")).toContain("overflow-hidden");
    // Prevent the arm's one-second timeout from being mistaken for deactivation cleanup.
    await page.clock.pauseAt(await page.evaluate(() => Date.now() + 1_000));
    const box = (await scroller.boundingBox())!;
    await page.mouse.click(box.x + 20, box.y + 20);
    const html = page.locator("html");
    await expect(html).toHaveAttribute("data-clipboard-arm", "armed");
    await clickSidebarSession(page, "another");
    await expect(html).toHaveAttribute("data-clipboard-arm", "cancelled");
  });

  test("an agent OSC 52 copy reaches the browser clipboard after mouse release", async ({ page }) => {
    const handle = await mockTerminalApis(page);
    await page.context().grantPermissions(["clipboard-read", "clipboard-write"]);
    await page.goto("/");
    await clickSidebarSession(page, "pinch-test");
    const scroller = page.locator("[data-live-terminal] > div").first();
    await scroller.waitFor({ state: "visible", timeout: 10_000 });
    await handle.pushLiveFrame({
      content: "OpenCode selection\n",
      rows: 24,
      history: 0,
      cursor: null,
      altScreen: true,
      mouse: true,
      mouseSgr: true,
    });
    await expect.poll(() => scroller.getAttribute("class")).toContain("overflow-hidden");

    const box = await scroller.boundingBox();
    if (!box) throw new Error("terminal has no bounding box");
    await page.mouse.move(box.x + 20, box.y + 20);
    await page.mouse.down();
    await page.mouse.move(box.x + 100, box.y + 20);
    await page.mouse.up();
    handle.pushLiveClipboard("copied through live-ws");

    await expect.poll(() => page.evaluate(() => navigator.clipboard.readText())).toBe("copied through live-ws");
  });
});

for (const interaction of ["none", "move", "activate", "click"] as const) {
  test(`narrow sidebar selection while the terminal starts (interaction: ${interaction})`, async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    expect(await page.evaluate(() => matchMedia("(pointer: fine)").matches)).toBe(true);
    const handle = await mockTerminalApis(page);
    const release = await openSessionWhileStarting(page, { narrow: true, keyboard: interaction === "none" });
    const drawer = page.getByRole("navigation", { name: "Sessions sidebar" });
    await expect(drawer).toBeHidden();
    const toggle = page.getByRole("button", { name: "Show sessions" });
    await expect(toggle).toBeFocused();
    const elsewhere = page.getByRole("button", { name: "pinch-test actions" });
    if (interaction === "move") await elsewhere.focus();
    if (interaction === "activate" || interaction === "click") {
      // Activating the already-focused fallback has no focusin, but is a new user intent.
      if (interaction === "activate") await page.keyboard.press("Enter");
      else await toggle.click();
      await expect(drawer).toBeVisible();
    }
    release();
    await handle.waitForLiveReady();
    if (interaction === "move") {
      await expect(elsewhere).toBeFocused();
    } else if (interaction === "activate" || interaction === "click") {
      await expect(toggle).toBeFocused();
    } else {
      await expect(page.getByRole("textbox", { name: "Live terminal input" })).toBeFocused();
      await page.keyboard.type("ready");
      await expect.poll(() => Buffer.concat(handle.liveInput).toString()).toBe("ready");
    }
  });
}

test("failed terminal startup after narrow sidebar selection retains visible focus", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  expect(await page.evaluate(() => matchMedia("(pointer: fine)").matches)).toBe(true);
  const handle = await mockTerminalApis(page);
  const release = await openSessionWhileStarting(page, { narrow: true, fail: true });
  await expect(page.getByRole("navigation", { name: "Sessions sidebar" })).toBeHidden();
  release();
  await expect(page.getByText("Terminal start failed")).toBeVisible();
  const toggle = page.getByRole("button", { name: "Show sessions" });
  await expect(toggle).toBeFocused();
  // Retry without moving focus, so a stale selection request would reclaim it.
  await page.getByRole("button", { name: "Retry" }).evaluate((button: HTMLButtonElement) => button.click());
  await handle.waitForLiveReady();
  await expect(toggle).toBeFocused();
});
