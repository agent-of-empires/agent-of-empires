// The state cards on a phone (#6872): each shows at the end of the transcript, clear of the floating header and above
// the composer, and its fix works from there. Each card's own rows are in container-gone.spec.ts,
// acp-composer-reason.spec.ts and acp-startup-error-screen.spec.ts.

import { devices, type Locator, type Page } from "@playwright/test";

import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, stopped } from "./helpers/acpMock";

test.use({ ...devices["iPhone 13"] });

const stateCard = (page: Page, state: string) =>
  page.getByTestId("acp-viewport").locator(`[data-testid="state-card"][data-state="${state}"]`);

/** `tall`: the card is taller than the space between header and composer, so it ends at the composer and scrolling
 *  up brings its top clear of the header. */
async function expectAtTranscriptEnd(page: Page, card: Locator, { tall = false } = {}) {
  await expect(card).toBeVisible();
  expect(
    await card.evaluate((el) => el.closest("[data-phone-transcript]")?.lastElementChild?.contains(el) ?? false),
    "the card is the transcript's last item",
  ).toBe(true);
  const box = (await card.boundingBox())!;
  const header = (await page.locator("header").first().boundingBox())!;
  const composer = (await page.locator("[data-session-composer]").boundingBox())!;
  const headerEnd = header.y + header.height;
  expect(box.y + box.height, "above the composer").toBeLessThanOrEqual(composer.y);
  if (!tall) {
    expect(box.y, "clear of the floating header").toBeGreaterThanOrEqual(headerEnd);
  } else {
    expect(box.y, "taller than the space, so its top starts under the header").toBeLessThan(headerEnd);
    await card.evaluate((el, by) => {
      let scroller = el.parentElement;
      while (scroller && scroller.scrollHeight <= scroller.clientHeight) scroller = scroller.parentElement;
      scroller?.scrollBy(0, by);
    }, box.y - headerEnd);
    await expect
      .poll(async () => (await card.boundingBox())!.y, "clear of the floating header")
      .toBeGreaterThanOrEqual(headerEnd - 1);
  }
  expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBe(
    0,
  );
}

test("a gone container's card opens Recreate's confirmation", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "phone-container-gone",
    workerState: "absent",
    acpSessionId: "acp-1",
    sessionFields: { is_sandboxed: true, acp_agent: "claude" },
    initialEvents: [
      {
        AgentStartupError: {
          message: "This Session's sandbox container is gone.",
          cause: { kind: "container_missing" },
        },
      },
    ],
  });
  await page.route("**/api/sessions/*/acp/install-info", (r) =>
    r.fulfill({ json: { agent: "claude", display_name: "Claude", sandboxed: true } }),
  );
  await openStructuredSession(page, mock);
  const card = stateCard(page, "container-gone");
  await expectAtTranscriptEnd(page, card);
  await card.getByRole("button", { name: "Recreate container" }).tap();
  await expect(page.getByRole("dialog", { name: "Recreate container" })).toBeVisible();
});

test("a stopped Session's card starts it", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "phone-stopped",
    workerState: "absent",
    acpSessionId: "acp-1",
    sessionFields: { acp_agent: "claude" },
    initialEvents: [stopped("user_stopped")],
  });
  const spawns: string[] = [];
  await page.route("**/api/sessions/*/acp/spawn", (r) => {
    spawns.push(r.request().method());
    return r.fulfill({ json: {} });
  });
  await openStructuredSession(page, mock);
  const card = stateCard(page, "stopped");
  await expectAtTranscriptEnd(page, card);
  await card.getByRole("button", { name: "Start" }).tap();
  await expect.poll(() => spawns).toEqual(["POST"]);
});

test("an out-of-date adapter's card offers Use Terminal view, which asks before switching", async ({ page }) => {
  const mock = await mockAcpSession(page, {
    title: "phone-adapter",
    initialEvents: [
      {
        IncompatibleAgent: {
          detail: {
            kind: "unsupported_protocol_version",
            expected: "ProtocolVersion(1)",
            received: "ProtocolVersion(2)",
          },
        },
      },
    ],
  });
  await page.route("**/api/sessions/*/acp/terminal-check", (r) =>
    r.fulfill({ json: { context: "continues", reason: null, agent: "claude", container: null } }),
  );
  await page.route("**/api/sessions/*/acp/install-info", (r) =>
    r.fulfill({ json: { agent: "claude", display_name: "Claude", npm_installable: true, sandboxed: false } }),
  );
  await openStructuredSession(page, mock);
  const card = stateCard(page, "adapter");
  await expectAtTranscriptEnd(page, card, { tall: true });
  await card.getByRole("button", { name: "Use Terminal view" }).tap();
  await expect(page.getByTestId("switch-view-dialog")).toBeVisible();
});
