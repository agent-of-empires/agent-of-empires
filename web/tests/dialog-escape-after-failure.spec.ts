// Escape does nothing while a plugin install or update is starting, and closes
// the consent dialog once the failure is on screen.
import type { Page, Route } from "@playwright/test";
import { mockSettingsApis, mockStaticApis } from "./helpers/apiMocks";
import { test, expect } from "./helpers/mockedTest";

const PLUGIN = {
  id: "example.plugin",
  name: "Example",
  version: "1.0.0",
  description: "",
  enabled: true,
  builtin: false,
  validation: "community",
  source: "gh:example/plugin",
  capabilities: [],
  ui_contributions: [],
  granted: true,
  needs_reapproval: false,
};

const CHANGELOG = { entries: [], truncated: false, unavailable_reason: null, more_url: null };

async function hold(page: Page, pathname: string, message: string): Promise<() => void> {
  let release!: () => void;
  const gate = new Promise<void>((resolve) => {
    release = resolve;
  });
  await page.route(
    (url) => url.pathname === pathname,
    async (route: Route) => {
      await gate;
      await route.fulfill({ status: 409, json: { message } });
    },
  );
  return () => release();
}

test.beforeEach(async ({ page }) => {
  await mockStaticApis(page);
  await mockSettingsApis(page);
  await page.route(
    (url) => url.pathname === "/api/plugins",
    (route) => route.fulfill({ json: { plugins: [PLUGIN], load_errors: [] } }),
  );
  await page.route(
    (url) => url.pathname === "/api/plugins/updates",
    (route) =>
      route.fulfill({
        json: {
          updates: [
            {
              id: PLUGIN.id,
              source: PLUGIN.source,
              current: "1.0.0",
              available: "2.0.0",
              needs_update: true,
              error: null,
            },
          ],
        },
      }),
  );
  await page.route(
    (url) => url.pathname === `/api/plugins/${PLUGIN.id}/update/preview`,
    (route) =>
      route.fulfill({
        json: {
          kind: "consent_required",
          dismissed: false,
          consent: {
            id: PLUGIN.id,
            from_version: "1.0.0",
            to_version: "2.0.0",
            prior_capabilities: [],
            new_capabilities: [],
            added_capabilities: [],
            removed_capabilities: [],
            ui: [],
            agent_integrations: [],
            build_steps: [],
            sandbox_report_dir: "/tmp/aoe-hooks",
            runtime_change: null,
            trust_downgrade: false,
            fingerprint: "tree",
            stays_active_if_declined: true,
            changelog: CHANGELOG,
          },
        },
      }),
  );
  await page.route(
    (url) => url.pathname === "/api/plugins/discover",
    (route) =>
      route.fulfill({
        json: {
          results: [
            {
              slug: "gh:acme/widget",
              html_url: "https://github.com/acme/widget",
              description: "Widget",
              stars: 1,
              badge: "unvetted",
              install_command: "aoe plugin install gh:acme/widget",
            },
          ],
        },
      }),
  );
  await page.route(
    (url) => url.pathname === "/api/plugins/install/preview",
    (route) =>
      route.fulfill({
        json: {
          id: "acme.widget",
          version: "1.0.0",
          source: "gh:acme/widget",
          notice: "Install",
          unverified: false,
          validation: "community",
          capabilities: [],
          ui: [],
          agent_integrations: [],
          build_steps: [],
          sandbox_report_dir: "/tmp/aoe-hooks",
          fingerprint: "tree",
        },
      }),
  );
});

test("Escape ignores a plugin install until the failure shows, then closes it", async ({ page }) => {
  const release = await hold(page, "/api/plugins/install", "Another plugin operation is already running");
  try {
    await page.goto("/settings/plugins");
    await page.getByTestId("plugins-tab-marketplace").click();
    await page.getByTestId("plugins-discover").click();
    await page.getByTestId("plugins-install-gh:acme/widget").click();
    const dialog = page.getByTestId("plugin-install-consent-modal");
    await expect(dialog).toBeVisible();
    await page.getByTestId("plugin-install-approve").click();
    await expect(page.getByTestId("plugin-install-approve")).toHaveText("Starting…");

    await page.keyboard.press("Escape");
    await expect(dialog).toBeVisible();
    await expect(page).toHaveURL(/\/settings\/plugins/);

    release();
    await expect(page.getByTestId("plugin-install-consent-error")).toContainText("already running");
    await page.keyboard.press("Escape");
    await expect(dialog).toBeHidden();
    await expect(page).toHaveURL(/\/settings\/plugins/);
  } finally {
    release();
  }
});

test("Escape ignores a plugin update until the failure shows, then closes it", async ({ page }) => {
  const release = await hold(page, `/api/plugins/${PLUGIN.id}/update/apply`, "changed since it was shown");
  try {
    await page.goto("/settings/plugins");
    await page.getByTestId("plugins-check-updates").click();
    await page.getByTestId("plugin-update-example.plugin").click();
    const dialog = page.getByTestId("plugin-update-consent-modal");
    await expect(dialog).toBeVisible();
    await page.getByTestId("plugin-update-approve").click();
    await expect(page.getByTestId("plugin-update-approve")).toHaveText("Updating…");

    await page.keyboard.press("Escape");
    await expect(dialog).toBeVisible();
    await expect(page).toHaveURL(/\/settings\/plugins/);

    release();
    await expect(page.getByTestId("plugin-update-consent-error")).toContainText("changed since it was shown");
    await page.keyboard.press("Escape");
    await expect(dialog).toBeHidden();
    await expect(page).toHaveURL(/\/settings\/plugins/);
  } finally {
    release();
  }
});
