// A Session waiting for you stands out in the sidebar (#6427): its row is tinted and says so to a screen
// reader, and its group's header counts it in the waiting colour, a count that stays when the group is collapsed.

import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import { sessionResponse } from "./helpers/sessions";

const SESSIONS = [
  sessionResponse({ id: "plan", title: "Plan", project_path: "/repo/shop", status: "Waiting" }),
  sessionResponse({ id: "build", title: "Build", project_path: "/repo/shop", status: "Running" }),
  sessionResponse({ id: "notes", title: "Notes", project_path: "/repo/docs", status: "Idle" }),
];

test("a waiting row stands out, and its group counts it even when collapsed", async ({ page }) => {
  await page.route(/\/api\/sessions(\?.*)?$/, (route) =>
    route.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: { sessions: SESSIONS, workspace_ordering: [] },
    }),
  );
  await page.goto("/");
  const row = (title: string) => page.getByTestId("sidebar-session-row").filter({ hasText: title });

  await expect(row("Plan")).toHaveAccessibleName(/Plan\s*, waiting for you/);
  await expect(row("Build")).not.toHaveAccessibleName(/waiting for you/);

  const header = page.getByTestId("sidebar-group-header").filter({ hasText: "shop" });
  const pill = header.getByTestId("sidebar-group-needs-you-badge");
  await expect(pill).toBeVisible();
  await expect(pill).toContainText("1 waiting for you");
  await expect(
    page.getByTestId("sidebar-group-header").filter({ hasText: "docs" }).getByTestId("sidebar-group-needs-you-badge"),
  ).toHaveCount(0);

  await header.locator("[aria-expanded]").first().click();
  await expect(header.locator("[aria-expanded]").first()).toHaveAttribute("aria-expanded", "false");
  await expect(row("Plan")).toHaveCount(0);
  await expect(pill).toBeVisible();
});

test("Settings turns the counts off at once, leaving a folded group's plain count and the row's own sign", async ({
  page,
}) => {
  let shown = true;
  await mockSettingsApis(page, {
    schema: [
      {
        section: "web",
        field: "show_sidebar_counts",
        category: "Web",
        label: "Show counts in the sidebar",
        description: "",
        widget: { kind: "toggle" },
        validation: { kind: "none" },
        web_write: { policy: "allow" },
        web_only: true,
        web_tab: "layout",
        profile_overridable: false,
        advanced: false,
      },
    ],
    settings: () => ({ web: { show_sidebar_counts: shown } }),
  });
  await page.route(/\/api\/sessions(\?.*)?$/, (route) =>
    route.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: { sessions: SESSIONS, workspace_ordering: [] },
    }),
  );
  await page.route(/\/api\/settings(\?.*)?$/, async (route) => {
    if (route.request().method() !== "PATCH") return route.fallback();
    shown = route.request().postDataJSON().web.show_sidebar_counts;
    await route.fulfill({ json: { web: { show_sidebar_counts: shown } } });
  });
  await page.goto("/");
  const header = page.getByTestId("sidebar-group-header").filter({ hasText: "shop" });
  await header.locator("[aria-expanded]").first().click();
  await expect(header.getByTestId("sidebar-group-needs-you-badge")).toBeVisible();

  await page.goto("/settings/layout");
  await page.getByRole("switch", { name: "Show counts in the sidebar" }).click();
  await page.getByRole("button", { name: "Back", exact: true }).click();
  await expect(header.getByTestId("sidebar-group-session-count")).toHaveText("(2)");
  await expect(header.getByTestId("sidebar-group-needs-you-badge")).toHaveCount(0);
  await header.locator("[aria-expanded]").first().click();
  await expect(page.getByTestId("sidebar-session-row").filter({ hasText: "Plan" })).toHaveAccessibleName(
    /waiting for you/,
  );
});
