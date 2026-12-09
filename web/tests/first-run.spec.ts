// First run: a fresh writable dashboard opens the New Session form once and records it, while finished,
// agentless and read-only dashboards stay as they are. Automated browsers skip first run, so each test presents
// as a real one.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";

interface Handle {
  patches: unknown[];
  consents: unknown[];
}

async function installFirstRunMocks(
  page: Page,
  opts: { finished?: boolean; readOnly?: boolean; agent?: boolean } = {},
): Promise<Handle> {
  const handle: Handle = { patches: [], consents: [] };
  let finished = opts.finished ?? false;
  await page.addInitScript(() => Object.defineProperty(navigator, "webdriver", { get: () => false }));
  await page.route(
    (url) => url.pathname === "/api/sessions",
    (r) =>
      r.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
        json: { sessions: [], workspace_ordering: [] },
      }),
  );
  await page.route(
    (url) => url.pathname === "/api/about",
    (r) => r.fulfill({ json: { read_only: !!opts.readOnly, auth_mode: "none", profile: "main" } }),
  );
  await page.route(
    (url) => url.pathname === "/api/setup",
    async (route) => {
      if (route.request().method() === "PATCH") {
        const body = route.request().postDataJSON() as { finished?: boolean };
        handle.patches.push(body);
        if (body.finished) finished = true;
        return route.fulfill({ status: 204 });
      }
      return route.fulfill({
        json: { finished, deferred: false, project_path: "/src/app", agent_installed: opts.agent ?? true },
      });
    },
  );
  await page.route(
    (url) => url.pathname === "/api/settings",
    (r) => r.fulfill({ json: { app_state: { has_seen_web_tour: true } } }),
  );
  await page.route(
    (url) => url.pathname === "/api/telemetry/status",
    (r) => r.fulfill({ json: { enabled: false, responded: false, do_not_track: false } }),
  );
  await page.route(
    (url) => url.pathname === "/api/telemetry/consent",
    (r) => {
      handle.consents.push(r.request().postDataJSON());
      return r.fulfill({ json: { enabled: false, responded: true, do_not_track: false } });
    },
  );
  await page.route(
    (url) => url.pathname === "/api/agents",
    (r) =>
      r.fulfill({
        json: [{ name: "claude", display_name: "Claude Code", kind: "builtin", installed: true, acp_capable: false }],
      }),
  );
  return handle;
}

const newSessionButton = (page: Page) => page.getByRole("button", { name: /New session/ }).first();

/** Before asserting nothing opened: first run opens in a frame after the shell's commit, and any save it
 *  sends is dispatched before this later request reaches the mocks. */
async function settleFirstRun(page: Page) {
  await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
  await page.evaluate(() => fetch("/api/setup").then((r) => r.text()));
}

test("a fresh install opens the New Session form in the TUI's folder, once", async ({ page }) => {
  const handle = await installFirstRunMocks(page);
  await page.goto("/");
  const form = page.getByTestId("session-wizard");
  await expect(form).toBeVisible();
  await expect(form.getByTestId("wizard-project-row")).toContainText("/src/app");
  await expect.poll(() => handle.patches).toEqual([{ finished: true }]);

  await page.reload();
  await expect(newSessionButton(page)).toBeVisible();
  await settleFirstRun(page);
  await expect(form).toHaveCount(0);
  expect(handle.patches).toEqual([{ finished: true }]);
});

test("the usage-counts banner asks until answered, and × declines", async ({ page }) => {
  const handle = await installFirstRunMocks(page, { finished: true });
  await page.goto("/");
  const banner = page.getByRole("region", { name: "Usage counts" });
  await expect(banner).toBeVisible();
  await banner.getByRole("button", { name: "Don't share usage counts" }).click();
  await expect(banner).toHaveCount(0);
  expect(handle.consents).toEqual([{ enabled: false }]);
});

for (const [label, opts] of [
  ["finished", { finished: true }],
  ["agentless", { agent: false }],
] as const) {
  test(`a ${label} first run leaves the form closed`, async ({ page }) => {
    const handle = await installFirstRunMocks(page, opts);
    await page.goto("/");
    await expect(newSessionButton(page)).toBeVisible();
    await settleFirstRun(page);
    await expect(page.getByTestId("session-wizard")).toHaveCount(0);
    expect(handle.patches).toEqual([]);
  });
}

test("a read-only viewer gets neither the form nor the usage-counts question", async ({ page }) => {
  await installFirstRunMocks(page, { readOnly: true });
  await page.goto("/");
  await expect(page.getByText("This dashboard is in read-only mode.")).toBeVisible();
  await settleFirstRun(page);
  await expect(page.getByTestId("session-wizard")).toHaveCount(0);
  await expect(page.getByRole("region", { name: "Usage counts" })).toHaveCount(0);
});
