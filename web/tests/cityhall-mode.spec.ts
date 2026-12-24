// CityHall mode (#7) reduces Settings to curated tabs and the wizard to a title; the server derives the rest.
// Pane hiding and server lockdown are covered by unit tests.

import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import type { Page } from "@playwright/test";
import { openWizard, wizard } from "./helpers/wizard";

const SCHEMA = [
  {
    section: "theme",
    field: "name",
    label: "Theme",
    widget: { kind: "select", options: [{ value: "dark", label: "dark" }] },
  },
  { section: "theme", field: "color_mode", label: "Color mode", widget: { kind: "select", options: [] } },
  { section: "theme", field: "idle_decay_minutes", label: "Idle decay", widget: { kind: "number" } },
  { section: "session", field: "delete_to_trash", label: "Delete to Trash", widget: { kind: "toggle" } },
  { section: "session", field: "confirm_delete", label: "Confirm Before Delete", widget: { kind: "toggle" } },
  {
    section: "session",
    field: "trash_retention_minutes",
    label: "Trash Retention (minutes)",
    widget: { kind: "number" },
  },
  { section: "session", field: "idle_auto_stop", label: "Idle auto-stop", widget: { kind: "toggle" } },
  { section: "sandbox", field: "yolo_mode", label: "Yolo mode", widget: { kind: "toggle" } },
].map((d) => ({
  category: d.section,
  description: "",
  profile_overridable: true,
  validation: { rule: "none" },
  advanced: false,
  web_write: { policy: "allow" },
  ...d,
}));

async function installCityHallMocks(page: Page) {
  let trashRetentionMinutes = 43200;
  await mockSettingsApis(page, {
    about: () => ({ cityhall_mode: true }),
    schema: SCHEMA,
    settings: () => ({
      theme: { name: "dark" },
      session: { delete_to_trash: true, trash_retention_minutes: trashRetentionMinutes },
    }),
  });
  await page.route(
    (url) => url.pathname === "/api/profiles/main/settings",
    async (route) => {
      if (route.request().method() !== "PATCH") return route.fallback();
      trashRetentionMinutes = route.request().postDataJSON().session.trash_retention_minutes;
      await route.fulfill({ json: { session: { trash_retention_minutes: trashRetentionMinutes } } });
    },
  );
  await page.route(
    (url) => url.pathname === "/api/projects",
    (r) => r.fulfill({ json: [{ name: "app", path: "/repos/app", scope: "global", pinned: false }] }),
  );
  await page.route(
    (url) => url.pathname === "/api/recent-projects",
    (r) => r.fulfill({ json: { projects: [] } }),
  );
  await page.route(
    (url) => url.pathname === "/api/groups",
    (r) => r.fulfill({ json: [] }),
  );
  await page.route(
    (url) => url.pathname === "/api/docker/status",
    (r) => r.fulfill({ json: { available: false, runtime: null } }),
  );
  await page.route(
    (url) => url.pathname === "/api/agents",
    (r) =>
      r.fulfill({
        json: [
          {
            name: "fake-agent",
            kind: "builtin",
            binary: "fake-agent",
            host_only: false,
            installed: true,
            install_hint: "",
          },
        ],
      }),
  );
  // A CityHall daemon refuses the effective MCP surface and the login list.
  await page.route(
    (url) => url.pathname === "/api/mcp/servers" || url.pathname === "/api/mcp/auth",
    (r) =>
      r.fulfill({
        status: 403,
        headers: { "AoE-Error-Code": "cityhall_mode" },
        json: { error: "cityhall_mode", message: "Not available in CityHall mode" },
      }),
  );
  await page.route(
    (url) => url.pathname === "/api/plugins",
    (r) =>
      r.fulfill({
        json: {
          plugins: [
            {
              id: "acme",
              name: "Acme",
              version: "1.0.0",
              description: "test plugin",
              icon: null,
              icon_asset_url: null,
              enabled: true,
              builtin: false,
              validation: "community",
              source: "gh:acme/acme",
              capabilities: [],
              ui_contributions: [],
              granted: true,
              needs_reapproval: false,
            },
          ],
          load_errors: [],
        },
      }),
  );
}

