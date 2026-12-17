// Settings layout: pages start beside the nav in one column up to 760px, and at 1440px and wider each titled section
// is two columns (240px heading, 640px rows) while untitled content keeps the page's full width. Rows hold the config
// key on the label's line. jsdom can't lay out, so this spec measures in a browser.

import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import type { Locator, Page } from "@playwright/test";

const SCHEMA = [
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
    web_tab: "defaults",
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
const SETTINGS = () => ({ session: {}, acp: { auto_stop_idle_secs: 3600 }, tmux: {} });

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
    // The cap holds right up to the 1440px layout.
    await page.setViewportSize({ width: 1439, height: 800 });
    expect((await box(card(page, "tmux"))).width).toBeLessThanOrEqual(760);
  });

  test("the key sits on the label's line, so a row is a label and a summary tall", async ({ page }) => {
    await open(page, "tmux", "Mouse support");
    const r = row(page, "tmux.mouse");
    const label = await box(r.getByText("Mouse support", { exact: true }));
    const key = await box(r.getByText("tmux.mouse", { exact: true }));
    expect(Math.abs(key.y + key.height / 2 - (label.y + label.height / 2))).toBeLessThanOrEqual(3);
    expect(key.x).toBeGreaterThan(label.x + label.width);
    // About 60px; the old reserved key line made it three lines.
    expect((await box(r)).height).toBeLessThanOrEqual(72);
  });
});

test.describe("at 1440px", () => {
  test.use({ viewport: { width: 1440, height: 960 } });

  test("untitled rows keep the full width, and a titled section is a 240px heading column beside 640px rows", async ({
    page,
  }) => {
    await open(page, "defaults", "Start in Yolo mode");
    const title = await box(page.getByRole("heading", { name: "Defaults", level: 2 }));
    const session = await box(card(page, "session"));
    expect(Math.round(session.x - title.x)).toBe(0);
    expect(Math.round(session.width)).toBe(920);
    const heading = await box(page.getByRole("heading", { name: "Structured view" }));
    const acp = await box(card(page, "acp"));
    expect(Math.round(acp.x - heading.x)).toBe(280);
    expect(Math.round(acp.width)).toBe(640);
  });
});
