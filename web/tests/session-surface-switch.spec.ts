// The phone header menu (CityHall, and Restart), and surface switching: a surfaces read that fails or
// disagrees with a stale row never falls through to the runtime-conversion dialog.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { iPhone13 } from "./helpers/viewports";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";
import { installSidebarMocks, type MockSessionInput } from "./helpers/sidebarMocks";
import { sessionResponse } from "./helpers/sessions";

const ROW = "[data-testid='sidebar-session-row']";
const MENU = "[data-testid='sidebar-context-menu']";
const SWITCH = "[data-testid='sidebar-context-menu-switch-view']";
const rows = (page: Page) => page.locator(ROW);

const terminalSession = (id: string, title: string): MockSessionInput => ({
  id,
  title,
  project_path: "/tmp/repo",
  branch: null,
  fields: {
    acp_agent: "claude",
    view: "terminal",
    acp_capable: true,
    keeps_context: true,
    smart_rename: "inactive",
    default_name: false,
  },
});

const WORKER_SURFACES = {
  runtime: "worker",
  terminal: null,
  structured: { transcript: "worker", prompt: "worker", plan: "worker", approvals: "control", keys: false },
};

async function openSwitchItem(page: Page, title: string) {
  await rows(page).filter({ hasText: title }).first().click({ button: "right" });
  await expect(page.locator(MENU)).toBeVisible();
  const item = page.locator(SWITCH);
  await expect(item).toContainText("Switch to structured view…");
  await item.click();
}

test.describe("CityHall header menu", () => {
  test.use(iPhone13);

  test("a writable CityHall client with a Worker gets no Terminal conversion item", async ({ page }) => {
    const mock = await mockAcpSession(page, {
      title: "cityhall-worker",
      about: { cityhall_mode: true, read_only: false },
    });
    await openStructuredSession(page, mock);

    await page.locator("header").getByRole("button", { name: "More options" }).click();
    const menu = page.getByRole("menu");
    await expect(menu).toBeVisible();
    await expect(menu.getByRole("menuitem", { name: "Move to Trash" })).toBeVisible();
    await expect(menu.getByRole("menuitem", { name: /switch to terminal/i })).toHaveCount(0);
    await expect(menu.getByRole("menuitem", { name: /terminal/i })).toHaveCount(0);
    await expect(menu.getByRole("menuitem", { name: "Restart" })).toHaveCount(0);
  });
});

test.describe("phone header menu", () => {
  test.use(iPhone13);

  test("Restart mid-turn asks first, then restarts the agent", async ({ page }) => {
    const mock = await mockAcpSession(page, { title: "mid-turn", sessionFields: { status: "Running" } });
    const restarts: string[] = [];
    await page.route(`**/api/sessions/${mock.sessionId}/acp/restart`, (r) => {
      restarts.push(r.request().method());
      return r.fulfill({ json: {} });
    });
    await openStructuredSession(page, mock);
    await expect(page.getByTestId("session-title-status")).toContainText("Working");

    const title = page.getByTestId("session-title-pill");
    const more = page.locator("header").getByRole("button", { name: "More options" });
    const restart = page.getByRole("menu").getByRole("menuitem", { name: "Restart" });
    const dialog = page.getByTestId("restart-session-dialog");
    for (const [launcher, item] of [
      [title, page.getByTestId("sidebar-context-menu-restart")],
      [more, restart],
    ] as const) {
      await launcher.click();
      await item.focus();
      await page.keyboard.down("Enter");
      await expect(dialog.getByRole("button", { name: "Restart" })).toBeFocused();
      await page.keyboard.down("Enter");
      await page.keyboard.up("Enter");
      await dialog.getByRole("button", { name: "Cancel" }).focus();
      await page.keyboard.down("Enter");
      await expect(launcher).toBeFocused();
      await page.keyboard.down("Enter");
      await page.keyboard.up("Enter");
      await expect(launcher).toBeFocused();
      await expect(page.getByRole("menu")).toHaveCount(0);
    }

    await more.click();
    await restart.click();
    await expect(dialog).toBeVisible();
    expect(restarts).toEqual([]);
    await dialog.getByRole("button", { name: "Restart" }).click();
    await expect.poll(() => restarts).toEqual(["POST"]);
  });

  test("a held Enter on an idle Restart sends it once and reopens no menu", async ({ page }) => {
    const mock = await mockAcpSession(page, { title: "idle", sessionFields: { status: "Idle" } });
    const restarts: string[] = [];
    await page.route(`**/api/sessions/${mock.sessionId}/acp/restart`, (r) => {
      restarts.push(r.request().method());
      return r.fulfill({ json: {} });
    });
    await openStructuredSession(page, mock);
    const more = page.locator("header").getByRole("button", { name: "More options" });
    await more.click();
    await page.getByRole("menuitem", { name: "Restart" }).focus();
    await page.keyboard.down("Enter");
    await expect(more).toBeFocused();
    await page.keyboard.down("Enter");
    await page.keyboard.up("Enter");
    await expect(page.getByRole("menu")).toHaveCount(0);
    await expect.poll(() => restarts).toEqual(["POST"]);
  });

  test("a dormant Session gets Start, in the title menu too", async ({ page }) => {
    const mock = await mockAcpSession(page, { title: "asleep", sessionFields: { status: "Idle", dormant: true } });
    const starts: string[] = [];
    await page.route(`**/api/sessions/${mock.sessionId}/start`, (r) => {
      starts.push(r.request().method());
      return r.fulfill({ status: 409, json: { error: "lifecycle_busy", message: "The session is busy." } });
    });
    await openStructuredSession(page, mock);
    const status = page.getByTestId("session-title-status");
    const before = (await status.textContent())!;

    await page.getByTestId("session-title-pill").click();
    await expect(page.getByTestId("sidebar-context-menu-start")).toBeVisible();
    await page.keyboard.press("Escape");

    await page.locator("header").getByRole("button", { name: "More options" }).click();
    const menu = page.getByRole("menu");
    await expect(menu.getByRole("menuitem", { name: "Restart" })).toHaveCount(0);
    await menu.getByRole("menuitem", { name: "Start" }).click();
    await expect.poll(() => starts).toEqual(["POST"]);
    await expect(page.getByTestId("error-line")).toContainText("The session is busy.");
    // Read once: the next poll of the session list would repair a wrong status.
    expect(await status.textContent()).toBe(before);
  });
});

