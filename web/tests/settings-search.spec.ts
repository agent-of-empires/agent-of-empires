// Full-text settings search (#2213): typing in the settings search box filters
// the schema-backed settings to a hit list, and selecting a hit jumps to that
// field's tab and scrolls/highlights the field, opening the Advanced fold when
// the target lives inside it. The RTL suites pin the index and the box in
// isolation; this spec is the real-DOM cross-tab jump.

import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import type { Page } from "@playwright/test";

const ALLOW = { policy: "allow" };
const NONE = { rule: "none" };

const SCHEMA = [
  {
    section: "sandbox",
    field: "enabled_by_default",
    label: "Enabled by Default",
    widget: { kind: "toggle" },
    advanced: false,
  },
  {
    section: "acp",
    field: "show_tool_durations",
    label: "Show tool-call durations",
    widget: { kind: "toggle" },
    advanced: false,
  },
  {
    section: "acp",
    field: "silent_orphan_grace_secs",
    label: "Silent-orphan grace (s)",
    widget: { kind: "number", min: 0 },
    advanced: true,
  },
  {
    section: "acp",
    field: "default_agent",
    label: "Default agent",
    widget: { kind: "toggle" },
    advanced: false,
  },
].map((d) => ({
  category: d.section,
  description: "",
  profile_overridable: true,
  validation: NONE,
  web_write: ALLOW,
  ...d,
}));

async function installMocks(page: Page) {
  await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
  await mockSettingsApis(page, { schema: SCHEMA, settings: () => ({ sandbox: {}, acp: {} }) });
  await page.route(
    (url) => /^\/api\/profiles\/[^/]+\/settings$/.test(url.pathname),
    (route) => route.fulfill({ json: { ok: true } }),
  );
}

test("search jumps to a field on another tab, highlights it, and opens its Advanced fold", async ({ page }) => {
  await installMocks(page);
  await page.goto("/settings/sandbox");

  await expect(page.getByText("Enabled by Default")).toBeVisible();

  await page.getByPlaceholder("Search settings...").fill("durations");

  // The matching hit is listed; the unrelated sandbox field is filtered out.
  const hit = page.getByTestId("settings-search-hit-acp-show_tool_durations");
  await expect(hit).toBeVisible();
  await expect(page.getByTestId("settings-search-hit-sandbox-enabled_by_default")).toHaveCount(0);

  await hit.click();

  // Jumped to Defaults, which holds Structured view, and the field is scrolled in + flashed.
  await expect(page.getByRole("heading", { name: "Defaults", level: 2 })).toBeVisible();
  const target = page.locator('[data-settings-field="acp.show_tool_durations"]');
  await expect(target).toBeVisible();
  await expect(target).toHaveClass(/animate-settings-highlight/);

  // A target inside the Advanced fold opens it without a manual expand.
  await page.getByPlaceholder("Search settings...").fill("orphan");
  await page.getByTestId("settings-search-hit-acp-silent_orphan_grace_secs").click();

  // The advanced field is visible without manually expanding the fold.
  await expect(page.getByRole("heading", { name: "Defaults", level: 2 })).toBeVisible();
  await expect(page.locator('[data-settings-field="acp.silent_orphan_grace_secs"]')).toBeVisible();
});

test("terminal limit search highlights the available control", async ({ page }) => {
  await installMocks(page);
  await page.goto("/settings/web-terminal");

  const keep = page.getByRole("switch", { name: "Keep terminals open" });
  await expect(keep).toBeVisible();

  const target = page.locator('[data-settings-anchor="terminal-limit"]');
  const limit = page.getByRole("spinbutton", { name: "Keep up to" });

  if (await keep.isChecked()) await keep.click();

  const jump = async () => {
    await page.getByPlaceholder("Search settings...").fill("Keep up to");
    await page.getByTestId("settings-search-hit-row-terminal-limit").click();
    await expect(target).toHaveCount(1);
    await expect(target).toHaveClass(/animate-settings-highlight/);
  };

  await expect(keep).not.toBeChecked();
  await jump();
  await expect(target.getByRole("switch")).toBeVisible();
  await expect(keep).not.toBeChecked();
  await expect(limit).toHaveCount(0);

  await keep.click();
  await expect(keep).toBeChecked();
  await expect(limit).toBeVisible();

  await jump();
  await expect(target.getByRole("spinbutton")).toBeVisible();
  await expect(keep).toBeChecked();
});
