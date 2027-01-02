// Sidebar row and group context menus: viewport clamping, multi-select bulk
// actions, the switch-view confirm gate, and the Android long-press guard.

import type { Locator, Page, WebSocketRoute } from "@playwright/test";
import { test, expect, publishedRequests } from "./helpers/mockedTest";
import {
  diffFileResponse,
  diffFilesResponse,
  openDiffFile,
  openDiffSession,
  setupDiffSession,
} from "./helpers/diffMocks";
import { iPhone13 } from "./helpers/viewports";
import { installSidebarMocks, threeSessionsInOneRepo, type MockSessionInput } from "./helpers/sidebarMocks";
import { dragStatus, openMobileSidebar } from "./helpers/sidebar";

const ROW = "[data-testid='sidebar-session-row']";
const MENU = "[data-testid='sidebar-context-menu']";
const GROUP_MENU = "[data-testid='sidebar-group-context-menu']";

const rows = (page: Page) => page.locator(ROW);
const selectedRows = (page: Page) => page.locator(`${ROW}[data-selected]`);
const menu = (page: Page) => page.locator(MENU);

/** Three sessions, one per repo, so each gets its own group header. */
const THREE: MockSessionInput[] = ["Mongols", "Goths", "Persians"].map((title, i) => ({
  id: `s-${i + 1}`,
  title,
  project_path: `/tmp/repo-${"abc"[i]}`,
  branch: null,
}));

/** Repository headers in the order the sessions are given, rather than newest first. */
async function openSidebar(page: Page, sessions: MockSessionInput[]) {
  await installSidebarMocks(page, {
    sessions,
    repositoryOrder: [...new Set(sessions.map((s) => s.project_path))],
  });
  await page.goto("/");
  await expect(page.locator("header")).toBeVisible();
}

// #1601: menus opened near the bottom or right edge must clamp inside the
// viewport so every item stays reachable.
test.describe("Sidebar context-menu viewport clamp (#1601)", () => {
  async function expectClamped(page: Page, selector: string) {
    // Web fonts and icons can grow the menu after first paint and the component
    // reclamps via ResizeObserver, so let fonts settle before sampling.
    await page.evaluate(() => document.fonts?.ready);
    const viewport = page.viewportSize()!;
    await expect
      .poll(
        async () => {
          const box = await page.locator(selector).boundingBox();
          if (!box) return null;
          return (
            box.x >= 0 && box.y >= 0 && box.x + box.width <= viewport.width && box.y + box.height <= viewport.height
          );
        },
        { timeout: 5_000 },
      )
      .toBe(true);
  }

  // #2870: the cap must use the dynamic viewport height. `100vh` overshoots the
  // visible viewport on iOS Safari, so a menu taller than the visible area never
  // exceeds its own max-height and `overflow-y-auto` never engages, leaving
  // Delete behind the toolbar with no way to scroll to it.
  async function expectDvhCap(target: Locator) {
    expect(await target.evaluate((el) => el.style.maxHeight)).toContain("dvh");
    await expect(target).toHaveClass(/overflow-y-auto/);
  }

  test("right-click on the bottom session row and repo group header keeps each menu inside the viewport", async ({
    page,
  }) => {
    await installSidebarMocks(page, { sessions: THREE });
    await page.setViewportSize({ width: 900, height: 360 });
    await page.goto("/");
    await expect(page.locator("header")).toBeVisible();

    for (const [anchor, selector] of [
      [ROW, MENU],
      ["[data-testid='sidebar-group-header']", GROUP_MENU],
    ] as const) {
      const anchors = page.locator(anchor);
      await expect(anchors).toHaveCount(3);
      await anchors.last().scrollIntoViewIfNeeded();
      await anchors.last().click({ button: "right" });

      const target = page.locator(selector);
      await expect(target).toBeVisible();
      await expectClamped(page, selector);
      await expectDvhCap(target);
      await page.mouse.click(5, 5);
      await expect(target).toBeHidden();
    }
  });
});

// #1724, #2312: Cmd/Ctrl+click toggles a row into the selection without
// navigating, Shift+click extends the range, and bulk triage runs from the
// right-click menu (the BulkActionBar popup was removed in #2312).
test.describe("Sidebar multi-select (#1724, #2312)", () => {
  test("right-click a selected row bulk-archives the whole selection", async ({ page }) => {
    await openSidebar(page, THREE);
    const archived: Array<{ id: string; body: unknown }> = [];
    await page.route("**/api/sessions/*/archive", (r) => {
      const id =
        r
          .request()
          .url()
          .match(/\/api\/sessions\/([^/]+)\/archive$/)?.[1] ?? "?";
      archived.push({ id, body: r.request().postDataJSON() });
      return r.fulfill({ json: { id, archived_at: "now" } });
    });
    await expect(rows(page)).toHaveCount(3);

    // Anchor with Cmd+click (which does not navigate), then Shift+click the last.
    await rows(page)
      .nth(0)
      .click({ modifiers: ["ControlOrMeta"] });
    await rows(page)
      .nth(2)
      .click({ modifiers: ["Shift"] });
    await expect(selectedRows(page)).toHaveCount(3);

    await rows(page).nth(1).click({ button: "right" });
    await expect(menu(page)).toContainText("3 selected");
    const archiveItem = menu(page).locator("[data-testid='sidebar-context-menu-bulk-archive']");
    await expect(archiveItem).toContainText("Archive 3");
    await archiveItem.click();

    await expect.poll(() => archived.length).toBe(3);
    expect(archived.map((a) => a.id).sort()).toEqual(["s-1", "s-2", "s-3"]);
    for (const a of archived) expect(a.body).toEqual({ archived: true, kill_pane: true });
    await expect(selectedRows(page)).toHaveCount(0);
  });
});

