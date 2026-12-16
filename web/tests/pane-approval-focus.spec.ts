// Browser focus recovery for a pane Session's approval card: removing the answered card
// hands focus to the next card, falls back to this Session's transcript after the last
// one, and leaves focus where the user moved it when the answer lands late.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import {
  agentMessageChunk,
  mockAcpSession,
  openStructuredSession,
} from "./helpers/acpMock";

const SURFACES = {
  runtime: "pane",
  terminal: { keys: true, live_send: "single", attachment: "many" },
  structured: {
    transcript: "plugin",
    prompt: "none",
    plan: "none",
    approvals: "plugin",
    keys: false,
  },
};

function paneApproval(nonce: string, tool_name: string) {
  return { nonce, tool_name, target: "", destructive: false, choice: false };
}

async function openPaneCards(
  page: Page,
  approvals: unknown[],
  hold?: Promise<void>,
  onRequest?: () => void,
) {
  await page.addInitScript(() =>
    localStorage.setItem("aoe-web-surface-preference", "structured"),
  );
  const mock = await mockAcpSession(page, {
    title: "pane-approval-focus",
    initialEvents: [agentMessageChunk("hello")],
    sessionFields: { view: "terminal", pending_approvals: approvals },
  });
  await page.route("**/api/sessions/*/surfaces", (r) =>
    r.fulfill({ json: SURFACES }),
  );
  await page.route("**/api/sessions/*/acp/approvals/*", async (r) => {
    onRequest?.();
    await hold;
    await r.fulfill({ status: 204 });
  });
  await openStructuredSession(page, mock);
  await expect(page.getByTestId("pane-approval")).toHaveCount(approvals.length);
}

test("answering the first card moves focus to the next card", async ({
  page,
}) => {
  await openPaneCards(page, [
    paneApproval("pane-a", "Allow edit?"),
    paneApproval("pane-b", "Run command?"),
  ]);
  const cards = page.getByTestId("pane-approval");
  const allow = cards
    .nth(0)
    .getByRole("button", { name: "Allow", exact: true });
  await allow.focus();
  await allow.click();

  await expect(cards).toHaveCount(1);
  await expect(
    cards.nth(0).getByRole("button", { name: "Allow", exact: true }),
  ).toBeFocused();
});

test("answering the last card falls back to this Session's transcript", async ({
  page,
}) => {
  await openPaneCards(page, [paneApproval("pane-last", "Allow edit?")]);
  const allow = page
    .getByTestId("pane-approval")
    .getByRole("button", { name: "Allow", exact: true });
  await allow.focus();
  await allow.click();

  await expect(page.getByTestId("pane-approval")).toHaveCount(0);
  await expect(page.getByTestId("acp-viewport")).toBeFocused();
});

test("focus moved elsewhere while the answer is in flight stays there", async ({
  page,
}) => {
  let release!: () => void;
  const hold = new Promise<void>((resolve) => (release = resolve));
  let requestStarted!: () => void;
  const started = new Promise<void>((resolve) => (requestStarted = resolve));
  await openPaneCards(
    page,
    [paneApproval("pane-held", "Allow edit?")],
    hold,
    requestStarted,
  );
  const card = page.getByTestId("pane-approval");
  const allow = card.getByRole("button", { name: "Allow", exact: true });
  await allow.focus();
  await allow.click();
  await started;
  await expect(card).toBeVisible();

  await page.evaluate(() => {
    const elsewhere = document.createElement("button");
    elsewhere.id = "elsewhere";
    document.body.appendChild(elsewhere);
    elsewhere.focus();
  });
  await expect(page.locator("#elsewhere")).toBeFocused();

  release();

  await expect(card).toHaveCount(0);
  await expect(page.locator("#elsewhere")).toBeFocused();
});
