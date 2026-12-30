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
  if (data.event === "tabMoved") document.getElementById("picks").textContent += " " + data.data.id + ">" + data.data.to;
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

test("a movable tab is dragged to another one's place, with a mouse and with a finger that rests first", async ({
  page,
}) => {
  const fixed = ["all", "manage"];
  const movable = TABS.map((t) => ({ ...t, movable: !fixed.includes(t.id) }));
  const { tablist, tab, picks } = await openDesks(
    page,
    { width: 1600, height: 700 },
    "sidebar",
    fixture(movable, "all"),
  );
  const ids = () => tablist.getByRole("tab").evaluateAll((all) => all.map((t) => (t as HTMLElement).dataset.tab));
  const at = async (name: string) => {
    const box = (await tab(name).boundingBox())!;
    return { x: box.x + box.width / 2, y: box.y + box.height / 2 };
  };
  let [from, to] = [await at("Triage desk"), await at("Build desk")];
  await page.mouse.move(from.x, from.y);
  await page.mouse.down();
  // Low enough to be over the page's frame.
  await page.mouse.move(to.x, to.y + 300, { steps: 12 });
  await page.mouse.up();
  expect(await ids()).toEqual(["all", "triage", "build", "review", "docs", "release", "manage"]);
  await expect(picks).toHaveText("picks: triage>build");

  // A tab that stays: neither it nor what is dropped on it moves.
  [from, to] = [await at("All"), await at("Review desk")];
  await page.mouse.move(from.x, from.y);
  await page.mouse.down();
  await page.mouse.move(to.x, to.y, { steps: 12 });
  await page.mouse.up();
  await expect(picks).toHaveText("picks: triage>build");

  const cdp = await page.context().newCDPSession(page);
  await cdp.send("Emulation.setTouchEmulationEnabled", { enabled: true });
  const touch = (type: "touchStart" | "touchMove" | "touchEnd", x?: number) =>
    cdp.send("Input.dispatchTouchEvent", { type, touchPoints: x === undefined ? [] : [{ x, y: from.y }] });
  [from, to] = [await at("Triage desk"), await at("Build desk")];
  for (const rests of [false, true]) {
    await touch("touchStart", from.x);
    // The hold itself is what is tested: a finger that moves before 150 ms swipes.
    if (rests) await page.waitForTimeout(250);
    for (let i = 1; i <= 10; i++) await touch("touchMove", from.x + ((to.x - from.x) * i) / 10);
    await touch("touchEnd");
    await expect(picks).toHaveText(rests ? "picks: triage>build triage>build" : "picks: triage>build");
  }
  expect((await ids()).slice(0, 3)).toEqual(["all", "build", "triage"]);
});
