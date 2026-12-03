// The queued strip says how to edit a row, and each row control is a 32px target (#6403).

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";

const HINT = "Click the message to edit, or press ↑ in an empty composer. Enter saves, Esc cancels.";

for (const width of [1280, 375]) {
  test(`at ${width}px the edit hint shows and every row control is at least 32px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 800 });
    const mock = await mockAcpSession(page, { title: "story-queued" });
    const at = new Date().toISOString();
    await page.route("**/api/sessions/*/queue", (r) =>
      r.fulfill({ json: [{ id: "q1", seq: 1, text: "first", created_at: at }] }),
    );
    await openStructuredSession(page, mock);
    const strip = page.getByTestId("queued-strip");
    await expect(strip.getByTestId("queued-strip-edit-hint")).toHaveText(HINT);
    // The hint wraps rather than scrolling.
    expect(await strip.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);

    const controls = [strip.getByTestId("queued-send-now"), strip.getByTitle("Drop this queued message")];
    for (const control of controls) {
      const box = (await control.boundingBox())!;
      expect([box.width >= 32, box.height >= 32]).toEqual([true, true]);
    }
    await strip.getByRole("button", { name: "first" }).click();
    const save = (await strip.getByTitle("Save (Enter)").boundingBox())!;
    expect([save.width >= 32, save.height >= 32]).toEqual([true, true]);
  });
}
