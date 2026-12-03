// First-run setup wizard (#5395): a fresh writable dashboard redirects `/` to `/setup` without the dashboard
// flashing first, a finished one stays on the dashboard, and read-only viewers are never redirected. Automated
// browsers skip the redirect, so each test presents as a real one.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";

const KEYS = ["agents", "project", "first_session"];

interface Handle {
  finished: boolean;
  patches: unknown[];
}

async function installSetupMocks(page: Page, opts: { finished?: boolean; readOnly?: boolean } = {}): Promise<Handle> {
  const handle: Handle = { finished: opts.finished ?? false, patches: [] };
  await page.addInitScript(() => {
    Object.defineProperty(navigator, "webdriver", { get: () => false });
    // Records whether the dashboard ever rendered, to prove the redirect never flashes it.
    new MutationObserver(() => {
      if (document.body?.textContent?.includes("Pick a project, then launch a new session")) {
        (window as typeof window & { __dashboardSeen?: boolean }).__dashboardSeen = true;
      }
    }).observe(document, { childList: true, subtree: true });
  });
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
        if (body.finished) handle.finished = true;
        return route.fulfill({ status: 204 });
      }
      return route.fulfill({
        json: {
          finished: handle.finished,
          deferred: false,
          tmux: true,
          git: true,
          agent_hooks_acknowledged: true,
          project_path: "/src/app",
          steps: KEYS.map((key) => ({
            key,
            required: key === "agents",
            configured: key === "agents",
            confirmed: false,
            skipped: false,
          })),
        },
      });
    },
  );
  await page.route(
    (url) => url.pathname === "/api/settings",
    (r) => r.fulfill({ json: { app_state: { has_seen_web_tour: true } } }),
  );
  await page.route(
    (url) => url.pathname === "/api/settings/schema",
    (r) => r.fulfill({ json: [] }),
  );
  await page.route(
    (url) => url.pathname === "/api/telemetry/status",
    (r) => r.fulfill({ json: { enabled: false, responded: false, do_not_track: false } }),
  );
  await page.route(
    (url) => url.pathname === "/api/telemetry/consent",
    (r) => r.fulfill({ json: { enabled: false, responded: true, do_not_track: false } }),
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

const dashboardSeen = (page: Page) =>
  page.evaluate(() => (window as typeof window & { __dashboardSeen?: boolean }).__dashboardSeen === true);

test("a fresh install lands on /setup without the dashboard flashing first", async ({ page }) => {
  await installSetupMocks(page);
  await page.goto("/");
  await expect(page).toHaveURL(/\/setup$/);
  // An agent found on PATH isn't a choice yet, so setup opens on Agent.
  await expect(page.getByRole("heading", { name: "Agent", exact: true })).toBeVisible();
  expect(await dashboardSeen(page)).toBe(false);

  // Skip is hidden on the required step, and the rail jumps to any other.
  await expect(page.getByRole("button", { name: "Skip for now" })).toHaveCount(0);
  await page.getByRole("navigation", { name: "Setup steps" }).getByRole("button", { name: /Folder/ }).click();
  await expect(page.getByRole("heading", { name: "Folder" })).toBeVisible();
});

test("the usage-counts line stays beside Next under a long agent list", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 600 });
  await installSetupMocks(page);
  const agents = Array.from({ length: 16 }, (_, i) => ({
    name: `agent-${i}`,
    display_name: `Agent ${i}`,
    kind: "builtin",
    installed: true,
    acp_capable: false,
  }));
  await page.route(
    (url) => url.pathname === "/api/agents",
    (r) => r.fulfill({ json: agents }),
  );
  await page.goto("/setup?step=agents");
  await expect(page.getByRole("heading", { name: "Agent", exact: true })).toBeVisible();
  await expect(page.getByText("Agent 15")).toBeAttached();
  await expect(page.getByRole("checkbox", { name: /Share anonymous usage counts/ })).toBeInViewport();
});

test("a finished setup stays on the dashboard", async ({ page }) => {
  const handle = await installSetupMocks(page, { finished: true });
  await page.goto("/");
  await expect(page.getByText("This dashboard is in read-only mode.")).toHaveCount(0);
  await expect(page).toHaveURL(/\/$/);
  expect(handle.patches).toEqual([]);
});

test("a read-only viewer is never redirected", async ({ page }) => {
  await installSetupMocks(page, { readOnly: true });
  await page.goto("/");
  await expect(page.getByText("This dashboard is in read-only mode.")).toBeVisible();
  await expect(page).toHaveURL(/\/$/);
});

test("on a phone the rail folds into a step sheet", async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 812 });
  await installSetupMocks(page);
  await page.goto("/setup");
  await expect(page.getByText("Step 1 of 3", { exact: true })).toBeVisible();
  const stepsButton = page.getByRole("button", { name: "Steps" });
  const sheet = page.getByRole("dialog", { name: "Setup steps" });
  // Escape closes the sheet and focus returns to its opener.
  await stepsButton.click();
  await expect(sheet).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(sheet).toHaveCount(0);
  await expect(stepsButton).toBeFocused();
  await stepsButton.click();
  await sheet.getByRole("button", { name: /First session/ }).click();
  await expect(sheet).toHaveCount(0);
  await expect(page.getByRole("heading", { name: "First session" })).toBeVisible();
  const overflow = await page.evaluate(() => document.documentElement.scrollWidth > window.innerWidth);
  expect(overflow).toBe(false);
});

test("Start session finishes setup and opens the new-session form", async ({ page }) => {
  const handle = await installSetupMocks(page);
  await page.goto("/setup?step=first_session");
  await page.getByRole("button", { name: "Start session" }).click();
  await expect.poll(() => handle.patches).toEqual([{ finished: true }]);
  await expect(page).toHaveURL(/\/$/);
  const form = page.getByTestId("session-wizard");
  await expect(form).toBeVisible();
  // The form opens on the first session's folder from the setup record, not on its picker.
  await expect(form.getByTestId("wizard-project-row")).toContainText("/src/app");
  await expect(form.getByLabel("Prompt", { exact: true })).toHaveValue("");
});
