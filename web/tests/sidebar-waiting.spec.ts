// A Session waiting for you stands out in the sidebar (#6427): its row is tinted and says so to a screen
// reader, and its group's header counts it in an amber pill that stays when the group is collapsed.

import { test, expect } from "./helpers/mockedTest";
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
  const pill = header.getByTestId("sidebar-group-waiting-badge");
  await expect(pill).toBeVisible();
  await expect(pill).toContainText("1 waiting for you");
  await expect(
    page.getByTestId("sidebar-group-header").filter({ hasText: "docs" }).getByTestId("sidebar-group-waiting-badge"),
  ).toHaveCount(0);

  await header.locator("[aria-expanded]").first().click();
  await expect(header.locator("[aria-expanded]").first()).toHaveAttribute("aria-expanded", "false");
  await expect(row("Plan")).toHaveCount(0);
  await expect(pill).toBeVisible();
});

test("in the 88px compact rail a group's pills stay inside the rail, red above amber", async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("aoe-web-settings", JSON.stringify({ sidebarCompact: true })));
  const sessions = [
    sessionResponse({ id: "a", title: "Plan", project_path: "/repo/shop", status: "Waiting" }),
    sessionResponse({ id: "b", title: "Build", project_path: "/repo/shop", status: "Error" }),
    sessionResponse({ id: "c", title: "Notes", project_path: "/repo/docs", status: "Waiting" }),
    sessionResponse({ id: "d", title: "Lint", project_path: "/repo/docs", status: "Running" }),
  ];
  await page.route(/\/api\/sessions(\?.*)?$/, (route) =>
    route.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: { sessions, workspace_ordering: [] },
    }),
  );
  await page.setViewportSize({ width: 1280, height: 720 });
  await page.goto("/");
  const header = (name: string) => page.getByTestId("sidebar-group-header").filter({ hasText: name });
  await expect(header("shop").getByTestId("sidebar-group-attention-badge")).toBeVisible();

  // (group, has a red pill)
  for (const [name, red] of [
    ["docs", false],
    ["shop", true],
  ] as const) {
    const boxes = await header(name).evaluate((h) => {
      let clip = h.parentElement;
      while (clip && getComputedStyle(clip).overflowX === "visible") clip = clip.parentElement;
      const box = (id: string) => h.querySelector(`[data-testid="${id}"]`)?.getBoundingClientRect().toJSON() ?? null;
      return {
        clip: clip!.getBoundingClientRect().toJSON(),
        red: box("sidebar-group-attention-badge"),
        amber: box("sidebar-group-waiting-badge"),
      };
    });
    expect(boxes.clip.width, "the compact rail").toBe(88);
    expect(boxes.amber, name).not.toBeNull();
    for (const pill of [boxes.amber, boxes.red]) {
      if (!pill) continue;
      expect(pill.left, `${name}: inside the rail`).toBeGreaterThanOrEqual(boxes.clip.left);
      expect(pill.right, `${name}: inside the rail`).toBeLessThanOrEqual(boxes.clip.right);
    }
    if (red) expect(boxes.red!.bottom, "red above amber").toBeLessThanOrEqual(boxes.amber!.top);
    else expect(boxes.red).toBeNull();
  }
  await expect(header("shop").getByTestId("sidebar-group-waiting-badge")).toContainText("1 waiting for you");
});
