// #7679: what needs you is counted in the unread colour, turning to the waiting colour when a Session waits; errors
// are counted in red. The unread and error counts read at 4.5:1 on the sidebar. Checked in a dark and a light builtin,
// on a phone and a desktop, and the toggles' counts in a grey user palette.

import type { Locator } from "@playwright/test";
import { mockAcpSession, openStructuredSession, usageUpdated } from "./helpers/acpMock";
import { test, expect } from "./helpers/mockedTest";
import { sessionResponse } from "./helpers/sessions";
import { iPhone13 } from "./helpers/viewports";

// What resolved.rs projects for these builtins: the roles the counts use, and the surfaces and text around them.
const THEMES = {
  empire: {
    appearance: "dark",
    cssVars: {
      "--color-surface-950": "#080d17",
      "--color-surface-900": "#0f172a",
      "--color-surface-850": "#1b2335",
      "--color-surface-800": "#222a3b",
      "--color-surface-700": "#334155",
      "--color-status-waiting": "#fbbf24",
      "--color-status-waiting-text": "#fbbf24",
      "--color-status-unread": "#38bdf8",
      "--color-status-unread-text": "#38bdf8",
      "--color-status-unread-badge-text": "#38bdf8",
      "--color-status-error": "#ef4444",
      "--color-status-error-text": "#f15757",
      "--color-status-error-count": "#ef44441a",
      "--color-status-error-count-text": "#f15a5a",
      "--color-status-unread-count": "#38bdf81a",
      "--color-status-unread-count-text": "#38bdf8",
      "--color-status-waiting-count": "#fbbf2426",
      "--color-status-waiting-count-text": "#fbbf24",
      "--color-text-primary": "#e2e8f0",
      "--color-text-secondary": "#acb7c8",
      "--color-text-dim": "#8693a5",
    },
  },
  "catppuccin-latte": {
    appearance: "light",
    cssVars: {
      "--color-surface-950": "#e3e5e9",
      "--color-surface-900": "#eff1f5",
      "--color-surface-850": "#f5f6f9",
      "--color-surface-800": "#e8eaee",
      "--color-surface-700": "#bcc0cc",
      "--color-status-warning": "#fe640b",
      "--color-status-warning-text": "#9d3e07",
      "--color-status-waiting": "#da5609",
      "--color-status-waiting-text": "#943a06",
      "--color-status-unread": "#7287fd",
      "--color-status-unread-text": "#445198",
      "--color-status-unread-badge-text": "#445198",
      "--color-status-error": "#d20f39",
      "--color-status-error-text": "#ac0c2f",
      "--color-status-error-count": "#d20f391a",
      "--color-status-error-count-text": "#ac0c2f",
      "--color-status-unread-count": "#7287fd1a",
      "--color-status-unread-count-text": "#445198",
      "--color-status-waiting-count": "#da560926",
      "--color-status-waiting-count-text": "#943a06",
      "--color-text-primary": "#2f3141",
      "--color-text-secondary": "#0f4c57",
      "--color-text-dim": "#5d5f67",
    },
  },
} as const;

const SESSIONS = [
  sessionResponse({ id: "plan", title: "Plan", project_path: "/repo/shop", status: "Waiting" }),
  sessionResponse({ id: "read", title: "Read", project_path: "/repo/shop", status: "Idle", unread: true }),
  sessionResponse({ id: "notes", title: "Notes", project_path: "/repo/docs", status: "Idle", unread: true }),
  sessionResponse({ id: "build", title: "Build", project_path: "/repo/ops", status: "Error" }),
];

const rgb = (hex: string) => `rgb(${[1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16)).join(", ")})`;

/** The element's text colour, and its contrast on its background laid over the ones behind it down to an opaque one. */
const ink = (el: Locator) =>
  el.evaluate((node) => {
    // A canvas reads any CSS colour, tints in oklab included, and composites the layers as the page does.
    const ctx = document.createElement("canvas").getContext("2d", { willReadFrequently: true })!;
    const paint = (colours: string[]) => {
      ctx.clearRect(0, 0, 1, 1);
      for (const c of colours) {
        ctx.fillStyle = c;
        ctx.fillRect(0, 0, 1, 1);
      }
      return Array.from(ctx.getImageData(0, 0, 1, 1).data);
    };
    const layers: string[] = [];
    for (let n: Element | null = node; n; n = n.parentElement) {
      const bg = getComputedStyle(n).backgroundColor;
      layers.unshift(bg);
      if (paint([bg])[3] === 255) break;
    }
    const lum = (c: number[]) => {
      const [r, g, b] = c.map((v) => (v / 255 <= 0.03928 ? v / 255 / 12.92 : ((v / 255 + 0.055) / 1.055) ** 2.4));
      return 0.2126 * r! + 0.7152 * g! + 0.0722 * b!;
    };
    const color = getComputedStyle(node).color;
    const [a, b] = [lum(paint([color]).slice(0, 3)), lum(paint(layers).slice(0, 3))];
    return { color, contrast: (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05) };
  });

