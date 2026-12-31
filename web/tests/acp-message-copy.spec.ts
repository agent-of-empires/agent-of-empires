import type { Locator, Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { devices } from "@playwright/test";
import { copiedBy } from "./helpers/clipboard";
import { agentMessageChunk, mockAcpSession, openStructuredSession, stopped, toolCallStarted } from "./helpers/acpMock";

const SHOTS = process.env.MESSAGE_COPY_SHOTS;

async function shot(page: Page, name: string) {
  if (SHOTS) await page.screenshot({ path: `${SHOTS}/${name}.png` });
}

// Long enough to wrap, so its first lines reach the right edge where the button sits.
const FIRST_PART = `First part with **bold** and \`code\`. ${"More words to fill the line. ".repeat(20).trim()}`;

/** Whether any rendered text of the text part sits under its copy button. */
async function textUnderButton(page: Page, i: number): Promise<boolean> {
  return innerButton(page, i).evaluate((button) => {
    const box = button.getBoundingClientRect();
    const walker = document.createTreeWalker(
      button.closest(".acp-copy-host")!.querySelector(".acp-markdown")!,
      NodeFilter.SHOW_TEXT,
    );
    const range = document.createRange();
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      range.selectNodeContents(node);
      const hit = [...range.getClientRects()].some(
        (r) => r.width > 0 && r.right > box.left && r.left < box.right && r.bottom > box.top && r.top < box.bottom,
      );
      if (hit) return true;
    }
    return false;
  });
}

async function openMessage(page: Page) {
  const mock = await mockAcpSession(page, {
    title: "story-message-copy",
    initialEvents: [
      agentMessageChunk(FIRST_PART),
      toolCallStarted({ id: "t1", name: "Read", kind: "read", args_preview: '{"path":"a.rs"}' }),
      agentMessageChunk("Second part.\n\n| a | b |\n|---|---|\n| 1 | 2 |\n"),
      stopped(),
    ],
  });
  await openStructuredSession(page, mock);
  await expect(page.getByRole("button", { name: "Copy text as markdown" })).toHaveCount(2);
}

const innerButton = (page: Page, i: number) => page.getByRole("button", { name: "Copy text as markdown" }).nth(i);
/** The reveal class sits on the footer row around a button, not on the button. */
const revealOf = (button: Locator) => button.locator("xpath=ancestor::div[contains(@class, 'acp-copy-reveal')][1]");
const outerButton = (page: Page) => page.getByRole("button", { name: "Copy message as markdown" });

test.describe("touch device", () => {
  test.use({
    viewport: devices["iPhone 13"].viewport,
    hasTouch: true,
    isMobile: true,
    permissions: ["clipboard-read", "clipboard-write"],
  });

  test("buttons are visible without hover and big enough to tap", async ({ page }) => {
    await openMessage(page);
    await expect(revealOf(innerButton(page, 0))).toHaveCSS("opacity", "1");
    for (const button of [outerButton(page), innerButton(page, 0)]) {
      const bounds = await button.boundingBox();
      expect(bounds!.width).toBeGreaterThanOrEqual(32);
      expect(bounds!.height).toBeGreaterThanOrEqual(32);
    }
    expect(await textUnderButton(page, 0)).toBe(false);
    await shot(page, "mobile");
    expect(await copiedBy(page, () => innerButton(page, 1).tap())).toContain("Second part.");
  });
});
