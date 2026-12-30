// #5302: each schema row carries its section.field key with a copy button, invisible until the row is hovered or
// focused, but keeping its line so rows never jump. SettingRow.test.tsx pins the rest of the row.

import { test, expect } from "./helpers/mockedTest";
import { mockSettingsApis } from "./helpers/apiMocks";
import { copiedBy } from "./helpers/clipboard";
import type { Locator, Page } from "@playwright/test";

// Labels, summaries and flags copied from the real `#[setting]` attributes.
const SCHEMA = [
  {
    section: "session",
    field: "unread_indicator",
    label: "Unread marker",
    widget: { kind: "toggle" },
    summary: "Mark Sessions with replies you haven't seen.",
  },
  {
    section: "session",
    field: "show_tips",
    label: "Tips",
    widget: { kind: "toggle" },
    summary: "Show an occasional tip in the footer.",
  },
].map((d) => ({
  category: d.section,
  description: "",
  web_write: { policy: "allow" },
  profile_overridable: false,
  validation: { rule: "none" },
  advanced: false,
  ...d,
}));

const SETTINGS = { session: { unread_indicator: true, show_tips: true } };

async function open(page: Page) {
  await mockSettingsApis(page, { schema: SCHEMA, settings: () => SETTINGS });
  await page.goto("/settings/session");
}

const row = (page: Page, key: string) => page.locator(`[data-settings-field="${key}"]`);
const keyText = (page: Page, key: string) => row(page, key).getByText(key, { exact: true });

/** The key line fades in; its box is always laid out. */
async function shown(key: Locator) {
  return (await key.locator("..").evaluate((el) => getComputedStyle(el).opacity)) === "1";
}

const height = async (l: Locator) => (await l.boundingBox())!.height;

test.describe("with a mouse", () => {
  test.use({ viewport: { width: 1280, height: 800 }, permissions: ["clipboard-read", "clipboard-write"] });

  test("the key shows on hover and on keyboard focus, and copies", async ({ page }) => {
    await open(page);
    const key = keyText(page, "session.show_tips");
    await expect(page.getByRole("switch", { name: "Tips" })).toBeVisible();
    expect(await shown(key)).toBe(false);

    // Showing a key moves nothing: the hovered row keeps its height and the row below keeps its place.
    const unread = row(page, "session.unread_indicator");
    const tips = row(page, "session.show_tips");
    const before = [await height(unread), (await tips.boundingBox())!.y];
    await unread.hover();
    await expect.poll(() => shown(keyText(page, "session.unread_indicator"))).toBe(true);
    expect([await height(unread), (await tips.boundingBox())!.y]).toEqual(before);
    expect(await shown(key)).toBe(false);

    await tips.hover();
    await expect.poll(() => shown(key)).toBe(true);
    await page.mouse.move(0, 0);
    await expect.poll(() => shown(key)).toBe(false);

    // Tab from the control above reaches this row's copy button even while the key is hidden.
    await page.getByRole("switch", { name: "Unread marker" }).focus();
    const copy = row(page, "session.show_tips").getByRole("button", { name: "Copy config key" });
    for (let i = 0; i < 5 && !(await copy.evaluate((el) => el === document.activeElement)); i++) {
      await page.keyboard.press("Tab");
    }
    await expect(copy).toBeFocused();
    await expect.poll(() => shown(key)).toBe(true);

    expect(await copiedBy(page, () => page.keyboard.press("Enter"))).toBe("session.show_tips");
  });
});

test("volume saves only the completed adjustment", async ({ page }) => {
  const sound = { browser_volume: 0.5 };
  const patches: unknown[] = [];
  await mockSettingsApis(page, {
    schema: [
      {
        section: "sound",
        field: "browser_volume",
        label: "Browser volume",
        widget: { kind: "custom", id: "sound-volume" },
        category: "sound",
        description: "",
        advanced: false,
        profile_overridable: false,
        validation: { rule: "none" },
        web_write: { policy: "allow" },
      },
    ],
    settings: () => ({ sound }),
  });
  await page.route(
    (url) => url.pathname.endsWith("/settings"),
    (route) => {
      if (route.request().method() !== "PATCH") return route.fallback();
      const body = route.request().postDataJSON();
      patches.push(body);
      Object.assign(sound, body.sound);
      return route.fulfill({ json: { ok: true } });
    },
  );
  await page.goto("/settings/notifications");
  const slider = page.getByRole("slider", { name: "Browser volume" });
  await expect(slider).toHaveValue("0.5");
  await slider.scrollIntoViewIfNeeded();
  const box = (await slider.boundingBox())!;
  const y = box.y + box.height / 2;
  await page.mouse.move(box.x + 8 + (box.width - 16) * (0.4 / 1.4), y);
  await page.mouse.down();
  let finalValue: number;
  try {
    for (const fraction of [0.4, 0.5, 0.6, 0.7, 0.8, 0.9]) {
      await page.mouse.move(box.x + 8 + (box.width - 16) * fraction, y);
    }
    finalValue = Number(await slider.inputValue());
    expect(finalValue).toBeGreaterThan(0.5);
    expect(patches).toEqual([]);
  } finally {
    await page.mouse.up();
  }
  await expect.poll(() => patches.slice()).toEqual([{ sound: { browser_volume: finalValue } }]);
  await slider.press("ArrowLeft");
  const keyboardValue = Number(await slider.inputValue());
  expect(keyboardValue).toBeLessThan(finalValue);
  await expect
    .poll(() => patches.slice())
    .toEqual([{ sound: { browser_volume: finalValue } }, { sound: { browser_volume: keyboardValue } }]);
});
