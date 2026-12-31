// The phone's needs-you bar over the composer: Answer opens a sheet on the oldest request, which answers with the
// inline card's own buttons, the destructive hold included. The rest is in NeedsYouBar.test.tsx.

import { devices, type Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { mockAcpSession, openStructuredSession, waitForComposerConnected } from "./helpers/acpMock";

const { defaultBrowserType: _ignored, ...iphone } = devices["iPhone 13"];
test.use({ ...iphone, viewport: { width: 390, height: 844 } });

const HOLD_MS = 800;

function approval(nonce: string, name: string, secondsAgo: number, destructive = false) {
  const at = new Date(Date.now() - secondsAgo * 1000).toISOString();
  return {
    nonce,
    tool_call: {
      id: `t-${nonce}`,
      name,
      kind: "execute",
      args_preview: JSON.stringify({ command: "ls" }),
      started_at: at,
    },
    destructive,
    options: [],
    choice: false,
    requested_at: at,
    resolved: null,
  };
}

async function openWith(page: Page, approvals: unknown[]) {
  const mock = await mockAcpSession(page, {
    title: "needs-you",
    reducedState: { pending_approvals: approvals },
  });
  const decisions: Array<{ nonce: string; body: unknown }> = [];
  await page.route("**/api/sessions/*/acp/approvals/**", (r) => {
    decisions.push({ nonce: r.request().url().split("/").pop()!, body: r.request().postDataJSON() });
    return r.fulfill({ json: {} });
  });
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);
  return decisions;
}

const bar = (page: Page) => page.getByRole("region", { name: "Needs you" });
const sheet = (page: Page) => page.getByRole("dialog");

test("Answer opens the oldest request, and answering it shows the next", async ({ page }) => {
  const decisions = await openWith(page, [approval("newer", "Write", 2), approval("older", "Bash", 9)]);
  await expect(bar(page).getByRole("status")).toHaveText("2 need you");
  await bar(page).getByRole("button", { name: "Answer" }).tap();
  await expect(sheet(page)).toHaveAccessibleName("Approval needed: Bash");
  await expect(sheet(page)).toBeFocused();

  await sheet(page).getByRole("button", { name: "Allow", exact: true }).tap();
  await expect.poll(() => decisions).toEqual([{ nonce: "older", body: { decision: "Allow" } }]);
  await expect(sheet(page)).toHaveAccessibleName("Approval needed: Write");
  await expect(bar(page).getByRole("status")).toHaveText("");
});

test("a destructive request in the sheet still needs the hold: a tap sends nothing", async ({ page }) => {
  await page.clock.install();
  const decisions = await openWith(page, [approval("rm", "Bash", 5, true)]);
  await expect(bar(page)).toContainText("Destructive action: Bash");
  await bar(page).getByRole("button", { name: "Answer" }).tap();
  const hold = sheet(page).getByRole("button", { name: "Hold to allow" });
  await hold.tap();
  await page.clock.runFor(HOLD_MS * 2);
  expect(decisions).toEqual([]);

  await hold.focus();
  await page.keyboard.down("Space");
  await page.clock.runFor(HOLD_MS + 100);
  await expect.poll(() => decisions).toEqual([{ nonce: "rm", body: { decision: "Allow" } }]);
  await page.keyboard.up("Space");
});
