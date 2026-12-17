// A plugin page's tabs in the dashboard header, asked for over the page bridge (`header.tabs`).

import { test, expect } from "./helpers/mockedTest";
import { mockStaticApis, mockSessionShellApis } from "./helpers/apiMocks";
import { mockSessionsList } from "./helpers/sessions";
import type { Page } from "@playwright/test";

const DESKS = {
  plugin_id: "acme.desks",
  id: "desks",
  title: "Desks",
  icon: "layout-grid",
  url: "/api/plugins/acme.desks/pages/desks",
  capabilities: [],
  placement: "sidebar",
  split_view: true,
};

const TABS = [
  { id: "all", title: "All", icon: "layout-grid", count: 9 },
  { id: "build", title: "Build desk", icon: "hammer", count: 4 },
  { id: "review", title: "Review desk", icon: "eye", count: 3, mark: { icon: "pause", tone: "muted" } },
  { id: "docs", title: "Documentation desk", icon: "book", count: 2 },
  { id: "triage", title: "Triage desk", icon: "inbox", count: 11 },
  { id: "release", title: "Release desk", icon: "rocket" },
  { id: "manage", title: "Manage desks", icon: "settings-2", iconOnly: true },
];

// Sends its tabs once the host says it draws them, and lists the picks it hears.
const fixture = (tabs: typeof TABS, selected: string | null) => `<!doctype html><p id="picks">picks:</p><script>
const { port1, port2 } = new MessageChannel();
port1.onmessage = ({ data }) => {
  if (data.event === "context" && data.data.headerTabs)
    port1.postMessage({ aoeBridge: 1, id: 2, method: "header.tabs", params: ${JSON.stringify({ tabs, selected })} });
  if (data.event === "tab") document.getElementById("picks").textContent += " " + data.data.id;
};
parent.postMessage({ aoeBridge: 1, id: 1, method: "ready", params: { nonce: location.hash.slice(1) } }, "*", [port2]);
</script>`;

async function openDesks(
  page: Page,
  size: { width: number; height: number },
  placement = "sidebar",
  body = fixture(TABS, "all"),
) {
  await page.setViewportSize(size);
  await mockStaticApis(page);
  await mockSessionShellApis(page);
  await mockSessionsList(page, () => [{ id: "sess-a", title: "Ethiopians", project_path: "/tmp/agent-of-empires" }]);
  await page.route("**/api/plugins/ui-state", (r) =>
    r.fulfill({ json: { entries: [], notifications: [], pages: [{ ...DESKS, placement }] } }),
  );
  await page.route(`**${DESKS.url}/ticket`, (r) => r.fulfill({ status: 204 }));
  await page.route(`**${DESKS.url}`, (r) => r.fulfill({ contentType: "text/html", body }));
  await page.goto("/plugins/acme.desks/desks");
  const tablist = page.getByRole("tablist", { name: "Desks" });
  await expect(tablist).toBeVisible();
  return {
    tablist,
    tab: (name: string) => tablist.getByRole("tab", { name, exact: true }),
    picks: page.frameLocator("[data-testid=plugin-page-frame]").locator("#picks"),
  };
}

test("a wide header shows the tabs in place of the title, folding them as it narrows", async ({ page }) => {
  const { tablist, tab, picks } = await openDesks(page, { width: 1600, height: 600 });
  const banner = page.getByRole("banner");
  await expect(tablist.getByRole("tab")).toHaveText([
    "All9",
    "Build desk4",
    "Review desk3",
    "Documentation desk2",
    "Triage desk11",
    "Release desk",
    "",
  ]);
  await expect(banner.getByTitle("Desks", { exact: true })).toHaveCount(0);

  await tab("Build desk").click();
  await expect(tab("Build desk")).toHaveAttribute("aria-selected", "true");
  await expect(picks).toHaveText("picks: build");
  await page.keyboard.press("ArrowRight");
  await expect(tab("Review desk")).toBeFocused();
  await expect(picks).toHaveText("picks: build review");

  // Titles go first, all but the selected tab's.
  await page.setViewportSize({ width: 900, height: 600 });
  await expect(tablist.getByRole("tab")).toHaveText(["9", "4", "Review desk3", "2", "11", "", ""]);
  await page.setViewportSize({ width: 768, height: 600 });
  const more = banner.getByRole("button", { name: /more tab/ });
  await expect(more).toBeVisible();
  await expect(tab("Review desk")).toBeInViewport({ ratio: 1 });
  await expect(banner.getByRole("button", { name: "More options" })).toBeInViewport({ ratio: 1 });

  // Every tab is whole in the bar or an item of the menu, and "+N" counts the menu's.
  await more.click();
  const inMenu = page.getByRole("menu").getByRole("menuitem");
  const behind = (await inMenu.allTextContents()).map((text) => text.replace(/\d+$/, ""));
  const shown = await tablist.getByRole("tab").evaluateAll((els) => els.map((el) => el.ariaLabel));
  expect([...shown, ...behind].sort()).toEqual(TABS.map((t) => t.title).sort());
  await expect(more.getByText(`+${behind.length}`, { exact: true })).toBeVisible();
  for (const name of shown) await expect(tab(name!)).toBeInViewport({ ratio: 1 });

  // A click on the page's frame closes the menu.
  await page.mouse.click(600, 500);
  await expect(page.getByRole("menu")).toHaveCount(0);
  await more.click();
  await page.getByRole("menuitem", { name: "Manage desks" }).click();
  await expect(tab("Manage desks")).toBeFocused();
  await expect(picks).toHaveText("picks: build review manage");
});

