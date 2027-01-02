// Session row layout (#7680): phone rows wrap the whole name and show the status word and activity line,
// while desktop rows keep a single truncated name line and draw the activity under it.

import { test, expect } from "./helpers/mockedTest";
import { installSidebarMocks } from "./helpers/sidebarMocks";
import { iPhone13 } from "./helpers/viewports";
import { withThemeFallbacks } from "../src/lib/theme";

const rgb = (hex: string) => `rgb(${[1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16)).join(", ")})`;
const contrastOn = (fg: string, bg: string): number => {
  const lum = (hex: string) => {
    const [r, g, b] = [1, 3, 5].map((i) => {
      const v = parseInt(hex.slice(i, i + 2), 16) / 255;
      return v <= 0.03928 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
    });
    return 0.2126 * r! + 0.7152 * g! + 0.0722 * b!;
  };
  const [a, b] = [lum(fg), lum(bg)];
  return (Math.max(a!, b!) + 0.05) / (Math.min(a!, b!) + 0.05);
};

const LONG_NAME = "Investigate the long session name that must wrap on a phone without being cut off";
const TWELVE_DAYS_AGO = new Date(Date.now() - (12 * 86_400_000 + 86_400_000 / 2)).toISOString();

test.describe("on a phone", () => {
  test.use(iPhone13);

  test("a long name wraps, an unread Running row shows its dot and word, and the activity line follows", async ({
    page,
  }) => {
    await installSidebarMocks(page, {
      sessions: [
        {
          id: "long",
          title: LONG_NAME,
          project_path: "/repo/shop",
          branch: "feat/long-name",
          fields: { status: "Idle" },
        },
        {
          id: "build",
          title: "Build",
          project_path: "/repo/shop",
          branch: "aoe-ui-worker",
          fields: { status: "Running", unread: true },
        },
        {
          id: "read",
          title: "Refactor parser",
          project_path: "/repo/shop",
          branch: "aoe-contributor",
          fields: { status: "Idle", activity: "Reading package.json", unused_since: TWELVE_DAYS_AGO },
        },
        {
          id: "urgent",
          title: "Urgent",
          project_path: "/repo/shop",
          branch: "hotfix",
          fields: { status: "Idle", urgent: true },
        },
      ],
    });
    await page.goto("/");
    await page.getByTestId("topbar-menu").click();
    const row = (title: string) => page.getByTestId("sidebar-session-row").filter({ hasText: title });

    const name = row(LONG_NAME).getByTestId("sidebar-row-name");
    await expect(name).toHaveText(LONG_NAME);
    const wrapped = await name.evaluate((el) => {
      const style = getComputedStyle(el);
      const lineHeight = parseFloat(style.lineHeight) || parseFloat(style.fontSize) * 1.2;
      return {
        lines: el.getBoundingClientRect().height / lineHeight,
        overflow: el.scrollWidth - el.clientWidth,
      };
    });
    expect(wrapped.lines).toBeGreaterThan(1.5);
    expect(wrapped.overflow).toBeLessThanOrEqual(1);

    const build = row("Build");
    await expect(build.getByRole("img", { name: "Unread" })).toBeVisible();
    await expect(build).toHaveAccessibleName(/^Unread\s+Build\b.*\bRunning\b/);
    await expect(build.getByTestId("sidebar-unread-dot")).toBeVisible();
    await expect(build.getByTestId("sidebar-row-status-line")).toContainText("Running");
    await expect(build.getByTestId("sidebar-row-status-line")).toContainText("· aoe-ui-worker");
    await expect(build.getByTestId("sidebar-status-glyph-phone")).toBeVisible();

    const urgent = row("Urgent");
    await expect(urgent.getByTestId("sidebar-row-status-line")).toContainText("Idle");
    await expect(urgent.getByTestId("sidebar-row-status-line")).toContainText("Needs your attention");

    const read = row("Refactor parser");
    await expect(read.getByTestId("sidebar-row-status-line")).toContainText(
      "Idle · unused for 12 days · aoe-contributor",
    );
    const activity = read.getByTestId("sidebar-row-activity");
    await expect(activity).toHaveText("Reading package.json");
    await expect(activity).toBeVisible();
    const statusBox = (await read.getByTestId("sidebar-row-status-line").boundingBox())!;
    const activityBox = (await activity.boundingBox())!;
    expect(activityBox.y).toBeGreaterThanOrEqual(statusBox.y + statusBox.height - 1);
    await expect(build.getByTestId("sidebar-row-activity")).toHaveCount(0);
  });
});

