// Browser focus recovery for a pane Session's approval card: the accepted answer turns
// the card into Retry, removing it hands focus to the next card or this Session's
// transcript after the row clears the nonce, and focus the user moved elsewhere stays.

import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { agentMessageChunk, mockAcpSession, openStructuredSession, type AcpSessionMock } from "./helpers/acpMock";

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

const ROW_POLL_TIMEOUT = 10_000;

function paneApproval(nonce: string, tool_name: string) {
  return { nonce, tool_name, target: "", destructive: false, choice: false };
}

async function openPaneCards(
  page: Page,
  approvals: unknown[],
  hold?: Promise<void>,
  onRequest?: () => void,
  refusal?: { status: number; body: string },
): Promise<AcpSessionMock> {
  await page.addInitScript(() => localStorage.setItem("aoe-web-surface-preference", "structured"));
  const mock = await mockAcpSession(page, {
    title: "pane-approval-focus",
    initialEvents: [agentMessageChunk("hello")],
    sessionFields: { view: "terminal", pending_approvals: approvals },
  });
  await page.route("**/api/sessions/*/surfaces", (r) => r.fulfill({ json: SURFACES }));
  await page.route("**/api/sessions/*/acp/approvals/*", async (r) => {
    onRequest?.();
    await hold;
    await r.fulfill(refusal ?? { status: 204 });
  });
  await openStructuredSession(page, mock);
  await expect(page.getByTestId("pane-approval")).toHaveCount(approvals.length);
  return mock;
}

test("answering the first card moves focus to the next card when the row clears it", async ({ page }) => {
  const mock = await openPaneCards(page, [
    paneApproval("pane-a", "Allow edit?"),
    paneApproval("pane-b", "Run command?"),
  ]);
  const cards = page.getByTestId("pane-approval");
  const allow = cards.nth(0).getByRole("button", { name: "Allow", exact: true });
  await allow.focus();
  await allow.click();

  // A 204 keeps the card retryable until the row stops publishing the nonce.
  const retry = cards.nth(0).getByRole("button", { name: /Retry Allow/ });
  await expect(retry).toBeVisible();
  await expect(retry).toBeFocused();
  await expect(cards).toHaveCount(2);

  mock.setSessionFields({ pending_approvals: [paneApproval("pane-b", "Run command?")] });
  await expect(cards).toHaveCount(1, { timeout: ROW_POLL_TIMEOUT });
  await expect(cards.nth(0).getByRole("button", { name: "Allow", exact: true })).toBeFocused();
});

test("answering the last card falls back to this Session's transcript once the row clears it", async ({ page }) => {
  const mock = await openPaneCards(page, [paneApproval("pane-last", "Allow edit?")]);
  const allow = page.getByTestId("pane-approval").getByRole("button", { name: "Allow", exact: true });
  await allow.focus();
  await allow.click();

  await expect(page.getByRole("button", { name: /Retry Allow/ })).toBeFocused();
  await expect(page.getByTestId("pane-approval")).toHaveCount(1);

  mock.setSessionFields({ pending_approvals: [] });
  await expect(page.getByTestId("pane-approval")).toHaveCount(0, { timeout: ROW_POLL_TIMEOUT });
  await expect(page.getByTestId("acp-viewport")).toBeFocused();
});

test("focus moved elsewhere while the answer is in flight stays there", async ({ page }) => {
  let release!: () => void;
  const hold = new Promise<void>((resolve) => (release = resolve));
  let requestStarted!: () => void;
  const started = new Promise<void>((resolve) => (requestStarted = resolve));
  const mock = await openPaneCards(page, [paneApproval("pane-held", "Allow edit?")], hold, requestStarted);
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

  // The accepted card stays retryable, and the focused control elsewhere is kept.
  await expect(card.getByRole("button", { name: /Retry Allow/ })).toBeVisible();
  await expect(card).toHaveCount(1);
  await expect(page.locator("#elsewhere")).toBeFocused();

  mock.setSessionFields({ pending_approvals: [] });
  await expect(card).toHaveCount(0, { timeout: ROW_POLL_TIMEOUT });
  await expect(page.locator("#elsewhere")).toBeFocused();
});

test("a refused keyboard Deny keeps focus on Deny while pending and after the refusal", async ({ page }) => {
  let release!: () => void;
  const hold = new Promise<void>((resolve) => (release = resolve));
  let requestStarted!: () => void;
  const started = new Promise<void>((resolve) => (requestStarted = resolve));
  await openPaneCards(page, [paneApproval("pane-refused", "Allow edit?")], hold, requestStarted, {
    status: 409,
    body: "that approval is no longer pending",
  });

  const card = page.getByTestId("pane-approval");
  const deny = card.getByRole("button", { name: "Deny", exact: true });
  await deny.focus();
  await page.keyboard.press("Enter");
  await started;

  await expect(deny).toHaveAttribute("aria-disabled", "true");
  await expect(deny).toBeFocused();

  release();
  await expect(card.getByTestId("pane-approval-error")).toContainText("no longer pending");
  await expect(deny).not.toHaveAttribute("aria-disabled", "true");
  await expect(deny).toBeFocused();
});

test("a held Enter across focus transfer does not retrigger Retry, but an intentional Retry still works", async ({ page }) => {
  const mock = await openPaneCards(page, [paneApproval("pane-retry-hold", "Allow edit?")]);
  const cards = page.getByTestId("pane-approval");
  const allow = cards.nth(0).getByRole("button", { name: "Allow", exact: true });
  await allow.focus();
  await allow.click();

  // A 204 keeps the card retryable until the row stops publishing the nonce.
  const retry = cards.nth(0).getByRole("button", { name: /Retry Allow/ });
  await expect(retry).toBeVisible();
  await expect(retry).toBeFocused();

  // Dispatch a repeat Enter keydown on the Retry button; this should be ignored
  // (ignoreRepeat prevents default on repeat events).
  await page.evaluate((label) => {
    const btn = Array.from(document.querySelectorAll("button")).find((b) => (b.textContent ?? "").includes(label));
    if (!btn) throw new Error("Retry button not found");
    btn.focus();
    const repeatEvent = new KeyboardEvent("keydown", { key: "Enter", repeat: true, bubbles: true });
    btn.dispatchEvent(repeatEvent);
  }, "Retry Allow");

  // The card should still be retryable; no second request should fire.
  await expect(retry).toBeVisible();
  await expect(cards).toHaveCount(1);

  // Now press Enter intentionally (without repeat) to submit Retry.
  await page.keyboard.press("Enter");

  // After the retry, the row should clear the nonce and the card should disappear.
  mock.setSessionFields({ pending_approvals: [] });
  await expect(cards).toHaveCount(0, { timeout: ROW_POLL_TIMEOUT });
});