test("a phone shows the tabs in the title's pill, the rest behind +N", async ({ page }) => {
  const { tablist, tab, picks } = await openDesks(page, { width: 390, height: 844 });
  await expect(page.getByRole("heading", { level: 1 })).toHaveCount(0);
  await expect(tablist.getByRole("tab").first()).toHaveText("All9");
  // Read in one go: a late font can move a tab into the menu.
  const sizes = await tablist.getByRole("tab").evaluateAll((els) => els.map((el) => el.getBoundingClientRect()));
  expect(Math.min(...sizes.map((r) => r.width))).toBeGreaterThanOrEqual(44);
  expect(new Set(sizes.map((r) => r.height))).toEqual(new Set([44]));

  await page.getByRole("button", { name: /more tab/ }).click();
  const menu = page.getByRole("menu");
  await expect(menu).toBeInViewport({ ratio: 1 });
  await menu.getByRole("menuitem", { name: "Documentation desk" }).click();
  await expect(menu).toHaveCount(0);
  await expect(tab("Documentation desk")).toHaveAttribute("aria-selected", "true");
  await expect(tab("Documentation desk")).toBeInViewport({ ratio: 1 });
  await expect(picks).toHaveText("picks: docs");
  await expect(page.getByTestId("topbar-menu")).toBeInViewport({ ratio: 1 });
});

test("a focused item of the +N menu hands its focus to the tab once all fit", async ({ page }) => {
  const { tab } = await openDesks(page, { width: 768, height: 600 });
  // Its long title leaves no room for every tab.
  await tab("Documentation desk").click();
  const more = page.getByRole("button", { name: /more tab/ });
  await more.click();
  await page.getByRole("menuitem", { name: "Manage desks" }).focus();
  await page.setViewportSize({ width: 1600, height: 600 });
  await expect(more).toHaveCount(0);
  await expect(tab("Manage desks")).toBeFocused();
});

for (const placement of ["sidebar", "header"]) {
  test(`a ${placement} page's focused tab keeps its focus across the phone breakpoint`, async ({ page }) => {
    const { tab } = await openDesks(page, { width: 1280, height: 600 }, placement);
    await tab("Build desk").click();
    for (const width of [767, 768, 390, 1280]) {
      await page.setViewportSize({ width, height: 600 });
      // A phone's bar is the only one drawn as a pill.
      await expect(page.locator("[data-page-tabs] .float-control")).toHaveCount(width < 768 ? 1 : 0);
      await expect(tab("Build desk"), `at ${width}px`).toBeFocused();
    }
  });
}

test("focus on a tab that moves behind +N goes to its button, and focus elsewhere stays", async ({ page }) => {
  const icons = fixture([{ id: "manage", title: "Manage desks", icon: "settings-2", iconOnly: true }], null);
  const { tab } = await openDesks(page, { width: 1280, height: 600 }, "header", icons);
  const more = page.getByRole("button", { name: /more tab/ });
  await tab("Manage desks").focus();
  await page.setViewportSize({ width: 390, height: 600 });
  await expect(more).toBeFocused();

  await page.setViewportSize({ width: 1280, height: 600 });
  await expect(tab("Manage desks")).toBeFocused();
  await page.locator("[data-testid=plugin-page-frame]").focus();
  await page.setViewportSize({ width: 390, height: 600 });
  await expect(more).toBeVisible();
  await expect(page.locator("[data-testid=plugin-page-frame]")).toBeFocused();
});

test("Tab and Shift+Tab leave the +N menu and close it", async ({ page }) => {
  const { tab } = await openDesks(page, { width: 390, height: 844 });
  const more = page.getByRole("button", { name: /more tab/ });
  for (const [key, neighbour] of [
    ["Tab", page.getByRole("button", { name: "More options" })],
    ["Shift+Tab", tab("All")],
  ] as const) {
    await more.focus();
    await page.keyboard.press("Enter");
    await expect(page.getByRole("menuitem").first()).toBeFocused();
    await page.keyboard.press(key);
    await expect(page.getByRole("menu")).toHaveCount(0);
    await expect(neighbour).toBeFocused();
  }
});

test("a header page has its tabs after Back, and in its own title row on a phone", async ({ page }) => {
  const { tablist, picks } = await openDesks(page, { width: 1280, height: 600 }, "header");
  const title = page.getByTitle("Desks", { exact: true }).and(page.locator("span"));
  await expect(title).toBeHidden();
  const back = (await page.getByRole("button", { name: "Back", exact: true }).boundingBox())!;
  expect((await tablist.boundingBox())!.x).toBeGreaterThan(back.x + back.width);

  await page.setViewportSize({ width: 390, height: 844 });
  const row = page.getByTestId("plugin-page-header");
  await expect(row.getByRole("tablist", { name: "Desks" })).toBeVisible();
  await row.getByRole("tab", { name: "Build desk" }).click();
  await expect(picks).toHaveText("picks: build");
});
