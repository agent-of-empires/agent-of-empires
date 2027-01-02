// The open Session's actions sit on its sidebar row (#6425): a ⋯ shown on hover, on the row's focus and always on the
// open row, opening the row's right-click menu.

import { test, expect, observeFor, publishedRequests, waitForResponseBody } from "./helpers/mockedTest";
import { sessionResponse } from "./helpers/sessions";
import { openMobileSidebar } from "./helpers/sidebar";

const SESSIONS = [
  sessionResponse({ id: "plan", title: "Plan", project_path: "/repo/shop", status: "Idle" }),
  sessionResponse({ id: "build", title: "Build", project_path: "/repo/shop", status: "Idle" }),
];

test("a row's ⋯ shows on hover and on the open row, opens its menu, and keeps the row lit", async ({ page }) => {
  await page.route(/\/api\/sessions(\?.*)?$/, (route) =>
    route.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: { sessions: SESSIONS, workspace_ordering: [] },
    }),
  );
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/session/plan");
  const row = (title: string) => page.getByTestId("sidebar-session-row").filter({ hasText: title });
  const dots = (title: string) => page.getByRole("button", { name: `Actions for ${title}` });

  await expect(row("Plan")).toHaveAttribute("data-active-session-row", "true");
  await expect(dots("Plan")).toHaveCSS("opacity", "1");
  await expect(dots("Build")).toHaveCSS("opacity", "0");
  // Keyboard focus on the row shows it too, with no hover.
  await row("Build").focus();
  await expect(dots("Build")).toHaveCSS("opacity", "1");

  await row("Build").hover();
  await expect(dots("Build")).toHaveCSS("opacity", "1");
  // The hover background fades in; sample it once the transition has finished.
  await expect.poll(() => row("Build").evaluate((el) => el.getAnimations().length)).toBe(0);
  const lit = await row("Build").evaluate((el) => getComputedStyle(el).backgroundColor);
  expect(lit).not.toBe("rgba(0, 0, 0, 0)");
  // Moving onto the ⋯ must not start the row fading out: hold it past the 150ms colour transition.
  await dots("Build").hover();
  await observeFor(page, 400, async () => {
    expect(await row("Build").evaluate((el) => getComputedStyle(el).backgroundColor)).toBe(lit);
  });

  await dots("Build").click();
  const menu = page.getByTestId("sidebar-context-menu");
  await expect(menu).toBeVisible();
  await expect(dots("Build")).toHaveAttribute("aria-expanded", "true");
  await page.keyboard.press("Escape");
  await expect(menu).toHaveCount(0);
  await expect(dots("Build")).toBeFocused();

  await row("Plan").focus();
  await page.keyboard.press("Shift+F10");
  await expect(menu).toBeVisible();
  await expect(menu.locator("button:not([disabled]):visible").first()).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(menu).toHaveCount(0);
  await expect(row("Plan")).toBeFocused();
});

