// The warning pills sit on cards that are hovered, raised or selected, so their fill is opaque.

import type { Locator, Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis, mockStaticApis } from "./helpers/apiMocks";
import { MOCK_AGENT, openPanel, startWizard, wizard } from "./helpers/wizard";

// What resolved.rs projects for these builtins.
const THEMES = {
  "catppuccin-latte": {
    appearance: "light",
    cssVars: {
      "--color-surface-900": "#eff1f5",
      "--color-surface-850": "#f5f6f9",
      "--color-surface-700": "#bcc0cc",
      "--color-status-warning": "#fe640b",
      "--color-status-warning-text": "#9d3e07",
    },
  },
  "tokyo-night-storm": {
    appearance: "dark",
    cssVars: {
      "--color-surface-900": "#24283b",
      "--color-surface-850": "#2f3345",
      "--color-surface-700": "#414868",
      "--color-status-warning": "#e0af68",
      "--color-status-warning-text": "#e0af68",
    },
  },
};

/** The text's contrast on the pill's own fill, which must cover whatever lies behind it. */
const contrast = (el: Locator) =>
  el.evaluate((node) => {
    const ctx = document.createElement("canvas").getContext("2d", { willReadFrequently: true })!;
    const paint = (colour: string) => {
      ctx.clearRect(0, 0, 1, 1);
      ctx.fillStyle = colour;
      ctx.fillRect(0, 0, 1, 1);
      return Array.from(ctx.getImageData(0, 0, 1, 1).data);
    };
    const lum = (c: number[]) => {
      const [r, g, b] = c.map((v) => (v / 255 <= 0.03928 ? v / 255 / 12.92 : ((v / 255 + 0.055) / 1.055) ** 2.4));
      return 0.2126 * r! + 0.7152 * g! + 0.0722 * b!;
    };
    const fill = paint(getComputedStyle(node).backgroundColor);
    const [a, b] = [lum(paint(getComputedStyle(node).color)), lum(fill)];
    return { opaque: fill[3] === 255, ratio: (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05) };
  });

async function expectReadable(pill: Locator) {
  await expect(pill).toBeVisible();
  const { opaque, ratio } = await contrast(pill);
  expect(opaque).toBe(true);
  expect(ratio).toBeGreaterThanOrEqual(4.5);
}

async function serveTheme(page: Page, name: keyof typeof THEMES) {
  const { appearance, cssVars } = THEMES[name];
  await page.route("**/api/theme/current", (route) =>
    route.fulfill({
      json: {
        name,
        source: "builtin",
        appearance,
        web: { cssVars },
        terminal: { cssVars: {} },
        syntax: { shikiTheme: "github-dark" },
      },
    }),
  );
}

for (const name of Object.keys(THEMES) as Array<keyof typeof THEMES>) {
  test(`${name}: a plugin's warning pill reads on its own fill`, async ({ page }) => {
    await mockStaticApis(page);
    await mockSettingsApis(page);
    await serveTheme(page, name);
    const plugin = {
      id: "acme.dev",
      name: "Dev plugin",
      version: "0.1.0",
      description: "",
      enabled: true,
      builtin: false,
      validation: "dev",
      source: null,
      icon: null,
      icon_asset_url: null,
      capabilities: [],
      ui_contributions: [],
      granted: true,
      needs_reapproval: true,
    };
    await page.route("**/api/plugins", (route) => route.fulfill({ json: { plugins: [plugin], load_errors: [] } }));
    await page.route("**/api/plugins/updates", (route) => route.fulfill({ json: { updates: [] } }));
    await page.goto("/settings/plugins");
    await expect(page.locator("html")).toHaveAttribute("data-theme", name);
    await expectReadable(page.getByTestId("plugin-needs-approval-acme.dev"));
  });

  test(`${name}: the wizard's Deprecated badge reads on its own fill`, async ({ page }) => {
    await serveTheme(page, name);
    await startWizard(page, {
      agents: [{ ...MOCK_AGENT, lifecycle: { state: "deprecated", since: "2026-06-18", note: "", replacement: null } }],
    });
    await openPanel(page, "Agent");
    await expect(page.locator("html")).toHaveAttribute("data-theme", name);
    await expectReadable(wizard(page).getByTestId("wizard-agent-deprecated-badge-mock-agent"));
  });
}
