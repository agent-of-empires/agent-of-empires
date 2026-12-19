// The TopBar's plugin strip: page buttons and status-bar badges that move into a "+N" popover when the header
// cannot fit them.

import { test, expect } from "./helpers/mockedTest";
import { mockStaticApis, mockSessionShellApis } from "./helpers/apiMocks";
import { mockSessionsList } from "./helpers/sessions";
import type { Locator, Page } from "@playwright/test";

const page = (id: string, title: string) => ({
  plugin_id: "acme.kit",
  id,
  title,
  icon: "kanban",
  url: `/api/plugins/acme.kit/pages/${id}`,
  capabilities: ["session.read"],
});
const badge = (id: string, payload: Record<string, unknown>) => ({
  plugin_id: "acme.kit",
  slot: "status-bar",
  id,
  payload,
});

const PAGES = [page("board", "Board"), page("stats", "Stats"), page("alarms", "Alarms")];
const BADGES = [
  badge("attention", { text: "33 need you", tone: "warning", href: "/plugins/acme.kit/board" }),
  badge("usage", { text: "S 80% · 1h49m", tone: "danger" }),
];
// Enough that a phone's header, which has no page buttons, still folds.
const PHONE_BADGES = [...BADGES, badge("builds", { text: "2 builds running", tone: "info" })];

async function routePlugin(p: Page, pages: unknown[], entries: unknown[]) {
  await p.route("**/api/plugins/ui-state", (r) => r.fulfill({ json: { entries, notifications: [], pages } }));
  await p.route("**/api/plugins/acme.kit/pages/*/ticket", (r) => r.fulfill({ status: 204 }));
  await p.route("**/api/plugins/acme.kit/pages/*", (r) =>
    r.fulfill({ contentType: "text/html", body: "<!doctype html><p>page fixture</p>" }),
  );
}

async function mockApis(p: Page, pages: unknown[], entries: unknown[]) {
  await mockStaticApis(p);
  await mockSessionShellApis(p);
  await mockSessionsList(p, () => [
    { id: "sess-a", title: "Build session plugin", project_path: "/tmp/aoe-plugin-example" },
  ]);
  await routePlugin(p, pages, entries);
}

const box = async (l: Locator) => (await l.boundingBox())!;

type Find = (scope: Locator) => Locator;
const pageFinds = (pages: typeof PAGES): Find[] =>
  pages.map(
    ({ title }) =>
      (s: Locator) =>
        s.getByRole("button", { name: title, exact: true }),
  );
const badgeFinds = (badges: typeof BADGES): Find[] =>
  badges.map(
    ({ payload }) =>
      (s: Locator) =>
        s.getByText(payload.text as string, { exact: true }),
  );
const ITEMS: Find[] = [...pageFinds(PAGES), ...badgeFinds(BADGES)];

const shownItems = (p: Page) =>
  p.getByRole("banner").getByTestId("topbar-plugin-strip").locator("[data-strip-key]:not([data-strip-hidden])");

/** Every item sits whole inside the strip's row, or is in the +N popover, and +N counts exactly the latter. */
async function expectEachReachable(p: Page, items = ITEMS) {
  const header = p.getByRole("banner");
  const row = await box(header.getByTestId("topbar-plugin-strip").locator(":scope > div").first());
  const left: Find[] = [];
  for (const find of items) {
    const inline = find(shownItems(p)).filter({ visible: true });
    if ((await inline.count()) === 0) {
      left.push(find);
      continue;
    }
    const b = await box(inline);
    expect(b.x).toBeGreaterThanOrEqual(row.x - 0.5);
    expect(b.x + b.width).toBeLessThanOrEqual(row.x + row.width + 0.5);
  }
  const more = header.getByTestId("topbar-plugin-more");
  if (left.length === 0) {
    await expect(more).toHaveCount(0);
    return;
  }
  await expect(more).toHaveText(`+${left.length}`);
  await more.click();
  const menu = p.getByTestId("topbar-plugin-more-menu");
  for (const find of left) await expect(find(menu)).toBeInViewport({ ratio: 1 });
  await p.keyboard.press("Escape");
  await expect(menu).toHaveCount(0);
}

