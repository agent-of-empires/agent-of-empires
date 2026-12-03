import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import { mockTerminalApis } from "./helpers/terminal-mocks";
import { sessionResponse } from "./helpers/sessions";

const featured = {
  slug: "agent-of-empires/plugin-github",
  html_url: "https://github.com/agent-of-empires/plugin-github",
  description: "Assigned issues and review requests.",
  stars: 1,
  badge: "featured",
  suggestions: true,
  install_command: "aoe plugin install gh:agent-of-empires/plugin-github",
  source_avatar_url: "",
};
const noProvider = {
  providers: [],
  items: [],
  prefs: { homepage: true, sidebar: false, refresh_minutes: 15, provider_order: [] },
};

/** The hint waits for a first session, so these runs have one unless `empty`. */
async function mockFirstRun(page: import("@playwright/test").Page, { empty = false } = {}) {
  const uiStatePatches: Record<string, string | null>[] = [];
  await mockTerminalApis(page);
  await mockSettingsApis(page);
  await page.route(
    (url) => url.pathname === "/api/sessions",
    (r) =>
      r.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
        json: { sessions: empty ? [] : [sessionResponse({ id: "first", status: "Idle" })], workspace_ordering: [] },
      }),
  );
  await page.route("**/api/suggestions", (r) => r.fulfill({ json: noProvider }));
  await page.route("**/api/plugins/discover*", (r) => r.fulfill({ json: { results: [featured] } }));
  await page.route(
    (url) => url.pathname === "/api/plugins",
    (r) => r.fulfill({ json: { plugins: [], load_errors: [] } }),
  );
  await page.route("**/api/app-state/web-ui-state", (r) => {
    if (r.request().method() === "PATCH") {
      uiStatePatches.push(r.request().postDataJSON());
      return r.fulfill({ json: { ok: true } });
    }
    return r.fulfill({ json: {} });
  });
  return uiStatePatches;
}

test("hint shows once a session exists, and an empty home stays one line", async ({ page }) => {
  await mockFirstRun(page);
  await page.goto("/");
  const hint = page.getByTestId("suggestions-hint");
  await expect(hint).toBeVisible();
  await expect(hint).toContainText("based on your GitHub issues and PRs?");
});

test("an empty home leaves the hint out", async ({ page }) => {
  await mockFirstRun(page, { empty: true });
  await page.goto("/");
  await expect(page.getByTestId("dashboard-new-session")).toBeVisible();
  await expect(page.getByTestId("suggestions-hint")).toHaveCount(0);
});

test("More sources in the Marketplace opens it with the Works with Suggestions chip on", async ({ page }) => {
  await mockFirstRun(page);
  await page.goto("/");
  await page.getByTestId("suggestions-hint-open").click();
  await page.getByTestId("suggestions-setup-marketplace").click();

  await expect(page).toHaveURL(/\/settings\/plugins\?marketplace=suggestions$/);
  await expect(page.getByTestId("plugins-tab-marketplace")).toHaveAttribute("aria-selected", "true");
  await expect(page.getByTestId("plugins-filter-suggestions")).toHaveAttribute("aria-pressed", "true");
});

test("dismissing the hint syncs the key to the server", async ({ page }) => {
  const patches = await mockFirstRun(page);
  await page.goto("/");
  await page.getByTestId("suggestions-hint-dismiss").click();
  await expect(page.getByTestId("suggestions-hint")).toHaveCount(0);
  await expect.poll(() => patches.some((p) => p["aoe-suggestions-hint-dismissed"] === "1")).toBe(true);
});
