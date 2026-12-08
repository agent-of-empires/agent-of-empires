import type { Page, Route, WebSocketRoute } from "@playwright/test";
import { test, expect, publishedRequests } from "./helpers/mockedTest";
import { installSidebarMocks } from "./helpers/sidebarMocks";
import { sessionResponse } from "./helpers/sessions";
import { readVisibleSessionTitles } from "./helpers/sidebar";

const headers = (revision: bigint, epoch = "boot") => ({
  "aoe-runtime-epoch": epoch,
  "aoe-runtime-revision": revision.toString(),
});
async function bodyCount(page: Page, path: string) {
  return page.evaluate(
    (path) => (window as typeof window & { __mockedBodies: string[] }).__mockedBodies.filter((p) => p === path).length,
    path,
  );
}
async function consume(page: Page, route: Route, json: unknown, revision: bigint, epoch = "boot") {
  const path = new URL(route.request().url()).pathname;
  const before = await bodyCount(page, path);
  await route.fulfill({ headers: headers(revision, epoch), json });
  await expect.poll(() => bodyCount(page, path)).toBeGreaterThan(before);
}
async function polls(page: Page) {
  const held: Route[] = [];
  await page.route(/\/api\/sessions(\?.*)?$/, (r) => {
    held.push(r);
  });
  return async () => {
    await expect.poll(() => held.length, { timeout: 10_000 }).toBeGreaterThan(0);
    return held.shift()!;
  };
}
const initialA = sessionResponse({
  id: "A",
  title: "alpha",
  project_path: "/tmp/repo",
  branch: "feature/a",
  notify_on_waiting: null,
  notify_on_idle: null,
  notify_on_error: null,
});
const B = sessionResponse({ id: "B", title: "beta", project_path: "/tmp/repo", branch: "feature/b" });
const notify = <T extends object>(row: T, on: boolean | null) => ({
  ...row,
  notify_on_waiting: on,
  notify_on_idle: on,
  notify_on_error: on,
});
async function boot(page: Page) {
  await installSidebarMocks(page, {
    sessions: [
      { id: "A", title: "alpha", project_path: "/tmp/repo", branch: "feature/a" },
      { id: "B", title: "beta", project_path: "/tmp/repo", branch: "feature/b" },
    ],
  });
  const next = await polls(page);
  await page.goto("/");
  return next;
}
const row = (page: Page, title: string) => page.getByTestId("sidebar-session-row").filter({ hasText: title });
async function menu(page: Page, title: string) {
  await page.getByRole("button", { name: "Go to dashboard" }).click();
  await row(page, title).click({ button: "right" });
}

test("notifications cancellation installs a held lower receipt after another row ACK and accepts the next canonical writer", async ({
  page,
}) => {
  const next = await boot(page);
  const base = 9007199254740992n;
  const selectedA = notify(initialA, true);
  const selectedB = notify(B, false);
  const list = (a = initialA, b = B) => ({ sessions: [a, b], workspace_ordering: [] });
  await consume(page, await next(), list(), base + 9n);
  await expect(row(page, "alpha")).toBeVisible();
  const pending: Route[] = [];
  const path = "/api/sessions/A/notifications";
  await page.route("**" + path, (r) => {
    pending.push(r);
  });
  await page.route("**/api/sessions/B/notifications", (r) =>
    r.fulfill({ headers: headers(base + 12n), json: selectedB }),
  );
  const earlier = "sidebar-context-menu-notify-all";
  const latest = "sidebar-context-menu-notify-default";
  await menu(page, "alpha");
  await page.getByTestId(earlier).click();
  await expect.poll(() => pending.length).toBe(1);
  await page.getByTestId(latest).click();
  await expect(page.getByTestId(latest)).toHaveAttribute("aria-pressed", "true");
  await consume(page, await next(), list(selectedA), base + 10n);
  await expect(page.getByTestId(latest)).toHaveAttribute("aria-pressed", "true");
  expect((await publishedRequests(page, path, "PATCH")).length).toBe(1);
  await menu(page, "beta");
  await page.getByTestId("sidebar-context-menu-notify-off").click();
  await expect(page.getByTestId("sidebar-context-menu-notify-off")).toHaveAttribute("aria-pressed", "true");
  await menu(page, "alpha");
  await expect(page.getByTestId(latest)).toHaveAttribute("aria-pressed", "true");
  const first = pending.shift()!;
  expect(first.request().postDataJSON()).toEqual({
    notify_on_waiting: true,
    notify_on_idle: true,
    notify_on_error: true,
  });
  await consume(page, first, selectedA, base + 10n);
  await expect.poll(() => pending.length).toBe(1);
  const cancel = pending.shift()!;
  expect(cancel.request().postDataJSON()).toEqual({
    notify_on_waiting: null,
    notify_on_idle: null,
    notify_on_error: null,
  });
  await consume(page, cancel, initialA, base + 11n);
  await expect(page.getByTestId(latest)).toHaveAttribute("aria-pressed", "true");
  await consume(page, await next(), list(selectedA, selectedB), base + 11n);
  await expect(page.getByTestId(latest)).toHaveAttribute("aria-pressed", "true");
  await consume(page, await next(), list(selectedA, selectedB), base + 13n);
  await expect(page.getByTestId(earlier)).toHaveAttribute("aria-pressed", "true");
  await expect(page.getByTestId(latest)).toHaveAttribute("aria-pressed", "false");
});

