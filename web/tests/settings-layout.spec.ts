// Settings layout: pages start beside the nav in one column up to 760px, and at 1440px and wider each titled section
// is two columns (240px heading and notes, 640px rows); untitled content keeps the page's full width. Rows hold the
// config key on the label's line with a mouse, so a row is about one label and one summary tall. jsdom can't lay out,
// so this spec measures in a browser.

import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import type { Locator, Page } from "@playwright/test";

const SCHEMA = [
  {
    section: "session",
    field: "prevent_sleep_when_active",
    label: "Keep the computer awake",
    widget: { kind: "toggle" },
    web_tab: "idle-and-sleep",
    summary: "While a Session is working, the computer doesn't sleep.",
  },
  {
    section: "session",
    field: "yolo_mode_default",
    label: "Start in Yolo mode",
    widget: { kind: "toggle" },
    web_tab: "defaults",
    summary: "New Sessions approve the Agent's permission prompts on their own.",
  },
  {
    section: "acp",
    field: "auto_stop_idle_secs",
    label: "Stop Idle Structured view Sessions after",
    widget: { kind: "number", min: 0 },
    web_tab: "idle-and-sleep",
  },
  {
    section: "systemd",
    field: "enabled",
    label: "Run Sessions in systemd scopes",
    widget: { kind: "toggle" },
    restart: true,
    summary: "Each Session runs in its own scope, so its processes can be limited and kept together.",
  },
  {
    section: "systemd",
    field: "survive_daemon_restart",
    label: "Keep Sessions running when the Daemon restarts",
    widget: { kind: "toggle" },
    restart: true,
  },
  {
    section: "tmux",
    field: "mouse",
    label: "Mouse support",
    widget: { kind: "toggle" },
    summary: "Scroll and select in a Terminal view with the mouse.",
  },
].map((d) => ({
  category: d.section,
  description: "",
  advanced: false,
  profile_overridable: false,
  validation: { rule: "none" },
  web_write: { policy: "allow" },
  ...d,
}));
const SETTINGS = () => ({ session: {}, acp: { auto_stop_idle_secs: 3600 }, systemd: {}, tmux: {} });

async function open(page: Page, tab: string, first: string) {
  await page.route("**/api/passkeys", (r) => r.fulfill({ json: [] }));
  await mockSettingsApis(page, { schema: SCHEMA, settings: SETTINGS, about: () => ({ platform: "linux" }) });
  await page.goto(`/settings/${tab}`);
  await expect(page.getByText(first, { exact: true })).toBeVisible();
}

const box = async (l: Locator) => (await l.boundingBox())!;
const row = (page: Page, key: string) => page.locator(`[data-settings-field="${key}"]`);
const card = (page: Page, section: string) => page.locator(`[data-settings-section="${section}"] > div`).first();
const navRight = async (page: Page) => {
  const b = await box(
    page
      .getByRole("navigation")
      .filter({ has: page.locator("[data-settings-tab]") })
      .last(),
  );
  return b.x + b.width;
};