// #2252: the Switch view item opens a capability-aware confirm dialog, then
// POSTs acp enable/disable. The backend round-trip is covered by Rust and live
// specs; this pins the menu presence, the confirm gate, and each request.
test.describe("Sidebar Switch view (#2252)", () => {
  const session = (id: string, title: string, view: "structured" | "terminal", acpCapable: boolean) => ({
    id,
    title,
    project_path: "/tmp/repo",
    group: "/tmp/repo",
    branch: null,
    fields: {
      acp_agent: "fake-agent",
      view,
      acp_capable: acpCapable,
      // Server-computed context-preservation gate: the mock reports `keeps_context: true`.
      keeps_context: true,
      smart_rename: "inactive",
      default_name: false,
    },
  });

  async function openSwitchMenu(page: Page, title: string) {
    await page.goto("/");
    await rows(page).filter({ hasText: title }).first().click({ button: "right" });
    await expect(menu(page)).toBeVisible();
    await page.locator("[data-testid='sidebar-context-menu-switch-view']").click();
  }

  test("switches each way after confirm; a non-acp-capable session has no item", async ({ page }) => {
    await installSidebarMocks(page, {
      sessions: [
        session("sess-1", "Switch sess-1", "structured", true),
        session("sess-2", "Switch sess-2", "terminal", true),
        session("sess-3", "Plain terminal", "terminal", false),
      ],
    });
    // The runtime conversion flow only runs where the requested surface is not served.
    await page.route("**/api/sessions/sess-1/surfaces", (r) =>
      r.fulfill({
        json: {
          runtime: "worker",
          terminal: null,
          structured: { transcript: "worker", prompt: "worker", plan: "worker", approvals: "control", keys: false },
        },
      }),
    );
    await page.route("**/api/sessions/sess-2/surfaces", (r) =>
      r.fulfill({
        json: {
          runtime: "pane",
          terminal: { keys: true, live_send: "single", attachment: "many" },
          structured: { transcript: "none", prompt: "none", plan: "none", approvals: "none", keys: false },
        },
      }),
    );
    // A plain terminal has no transcript feed, so the default mock must not offer cards for it.
    await page.route("**/api/sessions/sess-3/surfaces", (r) =>
      r.fulfill({
        json: {
          runtime: "pane",
          terminal: { keys: true, live_send: "single", attachment: "many" },
          structured: { transcript: "none", prompt: "none", plan: "none", approvals: "none", keys: false },
        },
      }),
    );
    const posted: string[] = [];
    await page.route("**/api/sessions/*/acp/*", (r) => {
      const m = r
        .request()
        .url()
        .match(/\/api\/sessions\/([^/]+)\/acp\/(enable|disable)$/);
      if (!m || r.request().method() !== "POST") return r.fulfill({ status: 400 });
      posted.push(`${m[1]}/${m[2]}`);
      return r.fulfill({ json: { session_id: m[1], view: m[2] === "enable" ? "structured" : "terminal" } });
    });
    await page.route("**/api/sessions/*/acp/terminal-check", (r) =>
      r.fulfill({ json: { context: "continues", reason: null, agent: "fake-agent", container: null } }),
    );

    await openSwitchMenu(page, "Switch sess-1");
    const dialog = page.locator("[data-testid='switch-view-dialog']");
    await expect(dialog).toBeVisible();
    // The agent keeps context: the confirm copy must say so, not threaten loss.
    await expect(dialog).toContainText("continues in the terminal");
    await page.locator("[data-testid='switch-view-confirm']").click();
    await expect.poll(() => posted).toEqual(["sess-1/disable"]);
    await expect(page.getByText("Switched to terminal")).toBeVisible();

    await rows(page).filter({ hasText: "Switch sess-2" }).first().click({ button: "right" });
    await page.locator("[data-testid='sidebar-context-menu-switch-view']").click();
    await page.locator("[data-testid='switch-view-confirm']").click();
    await expect.poll(() => posted).toEqual(["sess-1/disable", "sess-2/enable"]);

    await rows(page).filter({ hasText: "Plain terminal" }).first().click({ button: "right" });
    await expect(menu(page)).toBeVisible();
    await expect(page.locator("[data-testid='sidebar-context-menu-switch-view']")).toHaveCount(0);
  });

  test("keeps the sandbox switch open during image build and requires explicit Fresh after refusal", async ({
    page,
  }, testInfo) => {
    await page.addInitScript(() => {
      const schedule = window.setTimeout.bind(window);
      window.setTimeout = ((fn: TimerHandler, delay?: number, ...args: unknown[]) =>
        schedule(fn, delay === 300_000 ? 50 : delay, ...args)) as typeof window.setTimeout;
    });
    const worker = session("sess-sandbox", "Sandbox worker", "structured", true);
    const fields = { ...worker.fields, is_sandboxed: true, sandbox_image_building: false };
    await installSidebarMocks(page, { sessions: [{ ...worker, fields }] });
    const statusStream = Promise.withResolvers<WebSocketRoute>();
    await page.routeWebSocket("**/api/sessions/status/ws", statusStream.resolve);
    await page.route("**/api/sessions/sess-sandbox/surfaces", (route) =>
      route.fulfill({
        json: {
          runtime: "worker",
          terminal: null,
          structured: { transcript: "worker", prompt: "worker", plan: "worker", approvals: "control", keys: false },
        },
      }),
    );
    const expected = { context: "continues", reason: "earlier_conversation" };
    await page.route("**/api/sessions/sess-sandbox/acp/terminal-check", (route) =>
      route.fulfill({ json: { ...expected, agent: "fake-agent", container: "stopped" } }),
    );
    const disable = "/api/sessions/sess-sandbox/acp/disable";
    const started = Promise.withResolvers<void>();
    const release = Promise.withResolvers<void>();
    const posted: unknown[] = [];
    let key: string | undefined;
    const lookup = Promise.withResolvers<string>();
    const refusal = "The previous terminal resume probe failed. Choose Fresh explicitly.";
    await page.route("**/api/preparations/*", async (route) => {
      const { pathname } = new URL(route.request().url());
      await route.fulfill({ json: { operation: disable, revision: 1, epoch: "mock-runtime", profile: "default" } });
      lookup.resolve(pathname);
    });
    await page.route(`**${disable}`, async (route) => {
      if (route.request().method() !== "POST") return route.fallback();
      posted.push(route.request().postDataJSON());
      if (posted.length > 1) return route.fulfill({ json: { session_id: worker.id, view: "terminal" } });
      key = route.request().headers()["aoe-preparation-key"];
      started.resolve();
      await release.promise;
      return route.fulfill({
        status: 409,
        headers: {
          "AoE-Error-Code": "managed_resume_refused",
          "AoE-Managed-Resume-Cause": "previous_probe_failed_in_sandbox_transcript",
        },
        body: refusal,
      });
    });

    await openSwitchMenu(page, worker.title);
    const dialog = page.getByRole("dialog", { name: "Switch to terminal" });
    try {
      await dialog.getByTestId("switch-view-confirm").click();
      await started.promise;
      expect(posted).toEqual([{ conversation: "continue", expected }]);
      fields.sandbox_image_building = true;
      (await statusStream.promise).send(JSON.stringify({ kind: "resync" }));
      await expect(dialog.getByRole("status")).toHaveText("Building sandbox image...");
      expect(key).toBeTruthy();
      expect(await lookup.promise).toBe(`/api/preparations/${encodeURIComponent(key!)}`);
      await expect(dialog).toBeVisible();
      await dialog.screenshot({ path: testInfo.outputPath("switch-view-tracked.png"), animations: "disabled" });
    } finally {
      release.resolve();
    }

    await expect(dialog.getByRole("alert")).toHaveText(refusal);
    await expect(dialog.getByRole("button", { name: "Cancel", exact: true })).toBeFocused();
    // Enter on a non-button target exercises the dialog shortcut, not Cancel's native activation.
    await dialog.dispatchEvent("keydown", { key: "Enter" });
    expect(await publishedRequests(page, disable, "POST")).toHaveLength(1);
    await dialog.getByRole("button", { name: "Fresh", exact: true }).click();
    await expect(dialog).toBeHidden();
    expect(posted).toEqual([
      { conversation: "continue", expected },
      { conversation: "fresh", expected, preserve_native_history: true },
    ]);
  });

  for (const status of [502, 503, 504]) {
    test(`Structured-to-Terminal refreshes before reporting an uncertain outcome (HTTP ${status})`, async ({
      page,
    }) => {
      await page.addInitScript(() => {
        const schedule = window.setTimeout.bind(window);
        // A normal list poll must not stand in for the switch's readback.
        window.setTimeout = ((fn: TimerHandler, delay?: number, ...args: unknown[]) =>
          schedule(fn, delay === 3_000 ? 60_000 : delay, ...args)) as typeof window.setTimeout;
      });
      const worker = session("sess-gateway", "Worker before gateway error", "structured", true);
      const fields = { ...worker.fields, title: worker.title };
      await installSidebarMocks(page, { sessions: [{ ...worker, fields }] });
      const path = `/api/sessions/${worker.id}`;
      await page.route(`**${path}/surfaces`, (route) =>
        route.fulfill({
          json: {
            runtime: "worker",
            terminal: null,
            structured: { transcript: "worker", prompt: "worker", plan: "worker", approvals: "control", keys: false },
          },
        }),
      );
      const expected = { context: "continues", reason: "earlier_conversation" };
      await page.route(`**${path}/acp/terminal-check`, (route) =>
        route.fulfill({ json: { ...expected, agent: "fake-agent", container: null } }),
      );
      const disable = `${path}/acp/disable`;
      const posted: unknown[] = [];
      await page.route(`**${disable}`, (route) => {
        if (route.request().method() !== "POST") return route.fallback();
        posted.push(route.request().postDataJSON());
        return route.fulfill({ status, contentType: "text/html", body: `<h1>HTTP ${status}</h1>` });
      });
      const releaseRead = Promise.withResolvers<void>();
      let readStarted = false;
      await page.route("**/api/sessions?state=untrashed", async (route) => {
        if (posted.length && route.request().method() === "GET") {
          readStarted = true;
          await releaseRead.promise;
        }
        await route.fallback();
      });

      await openSwitchMenu(page, worker.title);
      const dialog = page.getByRole("dialog", { name: "Switch to terminal" });
      const confirm = dialog.getByTestId("switch-view-confirm");
      const alert = dialog.getByRole("alert");
      const fresh = dialog.getByRole("button", { name: "Fresh", exact: true });
      await expect(confirm).toBeEnabled();
      // Capture the sidebar when the warning first renders, not after a later update catches up.
      const warning = await dialog.evaluateHandle((element, rowSelector) => {
        const snapshot = { rowText: null as string | null };
        const observer = new MutationObserver(() => {
          if (!element.querySelector('[role="alert"]')) return;
          snapshot.rowText = document.querySelector(rowSelector)?.textContent ?? null;
          observer.disconnect();
        });
        observer.observe(element, { childList: true, subtree: true });
        return snapshot;
      }, ROW);
      try {
        await confirm.click();
        await expect(dialog.getByRole("status")).toHaveText("Refreshing Session...");
        await expect.poll(() => readStarted, { message: "canonical Session GET started" }).toBe(true);
        await expect(alert).toHaveCount(0);
        await expect(rows(page).first()).toContainText(worker.title);
        await expect(confirm).toBeDisabled();
        await expect(fresh).toHaveCount(0);
        // Target the default dialog shortcut, not a focused button's native activation.
        await dialog.dispatchEvent("keydown", { key: "Enter" });
        expect(await publishedRequests(page, disable, "POST")).toHaveLength(1);

        fields.title = "Worker from canonical readback";
        releaseRead.resolve();
        await expect(alert).toHaveText(
          "The switch outcome is unknown. It may still be running. Check the refreshed Session.",
        );
        expect((await warning.jsonValue()).rowText, "sidebar when the inspect warning first renders").toContain(
          fields.title,
        );
        await expect(confirm).toBeDisabled();
        await expect(fresh).toHaveCount(0);
        await dialog.dispatchEvent("keydown", { key: "Enter" });
        expect(await publishedRequests(page, disable, "POST")).toHaveLength(1);
        expect(posted).toEqual([{ conversation: "continue", expected }]);
      } finally {
        releaseRead.resolve();
        await warning.dispose();
      }
    });
  }

  test("a failed switch to structured view keeps the terminal available", async ({ page }) => {
    await installSidebarMocks(page, {
      sessions: [session("sess-9", "Cannot enable", "terminal", true)],
    });
    await page.route("**/api/sessions/sess-9/surfaces", (r) =>
      r.fulfill({
        json: {
          runtime: "pane",
          terminal: { keys: true, live_send: "single", attachment: "many" },
          structured: { transcript: "none", prompt: "none", plan: "none", approvals: "none", keys: false },
        },
      }),
    );
    await page.route("**/api/sessions/*/acp/enable", (r) => r.fulfill({ status: 500 }));

    await openSwitchMenu(page, "Cannot enable");
    await page.locator("[data-testid='switch-view-confirm']").click();
    await expect(page.getByTestId("error-line")).toContainText("Failed to switch to structured view");
    await expect(page.locator("[data-testid='switch-view-dialog']")).toBeHidden();

    await rows(page).filter({ hasText: "Cannot enable" }).first().click({ button: "right" });
    await expect(page.locator("[data-testid='sidebar-context-menu-switch-view']")).toContainText(
      "Switch to structured view…",
    );
  });

  test("converting a worker to terminal resets a cards device default to follow the runtime", async ({ page }) => {
    await installSidebarMocks(page, {
      sessions: [session("sess-10", "Worker to terminal", "structured", true)],
    });
    await page.route("**/api/sessions/sess-10/surfaces", (r) =>
      r.fulfill({
        json: {
          runtime: "worker",
          terminal: null,
          structured: { transcript: "worker", prompt: "worker", plan: "worker", approvals: "control", keys: false },
        },
      }),
    );
    const posted: string[] = [];
    await page.route("**/api/sessions/*/acp/*", (r) => {
      posted.push(r.request().url());
      if (r.request().url().endsWith("/terminal-check")) {
        return r.fulfill({ json: { context: "continues", reason: null, agent: "claude", container: null } });
      }
      if (r.request().url().endsWith("/disable")) {
        return r.fulfill({ json: { session_id: "sess-10", view: "terminal" } });
      }
      return r.fulfill({ status: 400 });
    });
    await page.addInitScript(() => localStorage.setItem("aoe-web-surface-preference", "structured"));
    await page.goto("/");
    await rows(page).filter({ hasText: "Worker to terminal" }).first().click({ button: "right" });
    await page.locator("[data-testid='sidebar-context-menu-switch-view']").click();
    await page.locator("[data-testid='switch-view-confirm']").click();
    await expect(page.getByText("Switched to terminal")).toBeVisible();
    expect(posted.some((url) => url.endsWith("/disable"))).toBe(true);
    expect(await page.evaluate(() => localStorage.getItem("aoe-web-surface-preference"))).toBe("auto");
  });

  test("both surfaces switch only this device without changing the runtime", async ({ page }) => {
    await installSidebarMocks(page, {
      sessions: [session("sess-4", "Both surfaces", "terminal", true)],
    });
    const posted: string[] = [];
    await page.route("**/api/sessions/*/acp/*", (r) => {
      if (/\/acp\/(enable|disable|terminal-check)$/.test(r.request().url())) posted.push(r.request().url());
      return r.fulfill({ status: 500 });
    });
    await page.goto("/");
    const open = async () => {
      const row = rows(page).filter({ hasText: "Both surfaces" }).first();
      await row.click();
      await row.click({ button: "right" });
      await expect(page.locator("[data-testid='sidebar-context-menu-switch-view']")).toBeVisible();
    };

    await open();
    const item = page.locator("[data-testid='sidebar-context-menu-switch-view']");
    await expect(item).toContainText("Show structured view on this device");
    await item.click();
    await expect(page.getByText("Showing structured view on this device")).toBeVisible();
    await expect(page.getByTestId("structured-view-root")).toBeVisible();
    expect(posted).toEqual([]);
    await expect(page.locator("[data-testid='switch-view-dialog']")).toHaveCount(0);
    expect(await page.evaluate(() => localStorage.getItem("aoe-web-surface-preference"))).toBe("structured");

    await open();
    await expect(page.locator("[data-testid='sidebar-context-menu-switch-view']")).toContainText(
      "Show terminal on this device",
    );
    await page.locator("[data-testid='sidebar-context-menu-switch-view']").click();
    await expect(page.getByText("Showing terminal on this device")).toBeVisible();
    await expect(page.getByTestId("structured-view-root")).toHaveCount(0);
    await expect(page.locator('textarea[aria-label="Live terminal input"]')).toBeVisible();
    expect(posted).toEqual([]);
    expect(await page.evaluate(() => localStorage.getItem("aoe-web-surface-preference"))).toBe("auto");
  });

  test("a pane fed by a plugin outside the ACP registry switches this device only", async ({ page }) => {
    await installSidebarMocks(page, {
      sessions: [session("sess-6", "Plugin cards", "terminal", false)],
    });
    // A plugin transcript provider serves cards without ACP, so the row is not acp_capable.
    await page.route("**/api/sessions/sess-6/surfaces", (r) =>
      r.fulfill({
        json: {
          runtime: "pane",
          terminal: { keys: true, live_send: "single", attachment: "many" },
          structured: { transcript: "plugin", prompt: "none", plan: "none", approvals: "none", keys: false },
        },
      }),
    );
    const posted: string[] = [];
    await page.route("**/api/sessions/*/acp/*", (r) => {
      posted.push(r.request().url());
      return r.fulfill({ status: 500 });
    });
    await page.goto("/");
    const row = rows(page).filter({ hasText: "Plugin cards" }).first();
    await row.click();
    await row.click({ button: "right" });
    const item = page.locator("[data-testid='sidebar-context-menu-switch-view']");
    await expect(item).toContainText("Show structured view on this device");
    await item.click();
    await expect(page.getByText("Showing structured view on this device")).toBeVisible();
    expect(posted).toEqual([]);
    expect(await page.evaluate(() => localStorage.getItem("aoe-web-surface-preference"))).toBe("structured");
  });
});

