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

test("Structured view scrolls its transcript under the header, which names the branch", async ({ page }) => {
  const mock = await mockAcpSession(page, { title: "Fix the flaky test", sessionFields: { branch: "feat/flaky" } });
  await openStructuredSession(page, mock);
  await expect(page.getByTestId("session-title-status")).toContainText("feat/flaky");
  await expectBelowHeader(page, page.getByTestId("acp-viewport"));
});

test("Terminal view starts under the header", async ({ page }) => {
  await openLiveTerminal(page, { mobile: true, settings: null });
  await expectBelowHeader(page, page.locator("[data-live-terminal]").first());
});
