// Settings › Theme: one swatch per theme in a keyboard radio group, shared by every Profile.

import type { Page, Route } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";

const base = {
  section: "theme",
  category: "Theme",
  description: "",
  web_write: { policy: "allow" },
  validation: { rule: "none" },
  advanced: false,
  profile_overridable: false,
};
const SCHEMA = [
  {
    ...base,
    field: "name",
    label: "Theme",
    summary: "Used by the Web dashboard and the terminal app.",
    widget: { kind: "custom", id: "theme-name" },
  },
  {
    ...base,
    field: "color_mode",
    label: "Terminal colors",
    tui_only: true,
    widget: {
      kind: "select",
      options: [
        { value: "truecolor", label: "Full color" },
        { value: "palette", label: "256 colors" },
      ],
    },
  },
  {
    ...base,
    field: "idle_decay_minutes",
    label: "Highlight Sessions that just finished",
    profile_overridable: true,
    tui_only: true,
    web_tab: "layout",
    widget: { kind: "number", min: 0 },
  },
];

// Each theme's page background and accent, as /api/themes/{name} projects them.
const PALETTES: Record<string, [string, string]> = {
  zinc: ["#18181b", "#f59e0b"],
  dracula: ["#282a36", "#bd93f9"],
  light: ["#fafafa", "#d97706"],
};
const resolved = (name: string) => {
  const [background, accent] = PALETTES[name]!;
  return {
    name,
    source: "builtin",
    appearance: name === "light" ? "light" : "dark",
    web: { cssVars: { "--color-surface-900": background, "--color-brand-500": accent } },
    terminal: { cssVars: {} },
    syntax: { shikiTheme: "github-dark" },
  };
};

async function mockTheme(page: Page, hold?: Promise<void>) {
  const patches: { name?: string }[] = [];
  let picked = "zinc";
  await page.route("**/api/settings/schema", (r) => r.fulfill({ json: SCHEMA }));
  await page.route(
    (url) => url.pathname === "/api/settings",
    (r) =>
      r.request().method() === "GET"
        ? r.fulfill({ json: { theme: { name: picked, color_mode: "truecolor", idle_decay_minutes: 0 } } })
        : r.fallback(),
  );
  await page.route("**/api/themes", (r) =>
    r.fulfill({
      json: [
        { name: "zinc", label: "dark" },
        { name: "dracula", label: "dracula" },
        { name: "light", label: "light" },
      ],
    }),
  );
  await page.route("**/api/themes/*", async (r: Route) => {
    const name = decodeURIComponent(new URL(r.request().url()).pathname.split("/").pop() ?? "");
    if (name === "dracula" && hold) await hold;
    await r.fulfill({ json: resolved(name) });
  });
  await page.route("**/api/theme/current", (r) => r.fulfill({ json: resolved("zinc") }));
  await page.route(
    (url) => url.pathname === "/api/theme",
    (r) => {
      if (r.request().method() !== "PATCH") return r.fallback();
      const patch = r.request().postDataJSON() as { name?: string };
      patches.push(patch);
      picked = patch.name ?? picked;
      return r.fulfill({ status: 204 });
    },
  );
  return patches;
}

const grid = (page: Page) => page.getByRole("radiogroup", { name: "Theme" });
const swatchVar = (page: Page, name: string, v: string) =>
  page.locator(`[data-theme-swatch="${name}"]`).evaluate((el, n) => (el as HTMLElement).style.getPropertyValue(n), v);
const rootVar = (page: Page, v: string) =>
  page.evaluate((n) => document.documentElement.style.getPropertyValue(n).trim(), v);

test("Theme says it is shared by every Profile and paints each swatch from its theme", async ({ page }) => {
  await mockTheme(page);
  await page.goto("/settings/theme");

  await expect(page.getByText("How the Web dashboard and the terminal app look.")).toBeVisible();
  await expect(page.getByTestId("settings-every-profile")).toContainText("Every Profile");
  await expect(page.getByTestId("settings-every-profile")).toContainText("Theme can't be customized per Profile.");
  await expect(page.getByTestId("settings-profile-picker")).toHaveCount(0);

  await expect(grid(page).getByRole("radio")).toHaveText(["dark", "dracula", "light"]);
  await expect(grid(page).getByRole("radio", { name: "dark" })).toHaveAttribute("aria-checked", "true");
  for (const [name, [background, accent]] of Object.entries(PALETTES)) {
    await expect.poll(() => swatchVar(page, name, "--swatch-bg")).toBe(background);
    expect(await swatchVar(page, name, "--swatch-accent")).toBe(accent);
  }
});