// #3460: Android fires a native contextmenu after the long-press timer has
// already opened the menu, and that must not dismiss it. Chromium emits none on
// a touch hold, so a CDP hold arms the timer and the event is synthesized at
// both plausible targets: the menu under the finger, and the row.
test.describe("Long-press menu (mobile)", () => {
  test.use(iPhone13);

  const LONG_PRESS_MS = 500;

  test("a native contextmenu after the long-press does not dismiss the row menu", async ({ page }) => {
    await installSidebarMocks(page, { sessions: threeSessionsInOneRepo() });
    await page.goto("/");
    await openMobileSidebar(page);

    const row = rows(page).first();
    await expect(row).toBeVisible();
    const box = (await row.boundingBox())!;
    const [x, y] = [box.x + box.width / 2, box.y + box.height / 2];

    const cdp = await page.context().newCDPSession(page);
    await cdp.send("Input.dispatchTouchEvent", {
      type: "touchStart",
      touchPoints: [{ x, y, id: 1 }],
    });
    // The guard window starts at open; expect's backoff alone can spend most of it.
    await page.waitForFunction((sel) => document.querySelector(sel) !== null, MENU, { polling: "raf" });
    await expect(menu(page)).toBeVisible();

    // The sheet's backdrop sits under the finger, so the trailing native
    // contextmenu lands outside the menu and only the time guard keeps it open.
    const topmostIsRow = await page.evaluate(
      ({ px, py }) => !!document.elementFromPoint(px, py)?.closest("[data-testid='sidebar-session-row']"),
      { px: x, py: y },
    );
    expect(topmostIsRow).toBe(false);

    await page.evaluate(
      ({ px, py }) =>
        document.elementFromPoint(px, py)?.dispatchEvent(
          new MouseEvent("contextmenu", {
            bubbles: true,
            cancelable: true,
            composed: true,
            button: 2,
            clientX: px,
            clientY: py,
          }),
        ),
      { px: x, py: y },
    );
    await expect(menu(page)).toBeVisible();

    await row.evaluate(
      (el, { px, py }) =>
        el.dispatchEvent(
          new MouseEvent("contextmenu", {
            bubbles: true,
            cancelable: true,
            composed: true,
            button: 2,
            clientX: px,
            clientY: py,
          }),
        ),
      { px: x, py: y },
    );
    await expect(menu(page)).toBeVisible();

    await cdp.send("Input.dispatchTouchEvent", {
      type: "touchEnd",
      touchPoints: [],
    });

    // The guard is a time window: later, a tap on the backdrop above the sheet dismisses.
    await page.waitForTimeout(LONG_PRESS_MS + 100);
    const top = (await menu(page).boundingBox())!.y;
    expect(top).toBeGreaterThan(24);
    const outside = { x: Math.round(box.x + box.width / 2), y: Math.round(top / 2) };
    const urlBefore = page.url();
    await page.touchscreen.tap(outside.x, outside.y);
    await expect(menu(page)).toBeHidden();
    // Dismissed by the document listener, not by navigating.
    expect(page.url()).toBe(urlBefore);
  });
});