test("Settings, its tabs, and settings search are curated to the CityHall subset; MCP and Plugins are read-only", async ({
  page,
}) => {
  await installCityHallMocks(page);
  await page.goto("/settings");

  // Scope to the visible tab strip; desktop and mobile both render one.
  for (const label of ["Theme", "Trash", "MCP servers", "Usage data", "Plugins"]) {
    await expect(page.locator("button:visible", { hasText: label }).first()).toBeVisible();
  }
  await expect(page.getByText("Sandbox")).toHaveCount(0);
  await expect(page.getByText("Worktree")).toHaveCount(0);
  await expect(page.getByText("Security")).toHaveCount(0);
  await expect(page.getByText("Profiles")).toHaveCount(0);

  // Search must not reach uncurated fields either (a UX gate; the server 403s the write).
  const search = page.getByPlaceholder("Search settings...");
  await search.fill("yolo");
  await expect(page.getByTestId("settings-search-hit-sandbox-yolo_mode")).toHaveCount(0);
  // Pages are curated too: the page that holds the field is not offered.
  await expect(page.getByTestId("settings-search-hit-page-sandbox")).toHaveCount(0);
  await search.fill("qqzx");
  await expect(page.getByTestId("settings-search-empty")).toContainText("No settings match \u201cqqzx\u201d");
  await search.fill("idle");
  await expect(page.getByTestId("settings-search-hit-session-idle_auto_stop")).toHaveCount(0);
  await expect(page.getByTestId("settings-search-hit-theme-idle_decay_minutes")).toHaveCount(0);
  await search.fill("trash");
  await expect(page.getByTestId("settings-search-hit-session-delete_to_trash")).toBeVisible();

  // CityHall's old Sessions tab held only the trash fields, so its URL opens Trash.
  await page.goto("/settings/session");
  await expect(page).toHaveURL("/settings/trash");
  await expect(page.getByText("Delete to Trash")).toBeVisible();
  await expect(page.getByText("Confirm Before Delete")).toBeVisible();
  await expect(page.getByText("Trash Retention (minutes)")).toBeVisible();
  const retention = page.getByRole("spinbutton");
  await expect(retention).toHaveValue("43200");
  const save = page.waitForResponse(
    (response) =>
      response.request().method() === "PATCH" && new URL(response.url()).pathname === "/api/profiles/main/settings",
  );
  await retention.fill("15");
  await retention.press("Tab");
  const saved = await save;
  expect(saved.ok()).toBe(true);
  expect(saved.request().postDataJSON()).toEqual({ session: { trash_retention_minutes: 15 } });
  await expect(retention).toHaveValue("15");
  const readback = page.waitForResponse((response) => {
    const url = new URL(response.url());
    return (
      response.request().method() === "GET" &&
      url.pathname === "/api/settings" &&
      url.searchParams.get("profile") === "main"
    );
  });
  await page.reload();
  await readback;
  await expect(retention).toHaveValue("15");
  await expect(page.getByText("Idle auto-stop")).toHaveCount(0);
  await expect(page.getByText("Default profile")).toHaveCount(0);

  await page.goto("/settings/theme");
  await expect(page.locator("button:visible", { hasText: "Theme" }).first()).toBeVisible();
  await expect(page.getByText("Color mode")).toHaveCount(0);
  await expect(page.getByText("Idle decay")).toHaveCount(0);

  // MCP and Plugins render read-only.
  await page.goto("/settings/mcp-servers");
  await expect(page.getByRole("heading", { name: "MCP Servers" }).first()).toBeVisible();
  await expect(page.getByText("Could not load MCP servers")).toBeVisible();
  await expect(page.getByRole("button", { name: /^(resolve|keep|drop) / })).toHaveCount(0);
  await expect(page.getByTestId("mcp-login-required")).toHaveCount(0);
  await expect(page.getByRole("button", { name: /^(log (in|out)|check login) / })).toHaveCount(0);

  await page.goto("/settings/plugins");
  await expect(page.getByText("Acme").first()).toBeVisible();
  await expect(page.getByTestId("plugins-tab-marketplace")).toHaveCount(0);
  await expect(page.getByTestId("plugins-check-updates")).toHaveCount(0);
  await expect(page.getByRole("switch", { name: /Enable Acme/ })).toHaveCount(0);
  await expect(page.getByTestId("plugin-uninstall-acme")).toHaveCount(0);
});

test("new-session wizard is name-only in CityHall mode", async ({ page }) => {
  await installCityHallMocks(page);
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto("/");

  await expect(page.getByText("New session").first()).toBeVisible();
  await expect(page.getByText("Clone URL")).toHaveCount(0);

  await openWizard(page);

  await expect(wizard(page).getByPlaceholder("Auto-generated if empty")).toBeVisible();
  for (const row of ["wizard-project-row", "wizard-agent-row", "wizard-worktree-row"])
    await expect(wizard(page).getByTestId(row)).toHaveCount(0);

  await expect(wizard(page).getByRole("button", { name: /Launch session/ })).toBeEnabled();
});