test("narrow keyboard focus anchors the status tooltip to the visible phone glyph", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await installSidebarMocks(page, {
    sessions: [
      {
        id: "waiting",
        title: "Waiting task",
        project_path: "/repo/shop",
        branch: "main",
        fields: { status: "Waiting" },
      },
      {
        id: "build",
        title: "Build",
        project_path: "/repo/shop",
        branch: "aoe-ui-worker",
        fields: { status: "Running", unread: true },
      },
    ],
  });
  await page.goto("/");
  await page.getByTestId("topbar-menu").click();
  const row = page.getByTestId("sidebar-session-row").filter({ hasText: "Waiting task" });
  for (let i = 0; i < 40 && !(await row.evaluate((el) => el === document.activeElement)); i++) {
    await page.keyboard.press("Tab");
  }
  await expect(row).toBeFocused();
  const tooltip = page.getByRole("tooltip");
  await expect(tooltip).toBeVisible();
  await expect(tooltip).toContainText("the Agent needs your input");
  const glyph = row.getByTestId("sidebar-status-glyph-phone");
  const glyphBox = (await glyph.boundingBox())!;
  const tooltipBox = (await tooltip.boundingBox())!;
  expect(tooltipBox.y).toBeGreaterThanOrEqual(glyphBox.y + glyphBox.height);

  const build = page.getByTestId("sidebar-session-row").filter({ hasText: "Build" });
  await build.evaluate((el) => (el as HTMLElement).blur());
  for (let i = 0; i < 80 && !(await build.evaluate((el) => el === document.activeElement)); i++) {
    await page.keyboard.press("Tab");
  }
  await expect(build).toBeFocused();
  const unreadTooltip = page.getByRole("tooltip");
  await expect(unreadTooltip).toContainText("Unread: activity you haven't opened yet");
  await expect(unreadTooltip).toContainText("Press Enter to open");
  const unreadBox = (await unreadTooltip.boundingBox())!;
  expect(unreadBox.x).toBeGreaterThanOrEqual(0);
  expect(unreadBox.x + unreadBox.width).toBeLessThanOrEqual(390);
  const overflow = await unreadTooltip.evaluate((el) => el.scrollWidth - el.clientWidth);
  expect(overflow).toBeLessThanOrEqual(1);

  // Hovering the dot while the row keeps keyboard focus leaves one tooltip, the row's focus one.
  await build.getByTestId("sidebar-unread-dot").hover();
  await expect(page.getByRole("tooltip")).toHaveCount(1);
  await expect(page.getByRole("tooltip")).toContainText("Press Enter to open");

  await page.mouse.move(0, 0);
  await build.evaluate((el) => (el as HTMLElement).blur());
  await build.getByTestId("sidebar-unread-dot").hover();
  const dotTooltip = page.getByRole("tooltip");
  await expect(dotTooltip).toContainText("Unread: activity you haven't opened yet");
  const dotBox = (await dotTooltip.boundingBox())!;
  expect(dotBox.x).toBeGreaterThanOrEqual(0);
  expect(dotBox.x + dotBox.width).toBeLessThanOrEqual(390);
});

const OLD_LATTE = {
  name: "catppuccin-latte",
  source: "builtin",
  appearance: "light",
  web: {
    cssVars: {
      "--color-surface-950": "#e3e5e9",
      "--color-surface-900": "#eff1f5",
      "--color-surface-850": "#f5f6f9",
      "--color-surface-800": "#e8eaee",
      "--color-surface-700": "#bcc0cc",
      "--color-text-primary": "#2f3141",
      "--color-text-secondary": "#0f4c57",
      "--color-text-dim": "#5d5f67",
      "--color-status-running": "#40a02b",
      "--color-status-starting": "#f59e0b",
      "--color-status-stopped": "#525252",
      "--color-status-error": "#d20f39",
      "--color-status-waiting": "#da5609",
    },
  },
  terminal: { cssVars: {} },
  syntax: { shikiTheme: "catppuccin-latte" },
};

for (const mode of ["held", "failed"] as const) {
  test(`a cached old light theme keeps the phone Running word readable when the theme request is ${mode}`, async ({
    page,
  }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    await installSidebarMocks(page, {
      sessions: [
        {
          id: "build",
          title: "Build",
          project_path: "/repo/shop",
          branch: "aoe-ui-worker",
          fields: { status: "Running" },
        },
      ],
    });
    await page.route("**/api/theme/current", (route) => {
      if (mode === "failed") return route.fulfill({ status: 500, body: "" });
    });
    await page.addInitScript((cached) => localStorage.setItem("aoe-resolved-theme", JSON.stringify(cached)), OLD_LATTE);
    await page.goto("/");
    await page.getByTestId("topbar-menu").click();
    const word = page
      .getByTestId("sidebar-session-row")
      .filter({ hasText: "Build" })
      .getByTestId("sidebar-row-status-line")
      .getByText("Running", { exact: true });
    await expect(word).toBeVisible();
    const vars = OLD_LATTE.web.cssVars;
    const fallback = withThemeFallbacks(vars)["--color-status-running-text"]!;
    await expect(word).toHaveCSS("color", rgb(fallback));
    expect(contrastOn(fallback, vars["--color-surface-950"])).toBeGreaterThanOrEqual(4.5);
    expect(contrastOn(fallback, "#c8cbd5")).toBeGreaterThanOrEqual(4.5);
  });
}