test("Escape closes the command palette in front of a group menu first", async ({ page }) => {
  await openSidebar(page, THREE);
  await expect(page.locator("html[data-shortcuts-ready='true']")).toHaveCount(1);
  await page.locator("[data-testid='sidebar-group-header']").first().click({ button: "right" });
  const groupMenu = page.locator(GROUP_MENU);
  await expect(groupMenu).toBeVisible();

  await page.keyboard.press("ControlOrMeta+k");
  const palette = page.getByRole("dialog", { name: "Command palette" });
  await expect(palette.getByRole("combobox")).toBeFocused();

  await page.keyboard.press("Escape");
  await expect(palette).toBeHidden();
  await expect(groupMenu).toBeVisible();

  await page.keyboard.press("Escape");
  await expect(groupMenu).toBeHidden();
});

test("Escape closes Help in front of a group menu first", async ({ page }) => {
  await openSidebar(page, THREE);
  await expect(page.locator("html[data-shortcuts-ready='true']")).toHaveCount(1);
  await page.locator("[data-testid='sidebar-group-header']").first().click({ button: "right" });
  const groupMenu = page.locator(GROUP_MENU);
  await expect(groupMenu).toBeVisible();

  await page.keyboard.press("?");
  const help = page.getByRole("dialog", { name: "Help" });
  await expect(help).toBeVisible();

  await page.keyboard.press("Escape");
  await expect(help).toBeHidden();
  await expect(groupMenu).toBeVisible();

  await page.keyboard.press("Escape");
  await expect(groupMenu).toBeHidden();
});

