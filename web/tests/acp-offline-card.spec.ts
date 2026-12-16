// #6872 S4: once this view's connection stops retrying while the Daemon still answers, the transcript ends in a
// card that says so, with Reconnect; the banner strip says the connection is lost only while the card is off screen.

import type { Locator, Route } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { agentMessageChunk, mockAcpSession, openStructuredSession, waitForComposerConnected } from "./helpers/acpMock";
import { waitForInitialPin } from "./helpers/pin";

// Only a real wheel gesture drops stick-to-bottom, so dispatch one before scrolling.
async function userScroll(viewport: Locator, top: number) {
  await viewport.evaluate((el, to) => {
    el.dispatchEvent(new WheelEvent("wheel", { deltaY: to < el.scrollTop ? -300 : 300, bubbles: true }));
    el.scrollTop = to;
  }, top);
}

test("a connection that runs out of retries ends the transcript in a card whose Reconnect redials", async ({
  page,
}) => {
  await page.clock.install();
  const mock = await mockAcpSession(page, {
    title: "story-offline",
    initialEvents: [{ AcpSessionAssigned: { acp_session_id: "acp-story" } }],
  });
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);
  const card = page.locator('[data-testid="state-card"][data-state="offline"]');
  await expect(card).toHaveCount(0);

  mock.dropSocket(true);
  // Seven redials back off to 30 s each; run the clock until they are spent.
  await expect(async () => {
    await page.clock.runFor(31_000);
    await expect(card).toBeVisible({ timeout: 500 });
  }).toPass({ timeout: 30_000 });
  await expect(card.getByRole("heading", { name: "Connection lost" })).toBeVisible();
  await expect(page.getByText("Connection lost.", { exact: true }), "the card says it").toHaveCount(0);
  await expect(page.getByRole("button", { name: "Reconnect" })).toHaveCount(1);

  // While the app's Daemon-down banner speaks for every Session, the card steps aside, and comes back after.
  const list = /\/api\/sessions(\?.*)?$/;
  const unreachable = (r: Route) => r.fulfill({ status: 503, body: "" });
  await page.route(list, unreachable);
  await expect(async () => {
    await page.clock.runFor(5_000);
    await expect(card).toHaveCount(0, { timeout: 500 });
  }).toPass({ timeout: 30_000 });
  await page.unroute(list, unreachable);
  await expect(async () => {
    await page.clock.runFor(5_000);
    await expect(card).toBeVisible({ timeout: 500 });
  }).toPass({ timeout: 30_000 });

  const before = mock.socketConnections();
  mock.acceptSockets();
  await card.getByRole("button", { name: "Reconnect" }).click();
  await expect(card).toHaveCount(0);
  // The card goes once the redial starts; the socket opens after the replay, so wait for it.
  await expect.poll(() => mock.socketConnections()).toBeGreaterThan(before);
});

test("the strip says Connection lost only while the card's Reconnect is scrolled off screen", async ({ page }) => {
  await page.clock.install();
  const longText = Array.from({ length: 120 }, (_, i) => `transcript line ${i}`).join("\n\n");
  const mock = await mockAcpSession(page, {
    title: "story-offline-scrolled",
    initialEvents: [{ AcpSessionAssigned: { acp_session_id: "acp-story" } }, agentMessageChunk(longText)],
  });
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);
  const viewport = page.getByTestId("acp-viewport");
  await waitForInitialPin(viewport, "transcript line 119");
  const card = page.locator('[data-testid="state-card"][data-state="offline"]');
  const stripLine = page.getByText("Connection lost.", { exact: true });

  mock.dropSocket(true);
  await expect(async () => {
    await page.clock.runFor(31_000);
    await expect(card).toBeVisible({ timeout: 500 });
  }).toPass({ timeout: 30_000 });
  await expect(card.getByRole("button", { name: "Reconnect" })).toBeInViewport();
  await expect(stripLine).toHaveCount(0);

  await userScroll(viewport, 0);
  await expect(card.getByRole("button", { name: "Reconnect" })).not.toBeInViewport();
  await expect(stripLine).toBeVisible();
  await expect(page.getByRole("button", { name: "Reconnect" }), "no second Reconnect in the strip").toHaveCount(1);

  await userScroll(viewport, await viewport.evaluate((el) => el.scrollHeight));
  await expect(card.getByRole("button", { name: "Reconnect" })).toBeInViewport();
  await expect(stripLine).toHaveCount(0);
});
