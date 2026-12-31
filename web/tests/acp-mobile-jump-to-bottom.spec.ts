import { test, expect } from "./helpers/mockedTest";
import type { Locator } from "@playwright/test";
import {
  agentMessageChunk,
  mockAcpSession,
  openStructuredSession,
  stopped,
  waitForComposerConnected,
} from "./helpers/acpMock";
import { waitForInitialPin } from "./helpers/pin";
import { DESKTOP, iPhone13 } from "./helpers/viewports";

// Only a real wheel or touch gesture drops stick-to-bottom, so dispatch one before scrolling.
async function userScroll(viewport: Locator, top: number) {
  await viewport.evaluate((el, to) => {
    el.dispatchEvent(new WheelEvent("wheel", { deltaY: to < el.scrollTop ? -300 : 300, bubbles: true }));
    el.scrollTop = to;
  }, top);
}

test.describe("jump to latest with a mouse", () => {
  test.use(DESKTOP);

  test("appears while scrolled up, under the menus; a click goes to the end and the composer", async ({ page }) => {
    const mock = await mockAcpSession(page, {
      agent: "claude",
      initialEvents: [agentMessageChunk(Array.from({ length: 60 }, (_, i) => `line ${i}`).join("\n\n")), stopped()],
    });
    await page.clock.install();
    await openStructuredSession(page, mock);
    await waitForComposerConnected(page);

    const viewport = page.getByTestId("acp-viewport");
    const button = page.getByTestId("acp-jump-to-bottom");
    const composer = page.getByRole("textbox").first();
    await waitForInitialPin(viewport, "line 59");
    // The composer's focus timers after mounting run out first; they would hide a missing handover.
    await page.clock.runFor(1_000);
    await expect(button).toBeHidden();
    await viewport.hover();
    await page.mouse.wheel(0, -600);
    await expect(button).toBeVisible();

    const { x, y, width, height } = (await button.boundingBox())!;
    await composer.fill("/");
    await expect(page.getByRole("option", { name: "/clear" })).toBeVisible();
    await page.mouse.click(x + width / 2, y + height / 2);
    await expect(composer).toHaveValue("/clear ");

    await button.click();
    await expect(button).toBeHidden();
    await expect
      .poll(() => viewport.evaluate((el) => el.scrollTop + el.clientHeight >= el.scrollHeight - 16))
      .toBe(true);
    await expect(composer).toBeFocused();
  });
});

test.describe("mobile jump-to-bottom", () => {
  test.use(iPhone13);

  test("appears while scrolled up in a long transcript, survives a reload, and re-pins on tap", async ({ page }) => {
    const longText = Array.from({ length: 120 }, (_, i) => `transcript line ${i}`).join("\n");
    const mock = await mockAcpSession(page, {
      title: "story-jump-bottom",
      initialEvents: [agentMessageChunk(longText), stopped()],
    });
    await openStructuredSession(page, mock);
    await waitForComposerConnected(page);

    const viewport = page.getByTestId("acp-viewport");
    const button = page.getByTestId("acp-jump-to-bottom");

    await expect(button).toBeHidden();

    const readingTop = 240;
    await waitForInitialPin(viewport, "transcript line 119");
    await userScroll(viewport, readingTop);
    await expect(button).toBeVisible();
    await expect.poll(() => viewport.evaluate((el) => el.scrollTop)).toBe(readingTop);

    // Reopening (reload) preserves the scrolled-up position.
    await page.reload();
    await waitForComposerConnected(page);
    await expect(button).toBeVisible();
    await expect.poll(() => viewport.evaluate((el) => el.scrollTop)).toBe(readingTop);

    await button.click();
    await expect(button).toBeHidden();
    await expect
      .poll(() => viewport.evaluate((el) => el.scrollTop + el.clientHeight >= el.scrollHeight - 16))
      .toBe(true);
  });

  test("sticks to the bottom as content streams in, but never yanks a scrolled-up reader", async ({ page }) => {
    const mock = await mockAcpSession(page, {
      title: "story-stick",
      initialEvents: [
        agentMessageChunk(Array.from({ length: 120 }, (_, i) => `history line ${i}`).join("\n")),
        stopped(),
      ],
    });
    await openStructuredSession(page, mock);
    await waitForComposerConnected(page);

    const viewport = page.getByTestId("acp-viewport");
    const isPinned = () => viewport.evaluate((el) => el.scrollTop + el.clientHeight >= el.scrollHeight - 16);

    for (let i = 0; i < 6; i++) {
      mock.pushEvents([agentMessageChunk("\n" + Array.from({ length: 12 }, (_, j) => `stream ${i}-${j}`).join("\n"))]);
      await expect(viewport).toContainText(`stream ${i}-11`);
      await expect.poll(isPinned).toBe(true);
    }
    await expect(page.getByTestId("acp-jump-to-bottom")).toBeHidden();

    // A reader who scrolled up is not yanked back down by new content.
    await userScroll(viewport, 0);
    await expect(page.getByTestId("acp-jump-to-bottom")).toBeVisible();
    const before = await viewport.evaluate((el) => el.scrollTop);
    mock.pushEvents([agentMessageChunk("\nlater\nlater\nlater\nlater")]);
    await expect(viewport).toContainText("later");
    const after = await viewport.evaluate((el) => el.scrollTop);
    expect(Math.abs(after - before)).toBeLessThan(4);
    await expect(page.getByTestId("acp-jump-to-bottom")).toBeVisible();
  });
});
