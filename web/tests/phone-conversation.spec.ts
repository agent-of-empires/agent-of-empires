import type { Page } from "@playwright/test";
import { test, expect } from "./helpers/mockedTest";
import { agentMessageChunk, mockAcpSession, openStructuredSession, stopped } from "./helpers/acpMock";
import { iPhone13 } from "./helpers/viewports";

// Requests through the service worker pass the mocks by in WebKit.
test.use({ ...iPhone13, serviceWorkers: "block" });

const LAST = 64;
const paragraph = (n: number) =>
  `Paragraph ${n}. ${"The garden plan lists beds, seeds and the week to plant them in. ".repeat(4)}`;
const conversation = Array.from({ length: 8 }, (_, turn) => [
  { UserPromptSent: { text: `Question ${turn + 1}`, prompt_id: `p${turn + 1}`, attachments: [] } },
  agentMessageChunk(Array.from({ length: 8 }, (_, i) => paragraph(turn * 8 + i + 1)).join("\n\n")),
  stopped(),
]).flat();

async function openConversation(page: Page) {
  const mock = await mockAcpSession(page, { title: "Garden planner", initialEvents: conversation });
  await openStructuredSession(page, mock);
  await expect(page.getByText(`Paragraph ${LAST}.`)).toBeInViewport();
}

test("a tap elsewhere closes Send options, and new text does not bring it back", async ({ page }) => {
  // Safari on iPhone leaves the focus where it was when a button is tapped; the engines here move it.
  await page.addInitScript(() =>
    document.addEventListener("mousedown", (e) => {
      if ((e.target as Element).closest("button")) e.preventDefault();
    }),
  );
  await page.route("**/acp/scheduled-prompts", (r) => r.fulfill({ json: [] }));
  await openConversation(page);
  const options = page.getByRole("button", { name: "Send options" });
  const menu = page.getByRole("group", { name: "Send later" });
  const message = page.locator("[data-session-composer] textarea");

  await message.fill("Water the beds");
  await options.tap();
  await expect(menu).toBeVisible();
  await page.getByTestId("acp-viewport").tap({ position: { x: 40, y: 100 } });
  await expect(menu).toBeHidden();

  await options.tap();
  await expect(menu).toBeVisible();
  await message.fill("");
  await expect(options).toBeDisabled();
  await message.fill("Plant the seeds");
  await expect(options).toBeEnabled();
  await expect(menu).toBeHidden();
});

// The first width swaps the phone layout for the wide one, which builds the conversation anew; the second does not.
for (const landscape of [
  { width: 844, height: 390 },
  { width: 667, height: 375 },
])
  test(`turning the phone to ${landscape.width}px keeps the message being read, or the end`, async ({ page }) => {
    const portrait = page.viewportSize()!;
    await openConversation(page);
    const viewport = page.getByTestId("acp-viewport");
    const turn = async (size: typeof portrait) => {
      await page.setViewportSize(size);
      await expect
        .poll(() => viewport.evaluate((el) => el.clientWidth > 500 && el.clientHeight > 0))
        .toBe(size.width > size.height);
    };
    const staysThroughTurns = async (text: string) => {
      for (const size of [landscape, portrait]) {
        await turn(size);
        await expect(page.getByText(text)).toBeInViewport();
      }
    };

    const jumpToLatest = page.getByRole("button", { name: "Jump to latest" });
    // A conversation that just opened still settles at its end, so one early scroll may not hold.
    await expect(async () => {
      await page.getByText("Paragraph 29.").evaluate((el) => {
        const view = el.closest("[data-testid=acp-viewport]")!;
        view.dispatchEvent(new WheelEvent("wheel"));
        view.scrollTop += el.getBoundingClientRect().top - view.getBoundingClientRect().top + 20;
      });
      await expect(jumpToLatest).toBeVisible({ timeout: 500 });
    }).toPass();
    await staysThroughTurns("Paragraph 29.");

    await jumpToLatest.tap();
    await staysThroughTurns(`Paragraph ${LAST}.`);
  });