test("a stale row after a cross-device conversion retries and reports a recoverable error", async ({ page }) => {
  await installSidebarMocks(page, { sessions: [terminalSession("sess-stale", "Stale row")] });
  let reads = 0;
  await page.route("**/api/sessions/sess-stale/surfaces", (r) => {
    reads += 1;
    return r.fulfill({ json: WORKER_SURFACES });
  });
  const posted: string[] = [];
  await page.route("**/api/sessions/*/acp/*", (r) => {
    posted.push(r.request().url());
    return r.fulfill({ status: 500 });
  });

  await page.goto("/");
  await openSwitchItem(page, "Stale row");

  await expect(page.getByTestId("error-line")).toContainText("Couldn't read this Session's view options");
  await expect(page.locator("[data-testid='switch-view-dialog']")).toHaveCount(0);
  expect(reads).toBeGreaterThanOrEqual(2);
  expect(posted).toEqual([]);
});

test("a stale row that updates between attempts asks for a new selection", async ({ page }) => {
  await installSidebarMocks(page, { sessions: [terminalSession("sess-update", "Updating row")] });

  const posted: string[] = [];
  await page.route("**/api/sessions/*/acp/*", (r) => {
    posted.push(r.request().url());
    return r.fulfill({ status: 500 });
  });

  let sessionsReads = 0;
  let resolveGate: () => void = () => {};
  const gate = new Promise<void>((resolve) => {
    resolveGate = resolve;
  });

  let surfacesReads = 0;
  await page.route("**/api/sessions/sess-update/surfaces", async (r) => {
    surfacesReads += 1;
    if (surfacesReads === 2) {
      await gate;
    }
    return r.fulfill({ json: WORKER_SURFACES });
  });

  // Registered after installSidebarMocks so it takes precedence over its sessions route.
  await page.route(/\/api\/sessions(\?.*)?$/, async (r) => {
    if (r.request().method() !== "GET") return r.fulfill({ status: 400 });
    sessionsReads += 1;
    const view = sessionsReads >= 2 ? "structured" : "terminal";
    const body = {
      sessions: [
        sessionResponse({
          id: "sess-update",
          title: "Updating row",
          project_path: "/tmp/repo",
          branch: null,
          acp_agent: "claude",
          view,
          acp_capable: true,
          keeps_context: true,
          smart_rename: "inactive",
          default_name: false,
        }),
      ],
      trashed_count: 0,
      workspace_ordering: ["/tmp/repo::__session__::sess-update"],
      repository_order: [],
      sidebar_view: { group_by: "project", sort: "custom" },
      group_order: {},
    };
    if (sessionsReads === 2) resolveGate();
    return r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: body,
    });
  });

  await page.goto("/");
  await openSwitchItem(page, "Updating row");

  await expect(page.getByTestId("error-line")).toContainText("That session changed. Please try again.");
  await expect(page.locator("[data-testid='switch-view-dialog']")).toHaveCount(0);
  expect(posted).toEqual([]);
  expect(sessionsReads).toBeGreaterThanOrEqual(2);
  expect(surfacesReads).toBeGreaterThanOrEqual(3);
});

test("a failed surfaces read reports an error instead of opening the conversion dialog", async ({ page }) => {
  await installSidebarMocks(page, { sessions: [terminalSession("sess-fail", "Failed read")] });
  let reads = 0;
  await page.route("**/api/sessions/sess-fail/surfaces", (r) => {
    reads += 1;
    return r.fulfill({ status: 500 });
  });

  await page.goto("/");
  await openSwitchItem(page, "Failed read");

  await expect(page.getByTestId("error-line")).toContainText("Couldn't read this Session's view options");
  await expect(page.locator("[data-testid='switch-view-dialog']")).toHaveCount(0);
  expect(reads).toBeGreaterThanOrEqual(2);
});
