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

interface PaneRequest {
  nonce: string;
  decision: string;
}

interface PaneReply {
  status: number;
  body?: string;
}

type ReplyHandler = (request: PaneRequest, index: number) => PaneReply | Promise<PaneReply>;

async function openPaneCards(page: Page, approvals: unknown[], reply?: ReplyHandler): Promise<AcpSessionMock> {
  await page.addInitScript(() => localStorage.setItem("aoe-web-surface-preference", "structured"));
  const mock = await mockAcpSession(page, {
    title: "pane-approval-focus",
    initialEvents: [agentMessageChunk("hello")],
    sessionFields: { view: "terminal", pending_approvals: approvals },
  });
  await page.route("**/api/sessions/*/surfaces", (r) => r.fulfill({ json: SURFACES }));
  let requestIndex = 0;
  await page.route("**/api/sessions/*/acp/approvals/*", async (r) => {
    const request = {
      nonce: decodeURIComponent(new URL(r.request().url()).pathname.split("/").pop() ?? ""),
      decision: (r.request().postDataJSON() as { decision?: string }).decision ?? "",
    };
    const response = await (reply?.(request, requestIndex++) ?? { status: 204 });
    await r.fulfill(response.body === undefined ? { status: response.status } : response);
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
  const mock = await openPaneCards(page, [paneApproval("pane-held", "Allow edit?")], async () => {
    requestStarted();
    await hold;
    return { status: 204 };
  });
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

for (const decision of ["Allow", "Deny"] as const) {
  test(`a held Enter on ${decision} needs fresh activations after a refusal and for Retry`, async ({ page }) => {
    const requests: PaneRequest[] = [];
    let releaseFirst!: () => void;
    const firstHeld = new Promise<void>((resolve) => (releaseFirst = resolve));
    let releaseAccept!: () => void;
    const acceptHeld = new Promise<void>((resolve) => (releaseAccept = resolve));
    let releaseRetry!: () => void;
    const retryHeld = new Promise<void>((resolve) => (releaseRetry = resolve));
    const mock = await openPaneCards(page, [paneApproval("pane-fresh", "Allow edit?")], async (request, index) => {
      requests.push(request);
      if (index === 0) {
        await firstHeld;
        return { status: 409, body: "that approval is no longer pending" };
      }
      if (index === 1) await acceptHeld;
      else await retryHeld;
      return { status: 204 };
    });
    const card = page.getByTestId("pane-approval");
    const choice = card.getByRole("button", { name: decision, exact: true });
    await expect(card).toContainText("Allow edit?");
    await choice.focus();
    await page.keyboard.down("Enter");
    await expect.poll(() => requests.length).toBe(1);
    await expect(choice).toHaveAttribute("aria-disabled", "true");
    await expect(choice).toBeFocused();

    releaseFirst();
    await expect(card.getByRole("status")).toContainText("no longer pending");
    await expect(choice).toBeFocused();
    await expect(choice).not.toHaveAttribute("aria-disabled", "true");

    // Held repeats must not resend the refused answer while the key stays down.
    for (let i = 0; i < 3; i++) await page.keyboard.down("Enter");
    await expect(choice).not.toHaveAttribute("aria-disabled", "true");
    await page.keyboard.up("Enter");
    expect(requests).toEqual([{ nonce: "pane-fresh", decision }]);

    // A fresh press is accepted and moves focus to Retry while that Enter is still held.
    releaseAccept();
    await page.keyboard.down("Enter");
    const retry = card.getByRole("button", { name: `Retry ${decision}` });
    await expect(retry).toBeFocused();
    await expect(card).toContainText("Allow edit?");

    // Repeats on Retry do not send the decision again.
    for (let i = 0; i < 3; i++) await page.keyboard.down("Enter");
    await expect(retry).not.toHaveAttribute("aria-disabled", "true");
    await page.keyboard.up("Enter");
    expect(requests).toEqual([
      { nonce: "pane-fresh", decision },
      { nonce: "pane-fresh", decision },
    ]);

    // A fresh activation of Retry sends the same chosen decision for this prompt.
    await page.keyboard.press("Enter");
    await expect.poll(() => requests.length).toBe(3);
    expect(requests[2]).toEqual({ nonce: "pane-fresh", decision });
    releaseRetry();
    await expect(retry).not.toHaveAttribute("aria-disabled", "true");

    mock.setSessionFields({ pending_approvals: [] });
    await expect(page.getByTestId("pane-approval")).toHaveCount(0, { timeout: ROW_POLL_TIMEOUT });
  });
}