/** No two of the boxes overlap horizontally. */
async function expectSideBySide(...locators: Locator[]) {
  const boxes = await Promise.all(locators.map(box));
  boxes.sort((a, b) => a.x - b.x);
  for (let i = 1; i < boxes.length; i++) {
    expect(boxes[i].x).toBeGreaterThanOrEqual(boxes[i - 1].x + boxes[i - 1].width - 0.5);
  }
}

test.describe("TopBar plugin strip", () => {
  for (const { name, width, height } of [
    { name: "portrait", width: 390, height: 844 },
    { name: "landscape", width: 844, height: 390 },
  ]) {
    test(`a ${name} phone collapses what does not fit into +N and keeps the core controls clear`, async ({
      page: p,
    }) => {
      await mockApis(p, PAGES, PHONE_BADGES);
      await p.setViewportSize({ width, height });
      await p.goto("/session/sess-a");
      const header = p.getByRole("banner");
      const strip = header.getByTestId("topbar-plugin-strip");
      const more = header.getByTestId("topbar-plugin-more");
      await expect(more).toBeVisible();
      // A floating phone header leaves the pages to the session drawer.
      const floating = width < 768;
      if (floating) await expect(header.getByRole("button", { name: /^(Board|Stats|Alarms)$/ })).toHaveCount(0);
      // Folded, the strip is only as wide as what it shows: "+N" ends it.
      const inner = await box(strip);
      const pad = floating ? 4 : 0;
      expect((await box(more)).x + (await box(more)).width).toBeGreaterThanOrEqual(inner.x + inner.width - pad - 1);
      const title = width < 768 ? header.getByTestId("session-title-pill") : header.getByTestId("session-breadcrumb");
      const controls = [
        ...(width < 768 ? [header.getByTestId("topbar-menu")] : []),
        title,
        header.getByRole("button", { name: "More options" }),
      ];
      for (const control of controls) await expect(control).toBeInViewport({ ratio: 1 });
      await expectSideBySide(...controls, strip);
      // The title keeps a readable width rather than the "Bui…" it was squeezed to.
      expect((await box(title)).width).toBeGreaterThanOrEqual(width < 768 ? 100 : 230);

      await expectEachReachable(p, [...(floating ? [] : pageFinds(PAGES)), ...badgeFinds(PHONE_BADGES)]);

      await more.click();
      const menu = p.getByTestId("topbar-plugin-more-menu");
      await expect(menu).toBeInViewport({ ratio: 1 });
      // The last items move out first: the builds badge is in the popover.
      await expect(menu.getByText("2 builds running")).toBeVisible();
      await p.keyboard.press("Escape");
      await expect(menu).toHaveCount(0);
    });
  }

  for (const url of ["/session/sess-a", "/plugins/acme.kit/board?session=sess-a"]) {
    test(`beside a 480px sidebar, +N and the terminal button stay apart at ${url}`, async ({ page: p }) => {
      await p.addInitScript(() => {
        if (window.origin !== "null") localStorage.setItem("aoe-sidebar-width", "480");
      });
      await mockApis(p, [{ ...page("board", "Board"), placement: "sidebar", split_view: true }], PHONE_BADGES);
      await p.setViewportSize({ width: 1024, height: 800 });
      await p.goto(url);
      const header = p.getByRole("banner");
      const plusN = header.getByTestId("topbar-plugin-more");
      const terminal = header.getByRole("button", { name: "Toggle terminal pane" });
      for (const width of [800, 768]) {
        await p.setViewportSize({ width, height: 800 });
        await expect(async () => {
          for (const part of [plusN, terminal])
            await expect(part, `at ${width}px`).toBeInViewport({ ratio: 1, timeout: 500 });
          await expectSideBySide(plusN, terminal);
        }).toPass({ timeout: 5000 });
        await plusN.focus();
        await p.keyboard.press("Tab");
        await expect(terminal).toBeFocused();
        // A click lands only on the control at its point, so a covered button would fail here.
        await plusN.click();
        await expect(p.getByTestId("topbar-plugin-more-menu")).toBeVisible();
        await p.keyboard.press("Escape");
        await terminal.click();
        await expect(terminal).toHaveAttribute("aria-pressed", "true");
        await terminal.click();
        await expect(terminal).toHaveAttribute("aria-pressed", "false");
      }
    });
  }

  test("beside a 755px inline right panel at 1100px, every header control stays whole and in reach", async ({
    page: p,
  }) => {
    await p.addInitScript(() => {
      if (window.origin !== "null") localStorage.setItem("aoe-split-ratio", "755");
    });
    await mockApis(p, [{ ...page("board", "Board"), placement: "sidebar", split_view: true }], PHONE_BADGES);
    await p.route(
      (url) => url.pathname === "/api/settings",
      (r) => r.fulfill({ json: { web: { auto_open_diff_pane: true } } }),
    );
    await p.setViewportSize({ width: 1100, height: 800 });
    await p.goto("/session/sess-a");
    const header = p.getByRole("banner");
    const controls = [
      header.getByRole("button", { name: "Toggle sidebar" }),
      header.getByRole("button", { name: "Go to dashboard" }),
      header.getByTestId("topbar-plugin-more"),
      header.getByRole("button", { name: "Toggle terminal pane" }),
    ];
    for (const control of controls) await expect(control).toBeInViewport({ ratio: 1 });
    await expectSideBySide(...controls, header.getByTestId("session-breadcrumb"));
    // A trial click passes only when the control itself is what the pointer would hit.
    for (const control of controls) await control.click({ trial: true, timeout: 2000 });
  });

  test("a phone's header gives a page's room to the badges, and a wide screen reaches every page", async ({
    page: p,
  }) => {
    await mockApis(p, [PAGES[0]], [BADGES[0]]);
    await p.setViewportSize({ width: 390, height: 844 });
    await p.goto("/session/sess-a");
    const header = p.getByRole("banner");
    await expect(shownItems(p).getByRole("link", { name: "33 need you" })).toBeVisible();
    await expect(header.getByTestId("topbar-plugin-more")).toHaveCount(0);
    await expect(header.getByRole("button", { name: "Board", exact: true })).toHaveCount(0);

    await routePlugin(p, PAGES, BADGES);
    await p.setViewportSize({ width: 800, height: 900 });
    const menu = p.getByTestId("topbar-plugin-more-menu");
    for (const { id, title } of PAGES) {
      await p.goto("/session/sess-a");
      await expect(header.getByTestId("topbar-plugin-strip")).toBeVisible();
      const inline = shownItems(p).getByRole("button", { name: title, exact: true });
      if (await inline.isVisible()) {
        await inline.click();
      } else {
        await header.getByTestId("topbar-plugin-more").click();
        await menu.getByRole("button", { name: title, exact: true }).click();
        await expect(menu).toHaveCount(0);
      }
      await expect(p).toHaveURL(`/plugins/acme.kit/${id}`);
    }
  });

  test("a link in the +N popover opens its page in the app, without reloading it", async ({ page: p }) => {
    await mockApis(p, [], [...PHONE_BADGES.slice(1), BADGES[0]]);
    await p.setViewportSize({ width: 390, height: 844 });
    await p.goto("/session/sess-a");
    await p.evaluate(() => {
      (window as unknown as { loadMark: boolean }).loadMark = true;
    });
    await p.getByTestId("topbar-plugin-more").click();
    const menu = p.getByTestId("topbar-plugin-more-menu");
    await menu.getByRole("link", { name: "33 need you" }).click();
    await expect(p).toHaveURL("/plugins/acme.kit/board");
    await expect(menu).toHaveCount(0);
    expect(await p.evaluate(() => (window as unknown as { loadMark?: boolean }).loadMark)).toBe(true);
  });
});
