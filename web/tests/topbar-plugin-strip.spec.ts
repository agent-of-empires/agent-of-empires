// The TopBar's plugin strip: page buttons and status-bar badges that move into a "+N" popover when the header
// cannot fit them, and that take taps over a phone's Session.

import { test, expect } from "./helpers/mockedTest";
import { mockStaticApis, mockSessionShellApis } from "./helpers/apiMocks";
import { mockSessionsList } from "./helpers/sessions";
import {
  diffFileResponse,
  diffFilesResponse,
  openDiffFile,
  openDiffSession,
  setupDiffSession,
} from "./helpers/diffMocks";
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
  test("a phone's floating header passes a linked badge's tap to the link", async ({ page: p }) => {
    await mockApis(p, [], [BADGES[0]]);
    await p.setViewportSize({ width: 390, height: 844 });
    await p.goto("/session/sess-a");
    const link = p.getByRole("banner").locator('a[data-plugin-slot="status-bar"]');
    await expect(link).toBeVisible();
    // An actionability-checked click: it fails if the Session under the header would take the tap.
    await link.click();
    await expect(p).toHaveURL("/plugins/acme.kit/board");
  });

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

  for (const split of [false, true]) {
    test(`a long page title and badges leave the header its controls, ${split ? "a Session in the split" : "the page alone"}`, async ({
      page: p,
    }) => {
      const title = "Quarterly release planning board for every team";
      const start = ["release train twelve", "staging is green"].map((text) => ({
        ...badge(text, { text }),
        slot: "header-start",
      }));
      await mockApis(p, [{ ...page("board", title), split_view: true }], [...start, ...PHONE_BADGES]);
      await p.addInitScript((on) => {
        if (window.origin !== "null") localStorage.setItem("aoe-plugin-page-split:acme.kit/board", String(on));
      }, split);
      await p.goto(`/plugins/acme.kit/board${split ? "?session=sess-a" : ""}`);
      const header = p.getByRole("banner");
      const back = p.getByRole("button", { name: "Back", exact: true });
      const heading = header.getByText(title, { exact: true });
      const more = header.getByRole("button", { name: "More options" });
      const plusN = header.getByTestId("topbar-plugin-more");
      const panels = ["Toggle terminal pane", "Panes"].map((name) => header.getByRole("button", { name, exact: true }));

      for (const width of [1280, 1024, 800, 768]) {
        await p.setViewportSize({ width, height: 800 });
        const row = [
          back,
          heading,
          header.getByTestId("topbar-header-start"),
          header.getByRole("button", { name: "Split view" }),
          plusN,
          ...(split ? panels : []),
          more,
        ];
        await expect(async () => {
          for (const part of row) await expect(part, `at ${width}px`).toBeInViewport({ ratio: 1, timeout: 500 });
          await expectSideBySide(...row);
        }).toPass({ timeout: 5000 });
        // The title and the badges both keep a share.
        expect((await box(heading)).width, `title at ${width}px`).toBeGreaterThan(60);
        for (const { payload } of start) {
          const chip = header.locator('[data-plugin-slot="header-start"]', { hasText: payload.text as string });
          expect((await box(chip)).width, `badge at ${width}px`).toBeGreaterThan(30);
          // Its box alone would count a part the group clips.
          await expect(chip, `badge at ${width}px`).toBeInViewport({ ratio: 1 });
        }
        await (split ? panels[1] : plusN).focus();
        await p.keyboard.press("Tab");
        await expect(more).toBeFocused();
      }

      for (const width of [767, 375]) {
        await p.setViewportSize({ width, height: 800 });
        await expect(header).toBeHidden();
        await expect(back).toBeInViewport({ ratio: 1 });
        await expect(p.getByRole("heading", { level: 1, name: title })).toBeInViewport({ ratio: 1 });
      }
    });
  }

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

  test("a phone's badge links take a tap 44px high, in the row and in the popover", async ({ page: p }) => {
    // Just inside the top and bottom of a 44px target centred on the link.
    const edges = async (link: Locator) => {
      const b = await box(link);
      expect(b.height).toBeLessThan(44);
      return [-21, 21].map((dy) => ({ x: b.x + b.width / 2, y: b.y + b.height / 2 + dy }));
    };
    await mockApis(p, [], [BADGES[0]]);
    await p.setViewportSize({ width: 390, height: 844 });
    const inline = shownItems(p).getByRole("link", { name: "33 need you" });
    for (const i of [0, 1]) {
      await p.goto("/session/sess-a");
      await expect(inline).toBeVisible();
      const at = (await edges(inline))[i];
      await p.mouse.click(at.x, at.y);
      await expect(p).toHaveURL("/plugins/acme.kit/board");
    }

    await routePlugin(p, [], [...PHONE_BADGES.slice(1), BADGES[0]]);
    const menu = p.getByTestId("topbar-plugin-more-menu");
    for (const i of [0, 1]) {
      await p.goto("/session/sess-a");
      await p.getByTestId("topbar-plugin-more").click();
      const at = (await edges(menu.getByRole("link", { name: "33 need you" })))[i];
      await p.mouse.click(at.x, at.y);
      await expect(p).toHaveURL("/plugins/acme.kit/board");
    }
  });

  test("a phone's adjacent icon-only badge links each take a 44px tap that stays off the other", async ({
    page: p,
  }) => {
    await mockApis(
      p,
      [],
      [
        badge("bell", { icon: "bell", tooltip: "Alerts", href: "/plugins/acme.kit/board" }),
        badge("star", { icon: "star", tooltip: "Starred", href: "/plugins/acme.kit/stats" }),
      ],
    );
    await p.setViewportSize({ width: 390, height: 844 });
    for (const [name, other, path] of [
      ["Alerts", "Starred", "/plugins/acme.kit/board"],
      ["Starred", "Alerts", "/plugins/acme.kit/stats"],
    ] as const) {
      await p.goto("/session/sess-a");
      const link = shownItems(p).getByRole("link", { name });
      const b = await box(link);
      const o = await box(shownItems(p).getByRole("link", { name: other }));
      // The edge facing the other chip, just inside: the tap must still go to this link.
      const x = o.x > b.x ? b.x + b.width - 1 : b.x + 1;
      await p.mouse.click(x, b.y + b.height / 2 + 20);
      await expect(p).toHaveURL(path);
      expect(b.width + 6).toBeGreaterThanOrEqual(44);
    }
  });

  test("a wide popover stays on a narrow phone's screen", async ({ page: p }) => {
    const wide = badge("wide", {
      items: ["first long badge text", "second long badge text", "third long badge text"].map((text) => ({ text })),
    });
    await mockApis(p, [], [...PHONE_BADGES, wide]);
    for (const width of [320, 360]) {
      await p.setViewportSize({ width, height: 800 });
      await p.goto("/session/sess-a");
      await p.getByTestId("topbar-plugin-more").click();
      const menu = await box(p.getByTestId("topbar-plugin-more-menu"));
      expect(menu.x).toBeGreaterThanOrEqual(12 - 0.5);
      expect(menu.x + menu.width).toBeLessThanOrEqual(width - 0.5);
    }
  });

  test("an open popover stays on screen when its content widens", async ({ page: p }) => {
    await mockApis(p, [], PHONE_BADGES);
    await p.setViewportSize({ width: 320, height: 800 });
    await p.goto("/session/sess-a");
    await p.getByTestId("topbar-plugin-more").click();
    const menu = p.getByTestId("topbar-plugin-more-menu");
    const before = (await box(menu)).width;
    // A wider label arriving by poll, stood in for by a wider first row.
    await menu.evaluate((el) => {
      (el.firstElementChild as HTMLElement).style.minWidth = "290px";
    });
    await expect.poll(async () => (await box(menu)).width).toBeGreaterThan(before);
    const after = await box(menu);
    expect(after.x).toBeGreaterThanOrEqual(12 - 0.5);
    expect(after.x + after.width).toBeLessThanOrEqual(320 - 0.5);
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

  test("a cycling badge shows the same item in the popover, after reopening it and back in the row", async ({
    page: p,
  }) => {
    const cycling = badge("queue", {
      items: [
        { text: "first of queue", group: "queue" },
        { text: "second of queue", group: "queue" },
      ],
    });
    await mockApis(p, PAGES, [...BADGES, cycling]);
    await p.setViewportSize({ width: 800, height: 900 });
    await p.goto("/session/sess-a");
    const more = p.getByRole("banner").getByTestId("topbar-plugin-more");
    const menu = p.getByTestId("topbar-plugin-more-menu");
    await more.click();
    await menu.getByRole("button", { name: /first of queue/ }).click();
    await expect(menu.getByRole("button", { name: /second of queue/ })).toBeVisible();
    await p.keyboard.press("Escape");
    await more.click();
    await expect(menu.getByRole("button", { name: /second of queue/ })).toBeVisible();
    await p.keyboard.press("Escape");
    await p.setViewportSize({ width: 1600, height: 900 });
    await expect(more).toHaveCount(0);
    await expect(shownItems(p).getByRole("button", { name: /second of queue/ })).toBeVisible();
  });

  test("Escape closes only the popover and gives focus back to +N", async ({ page: p }) => {
    await setupDiffSession(p, {
      files: diffFilesResponse([{ path: "src/example.ts" }]),
      contents: diffFileResponse({ path: "src/example.ts" }, "const x = 1;\n", "const x = 2;\n"),
    });
    const many = Array.from({ length: 12 }, (_, i) =>
      badge(`b${i}`, { text: `plugin badge ${i}`, href: "/plugins/acme.kit/board" }),
    );
    await routePlugin(p, PAGES, many);
    await p.setViewportSize({ width: 1280, height: 720 });
    await openDiffSession(p);
    await openDiffFile(p, "example.ts");
    const fileTab = p.getByTestId("main-view-tab-file");
    await expect(fileTab).toHaveAttribute("aria-selected", "true");

    const more = p.getByRole("banner").getByTestId("topbar-plugin-more");
    const menu = p.getByTestId("topbar-plugin-more-menu");
    await more.click();
    await more.focus();
    await p.keyboard.press("Escape");
    await expect(menu).toHaveCount(0);
    await expect(more).toBeFocused();
    await expect(fileTab).toBeVisible();

    await more.click();
    await p.keyboard.press("Tab");
    await expect.poll(() => menu.evaluate((el) => el.contains(document.activeElement))).toBe(true);
    await p.keyboard.press("Escape");
    await expect(menu).toHaveCount(0);
    await expect(more).toBeFocused();
    await expect(fileTab).toBeVisible();

    // Closed, Escape is the app's again.
    await p.keyboard.press("Escape");
    await expect(fileTab).toHaveCount(0);
  });

  test("a click outside the popover leaves focus where the click put it", async ({ page: p }) => {
    await mockApis(p, PAGES, BADGES);
    await p.setViewportSize({ width: 800, height: 900 });
    await p.goto("/session/sess-a");
    const more = p.getByRole("banner").getByTestId("topbar-plugin-more");
    const menu = p.getByTestId("topbar-plugin-more-menu");
    await more.click();
    await p.keyboard.press("Tab");
    await expect.poll(() => menu.evaluate((el) => el.contains(document.activeElement))).toBe(true);
    await p.mouse.click(400, 600);
    await expect(menu).toHaveCount(0);
    await expect(more).not.toBeFocused();
  });

  test("focus on a popover item follows it back into the row as the window widens", async ({ page: p }) => {
    await mockApis(p, PAGES, BADGES);
    await p.setViewportSize({ width: 800, height: 900 });
    await p.goto("/session/sess-a");
    await p.getByRole("banner").getByTestId("topbar-plugin-more").click();
    const menu = p.getByTestId("topbar-plugin-more-menu");
    const inMenu = menu.getByRole("button").first();
    const name = (await inMenu.getAttribute("aria-label")) ?? (await inMenu.textContent())!;
    await inMenu.focus();
    await p.setViewportSize({ width: 1600, height: 900 });
    await expect(menu).toHaveCount(0);
    await expect(shownItems(p).getByRole("button", { name, exact: true })).toBeFocused();
  });

  test("a focused +N that goes as the window widens leaves focus on the row's last control", async ({ page: p }) => {
    // The unlinked usage badge comes last and cannot take focus.
    await mockApis(p, PAGES, BADGES);
    await p.setViewportSize({ width: 800, height: 900 });
    await p.goto("/session/sess-a");
    const more = p.getByRole("banner").getByTestId("topbar-plugin-more");
    await more.focus();
    await p.setViewportSize({ width: 1600, height: 900 });
    await expect(more).toHaveCount(0);
    await expect(shownItems(p).getByRole("link", { name: "33 need you" })).toBeFocused();
  });

  test("focus on one chip of a several-link badge comes back to that chip in the row", async ({ page: p }) => {
    const links = badge("links", {
      items: [
        { text: "first link", href: "/plugins/acme.kit/board" },
        { text: "second link", href: "/plugins/acme.kit/stats" },
      ],
    });
    await mockApis(p, PAGES, [...BADGES, links]);
    await p.setViewportSize({ width: 800, height: 900 });
    await p.goto("/session/sess-a");
    await p.getByRole("banner").getByTestId("topbar-plugin-more").click();
    await p.getByTestId("topbar-plugin-more-menu").getByRole("link", { name: "second link" }).focus();
    await p.setViewportSize({ width: 1800, height: 900 });
    await expect(shownItems(p).getByRole("link", { name: "second link" })).toBeFocused();
  });

  test("a phone's +N takes a tap anywhere in its 44px target", async ({ page: p }) => {
    await mockApis(p, PAGES, BADGES);
    await p.setViewportSize({ width: 390, height: 844 });
    await p.goto("/session/sess-a");
    const b = await box(p.getByTestId("topbar-plugin-more"));
    expect(b.width).toBeLessThan(44);
    // Just inside the target's top-left and bottom-right corners, outside the drawn chip.
    const reach = { x: (44 - b.width) / 2 - 1, y: (44 - b.height) / 2 - 1 };
    for (const [x, y] of [
      [b.x - reach.x, b.y - reach.y],
      [b.x + b.width + reach.x, b.y + b.height + reach.y],
    ]) {
      await p.mouse.click(x, y);
      await expect(p.getByTestId("topbar-plugin-more-menu")).toBeVisible();
      await p.keyboard.press("Escape");
      await expect(p.getByTestId("topbar-plugin-more-menu")).toHaveCount(0);
    }
  });

  test("a focused sidebar page whose header button lands in the popover hands focus to +N", async ({ page: p }) => {
    const header = Array.from({ length: 16 }, (_, i) => ({ ...page(`p${i}`, `Page ${i}`), placement: "header" }));
    await mockApis(p, [...header, { ...page("stats", "Stats"), placement: "sidebar" }], BADGES);
    await p.setViewportSize({ width: 900, height: 900 });
    await p.goto("/plugins/acme.kit/stats");
    const sidebarRow = p.getByRole("navigation", { name: "Sidebar actions" }).getByRole("button", { name: "Stats" });
    await sidebarRow.focus();
    await p.keyboard.press("ControlOrMeta+b");
    await expect(sidebarRow).toBeHidden();
    await expect(shownItems(p).getByRole("button", { name: "Stats", exact: true })).toHaveCount(0);
    await expect(p.getByRole("banner").getByTestId("topbar-plugin-more")).toBeFocused();
  });

  test("a wide screen shows every page and badge with no +N", async ({ page: p }) => {
    await mockApis(p, PAGES, BADGES);
    await p.setViewportSize({ width: 1440, height: 900 });
    await p.goto("/session/sess-a");
    const header = p.getByRole("banner");
    for (const { title } of PAGES) await expect(header.getByRole("button", { name: title, exact: true })).toBeVisible();
    await expect(header.getByText("33 need you")).toBeVisible();
    await expect(header.getByText("S 80% · 1h49m")).toBeVisible();
    await expect(header.getByTestId("topbar-plugin-more")).toHaveCount(0);
  });

  test("the strip gives way as the window narrows and takes items back as it widens", async ({ page: p }) => {
    await mockApis(p, PAGES, BADGES);
    await p.setViewportSize({ width: 1440, height: 900 });
    await p.goto("/session/sess-a");
    const more = p.getByRole("banner").getByTestId("topbar-plugin-more");
    await expect(p.getByRole("banner").getByText("S 80% · 1h49m")).toBeVisible();
    await expect(more).toHaveCount(0);
    await p.setViewportSize({ width: 800, height: 900 });
    await expect(more).toBeVisible();
    await expectEachReachable(p);
    await p.setViewportSize({ width: 1440, height: 900 });
    await expect(more).toHaveCount(0);
    await expectEachReachable(p);
  });
});