test("accepted notifications reset survives navigating Settings before its first ACK", async ({ page }) => {
  const next = await boot(page);
  const list = { sessions: [initialA, B], workspace_ordering: [] };
  await consume(page, await next(), list, 10n);
  const pending: Route[] = [];
  await page.route("**/api/sessions/A/notifications", (route) => {
    pending.push(route);
  });
  await menu(page, "alpha");
  await page.getByTestId("sidebar-context-menu-notify-all").click();
  await expect.poll(() => pending.length).toBe(1);
  await page.getByTestId("sidebar-context-menu-notify-default").click();
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Settings", exact: true }).click();
  await expect(row(page, "alpha")).toHaveCount(0);
  await consume(page, pending.shift()!, notify(initialA, true), 11n);
  await expect.poll(() => pending.length).toBe(1);
  const reset = pending.shift()!;
  expect(reset.request().postDataJSON()).toEqual({
    notify_on_waiting: null,
    notify_on_idle: null,
    notify_on_error: null,
  });
  expect(reset.request().headers()["aoe-runtime-epoch"]).toBe("boot");
  await consume(page, reset, initialA, 12n);
  await page.getByRole("button", { name: "Go to dashboard" }).click();
  await expect(row(page, "alpha")).toBeVisible();
  await row(page, "alpha").click({ button: "right" });
  await expect(page.getByTestId("sidebar-context-menu-notify-default")).toHaveAttribute("aria-pressed", "true");
});

test("attach keeps the failed restart result through canonical Multi-repo regrouping", async ({ page }) => {
  const next = await boot(page);
  await consume(page, await next(), { sessions: [initialA], workspace_ordering: [] }, 10n);
  await page.route("**/api/projects**", (route) => route.fulfill({ json: [] }));
  const pending: Route[] = [];
  await page.route("**/api/sessions/A/projects", (route) => {
    pending.push(route);
  });
  await menu(page, "alpha");
  await page.getByTestId("sidebar-context-menu-more").click();
  await page.getByTestId("sidebar-context-menu-add-project").click();
  await page.getByTestId("add-project-modal-input").fill("/tmp/frontend");
  await page.getByTestId("add-project-modal-submit").click();
  await expect.poll(() => pending.length).toBe(1);
  const oldGroup = page.getByTestId("sidebar-group-header").filter({ hasText: /^repo/ });
  await consume(
    page,
    pending.shift()!,
    {
      ...initialA,
      project_path: "/tmp/workspace",
      workspace_repos: [
        { name: "backend", source_path: "/tmp/repo", branch: "feature/a" },
        { name: "frontend", source_path: "/tmp/frontend", branch: "feature/a" },
      ],
      outcome: {
        attached: { name: "frontend", branch: "feature/a", branch_created: false, moved_to: "/tmp/workspace" },
        worker: { status: "restart_failed", message: "original worker restart failed" },
        warnings: ["attached warning retained"],
      },
    },
    11n,
  );
  await expect(page.getByTestId("sidebar-group-header").filter({ hasText: "Multi-repo" })).toBeVisible();
  await expect(oldGroup).toHaveCount(0);
  const modal = page.getByTestId("add-project-modal");
  await expect(modal).toContainText("original worker restart failed");
  await expect(modal).toContainText("attached warning retained");
  await expect(modal).toContainText("/tmp/workspace");
  await page.getByTestId("add-project-modal-done").click();
  await expect(modal).toHaveCount(0);
});

