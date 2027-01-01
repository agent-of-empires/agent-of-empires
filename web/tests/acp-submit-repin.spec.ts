import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import {
  agentMessageChunk,
  mockAcpSession,
  openStructuredSession,
  stopped,
  waitForComposerConnected,
} from "./helpers/acpMock";
import { waitForInitialPin } from "./helpers/pin";

declare global {
  interface Window {
    takeTops: () => number[];
  }
}

async function openHistory(page: Page, title: string) {
  const history = Array.from({ length: 120 }, (_, i) => `history line ${i}`).join("\n\n");
  const mock = await mockAcpSession(page, { title, initialEvents: [agentMessageChunk(history), stopped()] });
  await openStructuredSession(page, mock);
  await waitForComposerConnected(page);
  const viewport = page.getByTestId("acp-viewport");
  await waitForInitialPin(viewport, "history line 119");
  return { mock, viewport };
}

// User story (#3993): on a desktop browser the reader is no longer stuck to the
// bottom (they scrolled up, or a growing composer dropped the pin). Sending a
// prompt returns the transcript to the bottom and the streamed reply follows.
test("sending a prompt re-pins the transcript and follows the reply", async ({ page }) => {
  const { mock, viewport } = await openHistory(page, "story-submit-repin");
  const isPinned = () => viewport.evaluate((el) => el.scrollTop + el.clientHeight >= el.scrollHeight - 16);
  await viewport.evaluate((el) => {
    el.dispatchEvent(new WheelEvent("wheel", { deltaY: -300, bubbles: true }));
    el.scrollTop = 0;
  });
  await expect.poll(isPinned).toBe(false);

  const composer = page.getByRole("textbox").first();
  await composer.fill("follow-up question");
  await composer.press("Enter");
  await expect(viewport).toContainText("follow-up question");

  for (let i = 0; i < 10; i++) {
    mock.pushEvents([agentMessageChunk(`\n\nreply paragraph ${i}`)]);
    await expect(viewport).toContainText(`reply paragraph ${i}`);
  }
  await expect.poll(isPinned).toBe(true);
});

// The viewport primitive scrolls to the bottom when a run starts and when messages first appear, unless told not to.
test("neither the agent's own turn nor a reload moves a reader who scrolled up", async ({ page }) => {
  // Every position the transcript takes: after a load, the restore can cover up a jump two frames later.
  await page.addInitScript(() => {
    const tops: number[] = [];
    window.takeTops = () => tops.splice(0);
    const record = ({ target }: Event) => {
      if (target instanceof HTMLElement && target.dataset.testid === "acp-viewport") tops.push(target.scrollTop);
    };
    document.addEventListener("scroll", record, true);
  });
  const takeTops = () => page.evaluate(() => window.takeTops());
  const twoFrames = () =>
    page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
  const { mock, viewport } = await openHistory(page, "story-keep-place");
  await viewport.evaluate((el) => {
    el.scrollTop = 400;
  });
  await expect.poll(async () => (await takeTops()).at(-1)).toBe(400);

  mock.pushEvents(["ThinkingStarted", agentMessageChunk("\n\nwoken by a background task")]);
  await expect(viewport).toContainText("woken by a background task");
  await twoFrames();
  expect(await takeTops()).toEqual([]);

  mock.pushEvents([stopped()]);
  await waitForComposerConnected(page);
  await page.reload();
  await waitForComposerConnected(page);
  await expect(viewport).toContainText("woken by a background task");
  const top = () => viewport.evaluate((el) => el.scrollTop);
  await expect.poll(top).toBe(400);
  await twoFrames();
  expect(await top()).toBe(400);
  expect(Math.max(...(await takeTops()))).toBe(400);
});
