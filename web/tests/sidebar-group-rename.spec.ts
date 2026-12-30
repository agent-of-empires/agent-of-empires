// #7824: a Group is renamed in place from its header's menu, opened by a right-click or, on a phone, a long press.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { sessionResponse } from "./helpers/sessions";
import { openMobileSidebar } from "./helpers/sidebar";
import { iPhone13 } from "./helpers/viewports";

/** Serves one Session in the Group `team/web`, listed by Groups, and moves it where a rename sends it. */
async function serve(page: Page) {
  let path = "team/web";
  const renames: unknown[] = [];
  await page.route(/\/api\/sessions(\?.*)?$/, (route) =>
    route.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": String(renames.length + 1) },
      json: {
        sessions: [sessionResponse({ id: "plan", title: "Plan", project_path: "/repo/shop", group_path: path })],
        workspace_ordering: [],
        sidebar_view: { group_by: "group", sort: "custom" },
      },
    }),
  );
  await page.route("**/api/groups", (route) => {
    if (route.request().method() !== "PATCH") return route.fallback();
    const body = route.request().postDataJSON();
    renames.push(body);
    path = body.target.path;
    return route.fulfill({ status: 204, body: "" });
  });
  return renames;
}

const RENAMED = [
  {
    source: { profile: "default", path: "team/web" },
    target: { profile: "default", path: "team/app" },
    expected_session_ids: ["plan"],
  },
];

async function renameTo(page: Page, name: string) {
  const field = page.getByRole("textbox", { name: "Group name" });
  await expect(field).toBeFocused();
  const selected = await field.evaluate((el: HTMLInputElement) => el.value.slice(el.selectionStart!, el.selectionEnd!));
  expect(selected).toBe("web");
  await field.fill(name);
  await field.press("Enter");
  await expect(field).toHaveCount(0);
}

test("right-click renames a Group, keeping its parent", async ({ page }) => {
  const renames = await serve(page);
  await page.goto("/");
  const header = page.getByTestId("sidebar-group-header");
  await expect(header).toContainText("team / web");
  await header.click({ button: "right" });
  await page.getByTestId("sidebar-group-context-menu-rename").click();
  await renameTo(page, "app");
  expect(renames).toEqual(RENAMED);
  await expect(header).toContainText("team / app");
  // The renamed header takes focus once the refresh mounts it.
  await expect(header.getByRole("button", { expanded: true })).toBeFocused();
});

test("Tab out of an unchanged name leaves focus where Tab sent it", async ({ page }) => {
  await serve(page);
  await page.goto("/");
  const header = page.getByTestId("sidebar-group-header");
  await header.click({ button: "right" });
  await page.getByTestId("sidebar-group-context-menu-rename").click();
  const field = page.getByRole("textbox", { name: "Group name" });
  await expect(field).toBeFocused();
  await field.press("Tab");
  await expect(field).toHaveCount(0);
  await expect(header.getByRole("button", { expanded: true })).not.toBeFocused();
  expect(await page.evaluate(() => document.activeElement !== document.body)).toBe(true);
});

test.describe("on a phone", () => {
  test.use(iPhone13);

  test("a long press on the header opens the same Rename", async ({ page }) => {
    const renames = await serve(page);
    await page.clock.install();
    await page.goto("/");
    await openMobileSidebar(page);
    const box = (await page.getByTestId("sidebar-group-header").boundingBox())!;
    await page.clock.pauseAt(new Date(Date.now() + 1000));
    const cdp = await page.context().newCDPSession(page);
    const at = [{ x: box.x + box.width / 2, y: box.y + box.height / 2, id: 1 }];
    await cdp.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: at });
    await page.clock.runFor(500);
    await expect(page.getByTestId("sidebar-group-context-menu-rename")).toBeVisible();
    await cdp.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
    // The press also started a sidebar drag, and dnd-kit swallows clicks until 50 ms after it ends; a finger is slower.
    await page.clock.runFor(100);
    await page.getByTestId("sidebar-group-context-menu-rename").click();
    await page.clock.resume();
    await renameTo(page, "app");
    expect(renames).toEqual(RENAMED);
  });
});

test("a drag that starts in the name field moves no Group", async ({ page }) => {
  const sessions = [
    sessionResponse({ id: "plan", title: "Plan", project_path: "/repo/shop", group_path: "web" }),
    sessionResponse({ id: "docs", title: "Docs", project_path: "/repo/shop", group_path: "api" }),
  ];
  await page.route(/\/api\/sessions(\?.*)?$/, (route) =>
    route.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: { sessions, workspace_ordering: [], sidebar_view: { group_by: "group", sort: "custom" } },
    }),
  );
  const reorders: string[] = [];
  page.on("request", (r) => void (r.url().includes("/api/reorder") && reorders.push(r.method())));
  await page.goto("/");
  const headers = page.getByTestId("sidebar-group-header");
  await expect(headers).toHaveCount(2);
  const order = await headers.allTextContents();
  const web = headers.filter({ hasText: "web" });
  await web.click({ button: "right" });
  await page.getByTestId("sidebar-group-context-menu-rename").click();
  const field = page.getByRole("textbox", { name: "Group name" });
  const from = (await field.boundingBox())!;
  const to = (await headers.filter({ hasText: "api" }).boundingBox())!;
  await page.mouse.move(from.x + 2, from.y + from.height / 2);
  await page.mouse.down();
  await page.mouse.move(to.x + 40, to.y + to.height / 2, { steps: 12 });
  await page.mouse.up();
  await expect(field).toBeFocused();
  // A drag would have reordered the headers as it dropped.
  expect((await headers.allTextContents()).map((t) => t.includes("api"))).toEqual(order.map((t) => t.includes("api")));
  expect(reorders).toEqual([]);
});
