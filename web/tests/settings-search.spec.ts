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
  // A prefix of the key below, listed first so a fuzzy tie would rank it ahead.
  {
    section: "acp",
    field: "default_agent_args",
    label: "Default agent arguments",
    widget: { kind: "toggle" },
    advanced: false,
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

test("search finds pages and hand-written rows by other words, and jumps to them", async ({ page }) => {
  await installMocks(page);
  await page.goto("/settings/sandbox");
  await expect(page.getByText("Enabled by Default")).toBeVisible();

  // Devices has no schema fields; a synonym reaches it and shows where it lives.
  await page.getByPlaceholder("Search settings...").fill("phone");
  const devices = page.getByTestId("settings-search-hit-page-devices");
  await expect(devices).toContainText("Access · Browsers and phones");
  await devices.click();
  await expect(page.getByRole("heading", { name: "Devices & passkeys", level: 2 })).toBeVisible();

  // A hand-written row opens its page and flashes the row.
  await page.getByPlaceholder("Search settings...").fill("tree file");
  await page.getByTestId("settings-search-hit-row-diff-tree").click();
  await expect(page.getByRole("heading", { name: "Layout", level: 2 })).toBeVisible();
  const row = page.locator('[data-settings-anchor="diff-tree"]');
  await expect(row).toBeVisible();
  await expect(row).toHaveClass(/animate-settings-highlight/);
});

test("a pasted key and Enter jump to that exact setting, not one it prefixes", async ({ page }) => {
  await installMocks(page);
  await page.goto("/settings/sandbox");
  await expect(page.getByText("Enabled by Default")).toBeVisible();

  const box = page.getByPlaceholder("Search settings...");
  await box.fill("acp.default_agent");
  await expect(page.getByTestId("settings-search-hit-acp-default_agent")).toHaveAttribute("data-selected", "true");
  await box.press("Enter");

  await expect(page.getByRole("heading", { name: "Defaults", level: 2 })).toBeVisible();
  await expect(page.locator('[data-settings-field="acp.default_agent"]')).toHaveClass(/animate-settings-highlight/);
  await expect(page.locator('[data-settings-field="acp.default_agent_args"]')).not.toHaveClass(
    /animate-settings-highlight/,
  );
});

test("Back to an earlier entry of the same page drops a row hit whose row is still loading", async ({ page }) => {
  await installMocks(page);
  let release = () => {};
  const held = new Promise<void>((resolve) => (release = resolve));
  await page.route(
    (url) => url.pathname === "/api/settings",
    async (route) => {
      await held;
      await route.fulfill({ json: { sandbox: {}, acp: {} } });
    },
  );
  await page.addInitScript(() => {
    const scrolled: string[] = [];
    (window as unknown as { __scrolled: string[] }).__scrolled = scrolled;
    const original = Element.prototype.scrollIntoView;
    Element.prototype.scrollIntoView = function (this: Element, ...args) {
      scrolled.push(this.getAttribute("data-settings-anchor") ?? "");
      return original.apply(this, args);
    };
  });
  await page.goto("/settings/layout");
  await expect(page.getByText("Loading settings...")).toBeVisible();

  // The jump pushes a second Layout entry; Back returns to the first, so the page never changes.
  await page.getByPlaceholder("Search settings...").fill("side-by-side");
  const entries = await page.evaluate(() => history.length);
  await page.getByTestId("settings-search-hit-row-diff-split").click();
  await expect.poll(() => page.evaluate(() => history.length)).toBe(entries + 1);
  await page.goBack();
  await expect(page).toHaveURL(/\/settings\/layout$/);

  release();
  const row = page.locator('[data-settings-anchor="diff-split"]');
  await expect(row).toBeVisible();
  // The reveal runs on the row's insertion and scrolls a frame later.
  await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
  await expect(row).not.toHaveClass(/animate-settings-highlight/);
  expect(await page.evaluate(() => (window as unknown as { __scrolled: string[] }).__scrolled)).not.toContain(
    "diff-split",
  );
});

test("the field counts matches, says when nothing matches, and both clears empty it and keep focus", async ({
  page,
}) => {
  await installMocks(page);
  await page.goto("/settings/sandbox");
  await expect(page.getByText("Enabled by Default")).toBeVisible();
  const search = page.getByTestId("settings-search");
  const field = page.getByPlaceholder("Search settings...");

  // A match: the count describes the field, and the icon button clears it.
  await field.fill("durations");
  await expect(field).toHaveAccessibleDescription(/^\d+ results?$/);
  await search.getByRole("button", { name: "Clear search" }).click();
  await expect(field).toHaveValue("");
  await expect(field).toBeFocused();

  // No match: the field shows "0 results" but says what matched nothing, and the empty state clears it.
  await field.fill("kubernetes");
  await expect(search.getByText("0 results")).toBeVisible();
  await expect(field).toHaveAccessibleDescription("No settings match “kubernetes”");
  const empty = page.getByTestId("settings-search-empty");
  await expect(empty).toContainText("No settings match “kubernetes”");
  await empty.getByRole("button", { name: "Clear search" }).click();
  await expect(field).toHaveValue("");
  await expect(field).toBeFocused();
  await expect(empty).toHaveCount(0);
});