test.describe("with a mouse", () => {
  test.use({ viewport: { width: 1280, height: 800 } });

  test("a page starts beside the nav, one column up to 760px", async ({ page }) => {
    await open(page, "tmux", "Mouse support");
    const nav = await navRight(page);
    const c = await box(card(page, "tmux"));
    expect(c.x - nav).toBeLessThanOrEqual(48);
    expect(c.width).toBeLessThanOrEqual(760);
    expect(c.width).toBeGreaterThan(700);
  });

  test("the key sits on the label's line, the row doesn't grow on hover, and the hover tint fills the card", async ({
    page,
  }) => {
    await open(page, "tmux", "Mouse support");
    const r = row(page, "tmux.mouse");
    const label = await box(r.getByText("Mouse support", { exact: true }));
    const key = await box(r.getByText("tmux.mouse", { exact: true }));
    expect(Math.abs(key.y + key.height / 2 - (label.y + label.height / 2))).toBeLessThanOrEqual(3);
    expect(key.x).toBeGreaterThan(label.x + label.width);
    const before = await box(r);
    // A label line and a one-line summary, about 60px; the old reserved key line made it three lines.
    expect(before.height).toBeLessThanOrEqual(72);
    await r.hover();
    await expect
      .poll(async () =>
        r
          .getByText("tmux.mouse")
          .locator("..")
          .evaluate((el) => getComputedStyle(el).opacity),
      )
      .toBe("1");
    expect((await box(r)).height).toBe(before.height);
    const c = await box(card(page, "tmux"));
    const tinted = await box(r.locator("> div").first());
    expect([Math.round(tinted.x), Math.round(tinted.width)]).toEqual([Math.round(c.x) + 1, Math.round(c.width) - 2]);
  });

  test("Needs restart is said once, on the heading of a section whose open rows all need it", async ({ page }) => {
    await open(page, "idle-and-sleep", "Run Sessions in systemd scopes");
    const group = page.getByTestId("settings-keep-sessions-running");
    await expect(group.getByText("Needs restart")).toHaveCount(1);
    await expect(
      group.getByRole("heading", { name: /Keep Sessions running/ }).getByText("Needs restart"),
    ).toBeVisible();
    // The heading is the 14px one from md up, not the uppercase caption.
    const h = group.getByRole("heading", { name: /Keep Sessions running/ });
    expect(await h.evaluate((el) => [getComputedStyle(el).fontSize, getComputedStyle(el).textTransform])).toEqual([
      "14px",
      "none",
    ]);
  });
});

for (const width of [1440, 1920]) {
  test.describe(`at ${width}px`, () => {
    test.use({ viewport: { width, height: 960 } });

    test("a titled section is a 240px heading column beside 640px rows", async ({ page }) => {
      await open(page, "idle-and-sleep", "Run Sessions in systemd scopes");
      const group = page.getByTestId("settings-keep-sessions-running");
      const heading = await box(group.getByRole("heading", { name: /Keep Sessions running/ }));
      const rows = await box(card(page, "systemd"));
      expect(Math.round(rows.x - heading.x)).toBe(280);
      expect(Math.round(rows.width)).toBe(640);
      expect(Math.abs(rows.y - heading.y)).toBeLessThanOrEqual(4);
    });

    test("untitled rows keep the page's full width beside a titled section", async ({ page }) => {
      await open(page, "defaults", "Start in Yolo mode");
      await expect(page.getByRole("heading", { name: "Structured view" })).toBeVisible();
      const title = await box(page.getByRole("heading", { name: "Defaults", level: 2 }));
      const rows = await box(card(page, "session"));
      expect(Math.round(rows.x - title.x)).toBe(0);
      expect(Math.round(rows.width)).toBe(920);
    });
  });
}

test.describe("at 1440px", () => {
  test.use({ viewport: { width: 1440, height: 960 } });

  test("a page with no titled section keeps one column", async ({ page }) => {
    await open(page, "tmux", "Mouse support");
    const nav = await navRight(page);
    const c = await box(card(page, "tmux"));
    expect(c.x - nav).toBeLessThanOrEqual(48);
    expect(c.width).toBeGreaterThan(700);
  });
});

test.describe("on a phone", () => {
  test.use({ viewport: { width: 375, height: 812 }, hasTouch: true, isMobile: true });

  test("the key stays on its own line under the summary, and headings stay captions", async ({ page }) => {
    await open(page, "tmux", "Mouse support");
    const r = row(page, "tmux.mouse");
    const summary = await box(r.getByText("Scroll and select in a Terminal view with the mouse."));
    const key = await box(r.getByText("tmux.mouse", { exact: true }));
    expect(key.y).toBeGreaterThanOrEqual(summary.y + summary.height - 1);
    await page.goto("/settings/idle-and-sleep");
    const h = page
      .getByTestId("settings-keep-sessions-running")
      .getByRole("heading", { name: /Keep Sessions running/ });
    await expect(h).toBeVisible();
    expect(await h.evaluate((el) => getComputedStyle(el).textTransform)).toBe("uppercase");
  });
});