test("a held Escape closes the command palette and leaves the group menu", async ({ page }) => {
  await openSidebar(page, THREE);
  await expect(page.locator("html[data-shortcuts-ready='true']")).toHaveCount(1);
  await page.locator("[data-testid='sidebar-group-header']").first().click({ button: "right" });
  const groupMenu = page.locator(GROUP_MENU);
  await page.keyboard.press("ControlOrMeta+k");
  const palette = page.getByRole("dialog", { name: "Command palette" });
  await expect(palette.getByRole("combobox")).toBeFocused();

  await page.keyboard.down("Escape");
  await expect(palette).toBeHidden();
  // A second keydown without a keyup is a repeat.
  await page.keyboard.down("Escape");
  await page.keyboard.up("Escape");
  await expect(groupMenu).toBeVisible();

  await page.keyboard.press("Escape");
  await expect(groupMenu).toBeHidden();
});

test("Escape closes a group menu before clearing the focused sidebar filter", async ({ page }) => {
  await openSidebar(page, THREE);
  await page.getByTestId("sidebar-view-toggle").click();
  await page.getByTestId("sidebar-filter-toggle").click();
  const filter = page.getByTestId("sidebar-filter-input");
  await filter.fill("repo");
  await page.locator("[data-testid='sidebar-group-header']").first().click({ button: "right" });
  const groupMenu = page.locator(GROUP_MENU);
  await expect(groupMenu).toBeVisible();
  await filter.focus();

  await page.keyboard.press("Escape");
  await expect(groupMenu).toBeHidden();
  await expect(filter).toHaveValue("repo");
});