/** Serves `vars` as the current theme and SESSIONS as the session list. */
const serveTheme =
  (name: string, appearance: string, vars: Record<string, string>) => async (page: import("@playwright/test").Page) => {
    await page.route("**/api/theme/current", (route) =>
      route.fulfill({
        json: {
          name,
          source: "builtin",
          appearance,
          web: { cssVars: vars },
          terminal: { cssVars: {} },
          syntax: { shikiTheme: "github-dark" },
        },
      }),
    );
    await page.route(/\/api\/sessions(\?.*)?$/, (route) =>
      route.fulfill({
        headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
        json: { sessions: SESSIONS, workspace_ordering: [] },
      }),
    );
  };

for (const [name, theme] of Object.entries(THEMES)) {
  const vars = theme.cssVars;
  const serve = serveTheme(name, theme.appearance, vars);

  const expectGroupCounts = async (page: import("@playwright/test").Page) => {
    const header = (text: string) => page.getByTestId("sidebar-group-header").filter({ hasText: text });
    const count = (text: string) => header(text).getByTestId("sidebar-group-needs-you-badge");
    await expect(count("shop")).toHaveCSS("color", rgb(vars["--color-status-waiting-count-text"]));
    await expect(count("shop")).toContainText("2 need you · 1 waiting");
    await expect(count("docs")).toHaveCSS("color", rgb(vars["--color-status-unread-count-text"]));
    expect((await ink(count("docs"))).contrast).toBeGreaterThanOrEqual(4.5);
    const errors = header("ops").getByTestId("sidebar-group-error-badge");
    await expect(errors).toHaveCSS("color", rgb(vars["--color-status-error-count-text"]));
    expect((await ink(errors)).contrast).toBeGreaterThanOrEqual(4.5);
    await expect(count("ops")).toHaveCount(0);
  };

  test.describe(name, () => {
    test("desktop: the group counts, and the sidebar toggle's badge in the unread colour", async ({ page }) => {
      await page.setViewportSize({ width: 1280, height: 800 });
      await serve(page);
      await page.goto("/");
      await expect(page.locator("html")).toHaveAttribute("data-theme", name);
      await expectGroupCounts(page);

      await page.getByRole("button", { name: "Toggle sidebar" }).click();
      const badge = page.getByTestId("topbar-needs-you-badge");
      await expect(badge).toHaveText("4");
      const { color, contrast } = await ink(badge);
      expect(color).toBe(rgb(vars["--color-status-unread-badge-text"]));
      expect(contrast).toBeGreaterThanOrEqual(4.5);
      await expect(page.getByRole("button", { name: "Toggle sidebar, 4 need you" })).toBeVisible();
    });

    test.describe("phone", () => {
      test.use(iPhone13);

      test("☰'s badge in the unread colour, and the group counts in the drawer", async ({ page }) => {
        await serve(page);
        await page.goto("/");
        await expect(page.locator("html")).toHaveAttribute("data-theme", name);
        const menu = page.getByTestId("topbar-menu");
        await expect(menu).toHaveAccessibleName("Show sessions, 4 need you");
        const badge = menu.locator("span[aria-hidden]").filter({ hasText: "4" });
        const { color, contrast } = await ink(badge);
        expect(color).toBe(rgb(vars["--color-status-unread-badge-text"]));
        expect(contrast).toBeGreaterThanOrEqual(4.5);

        await menu.click();
        await expectGroupCounts(page);
      });
    });
  });
}

test("Latte warning text and compaction actions read against their fills", async ({ page }) => {
  const name = "catppuccin-latte";
  const { appearance, cssVars } = THEMES[name];
  await serveTheme(name, appearance, cssVars)(page);
  const session = await mockAcpSession(page, {
    about: { read_only: false, build_flavor: "debug", acp_compaction_reminder: true },
    reducedState: { available_commands: [{ name: "compact", description: "Compact the context" }] },
    initialEvents: [usageUpdated({ used: 80, size: 100, cost: null })],
  });
  await page.setViewportSize({ width: 1280, height: 800 });
  await openStructuredSession(page, session);
  await expect(page.locator("html")).toHaveAttribute("data-theme", name);
  const warningColor = rgb(cssVars["--color-status-warning-text"]);
  const compact = page.getByRole("button", { name: "Compact now" });
  const dismiss = page.getByRole("button", { name: "Dismiss compaction reminder" });
  await expect(page.getByTestId("compaction-reminder")).toBeVisible();
  const badge = page.getByLabel("Debug build", { exact: true });
  await expect(badge).toHaveCSS("color", warningColor);
  expect((await ink(badge)).contrast).toBeGreaterThanOrEqual(4.5);
  for (const control of [compact, dismiss]) {
    await expect(control).toHaveCSS("color", warningColor);
    expect((await ink(control)).contrast).toBeGreaterThanOrEqual(4.5);
    await control.hover();
    await expect(control).toHaveCSS("background-color", rgb(cssVars["--color-surface-850"]));
    expect((await ink(control)).contrast).toBeGreaterThanOrEqual(4.5);
    await page.mouse.move(0, 0);
  }
});

