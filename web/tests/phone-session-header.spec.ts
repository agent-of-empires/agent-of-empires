// The phone Session header heads the card in its flow, in both views, so nothing scrolls under it (#6991).
import type { Locator, Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession } from "./helpers/acpMock";
import { openLiveTerminal } from "./helpers/liveTerminal";
import { iPhone13 } from "./helpers/viewports";

test.use(iPhone13);

async function expectBelowHeader(page: Page, pane: Locator) {
  const header = (await page.locator("header").boundingBox())!;
  await expect(pane).toBeVisible();
  expect((await pane.boundingBox())!.y).toBeGreaterThanOrEqual(header.y + header.height);
  // A tap at the pane's top lands in it, not on the header or anything over it.
  const box = (await pane.boundingBox())!;
  const landsInPane = await pane.evaluate(
    (node, [x, y]) => node.contains(document.elementFromPoint(x!, y!)),
    [box.x + 8, box.y + 2],
  );
  expect(landsInPane).toBe(true);
}

test("Structured view starts under the header, which names the branch", async ({ page }) => {
  const mock = await mockAcpSession(page, { title: "Fix the flaky test", sessionFields: { branch: "feat/flaky" } });
  await openStructuredSession(page, mock);
  await expect(page.getByTestId("session-title-status")).toContainText("feat/flaky");
  await expectBelowHeader(page, page.getByTestId("acp-viewport"));
});

test("Terminal view starts under the header", async ({ page }) => {
  await openLiveTerminal(page, { mobile: true, settings: null });
  await expectBelowHeader(page, page.locator("[data-live-terminal]").first());
});

for (const [phone, safeArea, top, height] of [
  ["an iPhone with a Dynamic Island", 62, 54, 50],
  ["an older iPhone with a Dynamic Island", 59, 54, 50],
  ["an iPhone with a notch", 47, 47, 50],
  ["a browser tab", 0, 0, 56],
] as const) {
  test(`The header and the list start under the clock on ${phone}`, async ({ page }) => {
    const cdp = await page.context().newCDPSession(page);
    await cdp.send("Emulation.setSafeAreaInsetsOverride" as never, { insets: { top: safeArea } } as never);
    await openStructuredSession(page, await mockAcpSession(page, { title: "Fix the flaky test" }));
    await expect.poll(() => page.locator("header").boundingBox()).toMatchObject({ y: top, height });
    await expect(page.getByLabel("Sessions sidebar")).toHaveCSS("padding-top", `${top}px`);
    // One color to its end, with no fade to the darker list behind it.
    const strip = page.getByTestId("clock-strip");
    await expect(strip).toHaveCSS("height", `${top}px`);
    await expect(strip).toHaveCSS("mask-image", "none");
    // The ⋯ takes a tap just outside its drawn 40px too. A click, since Chromium moves a touch to the nearest button.
    const more = page.locator("header").getByRole("button", { name: "More options" });
    const box = (await more.boundingBox())!;
    await page.mouse.click(box.x + box.width / 2, box.y - 1);
    await expect(more).toHaveAttribute("aria-expanded", "true");
  });
}