test("Escape closes a group menu without scrolling the sidebar back to its header", async ({ page }) => {
  await page.setViewportSize({ width: 900, height: 420 });
  const many = Array.from({ length: 12 }, (_, i) => ({
    id: `s-${i + 1}`,
    title: `Session ${i + 1}`,
    project_path: `/tmp/repo-${i + 1}`,
    branch: null,
  }));
  await openSidebar(page, many);
  const header = page.locator("[data-testid='sidebar-group-header']").first();
  const scrollTop = () =>
    header.evaluate((el) => {
      let list = el.parentElement;
      while (list && getComputedStyle(list).overflowY !== "auto") list = list.parentElement;
      return list!.scrollTop;
    });
  const groupMenu = page.locator(GROUP_MENU);
  const row = rows(page).last();

  for (const focusRow of [true, false]) {
    await header.scrollIntoViewIfNeeded();
    await header.click({ button: "right" });
    await expect(groupMenu).toBeVisible();
    // Focus on the row scrolls the header out of view; without it, focus is on the page body.
    await row.focus();
    if (!focusRow) await row.evaluate((el: HTMLElement) => el.blur());
    await expect(header).not.toBeInViewport();
    await expect(groupMenu).toBeVisible();
    const before = await scrollTop();

    await page.keyboard.press("Escape");
    await expect(groupMenu).toBeHidden();
    expect(await scrollTop()).toBe(before);
    if (focusRow) await expect(row).toBeFocused();
  }
});

