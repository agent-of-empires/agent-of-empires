import type { Page } from "@playwright/test";
import { expect, test } from "./helpers/mockedTest";
import { DESKTOP, iPhone13 } from "./helpers/viewports";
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
      await page.keyboard.press("Escape");
      await expect(list).toBeHidden();
      await expect(wizard(page)).toBeVisible();

      await page.getByRole("button", { name: "Dismiss error" }).click();
      await expect(page.getByTestId("error-line")).toBeHidden();
      await expect(wizard(page)).toBeVisible();
    });
  });
}
