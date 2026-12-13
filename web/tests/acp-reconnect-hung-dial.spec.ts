// A reconnect whose replay fetch never answers (mobile network after a resume) must still dial the socket.

import type { WebSocketRoute } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, waitForComposerConnected } from "./helpers/acpMock";
import { RUNTIME_PROTOCOL_VERSION } from "../src/lib/generated/runtimeProtocol";

test("reconnect dials the socket even when the replay request hangs", async ({ page }) => {
  const mock = await mockAcpSession(page, { title: "story-hung-replay" });
  const routes: WebSocketRoute[] = [];
  // Registered after the mock's handler, so it wins and lets the test drop the socket.
  await page.routeWebSocket(/\/sessions\/[^/]+\/acp\/ws/, (route) => {
    routes.push(route);
    route.send(JSON.stringify({ kind: "protocol", version: RUNTIME_PROTOCOL_VERSION }));
  });

  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);
  expect(routes).toHaveLength(1);

  await page.route(/\/acp\/replay(\?|$)/, () => {});
  await routes[0]!.close();

  await expect.poll(() => routes.length, { timeout: 20_000 }).toBe(2);
  await waitForComposerConnected(page);
});

test("manual Reconnect after losing live updates dials a fresh socket at once", async ({ page }) => {
  const mock = await mockAcpSession(page, { title: "story-manual-reconnect" });
  const routes: WebSocketRoute[] = [];
  await page.routeWebSocket(/\/sessions\/[^/]+\/acp\/ws/, (route) => {
    routes.push(route);
    route.send(JSON.stringify({ kind: "protocol", version: RUNTIME_PROTOCOL_VERSION }));
  });

  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);
  expect(routes).toHaveLength(1);

  // Only the first reconnect replay hangs; later ones fall through to the mock.
  let replays = 0;
  let stalledReplay!: () => void;
  const stalled = new Promise<void>((resolve) => (stalledReplay = resolve));
  await page.route(/\/acp\/replay(\?|$)/, async (route) => {
    replays += 1;
    if (replays === 1) {
      stalledReplay();
      return;
    }
    await route.fallback();
  });
  await routes[0]!.close();
  await stalled;

  const warning = page.getByText("Reconnecting… new messages wait until it is back.");
  await expect(warning).toBeVisible();
  expect(routes).toHaveLength(1);
  await page.getByTestId("acp-reconnect").click();

  await expect.poll(() => routes.length).toBe(2);
  await waitForComposerConnected(page);
  await expect(warning).toBeHidden();
  await expect(page.getByTestId("acp-reconnect")).toHaveCount(0);
});