test("a held Escape keeps the row menu when the palette returns focus to the row", async ({ page }) => {
  await openSidebar(page, THREE);
  await expect(page.locator("html[data-shortcuts-ready='true']")).toHaveCount(1);
  const row = rows(page).first();
  await row.click({ button: "right" });
  await expect(menu(page)).toBeVisible();
  await row.focus();
  await page.keyboard.press("ControlOrMeta+k");
  const palette = page.getByRole("dialog", { name: "Command palette" });
  await expect(palette.getByRole("combobox")).toBeFocused();

  await page.keyboard.down("Escape");
  await expect(palette).toBeHidden();
  await expect(row).toBeFocused();
  // A second keydown without a keyup is a repeat.
  await page.keyboard.down("Escape");
  await page.keyboard.up("Escape");
  await expect(menu(page)).toBeVisible();

  await page.keyboard.press("Escape");
  await expect(menu(page)).toBeHidden();
});

test("Escape closes Help first when a group menu item had focus", async ({ page }) => {
  await openSidebar(page, THREE);
  await expect(page.locator("html[data-shortcuts-ready='true']")).toHaveCount(1);
  await page.locator("[data-testid='sidebar-group-header']").first().click({ button: "right" });
  const groupMenu = page.locator(GROUP_MENU);
  const item = groupMenu.getByRole("button").first();
  await item.focus();
  await page.keyboard.press("?");
  const help = page.getByRole("dialog", { name: "Help" });
  // The loaded overlay, not its loading state, which has the same name.
  await expect(help.getByTestId("help-symbols")).toBeVisible();
  await expect(help.locator(":focus")).toHaveCount(1);

  await page.keyboard.press("Escape");
  await expect(help).toBeHidden();
  await expect(groupMenu).toBeVisible();
  await expect(item).toBeFocused();

  await page.keyboard.press("Escape");
  await expect(groupMenu).toBeHidden();
});

test("Escape cancels a header drag started while a group menu is open", async ({ page }) => {
  const reorders: string[] = [];
  page.on("request", (r) => {
    if (r.method() !== "GET" && /workspace-ordering|reorder/.test(r.url())) reorders.push(r.url());
  });
  await openSidebar(page, THREE);
  const headers = page.locator("[data-testid='sidebar-group-header']");
  await headers.first().click({ button: "right", position: { x: 40, y: 8 } });
  const groupMenu = page.locator(GROUP_MENU);
  await expect(groupMenu).toBeVisible();
  // Outside the menu, which covers the headers below the first one's pointer.
  const from = (await headers.last().boundingBox())!;
  const to = (await headers.first().boundingBox())!;
  await page.mouse.move(from.x + 12, from.y + from.height / 2);
  await page.mouse.down();
  await expect(groupMenu).toBeVisible();
  await page.mouse.move(from.x + 12, from.y - 12, { steps: 4 });
  await page.mouse.move(to.x + 12, to.y + 4, { steps: 10 });
  await expect(groupMenu).toBeHidden();
  await expect(dragStatus(page, "draggable item")).toHaveCount(1);
  await page.keyboard.press("Escape");
  await expect(dragStatus(page, "Dragging was cancelled")).toHaveCount(1);
  await page.mouse.up();
  expect(reorders).toEqual([]);
});

test("Escape cancels a header drag when a menu was opened over it", async ({ page }) => {
  const reorders: string[] = [];
  page.on("request", (r) => {
    if (r.method() !== "GET" && /workspace-ordering|reorder/.test(r.url())) reorders.push(r.url());
  });
  await openSidebar(page, THREE);
  const headers = page.locator("[data-testid='sidebar-group-header']");
  const from = (await headers.last().boundingBox())!;
  const to = (await headers.first().boundingBox())!;
  // On the header's name, so the press focuses the button that Shift+F10 reads.
  await page.mouse.move(from.x + 60, from.y + from.height / 2);
  await page.mouse.down();
  await page.mouse.move(from.x + 60, from.y - 12, { steps: 4 });
  await page.mouse.move(to.x + 60, to.y + 4, { steps: 10 });
  await expect(dragStatus(page, "draggable item")).toHaveCount(1);
  const groupMenu = page.locator(GROUP_MENU);
  await page.keyboard.press("Shift+F10");
  await expect(groupMenu).toBeVisible();
  // The drag is cancelled first; the menu waits for its own press.
  await page.keyboard.press("Escape");
  await expect(dragStatus(page, "Dragging was cancelled")).toHaveCount(1);
  await expect(groupMenu).toBeVisible();
  await page.mouse.up();
  expect(reorders).toEqual([]);
  await page.keyboard.press("Escape");
  await expect(groupMenu).toBeHidden();
});