test("Latte deprecation warning stays readable when switching away from the current agent", async ({ page }) => {
  const name = "catppuccin-latte";
  const { appearance, cssVars } = THEMES[name];
  await serveTheme(name, appearance, cssVars)(page);
  const session = await mockAcpSession(page, { about: { read_only: false } });
  await page.route("**/api/acp/agents", (route) =>
    route.fulfill({
      json: [
        {
          name: "fake-agent",
          description: "Current agent",
          command: "fake-agent",
          lifecycle: { state: "deprecated", since: "2026-06-18", note: "No longer supported", replacement: null },
        },
        { name: "codex", description: "Codex", command: "codex" },
      ],
    }),
  );
  await page.setViewportSize({ width: 1280, height: 800 });
  await openStructuredSession(page, session);
  await expect(page.locator("html")).toHaveAttribute("data-theme", name);
  await page.getByRole("button", { name: `Actions for ${session.title}` }).click();
  await page.getByTestId("sidebar-context-menu-more").click();
  await page.getByTestId("sidebar-context-menu-switch-agent").click();
  const warning = page.getByTestId("switch-agent-deprecated-fake-agent");
  await expect(warning).toHaveCSS("color", rgb(cssVars["--color-status-warning-text"]));
  // The contrast helper composes backgrounds, not whole layers painted with reduced opacity.
  await expect
    .poll(() =>
      warning.evaluate((el) => {
        let product = 1;
        for (let node: Element | null = el; node; node = node.parentElement) {
          product *= Number(getComputedStyle(node).opacity);
        }
        return product;
      }),
    )
    .toBe(1);
  expect((await ink(warning)).contrast).toBeGreaterThanOrEqual(4.5);
});

// A user palette whose unread text stays white because no step reads on both its grey page and darker sidebar: at
// 4.17:1 on the toggles' page-coloured fill, so their counts take the token stepped for that fill (resolved.rs).
test.describe("a grey custom palette", () => {
  const vars = {
    "--color-surface-900": "#7c7c7c",
    "--color-status-unread": "#ffffff",
    "--color-status-unread-text": "#ffffff",
    "--color-status-unread-badge-text": "#0f0f0f",
  };
  const serve = serveTheme("grey", "dark", vars);

  test("desktop: the sidebar toggle's count reads on its fill", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 800 });
    await serve(page);
    await page.goto("/");
    await expect(page.locator("html")).toHaveAttribute("data-theme", "grey");
    await page.getByRole("button", { name: "Toggle sidebar" }).click();
    const { color, contrast } = await ink(page.getByTestId("topbar-needs-you-badge"));
    expect([color, contrast >= 4.5]).toEqual([rgb("#0f0f0f"), true]);
  });

  test.describe("phone", () => {
    test.use(iPhone13);

    test("☰'s count reads on its fill", async ({ page }) => {
      await serve(page);
      await page.goto("/");
      await expect(page.locator("html")).toHaveAttribute("data-theme", "grey");
      const badge = page.getByTestId("topbar-menu").locator("span[aria-hidden]").filter({ hasText: "4" });
      const { color, contrast } = await ink(badge);
      expect([color, contrast >= 4.5]).toEqual([rgb("#0f0f0f"), true]);
    });
  });
});

// A grey projection cached by the previous release, without the count colours, while the theme request is held or fails.
for (const [when, answer] of [
  ["held", () => new Promise<void>(() => {})],
  ["failing", (route: import("@playwright/test").Route) => route.fulfill({ status: 503 })],
] as const) {
  test(`a previous-format cached grey palette, theme request ${when}: the counts read`, async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 800 });
    const cached = {
      "--color-surface-900": "#7c7c7c",
      "--color-status-unread": "#ffffff",
      "--color-status-unread-text": "#ffffff",
    };
    const theme = {
      name: "grey",
      source: "custom",
      appearance: "dark",
      web: { cssVars: cached },
      terminal: { cssVars: {} },
    };
    await page.addInitScript((t) => localStorage.setItem("aoe-resolved-theme", t), JSON.stringify(theme));
    await serveTheme("grey", "dark", {})(page);
    await page.unroute("**/api/theme/current");
    await page.route("**/api/theme/current", answer);
    await page.goto("/");
    await expect(page.locator("html")).toHaveAttribute("data-theme", "grey");
    const docs = page.getByTestId("sidebar-group-header").filter({ hasText: "docs" });
    expect((await ink(docs.getByTestId("sidebar-group-needs-you-badge"))).contrast).toBeGreaterThanOrEqual(4.5);
    await page.getByRole("button", { name: "Toggle sidebar" }).click();
    const { color, contrast } = await ink(page.getByTestId("topbar-needs-you-badge"));
    expect([color, contrast >= 4.5]).toEqual([rgb("#000000"), true]);
  });
}
