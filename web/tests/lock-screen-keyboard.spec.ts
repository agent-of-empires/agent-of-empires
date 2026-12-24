// The iOS keyboard shrinks only the visual viewport. The box that takes a secret, its error and its button must stay
// above it on the token, passphrase and step-up screens, and so must the focused field and buttons of a long dialog.

import type { Page } from "@playwright/test";
import { mockSettingsApis, mockStaticApis } from "./helpers/apiMocks";
import { test, expect } from "./helpers/mockedTest";
import { iPhone13 } from "./helpers/viewports";

test.use(iPhone13);

/** The smallest iPhone's page and keyboard, with the password bar over the keys. */
const SIZES = [
  { name: "upright", width: 375, height: 553, keyboard: 260 },
  { name: "sideways", width: 667, height: 375, keyboard: 206 },
];

async function openKeyboard(page: Page, keyboard: number) {
  await page.evaluate((keyboard) => {
    const vv = window.visualViewport!;
    Object.defineProperty(vv, "height", { get: () => window.innerHeight - keyboard, configurable: true });
    vv.dispatchEvent(new Event("resize"));
  }, keyboard);
}

const SCREENS = [
  { name: "token", submit: "Connect", error: /Invalid token/, moves: false },
  { name: "passphrase", submit: "Sign in", error: "Incorrect passphrase", moves: false },
  { name: "step-up", submit: "Confirm", error: "Incorrect passphrase", moves: true },
];

for (const screen of SCREENS) {
  for (const size of SIZES) {
    test(`${screen.name}, ${size.name}: box, error and button clear the keyboard`, async ({ page }) => {
      await page.setViewportSize(size);
      const reject = { status: 401, json: { error: "unauthorized", message: "Incorrect passphrase" } };
      await page.route("**/api/login/status*", (r) =>
        screen.name === "token"
          ? r.fulfill({ status: 401, json: { error: "unauthorized" } })
          : r.fulfill({ json: { required: true, authenticated: screen.name === "step-up" } }),
      );
      await page.route(/\/api\/login(\/elevate)?$/, (r) => r.fulfill(reject));
      await page.goto("/");
      if (screen.name === "step-up") {
        await expect(page.locator("header").first()).toBeVisible();
        await page.evaluate(() => window.dispatchEvent(new CustomEvent("aoe:elevation-required")));
      }

      const box = page.getByRole("textbox", { name: /Token or URL|Passphrase/ });
      const button = page.getByRole("button", { name: screen.submit, exact: true });
      await box.fill("sample");
      await button.click();
      const error = page.getByText(screen.error);
      await expect(error).toBeVisible();
      await box.focus();
      const before = await box.boundingBox();

      await openKeyboard(page, size.keyboard);
      for (const part of [box, error, button]) {
        await expect
          .poll(async () => {
            const rect = (await part.boundingBox())!;
            return rect.y >= 0 && rect.y + rect.height <= size.height - size.keyboard;
          })
          .toBe(true);
        // Not scrolled out of a dialog's body either.
        await expect(part).toBeInViewport({ ratio: 1 });
      }
      if (!screen.moves) expect(await box.boundingBox()).toEqual(before);
      expect(await box.evaluate((el) => parseFloat(getComputedStyle(el).fontSize))).toBeGreaterThanOrEqual(16);
    });
  }
}

test("a dialog longer than the space left keeps the focused field and its buttons whole", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 664 });
  await mockStaticApis(page);
  await mockSettingsApis(page);
  await page.route("**/api/mcp/auth", (r) => r.fulfill({ json: { logins: [] } }));
  await page.route("**/api/mcp/toggles", (r) =>
    r.fulfill({ json: { rows: [], plugins: [], layers_unreadable: false } }),
  );
  await page.route(
    (url) => url.pathname === "/api/mcp/servers",
    (r) =>
      r.fulfill({
        json: {
          agent: "claude",
          effective: [],
          keptOnRemoval: [],
          disabled: [],
          conflicts: [],
          driftPaused: false,
        },
      }),
  );
  await page.goto("/settings/mcp");
  await page.getByRole("button", { name: "Add server" }).click();
  const dialog = page.getByRole("dialog", { name: "Add MCP server" });
  const command = dialog.getByLabel("Command");
  await command.click();
  await openKeyboard(page, 336);

  // The ratio counts what the dialog's own scrolling body and footer clip.
  const save = dialog.getByRole("button", { name: "Save" });
  for (const part of [command, save]) {
    await expect
      .poll(async () => {
        const rect = (await part.boundingBox())!;
        return rect.y >= 0 && rect.y + rect.height <= 664 - 336;
      })
      .toBe(true);
    await expect.soft(part).toBeInViewport({ ratio: 1 });
  }
});
