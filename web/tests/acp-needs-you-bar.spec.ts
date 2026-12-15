// The phone's needs-you bar over the composer: it lands folded, Answer opens a sheet on the oldest request, the
// sheet answers with the inline card's own buttons (the destructive hold included), folds by Show in chat, Escape
// or a swipe, and the next request follows an answer. Wide screens keep the inline cards only.
// Ordering, picks kept across a fold, refusals and Keep planning are pinned in NeedsYouBar.test.tsx.

import { devices, type Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { agentMessageChunk, mockAcpSession, openStructuredSession, waitForComposerConnected } from "./helpers/acpMock";
import { openMobileSidebar } from "./helpers/sidebar";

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

async function openWith(page: Page, approvals: unknown[], initialEvents: unknown[] = []) {
  const mock = await mockAcpSession(page, {
    title: "needs-you",
    initialEvents,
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
const composer = (page: Page) => page.locator('[data-testid^="conversation-composer-"]');

test("the bar sits just above the composer, folded, and stays when the composer folds away", async ({ page }) => {
  await openWith(page, [approval("a1", "Bash", 5)]);
  await expect(bar(page)).toBeVisible();
  await expect(bar(page)).toContainText("Approval needed: Bash");
  await expect(sheet(page)).toHaveCount(0);
  const barBox = (await bar(page).boundingBox())!;
  const composerBox = (await composer(page).boundingBox())!;
  expect(barBox.y + barBox.height).toBeLessThanOrEqual(composerBox.y);
  expect(composerBox.y - (barBox.y + barBox.height)).toBeLessThan(80);
  expect((await bar(page).getByRole("button", { name: "Answer" }).boundingBox())!.height).toBeGreaterThanOrEqual(44);
  const tab = (await page.getByTestId("composer-collapse-toggle").boundingBox())!;
  expect(tab.y).toBeGreaterThanOrEqual(barBox.y + barBox.height);

  await page.getByTestId("composer-collapse-toggle").tap();
  await expect.poll(async () => (await composer(page).boundingBox())!.height).toBe(0);
  await expect(bar(page)).toBeInViewport();
});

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

test("answering the last request in the sheet hands focus to the composer's collapse control", async ({ page }) => {
  await openWith(page, [approval("a1", "Bash", 5)]);
  await bar(page).getByRole("button", { name: "Answer" }).tap();
  await sheet(page).getByRole("button", { name: "Allow", exact: true }).tap();
  await expect(bar(page)).toHaveCount(0);
  await expect(page.getByTestId("composer-collapse-toggle")).toBeFocused();
});

test("Keep planning leaves the composer open when the plan goes and the user opens it before the reply", async ({
  page,
}) => {
  const plan = { ...approval("p1", "ExitPlanMode", 5), plan: "# Plan\n\n1. Do it" };
  const mock = await mockAcpSession(page, { title: "needs-you", reducedState: { pending_approvals: [plan] } });
  let reply!: () => void;
  const asked = new Promise<void>((started) =>
    page.route("**/api/sessions/*/acp/approvals/**", async (r) => {
      started();
      await new Promise<void>((go) => (reply = go));
      await r.fulfill({ json: {} });
    }),
  );
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);
  const toggle = page.getByTestId("composer-collapse-toggle");
  await toggle.tap();
  await expect.poll(async () => (await composer(page).boundingBox())!.height).toBe(0);

  await bar(page).getByRole("button", { name: "Answer" }).tap();
  await sheet(page).getByRole("button", { name: "Keep planning" }).tap();
  await asked;
  // The plan goes before the decline's reply, and the user opens the composer meanwhile.
  mock.sendReducedState({ pending_approvals: [] });
  await expect(bar(page)).toHaveCount(0);
  await toggle.tap();
  await expect(toggle).toHaveAttribute("aria-expanded", "true");
  reply();
  await expect(composer(page).locator("textarea")).toBeFocused();
  await expect(toggle).toHaveAttribute("aria-expanded", "true");
});

test("a stepping arrow keeps focus as the sheet moves to another request", async ({ page }) => {
  await openWith(page, [approval("a", "Bash", 9), approval("b", "Read", 5), approval("c", "Write", 2)]);
  await bar(page).getByRole("button", { name: "Answer" }).tap();
  const next = sheet(page).getByRole("button", { name: "Next request" });
  await next.tap();
  await expect(sheet(page)).toHaveAccessibleName("Approval needed: Read");
  await expect(next).toBeFocused();
});

test("answering in the sheet while the card also shows in the chat sends one request", async ({ page }) => {
  const decisions = await openWith(page, [approval("a1", "Bash", 5)]);
  await expect(page.locator('[data-nonce="a1"]')).toHaveCount(2);
  await bar(page).getByRole("button", { name: "Answer" }).tap();
  await sheet(page).getByRole("button", { name: "Allow", exact: true }).tap();
  // The answer settles when the bar leaves; only then is the count final.
  await expect(bar(page)).toHaveCount(0);
  await expect(page.getByRole("alertdialog")).toHaveCount(0);
  expect(decisions).toEqual([{ nonce: "a1", body: { decision: "Allow" } }]);
});

test("Show in chat folds the sheet and brings the request's card into view", async ({ page }) => {
  const long = Array.from({ length: 60 }, (_, i) => `Paragraph ${i + 1} of the agent's long answer.`).join("\n\n");
  await openWith(page, [approval("a1", "Bash", 5)], [agentMessageChunk(long)]);
  const card = page.locator('[data-nonce="a1"]').first();
  // Scroll the transcript, the card's nearest scrolling ancestor, back to the top.
  await card.evaluate((el) => {
    let node = el.parentElement;
    while (node && !(node.scrollHeight > node.clientHeight && getComputedStyle(node).overflowY !== "visible")) {
      node = node.parentElement;
    }
    node?.scrollTo({ top: 0 });
  });
  await expect(card).not.toBeInViewport();

  await bar(page).getByRole("button", { name: "Answer" }).tap();
  await sheet(page).getByRole("button", { name: "Show in chat" }).tap();
  await expect(sheet(page)).toHaveCount(0);
  await expect(card).toBeInViewport();
  await expect(bar(page).getByRole("button", { name: "Answer" })).toBeFocused();
});

test("a swipe down folds the sheet, and it opens again at the bottom", async ({ page }) => {
  await openWith(page, [approval("a1", "Bash", 5)]);
  await bar(page).getByRole("button", { name: "Answer" }).tap();
  await expect(sheet(page)).toBeVisible();
  const swipe = (type: string, y: number) =>
    sheet(page).evaluate(
      (dialog, { type, y }) => {
        const handle = dialog.firstElementChild as HTMLElement;
        const rect = handle.getBoundingClientRect();
        const touch = new Touch({ identifier: 0, target: handle, clientX: rect.left + 40, clientY: rect.top + y });
        const lifted = type === "touchend";
        handle.dispatchEvent(
          new TouchEvent(type, {
            bubbles: true,
            cancelable: true,
            touches: lifted ? [] : [touch],
            changedTouches: [touch],
          }),
        );
      },
      { type, y },
    );
  await swipe("touchstart", 4);
  await swipe("touchmove", 140);
  await swipe("touchend", 140);
  await expect(sheet(page)).toHaveCount(0);

  await bar(page).getByRole("button", { name: "Answer" }).tap();
  await expect(sheet(page)).toBeVisible();
  const box = (await sheet(page).boundingBox())!;
  expect(box.y + box.height).toBeGreaterThan(844 - 4);
  expect(box.y + box.height).toBeLessThanOrEqual(844 + 1);
});

test("Escape folds the sheet back to the bar", async ({ page }) => {
  await openWith(page, [approval("a1", "Bash", 5)]);
  await bar(page).getByRole("button", { name: "Answer" }).tap();
  await page.keyboard.press("Escape");
  await expect(sheet(page)).toHaveCount(0);
  await expect(bar(page).getByRole("button", { name: "Answer" })).toBeFocused();
});

test("Tab and Escape with focus on the page reach the aoe tools dialog opened over a folded sheet", async ({
  page,
}) => {
  await openWith(page, [approval("a1", "Bash", 5)]);
  // The folded sheet and the closed More picker stay mounted under the dialog.
  await expect(page.locator("[data-needs-you-sheet] [role=dialog]")).toHaveCount(1);
  await expect(page.getByTestId("mobile-right-panel-picker")).toHaveCount(1);
  await openMobileSidebar(page);
  await page.getByTestId("sidebar-session-row").first().click({ button: "right" });
  // aoe tools reach sits under the menu's More section.
  await page.getByTestId("sidebar-context-menu-more").click();
  await page.getByTestId("sidebar-context-menu-edit-mcp-access").click();
  const dialog = page.getByTestId("session-mcp-access-modal");
  await expect(dialog).toBeVisible();
  // A tapped button doesn't take focus on iOS, so focus is often on the page.
  const looseFocus = async () => {
    await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
    await expect.poll(() => page.evaluate(() => document.activeElement === document.body)).toBe(true);
  };
  await looseFocus();
  await page.keyboard.press("Tab");
  await expect.poll(() => dialog.evaluate((el) => el.contains(document.activeElement))).toBe(true);
  await looseFocus();
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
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

test.describe("wide screen", () => {
  test.use({ viewport: { width: 1280, height: 800 }, isMobile: false, hasTouch: false });

  test("keeps the inline card and shows no bar", async ({ page }) => {
    await openWith(page, [approval("a1", "Bash", 5)]);
    await expect(page.getByRole("alertdialog", { name: "Approval needed: Bash" })).toBeVisible();
    await expect(bar(page)).toHaveCount(0);
  });
});