test("phone title Hide wins over a phone overflow Pin queued behind sidebar Unpin", async ({ page }) => {
  const mark = "2026-01-01T00:00:00Z";
  let plan = { ...SESSIONS[0]!, pinned_at: mark as string | null, hidden_at: null as string | null, hidden: false };
  let revision = 1;
  const headers = () => ({ "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": String(revision) });
  const listPath = "/api/sessions?state=untrashed";
  const pinPath = "/api/sessions/plan/pin";
  const hiddenPath = "/api/sessions/plan/hidden";
  const unpinStarted = Promise.withResolvers<void>();
  const release = Promise.withResolvers<void>();
  const replies: string[] = [];

  await page.route(/\/api\/sessions(\?.*)?$/, (route) =>
    route.fulfill({ headers: headers(), json: { sessions: [plan, SESSIONS[1]], workspace_ordering: [] } }),
  );
  await page.route(
    (url) => url.pathname === pinPath,
    async (route) => {
      const request = route.request();
      expect(request.method()).toBe("PATCH");
      const body = request.postDataJSON() as { pinned: boolean };
      expect(body).toEqual({ pinned: expect.any(Boolean) });
      const { pinned } = body;
      // Unpin commits before its reply, so a list read can expose Pin even on the old phone overflow.
      // If that overflow sends Pin early, delay its commit so it can still overtake the later Hide.
      if (pinned) await release.promise;
      plan = { ...plan, pinned_at: pinned ? mark : null, ...(pinned && { hidden_at: null, hidden: false }) };
      revision += 1;
      const response = { headers: headers(), json: plan };
      if (!pinned) {
        unpinStarted.resolve();
        await release.promise;
      }
      await route.fulfill(response);
      replies.push(pinned ? "pin" : "unpin");
    },
  );
  await page.route(
    (url) => url.pathname === hiddenPath,
    async (route) => {
      expect(route.request().method()).toBe("PATCH");
      expect(route.request().postDataJSON()).toEqual({ hidden: true });
      plan = { ...plan, hidden_at: mark, hidden: true, pinned_at: null };
      revision += 1;
      await route.fulfill({ headers: headers(), json: plan });
      replies.push("hide");
    },
  );

  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/session/plan");
  await page.getByRole("button", { name: "Actions for Plan", exact: true }).click();
  const pin = page.getByTestId("sidebar-context-menu-pin");
  await expect(pin).toHaveAttribute("aria-pressed", "true");
  try {
    await pin.click();
    await unpinStarted.promise;
    await expect(pin).toHaveAttribute("aria-pressed", "false");
    await page.keyboard.press("Escape");
    await page.waitForResponse(
      (response) => response.url().endsWith(listPath) && response.headers()["aoe-runtime-revision"] === "2",
    );

    await page.setViewportSize({ width: 390, height: 844 });
    const more = page.locator("header").getByRole("button", { name: "More options", exact: true });
    await more.click();
    await page.getByRole("menuitem", { name: "Pin", exact: true }).click();
    await expect(more).toHaveAttribute("aria-expanded", "false");

    await page.getByTestId("session-title-pill").click();
    const backdrop = page.getByTestId("plugin-session-menu-backdrop");
    await expect(backdrop).toHaveAttribute("data-armed", "true");
    await page.getByTestId("sidebar-context-menu-more").click();
    await page.getByTestId("sidebar-context-menu-hide").click();
    await expect(backdrop).toHaveCount(0);
    // An uncoordinated title menu sends Hide right away. Let that request finish before releasing Pin;
    // a coordinated menu queues Hide, so waiting for it here would deadlock.
    if ((await publishedRequests(page, hiddenPath, "PATCH")).length > 0) {
      await waitForResponseBody(page, hiddenPath);
    }
  } finally {
    release.resolve();
  }

  await expect.poll(() => [...replies].sort()).toEqual(["hide", "pin", "unpin"]);
  const poll = await page.waitForRequest((request) => request.method() === "GET" && request.url().endsWith(listPath));
  const response = (await poll.response())!;
  expect(response.headers()["aoe-runtime-revision"]).toBe(String(revision));
  const snapshot = (await response.json()) as { sessions: (typeof plan)[] };
  expect
    .soft(
      snapshot.sessions.find((session) => session.id === "plan"),
      "server row after the writes drain",
    )
    .toMatchObject({ hidden: true, hidden_at: mark, pinned_at: null });

  await openMobileSidebar(page);
  await page.getByTestId("sidebar-hidden-toggle").click();
  const hiddenRow = page
    .getByTestId("sidebar-hidden-section")
    .getByTestId("sidebar-session-row")
    .filter({ hasText: "Plan" });
  await expect(hiddenRow).toBeVisible();
  await expect(hiddenRow.getByTestId("sidebar-pinned-mark")).toHaveCount(0);
});