test("Tab reaches the picked swatch with a visible ring, and an arrow key picks and repaints", async ({ page }) => {
  const patches = await mockTheme(page);
  await page.goto("/settings/theme");
  await expect(grid(page).getByRole("radio", { name: "dark" })).toHaveAttribute("aria-checked", "true");

  // The Theme row's copy-key button is the control just before the grid.
  await page.getByRole("button", { name: "Copy config key" }).first().focus();
  await page.keyboard.press("Tab");
  const dark = grid(page).getByRole("radio", { name: "dark" });
  await expect(dark).toBeFocused();
  expect(await dark.evaluate((el) => getComputedStyle(el).boxShadow)).not.toBe("none");

  await page.keyboard.press("ArrowRight");
  const dracula = grid(page).getByRole("radio", { name: "dracula" });
  await expect(dracula).toBeFocused();
  await expect.poll(() => patches).toEqual([{ name: "dracula" }]);
  await expect.poll(() => rootVar(page, "--color-surface-900")).toBe("#282a36");
  await expect(dracula).toHaveAttribute("aria-checked", "true");

  // One Tab stop: the next Tab leaves the group, from the focused radio too.
  await page.keyboard.press("Tab");
  await expect.poll(() => grid(page).evaluate((g) => g.contains(document.activeElement))).toBe(false);
});

test("a swatch keeps its size while its colors load", async ({ page }) => {
  let release = () => {};
  const held = new Promise<void>((r) => (release = r));
  await mockTheme(page, held);
  await page.goto("/settings/theme");

  const swatch = page.locator('[data-theme-swatch="dracula"]');
  await expect(swatch).toHaveAttribute("data-loading", "true");
  const before = await swatch.boundingBox();
  release();
  await expect(swatch).not.toHaveAttribute("data-loading");
  expect(await swatch.boundingBox()).toEqual(before);
});

test("the terminal app's idle highlight is on Layout, with the Profile picker, not on Theme", async ({ page }) => {
  await mockTheme(page);
  await page.goto("/settings/layout");
  await page.getByRole("button", { name: /Terminal UI/ }).click();
  await expect(page.getByText("Highlight Sessions that just finished")).toBeVisible();
  await expect(page.getByTestId("settings-profile-picker")).toBeVisible();
  await expect(page.getByTestId("settings-every-profile")).toHaveCount(0);
});

// Built-in names with the longest segments, plus a short one.
const LONG_NAMES = ["catppuccin-latte", "tokyo-night-storm", "rose-pine", "dark"];

for (const [width, height] of [
  [375, 667],
  [390, 844],
  [1440, 900],
] as const) {
  test(`at ${width}px, a theme name breaks only after a hyphen, in at most two lines, and shows whole`, async ({
    page,
  }) => {
    await mockTheme(page);
    await page.route("**/api/themes", (r) => r.fulfill({ json: LONG_NAMES.map((name) => ({ name, label: name })) }));
    await page.route("**/api/themes/*", (r) => r.fulfill({ json: resolved("zinc") }));
    await page.setViewportSize({ width, height });
    await page.goto("/settings/theme");
    await expect(grid(page).getByRole("radio")).toHaveText(LONG_NAMES);
    // A phone, the smallest included, keeps three columns.
    if (width < 640) {
      const columns = await grid(page).evaluate((g) => getComputedStyle(g).gridTemplateColumns.split(" ").length);
      expect(columns, "columns").toBe(3);
    }

    const lines = await grid(page)
      .locator("button > span:last-child")
      .evaluateAll((labels) =>
        labels.map((label) => {
          // The text of each line of the label, read from where each character lands.
          const text = label.textContent ?? "";
          const walker = document.createTreeWalker(label, NodeFilter.SHOW_TEXT);
          const tops: number[] = [];
          for (let node = walker.nextNode(); node; node = walker.nextNode()) {
            for (let i = 0; i < (node.textContent ?? "").length; i++) {
              const range = document.createRange();
              range.setStart(node, i);
              range.setEnd(node, i + 1);
              tops.push(Math.round(range.getBoundingClientRect().top));
            }
          }
          const out: string[] = [];
          tops.forEach((top, i) =>
            i === 0 || top !== tops[i - 1] ? out.push(text[i]!) : (out[out.length - 1] += text[i]),
          );
          const clipped = label.scrollWidth > label.clientWidth;
          return { lines: out, clipped };
        }),
      );
    expect(lines).toHaveLength(LONG_NAMES.length);
    for (const [i, { lines: got, clipped }] of lines.entries()) {
      // Each line after the first starts a hyphen-separated segment, so the name never splits mid-word.
      expect(got.join(""), "label text").toBe(LONG_NAMES[i]);
      expect(
        got.slice(0, -1).every((l) => l.endsWith("-")),
        `${LONG_NAMES[i]} breaks as ${JSON.stringify(got)}`,
      ).toBe(true);
      expect(got.length, `${LONG_NAMES[i]} lines`).toBeLessThanOrEqual(2);
      expect(clipped, `${LONG_NAMES[i]} truncated`).toBe(false);
    }
    // The break opportunities don't split the name a screen reader reads.
    for (const [i, radio] of (await grid(page).getByRole("radio").all()).entries()) {
      await expect(radio).toHaveAccessibleName(LONG_NAMES[i]!);
    }
  });
}