test("Escape cancels a drag before the menu over it and the file behind, while a Session link holds focus", async ({
  page,
}) => {
  await setupDiffSession(page, {
    files: diffFilesResponse([{ path: "src/example.ts" }]),
    contents: diffFileResponse({ path: "src/example.ts" }, "const before = 1;\n", "const after = 2;\n"),
  });
  await openDiffSession(page);
  await openDiffFile(page, "example.ts");
  const file = page.getByText("const after = 2;").first();
  await expect(file).toBeVisible({ timeout: 15000 });
  await expect(page.locator("html[data-shortcuts-ready='true']")).toHaveCount(1);

  const link = rows(page).first();
  const box = (await link.boundingBox())!;
  await page.mouse.move(box.x + 60, box.y + box.height / 2);
  await page.mouse.down();
  await page.mouse.move(box.x + 60, box.y + box.height / 2 + 24, { steps: 6 });
  await expect(dragStatus(page, "draggable item")).toHaveCount(1);
  await link.focus();
  await page.keyboard.press("Shift+F10");
  await expect(menu(page)).toBeVisible();
  await link.focus();

  await page.keyboard.press("Escape");
  await expect(dragStatus(page, "Dragging was cancelled")).toHaveCount(1);
  await expect(menu(page)).toBeVisible();
  await expect(file).toBeVisible();
  await page.mouse.up();

  await page.keyboard.press("Escape");
  await expect(menu(page)).toBeHidden();
  await expect(file).toBeVisible();

  await page.keyboard.press("Escape");
  await expect(file).toBeHidden();
});

test("Escape closes the menu of a file row before the open file", async ({ page }) => {
  await setupDiffSession(page, {
    files: diffFilesResponse([{ path: "src/example.ts" }, { path: "src/other.ts" }]),
    contents: diffFileResponse({ path: "src/example.ts" }, "const before = 1;\n", "const after = 2;\n"),
  });
  await openDiffSession(page);
  await openDiffFile(page, "example.ts");
  const file = page.getByText("const after = 2;").first();
  await expect(file).toBeVisible({ timeout: 15000 });
  await expect(page.locator("html[data-shortcuts-ready='true']")).toHaveCount(1);

  await page.getByText("other.ts").first().click({ button: "right" });
  const copy = page.getByRole("menuitem", { name: "Copy relative path" });
  await expect(copy).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(copy).toBeHidden();
  await expect(file).toBeVisible();

  await page.keyboard.press("Escape");
  await expect(file).toBeHidden();
});

test("A file menu and a sidebar menu replace each other, so one Escape closes what is open", async ({ page }) => {
  await setupDiffSession(page, {
    files: diffFilesResponse([{ path: "src/example.ts" }, { path: "src/other.ts" }]),
    contents: diffFileResponse({ path: "src/example.ts" }, "const before = 1;\n", "const after = 2;\n"),
  });
  await openDiffSession(page);
  await openDiffFile(page, "example.ts");
  const file = page.getByText("const after = 2;").first();
  await expect(file).toBeVisible({ timeout: 15000 });
  await expect(page.locator("html[data-shortcuts-ready='true']")).toHaveCount(1);

  const other = page.getByText("other.ts").first();
  const fileMenu = page.getByRole("menuitem", { name: "Copy relative path" });
  const headerButton = page.locator("[data-testid='sidebar-group-header'] button").first();
  for (const [opener, sidebarMenu] of [
    [rows(page).first(), menu(page)],
    [headerButton, page.locator(GROUP_MENU)],
  ] as const) {
    await other.click({ button: "right" });
    await expect(fileMenu).toBeVisible();
    // The key is handled on keydown, so no contextmenu event reaches the file menu.
    await opener.focus();
    await page.keyboard.press("Shift+F10");
    await expect(sidebarMenu).toBeVisible();
    await expect(fileMenu).toBeHidden();

    await other.click({ button: "right" });
    await expect(fileMenu).toBeVisible();
    await expect(sidebarMenu).toBeHidden();
    await page.keyboard.press("Escape");
    await expect(fileMenu).toBeHidden();
    await expect(file).toBeVisible();
  }
});

test("A sidebar menu opened from the keyboard replaces the Panes menu, so one Escape closes it and the next the file", async ({
  page,
}) => {
  await setupDiffSession(page, {
    files: diffFilesResponse([{ path: "src/example.ts" }]),
    contents: diffFileResponse({ path: "src/example.ts" }, "const before = 1;\n", "const after = 2;\n"),
  });
  await openDiffSession(page);
  await openDiffFile(page, "example.ts");
  const file = page.getByText("const after = 2;").first();
  await expect(file).toBeVisible({ timeout: 15000 });
  await expect(page.locator("html[data-shortcuts-ready='true']")).toHaveCount(1);

  const panes = page.getByTestId("pane-menu");
  for (const [opener, sidebarMenu] of [
    [rows(page).first(), menu(page)],
    [page.locator("[data-testid='sidebar-group-header'] button").first(), page.locator(GROUP_MENU)],
  ] as const) {
    await page.getByTestId("pane-menu-toggle").click();
    await expect(panes).toBeVisible();
    await opener.focus();
    await page.keyboard.press("Shift+F10");
    await expect(sidebarMenu).toBeVisible();
    await expect(panes).toBeHidden();
    // The menu can hold focus itself, as when Tab moved into it.
    await sidebarMenu.locator("button").first().focus();
    await page.keyboard.press("Escape");
    await expect(sidebarMenu).toBeHidden();
    await expect(file).toBeVisible();
  }
  await page.keyboard.press("Escape");
  await expect(file).toBeHidden();
});
