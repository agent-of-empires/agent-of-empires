import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis, mockStaticApis } from "./helpers/apiMocks";
import { iPhone13 } from "./helpers/viewports";

const plugin = (over: Record<string, unknown>) => ({
  version: "1.0.0",
  enabled: true,
  icon: null,
  icon_asset_url: null,
  capabilities: [],
  ui_contributions: [],
  granted: true,
  needs_reapproval: false,
  revision: null,
  installation_id: null,
  ...over,
});
const WEB = plugin({
  id: "aoe.web",
  name: "Web Dashboard",
  description: "",
  builtin: true,
  validation: "builtin",
  source: null,
});
const GITHUB = plugin({
  id: "acme.github",
  name: "GitHub",
  version: "0.4.2",
  description: "GitHub integration for AoE.",
  builtin: false,
  validation: "community",
  source: "gh:acme/aoe-github",
  revision: "4f0c2a91d3e8b7c6a5f4e3d2c1b0a9f8e7d6c5b4",
  installation_id: "github-install-1",
});
const UPDATE = {
  id: "acme.github",
  source: "gh:acme/aoe-github",
  installation_id: "github-install-1",
  current: "0.4.2",
  available: "0.5.0",
  needs_update: true,
  error: null,
};

async function openInstalled(page: Page, plugins: unknown[]) {
  await mockStaticApis(page);
  await mockSettingsApis(page);
  await page.route("**/api/plugins", (route) => route.fulfill({ json: { plugins, load_errors: [] } }));
  await page.route("**/api/plugins/updates", (route) =>
    route.fulfill({ json: { updates: [{ ...UPDATE, checked_at: new Date().toISOString() }], saved: false } }),
  );
  await page.goto("/settings/plugins");
}

test("an update is offered in its row and counted, after a check that says when it ran", async ({ page }) => {
  await openInstalled(page, [WEB, GITHUB]);
  await expect(page.getByRole("tab", { name: /installed/i })).toContainText("2");
  await page.getByRole("button", { name: "Check for updates" }).click();
  const yours = page.getByRole("region", { name: "Yours" });
  await expect(yours).toContainText("1 update available");
  await expect(yours.getByRole("button", { name: "Update to 0.5.0" })).toBeVisible();
  await expect(page.getByText("Checked just now")).toBeVisible();
  const builtIn = page.getByRole("region", { name: "Built in" });
  await expect(builtIn).toContainText("aoe plugin enable aoe.web");
  await expect(builtIn.getByRole("button", { name: /More for/ })).toHaveCount(0);

  // A concurrent reinstall kept the revision and version. The next list mutation reveals its new identity.
  const reinstalled = { ...GITHUB, enabled: false, installation_id: "github-install-2" };
  await page.route("**/api/plugins", (route) =>
    route.fulfill({ json: { plugins: [WEB, reinstalled], load_errors: [] } }),
  );
  await page.route("**/api/plugins/acme.github/enabled", (route) =>
    route.fulfill({ json: { plugins: [WEB, reinstalled], load_errors: [] } }),
  );
  await page.route("**/api/plugins/updates/cached", (route) =>
    route.fulfill({
      json: { updates: [{ ...UPDATE, error: "offline" }], pending: [], checked_at: new Date().toISOString() },
    }),
  );
  await page.getByRole("switch", { name: "Enable GitHub" }).click();
  await expect(page.getByRole("switch", { name: "Enable GitHub" })).not.toBeChecked();
  await expect(yours.getByRole("button", { name: "Update to 0.5.0" })).toHaveCount(0);
  await expect(yours).not.toContainText("1 update available");
  await expect(yours).not.toContainText("Update check failed");

  await page.route("**/api/plugins/updates", (route) =>
    route.fulfill({
      json: {
        updates: [{ ...UPDATE, installation_id: reinstalled.installation_id, checked_at: new Date().toISOString() }],
        saved: false,
      },
    }),
  );
  await page.getByRole("button", { name: "Check for updates" }).click();
  await expect(yours.getByRole("button", { name: "Update to 0.5.0" })).toBeVisible();
  await expect(yours).toContainText("1 update available");
});

for (const saved of [true, false]) {
  test(`a check refreshes a same-revision reinstall without needing a list mutation (saved: ${saved})`, async ({
    page,
  }) => {
    await openInstalled(page, [WEB, GITHUB]);
    await expect(page.getByTestId("plugin-acme.github")).toBeVisible();
    const reinstalled = { ...GITHUB, installation_id: "github-install-2" };
    const update = { ...UPDATE, installation_id: reinstalled.installation_id, available: "0.6.0" };
    await page.route("**/api/plugins", (route) =>
      route.fulfill({ json: { plugins: [WEB, reinstalled], load_errors: [] } }),
    );
    await page.route("**/api/plugins/updates", (route) => route.fulfill({ json: { updates: [update], saved } }));
    await page.route("**/api/plugins/updates/cached", (route) =>
      route.fulfill({
        json: { updates: saved ? [update] : [UPDATE], pending: [], checked_at: null },
      }),
    );
    await page.getByRole("button", { name: "Check for updates" }).click();
    const yours = page.getByRole("region", { name: "Yours" });
    await expect(yours.getByRole("button", { name: "Update to 0.6.0" })).toBeVisible();
    await expect(yours).toContainText("1 update available");
    await expect(yours.getByRole("button", { name: "Update to 0.5.0" })).toHaveCount(0);
  });
}

test("with nothing of your own, Yours says so and leads to the Marketplace", async ({ page }) => {
  await openInstalled(page, [WEB]);
  await expect(page.getByRole("region", { name: "Yours" })).toContainText("No plugins of your own yet.");
  await page.getByRole("button", { name: "Browse the Marketplace" }).click();
  const marketplace = page.getByRole("tab", { name: /marketplace/i });
  await expect(marketplace).toHaveAttribute("aria-selected", "true");
  await expect(marketplace).toBeFocused();
});

test("dismissing the uninstall confirm puts focus back on what opened it", async ({ page }) => {
  await openInstalled(page, [WEB, GITHUB]);
  const more = page.getByRole("button", { name: "More for GitHub" });
  await more.click();
  await page.getByRole("menuitem", { name: "Uninstall" }).click();
  await expect(page.getByTestId("plugin-uninstall-confirm")).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(page.getByTestId("plugin-uninstall-confirm")).toHaveCount(0);
  await expect(more).toBeFocused();

  await page.getByTestId("plugin-open-acme.github").click();
  const uninstall = page.getByRole("button", { name: "Uninstall GitHub" });
  // A click that doesn't focus the button, as in Safari.
  await uninstall.dispatchEvent("click");
  await page.getByTestId("plugin-uninstall-cancel").click();
  await expect(uninstall).toBeFocused();
});

test.describe("on a phone", () => {
  test.use(iPhone13);

  test("the update stays on screen and the page doesn't scroll sideways", async ({ page }) => {
    await openInstalled(page, [WEB, GITHUB]);
    await page.getByRole("button", { name: "Check for updates" }).click();
    await expect(page.getByRole("button", { name: "Update to 0.5.0" })).toBeInViewport({ ratio: 1 });
    await expect(page.getByRole("button", { name: "More for GitHub" })).toBeInViewport({ ratio: 1 });
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
  });
});