test("hovering the narrow glyph shows the recorded Error detail", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await installSidebarMocks(page, {
    sessions: [
      {
        id: "broken",
        title: "Broken task",
        project_path: "/repo/shop",
        branch: "main",
        fields: { status: "Error", last_error: "Permission denied: /repo/secret\nmore detail" },
      },
    ],
  });
  await page.goto("/");
  await page.getByTestId("topbar-menu").click();
  const row = page.getByTestId("sidebar-session-row").filter({ hasText: "Broken task" });
  const glyph = row.getByTestId("sidebar-status-glyph-phone");
  await expect(glyph).toBeVisible();
  await glyph.hover();
  const tooltip = page.getByRole("tooltip");
  await expect(tooltip).toBeVisible();
  await expect(tooltip).toContainText("Permission denied: /repo/secret");
  await expect(tooltip).not.toContainText("more detail");
});

test("desktop keeps the name on one truncated line and draws the activity under it", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  const title = "A very long desktop session name that truncates on one line";
  await installSidebarMocks(page, {
    sessions: [
      {
        id: "work",
        title,
        project_path: "/repo/shop",
        branch: "aoe-ui-worker",
        fields: { status: "Waiting", activity: "Wants to run git push" },
      },
      {
        id: "quiet",
        title: "Quiet",
        project_path: "/repo/shop",
        branch: "aoe-contributor",
        fields: { status: "Idle" },
      },
    ],
  });
  await page.goto("/");
  const row = (name: string) => page.getByTestId("sidebar-session-row").filter({ hasText: name });
  const work = row(title);
  const name = work.getByTestId("sidebar-row-name");
  await expect(name).toHaveAttribute("title", title);
  const height = await name.evaluate((el) => el.getBoundingClientRect().height);
  const lineHeight = await name.evaluate((el) => parseFloat(getComputedStyle(el).lineHeight) || 24);
  expect(height).toBeLessThan(lineHeight * 1.5);
  const clip = await name.evaluate((el) => {
    const style = getComputedStyle(el);
    return {
      scrollWidth: el.scrollWidth,
      clientWidth: el.clientWidth,
      overflowX: style.overflowX,
      textOverflow: style.textOverflow,
      whiteSpace: style.whiteSpace,
    };
  });
  expect(clip.overflowX).toBe("hidden");
  expect(clip.textOverflow).toBe("ellipsis");
  expect(clip.whiteSpace).toBe("nowrap");
  expect(clip.scrollWidth).toBeGreaterThan(clip.clientWidth);

  const activity = work.getByTestId("sidebar-row-activity");
  await expect(activity).toHaveText("Wants to run git push");
  const nameBox = (await name.boundingBox())!;
  const activityBox = (await activity.boundingBox())!;
  expect(activityBox.y).toBeGreaterThanOrEqual(nameBox.y + nameBox.height - 1);
  await expect(row("Quiet").getByTestId("sidebar-row-activity")).toHaveCount(0);
});

test("an unread row labels its dot and explains Unread on hover and keyboard focus", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await installSidebarMocks(page, {
    sessions: [
      {
        id: "unread",
        title: "Unread task",
        project_path: "/repo/shop",
        fields: { status: "Running", unread: true },
      },
    ],
  });
  await page.goto("/");
  const row = page.getByTestId("sidebar-session-row").filter({ hasText: "Unread task" });
  const dot = row.getByRole("img", { name: "Unread" });
  await expect(dot).toBeVisible();
  await dot.hover();
  await expect(page.getByRole("tooltip")).toContainText("Unread: activity you haven't opened yet");
  await page.mouse.move(0, 0);
  for (let i = 0; i < 20 && !(await row.evaluate((el) => el === document.activeElement)); i++) {
    await page.keyboard.press("Tab");
  }
  await expect(row).toBeFocused();
  await expect(page.getByRole("tooltip")).toContainText("Unread: activity you haven't opened yet");
});
