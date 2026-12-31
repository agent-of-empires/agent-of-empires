// The iOS keyboard shrinks only the visual viewport. The box that takes a secret, its error and its button must stay
// above it on the token, passphrase and step-up screens, and so must the focused field and buttons of a long dialog.

import type { Locator, Page } from "@playwright/test";
import { mockSettingsApis, mockStaticApis } from "./helpers/apiMocks";
import { diffFilesResponse, openDiffSession, setupDiffSession } from "./helpers/diffMocks";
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

/** Above the keyboard, and not clipped by a dialog's own scrolling body or footer. */
async function expectWhole(part: Locator, limit: number) {
  await expect
    .poll(async () => {
      const rect = (await part.boundingBox())!;
      return rect.y >= 0 && rect.y + rect.height <= limit;
    })
    .toBe(true);
  // Scroll positions round, which can hide a fraction of a pixel.
  await expect(part).toBeInViewport({ ratio: 0.99 });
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

      const box = page.getByRole("textbox", { name: /Code, token or URL|Passphrase/ });
      const button = page.getByRole("button", { name: screen.submit, exact: true });
      // As long as a token: anything shorter counts as a mistyped code.
      await box.fill("sample00".repeat(8));
      await button.click();
      const error = page.getByText(screen.error);
      await expect(error).toBeVisible();
      if (screen.name === "step-up") await box.focus();
      // A refused entry leaves the box ready for the next try.
      else await expect(box).toBeFocused();
      const before = await box.boundingBox();

      await openKeyboard(page, size.keyboard);
      for (const part of [box, error, button]) {
        await expectWhole(part, size.height - size.keyboard);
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
          nativeStore: "/h/.claude.json",
        },
      }),
  );
  await page.goto("/settings/mcp");
  await page.getByRole("button", { name: "Add server" }).click();
  const dialog = page.getByRole("dialog", { name: "Add MCP server" });
  const command = dialog.getByLabel("Command");
  await command.click();
  await openKeyboard(page, 336);

  await expectWhole(command, 664 - 336);
  await expectWhole(dialog.getByRole("button", { name: "Save" }), 664 - 336);
});

test("a two-row field stays whole in a dialog on a wide phone held sideways", async ({ page }) => {
  await page.setViewportSize({ width: 844, height: 390 });
  await setupDiffSession(page, { files: diffFilesResponse([{ path: "src/sample.ts" }]) });
  await page.addInitScript(() => {
    const comment = { id: "c1", filePath: "src/sample.ts", side: "new", startLine: 1, endLine: 1, body: "Sample" };
    localStorage.setItem(
      "aoe:diff-comments:v1:pinch-test",
      JSON.stringify({
        version: 1,
        comments: [{ ...comment, capturedSnippet: "a", createdAt: "2026-01-01T00:00:00Z" }],
        clearAfterSend: true,
        introDraft: "",
        outroDraft: "",
      }),
    );
  });
  await openDiffSession(page);
  await page.getByRole("button", { name: "Send", exact: true }).click();
  const dialog = page.getByRole("dialog", { name: "Send diff comments" });
  const outro = dialog.getByPlaceholder("Please address these comments.");
  await outro.click();
  await openKeyboard(page, 221);

  await expectWhole(outro, 390 - 221);
  await expectWhole(dialog.getByRole("button", { name: "Send", exact: true }), 390 - 221);
});
