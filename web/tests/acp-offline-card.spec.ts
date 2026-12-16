// #6872 S4: once this view's connection stops retrying while the Daemon still answers, the transcript ends in a
// card that says so, with Reconnect, instead of a line in the banner strip.

import type { Route } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, waitForComposerConnected } from "./helpers/acpMock";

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
  await expect(page.getByText("Connection lost.")).toHaveCount(0);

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
