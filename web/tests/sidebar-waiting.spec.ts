// A Session waiting for you stands out in the sidebar (#6427): its row is tinted and says so to a screen
// reader, and its group's header counts it in the waiting colour, a count that stays when the group is collapsed.

import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import { sessionResponse } from "./helpers/sessions";
import { installSidebarMocks } from "./helpers/sidebarMocks";
import { iPhone13 } from "./helpers/viewports";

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

for (const [waitingCount, errorCount] of [
  [1, 1],
  [12, 123],
  [123, 12],
] as const) {
  test(`the compact rail keeps both pills inside marked and nested headers (waiting ${waitingCount}, errors ${errorCount})`, async ({
    page,
  }) => {
    await installSidebarMocks(page, {
      sessions: (["Waiting", "Error"] as const).flatMap((status) =>
        Array.from({ length: status === "Waiting" ? waitingCount : errorCount }, (_, index) => ({
          id: `${status}-${index}`,
          title: `${status}-${index}`,
          project_path: "/repo/shop",
          branch: "shared",
          group: "nested",
          fields: { status },
        })),
      ),
    });
    await page.route("**/api/projects*", (route) =>
      route.fulfill({ json: [{ name: "shop", path: "/repo/shop", scope: "global", pinned: true }] }),
    );
    await page.setViewportSize({ width: 1280, height: 900 });
    await page.goto("/");
    const rail = page.getByRole("navigation", { name: "Sessions sidebar" });
    const marked = rail
      .getByTestId("sidebar-group-header")
      .filter({ has: page.getByTestId("sidebar-group-pinned-marker") });
    const nested = rail.getByTestId("sidebar-nested-subgroup").getByTestId("sidebar-group-header");
    await expect(marked).toBeVisible();
    await expect(nested).toBeVisible();
    await page.getByRole("separator", { name: "Resize sidebar" }).focus();
    await page.keyboard.press("Home");
    await expect(rail).toHaveAttribute("data-compact", "true");
    for (const fontSize of ["100%", "150%", "200%"]) {
      await page.locator("html").evaluate((el, size) => (el.style.fontSize = size), fontSize);
      for (const header of [marked, nested]) {
        const attention = header.getByTestId("sidebar-group-attention-badge");
        const waiting = header.getByTestId("sidebar-group-waiting-badge");
        await expect(attention).toBeVisible();
        await expect(waiting).toBeVisible();
        await expect(attention).toHaveAttribute("aria-label", `${errorCount} needing attention`);
        await expect(waiting).toContainText(`${waitingCount} waiting for you`);
        await expect(header.locator("button[aria-expanded]")).toHaveAccessibleName(
          new RegExp(`${errorCount} needing attention.*${waitingCount} waiting for you`),
        );
        const railBox = (await rail.boundingBox())!;
        for (const pill of [attention, waiting]) {
          const box = (await pill.boundingBox())!;
          expect(box.x).toBeGreaterThanOrEqual(railBox.x);
          expect(box.x + box.width).toBeLessThanOrEqual(railBox.x + railBox.width);
        }
      }
    }
  });
}

test.describe("on a phone", () => {
  test.use(iPhone13);

  test("a waiting row says so in its second line, once to a screen reader", async ({ page }) => {
    await page.route(/\/api\/sessions(\?.*)?$/, (route) =>
      route.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
        json: { sessions: SESSIONS, workspace_ordering: [] },
      }),
    );
    await page.goto("/");
    await page.getByTestId("topbar-menu").click();
    const row = page.getByTestId("sidebar-session-row").filter({ hasText: "Plan" });
    await expect(row.getByTestId("sidebar-row-status-line")).toHaveText("Waiting for you");
    await expect(row).toHaveAccessibleName(/^\S*\s*Plan\s*Waiting for you$/);
  });
});
