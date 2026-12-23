// #7679: what needs you is counted in the unread colour, turning to the waiting colour when a Session waits; errors
// are counted in red. The unread and error counts read at 4.5:1 on the sidebar. Checked in a dark and a light builtin,
// on a phone and a desktop.

import type { Locator } from "@playwright/test";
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
      "--color-status-waiting": "#da5609",
      "--color-status-waiting-text": "#943a06",
      "--color-status-unread": "#7287fd",
      "--color-status-unread-text": "#445198",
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

for (const [name, theme] of Object.entries(THEMES)) {
  const vars = theme.cssVars;
  const serve = async (page: import("@playwright/test").Page) => {
    await page.route("**/api/theme/current", (route) =>
      route.fulfill({
        json: {
          name,
          source: "builtin",
          appearance: theme.appearance,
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
      expect(color).toBe(rgb(vars["--color-status-unread-text"]));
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
        expect(color).toBe(rgb(vars["--color-status-unread-text"]));
        expect(contrast).toBeGreaterThanOrEqual(4.5);

        await menu.click();
        await expectGroupCounts(page);
      });
    });
  });
}
