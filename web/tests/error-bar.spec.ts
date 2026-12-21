import type { Page } from "@playwright/test";
import { expect, test } from "./helpers/mockedTest";
import { DESKTOP, iPhone13 } from "./helpers/viewports";
import { mockSettingsApis } from "./helpers/apiMocks";
import { openWizard, wizard } from "./helpers/wizard";

const failRequest = (page: Page, path: string) => page.evaluate((p) => fetch(p).then(() => {}), path);

for (const [name, device] of [
  ["desktop", DESKTOP],
  ["phone", iPhone13],
] as const) {
  test.describe(name, () => {
    test.use(device);

    test("an error over an open dialog can be read, opened and closed without touching the dialog", async ({
      page,
    }) => {
      await page.route("**/api/boom/*", (r) => r.fulfill({ status: 500, json: {} }));
      await page.goto("/");
      await openWizard(page);
      await failRequest(page, "/api/boom/1");
      await failRequest(page, "/api/boom/2");

      // A plain click fails if the dialog or its dim is over the line.
      await page.getByTestId("error-line").getByRole("button", { name: "2 errors" }).click();
      const list = page.getByTestId("error-list");
      await expect(list.getByRole("listitem")).toHaveCount(2);
      // The dialog's own focus trap leaves Tab to the list.
      for (const control of ["Dismiss error", "Dismiss error", "Clear all", "Dismiss error"]) {
        await page.keyboard.press("Tab");
        await expect(list.locator(":focus")).toHaveAccessibleName(control);
      }
      await page.keyboard.press("Escape");
      await expect(list).toBeHidden();
      await expect(wizard(page)).toBeVisible();

      await page.getByRole("button", { name: "Dismiss error" }).click();
      await expect(page.getByTestId("error-line")).toBeHidden();
      await expect(wizard(page)).toBeVisible();
    });
  });
}

test.describe("phone pages with their own header", () => {
  test.use(iPhone13);

  test("the number stays in reach in Settings and on a plugin page", async ({ page }) => {
    const board = {
      id: "board",
      plugin_id: "acme.kit",
      title: "Board",
      placement: "header",
      url: "/p/board",
      capabilities: [],
    };
    await mockSettingsApis(page);
    await page.route("**/api/plugins/ui-state", (r) =>
      r.fulfill({ json: { entries: [], notifications: [], pages: [board] } }),
    );
    await page.route("**/api/boom/*", (r) => r.fulfill({ status: 500, json: {} }));
    for (const [url, header] of [
      ["/settings", "settings-header"],
      ["/plugins/acme.kit/board", "plugin-page-header"],
    ] as const) {
      await page.goto(url);
      await expect(page.getByTestId(header)).toBeVisible();
      await failRequest(page, "/api/boom/1");
      await failRequest(page, "/api/boom/2");
      await page.getByRole("button", { name: "Dismiss error" }).click();
      const count = page.getByTestId(header).getByTestId("error-count");
      await count.click();
      const list = (await page.getByTestId("error-list").boundingBox())!;
      const button = (await count.boundingBox())!;
      expect(list.y).toBeGreaterThan(button.y + button.height);
    }
  });
});
