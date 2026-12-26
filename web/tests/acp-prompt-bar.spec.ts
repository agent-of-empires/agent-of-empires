// While a long answer is read, its prompt stays in reach as one line at the top edge of the conversation.

import type { Page } from "@playwright/test";
import { agentMessageChunk, mockAcpSession, openStructuredSession, stopped } from "./helpers/acpMock";
import { test, expect } from "./helpers/mockedTest";
import { waitForInitialPin } from "./helpers/pin";
import { DESKTOP, iPhone13 } from "./helpers/viewports";

async function openTwoTurns(page: Page) {
  const turn = (name: string) => [
    { UserPromptSent: { text: `${name} question\n\nwith a second paragraph`, prompt_id: name } },
    agentMessageChunk(Array.from({ length: 60 }, (_, i) => `${name} answer ${i}`).join("\n\n")),
    stopped(),
  ];
  const mock = await mockAcpSession(page, { initialEvents: [...turn("First"), ...turn("Second")] });
  await openStructuredSession(page, mock);
  const viewport = page.getByTestId("acp-viewport");
  await waitForInitialPin(viewport, "Second answer 59");
  return {
    mock,
    viewport,
    bar: page.getByRole("region", { name: "Prompt", exact: true }),
    prompt: page.getByTestId("user-message-bubble").last(),
  };
}

test.describe("on a computer", () => {
  test.use(DESKTOP);

  test("the prompt opens in place and is reached by keyboard, and the conversation never moves for it", async ({
    page,
  }) => {
    const { viewport, bar, prompt } = await openTwoTurns(page);
    const read = page.getByText("Second answer 50", { exact: true });
    const place = (await read.boundingBox())!;
    const whole = bar.getByRole("button", { name: "Show the whole prompt" });
    await expect(bar).toContainText("Second question");
    await viewport.focus();
    await page.keyboard.press("Tab");
    await expect(whole).toBeFocused();
    await page.keyboard.press("Enter");
    await expect(whole).toHaveAttribute("aria-expanded", "true");
    await page.keyboard.press("Escape");
    await expect(whole).toHaveAttribute("aria-expanded", "false");
    expect(await read.boundingBox()).toEqual(place);

    const composer = (await page.locator("[data-session-composer]").boundingBox())!;
    await page.keyboard.press("Tab");
    await page.keyboard.press("Enter");
    await expect(prompt).toBeInViewport({ ratio: 1 });
    await expect(bar).toBeHidden();
    await expect(viewport).toBeFocused();
    expect(await page.locator("[data-session-composer]").boundingBox()).toEqual(composer);

    await page.keyboard.press("PageUp");
    await expect(bar).toContainText("First question");
    await bar.hover();
    await page.mouse.wheel(0, 2000);
    await expect(bar).toContainText("Second question");
  });
});

test.describe("on a phone", () => {
  test.use(iPhone13);

  test("new text never pulls the reader back from the prompt, and the bar goes while the keyboard is open", async ({
    page,
  }) => {
    const { mock, viewport, bar, prompt } = await openTwoTurns(page);
    await bar.getByRole("button", { name: "Go to this prompt" }).tap();
    await expect(prompt).toBeInViewport({ ratio: 1 });
    mock.pushEvents([agentMessageChunk("\n\nOne more answer")]);
    await expect(viewport).toContainText("One more answer");
    await expect(prompt).toBeInViewport({ ratio: 1 });

    await page.getByRole("button", { name: "Jump to latest" }).tap();
    await expect(bar).toContainText("Second question");
    await page.locator("[data-session-composer] textarea").focus();
    await page.evaluate(() => {
      const visual = window.visualViewport!;
      Object.defineProperty(visual, "height", { get: () => window.innerHeight - 336, configurable: true });
      visual.dispatchEvent(new Event("resize"));
    });
    await expect(bar).toBeHidden();
  });
});