for (const staleKind of ["same epoch", "abandoned epoch"] as const) {
  test(`valid stale ${staleKind} polls restore online state without admitting stale rows or settings`, async ({
    page,
  }) => {
    const next = await boot(page);
    const order = ["/tmp/repo::feature/a", "/tmp/repo::feature/b"];
    const good = { sessions: [initialA, B], workspace_ordering: order };
    await consume(page, await next(), good, 1n, "old-boot");
    await consume(page, await next(), good, 10n, "current-boot");
    await expect.poll(() => readVisibleSessionTitles(page)).toEqual(["alpha", "beta"]);
    await (await next()).fulfill({ status: 503 });
    const offline = page.getByText("Daemon unreachable. Reconnecting…");
    await expect(offline).toBeVisible();
    const poisoned = {
      ...initialA,
      title: "stale-title",
      notify_on_waiting: true,
      notify_on_idle: true,
      notify_on_error: true,
    };
    await consume(
      page,
      await next(),
      { sessions: [poisoned, B], workspace_ordering: [...order].reverse() },
      staleKind === "same epoch" ? 9n : 999n,
      staleKind === "same epoch" ? "current-boot" : "old-boot",
    );
    await expect(offline).toHaveCount(0);
    await expect(row(page, "alpha")).toBeVisible();
    await expect(row(page, "beta")).toBeVisible();
    await expect(row(page, "stale-title")).toHaveCount(0);
    await expect.poll(() => readVisibleSessionTitles(page)).toEqual(["alpha", "beta"]);
    await menu(page, "alpha");
    await expect(page.getByTestId("sidebar-context-menu-notify-default")).toHaveAttribute("aria-pressed", "true");
    await page.keyboard.press("Escape");
    await consume(
      page,
      await next(),
      { sessions: [{ ...poisoned, title: "canonical-next" }, B], workspace_ordering: [...order].reverse() },
      11n,
      "current-boot",
    );
    await expect.poll(() => readVisibleSessionTitles(page)).toEqual(["beta", "canonical-next"]);
    await menu(page, "canonical-next");
    await expect(page.getByTestId("sidebar-context-menu-notify-all")).toHaveAttribute("aria-pressed", "true");
  });
}

test("a hung sessions poll aborts at its deadline and the next canonical poll restores online controls", async ({
  page,
}) => {
  test.setTimeout(45_000);
  const next = await boot(page);
  const good = { sessions: [initialA, B], workspace_ordering: [] };
  await consume(page, await next(), good, 1n);
  const hung = await next();
  const failed = page.waitForEvent("requestfailed", {
    predicate: (request) => request.url() === hung.request().url() && request.method() === "GET",
    timeout: 20_000,
  });
  await failed;
  await expect(page.getByText("Daemon unreachable. Reconnecting…")).toBeVisible();
  await expect(row(page, "alpha")).toBeVisible();
  await consume(
    page,
    await next(),
    { sessions: [{ ...initialA, title: "recovered-after-deadline" }, B], workspace_ordering: [] },
    2n,
  );
  await expect(page.getByText("Daemon unreachable. Reconnecting…")).toHaveCount(0);
  await expect(row(page, "recovered-after-deadline")).toBeVisible();
  await menu(page, "recovered-after-deadline");
  await expect(page.getByTestId("sidebar-context-menu-notify-all")).toBeEnabled();
});

test("a refresh requested by the status stream times out and the next poll recovers", async ({ page }) => {
  const stream = Promise.withResolvers<WebSocketRoute>();
  await page.routeWebSocket("**/api/sessions/status/ws", stream.resolve);
  const start = Date.UTC(2026, 0, 1);
  await page.clock.install({ time: start });
  await page.clock.pauseAt(start + 60_000);
  const next = await boot(page);
  await (await next()).fulfill({ headers: headers(1n), json: { sessions: [initialA], workspace_ordering: [] } });
  await expect(row(page, "alpha")).toBeVisible();

  const socket = await stream.promise;
  socket.send(JSON.stringify({ kind: "resync" }));
  const refresh = await next();
  const aborted = page.waitForEvent("requestfailed", {
    predicate: (request) => request === refresh.request(),
    timeout: 8_000,
  });
  await page.clock.runFor(15_000);
  await aborted;
  const offline = page.getByText("Daemon unreachable. Reconnecting…");
  await expect(offline).toBeVisible();
  await expect(row(page, "alpha")).toBeVisible();

  await page.clock.runFor(3_000);
  await (await next()).fulfill({ headers: headers(2n), json: { sessions: [B], workspace_ordering: [] } });
  await expect(offline).toHaveCount(0);
  await expect(row(page, "beta")).toBeVisible();
});