test("phone Pin yields to an external Unpin before the first post-receipt read", async ({ page }) => {
  const listPath = "/api/sessions?state=untrashed";
  const pinPath = "/api/sessions/plan/pin";
  let plan = { ...SESSIONS[0]!, pinned_at: null as string | null };
  let revision = 1;
  const headers = () => ({ "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": String(revision) });
  const staleStarted = Promise.withResolvers<void>();
  const releaseStale = Promise.withResolvers<void>();
  let holdNextRead = false;
  await page.route(/\/api\/sessions(\?.*)?$/, async (route) => {
    const response = { headers: headers(), json: { sessions: [plan], workspace_ordering: [] } };
    if (holdNextRead && route.request().url().endsWith(listPath)) {
      holdNextRead = false;
      staleStarted.resolve();
      await releaseStale.promise;
    }
    await route.fulfill(response);
  });
  await page.route(
    (url) => url.pathname === pinPath,
    async (route) => {
      expect(route.request().method()).toBe("PATCH");
      expect(route.request().postDataJSON()).toEqual({ pinned: true });
      plan = { ...plan, pinned_at: "2026-01-01T00:00:00Z" };
      revision = 2;
      await route.fulfill({ headers: headers(), json: plan });
    },
  );

  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/session/plan");
  const more = page.locator("header").getByRole("button", { name: "More options", exact: true });
  await more.click();
  const pin = page.getByRole("menuitem", { name: "Pin", exact: true });
  await expect(pin).toBeVisible();
  holdNextRead = true;
  try {
    // The list poll is single-flight. Hold a pre-PATCH snapshot while both writes settle.
    await staleStarted.promise;
    await pin.click();
    await waitForResponseBody(page, pinPath);
    await more.click();
    await expect(page.getByRole("menuitem", { name: "Unpin", exact: true })).toBeVisible();
    plan = { ...plan, pinned_at: null };
    revision = 3;
  } finally {
    releaseStale.resolve();
  }
  await page.waitForResponse(
    (response) => response.url().endsWith(listPath) && response.headers()["aoe-runtime-revision"] === "3",
  );
  await expect(pin, "overflow follows the newer Unpin on the server").toBeVisible({ timeout: 5000 });
  await page.keyboard.press("Escape");
  await openMobileSidebar(page);
  const row = page.getByTestId("sidebar-session-row").filter({ hasText: "Plan" });
  await expect(row).toBeVisible();
  await expect(row.getByTestId("sidebar-pinned-mark")).toHaveCount(0);
});

test("phone overflow Pin yields to an external Unpin on the first newer Trash read", async ({ page }) => {
  const trashPath = "/api/sessions?state=trashed";
  const pinPath = "/api/sessions/plan/pin";
  let plan = {
    ...SESSIONS[0]!,
    status: "Stopped",
    trashed_at: "2026-01-01T00:00:00Z",
    pinned_at: null as string | null,
  };
  let revision = 1;
  const headers = () => ({ "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": String(revision) });
  const list = (sessions: (typeof plan)[]) => ({
    headers: headers(),
    json: { sessions, workspace_ordering: [], trashed_count: 1 },
  });
  const staleStarted = Promise.withResolvers<void>();
  const releaseStale = Promise.withResolvers<void>();
  let holdNextRead = false;

  await page.route(/\/api\/sessions\?state=untrashed$/, (route) => route.fulfill(list([])));
  await page.route(/\/api\/sessions\?state=trashed$/, async (route) => {
    const response = list([plan]);
    if (holdNextRead) {
      holdNextRead = false;
      staleStarted.resolve();
      await releaseStale.promise;
    }
    await route.fulfill(response);
  });
  await page.route(
    (url) => url.pathname === pinPath,
    async (route) => {
      expect(route.request().method()).toBe("PATCH");
      expect(route.request().postDataJSON()).toEqual({ pinned: true });
      plan = { ...plan, pinned_at: "2026-01-02T00:00:00Z" };
      revision = 2;
      await route.fulfill({ headers: headers(), json: plan });
    },
  );

  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/session/plan");
  const title = page.getByTestId("session-title-pill");
  await expect(title).toContainText("Plan");
  const more = page.locator("header").getByRole("button", { name: "More options", exact: true });
  const pin = page.getByRole("menuitem", { name: "Pin", exact: true });
  await more.click();
  await expect(pin).toBeVisible();
  holdNextRead = true;
  try {
    // Trash reads are single-flight. Park an unpinned snapshot so no read can see revision 2.
    await staleStarted.promise;
    await pin.click();
    await waitForResponseBody(page, pinPath);
    await more.click();
    await expect(page.getByRole("menuitem", { name: "Unpin", exact: true })).toBeVisible();
    plan = { ...plan, pinned_at: null, title: "Plan in Trash" };
    revision = 3;
  } finally {
    releaseStale.resolve();
  }

  await page.waitForResponse(
    (response) => response.url().endsWith(trashPath) && response.headers()["aoe-runtime-revision"] === "3",
  );
  // The title change proves the newer Trash row reached the Session detail.
  await expect(title).toContainText("Plan in Trash");
  await expect(pin, "overflow follows the external Unpin from Trash").toBeVisible();
});
